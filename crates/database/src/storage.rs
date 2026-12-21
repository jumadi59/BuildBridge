//! Queries for artifact backup and retention (M6).

use crate::Db;
use crate::error::{DbError, Result};
use crate::records::ArtifactRecord;
use jbb_core::time_util::now_rfc3339;
use jbb_core::{JobId, JobState};
use sqlx::Row;

/// An artifact together with the job facts retention decisions need.
#[derive(Clone, Debug)]
pub struct StoredArtifact {
    pub artifact: ArtifactRecord,
    pub project_id: String,
    pub job_state: JobState,
    pub job_finished_at: Option<String>,
}

impl Db {
    /// Every artifact row with its job's project, state and finish time, oldest job first.
    pub async fn storage_artifacts(&self) -> Result<Vec<StoredArtifact>> {
        let rows = sqlx::query(
            "SELECT a.id, a.job_id, a.kind, a.name, a.path, a.sha256, a.size, a.backup_state, a.created_at,
                    a.backed_up_at, a.pruned_at, j.project_id, j.state AS job_state, j.finished_at AS job_finished
             FROM artifacts a JOIN jobs j ON j.id = a.job_id
             ORDER BY j.created_at, a.name",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let job_id: String = row.try_get("job_id")?;
                let size: i64 = row.try_get("size")?;
                let state: String = row.try_get("job_state")?;
                Ok(StoredArtifact {
                    artifact: ArtifactRecord {
                        id: row.try_get("id")?,
                        job_id: job_id.parse().map_err(|e| DbError::Corrupt(format!("job id: {e}")))?,
                        kind: row.try_get("kind")?,
                        name: row.try_get("name")?,
                        rel_path: row.try_get("path")?,
                        sha256: row.try_get("sha256")?,
                        size: u64::try_from(size).map_err(|_| DbError::Corrupt("artifact size".into()))?,
                        backup_state: row.try_get("backup_state")?,
                        created_at: row.try_get("created_at")?,
                        backed_up_at: row.try_get("backed_up_at")?,
                        pruned_at: row.try_get("pruned_at")?,
                    },
                    project_id: row.try_get("project_id")?,
                    job_state: state
                        .parse()
                        .map_err(|_| DbError::Corrupt(format!("job state {state}")))?,
                    job_finished_at: row.try_get("job_finished")?,
                })
            })
            .collect()
    }

    /// Records the outcome of a backup attempt (`backed_up`, `failed` or `pending`).
    pub async fn set_artifact_backup(&self, job_id: JobId, id: &str, state: &str) -> Result<()> {
        let at = (state == "backed_up").then(now_rfc3339);
        let n = sqlx::query("UPDATE artifacts SET backup_state = ?3, backed_up_at = COALESCE(?4, backed_up_at) WHERE job_id = ?1 AND id = ?2")
            .bind(job_id.to_string())
            .bind(id)
            .bind(state)
            .bind(at)
            .execute(&self.pool)
            .await?
            .rows_affected();
        if n == 0 {
            Err(DbError::NotFound("artifact"))
        } else {
            Ok(())
        }
    }

    /// Marks the local copy as removed. Only allowed for artifacts that are backed up, or regenerable (`xcode-project`).
    pub async fn mark_artifact_pruned(&self, job_id: JobId, id: &str) -> Result<()> {
        let n = sqlx::query(
            "UPDATE artifacts SET pruned_at = ?3 WHERE job_id = ?1 AND id = ?2 AND (backup_state = 'backed_up' OR kind = 'xcode-project') AND pruned_at IS NULL",
        )
        .bind(job_id.to_string())
        .bind(id)
        .bind(now_rfc3339())
        .execute(&self.pool)
        .await?
        .rows_affected();
        if n == 0 {
            Err(DbError::NotFound("backed-up artifact"))
        } else {
            Ok(())
        }
    }
}
