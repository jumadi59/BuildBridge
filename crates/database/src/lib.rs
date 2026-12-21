//! SQLite persistence: migrations, the durable job queue and event log.
//!
//! All state transitions and their events are written in a single
//! `BEGIN IMMEDIATE` transaction. The "one concurrent compilation" invariant is
//! additionally enforced by a unique index on a generated `compile_slot` column.

mod access;
mod artifacts;
mod audit;
mod clients;
mod distribution;
mod error;
mod events;
mod jobs;
mod pairing;
mod projects;
mod records;
mod snapshots;
mod storage;

pub use access::Registration;
pub use error::{DbError, Result};
pub use pairing::PairingCode;
pub use records::*;
pub use storage::StoredArtifact;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{ConnectOptions, SqlitePool};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Maximum pooled connections (spec: initial max 4).
pub const MAX_CONNECTIONS: u32 = 4;

/// Handle to the agent database. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Db {
    pool: SqlitePool,
    /// Bumped after every committed write that may add events (live streaming).
    changes: Arc<tokio::sync::watch::Sender<u64>>,
}

impl Db {
    /// Opens (creating if needed) the database at `path` and applies migrations.
    ///
    /// If migrations are pending on an existing database, a consistent backup is
    /// written next to it first (`VACUUM INTO`), as required by the spec.
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let existed = tokio::fs::try_exists(path).await?;
        let db = Self::connect(path, MAX_CONNECTIONS).await?;
        if existed {
            let applied = db.applied_migrations().await;
            let pending = MIGRATOR
                .iter()
                .filter(|m| !m.migration_type.is_down_migration())
                .count() as i64
                - applied;
            if pending > 0 && applied > 0 {
                let backup = backup_path(path);
                tracing::info!(backup = %backup.display(), pending, "backing up database before migration");
                db.vacuum_into(&backup).await?;
            }
        }
        MIGRATOR.run(&db.pool).await?;
        Ok(db)
    }

    async fn connect(path: &Path, max_connections: u32) -> Result<Self> {
        let mut options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(10))
            // Keep the page cache small: the agent has a tight RSS budget.
            .pragma("cache_size", "-2048")
            .pragma("mmap_size", "0")
            .pragma("temp_store", "file");
        options = options.log_statements(tracing::log::LevelFilter::Off);
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .acquire_timeout(Duration::from_secs(15))
            .connect_with(options)
            .await?;
        Ok(Self {
            pool,
            changes: Arc::new(tokio::sync::watch::channel(0).0),
        })
    }

    async fn applied_migrations(&self) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM _sqlx_migrations WHERE success = 1")
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0)
    }

    pub async fn vacuum_into(&self, target: &Path) -> Result<()> {
        sqlx::query("VACUUM INTO ?1")
            .bind(target.to_string_lossy().into_owned())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    /// Wakes up event streams. Cheap; safe to call after any commit.
    pub(crate) fn notify_change(&self) {
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Receiver that fires whenever new events may exist.
    pub fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Number of migrations compiled into this binary.
    pub fn migration_count() -> usize {
        MIGRATOR.iter().count()
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let stamp = jbb_core::time_util::now_rfc3339().replace([':', '.'], "-");
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(format!(".bak-{stamp}"));
    path.with_file_name(name)
}

#[cfg(test)]
mod tests;
