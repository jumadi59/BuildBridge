use crate::Db;
use crate::error::Result;
use crate::records::ClientRecord;
use jbb_core::ClientId;
use jbb_core::time_util::{format_rfc3339, now_rfc3339};
use sqlx::Row;
use time::OffsetDateTime;

/// A freshly created pairing code (the plaintext is shown once).
#[derive(Clone, Debug)]
pub struct PairingCode {
    pub code: String,
    pub name: String,
    pub expires_at: String,
}

impl Db {
    /// Creates a single-use pairing code for a future client named `name`.
    pub async fn create_pairing_code(&self, name: &str, ttl_secs: u64) -> Result<PairingCode> {
        let code = jbb_security::generate_pairing_code()?;
        let normalized = jbb_security::normalize_pairing_code(&code).unwrap_or_default();
        let now = OffsetDateTime::now_utc();
        let expires_at = format_rfc3339(now + time::Duration::seconds(ttl_secs.min(24 * 3600) as i64));
        sqlx::query(
            "INSERT INTO pairing_codes (id, name, code_hash, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(name)
        .bind(&derive_key(normalized.clone()).await?)
        .bind(format_rfc3339(now))
        .bind(&expires_at)
        .execute(&self.pool)
        .await?;
        self.audit("local-admin", "pairing.create", None, "ok").await?;
        Ok(PairingCode {
            code,
            name: name.to_string(),
            expires_at,
        })
    }

    /// Atomically consumes a valid code and creates the client it was issued for.
    /// Returns `None` for unknown, expired or already used codes.
    pub async fn redeem_pairing_code(&self, input: &str) -> Result<Option<(ClientRecord, String)>> {
        let Some(normalized) = jbb_security::normalize_pairing_code(input) else {
            return Ok(None);
        };
        let hash = derive_key(normalized).await?;
        self.redeem_pairing_key(&hash).await
    }

    /// Verifiers (scrypt keys) of the codes that can still be redeemed.
    pub async fn pending_pairing_keys(&self) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT code_hash FROM pairing_codes WHERE used_at IS NULL AND expires_at > ?1")
            .bind(now_rfc3339())
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(|r| Ok(r.try_get("code_hash")?)).collect()
    }

    /// Consumes the code with this verifier (see [`Db::pending_pairing_keys`]) and creates its client.
    pub async fn redeem_pairing_key(&self, hash: &str) -> Result<Option<(ClientRecord, String)>> {
        let now = now_rfc3339();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // Housekeeping: expired codes are useless; drop the ones that are a day old.
        let cutoff = format_rfc3339(OffsetDateTime::now_utc() - time::Duration::days(1));
        sqlx::query("DELETE FROM pairing_codes WHERE expires_at < ?1")
            .bind(&cutoff)
            .execute(&mut *tx)
            .await?;
        let row = sqlx::query(
            "SELECT id, name FROM pairing_codes WHERE code_hash = ?1 AND used_at IS NULL AND expires_at > ?2",
        )
        .bind(hash)
        .bind(&now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let code_id: String = row.try_get("id")?;
        let name: String = row.try_get("name")?;
        sqlx::query("UPDATE pairing_codes SET used_at = ?1 WHERE id = ?2")
            .bind(&now)
            .bind(&code_id)
            .execute(&mut *tx)
            .await?;
        let token = jbb_security::generate_token()?;
        let id = ClientId::new();
        sqlx::query("INSERT INTO clients (id, name, token_hash, created_at) VALUES (?1, ?2, ?3, ?4)")
            .bind(id.to_string())
            .bind(&name)
            .bind(jbb_security::hash_token(&token))
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO audit_events (actor, action, resource_id, ts, outcome) VALUES (?1, ?2, ?3, ?4, ?5)")
            .bind("pairing")
            .bind("client.pair")
            .bind(id.to_string())
            .bind(&now)
            .bind("ok")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some((
            ClientRecord {
                id,
                name,
                created_at: now,
                revoked_at: None,
            },
            token,
        )))
    }
}

/// scrypt is memory-hard on purpose; keep it off the async worker threads.
async fn derive_key(normalized: String) -> Result<String> {
    tokio::task::spawn_blocking(move || jbb_security::hash_pairing_code(&normalized))
        .await
        .map_err(|e| crate::error::DbError::Io(std::io::Error::other(e.to_string())))
}
