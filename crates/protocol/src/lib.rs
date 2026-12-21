//! Versioned wire DTOs shared by the agent, CLI and desktop client.
//!
//! These types are the API contract (`/api/v1`). Server-internal records live
//! in `jbb-database`; conversions happen at the server boundary so storage can
//! evolve without breaking clients.

use jbb_core::{BuildNumberSpec, Framework, JobId, JobState, Platform, Target};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;
pub const API_PREFIX: &str = "/api/v1";
pub const IDEMPOTENCY_HEADER: &str = "Idempotency-Key";
/// Max serialized size of free-form `adapter_options` accepted on job creation.
pub const MAX_ADAPTER_OPTIONS_BYTES: usize = 4096;
pub const MAX_EVENTS_PER_PAGE: u32 = 500;
pub const MAX_JOBS_PER_PAGE: u32 = 100;
/// Header carrying the SHA-256 (hex) of an uploaded snapshot archive.
pub const SNAPSHOT_SHA256_HEADER: &str = "X-Content-SHA256";
/// Default cap for one snapshot archive (compressed bytes).
pub const DEFAULT_MAX_SNAPSHOT_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// Error envelope returned for every non-2xx API response (spec §7).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueStatus {
    pub queued: u64,
    pub active: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub name: String,
    pub version: String,
    pub protocol_version: u32,
    /// Names of the registered build adapters.
    pub adapters: Vec<String>,
    pub frameworks: Vec<Framework>,
    /// Platforms this worker can build for. An empty list (a worker from before Android support)
    /// means the legacy `[ios]`; see [`WorkerInfo::effective_platforms`].
    #[serde(default)]
    pub platforms: Vec<Platform>,
    /// Operating system of the worker (`macos`, `windows`, `linux`); empty if the worker did not say.
    #[serde(default)]
    pub os: String,
    /// Frameworks whose builds need an uploaded source snapshot.
    #[serde(default)]
    pub snapshot_frameworks: Vec<Framework>,
    /// Whether this worker can distribute to TestFlight (`target: testflight`).
    #[serde(default)]
    pub distribution: bool,
    /// Job targets this worker accepts. An empty list (a worker from before `export-ios`) means the
    /// legacy set; see [`WorkerInfo::effective_targets`].
    #[serde(default)]
    pub targets: Vec<Target>,
    pub queue: QueueStatus,
    pub disk_free_bytes: Option<u64>,
    pub uptime_secs: u64,
    /// `home` or `travel` (M7); `None` for an agent that does not manage its network mode.
    #[serde(default)]
    pub network_mode: Option<String>,
}

impl WorkerInfo {
    /// The platforms this worker builds for. An empty list is the legacy `[ios]` only for a worker that does not
    /// advertise `targets` (older than `export-ios`); a worker that does and lists no platform has no build
    /// adapter (an export-only worker) and builds for none.
    pub fn effective_platforms(&self) -> Vec<Platform> {
        if self.platforms.is_empty() {
            if self.targets.is_empty() {
                vec![Platform::Ios]
            } else {
                Vec::new()
            }
        } else {
            self.platforms.clone()
        }
    }

    /// The job targets this worker accepts. An empty list is the legacy set: `build`, plus
    /// `testflight` when the worker distributes. A legacy worker never exports.
    pub fn effective_targets(&self) -> Vec<Target> {
        if self.targets.is_empty() {
            let mut t = vec![Target::Build];
            if self.distribution {
                t.push(Target::Testflight);
            }
            t
        } else {
            self.targets.clone()
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegisterProjectRequest {
    /// Raw `buildbridge.yaml` text; the worker validates it again.
    pub manifest_yaml: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectView {
    pub id: String,
    pub name: String,
    pub framework: Framework,
    pub bundle_id: String,
    /// Absent in answers from an older worker, which only knew iOS.
    #[serde(default)]
    pub platform: Platform,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateJobRequest {
    pub project_id: String,
    pub target: Target,
    /// Defaults to the manifest version.
    #[serde(default)]
    pub version: Option<String>,
    /// Defaults to the manifest build number policy.
    #[serde(default)]
    pub build_number: Option<BuildNumberSpec>,
    /// Lower-case hex SHA-256 of the source snapshot, if known at creation.
    #[serde(default)]
    pub snapshot_sha256: Option<String>,
    /// Adapter specific options (validated by the adapter). Size limited.
    #[serde(default)]
    pub adapter_options: Option<Value>,
}

/// Messages on `GET /jobs/{id}/stream` (WebSocket text frames, JSON).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamMessage {
    Event(EventView),
    /// The job is terminal and every event was sent.
    End {
        state: JobState,
        last_seq: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotView {
    pub job_id: JobId,
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CaResponse {
    pub ca_pem: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairRequest {
    pub code: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PairResponse {
    pub token: String,
    pub client_id: jbb_core::ClientId,
    pub client_name: String,
    pub worker_name: String,
}

// Never print the token.
impl std::fmt::Debug for PairResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairResponse")
            .field("client_id", &self.client_id)
            .field("client_name", &self.client_name)
            .field("token", &"***")
            .finish()
    }
}

/// Code-proof pairing (`POST /pair/proof`): the client proves it knows the pairing code *without sending
/// it*, bound to the CA fingerprint it saw (see `jbb_security::pairing_proof`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairProofRequest {
    pub nonce: String,
    pub proof: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PairProofResponse {
    pub token: String,
    pub client_id: jbb_core::ClientId,
    pub client_name: String,
    pub worker_name: String,
    /// The worker's own proof, so the client knows it talked to the real worker.
    pub server_proof: String,
}

impl std::fmt::Debug for PairProofResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairProofResponse")
            .field("client_id", &self.client_id)
            .field("token", &"***")
            .finish()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommitRequest {
    #[serde(default)]
    pub snapshot_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobView {
    pub id: JobId,
    pub project_id: String,
    pub state: JobState,
    pub target: Target,
    pub version: String,
    pub build_number: Option<u32>,
    pub cancel_requested: bool,
    pub created_at: String,
    pub queued_at: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub last_event_seq: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobList {
    pub jobs: Vec<JobView>,
    /// Pass back as `cursor` to fetch the next page.
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventView {
    pub job_id: JobId,
    pub seq: u64,
    pub time: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub stage: String,
    pub level: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventPage {
    pub events: Vec<EventView>,
    /// Highest sequence in this page (or the requested `after` when empty).
    pub last_seq: u64,
    /// True when the job is terminal and no more events will be produced.
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArtifactView {
    pub id: String,
    pub job_id: JobId,
    pub kind: String,
    pub name: String,
    pub sha256: String,
    pub size: u64,
    /// `pending`, `backed_up` or `failed`.
    #[serde(default)]
    pub backup_state: String,
    /// The local copy was removed by an approved prune; restore it from the backup.
    #[serde(default)]
    pub pruned: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArtifactList {
    pub artifacts: Vec<ArtifactView>,
}

/// Header carrying the SHA-256 of a downloaded artifact.
pub const ARTIFACT_SHA256_HEADER: &str = "x-content-sha256";

// ---- Storage management (M6) -------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactBackupCounts {
    pub pending: u64,
    pub backed_up: u64,
    pub failed: u64,
    /// Local copies removed by an approved prune (the backup copy remains).
    pub pruned: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageStatus {
    pub disk_free_bytes: Option<u64>,
    pub workspaces_bytes: u64,
    pub artifacts_bytes: u64,
    pub incoming_bytes: u64,
    pub backup_configured: bool,
    /// `None` when no backup is configured; otherwise whether the destination is writable now.
    pub backup_available: Option<bool>,
    pub artifacts: ArtifactBackupCounts,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PruneRequest {
    /// Default `true`: only report the plan. `false` is the explicit approval to delete.
    #[serde(default = "default_true")]
    pub dry_run: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PruneItem {
    /// `workspace` or `archive`.
    pub kind: String,
    pub job_id: Option<JobId>,
    pub name: String,
    pub bytes: u64,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PruneReport {
    pub dry_run: bool,
    pub items: Vec<PruneItem>,
    pub total_bytes: u64,
    /// Why things that look removable are being kept (never an error).
    pub kept: Vec<String>,
    pub removed: u64,
    pub freed_bytes: u64,
    pub failed: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupReport {
    pub copied: u64,
    pub already_backed_up: u64,
    pub failed: Vec<String>,
    /// Set when the destination cannot be used; nothing was changed and nothing is deleted.
    pub unavailable: Option<String>,
    /// File name of the database snapshot written to the backup, if any.
    pub database: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info_json(extra: serde_json::Value) -> WorkerInfo {
        let mut v = serde_json::json!({
            "name": "w", "version": "1", "protocol_version": 1, "adapters": [], "frameworks": [],
            "queue": {"queued": 0, "active": 0}, "disk_free_bytes": null, "uptime_secs": 0
        });
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn worker_info_without_targets_is_the_legacy_set() {
        let w = info_json(serde_json::json!({}));
        assert!(w.targets.is_empty());
        assert_eq!(w.effective_targets(), vec![Target::Build]);
        let d = info_json(serde_json::json!({"distribution": true}));
        assert_eq!(d.effective_targets(), vec![Target::Build, Target::Testflight]);
    }

    #[test]
    fn empty_platforms_are_legacy_ios_only_without_targets() {
        // A worker from before `targets` and `platforms` are advertised builds for ios.
        let legacy = info_json(serde_json::json!({}));
        assert_eq!(legacy.effective_platforms(), vec![Platform::Ios]);
        // An export-only worker advertises targets but no build platform: it builds for none.
        let export_only = info_json(serde_json::json!({"targets": ["export-ios"]}));
        assert!(export_only.effective_platforms().is_empty());
        let android = info_json(serde_json::json!({"platforms": ["android"], "targets": ["build"]}));
        assert_eq!(android.effective_platforms(), vec![Platform::Android]);
    }

    #[test]
    fn worker_info_targets_round_trip_with_export_ios() {
        let w = info_json(serde_json::json!({"targets": ["build", "export-ios"]}));
        assert_eq!(w.effective_targets(), vec![Target::Build, Target::ExportIos]);
        let v = serde_json::to_value(&w).unwrap();
        assert_eq!(v["targets"], serde_json::json!(["build", "export-ios"]));
    }

    #[test]
    fn create_job_request_accepts_minimal_json() {
        let r: CreateJobRequest = serde_json::from_str(r#"{"project_id":"p1","target":"build"}"#).unwrap();
        assert_eq!(r.target, Target::Build);
        assert!(r.build_number.is_none());
    }

    #[test]
    fn event_kind_is_serialized_as_type() {
        let e = EventView {
            job_id: JobId::new(),
            seq: 1,
            time: "2026-12-14T10:00:00.000Z".into(),
            kind: "stage.changed".into(),
            stage: "BUILDING".into(),
            level: "info".into(),
            message: "Archive started".into(),
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["type"], "stage.changed");
        assert!(v.get("kind").is_none());
        let back: EventView = serde_json::from_value(v).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn error_envelope_omits_empty_optionals() {
        let e = ErrorEnvelope {
            code: "not_found".into(),
            message: "nope".into(),
            stage: None,
            retryable: false,
            details: None,
        };
        let v = serde_json::to_value(&e).unwrap();
        assert!(v.get("stage").is_none() && v.get("details").is_none());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Result of `POST /doctor`: `ok` is false when any check failed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
}

/// Apple-side progress of a `testflight` job (`GET /jobs/{id}/deployment`).
/// Contains references and identifiers only, never credentials.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentView {
    pub job_id: JobId,
    pub attempt: u32,
    /// `uploading`, `upload_uncertain`, `apple_processing`, `needs_action`,
    /// `distributing`, `testflight_ready`, `completed` or `failed`.
    pub state: String,
    pub profile_ref: String,
    pub apple_app_id: Option<String>,
    pub apple_build_id: Option<String>,
    pub group_ref: Option<String>,
    pub detail: Option<String>,
    pub last_checked_at: Option<String>,
}

/// Which part of a finished job `POST /jobs/{id}/retry` repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RetryStage {
    /// Send the stored IPA again: same job and build number.
    Upload,
    /// Build the stored source snapshot again as a new job with a new build number.
    Build,
}

/// Body of `POST /jobs/{id}/retry` (optional).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryRequest {
    /// `None`: re-queue an interrupted job; otherwise upload again if the IPA is stored and was not rejected, else rebuild.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<RetryStage>,
}

/// Body of `POST /jobs/{id}/resume`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeRequest {
    /// Allow sending the IPA again when Apple has no record of the build
    /// (only meaningful for `UPLOAD_UNCERTAIN`).
    #[serde(default)]
    pub reupload: bool,
}

/// Body of `POST /jobs/{id}/release`: send the job's TestFlight build to App Store review.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseRequest {
    /// "What's New" text for every localization of the App Store version.
    #[serde(default)]
    pub whats_new: Option<String>,
    /// Without `true` nothing is changed at Apple: the answer only lists what would happen.
    #[serde(default)]
    pub confirm: bool,
}

/// Result of `POST /jobs/{id}/release`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseView {
    pub job_id: String,
    /// `true` once Apple accepted the submission; `false` for a check without `confirm`.
    pub submitted: bool,
    pub submission_id: Option<String>,
    pub version_id: String,
    /// App Store state of the version before this request.
    pub version_state: String,
    /// What was done (or, without `confirm`, what would be done).
    pub steps: Vec<String>,
}
