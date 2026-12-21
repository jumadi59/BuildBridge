use crate::Db;
use crate::error::Result;
use crate::records::ClientRecord;
use jbb_core::{ClientId, time_util::now_rfc3339};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

fn client_from_row(row: &SqliteRow) -> Result<ClientRecord> {
    let id: String = row.try_get("id")?;
    Ok(ClientRecord {
        id: id
            .parse()
            .map_err(|e| crate::DbError::Corrupt(format!("client id: {e}")))?,
        name: row.try_get("name")?,
        created_at: row.try_get("created_at")?,
        revoked_at: row.try_get("revoked_at")?,
    })
}

impl Db {
    /// Creates a client and returns its plaintext token, which is shown exactly
    /// once and never stored (only its SHA-256 digest is persisted).
    pub async fn create_client(&self, name: &str) -> Result<(ClientRecord, String)> {
        let token = jbb_security::generate_token()?;
        let id = ClientId::new();
        let now = now_rfc3339();
        sqlx::query("INSERT INTO clients (id, name, token_hash, created_at) VALUES (?1, ?2, ?3, ?4)")
            .bind(id.to_string())
            .bind(name)
            .bind(jbb_security::hash_token(&token))
            .bind(&now)
            .execute(&self.pool)
            .await?;
        self.audit("local-admin", "client.create", Some(&id.to_string()), "ok")
            .await?;
        let record = ClientRecord {
            id,
            name: name.to_string(),
            created_at: now,
            revoked_at: None,
        };
        Ok((record, token))
    }

    /// Resolves a bearer token to an active (non-revoked) client.
    pub async fn authenticate(&self, token: &str) -> Result<Option<ClientRecord>> {
        if !jbb_security::looks_like_token(token) {
            return Ok(None);
        }
        let row = sqlx::query(
            "SELECT id, name, created_at, revoked_at FROM clients WHERE token_hash = ?1 AND revoked_at IS NULL",
        )
        .bind(jbb_security::hash_token(token))
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(client_from_row).transpose()
    }

    /// Revokes a client; returns false if it does not exist or was already revoked.
    pub async fn revoke_client(&self, id: ClientId) -> Result<bool> {
        let res = sqlx::query("UPDATE clients SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL")
            .bind(now_rfc3339())
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        let changed = res.rows_affected() > 0;
        self.audit(
            "local-admin",
            "client.revoke",
            Some(&id.to_string()),
            if changed { "ok" } else { "noop" },
        )
        .await?;
        Ok(changed)
    }

    pub async fn list_clients(&self) -> Result<Vec<ClientRecord>> {
        let rows = sqlx::query("SELECT id, name, created_at, revoked_at FROM clients ORDER BY created_at, id")
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(client_from_row).collect()
    }
}
