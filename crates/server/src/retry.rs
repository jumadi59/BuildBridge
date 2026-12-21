//! `POST /jobs/{id}/retry`: re-queue an interrupted job, send a stored IPA again, or rebuild a
//! failed or cancelled job from its stored config and source snapshot.
//!
//! Project access is checked by `require_job_access`; the stored signing profile is checked here.

use crate::AppState;
use crate::auth::AuthedClient;
use crate::error::{ApiError, ApiResult};
use crate::routes::{ask_apple, idempotency_key, job_view, parse_job_id};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use jbb_core::{ErrorCode, JobState, Target};
use jbb_database::{ClientRecord, DEPLOYMENT_REJECTED, JobRecord, NewJob, SnapshotRecord};
use jbb_orchestrator::JobConfig;
use jbb_protocol::{IDEMPOTENCY_HEADER, JobView, RetryRequest, RetryStage};

pub async fn retry_job(
    State(st): State<AppState>,
    axum::Extension(AuthedClient(client)): axum::Extension<AuthedClient>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<RetryRequest>>,
) -> ApiResult<(StatusCode, Json<JobView>)> {
    let id = parse_job_id(&id)?;
    let requested = body.and_then(|Json(b)| b.stage);
    // Without the header every repeat is the same request: one rebuild per job and client.
    let key = if headers.contains_key(IDEMPOTENCY_HEADER) {
        idempotency_key(&headers)?
    } else {
        "default".to_string()
    };
    // `:` is not allowed in the header, so these never collide with `POST /jobs` keys.
    let key = format!("retry:{id}:{key}");

    let _serial = st.retry_lock.lock().await;
    let db = st.orchestrator.db();
    let source = db.get_job(id).await?;

    if source.state == JobState::Interrupted {
        if requested.is_some() {
            return Err(conflict(
                "an interrupted job is re-queued as it is; retry without a stage",
            ));
        }
        let job = st.orchestrator.retry(id).await?;
        audit(&st, &client, &source, "requeue").await?;
        return Ok((StatusCode::OK, Json(job_view(&job))));
    }
    if !matches!(source.state, JobState::Failed | JobState::Cancelled) {
        return Err(conflict(format!(
            "job is {}; only INTERRUPTED, FAILED or CANCELLED jobs can be retried",
            source.state
        )));
    }

    let config: JobConfig =
        serde_json::from_str(&source.config_json).map_err(|_| internal("stored job config is invalid"))?;
    let stage = match requested {
        Some(stage) => stage,
        None if source.target == Target::Testflight
            && has_ipa(&st, &source).await?
            && !build_rejected(&st, &source).await? =>
        {
            RetryStage::Upload
        }
        None => RetryStage::Build,
    };
    // A repeated request must answer even when Apple or the snapshot are gone by now.
    if stage == RetryStage::Build
        && let Some(job) = db.find_job_by_key(client.id, &key).await?
    {
        // A rebuild cancelled before it was queued (e.g. abandoned in CREATED) has no snapshot and
        // cannot be retried itself; it must not hold the key for ever.
        if job.state == JobState::Cancelled && job.queued_at.is_none() {
            db.release_idempotency_key(job.id).await?;
        } else {
            let job = queue_rebuild(&st, &source, &config, job).await?;
            return Ok((StatusCode::OK, Json(job_view(&job))));
        }
    }

    crate::routes::ensure_platform(&st, source.target, config.manifest.build.platform)?;
    let profile = &config.manifest.signing.profile_ref;
    if db.profile_used_by_others(client.id, profile).await? {
        return Err(ApiError::held_by_others(
            format!("job {id} uses signing profile `{profile}`, which other clients' projects use"),
            client.id,
        ));
    }

    match stage {
        RetryStage::Upload => {
            if source.target != Target::Testflight {
                return Err(conflict("only testflight jobs have an upload to retry"));
            }
            if !has_ipa(&st, &source).await? {
                return Err(conflict(
                    "this job has no stored IPA (never built, or pruned); retry with stage `build`",
                ));
            }
            let job = st.orchestrator.retry_upload(id).await?;
            audit(&st, &client, &source, "upload").await?;
            Ok((StatusCode::OK, Json(job_view(&job))))
        }
        RetryStage::Build => {
            let job = create_rebuild(&st, &client, &source, &config, key).await?;
            audit(&st, &client, &source, &format!("build {}", job.id)).await?;
            Ok((StatusCode::CREATED, Json(job_view(&job))))
        }
    }
}

async fn has_ipa(st: &AppState, job: &JobRecord) -> ApiResult<bool> {
    let artifacts = st.orchestrator.db().list_artifacts(job.id).await?;
    let Some(ipa) = artifacts.iter().find(|a| a.kind == "ipa" && a.pruned_at.is_none()) else {
        return Ok(false);
    };
    let path = st.orchestrator.root().artifacts_dir().join(&ipa.rel_path);
    Ok(tokio::fs::try_exists(path).await.unwrap_or(false))
}

/// Apple or the pre-upload check refused the stored IPA itself: sending it again cannot help.
async fn build_rejected(st: &AppState, job: &JobRecord) -> ApiResult<bool> {
    let deployment = st.orchestrator.db().get_deployment(job.id).await?;
    Ok(deployment.is_some_and(|d| d.state == DEPLOYMENT_REJECTED))
}

fn needs_snapshot(st: &AppState, target: Target, config: &JobConfig) -> ApiResult<bool> {
    let framework = config.manifest.project.framework;
    let platform = config.manifest.build.platform;
    let adapter = st
        .orchestrator
        .adapters()
        .get_for(target, framework, platform)
        .ok_or_else(|| {
            ApiError::unprocessable(
                ErrorCode::AdapterUnavailable,
                format!(
                    "this worker has no build adapter for framework `{framework}` on `{}`",
                    platform.as_str()
                ),
            )
        })?;
    Ok(adapter.requires_snapshot())
}

async fn stored_snapshot(st: &AppState, job: &JobRecord) -> ApiResult<SnapshotRecord> {
    let record = st.orchestrator.db().get_snapshot(job.id).await?;
    let path = st.orchestrator.root().snapshot_path(job.id);
    match record {
        Some(record) if tokio::fs::try_exists(path).await.unwrap_or(false) => Ok(record),
        _ => Err(conflict(
            "the source snapshot of this job is no longer stored on the worker; run `jbb build` again",
        )),
    }
}

/// A new job with the source job's config, version and target, and a new build number.
async fn create_rebuild(
    st: &AppState,
    client: &ClientRecord,
    source: &JobRecord,
    config: &JobConfig,
    key: String,
) -> ApiResult<JobRecord> {
    if needs_snapshot(st, source.target, config)? {
        stored_snapshot(st, source).await?;
    }
    let build_floor = match (source.target, st.orchestrator.distributor()) {
        (Target::Build, _) => crate::routes::platform_floor(&config.manifest),
        // An export reserves no build number.
        (Target::ExportIos, _) => 0,
        (Target::Testflight, Some(dist)) => ask_apple(dist.as_ref(), &config.manifest, &source.version, None).await?,
        (Target::Testflight, None) => {
            return Err(ApiError::unprocessable(
                ErrorCode::UnsupportedTarget,
                "this worker has no distribution backend configured",
            ));
        }
    };
    let new = NewJob {
        project_id: source.project_id.clone(),
        client_id: client.id,
        target: source.target,
        platform: config.manifest.build.platform,
        version: source.version.clone(),
        build_number: None,
        build_floor,
        config_json: source.config_json.clone(),
        snapshot_hash: source.snapshot_hash.clone(),
        idempotency_key: key,
        request_hash: format!("retry:{}", source.id),
    };
    let (job, _) = st
        .orchestrator
        .db()
        .create_retry_job(&new, &config.manifest.project.bundle_id)
        .await?;
    queue_rebuild(st, source, config, job).await
}

/// Copies the snapshot and queues the new job. Also finishes a job that an earlier, interrupted
/// request left in `CREATED`; any other job is returned unchanged.
async fn queue_rebuild(st: &AppState, source: &JobRecord, config: &JobConfig, job: JobRecord) -> ApiResult<JobRecord> {
    if job.state != JobState::Created {
        return Ok(job);
    }
    let db = st.orchestrator.db();
    let mut hash = job.snapshot_hash.clone();
    if needs_snapshot(st, source.target, config)? {
        let snapshot = stored_snapshot(st, source).await?;
        st.orchestrator.link_snapshot(source.id, job.id).await.map_err(|e| {
            tracing::error!(job_id = %job.id, error = %e, "could not copy the snapshot");
            internal("could not copy the source snapshot")
        })?;
        db.put_snapshot(job.id, &snapshot.sha256, snapshot.size).await?;
        hash = Some(snapshot.sha256);
    }
    let job = db.commit_job(job.id, hash.as_deref()).await?;
    st.orchestrator.notify_queued();
    Ok(job)
}

async fn audit(st: &AppState, client: &ClientRecord, job: &JobRecord, outcome: &str) -> ApiResult<()> {
    let id = job.id.to_string();
    st.orchestrator
        .db()
        .audit(&client.id.to_string(), "job.retry", Some(&id), outcome)
        .await?;
    Ok(())
}

fn conflict(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, ErrorCode::Conflict, message)
}

fn internal(message: &str) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal, message)
}
