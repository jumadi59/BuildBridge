//! Distribution hook (spec ADR-006): everything after `ARTIFACTS_READY` for
//! `testflight` jobs. The orchestrator only knows this trait; the App Store
//! Connect implementation lives in `jbb-testflight`.
//!
//! A deployment runs outside the compile slot, so a slow Apple review/processing
//! queue never blocks the next build.

use crate::events::EventSink;
use crate::job::JobConfig;
use async_trait::async_trait;
use jbb_database::{Db, JobRecord};
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, thiserror::Error)]
pub enum DistError {
    /// Apple (or the network) could not answer; safe to retry later.
    #[error("{0}")]
    Unavailable(String),
    /// Apple or the worker configuration refuses the request.
    #[error("{0}")]
    Rejected(String),
    /// The request refers to something this worker does not have.
    #[error("{0}")]
    Invalid(String),
}

/// How a deployment task starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeMode {
    /// First run, right after the build produced its IPA.
    Fresh,
    /// Continue after a restart or an operator action; reconcile with Apple first.
    Resume,
    /// Like `Resume`, but an upload Apple has never seen may be sent again.
    Reupload,
}

/// Everything one deployment run needs. The implementation performs its own
/// state transitions (`Uploading` -> ... -> `TestflightReady`) through `db`.
pub struct DeployContext {
    pub db: Db,
    pub job: JobRecord,
    pub config: JobConfig,
    /// Stored IPA inside the managed artifact directory.
    pub ipa: PathBuf,
    pub events: EventSink,
    pub cancel: CancellationToken,
    pub mode: ResumeMode,
}

/// A request to send an already-processed build to App Store review.
#[derive(Debug, Clone)]
pub struct ReleaseRequest {
    pub profile_ref: String,
    pub bundle_id: String,
    pub version: String,
    pub build_number: u32,
    /// "What's New" text for every localization; `None` leaves the existing text.
    pub whats_new: Option<String>,
    /// `false` only checks and reports what would happen.
    pub confirm: bool,
}

/// What a release run did (or, without `confirm`, would do).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseReport {
    pub submitted: bool,
    pub submission_id: Option<String>,
    pub version_id: String,
    /// App Store state of the version when the run started.
    pub version_state: String,
    pub steps: Vec<String>,
}

#[async_trait]
pub trait Distributor: Send + Sync {
    /// Verifies the worker knows `profile_ref` and (if given) `group_ref`.
    async fn check_target(&self, profile_ref: &str, group_ref: Option<&str>) -> Result<(), DistError>;

    /// Highest build number Apple already has for the app (0 when none).
    async fn highest_build_number(&self, profile_ref: &str, bundle_id: &str) -> Result<u32, DistError>;

    /// Whether Apple already has `build_number` for `bundle_id`/`version`.
    async fn build_number_taken(
        &self,
        profile_ref: &str,
        bundle_id: &str,
        version: &str,
        build_number: u32,
    ) -> Result<bool, DistError>;

    /// Runs (or resumes) the deployment; reports through state transitions.
    async fn deploy(&self, ctx: DeployContext);

    /// Health checks for `jbb worker doctor`: `(name, ok, detail)`.
    async fn doctor(&self) -> Vec<(String, bool, String)>;

    /// Sends a processed build to App Store review (never called by a build or
    /// a TestFlight deployment; only by an explicit operator request).
    async fn release(&self, _req: ReleaseRequest) -> Result<ReleaseReport, DistError> {
        Err(DistError::Rejected(
            "this worker cannot submit builds for App Store review".into(),
        ))
    }
}

/// Why a release request did not go through.
#[derive(Debug, thiserror::Error)]
pub enum ReleaseError {
    /// The job cannot be released (wrong state/target, unknown job, no backend).
    #[error(transparent)]
    Job(#[from] jbb_database::DbError),
    /// Apple (or the worker's Apple configuration) refused or could not answer.
    #[error(transparent)]
    Apple(DistError),
}
