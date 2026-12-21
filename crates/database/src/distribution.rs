use crate::Db;
use crate::error::{DbError, Result};
use crate::records::{DeploymentRecord, SigningProfile};
use jbb_core::JobId;
use jbb_core::time_util::now_rfc3339;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

fn profile_from_row(r: &SqliteRow) -> Result<SigningProfile> {
    let groups: String = r.try_get("beta_groups")?;
    Ok(SigningProfile {
        id: r.try_get("id")?,
        team_id: r.try_get("team_id")?,
        signing_mode: r.try_get("signing_mode")?,
        keychain_ref: r.try_get("keychain_ref")?,
        api_key_id: r.try_get("api_key_id")?,
        issuer_id: r.try_get("issuer_id")?,
        api_key_ref: r.try_get("api_key_ref")?,
        beta_groups: serde_json::from_str(&groups).map_err(|e| DbError::Corrupt(format!("beta_groups: {e}")))?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

fn deployment_from_row(r: &SqliteRow) -> Result<DeploymentRecord> {
    let job: String = r.try_get("job_id")?;
    Ok(DeploymentRecord {
        job_id: job.parse().map_err(|e| DbError::Corrupt(format!("job id: {e}")))?,
        attempt: u32::try_from(r.try_get::<i64, _>("attempt")?).unwrap_or(1),
        state: r.try_get("state")?,
        profile_ref: r.try_get("profile_ref")?,
        apple_app_id: r.try_get("apple_app_id")?,
        apple_build_id: r.try_get("apple_build_id")?,
        group_ref: r.try_get("group_ref")?,
        detail: r.try_get("detail")?,
        last_checked_at: r.try_get("last_checked_at")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

macro_rules! profile_select {
    ($tail:literal) => {
        concat!(
            "SELECT id, team_id, signing_mode, keychain_ref, api_key_id, issuer_id, api_key_ref, beta_groups, ",
            "created_at, updated_at FROM signing_profiles ",
            $tail
        )
    };
}

impl Db {
    pub async fn upsert_signing_profile(&self, p: &SigningProfile) -> Result<()> {
        let now = now_rfc3339();
        let groups = serde_json::to_string(&p.beta_groups).map_err(|e| DbError::Corrupt(e.to_string()))?;
        sqlx::query(
            "INSERT INTO signing_profiles (id, team_id, signing_mode, keychain_ref, api_key_id, issuer_id,
                                           api_key_ref, beta_groups, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
             ON CONFLICT(id) DO UPDATE SET team_id = ?2, signing_mode = ?3, keychain_ref = ?4, api_key_id = ?5,
                 issuer_id = ?6, api_key_ref = ?7, beta_groups = ?8, updated_at = ?9",
        )
        .bind(&p.id)
        .bind(&p.team_id)
        .bind(&p.signing_mode)
        .bind(&p.keychain_ref)
        .bind(&p.api_key_id)
        .bind(&p.issuer_id)
        .bind(&p.api_key_ref)
        .bind(groups)
        .bind(now)
        .execute(&self.pool)
        .await?;
        self.audit("local-admin", "signing_profile.upsert", Some(&p.id), "ok")
            .await?;
        Ok(())
    }

    pub async fn get_signing_profile(&self, id: &str) -> Result<SigningProfile> {
        let row = sqlx::query(profile_select!("WHERE id = ?1"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(DbError::NotFound("signing profile"))?;
        profile_from_row(&row)
    }

    pub async fn list_signing_profiles(&self) -> Result<Vec<SigningProfile>> {
        let rows = sqlx::query(profile_select!("ORDER BY id"))
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(profile_from_row).collect()
    }

    pub async fn delete_signing_profile(&self, id: &str) -> Result<bool> {
        let res = sqlx::query("DELETE FROM signing_profiles WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        self.audit("local-admin", "signing_profile.delete", Some(id), "ok")
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn get_deployment(&self, job: JobId) -> Result<Option<DeploymentRecord>> {
        let row = sqlx::query("SELECT * FROM deployments WHERE job_id = ?1")
            .bind(job.to_string())
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(deployment_from_row).transpose()
    }

    /// Creates the deployment row (attempt 1) or, if it exists, keeps it.
    pub async fn ensure_deployment(
        &self,
        job: JobId,
        profile_ref: &str,
        group_ref: Option<&str>,
    ) -> Result<DeploymentRecord> {
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO deployments (job_id, attempt, state, profile_ref, group_ref, created_at, updated_at)
             VALUES (?1, 1, 'upload', ?2, ?3, ?4, ?4) ON CONFLICT(job_id) DO NOTHING",
        )
        .bind(job.to_string())
        .bind(profile_ref)
        .bind(group_ref)
        .bind(now)
        .execute(&self.pool)
        .await?;
        self.get_deployment(job).await?.ok_or(DbError::NotFound("deployment"))
    }

    /// Updates deployment fields; `None` leaves a field unchanged.
    pub async fn update_deployment(
        &self,
        job: JobId,
        state: &str,
        apple_app_id: Option<&str>,
        apple_build_id: Option<&str>,
        detail: Option<&str>,
    ) -> Result<()> {
        let now = now_rfc3339();
        sqlx::query(
            "UPDATE deployments SET state = ?2, apple_app_id = COALESCE(?3, apple_app_id),
                 apple_build_id = COALESCE(?4, apple_build_id), detail = ?5, last_checked_at = ?6, updated_at = ?6
             WHERE job_id = ?1",
        )
        .bind(job.to_string())
        .bind(state)
        .bind(apple_app_id)
        .bind(apple_build_id)
        .bind(detail)
        .bind(now)
        .execute(&self.pool)
        .await?;
        self.notify_change();
        Ok(())
    }

    /// A new upload attempt (explicit re-upload after a reconciled "not uploaded").
    pub async fn bump_deployment_attempt(&self, job: JobId) -> Result<u32> {
        let n: i64 = sqlx::query_scalar(
            "UPDATE deployments SET attempt = attempt + 1, updated_at = ?2 WHERE job_id = ?1 RETURNING attempt",
        )
        .bind(job.to_string())
        .bind(now_rfc3339())
        .fetch_one(&self.pool)
        .await?;
        Ok(u32::try_from(n).unwrap_or(1))
    }

    /// Jobs whose Apple-side work must be resumed after a restart.
    pub async fn list_jobs_in_states(&self, states: &[&str]) -> Result<Vec<JobId>> {
        let mut out = Vec::new();
        for s in states {
            let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM jobs WHERE state = ?1 ORDER BY rowid")
                .bind(*s)
                .fetch_all(&self.pool)
                .await?;
            for i in ids {
                out.push(i.parse().map_err(|e| DbError::Corrupt(format!("job id: {e}")))?);
            }
        }
        Ok(out)
    }
}
