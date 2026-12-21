#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Apple credentials never reach the Windows export worker: even when a client that skipped the CLI uploads a
//! snapshot holding them, the worker deletes them right after extracting it, for `export-ios` jobs only.

use jbb_adapter_mock::MockSnapshotAdapter;
use jbb_core::{Framework, JobState, Platform, Target};
use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML, default_cfg, registry_with_mock_platforms};
use jbb_orchestrator::AdapterRegistry;
use jbb_protocol::CreateJobRequest;
use jbb_transfer::{PackOptions, pack_dir};
use serde_json::json;
use std::sync::Arc;

const SECRETS: &[&str] = &[
    "Assets/Keys/AuthKey_ABC123.p8",
    "profiles/App.mobileprovision",
    "signing/dist.p12",
    "ExportOptions.plist",
];

fn registry() -> AdapterRegistry {
    let mut r = registry_with_mock_platforms(&[Platform::Android]);
    r.register_exporter(Framework::NativeIos, Platform::Ios, Arc::new(MockSnapshotAdapter));
    r.register(Framework::NativeIos, Platform::Ios, Arc::new(MockSnapshotAdapter));
    r
}

/// Runs a job of `target` whose snapshot (packed without any exclude, as a stale client would) holds credentials,
/// and returns the files the adapter saw in the extracted workspace.
async fn files_seen_by_the_worker(target: Target) -> Vec<String> {
    let h = Harness::start_with(default_cfg(), registry()).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();

    // The temp tree stays alive until the job is finished.
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    for rel in SECRETS
        .iter()
        .chain(&["Assets/Main.unity", "ProjectSettings/ProjectVersion.txt"])
    {
        let f = src.join(rel);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, b"x").unwrap();
    }
    let archive = dir.path().join("s.tar.zst");
    let packed = pack_dir(&src, &archive, &PackOptions::default()).unwrap();

    let req = CreateJobRequest {
        project_id: "native-fixture".into(),
        target,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(json!({})),
    };
    let (view, _) = api.client.create_job("k1", &req).await.unwrap();
    api.client
        .upload_snapshot(view.id, &archive, &packed.sha256, packed.compressed_bytes)
        .await
        .unwrap();
    api.client.commit_job(view.id, Some(&packed.sha256)).await.unwrap();
    h.orch.notify_queued();
    let job = h.wait_terminal(view.id).await;
    assert_eq!(job.state, JobState::Completed, "{:?}", job.error_message);
    let mut seen: Vec<String> = h
        .events(view.id)
        .await
        .into_iter()
        .filter_map(|e| e.message.strip_prefix("snapshot-file: ").map(str::to_string))
        .collect();
    seen.sort();
    drop(dir);
    seen
}

#[tokio::test]
async fn an_export_job_never_keeps_apple_credentials_in_its_workspace() {
    let seen = files_seen_by_the_worker(Target::ExportIos).await;
    assert_eq!(
        seen,
        ["Assets/Main.unity", "ProjectSettings/ProjectVersion.txt"],
        "{seen:?}"
    );
}

#[tokio::test]
async fn an_ordinary_ios_build_extracts_its_snapshot_untouched() {
    // The delete is an export-only rule: iOS behaviour is unchanged.
    let seen = files_seen_by_the_worker(Target::Build).await;
    for s in SECRETS {
        assert!(
            seen.iter().any(|f| f == s),
            "{s} must still be extracted for a build: {seen:?}"
        );
    }
}
