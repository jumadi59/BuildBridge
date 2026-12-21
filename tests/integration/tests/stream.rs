#![allow(clippy::unwrap_used, clippy::expect_used)]
//! WebSocket log streaming and its polling fallback.

use jbb_client::ApiClient;
use jbb_core::{JobState, Target};
use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML, TlsFixture};
use jbb_protocol::{CreateJobRequest, EventView};
use serde_json::json;
use std::time::Duration;

fn req(opts: serde_json::Value) -> CreateJobRequest {
    CreateJobRequest {
        project_id: "native-fixture".into(),
        target: Target::Build,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(opts),
    }
}

async fn start_job(c: &ApiClient, key: &str, opts: serde_json::Value) -> jbb_core::JobId {
    c.register_project(MANIFEST_YAML).await.unwrap();
    let (job, _) = c.create_job(key, &req(opts)).await.unwrap();
    c.commit_job(job.id, None).await.unwrap();
    job.id
}

fn assert_gapless(events: &[EventView], first: u64) {
    for (i, e) in events.iter().enumerate() {
        assert_eq!(e.seq, first + i as u64, "gap or duplicate at index {i}");
    }
}

#[tokio::test]
async fn live_stream_delivers_every_event_in_order_and_ends() {
    let h = Harness::start().await;
    let api = ApiFixture::start(&h).await;
    let c = &api.client;
    // Slow enough that the stream is live while the job runs.
    let id = start_job(c, "s-1", json!({"lines": 60, "line_delay_ms": 5})).await;

    let mut got = Vec::new();
    let job = c
        .follow_stream(id, 0, Duration::from_millis(500), |e| got.push(e.clone()))
        .await
        .unwrap();
    assert_eq!(job.state, JobState::Completed);
    assert_gapless(&got, 1);
    let stored = h.events(id).await;
    assert_eq!(got.len(), stored.len());
    assert_eq!(got.last().unwrap().message, stored.last().unwrap().message);
}

#[tokio::test]
async fn stream_resumes_after_a_sequence_and_finished_jobs_end_immediately() {
    let h = Harness::start().await;
    let api = ApiFixture::start(&h).await;
    let c = &api.client;
    let id = start_job(c, "s-2", json!({"lines": 30})).await;
    h.wait_terminal(id).await;

    let mut all = Vec::new();
    c.follow_stream(id, 0, Duration::from_millis(500), |e| all.push(e.seq))
        .await
        .unwrap();
    let mut tail = Vec::new();
    let started = std::time::Instant::now();
    c.follow_stream(id, 10, Duration::from_millis(500), |e| tail.push(e.seq))
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(tail, all.iter().copied().filter(|s| *s > 10).collect::<Vec<_>>());
}

#[tokio::test]
async fn stream_works_over_tls_with_the_pinned_ca() {
    let h = Harness::start().await;
    let tls = TlsFixture::start(&h).await;
    let token = h.db.create_client("ws").await.unwrap().1;
    let c = ApiClient::with_ca(&tls.url, &token, Some(&tls.material.ca_pem)).unwrap();
    let id = start_job(&c, "s-3", json!({"lines": 20, "line_delay_ms": 5})).await;
    let mut got = Vec::new();
    let job = c
        .follow_stream(id, 0, Duration::from_millis(500), |e| got.push(e.clone()))
        .await
        .unwrap();
    assert_eq!(job.state, JobState::Completed);
    assert_gapless(&got, 1);
}

#[tokio::test]
async fn falls_back_to_polling_when_streaming_is_unavailable() {
    let h = Harness::start().await;
    let api = ApiFixture::start_with(&h, |s| s.with_max_log_streams(0)).await;
    let c = &api.client;
    let id = start_job(c, "s-4", json!({"lines": 25, "line_delay_ms": 5})).await;
    let mut got = Vec::new();
    let job = c
        .follow_stream(id, 0, Duration::from_millis(100), |e| got.push(e.clone()))
        .await
        .unwrap();
    assert_eq!(job.state, JobState::Completed);
    assert_gapless(&got, 1);
}

#[tokio::test]
async fn stream_requires_auth_and_a_known_job() {
    let h = Harness::start().await;
    let api = ApiFixture::start(&h).await;
    let id = start_job(&api.client, "s-5", json!({})).await;
    let bad = ApiClient::new(&api.url, &format!("jbb_{}", "0".repeat(64))).unwrap();
    let err = bad
        .follow_stream(id, 0, Duration::from_millis(50), |_| {})
        .await
        .unwrap_err();
    assert!(err.is_auth(), "{err:?}");
    let missing = jbb_core::JobId::new();
    let err = api
        .client
        .follow_stream(missing, 0, Duration::from_millis(50), |_| {})
        .await
        .unwrap_err();
    assert_eq!(err.api_code(), Some("not_found"), "{err:?}");
}

#[tokio::test]
async fn server_shutdown_closes_open_streams() {
    let h = Harness::start().await;
    let api = ApiFixture::start(&h).await;
    let id = start_job(&api.client, "s-6", json!({"hold_ms": 120_000})).await;
    h.wait_state(id, JobState::Building).await;

    let client = api.client.clone();
    let follower = tokio::spawn(async move { client.follow_stream(id, 0, Duration::from_millis(100), |_| {}).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    api.stop_server();
    // The stream closes; polling then finds the server gone, so the follower errors out promptly.
    let result = tokio::time::timeout(Duration::from_secs(20), follower)
        .await
        .expect("follower did not end")
        .unwrap();
    assert!(result.is_err());
    h.orch.cancel(id).await.unwrap();
}

#[tokio::test]
async fn slow_consumer_gets_everything_without_the_server_buffering() {
    let h = Harness::start().await;
    let api = ApiFixture::start(&h).await;
    let id = start_job(&api.client, "s-7", json!({"lines": 3000, "line_bytes": 100})).await;
    h.wait_terminal(id).await;
    let mut n = 0u64;
    let job = api
        .client
        .follow_stream(id, 0, Duration::from_millis(100), |e| {
            n += 1;
            if n.is_multiple_of(500) {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(e.seq, n);
        })
        .await
        .unwrap();
    assert_eq!(job.state, JobState::Completed);
    assert!(n >= 3000);
}
