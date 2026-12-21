//! Offline queue (M7 / H5): build requests that could not be sent because the worker was out of reach.
//!
//! An entry is a directory under `<config>/outbox/<id>/` holding `entry.json` (the request, the manifest,
//! the `Idempotency-Key`, the target profile, timestamps) and `snapshot.zst` (the source packed *when the
//! request was queued*, so it is exactly what was meant then, whatever happens to the sources later).
//! No token is stored: an entry names a saved profile and the token is read from there at send time.
//!
//! Guarantees:
//! * An entry only exists once `entry.json` is renamed into place; a snapshot copied halfway (disk full,
//!   crash) leaves no entry and never touches the entries already queued.
//! * Sending is exactly-once: the worker answers a repeated `Idempotency-Key` with the job it already
//!   created, and a job that is no longer `CREATED` is treated as delivered. A crash at any step, or two
//!   senders at once, cannot produce a second job.
//! * Limits (per entry, in total, free disk, age) refuse with a message that says which one and how to
//!   resolve it. An expired entry is never sent or deleted behind the user's back.

use crate::{ApiClient, ClientError, Result};
use jbb_core::{JobState, Platform};
use jbb_protocol::{CreateJobRequest, JobView};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_TTL_DAYS: u64 = 7;
pub const DEFAULT_MAX_ENTRY_BYTES: u64 = 8 << 30;
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 20 << 30;
/// Free space that must remain on the disk after a snapshot is stored.
pub const DEFAULT_DISK_HEADROOM_BYTES: u64 = 2 << 30;

const MB: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_entry_bytes: u64,
    pub max_total_bytes: u64,
    pub ttl_secs: u64,
    pub disk_headroom_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            ttl_secs: DEFAULT_TTL_DAYS * 86_400,
            disk_headroom_bytes: DEFAULT_DISK_HEADROOM_BYTES,
        }
    }
}

impl Limits {
    /// Defaults, overridden by `JBB_QUEUE_MAX_ENTRY_MB`, `JBB_QUEUE_MAX_TOTAL_MB`, `JBB_QUEUE_TTL_DAYS`.
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let num = |key: &str| lookup(key).and_then(|v| v.trim().parse::<u64>().ok());
        let mut limits = Self::default();
        if let Some(mb) = num("JBB_QUEUE_MAX_ENTRY_MB") {
            limits.max_entry_bytes = mb.saturating_mul(MB);
        }
        if let Some(mb) = num("JBB_QUEUE_MAX_TOTAL_MB") {
            limits.max_total_bytes = mb.saturating_mul(MB);
        }
        if let Some(days) = num("JBB_QUEUE_TTL_DAYS") {
            limits.ttl_secs = days.saturating_mul(86_400);
        }
        limits
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub sha256: String,
    pub size: u64,
    pub files: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Waiting for the worker.
    Queued,
    /// The worker refused it for a reason a retry will not fix (see `last_error`).
    Rejected,
}

/// The chain (`jbb build --chain`) an entry belongs to. Only the first stage is ever queued; flushing it
/// records the job in the chain's state and never starts the second stage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainRef {
    pub id: String,
    /// `export` today.
    pub stage: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    /// Saved worker profile this request is for.
    pub profile: String,
    pub idempotency_key: String,
    /// Unix seconds.
    pub queued_at: u64,
    pub expires_at: u64,
    pub manifest_yaml: String,
    /// Platform of the manifest when it was queued (entries from before Android support are iOS).
    #[serde(default)]
    pub platform: Platform,
    pub request: CreateJobRequest,
    pub snapshot: Option<SnapshotMeta>,
    pub status: Status,
    pub attempts: u32,
    pub last_error: Option<String>,
    /// Set for the export stage of a chain. Absent in entries written before chains existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chain: Option<ChainRef>,
}

impl Entry {
    /// A new entry as of now. Used for a build sent straight away as well as for one that is queued, so
    /// both go through the same [`send`].
    pub fn draft(
        profile: &str,
        manifest_yaml: &str,
        request: CreateJobRequest,
        idempotency_key: &str,
        snapshot: Option<SnapshotMeta>,
        ttl_secs: u64,
    ) -> Self {
        let now = now_secs();
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            profile: profile.to_string(),
            idempotency_key: idempotency_key.to_string(),
            queued_at: now,
            expires_at: now.saturating_add(ttl_secs),
            manifest_yaml: manifest_yaml.to_string(),
            platform: jbb_config::Manifest::parse(manifest_yaml)
                .map(|m| m.build.platform)
                .unwrap_or_default(),
            request,
            snapshot,
            status: Status::Queued,
            attempts: 0,
            last_error: None,
            chain: None,
        }
    }

    /// The target this entry will be sent with (it is part of the stored request), so a flush checks
    /// the right capability: an `export-ios` entry needs an exporting worker, not an iOS builder.
    pub fn target(&self) -> jbb_core::Target {
        self.request.target
    }

    /// Framework of the queued manifest. A manifest that no longer parses gives `native-ios`, which no
    /// worker exports from, so such an entry is refused rather than guessed.
    pub fn framework(&self) -> jbb_core::Framework {
        jbb_config::Manifest::parse(&self.manifest_yaml)
            .map(|m| m.project.framework)
            .unwrap_or(jbb_core::Framework::NativeIos)
    }

    pub fn is_expired(&self, now: u64) -> bool {
        now >= self.expires_at
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// What the entries on disk look like: the readable ones, and the names of directories that are not.
#[derive(Debug, Default)]
pub struct Listing {
    pub entries: Vec<Entry>,
    pub unreadable: Vec<String>,
}

/// Result of trying to deliver one entry.
#[derive(Debug)]
pub enum Outcome {
    /// Delivered; the entry and its snapshot are gone. `replayed` means the worker already had the job.
    Sent { job: Box<JobView>, replayed: bool },
    /// Older than its lifetime: kept, not sent. The user decides (`queue flush --send-expired` or `queue remove`).
    Expired,
    /// The worker refused it; kept as `Rejected`.
    Rejected(String),
    /// The worker is unreachable or busy; kept as `Queued`, try again later.
    Retry(String),
    /// No access to the project; kept as `Queued`, deliverable after a grant on the worker.
    Forbidden(String),
    /// The saved token is no longer accepted; everything for this profile will fail the same way.
    AuthRevoked(String),
}

pub struct Outbox {
    dir: PathBuf,
    limits: Limits,
}

fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
}

fn io_err(what: &str, e: &std::io::Error) -> ClientError {
    ClientError::Unexpected(format!("{what}: {e}"))
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("json.part");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

impl Outbox {
    /// `config_dir` is the client configuration directory; the queue lives in its `outbox` folder.
    pub fn new(config_dir: impl Into<PathBuf>, limits: Limits) -> Self {
        Self {
            dir: config_dir.into().join("outbox"),
            limits,
        }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    fn entry_dir(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    fn entry_path(&self, id: &str) -> PathBuf {
        self.entry_dir(id).join("entry.json")
    }

    pub fn snapshot_path(&self, id: &str) -> PathBuf {
        self.entry_dir(id).join("snapshot.zst")
    }

    pub fn list(&self) -> Listing {
        let mut out = Listing::default();
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return out;
        };
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if !valid_id(&name) {
                continue;
            }
            match std::fs::read(item.path().join("entry.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Entry>(&b).ok())
            {
                Some(entry) => out.entries.push(entry),
                // A directory without a readable entry.json is either a snapshot copied halfway
                // (harmless; swept on the next enqueue) or a damaged entry the user should see.
                None => out.unreadable.push(name),
            }
        }
        out.entries
            .sort_by(|a, b| (a.queued_at, &a.id).cmp(&(b.queued_at, &b.id)));
        out.unreadable.sort();
        out
    }

    /// Bytes of snapshots currently queued.
    pub fn total_bytes(&self) -> u64 {
        self.list()
            .entries
            .iter()
            .map(|e| e.snapshot.as_ref().map_or(0, |s| s.size))
            .sum()
    }

    /// Removes directories left by an enqueue that never finished (no `entry.json`, no live sender).
    fn sweep_partial(&self) {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if valid_id(&name) && !item.path().join("entry.json").exists() {
                let _ = std::fs::remove_dir_all(item.path());
            }
        }
    }

    /// Queues a request. `snapshot` is the packed archive (moved or copied into the queue) with its metadata.
    pub fn enqueue(
        &self,
        profile: &str,
        manifest_yaml: &str,
        request: CreateJobRequest,
        idempotency_key: &str,
        snapshot: Option<(&Path, SnapshotMeta)>,
    ) -> Result<Entry> {
        self.enqueue_for_chain(profile, manifest_yaml, request, idempotency_key, snapshot, None)
    }

    /// [`enqueue`](Self::enqueue) for the first stage of a chain: the entry remembers which chain it feeds.
    pub fn enqueue_for_chain(
        &self,
        profile: &str,
        manifest_yaml: &str,
        request: CreateJobRequest,
        idempotency_key: &str,
        snapshot: Option<(&Path, SnapshotMeta)>,
        chain: Option<ChainRef>,
    ) -> Result<Entry> {
        std::fs::create_dir_all(&self.dir).map_err(|e| io_err("cannot create the queue folder", &e))?;
        self.sweep_partial();

        let size = snapshot.as_ref().map_or(0, |(_, m)| m.size);
        if size > self.limits.max_entry_bytes {
            return Err(ClientError::InvalidInput(format!(
                "this snapshot is {} MiB, over the {} MiB limit for one queued build \
                 (raise JBB_QUEUE_MAX_ENTRY_MB or exclude files in the manifest)",
                size / MB,
                self.limits.max_entry_bytes / MB
            )));
        }
        let queued = self.total_bytes();
        if queued.saturating_add(size) > self.limits.max_total_bytes {
            return Err(ClientError::InvalidInput(format!(
                "the queue holds {} MiB; adding {} MiB would pass the {} MiB limit \
                 (send or `jbb queue remove` some entries, or raise JBB_QUEUE_MAX_TOTAL_MB)",
                queued / MB,
                size / MB,
                self.limits.max_total_bytes / MB
            )));
        }
        if let Some(free) = jbb_core::disk::free_space(&self.dir)
            && free < size.saturating_add(self.limits.disk_headroom_bytes)
        {
            return Err(ClientError::InvalidInput(format!(
                "only {} MiB are free on this disk; storing {} MiB would leave less than {} MiB \
                 (free some space; the existing queue is untouched)",
                free / MB,
                size / MB,
                self.limits.disk_headroom_bytes / MB
            )));
        }

        let mut entry = Entry::draft(
            profile,
            manifest_yaml,
            request,
            idempotency_key,
            snapshot.as_ref().map(|(_, m)| m.clone()),
            self.limits.ttl_secs,
        );
        entry.chain = chain;
        let id = entry.id.clone();
        let dir = self.entry_dir(&id);
        let stored = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&dir)?;
            if let Some((src, _)) = &snapshot {
                let dst = self.snapshot_path(&id);
                let part = dir.join("snapshot.zst.part");
                // A temp file on the same volume is simply renamed; otherwise it is copied.
                if std::fs::rename(src, &part).is_err() {
                    std::fs::copy(src, &part)?;
                }
                std::fs::rename(&part, dst)?;
            }
            let json = serde_json::to_vec_pretty(&entry).map_err(std::io::Error::other)?;
            write_atomic(&self.entry_path(&id), &json)
        })();
        if let Err(e) = stored {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(io_err("cannot store the queued build (disk full?)", &e));
        }
        Ok(entry)
    }

    fn save(&self, entry: &Entry) -> Result<()> {
        let json = serde_json::to_vec_pretty(entry).map_err(|e| ClientError::Unexpected(e.to_string()))?;
        write_atomic(&self.entry_path(&entry.id), &json).map_err(|e| io_err("cannot update the queued build", &e))
    }

    /// Deletes an entry with its snapshot. `false` when there was none.
    pub fn remove(&self, id: &str) -> Result<bool> {
        if !valid_id(id) {
            return Err(ClientError::InvalidInput(format!("`{id}` is not a queue entry id")));
        }
        let dir = self.entry_dir(id);
        if !dir.exists() {
            return Ok(false);
        }
        std::fs::remove_dir_all(&dir).map_err(|e| io_err("cannot remove the queued build", &e))?;
        Ok(true)
    }

    /// Puts a `Rejected` entry back in the queue.
    pub fn requeue(&self, id: &str) -> Result<bool> {
        let Some(mut entry) = self.list().entries.into_iter().find(|e| e.id == id) else {
            return Ok(false);
        };
        entry.status = Status::Queued;
        entry.last_error = None;
        self.save(&entry)?;
        Ok(true)
    }

    /// Appends a line to `sent.jsonl`: which queued build became which job, and when.
    fn record_sent(&self, entry: &Entry, job: &JobView, replayed: bool) {
        let line = serde_json::json!({
            "entry": entry.id, "job": job.id.to_string(), "project": job.project_id,
            "sent_at": now_secs(), "queued_at": entry.queued_at, "replayed": replayed,
        });
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("sent.jsonl"))
        {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
    }

    /// Delivers one entry. `allow_expired` sends an entry past its lifetime (the user said so).
    pub async fn deliver(
        &self,
        api: &ApiClient,
        entry: &Entry,
        allow_expired: bool,
        progress: &mut dyn FnMut(&str),
    ) -> Outcome {
        if entry.is_expired(now_secs()) && !allow_expired {
            return Outcome::Expired;
        }
        let mut entry = entry.clone();
        entry.attempts += 1;
        let snapshot = entry.snapshot.as_ref().map(|_| self.snapshot_path(&entry.id));
        if let Some(path) = &snapshot
            && !path.exists()
        {
            let msg = "the queued snapshot file is missing; remove this entry and queue the build again".to_string();
            entry.status = Status::Rejected;
            entry.last_error = Some(msg.clone());
            let _ = self.save(&entry);
            return Outcome::Rejected(msg);
        }
        // The profile may point at another machine than when this was queued: never send a build to a
        // worker that cannot run it. An unreachable worker falls through to `send`, which reports and
        // classifies that failure.
        if let Ok(info) = api.worker().await
            && let Some(msg) = crate::target_refusal(entry.target(), entry.framework(), entry.platform, &info)
        {
            entry.status = Status::Rejected;
            entry.last_error = Some(msg.clone());
            let _ = self.save(&entry);
            return Outcome::Rejected(msg);
        }
        match send(api, &entry, snapshot.as_deref(), progress).await {
            Ok((job, replayed)) => {
                self.record_sent(&entry, &job, replayed);
                let _ = std::fs::remove_dir_all(self.entry_dir(&entry.id));
                Outcome::Sent {
                    job: Box::new(job),
                    replayed,
                }
            }
            Err(err) => {
                let err = err.error;
                let msg = err.to_string();
                entry.last_error = Some(msg.clone());
                let outcome = if err.is_forbidden() {
                    // The worker's message carries the grant command.
                    Outcome::Forbidden(msg)
                } else if err.is_auth() {
                    Outcome::AuthRevoked(msg)
                } else if is_permanent(&err) {
                    entry.status = Status::Rejected;
                    Outcome::Rejected(msg)
                } else {
                    Outcome::Retry(msg)
                };
                let _ = self.save(&entry);
                outcome
            }
        }
    }
}

/// A refusal a retry will not fix. Anything unclear (unreachable, busy, server trouble) is retried.
fn is_permanent(err: &ClientError) -> bool {
    matches!(err, ClientError::Api { status, .. }
        if (400..500).contains(status) && !matches!(*status, 401 | 403 | 408 | 429))
}

/// A failed [`send`]: the error, and whether it happened while the snapshot was being uploaded
/// (the command line maps that to its own exit code).
#[derive(Debug)]
pub struct SendError {
    pub uploading: bool,
    pub error: ClientError,
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}

/// Registers the project, creates the job (idempotent on `entry.idempotency_key`), uploads the snapshot
/// and commits. Returns the job and whether the worker already had it. Safe to call again after any failure.
pub async fn send(
    api: &ApiClient,
    entry: &Entry,
    snapshot: Option<&Path>,
    progress: &mut dyn FnMut(&str),
) -> std::result::Result<(JobView, bool), SendError> {
    let fail = |error: ClientError| SendError {
        uploading: false,
        error,
    };
    api.register_project(&entry.manifest_yaml).await.map_err(fail)?;
    let (job, created) = api
        .create_job(&entry.idempotency_key, &entry.request)
        .await
        .map_err(fail)?;
    if job.state != JobState::Created {
        // Committed by an earlier attempt (a crash after the commit, or another sender): done.
        return Ok((job, !created));
    }
    if let (Some(path), Some(meta)) = (snapshot, entry.snapshot.as_ref()) {
        progress(&format!(
            "Uploading source snapshot ({} files, {} MiB compressed)...",
            meta.files,
            meta.size / MB
        ));
        if let Err(err) = api.upload_snapshot(job.id, path, &meta.sha256, meta.size).await {
            // Another sender may have finished the job meanwhile: the upload is then refused because
            // the job is no longer CREATED, which is a delivery, not a failure.
            if err.api_code() == Some("invalid_transition") {
                let now = api.job(job.id).await.map_err(fail)?;
                if now.state != JobState::Created {
                    return Ok((now, true));
                }
            }
            return Err(SendError {
                uploading: true,
                error: err,
            });
        }
    }
    let committed = api
        .commit_job(job.id, entry.snapshot.as_ref().map(|m| m.sha256.as_str()))
        .await
        .map_err(fail)?;
    Ok((committed, !created))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jbb_core::Target;

    fn request() -> CreateJobRequest {
        CreateJobRequest {
            project_id: "p".into(),
            target: Target::Build,
            version: None,
            build_number: None,
            snapshot_sha256: Some("a".repeat(64)),
            adapter_options: None,
        }
    }

    fn snapshot_file(dir: &Path, bytes: usize) -> (PathBuf, SnapshotMeta) {
        let path = dir.join("src.zst");
        std::fs::write(&path, vec![7u8; bytes]).unwrap();
        (
            path,
            SnapshotMeta {
                sha256: "a".repeat(64),
                size: bytes as u64,
                files: 3,
            },
        )
    }

    fn limits() -> Limits {
        Limits {
            max_entry_bytes: 1000,
            max_total_bytes: 1500,
            ttl_secs: 100,
            disk_headroom_bytes: 0,
        }
    }

    #[test]
    fn an_entry_carries_its_target_and_framework_for_the_capability_check() {
        let unity = "schemaVersion: 1\nproject: {id: demo-game, name: Demo Game, framework: unity, bundleId: com.example.demo}\nsource: {mode: unity-export}\nunity: {projectVersion: 6000.0.23f1}\nbuild: {version: \"1.0\", entry: Unity-iPhone.xcodeproj, scheme: Unity-iPhone}\nsigning: {profileRef: local, mode: automatic}\ndistribution: {target: build}\n";
        let mut req = request();
        req.target = Target::ExportIos;
        let e = Entry::draft("win", unity, req, "k", None, 10);
        assert_eq!(e.target(), Target::ExportIos);
        assert_eq!(e.framework(), jbb_core::Framework::Unity);
        let broken = Entry::draft("win", "not a manifest", request(), "k2", None, 10);
        assert_eq!(broken.framework(), jbb_core::Framework::NativeIos);
        assert_eq!(broken.target(), Target::Build);
    }

    #[test]
    fn an_entry_written_before_chains_existed_still_loads_and_does_not_write_the_field() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::new(dir.path(), limits());
        let entry = outbox.enqueue("mac", "y", request(), "old-1", None).unwrap();
        let path = outbox.entry_path(&entry.id);
        let json = std::fs::read_to_string(&path).unwrap();
        assert!(!json.contains("chain"), "{json}");
        let listing = outbox.list();
        assert_eq!(listing.entries.len(), 1);
        assert!(listing.entries[0].chain.is_none());
        assert!(listing.unreadable.is_empty());
    }

    #[test]
    fn a_chain_entry_remembers_its_chain_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::new(dir.path(), limits());
        let mut req = request();
        req.target = Target::ExportIos;
        let chain = ChainRef {
            id: "0".repeat(8) + "-0000-0000-0000-000000000000",
            stage: "export".into(),
        };
        let entry = outbox
            .enqueue_for_chain("windows", "y", req, "chain-k-export-1", None, Some(chain.clone()))
            .unwrap();
        assert_eq!(entry.chain.as_ref(), Some(&chain));
        let again = Outbox::new(dir.path(), limits()).list();
        assert_eq!(again.entries[0].chain.as_ref(), Some(&chain));
        assert_eq!(again.entries[0].target(), Target::ExportIos);
    }

    #[test]
    fn enqueue_stores_the_request_and_the_snapshot_and_lists_it() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::new(dir.path(), limits());
        let (src, meta) = snapshot_file(dir.path(), 600);
        let entry = outbox
            .enqueue("mac", "yaml: 1", request(), "key-1", Some((&src, meta)))
            .unwrap();
        assert_eq!(entry.status, Status::Queued);
        assert_eq!(entry.expires_at - entry.queued_at, 100);
        assert_eq!(std::fs::read(outbox.snapshot_path(&entry.id)).unwrap().len(), 600);
        let listing = outbox.list();
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].idempotency_key, "key-1");
        assert_eq!(listing.entries[0].profile, "mac");
        assert_eq!(outbox.total_bytes(), 600);
        // The saved file holds no secret: a profile name, never a token.
        let json = std::fs::read_to_string(outbox.entry_path(&entry.id)).unwrap();
        assert!(!json.to_lowercase().contains("token"), "{json}");
    }

    #[test]
    fn limits_refuse_with_a_message_naming_the_limit_and_leave_the_queue_alone() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::new(dir.path(), limits());
        let (big, meta) = snapshot_file(dir.path(), 1200);
        let err = outbox
            .enqueue("mac", "y", request(), "k", Some((&big, meta)))
            .unwrap_err();
        assert!(err.to_string().contains("limit for one queued build"), "{err}");

        let (a, ma) = snapshot_file(dir.path(), 900);
        let first = outbox.enqueue("mac", "y", request(), "k1", Some((&a, ma))).unwrap();
        let (b, mb) = snapshot_file(dir.path(), 900);
        let err = outbox.enqueue("mac", "y", request(), "k2", Some((&b, mb))).unwrap_err();
        assert!(err.to_string().contains("would pass the"), "{err}");
        // The first entry is intact and no partial directory is left behind.
        let listing = outbox.list();
        assert_eq!(listing.entries.len(), 1);
        assert!(listing.unreadable.is_empty());
        assert_eq!(std::fs::read(outbox.snapshot_path(&first.id)).unwrap().len(), 900);
    }

    #[test]
    fn low_disk_space_is_refused_without_touching_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::new(
            dir.path(),
            Limits {
                disk_headroom_bytes: u64::MAX / 2,
                ..limits()
            },
        );
        let (src, meta) = snapshot_file(dir.path(), 10);
        let err = outbox
            .enqueue("mac", "y", request(), "k", Some((&src, meta)))
            .unwrap_err();
        assert!(err.to_string().contains("free on this disk"), "{err}");
        assert!(outbox.list().entries.is_empty());
    }

    #[test]
    fn an_unfinished_enqueue_leaves_no_entry_and_is_swept() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::new(dir.path(), limits());
        let ghost = outbox.entry_dir(&uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&ghost).unwrap();
        std::fs::write(ghost.join("snapshot.zst.part"), b"half").unwrap();
        assert_eq!(outbox.list().unreadable.len(), 1, "shown, not silently ignored");
        outbox.enqueue("mac", "y", request(), "k", None).unwrap();
        assert!(!ghost.exists(), "swept on the next enqueue");
        assert!(outbox.list().unreadable.is_empty());
    }

    #[test]
    fn entries_expire_but_are_kept_and_remove_is_the_only_way_out() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::new(dir.path(), limits());
        let e = outbox.enqueue("mac", "y", request(), "k", None).unwrap();
        assert!(!e.is_expired(e.queued_at + 99));
        assert!(e.is_expired(e.queued_at + 100));
        assert!(outbox.remove("not-an-id").is_err(), "no path tricks");
        assert!(outbox.remove("../../etc").is_err());
        assert!(outbox.remove(&e.id).unwrap());
        assert!(!outbox.remove(&e.id).unwrap());
        assert!(outbox.list().entries.is_empty());
    }

    #[test]
    fn only_clear_refusals_are_permanent() {
        let api = |status: u16| ClientError::Api {
            status,
            envelope: Box::new(jbb_protocol::ErrorEnvelope {
                code: "x".into(),
                message: "m".into(),
                stage: None,
                retryable: false,
                details: None,
            }),
        };
        assert!(is_permanent(&api(409)));
        assert!(is_permanent(&api(400)));
        for transient in [401, 403, 408, 429, 500, 503, 507] {
            assert!(!is_permanent(&api(transient)), "{transient}");
        }
        assert!(!is_permanent(&ClientError::Transport("down".into())));
    }

    #[test]
    fn limits_can_be_set_from_the_environment() {
        let l = Limits::from_lookup(|_| None);
        assert_eq!(l, Limits::default());
        assert_eq!(l.ttl_secs, 7 * 86_400);
        let set = Limits::from_lookup(|k| match k {
            "JBB_QUEUE_MAX_ENTRY_MB" => Some("100".into()),
            "JBB_QUEUE_MAX_TOTAL_MB" => Some(" 250 ".into()),
            "JBB_QUEUE_TTL_DAYS" => Some("3".into()),
            _ => None,
        });
        assert_eq!(set.max_entry_bytes, 100 * MB);
        assert_eq!(set.max_total_bytes, 250 * MB);
        assert_eq!(set.ttl_secs, 3 * 86_400);
        // Garbage keeps the default instead of disabling the limit.
        let bad = Limits::from_lookup(|_| Some("lots".into()));
        assert_eq!(bad, Limits::default());
    }
}
