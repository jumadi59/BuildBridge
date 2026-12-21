#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `export-ios`: a Windows-style worker (Android build adapters) with a fake exporter. The exporter lives in
//! its own slot: it must not make the worker an iOS builder, must not reserve build numbers, and must be
//! re-checked on retry.

use jbb_adapter_mock::MockAdapter;
use jbb_core::{BuildNumberSpec, Framework, JobId, JobState, Platform, Target};
use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML, default_cfg, registry_with_mock_platforms};
use jbb_orchestrator::AdapterRegistry;
use jbb_protocol::CreateJobRequest;
use serde_json::json;
use std::sync::Arc;

fn registry(with_exporter: bool) -> AdapterRegistry {
    let mut r = registry_with_mock_platforms(&[Platform::Android]);
    if with_exporter {
        r.register_exporter(Framework::NativeIos, Platform::Ios, Arc::new(MockAdapter));
    }
    r
}

fn request(project: &str, target: Target, options: serde_json::Value) -> CreateJobRequest {
    CreateJobRequest {
        project_id: project.into(),
        target,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(options),
    }
}

async fn run_export(h: &Harness, api: &ApiFixture, key: &str, options: serde_json::Value) -> JobId {
    let (view, _) = api
        .client
        .create_job(key, &request("native-fixture", Target::ExportIos, options))
        .await
        .unwrap();
    assert_eq!(view.target, Target::ExportIos);
    assert_eq!(view.build_number, None);
    api.client.commit_job(view.id, None).await.unwrap();
    h.orch.notify_queued();
    h.wait_terminal(view.id).await;
    view.id
}

#[tokio::test]
async fn an_exporter_makes_the_worker_export_but_neither_build_ios_nor_distribute() {
    let h = Harness::start_with(default_cfg(), registry(true)).await;
    let api = ApiFixture::start(&h).await;
    let info = api.client.worker().await.unwrap();
    assert_eq!(info.platforms, vec![Platform::Android]);
    assert!(!info.distribution);
    assert_eq!(info.targets, vec![Target::Build, Target::ExportIos]);
    assert_eq!(info.effective_targets(), vec![Target::Build, Target::ExportIos]);

    // Without an exporter the worker lists no export-ios and refuses the iOS project.
    let h2 = Harness::start_with(default_cfg(), registry(false)).await;
    let api2 = ApiFixture::start(&h2).await;
    assert_eq!(api2.client.worker().await.unwrap().targets, vec![Target::Build]);
    let err = api2.client.register_project(MANIFEST_YAML).await.unwrap_err();
    assert_eq!(err.api_code(), Some("unsupported_platform"), "{err}");
}

#[tokio::test]
async fn an_export_only_worker_advertises_no_build_target_and_no_platform() {
    let mut only = AdapterRegistry::new();
    only.register_exporter(Framework::NativeIos, Platform::Ios, Arc::new(MockAdapter));
    let h = Harness::start_with(default_cfg(), only).await;
    let api = ApiFixture::start(&h).await;
    let info = api.client.worker().await.unwrap();
    assert_eq!(info.targets, vec![Target::ExportIos]);
    assert!(info.platforms.is_empty());
    assert!(info.effective_platforms().is_empty());
    // It is not mistaken for a legacy iOS builder: a build for ios is refused up front.
    let msg = jbb_client::target_refusal(Target::Build, Framework::Unity, Platform::Ios, &info).unwrap();
    assert!(msg.contains("ios"), "{msg}");
    assert!(jbb_client::target_refusal(Target::ExportIos, Framework::Unity, Platform::Ios, &info).is_none());
}

#[tokio::test]
async fn export_jobs_reserve_no_build_number_and_a_failed_export_burns_none() {
    let h = Harness::start_with(default_cfg(), registry(true)).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();

    let ok = run_export(&h, &api, "k-ok", json!({})).await;
    assert_eq!(h.db.get_job(ok).await.unwrap().state, JobState::Completed);
    for i in 0..2 {
        let failed = run_export(&h, &api, &format!("k-fail-{i}"), json!({"fail_at": "build"})).await;
        let job = h.db.get_job(failed).await.unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.build_number, None);
    }
    assert_eq!(h.db.get_job(ok).await.unwrap().build_number, None);

    // The Mac-style job that follows (created straight in the database, as the Mac worker would) still gets
    // number 1: three exports reserved nothing.
    let next = h.create(json!({})).await;
    assert_eq!(h.db.get_job(next).await.unwrap().build_number, Some(1));
}

#[tokio::test]
async fn export_ios_requests_that_ask_for_a_number_are_refused() {
    let h = Harness::start_with(default_cfg(), registry(true)).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();
    let mut req = request("native-fixture", Target::ExportIos, json!({}));
    req.build_number = Some(BuildNumberSpec::Fixed(7));
    let err = api.client.create_job("k-fixed", &req).await.unwrap_err();
    assert_eq!(err.api_code(), Some("unsupported_target"), "{err}");
    assert!(err.to_string().contains("build number"), "{err}");
    req.build_number = Some(BuildNumberSpec::Auto);
    let err = api.client.create_job("k-auto", &req).await.unwrap_err();
    assert_eq!(err.api_code(), Some("unsupported_target"), "{err}");
    assert!(api.client.jobs(None, None, 10, None).await.unwrap().jobs.is_empty());
}

#[tokio::test]
async fn ios_build_and_testflight_are_still_refused_on_this_worker() {
    let h = Harness::start_with(default_cfg(), registry(true)).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();
    for target in [Target::Build, Target::Testflight] {
        let err = api
            .client
            .create_job("k-ios", &request("native-fixture", target, json!({})))
            .await
            .unwrap_err();
        assert_eq!(err.api_code(), Some("unsupported_platform"), "{target:?}: {err}");
        assert!(err.to_string().contains("[android]"), "{err}");
    }
}

#[tokio::test]
async fn export_ios_for_an_android_project_is_refused() {
    let h = Harness::start_with(default_cfg(), registry(true)).await;
    let api = ApiFixture::start(&h).await;
    let yaml = include_str!("../../../configs/examples/flutter-android.yaml");
    let id = api.client.register_project(yaml).await.unwrap().id;
    let err = api
        .client
        .create_job("k-and", &request(&id, Target::ExportIos, json!({})))
        .await
        .unwrap_err();
    assert_eq!(err.api_code(), Some("unsupported_platform"), "{err}");
}

#[tokio::test]
async fn retry_rechecks_the_target_against_the_exporter_slot() {
    let mut h = Harness::start_with(default_cfg(), registry(true)).await;
    let failed;
    {
        let api = ApiFixture::start(&h).await;
        api.client.register_project(MANIFEST_YAML).await.unwrap();
        failed = run_export(&h, &api, "k-1", json!({"fail_at": "build"})).await;
        // With the exporter still present, a retry is a new export job without a reservation.
        let retried = api.client.retry(failed, None).await.unwrap();
        assert_eq!(retried.target, Target::ExportIos);
        assert_eq!(retried.build_number, None);
        assert_ne!(retried.id, failed);
    }
    h.stop().await;

    // Restart on a worker that builds Android only (no exporter): the retry is refused, not run by a build adapter.
    let h2 = Harness::start_in(h.dir.clone(), default_cfg(), registry(false)).await;
    let api = ApiFixture::start(&h2).await;
    h2.db.grant_access(api.client_id, "native-fixture").await.unwrap();
    let err = api.client.retry(failed, None).await.unwrap_err();
    assert_eq!(err.api_code(), Some("unsupported_platform"), "{err}");
    let next = h2.create(json!({})).await;
    assert_eq!(h2.db.get_job(next).await.unwrap().build_number, Some(1));
}
