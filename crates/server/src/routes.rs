use crate::AppState;
use crate::auth::AuthedClient;
use crate::error::{ApiError, ApiResult};
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use jbb_config::{Manifest, ManifestError};
use jbb_core::{BuildNumberSpec, ErrorCode, JobId, JobState, Target};
use jbb_database::{JobFilter, JobRecord, NewJob, NewProject, Registration};
use jbb_orchestrator::JobConfig;
use jbb_protocol::*;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio_util::io::ReaderStream;

const STREAM_CHUNK_BYTES: usize = 256 * 1024;

pub async fn not_found() -> ApiError {
    ApiError::not_found("route")
}

pub async fn health() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok".into() })
}

pub(crate) fn parse_job_id(raw: &str) -> ApiResult<JobId> {
    raw.parse().map_err(|_| ApiError::invalid("invalid job id"))
}

pub fn job_view(j: &JobRecord) -> JobView {
    JobView {
        id: j.id,
        project_id: j.project_id.clone(),
        state: j.state,
        target: j.target,
        version: j.version.clone(),
        build_number: j.build_number,
        cancel_requested: j.cancel_requested,
        created_at: j.created_at.clone(),
        queued_at: j.queued_at.clone(),
        started_at: j.started_at.clone(),
        finished_at: j.finished_at.clone(),
        error_code: j.error_code.clone(),
        error_message: j.error_message.clone(),
        last_event_seq: j.next_seq,
    }
}

/// The job targets a worker advertises: `build` only with at least one build adapter (an export-only worker has
/// none), `testflight` with a distributor, plus the exporter targets.
fn advertised_targets(has_build_adapters: bool, distributes: bool, exporter_targets: Vec<Target>) -> Vec<Target> {
    let mut t = Vec::new();
    if has_build_adapters {
        t.push(Target::Build);
    }
    if distributes {
        t.push(Target::Testflight);
    }
    t.extend(exporter_targets);
    t
}

pub async fn worker(State(st): State<AppState>) -> ApiResult<Json<WorkerInfo>> {
    let counts = st.orchestrator.db().queue_counts().await?;
    let root = st.orchestrator.root().path().to_path_buf();
    let disk_free_bytes = tokio::task::spawn_blocking(move || jbb_orchestrator::disk::free_space(&root))
        .await
        .ok()
        .flatten();
    Ok(Json(WorkerInfo {
        name: st.worker_name.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        protocol_version: PROTOCOL_VERSION,
        adapters: st.orchestrator.adapters().names(),
        frameworks: st.orchestrator.adapters().frameworks(),
        platforms: st.orchestrator.adapters().platforms(),
        os: std::env::consts::OS.to_string(),
        snapshot_frameworks: st.orchestrator.adapters().snapshot_frameworks(),
        distribution: st.orchestrator.distributor().is_some(),
        targets: advertised_targets(
            !st.orchestrator.adapters().platforms().is_empty(),
            st.orchestrator.distributor().is_some(),
            st.orchestrator.adapters().exporter_targets(),
        ),
        queue: QueueStatus {
            queued: counts.queued,
            active: counts.active,
        },
        disk_free_bytes,
        uptime_secs: st.started.elapsed().as_secs(),
        network_mode: st.network_mode.lock().ok().and_then(|m| m.clone()),
    }))
}

fn storage_of(st: &AppState) -> ApiResult<&jbb_storage::Storage> {
    st.storage.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::AdapterUnavailable,
            "storage management is not enabled on this worker",
        )
    })
}

pub async fn storage_status(State(st): State<AppState>) -> ApiResult<Json<StorageStatus>> {
    let storage = storage_of(&st)?;
    let root = st.orchestrator.root().path().to_path_buf();
    let free = tokio::task::spawn_blocking(move || jbb_orchestrator::disk::free_space(&root))
        .await
        .ok()
        .flatten();
    let status = storage
        .status(free)
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal, e))?;
    Ok(Json(status))
}

/// Dry-run by default; only an explicit `{"dry_run": false}` deletes anything.
pub async fn storage_prune(State(st): State<AppState>, Json(req): Json<PruneRequest>) -> ApiResult<Json<PruneReport>> {
    let storage = storage_of(&st)?;
    Ok(Json(storage.prune(req.dry_run).await))
}

pub async fn storage_backup(State(st): State<AppState>) -> ApiResult<Json<BackupReport>> {
    let storage = storage_of(&st)?;
    Ok(Json(storage.backup().await))
}

pub async fn doctor(State(st): State<AppState>) -> Json<DoctorReport> {
    let cfg = st.orchestrator.config();
    let mut report = jbb_toolchain::run_doctor(&jbb_toolchain::DoctorInput {
        root: st.orchestrator.root().path().to_path_buf(),
        min_free_bytes: cfg.min_free_bytes,
        adapters: st.orchestrator.adapters().names(),
        tools: cfg.tools.clone(),
        is_macos: None,
    })
    .await;
    if let Some(dist) = st.orchestrator.distributor() {
        for (name, ok, detail) in dist.doctor().await {
            report.checks.push(DoctorCheck {
                name,
                status: if ok { CheckStatus::Pass } else { CheckStatus::Fail },
                message: detail,
                hint: None,
            });
        }
        if !cfg.tools.contains_key("transporter") {
            report.checks.push(DoctorCheck {
                name: "transporter".into(),
                status: CheckStatus::Fail,
                message: "no Transporter tool is configured".into(),
                hint: Some("start the agent with --transporter <path> (on a Mac: /usr/bin/xcrun with --transporter-arg iTMSTransporter)".into()),
            });
        }
        report.ok = report.checks.iter().all(|c| c.status != CheckStatus::Fail);
    }
    Json(report)
}

fn manifest_error(err: ManifestError) -> ApiError {
    let code = match &err {
        ManifestError::TooLarge { .. } => ErrorCode::PayloadTooLarge,
        _ => ErrorCode::InvalidManifest,
    };
    let status = if code == ErrorCode::PayloadTooLarge {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::UNPROCESSABLE_ENTITY
    };
    let mut api = ApiError::new(status, code, err.to_string());
    if !err.issues().is_empty() {
        api = api.with_details(serde_json::json!({ "issues": err.issues() }));
    }
    api
}

/// 422 `unsupported_platform` when this worker cannot serve `target` for `platform`. A worker
/// without any adapter is left to the `adapter_unavailable` answer of job creation.
pub(crate) fn ensure_platform(st: &AppState, target: Target, platform: jbb_core::Platform) -> ApiResult<()> {
    if target == Target::ExportIos {
        // An exporter is a separate role: it neither widens `platforms` nor lets the worker build for it.
        if st.orchestrator.adapters().exporter_platforms().contains(&platform) {
            return Ok(());
        }
        return Err(ApiError::unprocessable(
            ErrorCode::UnsupportedPlatform,
            format!(
                "this worker cannot run target `export-ios` for `{}`; use a worker that exports Xcode projects",
                platform.as_str()
            ),
        ));
    }
    ensure_builds_platform(st, platform, false)
}

/// Registering a project: the platform must be one this worker builds or exports.
fn ensure_platform_registered(st: &AppState, platform: jbb_core::Platform) -> ApiResult<()> {
    ensure_builds_platform(st, platform, true)
}

fn ensure_builds_platform(st: &AppState, platform: jbb_core::Platform, or_exports: bool) -> ApiResult<()> {
    let supported = st.orchestrator.adapters().platforms();
    if supported.is_empty()
        || supported.contains(&platform)
        || (or_exports && st.orchestrator.adapters().exporter_platforms().contains(&platform))
    {
        return Ok(());
    }
    let list: Vec<&str> = supported.iter().map(|p| p.as_str()).collect();
    Err(ApiError::unprocessable(
        ErrorCode::UnsupportedPlatform,
        format!(
            "this worker builds for [{}] only, not `{}`; use a worker that supports `{}`",
            list.join(", "),
            platform.as_str(),
            platform.as_str()
        ),
    ))
}

fn project_view(p: &jbb_database::ProjectRecord) -> ProjectView {
    ProjectView {
        id: p.id.clone(),
        name: p.name.clone(),
        framework: p.framework.parse().unwrap_or(jbb_core::Framework::NativeIos),
        bundle_id: p.bundle_id.clone(),
        platform: serde_json::from_str::<Manifest>(&p.manifest_json)
            .map(|m| m.build.platform)
            .unwrap_or_default(),
        created_at: p.created_at.clone(),
        updated_at: p.updated_at.clone(),
    }
}

pub async fn register_project(
    State(st): State<AppState>,
    axum::Extension(AuthedClient(client)): axum::Extension<AuthedClient>,
    Json(req): Json<RegisterProjectRequest>,
) -> ApiResult<(StatusCode, Json<ProjectView>)> {
    let manifest = Manifest::parse(&req.manifest_yaml).map_err(manifest_error)?;
    // A registered manifest is valid for any target; the target is checked when a job is created.
    ensure_platform_registered(&st, manifest.build.platform)?;
    let manifest_json = serde_json::to_string(&manifest)
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal, "internal error"))?;
    let project = NewProject {
        id: manifest.project.id.clone(),
        name: manifest.project.name.clone(),
        framework: manifest.project.framework.to_string(),
        bundle_id: manifest.project.bundle_id.clone(),
        manifest_json,
        profile_ref: manifest.signing.profile_ref.clone(),
    };
    let record = match st.orchestrator.db().register_project(client.id, &project).await? {
        Registration::Registered(record) => record,
        Registration::NotMember => return Err(ApiError::no_project_access(client.id, &project.id)),
        Registration::ProfileInUse => {
            return Err(ApiError::held_by_others(
                format!(
                    "client {} may not register project `{}` with signing profile `{}`, which other clients' \
                     projects use",
                    client.id, project.id, project.profile_ref
                ),
                client.id,
            ));
        }
        Registration::BundleInUse => {
            return Err(ApiError::held_by_others(
                format!(
                    "client {} may not register project `{}` with bundle id `{}`, which other clients' projects use",
                    client.id, project.id, project.bundle_id
                ),
                client.id,
            ));
        }
    };
    st.orchestrator
        .db()
        .audit(&client.id.to_string(), "project.register", Some(&record.id), "ok")
        .await?;
    Ok((StatusCode::CREATED, Json(project_view(&record))))
}

pub async fn list_projects(
    State(st): State<AppState>,
    axum::Extension(AuthedClient(client)): axum::Extension<AuthedClient>,
) -> ApiResult<Json<Vec<ProjectView>>> {
    let projects = st.orchestrator.db().list_projects_for(client.id).await?;
    Ok(Json(projects.iter().map(project_view).collect()))
}

pub(crate) fn idempotency_key(headers: &HeaderMap) -> ApiResult<String> {
    let key = headers
        .get(IDEMPOTENCY_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::invalid("Idempotency-Key header is required"))?;
    let valid = (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if valid {
        Ok(key.to_string())
    } else {
        Err(ApiError::invalid(
            "Idempotency-Key must be 1-128 characters of [A-Za-z0-9._-]",
        ))
    }
}

/// Version reservation: ask Apple first (spec: max observed & reserved + 1). If Apple cannot be
/// asked, stop rather than guess a number. Returns the highest number Apple has (0 for a fixed one).
pub(crate) async fn ask_apple(
    dist: &dyn jbb_orchestrator::Distributor,
    manifest: &Manifest,
    version: &str,
    number: Option<u32>,
) -> ApiResult<u32> {
    let profile = &manifest.signing.profile_ref;
    let group = manifest.distribution.beta_group_ref.as_deref();
    if group.is_none() {
        return Err(ApiError::unprocessable(
            ErrorCode::InvalidManifest,
            "distribution.betaGroupRef is required for `testflight` jobs",
        ));
    }
    dist.check_target(profile, group).await.map_err(dist_api_error)?;
    let bundle = &manifest.project.bundle_id;
    match number {
        None => dist.highest_build_number(profile, bundle).await.map_err(dist_api_error),
        Some(n) => {
            if dist
                .build_number_taken(profile, bundle, version, n)
                .await
                .map_err(dist_api_error)?
            {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    ErrorCode::BuildNumberTaken,
                    format!("build number {n} already exists on App Store Connect for {bundle} {version}"),
                ));
            }
            Ok(0)
        }
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub async fn create_job(
    State(st): State<AppState>,
    axum::Extension(AuthedClient(client)): axum::Extension<AuthedClient>,
    headers: HeaderMap,
    Json(req): Json<CreateJobRequest>,
) -> ApiResult<(StatusCode, Json<JobView>)> {
    let key = idempotency_key(&headers)?;
    let db = st.orchestrator.db();

    if let Some(hash) = &req.snapshot_sha256
        && !is_sha256_hex(hash)
    {
        return Err(ApiError::invalid("snapshot_sha256 must be 64 lowercase hex characters"));
    }
    let options = req.adapter_options.clone().unwrap_or(serde_json::Value::Null);
    let options_len = serde_json::to_vec(&options).map(|v| v.len()).unwrap_or(usize::MAX);
    if options_len > MAX_ADAPTER_OPTIONS_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::PayloadTooLarge,
            format!("adapter_options exceeds {MAX_ADAPTER_OPTIONS_BYTES} bytes"),
        ));
    }

    let project = db.get_project(&req.project_id).await?;
    if !db.has_access(client.id, &project.id).await? {
        return Err(ApiError::no_project_access(client.id, &project.id));
    }
    let manifest: Manifest = serde_json::from_str(&project.manifest_json).map_err(|_| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            "stored manifest is invalid",
        )
    })?;

    ensure_platform(&st, req.target, manifest.build.platform)?;
    if req.target == Target::ExportIos {
        if manifest.build.platform != jbb_core::Platform::Ios {
            return Err(ApiError::unprocessable(
                ErrorCode::UnsupportedTarget,
                "target export-ios is only available for ios projects",
            ));
        }
        if req.build_number.is_some() {
            return Err(ApiError::unprocessable(
                ErrorCode::UnsupportedTarget,
                "target export-ios reserves no build number; omit build_number (the Mac build that follows takes one)",
            ));
        }
    }
    if req.target == Target::Testflight && manifest.build.platform == jbb_core::Platform::Android {
        return Err(ApiError::unprocessable(
            ErrorCode::UnsupportedTarget,
            "target testflight is not available for android projects; use target build",
        ));
    }
    if req.target == Target::Testflight && st.orchestrator.distributor().is_none() {
        return Err(ApiError::unprocessable(
            ErrorCode::UnsupportedTarget,
            "this worker has no distribution backend; configure a signing profile (`jbb-agent signing add`) and Transporter",
        ));
    }
    if st
        .orchestrator
        .adapters()
        .get_for(req.target, manifest.project.framework, manifest.build.platform)
        .is_none()
    {
        return Err(ApiError::unprocessable(
            ErrorCode::AdapterUnavailable,
            format!(
                "this worker has no build adapter for framework `{}` on `{}`",
                manifest.project.framework,
                manifest.build.platform.as_str()
            ),
        ));
    }

    let version = req.version.clone().unwrap_or_else(|| manifest.build.version.clone());
    if !jbb_config::is_valid_version(&version) {
        return Err(ApiError::invalid("version must look like 1, 1.2 or 1.2.3"));
    }
    let number = match req.build_number.unwrap_or(manifest.build.build_number) {
        // An export takes no number, whatever the manifest says.
        _ if req.target == Target::ExportIos => None,
        BuildNumberSpec::Auto => None,
        BuildNumberSpec::Fixed(n) => Some(n),
    };
    let build_floor = match st.orchestrator.distributor() {
        Some(dist) if req.target == Target::Testflight => ask_apple(dist.as_ref(), &manifest, &version, number).await?,
        _ if req.target == Target::ExportIos => 0,
        _ => platform_floor(&manifest),
    };

    // Fingerprint of the *request* (not the defaults) detects key reuse with a different body.
    let request_hash = hex::encode(Sha256::digest(serde_json::to_vec(&req).unwrap_or_default()));
    let config = JobConfig {
        manifest,
        adapter_options: options,
    };
    let (job, created) = db
        .create_job(&NewJob {
            build_floor,
            project_id: project.id,
            client_id: client.id,
            target: req.target,
            platform: config.manifest.build.platform,
            version,
            build_number: number,
            config_json: serde_json::to_string(&config)
                .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal, "internal error"))?,
            snapshot_hash: req.snapshot_sha256,
            idempotency_key: key,
            request_hash,
        })
        .await?;
    if created {
        db.audit(&client.id.to_string(), "job.create", Some(&job.id.to_string()), "ok")
            .await?;
    }
    let status = if created { StatusCode::CREATED } else { StatusCode::OK };
    Ok((status, Json(job_view(&job))))
}

/// The build number floor known without asking a store: the manifest's `versionCodeFloor` on
/// Android (no Play lookup exists), 0 on iOS.
pub(crate) fn platform_floor(manifest: &jbb_config::Manifest) -> u32 {
    match manifest.build.platform {
        jbb_core::Platform::Android => manifest
            .android
            .as_ref()
            .and_then(|a| a.version_code_floor)
            .unwrap_or(0),
        jbb_core::Platform::Ios => 0,
    }
}

pub async fn commit_job(
    State(st): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<CommitRequest>>,
) -> ApiResult<Json<JobView>> {
    let id = parse_job_id(&id)?;
    let requested = body.and_then(|Json(b)| b.snapshot_sha256);
    if let Some(h) = &requested
        && !is_sha256_hex(h)
    {
        return Err(ApiError::invalid("snapshot_sha256 must be 64 lowercase hex characters"));
    }
    let db = st.orchestrator.db();
    let current = db.get_job(id).await?;
    let mut hash = requested;
    if current.state == JobState::Created {
        let config: JobConfig = serde_json::from_str(&current.config_json).map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
                "stored job config is invalid",
            )
        })?;
        let needs_snapshot = st
            .orchestrator
            .adapters()
            .get_for(
                current.target,
                config.manifest.project.framework,
                config.manifest.build.platform,
            )
            .is_some_and(|a| a.requires_snapshot());
        if needs_snapshot {
            let snapshot = db.get_snapshot(id).await?.ok_or_else(|| {
                ApiError::new(
                    StatusCode::CONFLICT,
                    ErrorCode::Conflict,
                    "upload the source snapshot before committing this job",
                )
            })?;
            if hash.as_deref().is_some_and(|h| h != snapshot.sha256) {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    ErrorCode::Conflict,
                    "snapshot_sha256 does not match the uploaded snapshot",
                ));
            }
            hash = Some(snapshot.sha256);
        }
    }
    let job = db.commit_job(id, hash.as_deref()).await?;
    st.orchestrator.notify_queued();
    Ok(Json(job_view(&job)))
}

pub async fn get_job(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<JobView>> {
    let job = st.orchestrator.db().get_job(parse_job_id(&id)?).await?;
    Ok(Json(job_view(&job)))
}

#[derive(Deserialize)]
pub struct ListJobsQuery {
    state: Option<String>,
    project_id: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

pub async fn list_jobs(
    State(st): State<AppState>,
    axum::Extension(AuthedClient(client)): axum::Extension<AuthedClient>,
    Query(q): Query<ListJobsQuery>,
) -> ApiResult<Json<JobList>> {
    let state = q
        .state
        .as_deref()
        .map(|s| s.to_uppercase().parse::<JobState>())
        .transpose()
        .map_err(ApiError::invalid)?;
    let before_rowid = q
        .cursor
        .as_deref()
        .map(|c| c.parse::<i64>())
        .transpose()
        .map_err(|_| ApiError::invalid("invalid cursor"))?;
    let limit = q.limit.unwrap_or(25).clamp(1, MAX_JOBS_PER_PAGE);
    let mut rows = st
        .orchestrator
        .db()
        .list_jobs(&JobFilter {
            state,
            project_id: q.project_id,
            visible_to: Some(client.id),
            before_rowid,
            limit: limit + 1,
        })
        .await?;
    let next_cursor = if rows.len() > limit as usize {
        rows.truncate(limit as usize);
        rows.last().map(|j| j.rowid.to_string())
    } else {
        None
    };
    Ok(Json(JobList {
        jobs: rows.iter().map(job_view).collect(),
        next_cursor,
    }))
}

#[derive(Deserialize)]
pub struct EventsQuery {
    after: Option<u64>,
    limit: Option<u32>,
}

pub async fn job_events(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<EventsQuery>,
) -> ApiResult<Json<EventPage>> {
    let id = parse_job_id(&id)?;
    let db = st.orchestrator.db();
    let after = q.after.unwrap_or(0);
    let limit = q.limit.unwrap_or(200).clamp(1, MAX_EVENTS_PER_PAGE);
    // Read the job first: if it is terminal here, every event is already stored
    // (the final stage event is written after the log writer drains).
    let idle = !st.orchestrator.is_deploying(id);
    let job = db.get_job(id).await?;
    let rows = db.list_events(id, after, limit).await?;
    let last_seq = rows.last().map_or(after, |e| e.seq);
    let settled = job.state.is_terminal() || (idle && job.state.is_deployment_phase());
    let complete = settled && rows.len() < limit as usize;
    Ok(Json(EventPage {
        events: rows
            .into_iter()
            .map(|e| EventView {
                job_id: e.job_id,
                seq: e.seq,
                time: e.time,
                kind: e.kind,
                stage: e.stage,
                level: e.level,
                message: e.message,
            })
            .collect(),
        last_seq,
        complete,
    }))
}

pub async fn cancel_job(
    State(st): State<AppState>,
    axum::Extension(AuthedClient(client)): axum::Extension<AuthedClient>,
    Path(id): Path<String>,
) -> ApiResult<Json<JobView>> {
    let id = parse_job_id(&id)?;
    let (job, outcome) = st.orchestrator.cancel(id).await?;
    st.orchestrator
        .db()
        .audit(
            &client.id.to_string(),
            "job.cancel",
            Some(&id.to_string()),
            &format!("{outcome:?}"),
        )
        .await?;
    Ok(Json(job_view(&job)))
}

fn artifact_view(a: &jbb_database::ArtifactRecord) -> ArtifactView {
    ArtifactView {
        id: a.id.clone(),
        job_id: a.job_id,
        kind: a.kind.clone(),
        name: a.name.clone(),
        sha256: a.sha256.clone(),
        size: a.size,
        backup_state: a.backup_state.clone(),
        pruned: a.pruned_at.is_some(),
    }
}

pub async fn list_artifacts(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<ArtifactList>> {
    let id = parse_job_id(&id)?;
    let db = st.orchestrator.db();
    db.get_job(id).await?;
    let artifacts = db.list_artifacts(id).await?;
    Ok(Json(ArtifactList {
        artifacts: artifacts.iter().map(artifact_view).collect(),
    }))
}

/// Streams an artifact from disk with a fixed-size buffer; never loads it into memory.
pub async fn download_artifact(
    State(st): State<AppState>,
    Path((id, artifact_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    let id = parse_job_id(&id)?;
    let record = st.orchestrator.db().get_artifact(id, &artifact_id).await?;
    if record.pruned_at.is_some() {
        // An exported Xcode project is never backed up: it is made again, not restored.
        let how = if record.kind == "xcode-project" {
            "this exported Xcode project was pruned from the worker (it is not backed up); run the export again"
        } else {
            "this artifact was pruned from the worker; restore it from the backup"
        };
        return Err(ApiError::new(StatusCode::GONE, ErrorCode::NotFound, how));
    }
    let root = st.orchestrator.root().artifacts_dir();
    let path = root.join(&record.rel_path);
    let internal = |_: std::io::Error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            "artifact is not available",
        )
    };
    // Defense in depth: the stored path must resolve inside the artifacts root.
    let canonical = tokio::fs::canonicalize(&path).await.map_err(internal)?;
    let canonical_root = tokio::fs::canonicalize(&root).await.map_err(internal)?;
    if !canonical.starts_with(&canonical_root) {
        tracing::error!(artifact = %record.id, "artifact path escapes the artifacts root");
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            "artifact is not available",
        ));
    }
    let file = tokio::fs::File::open(&canonical).await.map_err(internal)?;
    let len = file.metadata().await.map_err(internal)?.len();
    let body = Body::from_stream(ReaderStream::with_capacity(file, STREAM_CHUNK_BYTES));
    let mut response = body.into_response();
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if let Ok(v) = HeaderValue::from_str(&record.sha256) {
        h.insert(ARTIFACT_SHA256_HEADER, v);
    }
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{}\"", record.name)) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(response)
}

fn dist_api_error(err: jbb_orchestrator::DistError) -> ApiError {
    use jbb_orchestrator::DistError;
    match err {
        DistError::Unavailable(m) => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::AppleUnavailable,
            format!("App Store Connect cannot be reached, so no build number was reserved: {m}"),
        ),
        DistError::Rejected(m) => ApiError::unprocessable(ErrorCode::AppleRejected, m),
        DistError::Invalid(m) => ApiError::unprocessable(ErrorCode::PreflightFailed, m),
    }
}

fn deployment_view(d: &jbb_database::DeploymentRecord) -> DeploymentView {
    DeploymentView {
        job_id: d.job_id,
        attempt: d.attempt,
        state: d.state.clone(),
        profile_ref: d.profile_ref.clone(),
        apple_app_id: d.apple_app_id.clone(),
        apple_build_id: d.apple_build_id.clone(),
        group_ref: d.group_ref.clone(),
        detail: d.detail.clone(),
        last_checked_at: d.last_checked_at.clone(),
    }
}

pub async fn get_deployment(State(st): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<DeploymentView>> {
    let id = parse_job_id(&id)?;
    let db = st.orchestrator.db();
    db.get_job(id).await?;
    let d = db
        .get_deployment(id)
        .await?
        .ok_or_else(|| ApiError::not_found("deployment"))?;
    Ok(Json(deployment_view(&d)))
}

pub async fn resume_job(
    State(st): State<AppState>,
    axum::Extension(AuthedClient(client)): axum::Extension<AuthedClient>,
    Path(id): Path<String>,
    body: Option<Json<ResumeRequest>>,
) -> ApiResult<Json<JobView>> {
    let id = parse_job_id(&id)?;
    let reupload = body.is_some_and(|Json(b)| b.reupload);
    let job = st.orchestrator.resume(id, reupload).await?;
    st.orchestrator
        .db()
        .audit(
            &client.id.to_string(),
            "job.resume",
            Some(&id.to_string()),
            if reupload { "reupload" } else { "resume" },
        )
        .await?;
    Ok(Json(job_view(&job)))
}

/// Sends the build of a finished TestFlight job to App Store review. Without
/// `confirm: true` nothing changes at Apple; the answer lists what would happen.
/// The audit record names the client that confirmed the submission.
pub async fn release_job(
    State(st): State<AppState>,
    axum::Extension(AuthedClient(client)): axum::Extension<AuthedClient>,
    Path(id): Path<String>,
    body: Option<Json<ReleaseRequest>>,
) -> ApiResult<Json<ReleaseView>> {
    use jbb_orchestrator::ReleaseError;
    let id = parse_job_id(&id)?;
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let whats_new = req.whats_new.filter(|t| !t.trim().is_empty());
    if let Some(t) = &whats_new
        && (t.chars().count() > 4000 || t.contains('\0'))
    {
        return Err(ApiError::unprocessable(
            ErrorCode::PreflightFailed,
            "whats_new must be at most 4000 characters",
        ));
    }
    let db = st.orchestrator.db();
    let actor = client.id.to_string();
    let (_, report) = match st.orchestrator.release(id, whats_new, req.confirm).await {
        Ok(v) => v,
        Err(ReleaseError::Job(e)) => return Err(e.into()),
        Err(ReleaseError::Apple(e)) => {
            if req.confirm {
                db.audit(&actor, "job.release", Some(&id.to_string()), "refused")
                    .await?;
            }
            return Err(dist_api_error(e));
        }
    };
    if req.confirm {
        let outcome = format!("submitted {}", report.submission_id.as_deref().unwrap_or("?"));
        db.audit(&actor, "job.release", Some(&id.to_string()), &outcome).await?;
    }
    Ok(Json(ReleaseView {
        job_id: id.to_string(),
        submitted: report.submitted,
        submission_id: report.submission_id,
        version_id: report.version_id,
        version_state: report.version_state,
        steps: report.steps,
    }))
}

#[cfg(test)]
mod advertised_targets_tests {
    use super::*;

    #[test]
    fn build_is_listed_only_for_a_worker_with_build_adapters() {
        assert_eq!(
            advertised_targets(true, false, vec![Target::ExportIos]),
            vec![Target::Build, Target::ExportIos]
        );
        assert_eq!(
            advertised_targets(false, false, vec![Target::ExportIos]),
            vec![Target::ExportIos]
        );
        assert_eq!(
            advertised_targets(true, true, vec![]),
            vec![Target::Build, Target::Testflight]
        );
    }
}
