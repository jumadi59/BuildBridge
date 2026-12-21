//! Streaming source-snapshot upload (`PUT /jobs/{id}/snapshot`).
//!
//! The body is written straight to `incoming/<job>.tar.zst.part` in bounded
//! chunks while being hashed, so memory use is independent of the archive size.
//! The file only becomes the job's snapshot after the declared length and
//! SHA-256 both match.

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use futures_util::StreamExt;
use jbb_core::{ErrorCode, JobState};
use jbb_protocol::{SNAPSHOT_SHA256_HEADER, SnapshotView};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use tokio::sync::OwnedSemaphorePermit;

/// Free space that must remain after the upload is stored.
const DISK_HEADROOM_BYTES: u64 = 1024 * 1024 * 1024;

/// Removes the partial file if the upload ends early (error or client drop),
/// then releases the upload slot.
struct PartGuard {
    path: PathBuf,
    armed: bool,
    _permit: OwnedSemaphorePermit,
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub async fn put_snapshot(
    State(st): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Json<SnapshotView>> {
    let id = id.parse().map_err(|_| ApiError::invalid("invalid job id"))?;
    let db = st.orchestrator.db();
    let job = db.get_job(id).await?;
    if job.state != JobState::Created {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            ErrorCode::InvalidTransition,
            format!(
                "snapshots can only be uploaded while the job is CREATED (it is {})",
                job.state
            ),
        ));
    }

    let declared_len: u64 = header_str(&headers, header::CONTENT_LENGTH.as_str())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| ApiError::invalid("Content-Length is required"))?;
    if declared_len == 0 {
        return Err(ApiError::invalid("snapshot is empty"));
    }
    if declared_len > st.max_snapshot_bytes {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::PayloadTooLarge,
            format!("snapshot exceeds the {} byte limit", st.max_snapshot_bytes),
        ));
    }
    let expected = header_str(&headers, SNAPSHOT_SHA256_HEADER)
        .map(str::to_ascii_lowercase)
        .filter(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or_else(|| ApiError::invalid(format!("{SNAPSHOT_SHA256_HEADER} must be 64 hex characters")))?;
    if job
        .snapshot_hash
        .as_deref()
        .is_some_and(|declared| declared != expected)
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            "snapshot hash differs from the hash declared when the job was created",
        ));
    }

    let permit = st.upload_slot.clone().try_acquire_owned().map_err(|_| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::Conflict,
            "another snapshot upload is in progress; retry shortly",
        )
    })?;

    let root = st.orchestrator.root();
    let free = {
        let dir = root.incoming_dir();
        tokio::task::spawn_blocking(move || jbb_orchestrator::disk::free_space(&dir))
            .await
            .ok()
            .flatten()
    };
    if free.is_some_and(|f| f < declared_len.saturating_add(DISK_HEADROOM_BYTES)) {
        return Err(ApiError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            ErrorCode::DiskLow,
            "not enough free disk space on the worker for this snapshot",
        ));
    }

    let part = root.snapshot_part_path(id);
    let final_path = root.snapshot_path(id);
    let mut guard = PartGuard {
        path: part.clone(),
        armed: true,
        _permit: permit,
    };
    let io_err = |e: std::io::Error| {
        tracing::error!(error = %e, "snapshot upload i/o error");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            "could not store snapshot",
        )
    };

    let mut file = tokio::fs::File::create(&part).await.map_err(io_err)?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ApiError::invalid(format!("upload interrupted: {e}")))?;
        total += chunk.len() as u64;
        if total > declared_len {
            return Err(ApiError::invalid("body is longer than Content-Length"));
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(io_err)?;
    }
    if total != declared_len {
        return Err(ApiError::invalid("body is shorter than Content-Length"));
    }
    let actual = hex::encode(hasher.finalize());
    if actual != expected {
        return Err(ApiError::unprocessable(
            ErrorCode::InvalidInput,
            "snapshot checksum does not match X-Content-SHA256",
        ));
    }
    file.flush().await.map_err(io_err)?;
    file.sync_all().await.map_err(io_err)?;
    drop(file);

    tokio::fs::rename(&part, &final_path).await.map_err(io_err)?;
    guard.armed = false;
    if let Err(err) = db.put_snapshot(id, &actual, total).await {
        // The job moved on (e.g. cancelled) while uploading: do not keep orphan data.
        let _ = tokio::fs::remove_file(&final_path).await;
        return Err(err.into());
    }
    Ok(Json(SnapshotView {
        job_id: id,
        sha256: actual,
        size: total,
    }))
}
