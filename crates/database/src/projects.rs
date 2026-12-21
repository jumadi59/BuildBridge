use crate::Db;
use crate::error::{DbError, Result};
use crate::records::{NewProject, ProjectRecord};
use jbb_core::time_util::now_rfc3339;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};

macro_rules! project_cols {
    () => {
        "id, name, framework, bundle_id, manifest, profile_ref, created_at, updated_at"
    };
}
pub(crate) use project_cols;

pub(crate) fn from_row(row: &SqliteRow) -> Result<ProjectRecord> {
    Ok(ProjectRecord {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        framework: row.try_get("framework")?,
        bundle_id: row.try_get("bundle_id")?,
        manifest_json: row.try_get("manifest")?,
        profile_ref: row.try_get("profile_ref")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

pub(crate) async fn upsert_in_tx(conn: &mut SqliteConnection, p: &NewProject) -> Result<()> {
    let now = now_rfc3339();
    sqlx::query(
        "INSERT INTO projects (id, name, framework, bundle_id, manifest, profile_ref, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
         ON CONFLICT(id) DO UPDATE SET name = ?2, framework = ?3, bundle_id = ?4,
             manifest = ?5, profile_ref = ?6, updated_at = ?7",
    )
    .bind(&p.id)
    .bind(&p.name)
    .bind(&p.framework)
    .bind(&p.bundle_id)
    .bind(&p.manifest_json)
    .bind(&p.profile_ref)
    .bind(&now)
    .execute(conn)
    .await?;
    Ok(())
}

impl Db {
    /// Registers a project or updates its manifest without any access check (the API uses
    /// [`Db::register_project`]). Existing jobs keep the immutable manifest snapshot they were
    /// created with.
    pub async fn upsert_project(&self, p: &NewProject) -> Result<ProjectRecord> {
        let mut conn = self.pool.acquire().await?;
        upsert_in_tx(&mut conn, p).await?;
        drop(conn);
        self.get_project(&p.id).await
    }

    pub async fn get_project(&self, id: &str) -> Result<ProjectRecord> {
        let row = sqlx::query(concat!("SELECT ", project_cols!(), " FROM projects WHERE id = ?1"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(DbError::NotFound("project"))?;
        from_row(&row)
    }

    pub async fn list_projects(&self) -> Result<Vec<ProjectRecord>> {
        let rows = sqlx::query(concat!("SELECT ", project_cols!(), " FROM projects ORDER BY id"))
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(from_row).collect()
    }
}
