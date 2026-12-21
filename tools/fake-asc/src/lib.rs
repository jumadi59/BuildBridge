//! A deterministic, in-process mock of the parts of the App Store Connect API
//! that JBB uses. It verifies the ES256 JWT on every request, so the real
//! `HttpAsc` client (key handling, header, claims) is exercised end to end.
//!
//! Tests drive it through the shared [`FakeState`]; the fake Transporter
//! registers uploads via `POST /__admin/uploads` (no auth, test-only).

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use jbb_testflight::jwt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct FakeBuild {
    pub id: String,
    pub app_id: String,
    pub short_version: String,
    pub build_number: String,
    /// `PROCESSING`, `VALID`, `INVALID` or `FAILED`.
    pub state: String,
    pub polls_left: u32,
    pub final_state: String,
    pub uses_non_exempt_encryption: Option<bool>,
    pub group_ids: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct FakeGroup {
    pub id: String,
    pub app_id: String,
    pub name: String,
    pub internal: bool,
    pub all_builds: bool,
}

#[derive(Clone, Debug)]
pub struct FakeVersion {
    pub id: String,
    pub app_id: String,
    pub version_string: String,
    /// `PREPARE_FOR_SUBMISSION`, `WAITING_FOR_REVIEW`, ...
    pub state: String,
    pub release_type: String,
    pub build_id: Option<String>,
    /// `(localization id, whatsNew)`.
    pub localizations: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct FakeSubmission {
    pub id: String,
    pub app_id: String,
    /// `READY_FOR_REVIEW` until submitted, then `WAITING_FOR_REVIEW`.
    pub state: String,
    pub version_ids: Vec<String>,
}

#[derive(Debug, Default)]
pub struct FakeState {
    pub public_key: Vec<u8>,
    pub key_id: String,
    pub issuer_id: String,
    pub apps: Vec<(String, String)>,
    pub builds: Vec<FakeBuild>,
    pub groups: Vec<FakeGroup>,
    pub versions: Vec<FakeVersion>,
    pub submissions: Vec<FakeSubmission>,
    /// Every request as `METHOD path?query`, in order.
    pub requests: Vec<String>,
    pub bad_tokens: u32,
    /// The next N authenticated requests answer 503.
    pub fail_next: u32,
    /// Every authenticated request answers 401 (revoked key).
    pub revoked: bool,
    /// Polls before a freshly uploaded build leaves PROCESSING.
    pub processing_polls: u32,
    /// Final state for freshly uploaded builds.
    pub final_state: String,
    /// What `usesNonExemptEncryption` is for freshly uploaded builds.
    pub new_build_compliance: Option<bool>,
    /// Uploads seen: `(bundle, version, build)`.
    pub uploads: Vec<(String, String, String)>,
    next_id: u32,
}

impl FakeState {
    pub fn add_app(&mut self, bundle_id: &str) -> String {
        let id = self.id("app");
        self.apps.push((id.clone(), bundle_id.to_string()));
        id
    }

    pub fn add_group(&mut self, app_id: &str, name: &str, internal: bool, all_builds: bool) -> String {
        let id = self.id("grp");
        self.groups.push(FakeGroup {
            id: id.clone(),
            app_id: app_id.to_string(),
            name: name.to_string(),
            internal,
            all_builds,
        });
        id
    }

    /// Adds an iOS App Store version in `PREPARE_FOR_SUBMISSION` with one localization.
    pub fn add_version(&mut self, app_id: &str, version: &str) -> String {
        let id = self.id("ver");
        let loc = self.id("loc");
        self.versions.push(FakeVersion {
            id: id.clone(),
            app_id: app_id.to_string(),
            version_string: version.to_string(),
            state: "PREPARE_FOR_SUBMISSION".into(),
            release_type: "AFTER_APPROVAL".into(),
            build_id: None,
            localizations: vec![(loc, "old".into())],
        });
        id
    }

    /// Adds an already-valid build (e.g. from an earlier upload).
    pub fn add_build(&mut self, app_id: &str, version: &str, number: &str, compliance: Option<bool>) -> String {
        let id = self.id("bld");
        self.builds.push(FakeBuild {
            id: id.clone(),
            app_id: app_id.to_string(),
            short_version: version.to_string(),
            build_number: number.to_string(),
            state: "VALID".into(),
            polls_left: 0,
            final_state: "VALID".into(),
            uses_non_exempt_encryption: compliance,
            group_ids: vec![],
        });
        id
    }

    fn id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}-{}", self.next_id)
    }

    fn internal_state(&self, b: &FakeBuild) -> &'static str {
        if b.state != "VALID" {
            return "PROCESSING";
        }
        if b.uses_non_exempt_encryption.is_none() {
            return "MISSING_EXPORT_COMPLIANCE";
        }
        let in_group = b
            .group_ids
            .iter()
            .any(|g| self.groups.iter().any(|x| &x.id == g && x.internal))
            || self
                .groups
                .iter()
                .any(|g| g.app_id == b.app_id && g.internal && g.all_builds);
        if in_group {
            "READY_FOR_BETA_TESTING"
        } else {
            "READY_FOR_BETA_SUBMISSION"
        }
    }
}

pub type Shared = Arc<Mutex<FakeState>>;

pub struct FakeAsc {
    pub url: String,
    pub addr: SocketAddr,
    pub state: Shared,
    shutdown: CancellationToken,
}

impl FakeAsc {
    /// Starts the mock on a random loopback port. `public_key` is the
    /// uncompressed P-256 point matching the API key the agent will use.
    pub async fn start(public_key: Vec<u8>, key_id: &str, issuer_id: &str) -> std::io::Result<Self> {
        let state: Shared = Arc::new(Mutex::new(FakeState {
            public_key,
            key_id: key_id.to_string(),
            issuer_id: issuer_id.to_string(),
            final_state: "VALID".into(),
            new_build_compliance: Some(false),
            ..FakeState::default()
        }));
        let api = Router::new()
            .route("/v1/apps", get(apps))
            .route("/v1/apps/{id}/betaGroups", get(app_groups))
            .route("/v1/builds", get(builds))
            .route("/v1/builds/{id}", get(build))
            .route("/v1/builds/{id}/relationships/betaGroups", get(build_groups))
            .route("/v1/betaGroups/{id}/relationships/builds", post(add_to_group))
            .route("/v1/buildBetaDetails", get(beta_details))
            .route("/v1/apps/{id}/appStoreVersions", get(app_versions))
            .route("/v1/apps/{id}/reviewSubmissions", get(app_submissions))
            .route("/v1/appStoreVersions/{id}", patch(patch_version))
            .route(
                "/v1/appStoreVersions/{id}/relationships/build",
                patch(select_version_build),
            )
            .route(
                "/v1/appStoreVersions/{id}/appStoreVersionLocalizations",
                get(version_locs),
            )
            .route("/v1/appStoreVersionLocalizations/{id}", patch(patch_loc))
            .route("/v1/reviewSubmissions", post(create_submission))
            .route("/v1/reviewSubmissions/{id}", patch(patch_submission))
            .route("/v1/reviewSubmissionItems", post(add_submission_item))
            .route_layer(middleware::from_fn_with_state(Arc::clone(&state), auth));
        let router = Router::new()
            .merge(api)
            .route("/__admin/uploads", post(register_upload))
            .with_state(Arc::clone(&state));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let shutdown = CancellationToken::new();
        let token = shutdown.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move { token.cancelled().await })
                .await;
        });
        Ok(Self {
            url: format!("http://{addr}"),
            addr,
            state,
            shutdown,
        })
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn stop(&self) {
        self.shutdown.cancel();
    }
}

impl Drop for FakeAsc {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, FakeState> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

fn error(status: StatusCode, detail: &str) -> Response {
    (
        status,
        Json(json!({ "errors": [{ "status": status.as_u16().to_string(), "title": "error", "detail": detail }] })),
    )
        .into_response()
}

fn check_request(st: &Shared, label: String, token: Option<String>) -> Option<Response> {
    let mut s = lock(st);
    s.requests.push(label);
    let verified = token.as_deref().and_then(|t| jwt::verify(t, &s.public_key).ok());
    let valid = verified.as_ref().is_some_and(|(h, c)| {
        h.alg == "ES256"
            && h.kid == s.key_id
            && c.iss == s.issuer_id
            && c.aud == jwt::AUDIENCE
            && c.exp > c.iat
            && c.exp - c.iat <= jwt::MAX_LIFETIME_SECS
    });
    if !valid {
        s.bad_tokens += 1;
        return Some(error(StatusCode::UNAUTHORIZED, "NOT_AUTHORIZED: invalid token"));
    }
    if s.revoked {
        return Some(error(StatusCode::UNAUTHORIZED, "NOT_AUTHORIZED: key revoked"));
    }
    if s.fail_next > 0 {
        s.fail_next -= 1;
        return Some(error(StatusCode::SERVICE_UNAVAILABLE, "service unavailable"));
    }
    None
}

async fn auth(State(st): State<Shared>, req: Request, next: Next) -> Response {
    let label = format!(
        "{} {}",
        req.method(),
        req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("")
    );
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);
    if let Some(rejection) = check_request(&st, label, token) {
        return rejection;
    }
    next.run(req).await
}

fn build_json(s: &FakeState, b: &FakeBuild) -> Value {
    json!({
        "type": "builds", "id": b.id,
        "attributes": {
            "version": b.build_number,
            "processingState": b.state,
            "usesNonExemptEncryption": b.uses_non_exempt_encryption,
            "expired": false,
            "uploadedDate": "2026-01-01T00:00:00Z",
        },
        "relationships": { "app": { "data": { "type": "apps", "id": b.app_id } } },
        "meta": { "internalBuildState": s.internal_state(b) },
    })
}

/// One poll advances processing of every build that is still processing.
fn tick(s: &mut FakeState) {
    for b in &mut s.builds {
        if b.state == "PROCESSING" {
            if b.polls_left > 0 {
                b.polls_left -= 1;
            }
            if b.polls_left == 0 {
                b.state = b.final_state.clone();
            }
        }
    }
}

async fn apps(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let s = lock(&st);
    let want = q.get("filter[bundleId]");
    let data: Vec<Value> = s
        .apps
        .iter()
        .filter(|(_, b)| want.is_none_or(|w| w == b))
        .map(|(id, b)| json!({ "type": "apps", "id": id, "attributes": { "bundleId": b } }))
        .collect();
    Json(json!({ "data": data }))
}

async fn builds(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let mut s = lock(&st);
    tick(&mut s);
    let data: Vec<Value> = s
        .builds
        .iter()
        .rev()
        .filter(|b| q.get("filter[app]").is_none_or(|a| a == &b.app_id))
        .filter(|b| q.get("filter[version]").is_none_or(|v| v == &b.build_number))
        .filter(|b| {
            q.get("filter[preReleaseVersion.version]")
                .is_none_or(|v| v == &b.short_version)
        })
        .map(|b| build_json(&s, b))
        .collect();
    Json(json!({ "data": data }))
}

async fn build(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    let mut s = lock(&st);
    tick(&mut s);
    match s.builds.iter().find(|b| b.id == id) {
        Some(b) => Json(json!({ "data": build_json(&s, b) })).into_response(),
        None => error(StatusCode::NOT_FOUND, "build not found"),
    }
}

async fn app_groups(State(st): State<Shared>, Path(id): Path<String>) -> Json<Value> {
    let s = lock(&st);
    let data: Vec<Value> = s
        .groups
        .iter()
        .filter(|g| g.app_id == id)
        .map(|g| {
            json!({ "type": "betaGroups", "id": g.id, "attributes": {
                "name": g.name, "isInternalGroup": g.internal, "hasAccessToAllBuilds": g.all_builds } })
        })
        .collect();
    Json(json!({ "data": data }))
}

async fn build_groups(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    let s = lock(&st);
    match s.builds.iter().find(|b| b.id == id) {
        Some(b) => {
            let data: Vec<Value> = b
                .group_ids
                .iter()
                .map(|g| json!({ "type": "betaGroups", "id": g }))
                .collect();
            Json(json!({ "data": data })).into_response()
        }
        None => error(StatusCode::NOT_FOUND, "build not found"),
    }
}

async fn add_to_group(State(st): State<Shared>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let mut s = lock(&st);
    if !s.groups.iter().any(|g| g.id == id) {
        return error(StatusCode::NOT_FOUND, "group not found");
    }
    let Some(build_id) = body["data"][0]["id"].as_str().map(str::to_string) else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "missing build id");
    };
    match s.builds.iter_mut().find(|b| b.id == build_id) {
        Some(b) => {
            if !b.group_ids.contains(&id) {
                b.group_ids.push(id);
            }
            StatusCode::NO_CONTENT.into_response()
        }
        None => error(StatusCode::NOT_FOUND, "build not found"),
    }
}

async fn beta_details(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let s = lock(&st);
    let data: Vec<Value> = s
        .builds
        .iter()
        .filter(|b| q.get("filter[build]").is_none_or(|w| w == &b.id))
        .map(|b| json!({ "type": "buildBetaDetails", "id": b.id, "attributes": { "internalBuildState": s.internal_state(b) } }))
        .collect();
    Json(json!({ "data": data }))
}

/// Test-only: the fake Transporter reports an accepted upload here.
async fn register_upload(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    let mut s = lock(&st);
    let (Some(bundle), Some(version), Some(number)) = (
        body["bundleId"].as_str(),
        body["version"].as_str(),
        body["build"].as_str(),
    ) else {
        return error(StatusCode::BAD_REQUEST, "bundleId, version and build are required");
    };
    let Some(app_id) = s.apps.iter().find(|(_, b)| b == bundle).map(|(i, _)| i.clone()) else {
        return error(StatusCode::NOT_FOUND, "unknown bundle id");
    };
    if s.builds
        .iter()
        .any(|b| b.app_id == app_id && b.short_version == version && b.build_number == number)
    {
        return error(StatusCode::CONFLICT, "duplicate build");
    }
    s.uploads
        .push((bundle.to_string(), version.to_string(), number.to_string()));
    let id = s.id("bld");
    let (polls, final_state, compliance) = (s.processing_polls, s.final_state.clone(), s.new_build_compliance);
    s.builds.push(FakeBuild {
        id,
        app_id,
        short_version: version.to_string(),
        build_number: number.to_string(),
        state: "PROCESSING".into(),
        polls_left: polls.max(1),
        final_state,
        uses_non_exempt_encryption: compliance,
        group_ids: vec![],
    });
    StatusCode::CREATED.into_response()
}

async fn app_versions(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<Value> {
    let s = lock(&st);
    let data: Vec<Value> = s
        .versions
        .iter()
        .filter(|v| v.app_id == id)
        .filter(|v| q.get("filter[versionString]").is_none_or(|w| w == &v.version_string))
        .map(|v| {
            json!({ "type": "appStoreVersions", "id": v.id,
                "attributes": { "versionString": v.version_string, "appStoreState": v.state,
                                "releaseType": v.release_type, "platform": "IOS" },
                "relationships": { "build": { "data": v.build_id.as_ref().map(|b| json!({ "type": "builds", "id": b })) } } })
        })
        .collect();
    Json(json!({ "data": data }))
}

async fn app_submissions(State(st): State<Shared>, Path(id): Path<String>) -> Json<Value> {
    let s = lock(&st);
    let data: Vec<Value> = s
        .submissions
        .iter()
        .filter(|x| x.app_id == id)
        .map(|x| json!({ "type": "reviewSubmissions", "id": x.id, "attributes": { "state": x.state, "platform": "IOS" } }))
        .collect();
    Json(json!({ "data": data }))
}

async fn patch_version(State(st): State<Shared>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let mut s = lock(&st);
    let Some(v) = s.versions.iter_mut().find(|v| v.id == id) else {
        return error(StatusCode::NOT_FOUND, "version not found");
    };
    if v.state != "PREPARE_FOR_SUBMISSION" {
        return error(StatusCode::CONFLICT, "the version can no longer be edited");
    }
    if let Some(t) = body["data"]["attributes"]["releaseType"].as_str() {
        v.release_type = t.to_string();
    }
    StatusCode::OK.into_response()
}

async fn select_version_build(State(st): State<Shared>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let mut s = lock(&st);
    let Some(build_id) = body["data"]["id"].as_str().map(str::to_string) else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "missing build id");
    };
    if !s.builds.iter().any(|b| b.id == build_id) {
        return error(StatusCode::NOT_FOUND, "build not found");
    }
    let Some(v) = s.versions.iter_mut().find(|v| v.id == id) else {
        return error(StatusCode::NOT_FOUND, "version not found");
    };
    if v.state != "PREPARE_FOR_SUBMISSION" {
        return error(StatusCode::CONFLICT, "the version can no longer be edited");
    }
    v.build_id = Some(build_id);
    StatusCode::NO_CONTENT.into_response()
}

async fn version_locs(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    let s = lock(&st);
    match s.versions.iter().find(|v| v.id == id) {
        Some(v) => {
            let data: Vec<Value> = v
                .localizations
                .iter()
                .map(|(l, w)| json!({ "type": "appStoreVersionLocalizations", "id": l, "attributes": { "whatsNew": w } }))
                .collect();
            Json(json!({ "data": data })).into_response()
        }
        None => error(StatusCode::NOT_FOUND, "version not found"),
    }
}

async fn patch_loc(State(st): State<Shared>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let mut s = lock(&st);
    let Some(text) = body["data"]["attributes"]["whatsNew"].as_str().map(str::to_string) else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "missing whatsNew");
    };
    for v in &mut s.versions {
        if let Some(l) = v.localizations.iter_mut().find(|(l, _)| l == &id) {
            l.1 = text;
            return StatusCode::OK.into_response();
        }
    }
    error(StatusCode::NOT_FOUND, "localization not found")
}

async fn create_submission(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    let mut s = lock(&st);
    let Some(app_id) = body["data"]["relationships"]["app"]["data"]["id"]
        .as_str()
        .map(str::to_string)
    else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "missing app");
    };
    let id = s.id("sub");
    s.submissions.push(FakeSubmission {
        id: id.clone(),
        app_id,
        state: "READY_FOR_REVIEW".into(),
        version_ids: vec![],
    });
    (
        StatusCode::CREATED,
        Json(json!({ "data": { "type": "reviewSubmissions", "id": id } })),
    )
        .into_response()
}

async fn add_submission_item(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    let mut s = lock(&st);
    let rel = &body["data"]["relationships"];
    let (Some(sub), Some(ver)) = (
        rel["reviewSubmission"]["data"]["id"].as_str().map(str::to_string),
        rel["appStoreVersion"]["data"]["id"].as_str().map(str::to_string),
    ) else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "missing submission or version");
    };
    if !s.versions.iter().any(|v| v.id == ver) {
        return error(StatusCode::NOT_FOUND, "version not found");
    }
    match s.submissions.iter_mut().find(|x| x.id == sub) {
        Some(x) => {
            x.version_ids.push(ver);
            (
                StatusCode::CREATED,
                Json(json!({ "data": { "type": "reviewSubmissionItems", "id": "item" } })),
            )
                .into_response()
        }
        None => error(StatusCode::NOT_FOUND, "submission not found"),
    }
}

async fn patch_submission(State(st): State<Shared>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let mut s = lock(&st);
    if body["data"]["attributes"]["submitted"].as_bool() != Some(true) {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "only submitted=true is supported");
    }
    let Some(idx) = s.submissions.iter().position(|x| x.id == id) else {
        return error(StatusCode::NOT_FOUND, "submission not found");
    };
    let version_ids = s.submissions[idx].version_ids.clone();
    if version_ids.is_empty() {
        return error(StatusCode::CONFLICT, "the submission has no items");
    }
    for vid in &version_ids {
        let ready = s
            .versions
            .iter()
            .find(|v| &v.id == vid)
            .is_some_and(|v| v.state == "PREPARE_FOR_SUBMISSION" && v.build_id.is_some());
        if !ready {
            return error(
                StatusCode::CONFLICT,
                "the version has no build selected or is not editable",
            );
        }
    }
    for v in &mut s.versions {
        if version_ids.contains(&v.id) {
            v.state = "WAITING_FOR_REVIEW".into();
        }
    }
    s.submissions[idx].state = "WAITING_FOR_REVIEW".into();
    StatusCode::OK.into_response()
}
