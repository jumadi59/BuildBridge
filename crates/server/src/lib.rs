//! HTTP API (`/api/v1`) for the headless agent.
//!
//! Worker endpoints use authenticated requests. See the pairing quickstart in docs/BETA.md.

mod auth;
mod error;
mod pairing;
mod retry;
mod routes;
mod stream;
mod tls;
mod upload;

pub use error::{ApiError, ApiResult};
pub use tls::{TlsError, TlsInfo, TlsListener, TlsMaterial, pem_fingerprint};

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::{get, post, put};
use jbb_orchestrator::Orchestrator;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tower::limit::ConcurrencyLimitLayer;

/// Max JSON request body (spec: limit body sizes). Source uploads (M1) use a
/// separate streaming route with their own limits.
pub const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;
/// Max in-flight requests, bounding per-request memory and tasks.
pub const MAX_CONCURRENT_REQUESTS: usize = 64;
/// Max simultaneously open WebSocket log streams.
pub const MAX_LOG_STREAMS: usize = 32;

#[derive(Clone)]
pub struct AppState {
    pub orchestrator: Orchestrator,
    pub started: Instant,
    pub worker_name: Arc<str>,
    /// Largest accepted snapshot archive (compressed bytes).
    pub max_snapshot_bytes: u64,
    /// Only one snapshot upload runs at a time (bounded disk and I/O).
    pub(crate) upload_slot: Arc<Semaphore>,
    /// Retries run one at a time, so a repeated request cannot create a second job.
    pub(crate) retry_lock: Arc<tokio::sync::Mutex<()>>,
    /// PEM of the pinned CA when serving TLS (enables the pairing endpoints).
    pub ca_pem: Option<Arc<str>>,
    /// Cancelled when the server shuts down, so open log streams close.
    pub shutdown: CancellationToken,
    pub(crate) stream_slots: Arc<Semaphore>,
    pub(crate) pair_failures: Arc<Mutex<VecDeque<Instant>>>,
    /// Backup and retention (`/storage/*`); `None` answers 503.
    pub storage: Option<jbb_storage::Storage>,
    /// Current network mode label (`home`/`travel`), shared with the agent's mode controller.
    pub network_mode: Arc<Mutex<Option<String>>>,
}

impl AppState {
    pub fn new(orchestrator: Orchestrator, worker_name: impl Into<Arc<str>>) -> Self {
        Self {
            orchestrator,
            started: Instant::now(),
            worker_name: worker_name.into(),
            max_snapshot_bytes: jbb_protocol::DEFAULT_MAX_SNAPSHOT_BYTES,
            upload_slot: Arc::new(Semaphore::new(1)),
            retry_lock: Arc::default(),
            ca_pem: None,
            shutdown: CancellationToken::new(),
            stream_slots: Arc::new(Semaphore::new(MAX_LOG_STREAMS)),
            pair_failures: Arc::new(Mutex::new(VecDeque::new())),
            storage: None,
            network_mode: Arc::new(Mutex::new(None)),
        }
    }

    /// Records the network mode shown by `GET /worker`.
    pub fn set_network_mode(&self, label: &str) {
        if let Ok(mut m) = self.network_mode.lock() {
            *m = Some(label.to_string());
        }
    }

    /// Enables `/storage/status`, `/storage/prune` and `/storage/backup`.
    pub fn with_storage(mut self, storage: jbb_storage::Storage) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Enables pairing: the CA clients must pin is served at `/pair/ca`.
    pub fn with_tls(mut self, material: &TlsMaterial) -> Self {
        self.ca_pem = Some(Arc::from(material.ca_pem.as_str()));
        self
    }

    /// Caps simultaneously open WebSocket log streams (0 disables streaming).
    pub fn with_max_log_streams(mut self, n: usize) -> Self {
        self.stream_slots = Arc::new(Semaphore::new(n));
        self
    }

    pub fn with_max_snapshot_bytes(mut self, bytes: u64) -> Self {
        self.max_snapshot_bytes = bytes;
        self
    }
}

pub fn router(state: AppState) -> Router {
    // Streaming upload: the JSON body limit does not apply; `upload` enforces its own.
    let upload = Router::new().route(
        "/jobs/{id}/snapshot",
        put(upload::put_snapshot).layer(DefaultBodyLimit::disable()),
    );

    // Everything about one job: `require_job_access` answers 404 to clients without access.
    let jobs = Router::new()
        .merge(upload)
        .route("/jobs/{id}", get(routes::get_job))
        .route("/jobs/{id}/commit", post(routes::commit_job))
        .route("/jobs/{id}/events", get(routes::job_events))
        .route("/jobs/{id}/stream", get(stream::stream))
        .route("/jobs/{id}/cancel", post(routes::cancel_job))
        .route("/jobs/{id}/retry", post(retry::retry_job))
        .route("/jobs/{id}/resume", post(routes::resume_job))
        .route("/jobs/{id}/release", post(routes::release_job))
        .route("/jobs/{id}/deployment", get(routes::get_deployment))
        .route("/jobs/{id}/artifacts", get(routes::list_artifacts))
        .route("/jobs/{id}/artifacts/{artifact_id}", get(routes::download_artifact))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth::require_job_access));

    let api = Router::new()
        .merge(jobs)
        .route("/worker", get(routes::worker))
        .route("/doctor", post(routes::doctor))
        .route("/storage", get(routes::storage_status))
        .route("/storage/prune", post(routes::storage_prune))
        .route("/storage/backup", post(routes::storage_backup))
        .route("/projects", post(routes::register_project).get(routes::list_projects))
        .route("/jobs", post(routes::create_job).get(routes::list_jobs))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth::require_auth));

    // Anonymous: needed before a client has any credentials.
    let pairing = Router::new()
        .route("/pair/ca", get(pairing::ca))
        .route("/pair", post(pairing::pair))
        .route("/pair/proof", post(pairing::pair_proof));

    Router::new()
        .route("/health", get(routes::health))
        .nest(jbb_protocol::API_PREFIX, pairing.merge(api))
        .fallback(routes::not_found)
        .layer(DefaultBodyLimit::max(MAX_JSON_BODY_BYTES))
        .layer(ConcurrencyLimitLayer::new(MAX_CONCURRENT_REQUESTS))
        .with_state(state)
}

/// Serves the API until `shutdown` is cancelled, then drains in-flight requests.
pub async fn serve(listener: TcpListener, mut state: AppState, shutdown: CancellationToken) -> std::io::Result<()> {
    state.shutdown = shutdown.clone();
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async move { shutdown.cancelled().await })
        .await
}

/// Serves the API over TLS (private CA, TLS 1.3 only) until `shutdown` is cancelled.
pub async fn serve_tls(
    listener: TcpListener,
    mut state: AppState,
    material: &TlsMaterial,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    state.shutdown = shutdown.clone();
    let tls = TlsListener::new(listener, material.acceptor())?;
    axum::serve(tls, router(state))
        .with_graceful_shutdown(async move { shutdown.cancelled().await })
        .await
}
