#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `jbb build --chain` against a Mac stand-in that runs the REAL Unity iOS adapter (with the fake `xcodebuild`), so the
//! build number is traced from the Mac's reservation into the IPA. Both workers listen on 127.0.0.1 with port 0 only.
//! The Windows stand-in runs the real exporter with the fake Editor; the last test (`#[ignore]`, `JBB_REAL_UNITY=1`)
//! swaps in the real Unity Editor.

use async_trait::async_trait;
use jbb_adapter_native_ios::NativeIosAdapter;
use jbb_adapter_unity::UnityAdapter;
use jbb_adapter_unity_export::UnityIosExportAdapter;
use jbb_client::{Profile, ProfileStore};
use jbb_core::{Framework, JobId, JobState, Platform, Target};
use jbb_integration_tests::{ApiFixture, Harness, default_cfg, fake_unity_path, native_cfg};
use jbb_orchestrator::{
    AdapterRegistry, Artifacts, BuildAdapter, BuildContext, BuildError, JobSpec, OrchestratorConfig,
};
use jbb_protocol::JobView;
use jbb_xcode::{IpaExpectation, verify_ipa};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const UNITY: &str = "6000.0.23f1";
const BUNDLE: &str = "com.example.unity";

fn manifest(bundle: &str, version: &str) -> String {
    format!(
        r#"schemaVersion: 1
project:
  id: unity-export-fixture
  name: Unity Export Fixture
  framework: unity
  bundleId: {bundle}
source:
  mode: unity-export
unity:
  projectVersion: {version}
build:
  version: "1.0.0"
  buildNumber: auto
  entry: Unity-iPhone.xcodeproj
  scheme: Unity-iPhone
signing:
  profileRef: jumbox-apple
  mode: automatic
distribution:
  target: build
"#
    )
}

/// The Mac's Unity adapter whose first `fail_builds` builds fail after the number was reserved (an Xcode error).
struct FlakyMac {
    inner: UnityAdapter,
    fail_builds: AtomicUsize,
}

#[async_trait]
impl BuildAdapter for FlakyMac {
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn requires_snapshot(&self) -> bool {
        self.inner.requires_snapshot()
    }
    fn timeout(&self) -> Option<Duration> {
        self.inner.timeout()
    }
    fn snapshot_limits(
        &self,
        job: &JobSpec,
        max: jbb_transfer::UnpackLimits,
    ) -> Result<jbb_transfer::UnpackLimits, BuildError> {
        self.inner.snapshot_limits(job, max)
    }
    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        self.inner.validate(ctx).await
    }
    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        self.inner.prepare(ctx).await
    }
    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let left = self.fail_builds.load(Ordering::SeqCst);
        if left > 0 {
            self.fail_builds.store(left - 1, Ordering::SeqCst);
            return Err(BuildError::failed("build_failed", "xcodebuild: ** ARCHIVE FAILED **"));
        }
        self.inner.build(ctx).await
    }
    async fn cleanup_secrets(&self, ctx: &BuildContext) -> bool {
        self.inner.cleanup_secrets(ctx).await
    }
}

struct Rig {
    exporter: Harness,
    exporter_api: ApiFixture,
    mac: Harness,
    mac_api: ApiFixture,
    config: tempfile::TempDir,
    project: tempfile::TempDir,
}

async fn rig_with(failing_builds: usize, editor: PathBuf, editor_version: &str, manifest_yaml: &str) -> Rig {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let cache = dir.path().join("jbb").join("cache").join("unity");
    let mut windows = AdapterRegistry::new();
    windows.register_exporter(
        Framework::Unity,
        Platform::Ios,
        Arc::new(UnityIosExportAdapter::new(cache)),
    );
    let mut cfg: OrchestratorConfig = default_cfg();
    cfg.tools.insert(format!("unity@{editor_version}"), editor);
    let exporter = Harness::start_in(dir, cfg, windows).await;
    let exporter_api = ApiFixture::start(&exporter).await;

    let mut macos = AdapterRegistry::new();
    macos.register(
        Framework::Unity,
        Platform::Ios,
        Arc::new(FlakyMac {
            inner: UnityAdapter::new(NativeIosAdapter::without_os_check()),
            fail_builds: AtomicUsize::new(failing_builds),
        }),
    );
    let mac = Harness::start_with(native_cfg(), macos).await;
    let mac_api = ApiFixture::start(&mac).await;

    let config = tempfile::tempdir().unwrap();
    let store = ProfileStore::new(config.path());
    for (name, api) in [("win", &exporter_api), ("mac", &mac_api)] {
        let profile = Profile {
            name: name.into(),
            url: api.url.clone(),
            ca_pem: None,
            fingerprint: None,
        };
        store.save(&profile, &api.token).unwrap();
    }
    let project = unity_project("", UNITY, manifest_yaml);
    Rig {
        exporter,
        exporter_api,
        mac,
        mac_api,
        config,
        project,
    }
}

async fn rig(failing_builds: usize) -> Rig {
    rig_with(failing_builds, fake_unity_path(), UNITY, &manifest(BUNDLE, UNITY)).await
}

fn unity_project(mode: &str, version: &str, manifest_yaml: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    std::fs::create_dir_all(p.join("ProjectSettings")).unwrap();
    std::fs::create_dir_all(p.join("Assets")).unwrap();
    std::fs::write(
        p.join("ProjectSettings/ProjectVersion.txt"),
        format!("m_EditorVersion: {version}\n"),
    )
    .unwrap();
    std::fs::write(p.join("ProjectSettings/FakeMode.txt"), mode).unwrap();
    std::fs::write(p.join("ProjectSettings/FakeBundleId.txt"), BUNDLE).unwrap();
    std::fs::write(p.join("buildbridge.yaml"), manifest_yaml).unwrap();
    d
}

async fn jbb(config: &Path, args: &[&str]) -> Output {
    let config = config.to_path_buf();
    let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_jbb"))
            .env_remove("JBB_TOKEN")
            .env_remove("JBB_TOKEN_FILE")
            .env_remove("JBB_URL")
            .env_remove("JBB_PROFILE")
            .env_remove("JBB_EXPORT_PROFILE")
            .env("JBB_CONFIG_DIR", config)
            .args(args)
            .output()
            .expect("run jbb")
    })
    .await
    .unwrap()
}

fn code(o: &Output) -> i32 {
    o.status.code().expect("exit code")
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn json(o: &Output) -> serde_json::Value {
    let out = String::from_utf8_lossy(&o.stdout);
    serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("stdout is not one JSON object ({e}): {out}"))
}

impl Rig {
    async fn chain_in(&self, dir: &Path, extra: &[&str]) -> Output {
        let dir = dir.to_str().unwrap().to_string();
        let mut args = vec![
            "--profile",
            "mac",
            "--json",
            "build",
            &dir,
            "--chain",
            "--export-profile",
            "win",
        ];
        args.extend_from_slice(extra);
        jbb(self.config.path(), &args).await
    }

    async fn chain(&self, extra: &[&str]) -> Output {
        self.chain_in(self.project.path(), extra).await
    }

    async fn resume(&self, id: &str, extra: &[&str]) -> Output {
        let mut args = vec!["--json", "build", "--chain", "--resume", id];
        args.extend_from_slice(extra);
        jbb(self.config.path(), &args).await
    }

    /// Oldest first.
    async fn mac_jobs(&self) -> Vec<JobView> {
        let mut jobs = self.mac_api.client.jobs(None, None, 50, None).await.unwrap().jobs;
        jobs.reverse(); // the API lists newest first
        jobs.sort_by_key(|j| j.created_at.clone());
        jobs
    }

    async fn export_jobs(&self) -> Vec<JobView> {
        let mut jobs = self.exporter_api.client.jobs(None, None, 50, None).await.unwrap().jobs;
        jobs.reverse(); // the API lists newest first
        jobs.sort_by_key(|j| j.created_at.clone());
        jobs
    }

    /// Downloads the Mac job's IPA and checks bundle id, version and build number in its Info.plist.
    async fn assert_ipa(&self, job: JobId, bundle: &str, build: u32) {
        let artifacts = self.mac_api.client.artifacts(job).await.unwrap().artifacts;
        let ipa = artifacts.iter().find(|a| a.kind == "ipa").expect("an ipa");
        let dest = self.config.path().join(format!("{job}.ipa"));
        self.mac_api.client.download_artifact(ipa, &dest).await.unwrap();
        verify_ipa(
            &dest,
            &IpaExpectation {
                bundle_id: bundle.into(),
                version: "1.0.0".into(),
                build: build.to_string(),
            },
        )
        .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_ipa_carries_the_number_the_mac_reserved_when_stage_2_was_created() {
    let r = rig(0).await;
    let out = r.chain(&[]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));

    let exports = r.export_jobs().await;
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].target, Target::ExportIos);
    assert_eq!(exports[0].build_number, None, "the exporter reserves nothing");
    let builds = r.mac_jobs().await;
    assert_eq!(builds.len(), 1);
    assert_eq!(builds[0].state, JobState::Completed);
    assert_eq!(builds[0].build_number, Some(1));
    // The number reached Info.plist through the Mac's build settings, not through the exported placeholder.
    r.assert_ipa(builds[0].id, BUNDLE, 1).await;
    // The export is the unmodified placeholder the Editor wrote; the exporter never knew the final number.
    let log = r
        .mac
        .events(builds[0].id)
        .await
        .into_iter()
        .map(|e| e.message)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        log.contains("unity: version/build now follow the build settings"),
        "{log}"
    );
    assert!(log.contains("verified unity-export-fixture-1.0.0-1.ipa"), "{log}");

    // A second chain on the same workers: the next number, one more export, still no number on the exporter.
    let out = r.chain(&[]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let builds = r.mac_jobs().await;
    assert_eq!(builds.len(), 2);
    assert_eq!(builds[1].build_number, Some(2));
    r.assert_ipa(builds[1].id, BUNDLE, 2).await;
    assert!(r.export_jobs().await.iter().all(|j| j.build_number.is_none()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_export_burns_no_number_on_either_worker() {
    let r = rig(0).await;
    let broken = unity_project("fail", UNITY, &manifest(BUNDLE, UNITY));
    let out = r.chain_in(broken.path(), &[]).await;
    assert_eq!(code(&out), 5, "stderr: {}", stderr(&out));
    assert_eq!(json(&out)["failed_stage"], "export");
    let exports = r.export_jobs().await;
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].state, JobState::Failed);
    assert_eq!(exports[0].build_number, None);
    assert!(r.mac_jobs().await.is_empty(), "stage 2 was never created");

    // The next good chain gets number 1 on the Mac and its IPA says so.
    let out = r.chain(&[]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let builds = r.mac_jobs().await;
    assert_eq!(builds.len(), 1);
    assert_eq!(builds[0].build_number, Some(1), "the failed export burned a number");
    r.assert_ipa(builds[0].id, BUNDLE, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_stage_build_reserves_the_next_number_and_does_not_export_again() {
    let r = rig(1).await;
    let out = r.chain(&[]).await;
    assert_eq!(code(&out), 5, "stderr: {}", stderr(&out));
    let result = json(&out);
    assert_eq!(result["failed_stage"], "build");
    let id = result["chain_id"].as_str().unwrap().to_string();
    let builds = r.mac_jobs().await;
    assert_eq!(builds.len(), 1);
    assert_eq!(builds[0].state, JobState::Failed);
    assert_eq!(
        builds[0].build_number,
        Some(1),
        "the failed build still spent its number"
    );

    let out = r.resume(&id, &["--retry-stage", "build"]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(r.export_jobs().await.len(), 1, "no second export");
    let builds = r.mac_jobs().await;
    assert_eq!(builds.len(), 2);
    assert_eq!(builds[1].state, JobState::Completed);
    assert_eq!(builds[1].build_number, Some(2));
    r.assert_ipa(builds[1].id, BUNDLE, 2).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_the_export_stops_the_chain_and_reserves_nothing() {
    let r = rig(0).await;
    let hung = unity_project("trace hang", UNITY, &manifest(BUNDLE, UNITY));
    let out = r.chain_in(hung.path(), &["--detach"]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let id = json(&out)["chain_id"].as_str().unwrap().to_string();

    // Wait until the fake Editor is really running, then cancel the export job on the Windows worker.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let job = loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the fake Editor never started: {:?}",
            r.export_jobs().await.iter().map(|j| j.state).collect::<Vec<_>>()
        );
        if let Some(j) = r.export_jobs().await.into_iter().next() {
            let lock = r
                .exporter
                .root
                .workspaces_dir()
                .join(j.id.to_string())
                .join("src/Temp/UnityLockfile");
            if j.state == JobState::Building && lock.exists() {
                break j;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    r.exporter_api.client.cancel(job.id).await.unwrap();
    assert_eq!(r.exporter.wait_terminal(job.id).await.state, JobState::Cancelled);

    let out = r.resume(&id, &[]).await;
    assert_eq!(code(&out), 8, "stderr: {}", stderr(&out));
    assert!(r.mac_jobs().await.is_empty(), "a cancelled export reaches no Mac");

    // Run the export again with the editor behaving: the Mac's first number is still 1.
    std::fs::write(hung.path().join("ProjectSettings/FakeMode.txt"), "").unwrap();
    let out = r.resume(&id, &["--retry-stage", "export"]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let builds = r.mac_jobs().await;
    assert_eq!(builds.len(), 1);
    assert_eq!(builds[0].build_number, Some(1));
    r.assert_ipa(builds[0].id, BUNDLE, 1).await;
}

/// The real Editor on the throwaway project of `JBB_E2E_UNITY_PROJECT` behind the same chain. Needs `JBB_REAL_UNITY=1`,
/// `JBB_E2E_UNITY_PROJECT` (copied without Library, never modified), `JBB_E2E_UNITY_EDITOR`, `JBB_E2E_UNITY_BUNDLE_ID`
/// and `JBB_E2E_WORK`. The Mac stand-in is still the fake `xcodebuild`, so only the export is real.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the Unity Editor with iOS Build Support; set JBB_REAL_UNITY=1"]
async fn real_unity_chain() {
    if std::env::var("JBB_REAL_UNITY").as_deref() != Ok("1") {
        eprintln!("skipped: JBB_REAL_UNITY is not 1");
        return;
    }
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} must be set"));
    let source = PathBuf::from(var("JBB_E2E_UNITY_PROJECT"));
    let editor = PathBuf::from(var("JBB_E2E_UNITY_EDITOR"));
    let bundle = var("JBB_E2E_UNITY_BUNDLE_ID");
    let work = PathBuf::from(var("JBB_E2E_WORK"));
    let version = jbb_unity_editor::read_project_version(&source).unwrap();

    let project_dir = work.join("unity_chain_project");
    if project_dir.exists() {
        std::fs::remove_dir_all(&project_dir).unwrap();
    }
    copy_project(&source, &project_dir);
    std::fs::write(project_dir.join("buildbridge.yaml"), manifest(&bundle, &version)).unwrap();

    let r = rig_with(0, editor, &version, &manifest(&bundle, &version)).await;
    let started = std::time::Instant::now();
    let out = r.chain_in(&project_dir, &[]).await;
    eprintln!("chain took {:?}\n{}", started.elapsed(), stderr(&out));
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let exports = r.export_jobs().await;
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].build_number, None);
    let builds = r.mac_jobs().await;
    assert_eq!(builds.len(), 1);
    assert_eq!(builds[0].build_number, Some(1));
    r.assert_ipa(builds[0].id, &bundle, 1).await;
}

/// A copy of a Unity project without `Library`, `Temp`, `Logs`, `Builds`, `obj` and `build`.
fn copy_project(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if matches!(
            name.as_str(),
            "Library" | "Temp" | "Logs" | "Builds" | "build" | "obj" | ".git" | "UserSettings"
        ) {
            continue;
        }
        let dest = to.join(&name);
        let path = e.path();
        if path.is_dir() {
            copy_project(&path, &dest);
        } else {
            std::fs::copy(&path, &dest).unwrap();
        }
    }
}
