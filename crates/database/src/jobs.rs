use crate::Db;
use crate::error::{DbError, Result};
use crate::events::append_in_tx;
use crate::records::{CancelOutcome, JobFilter, JobRecord, NewEvent, NewJob, QueueCounts, Transition, job_columns};
use jbb_core::time_util::now_rfc3339;
use jbb_core::{ClientId, ErrorCode, JobId, JobState, LogLevel, Platform, Target};
use sqlx::{Row, SqliteConnection};

/// Highest versionCode Google Play accepts.
pub const ANDROID_MAX_VERSION_CODE: i64 = 2_100_000_000;

/// Highest reservable number: Play's versionCode ceiling on Android, `u32::MAX` on iOS.
fn number_cap(platform: Platform) -> i64 {
    match platform {
        Platform::Ios => i64::from(u32::MAX),
        Platform::Android => ANDROID_MAX_VERSION_CODE,
    }
}

/// Reservation scope team for builds that are not tied to an Apple team yet.
pub const LOCAL_TEAM: &str = "local";

async fn fetch_job(conn: &mut SqliteConnection, id: JobId) -> Result<JobRecord> {
    let row = sqlx::query(concat!("SELECT ", job_columns!(), " FROM jobs WHERE id = ?1"))
        .bind(id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(DbError::NotFound("job"))?;
    JobRecord::from_row(&row)
}

/// Applies a transition and its `stage.changed` event. Must run inside a write transaction.
pub(crate) async fn transition_in_tx(conn: &mut SqliteConnection, t: &Transition) -> Result<JobRecord> {
    if !t.from.can_transition_to(t.to) {
        return Err(DbError::InvalidTransition { from: t.from, to: t.to });
    }
    let now = now_rfc3339();
    let queued_at = (t.to == JobState::Queued).then(|| now.clone());
    let started_at = (t.to == JobState::Preflight).then(|| now.clone());
    let finished_at = t.to.is_terminal().then(|| now.clone());
    // Requeueing clears the previous failure and any stale cancel flag.
    let overwrite_error = t.error.is_some()
        || matches!(
            t.to,
            JobState::Queued | JobState::Uploading | JobState::AppleProcessing | JobState::Distributing
        );
    let (code, message) = match &t.error {
        Some((c, m)) => (Some(c.as_str()), Some(m.as_str())),
        None => (None, None),
    };
    let res = sqlx::query(
        "UPDATE jobs SET state = ?1,
            queued_at = COALESCE(?2, queued_at),
            started_at = COALESCE(started_at, ?3),
            finished_at = COALESCE(?4, finished_at),
            error_code = CASE WHEN ?5 THEN ?6 ELSE error_code END,
            error_message = CASE WHEN ?5 THEN ?7 ELSE error_message END,
            cancel_requested = CASE WHEN ?1 = 'QUEUED' THEN 0 ELSE cancel_requested END
         WHERE id = ?8 AND state = ?9",
    )
    .bind(t.to.as_str())
    .bind(queued_at)
    .bind(started_at)
    .bind(finished_at)
    .bind(overwrite_error)
    .bind(code)
    .bind(message)
    .bind(t.job_id.to_string())
    .bind(t.from.as_str())
    .execute(&mut *conn)
    .await?;
    if res.rows_affected() == 0 {
        let current = fetch_job(conn, t.job_id).await?;
        return Err(DbError::StateConflict {
            expected: t.from,
            actual: current.state,
        });
    }
    let event = NewEvent {
        stage: t.to,
        kind: "stage.changed".to_string(),
        level: t.level,
        message: t.message.clone(),
    };
    append_in_tx(conn, t.job_id, &[event]).await?;
    fetch_job(conn, t.job_id).await
}

impl Db {
    /// Creates a job in `CREATED` and reserves its build number atomically.
    ///
    /// Returns `(job, true)` for a new job and `(job, false)` when the same
    /// `Idempotency-Key` + payload was already accepted.
    pub async fn create_job(&self, new: &NewJob) -> Result<(JobRecord, bool)> {
        self.create_job_for(new, None).await
    }

    /// [`Db::create_job`] for a rebuild from a stored config: the number is reserved for
    /// `bundle_id` (the config's), even if the project was re-registered with another one since.
    pub async fn create_retry_job(&self, new: &NewJob, bundle_id: &str) -> Result<(JobRecord, bool)> {
        self.create_job_for(new, Some(bundle_id)).await
    }

    /// The job `client` created with this `Idempotency-Key`, if any.
    pub async fn find_job_by_key(&self, client: ClientId, key: &str) -> Result<Option<JobRecord>> {
        let row = sqlx::query(concat!(
            "SELECT ",
            job_columns!(),
            " FROM jobs WHERE client_id = ?1 AND idempotency_key = ?2"
        ))
        .bind(client.to_string())
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(JobRecord::from_row).transpose()
    }

    /// Frees the `Idempotency-Key` of a job cancelled before it was ever queued.
    pub async fn release_idempotency_key(&self, id: JobId) -> Result<()> {
        // `:` plus the job id keeps the retired key unique.
        sqlx::query(
            "UPDATE jobs SET idempotency_key = idempotency_key || ':dead:' || id
             WHERE id = ?1 AND state = 'CANCELLED' AND queued_at IS NULL",
        )
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn create_job_for(&self, new: &NewJob, bundle: Option<&str>) -> Result<(JobRecord, bool)> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        let existing = sqlx::query(concat!(
            "SELECT ",
            job_columns!(),
            ", request_hash FROM jobs WHERE client_id = ?1 AND idempotency_key = ?2"
        ))
        .bind(new.client_id.to_string())
        .bind(&new.idempotency_key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = existing {
            let hash: String = row.try_get("request_hash")?;
            if hash != new.request_hash {
                return Err(DbError::conflict(
                    ErrorCode::IdempotencyKeyReuse,
                    "Idempotency-Key was already used with a different request",
                ));
            }
            return Ok((JobRecord::from_row(&row)?, false));
        }

        let bundle_id: String = sqlx::query_scalar("SELECT bundle_id FROM projects WHERE id = ?1")
            .bind(&new.project_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(DbError::NotFound("project"))?;
        let bundle_id = bundle.map_or(bundle_id, str::to_string);

        let platform = new.platform.as_str();
        let cap = number_cap(new.platform);
        // An `export-ios` job takes no number and leaves no reservation row (a failed export must not burn one).
        let number: Option<i64> = match new.build_number {
            _ if new.target == Target::ExportIos => None,
            Some(n) => {
                if i64::from(n) > cap {
                    return Err(DbError::conflict(
                        ErrorCode::BuildNumberTaken,
                        format!("build number {n} exceeds the maximum {cap} for {platform}"),
                    ));
                }
                // Play wants a unique versionCode per app whatever the version name, so on
                // Android the version does not scope a number.
                let taken: Option<i64> = sqlx::query_scalar(
                    "SELECT 1 FROM reservations WHERE team_id = ?1 AND bundle_id = ?2 AND platform = ?3
                     AND (?5 OR version = ?4) AND number = ?6",
                )
                .bind(LOCAL_TEAM)
                .bind(&bundle_id)
                .bind(platform)
                .bind(&new.version)
                .bind(new.platform == Platform::Android)
                .bind(i64::from(n))
                .fetch_optional(&mut *tx)
                .await?;
                if taken.is_some() {
                    return Err(DbError::conflict(
                        ErrorCode::BuildNumberTaken,
                        format!("build number {n} is already reserved for {bundle_id} {}", new.version),
                    ));
                }
                Some(i64::from(n))
            }
            None => {
                // Monotonic per app across versions: max(observed, reserved) + 1.
                let max: i64 = sqlx::query_scalar(
                    "SELECT COALESCE(MAX(number), 0) FROM reservations
                     WHERE team_id = ?1 AND bundle_id = ?2 AND platform = ?3",
                )
                .bind(LOCAL_TEAM)
                .bind(&bundle_id)
                .bind(platform)
                .fetch_one(&mut *tx)
                .await?;
                let next = max.max(i64::from(new.build_floor)) + 1;
                if next > cap {
                    return Err(DbError::conflict(
                        ErrorCode::BuildNumberTaken,
                        "build number space exhausted",
                    ));
                }
                Some(next)
            }
        };

        let id = JobId::new();
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO jobs (id, project_id, client_id, state, version, build_number, target, config_json,
                               snapshot_hash, idempotency_key, request_hash, created_at)
             VALUES (?1, ?2, ?3, 'CREATED', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )
        .bind(id.to_string())
        .bind(&new.project_id)
        .bind(new.client_id.to_string())
        .bind(&new.version)
        .bind(number)
        .bind(new.target.as_str())
        .bind(&new.config_json)
        .bind(&new.snapshot_hash)
        .bind(&new.idempotency_key)
        .bind(&new.request_hash)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        if let Some(number) = number {
            sqlx::query(
                "INSERT INTO reservations (team_id, bundle_id, platform, version, number, job_id, created_at)
                 VALUES (?1, ?2, ?7, ?3, ?4, ?5, ?6)",
            )
            .bind(LOCAL_TEAM)
            .bind(&bundle_id)
            .bind(&new.version)
            .bind(number)
            .bind(id.to_string())
            .bind(&now)
            .bind(platform)
            .execute(&mut *tx)
            .await?;
        }
        append_in_tx(
            &mut tx,
            id,
            &[NewEvent {
                stage: JobState::Created,
                kind: "job.created".into(),
                level: LogLevel::Info,
                message: match number {
                    Some(number) => format!("Job created: {} {} ({number})", new.project_id, new.version),
                    None => format!("Job created: {} {} (export)", new.project_id, new.version),
                },
            }],
        )
        .await?;
        let job = fetch_job(&mut tx, id).await?;
        tx.commit().await?;
        self.notify_change();
        Ok((job, true))
    }

    pub async fn get_job(&self, id: JobId) -> Result<JobRecord> {
        let mut conn = self.pool.acquire().await?;
        fetch_job(&mut conn, id).await
    }

    pub async fn list_jobs(&self, filter: &JobFilter) -> Result<Vec<JobRecord>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            job_columns!(),
            " FROM jobs\n             WHERE (?1 IS NULL OR state = ?1)\nAND (?2 IS NULL OR project_id = ?2)\nAND (?3 IS NULL OR rowid < ?3)\nAND (?5 IS NULL OR project_id IN (SELECT project_id FROM project_access WHERE client_id = ?5))\nORDER BY rowid DESC LIMIT ?4"
        ))
        .bind(filter.state.map(JobState::as_str))
        .bind(&filter.project_id)
        .bind(filter.before_rowid)
        .bind(i64::from(filter.limit.max(1)))
        .bind(filter.visible_to.map(|c| c.to_string()))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(JobRecord::from_row).collect()
    }

    /// Applies one state transition (and its event) atomically.
    pub async fn transition(&self, t: &Transition) -> Result<JobRecord> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let job = transition_in_tx(&mut tx, t).await?;
        tx.commit().await?;
        self.notify_change();
        Ok(job)
    }

    /// `Created -> Receiving -> Queued` in one transaction. Idempotent for jobs
    /// that are already queued or further along.
    pub async fn commit_job(&self, id: JobId, snapshot_hash: Option<&str>) -> Result<JobRecord> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let job = fetch_job(&mut tx, id).await?;
        if job.state != JobState::Created {
            tx.commit().await?;
            self.notify_change();
            return if job.state == JobState::Cancelled {
                Err(DbError::conflict(ErrorCode::Conflict, "job was cancelled"))
            } else {
                Ok(job)
            };
        }
        if let Some(hash) = snapshot_hash {
            sqlx::query("UPDATE jobs SET snapshot_hash = ?1 WHERE id = ?2")
                .bind(hash)
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?;
        }
        transition_in_tx(
            &mut tx,
            &Transition::new(id, JobState::Created, JobState::Receiving, "Receiving source"),
        )
        .await?;
        let job = transition_in_tx(
            &mut tx,
            &Transition::new(id, JobState::Receiving, JobState::Queued, "Queued"),
        )
        .await?;
        tx.commit().await?;
        self.notify_change();
        Ok(job)
    }

    /// Atomically claims the oldest queued job for the (single) compile slot.
    ///
    /// Returns `None` when nothing is queued or a job already holds the slot.
    pub async fn claim_next_job(&self) -> Result<Option<JobRecord>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let busy: Option<i64> = sqlx::query_scalar("SELECT 1 FROM jobs WHERE compile_slot = 1 LIMIT 1")
            .fetch_optional(&mut *tx)
            .await?;
        if busy.is_some() {
            return Ok(None);
        }
        let next: Option<String> =
            sqlx::query_scalar("SELECT id FROM jobs WHERE state = 'QUEUED' ORDER BY queued_at, rowid LIMIT 1")
                .fetch_optional(&mut *tx)
                .await?;
        let Some(id) = next else {
            return Ok(None);
        };
        let id: JobId = id.parse().map_err(|e| DbError::Corrupt(format!("job id: {e}")))?;
        let job = transition_in_tx(
            &mut tx,
            &Transition::new(id, JobState::Queued, JobState::Preflight, "Job claimed by worker"),
        )
        .await?;
        tx.commit().await?;
        self.notify_change();
        Ok(Some(job))
    }

    /// Requests cancellation. Idle jobs are cancelled immediately; jobs holding
    /// the compile slot get a persisted flag the orchestrator acts on.
    pub async fn request_cancel(&self, id: JobId) -> Result<(JobRecord, CancelOutcome)> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let job = fetch_job(&mut tx, id).await?;
        let result = if job.state == JobState::Cancelled {
            (job, CancelOutcome::AlreadyCancelled)
        } else if job.state.is_idle_cancellable() {
            let updated = transition_in_tx(
                &mut tx,
                &Transition::new(id, job.state, JobState::Cancelled, "Cancelled by request")
                    .with_error(ErrorCode::Cancelled.as_str(), "Cancelled by request")
                    .level(LogLevel::Warn),
            )
            .await?;
            (updated, CancelOutcome::Cancelled)
        } else if job.state.holds_compile_slot() {
            if !job.cancel_requested {
                sqlx::query("UPDATE jobs SET cancel_requested = 1 WHERE id = ?1")
                    .bind(id.to_string())
                    .execute(&mut *tx)
                    .await?;
                append_in_tx(
                    &mut tx,
                    id,
                    &[NewEvent {
                        stage: job.state,
                        kind: "cancel.requested".into(),
                        level: LogLevel::Warn,
                        message: "Cancellation requested".into(),
                    }],
                )
                .await?;
            }
            (fetch_job(&mut tx, id).await?, CancelOutcome::Requested)
        } else {
            return Err(DbError::conflict(
                ErrorCode::Conflict,
                format!("job in state {} cannot be cancelled", job.state),
            ));
        };
        tx.commit().await?;
        self.notify_change();
        Ok(result)
    }

    /// Explicit retry: `Interrupted -> Queued` keeping the same build number.
    pub async fn requeue_interrupted(&self, id: JobId) -> Result<JobRecord> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let job = fetch_job(&mut tx, id).await?;
        if job.state != JobState::Interrupted {
            return Err(DbError::conflict(
                ErrorCode::Conflict,
                format!("only interrupted jobs can be retried in place; job is {}", job.state),
            ));
        }
        let updated = transition_in_tx(
            &mut tx,
            &Transition::new(
                id,
                JobState::Interrupted,
                JobState::Queued,
                "Re-queued by explicit retry",
            ),
        )
        .await?;
        tx.commit().await?;
        self.notify_change();
        Ok(updated)
    }

    /// Explicit operator retry of a finished TestFlight job's upload:
    /// `Failed`/`Cancelled -> UploadUncertain`, so Apple is asked before anything is sent.
    /// This is the only way out of those states; the state machine keeps them terminal.
    /// Of concurrent callers exactly one succeeds.
    pub async fn reopen_for_upload(&self, id: JobId) -> Result<JobRecord> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let res = sqlx::query(
            "UPDATE jobs SET state = 'UPLOAD_UNCERTAIN', finished_at = NULL, error_code = NULL,
                error_message = NULL, cancel_requested = 0
             WHERE id = ?1 AND state IN ('FAILED','CANCELLED') AND target = 'testflight'",
        )
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() == 0 {
            let job = fetch_job(&mut tx, id).await?;
            return Err(DbError::conflict(
                ErrorCode::Conflict,
                format!(
                    "only a failed or cancelled testflight job can retry its upload; job is {} ({})",
                    job.state,
                    job.target.as_str()
                ),
            ));
        }
        append_in_tx(
            &mut tx,
            id,
            &[NewEvent {
                stage: JobState::UploadUncertain,
                kind: "stage.changed".into(),
                level: LogLevel::Info,
                message: "Upload retry requested; checking Apple first".into(),
            }],
        )
        .await?;
        let job = fetch_job(&mut tx, id).await?;
        tx.commit().await?;
        self.notify_change();
        Ok(job)
    }

    /// Crash recovery, run once at agent start-up: local active stages become
    /// `Interrupted` (or `Cancelled` if cancellation was pending); an upload in
    /// flight becomes `UploadUncertain` so it is reconciled before re-uploading.
    pub async fn recover_interrupted(&self) -> Result<Vec<(JobId, JobState)>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let rows = sqlx::query(
            "SELECT id, state, cancel_requested FROM jobs
             WHERE state IN ('PREFLIGHT','PREPARING','BUILDING','PACKAGING','ARTIFACTS_READY','UPLOADING')
             ORDER BY rowid",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut out = Vec::new();
        for row in rows {
            let id: JobId = row
                .try_get::<String, _>("id")?
                .parse()
                .map_err(|e| DbError::Corrupt(format!("job id: {e}")))?;
            let state: JobState = row
                .try_get::<String, _>("state")?
                .parse()
                .map_err(|e: String| DbError::Corrupt(e))?;
            let cancel = row.try_get::<i64, _>("cancel_requested")? != 0;
            let t = if state == JobState::Uploading {
                Transition::new(
                    id,
                    state,
                    JobState::UploadUncertain,
                    "Agent restarted during upload; will reconcile",
                )
                .level(LogLevel::Warn)
            } else if cancel {
                Transition::new(id, state, JobState::Cancelled, "Cancelled (agent restarted)")
                    .with_error(ErrorCode::Cancelled.as_str(), "Cancelled by request")
                    .level(LogLevel::Warn)
            } else {
                Transition::new(
                    id,
                    state,
                    JobState::Interrupted,
                    "Agent restarted while the job was running",
                )
                .with_error(
                    ErrorCode::Interrupted.as_str(),
                    "Agent restarted while the job was running; retry to re-queue it",
                )
                .level(LogLevel::Warn)
            };
            let to = t.to;
            transition_in_tx(&mut tx, &t).await?;
            out.push((id, to));
        }
        tx.commit().await?;
        self.notify_change();
        Ok(out)
    }

    /// Jobs that were created but never committed, older than `before` (RFC 3339, fixed width).
    pub async fn list_stale_created(&self, before: &str, limit: u32) -> Result<Vec<JobId>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM jobs WHERE state = 'CREATED' AND created_at < ?1 ORDER BY created_at LIMIT ?2",
        )
        .bind(before)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        ids.iter()
            .map(|i| i.parse().map_err(|e| DbError::Corrupt(format!("job id: {e}"))))
            .collect()
    }

    pub async fn queue_counts(&self) -> Result<QueueCounts> {
        let row = sqlx::query(
            "SELECT
               COALESCE(SUM(state = 'QUEUED'), 0) AS queued,
               COALESCE(SUM(compile_slot IS NOT NULL), 0) AS active
             FROM jobs",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(QueueCounts {
            queued: u64::try_from(row.try_get::<i64, _>("queued")?).unwrap_or(0),
            active: u64::try_from(row.try_get::<i64, _>("active")?).unwrap_or(0),
        })
    }
}
