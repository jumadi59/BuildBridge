//! The deployment workflow (spec "Deployment service"): validate artifact ->
//! upload -> reconcile -> poll Apple -> attach to the internal group -> verify.
//!
//! Safety rules enforced here:
//! * An upload whose outcome is unclear is never repeated blindly: the build is
//!   looked up on Apple by bundle id + version + build number first, and a new
//!   upload needs an explicit `Reupload` resume.
//! * Export-compliance and similar declarations are never answered
//!   automatically; the job parks in `NEEDS_ACTION`.
//! * A processing timeout leaves the job pending (`APPLE_PROCESSING`), not failed.
//! * Everything here runs outside the compile slot.

use crate::asc::{AscApi, AscBuild, AscError, ProcessingState};
use crate::backoff::{Backoff, BackoffPolicy};
use crate::transporter::{UploadOutcome, UploadRequest, Uploader};
use async_trait::async_trait;
use jbb_core::{ErrorCode, JobState, LogLevel};
use jbb_database::{DEPLOYMENT_REJECTED, Db, SigningProfile, Transition};
use jbb_orchestrator::{DeployContext, DistError, Distributor, ReleaseReport, ReleaseRequest, ResumeMode};
use jbb_signing::SecretStore;
use jbb_xcode::IpaExpectation;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct DeployConfig {
    pub poll: BackoffPolicy,
    /// How long one run waits for Apple before leaving the job pending.
    pub processing_timeout: Duration,
    /// Lookups (spaced by `poll`) used to reconcile an uncertain upload.
    pub reconcile_attempts: u32,
    /// Consecutive "Apple unavailable" answers tolerated before parking the job.
    pub max_consecutive_errors: u32,
}

impl Default for DeployConfig {
    fn default() -> Self {
        Self {
            poll: BackoffPolicy::default(),
            processing_timeout: Duration::from_secs(2 * 3600),
            reconcile_attempts: 3,
            max_consecutive_errors: 5,
        }
    }
}

/// Builds an App Store Connect client for a signing profile.
pub trait AscFactory: Send + Sync {
    fn make(&self, profile: &SigningProfile, key_pem: &str) -> Result<Arc<dyn AscApi>, AscError>;
}

pub struct HttpAscFactory {
    pub base_url: String,
}

impl AscFactory for HttpAscFactory {
    fn make(&self, profile: &SigningProfile, key_pem: &str) -> Result<Arc<dyn AscApi>, AscError> {
        let signer = crate::jwt::JwtSigner::new(key_pem, &profile.api_key_id, &profile.issuer_id)
            .map_err(|e| AscError::Unauthorized(e.to_string()))?;
        Ok(Arc::new(crate::asc::HttpAsc::new(&self.base_url, signer)?))
    }
}

pub struct TestflightDistributor {
    db: Db,
    secrets: SecretStore,
    factory: Arc<dyn AscFactory>,
    uploader: Arc<dyn Uploader>,
    cfg: DeployConfig,
}

impl TestflightDistributor {
    pub fn new(
        db: Db,
        secrets: SecretStore,
        factory: Arc<dyn AscFactory>,
        uploader: Arc<dyn Uploader>,
        cfg: DeployConfig,
    ) -> Self {
        Self {
            db,
            secrets,
            factory,
            uploader,
            cfg,
        }
    }

    async fn client(&self, profile_ref: &str) -> Result<(SigningProfile, String, Arc<dyn AscApi>), DistError> {
        let profile = self.db.get_signing_profile(profile_ref).await.map_err(|_| {
            DistError::Invalid(format!(
                "signing profile `{profile_ref}` is not configured on this worker"
            ))
        })?;
        let key = self
            .secrets
            .read_key(&profile.api_key_ref)
            .map_err(|e| DistError::Invalid(format!("API key for profile `{profile_ref}`: {e}")))?;
        let asc = self
            .factory
            .make(&profile, &key)
            .map_err(|e| DistError::Rejected(e.to_string()))?;
        Ok((profile, key, asc))
    }
}

fn dist_err(e: AscError) -> DistError {
    match e {
        AscError::Unavailable(m) => DistError::Unavailable(m),
        other => DistError::Rejected(other.to_string()),
    }
}

#[async_trait]
impl Distributor for TestflightDistributor {
    async fn check_target(&self, profile_ref: &str, group_ref: Option<&str>) -> Result<(), DistError> {
        let profile = self.db.get_signing_profile(profile_ref).await.map_err(|_| {
            DistError::Invalid(format!(
                "signing profile `{profile_ref}` is not configured on this worker"
            ))
        })?;
        if !self.secrets.exists(&profile.api_key_ref) {
            return Err(DistError::Invalid(format!(
                "signing profile `{profile_ref}` has no API key file on this worker"
            )));
        }
        if let Some(g) = group_ref
            && !profile.beta_groups.contains_key(g)
        {
            return Err(DistError::Invalid(format!(
                "beta group `{g}` is not allowed for signing profile `{profile_ref}`"
            )));
        }
        Ok(())
    }

    async fn highest_build_number(&self, profile_ref: &str, bundle_id: &str) -> Result<u32, DistError> {
        let (_, _, asc) = self.client(profile_ref).await?;
        let app = asc.find_app(bundle_id).await.map_err(dist_err)?.ok_or_else(|| {
            DistError::Rejected(format!(
                "no app with bundle id `{bundle_id}` exists in App Store Connect"
            ))
        })?;
        let builds = asc.list_builds(&app.id, None, None).await.map_err(dist_err)?;
        Ok(builds
            .iter()
            .filter_map(|b| b.build_number.parse::<u32>().ok())
            .max()
            .unwrap_or(0))
    }

    async fn build_number_taken(
        &self,
        profile_ref: &str,
        bundle_id: &str,
        version: &str,
        build_number: u32,
    ) -> Result<bool, DistError> {
        let (_, _, asc) = self.client(profile_ref).await?;
        let Some(app) = asc.find_app(bundle_id).await.map_err(dist_err)? else {
            return Ok(false);
        };
        let n = build_number.to_string();
        Ok(!asc
            .list_builds(&app.id, Some(version), Some(&n))
            .await
            .map_err(dist_err)?
            .is_empty())
    }

    async fn deploy(&self, ctx: DeployContext) {
        let job_id = ctx.job.id;
        let start_state = ctx.job.state;
        let profile_ref = ctx.config.manifest.signing.profile_ref.clone();
        let (profile, key_pem, asc) = match self.client(&profile_ref).await {
            Ok(v) => v,
            Err(e) => {
                let t = Transition::new(job_id, start_state, JobState::Failed, "Distribution cannot start")
                    .with_error(ErrorCode::PreflightFailed.as_str(), e.to_string());
                if let Err(err) = self.db.transition(&t).await {
                    tracing::error!(%job_id, error = %err, "could not record deployment failure");
                }
                return;
            }
        };
        let mut run = Run {
            d: self,
            profile,
            key_pem,
            asc,
            state: start_state,
            app_id: None,
            build_id: None,
            errors: 0,
            deadline: Instant::now() + self.cfg.processing_timeout,
            ctx: &ctx,
        };
        let result = run.drive().await;
        run.finish(result).await;
    }

    async fn release(&self, req: ReleaseRequest) -> Result<ReleaseReport, DistError> {
        let (_, _, asc) = self.client(&req.profile_ref).await?;
        release_build(asc.as_ref(), &req).await
    }

    async fn doctor(&self) -> Vec<(String, bool, String)> {
        let mut out = Vec::new();
        match self.db.list_signing_profiles().await {
            Ok(list) if list.is_empty() => out.push((
                "signing profiles".into(),
                false,
                "none configured; add one with `jbb-agent signing add`".into(),
            )),
            Ok(list) => {
                for p in list {
                    let key = self.secrets.check_permissions(&p.api_key_ref);
                    out.push((
                        format!("signing profile {}", p.id),
                        key.is_ok(),
                        match key {
                            Ok(()) => format!("API key {} present ({} group(s))", p.api_key_id, p.beta_groups.len()),
                            Err(e) => e.to_string(),
                        },
                    ));
                    // Reachability: an authenticated, read-only request.
                    if let Ok((_, _, asc)) = self.client(&p.id).await {
                        let r = asc.find_app("com.example.jbb-doctor-probe").await;
                        out.push((
                            format!("App Store Connect ({})", p.id),
                            r.is_ok(),
                            match r {
                                Ok(_) => "reachable, API key accepted".into(),
                                Err(e) => e.to_string(),
                            },
                        ));
                    }
                }
            }
            Err(e) => out.push(("signing profiles".into(), false, e.to_string())),
        }
        out
    }
}

/// Why a run stopped before reaching a final state.
#[derive(Debug)]
enum Halt {
    Fail(ErrorCode, String),
    /// Failed because the IPA or build itself was refused: a retry has to rebuild.
    Reject(ErrorCode, String),
    /// Shutdown: leave everything as is; the job resumes at the next start.
    Stopped,
    /// Already parked (NEEDS_ACTION / pending); nothing more to record.
    Settled,
}

struct Run<'a> {
    d: &'a TestflightDistributor,
    ctx: &'a DeployContext,
    profile: SigningProfile,
    key_pem: String,
    asc: Arc<dyn AscApi>,
    state: JobState,
    app_id: Option<String>,
    build_id: Option<String>,
    errors: u32,
    deadline: Instant,
}

impl Run<'_> {
    fn bundle_id(&self) -> &str {
        &self.ctx.config.manifest.project.bundle_id
    }

    fn version(&self) -> &str {
        &self.ctx.job.version
    }

    fn build_number(&self) -> String {
        self.ctx.job.build_number.unwrap_or_default().to_string()
    }

    fn cancel(&self) -> &CancellationToken {
        &self.ctx.cancel
    }

    async fn record(&self, detail: Option<&str>) {
        self.record_as(&self.state.as_str().to_ascii_lowercase(), detail).await;
    }

    async fn record_as(&self, state: &str, detail: Option<&str>) {
        if let Err(e) = self
            .ctx
            .db
            .update_deployment(
                self.ctx.job.id,
                state,
                self.app_id.as_deref(),
                self.build_id.as_deref(),
                detail,
            )
            .await
        {
            tracing::warn!(job_id = %self.ctx.job.id, error = %e, "could not update deployment row");
        }
    }

    async fn set_state(&mut self, to: JobState, message: &str) -> Result<(), Halt> {
        let t = Transition::new(self.ctx.job.id, self.state, to, message);
        self.ctx
            .db
            .transition(&t)
            .await
            .map_err(|e| Halt::Fail(ErrorCode::Internal, format!("could not move job to {to}: {e}")))?;
        self.state = to;
        self.record(Some(message)).await;
        Ok(())
    }

    /// Parks the job where a person (or a later resume) must continue.
    async fn park(&mut self, to: JobState, code: ErrorCode, message: &str) -> Halt {
        let msg: String = message.chars().take(500).collect();
        if to == self.state {
            self.ctx.events.warn(&msg).await;
            self.record(Some(&msg)).await;
            return Halt::Settled;
        }
        let t = Transition::new(self.ctx.job.id, self.state, to, msg.clone())
            .with_error(code.as_str(), msg.clone())
            .level(LogLevel::Warn);
        match self.ctx.db.transition(&t).await {
            Ok(_) => {
                self.state = to;
                self.record(Some(&msg)).await;
                Halt::Settled
            }
            Err(e) => Halt::Fail(ErrorCode::Internal, format!("could not move job to {to}: {e}")),
        }
    }

    async fn finish(&mut self, result: Result<(), Halt>) {
        let rejected = matches!(result, Err(Halt::Reject(..)));
        match result {
            Ok(()) | Err(Halt::Settled) => {}
            Err(Halt::Stopped) => {
                self.ctx
                    .events
                    .warn("Agent shutting down; the deployment will resume at the next start")
                    .await;
            }
            Err(Halt::Fail(code, message) | Halt::Reject(code, message)) => {
                let message: String = message.chars().take(500).collect();
                let t = Transition::new(
                    self.ctx.job.id,
                    self.state,
                    JobState::Failed,
                    format!("Distribution failed: {message}"),
                )
                .with_error(code.as_str(), message.clone());
                match self.ctx.db.transition(&t).await {
                    Ok(_) => {
                        self.state = JobState::Failed;
                        if rejected {
                            self.record_as(DEPLOYMENT_REJECTED, Some(&message)).await;
                        } else {
                            self.record(Some(&message)).await;
                        }
                    }
                    Err(e) => {
                        tracing::error!(job_id = %self.ctx.job.id, error = %e, "could not record deployment failure")
                    }
                }
            }
        }
    }

    async fn pause(&self, d: Duration) -> Result<(), Halt> {
        tokio::select! {
            () = tokio::time::sleep(d) => Ok(()),
            () = self.cancel().cancelled() => Err(Halt::Stopped),
        }
    }

    /// Maps an Apple error to "retry" (`Ok`) or a stop.
    async fn on_asc_error(&mut self, e: AscError) -> Result<(), Halt> {
        match e {
            AscError::Unavailable(m) => {
                self.errors += 1;
                self.ctx
                    .events
                    .warn(&format!("Apple did not answer ({m}); will retry"))
                    .await;
                if self.errors > self.d.cfg.max_consecutive_errors {
                    if self.state == JobState::Uploading {
                        return Err(Halt::Fail(ErrorCode::AppleUnavailable, m));
                    }
                    let msg = format!("App Store Connect kept failing ({m}); the job stays pending and can be resumed");
                    let state = self.state;
                    return Err(self.park(state, ErrorCode::AppleUnavailable, &msg).await);
                }
                Ok(())
            }
            AscError::Unauthorized(m) => {
                let msg = format!("Apple denied access ({m}); fix the API key or its role, then resume");
                let to = match self.state {
                    JobState::Uploading => return Err(Halt::Fail(ErrorCode::AppleRejected, msg)),
                    // Apple may not have the build at all: resuming NEEDS_ACTION assumes it does.
                    JobState::UploadUncertain => self.state,
                    _ => JobState::NeedsAction,
                };
                Err(self.park(to, ErrorCode::NeedsAction, &msg).await)
            }
            AscError::NotFound(m) | AscError::Rejected(m) => Err(Halt::Fail(ErrorCode::AppleRejected, m)),
        }
    }

    async fn find_build(&mut self) -> Result<Option<AscBuild>, AscError> {
        let app = match &self.app_id {
            Some(a) => a.clone(),
            None => {
                let Some(app) = self.asc.find_app(self.bundle_id()).await? else {
                    return Ok(None);
                };
                self.app_id = Some(app.id.clone());
                app.id
            }
        };
        let n = self.build_number();
        let found = self.asc.list_builds(&app, Some(self.version()), Some(&n)).await?;
        let found = found.into_iter().next();
        if let Some(b) = &found {
            self.build_id = Some(b.id.clone());
        }
        self.errors = 0;
        Ok(found)
    }

    async fn drive(&mut self) -> Result<(), Halt> {
        loop {
            if self.cancel().is_cancelled() {
                return Err(Halt::Stopped);
            }
            match self.state {
                JobState::Uploading | JobState::UploadUncertain => self.upload_phase().await?,
                JobState::NeedsAction => {
                    self.ctx.db.bump_deployment_attempt(self.ctx.job.id).await.ok();
                    self.set_state(JobState::AppleProcessing, "Resumed after operator action")
                        .await?;
                }
                JobState::AppleProcessing => self.processing_phase().await?,
                JobState::Distributing => self.distribute_phase().await?,
                JobState::TestflightReady | JobState::Completed => return Ok(()),
                other => {
                    return Err(Halt::Fail(
                        ErrorCode::Internal,
                        format!("unexpected state {other} for a deployment"),
                    ));
                }
            }
        }
    }

    async fn verify_ipa(&self) -> Result<(), Halt> {
        let path = self.ctx.ipa.clone();
        let expect = IpaExpectation {
            bundle_id: self.bundle_id().to_string(),
            version: self.version().to_string(),
            build: self.build_number(),
        };
        tokio::task::spawn_blocking(move || jbb_xcode::verify_ipa(&path, &expect))
            .await
            .map_err(|e| Halt::Fail(ErrorCode::Internal, format!("IPA verification task failed: {e}")))?
            .map(|_| ())
            .map_err(|e| {
                Halt::Reject(
                    ErrorCode::UploadFailed,
                    format!("IPA failed pre-upload verification: {e}"),
                )
            })
    }

    async fn reconcile(&mut self, attempts: u32) -> Result<bool, Halt> {
        let mut backoff = Backoff::new(self.d.cfg.poll.clone());
        for i in 0..attempts.max(1) {
            match self.find_build().await {
                Ok(Some(_)) => return Ok(true),
                Ok(None) => {}
                Err(e) => self.on_asc_error(e).await?,
            }
            if i + 1 < attempts {
                self.pause(backoff.next_delay()).await?;
            }
        }
        Ok(false)
    }

    async fn upload_phase(&mut self) -> Result<(), Halt> {
        self.verify_ipa().await?;
        self.ctx.events.info("IPA verified; checking App Store Connect").await;
        // The app record must exist before anything is uploaded.
        loop {
            match self.asc.find_app(self.bundle_id()).await {
                Ok(Some(app)) => {
                    self.app_id = Some(app.id);
                    self.errors = 0;
                    break;
                }
                Ok(None) => {
                    return Err(Halt::Fail(
                        ErrorCode::AppleRejected,
                        format!(
                            "no app with bundle id `{}` exists in App Store Connect; create the app record first",
                            self.bundle_id()
                        ),
                    ));
                }
                Err(e) => {
                    if self.state == JobState::Uploading {
                        // Nothing was sent yet, so a clean failure is safe once retries run out.
                        match e {
                            AscError::Unavailable(m) => {
                                self.errors += 1;
                                if self.errors > self.d.cfg.max_consecutive_errors {
                                    return Err(Halt::Fail(ErrorCode::AppleUnavailable, m));
                                }
                            }
                            other => return Err(Halt::Fail(ErrorCode::AppleRejected, other.to_string())),
                        }
                    } else {
                        self.on_asc_error(e).await?;
                    }
                    self.pause(self.d.cfg.poll.initial).await?;
                }
            }
        }

        // Never upload what Apple already has.
        let attempts = if self.state == JobState::UploadUncertain {
            self.d.cfg.reconcile_attempts
        } else {
            1
        };
        if self.reconcile(attempts).await? {
            self.ctx
                .events
                .info("Apple already has this build; skipping the upload")
                .await;
            return self
                .set_state(JobState::AppleProcessing, "Build found on Apple (reconciled)")
                .await;
        }
        if self.state == JobState::UploadUncertain {
            if self.ctx.mode != ResumeMode::Reupload {
                let state = self.state;
                let msg =
                    "Apple has no record of this build yet. If you are sure the upload failed, resume with --reupload";
                return Err(self.park(state, ErrorCode::UploadFailed, msg).await);
            }
            self.ctx.db.bump_deployment_attempt(self.ctx.job.id).await.ok();
            self.set_state(
                JobState::Uploading,
                "Re-uploading (operator confirmed Apple has no such build)",
            )
            .await?;
        }

        let outcome = self
            .d
            .uploader
            .upload(UploadRequest {
                job_id: self.ctx.job.id,
                ipa: &self.ctx.ipa,
                key_id: &self.profile.api_key_id,
                issuer_id: &self.profile.issuer_id,
                key_pem: &self.key_pem,
                events: &self.ctx.events,
                cancel: self.cancel(),
            })
            .await;
        match outcome {
            UploadOutcome::Accepted => {
                self.set_state(JobState::AppleProcessing, "Upload accepted by Apple")
                    .await
            }
            UploadOutcome::NotSent(m) => Err(Halt::Fail(ErrorCode::UploadFailed, m)),
            UploadOutcome::Stopped => Err(Halt::Stopped),
            UploadOutcome::Uncertain(m) => {
                self.set_state_uncertain(&m).await?;
                if self.reconcile(self.d.cfg.reconcile_attempts).await? {
                    return self
                        .set_state(
                            JobState::AppleProcessing,
                            "Build found on Apple after an unclear upload",
                        )
                        .await;
                }
                let state = self.state;
                let msg = format!(
                    "Upload outcome unclear ({m}) and Apple shows no build yet; resume later, or with --reupload to send again"
                );
                Err(self.park(state, ErrorCode::UploadFailed, &msg).await)
            }
        }
    }

    async fn set_state_uncertain(&mut self, why: &str) -> Result<(), Halt> {
        let msg = format!("Upload outcome unclear: {why}");
        match self
            .park(JobState::UploadUncertain, ErrorCode::UploadFailed, &msg)
            .await
        {
            Halt::Settled => Ok(()),
            other => Err(other),
        }
    }

    async fn processing_phase(&mut self) -> Result<(), Halt> {
        if !self.ctx.config.manifest.distribution.wait_for_processing {
            return self
                .set_state(
                    JobState::Completed,
                    "Uploaded; not waiting for Apple processing (waitForProcessing=false)",
                )
                .await;
        }
        let mut backoff = Backoff::new(self.d.cfg.poll.clone());
        loop {
            match self.find_build().await {
                Ok(Some(b)) => {
                    self.record(Some(&format!("Apple state: {:?}", b.processing_state)))
                        .await;
                    match b.processing_state {
                        ProcessingState::Failed | ProcessingState::Invalid => {
                            return Err(Halt::Reject(
                                ErrorCode::AppleRejected,
                                format!("Apple processing ended as {:?}", b.processing_state),
                            ));
                        }
                        ProcessingState::Valid => {
                            if b.expired {
                                return Err(Halt::Reject(
                                    ErrorCode::AppleRejected,
                                    "the build has expired on Apple".into(),
                                ));
                            }
                            if b.uses_non_exempt_encryption.is_none() {
                                let msg = "Export compliance is unanswered for this build. Answer it in App Store Connect (this agent never answers encryption declarations), then resume";
                                return Err(self.park(JobState::NeedsAction, ErrorCode::NeedsAction, msg).await);
                            }
                            self.ctx.events.info("Apple finished processing the build").await;
                            return self
                                .set_state(JobState::Distributing, "Apple processing finished")
                                .await;
                        }
                        ProcessingState::Processing | ProcessingState::Unknown(_) => {}
                    }
                }
                Ok(None) => self.ctx.events.info("Build not visible on Apple yet").await,
                Err(e) => self.on_asc_error(e).await?,
            }
            if Instant::now() >= self.deadline {
                let state = self.state;
                let msg = "Still processing at the wait limit; the job stays pending and is checked again on resume";
                return Err(self.park(state, ErrorCode::Timeout, msg).await);
            }
            self.pause(backoff.next_delay()).await?;
        }
    }

    async fn distribute_phase(&mut self) -> Result<(), Halt> {
        let group_ref = self.ctx.config.manifest.distribution.beta_group_ref.clone();
        let group_name = match &group_ref {
            Some(r) => Some(self.profile.beta_groups.get(r).cloned().ok_or_else(|| {
                Halt::Fail(
                    ErrorCode::PreflightFailed,
                    format!("beta group `{r}` is not allowed for profile `{}`", self.profile.id),
                )
            })?),
            None => None,
        };
        let mut backoff = Backoff::new(self.d.cfg.poll.clone());
        let mut attached = false;
        loop {
            let build = match self.find_build().await {
                Ok(Some(b)) => b,
                Ok(None) => {
                    let state = self.state;
                    return Err(self
                        .park(
                            state,
                            ErrorCode::AppleUnavailable,
                            "the build is no longer visible on Apple",
                        )
                        .await);
                }
                Err(e) => {
                    self.on_asc_error(e).await?;
                    self.pause(backoff.next_delay()).await?;
                    continue;
                }
            };
            if !attached && let Some(name) = &group_name {
                match self.attach(name, &build).await {
                    Ok(()) => attached = true,
                    Err(Halt::Settled) => return Err(Halt::Settled),
                    Err(h) => return Err(h),
                }
            }
            match self.asc.internal_build_state(&build.id).await {
                Ok(Some(s)) if s == "READY_FOR_BETA_TESTING" || s == "IN_BETA_TESTING" => {
                    let msg = match &group_name {
                        Some(n) => format!("Build is {s} and available to internal group `{n}`"),
                        None => format!("Build is {s}"),
                    };
                    return self.set_state(JobState::TestflightReady, &msg).await;
                }
                Ok(Some(s)) if s == "MISSING_EXPORT_COMPLIANCE" => {
                    let msg = "Apple reports missing export compliance. Answer it in App Store Connect, then resume";
                    return Err(self.park(JobState::NeedsAction, ErrorCode::NeedsAction, msg).await);
                }
                Ok(Some(s)) if s == "PROCESSING_EXCEPTION" || s == "EXPIRED" || s == "BETA_REJECTED" => {
                    return Err(Halt::Reject(
                        ErrorCode::AppleRejected,
                        format!("Apple reports the build as {s}"),
                    ));
                }
                Ok(other) => {
                    self.ctx
                        .events
                        .info(&format!(
                            "Waiting for beta state (now {})",
                            other.as_deref().unwrap_or("unknown")
                        ))
                        .await
                }
                Err(e) => self.on_asc_error(e).await?,
            }
            if Instant::now() >= self.deadline {
                let state = self.state;
                return Err(self
                    .park(
                        state,
                        ErrorCode::Timeout,
                        "Build is not testable yet; the job stays pending and is checked again on resume",
                    )
                    .await);
            }
            self.pause(backoff.next_delay()).await?;
        }
    }

    async fn attach(&mut self, group_name: &str, build: &AscBuild) -> Result<(), Halt> {
        let app = self.app_id.clone().unwrap_or_default();
        let groups = match self.asc.beta_groups(&app).await {
            Ok(g) => g,
            Err(e) => return self.on_asc_error(e).await,
        };
        let Some(group) = groups.into_iter().find(|g| g.name == group_name) else {
            // The build is already at Apple; the operator can create the group there and resume,
            // so this parks the job instead of failing it (FAILED is final).
            let msg = format!(
                "beta group `{group_name}` does not exist in App Store Connect. Create it (Internal Testing) for this app, then resume"
            );
            return Err(self.park(JobState::NeedsAction, ErrorCode::NeedsAction, &msg).await);
        };
        if !group.is_internal {
            return Err(Halt::Fail(
                ErrorCode::AppleRejected,
                format!("beta group `{group_name}` is external; only internal groups can be targeted"),
            ));
        }
        if group.has_access_to_all_builds {
            self.ctx
                .events
                .info(&format!("Group `{group_name}` receives all builds automatically"))
                .await;
            return Ok(());
        }
        let ids = match self.asc.build_group_ids(&build.id).await {
            Ok(i) => i,
            Err(e) => return self.on_asc_error(e).await,
        };
        if !ids.contains(&group.id) {
            self.ctx
                .events
                .info(&format!("Adding the build to internal group `{group_name}`"))
                .await;
            if let Err(e) = self.asc.add_build_to_group(&group.id, &build.id).await {
                return self.on_asc_error(e).await;
            }
        }
        match self.asc.build_group_ids(&build.id).await {
            Ok(ids) if ids.contains(&group.id) => Ok(()),
            Ok(_) => Err(Halt::Fail(
                ErrorCode::AppleRejected,
                format!("the build is not in group `{group_name}` after adding it"),
            )),
            Err(e) => self.on_asc_error(e).await,
        }
    }
}

/// App Store states in which a version can still be sent to review.
const SUBMITTABLE_STATES: &[&str] = &["PREPARE_FOR_SUBMISSION"];

/// Checks, and with `req.confirm` performs, the submission of one processed
/// build to App Store review.
///
/// Every precondition that can be read from Apple (build state, export compliance,
/// version state, open submissions) is checked before the first write, so such a
/// refusal leaves the account untouched. Apple may still refuse a later step (for
/// example missing metadata); that surfaces as `apple_rejected` with Apple's message. The release type is forced to MANUAL:
/// an approved version waits for the operator to press Release in App Store
/// Connect. Apple itself is the idempotency guard: once submitted, the version
/// leaves `PREPARE_FOR_SUBMISSION` and a repeat request is refused.
pub async fn release_build(asc: &dyn AscApi, req: &ReleaseRequest) -> Result<ReleaseReport, DistError> {
    let app = asc.find_app(&req.bundle_id).await.map_err(dist_err)?.ok_or_else(|| {
        DistError::Rejected(format!(
            "no app with bundle id `{}` exists in App Store Connect",
            req.bundle_id
        ))
    })?;
    let number = req.build_number.to_string();
    let build = asc
        .list_builds(&app.id, Some(&req.version), Some(&number))
        .await
        .map_err(dist_err)?
        .into_iter()
        .next()
        .ok_or_else(|| {
            DistError::Rejected(format!(
                "Apple has no build {} ({}) for {}",
                req.version, number, req.bundle_id
            ))
        })?;
    if build.processing_state != ProcessingState::Valid || build.expired {
        return Err(DistError::Rejected(format!(
            "build {} ({number}) is not ready for review (processing state {:?}{})",
            req.version,
            build.processing_state,
            if build.expired { ", expired" } else { "" }
        )));
    }
    if build.uses_non_exempt_encryption.is_none() {
        return Err(DistError::Rejected(
            "the build has no export-compliance answer; answer it in App Store Connect first (JBB never answers it)"
                .into(),
        ));
    }

    let versions = asc.app_store_versions(&app.id, &req.version).await.map_err(dist_err)?;
    let Some(version) = versions.iter().find(|v| SUBMITTABLE_STATES.contains(&v.state.as_str())) else {
        return Err(DistError::Rejected(match versions.first() {
            Some(v) => format!(
                "App Store version {} is {} and cannot be submitted (only {} versions can)",
                req.version,
                v.state,
                SUBMITTABLE_STATES.join("/")
            ),
            None => format!(
                "App Store Connect has no iOS version {}; create it (Prepare for Submission) and fill in its metadata first",
                req.version
            ),
        }));
    };
    let open = asc.open_review_submissions(&app.id).await.map_err(dist_err)?;
    if let Some(s) = open.first() {
        return Err(DistError::Rejected(format!(
            "the app already has an open review submission ({}, {}); finish or cancel it first",
            s.id, s.state
        )));
    }

    let mut steps = Vec::new();
    if version.build_id.as_deref() == Some(build.id.as_str()) {
        steps.push(format!(
            "build {} ({number}) is already selected for the version",
            req.version
        ));
    } else {
        steps.push(format!("select build {} ({number}) for the version", req.version));
    }
    if version.release_type.as_deref() != Some("MANUAL") {
        steps.push("set the release type to MANUAL (you press Release after approval)".into());
    }
    if req.whats_new.is_some() {
        steps.push("update \"What's New\" in every localization".into());
    }
    steps.push("submit the version for App Store review".into());

    let mut report = ReleaseReport {
        submitted: false,
        submission_id: None,
        version_id: version.id.clone(),
        version_state: version.state.clone(),
        steps,
    };
    if !req.confirm {
        return Ok(report);
    }

    if version.build_id.as_deref() != Some(build.id.as_str()) {
        asc.select_build(&version.id, &build.id).await.map_err(dist_err)?;
    }
    if version.release_type.as_deref() != Some("MANUAL") {
        asc.set_release_type_manual(&version.id).await.map_err(dist_err)?;
    }
    if let Some(text) = &req.whats_new {
        let n = asc.set_whats_new(&version.id, text).await.map_err(dist_err)?;
        if n == 0 {
            return Err(DistError::Rejected(
                "the version has no localization to put \"What's New\" in; add one in App Store Connect".into(),
            ));
        }
    }
    let submission = asc.submit_for_review(&app.id, &version.id).await.map_err(dist_err)?;
    report.submitted = true;
    report.submission_id = Some(submission);
    Ok(report)
}
