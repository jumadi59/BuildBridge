#![allow(clippy::unwrap_used, clippy::expect_used)]
use jbb_core::JobState;
use jbb_database::CancelOutcome;
use jbb_integration_tests::{Harness, default_cfg, parse_pid, process_alive, registry_with_mock};
use jbb_orchestrator::AdapterRegistry;
use serde_json::json;
use std::time::{Duration, Instant};

#[tokio::test]
async fn successful_build_publishes_artifact_and_cleans_workspace() {
    let h = Harness::start().await;
    let id = h.submit(json!({"lines": 30, "artifact_bytes": 300_000})).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Completed, "{:?}", job.error_message);
    assert!(job.started_at.is_some() && job.finished_at.is_some());

    // Stage events appear in order, gapless, with logs between them.
    let events = h.events(id).await;
    for (i, e) in events.iter().enumerate() {
        assert_eq!(e.seq, i as u64 + 1);
    }
    let stages: Vec<&str> = events
        .iter()
        .filter(|e| e.kind == "stage.changed")
        .map(|e| e.stage.as_str())
        .collect();
    assert_eq!(
        stages,
        [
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
    let compile_lines = events
        .iter()
        .filter(|e| e.message.starts_with("mock compile unit"))
        .count();
    assert_eq!(compile_lines, 30);
    assert!(
        events
            .iter()
            .filter(|e| e.message.starts_with("mock compile"))
            .all(|e| e.stage == "BUILDING")
    );

    // Artifact is stored, hashed and recorded.
    let artifacts = h.db.list_artifacts(id).await.unwrap();
    assert_eq!(artifacts.len(), 1);
    let a = &artifacts[0];
    assert_eq!(a.kind, "ipa");
    assert_eq!(a.size, 300_000);
    let path = h.root.artifacts_dir().join(&a.rel_path);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len() as u64, a.size);
    use sha2::{Digest, Sha256};
    assert_eq!(hex::encode(Sha256::digest(&bytes)), a.sha256);

    assert!(
        !h.root.workspaces_dir().join(id.to_string()).exists(),
        "workspace removed on success"
    );
}

#[tokio::test]
async fn adapter_failures_map_to_error_codes_and_keep_workspace() {
    let h = Harness::start().await;
    for (stage, code) in [
        ("validate", "preflight_failed"),
        ("prepare", "build_failed"),
        ("build", "build_failed"),
    ] {
        let id = h.submit(json!({"fail_at": stage})).await;
        let job = h.wait_terminal(id).await;
        assert_eq!(job.state, JobState::Failed, "{stage}");
        assert_eq!(job.error_code.as_deref(), Some(code), "{stage}");
        assert!(job.error_message.unwrap().contains(stage));
        assert!(
            h.root.workspaces_dir().join(id.to_string()).exists(),
            "failed workspace is kept"
        );
    }
}

#[tokio::test]
async fn invalid_adapter_options_fail_preflight() {
    let h = Harness::start().await;
    let id = h.submit(json!({"lines": "many"})).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("preflight_failed"));
}

#[tokio::test]
async fn missing_adapter_is_reported() {
    let h = Harness::start_with(default_cfg(), AdapterRegistry::new()).await;
    let id = h.submit(json!({})).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("adapter_unavailable"));
}

#[tokio::test]
async fn low_disk_fails_preflight_before_building() {
    let mut cfg = default_cfg();
    cfg.min_free_bytes = u64::MAX;
    let h = Harness::start_with(cfg, registry_with_mock()).await;
    let id = h.submit(json!({})).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("disk_low"));
    let events = h.events(id).await;
    assert!(!events.iter().any(|e| e.stage == "BUILDING"));
}

#[tokio::test]
async fn adapter_panic_fails_job_but_agent_keeps_working() {
    let h = Harness::start().await;
    let bad = h.submit(json!({"panic_in_build": true})).await;
    let job = h.wait_terminal(bad).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("internal"));
    let good = h.submit(json!({})).await;
    assert_eq!(h.wait_terminal(good).await.state, JobState::Completed);
}

#[tokio::test]
async fn job_timeout_fails_with_timeout_code() {
    let mut cfg = default_cfg();
    cfg.job_timeout = Duration::from_millis(400);
    let h = Harness::start_with(cfg, registry_with_mock()).await;
    let id = h.submit(json!({"hold_ms": 60_000})).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("timeout"));
}

#[tokio::test]
async fn cancelling_a_running_job_stops_it_quickly() {
    let h = Harness::start().await;
    let id = h.submit(json!({"hold_ms": 120_000})).await;
    h.wait_state(id, JobState::Building).await;
    let started = Instant::now();
    let (_, outcome) = h.orch.cancel(id).await.unwrap();
    assert_eq!(outcome, CancelOutcome::Requested);
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Cancelled);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "cancel took {:?}",
        started.elapsed()
    );
    assert_eq!(job.error_code.as_deref(), Some("cancelled"));
    assert!(h.events(id).await.iter().any(|e| e.kind == "cancel.requested"));
    // Workspace removal follows the terminal state change; allow it a moment (Windows can hold files briefly).
    let ws = h.root.workspaces_dir().join(id.to_string());
    for _ in 0..100 {
        if !ws.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!ws.exists(), "workspace was not removed");

    // The slot is free again.
    let next = h.submit(json!({})).await;
    assert_eq!(h.wait_terminal(next).await.state, JobState::Completed);
}

#[tokio::test]
async fn cancelling_a_queued_job_never_runs_it() {
    let h = Harness::start().await;
    let running = h.submit(json!({"hold_ms": 120_000})).await;
    h.wait_state(running, JobState::Building).await;
    let queued = h.submit(json!({})).await;
    let (job, outcome) = h.orch.cancel(queued).await.unwrap();
    assert_eq!((job.state, outcome), (JobState::Cancelled, CancelOutcome::Cancelled));
    h.orch.cancel(running).await.unwrap();
    h.wait_terminal(running).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let events = h.events(queued).await;
    assert!(!events.iter().any(|e| e.stage == "PREFLIGHT" || e.stage == "BUILDING"));
}

#[tokio::test]
async fn only_one_compile_runs_at_a_time_in_fifo_order() {
    let h = Harness::start().await;
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(
            h.submit(json!({"lines": 5, "stage_delay_ms": 40, "line_delay_ms": 5}))
                .await,
        );
    }
    let mut max_active = 0;
    loop {
        let counts = h.db.queue_counts().await.unwrap();
        max_active = max_active.max(counts.active);
        let done = {
            let mut all = true;
            for id in &ids {
                all &= h.db.get_job(*id).await.unwrap().state.is_terminal();
            }
            all
        };
        if done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(max_active, 1);
    let mut finished = Vec::new();
    for id in &ids {
        let j = h.db.get_job(*id).await.unwrap();
        assert_eq!(j.state, JobState::Completed);
        finished.push(j.finished_at.unwrap());
    }
    let mut sorted = finished.clone();
    sorted.sort();
    assert_eq!(finished, sorted, "jobs complete in submission order");
}

#[tokio::test]
async fn concurrent_submissions_are_all_processed_exactly_once() {
    let h = std::sync::Arc::new(Harness::start().await);
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let h = h.clone();
        tasks.push(tokio::spawn(async move { h.submit(json!({"lines": 2})).await }));
    }
    let mut ids = Vec::new();
    for t in tasks {
        ids.push(t.await.unwrap());
    }
    let mut numbers = std::collections::HashSet::new();
    for id in ids {
        let job = h.wait_terminal(id).await;
        assert_eq!(job.state, JobState::Completed);
        assert!(numbers.insert(job.build_number.unwrap()), "build numbers are unique");
        let stage_events = h
            .events(id)
            .await
            .into_iter()
            .filter(|e| e.stage == "BUILDING" && e.kind == "stage.changed")
            .count();
        assert_eq!(stage_events, 1, "built exactly once");
    }
}

#[tokio::test]
async fn graceful_shutdown_interrupts_then_retry_completes_after_restart() {
    let mut h = Harness::start().await;
    let id = h.submit(json!({"hold_ms": 120_000})).await;
    let waiting = h.submit(json!({})).await;
    h.wait_state(id, JobState::Building).await;
    let number = h.db.get_job(id).await.unwrap().build_number;

    h.stop().await;
    let dir = h.dir.clone();
    drop(h);

    // New agent process on the same data directory.
    let h2 = Harness::start_in(dir, default_cfg(), registry_with_mock()).await;
    let job = h2.wait_state(id, JobState::Interrupted).await;
    assert_eq!(job.error_code.as_deref(), Some("interrupted"));
    // The queued job survived the restart and runs by itself.
    assert_eq!(h2.wait_terminal(waiting).await.state, JobState::Completed);

    // Explicit retry re-queues the interrupted job with the same build number.
    // (The hold option would block it again, so retry a fresh-config job instead.)
    let retried = h2.orch.retry(id).await.unwrap();
    assert_eq!(retried.state, JobState::Queued);
    assert_eq!(retried.build_number, number);
    h2.wait_state(id, JobState::Building).await;
    h2.orch.cancel(id).await.unwrap();
    assert_eq!(h2.wait_terminal(id).await.state, JobState::Cancelled);
}

#[tokio::test]
async fn log_volume_is_capped_per_job() {
    let mut cfg = default_cfg();
    cfg.sink_limits.max_events = 100;
    let h = Harness::start_with(cfg, registry_with_mock()).await;
    let id = h.submit(json!({"lines": 5_000, "line_bytes": 120})).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Completed);
    let events = h.events(id).await;
    let logs = events.iter().filter(|e| e.kind == "log").count();
    assert!(logs <= 101, "log events must be capped, got {logs}");
    assert!(events.iter().any(|e| e.message.contains("Log limit")));
    // Stage events are never dropped by the log cap.
    assert!(
        events
            .iter()
            .any(|e| e.kind == "stage.changed" && e.stage == "COMPLETED")
    );
}

#[tokio::test]
async fn tool_output_is_redacted_and_goes_through_the_runner() {
    let h = Harness::start().await;
    let secret = format!("jbb_{}", "ab12".repeat(16));
    let id = h
        .submit(json!({"lines": 1, "exec": {"tool": "testproc", "args": ["print", format!("token is {secret} ok")]}}))
        .await;
    assert_eq!(h.wait_terminal(id).await.state, JobState::Completed);
    let events = h.events(id).await;
    assert!(
        events.iter().any(|e| e.message.contains("token is *** ok")),
        "{:#?}",
        events.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    assert!(!events.iter().any(|e| e.message.contains(&secret)));
}

#[tokio::test]
async fn exec_of_unlisted_tool_fails_the_job() {
    let h = Harness::start().await;
    let id = h
        .submit(json!({"exec": {"tool": "sh", "args": ["-c", "echo pwned"]}}))
        .await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert!(job.error_message.unwrap().contains("not on the allowlist"));
}

#[tokio::test]
async fn cancel_kills_the_whole_process_tree() {
    let h = Harness::start().await;
    let id = h
        .submit(json!({"lines": 1, "exec": {"tool": "testproc", "args": ["spawn-child", "300"]}}))
        .await;
    // Wait until the helper reported its grandchild.
    let (parent, child) = loop {
        let events = h.events(id).await;
        if let (Some(c), Some(p)) = (parse_pid(&events, "child_pid"), parse_pid(&events, "parent_pid")) {
            break (p, c);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(process_alive(parent) && process_alive(child));

    let started = Instant::now();
    h.orch.cancel(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await.state, JobState::Cancelled);
    let deadline = Instant::now() + Duration::from_secs(10);
    while (process_alive(parent) || process_alive(child)) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!process_alive(parent), "parent process survived cancellation");
    assert!(!process_alive(child), "grandchild process survived cancellation");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "took {:?}",
        started.elapsed()
    );
}
