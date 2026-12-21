use super::*;
use jbb_core::{ClientId, ErrorCode, JobId, JobState, LogLevel, Target};
use std::collections::HashSet;
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    path: std::path::PathBuf,
    db: Db,
    client: ClientId,
}

async fn setup() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db").join("jbb.sqlite3");
    let db = Db::open(&path).await.unwrap();
    let (client, _token) = db.create_client("tester").await.unwrap();
    db.upsert_project(&NewProject {
        id: "app".into(),
        name: "App".into(),
        framework: "native-ios".into(),
        bundle_id: "com.example.app".into(),
        manifest_json: "{}".into(),
        profile_ref: "local".into(),
    })
    .await
    .unwrap();
    Fixture {
        _dir: dir,
        path,
        db,
        client: client.id,
    }
}

fn new_job(fx: &Fixture, key: &str, number: Option<u32>) -> NewJob {
    NewJob {
        build_floor: 0,
        project_id: "app".into(),
        client_id: fx.client,
        target: Target::Build,
        platform: jbb_core::Platform::Ios,
        version: "1.0.0".into(),
        build_number: number,
        config_json: "{}".into(),
        snapshot_hash: None,
        idempotency_key: key.into(),
        request_hash: format!("hash-{key}"),
    }
}

async fn queued_job(fx: &Fixture, key: &str) -> JobRecord {
    let (job, _) = fx.db.create_job(&new_job(fx, key, None)).await.unwrap();
    fx.db.commit_job(job.id, None).await.unwrap()
}

async fn step(db: &Db, id: JobId, from: JobState, to: JobState) -> JobRecord {
    db.transition(&Transition::new(id, from, to, format!("{from} -> {to}")))
        .await
        .unwrap()
}

#[tokio::test]
async fn export_ios_target_round_trips_through_the_job_row() {
    let fx = setup().await;
    let mut new = new_job(&fx, "export", None);
    new.target = Target::ExportIos;
    let (job, _) = fx.db.create_job(&new).await.unwrap();
    assert_eq!(job.target, Target::ExportIos);
    let again = fx.db.get_job(job.id).await.unwrap();
    assert_eq!(again.target, Target::ExportIos);
}

async fn reservation_count(db: &Db) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM reservations")
        .fetch_one(db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn export_ios_jobs_store_no_number_and_reserve_nothing() {
    let fx = setup().await;
    for i in 0..3 {
        let mut new = new_job(&fx, &format!("export-{i}"), None);
        new.target = Target::ExportIos;
        let (job, created) = fx.db.create_job(&new).await.unwrap();
        assert!(created);
        assert_eq!(job.build_number, None);
        // The idempotent replay still answers.
        let (again, created) = fx.db.create_job(&new).await.unwrap();
        assert!(!created);
        assert_eq!(again.id, job.id);
    }
    assert_eq!(reservation_count(&fx.db).await, 0);
    // A build job after the exports gets the first number, a fixed number is not "taken" by them.
    let (b, _) = fx.db.create_job(&new_job(&fx, "build", None)).await.unwrap();
    assert_eq!(b.build_number, Some(1));
    assert_eq!(reservation_count(&fx.db).await, 1);
    let mut again = new_job(&fx, "export-fixed", Some(1));
    again.target = Target::ExportIos;
    let (e, _) = fx.db.create_job(&again).await.unwrap();
    assert_eq!(e.build_number, None, "an export ignores a number it is handed");
    assert_eq!(reservation_count(&fx.db).await, 1);
}

#[tokio::test]
async fn migrations_apply_and_reopen_is_idempotent() {
    let fx = setup().await;
    fx.db.close().await;
    let again = Db::open(&fx.path).await.unwrap();
    assert_eq!(again.list_projects().await.unwrap().len(), 1);
    // No backup is made when nothing is pending.
    let dir = fx.path.parent().unwrap();
    let backups = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".bak-"))
        .count();
    assert_eq!(backups, 0);
}

#[tokio::test]
async fn client_tokens_authenticate_and_revoke() {
    let fx = setup().await;
    let (rec, token) = fx.db.create_client("laptop").await.unwrap();
    let who = fx.db.authenticate(&token).await.unwrap().expect("valid token");
    assert_eq!(who.id, rec.id);

    // Tokens are never stored in plaintext.
    let stored: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM clients")
        .fetch_all(fx.db.pool())
        .await
        .unwrap();
    assert!(stored.iter().all(|h| !h.contains(&token)));

    assert!(
        fx.db
            .authenticate("jbb_unknown0000000000000000")
            .await
            .unwrap()
            .is_none()
    );
    assert!(fx.db.authenticate("garbage").await.unwrap().is_none());

    assert!(fx.db.revoke_client(rec.id).await.unwrap());
    assert!(
        fx.db.authenticate(&token).await.unwrap().is_none(),
        "revoked token must be rejected"
    );
    assert!(!fx.db.revoke_client(rec.id).await.unwrap(), "second revoke is a no-op");
    assert_eq!(fx.db.audit_count("client.revoke").await.unwrap(), 2);
}

#[tokio::test]
async fn create_job_is_idempotent_and_detects_key_reuse() {
    let fx = setup().await;
    let (a, created) = fx.db.create_job(&new_job(&fx, "k1", None)).await.unwrap();
    assert!(created);
    let (b, created) = fx.db.create_job(&new_job(&fx, "k1", None)).await.unwrap();
    assert!(!created);
    assert_eq!(a.id, b.id);
    assert_eq!(a.build_number, b.build_number);

    let mut other = new_job(&fx, "k1", None);
    other.request_hash = "different".into();
    match fx.db.create_job(&other).await {
        Err(DbError::Conflict { code, .. }) => assert_eq!(code, ErrorCode::IdempotencyKeyReuse),
        other => panic!("expected key reuse conflict, got {other:?}"),
    }
}

#[tokio::test]
async fn create_job_for_unknown_project_fails() {
    let fx = setup().await;
    let mut j = new_job(&fx, "k", None);
    j.project_id = "missing".into();
    assert!(matches!(fx.db.create_job(&j).await, Err(DbError::NotFound("project"))));
}

#[tokio::test]
async fn auto_build_numbers_are_monotonic_and_never_reused() {
    let fx = setup().await;
    let (a, _) = fx.db.create_job(&new_job(&fx, "a", None)).await.unwrap();
    let (b, _) = fx.db.create_job(&new_job(&fx, "b", None)).await.unwrap();
    assert_eq!((a.build_number, b.build_number), (Some(1), Some(2)));

    // A fixed higher number moves the auto sequence past it.
    let (c, _) = fx.db.create_job(&new_job(&fx, "c", Some(10))).await.unwrap();
    assert_eq!(c.build_number, Some(10));
    let (d, _) = fx.db.create_job(&new_job(&fx, "d", None)).await.unwrap();
    assert_eq!(d.build_number, Some(11));

    // Even a cancelled job keeps its number consumed.
    fx.db.request_cancel(d.id).await.unwrap();
    let (e, _) = fx.db.create_job(&new_job(&fx, "e", None)).await.unwrap();
    assert_eq!(e.build_number, Some(12));
}

#[tokio::test]
async fn fixed_build_number_collision_is_rejected() {
    let fx = setup().await;
    fx.db.create_job(&new_job(&fx, "a", Some(5))).await.unwrap();
    match fx.db.create_job(&new_job(&fx, "b", Some(5))).await {
        Err(DbError::Conflict { code, .. }) => assert_eq!(code, ErrorCode::BuildNumberTaken),
        other => panic!("expected collision, got {other:?}"),
    }
    // Same number under a different version is a different scope.
    let mut other_version = new_job(&fx, "c", Some(5));
    other_version.version = "2.0.0".into();
    fx.db.create_job(&other_version).await.unwrap();
}

#[tokio::test]
async fn concurrent_creates_get_unique_build_numbers() {
    let fx = setup().await;
    let mut handles = Vec::new();
    for i in 0..24 {
        let db = fx.db.clone();
        let job = new_job(&fx, &format!("key-{i}"), None);
        handles.push(tokio::spawn(async move { db.create_job(&job).await.unwrap().0 }));
    }
    let mut numbers = HashSet::new();
    for h in handles {
        assert!(numbers.insert(h.await.unwrap().build_number.unwrap()));
    }
    assert_eq!(numbers.len(), 24);
    assert_eq!(*numbers.iter().max().unwrap(), 24);
}

#[tokio::test]
async fn happy_path_transitions_write_events() {
    let fx = setup().await;
    let job = queued_job(&fx, "k").await;
    assert_eq!(job.state, JobState::Queued);
    assert!(job.queued_at.is_some());
    let claimed = fx.db.claim_next_job().await.unwrap().expect("claimed");
    assert_eq!(claimed.id, job.id);
    assert_eq!(claimed.state, JobState::Preflight);
    assert!(claimed.started_at.is_some());

    let id = job.id;
    step(&fx.db, id, JobState::Preflight, JobState::Preparing).await;
    step(&fx.db, id, JobState::Preparing, JobState::Building).await;
    step(&fx.db, id, JobState::Building, JobState::Packaging).await;
    step(&fx.db, id, JobState::Packaging, JobState::ArtifactsReady).await;
    let done = step(&fx.db, id, JobState::ArtifactsReady, JobState::Completed).await;
    assert!(done.finished_at.is_some());

    let events = fx.db.list_events(id, 0, 100).await.unwrap();
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<_>>(), "gapless sequence");
    let stages: Vec<&str> = events.iter().map(|e| e.stage.as_str()).collect();
    assert_eq!(
        stages,
        [
            "CREATED",
            "RECEIVING",
            "QUEUED",
            "PREFLIGHT",
            "PREPARING",
            "BUILDING",
            "PACKAGING",
            "ARTIFACTS_READY",
            "COMPLETED"
        ]
    );
    assert_eq!(done.next_seq, events.len() as u64);
}

#[tokio::test]
async fn invalid_and_stale_transitions_are_rejected() {
    let fx = setup().await;
    let job = queued_job(&fx, "k").await;
    // Skipping stages is illegal.
    let err = fx
        .db
        .transition(&Transition::new(job.id, JobState::Queued, JobState::Building, "skip"))
        .await
        .unwrap_err();
    assert!(matches!(err, DbError::InvalidTransition { .. }));
    // A stale `from` is detected.
    let err = fx
        .db
        .transition(&Transition::new(
            job.id,
            JobState::Created,
            JobState::Receiving,
            "stale",
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        DbError::StateConflict {
            actual: JobState::Queued,
            ..
        }
    ));
    // Nothing was written by the rejected attempts.
    assert_eq!(fx.db.get_job(job.id).await.unwrap().state, JobState::Queued);
}

#[tokio::test]
async fn only_one_job_holds_the_compile_slot() {
    let fx = setup().await;
    let a = queued_job(&fx, "a").await;
    let b = queued_job(&fx, "b").await;
    let first = fx.db.claim_next_job().await.unwrap().unwrap();
    assert_eq!(first.id, a.id, "FIFO");
    assert!(fx.db.claim_next_job().await.unwrap().is_none(), "slot is busy");
    assert_eq!(
        fx.db.queue_counts().await.unwrap(),
        QueueCounts { queued: 1, active: 1 }
    );

    step(&fx.db, a.id, JobState::Preflight, JobState::Failed).await;
    let second = fx.db.claim_next_job().await.unwrap().unwrap();
    assert_eq!(second.id, b.id);
}

#[tokio::test]
async fn compile_slot_is_enforced_by_the_schema() {
    let fx = setup().await;
    let a = queued_job(&fx, "a").await;
    let b = queued_job(&fx, "b").await;
    sqlx::query("UPDATE jobs SET state = 'BUILDING' WHERE id = ?1")
        .bind(a.id.to_string())
        .execute(fx.db.pool())
        .await
        .unwrap();
    let res = sqlx::query("UPDATE jobs SET state = 'BUILDING' WHERE id = ?1")
        .bind(b.id.to_string())
        .execute(fx.db.pool())
        .await;
    assert!(res.is_err(), "unique index must reject a second active compile");
}

#[tokio::test]
async fn concurrent_claims_never_double_book() {
    let fx = setup().await;
    for i in 0..6 {
        queued_job(&fx, &format!("j{i}")).await;
    }
    let mut handles = Vec::new();
    for _ in 0..12 {
        let db = fx.db.clone();
        handles.push(tokio::spawn(async move { db.claim_next_job().await }));
    }
    let mut won = 0;
    for h in handles {
        if let Ok(Some(_)) = h.await.unwrap() {
            won += 1;
        }
    }
    assert_eq!(won, 1, "exactly one claim may win");
    assert_eq!(fx.db.queue_counts().await.unwrap().active, 1);
}

#[tokio::test]
async fn cancel_outcomes() {
    let fx = setup().await;
    let (created, _) = fx.db.create_job(&new_job(&fx, "a", None)).await.unwrap();
    let (job, outcome) = fx.db.request_cancel(created.id).await.unwrap();
    assert_eq!((job.state, outcome), (JobState::Cancelled, CancelOutcome::Cancelled));
    assert!(job.finished_at.is_some());
    assert_eq!(job.error_code.as_deref(), Some("cancelled"));
    let (_, again) = fx.db.request_cancel(created.id).await.unwrap();
    assert_eq!(again, CancelOutcome::AlreadyCancelled);

    // Queued -> immediate.
    let q = queued_job(&fx, "b").await;
    assert_eq!(fx.db.request_cancel(q.id).await.unwrap().1, CancelOutcome::Cancelled);

    // Running -> flag only; repeated requests do not duplicate events.
    let r = queued_job(&fx, "c").await;
    fx.db.claim_next_job().await.unwrap().unwrap();
    step(&fx.db, r.id, JobState::Preflight, JobState::Preparing).await;
    let (running, outcome) = fx.db.request_cancel(r.id).await.unwrap();
    assert_eq!(outcome, CancelOutcome::Requested);
    assert!(running.cancel_requested);
    assert_eq!(running.state, JobState::Preparing);
    fx.db.request_cancel(r.id).await.unwrap();
    let events = fx.db.list_events(r.id, 0, 100).await.unwrap();
    assert_eq!(events.iter().filter(|e| e.kind == "cancel.requested").count(), 1);

    // Completed jobs cannot be cancelled.
    step(&fx.db, r.id, JobState::Preparing, JobState::Failed).await;
    assert!(matches!(
        fx.db.request_cancel(r.id).await,
        Err(DbError::Conflict { .. })
    ));
}

#[tokio::test]
async fn recovery_interrupts_active_jobs_and_keeps_queue() {
    let fx = setup().await;
    let running = queued_job(&fx, "run").await;
    let waiting = queued_job(&fx, "wait").await;
    let cancelling = queued_job(&fx, "cancel").await;
    fx.db.claim_next_job().await.unwrap().unwrap();
    step(&fx.db, running.id, JobState::Preflight, JobState::Preparing).await;
    step(&fx.db, running.id, JobState::Preparing, JobState::Building).await;

    // Simulate a restart: reopen the same file.
    fx.db.close().await;
    let db = Db::open(&fx.path).await.unwrap();
    let recovered = db.recover_interrupted().await.unwrap();
    assert_eq!(recovered, vec![(running.id, JobState::Interrupted)]);

    let r = db.get_job(running.id).await.unwrap();
    assert_eq!(r.state, JobState::Interrupted);
    assert_eq!(r.error_code.as_deref(), Some("interrupted"));
    assert_eq!(
        db.get_job(waiting.id).await.unwrap().state,
        JobState::Queued,
        "queue survives restart"
    );
    assert_eq!(db.get_job(cancelling.id).await.unwrap().state, JobState::Queued);
    assert_eq!(db.queue_counts().await.unwrap().active, 0);

    // Recovery is idempotent.
    assert!(db.recover_interrupted().await.unwrap().is_empty());

    // Explicit retry keeps the build number and clears the error.
    let retried = db.requeue_interrupted(running.id).await.unwrap();
    assert_eq!(retried.state, JobState::Queued);
    assert_eq!(retried.build_number, r.build_number);
    assert!(retried.error_code.is_none());
    assert!(matches!(
        db.requeue_interrupted(running.id).await,
        Err(DbError::Conflict { .. })
    ));
}

#[tokio::test]
async fn recovery_honours_pending_cancel_and_uploads() {
    let fx = setup().await;
    let a = queued_job(&fx, "a").await;
    fx.db.claim_next_job().await.unwrap().unwrap();
    fx.db.request_cancel(a.id).await.unwrap();
    assert_eq!(
        fx.db.recover_interrupted().await.unwrap(),
        vec![(a.id, JobState::Cancelled)]
    );

    // An upload in flight becomes UPLOAD_UNCERTAIN, never silently failed.
    let b = queued_job(&fx, "b").await;
    fx.db.claim_next_job().await.unwrap().unwrap();
    for (f, t) in [
        (JobState::Preflight, JobState::Preparing),
        (JobState::Preparing, JobState::Building),
        (JobState::Building, JobState::Packaging),
        (JobState::Packaging, JobState::ArtifactsReady),
        (JobState::ArtifactsReady, JobState::Uploading),
    ] {
        step(&fx.db, b.id, f, t).await;
    }
    assert_eq!(
        fx.db.recover_interrupted().await.unwrap(),
        vec![(b.id, JobState::UploadUncertain)]
    );
}

#[tokio::test]
async fn event_sequences_are_gapless_under_concurrency() {
    let fx = setup().await;
    let (job, _) = fx.db.create_job(&new_job(&fx, "k", None)).await.unwrap();
    let mut handles = Vec::new();
    for w in 0..8 {
        let db = fx.db.clone();
        let id = job.id;
        handles.push(tokio::spawn(async move {
            for i in 0..10 {
                let batch: Vec<NewEvent> = (0..5)
                    .map(|n| NewEvent::log(JobState::Created, LogLevel::Info, format!("w{w} i{i} n{n}")))
                    .collect();
                db.append_events(id, &batch).await.unwrap();
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let all = fx.db.list_events(job.id, 0, 10_000).await.unwrap();
    assert_eq!(all.len(), 1 + 8 * 10 * 5);
    for (i, e) in all.iter().enumerate() {
        assert_eq!(e.seq, i as u64 + 1);
    }
    // Replay after a given seq and limit.
    let page = fx.db.list_events(job.id, 100, 5).await.unwrap();
    assert_eq!(
        page.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![101, 102, 103, 104, 105]
    );
    assert!(fx.db.list_events(job.id, all.len() as u64, 5).await.unwrap().is_empty());
}

#[tokio::test]
async fn list_jobs_filters_and_paginates() {
    let fx = setup().await;
    let mut ids = Vec::new();
    for i in 0..5 {
        let (j, _) = fx.db.create_job(&new_job(&fx, &format!("k{i}"), None)).await.unwrap();
        ids.push(j.id);
    }
    fx.db.commit_job(ids[0], None).await.unwrap();

    let page1 = fx
        .db
        .list_jobs(&JobFilter {
            limit: 2,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        page1.iter().map(|j| j.id).collect::<Vec<_>>(),
        vec![ids[4], ids[3]],
        "newest first"
    );
    let page2 = fx
        .db
        .list_jobs(&JobFilter {
            limit: 2,
            before_rowid: Some(page1[1].rowid),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page2.iter().map(|j| j.id).collect::<Vec<_>>(), vec![ids[2], ids[1]]);

    let queued = fx
        .db
        .list_jobs(&JobFilter {
            state: Some(JobState::Queued),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].id, ids[0]);
}

#[tokio::test]
async fn artifacts_roundtrip() {
    let fx = setup().await;
    let (job, _) = fx.db.create_job(&new_job(&fx, "k", None)).await.unwrap();
    let rec = fx
        .db
        .add_artifact(&NewArtifact {
            job_id: job.id,
            kind: "ipa".into(),
            name: "app.ipa".into(),
            rel_path: format!("{}/app.ipa", job.id),
            sha256: "ab".repeat(32),
            size: 123,
        })
        .await
        .unwrap();
    assert_eq!(rec.backup_state, "pending");
    assert_eq!(fx.db.list_artifacts(job.id).await.unwrap(), vec![rec.clone()]);
    assert_eq!(fx.db.get_artifact(job.id, &rec.id).await.unwrap(), rec);
    assert!(matches!(
        fx.db.get_artifact(job.id, "missing").await,
        Err(DbError::NotFound("artifact"))
    ));
}

#[tokio::test]
async fn project_upsert_updates_in_place() {
    let fx = setup().await;
    let before = fx.db.get_project("app").await.unwrap();
    let after = fx
        .db
        .upsert_project(&NewProject {
            id: "app".into(),
            name: "Renamed".into(),
            framework: "native-ios".into(),
            bundle_id: "com.example.app".into(),
            manifest_json: "{\"v\":2}".into(),
            profile_ref: "local".into(),
        })
        .await
        .unwrap();
    assert_eq!(after.name, "Renamed");
    assert_eq!(after.created_at, before.created_at);
    assert_eq!(fx.db.list_projects().await.unwrap().len(), 1);
}

#[tokio::test]
async fn pre_migration_backup_is_a_consistent_openable_copy() {
    let fx = setup().await;
    queued_job(&fx, "k").await;
    let backup = backup_path(&fx.path);
    fx.db.vacuum_into(&backup).await.unwrap();
    assert!(backup.exists());
    assert!(backup.file_name().unwrap().to_string_lossy().contains(".bak-"));

    let restored = Db::open(&backup).await.unwrap();
    assert_eq!(restored.list_projects().await.unwrap().len(), 1);
    let jobs = restored
        .list_jobs(&JobFilter {
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].state, JobState::Queued);
    // Backing up onto an existing file is refused rather than overwriting it.
    assert!(fx.db.vacuum_into(&backup).await.is_err());
}

#[test]
fn migrations_are_embedded() {
    assert!(Db::migration_count() >= 1);
}

#[tokio::test]
async fn pairing_codes_are_single_use_expire_and_create_a_working_client() {
    let f = setup().await;
    let db = &f.db;
    let pc = db.create_pairing_code("laptop", 600).await.unwrap();
    assert!(db.redeem_pairing_code("WRONG-CODE").await.unwrap().is_none());
    let (client, token) = db
        .redeem_pairing_code(&pc.code.to_lowercase())
        .await
        .unwrap()
        .expect("redeem");
    assert_eq!(client.name, "laptop");
    assert_eq!(db.authenticate(&token).await.unwrap().unwrap().id, client.id);
    // Second use fails.
    assert!(db.redeem_pairing_code(&pc.code).await.unwrap().is_none());
    // A zero-TTL code is already expired.
    let expired = db.create_pairing_code("late", 0).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    assert!(db.redeem_pairing_code(&expired.code).await.unwrap().is_none());
}

fn profile(id: &str) -> SigningProfile {
    SigningProfile {
        id: id.into(),
        team_id: "TEAM1".into(),
        signing_mode: "automatic".into(),
        keychain_ref: None,
        api_key_id: "KEY1".into(),
        issuer_id: "ISSUER1".into(),
        api_key_ref: id.into(),
        beta_groups: [("internal".to_string(), "Internal Testers".to_string())].into(),
        created_at: "2026-01-01T00:00:00.000Z".into(),
        updated_at: "2026-01-01T00:00:00.000Z".into(),
    }
}

#[tokio::test]
async fn signing_profiles_store_references_only_and_round_trip() {
    let fx = setup().await;
    fx.db.upsert_signing_profile(&profile("local")).await.unwrap();
    let got = fx.db.get_signing_profile("local").await.unwrap();
    assert_eq!(
        got.beta_groups.get("internal").map(String::as_str),
        Some("Internal Testers")
    );
    assert_eq!(got.api_key_ref, "local");

    let mut changed = profile("local");
    changed.team_id = "TEAM2".into();
    fx.db.upsert_signing_profile(&changed).await.unwrap();
    fx.db.upsert_signing_profile(&profile("other")).await.unwrap();
    let all = fx.db.list_signing_profiles().await.unwrap();
    assert_eq!(
        all.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        ["local", "other"]
    );
    assert_eq!(all[0].team_id, "TEAM2");

    assert!(fx.db.delete_signing_profile("other").await.unwrap());
    assert!(!fx.db.delete_signing_profile("other").await.unwrap());
    assert!(matches!(
        fx.db.get_signing_profile("other").await,
        Err(DbError::NotFound(_))
    ));
}

#[tokio::test]
async fn deployments_track_apple_progress_and_attempts() {
    let fx = setup().await;
    let job = queued_job(&fx, "d1").await;
    assert!(fx.db.get_deployment(job.id).await.unwrap().is_none());
    let d = fx
        .db
        .ensure_deployment(job.id, "local", Some("internal"))
        .await
        .unwrap();
    assert_eq!((d.attempt, d.state.as_str()), (1, "upload"));
    // ensure is idempotent
    assert_eq!(
        fx.db
            .ensure_deployment(job.id, "other", None)
            .await
            .unwrap()
            .profile_ref,
        "local"
    );

    fx.db
        .update_deployment(job.id, "apple_processing", Some("app-1"), None, Some("waiting"))
        .await
        .unwrap();
    fx.db
        .update_deployment(job.id, "distributing", None, Some("bld-1"), None)
        .await
        .unwrap();
    let d = fx.db.get_deployment(job.id).await.unwrap().unwrap();
    assert_eq!(
        d.apple_app_id.as_deref(),
        Some("app-1"),
        "unset fields keep their value"
    );
    assert_eq!(d.apple_build_id.as_deref(), Some("bld-1"));
    assert!(d.last_checked_at.is_some());
    assert_eq!(fx.db.bump_deployment_attempt(job.id).await.unwrap(), 2);
}

#[tokio::test]
async fn build_floor_raises_the_automatic_build_number() {
    let fx = setup().await;
    let mut n = new_job(&fx, "f1", None);
    n.build_floor = 41;
    let (job, _) = fx.db.create_job(&n).await.unwrap();
    assert_eq!(job.build_number, Some(42));
    let (next, _) = fx.db.create_job(&new_job(&fx, "f2", None)).await.unwrap();
    assert_eq!(
        next.build_number,
        Some(43),
        "local reservations continue from the highest"
    );
}

#[tokio::test]
async fn deployment_states_clear_stale_errors_when_work_resumes() {
    let fx = setup().await;
    let job = queued_job(&fx, "e1").await;
    // Fast-forward through the build stages.
    let mut cur = JobState::Queued;
    for next in [
        JobState::Preflight,
        JobState::Preparing,
        JobState::Building,
        JobState::Packaging,
        JobState::ArtifactsReady,
        JobState::Uploading,
        JobState::AppleProcessing,
    ] {
        step(&fx.db, job.id, cur, next).await;
        cur = next;
    }
    let parked = fx
        .db
        .transition(
            &Transition::new(job.id, cur, JobState::NeedsAction, "needs a person")
                .with_error("needs_action", "answer the question"),
        )
        .await
        .unwrap();
    assert_eq!(parked.error_code.as_deref(), Some("needs_action"));
    let resumed = step(&fx.db, job.id, JobState::NeedsAction, JobState::AppleProcessing).await;
    assert_eq!(resumed.error_code, None);
    assert_eq!(resumed.error_message, None);
    let listed = fx
        .db
        .list_jobs_in_states(&["APPLE_PROCESSING", "NEEDS_ACTION"])
        .await
        .unwrap();
    assert_eq!(listed, vec![job.id]);
}

#[tokio::test]
async fn the_access_migration_backfills_from_jobs_and_registrations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jbb.sqlite3");
    // A database as the previous release left it.
    let db = Db::connect(&path, 1).await.unwrap();
    let before = MIGRATOR.iter().filter(|m| m.version < 6).cloned().collect();
    sqlx::migrate::Migrator::with_migrations(before)
        .run(&db.pool)
        .await
        .unwrap();
    for id in ["built", "registered", "untouched"] {
        db.upsert_project(&NewProject {
            id: id.into(),
            name: id.into(),
            framework: "native-ios".into(),
            bundle_id: format!("com.example.{id}"),
            manifest_json: "{}".into(),
            profile_ref: "local".into(),
        })
        .await
        .unwrap();
    }
    let builder = db.create_client("builder").await.unwrap().0.id;
    let registrar = db.create_client("registrar").await.unwrap().0.id;
    db.create_client("idle").await.unwrap();
    db.create_job(&NewJob {
        build_floor: 0,
        project_id: "built".into(),
        client_id: builder,
        target: Target::Build,
        platform: jbb_core::Platform::Ios,
        version: "1.0.0".into(),
        build_number: None,
        config_json: "{}".into(),
        snapshot_hash: None,
        idempotency_key: "k".into(),
        request_hash: "h".into(),
    })
    .await
    .unwrap();
    for (actor, project) in [(registrar, "registered"), (builder, "built")] {
        db.audit(&actor.to_string(), "project.register", Some(project), "ok")
            .await
            .unwrap();
    }
    db.close().await;

    let db = Db::open(&path).await.unwrap();
    let mut members: Vec<(String, ClientId)> = db
        .list_access()
        .await
        .unwrap()
        .into_iter()
        .map(|a| (a.project_id, a.client_id))
        .collect();
    members.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(members, [("built".into(), builder), ("registered".into(), registrar)]);
}

fn platform_job(fx: &Fixture, key: &str, platform: jbb_core::Platform, version: &str, number: Option<u32>) -> NewJob {
    let mut n = new_job(fx, key, number);
    n.platform = platform;
    n.version = version.into();
    n
}

#[tokio::test]
async fn ios_and_android_reserve_independently_for_the_same_bundle_and_version() {
    use jbb_core::Platform::{Android, Ios};
    let fx = setup().await;
    let (i, _) = fx
        .db
        .create_job(&platform_job(&fx, "i", Ios, "1.0.0", Some(7)))
        .await
        .unwrap();
    let (a, _) = fx
        .db
        .create_job(&platform_job(&fx, "a", Android, "1.0.0", Some(7)))
        .await
        .unwrap();
    assert_eq!((i.build_number, a.build_number), (Some(7), Some(7)));
    // Automatic numbering is max+1 per platform.
    let (i2, _) = fx
        .db
        .create_job(&platform_job(&fx, "i2", Ios, "1.0.0", None))
        .await
        .unwrap();
    let mut n = platform_job(&fx, "a2", Android, "1.0.0", None);
    n.build_floor = 100;
    let (a2, _) = fx.db.create_job(&n).await.unwrap();
    assert_eq!((i2.build_number, a2.build_number), (Some(8), Some(101)));
    let (i3, _) = fx
        .db
        .create_job(&platform_job(&fx, "i3", Ios, "1.0.0", None))
        .await
        .unwrap();
    assert_eq!(i3.build_number, Some(9), "an Android floor does not leak into iOS");
}

#[tokio::test]
async fn android_fixed_number_is_unique_across_versions_but_ios_is_not() {
    use jbb_core::Platform::{Android, Ios};
    let fx = setup().await;
    fx.db
        .create_job(&platform_job(&fx, "a1", Android, "1.0.0", Some(5)))
        .await
        .unwrap();
    let err = fx
        .db
        .create_job(&platform_job(&fx, "a2", Android, "2.0.0", Some(5)))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            DbError::Conflict {
                code: ErrorCode::BuildNumberTaken,
                ..
            }
        ),
        "{err:?}"
    );
    fx.db
        .create_job(&platform_job(&fx, "i1", Ios, "1.0.0", Some(5)))
        .await
        .unwrap();
    fx.db
        .create_job(&platform_job(&fx, "i2", Ios, "2.0.0", Some(5)))
        .await
        .expect("iOS numbers stay scoped by version");
}

#[tokio::test]
async fn android_numbers_are_capped_at_the_play_limit() {
    use jbb_core::Platform::Android;
    let fx = setup().await;
    let mut n = platform_job(&fx, "c1", Android, "1.0.0", None);
    n.build_floor = 2_100_000_000;
    assert!(fx.db.create_job(&n).await.is_err(), "floor at the cap leaves no number");
    let err = fx
        .db
        .create_job(&platform_job(&fx, "c2", Android, "1.0.0", Some(2_100_000_001)))
        .await
        .unwrap_err();
    assert!(matches!(err, DbError::Conflict { .. }), "{err:?}");
    let (ok, _) = fx
        .db
        .create_job(&platform_job(&fx, "c3", Android, "1.0.0", Some(2_100_000_000)))
        .await
        .unwrap();
    assert_eq!(ok.build_number, Some(2_100_000_000));
    assert!(
        fx.db
            .create_job(&platform_job(&fx, "c4", Android, "1.0.0", None))
            .await
            .is_err()
    );
}
