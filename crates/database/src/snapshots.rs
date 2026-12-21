use crate::Db;
use crate::error::{DbError, Result};
use crate::records::SnapshotRecord;
use jbb_core::time_util::now_rfc3339;
use jbb_core::{ErrorCode, JobId, JobState};
use sqlx::Row;

impl Db {
    /// Records a verified snapshot for a job that has not been committed yet.
    /// Replaces an earlier upload for the same job.
    pub async fn put_snapshot(&self, job: JobId, sha256: &str, size: u64) -> Result<SnapshotRecord> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query("SELECT state, snapshot_hash FROM jobs WHERE id = ?1")
            .bind(job.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(DbError::NotFound("job"))?;
        let state: String = row.try_get("state")?;
        let state: JobState = state.parse().map_err(|e| DbError::Corrupt(format!("job state: {e}")))?;
        if state != JobState::Created {
            return Err(DbError::StateConflict {
                expected: JobState::Created,
                actual: state,
            });
        }
        let declared: Option<String> = row.try_get("snapshot_hash")?;
        if let Some(declared) = declared
            && declared != sha256
        {
            return Err(DbError::conflict(
                ErrorCode::Conflict,
                "snapshot hash differs from the hash declared when the job was created",
            ));
        }
        let created_at = now_rfc3339();
        sqlx::query(
            "INSERT INTO snapshots (job_id, sha256, size, created_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(job_id) DO UPDATE SET sha256 = ?2, size = ?3, created_at = ?4",
        )
        .bind(job.to_string())
        .bind(sha256)
        .bind(size as i64)
        .bind(&created_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(SnapshotRecord {
            job_id: job,
            sha256: sha256.to_string(),
            size,
            created_at,
        })
    }

    pub async fn get_snapshot(&self, job: JobId) -> Result<Option<SnapshotRecord>> {
        let row = sqlx::query("SELECT sha256, size, created_at FROM snapshots WHERE job_id = ?1")
            .bind(job.to_string())
            .fetch_optional(&self.pool)
            .await?;
        row.map(|r| {
            Ok(SnapshotRecord {
                job_id: job,
                sha256: r.try_get("sha256")?,
                size: r.try_get::<i64, _>("size")?.max(0) as u64,
                created_at: r.try_get("created_at")?,
            })
        })
        .transpose()
    }

    pub async fn delete_snapshot(&self, job: JobId) -> Result<()> {
        sqlx::query("DELETE FROM snapshots WHERE job_id = ?1")
            .bind(job.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
