use crate::Db;
use crate::error::{DbError, Result};
use crate::records::{EventRecord, NewEvent};
use jbb_core::JobId;
use jbb_core::time_util::now_rfc3339;
use sqlx::{Row, SqliteConnection};

/// Appends events inside an open transaction and returns the last sequence number.
pub(crate) async fn append_in_tx(conn: &mut SqliteConnection, job_id: JobId, events: &[NewEvent]) -> Result<u64> {
    if events.is_empty() {
        return Ok(0);
    }
    let n = i64::try_from(events.len()).map_err(|_| DbError::Corrupt("event batch too large".into()))?;
    let end: i64 = sqlx::query_scalar("UPDATE jobs SET next_seq = next_seq + ?1 WHERE id = ?2 RETURNING next_seq")
        .bind(n)
        .bind(job_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(DbError::NotFound("job"))?;
    let ts = now_rfc3339();
    for (seq, e) in (end - n + 1..).zip(events) {
        sqlx::query(
            "INSERT INTO events (job_id, seq, ts, type, stage, level, message) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(job_id.to_string())
        .bind(seq)
        .bind(&ts)
        .bind(&e.kind)
        .bind(e.stage.as_str())
        .bind(e.level.as_str())
        .bind(&e.message)
        .execute(&mut *conn)
        .await?;
    }
    Ok(u64::try_from(end).unwrap_or(0))
}

impl Db {
    /// Appends a batch of events to a job in one transaction; returns the last seq.
    pub async fn append_events(&self, job_id: JobId, events: &[NewEvent]) -> Result<u64> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let last = append_in_tx(&mut tx, job_id, events).await?;
        tx.commit().await?;
        self.notify_change();
        Ok(last)
    }

    /// Events with `seq > after`, oldest first (replay for reconnecting clients).
    pub async fn list_events(&self, job_id: JobId, after: u64, limit: u32) -> Result<Vec<EventRecord>> {
        let rows = sqlx::query(
            "SELECT seq, ts, type, stage, level, message FROM events
             WHERE job_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )
        .bind(job_id.to_string())
        .bind(i64::try_from(after).unwrap_or(i64::MAX))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                let seq: i64 = r.try_get("seq")?;
                Ok(EventRecord {
                    job_id,
                    seq: u64::try_from(seq).map_err(|_| DbError::Corrupt("event seq".into()))?,
                    time: r.try_get("ts")?,
                    kind: r.try_get("type")?,
                    stage: r.try_get("stage")?,
                    level: r.try_get("level")?,
                    message: r.try_get("message")?,
                })
            })
            .collect()
    }
}
