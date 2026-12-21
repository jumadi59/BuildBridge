#![allow(clippy::unwrap_used, clippy::expect_used)]
use jbb_client::{ApiClient, ClientError};
use jbb_core::{JobId, JobState, Target};
use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML};
use jbb_protocol::{CreateJobRequest, ErrorEnvelope, MAX_EVENTS_PER_PAGE};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::time::Duration;

fn request(opts: serde_json::Value) -> CreateJobRequest {
    CreateJobRequest {
        project_id: "native-fixture".into(),
        target: Target::Build,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(opts),
    }
}

async fn setup() -> (Harness, ApiFixture) {
    let h = Harness::start().await;
    let api = ApiFixture::start(&h).await;
    api.client
        .register_project(MANIFEST_YAML)
        .await
        .expect("register project");
    (h, api)
}

fn api_code(err: &ClientError) -> String {
    err.api_code().map(str::to_owned).unwrap_or_else(|| format!("{err:?}"))
}

#[tokio::test]
async fn end_to_end_build_with_streamed_events_and_verified_download() {
    let (_h, api) = setup().await;
    let c = &api.client;

    let (job, created) = c
        .create_job("e2e-1", &request(json!({"lines": 40, "artifact_bytes": 1_500_000})))
        .await
        .unwrap();
    assert!(created);
    assert_eq!(job.state, JobState::Created);
    assert_eq!(job.build_number, Some(1));

    // Idempotent replay returns the same job.
    let (again, created) = c
        .create_job("e2e-1", &request(json!({"lines": 40, "artifact_bytes": 1_500_000})))
        .await
        .unwrap();
    assert!(!created);
    assert_eq!(again.id, job.id);

    let queued = c.commit_job(job.id, None).await.unwrap();
    assert_eq!(queued.state, JobState::Queued);
    // Commit is idempotent too.
    c.commit_job(job.id, None).await.unwrap();

    let mut seen = Vec::new();
    let done = c
        .follow_events(job.id, 0, Duration::from_millis(30), |e| {
            seen.push((e.seq, e.stage.clone(), e.message.clone()))
        })
        .await
        .unwrap();
    assert_eq!(done.state, JobState::Completed, "{:?}", done.error_message);
    assert_eq!(done.last_event_seq as usize, seen.len());
    for (i, (seq, ..)) in seen.iter().enumerate() {
        assert_eq!(*seq, i as u64 + 1, "gapless, ordered, no duplicates");
    }
    assert!(
        seen.iter()
            .any(|(_, st, m)| st == "BUILDING" && m.starts_with("mock compile unit 40/40"))
    );
    assert_eq!(seen.last().unwrap().1, "COMPLETED", "final stage event is last");

    let list = c.artifacts(job.id).await.unwrap();
    assert_eq!(list.artifacts.len(), 1);
    let art = &list.artifacts[0];
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join(&art.name);
    c.download_artifact(art, &dest).await.unwrap();
    let bytes = std::fs::read(&dest).unwrap();
    assert_eq!(bytes.len() as u64, art.size);
    assert_eq!(hex::encode(Sha256::digest(&bytes)), art.sha256);
    assert!(!dir.path().join(format!("{}.part", art.name)).exists());
}

#[tokio::test]
async fn tampered_artifact_is_rejected_by_the_client() {
    let (h, api) = setup().await;
    let (job, _) = api
        .client
        .create_job("tamper", &request(json!({"artifact_bytes": 100_000})))
        .await
        .unwrap();
    api.client.commit_job(job.id, None).await.unwrap();
    h.wait_terminal(job.id).await;
    let art = api.client.artifacts(job.id).await.unwrap().artifacts.remove(0);

    // Corrupt the stored file without changing its size.
    let stored = h.root.artifacts_dir().join(job.id.to_string()).join(&art.name);
    let mut bytes = std::fs::read(&stored).unwrap();
    bytes[10] ^= 0xFF;
    std::fs::write(&stored, bytes).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.ipa");
    let err = api.client.download_artifact(&art, &dest).await.unwrap_err();
    assert!(matches!(err, ClientError::Integrity(_)), "{err:?}");
    assert!(!dest.exists(), "corrupt download must not be published");
    assert!(!dir.path().join("out.ipa.part").exists(), "partial file is cleaned up");
}

#[tokio::test]
async fn authentication_is_required_and_revocation_is_immediate() {
    let (h, api) = setup().await;
    let raw = api.raw();

    // /health is the only anonymous endpoint.
    assert!(
        raw.get(format!("{}/health", api.url))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    for path in ["/api/v1/worker", "/api/v1/jobs", "/api/v1/projects"] {
        let r = raw.get(format!("{}{path}", api.url)).send().await.unwrap();
        assert_eq!(r.status(), 401, "{path}");
        assert_eq!(r.headers()["www-authenticate"], "Bearer");
        let env: ErrorEnvelope = r.json().await.unwrap();
        assert_eq!(env.code, "unauthorized");
    }
    // Bad tokens.
    for token in [
        "jbb_0000000000000000000000000000000000000000000000000000000000000000",
        "nope",
        "",
    ] {
        let r = raw
            .get(format!("{}/api/v1/worker", api.url))
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "token {token:?}");
    }
    // Basic auth scheme is not accepted.
    let r = raw
        .get(format!("{}/api/v1/worker", api.url))
        .header("authorization", format!("Basic {}", api.token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // A valid token works, then revoking it takes effect on the next request.
    api.client.worker().await.unwrap();
    assert!(h.db.revoke_client(api.client_id).await.unwrap());
    let err = api.client.worker().await.unwrap_err();
    assert!(err.is_auth(), "{err:?}");
    assert_eq!(h.db.audit_count("client.revoke").await.unwrap(), 1);
}

#[tokio::test]
async fn request_validation_and_error_envelopes() {
    let (_h, api) = setup().await;
    let raw = api.raw();
    let auth = format!("Bearer {}", api.token);
    let jobs_url = format!("{}/api/v1/jobs", api.url);
    let body = json!({"project_id": "native-fixture", "target": "build"});

    // Missing / malformed Idempotency-Key.
    let r = raw
        .post(&jobs_url)
        .header("authorization", &auth)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(r.json::<ErrorEnvelope>().await.unwrap().code, "invalid_input");
    let r = raw
        .post(&jobs_url)
        .header("authorization", &auth)
        .header("idempotency-key", "bad key!")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // Unknown project -> 404.
    let err = api
        .client
        .create_job(
            "k-unknown",
            &CreateJobRequest {
                project_id: "ghost".into(),
                ..request(json!({}))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(api_code(&err), "not_found");

    // TestFlight is not available yet.
    let err = api
        .client
        .create_job(
            "k-tf",
            &CreateJobRequest {
                target: Target::Testflight,
                ..request(json!({}))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(api_code(&err), "unsupported_target");

    // Oversized adapter options.
    let err = api
        .client
        .create_job("k-big", &request(json!({"blob": "x".repeat(5000)})))
        .await
        .unwrap_err();
    assert_eq!(api_code(&err), "payload_too_large");

    // Bad version and snapshot hash.
    let err = api
        .client
        .create_job(
            "k-ver",
            &CreateJobRequest {
                version: Some("1.0.0-rc1".into()),
                ..request(json!({}))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(api_code(&err), "invalid_input");
    let err = api
        .client
        .create_job(
            "k-hash",
            &CreateJobRequest {
                snapshot_sha256: Some("XYZ".into()),
                ..request(json!({}))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(api_code(&err), "invalid_input");

    // Invalid manifest reports every issue.
    let bad = MANIFEST_YAML
        .replace("id: native-fixture", "id: BAD ID")
        .replace("scheme: Fixture", "scheme: '-x'");
    match api.client.register_project(&bad).await.unwrap_err() {
        ClientError::Api { status, envelope } => {
            assert_eq!(status, 422);
            assert_eq!(envelope.code, "invalid_manifest");
            let issues = envelope.details.unwrap()["issues"].as_array().unwrap().len();
            assert_eq!(issues, 2);
        }
        other => panic!("{other:?}"),
    }
    // Not even YAML of the right shape.
    assert_eq!(
        api_code(&api.client.register_project("hello: [").await.unwrap_err()),
        "invalid_manifest"
    );

    // Bad ids and routes.
    let r = raw
        .get(format!("{}/api/v1/jobs/not-a-uuid", api.url))
        .header("authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = raw
        .get(format!("{}/api/v1/jobs/{}", api.url, JobId::new()))
        .header("authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let r = raw.get(format!("{}/nope", api.url)).send().await.unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(r.json::<ErrorEnvelope>().await.unwrap().code, "not_found");

    // Oversized body is rejected before it is buffered. The server may answer
    // 413 and close while the client is still sending, so a reset is also a
    // valid way to observe the rejection.
    let huge = vec![b'a'; 2 * 1024 * 1024];
    let result = raw
        .post(format!("{}/api/v1/projects", api.url))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(huge)
        .send()
        .await;
    if let Ok(r) = result {
        assert_eq!(r.status(), 413);
    }
    // The server is still healthy afterwards.
    assert!(
        raw.get(format!("{}/health", api.url))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
}

#[tokio::test]
async fn idempotency_key_reuse_with_different_body_conflicts() {
    let (_h, api) = setup().await;
    api.client
        .create_job("same-key", &request(json!({"lines": 1})))
        .await
        .unwrap();
    let err = api
        .client
        .create_job("same-key", &request(json!({"lines": 2})))
        .await
        .unwrap_err();
    assert_eq!(api_code(&err), "idempotency_key_reuse");
}

#[tokio::test]
async fn build_number_reservation_via_api() {
    let (_h, api) = setup().await;
    let a = api.client.create_job("n1", &request(json!({}))).await.unwrap().0;
    let b = api.client.create_job("n2", &request(json!({}))).await.unwrap().0;
    assert_eq!((a.build_number, b.build_number), (Some(1), Some(2)));
    let fixed = CreateJobRequest {
        build_number: Some(jbb_core::BuildNumberSpec::Fixed(2)),
        ..request(json!({}))
    };
    let err = api.client.create_job("n3", &fixed).await.unwrap_err();
    assert_eq!(api_code(&err), "build_number_taken");
    let fixed = CreateJobRequest {
        build_number: Some(jbb_core::BuildNumberSpec::Fixed(50)),
        ..request(json!({}))
    };
    assert_eq!(
        api.client.create_job("n4", &fixed).await.unwrap().0.build_number,
        Some(50)
    );
}

#[tokio::test]
async fn cancel_and_retry_over_the_api() {
    let (h, api) = setup().await;
    let c = &api.client;
    let (job, _) = c.create_job("c1", &request(json!({"hold_ms": 120_000}))).await.unwrap();
    c.commit_job(job.id, None).await.unwrap();
    h.wait_state(job.id, JobState::Building).await;

    let requested = c.cancel(job.id).await.unwrap();
    assert!(requested.cancel_requested || requested.state == JobState::Cancelled);
    let done = h.wait_terminal(job.id).await;
    assert_eq!(done.state, JobState::Cancelled);
    // Cancelling again is a harmless no-op; retrying a cancelled job rebuilds it as a new one.
    assert_eq!(c.cancel(job.id).await.unwrap().state, JobState::Cancelled);
    let again = c.retry(job.id, None).await.unwrap();
    assert_ne!(again.id, job.id);
    c.cancel(again.id).await.unwrap();
    h.wait_terminal(again.id).await;

    // A failed job cannot be cancelled.
    let (failed, _) = c.create_job("c2", &request(json!({"fail_at": "build"}))).await.unwrap();
    c.commit_job(failed.id, None).await.unwrap();
    h.wait_terminal(failed.id).await;
    assert_eq!(api_code(&c.cancel(failed.id).await.unwrap_err()), "conflict");
    assert!(h.db.audit_count("job.cancel").await.unwrap() >= 1);
}

#[tokio::test]
async fn event_replay_supports_reconnect_without_gaps() {
    let (h, api) = setup().await;
    let c = &api.client;
    let (job, _) = c
        .create_job("replay", &request(json!({"lines": 1200, "line_bytes": 40})))
        .await
        .unwrap();
    c.commit_job(job.id, None).await.unwrap();
    h.wait_terminal(job.id).await;

    // Page through with the max page size, "disconnecting" in between.
    let mut seqs = Vec::new();
    let mut after = 0;
    loop {
        let page = c.events(job.id, after, MAX_EVENTS_PER_PAGE).await.unwrap();
        assert!(page.events.len() <= MAX_EVENTS_PER_PAGE as usize);
        seqs.extend(page.events.iter().map(|e| e.seq));
        after = page.last_seq;
        if page.complete {
            break;
        }
    }
    assert!(seqs.len() > 1200);
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());

    // Resuming from the middle yields exactly the tail.
    let mid = seqs.len() as u64 / 2;
    let mut tail = Vec::new();
    c.follow_events(job.id, mid, Duration::from_millis(10), |e| tail.push(e.seq))
        .await
        .unwrap();
    assert_eq!(tail, (mid + 1..=seqs.len() as u64).collect::<Vec<_>>());

    // Asking beyond the end is empty and complete for a finished job.
    let page = c.events(job.id, 1_000_000, 10).await.unwrap();
    assert!(page.events.is_empty() && page.complete);
    assert_eq!(page.last_seq, 1_000_000);
}

#[tokio::test]
async fn follower_attached_before_queueing_sees_everything() {
    let (_h, api) = setup().await;
    let c = api.client.clone();
    let (job, _) = c
        .create_job("early", &request(json!({"lines": 10, "line_delay_ms": 10})))
        .await
        .unwrap();
    let follower = {
        let c: ApiClient = c.clone();
        let id = job.id;
        tokio::spawn(async move {
            let mut seqs = Vec::new();
            let done = c
                .follow_events(id, 0, Duration::from_millis(20), |e| seqs.push(e.seq))
                .await
                .unwrap();
            (done, seqs)
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    c.commit_job(job.id, None).await.unwrap();
    let (done, seqs) = tokio::time::timeout(Duration::from_secs(20), follower)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.state, JobState::Completed);
    assert_eq!(seqs, (1..=done.last_event_seq).collect::<Vec<_>>());
}

#[tokio::test]
async fn job_listing_filters_and_paginates() {
    let (h, api) = setup().await;
    let c = &api.client;
    let mut ids = Vec::new();
    for i in 0..5 {
        ids.push(
            c.create_job(&format!("list-{i}"), &request(json!({})))
                .await
                .unwrap()
                .0
                .id,
        );
    }
    c.commit_job(ids[0], None).await.unwrap();
    h.wait_terminal(ids[0]).await;

    let p1 = c.jobs(None, None, 2, None).await.unwrap();
    assert_eq!(p1.jobs.iter().map(|j| j.id).collect::<Vec<_>>(), vec![ids[4], ids[3]]);
    let p2 = c.jobs(None, None, 2, p1.next_cursor.as_deref()).await.unwrap();
    assert_eq!(p2.jobs.iter().map(|j| j.id).collect::<Vec<_>>(), vec![ids[2], ids[1]]);
    let p3 = c.jobs(None, None, 2, p2.next_cursor.as_deref()).await.unwrap();
    assert_eq!(p3.jobs.len(), 1);
    assert!(p3.next_cursor.is_none());

    let completed = c.jobs(Some("completed"), None, 10, None).await.unwrap();
    assert_eq!(completed.jobs.len(), 1);
    assert_eq!(completed.jobs[0].id, ids[0]);
    assert_eq!(
        api_code(&c.jobs(Some("bogus"), None, 10, None).await.unwrap_err()),
        "invalid_input"
    );
    assert!(
        c.jobs(None, Some("other-project"), 10, None)
            .await
            .unwrap()
            .jobs
            .is_empty()
    );
}

#[tokio::test]
async fn worker_info_reports_capabilities_and_queue() {
    let (h, api) = setup().await;
    let info = api.client.worker().await.unwrap();
    assert_eq!(info.name, "jbb-test-agent");
    assert_eq!(info.protocol_version, jbb_protocol::PROTOCOL_VERSION);
    assert_eq!(info.adapters, vec!["mock".to_string()]);
    assert_eq!(info.frameworks.len(), 4);
    assert_eq!((info.queue.queued, info.queue.active), (0, 0));
    assert!(info.disk_free_bytes.is_some_and(|b| b > 0));

    let (job, _) = api
        .client
        .create_job("w1", &request(json!({"hold_ms": 60_000})))
        .await
        .unwrap();
    api.client.commit_job(job.id, None).await.unwrap();
    h.wait_state(job.id, JobState::Building).await;
    assert_eq!(api.client.worker().await.unwrap().queue.active, 1);
    h.orch.cancel(job.id).await.unwrap();
    h.wait_terminal(job.id).await;
}

#[tokio::test]
async fn client_disconnect_does_not_stop_the_build() {
    let (h, api) = setup().await;
    let (job, _) = api
        .client
        .create_job("dc", &request(json!({"lines": 20, "line_delay_ms": 20})))
        .await
        .unwrap();
    api.client.commit_job(job.id, None).await.unwrap();
    // A follower that gives up almost immediately.
    let c = api.client.clone();
    let id = job.id;
    let _ = tokio::time::timeout(
        Duration::from_millis(60),
        c.follow_events(id, 0, Duration::from_millis(10), |_| {}),
    )
    .await;
    assert_eq!(h.wait_terminal(job.id).await.state, JobState::Completed);
}

#[tokio::test]
async fn doctor_requires_auth_and_reports_checks() {
    let (_h, api) = setup().await;
    let r = api
        .raw()
        .post(format!("{}/api/v1/doctor", api.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let report = api.client.doctor().await.unwrap();
    assert!(report.ok, "{report:?}");
    assert!(report.checks.iter().any(|c| c.name == "adapters"));
}
