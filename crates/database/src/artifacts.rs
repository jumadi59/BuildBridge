use crate::Db;
use crate::error::{DbError, Result};
use crate::records::{ArtifactRecord, NewArtifact};
use jbb_core::JobId;
use jbb_core::time_util::now_rfc3339;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use uuid::Uuid;

macro_rules! cols {
    () => {
        "id, job_id, kind, name, path, sha256, size, backup_state, created_at, backed_up_at, pruned_at"
    };
}

fn from_row(row: &SqliteRow) -> Result<ArtifactRecord> {
    let job_id: String = row.try_get("job_id")?;
    let size: i64 = row.try_get("size")?;
    Ok(ArtifactRecord {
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
    })
}

impl Db {
    pub async fn add_artifact(&self, a: &NewArtifact) -> Result<ArtifactRecord> {
        let id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO artifacts (id, job_id, kind, name, path, sha256, size, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .bind(&id)
        .bind(a.job_id.to_string())
        .bind(&a.kind)
        .bind(&a.name)
        .bind(&a.rel_path)
        .bind(&a.sha256)
        .bind(i64::try_from(a.size).map_err(|_| DbError::Corrupt("artifact too large".into()))?)
        .bind(now_rfc3339())
        .execute(&self.pool)
        .await?;
        self.get_artifact(a.job_id, &id).await
    }

    pub async fn get_artifact(&self, job_id: JobId, id: &str) -> Result<ArtifactRecord> {
        let row = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM artifacts WHERE job_id = ?1 AND id = ?2"
        ))
        .bind(job_id.to_string())
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(DbError::NotFound("artifact"))?;
        from_row(&row)
    }

    pub async fn list_artifacts(&self, job_id: JobId) -> Result<Vec<ArtifactRecord>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM artifacts WHERE job_id = ?1 ORDER BY created_at, name"
        ))
        .bind(job_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(from_row).collect()
    }
}
