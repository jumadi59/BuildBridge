#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Shared helpers for the integration tests.

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

/// Path to the `jbb-testproc` helper binary, building it on first use.
///
/// The path is taken from cargo's own JSON build output, so it is correct for
/// any target-dir / build-dir layout.
pub fn testproc_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "-p", "jbb-testproc", "--message-format=json"]);
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let out = cmd.output().expect("run cargo build for jbb-testproc");
        assert!(out.status.success(), "building jbb-testproc failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == "jbb-testproc")
            .find_map(|v| v["executable"].as_str().map(PathBuf::from))
            .expect("jbb-testproc executable in cargo output")
    })
    .clone()
}

use jbb_adapter_mock::{MockAdapter, MockSnapshotAdapter};
use jbb_adapter_native_ios::NativeIosAdapter;
use jbb_config::Manifest;
use jbb_core::{BuildNumberSpec, ClientId, Framework, JobId, JobState, Platform, Target};
use jbb_database::{Db, EventRecord, JobRecord, NewJob, NewProject};
use jbb_orchestrator::{AdapterRegistry, ManagedRoot, Orchestrator, OrchestratorConfig};
use jbb_security::Redactor;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::task::JoinHandle;

pub const MANIFEST_YAML: &str = r#"
schemaVersion: 1
project:
  id: native-fixture
  name: Native Fixture
  framework: native-ios
  bundleId: com.example.fixture
build:
  version: "1.0.0"
  buildNumber: auto
  entry: Fixture.xcodeproj
  scheme: Fixture
signing:
  profileRef: local
  mode: automatic
distribution:
  target: build
"#;

/// Path to the `jbb-fake-xcodebuild` test double, building it on first use.
pub fn fake_xcodebuild_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "-p", "jbb-fake-xcodebuild", "--message-format=json"]);
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let out = cmd.output().expect("run cargo build for jbb-fake-xcodebuild");
        assert!(out.status.success(), "building jbb-fake-xcodebuild failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == "jbb-fake-xcodebuild")
            .find_map(|v| v["executable"].as_str().map(PathBuf::from))
            .expect("jbb-fake-xcodebuild executable in cargo output")
    })
    .clone()
}

/// Path to the `jbb-fake-transporter` test double, building it on first use.
pub fn fake_transporter_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "-p", "jbb-fake-transporter", "--message-format=json"]);
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let out = cmd.output().expect("run cargo build for jbb-fake-transporter");
        assert!(out.status.success(), "building jbb-fake-transporter failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == "jbb-fake-transporter")
            .find_map(|v| v["executable"].as_str().map(PathBuf::from))
            .expect("jbb-fake-transporter executable in cargo output")
    })
    .clone()
}

/// Native iOS adapter (macOS check disabled) wired to the fake `xcodebuild`.
pub fn native_registry() -> AdapterRegistry {
    let mut r = AdapterRegistry::new();
    r.register(
        Framework::NativeIos,
        Platform::Ios,
        Arc::new(NativeIosAdapter::without_os_check()),
    );
    r
}

pub fn native_cfg() -> OrchestratorConfig {
    let mut cfg = default_cfg();
    cfg.tools.insert("xcodebuild".into(), fake_xcodebuild_path());
    cfg
}

pub fn registry_with_mock() -> AdapterRegistry {
    let mut r = AdapterRegistry::new();
    for f in Framework::ALL {
        for p in Platform::ALL {
            r.register(f, p, Arc::new(MockAdapter));
        }
    }
    r
}

/// The mock adapter claiming only the given platforms (a worker that builds Android only, say).
pub fn registry_with_mock_platforms(platforms: &[Platform]) -> AdapterRegistry {
    let mut r = AdapterRegistry::new();
    for f in Framework::ALL {
        for p in platforms {
            r.register(f, *p, Arc::new(MockAdapter));
        }
    }
    r
}

pub fn registry_with_snapshot_mock() -> AdapterRegistry {
    let mut r = AdapterRegistry::new();
    for f in Framework::ALL {
        for p in Platform::ALL {
            r.register(f, p, Arc::new(MockSnapshotAdapter));
        }
    }
    r
}

/// The snapshot mock with the one adapter option the real Unity adapter has (`snapshotLimits`, read by
/// [`jbb_adapter_unity::limits_from_options`]): a stand-in for the Mac's Unity adapter that needs no Xcode.
pub struct UnityLikeSnapshotAdapter;

/// The context without adapter options: the plain mock knows none of the Unity adapter's.
fn without_options(ctx: &jbb_orchestrator::BuildContext) -> jbb_orchestrator::BuildContext {
    let mut job = (*ctx.job).clone();
    job.adapter_options = serde_json::Value::Null;
    jbb_orchestrator::BuildContext {
        job: Arc::new(job),
        ..ctx.clone()
    }
}

#[async_trait::async_trait]
impl jbb_orchestrator::BuildAdapter for UnityLikeSnapshotAdapter {
    fn name(&self) -> &'static str {
        MockSnapshotAdapter.name()
    }

    fn requires_snapshot(&self) -> bool {
        true
    }

    fn snapshot_limits(
        &self,
        job: &jbb_orchestrator::JobSpec,
        max: jbb_transfer::UnpackLimits,
    ) -> Result<jbb_transfer::UnpackLimits, jbb_orchestrator::BuildError> {
        jbb_adapter_unity::limits_from_options(&job.adapter_options, max).map_err(jbb_orchestrator::BuildError::Invalid)
    }

    async fn validate(&self, ctx: &jbb_orchestrator::BuildContext) -> Result<(), jbb_orchestrator::BuildError> {
        jbb_adapter_unity::limits_from_options(&ctx.job.adapter_options, jbb_transfer::UnpackLimits::default())
            .map_err(jbb_orchestrator::BuildError::Invalid)?;
        MockSnapshotAdapter.validate(&without_options(ctx)).await
    }

    async fn prepare(&self, ctx: &jbb_orchestrator::BuildContext) -> Result<(), jbb_orchestrator::BuildError> {
        MockSnapshotAdapter.prepare(&without_options(ctx)).await
    }

    async fn build(
        &self,
        ctx: &jbb_orchestrator::BuildContext,
    ) -> Result<jbb_orchestrator::Artifacts, jbb_orchestrator::BuildError> {
        MockSnapshotAdapter.build(&without_options(ctx)).await
    }
}

/// Like [`registry_with_snapshot_mock`], with [`UnityLikeSnapshotAdapter`] for every framework and platform.
pub fn registry_with_unity_like_snapshot_mock() -> AdapterRegistry {
    let mut r = AdapterRegistry::new();
    for f in Framework::ALL {
        for p in Platform::ALL {
            r.register(f, p, Arc::new(UnityLikeSnapshotAdapter));
        }
    }
    r
}

/// A running agent core (database + orchestrator loop) in a temp directory.
pub struct Harness {
    pub dir: Arc<TempDir>,
    pub db: Db,
    pub root: ManagedRoot,
    pub orch: Orchestrator,
    pub client: ClientId,
    task: Option<JoinHandle<()>>,
}

pub fn default_cfg() -> OrchestratorConfig {
    let mut cfg = OrchestratorConfig {
        min_free_bytes: 0,
        poll_interval: Duration::from_millis(50),
        kill_grace: Duration::from_millis(500),
        ..OrchestratorConfig::default()
    };
    cfg.tools.insert("testproc".into(), testproc_path());
    cfg
}

impl Harness {
    pub async fn start() -> Self {
        Self::start_with(default_cfg(), registry_with_mock()).await
    }

    pub async fn start_with(cfg: OrchestratorConfig, adapters: AdapterRegistry) -> Self {
        let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
        Self::start_in(dir, cfg, adapters).await
    }

    /// Starts (or restarts) an agent core on an existing data directory.
    pub async fn start_in(dir: Arc<TempDir>, cfg: OrchestratorConfig, adapters: AdapterRegistry) -> Self {
        Self::start_in_hooked(dir, cfg, adapters, async |_: &Orchestrator, _: &Db, _: &ManagedRoot| {}).await
    }

    /// Like [`Harness::start_in`], but runs `hook` (e.g. to install a distributor or
    /// signing profile) after the orchestrator exists and before its loop starts, so
    /// start-up recovery already sees it.
    pub async fn start_in_hooked(
        dir: Arc<TempDir>,
        cfg: OrchestratorConfig,
        adapters: AdapterRegistry,
        hook: impl AsyncFnOnce(&Orchestrator, &Db, &ManagedRoot),
    ) -> Self {
        let root = ManagedRoot::init(&dir.path().join("jbb")).await.expect("root");
        let db = Db::open(&root.db_path()).await.expect("db");
        let client = match db.list_clients().await.expect("clients").first() {
            Some(c) => c.id,
            None => db.create_client("test").await.expect("client").0.id,
        };
        let manifest = Manifest::parse(MANIFEST_YAML).expect("manifest");
        db.upsert_project(&NewProject {
            id: manifest.project.id.clone(),
            name: manifest.project.name.clone(),
            framework: manifest.project.framework.to_string(),
            bundle_id: manifest.project.bundle_id.clone(),
            manifest_json: serde_json::to_string(&manifest).expect("json"),
            profile_ref: manifest.signing.profile_ref.clone(),
        })
        .await
        .expect("project");
        let orch = Orchestrator::new(db.clone(), adapters, root.clone(), cfg, Redactor::default());
        hook(&orch, &db, &root).await;
        let runner = orch.clone();
        let task = tokio::spawn(async move {
            let _ = runner.run().await;
        });
        Self {
            dir,
            db,
            root,
            orch,
            client,
            task: Some(task),
        }
    }

    /// Creates, commits and queues a job; returns its id.
    pub async fn submit(&self, adapter_options: serde_json::Value) -> JobId {
        let id = self.create(adapter_options).await;
        self.db.commit_job(id, None).await.expect("commit");
        self.orch.notify_queued();
        id
    }

    /// Creates a job without queueing it.
    pub async fn create(&self, adapter_options: serde_json::Value) -> JobId {
        let manifest = Manifest::parse(MANIFEST_YAML).expect("manifest");
        let config = serde_json::json!({ "manifest": manifest, "adapter_options": adapter_options });
        let key = JobId::new().to_string();
        let (job, _) = self
            .db
            .create_job(&NewJob {
                build_floor: 0,
                project_id: manifest.project.id,
                client_id: self.client,
                target: Target::Build,
                platform: jbb_core::Platform::Ios,
                version: manifest.build.version,
                build_number: match manifest.build.build_number {
                    BuildNumberSpec::Auto => None,
                    BuildNumberSpec::Fixed(n) => Some(n),
                },
                config_json: config.to_string(),
                snapshot_hash: None,
                idempotency_key: key.clone(),
                request_hash: key,
            })
            .await
            .expect("create job");
        job.id
    }

    pub async fn wait_for(&self, id: JobId, what: &str, pred: impl Fn(&JobRecord) -> bool) -> JobRecord {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let job = self.db.get_job(id).await.expect("get job");
            if pred(&job) {
                return job;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}; job is {} ({:?})",
                job.state,
                job.error_code
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub async fn wait_state(&self, id: JobId, state: JobState) -> JobRecord {
        self.wait_for(id, &format!("state {state}"), |j| j.state == state).await
    }

    pub async fn wait_terminal(&self, id: JobId) -> JobRecord {
        self.wait_for(id, "a terminal state", |j| j.state.is_terminal()).await
    }

    pub async fn events(&self, id: JobId) -> Vec<EventRecord> {
        self.db.list_events(id, 0, 100_000).await.expect("events")
    }

    /// Gracefully stops the orchestrator loop and waits for it.
    pub async fn stop(&mut self) {
        self.orch.shutdown();
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
        }
        self.db.close().await;
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.orch.shutdown();
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

/// True if a process with `pid` is currently alive.
pub fn process_alive(pid: u32) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let mut sys = System::new().expect("sysinfo");
    let pid = Pid::from_u32(pid);
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, ProcessRefreshKind::nothing());
    sys.process(pid).is_some()
}

/// Extracts `key=<number>` from a log line.
pub fn parse_pid(events: &[EventRecord], key: &str) -> Option<u32> {
    events.iter().find_map(|e| {
        let (_, rest) = e.message.split_once(&format!("{key}="))?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

use jbb_client::ApiClient;
use jbb_server::AppState;
use tokio_util::sync::CancellationToken;

/// A live HTTP server bound to an ephemeral loopback port.
pub struct ApiFixture {
    pub url: String,
    pub token: String,
    pub client: ApiClient,
    pub client_id: ClientId,
    shutdown: CancellationToken,
}

impl ApiFixture {
    pub async fn start(h: &Harness) -> Self {
        Self::start_with(h, |s| s).await
    }

    pub async fn start_with(h: &Harness, configure: impl FnOnce(AppState) -> AppState) -> Self {
        let (record, token) = h.db.create_client("api-test").await.expect("client");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let shutdown = CancellationToken::new();
        let state = configure(AppState::new(h.orch.clone(), "jbb-test-agent"));
        let token_for_server = shutdown.clone();
        tokio::spawn(async move {
            let _ = jbb_server::serve(listener, state, token_for_server).await;
        });
        let client = ApiClient::new(&url, &token).expect("api client");
        Self {
            url,
            token,
            client,
            client_id: record.id,
            shutdown,
        }
    }

    /// Stops the HTTP server (graceful shutdown).
    pub fn stop_server(&self) {
        self.shutdown.cancel();
    }

    /// A raw reqwest client for protocol-level assertions.
    pub fn raw(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest")
    }
}

impl Drop for ApiFixture {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Re-exports so black-box tests need no extra dependencies.
pub mod ids {
    pub use jbb_core::{JobId, JobState};
}

/// A live HTTPS server (private CA) bound to an ephemeral loopback port.
pub struct TlsFixture {
    pub url: String,
    pub material: jbb_server::TlsMaterial,
    pub tls_dir: TempDir,
    shutdown: CancellationToken,
}

impl TlsFixture {
    pub async fn start(h: &Harness) -> Self {
        Self::start_on(h, "127.0.0.1").await
    }

    /// Listens on `bind_ip` (e.g. `0.0.0.0`) but the URL still names 127.0.0.1, the only address
    /// the certificate is issued for.
    pub async fn start_on(h: &Harness, bind_ip: &str) -> Self {
        let tls_dir = tempfile::tempdir().expect("tls dir");
        let material = jbb_server::TlsMaterial::load_or_create(tls_dir.path(), &[]).expect("tls material");
        let listener = tokio::net::TcpListener::bind(format!("{bind_ip}:0"))
            .await
            .expect("bind");
        let url = format!("https://127.0.0.1:{}", listener.local_addr().expect("addr").port());
        let shutdown = CancellationToken::new();
        let state = AppState::new(h.orch.clone(), "jbb-tls-agent").with_tls(&material);
        let (m, s) = (material.clone(), shutdown.clone());
        tokio::spawn(async move {
            let _ = jbb_server::serve_tls(listener, state, &m, s).await;
        });
        Self {
            url,
            material,
            tls_dir,
            shutdown,
        }
    }
}

impl Drop for TlsFixture {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Path to the `jbb-fake-unity` test double, building it on first use.
pub fn fake_unity_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "-p", "jbb-fake-unity", "--message-format=json"]);
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let out = cmd.output().expect("run cargo build for jbb-fake-unity");
        assert!(out.status.success(), "building jbb-fake-unity failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == "jbb-fake-unity")
            .find_map(|v| v["executable"].as_str().map(PathBuf::from))
            .expect("jbb-fake-unity executable in cargo output")
    })
    .clone()
}

/// Unity adapter (macOS check disabled) wired to the fake `xcodebuild`.
pub fn unity_registry() -> AdapterRegistry {
    let mut r = AdapterRegistry::new();
    r.register(
        Framework::Unity,
        Platform::Ios,
        Arc::new(jbb_adapter_unity::UnityAdapter::new(
            NativeIosAdapter::without_os_check(),
        )),
    );
    r
}

pub const UNITY_MANIFEST_YAML: &str = r#"
schemaVersion: 1
project:
  id: unity-fixture
  name: Unity Fixture
  framework: unity
  bundleId: com.example.unity
source:
  mode: unity-export
unity:
  projectVersion: 6000.0.23f1
build:
  version: "1.0.0"
  buildNumber: auto
  entry: Unity-iPhone.xcodeproj
  scheme: Unity-iPhone
signing:
  profileRef: local
  mode: automatic
distribution:
  target: build
"#;

/// Path to the `jbb-fake-flutter` test double (also used as `pod`), building it on first use.
pub fn fake_flutter_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "-p", "jbb-fake-flutter", "--message-format=json"]);
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let out = cmd.output().expect("run cargo build for jbb-fake-flutter");
        assert!(out.status.success(), "building jbb-fake-flutter failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == "jbb-fake-flutter")
            .find_map(|v| v["executable"].as_str().map(PathBuf::from))
            .expect("jbb-fake-flutter executable in cargo output")
    })
    .clone()
}

/// Flutter adapter (macOS check disabled) wired to the fake `xcodebuild`.
pub fn flutter_registry() -> AdapterRegistry {
    let mut r = AdapterRegistry::new();
    r.register(
        Framework::Flutter,
        Platform::Ios,
        Arc::new(jbb_adapter_flutter::FlutterAdapter::new(
            NativeIosAdapter::without_os_check(),
        )),
    );
    r
}

pub const FLUTTER_MANIFEST_YAML: &str = r#"
schemaVersion: 1
project:
  id: flutter-fixture
  name: Flutter Fixture
  framework: flutter
  bundleId: com.example.flutterfx
toolchain:
  flutter: project-pinned
build:
  version: "1.0.0"
  buildNumber: auto
  entry: ios/Runner.xcworkspace
  scheme: Runner
signing:
  profileRef: local
  mode: automatic
distribution:
  target: build
"#;

/// Installs the fake flutter as `<dir>/<version>/bin/flutter` with a `version` file and returns its path.
pub fn install_fake_sdk(dir: &std::path::Path, dir_name: &str, version: &str) -> PathBuf {
    let bin = dir.join(dir_name).join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join(if cfg!(windows) { "flutter.exe" } else { "flutter" });
    std::fs::copy(fake_flutter_path(), &exe).unwrap();
    std::fs::create_dir_all(bin.join("cache")).unwrap();
    std::fs::write(
        bin.join("cache/flutter.version.json"),
        format!("{{\"frameworkVersion\":\"{version}\",\"channel\":\"stable\"}}"),
    )
    .unwrap();
    exe
}

/// KMP adapter (macOS check disabled) wired to the fake `xcodebuild`.
pub fn kmp_registry() -> AdapterRegistry {
    let mut r = AdapterRegistry::new();
    r.register(
        Framework::Kmp,
        Platform::Ios,
        Arc::new(jbb_adapter_kmp::KmpAdapter::new(NativeIosAdapter::without_os_check())),
    );
    r
}

pub const KMP_MANIFEST_YAML: &str = r#"
schemaVersion: 1
project:
  id: kmp-fixture
  name: Kmp Fixture
  framework: kmp
  bundleId: com.example.kmpfx
toolchain:
  jdk: project-pinned
build:
  version: "1.0.0"
  buildNumber: auto
  entry: iosApp/iosApp.xcodeproj
  scheme: iosApp
  dependencyMode: direct
signing:
  profileRef: local
  mode: automatic
distribution:
  target: build
"#;

/// A directory that looks like a JAVA_HOME (`bin/java`).
pub fn fake_java_home(dir: &std::path::Path, name: &str) -> PathBuf {
    let home = dir.join(name);
    std::fs::create_dir_all(home.join("bin")).unwrap();
    std::fs::write(
        home.join("bin").join(if cfg!(windows) { "java.exe" } else { "java" }),
        b"x",
    )
    .unwrap();
    home
}

/// SHA-256 of the certificate `jbb-fake-gradle` reports for `keytool -list` and signs its artifacts with.
pub const FAKE_GRADLE_CERT_SHA256: &str = "4cf02172d01047638f7053b1364863cfbaae60764e1fee7c8b16493626c0f15a";

/// Path to the `jbb-fake-gradle` binary (the stand-in for java+Gradle, bundletool, apksigner, aapt2 and keytool),
/// building it on first use.
pub fn fake_gradle_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "-p", "jbb-fake-gradle", "--message-format=json"]);
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let out = cmd.output().expect("run cargo build for jbb-fake-gradle");
        assert!(out.status.success(), "building jbb-fake-gradle failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == "jbb-fake-gradle")
            .find_map(|v| v["executable"].as_str().map(PathBuf::from))
            .expect("jbb-fake-gradle executable in cargo output")
    })
    .clone()
}
