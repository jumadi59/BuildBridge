use crate::adapter::{AdapterRegistry, Artifacts, BuildAdapter, BuildContext, BuildError};
use crate::disk;
use crate::distribute::{DeployContext, Distributor, ReleaseError, ReleaseReport, ReleaseRequest, ResumeMode};
use crate::events::{EventSink, SinkLimits};
use crate::job::{JobConfig, JobSecretSource, JobSpec};
use crate::runner::{Runner, RunnerError};
use crate::workspace::ManagedRoot;
use jbb_core::{ErrorCode, JobId, JobState, LogLevel, Target};
use jbb_database::{CancelOutcome, Db, DbError, JobRecord, NewArtifact, Transition};
use jbb_security::{Redactor, sanitize_line};
use jbb_transfer::{TransferError, UnpackLimits};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const HASH_BUFFER_BYTES: usize = 256 * 1024;
const MAX_ERROR_MESSAGE_BYTES: usize = 1024;
const JANITOR_INTERVAL: Duration = Duration::from_secs(600);
/// How often the job's secret values are read before the job is failed, and the pause between tries.
const SECRET_LOAD_ATTEMPTS: u32 = 3;
const SECRET_LOAD_RETRY_DELAY: Duration = Duration::from_millis(150);

#[derive(Clone, Debug)]
pub struct OrchestratorConfig {
    pub min_free_bytes: u64,
    /// Wall-clock limit for all local stages of one job.
    pub job_timeout: Duration,
    /// Fallback wake-up interval when no queue notification arrives.
    pub poll_interval: Duration,
    /// Allowlisted tools: name -> absolute program path.
    pub tools: HashMap<String, PathBuf>,
    pub kill_grace: Duration,
    pub sink_limits: SinkLimits,
    /// Keep failed workspaces for inspection (pruned by retention policy later).
    pub keep_failed_workspaces: bool,
    /// Limits applied when extracting an uploaded source snapshot.
    pub snapshot_limits: UnpackLimits,
    /// Jobs left in CREATED (never committed) for longer than this are cancelled
    /// and their uploaded snapshot is deleted.
    pub created_ttl: Duration,
    /// Source snapshots of failed and cancelled jobs are kept this long for `retry`.
    pub failed_snapshot_ttl: Duration,
    /// How long the pipeline waits for an adapter's [`BuildAdapter::cleanup_secrets`] after a job ended without
    /// artifacts; past it the whole workspace is deleted.
    pub secret_cleanup_timeout: Duration,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            min_free_bytes: 15 * 1024 * 1024 * 1024,
            job_timeout: Duration::from_secs(3600),
            poll_interval: Duration::from_secs(2),
            tools: HashMap::new(),
            kill_grace: Duration::from_secs(5),
            sink_limits: SinkLimits::default(),
            keep_failed_workspaces: true,
            snapshot_limits: UnpackLimits::default(),
            created_ttl: Duration::from_secs(24 * 3600),
            failed_snapshot_ttl: Duration::from_secs(48 * 3600),
            secret_cleanup_timeout: Duration::from_secs(60),
        }
    }
}

struct Inner {
    db: Db,
    adapters: AdapterRegistry,
    root: ManagedRoot,
    cfg: OrchestratorConfig,
    redactor: Arc<Redactor>,
    tools: Arc<HashMap<String, PathBuf>>,
    wake: Notify,
    active: Mutex<HashMap<JobId, CancellationToken>>,
    distributor: OnceLock<Arc<dyn Distributor>>,
    secret_source: OnceLock<Arc<dyn JobSecretSource>>,
    /// Jobs with a running deployment task (one per job).
    deploying: Mutex<HashSet<JobId>>,
    deploy_tasks: Mutex<Vec<JoinHandle<()>>>,
    shutdown: CancellationToken,
}

/// Owns the queue loop and exposes the control surface (cancel/retry/notify)
/// to the API layer. Cheap to clone.
#[derive(Clone)]
pub struct Orchestrator {
    inner: Arc<Inner>,
}

/// Why a job stopped before completing.
enum Failure {
    Cancelled,
    Interrupted,
    Error { code: ErrorCode, message: String },
}

impl Failure {
    fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Error {
            code,
            message: message.into(),
        }
    }
}

impl Orchestrator {
    pub fn new(
        db: Db,
        adapters: AdapterRegistry,
        root: ManagedRoot,
        cfg: OrchestratorConfig,
        redactor: Redactor,
    ) -> Self {
        let tools = Arc::new(cfg.tools.clone());
        Self {
            inner: Arc::new(Inner {
                db,
                adapters,
                root,
                cfg,
                redactor: Arc::new(redactor),
                tools,
                wake: Notify::new(),
                active: Mutex::new(HashMap::new()),
                distributor: OnceLock::new(),
                secret_source: OnceLock::new(),
                deploying: Mutex::new(HashSet::new()),
                deploy_tasks: Mutex::new(Vec::new()),
                shutdown: CancellationToken::new(),
            }),
        }
    }

    pub fn adapters(&self) -> &AdapterRegistry {
        &self.inner.adapters
    }

    pub fn root(&self) -> &ManagedRoot {
        &self.inner.root
    }

    pub fn db(&self) -> &Db {
        &self.inner.db
    }

    pub fn config(&self) -> &OrchestratorConfig {
        &self.inner.cfg
    }

    /// Whether a deployment task is currently running for the job.
    pub fn is_deploying(&self, id: JobId) -> bool {
        self.inner.deploying.lock().map(|s| s.contains(&id)).unwrap_or(true)
    }

    /// Installs the distribution backend (enables `testflight` jobs). Call once at start-up.
    pub fn set_distributor(&self, d: Arc<dyn Distributor>) {
        let _ = self.inner.distributor.set(d);
    }

    /// Installs the per-job secret source (Android keystore passwords). Call once at start-up.
    pub fn set_secret_source(&self, source: Arc<dyn JobSecretSource>) {
        let _ = self.inner.secret_source.set(source);
    }

    /// The redactor for one job: the base redactor plus the job's own secret values. `Err` (a secret-free message)
    /// when the source says the values exist but cannot be read, even after a few tries: the job must not run with a
    /// redactor that lacks its passwords.
    async fn job_redactor(&self, job: &JobRecord) -> Result<Arc<Redactor>, String> {
        let Some(source) = self.inner.secret_source.get() else {
            return Ok(Arc::clone(&self.inner.redactor));
        };
        let Ok(config) = serde_json::from_str::<JobConfig>(&job.config_json) else {
            return Ok(Arc::clone(&self.inner.redactor));
        };
        let mut attempt = 1;
        let values = loop {
            match source.load(&config.manifest).await {
                Ok(v) => break v,
                Err(e) if attempt >= SECRET_LOAD_ATTEMPTS => return Err(e),
                Err(_) => {
                    attempt += 1;
                    tokio::time::sleep(SECRET_LOAD_RETRY_DELAY).await;
                }
            }
        };
        if values.secrets.is_empty() && values.passwords.is_empty() {
            return Ok(Arc::clone(&self.inner.redactor));
        }
        Ok(Arc::new(
            self.inner
                .redactor
                .with_secrets(values.secrets)
                .with_passwords(values.passwords),
        ))
    }

    pub fn distributor(&self) -> Option<&Arc<dyn Distributor>> {
        self.inner.distributor.get()
    }

    /// Marks the job as having a deployment task, before its state changes, so
    /// watchers never see a deployment-phase job without a task.
    fn reserve_deployment(&self, id: JobId) -> Result<Arc<dyn Distributor>, DbError> {
        let Some(dist) = self.inner.distributor.get().cloned() else {
            return Err(DbError::conflict(
                ErrorCode::UnsupportedTarget,
                "this worker has no distribution backend configured",
            ));
        };
        let mut set = self
            .inner
            .deploying
            .lock()
            .map_err(|_| DbError::Corrupt("deployment registry poisoned".into()))?;
        if !set.insert(id) {
            return Err(DbError::conflict(
                ErrorCode::Conflict,
                "a deployment task is already running for this job",
            ));
        }
        Ok(dist)
    }

    fn release_deployment(&self, id: JobId) {
        if let Ok(mut set) = self.inner.deploying.lock() {
            set.remove(&id);
        }
    }

    fn spawn_deployment(&self, id: JobId, mode: ResumeMode, dist: Arc<dyn Distributor>) {
        let this = self.clone();
        let handle = tokio::spawn(async move {
            this.deploy_job(id, mode, dist).await;
            this.release_deployment(id);
        });
        if let Ok(mut tasks) = self.inner.deploy_tasks.lock() {
            tasks.retain(|h| !h.is_finished());
            tasks.push(handle);
        }
    }

    /// Starts (or continues) the Apple-side work of a job as a detached task.
    /// Fails when a task for the job is already running.
    pub fn start_deployment(&self, id: JobId, mode: ResumeMode) -> Result<(), DbError> {
        let dist = self.reserve_deployment(id)?;
        self.spawn_deployment(id, mode, dist);
        Ok(())
    }

    /// Operator-triggered continuation: `NEEDS_ACTION`, `UPLOAD_UNCERTAIN` or a
    /// stalled `APPLE_PROCESSING`/`DISTRIBUTING` job.
    pub async fn resume(&self, id: JobId, reupload: bool) -> Result<JobRecord, DbError> {
        let job = self.inner.db.get_job(id).await?;
        if !matches!(
            job.state,
            JobState::NeedsAction | JobState::UploadUncertain | JobState::AppleProcessing | JobState::Distributing
        ) {
            return Err(DbError::conflict(
                ErrorCode::InvalidTransition,
                format!(
                    "job is {}; only NEEDS_ACTION, UPLOAD_UNCERTAIN, APPLE_PROCESSING or DISTRIBUTING jobs can be resumed",
                    job.state
                ),
            ));
        }
        let mode = if reupload {
            ResumeMode::Reupload
        } else {
            ResumeMode::Resume
        };
        self.start_deployment(id, mode)?;
        Ok(job)
    }

    /// Sends the build of a finished TestFlight job to App Store review (or, without
    /// `confirm`, reports what would happen). Never triggered by a build itself.
    pub async fn release(
        &self,
        id: JobId,
        whats_new: Option<String>,
        confirm: bool,
    ) -> Result<(JobRecord, ReleaseReport), ReleaseError> {
        let job = self.inner.db.get_job(id).await?;
        if job.target != Target::Testflight || job.state != JobState::TestflightReady {
            return Err(DbError::conflict(
                ErrorCode::InvalidTransition,
                format!(
                    "job is {} ({}); only a TESTFLIGHT_READY testflight job can be sent to review",
                    job.state,
                    job.target.as_str()
                ),
            )
            .into());
        }
        let Some(dist) = self.inner.distributor.get().cloned() else {
            return Err(DbError::conflict(
                ErrorCode::UnsupportedTarget,
                "this worker has no distribution backend configured",
            )
            .into());
        };
        let config: JobConfig =
            serde_json::from_str(&job.config_json).map_err(|e| DbError::Corrupt(format!("job config: {e}")))?;
        let build_number = job
            .build_number
            .ok_or_else(|| DbError::Corrupt("the job has no build number".into()))?;
        let req = ReleaseRequest {
            profile_ref: config.manifest.signing.profile_ref.clone(),
            bundle_id: config.manifest.project.bundle_id.clone(),
            version: job.version.clone(),
            build_number,
            whats_new,
            confirm,
        };
        let report = dist.release(req).await.map_err(ReleaseError::Apple)?;
        Ok((job, report))
    }

    async fn deploy_job(&self, id: JobId, mode: ResumeMode, dist: Arc<dyn Distributor>) {
        let db = &self.inner.db;
        let prepared = async {
            let job = db.get_job(id).await.map_err(|e| e.to_string())?;
            let config: JobConfig = serde_json::from_str(&job.config_json).map_err(|e| e.to_string())?;
            let artifacts = db.list_artifacts(id).await.map_err(|e| e.to_string())?;
            let ipa = artifacts
                .iter()
                .find(|a| a.kind == "ipa")
                .map(|a| self.inner.root.artifacts_dir().join(&a.rel_path))
                .ok_or_else(|| "the job has no stored IPA".to_string())?;
            Ok::<_, String>((job, config, ipa))
        }
        .await;
        let (job, config, ipa) = match prepared {
            Ok(v) => v,
            Err(msg) => {
                tracing::error!(job_id = %id, error = %msg, "cannot start deployment");
                if let Ok(job) = db.get_job(id).await
                    && !job.state.is_terminal()
                    && job.state.can_transition_to(JobState::Failed)
                {
                    let t = Transition::new(id, job.state, JobState::Failed, "Cannot start deployment")
                        .with_error(ErrorCode::Internal.as_str(), self.safe_message(&msg));
                    let _ = db.transition(&t).await;
                }
                return;
            }
        };
        let (sink, writer) = EventSink::spawn(
            db.clone(),
            id,
            Arc::clone(&self.inner.redactor),
            self.inner.cfg.sink_limits,
        );
        let events = sink.with_stage(job.state);
        let ctx = DeployContext {
            db: db.clone(),
            job,
            config,
            ipa,
            events,
            cancel: self.inner.shutdown.child_token(),
            mode,
        };
        let task = tokio::spawn(async move { dist.deploy(ctx).await });
        if let Err(e) = task.await {
            tracing::error!(job_id = %id, error = %e, "deployment task panicked");
        }
        sink.flush().await;
        writer.finish().await;
        if matches!(db.get_job(id).await, Ok(j) if matches!(j.state, JobState::Completed | JobState::TestflightReady)) {
            self.remove_snapshot(id).await;
        }
    }

    /// Waits (bounded) for detached deployment tasks after shutdown was requested.
    async fn join_deployments(&self) {
        let handles: Vec<_> = self
            .inner
            .deploy_tasks
            .lock()
            .map(|mut t| std::mem::take(&mut *t))
            .unwrap_or_default();
        for h in handles {
            let _ = tokio::time::timeout(Duration::from_secs(10), h).await;
        }
    }

    /// Tells the loop that a job was queued.
    pub fn notify_queued(&self) {
        self.inner.wake.notify_one();
    }

    /// Cancels a job: idle jobs immediately, running jobs by signalling their
    /// process tree. Returns once the request is durably recorded.
    pub async fn cancel(&self, id: JobId) -> Result<(JobRecord, CancelOutcome), DbError> {
        let result = self.inner.db.request_cancel(id).await?;
        // A job that was never queued cannot be retried from its upload; free it now.
        if result.0.state == JobState::Cancelled && result.0.queued_at.is_none() {
            self.remove_snapshot(id).await;
        }
        if result.1 == CancelOutcome::Requested {
            let token = self.inner.active.lock().ok().and_then(|m| m.get(&id).cloned());
            if let Some(token) = token {
                token.cancel();
            }
        }
        Ok(result)
    }

    /// Explicit retry of an interrupted job.
    pub async fn retry(&self, id: JobId) -> Result<JobRecord, DbError> {
        let job = self.inner.db.requeue_interrupted(id).await?;
        self.notify_queued();
        Ok(job)
    }

    /// Explicit retry of the upload of a failed or cancelled TestFlight job: same job, IPA and
    /// build number. Apple is asked first, so a build it already has is not sent again.
    pub async fn retry_upload(&self, id: JobId) -> Result<JobRecord, DbError> {
        // Reserved first: a second caller (or a still finishing task) is refused here.
        let dist = self.reserve_deployment(id)?;
        let reopened = async {
            let job = self.inner.db.get_job(id).await?;
            let config: JobConfig =
                serde_json::from_str(&job.config_json).map_err(|e| DbError::Corrupt(format!("job config: {e}")))?;
            self.inner
                .db
                .ensure_deployment(
                    id,
                    &config.manifest.signing.profile_ref,
                    config.manifest.distribution.beta_group_ref.as_deref(),
                )
                .await?;
            self.inner.db.reopen_for_upload(id).await
        }
        .await;
        match reopened {
            Ok(job) => {
                self.spawn_deployment(id, ResumeMode::Reupload, dist);
                Ok(job)
            }
            Err(e) => {
                self.release_deployment(id);
                Err(e)
            }
        }
    }

    /// Gives job `to` the source snapshot archive of job `from` (a hard link when possible).
    pub async fn link_snapshot(&self, from: JobId, to: JobId) -> std::io::Result<()> {
        let source = self.inner.root.snapshot_path(from);
        let dest = self.inner.root.snapshot_path(to);
        match tokio::fs::hard_link(&source, &dest).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(_) => tokio::fs::copy(&source, &dest).await.map(|_| ()),
        }
    }

    /// Requests a graceful stop: the running job (if any) is interrupted and
    /// the loop exits.
    pub fn shutdown(&self) {
        self.inner.shutdown.cancel();
        self.inner.wake.notify_one();
    }

    pub fn is_shutting_down(&self) -> bool {
        self.inner.shutdown.is_cancelled()
    }

    /// Recovers after a restart, then processes the queue until shutdown.
    pub async fn run(&self) -> Result<(), DbError> {
        let recovered = self.inner.db.recover_interrupted().await?;
        for (id, state) in &recovered {
            tracing::warn!(job_id = %id, state = %state, "recovered job after restart");
        }
        tracing::info!("orchestrator started");
        if self.inner.distributor.get().is_some() {
            for state in [
                JobState::UploadUncertain,
                JobState::AppleProcessing,
                JobState::Distributing,
            ] {
                let ids = self
                    .inner
                    .db
                    .list_jobs_in_states(&[state.as_str()])
                    .await
                    .unwrap_or_default();
                for id in ids {
                    tracing::info!(job_id = %id, state = %state, "resuming deployment after restart");
                    if let Err(e) = self.start_deployment(id, ResumeMode::Resume) {
                        tracing::warn!(job_id = %id, error = %e, "could not resume deployment");
                    }
                }
            }
        }
        let mut last_janitor: Option<Instant> = None;
        while !self.inner.shutdown.is_cancelled() {
            if last_janitor.is_none_or(|t| t.elapsed() >= JANITOR_INTERVAL) {
                last_janitor = Some(Instant::now());
                self.expire_stale_uploads().await;
                self.expire_snapshots().await;
            }
            match self.inner.db.claim_next_job().await {
                Ok(Some(job)) => self.process(job).await,
                Ok(None) => {
                    tokio::select! {
                        () = self.inner.wake.notified() => {}
                        () = tokio::time::sleep(self.inner.cfg.poll_interval) => {}
                        () = self.inner.shutdown.cancelled() => {}
                    }
                }
                Err(err) => {
                    tracing::error!(error = %err, "failed to claim next job");
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs(1)) => {}
                        () = self.inner.shutdown.cancelled() => {}
                    }
                }
            }
        }
        self.join_deployments().await;
        tracing::info!("orchestrator stopped");
        Ok(())
    }

    async fn process(&self, job: JobRecord) {
        let id = job.id;
        let token = self.inner.shutdown.child_token();
        if let Ok(mut active) = self.inner.active.lock() {
            active.insert(id, token.clone());
        }
        // A cancel that raced the claim is visible in the DB flag.
        if matches!(self.inner.db.get_job(id).await, Ok(j) if j.cancel_requested) {
            token.cancel();
        }

        let this = self.clone();
        let run = tokio::spawn(async move { this.run_job(job, token).await });
        if let Err(join_err) = run.await {
            // An adapter panicked: fail the job instead of taking the agent down.
            tracing::error!(job_id = %id, error = %join_err, "job task panicked");
            self.fail_after_panic(id).await;
        }
        if let Ok(mut active) = self.inner.active.lock() {
            active.remove(&id);
        }
    }

    async fn fail_after_panic(&self, id: JobId) {
        let Ok(job) = self.inner.db.get_job(id).await else {
            return;
        };
        if job.state.is_terminal() {
            return;
        }
        let t = Transition::new(id, job.state, JobState::Failed, "Internal error while running the job")
            .with_error(ErrorCode::Internal.as_str(), "internal error: the build task crashed");
        if let Err(err) = self.inner.db.transition(&t).await {
            tracing::error!(job_id = %id, error = %err, "could not record job failure");
        }
    }

    async fn run_job(&self, job: JobRecord, token: CancellationToken) {
        let id = job.id;
        let db = &self.inner.db;
        let (redactor, secrets_error) = match self.job_redactor(&job).await {
            Ok(r) => (r, None),
            Err(message) => (Arc::clone(&self.inner.redactor), Some(message)),
        };
        let (sink, writer) = EventSink::spawn(db.clone(), id, Arc::clone(&redactor), self.inner.cfg.sink_limits);

        let mut cur = job.state; // PREFLIGHT after claim
        let outcome = match secrets_error {
            // Fail closed before anything is built: see [`Orchestrator::job_redactor`].
            Some(message) => Err(Failure::error(ErrorCode::PreflightFailed, message)),
            None => self.stages(&job, &sink, &token, &mut cur).await,
        };
        // Drain every log line first so the final stage event is always last.
        sink.flush().await;
        writer.finish().await;

        let final_state;
        let mut handoff = false;
        let transition = match outcome {
            Ok(()) if job.target == Target::Testflight => {
                // Leaving ARTIFACTS_READY frees the compile slot; Apple-side
                // work continues in its own task.
                handoff = true;
                final_state = JobState::Uploading;
                Transition::new(
                    id,
                    cur,
                    JobState::Uploading,
                    "Build finished; handing over to distribution",
                )
            }
            Ok(()) => {
                final_state = JobState::Completed;
                Transition::new(id, cur, JobState::Completed, "Build completed")
            }
            Err(Failure::Cancelled) => {
                final_state = JobState::Cancelled;
                Transition::new(id, cur, JobState::Cancelled, "Build cancelled")
                    .with_error(ErrorCode::Cancelled.as_str(), "Cancelled by request")
                    .level(LogLevel::Warn)
            }
            Err(Failure::Interrupted) => {
                final_state = JobState::Interrupted;
                Transition::new(id, cur, JobState::Interrupted, "Agent shutting down; job interrupted")
                    .with_error(
                        ErrorCode::Interrupted.as_str(),
                        "Agent shut down while the job was running; retry to re-queue it",
                    )
                    .level(LogLevel::Warn)
            }
            Err(Failure::Error { code, message }) => {
                final_state = JobState::Failed;
                let message = sanitize_line(&redactor.redact(&message), MAX_ERROR_MESSAGE_BYTES);
                Transition::new(id, cur, JobState::Failed, format!("Build failed: {message}"))
                    .with_error(code.as_str(), message)
            }
        };
        // Hand-over: register the deployment task and its row *before* the state
        // flips, so nobody observes UPLOADING without one.
        let reserved = if handoff {
            if let Ok(config) = serde_json::from_str::<JobConfig>(&job.config_json) {
                let _ = db
                    .ensure_deployment(
                        id,
                        &config.manifest.signing.profile_ref,
                        config.manifest.distribution.beta_group_ref.as_deref(),
                    )
                    .await;
            }
            self.reserve_deployment(id).ok()
        } else {
            None
        };
        let recorded = db.transition(&transition).await;
        if let Err(err) = &recorded {
            tracing::error!(job_id = %id, error = %err, "failed to record final job state");
        }
        if let Some(dist) = reserved {
            if recorded.is_ok() {
                self.spawn_deployment(id, ResumeMode::Fresh, dist);
            } else {
                self.release_deployment(id);
            }
        }

        // Otherwise kept: retry needs it (the janitor removes it after the TTL).
        if final_state == JobState::Completed {
            self.remove_snapshot(id).await;
        }

        let keep = final_state == JobState::Failed && self.inner.cfg.keep_failed_workspaces;
        if !keep && let Err(err) = self.inner.root.remove_workspace(id).await {
            tracing::warn!(job_id = %id, error = %err, "workspace cleanup failed");
        }
    }

    fn safe_message(&self, message: &str) -> String {
        sanitize_line(&self.inner.redactor.redact(message), MAX_ERROR_MESSAGE_BYTES)
    }

    async fn advance(&self, job: JobId, cur: &mut JobState, to: JobState, message: &str) -> Result<(), Failure> {
        let t = Transition::new(job, *cur, to, message);
        self.inner
            .db
            .transition(&t)
            .await
            .map_err(|e| Failure::error(ErrorCode::Internal, format!("could not advance job to {to}: {e}")))?;
        *cur = to;
        Ok(())
    }

    /// Maps a stop condition to the right `Failure`.
    fn stop_reason(&self, token: &CancellationToken) -> Option<Failure> {
        if !token.is_cancelled() {
            return None;
        }
        Some(if self.inner.shutdown.is_cancelled() {
            Failure::Interrupted
        } else {
            Failure::Cancelled
        })
    }

    fn map_build_error(&self, err: BuildError, token: &CancellationToken, stage_code: ErrorCode) -> Failure {
        match err {
            BuildError::Cancelled | BuildError::Runner(RunnerError::Cancelled) => {
                self.stop_reason(token).unwrap_or(Failure::Cancelled)
            }
            BuildError::Timeout(d) | BuildError::Runner(RunnerError::Timeout(d)) => {
                Failure::error(ErrorCode::Timeout, format!("timed out after {}s", d.as_secs()))
            }
            BuildError::Invalid(m) => Failure::error(stage_code, m),
            BuildError::Failed { code, message } => {
                // Adapter codes are free-form; keep them but constrain the shape.
                let known = [ErrorCode::DiskLow, ErrorCode::PreflightFailed, ErrorCode::BuildFailed];
                match known.into_iter().find(|c| c.as_str() == code) {
                    Some(c) => Failure::error(c, message),
                    None => Failure::error(stage_code, format!("{code}: {message}")),
                }
            }
            BuildError::Runner(e) => Failure::error(ErrorCode::BuildFailed, e.to_string()),
            BuildError::Io(e) => Failure::error(ErrorCode::BuildFailed, format!("i/o error: {e}")),
        }
    }

    /// Runs an adapter call under the job deadline, cancelling it on timeout.
    async fn guarded<T>(
        &self,
        token: &CancellationToken,
        ctx_token: &CancellationToken,
        (deadline, limit): (Instant, Duration),
        fut: impl Future<Output = Result<T, BuildError>>,
    ) -> Result<T, BuildError> {
        tokio::pin!(fut);
        tokio::select! {
            r = &mut fut => r,
            () = tokio::time::sleep_until(deadline) => {
                ctx_token.cancel();
                // Give the adapter a bounded chance to clean up its processes.
                let grace = self.inner.cfg.kill_grace + Duration::from_secs(5);
                let _ = tokio::time::timeout(grace, &mut fut).await;
                let _ = token; // user/shutdown cancellation is observed via ctx_token's parent
                Err(BuildError::Timeout(limit))
            }
        }
    }

    async fn stages(
        &self,
        job: &JobRecord,
        sink: &EventSink,
        token: &CancellationToken,
        cur: &mut JobState,
    ) -> Result<(), Failure> {
        let id = job.id;

        // ---- Preflight ------------------------------------------------------
        let pre = sink.with_stage(JobState::Preflight);
        pre.info("Starting preflight checks").await;
        if let Some(f) = self.stop_reason(token) {
            return Err(f);
        }
        if job.target == Target::Testflight && self.inner.distributor.get().is_none() {
            return Err(Failure::error(
                ErrorCode::UnsupportedTarget,
                "this worker has no distribution backend configured for `testflight` jobs",
            ));
        }
        let config: JobConfig = serde_json::from_str(&job.config_json)
            .map_err(|e| Failure::error(ErrorCode::Internal, format!("stored job config is invalid: {e}")))?;
        let spec = Arc::new(JobSpec {
            job_id: id,
            project_id: job.project_id.clone(),
            version: job.version.clone(),
            // An export reserves no build number (stored NULL); the spec carries 0, which an exporter ignores.
            build_number: match (job.target, job.build_number) {
                (_, Some(n)) => n,
                (Target::ExportIos, None) => 0,
                (_, None) => return Err(Failure::error(ErrorCode::Internal, "job has no build number")),
            },
            target: job.target,
            manifest: config.manifest,
            adapter_options: config.adapter_options,
        });

        self.check_disk(&pre).await?;

        let framework = spec.manifest.project.framework;
        let platform = spec.manifest.build.platform;
        let adapter: Arc<dyn BuildAdapter> = self
            .inner
            .adapters
            .get_for(job.target, framework, platform)
            .ok_or_else(|| {
                Failure::error(
                    ErrorCode::AdapterUnavailable,
                    format!(
                        "no build adapter is registered for framework `{framework}` on `{}`",
                        platform.as_str()
                    ),
                )
            })?;

        let limit = effective_timeout(job.target, adapter.timeout(), self.inner.cfg.job_timeout);
        let deadline = (Instant::now() + limit, limit);

        let workspace = self
            .inner
            .root
            .create_workspace(id)
            .await
            .map_err(|e| Failure::error(ErrorCode::Internal, format!("cannot create workspace: {e}")))?;
        let ctx_token = token.child_token();
        let make_ctx = |stage: JobState| BuildContext {
            job: Arc::clone(&spec),
            workspace: workspace.clone(),
            events: sink.with_stage(stage),
            runner: Runner::new(
                Arc::clone(&self.inner.tools),
                workspace.dir().to_path_buf(),
                self.inner.cfg.kill_grace,
            )
            .with_scratch(workspace.scratch_dir().to_path_buf())
            .with_profile_dir(self.inner.root.path().join("profile")),
            cancel: ctx_token.clone(),
        };

        let result: Result<(), Failure> = async {
            let ctx = make_ctx(JobState::Preflight);
            pre.info(&format!("Validating with adapter `{}`", adapter.name())).await;
            self.guarded(token, &ctx_token, deadline, adapter.validate(&ctx))
                .await
                .map_err(|e| self.map_build_error(e, token, ErrorCode::PreflightFailed))?;
            if let Some(f) = self.stop_reason(token) {
                return Err(f);
            }
            sink.flush().await;
            self.advance(id, cur, JobState::Preparing, "Preflight passed").await?;

            // ---- Preparing ------------------------------------------------------
            let ctx = make_ctx(JobState::Preparing);
            if adapter.requires_snapshot() {
                let limits = adapter
                    .snapshot_limits(&spec, self.inner.cfg.snapshot_limits)
                    .map_err(|e| self.map_build_error(e, token, ErrorCode::BuildFailed))?;
                self.guarded(token, &ctx_token, deadline, self.extract_snapshot(job, &ctx, limits))
                    .await
                    .map_err(|e| self.map_build_error(e, token, ErrorCode::BuildFailed))?;
                if let Some(f) = self.stop_reason(token) {
                    return Err(f);
                }
            }
            self.guarded(token, &ctx_token, deadline, adapter.prepare(&ctx))
                .await
                .map_err(|e| self.map_build_error(e, token, ErrorCode::BuildFailed))?;
            if let Some(f) = self.stop_reason(token) {
                return Err(f);
            }
            sink.flush().await;
            self.advance(id, cur, JobState::Building, "Preparation finished")
                .await?;

            // ---- Building -------------------------------------------------------
            let ctx = make_ctx(JobState::Building);
            let artifacts = self
                .guarded(token, &ctx_token, deadline, adapter.build(&ctx))
                .await
                .map_err(|e| self.map_build_error(e, token, ErrorCode::BuildFailed))?;
            if let Some(f) = self.stop_reason(token) {
                return Err(f);
            }
            sink.flush().await;
            self.advance(id, cur, JobState::Packaging, "Build finished").await?;

            // ---- Packaging ------------------------------------------------------
            let pack = sink.with_stage(JobState::Packaging);
            self.publish_artifacts(id, &workspace, artifacts, &pack, token).await?;
            sink.flush().await;
            self.advance(id, cur, JobState::ArtifactsReady, "Artifacts ready")
                .await?;
            Ok(())
        }
        .await;

        if result.is_err() {
            // The adapter's futures may have been dropped (timeout, cancellation): remove what it generated that may hold
            // a secret before the workspace is kept for inspection or retry.
            let ctx = make_ctx(JobState::Building);
            let clean = tokio::time::timeout(self.inner.cfg.secret_cleanup_timeout, adapter.cleanup_secrets(&ctx))
                .await
                .unwrap_or_default();
            if !clean {
                tracing::warn!(job_id = %id, "secret cleanup did not finish; the job workspace is deleted");
                sink.with_stage(JobState::Building)
                    .warn("Could not delete everything the build generated that may hold signing values; the workspace is removed")
                    .await;
                if let Err(e) = self.inner.root.remove_workspace(id).await {
                    tracing::error!(job_id = %id, error = %e, "could not delete the workspace of a job whose secret cleanup failed");
                }
            }
        }
        result
    }

    /// Verifies the stored snapshot against its recorded hash, then extracts it
    /// into `workspace/src` on a blocking thread (cancellable).
    async fn extract_snapshot(
        &self,
        job: &JobRecord,
        ctx: &BuildContext,
        limits: UnpackLimits,
    ) -> Result<(), BuildError> {
        struct SetOnDrop(Arc<AtomicBool>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let expected = job
            .snapshot_hash
            .clone()
            .ok_or_else(|| BuildError::Invalid("this build needs a source snapshot but none was uploaded".into()))?;
        let archive = self.inner.root.snapshot_path(job.id);
        let dest = ctx.workspace.src_dir();
        let cancel = Arc::new(AtomicBool::new(false));
        let _guard = SetOnDrop(Arc::clone(&cancel));
        ctx.events.info("Verifying and extracting source snapshot").await;
        let started = Instant::now();
        let flag = Arc::clone(&cancel);
        let result = tokio::task::spawn_blocking(move || {
            let (sha, _) = jbb_transfer::sha256_file(&archive)?;
            if sha != expected {
                return Err(BuildError::failed(
                    "build_failed",
                    "stored snapshot does not match its recorded hash",
                ));
            }
            jbb_transfer::unpack(&archive, &dest, &limits, &flag).map_err(|e| match e {
                TransferError::Cancelled => BuildError::Cancelled,
                other => BuildError::failed("build_failed", format!("cannot extract source snapshot: {other}")),
            })
        })
        .await
        .map_err(|e| BuildError::failed("build_failed", format!("snapshot extraction task failed: {e}")))??;
        ctx.events
            .info(&format!(
                "Extracted {} files ({} bytes) in {} ms",
                result.files,
                result.bytes,
                started.elapsed().as_millis()
            ))
            .await;
        // A client that did not use the CLI may have sent credentials: Android signing uses the worker's keystore only,
        // and an `export-ios` job runs on a machine that must never hold Apple credentials (the Mac signs).
        let (set, what) = if ctx.job.target == Target::ExportIos {
            (
                jbb_transfer::ExcludeSet::only_apple_secrets(),
                "Apple signing or upload file(s) found in the uploaded snapshot; an export worker never holds Apple credentials",
            )
        } else if ctx.job.manifest.build.platform == jbb_core::Platform::Android {
            (
                jbb_transfer::ExcludeSet::only_android_secrets(),
                "signing file(s) found in the uploaded Android snapshot; signing uses the worker's keystore only",
            )
        } else {
            return Ok(());
        };
        let dest = ctx.workspace.src_dir();
        match tokio::task::spawn_blocking(move || set.remove_matching(&dest)).await {
            Ok(Ok(0)) => {}
            Ok(Ok(n)) => {
                ctx.events.warn(&format!("Removed {n} {what}")).await;
            }
            _ => {
                return Err(BuildError::failed(
                    "build_failed",
                    "could not remove credential files from the uploaded snapshot",
                ));
            }
        }
        Ok(())
    }

    /// Deletes a job's snapshot archive, partial upload and database row.
    pub async fn remove_snapshot(&self, id: JobId) {
        for path in [
            self.inner.root.snapshot_path(id),
            self.inner.root.snapshot_part_path(id),
        ] {
            if let Err(e) = tokio::fs::remove_file(&path).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(job_id = %id, error = %e, "could not remove snapshot file");
            }
        }
        if let Err(e) = self.inner.db.delete_snapshot(id).await {
            tracing::warn!(job_id = %id, error = %e, "could not delete snapshot record");
        }
    }

    /// Cancels jobs abandoned in CREATED past the TTL and frees their snapshots.
    /// Returns how many were expired.
    pub async fn expire_stale_uploads(&self) -> usize {
        let ttl = time::Duration::try_from(self.inner.cfg.created_ttl).unwrap_or(time::Duration::days(1));
        let cutoff = jbb_core::time_util::format_rfc3339(time::OffsetDateTime::now_utc() - ttl);
        let Ok(ids) = self.inner.db.list_stale_created(&cutoff, 100).await else {
            return 0;
        };
        let mut expired = 0;
        for id in ids {
            match self.cancel(id).await {
                Ok((job, _)) if job.state == JobState::Cancelled => {
                    tracing::info!(job_id = %id, "expired abandoned job");
                    expired += 1;
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(job_id = %id, error = %e, "could not expire job"),
            }
        }
        expired
    }

    /// Start-up cleanup of `incoming/`: partial uploads, and archives no retry can use any more
    /// (see [`Orchestrator::expire_snapshots`]). Returns the number of files removed.
    pub async fn sweep_incoming(&self) -> usize {
        self.sweep(true).await
    }

    /// Removes the snapshots of succeeded and unknown jobs, and of failed or cancelled jobs
    /// older than `failed_snapshot_ttl`. Returns the number of files removed.
    pub async fn expire_snapshots(&self) -> usize {
        self.sweep(false).await
    }

    /// `partials` only at start-up: later a `.part` file may be an upload in progress.
    async fn sweep(&self, partials: bool) -> usize {
        let mut removed = 0;
        let Ok(mut dir) = tokio::fs::read_dir(self.inner.root.incoming_dir()).await else {
            return 0;
        };
        while let Ok(Some(entry)) = dir.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".tar.zst.part") {
                if partials && tokio::fs::remove_file(entry.path()).await.is_ok() {
                    removed += 1;
                }
            } else if let Some(id) = name.strip_suffix(".tar.zst").and_then(|s| s.parse::<JobId>().ok()) {
                let stale = match self.inner.db.get_job(id).await {
                    Ok(j) => self.snapshot_expired(&j),
                    Err(DbError::NotFound(_)) => true,
                    Err(_) => false,
                };
                if stale {
                    self.remove_snapshot(id).await;
                    removed += 1;
                }
            }
        }
        removed
    }

    fn snapshot_expired(&self, job: &JobRecord) -> bool {
        match job.state {
            JobState::Completed | JobState::TestflightReady => true,
            JobState::Failed | JobState::Cancelled => {
                let ttl =
                    time::Duration::try_from(self.inner.cfg.failed_snapshot_ttl).unwrap_or(time::Duration::days(2));
                let cutoff = jbb_core::time_util::format_rfc3339(time::OffsetDateTime::now_utc() - ttl);
                // Never queued: abandoned before the upload was committed. Timestamps are fixed width.
                job.queued_at.is_none() || job.finished_at.as_ref().is_none_or(|t| *t <= cutoff)
            }
            _ => false,
        }
    }

    async fn check_disk(&self, sink: &EventSink) -> Result<(), Failure> {
        let min = self.inner.cfg.min_free_bytes;
        if min == 0 {
            return Ok(());
        }
        match disk::free_space(self.inner.root.path()) {
            Some(free) if free >= min => {
                sink.info(&format!("Disk check passed ({} MiB free)", free / (1024 * 1024)))
                    .await;
                Ok(())
            }
            Some(free) => Err(Failure::error(
                ErrorCode::DiskLow,
                format!(
                    "only {} MiB free on the managed volume, {} MiB required",
                    free / (1024 * 1024),
                    min / (1024 * 1024)
                ),
            )),
            None => Err(Failure::error(
                ErrorCode::PreflightFailed,
                "could not determine free disk space on the managed volume",
            )),
        }
    }

    /// Moves artifacts out of the workspace into managed storage, hashing them
    /// with a fixed-size buffer (never loading a whole archive into memory).
    async fn publish_artifacts(
        &self,
        id: JobId,
        workspace: &crate::workspace::Workspace,
        artifacts: Artifacts,
        sink: &EventSink,
        token: &CancellationToken,
    ) -> Result<(), Failure> {
        let dest_dir = self.inner.root.artifacts_dir().join(id.to_string());
        tokio::fs::create_dir_all(&dest_dir)
            .await
            .map_err(|e| Failure::error(ErrorCode::Internal, format!("cannot create artifact directory: {e}")))?;

        for item in artifacts.items {
            if let Some(f) = self.stop_reason(token) {
                return Err(f);
            }
            let internal = |m: String| Failure::error(ErrorCode::BuildFailed, m);
            let source = workspace
                .ensure_inside(&item.path)
                .await
                .map_err(|e| internal(format!("artifact {} rejected: {e}", item.path.display())))?;
            let meta = tokio::fs::symlink_metadata(&source)
                .await
                .map_err(|e| internal(format!("artifact missing: {e}")))?;
            if !meta.is_file() {
                return Err(internal(format!(
                    "artifact {} is not a regular file",
                    item.path.display()
                )));
            }
            let name = safe_file_name(&source);
            let dest = dest_dir.join(&name);
            if tokio::fs::try_exists(&dest).await.unwrap_or(false) {
                return Err(internal(format!("duplicate artifact name `{name}`")));
            }
            let (sha256, size) = hash_file(&source)
                .await
                .map_err(|e| internal(format!("cannot read artifact `{name}`: {e}")))?;
            move_file(&source, &dest)
                .await
                .map_err(|e| internal(format!("cannot store artifact `{name}`: {e}")))?;
            self.inner
                .db
                .add_artifact(&NewArtifact {
                    job_id: id,
                    kind: item.kind.as_str().to_string(),
                    name: name.clone(),
                    rel_path: format!("{id}/{name}"),
                    sha256: sha256.clone(),
                    size,
                })
                .await
                .map_err(|e| Failure::error(ErrorCode::Internal, format!("cannot record artifact: {e}")))?;
            sink.info(&format!(
                "Stored artifact {name} ({size} bytes, sha256 {})",
                &sha256[..12]
            ))
            .await;
        }
        Ok(())
    }
}

/// Reduces an artifact path to a safe single path component.
fn safe_file_name(path: &Path) -> String {
    let raw = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_start_matches('.');
    if cleaned.is_empty() {
        "artifact.bin".to_string()
    } else {
        cleaned.chars().take(128).collect()
    }
}

pub(crate) async fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_BUFFER_BYTES];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

async fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if tokio::fs::rename(from, to).await.is_ok() {
        return Ok(());
    }
    // Cross-volume fallback: streaming copy (std::fs::copy uses fixed buffers).
    tokio::fs::copy(from, to).await?;
    tokio::fs::remove_file(from).await
}

/// The wall-clock limit of a job. An `export-ios` job runs under the timeout its adapter declares (a cold Unity
/// import outlasts the generic limit); every other target, and an exporter that declares none, keeps `generic`.
pub(crate) fn effective_timeout(target: Target, declared: Option<Duration>, generic: Duration) -> Duration {
    match (target, declared) {
        (Target::ExportIos, Some(d)) => d,
        _ => generic,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_export_honours_the_adapter_timeout() {
        let (generic, declared) = (Duration::from_secs(3600), Duration::from_secs(5400));
        assert_eq!(effective_timeout(Target::ExportIos, Some(declared), generic), declared);
        assert_eq!(effective_timeout(Target::ExportIos, None, generic), generic);
        assert_eq!(effective_timeout(Target::Build, Some(declared), generic), generic);
        assert_eq!(effective_timeout(Target::Testflight, Some(declared), generic), generic);
    }

    #[test]
    fn file_names_are_sanitized() {
        assert_eq!(safe_file_name(Path::new("/x/My App (1).ipa")), "My_App__1_.ipa");
        assert_eq!(safe_file_name(Path::new("/x/.hidden")), "hidden");
        assert_eq!(safe_file_name(Path::new("/x/..")), "artifact.bin");
        assert_eq!(
            safe_file_name(Path::new("/x/a/b/..%2f..%2fetc")),
            "..%2f..%2fetc".replace('%', "_").trim_start_matches('.')
        );
    }

    #[tokio::test]
    async fn hashing_matches_known_digest() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        tokio::fs::write(&p, b"abc").await.unwrap();
        let (hash, size) = hash_file(&p).await.unwrap();
        assert_eq!(size, 3);
        assert_eq!(hash, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
