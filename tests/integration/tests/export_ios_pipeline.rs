#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `export-ios` through the real pipeline with a fake exporter (the mock adapter, publishing an `xcode-project`):
//! publication, no Apple call, the per-target timeout, cancel, retry and pruning without a backup.

use async_trait::async_trait;
use jbb_adapter_mock::MockAdapter;
use jbb_core::{Framework, JobId, JobState, Platform, Target};
use jbb_integration_tests::{
    ApiFixture, Harness, MANIFEST_YAML, default_cfg, parse_pid, process_alive, registry_with_mock_platforms,
};
use jbb_orchestrator::{
    AdapterRegistry, ArtifactKind, Artifacts, BuildAdapter, BuildContext, BuildError, DeployContext, DistError,
    Distributor, OrchestratorConfig,
};
use jbb_protocol::CreateJobRequest;
use jbb_storage::{Storage, StorageConfig};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// The mock adapter publishing its artifact as an exported Xcode project, declaring `declared` as its timeout.
struct FakeExporter {
    declared: Option<Duration>,
}

#[async_trait]
impl BuildAdapter for FakeExporter {
    fn name(&self) -> &'static str {
        "fake-exporter"
    }
    fn timeout(&self) -> Option<Duration> {
        self.declared
    }
    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        MockAdapter.validate(ctx).await
    }
    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        MockAdapter.prepare(ctx).await
    }
    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let mut out = MockAdapter.build(ctx).await?;
        for item in &mut out.items {
            item.kind = ArtifactKind::XcodeProject;
        }
        Ok(out)
    }
}

/// A distributor that counts every Apple-facing call it receives.
#[derive(Default)]
struct CountingDistributor(AtomicUsize);

impl CountingDistributor {
    fn hit(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl Distributor for CountingDistributor {
    async fn check_target(&self, _: &str, _: Option<&str>) -> Result<(), DistError> {
        self.hit();
        Ok(())
    }
    async fn highest_build_number(&self, _: &str, _: &str) -> Result<u32, DistError> {
        self.hit();
        Ok(0)
    }
    async fn build_number_taken(&self, _: &str, _: &str, _: &str, _: u32) -> Result<bool, DistError> {
        self.hit();
        Ok(false)
    }
    async fn deploy(&self, _: DeployContext) {
        self.hit();
    }
    async fn doctor(&self) -> Vec<(String, bool, String)> {
        self.hit();
        Vec::new()
    }
}

fn registry(declared: Option<Duration>) -> AdapterRegistry {
    let mut r = registry_with_mock_platforms(&[Platform::Android]);
    r.register_exporter(Framework::NativeIos, Platform::Ios, Arc::new(FakeExporter { declared }));
    r
}

fn export_request(options: serde_json::Value) -> CreateJobRequest {
    CreateJobRequest {
        project_id: "native-fixture".into(),
        target: Target::ExportIos,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(options),
    }
}

async fn setup(cfg: OrchestratorConfig, declared: Option<Duration>) -> (Harness, ApiFixture) {
    setup_with(cfg, registry(declared)).await
}

async fn setup_with(cfg: OrchestratorConfig, registry: AdapterRegistry) -> (Harness, ApiFixture) {
    let h = Harness::start_with(cfg, registry).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();
    (h, api)
}

async fn start_export(h: &Harness, api: &ApiFixture, key: &str, options: serde_json::Value) -> JobId {
    let (view, _) = api.client.create_job(key, &export_request(options)).await.unwrap();
    api.client.commit_job(view.id, None).await.unwrap();
    h.orch.notify_queued();
    view.id
}

#[tokio::test]
async fn a_completed_export_has_one_hashed_xcode_project_and_never_calls_apple() {
    let dist = Arc::new(CountingDistributor::default());
    let h = Harness::start_in_hooked(Arc::new(tempfile::tempdir().unwrap()), default_cfg(), registry(None), {
        let dist = dist.clone();
        async move |orch: &jbb_orchestrator::Orchestrator, _: &_, _: &_| orch.set_distributor(dist)
    })
    .await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();

    let id = start_export(&h, &api, "k1", json!({"artifact_bytes": 2048})).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Completed, "{:?}", job.error_message);
    assert_eq!(job.build_number, None);

    let list = api.client.artifacts(id).await.unwrap().artifacts;
    assert_eq!(list.len(), 1, "{list:?}");
    let a = &list[0];
    assert_eq!(a.kind, "xcode-project");
    assert_eq!(a.size, 2048);
    let stored = std::fs::read(h.root.artifacts_dir().join(id.to_string()).join(&a.name)).unwrap();
    assert_eq!(a.sha256, hex::encode(Sha256::digest(&stored)));

    // The job went through the build stages only: no hand-over to distribution, whatever a distributor is installed.
    let states: Vec<String> = h.events(id).await.into_iter().map(|e| e.stage).collect();
    assert!(
        !states
            .iter()
            .any(|s| s == JobState::Uploading.as_str() || s == JobState::TestflightReady.as_str()),
        "{states:?}"
    );
    assert_eq!(dist.0.load(Ordering::SeqCst), 0, "an export must make no Apple call");

    // It downloads and verifies like any artifact.
    let dest = h.dir.path().join("downloaded.bin");
    api.client.download_artifact(a, &dest).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), stored);
}

#[tokio::test]
async fn an_export_runs_under_the_exporters_timeout_and_other_targets_keep_the_generic_one() {
    let mut cfg = default_cfg();
    cfg.job_timeout = Duration::from_millis(600);
    // The exporter declares a longer limit: a 1.5 s export completes although the generic limit is 0.6 s.
    // (This worker also builds iOS with the mock, to show the same hold times out as a build job.)
    let mut both = registry(Some(Duration::from_secs(20)));
    both.register(Framework::NativeIos, Platform::Ios, Arc::new(MockAdapter));
    let (h, api) = setup_with(cfg.clone(), both).await;
    let ok = start_export(&h, &api, "k-long", json!({"hold_ms": 1500})).await;
    assert_eq!(h.wait_terminal(ok).await.state, JobState::Completed);
    // The same hold under the generic limit (a build job) times out.
    let build = h.submit(json!({"hold_ms": 1500})).await;
    let job = h.wait_terminal(build).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("timeout"));

    // An exporter that declares nothing is bound by the generic limit.
    let (h2, api2) = setup(cfg.clone(), None).await;
    let slow = start_export(&h2, &api2, "k-none", json!({"hold_ms": 1500})).await;
    let job = h2.wait_terminal(slow).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("timeout"));

    // A declared limit is also a ceiling: shorter than the generic one, it wins.
    cfg.job_timeout = Duration::from_secs(60);
    let (h3, api3) = setup(cfg, Some(Duration::from_millis(600))).await;
    let cut = start_export(&h3, &api3, "k-short", json!({"hold_ms": 1500})).await;
    assert_eq!(h3.wait_terminal(cut).await.error_code.as_deref(), Some("timeout"));
}

#[tokio::test]
async fn cancelling_an_export_kills_the_editor_process_tree() {
    let (h, api) = setup(default_cfg(), None).await;
    let id = start_export(
        &h,
        &api,
        "k-cancel",
        json!({"lines": 1, "exec": {"tool": "testproc", "args": ["spawn-child", "300"]}}),
    )
    .await;
    let (parent, child) = loop {
        let events = h.events(id).await;
        if let (Some(c), Some(p)) = (parse_pid(&events, "child_pid"), parse_pid(&events, "parent_pid")) {
            break (p, c);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(process_alive(parent) && process_alive(child));
    api.client.cancel(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await.state, JobState::Cancelled);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while (process_alive(parent) || process_alive(child)) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!process_alive(parent), "the exporter process survived the cancel");
    assert!(!process_alive(child), "its child survived the cancel");
    assert!(api.client.artifacts(id).await.unwrap().artifacts.is_empty());
}

#[tokio::test]
async fn retrying_a_failed_export_runs_a_new_export_without_a_reservation() {
    let (h, api) = setup(default_cfg(), None).await;
    let failed = start_export(&h, &api, "k-f", json!({"fail_at": "build"})).await;
    assert_eq!(h.wait_terminal(failed).await.state, JobState::Failed);
    let retried = api.client.retry(failed, None).await.unwrap();
    assert_ne!(retried.id, failed);
    assert_eq!(retried.target, Target::ExportIos);
    assert_eq!(retried.build_number, None);
    // The retry reuses the failed job's options (the injected failure), so it fails the same way; a clean
    // export of the same project still completes and no number was spent by any of them.
    assert_eq!(h.wait_terminal(retried.id).await.state, JobState::Failed);
    let ok = start_export(&h, &api, "k-ok", json!({})).await;
    assert_eq!(h.wait_terminal(ok).await.state, JobState::Completed);
    let next = h.create(json!({})).await;
    assert_eq!(h.db.get_job(next).await.unwrap().build_number, Some(1));
}

/// A job is `completed` before its pipeline removes the workspace; a prune plan made in that gap would list the
/// workspace as a leftover. Wait until it is gone so a plan sees only what the test means it to see.
async fn wait_workspace_gone(h: &Harness, id: JobId) {
    let dir = h.root.workspaces_dir().join(id.to_string());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while dir.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the workspace of {id} was never removed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_pruned_export_needs_no_backup_and_is_gone_with_a_clear_message() {
    let (h, api) = setup(default_cfg(), None).await;
    let mut ids = Vec::new();
    for i in 0..3 {
        let id = start_export(&h, &api, &format!("k-{i}"), json!({"artifact_bytes": 64})).await;
        assert_eq!(h.wait_terminal(id).await.state, JobState::Completed);
        wait_workspace_gone(&h, id).await;
        ids.push(id);
    }
    // No backup destination at all; keep the newest 2 and an age limit far away.
    let storage = Storage::new(
        h.db.clone(),
        h.root.path().to_path_buf(),
        StorageConfig {
            backup_dir: None,
            keep_xcode_projects: 2,
            xcode_project_ttl: Duration::from_secs(30 * 24 * 3600),
            ..StorageConfig::default()
        },
    );
    let now = time::OffsetDateTime::now_utc();
    let plan = storage.prune_at(true, now).await;
    assert_eq!(plan.items.len(), 1, "{plan:?}");
    assert_eq!(plan.items[0].job_id, Some(ids[0]));
    assert_eq!(plan.items[0].kind, "xcode-project");

    let run = storage.prune_at(false, now).await;
    assert_eq!((run.removed, run.failed.len()), (1, 0), "{run:?}");
    let oldest = &api.client.artifacts(ids[0]).await.unwrap().artifacts[0];
    assert!(oldest.pruned);
    let err = api
        .client
        .download_artifact(oldest, &h.dir.path().join("x.bin"))
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("pruned") && text.contains("export again"), "{text}");
    // The newer ones are untouched and still download.
    let newest = &api.client.artifacts(ids[2]).await.unwrap().artifacts[0];
    assert!(!newest.pruned);
    api.client
        .download_artifact(newest, &h.dir.path().join("y.bin"))
        .await
        .unwrap();
}
