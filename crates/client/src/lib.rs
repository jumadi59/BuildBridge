//! API client shared by the CLI and (later) the Tauri desktop backend.
//!
//! Memory use is bounded: artifact downloads stream to disk through a hashing
//! writer, and event replay is paged.

pub mod outbox;
mod pairing;
mod profile;
mod stream;
pub mod unity;

pub use pairing::{Paired, fetch_ca, pair, pair_with_code};
pub use profile::{Profile, ProfileStore};

use futures_util::StreamExt;
use jbb_config::{MANIFEST_FILE_NAME, MAX_MANIFEST_BYTES, Manifest};
use jbb_core::{Framework, JobId, Platform, Target};
use jbb_protocol::*;
use reqwest::{Method, StatusCode, header};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("cannot reach the worker: {0}")]
    Transport(String),
    #[error("{} (HTTP {status}, code {})", envelope.message, envelope.code)]
    Api { status: u16, envelope: Box<ErrorEnvelope> },
    #[error("unexpected response from the worker: {0}")]
    Unexpected(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("integrity check failed: {0}")]
    Integrity(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
}

impl ClientError {
    /// True when the failure is an authentication/authorization problem.
    pub fn is_auth(&self) -> bool {
        matches!(self, Self::Api { status, .. } if *status == 401 || *status == 403)
    }

    /// Refused for lack of access to the project: the token is fine, the operator has to grant it.
    pub fn is_forbidden(&self) -> bool {
        matches!(self, Self::Api { status: 403, .. })
    }

    pub fn is_transport(&self) -> bool {
        matches!(self, Self::Transport(_))
    }

    pub fn api_code(&self) -> Option<&str> {
        match self {
            Self::Api { envelope, .. } => Some(&envelope.code),
            _ => None,
        }
    }
}

pub type Result<T, E = ClientError> = std::result::Result<T, E>;

#[derive(Clone)]
pub struct ApiClient {
    base: String,
    token: String,
    http: reqwest::Client,
    /// Same as `http` but without a read timeout (long uploads).
    upload_http: reqwest::Client,
    /// Pinned CA, reused for WebSocket connections.
    ca_pem: Option<String>,
}

// Never print the token.
impl fmt::Debug for ApiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiClient")
            .field("base", &self.base)
            .field("token", &"***")
            .finish()
    }
}

impl ApiClient {
    pub fn new(base_url: &str, token: &str) -> Result<Self> {
        Self::with_ca(base_url, token, None)
    }

    /// Like [`new`](Self::new), but when `ca_pem` is given only that CA is trusted
    /// (the worker's pinned private CA; the system store is ignored).
    pub fn with_ca(base_url: &str, token: &str, ca_pem: Option<&str>) -> Result<Self> {
        let ca = ca_pem
            .map(|pem| reqwest::Certificate::from_pem(pem.as_bytes()))
            .transpose()
            .map_err(|e| ClientError::InvalidInput(format!("invalid CA certificate: {e}")))?;
        let base = base_url.trim_end_matches('/').to_string();
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(ClientError::InvalidInput(
                "worker URL must start with http:// or https://".into(),
            ));
        }
        if token.is_empty() || token.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(ClientError::InvalidInput("API token is empty or malformed".into()));
        }
        let build = |read_timeout: Option<Duration>| {
            let mut b = reqwest::Client::builder().connect_timeout(Duration::from_secs(5));
            if let Some(ca) = &ca {
                b = b.tls_certs_only([ca.clone()]);
            }
            if let Some(t) = read_timeout {
                b = b.read_timeout(t);
            }
            b
                // Never follow redirects: the bearer token must not leave the worker.
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(concat!("jbb/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|e| ClientError::Transport(e.to_string()))
        };
        let http = build(Some(Duration::from_secs(30)))?;
        // Snapshot uploads can legitimately take minutes with no response bytes.
        let upload_http = build(None)?;
        Ok(Self {
            base,
            token: token.to_string(),
            http,
            upload_http,
            ca_pem: ca_pem.map(str::to_string),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}{}", self.base, API_PREFIX, path)
    }

    fn request(&self, method: Method, url: String) -> reqwest::RequestBuilder {
        self.http.request(method, url).bearer_auth(&self.token)
    }

    async fn send(&self, rb: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let response = rb.send().await.map_err(transport_error)?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let body = response.bytes().await.unwrap_or_default();
        let envelope = serde_json::from_slice::<ErrorEnvelope>(&body).unwrap_or_else(|_| ErrorEnvelope {
            code: "http_error".into(),
            message: format!("worker returned HTTP {status}"),
            stage: None,
            retryable: status.is_server_error(),
            details: None,
        });
        Err(ClientError::Api {
            status: status.as_u16(),
            envelope: Box::new(envelope),
        })
    }

    /// Anonymous JSON call (no bearer token), used by pairing.
    pub(crate) async fn json_anonymous<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl serde::Serialize>,
    ) -> Result<T> {
        let mut rb = self.http.request(method, self.url(path));
        if let Some(body) = body {
            rb = rb.json(body);
        }
        self.json(rb).await
    }

    async fn json<T: DeserializeOwned>(&self, rb: reqwest::RequestBuilder) -> Result<T> {
        let response = self.send(rb).await?;
        response
            .json::<T>()
            .await
            .map_err(|e| ClientError::Unexpected(e.to_string()))
    }

    /// Anonymous liveness probe.
    pub async fn health(&self) -> Result<HealthResponse> {
        self.json(self.http.get(format!("{}/health", self.base))).await
    }

    pub async fn worker(&self) -> Result<WorkerInfo> {
        self.json(self.request(Method::GET, self.url("/worker"))).await
    }

    pub async fn storage_status(&self) -> Result<StorageStatus> {
        self.json(self.request(Method::GET, self.url("/storage"))).await
    }

    /// `dry_run == true` only reports the plan; `false` deletes what the plan lists.
    pub async fn storage_prune(&self, dry_run: bool) -> Result<PruneReport> {
        self.json(
            self.request(Method::POST, self.url("/storage/prune"))
                .json(&PruneRequest { dry_run }),
        )
        .await
    }

    pub async fn storage_backup(&self) -> Result<BackupReport> {
        self.json(self.request(Method::POST, self.url("/storage/backup"))).await
    }

    /// Runs the worker's read-only environment checks.
    pub async fn doctor(&self) -> Result<DoctorReport> {
        self.json(self.request(Method::POST, self.url("/doctor"))).await
    }

    pub async fn register_project(&self, manifest_yaml: &str) -> Result<ProjectView> {
        let body = RegisterProjectRequest {
            manifest_yaml: manifest_yaml.to_string(),
        };
        self.json(self.request(Method::POST, self.url("/projects")).json(&body))
            .await
    }

    pub async fn projects(&self) -> Result<Vec<ProjectView>> {
        self.json(self.request(Method::GET, self.url("/projects"))).await
    }

    /// Creates a job; returns `(job, created)` where `created` is false when the
    /// idempotency key replayed an earlier identical request.
    pub async fn create_job(&self, idempotency_key: &str, req: &CreateJobRequest) -> Result<(JobView, bool)> {
        let rb = self
            .request(Method::POST, self.url("/jobs"))
            .header(IDEMPOTENCY_HEADER, idempotency_key)
            .json(req);
        let response = self.send(rb).await?;
        let created = response.status() == StatusCode::CREATED;
        let job = response
            .json::<JobView>()
            .await
            .map_err(|e| ClientError::Unexpected(e.to_string()))?;
        Ok((job, created))
    }

    pub async fn commit_job(&self, id: JobId, snapshot_sha256: Option<&str>) -> Result<JobView> {
        let body = CommitRequest {
            snapshot_sha256: snapshot_sha256.map(str::to_string),
        };
        self.json(
            self.request(Method::POST, self.url(&format!("/jobs/{id}/commit")))
                .json(&body),
        )
        .await
    }

    /// Streams a packed snapshot archive to the worker (never loaded into memory).
    pub async fn upload_snapshot(&self, id: JobId, archive: &Path, sha256: &str, size: u64) -> Result<SnapshotView> {
        let file = tokio::fs::File::open(archive).await?;
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::with_capacity(file, 256 * 1024));
        let rb = self
            .upload_http
            .put(self.url(&format!("/jobs/{id}/snapshot")))
            .bearer_auth(&self.token)
            .header(SNAPSHOT_SHA256_HEADER, sha256)
            .header(header::CONTENT_TYPE, "application/zstd")
            .header(header::CONTENT_LENGTH, size)
            .body(body);
        self.json(rb).await
    }

    pub async fn job(&self, id: JobId) -> Result<JobView> {
        self.json(self.request(Method::GET, self.url(&format!("/jobs/{id}"))))
            .await
    }

    pub async fn jobs(
        &self,
        state: Option<&str>,
        project: Option<&str>,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<JobList> {
        let mut query: Vec<(&str, String)> = vec![("limit", limit.to_string())];
        if let Some(s) = state {
            query.push(("state", s.to_string()));
        }
        if let Some(p) = project {
            query.push(("project_id", p.to_string()));
        }
        if let Some(c) = cursor {
            query.push(("cursor", c.to_string()));
        }
        self.json(self.request(Method::GET, self.url("/jobs")).query(&query))
            .await
    }

    pub async fn events(&self, id: JobId, after: u64, limit: u32) -> Result<EventPage> {
        let rb = self
            .request(Method::GET, self.url(&format!("/jobs/{id}/events")))
            .query(&[("after", after.to_string()), ("limit", limit.to_string())]);
        self.json(rb).await
    }

    pub async fn cancel(&self, id: JobId) -> Result<JobView> {
        self.json(self.request(Method::POST, self.url(&format!("/jobs/{id}/cancel"))))
            .await
    }

    /// Retries a finished or interrupted job (see `POST /jobs/{id}/retry`). A rebuild returns a
    /// new job; repeating the call returns that same job.
    pub async fn retry(&self, id: JobId, stage: Option<RetryStage>) -> Result<JobView> {
        let rb = self
            .request(Method::POST, self.url(&format!("/jobs/{id}/retry")))
            .json(&RetryRequest { stage });
        self.json(rb).await
    }

    /// Continues a waiting TestFlight job (see `POST /jobs/{id}/resume`).
    pub async fn resume(&self, id: JobId, reupload: bool) -> Result<JobView> {
        let rb = self
            .request(Method::POST, self.url(&format!("/jobs/{id}/resume")))
            .json(&ResumeRequest { reupload });
        self.json(rb).await
    }

    /// Sends the build of a finished TestFlight job to App Store review (see
    /// `POST /jobs/{id}/release`). Without `confirm` nothing changes at Apple.
    pub async fn release(&self, id: JobId, whats_new: Option<String>, confirm: bool) -> Result<ReleaseView> {
        let rb = self
            .request(Method::POST, self.url(&format!("/jobs/{id}/release")))
            .json(&ReleaseRequest { whats_new, confirm });
        self.json(rb).await
    }

    pub async fn deployment(&self, id: JobId) -> Result<DeploymentView> {
        self.json(self.request(Method::GET, self.url(&format!("/jobs/{id}/deployment"))))
            .await
    }

    pub async fn artifacts(&self, id: JobId) -> Result<ArtifactList> {
        self.json(self.request(Method::GET, self.url(&format!("/jobs/{id}/artifacts"))))
            .await
    }

    /// Streams an artifact to `dest`, verifying size and SHA-256 before the file
    /// becomes visible (written to `<dest>.part`, then renamed).
    pub async fn download_artifact(&self, artifact: &ArtifactView, dest: &Path) -> Result<()> {
        let rb = self.request(
            Method::GET,
            self.url(&format!("/jobs/{}/artifacts/{}", artifact.job_id, artifact.id)),
        );
        let response = self.send(rb).await?;
        if let Some(len) = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
            && len != artifact.size
        {
            return Err(ClientError::Integrity(format!(
                "size mismatch: expected {} bytes, server announced {len}",
                artifact.size
            )));
        }
        let mut part: PathBuf = dest.to_path_buf();
        let mut name = part.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(".part");
        part.set_file_name(name);

        let result = async {
            let mut file = tokio::fs::File::create(&part).await?;
            let mut hasher = Sha256::new();
            let mut total = 0u64;
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(transport_error)?;
                total += chunk.len() as u64;
                if total > artifact.size {
                    return Err(ClientError::Integrity("download is larger than announced".into()));
                }
                hasher.update(&chunk);
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            file.sync_all().await?;
            if total != artifact.size {
                return Err(ClientError::Integrity(format!(
                    "expected {} bytes, received {total}",
                    artifact.size
                )));
            }
            let digest = hex::encode(hasher.finalize());
            if digest != artifact.sha256 {
                return Err(ClientError::Integrity("SHA-256 mismatch".into()));
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => {
                tokio::fs::rename(&part, dest).await?;
                Ok(())
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(&part).await;
                Err(e)
            }
        }
    }

    /// Replays and follows a job's events until it reaches a terminal state,
    /// calling `on_event` for each event exactly once, in order. Safe to call
    /// again after a disconnect with the last seen `after` value: nothing is
    /// missed and nothing is repeated.
    pub async fn follow_events(
        &self,
        id: JobId,
        mut after: u64,
        poll: Duration,
        mut on_event: impl FnMut(&EventView),
    ) -> Result<JobView> {
        const PAGE: u32 = MAX_EVENTS_PER_PAGE;
        loop {
            let page = self.events(id, after, PAGE).await?;
            for event in &page.events {
                on_event(event);
            }
            after = page.last_seq;
            if page.complete {
                return self.job(id).await;
            }
            if page.events.len() < PAGE as usize {
                tokio::time::sleep(poll).await;
            }
        }
    }
}

/// Why `worker` cannot build a project for `platform`, in words for the person running the client;
/// `None` when it can. A worker that does not list platforms (older than Android support) is iOS only.
pub fn platform_refusal(platform: Platform, worker: &WorkerInfo) -> Option<String> {
    let supported = worker.effective_platforms();
    if supported.contains(&platform) {
        return None;
    }
    let list = supported.iter().map(|p| p.as_str()).collect::<Vec<_>>().join(", ");
    let os = if worker.os.is_empty() {
        String::new()
    } else {
        format!(" ({})", worker.os)
    };
    Some(format!(
        "this project builds for {p}, but worker `{}`{os} only builds for [{list}]; \
         use a worker that supports {p} (nothing was uploaded)",
        worker.name,
        p = platform.as_str(),
    ))
}

/// Why `worker` cannot run a job with `target` for a `framework` project on `platform`, in words for
/// the person running the client; `None` when it can (nothing was uploaded either way).
///
/// `build` and `testflight` need the platform ([`platform_refusal`]). `export-ios` is a role, not a platform: only a worker that lists it in its
/// targets can run it, only for a Unity iOS project, and a Windows worker that builds `[android]`
/// still refuses an iOS build. A worker that predates `targets` never exports.
pub fn target_refusal(target: Target, framework: Framework, platform: Platform, worker: &WorkerInfo) -> Option<String> {
    let targets = worker.effective_targets();
    match target {
        Target::Build | Target::Testflight => {
            // Whether the worker distributes is left to the worker, which answers a testflight job it
            // cannot run with a clear 422 (unsupported_target) naming the missing backend.
            platform_refusal(platform, worker)
        }
        Target::ExportIos => {
            if framework != Framework::Unity || platform != Platform::Ios {
                return Some(format!(
                    "target `export-ios` is only for Unity iOS projects, not {} on {} (nothing was uploaded)",
                    framework.as_str(),
                    platform.as_str()
                ));
            }
            if !targets.contains(&Target::ExportIos) {
                return Some(format!(
                    "worker `{}` cannot export an Xcode project (it does not list `export-ios`; \
                     an older worker never does); use a worker that exports (nothing was uploaded)",
                    worker.name
                ));
            }
            None
        }
    }
}

/// Reads and validates a manifest from a project directory or a file path.
/// Returns the raw YAML (sent to the worker, which re-validates) and the parsed manifest.
pub fn read_manifest(path: &Path) -> Result<(String, Manifest)> {
    let file = if path.is_dir() {
        path.join(MANIFEST_FILE_NAME)
    } else {
        path.to_path_buf()
    };
    let len = std::fs::metadata(&file)
        .map_err(|e| ClientError::InvalidInput(format!("cannot read {}: {e}", file.display())))?
        .len();
    if len > MAX_MANIFEST_BYTES as u64 {
        return Err(ClientError::InvalidInput(format!(
            "{} is larger than {MAX_MANIFEST_BYTES} bytes",
            file.display()
        )));
    }
    let yaml = std::fs::read_to_string(&file)
        .map_err(|e| ClientError::InvalidInput(format!("cannot read {}: {e}", file.display())))?;
    let manifest = Manifest::parse(&yaml).map_err(|e| ClientError::InvalidInput(e.to_string()))?;
    Ok((yaml, manifest))
}

/// Turns a transport failure into a message that says what went wrong. `reqwest` reports a rejected
/// certificate only as "error sending request"; the real reason is further down the cause chain,
/// so the chain is walked and a certificate problem is named, with what to do about it. The URL is
/// never included (it may carry identifiers).
pub(crate) fn transport_error(e: reqwest::Error) -> ClientError {
    use std::error::Error;
    let e = e.without_url();
    let mut chain = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        chain.push_str(": ");
        chain.push_str(&s.to_string());
        source = s.source();
    }
    ClientError::Transport(match explain_certificate_error(&chain) {
        Some(hint) => format!("{hint} ({chain})"),
        None => chain,
    })
}

/// The hint for a TLS certificate failure found in an error chain, if it is one.
fn explain_certificate_error(chain: &str) -> Option<&'static str> {
    // rustls words these differently across versions (`NotValidForName` or "not valid for name").
    let c = chain.to_ascii_lowercase();
    if c.contains("notvalidforname") || c.contains("not valid for name") {
        Some(
            "the worker's certificate does not cover this address; on the worker run `jbb-agent tls status`, \
             use an address it lists, or add the name with `--tls-san <name>` and restart the agent",
        )
    } else if c.contains("unknownissuer") || c.contains("unknown issuer") || c.contains("unknown ca") {
        Some(
            "the worker's certificate is not signed by the CA this profile pinned; \
             if the worker was reinstalled, pair again",
        )
    } else if c.contains("expired") {
        Some("the worker's certificate has expired; restart the agent to renew it")
    } else if c.contains("notvalidyet") || c.contains("not valid yet") {
        Some("the worker's certificate is not valid yet; check the clock on this machine and on the worker")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_urls_and_tokens() {
        assert!(ApiClient::new("ftp://x", "jbb_abc").is_err());
        assert!(ApiClient::new("http://127.0.0.1:1", "").is_err());
        assert!(ApiClient::new("http://127.0.0.1:1", "a b").is_err());
        assert!(ApiClient::new("http://127.0.0.1:1/", "jbb_abc").is_ok());
    }

    #[test]
    fn debug_output_hides_token() {
        let c = ApiClient::new("http://127.0.0.1:1", "jbb_supersecret").unwrap();
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("supersecret"), "{dbg}");
    }

    #[tokio::test]
    async fn unreachable_worker_is_a_transport_error() {
        let c = ApiClient::new("http://127.0.0.1:9", "jbb_abc").unwrap();
        let err = c.worker().await.unwrap_err();
        assert!(err.is_transport(), "{err:?}");
    }
}

/// A worker announced on the local network. Discovery is a convenience for finding the address only;
/// it proves nothing about identity (pairing still pins the CA).
#[derive(Clone, Debug, serde::Serialize)]
pub struct DiscoveredWorker {
    pub name: String,
    pub url: String,
    pub addresses: Vec<String>,
}

/// Browses the LAN for workers for about `seconds` seconds (clamped to 1-15).
pub async fn discover_workers(seconds: u64) -> Result<Vec<DiscoveredWorker>> {
    let window = std::time::Duration::from_secs(seconds.clamp(1, 15));
    let found = tokio::task::spawn_blocking(move || jbb_discovery::browse(window))
        .await
        .map_err(|e| ClientError::Unexpected(e.to_string()))?
        .map_err(|e| ClientError::Unexpected(e.to_string()))?;
    Ok(found
        .into_iter()
        .filter(|f| f.tls)
        .filter_map(|f| {
            Some(DiscoveredWorker {
                url: f.url()?,
                addresses: f.addresses.iter().map(ToString::to_string).collect(),
                name: f.name,
            })
        })
        .collect())
}

#[cfg(test)]
mod transport_hint_tests {
    use super::explain_certificate_error;

    #[test]
    fn certificate_problems_are_named_and_other_errors_are_left_alone() {
        let name =
            explain_certificate_error("error sending request: invalid peer certificate: NotValidForName").unwrap();
        assert!(name.contains("tls status"), "{name}");
        // The wording rustls actually produced when this was tried against a real TLS server.
        let real = explain_certificate_error(
            "error sending request: client error (Connect): invalid peer certificate: certificate not valid for name \"127.0.0.2\"; certificate is only valid for IpAddress(127.0.0.1)",
        )
        .unwrap();
        assert!(real.contains("tls status"), "{real}");
        assert!(
            explain_certificate_error("invalid peer certificate: UnknownIssuer")
                .unwrap()
                .contains("pair again")
        );
        assert!(
            explain_certificate_error("invalid peer certificate: Expired")
                .unwrap()
                .contains("expired")
        );
        assert!(
            explain_certificate_error("invalid peer certificate: NotValidYet")
                .unwrap()
                .contains("clock")
        );
        assert_eq!(explain_certificate_error("connection refused"), None);
        assert_eq!(explain_certificate_error("operation timed out"), None);
    }
}

#[cfg(test)]
mod platform_tests {
    use super::*;

    /// An empty `platforms` is left out of the JSON, like an answer from a worker older than Android support.
    fn worker(platforms: Vec<Platform>) -> WorkerInfo {
        let mut v = serde_json::json!({
            "name": "w", "version": "1", "protocol_version": 1, "adapters": [], "frameworks": [],
            "os": "windows", "queue": {"queued": 0, "active": 0}, "disk_free_bytes": null, "uptime_secs": 0
        });
        if !platforms.is_empty() {
            v["platforms"] = serde_json::json!(platforms);
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_worker_without_platforms_is_ios_only() {
        let legacy = worker(vec![]);
        assert!(platform_refusal(Platform::Ios, &legacy).is_none());
        let msg = platform_refusal(Platform::Android, &legacy).unwrap();
        assert!(
            msg.contains("[ios]") && msg.contains("android") && msg.contains("windows"),
            "{msg}"
        );
    }

    #[test]
    fn both_directions_are_refused() {
        let android = worker(vec![Platform::Android]);
        assert!(platform_refusal(Platform::Android, &android).is_none());
        assert!(platform_refusal(Platform::Ios, &android).unwrap().contains("[android]"));
        let both = worker(Platform::ALL.to_vec());
        assert!(Platform::ALL.iter().all(|p| platform_refusal(*p, &both).is_none()));
    }

    fn with(platforms: Vec<Platform>, targets: &[&str], distribution: bool) -> WorkerInfo {
        let mut w = serde_json::to_value(worker(platforms)).unwrap();
        w["targets"] = serde_json::json!(targets);
        w["distribution"] = serde_json::json!(distribution);
        serde_json::from_value(w).unwrap()
    }

    #[test]
    fn a_windows_android_worker_refuses_ios_build_and_testflight() {
        let win = with(vec![Platform::Android], &["build"], false);
        for t in [Target::Build, Target::Testflight] {
            let msg = target_refusal(t, Framework::Unity, Platform::Ios, &win).unwrap();
            assert!(msg.contains("[android]"), "{msg}");
        }
        assert!(target_refusal(Target::Build, Framework::Unity, Platform::Android, &win).is_none());
    }

    #[test]
    fn a_mac_builds_and_distributes_but_does_not_export() {
        let mac = with(vec![Platform::Ios], &["build", "testflight"], true);
        assert!(target_refusal(Target::Build, Framework::Flutter, Platform::Ios, &mac).is_none());
        assert!(target_refusal(Target::Testflight, Framework::Flutter, Platform::Ios, &mac).is_none());
        let msg = target_refusal(Target::ExportIos, Framework::Unity, Platform::Ios, &mac).unwrap();
        assert!(msg.contains("export-ios"), "{msg}");
    }

    #[test]
    fn a_legacy_worker_never_exports() {
        let legacy = worker(vec![]);
        assert!(legacy.targets.is_empty());
        assert!(target_refusal(Target::Build, Framework::Unity, Platform::Ios, &legacy).is_none());
        assert!(target_refusal(Target::ExportIos, Framework::Unity, Platform::Ios, &legacy).is_some());
        let mut dist = legacy.clone();
        dist.distribution = true;
        assert!(target_refusal(Target::Testflight, Framework::Unity, Platform::Ios, &dist).is_none());
    }

    #[test]
    fn an_exporting_windows_worker_exports_unity_ios_only_and_still_refuses_ios_builds() {
        let win = with(vec![Platform::Android], &["build", "export-ios"], false);
        assert!(target_refusal(Target::ExportIos, Framework::Unity, Platform::Ios, &win).is_none());
        let msg = target_refusal(Target::ExportIos, Framework::Flutter, Platform::Ios, &win).unwrap();
        assert!(msg.contains("Unity"), "{msg}");
        assert!(target_refusal(Target::ExportIos, Framework::Unity, Platform::Android, &win).is_some());
        assert!(target_refusal(Target::Build, Framework::Unity, Platform::Ios, &win).is_some());
    }
}
