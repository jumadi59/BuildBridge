//! `jbb build --chain`: a Unity iOS build in two jobs run by this machine.
//!
//! Stage 1 is an `export-ios` job on a worker that has the Unity Editor (it takes the Unity project, returns an
//! `xcode-project` artifact). This machine downloads that artifact, checks its SHA-256 and uploads the very same
//! bytes as the snapshot of stage 2, an ordinary Unity iOS job on the local Mac worker. The Mac reserves its build
//! number when that job is created, so a failed or repeated export never burns one.
//!
//! The chain lives in `<config_dir>/chains/<id>/chain.json`, written atomically after every step. The request and
//! idempotency key of a job are written *before* the POST and the job id right after it, and a stored job id is
//! never asked for again with `POST /jobs` (for `testflight` the Mac asks Apple before it looks at the key, so a
//! replay would need Apple and could answer 409 instead of returning the job). A resume therefore uses the stored
//! request, never the flags of the new command line.
//!
//! The engine works on [`ChainApi`] so the state machine is tested without sockets.

use super::{CliError, CliResult, exit, exit_for_job, format_event};
use jbb_client::{ApiClient, ClientError, target_refusal};
use jbb_core::{BuildNumberSpec, Framework, JobId, JobState, Platform, Target};
use jbb_protocol::{ArtifactView, CreateJobRequest, EventView, JobView, WorkerInfo};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

type ClientResult<T> = Result<T, ClientError>;

/// Where chains live, under the client configuration directory.
pub const CHAINS_DIR: &str = "chains";
const STATE_FILE: &str = "chain.json";
/// The packed Unity project sent to the exporter; kept until stage 1 is committed so a resume can replay it.
const EXPORT_SOURCE: &str = "export-source.tar.zst";
/// The verified export, which is also the snapshot of stage 2.
pub const ARCHIVE_NAME: &str = "xcode-project.tar.zst";
/// The artifact kind stage 1 publishes.
const ARTIFACT_KIND: &str = "xcode-project";
/// Same ceiling as a snapshot upload on the worker.
const MAX_ARCHIVE_BYTES: u64 = 16 << 30;
const STATE_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Export,
    Build,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Export => "export",
            Self::Build => "build",
        }
    }

    fn number(self) -> u8 {
        match self {
            Self::Export => 1,
            Self::Build => 2,
        }
    }
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a chain stands; persisted, and the only input of [`Engine::drive`] besides the stored records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Stage 1 is recorded (request, key, packed project) but no job exists on the worker yet.
    Planned,
    /// Stage 1 waits in the offline queue (the Unity worker was out of reach). `jbb queue flush` sends it and moves
    /// the chain to `export_submitted`; nothing ever starts stage 2 from the queue.
    PlannedQueued,
    /// The export job exists (id stored); it may still need its snapshot, or be running.
    ExportSubmitted,
    /// The export finished successfully; the artifact is not on this machine yet.
    ExportDone,
    /// The export is on this machine and verified.
    Downloaded,
    /// The build job exists on the Mac (id stored).
    BuildSubmitted,
    Done,
    Failed,
    Cancelled,
    /// The person interrupted and the cancel request could not be delivered (or its answer lost): the stage's job
    /// may still be running on its worker. Only a resume (which asks the worker again) leaves this phase; nothing
    /// is retried from it, so a second export or build is never started next to the first.
    CancelUnconfirmed,
}

impl Phase {
    pub fn is_final(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

/// A packed archive that is the snapshot of a job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRef {
    /// File name inside the chain directory.
    pub file: String,
    pub sha256: String,
    pub size: u64,
}

/// One job of the chain: written before its POST, completed with the job id after it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StageRecord {
    pub attempt: u32,
    pub key: String,
    pub request: CreateJobRequest,
    #[serde(default)]
    pub snapshot: Option<SnapshotRef>,
    #[serde(default)]
    pub job_id: Option<JobId>,
    /// Highest event already shown; a resume continues after it.
    #[serde(default)]
    pub last_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Archive {
    pub artifact_id: String,
    pub name: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub stage: Stage,
    pub exit: u8,
    pub message: String,
    /// The stage's job still exists on its worker in a state only that worker's own `jbb resume`/`jbb retry` moves
    /// on (`upload_uncertain`, `interrupted`): a new job for the stage must not be started next to it.
    #[serde(default)]
    pub job_kept: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChainState {
    pub version: u32,
    pub id: String,
    pub project_dir: PathBuf,
    pub export_profile: String,
    pub build_profile: String,
    pub project_id: String,
    pub manifest_yaml: String,
    /// What stage 2 does after the build: `build` or `testflight`.
    pub deploy_target: Target,
    pub version_override: Option<String>,
    pub build_number: Option<BuildNumberSpec>,
    pub keep_export: bool,
    pub phase: Phase,
    pub export: StageRecord,
    #[serde(default)]
    pub build: Option<StageRecord>,
    /// How many build records were made; the next idempotency key is `build-<n+1>`.
    #[serde(default)]
    pub build_attempts: u32,
    #[serde(default)]
    pub archive: Option<Archive>,
    #[serde(default)]
    pub failure: Option<Failure>,
}

/// What `jbb build --chain` was asked for.
pub struct NewChain<'a> {
    pub project_dir: &'a Path,
    pub export_profile: &'a str,
    pub build_profile: &'a str,
    pub project_id: &'a str,
    pub manifest_yaml: &'a str,
    pub deploy_target: Target,
    pub version: Option<&'a str>,
    pub build_number: Option<BuildNumberSpec>,
    pub keep_export: bool,
}

/// A packed project on disk (the caller owns the temporary file; it is copied into the chain directory).
pub struct Packed<'a> {
    pub path: &'a Path,
    pub sha256: &'a str,
    pub size: u64,
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    write_atomic_via(path, data, std::fs::File::sync_all)
}

/// `write_atomic` with the durability step named, so that a test can see it happens before the rename.
fn write_atomic_via(
    path: &Path,
    data: &[u8],
    make_durable: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.part");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(data)?;
    // The bytes must be on disk before the rename makes them the state: a crash must leave the old or the new
    // state, never an empty or half-written file under the real name.
    if let Err(e) = make_durable(&file) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(file);
    std::fs::rename(&tmp, path)
}

fn io_error(what: &str, e: &std::io::Error) -> CliError {
    CliError::new(exit::UPLOAD_FAILED, format!("{what}: {e}"))
}

const LOCK_FILE: &str = "chain.lock";

/// Exclusive hold on one chain directory, kept for as long as a process drives (or edits) the chain. It is an
/// advisory lock on `chain.lock`, so a crash releases it and a stale file blocks nobody. A second `jbb` on the
/// same chain would otherwise delete the first one's partial download and race it on `chain.json`.
#[derive(Debug)]
pub struct ChainLock {
    _file: std::fs::File,
}

impl ChainLock {
    /// Takes the lock, or fails with exit 2 saying another run holds it.
    pub fn acquire(dir: &Path) -> CliResult<Self> {
        let busy = || {
            CliError::invalid(format!(
                "chain {} is being used by another jbb process; wait for it to finish or stop it \
                 (it holds {})",
                dir.file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                dir.join(LOCK_FILE).display()
            ))
        };
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK_FILE))
            .map_err(|e| io_error("cannot open the chain lock", &e))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy()),
            Err(std::fs::TryLockError::Error(e)) => Err(io_error("cannot lock the chain", &e)),
        }
    }
}

/// How much room a copy needs: what is free on the disk (`None`: unknown, the copy is attempted) and what must
/// remain afterwards.
pub struct SpaceCheck<'a> {
    pub free: &'a dyn Fn(&Path) -> Option<u64>,
    pub headroom: u64,
}

impl SpaceCheck<'_> {
    /// Refuses (exit 6) when copying `bytes` into `dir` would leave less than the headroom. `replaced` is the size
    /// of a file the copy overwrites, which is given back.
    fn ensure_room(&self, dir: &Path, bytes: u64, replaced: u64, what: &str) -> CliResult<()> {
        let needed = bytes.saturating_sub(replaced).saturating_add(self.headroom);
        if let Some(free) = (self.free)(dir)
            && free < needed
        {
            return Err(io_error(
                what,
                &std::io::Error::other(format!(
                    "not enough free disk space: {} MiB free, {} MiB needed ({} MiB copy + {} MiB headroom)",
                    free >> 20,
                    needed >> 20,
                    bytes.saturating_sub(replaced) >> 20,
                    self.headroom >> 20
                )),
            ));
        }
        Ok(())
    }
}

/// The disk of this machine.
fn real_space() -> (FreeSpace, u64) {
    (
        Box::new(jbb_core::disk::free_space),
        jbb_client::outbox::Limits::from_env().disk_headroom_bytes,
    )
}

/// Extraction limits the Mac applies to the chain's snapshot (the real export measured 0.5 GiB and 3 000 files),
/// lower than its generic 16 GiB / 500 000 files. The worker clamps them to its own maximum.
pub const STAGE2_MAX_BYTES: u64 = 4 << 30;
pub const STAGE2_MAX_FILES: u64 = 100_000;

/// The adapter options of stage 2. A worker from before `targets` was advertised (an empty list) rejects any
/// adapter option of the Unity adapter, so it gets none and keeps its own, looser limits.
fn stage2_options(info: &WorkerInfo) -> Option<serde_json::Value> {
    if info.targets.is_empty() {
        return None;
    }
    Some(serde_json::json!({
        "snapshotLimits": { "maxFiles": STAGE2_MAX_FILES, "maxBytes": STAGE2_MAX_BYTES }
    }))
}

fn export_key(id: &str, attempt: u32) -> String {
    format!("chain-{id}-export-{attempt}")
}

fn build_key(id: &str, attempt: u32) -> String {
    format!("chain-{id}-build-{attempt}")
}

impl ChainState {
    /// Records a new chain: copies the packed project into `<root>/<id>/` and writes `chain.json` (phase `planned`).
    pub fn create(root: &Path, new: &NewChain<'_>, packed: &Packed<'_>) -> CliResult<(Self, PathBuf)> {
        let (free, headroom) = real_space();
        Self::create_checked(root, new, packed, &SpaceCheck { free: &*free, headroom })
    }

    /// [`Self::create`] after checking that the kept copy of the packed project fits on the disk.
    pub fn create_checked(
        root: &Path,
        new: &NewChain<'_>,
        packed: &Packed<'_>,
        space: &SpaceCheck<'_>,
    ) -> CliResult<(Self, PathBuf)> {
        let id = uuid::Uuid::new_v4().to_string();
        let dir = root.join(&id);
        std::fs::create_dir_all(&dir).map_err(|e| io_error("cannot create the chain directory", &e))?;
        if let Err(e) = space.ensure_room(&dir, packed.size, 0, "cannot keep the packed project") {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        let state = Self {
            version: STATE_VERSION,
            id: id.clone(),
            project_dir: new.project_dir.to_path_buf(),
            export_profile: new.export_profile.to_string(),
            build_profile: new.build_profile.to_string(),
            project_id: new.project_id.to_string(),
            manifest_yaml: new.manifest_yaml.to_string(),
            deploy_target: new.deploy_target,
            version_override: new.version.map(str::to_string),
            build_number: new.build_number,
            keep_export: new.keep_export,
            phase: Phase::Planned,
            export: Self::export_record(&id, 1, new, packed),
            build: None,
            build_attempts: 0,
            archive: None,
            failure: None,
        };
        let result = std::fs::copy(packed.path, dir.join(EXPORT_SOURCE))
            .map_err(|e| io_error("cannot keep the packed project", &e))
            .and_then(|_| state.save(&dir));
        if let Err(e) = result {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        Ok((state, dir))
    }

    fn export_record(id: &str, attempt: u32, new: &NewChain<'_>, packed: &Packed<'_>) -> StageRecord {
        StageRecord {
            attempt,
            key: export_key(id, attempt),
            // Stage 1 never gets a build number: the Mac reserves it when stage 2 is created.
            request: CreateJobRequest {
                project_id: new.project_id.to_string(),
                target: Target::ExportIos,
                version: new.version.map(str::to_string),
                build_number: None,
                snapshot_sha256: Some(packed.sha256.to_string()),
                adapter_options: None,
            },
            snapshot: Some(SnapshotRef {
                file: EXPORT_SOURCE.into(),
                sha256: packed.sha256.to_string(),
                size: packed.size,
            }),
            job_id: None,
            last_seq: 0,
        }
    }

    pub fn load(dir: &Path) -> CliResult<Self> {
        let raw = std::fs::read_to_string(dir.join(STATE_FILE))
            .map_err(|e| CliError::invalid(format!("cannot read the chain state in {}: {e}", dir.display())))?;
        let state: Self = serde_json::from_str(&raw)
            .map_err(|e| CliError::invalid(format!("the chain state in {} is damaged: {e}", dir.display())))?;
        if state.version != STATE_VERSION {
            return Err(CliError::invalid(format!(
                "the chain in {} was written by another version of jbb (state version {})",
                dir.display(),
                state.version
            )));
        }
        Ok(state)
    }

    pub fn save(&self, dir: &Path) -> CliResult<()> {
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| CliError::new(exit::FAILURE, format!("cannot encode the chain state: {e}")))?;
        write_atomic(&dir.join(STATE_FILE), &data).map_err(|e| io_error("cannot write the chain state", &e))
    }

    pub fn id8(&self) -> &str {
        self.id.get(..8).unwrap_or(&self.id)
    }

    /// Records that stage 1 was handed to the offline queue instead of the worker.
    pub fn mark_queued(&mut self, dir: &Path) -> CliResult<()> {
        self.phase = Phase::PlannedQueued;
        self.save(dir)
    }

    /// Starts `stage` again after it failed or was cancelled, with a fresh idempotency key. For `export` the caller
    /// has packed the project again; for `build` the verified export on disk is reused (no Unity run).
    pub fn begin_retry(&mut self, stage: Stage, packed: Option<&Packed<'_>>, dir: &Path) -> CliResult<()> {
        let (free, headroom) = real_space();
        self.begin_retry_checked(stage, packed, dir, &SpaceCheck { free: &*free, headroom })
    }

    /// [`Self::begin_retry`] with the disk check made against `space`.
    pub fn begin_retry_checked(
        &mut self,
        stage: Stage,
        packed: Option<&Packed<'_>>,
        dir: &Path,
        space: &SpaceCheck<'_>,
    ) -> CliResult<()> {
        if self.phase == Phase::CancelUnconfirmed {
            return Err(CliError::invalid(format!(
                "chain {}: the cancel request for the {} stage was not confirmed, so its job may still be running on the \
                 worker; nothing is started next to it. Run `jbb build --chain --resume {}` to ask the worker again",
                self.id8(),
                self.failure.as_ref().map_or("last", |f| f.stage.as_str()),
                self.id
            )));
        }
        if !matches!(self.phase, Phase::Failed | Phase::Cancelled) {
            return Err(CliError::invalid(format!(
                "chain {} is not failed or cancelled: there is nothing to retry (`jbb build --chain --resume {}` continues it)",
                self.id8(),
                self.id
            )));
        }
        if let Some(f) = self.failure.as_ref().filter(|f| f.job_kept) {
            // A new build job would get a new build number next to a job that may already be at Apple.
            return Err(CliError::invalid(format!(
                "chain {}: the {} stage's job is still on its worker and must be continued there, not replaced: {}",
                self.id8(),
                f.stage,
                f.message
            )));
        }
        match stage {
            Stage::Export => {
                let packed = packed.ok_or_else(|| {
                    CliError::new(exit::FAILURE, "retrying the export needs the project packed again")
                })?;
                let replaced = std::fs::metadata(dir.join(EXPORT_SOURCE)).map_or(0, |m| m.len());
                space.ensure_room(dir, packed.size, replaced, "cannot keep the packed project")?;
                std::fs::copy(packed.path, dir.join(EXPORT_SOURCE))
                    .map_err(|e| io_error("cannot keep the packed project", &e))?;
                let new = NewChain {
                    project_dir: &self.project_dir,
                    export_profile: &self.export_profile,
                    build_profile: &self.build_profile,
                    project_id: &self.project_id,
                    manifest_yaml: &self.manifest_yaml,
                    deploy_target: self.deploy_target,
                    version: self.version_override.as_deref(),
                    build_number: self.build_number,
                    keep_export: self.keep_export,
                };
                self.export = Self::export_record(&self.id, self.export.attempt + 1, &new, packed);
                // Everything downstream belonged to the old export.
                self.build = None;
                self.archive = None;
                let _ = std::fs::remove_file(dir.join(ARCHIVE_NAME));
                self.phase = Phase::Planned;
            }
            Stage::Build => {
                if self.archive.is_none() || !dir.join(ARCHIVE_NAME).is_file() {
                    return Err(CliError::invalid(
                        "no verified export is kept for this chain; use --retry-stage export",
                    ));
                }
                // A new build record is made from the archive when the stage starts.
                self.build = None;
                self.phase = Phase::Downloaded;
            }
        }
        self.failure = None;
        self.save(dir)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The worker API the engine needs.
// ---------------------------------------------------------------------------------------------------------------

#[allow(async_fn_in_trait)]
pub trait ChainApi {
    async fn worker(&self) -> ClientResult<WorkerInfo>;
    async fn register_project(&self, yaml: &str) -> ClientResult<()>;
    async fn create_job(&self, key: &str, req: &CreateJobRequest) -> ClientResult<JobView>;
    async fn upload_snapshot(&self, id: JobId, file: &Path, sha256: &str, size: u64) -> ClientResult<()>;
    async fn commit_job(&self, id: JobId, sha256: Option<&str>) -> ClientResult<JobView>;
    async fn job(&self, id: JobId) -> ClientResult<JobView>;
    /// Follows the job to its end, calling `on_event` for every event after `after`.
    async fn follow(&self, id: JobId, after: u64, on_event: &mut dyn FnMut(&EventView)) -> ClientResult<JobView>;
    async fn cancel(&self, id: JobId) -> ClientResult<JobView>;
    async fn artifacts(&self, id: JobId) -> ClientResult<Vec<ArtifactView>>;
    /// Downloads and verifies (size, SHA-256); on failure nothing is left at `dest`.
    async fn download(&self, artifact: &ArtifactView, dest: &Path) -> ClientResult<()>;
}

impl ChainApi for ApiClient {
    async fn worker(&self) -> ClientResult<WorkerInfo> {
        ApiClient::worker(self).await
    }
    async fn register_project(&self, yaml: &str) -> ClientResult<()> {
        ApiClient::register_project(self, yaml).await.map(|_| ())
    }
    async fn create_job(&self, key: &str, req: &CreateJobRequest) -> ClientResult<JobView> {
        ApiClient::create_job(self, key, req).await.map(|(job, _)| job)
    }
    async fn upload_snapshot(&self, id: JobId, file: &Path, sha256: &str, size: u64) -> ClientResult<()> {
        ApiClient::upload_snapshot(self, id, file, sha256, size)
            .await
            .map(|_| ())
    }
    async fn commit_job(&self, id: JobId, sha256: Option<&str>) -> ClientResult<JobView> {
        ApiClient::commit_job(self, id, sha256).await
    }
    async fn job(&self, id: JobId) -> ClientResult<JobView> {
        ApiClient::job(self, id).await
    }
    async fn follow(&self, id: JobId, after: u64, on_event: &mut dyn FnMut(&EventView)) -> ClientResult<JobView> {
        self.follow_stream(id, after, Duration::from_millis(500), on_event)
            .await
    }
    async fn cancel(&self, id: JobId) -> ClientResult<JobView> {
        ApiClient::cancel(self, id).await
    }
    async fn artifacts(&self, id: JobId) -> ClientResult<Vec<ArtifactView>> {
        ApiClient::artifacts(self, id).await.map(|l| l.artifacts)
    }
    async fn download(&self, artifact: &ArtifactView, dest: &Path) -> ClientResult<()> {
        self.download_artifact(artifact, dest).await
    }
}

type FreeSpace = Box<dyn Fn(&Path) -> Option<u64>>;

/// The person's wish to stop (Ctrl-C), shared by every phase of one drive. It is a flag plus a wake-up, not a
/// future that only the follow loop awaits: an interrupt that arrives while a download, a verification or an
/// upload runs is kept, and the drive stops at its next check or even inside the transfer.
#[derive(Clone)]
pub struct Interrupt {
    tx: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
}

impl Default for Interrupt {
    fn default() -> Self {
        Self::new()
    }
}

impl Interrupt {
    pub fn new() -> Self {
        Self {
            tx: std::sync::Arc::new(tokio::sync::watch::channel(false).0),
        }
    }

    /// Records the interrupt; every current and later `wait` returns.
    pub fn trigger(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_set(&self) -> bool {
        *self.tx.borrow()
    }

    /// Resolves when the interrupt is (or already was) set.
    pub async fn wait(&self) {
        let mut rx = self.tx.subscribe();
        let _ = rx.wait_for(|set| *set).await;
    }

    /// Ctrl-C sets it for the rest of the process. A second Ctrl-C leaves at once with the cancelled exit code
    /// (what was stored stays valid: the chain continues with `--resume`).
    pub fn from_ctrl_c() -> Self {
        let this = Self::new();
        let task = this.clone();
        tokio::spawn(async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                if task.is_set() {
                    eprintln!("Interrupted again; leaving now. The chain is saved; continue with --resume.");
                    std::process::exit(i32::from(exit::CANCELLED));
                }
                task.trigger();
            }
        });
        this
    }
}

/// Everything about the machine and the terminal that tests replace.
pub struct Env {
    /// One progress line (stderr).
    pub log: Box<dyn Fn(&str)>,
    pub free_space: FreeSpace,
    /// Free space that must remain after the download.
    pub headroom: u64,
    /// Set when the person interrupts (Ctrl-C); checked between phases and inside transfers and follows.
    pub interrupt: Interrupt,
    /// Stop after stage 1 is submitted.
    pub detach: bool,
}

impl Env {
    /// Must be called inside the runtime: it starts the Ctrl-C listener for the whole drive.
    pub fn real(detach: bool) -> Self {
        Self {
            log: Box::new(|m| eprintln!("{m}")),
            free_space: Box::new(jbb_core::disk::free_space),
            headroom: jbb_client::outbox::Limits::from_env().disk_headroom_bytes,
            interrupt: Interrupt::from_ctrl_c(),
            detach,
        }
    }
}

/// Where a drive ended.
#[derive(Debug)]
pub struct Outcome {
    pub exit: u8,
    pub detached: bool,
    pub message: Option<String>,
}

/// `[chain 1a2b3c4d 1/2 export]`
fn prefix(state: &ChainState, stage: Stage) -> String {
    format!("[chain {} {}/2 {}]", state.id8(), stage.number(), stage)
}

/// Maps a client error to the chain's exit codes: a corrupted download or a local disk problem is 6.
fn stage_error(stage: Stage, e: ClientError) -> CliError {
    let local = matches!(e, ClientError::Integrity(_) | ClientError::Io(_));
    let mut err = CliError::from(e);
    if local {
        err.code = exit::UPLOAD_FAILED;
    }
    err.message = format!("{stage} stage: {}", err.message);
    err
}

fn stage_refusal(stage: Stage, message: impl Into<String>) -> CliError {
    CliError::new(exit::PREFLIGHT_FAILED, format!("{stage} stage: {}", message.into()))
}

fn local_problem(stage: Stage, message: impl Into<String>) -> CliError {
    CliError::new(exit::UPLOAD_FAILED, format!("{stage} stage: {}", message.into()))
}

async fn sha256_file(path: PathBuf) -> std::io::Result<String> {
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()))
    })
    .await
    .map_err(std::io::Error::other)?
}

pub struct Engine<'a, A: ChainApi> {
    pub dir: PathBuf,
    pub state: ChainState,
    export: &'a A,
    build: &'a A,
    env: &'a Env,
    /// Held while the chain is driven; taken by [`Engine::drive`] when the caller did not bring one.
    lock: Option<ChainLock>,
}

enum Followed {
    Finished(Box<ClientResult<JobView>>),
    Interrupted,
}

/// The error that unwinds a drive when the person interrupted between phases or inside a transfer.
const INTERRUPTED: &str = "interrupted by the person running the chain";

fn interrupted() -> CliError {
    CliError::new(exit::CANCELLED, INTERRUPTED)
}

fn is_interrupted(e: &CliError) -> bool {
    e.code == exit::CANCELLED && e.message == INTERRUPTED
}

impl<'a, A: ChainApi> Engine<'a, A> {
    pub fn new(dir: PathBuf, state: ChainState, export: &'a A, build: &'a A, env: &'a Env) -> Self {
        Self {
            dir,
            state,
            export,
            build,
            env,
            lock: None,
        }
    }

    /// Hands over the lock the caller took before it read or changed the stored state.
    pub fn with_lock(mut self, lock: ChainLock) -> Self {
        self.lock = Some(lock);
        self
    }

    fn check_interrupt(&self) -> CliResult<()> {
        if self.env.interrupt.is_set() {
            Err(interrupted())
        } else {
            Ok(())
        }
    }

    /// Runs `fut` unless the person interrupts first; the abandoned future is dropped.
    async fn unless_interrupted<T>(&self, fut: impl Future<Output = T>) -> CliResult<T> {
        tokio::select! {
            biased;
            () = self.env.interrupt.wait() => Err(interrupted()),
            r = fut => Ok(r),
        }
    }

    fn api(&self, stage: Stage) -> &'a A {
        match stage {
            Stage::Export => self.export,
            Stage::Build => self.build,
        }
    }

    fn record(&self, stage: Stage) -> Option<&StageRecord> {
        match stage {
            Stage::Export => Some(&self.state.export),
            Stage::Build => self.state.build.as_ref(),
        }
    }

    fn record_mut(&mut self, stage: Stage) -> Option<&mut StageRecord> {
        match stage {
            Stage::Export => Some(&mut self.state.export),
            Stage::Build => self.state.build.as_mut(),
        }
    }

    fn say(&self, stage: Stage, message: &str) {
        (self.env.log)(&format!("{} {message}", prefix(&self.state, stage)));
    }

    fn save(&self) -> CliResult<()> {
        self.state.save(&self.dir)
    }

    fn summary(&self, exit: u8, message: Option<String>) -> Outcome {
        Outcome {
            exit,
            detached: false,
            message,
        }
    }

    /// Deletes partial downloads left by a crash.
    fn sweep_parts(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().ends_with(".part") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// Runs the chain from its stored phase until it ends, needs a person, or (with `detach`) stage 1 is submitted.
    /// An `Err` leaves the stored phase where it was: `--resume` continues from there. An interrupt (Ctrl-C) at any
    /// point, between phases or inside a transfer, ends the drive with exit 8.
    pub async fn drive(&mut self) -> CliResult<Outcome> {
        if self.lock.is_none() {
            self.lock = Some(ChainLock::acquire(&self.dir)?);
        }
        self.sweep_parts();
        match self.drive_phases().await {
            Err(e) if is_interrupted(&e) => {
                // A transfer that was dropped half way leaves its partial file.
                self.sweep_parts();
                let phase = self.state.phase;
                self.say(
                    self.stage_of(phase),
                    &format!("interrupted; the chain is saved ({phase:?}); `--resume` continues it"),
                );
                Ok(Outcome {
                    exit: exit::CANCELLED,
                    detached: false,
                    message: Some(format!("{INTERRUPTED}; the chain is saved and `--resume` continues it")),
                })
            }
            other => other,
        }
    }

    /// The stage a phase belongs to, for progress lines.
    fn stage_of(&self, phase: Phase) -> Stage {
        match phase {
            Phase::BuildSubmitted | Phase::Downloaded | Phase::Done => Stage::Build,
            Phase::CancelUnconfirmed | Phase::Failed | Phase::Cancelled => {
                self.state.failure.as_ref().map_or(Stage::Export, |f| f.stage)
            }
            _ => Stage::Export,
        }
    }

    async fn drive_phases(&mut self) -> CliResult<Outcome> {
        loop {
            if self.env.interrupt.is_set() {
                // A job that is running is cancelled (that is what the person asked for); in any other phase
                // nothing runs on a worker and the stored phase is simply kept.
                match self.state.phase {
                    Phase::ExportSubmitted => return self.interrupt_stage(Stage::Export).await,
                    Phase::BuildSubmitted => return self.interrupt_stage(Stage::Build).await,
                    _ => {}
                }
                if !self.state.phase.is_final() {
                    return Err(interrupted());
                }
            }
            match self.state.phase {
                Phase::Planned => self.submit(Stage::Export).await?,
                Phase::PlannedQueued => {
                    return Ok(Outcome {
                        exit: exit::SUCCESS,
                        detached: false,
                        message: Some(format!(
                            "stage 1 is waiting in the offline queue for `{}`; send it with `jbb --profile {} queue flush`",
                            self.state.export_profile, self.state.export_profile
                        )),
                    });
                }
                Phase::ExportSubmitted => {
                    if self.env.detach {
                        return Ok(Outcome {
                            exit: exit::SUCCESS,
                            detached: true,
                            message: None,
                        });
                    }
                    if let Some(done) = self.follow(Stage::Export).await? {
                        return Ok(done);
                    }
                }
                Phase::ExportDone => self.download().await?,
                Phase::Downloaded => self.submit(Stage::Build).await?,
                Phase::BuildSubmitted => {
                    if let Some(done) = self.follow(Stage::Build).await? {
                        return Ok(done);
                    }
                }
                Phase::CancelUnconfirmed => {
                    if let Some(done) = self.recheck_cancel().await? {
                        return Ok(done);
                    }
                }
                Phase::Failed if self.state.failure.as_ref().is_some_and(|f| f.job_kept) => {
                    // The Mac's own `jbb resume`/`retry` may have moved the job on since: look before reporting.
                    if let Some(done) = self.recheck_kept_job().await? {
                        return Ok(done);
                    }
                }
                Phase::Done => return Ok(self.summary(exit::SUCCESS, None)),
                Phase::Failed | Phase::Cancelled => {
                    let failure = self.state.failure.clone();
                    return Ok(self.summary(
                        failure.as_ref().map_or(exit::FAILURE, |f| f.exit),
                        failure.map(|f| f.message),
                    ));
                }
            }
        }
    }

    /// A failed stage whose job is still on its worker (`job_kept`): if that job left `upload_uncertain` or
    /// `interrupted` (the person continued it on the Mac), the chain follows it again. `None` continues the drive.
    async fn recheck_kept_job(&mut self) -> CliResult<Option<Outcome>> {
        let stage = self.state.failure.as_ref().map_or(Stage::Build, |f| f.stage);
        let Some(id) = self.record(stage).and_then(|r| r.job_id) else {
            return Err(CliError::new(exit::FAILURE, "internal: no job to look at"));
        };
        let job = self.api(stage).job(id).await.map_err(|e| stage_error(stage, e))?;
        if matches!(job.state, JobState::UploadUncertain | JobState::Interrupted) {
            let failure = self.state.failure.clone();
            return Ok(Some(self.summary(
                failure.as_ref().map_or(exit::FAILURE, |f| f.exit),
                failure.map(|f| f.message),
            )));
        }
        self.state.failure = None;
        self.state.phase = match stage {
            Stage::Export => Phase::ExportSubmitted,
            Stage::Build => Phase::BuildSubmitted,
        };
        self.save()?;
        Ok(None)
    }

    /// The person interrupted while `stage`'s job runs on its worker: ask the worker to cancel it, and record the
    /// chain as cancelled only when that is known to have worked.
    async fn interrupt_stage(&mut self, stage: Stage) -> CliResult<Outcome> {
        let Some(id) = self.record(stage).and_then(|r| r.job_id) else {
            return Err(CliError::new(exit::FAILURE, "internal: no job to cancel"));
        };
        self.say(stage, "interrupted; cancelling the job");
        let api = self.api(stage);
        let job = match api.cancel(id).await {
            Ok(job) => job,
            Err(cancel_error) => match api.job(id).await {
                // The worker could not be asked to cancel, but it answers: if the job is over, that is the result.
                Ok(job) if job.state.is_terminal() => job,
                _ => return self.cancel_unconfirmed(stage, id, &cancel_error.to_string()),
            },
        };
        match self.after_cancel(stage, &job)? {
            Some(done) => Ok(done),
            // The job finished before the cancel could stop it and the chain stands at its next phase.
            None => Err(interrupted()),
        }
    }

    /// Records that the cancel request did not get through; the job may still be running.
    fn cancel_unconfirmed(&mut self, stage: Stage, id: JobId, why: &str) -> CliResult<Outcome> {
        let message = format!(
            "{stage} stage: could not confirm that job {id} was cancelled ({}); it may still be running on the worker. \
             `jbb build --chain --resume {}` asks the worker again; nothing new is started until then",
            crate::printable(why),
            self.state.id
        );
        self.state.phase = Phase::CancelUnconfirmed;
        self.state.failure = Some(Failure {
            stage,
            exit: exit::CANCELLED,
            message: message.clone(),
            job_kept: false,
        });
        self.save()?;
        Ok(self.summary(exit::CANCELLED, Some(message)))
    }

    /// What follows once the cancel of `stage`'s job was accepted (`job` is its latest view): a job that ended some
    /// other way than cancelled keeps that result.
    fn after_cancel(&mut self, stage: Stage, job: &JobView) -> CliResult<Option<Outcome>> {
        if job.state.is_terminal() && job.state != JobState::Cancelled {
            return self.settle(stage, job);
        }
        let message = format!("{stage} stage: cancelled by the person running the chain");
        Ok(Some(self.finish(stage, Phase::Cancelled, exit::CANCELLED, message)?))
    }

    /// `CancelUnconfirmed`: asks the worker about the job again, and to cancel it if it still runs.
    async fn recheck_cancel(&mut self) -> CliResult<Option<Outcome>> {
        let stage = self.state.failure.as_ref().map_or(Stage::Export, |f| f.stage);
        let Some(id) = self.record(stage).and_then(|r| r.job_id) else {
            return Err(CliError::new(exit::FAILURE, "internal: no job to cancel"));
        };
        let api = self.api(stage);
        let mut job = api.job(id).await.map_err(|e| stage_error(stage, e))?;
        if !job.state.is_terminal() {
            self.say(stage, "the job is still running; asking the worker to cancel it");
            job = match api.cancel(id).await {
                Ok(job) => job,
                Err(e) => {
                    let mut err = stage_error(stage, e);
                    err.message.push_str("; the job may still be running on the worker");
                    return Err(err);
                }
            };
        }
        let done = self.after_cancel(stage, &job)?;
        if done.is_none() {
            // The job finished instead of being cancelled and the chain goes on from there.
            self.state.failure = None;
            self.save()?;
        }
        Ok(done)
    }

    /// Checks, before anything is uploaded, that the worker for `stage` can run what it will be given.
    async fn preflight(&self, stage: Stage) -> CliResult<()> {
        let api = self.api(stage);
        let info = api.worker().await.map_err(|e| stage_error(stage, e))?;
        let (target, framework, platform) = match stage {
            Stage::Export => (Target::ExportIos, Framework::Unity, Platform::Ios),
            Stage::Build => (self.state.deploy_target, Framework::Unity, Platform::Ios),
        };
        if let Some(msg) = target_refusal(target, framework, platform, &info) {
            return Err(stage_refusal(stage, msg));
        }
        if stage == Stage::Build {
            if target == Target::Testflight && !info.distribution {
                return Err(stage_refusal(
                    stage,
                    format!(
                        "worker `{}` has no TestFlight upload configured; use --deploy none or a worker that distributes",
                        info.name
                    ),
                ));
            }
            // The Mac runs binaries that came out of the export (il2cpp, bee_backend): never hand the build to a
            // worker that cannot be the iOS builder.
            if !info.effective_platforms().contains(&Platform::Ios) {
                return Err(stage_refusal(
                    stage,
                    format!("worker `{}` does not build for ios", info.name),
                ));
            }
        }
        Ok(())
    }

    /// Makes the job of `stage` exist on its worker with its snapshot committed. Safe to repeat after any failure.
    async fn submit(&mut self, stage: Stage) -> CliResult<()> {
        if stage == Stage::Build && self.state.build.is_none() {
            self.plan_build().await?;
        }
        let api = self.api(stage);
        let Some(rec) = self.record(stage).cloned() else {
            return Err(CliError::new(exit::FAILURE, "internal: no record for the stage"));
        };
        let job = match rec.job_id {
            Some(id) => {
                // Stored: ask for the job, never POST /jobs again.
                api.job(id).await.map_err(|e| stage_error(stage, e))?
            }
            None => {
                self.preflight(stage).await?;
                api.register_project(&self.state.manifest_yaml)
                    .await
                    .map_err(|e| stage_error(stage, e))?;
                self.say(stage, "creating the job");
                // The request and key are already on disk (write-ahead); a lost response is a replay.
                let job = api
                    .create_job(&rec.key, &rec.request)
                    .await
                    .map_err(|e| stage_error(stage, e))?;
                if let Some(r) = self.record_mut(stage) {
                    r.job_id = Some(job.id);
                }
                self.save()?;
                self.say(stage, &format!("job {}", job.id));
                job
            }
        };
        if job.state == JobState::Created {
            self.check_interrupt()?;
            self.upload_and_commit(stage, &rec, job.id).await?;
        }
        self.state.phase = match stage {
            Stage::Export => Phase::ExportSubmitted,
            Stage::Build => Phase::BuildSubmitted,
        };
        self.save()?;
        if stage == Stage::Export {
            let _ = std::fs::remove_file(self.dir.join(EXPORT_SOURCE));
        }
        Ok(())
    }

    async fn upload_and_commit(&mut self, stage: Stage, rec: &StageRecord, id: JobId) -> CliResult<()> {
        let api = self.api(stage);
        if let Some(snap) = &rec.snapshot {
            let path = self.dir.join(&snap.file);
            if !path.is_file() {
                return Err(local_problem(
                    stage,
                    format!(
                        "the kept snapshot {} is gone; start the stage again with --retry-stage {stage}",
                        snap.file
                    ),
                ));
            }
            if stage == Stage::Build {
                self.verify_archive().await?;
            }
            self.say(stage, &format!("uploading the snapshot ({} MiB)", snap.size >> 20));
            // The upload can take minutes: an interrupt stops it (the job stays created and a resume sends it again).
            if let Err(e) = self
                .unless_interrupted(api.upload_snapshot(id, &path, &snap.sha256, snap.size))
                .await?
            {
                // Another sender may have committed it meanwhile: that is a delivery, not a failure.
                if e.api_code() == Some("invalid_transition") {
                    let now = api.job(id).await.map_err(|e| stage_error(stage, e))?;
                    if now.state != JobState::Created {
                        return Ok(());
                    }
                }
                return Err(stage_error(stage, e));
            }
        }
        api.commit_job(id, rec.snapshot.as_ref().map(|s| s.sha256.as_str()))
            .await
            .map_err(|e| stage_error(stage, e))?;
        Ok(())
    }

    /// Records the build job (write-ahead) from the verified archive: its SHA-256 is the snapshot digest.
    async fn plan_build(&mut self) -> CliResult<()> {
        let Some(archive) = self.state.archive.clone() else {
            return Err(local_problem(
                Stage::Build,
                "no verified export on disk; use --retry-stage export",
            ));
        };
        self.verify_archive().await?;
        // Whether this Mac understands the limits option is read from its capabilities before the request is
        // written; the request is then replayed unchanged.
        let info = self
            .api(Stage::Build)
            .worker()
            .await
            .map_err(|e| stage_error(Stage::Build, e))?;
        self.state.build_attempts += 1;
        let attempt = self.state.build_attempts;
        self.state.build = Some(StageRecord {
            attempt,
            key: build_key(&self.state.id, attempt),
            request: CreateJobRequest {
                project_id: self.state.project_id.clone(),
                target: self.state.deploy_target,
                version: self.state.version_override.clone(),
                build_number: self.state.build_number,
                snapshot_sha256: Some(archive.sha256.clone()),
                adapter_options: stage2_options(&info),
            },
            snapshot: Some(SnapshotRef {
                file: ARCHIVE_NAME.into(),
                sha256: archive.sha256,
                size: archive.size,
            }),
            job_id: None,
            last_seq: 0,
        });
        self.save()
    }

    /// The archive on disk must still be the verified one. If not, it is dropped and the download repeated.
    async fn verify_archive(&mut self) -> CliResult<()> {
        let Some(archive) = self.state.archive.clone() else {
            return Err(local_problem(
                Stage::Build,
                "no verified export on disk; use --retry-stage export",
            ));
        };
        let path = self.dir.join(ARCHIVE_NAME);
        let ok = match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.len() == archive.size => {
                // Hashing a multi-GB archive is long enough to be interrupted.
                matches!(self.unless_interrupted(sha256_file(path.clone())).await?, Ok(d) if d == archive.sha256)
            }
            _ => false,
        };
        if ok {
            return Ok(());
        }
        let _ = std::fs::remove_file(&path);
        self.state.archive = None;
        self.state.phase = Phase::ExportDone;
        self.save()?;
        Err(local_problem(
            Stage::Build,
            "the downloaded export on disk changed or is gone; resume to download it again",
        ))
    }

    /// Downloads the one `xcode-project` artifact of the finished export and verifies it.
    async fn download(&mut self) -> CliResult<()> {
        let stage = Stage::Export;
        let api = self.api(stage);
        let Some(id) = self.state.export.job_id else {
            return Err(CliError::new(exit::FAILURE, "internal: export done without a job id"));
        };
        let all = api.artifacts(id).await.map_err(|e| stage_error(stage, e))?;
        let mut kept: Vec<&ArtifactView> = all.iter().filter(|a| a.kind == ARTIFACT_KIND && !a.pruned).collect();
        let artifact = match kept.len() {
            1 => kept.remove(0),
            0 if all.iter().any(|a| a.kind == ARTIFACT_KIND && a.pruned) => {
                return Err(local_problem(
                    stage,
                    "the export was pruned from the worker before it was downloaded; run it again with --retry-stage export",
                ));
            }
            0 => {
                return Err(local_problem(
                    stage,
                    "the export job finished without an xcode-project artifact",
                ));
            }
            n => {
                return Err(local_problem(
                    stage,
                    format!("the export job has {n} xcode-project artifacts; expected exactly one"),
                ));
            }
        };
        if artifact.size == 0 || artifact.size > MAX_ARCHIVE_BYTES {
            return Err(local_problem(
                stage,
                format!("the export is {} bytes, outside what a chain accepts", artifact.size),
            ));
        }
        // A partial file or an archive a crash left (its state was never stored) is replaced by this download; its
        // space is free again before the room needed is judged.
        self.sweep_parts();
        let dest = self.dir.join(ARCHIVE_NAME);
        let _ = std::fs::remove_file(&dest);
        let needed = artifact.size.saturating_add(self.env.headroom);
        if let Some(free) = (self.env.free_space)(&self.dir)
            && free < needed
        {
            return Err(local_problem(
                stage,
                format!(
                    "not enough free disk space for the export: {} MiB free, {} MiB needed ({} MiB export + {} MiB headroom)",
                    free >> 20,
                    needed >> 20,
                    artifact.size >> 20,
                    self.env.headroom >> 20
                ),
            ));
        }
        self.check_interrupt()?;
        self.say(stage, &format!("downloading the export ({} MiB)", artifact.size >> 20));
        self.unless_interrupted(api.download(artifact, &dest))
            .await?
            .map_err(|e| stage_error(stage, e))?;
        self.state.archive = Some(Archive {
            artifact_id: artifact.id.clone(),
            name: artifact.name.clone(),
            sha256: artifact.sha256.clone(),
            size: artifact.size,
        });
        self.state.phase = Phase::Downloaded;
        self.save()?;
        self.say(stage, "export downloaded and verified");
        Ok(())
    }

    /// Follows the stage's job. `Some` ends the drive; `None` continues with the next phase.
    async fn follow(&mut self, stage: Stage) -> CliResult<Option<Outcome>> {
        let api = self.api(stage);
        let Some((id, after)) = self.record(stage).and_then(|r| r.job_id.map(|id| (id, r.last_seq))) else {
            return Err(CliError::new(exit::FAILURE, "internal: no job to follow"));
        };
        let cursor = Cell::new(after);
        let tag = prefix(&self.state, stage);
        let env = self.env;
        let followed = {
            let mut on_event = |e: &EventView| {
                cursor.set(cursor.get().max(e.seq));
                (env.log)(&format!("{tag} {}", format_event(e)));
            };
            tokio::select! {
                r = api.follow(id, after, &mut on_event) => Followed::Finished(Box::new(r)),
                () = env.interrupt.wait() => Followed::Interrupted,
            }
        };
        if let Some(rec) = self.record_mut(stage) {
            rec.last_seq = cursor.get();
        }
        self.save()?;
        match followed {
            Followed::Interrupted => Ok(Some(self.interrupt_stage(stage).await?)),
            Followed::Finished(result) => match *result {
                Err(e) => Err(stage_error(stage, e)),
                Ok(job) => self.settle(stage, &job),
            },
        }
    }

    /// Records how the stage's job ended.
    fn settle(&mut self, stage: Stage, job: &JobView) -> CliResult<Option<Outcome>> {
        let reason = job.error_message.as_deref().map(crate::printable).unwrap_or_default();
        match (stage, job.state) {
            (Stage::Export, JobState::Completed) => {
                self.state.phase = Phase::ExportDone;
                self.save()?;
                Ok(None)
            }
            (Stage::Build, JobState::Completed | JobState::TestflightReady) => {
                self.state.phase = Phase::Done;
                if !self.state.keep_export {
                    let _ = std::fs::remove_file(self.dir.join(ARCHIVE_NAME));
                }
                self.save()?;
                Ok(Some(self.summary(exit::SUCCESS, None)))
            }
            (Stage::Build, JobState::NeedsAction | JobState::AppleProcessing | JobState::Distributing) => {
                // Not a failure: the build job waits for a person or for Apple. Resume continues it.
                Ok(Some(self.summary(
                    exit::NEEDS_ACTION,
                    Some(format!(
                        "build stage: the job is {} on the Mac; continue it there with `jbb --profile {} resume {}`",
                        job.state, self.state.build_profile, job.id
                    )),
                )))
            }
            (Stage::Build, JobState::UploadUncertain | JobState::Interrupted) => {
                // The job (and its build number) is the Mac's; only the Mac's own commands move it on. A new build
                // job from the chain would take a new build number next to one that may already be at Apple.
                let profile = &self.state.build_profile;
                let how = if job.state == JobState::UploadUncertain {
                    format!(
                        "Apple may or may not have the build: continue it on the Mac with `jbb --profile {profile} resume {}` \
                         (add --reupload if Apple has no record of it)",
                        job.id
                    )
                } else {
                    format!(
                        "the Mac's agent stopped while it ran: put the same job back in the queue with \
                         `jbb --profile {profile} retry {}`",
                        job.id
                    )
                };
                let message = format!(
                    "build stage: job {} ended as {}{}; {how}, then `jbb build --chain --resume {}` finishes the chain. \
                     Do not start a new build: --retry-stage build is refused for this chain",
                    job.id,
                    job.state,
                    if reason.is_empty() {
                        String::new()
                    } else {
                        format!(": {reason}")
                    },
                    self.state.id
                );
                Ok(Some(self.finish_kept(stage, exit_for_job(job), message)?))
            }
            (_, JobState::Cancelled) => {
                let message = format!("{stage} stage: job {} was cancelled", job.id);
                Ok(Some(self.finish(stage, Phase::Cancelled, exit::CANCELLED, message)?))
            }
            (_, JobState::Failed | JobState::UploadUncertain | JobState::Interrupted) => {
                let code = exit_for_job(job);
                let message = format!(
                    "{stage} stage: job {} ended as {}{}",
                    job.id,
                    job.state,
                    if reason.is_empty() {
                        String::new()
                    } else {
                        format!(": {reason}")
                    }
                );
                Ok(Some(self.finish(stage, Phase::Failed, code, message)?))
            }
            (_, other) => Err(CliError::new(
                exit::FAILURE,
                format!("{stage} stage: job {} ended in the unexpected state {other}", job.id),
            )),
        }
    }

    fn finish(&mut self, stage: Stage, phase: Phase, code: u8, message: String) -> CliResult<Outcome> {
        self.record_failure(stage, phase, code, message, false)
    }

    /// A failure whose job stays on its worker: the chain refuses to start another job for the stage.
    fn finish_kept(&mut self, stage: Stage, code: u8, message: String) -> CliResult<Outcome> {
        self.record_failure(stage, Phase::Failed, code, message, true)
    }

    fn record_failure(
        &mut self,
        stage: Stage,
        phase: Phase,
        code: u8,
        message: String,
        job_kept: bool,
    ) -> CliResult<Outcome> {
        self.state.phase = phase;
        self.state.failure = Some(Failure {
            stage,
            exit: code,
            message: message.clone(),
            job_kept,
        });
        self.save()?;
        Ok(self.summary(code, Some(message)))
    }

    /// The machine-readable result: one object, also for a chain that failed.
    pub fn result_json(&self, outcome: &Outcome) -> serde_json::Value {
        let job = |profile: &str, rec: Option<&StageRecord>| {
            serde_json::json!({
                "profile": profile,
                "job_id": rec.and_then(|r| r.job_id),
                "attempt": rec.map(|r| r.attempt),
            })
        };
        serde_json::json!({
            "chain_id": self.state.id,
            "phase": self.state.phase,
            "exit": outcome.exit,
            "detached": outcome.detached,
            "failed_stage": self.state.failure.as_ref().map(|f| f.stage),
            "message": outcome.message,
            "export": job(&self.state.export_profile, Some(&self.state.export)),
            "build": job(&self.state.build_profile, self.state.build.as_ref()),
        })
    }
}

// ---------------------------------------------------------------------------------------------------------------
// `jbb chain list|show|remove`
// ---------------------------------------------------------------------------------------------------------------

/// Resolves a chain id given in full or as a unique prefix of at least 8 characters.
pub fn resolve(root: &Path, raw: &str) -> CliResult<PathBuf> {
    let raw = raw.trim();
    let hexish = raw
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-');
    if raw.len() < 8 || !hexish {
        return Err(CliError::invalid(format!(
            "`{raw}` is not a chain id (see `jbb chain list`)"
        )));
    }
    if valid_id(raw) {
        let dir = root.join(raw);
        return if dir.join(STATE_FILE).is_file() {
            Ok(dir)
        } else {
            Err(CliError::invalid(format!("no chain `{raw}` (see `jbb chain list`)")))
        };
    }
    let mut found: Vec<PathBuf> = ids(root)
        .into_iter()
        .filter(|i| i.starts_with(raw))
        .map(|i| root.join(i))
        .collect();
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(CliError::invalid(format!("no chain `{raw}` (see `jbb chain list`)"))),
        _ => Err(CliError::invalid(format!(
            "`{raw}` matches several chains; give more of the id"
        ))),
    }
}

fn ids(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| valid_id(n) && root.join(n).join(STATE_FILE).is_file())
        .collect();
    out.sort();
    out
}

/// All chains, oldest id first; a damaged one is skipped.
pub fn list(root: &Path) -> Vec<ChainState> {
    ids(root)
        .into_iter()
        .filter_map(|id| ChainState::load(&root.join(id)).ok())
        .collect()
}

/// A queued stage 1 was delivered (`jbb queue flush` or `watch`): records the job so `--resume` follows it.
/// Only the first stage is ever queued, so this never creates or starts the build job. `Ok(None)` when the chain
/// is gone (removed meanwhile) or already past the queue.
pub fn export_sent(root: &Path, chain_id: &str, job: JobId) -> CliResult<Option<ChainState>> {
    if !valid_id(chain_id) {
        return Ok(None);
    }
    let dir = root.join(chain_id);
    if !dir.join(STATE_FILE).is_file() {
        return Ok(None);
    }
    // A running `jbb build --chain` owns the state; a delivery note must not write under it.
    let _lock = ChainLock::acquire(&dir)?;
    let mut state = ChainState::load(&dir)?;
    if !matches!(state.phase, Phase::PlannedQueued | Phase::Planned) {
        return Ok(None);
    }
    state.export.job_id = Some(job);
    state.phase = Phase::ExportSubmitted;
    state.save(&dir)?;
    // The queue delivered the snapshot; the kept copy is not needed any more.
    let _ = std::fs::remove_file(dir.join(EXPORT_SOURCE));
    Ok(Some(state))
}

/// Deletes a chain (state and kept archive). Refuses one that is still running a job unless `force`.
pub fn remove(root: &Path, raw: &str, force: bool) -> CliResult<ChainState> {
    let dir = resolve(root, raw)?;
    // Even --force does not delete a chain under a process that is driving it.
    let lock = ChainLock::acquire(&dir)?;
    let state = ChainState::load(&dir)?;
    if !force
        && matches!(
            state.phase,
            Phase::ExportSubmitted | Phase::BuildSubmitted | Phase::CancelUnconfirmed
        )
    {
        return Err(CliError::invalid(format!(
            "chain {} still has a job in flight; finish it with --resume, or remove it with --force",
            state.id8()
        )));
    }
    drop(lock);
    std::fs::remove_dir_all(&dir).map_err(|e| io_error("cannot remove the chain", &e))?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};
    use std::rc::Rc;

    #[derive(Default)]
    struct MockState {
        calls: Vec<String>,
        jobs: HashMap<JobId, JobView>,
        by_key: HashMap<String, JobId>,
        created: Vec<(String, CreateJobRequest)>,
        create_calls: Vec<String>,
        uploads: Vec<(JobId, String)>,
        commits: u32,
        downloads: u32,
        cancelled: Vec<JobId>,
        follows: Vec<u64>,
        artifacts: Vec<ArtifactView>,
        /// Errors to hand out once per operation name, oldest first.
        fail: HashMap<&'static str, VecDeque<ClientError>>,
        /// `create_job` records the job on the "worker" and then loses the response.
        lose_create_response: bool,
        tamper: bool,
        hang: bool,
        hang_download: bool,
        /// When `cancel` fails, the job turns out to have ended in this state anyway.
        cancel_error_ends_job_as: Option<JobState>,
        hang_upload: bool,
        /// How a followed job ends.
        settle: Option<JobState>,
        payload: Vec<u8>,
    }

    struct Mock {
        info: WorkerInfo,
        st: RefCell<MockState>,
        /// Interrupts to raise when the named operation is called.
        trips: RefCell<HashMap<&'static str, Interrupt>>,
    }

    fn transport() -> ClientError {
        ClientError::Transport("connection reset".into())
    }

    fn info(name: &str, platforms: &[Platform], targets: &[Target], distribution: bool) -> WorkerInfo {
        WorkerInfo {
            name: name.into(),
            version: "0".into(),
            protocol_version: 1,
            adapters: vec![],
            frameworks: vec![],
            platforms: platforms.to_vec(),
            os: String::new(),
            snapshot_frameworks: vec![],
            distribution,
            targets: targets.to_vec(),
            queue: jbb_protocol::QueueStatus { queued: 0, active: 0 },
            disk_free_bytes: None,
            uptime_secs: 0,
            network_mode: None,
        }
    }

    fn artifact(job: JobId, kind: &str, payload: &[u8], pruned: bool) -> ArtifactView {
        ArtifactView {
            id: format!("a-{kind}-{pruned}"),
            job_id: job,
            kind: kind.into(),
            name: ARCHIVE_NAME.into(),
            sha256: hex::encode(Sha256::digest(payload)),
            size: payload.len() as u64,
            backup_state: String::new(),
            pruned,
        }
    }

    impl Mock {
        fn new(info: WorkerInfo) -> Self {
            Self {
                info,
                trips: RefCell::default(),
                st: RefCell::new(MockState {
                    settle: Some(JobState::Completed),
                    payload: b"the exported xcode project".to_vec(),
                    ..MockState::default()
                }),
            }
        }

        fn export() -> Self {
            Self::new(info(
                "windows",
                &[Platform::Android],
                &[Target::Build, Target::ExportIos],
                false,
            ))
        }

        fn mac() -> Self {
            Self::new(info(
                "mac",
                &[Platform::Ios],
                &[Target::Build, Target::Testflight],
                true,
            ))
        }

        fn fail_once(&self, op: &'static str, e: ClientError) {
            self.st.borrow_mut().fail.entry(op).or_default().push_back(e);
        }

        /// The person presses Ctrl-C while `op` runs.
        fn interrupt_during(&self, op: &'static str, interrupt: &Interrupt) {
            self.trips.borrow_mut().insert(op, interrupt.clone());
        }

        fn trip(&self, op: &str) {
            if let Some(i) = self.trips.borrow().get(op) {
                i.trigger();
            }
        }

        fn take_fail(&self, op: &'static str) -> Option<ClientError> {
            self.st.borrow_mut().fail.get_mut(op).and_then(VecDeque::pop_front)
        }

        fn count(&self, call: &str) -> usize {
            self.st.borrow().calls.iter().filter(|c| c.as_str() == call).count()
        }

        fn settle(&self, state: JobState) {
            self.st.borrow_mut().settle = Some(state);
        }
    }

    impl ChainApi for Mock {
        async fn worker(&self) -> ClientResult<WorkerInfo> {
            self.st.borrow_mut().calls.push("worker".into());
            if let Some(e) = self.take_fail("worker") {
                return Err(e);
            }
            Ok(self.info.clone())
        }
        async fn register_project(&self, _yaml: &str) -> ClientResult<()> {
            self.st.borrow_mut().calls.push("register".into());
            match self.take_fail("register") {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
        async fn create_job(&self, key: &str, req: &CreateJobRequest) -> ClientResult<JobView> {
            self.st.borrow_mut().calls.push("create".into());
            self.st.borrow_mut().create_calls.push(key.to_string());
            if let Some(e) = self.take_fail("create") {
                return Err(e);
            }
            let mut st = self.st.borrow_mut();
            let id = match st.by_key.get(key) {
                Some(id) => *id,
                None => {
                    let id = JobId::new();
                    st.by_key.insert(key.to_string(), id);
                    st.created.push((key.to_string(), req.clone()));
                    st.jobs.insert(id, job_view(id, req, JobState::Created));
                    id
                }
            };
            if st.lose_create_response {
                st.lose_create_response = false;
                return Err(transport());
            }
            Ok(st.jobs[&id].clone())
        }
        async fn upload_snapshot(&self, id: JobId, _file: &Path, sha256: &str, _size: u64) -> ClientResult<()> {
            self.st.borrow_mut().calls.push("upload".into());
            self.trip("upload");
            if self.st.borrow().hang_upload {
                std::future::pending::<()>().await;
            }
            if let Some(e) = self.take_fail("upload") {
                return Err(e);
            }
            self.st.borrow_mut().uploads.push((id, sha256.to_string()));
            Ok(())
        }
        async fn commit_job(&self, id: JobId, _sha: Option<&str>) -> ClientResult<JobView> {
            self.st.borrow_mut().calls.push("commit".into());
            if let Some(e) = self.take_fail("commit") {
                return Err(e);
            }
            let mut st = self.st.borrow_mut();
            st.commits += 1;
            let job = st.jobs.get_mut(&id).unwrap();
            job.state = JobState::Queued;
            Ok(job.clone())
        }
        async fn job(&self, id: JobId) -> ClientResult<JobView> {
            self.st.borrow_mut().calls.push("job".into());
            if let Some(e) = self.take_fail("job") {
                return Err(e);
            }
            Ok(self.st.borrow().jobs[&id].clone())
        }
        async fn follow(&self, id: JobId, after: u64, on_event: &mut dyn FnMut(&EventView)) -> ClientResult<JobView> {
            self.st.borrow_mut().calls.push("follow".into());
            self.st.borrow_mut().follows.push(after);
            self.trip("follow");
            if self.st.borrow().hang {
                std::future::pending::<()>().await;
            }
            for seq in after + 1..=after + 2 {
                on_event(&EventView {
                    job_id: id,
                    seq,
                    time: "2026-01-01T00:00:00Z".into(),
                    kind: "log".into(),
                    stage: "build".into(),
                    level: "info".into(),
                    message: format!("event {seq}"),
                });
            }
            if let Some(e) = self.take_fail("follow") {
                return Err(e);
            }
            let mut st = self.st.borrow_mut();
            let settle = st.settle.unwrap_or(JobState::Completed);
            let job = st.jobs.get_mut(&id).unwrap();
            job.state = settle;
            if settle == JobState::Failed {
                job.error_message = Some("boom".into());
            }
            Ok(job.clone())
        }
        async fn cancel(&self, id: JobId) -> ClientResult<JobView> {
            self.st.borrow_mut().calls.push("cancel".into());
            if let Some(e) = self.take_fail("cancel") {
                let mut st = self.st.borrow_mut();
                if let Some(state) = st.cancel_error_ends_job_as.take() {
                    st.jobs.get_mut(&id).unwrap().state = state;
                }
                return Err(e);
            }
            self.st.borrow_mut().cancelled.push(id);
            let mut st = self.st.borrow_mut();
            let job = st.jobs.get_mut(&id).unwrap();
            if !job.state.is_terminal() {
                job.state = JobState::Cancelled;
            }
            Ok(job.clone())
        }
        async fn artifacts(&self, id: JobId) -> ClientResult<Vec<ArtifactView>> {
            self.st.borrow_mut().calls.push("artifacts".into());
            self.trip("artifacts");
            if let Some(e) = self.take_fail("artifacts") {
                return Err(e);
            }
            let st = self.st.borrow();
            if st.artifacts.is_empty() {
                return Ok(vec![artifact(id, ARTIFACT_KIND, &st.payload, false)]);
            }
            Ok(st.artifacts.clone())
        }
        async fn download(&self, art: &ArtifactView, dest: &Path) -> ClientResult<()> {
            self.st.borrow_mut().calls.push("download".into());
            self.st.borrow_mut().downloads += 1;
            self.trip("download");
            if self.st.borrow().hang_download {
                // A transfer in progress: the client has written part of the file and is waiting for more.
                let mut part = dest.as_os_str().to_os_string();
                part.push(".part");
                std::fs::write(part, b"half")?;
                std::future::pending::<()>().await;
            }
            if self.st.borrow().tamper {
                // What ApiClient does: the partial file is removed and nothing appears at `dest`.
                return Err(ClientError::Integrity("SHA-256 mismatch".into()));
            }
            let data = self.st.borrow().payload.clone();
            assert_eq!(data.len() as u64, art.size);
            std::fs::write(dest, data)?;
            Ok(())
        }
    }

    fn job_view(id: JobId, req: &CreateJobRequest, state: JobState) -> JobView {
        JobView {
            id,
            project_id: req.project_id.clone(),
            state,
            target: req.target,
            version: req.version.clone().unwrap_or_else(|| "1.0.0".into()),
            build_number: match req.build_number {
                Some(BuildNumberSpec::Fixed(n)) => Some(n),
                _ => None,
            },
            cancel_requested: false,
            created_at: String::new(),
            queued_at: None,
            started_at: None,
            finished_at: None,
            error_code: None,
            error_message: None,
            last_event_seq: 0,
        }
    }

    struct Rig {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        dir: PathBuf,
        export: Mock,
        build: Mock,
        logs: Rc<RefCell<Vec<String>>>,
    }

    fn env(rig_logs: &Rc<RefCell<Vec<String>>>, free: Option<u64>, detach: bool, interrupt: Interrupt) -> Env {
        let logs = Rc::clone(rig_logs);
        Env {
            log: Box::new(move |m| logs.borrow_mut().push(m.to_string())),
            free_space: Box::new(move |_| free),
            headroom: 1024,
            interrupt,
            detach,
        }
    }

    fn rig_with(deploy: Target, build_number: Option<BuildNumberSpec>) -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("chains");
        let src = tmp.path().join("packed.tar.zst");
        std::fs::write(&src, b"packed unity project").unwrap();
        let (state, dir) = ChainState::create(
            &root,
            &NewChain {
                project_dir: tmp.path(),
                export_profile: "windows",
                build_profile: "mac",
                project_id: "unity-fixture",
                manifest_yaml: "schemaVersion: 1\n",
                deploy_target: deploy,
                version: Some("1.2.3"),
                build_number,
                keep_export: false,
            },
            &Packed {
                path: &src,
                sha256: &"a".repeat(64),
                size: 20,
            },
        )
        .unwrap();
        assert_eq!(state.phase, Phase::Planned);
        Rig {
            _tmp: tmp,
            root,
            dir,
            export: Mock::export(),
            build: Mock::mac(),
            logs: Rc::default(),
        }
    }

    fn rig() -> Rig {
        rig_with(Target::Build, None)
    }

    impl Rig {
        fn state(&self) -> ChainState {
            ChainState::load(&self.dir).unwrap()
        }

        /// One drive of the stored chain with the given environment.
        async fn drive_with(&self, env: &Env) -> CliResult<Outcome> {
            let mut engine = Engine::new(self.dir.clone(), self.state(), &self.export, &self.build, env);
            engine.drive().await
        }

        async fn drive(&self) -> CliResult<Outcome> {
            self.drive_with(&env(&self.logs, Some(u64::MAX), false, Interrupt::new()))
                .await
        }
    }

    #[tokio::test]
    async fn both_stages_run_and_stage_two_uploads_the_verified_export() {
        let r = rig_with(Target::Build, Some(BuildNumberSpec::Fixed(9)));
        let out = r.drive().await.unwrap();
        assert_eq!(out.exit, exit::SUCCESS);
        let s = r.state();
        assert_eq!(s.phase, Phase::Done);

        let export = r.export.st.borrow();
        let (key, req) = &export.created[0];
        assert!(key.starts_with("chain-") && key.ends_with("-export-1"), "{key}");
        assert_eq!(req.target, Target::ExportIos);
        // Stage 1 never gets a build number; the Mac reserves it when stage 2 is created.
        assert!(req.build_number.is_none());
        assert_eq!(req.version.as_deref(), Some("1.2.3"));

        let build = r.build.st.borrow();
        let (key, req) = &build.created[0];
        assert!(key.ends_with("-build-1"), "{key}");
        assert_eq!(req.target, Target::Build);
        assert_eq!(req.build_number, Some(BuildNumberSpec::Fixed(9)));
        let sha = hex::encode(Sha256::digest(&export.payload));
        assert_eq!(req.snapshot_sha256.as_deref(), Some(sha.as_str()));
        // The very bytes that were downloaded and verified are the snapshot of stage 2.
        assert_eq!(build.uploads[0].1, sha);
        assert_eq!(export.downloads, 1);
        // The archive is not kept unless asked for; the state is.
        assert!(!r.dir.join(ARCHIVE_NAME).exists());
        assert!(!r.dir.join(EXPORT_SOURCE).exists());
        let logs = r.logs.borrow().join("\n");
        assert!(logs.contains("1/2 export]") && logs.contains("2/2 build]"), "{logs}");
    }

    /// Stops a fresh chain at `phase` the way a crash or a failure would, and returns the rig.
    async fn stopped_at(phase: Phase) -> Rig {
        let r = rig();
        match phase {
            Phase::Planned => {}
            Phase::ExportSubmitted => {
                let out = r
                    .drive_with(&env(&r.logs, Some(u64::MAX), true, Interrupt::new()))
                    .await
                    .unwrap();
                assert!(out.detached);
            }
            Phase::ExportDone => {
                r.export.fail_once("artifacts", transport());
                assert_eq!(r.drive().await.err().unwrap().code, exit::WORKER_UNAVAILABLE);
            }
            Phase::Downloaded => {
                r.build.fail_once("register", transport());
                assert_eq!(r.drive().await.err().unwrap().code, exit::WORKER_UNAVAILABLE);
            }
            Phase::BuildSubmitted => {
                r.build.fail_once("follow", transport());
                assert_eq!(r.drive().await.err().unwrap().code, exit::WORKER_UNAVAILABLE);
            }
            _ => unreachable!(),
        }
        assert_eq!(r.state().phase, phase, "setup");
        r
    }

    #[tokio::test]
    async fn a_chain_resumes_from_every_stored_phase_without_repeating_a_job() {
        for phase in [
            Phase::Planned,
            Phase::ExportSubmitted,
            Phase::ExportDone,
            Phase::Downloaded,
            Phase::BuildSubmitted,
        ] {
            let r = stopped_at(phase).await;
            let out = r.drive().await.unwrap();
            assert_eq!(out.exit, exit::SUCCESS, "{phase:?}");
            assert_eq!(r.state().phase, Phase::Done, "{phase:?}");
            // Whatever the phase, each stage made exactly one job on its worker.
            assert_eq!(r.export.st.borrow().created.len(), 1, "{phase:?}");
            assert_eq!(r.build.st.borrow().created.len(), 1, "{phase:?}");
            assert_eq!(r.export.st.borrow().downloads, 1, "{phase:?}");
        }
    }

    #[tokio::test]
    async fn a_resume_uses_the_stored_job_id_and_never_posts_again() {
        let r = stopped_at(Phase::BuildSubmitted).await;
        let creates = r.build.count("create");
        assert_eq!(creates, 1);
        r.drive().await.unwrap();
        assert_eq!(
            r.build.count("create"),
            creates,
            "a stored job id is looked up, not created again"
        );
        assert_eq!(r.export.count("create"), 1);
    }

    #[tokio::test]
    async fn a_crash_between_the_post_and_storing_the_job_id_replays_the_same_key() {
        let r = rig();
        r.export.st.borrow_mut().lose_create_response = true;
        let err = r.drive().await.err().unwrap();
        assert_eq!(err.code, exit::WORKER_UNAVAILABLE);
        let s = r.state();
        assert_eq!(s.phase, Phase::Planned);
        assert!(s.export.job_id.is_none(), "the response never arrived");
        // The worker did create the job.
        assert_eq!(r.export.st.borrow().created.len(), 1);

        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        let export = r.export.st.borrow();
        assert_eq!(
            export.created.len(),
            1,
            "the replay found the job, it did not make a second one"
        );
        assert_eq!(export.create_calls.len(), 2);
        assert_eq!(export.create_calls[0], export.create_calls[1]);
    }

    #[tokio::test]
    async fn a_crash_after_the_job_id_but_before_the_commit_uploads_and_commits_it() {
        let r = rig();
        r.export.fail_once("upload", transport());
        assert!(r.drive().await.is_err());
        let s = r.state();
        assert_eq!(s.phase, Phase::Planned);
        assert!(s.export.job_id.is_some(), "the id was stored before the upload began");
        assert!(
            r.dir.join(EXPORT_SOURCE).exists(),
            "the packed project is kept for the replay"
        );

        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        assert_eq!(r.export.count("create"), 1, "no second POST");
        assert_eq!(r.export.st.borrow().commits, 1);
        assert_eq!(r.export.st.borrow().uploads.len(), 1);
    }

    #[tokio::test]
    async fn the_follow_cursor_is_stored_and_a_resume_continues_after_it() {
        let r = stopped_at(Phase::BuildSubmitted).await;
        assert_eq!(r.state().build.unwrap().last_seq, 2);
        r.drive().await.unwrap();
        assert_eq!(r.build.st.borrow().follows, vec![0, 2]);
    }

    #[tokio::test]
    async fn a_corrupted_download_exits_6_keeps_the_chain_and_a_retry_succeeds() {
        let r = rig();
        r.export.st.borrow_mut().tamper = true;
        // A partial file a crash left behind is swept.
        std::fs::write(r.dir.join("xcode-project.tar.zst.part"), b"half").unwrap();
        let err = r.drive().await.err().unwrap();
        assert_eq!(err.code, exit::UPLOAD_FAILED, "{}", err.message);
        assert!(err.message.contains("export stage"), "{}", err.message);
        let s = r.state();
        assert_eq!(
            s.phase,
            Phase::ExportDone,
            "the export job stays done; only the download is repeated"
        );
        assert!(s.archive.is_none());
        assert!(!r.dir.join(ARCHIVE_NAME).exists());
        assert!(!r.dir.join("xcode-project.tar.zst.part").exists());
        assert!(r.build.st.borrow().created.is_empty(), "nothing reached the Mac");

        r.export.st.borrow_mut().tamper = false;
        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        assert_eq!(r.export.count("create"), 1, "the export was not run again");
    }

    #[tokio::test]
    async fn an_archive_changed_on_disk_is_not_uploaded() {
        let r = stopped_at(Phase::Downloaded).await;
        std::fs::write(r.dir.join(ARCHIVE_NAME), b"the exported xcode projecT").unwrap();
        let err = r.drive().await.err().unwrap();
        assert_eq!(err.code, exit::UPLOAD_FAILED, "{}", err.message);
        assert!(r.build.st.borrow().uploads.is_empty());
        assert_eq!(r.state().phase, Phase::ExportDone);
        // The next resume downloads it again and the stored build request still matches.
        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        assert_eq!(r.build.st.borrow().created.len(), 1);
        assert_eq!(r.export.st.borrow().downloads, 2);
    }

    #[tokio::test]
    async fn too_little_disk_stops_before_the_download() {
        let r = rig();
        let low = env(&r.logs, Some(10), false, Interrupt::new());
        let err = r.drive_with(&low).await.err().unwrap();
        assert_eq!(err.code, exit::UPLOAD_FAILED);
        assert!(err.message.contains("free disk space"), "{}", err.message);
        assert_eq!(r.export.st.borrow().downloads, 0);
        assert_eq!(r.state().phase, Phase::ExportDone);
    }

    #[tokio::test]
    async fn exactly_one_unpruned_export_artifact_is_required() {
        let payload = b"x".to_vec();
        let job = JobId::new();
        let cases = [
            (vec![artifact(job, ARTIFACT_KIND, &payload, true)], "pruned"),
            (vec![], "xcode-project"),
            (vec![artifact(job, "ipa", &payload, false)], "xcode-project"),
            (
                vec![
                    artifact(job, ARTIFACT_KIND, &payload, false),
                    ArtifactView {
                        id: "second".into(),
                        ..artifact(job, ARTIFACT_KIND, &payload, false)
                    },
                ],
                "2 xcode-project",
            ),
        ];
        for (list, expect) in cases {
            let r = rig();
            r.export.st.borrow_mut().artifacts = list;
            // An empty list means "default" in the mock, so give it a sentinel of another kind there.
            if r.export.st.borrow().artifacts.is_empty() {
                r.export.st.borrow_mut().artifacts = vec![artifact(job, "log", &payload, false)];
            }
            let err = r.drive().await.err().unwrap();
            assert_eq!(err.code, exit::UPLOAD_FAILED, "{}", err.message);
            assert!(err.message.contains(expect), "{expect}: {}", err.message);
            assert_eq!(r.export.st.borrow().downloads, 0);
        }
    }

    #[tokio::test]
    async fn a_worker_that_cannot_export_is_refused_before_anything_is_created() {
        let mut r = rig();
        r.export = Mock::new(info("old", &[Platform::Android], &[], false));
        let err = r.drive().await.err().unwrap();
        assert_eq!(err.code, exit::PREFLIGHT_FAILED, "{}", err.message);
        assert!(err.message.contains("export-ios"), "{}", err.message);
        assert_eq!(r.export.count("create"), 0);
        assert_eq!(r.export.count("register"), 0);
        assert_eq!(r.state().phase, Phase::Planned);
    }

    #[tokio::test]
    async fn the_mac_must_build_ios_and_distribute_for_testflight() {
        // Not an iOS builder: refused, even though it lists the target.
        let mut r = rig();
        r.build = Mock::new(info("win", &[Platform::Android], &[Target::Build], false));
        let err = r.drive().await.err().unwrap();
        assert_eq!(err.code, exit::PREFLIGHT_FAILED, "{}", err.message);
        assert!(err.message.contains("build stage"), "{}", err.message);
        assert!(r.build.st.borrow().created.is_empty());
        // The export is done and kept, ready for another Mac.
        assert_eq!(r.state().phase, Phase::Downloaded);

        // A Mac without TestFlight upload.
        let mut r = rig_with(Target::Testflight, None);
        r.build = Mock::new(info("mac", &[Platform::Ios], &[Target::Build], false));
        let err = r.drive().await.err().unwrap();
        assert_eq!(err.code, exit::PREFLIGHT_FAILED, "{}", err.message);
        assert!(err.message.contains("TestFlight"), "{}", err.message);
        assert!(r.build.st.borrow().created.is_empty());
    }

    fn env_of(r: &Rig, interrupt: &Interrupt) -> Env {
        env(&r.logs, Some(u64::MAX), false, interrupt.clone())
    }

    #[tokio::test]
    async fn an_interrupt_cancels_the_running_job_and_exits_8() {
        let r = rig();
        let int = Interrupt::new();
        r.export.st.borrow_mut().hang = true;
        r.export.interrupt_during("follow", &int);
        let out = r.drive_with(&env_of(&r, &int)).await.unwrap();
        assert_eq!(out.exit, exit::CANCELLED);
        let s = r.state();
        assert_eq!(s.phase, Phase::Cancelled);
        assert_eq!(s.failure.as_ref().unwrap().stage, Stage::Export);
        assert_eq!(r.export.st.borrow().cancelled, vec![s.export.job_id.unwrap()]);
        assert!(r.build.st.borrow().created.is_empty());
    }

    #[tokio::test]
    async fn an_interrupt_during_the_download_stops_it_and_a_resume_downloads_again() {
        let r = rig();
        let int = Interrupt::new();
        r.export.st.borrow_mut().hang_download = true;
        r.export.interrupt_during("download", &int);
        let out = r.drive_with(&env_of(&r, &int)).await.unwrap();
        assert_eq!(out.exit, exit::CANCELLED, "{out:?}");
        let s = r.state();
        assert_eq!(
            s.phase,
            Phase::ExportDone,
            "the export job is done; only the download was cut"
        );
        assert!(s.archive.is_none() && s.failure.is_none());
        assert!(
            !r.dir.join("xcode-project.tar.zst.part").exists(),
            "the partial file is swept"
        );
        assert!(r.build.st.borrow().created.is_empty());

        r.export.trips.borrow_mut().clear();
        r.export.st.borrow_mut().hang_download = false;
        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        assert_eq!(r.export.st.borrow().downloads, 2);
        assert_eq!(r.export.count("create"), 1);
        assert_eq!(r.build.count("create"), 1);
    }

    #[tokio::test]
    async fn an_interrupt_during_the_stage_two_upload_leaves_the_job_for_a_resume() {
        let r = rig();
        let int = Interrupt::new();
        r.build.st.borrow_mut().hang_upload = true;
        r.build.interrupt_during("upload", &int);
        let out = r.drive_with(&env_of(&r, &int)).await.unwrap();
        assert_eq!(out.exit, exit::CANCELLED, "{out:?}");
        let s = r.state();
        assert_eq!(s.phase, Phase::Downloaded);
        assert!(
            s.build.as_ref().unwrap().job_id.is_some(),
            "the id was stored before the upload"
        );
        assert_eq!(r.build.st.borrow().commits, 0);

        r.build.trips.borrow_mut().clear();
        r.build.st.borrow_mut().hang_upload = false;
        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        assert_eq!(
            r.build.count("create"),
            1,
            "the same job is continued, not a second one"
        );
        assert_eq!(r.build.st.borrow().commits, 1);
    }

    #[tokio::test]
    async fn an_interrupt_between_phases_is_not_lost() {
        // It arrives while the artifact list is read: nothing is downloaded.
        let r = rig();
        let int = Interrupt::new();
        r.export.interrupt_during("artifacts", &int);
        let out = r.drive_with(&env_of(&r, &int)).await.unwrap();
        assert_eq!(out.exit, exit::CANCELLED, "{out:?}");
        assert_eq!(r.state().phase, Phase::ExportDone);
        assert_eq!(r.export.st.borrow().downloads, 0);

        // It arrives as the download ends (the transfer finishes in the same instant): the verified export is
        // stored, and stage 2 is not started.
        let r = rig();
        let int = Interrupt::new();
        r.export.interrupt_during("download", &int);
        let out = r.drive_with(&env_of(&r, &int)).await.unwrap();
        assert_eq!(out.exit, exit::CANCELLED, "{out:?}");
        let s = r.state();
        assert_eq!(s.phase, Phase::Downloaded);
        assert!(s.archive.is_some());
        assert!(r.build.st.borrow().created.is_empty(), "stage 2 never started");
        assert_eq!(r.build.count("register"), 0);

        // A resume goes on from there.
        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        assert_eq!(r.export.st.borrow().downloads, 1);
    }

    #[tokio::test]
    async fn an_interrupt_while_the_build_runs_cancels_it_on_the_mac() {
        let r = rig();
        let int = Interrupt::new();
        r.build.st.borrow_mut().hang = true;
        r.build.interrupt_during("follow", &int);
        let out = r.drive_with(&env_of(&r, &int)).await.unwrap();
        assert_eq!(out.exit, exit::CANCELLED);
        let s = r.state();
        assert_eq!(s.phase, Phase::Cancelled);
        assert_eq!(s.failure.as_ref().unwrap().stage, Stage::Build);
        assert_eq!(r.build.st.borrow().cancelled, vec![s.build.unwrap().job_id.unwrap()]);
    }

    #[tokio::test]
    async fn an_unconfirmed_cancel_is_not_recorded_as_cancelled_and_blocks_a_second_job() {
        let r = rig();
        let int = Interrupt::new();
        r.build.st.borrow_mut().hang = true;
        r.build.interrupt_during("follow", &int);
        r.build.fail_once("cancel", transport());
        let out = r.drive_with(&env_of(&r, &int)).await.unwrap();
        assert_eq!(out.exit, exit::CANCELLED);
        assert!(
            out.message.as_deref().unwrap().contains("may still be running"),
            "{out:?}"
        );
        let s = r.state();
        assert_eq!(s.phase, Phase::CancelUnconfirmed);
        assert!(!s.phase.is_final());
        assert!(
            r.build.st.borrow().cancelled.is_empty(),
            "the Mac never took the request"
        );
        assert_eq!(r.build.count("create"), 1);

        // No retry of either stage is allowed while the job may still run: no second export or build starts.
        let src = r._tmp.path().join("again.tar.zst");
        std::fs::write(&src, b"packed again").unwrap();
        let packed = Packed {
            path: &src,
            sha256: &"b".repeat(64),
            size: 12,
        };
        let mut s = r.state();
        for (stage, p) in [(Stage::Build, None), (Stage::Export, Some(&packed))] {
            let err = s.begin_retry(stage, p, &r.dir).unwrap_err();
            assert_eq!(err.code, exit::INVALID_INPUT);
            assert!(err.message.contains("may still be running"), "{}", err.message);
        }
        assert_eq!(r.state().phase, Phase::CancelUnconfirmed);
        // A chain with such a job is not removed without --force.
        assert_eq!(
            remove(&r.root, &r.state().id, false).unwrap_err().code,
            exit::INVALID_INPUT
        );

        // A resume asks the worker again; this time the cancel gets through.
        r.build.trips.borrow_mut().clear();
        r.build.st.borrow_mut().hang = false;
        let out = r.drive().await.unwrap();
        assert_eq!(out.exit, exit::CANCELLED);
        assert_eq!(r.state().phase, Phase::Cancelled);
        assert_eq!(r.build.st.borrow().cancelled.len(), 1);
        assert_eq!(r.build.count("create"), 1);
        // Now it is known to be over, and a retry is allowed.
        r.state().begin_retry(Stage::Build, None, &r.dir).unwrap();
    }

    #[tokio::test]
    async fn a_failed_cancel_of_a_job_that_is_observed_over_records_how_it_ended() {
        let r = rig();
        let int = Interrupt::new();
        r.build.st.borrow_mut().hang = true;
        r.build.interrupt_during("follow", &int);
        r.build.fail_once("cancel", transport());
        r.build.st.borrow_mut().cancel_error_ends_job_as = Some(JobState::Failed);
        let out = r.drive_with(&env_of(&r, &int)).await.unwrap();
        assert_eq!(out.exit, exit::BUILD_FAILED, "{out:?}");
        let s = r.state();
        assert_eq!(s.phase, Phase::Failed);
        assert_eq!(s.failure.unwrap().stage, Stage::Build);
    }

    #[tokio::test]
    async fn an_unconfirmed_cancel_that_stays_unreachable_changes_nothing() {
        let r = rig();
        let int = Interrupt::new();
        r.build.st.borrow_mut().hang = true;
        r.build.interrupt_during("follow", &int);
        r.build.fail_once("cancel", transport());
        r.drive_with(&env_of(&r, &int)).await.unwrap();
        assert_eq!(r.state().phase, Phase::CancelUnconfirmed);
        r.build.trips.borrow_mut().clear();
        r.build.fail_once("job", transport());
        let err = r.drive().await.err().unwrap();
        assert_eq!(err.code, exit::WORKER_UNAVAILABLE);
        assert_eq!(r.state().phase, Phase::CancelUnconfirmed);
    }

    #[tokio::test]
    async fn an_upload_uncertain_build_points_to_the_macs_resume_and_is_never_replaced() {
        let r = rig();
        r.build.settle(JobState::UploadUncertain);
        let out = r.drive().await.unwrap();
        assert_eq!(out.exit, exit::UPLOAD_FAILED);
        let build_id = r.state().build.unwrap().job_id.unwrap();
        let msg = out.message.unwrap();
        assert!(msg.contains(&format!("jbb --profile mac resume {build_id}")), "{msg}");
        assert!(msg.contains("--retry-stage build is refused"), "{msg}");
        let s = r.state();
        assert_eq!(s.phase, Phase::Failed);
        assert!(s.failure.as_ref().unwrap().job_kept);

        // Neither stage can be started again; the Mac's job is the one that counts.
        let mut s = r.state();
        let err = s.begin_retry(Stage::Build, None, &r.dir).unwrap_err();
        assert_eq!(err.code, exit::INVALID_INPUT);
        assert!(err.message.contains("resume"), "{}", err.message);
        assert_eq!(r.state().phase, Phase::Failed, "nothing changed");
        assert!(r.dir.join(ARCHIVE_NAME).is_file());
        assert_eq!(r.build.count("create"), 1);

        // Until the Mac continues it, the chain reports the same failure without touching the worker's jobs.
        assert_eq!(r.drive().await.unwrap().exit, exit::UPLOAD_FAILED);
        assert_eq!(r.build.count("create"), 1);

        // The person resumed it on the Mac; the chain follows the job to its end.
        {
            let mut st = r.build.st.borrow_mut();
            st.jobs.get_mut(&build_id).unwrap().state = JobState::Queued;
            st.settle = Some(JobState::TestflightReady);
        }
        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        assert_eq!(r.state().phase, Phase::Done);
        assert_eq!(r.build.count("create"), 1);
    }

    #[tokio::test]
    async fn an_interrupted_build_points_to_the_macs_retry_and_is_never_replaced() {
        let r = rig();
        r.build.settle(JobState::Interrupted);
        let out = r.drive().await.unwrap();
        let build_id = r.state().build.unwrap().job_id.unwrap();
        let msg = out.message.unwrap();
        assert!(msg.contains(&format!("jbb --profile mac retry {build_id}")), "{msg}");
        let mut s = r.state();
        assert_eq!(
            s.begin_retry(Stage::Build, None, &r.dir).unwrap_err().code,
            exit::INVALID_INPUT
        );
        assert_eq!(r.build.count("create"), 1);
    }

    #[test]
    fn a_state_written_before_job_kept_existed_still_loads() {
        let r = rig();
        let mut v = serde_json::to_value(r.state()).unwrap();
        v["phase"] = serde_json::json!("failed");
        v["failure"] = serde_json::json!({"stage": "build", "exit": 5, "message": "m"});
        std::fs::write(r.dir.join(STATE_FILE), serde_json::to_vec(&v).unwrap()).unwrap();
        let s = r.state();
        assert!(!s.failure.unwrap().job_kept);
    }

    #[tokio::test]
    async fn a_second_run_on_the_same_chain_is_refused_and_leaves_the_first_ones_partial_file() {
        let r = rig();
        let first = ChainLock::acquire(&r.dir).unwrap();
        let part = r.dir.join("xcode-project.tar.zst.part");
        std::fs::write(&part, b"the first run is downloading").unwrap();
        let err = r.drive().await.err().unwrap();
        assert_eq!(err.code, exit::INVALID_INPUT);
        assert!(err.message.contains("another jbb process"), "{}", err.message);
        assert!(part.exists(), "a second run must not sweep the first one's .part");
        assert_eq!(r.export.count("create"), 0);
        // Other commands that would write the chain are held off too.
        assert_eq!(
            remove(&r.root, &r.state().id, true).unwrap_err().code,
            exit::INVALID_INPUT
        );
        assert!(r.dir.exists());
        let id = r.state().id;
        assert!(export_sent(&r.root, &id, JobId::new()).is_err());
        // Once the first run is over, the chain is free again (a stale lock file blocks nobody).
        drop(first);
        assert!(r.dir.join(LOCK_FILE).exists());
        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        assert!(!part.exists());
    }

    #[test]
    fn the_state_is_synced_before_it_replaces_the_old_one() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.json");
        std::fs::write(&path, b"old").unwrap();
        let seen = Cell::new(false);
        write_atomic_via(&path, b"new state", |file| {
            // At sync time the data is already in the temporary file and the real file is still the old state.
            let tmp_path = path.with_extension("json.part");
            assert_eq!(std::fs::read(&tmp_path).unwrap(), b"new state");
            assert_eq!(std::fs::read(&path).unwrap(), b"old");
            seen.set(true);
            file.sync_all()
        })
        .unwrap();
        assert!(seen.get());
        assert_eq!(std::fs::read(&path).unwrap(), b"new state");
        // A sync that fails keeps the old state: no rename happened.
        let err = write_atomic_via(&path, b"newer", |_| Err(std::io::Error::other("disk gone"))).unwrap_err();
        assert!(err.to_string().contains("disk gone"));
        assert_eq!(std::fs::read(&path).unwrap(), b"new state");
    }

    #[test]
    fn the_kept_copy_of_the_packed_project_needs_room_and_nothing_is_left_when_there_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("chains");
        let src = tmp.path().join("packed.tar.zst");
        std::fs::write(&src, b"packed").unwrap();
        let new = NewChain {
            project_dir: tmp.path(),
            export_profile: "windows",
            build_profile: "mac",
            project_id: "p",
            manifest_yaml: "schemaVersion: 1\n",
            deploy_target: Target::Build,
            version: None,
            build_number: None,
            keep_export: false,
        };
        let packed = Packed {
            path: &src,
            sha256: &"a".repeat(64),
            size: 5 << 20,
        };
        let free = |_: &Path| Some(6u64 << 20);
        let err = ChainState::create_checked(
            &root,
            &new,
            &packed,
            &SpaceCheck {
                free: &free,
                headroom: 2 << 20,
            },
        )
        .unwrap_err();
        assert_eq!(err.code, exit::UPLOAD_FAILED);
        assert!(err.message.contains("free disk space"), "{}", err.message);
        assert!(list(&root).is_empty());
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            0,
            "no half-made chain directory"
        );
        // With room (and with unknown free space) it is made.
        for free in [Some(8u64 << 20), None] {
            let f = move |_: &Path| free;
            ChainState::create_checked(
                &root,
                &new,
                &packed,
                &SpaceCheck {
                    free: &f,
                    headroom: 2 << 20,
                },
            )
            .unwrap();
        }
    }

    #[test]
    fn retrying_the_export_counts_the_kept_copy_it_replaces() {
        let r = rig();
        let mut s = r.state();
        s.phase = Phase::Failed;
        let src = r._tmp.path().join("again.tar.zst");
        std::fs::write(&src, b"packed again, a little bigger").unwrap();
        // The kept copy is 20 bytes; the new one is 30: only 10 more are needed.
        let packed = Packed {
            path: &src,
            sha256: &"b".repeat(64),
            size: 30,
        };
        let tight = |_: &Path| Some(9u64);
        let err = s
            .begin_retry_checked(
                Stage::Export,
                Some(&packed),
                &r.dir,
                &SpaceCheck {
                    free: &tight,
                    headroom: 0,
                },
            )
            .unwrap_err();
        assert_eq!(err.code, exit::UPLOAD_FAILED);
        assert_eq!(s.phase, Phase::Failed);
        let enough = |_: &Path| Some(10u64);
        s.begin_retry_checked(
            Stage::Export,
            Some(&packed),
            &r.dir,
            &SpaceCheck {
                free: &enough,
                headroom: 0,
            },
        )
        .unwrap();
        assert_eq!(s.phase, Phase::Planned);
    }

    #[tokio::test]
    async fn a_stale_archive_is_removed_before_the_room_for_the_download_is_judged() {
        let r = stopped_at(Phase::ExportDone).await;
        // A crash after the rename but before the state was stored left an archive nobody vouches for.
        let stale = r.dir.join(ARCHIVE_NAME);
        std::fs::write(&stale, b"stale bytes").unwrap();
        let seen = Rc::new(Cell::new(None));
        let probe = {
            let stale = stale.clone();
            let seen = Rc::clone(&seen);
            move |_: &Path| {
                seen.set(Some(stale.exists()));
                Some(u64::MAX)
            }
        };
        let mut e = env(&r.logs, None, false, Interrupt::new());
        e.free_space = Box::new(probe);
        assert_eq!(r.drive_with(&e).await.unwrap().exit, exit::SUCCESS);
        assert_eq!(
            seen.get(),
            Some(false),
            "its space is counted as free: it is gone first"
        );
        assert_eq!(r.export.st.borrow().downloads, 1);
    }

    #[tokio::test]
    async fn a_failed_build_keeps_the_export_and_a_retry_makes_a_new_build_job_only() {
        let r = rig();
        r.build.settle(JobState::Failed);
        let out = r.drive().await.unwrap();
        assert_eq!(out.exit, exit::BUILD_FAILED);
        assert!(out.message.as_deref().unwrap().contains("build stage"), "{out:?}");
        assert!(out.message.as_deref().unwrap().contains("boom"));
        let s = r.state();
        assert_eq!(s.phase, Phase::Failed);
        assert_eq!(s.failure.as_ref().unwrap().stage, Stage::Build);
        assert!(r.dir.join(ARCHIVE_NAME).is_file(), "kept for the retry");
        // A failed chain continues only on request.
        assert_eq!(r.drive().await.unwrap().exit, exit::BUILD_FAILED);
        assert_eq!(r.build.count("create"), 1);

        let mut s = r.state();
        s.begin_retry(Stage::Build, None, &r.dir).unwrap();
        assert_eq!(s.phase, Phase::Downloaded);
        r.build.settle(JobState::Completed);
        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        let build = r.build.st.borrow();
        assert_eq!(build.created.len(), 2);
        assert!(build.created[1].0.ends_with("-build-2"));
        assert_eq!(r.export.count("create"), 1, "Unity did not run again");
        assert_eq!(r.export.st.borrow().downloads, 1);
        // The retry never contacted the export worker: its calls are those of the first run only.
        assert_eq!(r.export.count("worker"), 1);
        assert_eq!(r.export.count("job"), 0);
    }

    #[tokio::test]
    async fn stage_two_asks_for_tighter_extraction_limits_and_a_legacy_mac_gets_no_options() {
        let r = rig();
        r.drive().await.unwrap();
        let opts = r.build.st.borrow().created[0].1.adapter_options.clone().unwrap();
        assert_eq!(
            opts,
            serde_json::json!({"snapshotLimits": {"maxFiles": STAGE2_MAX_FILES, "maxBytes": STAGE2_MAX_BYTES}})
        );
        // Stage 1 is the unchanged manifest job and takes no option.
        assert!(r.export.st.borrow().created[0].1.adapter_options.is_none());

        // A Mac from before `targets` was advertised rejects every Unity adapter option.
        let mut legacy = rig();
        legacy.build = Mock::new(info("mac", &[Platform::Ios], &[], false));
        legacy.drive().await.unwrap();
        assert!(legacy.build.st.borrow().created[0].1.adapter_options.is_none());
    }

    #[tokio::test]
    async fn retrying_the_export_starts_over_with_a_new_key_and_drops_the_old_export() {
        let r = rig();
        r.export.settle(JobState::Failed);
        let out = r.drive().await.unwrap();
        assert_eq!(out.exit, exit::BUILD_FAILED);
        assert_eq!(r.state().failure.unwrap().stage, Stage::Export);
        assert!(r.build.st.borrow().created.is_empty());

        let src = r._tmp.path().join("again.tar.zst");
        std::fs::write(&src, b"packed again").unwrap();
        let mut s = r.state();
        s.begin_retry(
            Stage::Export,
            Some(&Packed {
                path: &src,
                sha256: &"b".repeat(64),
                size: 12,
            }),
            &r.dir,
        )
        .unwrap();
        assert_eq!(s.phase, Phase::Planned);
        assert!(s.export.key.ends_with("-export-2"));
        assert!(s.export.job_id.is_none() && s.build.is_none() && s.archive.is_none());
        r.export.settle(JobState::Completed);
        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        assert_eq!(r.export.st.borrow().created.len(), 2);
    }

    #[test]
    fn nothing_can_be_retried_unless_the_chain_failed() {
        let r = rig();
        let mut s = r.state();
        let err = s.begin_retry(Stage::Build, None, &r.dir).unwrap_err();
        assert_eq!(err.code, exit::INVALID_INPUT);
        // A failed chain without a kept export cannot retry the build.
        s.phase = Phase::Failed;
        let err = s.begin_retry(Stage::Build, None, &r.dir).unwrap_err();
        assert_eq!(err.code, exit::INVALID_INPUT);
        assert!(err.message.contains("--retry-stage export"), "{}", err.message);
    }

    #[tokio::test]
    async fn a_build_waiting_for_a_person_exits_7_and_resumes_later() {
        let r = rig_with(Target::Testflight, None);
        r.build.settle(JobState::NeedsAction);
        let out = r.drive().await.unwrap();
        assert_eq!(out.exit, exit::NEEDS_ACTION);
        assert!(out.message.unwrap().contains("--profile mac resume"));
        let s = r.state();
        assert_eq!(s.phase, Phase::BuildSubmitted);
        assert!(s.failure.is_none());

        r.build.settle(JobState::TestflightReady);
        assert_eq!(r.drive().await.unwrap().exit, exit::SUCCESS);
        assert_eq!(r.build.count("create"), 1);
    }

    #[tokio::test]
    async fn a_kept_export_survives_success_when_asked() {
        let r = rig();
        let mut s = r.state();
        s.keep_export = true;
        s.save(&r.dir).unwrap();
        r.drive().await.unwrap();
        assert!(r.dir.join(ARCHIVE_NAME).is_file());
    }

    #[tokio::test]
    async fn a_queued_chain_waits_and_neither_stage_is_started_by_a_drive() {
        let r = rig();
        r.state().mark_queued(&r.dir).unwrap();
        assert_eq!(r.state().phase, Phase::PlannedQueued);
        let out = r.drive().await.unwrap();
        assert_eq!(out.exit, exit::SUCCESS);
        assert!(out.message.unwrap().contains("queue flush"));
        assert_eq!(r.export.count("create"), 0);
        assert_eq!(r.build.count("create"), 0);
        assert_eq!(r.state().phase, Phase::PlannedQueued);
        // The kept packed project stays until the queue delivered it.
        assert!(r.dir.join(EXPORT_SOURCE).is_file());
    }

    #[tokio::test]
    async fn a_flushed_export_is_recorded_and_only_a_resume_runs_stage_two() {
        let r = rig();
        r.state().mark_queued(&r.dir).unwrap();
        // What `queue flush` does for the entry: the job is created with the stored key and request.
        let stored = r.state().export;
        let job = r.export.create_job(&stored.key, &stored.request).await.unwrap();

        let id = r.state().id;
        let updated = export_sent(&r.root, &id, job.id).unwrap().unwrap();
        assert_eq!(updated.phase, Phase::ExportSubmitted);
        assert_eq!(updated.export.job_id, Some(job.id));
        assert!(!r.dir.join(EXPORT_SOURCE).exists());
        // Recording the delivery starts nothing on the Mac.
        assert_eq!(r.build.count("create"), 0);
        // A second delivery note (watch and flush racing) changes nothing.
        assert!(export_sent(&r.root, &id, job.id).unwrap().is_none());

        let out = r.drive().await.unwrap();
        assert_eq!(out.exit, exit::SUCCESS);
        assert_eq!(r.state().phase, Phase::Done);
        assert_eq!(
            r.export.count("create"),
            1,
            "the resume must follow the queued job, not create another"
        );
        assert_eq!(r.build.count("create"), 1);
    }

    #[test]
    fn a_delivery_note_for_a_missing_or_foreign_chain_is_ignored() {
        let r = rig();
        let job = JobId::new();
        assert!(
            export_sent(&r.root, &uuid::Uuid::new_v4().to_string(), job)
                .unwrap()
                .is_none()
        );
        assert!(export_sent(&r.root, "../x", job).unwrap().is_none());
        // A chain that is not waiting in the queue keeps its state.
        let id = r.state().id;
        let mut s = r.state();
        s.phase = Phase::BuildSubmitted;
        s.save(&r.dir).unwrap();
        assert!(export_sent(&r.root, &id, job).unwrap().is_none());
        assert_eq!(r.state().phase, Phase::BuildSubmitted);
    }

    #[test]
    fn chain_ids_resolve_by_unique_prefix_and_reject_anything_else() {
        let r = rig();
        let id = r.state().id;
        assert_eq!(resolve(&r.root, &id).unwrap(), r.dir);
        assert_eq!(resolve(&r.root, &id[..8]).unwrap(), r.dir);
        for bad in ["..", "../x", "abc", "zzzzzzzz", "", &format!("{}/..", &id[..8])] {
            assert_eq!(resolve(&r.root, bad).unwrap_err().code, exit::INVALID_INPUT, "{bad}");
        }
        assert_eq!(resolve(&r.root, "00000000").unwrap_err().code, exit::INVALID_INPUT);
        assert_eq!(list(&r.root).len(), 1);
    }

    #[test]
    fn a_chain_with_a_job_in_flight_is_removed_only_by_force() {
        let r = rig();
        let id = r.state().id;
        let mut s = r.state();
        s.phase = Phase::BuildSubmitted;
        s.save(&r.dir).unwrap();
        assert_eq!(remove(&r.root, &id, false).unwrap_err().code, exit::INVALID_INPUT);
        assert!(r.dir.exists());
        remove(&r.root, &id, true).unwrap();
        assert!(!r.dir.exists());
    }

    #[test]
    fn the_state_is_written_atomically_and_round_trips() {
        let r = rig();
        let before = r.state();
        before.save(&r.dir).unwrap();
        assert!(!r.dir.join("chain.json.part").exists());
        let after = r.state();
        assert_eq!(
            serde_json::to_value(&before).unwrap(),
            serde_json::to_value(&after).unwrap()
        );
        // No secret and no Apple credential is part of the state.
        let raw = std::fs::read_to_string(r.dir.join(STATE_FILE)).unwrap();
        assert!(!raw.to_lowercase().contains("token"), "{raw}");
        // A damaged file is an input error, not a panic.
        std::fs::write(r.dir.join(STATE_FILE), b"{").unwrap();
        assert_eq!(ChainState::load(&r.dir).unwrap_err().code, exit::INVALID_INPUT);
    }
}
