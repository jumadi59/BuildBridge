use crate::error::{DbError, Result};
use jbb_core::{ClientId, JobId, JobState, LogLevel, Platform, Target};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

#[derive(Clone, Debug)]
pub struct ClientRecord {
    pub id: ClientId,
    pub name: String,
    pub created_at: String,
    pub revoked_at: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ProjectAccess {
    pub project_id: String,
    pub client_id: ClientId,
    pub granted_at: String,
}

#[derive(Clone, Debug)]
pub struct NewProject {
    pub id: String,
    pub name: String,
    pub framework: String,
    pub bundle_id: String,
    /// Canonical JSON of the validated manifest.
    pub manifest_json: String,
    pub profile_ref: String,
}

#[derive(Clone, Debug)]
pub struct ProjectRecord {
    pub id: String,
    pub name: String,
    pub framework: String,
    pub bundle_id: String,
    pub manifest_json: String,
    pub profile_ref: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug)]
pub struct NewJob {
    pub project_id: String,
    pub client_id: ClientId,
    pub target: Target,
    /// Scopes the build number reservations: iOS and Android numbers are independent.
    pub platform: Platform,
    pub version: String,
    /// `None` means "reserve the next number automatically".
    pub build_number: Option<u32>,
    /// Highest build number already seen on Apple for this app (0 = unknown/local only); on
    /// Android the manifest's `versionCodeFloor`, as there is no Play lookup.
    /// Automatic numbers are `max(local reservations, build_floor) + 1`.
    pub build_floor: u32,
    pub config_json: String,
    pub snapshot_hash: Option<String>,
    pub idempotency_key: String,
    /// Fingerprint of the request body used to detect key reuse with a different payload.
    pub request_hash: String,
}

#[derive(Clone, Debug)]
pub struct JobRecord {
    /// SQLite rowid, used only for stable keyset pagination.
    pub rowid: i64,
    pub id: JobId,
    pub project_id: String,
    pub client_id: ClientId,
    pub state: JobState,
    pub version: String,
    pub build_number: Option<u32>,
    pub target: Target,
    pub config_json: String,
    pub snapshot_hash: Option<String>,
    pub cancel_requested: bool,
    pub next_seq: u64,
    pub created_at: String,
    pub queued_at: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

macro_rules! job_columns {
    () => {
        "rowid, id, project_id, client_id, state, version, build_number, target, config_json, snapshot_hash, cancel_requested, next_seq, created_at, queued_at, started_at, finished_at, error_code, error_message"
    };
}
pub(crate) use job_columns;

fn corrupt<E: std::fmt::Display>(what: &str, e: E) -> DbError {
    DbError::Corrupt(format!("{what}: {e}"))
}

impl JobRecord {
    pub(crate) fn from_row(row: &SqliteRow) -> Result<Self> {
        let id: String = row.try_get("id")?;
        let client_id: String = row.try_get("client_id")?;
        let state: String = row.try_get("state")?;
        let target: String = row.try_get("target")?;
        let build_number: Option<i64> = row.try_get("build_number")?;
        let next_seq: i64 = row.try_get("next_seq")?;
        Ok(Self {
            rowid: row.try_get("rowid")?,
            id: id.parse().map_err(|e| corrupt("job id", e))?,
            project_id: row.try_get("project_id")?,
            client_id: client_id.parse().map_err(|e| corrupt("client id", e))?,
            state: state.parse().map_err(|e| corrupt("job state", e))?,
            version: row.try_get("version")?,
            build_number: build_number
                .map(|n| u32::try_from(n).map_err(|e| corrupt("build number", e)))
                .transpose()?,
            target: target.parse().map_err(|e| corrupt("target", e))?,
            config_json: row.try_get("config_json")?,
            snapshot_hash: row.try_get("snapshot_hash")?,
            cancel_requested: row.try_get::<i64, _>("cancel_requested")? != 0,
            next_seq: u64::try_from(next_seq).map_err(|e| corrupt("next_seq", e))?,
            created_at: row.try_get("created_at")?,
            queued_at: row.try_get("queued_at")?,
            started_at: row.try_get("started_at")?,
            finished_at: row.try_get("finished_at")?,
            error_code: row.try_get("error_code")?,
            error_message: row.try_get("error_message")?,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct JobFilter {
    pub state: Option<JobState>,
    pub project_id: Option<String>,
    /// Only jobs of projects this client has access to (`None`: every job).
    pub visible_to: Option<ClientId>,
    /// Return jobs with a rowid strictly below this value (keyset pagination).
    pub before_rowid: Option<i64>,
    pub limit: u32,
}

#[derive(Clone, Debug)]
pub struct NewEvent {
    pub stage: JobState,
    pub kind: String,
    pub level: LogLevel,
    pub message: String,
}

impl NewEvent {
    pub fn log(stage: JobState, level: LogLevel, message: impl Into<String>) -> Self {
        Self {
            stage,
            kind: "log".to_string(),
            level,
            message: message.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventRecord {
    pub job_id: JobId,
    pub seq: u64,
    pub time: String,
    pub kind: String,
    pub stage: String,
    pub level: String,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct NewArtifact {
    pub job_id: JobId,
    pub kind: String,
    pub name: String,
    /// Path relative to the managed artifacts root.
    pub rel_path: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactRecord {
    pub id: String,
    pub job_id: JobId,
    pub kind: String,
    pub name: String,
    pub rel_path: String,
    pub sha256: String,
    pub size: u64,
    pub backup_state: String,
    pub created_at: String,
    pub backed_up_at: Option<String>,
    /// Set once the local copy was removed by an approved prune (the backup copy remains).
    pub pruned_at: Option<String>,
}

/// A request to move a job between states, applied together with its event.
#[derive(Clone, Debug)]
pub struct Transition {
    pub job_id: JobId,
    pub from: JobState,
    pub to: JobState,
    pub message: String,
    pub level: LogLevel,
    /// Error details persisted on the job (Failed/Interrupted/Cancelled).
    pub error: Option<(String, String)>,
}

impl Transition {
    pub fn new(job_id: JobId, from: JobState, to: JobState, message: impl Into<String>) -> Self {
        Self {
            job_id,
            from,
            to,
            message: message.into(),
            level: LogLevel::Info,
            error: None,
        }
    }

    pub fn with_error(mut self, code: impl Into<String>, message: impl Into<String>) -> Self {
        self.error = Some((code.into(), message.into()));
        self.level = LogLevel::Error;
        self
    }

    pub fn level(mut self, level: LogLevel) -> Self {
        self.level = level;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The job was idle and is now `Cancelled`.
    Cancelled,
    /// The job is running; the flag was set and the runner must stop it.
    Requested,
    AlreadyCancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct QueueCounts {
    pub queued: u64,
    pub active: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotRecord {
    pub job_id: JobId,
    pub sha256: String,
    pub size: u64,
    pub created_at: String,
}

/// Worker-side signing/distribution profile. Holds references only; the API key
/// itself is an owner-only file named by `api_key_ref`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SigningProfile {
    pub id: String,
    pub team_id: String,
    pub signing_mode: String,
    pub keychain_ref: Option<String>,
    pub api_key_id: String,
    pub issuer_id: String,
    pub api_key_ref: String,
    /// Manifest group ref -> App Store Connect group name.
    pub beta_groups: std::collections::BTreeMap<String, String>,
    pub created_at: String,
    pub updated_at: String,
}

/// `deployments.state` of a job that failed because the IPA or build itself was refused.
pub const DEPLOYMENT_REJECTED: &str = "rejected";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeploymentRecord {
    pub job_id: JobId,
    pub attempt: u32,
    /// `upload`, `processing`, `distributing`, `ready`, `needs_action` or `failed`.
    pub state: String,
    pub profile_ref: String,
    pub apple_app_id: Option<String>,
    pub apple_build_id: Option<String>,
    pub group_ref: Option<String>,
    pub detail: Option<String>,
    pub last_checked_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}
