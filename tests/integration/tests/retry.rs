#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `POST /jobs/{id}/retry` for failed and cancelled build jobs (TestFlight: see testflight.rs).

use jbb_client::ClientError;
use jbb_core::{JobId, JobState, Target};
use jbb_database::JobFilter;
use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML, default_cfg, registry_with_snapshot_mock};
use jbb_orchestrator::OrchestratorConfig;
use jbb_protocol::{CreateJobRequest, IDEMPOTENCY_HEADER, JobView, RetryStage};
use jbb_transfer::{PackOptions, pack_dir};
use serde_json::{Value, json};
use std::time::Duration;

async fn setup(cfg: OrchestratorConfig) -> (Harness, ApiFixture) {
    let h = Harness::start_with(cfg, registry_with_snapshot_mock()).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();
    (h, api)
}

/// Creates a job with an uploaded (not yet committed) snapshot.
async fn uploaded(api: &ApiFixture, key: &str, options: Value) -> JobId {
    let request = CreateJobRequest {
        project_id: "native-fixture".into(),
        target: Target::Build,
        version: Some("2.5".into()),
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(options),
    };
    let id = api.client.create_job(key, &request).await.unwrap().0.id;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("main.swift"), b"print(1)").unwrap();
    let archive = dir.path().join("s.tar.zst");
    let r = pack_dir(&src, &archive, &PackOptions::default()).unwrap();
    api.client
        .upload_snapshot(id, &archive, &r.sha256, r.compressed_bytes)
        .await
        .unwrap();
    id
}

async fn failed_job(h: &Harness, api: &ApiFixture, key: &str) -> JobId {
    let id = uploaded(api, key, json!({"fail_at": "build"})).await;
    api.client.commit_job(id, None).await.unwrap();
    assert_eq!(h.wait_terminal(id).await.state, JobState::Failed);
    id
}

async fn job_count(h: &Harness) -> usize {
    let filter = JobFilter {
        limit: 100,
        ..JobFilter::default()
    };
    h.db.list_jobs(&filter).await.unwrap().len()
}

fn assert_conflict(result: Result<JobView, ClientError>, needle: &str) {
    let err = result.unwrap_err();
    assert_eq!(err.api_code(), Some("conflict"), "{err}");
    assert!(err.to_string().contains(needle), "{err}");
}

#[tokio::test]
async fn a_failed_job_is_rebuilt_as_one_new_job_however_often_it_is_asked() {
    let (h, api) = setup(default_cfg()).await;
    let id = failed_job(&h, &api, "r-1").await;
    let source = h.db.get_job(id).await.unwrap();

    let (a, b) = tokio::join!(
        api.client.retry(id, None),
        api.client.retry(id, Some(RetryStage::Build))
    );
    let new = a.unwrap();
    assert_eq!(b.unwrap().id, new.id);
    assert_ne!(new.id, id);
    let new = h.wait_terminal(new.id).await;
    assert_eq!(new.version, "2.5");
    assert_eq!(new.build_number, source.build_number.map(|n| n + 1));
    assert_eq!(new.config_json, source.config_json);
    assert_eq!(new.snapshot_hash, source.snapshot_hash);
    assert!(
        h.events(new.id).await.iter().any(|e| e.message == "snapshot-files: 1"),
        "built from the stored snapshot"
    );
    assert_eq!(api.client.retry(id, None).await.unwrap().id, new.id);
    assert_eq!(job_count(&h).await, 2);
    assert_eq!(h.db.get_job(id).await.unwrap().state, JobState::Failed);

    // Another key is a deliberate second rebuild.
    let url = format!("{}/api/v1/jobs/{id}/retry", api.url);
    let post = |key: &'static str| {
        api.raw()
            .post(&url)
            .bearer_auth(&api.token)
            .header(IDEMPOTENCY_HEADER, key)
            .send()
    };
    assert_eq!(post("second").await.unwrap().status(), 201);
    assert_eq!(post("second").await.unwrap().status(), 200);
    assert_eq!(job_count(&h).await, 3);
}

#[tokio::test]
async fn a_retry_cut_off_before_queueing_is_finished_by_repeating_it() {
    let (h, api) = setup(default_cfg()).await;
    let id = failed_job(&h, &api, "r-2").await;
    let source = h.db.get_job(id).await.unwrap();
    let left =
        h.db.create_retry_job(
            &jbb_database::NewJob {
                project_id: source.project_id.clone(),
                client_id: api.client_id,
                target: source.target,
                platform: jbb_core::Platform::Ios,
                version: source.version.clone(),
                build_number: None,
                build_floor: 0,
                config_json: source.config_json.clone(),
                snapshot_hash: source.snapshot_hash.clone(),
                idempotency_key: format!("retry:{id}:default"),
                request_hash: format!("retry:{id}"),
            },
            "com.example.fixture",
        )
        .await
        .unwrap()
        .0;
    assert_eq!(left.state, JobState::Created);
    assert_eq!(api.client.retry(id, None).await.unwrap().id, left.id);
    let done = h.wait_terminal(left.id).await;
    assert!(h.events(done.id).await.iter().any(|e| e.message == "snapshot-files: 1"));
}

#[tokio::test]
async fn a_rebuild_abandoned_before_it_was_queued_does_not_block_later_retries() {
    let (h, api) = setup(default_cfg()).await;
    let id = failed_job(&h, &api, "r-9").await;
    let source = h.db.get_job(id).await.unwrap();
    let dead =
        h.db.create_retry_job(
            &jbb_database::NewJob {
                project_id: source.project_id.clone(),
                client_id: api.client_id,
                target: source.target,
                platform: jbb_core::Platform::Ios,
                version: source.version.clone(),
                build_number: None,
                build_floor: 0,
                config_json: source.config_json.clone(),
                snapshot_hash: source.snapshot_hash.clone(),
                idempotency_key: format!("retry:{id}:default"),
                request_hash: format!("retry:{id}"),
            },
            "com.example.fixture",
        )
        .await
        .unwrap()
        .0;
    h.orch.cancel(dead.id).await.unwrap(); // what the janitor does after created_ttl

    let new = api.client.retry(id, None).await.unwrap();
    assert_ne!(new.id, dead.id);
    assert_eq!(h.wait_terminal(new.id).await.state, JobState::Failed);
    assert!(h.events(new.id).await.iter().any(|e| e.message == "snapshot-files: 1"));
    assert_eq!(api.client.retry(id, None).await.unwrap().id, new.id);
}

#[tokio::test]
async fn snapshots_of_failed_jobs_last_for_the_ttl() {
    let (h, api) = setup(default_cfg()).await;
    let id = failed_job(&h, &api, "r-3").await;
    assert_eq!(h.orch.expire_snapshots().await + h.orch.sweep_incoming().await, 0);
    assert!(h.root.snapshot_path(id).exists());

    let mut cfg = default_cfg();
    cfg.failed_snapshot_ttl = Duration::ZERO;
    let (h, api) = setup(cfg).await;
    let id = failed_job(&h, &api, "r-4").await;
    h.orch.expire_snapshots().await; // the janitor may have been first
    assert!(!h.root.snapshot_path(id).exists());
    assert!(h.db.get_snapshot(id).await.unwrap().is_none());
    assert_conflict(api.client.retry(id, None).await, "run `jbb build` again");
    assert_eq!(job_count(&h).await, 1, "nothing was reserved");
}

#[tokio::test]
async fn a_cancelled_job_keeps_its_snapshot_only_if_it_was_queued() {
    let (h, api) = setup(default_cfg()).await;
    let never = uploaded(&api, "r-5", json!({})).await;
    api.client.cancel(never).await.unwrap();
    assert_conflict(api.client.retry(never, None).await, "run `jbb build` again");

    let id = uploaded(&api, "r-6", json!({"hold_ms": 120_000})).await;
    api.client.commit_job(id, None).await.unwrap();
    h.wait_state(id, JobState::Building).await;
    api.client.cancel(id).await.unwrap();
    h.wait_state(id, JobState::Cancelled).await;
    let new = api.client.retry(id, None).await.unwrap();
    h.wait_state(new.id, JobState::Building).await;
    api.client.cancel(new.id).await.unwrap();
    h.wait_terminal(new.id).await;
}

#[tokio::test]
async fn only_finished_unsuccessful_jobs_and_fitting_stages_are_accepted() {
    let (h, api) = setup(default_cfg()).await;
    let failed = failed_job(&h, &api, "r-7").await;
    assert_conflict(api.client.retry(failed, Some(RetryStage::Upload)).await, "testflight");

    let done = uploaded(&api, "r-8", json!({})).await;
    assert_conflict(api.client.retry(done, None).await, "CREATED");
    api.client.commit_job(done, None).await.unwrap();
    h.wait_state(done, JobState::Completed).await;
    assert_conflict(api.client.retry(done, None).await, "COMPLETED");
    assert!(!h.root.snapshot_path(done).exists());
}

#[tokio::test]
async fn a_rebuild_on_a_worker_that_dropped_the_platform_answers_unsupported_platform() {
    use jbb_core::Platform;
    use jbb_integration_tests::registry_with_mock_platforms;
    let (mut h, api) = setup(default_cfg()).await;
    let id = failed_job(&h, &api, "r-plat").await;
    drop(api);
    h.stop().await;
    let h2 = Harness::start_in(
        h.dir.clone(),
        default_cfg(),
        registry_with_mock_platforms(&[Platform::Android]),
    )
    .await;
    let api = ApiFixture::start(&h2).await;
    h2.db.grant_access(api.client_id, "native-fixture").await.unwrap();
    let err = api.client.retry(id, None).await.unwrap_err();
    assert_eq!(err.api_code(), Some("unsupported_platform"), "{err}");
}
