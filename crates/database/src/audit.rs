use crate::Db;
use crate::error::Result;
use jbb_core::time_util::now_rfc3339;

impl Db {
    /// Appends a persistent audit record. Never include secrets in arguments.
    pub async fn audit(&self, actor: &str, action: &str, resource_id: Option<&str>, outcome: &str) -> Result<()> {
        sqlx::query("INSERT INTO audit_events (actor, action, resource_id, ts, outcome) VALUES (?1, ?2, ?3, ?4, ?5)")
            .bind(actor)
            .bind(action)
            .bind(resource_id)
            .bind(now_rfc3339())
            .bind(outcome)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn audit_count(&self, action: &str) -> Result<u64> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE action = ?1")
            .bind(action)
            .fetch_one(&self.pool)
            .await?;
        Ok(u64::try_from(n).unwrap_or(0))
    }
}
