#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Platform routing: a worker only accepts projects and jobs for the platforms it builds.

use jbb_core::{Platform, Target};
use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML, default_cfg, registry_with_mock_platforms};
use jbb_protocol::{CreateJobRequest, WorkerInfo};
use serde_json::json;

const ANDROID_YAML: &str = include_str!("../../../configs/examples/flutter-android.yaml");

async fn worker(platforms: &[Platform]) -> (Harness, ApiFixture) {
    let h = Harness::start_with(default_cfg(), registry_with_mock_platforms(platforms)).await;
    let api = ApiFixture::start(&h).await;
    (h, api)
}

fn job_request(project: &str, target: Target) -> CreateJobRequest {
    CreateJobRequest {
        project_id: project.into(),
        target,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(json!({})),
    }
}

#[tokio::test]
async fn worker_info_lists_platforms_and_os() {
    let (_h, api) = worker(&[Platform::Android]).await;
    let info = api.client.worker().await.unwrap();
    assert_eq!(info.platforms, vec![Platform::Android]);
    assert_eq!(info.os, std::env::consts::OS);
    let (_h2, api2) = worker(&[Platform::Ios, Platform::Android]).await;
    let info = api2.client.worker().await.unwrap();
    assert_eq!(info.platforms, vec![Platform::Ios, Platform::Android]);
}

#[tokio::test]
async fn an_android_only_worker_refuses_ios_projects_and_accepts_android_ones() {
    let (_h, api) = worker(&[Platform::Android]).await;
    let err = api.client.register_project(MANIFEST_YAML).await.unwrap_err();
    assert_eq!(err.api_code(), Some("unsupported_platform"), "{err}");
    assert!(err.to_string().contains("[android]"), "{err}");

    let view = api.client.register_project(ANDROID_YAML).await.unwrap();
    assert_eq!(view.platform, Platform::Android);
    let listed = api.client.projects().await.unwrap();
    assert_eq!(listed[0].platform, Platform::Android);
}

#[tokio::test]
async fn an_ios_only_worker_refuses_android_projects() {
    let (_h, api) = worker(&[Platform::Ios]).await;
    let err = api.client.register_project(ANDROID_YAML).await.unwrap_err();
    assert_eq!(err.api_code(), Some("unsupported_platform"), "{err}");
    assert!(err.to_string().contains("[ios]"), "{err}");

    let view = api.client.register_project(MANIFEST_YAML).await.unwrap();
    assert_eq!(view.platform, Platform::Ios);
}

#[tokio::test]
async fn job_creation_checks_the_platform_of_the_stored_manifest() {
    // Register on a worker that has both, then restart on an iOS-only worker sharing the database.
    let mut h = Harness::start_with(default_cfg(), registry_with_mock_platforms(&Platform::ALL)).await;
    {
        let api = ApiFixture::start(&h).await;
        let id = api.client.register_project(ANDROID_YAML).await.unwrap().id;
        let ok = api
            .client
            .create_job("p-ok", &job_request(&id, Target::Build))
            .await
            .unwrap();
        assert_eq!(ok.0.target, Target::Build);
    }
    h.stop().await;
    let dir = h.dir.clone();
    let h2 = Harness::start_in(dir, default_cfg(), registry_with_mock_platforms(&[Platform::Ios])).await;
    let api = ApiFixture::start(&h2).await;
    h2.db
        .grant_access(api.client_id, "my-flutter-app-android")
        .await
        .unwrap();
    let err = api
        .client
        .create_job("p-no", &job_request("my-flutter-app-android", Target::Build))
        .await
        .unwrap_err();
    assert_eq!(err.api_code(), Some("unsupported_platform"), "{err}");
    assert!(err.to_string().contains("[ios]"), "{err}");
}

#[tokio::test]
async fn job_creation_on_an_android_only_worker_refuses_a_stored_ios_project() {
    let mut h = Harness::start_with(default_cfg(), registry_with_mock_platforms(&Platform::ALL)).await;
    {
        let api = ApiFixture::start(&h).await;
        api.client.register_project(MANIFEST_YAML).await.unwrap();
    }
    h.stop().await;
    let h2 = Harness::start_in(
        h.dir.clone(),
        default_cfg(),
        registry_with_mock_platforms(&[Platform::Android]),
    )
    .await;
    let api = ApiFixture::start(&h2).await;
    h2.db.grant_access(api.client_id, "native-fixture").await.unwrap();
    let err = api
        .client
        .create_job("p-ios", &job_request("native-fixture", Target::Build))
        .await
        .unwrap_err();
    assert_eq!(err.api_code(), Some("unsupported_platform"), "{err}");
    assert!(err.to_string().contains("[android]"), "{err}");
}

#[tokio::test]
async fn android_with_testflight_is_refused() {
    let (_h, api) = worker(&[Platform::Android]).await;
    let id = api.client.register_project(ANDROID_YAML).await.unwrap().id;
    let err = api
        .client
        .create_job("p-tf", &job_request(&id, Target::Testflight))
        .await
        .unwrap_err();
    assert_eq!(err.api_code(), Some("unsupported_target"), "{err}");
    assert!(err.to_string().contains("android"), "{err}");
}

#[test]
fn an_old_worker_info_without_platforms_means_ios() {
    let old = json!({
        "name": "w", "version": "0.1", "protocol_version": 1,
        "adapters": ["mock"], "frameworks": ["flutter"],
        "queue": {"queued": 0, "active": 0}, "disk_free_bytes": null, "uptime_secs": 1
    });
    let info: WorkerInfo = serde_json::from_value(old).unwrap();
    assert!(info.platforms.is_empty());
    assert_eq!(info.os, "");
    assert_eq!(info.effective_platforms(), vec![Platform::Ios]);
}

#[test]
fn openapi_documents_platforms_and_the_422_code() {
    let text = include_str!("../../../api/openapi.yaml");
    let doc: serde_json::Value = serde_norway::from_str(text).expect("openapi.yaml parses");
    let schemas = &doc["components"]["schemas"];
    let platforms = &schemas["WorkerInfo"]["properties"]["platforms"];
    assert_eq!(platforms["type"], "array");
    assert_eq!(platforms["items"]["enum"], json!(["ios", "android"]));
    assert_eq!(schemas["WorkerInfo"]["properties"]["os"]["type"], "string");
    assert_eq!(
        schemas["ProjectView"]["properties"]["platform"]["enum"],
        json!(["ios", "android"])
    );
    for path in ["/api/v1/projects", "/api/v1/jobs"] {
        let desc = doc["paths"][path]["post"]["responses"]["422"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(desc.contains("unsupported_platform"), "{path}: {desc}");
    }
}

#[tokio::test]
async fn re_registering_a_project_id_for_another_platform_is_refused() {
    let (_h, api) = worker(&Platform::ALL).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();
    let as_android = ANDROID_YAML.replace("my-flutter-app-android", "native-fixture");
    let err = api.client.register_project(&as_android).await.unwrap_err();
    assert_eq!(err.api_code(), Some("conflict"), "{err}");
    let msg = err.to_string();
    assert!(
        msg.contains("ios") && msg.contains("android") && msg.contains("distinct project id"),
        "{msg}"
    );
    // The stored manifest is untouched, and the same platform still re-registers.
    let listed = api.client.projects().await.unwrap();
    assert_eq!(listed[0].platform, Platform::Ios);
    api.client.register_project(MANIFEST_YAML).await.unwrap();
}

#[test]
fn openapi_documents_targets_and_the_export_ios_422() {
    let text = include_str!("../../../api/openapi.yaml");
    let doc: serde_json::Value = serde_norway::from_str(text).expect("openapi.yaml parses");
    let targets = &doc["components"]["schemas"]["WorkerInfo"]["properties"]["targets"];
    assert_eq!(targets["type"], "array");
    assert_eq!(targets["items"]["enum"], json!(["build", "testflight", "export-ios"]));
    let desc = doc["paths"]["/api/v1/jobs"]["post"]["responses"]["422"]["description"]
        .as_str()
        .unwrap_or_default();
    assert!(desc.contains("export-ios"), "{desc}");
}
