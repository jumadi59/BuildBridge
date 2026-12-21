#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The native iOS adapter end to end against the fake `xcodebuild`.
//!
//! NOTE: no real Xcode is involved. These tests prove the adapter's argument
//! construction, artifact handling, verification, cancellation and restart
//! behaviour; they cannot prove that real `xcodebuild` accepts the arguments.

use jbb_client::ApiClient;
use jbb_core::{JobId, JobState, Target};
use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML, native_cfg, native_registry, process_alive};
use jbb_protocol::CreateJobRequest;
use jbb_transfer::{PackOptions, pack_dir};
use jbb_xcode::{IpaExpectation, verify_ipa};
use std::path::PathBuf;
use std::time::Duration;

struct Packed {
    _dir: tempfile::TempDir,
    archive: PathBuf,
    sha: String,
    size: u64,
}

/// A tiny "Xcode project": the fake reads the bundle id from project.pbxproj.
fn fixture(with_project: bool) -> Packed {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(src.join("Sources")).unwrap();
    std::fs::write(src.join("Sources/main.swift"), b"print(1)").unwrap();
    if with_project {
        std::fs::create_dir_all(src.join("Fixture.xcodeproj")).unwrap();
        std::fs::write(
            src.join("Fixture.xcodeproj/project.pbxproj"),
            "// fixture\n\t\tPRODUCT_BUNDLE_IDENTIFIER = com.example.fixture;\n",
        )
        .unwrap();
    }
    let archive = dir.path().join("s.tar.zst");
    let r = pack_dir(&src, &archive, &PackOptions::default()).unwrap();
    Packed {
        _dir: dir,
        archive,
        sha: r.sha256,
        size: r.compressed_bytes,
    }
}

/// Registers the fixture manifest with another scheme (and project id) and returns the project id.
async fn register(c: &ApiClient, scheme: &str) -> String {
    let id = format!("native-{}", scheme.to_lowercase());
    let yaml = MANIFEST_YAML
        .replace("id: native-fixture", &format!("id: {id}"))
        .replace("scheme: Fixture", &format!("scheme: {scheme}"));
    c.register_project(&yaml).await.unwrap();
    id
}

async fn submit(c: &ApiClient, project: &str, key: &str, p: &Packed) -> JobId {
    let (job, _) = c
        .create_job(
            key,
            &CreateJobRequest {
                project_id: project.into(),
                target: Target::Build,
                version: None,
                build_number: None,
                snapshot_sha256: None,
                adapter_options: None,
            },
        )
        .await
        .unwrap();
    c.upload_snapshot(job.id, &p.archive, &p.sha, p.size).await.unwrap();
    c.commit_job(job.id, None).await.unwrap();
    job.id
}

async fn setup() -> (Harness, ApiFixture) {
    let h = Harness::start_with(native_cfg(), native_registry()).await;
    let api = ApiFixture::start(&h).await;
    (h, api)
}

fn messages(events: &[jbb_database::EventRecord]) -> String {
    events.iter().map(|e| e.message.as_str()).collect::<Vec<_>>().join("\n")
}

#[tokio::test]
async fn builds_a_verified_ipa_with_dsyms_and_archive() {
    let (h, api) = setup().await;
    let c = &api.client;
    let project = register(c, "Fixture").await;
    let p = fixture(true);

    let id = submit(c, &project, "n-1", &p).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(
        job.state,
        JobState::Completed,
        "{:?} {}",
        job.error_message,
        messages(&h.events(id).await)
    );
    let log = messages(&h.events(id).await);
    assert!(
        log.contains("** ARCHIVE SUCCEEDED **") && log.contains("** EXPORT SUCCEEDED **"),
        "{log}"
    );
    assert!(
        log.contains("verified native-fixture-1.0.0-1.ipa")
            || log.contains(
                "verified native-fixture-1.0.0-1.ipa"
                    .replace("native-fixture", &project)
                    .as_str()
            ),
        "{log}"
    );

    let artifacts = c.artifacts(id).await.unwrap().artifacts;
    let kinds: Vec<&str> = artifacts.iter().map(|a| a.kind.as_str()).collect();
    for k in ["ipa", "dsym", "archive"] {
        assert!(kinds.contains(&k), "{kinds:?}");
    }

    // Download the IPA through the API and verify it independently.
    let ipa = artifacts.iter().find(|a| a.kind == "ipa").unwrap();
    let out = tempfile::tempdir().unwrap();
    let dest = out.path().join("app.ipa");
    c.download_artifact(ipa, &dest).await.unwrap();
    let info = verify_ipa(
        &dest,
        &IpaExpectation {
            bundle_id: "com.example.fixture".into(),
            version: "1.0.0".into(),
            build: "1".into(),
        },
    )
    .unwrap();
    assert!(info.has_code_signature && info.has_provisioning_profile);

    // The reserved build number reaches the IPA, also for the next job.
    let id2 = submit(c, &project, "n-2", &p).await;
    assert_eq!(h.wait_terminal(id2).await.state, JobState::Completed);
    let ipa2 = c
        .artifacts(id2)
        .await
        .unwrap()
        .artifacts
        .into_iter()
        .find(|a| a.kind == "ipa")
        .unwrap();
    let dest2 = out.path().join("app2.ipa");
    c.download_artifact(&ipa2, &dest2).await.unwrap();
    verify_ipa(
        &dest2,
        &IpaExpectation {
            bundle_id: "com.example.fixture".into(),
            version: "1.0.0".into(),
            build: "2".into(),
        },
    )
    .unwrap();

    // Cleanup: snapshot and workspace are gone once the job is done.
    assert!(!h.root.snapshot_path(id).exists());
    assert!(!h.root.workspaces_dir().join(id.to_string()).exists());
}

#[tokio::test]
async fn compile_failure_fails_the_job_with_the_tool_output() {
    let (h, api) = setup().await;
    let project = register(&api.client, "FailScheme").await;
    let id = submit(&api.client, &project, "n-fail", &fixture(true)).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("build_failed"));
    assert!(job.error_message.unwrap().contains("exited with status 65"));
    assert!(messages(&h.events(id).await).contains("error: cannot find 'undefinedSymbol'"));
    // Failed workspaces are kept for inspection, and the snapshot for `retry`.
    assert!(h.root.snapshot_path(id).exists());
}

#[tokio::test]
async fn export_without_an_ipa_is_a_failure() {
    let (h, api) = setup().await;
    let project = register(&api.client, "NoIpaScheme").await;
    let id = submit(&api.client, &project, "n-noipa", &fixture(true)).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert!(job.error_message.unwrap().contains("no .ipa"));
}

#[tokio::test]
async fn missing_project_in_the_snapshot_is_reported_clearly() {
    let (h, api) = setup().await;
    let project = register(&api.client, "Fixture").await;
    let id = submit(&api.client, &project, "n-noproj", &fixture(false)).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert!(
        job.error_message
            .unwrap()
            .contains("was not found in the uploaded source")
    );
}

#[tokio::test]
async fn cancel_kills_xcodebuild_and_cleans_up() {
    let (h, api) = setup().await;
    let project = register(&api.client, "SlowScheme").await;
    let id = submit(&api.client, &project, "n-slow", &fixture(true)).await;
    h.wait_state(id, JobState::Building).await;
    let pid = wait_for_pid(&h, id).await;
    assert!(process_alive(pid));

    let started = std::time::Instant::now();
    api.client.cancel(id).await.unwrap();
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Cancelled);
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "cancel took {:?}",
        started.elapsed()
    );
    wait_dead(pid).await;
    assert!(h.root.snapshot_path(id).exists(), "kept for retry");
}

#[tokio::test]
async fn restart_interrupts_then_retry_reextracts_and_builds_again() {
    let (mut h, api) = setup().await;
    let project = register(&api.client, "SlowScheme").await;
    let id = submit(&api.client, &project, "n-restart", &fixture(true)).await;
    h.wait_state(id, JobState::Building).await;
    let pid = wait_for_pid(&h, id).await;

    // Graceful agent shutdown while xcodebuild is running.
    h.stop().await;
    wait_dead(pid).await;
    let dir = h.dir.clone();
    drop(api);
    drop(h);

    let h2 = Harness::start_in(dir, native_cfg(), native_registry()).await;
    let job = h2.wait_state(id, JobState::Interrupted).await;
    assert_eq!(job.error_code.as_deref(), Some("interrupted"));
    assert!(
        h2.root.snapshot_path(id).exists(),
        "snapshot must survive for the retry"
    );

    h2.orch.retry(id).await.unwrap();
    h2.wait_state(id, JobState::Building).await;
    let pid2 = wait_for_pid_after(&h2, id, pid).await;
    assert_ne!(pid, pid2);
    h2.orch.cancel(id).await.unwrap();
    assert_eq!(h2.wait_terminal(id).await.state, JobState::Cancelled);
    wait_dead(pid2).await;
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn production_adapter_refuses_to_run_off_macos() {
    use jbb_adapter_native_ios::NativeIosAdapter;
    use jbb_orchestrator::AdapterRegistry;
    use std::sync::Arc;
    let mut r = AdapterRegistry::new();
    r.register(
        jbb_core::Framework::NativeIos,
        jbb_core::Platform::Ios,
        Arc::new(NativeIosAdapter::new()),
    );
    let h = Harness::start_with(native_cfg(), r).await;
    let api = ApiFixture::start(&h).await;
    let project = register(&api.client, "Fixture").await;
    let id = submit(&api.client, &project, "n-os", &fixture(true)).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("preflight_failed"));
    assert!(job.error_message.unwrap().contains("require a macOS worker"));
}

async fn wait_for_pid(h: &Harness, id: JobId) -> u32 {
    wait_for_pid_after(h, id, 0).await
}

/// The pid logged by the fake xcodebuild (ignoring `old`, from a previous run).
async fn wait_for_pid_after(h: &Harness, id: JobId, old: u32) -> u32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let events = h.events(id).await;
        let pids: Vec<u32> = events
            .iter()
            .filter_map(|e| {
                e.message
                    .split_once("fake-xcodebuild pid=")
                    .and_then(|(_, r)| r.trim().parse().ok())
            })
            .filter(|p| *p != old)
            .collect();
        if let Some(p) = pids.last() {
            return *p;
        }
        assert!(tokio::time::Instant::now() < deadline, "fake xcodebuild never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_dead(pid: u32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while process_alive(pid) {
        assert!(tokio::time::Instant::now() < deadline, "process {pid} is still alive");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
