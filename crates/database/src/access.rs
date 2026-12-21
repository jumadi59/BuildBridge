//! Per-project authorization: who may see and build which project.

use crate::Db;
use crate::error::{DbError, Result};
use crate::projects::{from_row, project_cols, upsert_in_tx};
use crate::records::{NewProject, ProjectAccess, ProjectRecord};
use jbb_core::time_util::now_rfc3339;
use jbb_core::{ClientId, ErrorCode};
use sqlx::{Row, SqliteConnection};

/// What became of a client's attempt to register a project.
#[derive(Debug)]
pub enum Registration {
    Registered(ProjectRecord),
    /// The project belongs to other clients.
    NotMember,
    /// The signing profile is used by other clients' projects.
    ProfileInUse,
    /// The bundle id belongs to (or has build numbers reserved by) other clients' projects.
    BundleInUse,
}

/// The platform recorded in a stored manifest (`ios` for manifests that predate the field).
fn manifest_platform(manifest_json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(manifest_json)
        .ok()
        .and_then(|v| v.pointer("/build/platform")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| "ios".to_string())
}

async fn is_member(conn: &mut SqliteConnection, client: ClientId, project_id: &str) -> Result<bool> {
    let found: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM project_access WHERE project_id = ?1 AND client_id = ?2")
            .bind(project_id)
            .bind(client.to_string())
            .fetch_optional(conn)
            .await?;
    Ok(found.is_some())
}

/// Whether only other clients' projects use `profile_ref`.
async fn profile_held_by_others(conn: &mut SqliteConnection, client: ClientId, profile_ref: &str) -> Result<bool> {
    let held: bool = sqlx::query_scalar(
        "SELECT COUNT(*) > 0 AND SUM(a.client_id = ?2) = 0
         FROM project_access a JOIN projects p ON p.id = a.project_id WHERE p.profile_ref = ?1",
    )
    .bind(profile_ref)
    .bind(client.to_string())
    .fetch_one(conn)
    .await?;
    Ok(held)
}

/// Whether any project with members, none of them `client`, has `bundle_id` now or reserved build
/// numbers for it earlier. Stricter than the profile rule: sharing a profile does not share apps.
/// Apple treats bundle ids case-insensitively.
async fn bundle_held_by_others(conn: &mut SqliteConnection, client: ClientId, bundle_id: &str) -> Result<bool> {
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM (
             SELECT id AS project_id FROM projects WHERE bundle_id = ?1 COLLATE NOCASE
             UNION
             SELECT j.project_id FROM reservations r JOIN jobs j ON j.id = r.job_id
             WHERE r.bundle_id = ?1 COLLATE NOCASE
         ) h
         WHERE EXISTS (SELECT 1 FROM project_access a WHERE a.project_id = h.project_id)
           AND NOT EXISTS (SELECT 1 FROM project_access a WHERE a.project_id = h.project_id AND a.client_id = ?2)
         LIMIT 1",
    )
    .bind(bundle_id)
    .bind(client.to_string())
    .fetch_optional(conn)
    .await?;
    Ok(found.is_some())
}

impl Db {
    /// Registers or updates a project on behalf of `client`, atomically with the access check:
    /// a project without members is claimed, otherwise the client must be one of them, and
    /// another client's bundle id or signing profile cannot be borrowed.
    pub async fn register_project(&self, client: ClientId, p: &NewProject) -> Result<Registration> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if !is_member(&mut tx, client, &p.id).await? {
            let claimed: Option<i64> = sqlx::query_scalar("SELECT 1 FROM project_access WHERE project_id = ?1 LIMIT 1")
                .bind(&p.id)
                .fetch_optional(&mut *tx)
                .await?;
            if claimed.is_some() {
                return Ok(Registration::NotMember);
            }
        }
        // One project id per platform: the stored manifest's platform may not change.
        let stored: Option<String> = sqlx::query_scalar("SELECT manifest FROM projects WHERE id = ?1")
            .bind(&p.id)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(stored) = stored {
            let (old, new) = (manifest_platform(&stored), manifest_platform(&p.manifest_json));
            if old != new {
                return Err(DbError::conflict(
                    ErrorCode::Conflict,
                    format!(
                        "project `{id}` is already registered for `{old}`; it cannot be re-registered for `{new}`. \
                         Use a distinct project id per platform (for example `{id}-{new}`)",
                        id = p.id
                    ),
                ));
            }
        }
        if bundle_held_by_others(&mut tx, client, &p.bundle_id).await? {
            return Ok(Registration::BundleInUse);
        }
        if profile_held_by_others(&mut tx, client, &p.profile_ref).await? {
            return Ok(Registration::ProfileInUse);
        }
        upsert_in_tx(&mut tx, p).await?;
        sqlx::query("INSERT OR IGNORE INTO project_access (project_id, client_id, granted_at) VALUES (?1, ?2, ?3)")
            .bind(&p.id)
            .bind(client.to_string())
            .bind(now_rfc3339())
            .execute(&mut *tx)
            .await?;
        let row = sqlx::query(concat!("SELECT ", project_cols!(), " FROM projects WHERE id = ?1"))
            .bind(&p.id)
            .fetch_one(&mut *tx)
            .await?;
        let record = from_row(&row)?;
        tx.commit().await?;
        Ok(Registration::Registered(record))
    }

    /// Whether only other clients' projects use `profile_ref` (`false`: `client` may use it).
    pub async fn profile_used_by_others(&self, client: ClientId, profile_ref: &str) -> Result<bool> {
        let mut conn = self.pool.acquire().await?;
        profile_held_by_others(&mut conn, client, profile_ref).await
    }

    pub async fn has_access(&self, client: ClientId, project_id: &str) -> Result<bool> {
        let mut conn = self.pool.acquire().await?;
        is_member(&mut conn, client, project_id).await
    }

    /// The projects `client` may see.
    pub async fn list_projects_for(&self, client: ClientId) -> Result<Vec<ProjectRecord>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects WHERE id IN (SELECT project_id FROM project_access WHERE client_id = ?1) ORDER BY id"
        ))
        .bind(client.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(from_row).collect()
    }

    async fn require_active_client(&self, client: ClientId) -> Result<()> {
        let found: Option<i64> = sqlx::query_scalar("SELECT 1 FROM clients WHERE id = ?1 AND revoked_at IS NULL")
            .bind(client.to_string())
            .fetch_optional(&self.pool)
            .await?;
        found.map(|_| ()).ok_or(DbError::NotFound("active client"))
    }

    /// Operator grant; `false` when the client already had access.
    pub async fn grant_access(&self, client: ClientId, project_id: &str) -> Result<bool> {
        self.require_active_client(client).await?;
        self.get_project(project_id).await?;
        let res =
            sqlx::query("INSERT OR IGNORE INTO project_access (project_id, client_id, granted_at) VALUES (?1, ?2, ?3)")
                .bind(project_id)
                .bind(client.to_string())
                .bind(now_rfc3339())
                .execute(&self.pool)
                .await?;
        let changed = res.rows_affected() > 0;
        self.audit_access("access.grant", client, project_id, changed).await?;
        Ok(changed)
    }

    /// Grants every project that exists now; returns how many were new.
    pub async fn grant_all_access(&self, client: ClientId) -> Result<u64> {
        self.require_active_client(client).await?;
        let res = sqlx::query(
            "INSERT OR IGNORE INTO project_access (project_id, client_id, granted_at)
             SELECT id, ?1, ?2 FROM projects",
        )
        .bind(client.to_string())
        .bind(now_rfc3339())
        .execute(&self.pool)
        .await?;
        let added = res.rows_affected();
        self.audit_access("access.grant", client, "*", added > 0).await?;
        Ok(added)
    }

    /// `false` when there was nothing to revoke.
    pub async fn revoke_access(&self, client: ClientId, project_id: &str) -> Result<bool> {
        let res = sqlx::query("DELETE FROM project_access WHERE project_id = ?1 AND client_id = ?2")
            .bind(project_id)
            .bind(client.to_string())
            .execute(&self.pool)
            .await?;
        let changed = res.rows_affected() > 0;
        self.audit_access("access.revoke", client, project_id, changed).await?;
        Ok(changed)
    }

    async fn audit_access(&self, action: &str, client: ClientId, project_id: &str, changed: bool) -> Result<()> {
        let resource = format!("{client} {project_id}");
        let outcome = if changed { "ok" } else { "noop" };
        self.audit("local-admin", action, Some(&resource), outcome).await
    }

    pub async fn list_access(&self) -> Result<Vec<ProjectAccess>> {
        let rows = sqlx::query(
            "SELECT project_id, client_id, granted_at FROM project_access ORDER BY project_id, granted_at, client_id",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                let client: String = r.try_get("client_id")?;
                Ok(ProjectAccess {
                    project_id: r.try_get("project_id")?,
                    client_id: client
                        .parse()
                        .map_err(|e| DbError::Corrupt(format!("client id: {e}")))?,
                    granted_at: r.try_get("granted_at")?,
                })
            })
            .collect()
    }
}
