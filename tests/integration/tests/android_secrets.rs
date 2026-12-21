#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Android keystore secrets never leave the worker: a job whose tool echoes the passwords has them
//! masked in the stored events, the error message and every API response. Needs a JDK `keytool`
//! to create the throwaway keystore; skipped without one.

use async_trait::async_trait;
use jbb_core::{JobState, Platform, Target};
use jbb_integration_tests::{ApiFixture, Harness, default_cfg};
use jbb_orchestrator::{
    AdapterRegistry, AndroidKeystoreSecrets, Artifacts, BuildAdapter, BuildContext, BuildError, RunSpec,
};
use jbb_protocol::CreateJobRequest;
use jbb_signing::android::AndroidKeystoreStore;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const ANDROID_YAML: &str = include_str!("../../../configs/examples/flutter-android.yaml");
const STORE_PW: &str = "Store-Pw-7391-xq";
const KEY_PW: &str = "Key-Pw-5528-zv";
const ALIAS: &str = "release-alias-77";

fn keytool() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "keytool.exe" } else { "keytool" };
    if let Some(h) = std::env::var_os("JAVA_HOME") {
        let p = Path::new(&h).join("bin").join(exe);
        if p.is_file() {
            return Some(p);
        }
    }
    std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path).map(|d| d.join(exe)).find(|p| p.is_file()))
}

/// Pretends to be Gradle: echoes every secret through the real runner, then fails with them in the message.
struct EchoingAdapter {
    root: PathBuf,
}

#[async_trait]
impl BuildAdapter for EchoingAdapter {
    fn name(&self) -> &'static str {
        "echoing"
    }
    async fn validate(&self, _: &BuildContext) -> Result<(), BuildError> {
        Ok(())
    }
    async fn prepare(&self, _: &BuildContext) -> Result<(), BuildError> {
        Ok(())
    }
    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let s = AndroidKeystoreStore::new(&self.root)
            .load(&ctx.job.manifest.signing.profile_ref)
            .map_err(|e| BuildError::failed("internal", e.to_string()))?;
        let line = format!(
            "gradle -Pandroid.injected.signing.store.password={} -Pkey.password={} alias={} file={}",
            s.store_password,
            s.key_password,
            s.alias,
            s.keystore_path.display()
        );
        ctx.events.info(&format!("adapter says: {line}")).await;
        ctx.runner
            .run(
                RunSpec::new("testproc").args(["print", line.as_str()]),
                &ctx.events,
                &ctx.cancel,
            )
            .await?;
        Err(BuildError::failed("build_failed", format!("signing failed: {line}")))
    }
}

struct Run {
    h: Harness,
    api: ApiFixture,
    job: jbb_core::JobId,
    keystore_path: String,
}

async fn run_job(with_secret_source: bool) -> Option<Run> {
    let kt = keytool()?;
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let root = dir.path().join("jbb");
    // The throwaway keystore: created by keytool, then stored through the real store.
    let gen_dir = tempfile::tempdir().unwrap();
    let file = gen_dir.path().join("upload.jks");
    let st = Command::new(&kt)
        .args([
            "-genkeypair",
            "-keyalg",
            "RSA",
            "-keysize",
            "2048",
            "-validity",
            "30",
            "-dname",
            "CN=jbb test",
        ])
        .args([
            "-storetype",
            "JKS",
            "-alias",
            ALIAS,
            "-storepass",
            STORE_PW,
            "-keypass",
            KEY_PW,
            "-keystore",
        ])
        .arg(&file)
        .output()
        .unwrap();
    assert!(st.status.success());
    // The record lives in the managed root, which the harness creates; create it first.
    jbb_orchestrator::ManagedRoot::init(&root).await.unwrap();
    let store = AndroidKeystoreStore::new(&root);
    store
        .add(
            "example-android",
            &std::fs::read(&file).unwrap(),
            ALIAS,
            STORE_PW,
            Some(KEY_PW),
            &kt,
        )
        .unwrap();
    let secrets = store.load("example-android").unwrap();
    let keystore_path = secrets.keystore_path.to_string_lossy().into_owned();

    let mut registry = AdapterRegistry::new();
    registry.register(
        jbb_core::Framework::Flutter,
        Platform::Android,
        Arc::new(EchoingAdapter { root: root.clone() }),
    );
    let root2 = root.clone();
    let h = Harness::start_in_hooked(dir, default_cfg(), registry, async move |orch, _, _| {
        if with_secret_source {
            orch.set_secret_source(Arc::new(AndroidKeystoreSecrets::new(&root2)));
        }
    })
    .await;
    let api = ApiFixture::start(&h).await;
    let project = api.client.register_project(ANDROID_YAML).await.unwrap();
    let req = CreateJobRequest {
        project_id: project.id,
        target: Target::Build,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(json!({})),
    };
    let (job, _) = api.client.create_job("k1", &req).await.unwrap();
    api.client.commit_job(job.id, None).await.unwrap();
    let rec = h.wait_terminal(job.id).await;
    assert_eq!(rec.state, JobState::Failed, "{rec:?}");
    Some(Run {
        job: job.id,
        h,
        api,
        keystore_path,
    })
}

async fn api_surface(r: &Run) -> String {
    let raw = r.api.raw();
    let mut all = String::new();
    for path in [
        "/api/v1/worker".to_string(),
        "/api/v1/projects".to_string(),
        format!("/api/v1/jobs/{}", r.job),
        format!("/api/v1/jobs/{}/events?after=0&limit=1000", r.job),
        "/api/v1/jobs".to_string(),
    ] {
        let resp = raw
            .get(format!("{}{path}", r.api.url))
            .bearer_auth(&r.api.token)
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{path}: {}", resp.status());
        all.push_str(&resp.text().await.unwrap());
    }
    all.push_str(&serde_json::to_string(&r.api.client.doctor().await.unwrap()).unwrap());
    all
}

fn secret_needles(r: &Run) -> Vec<String> {
    vec![STORE_PW.into(), KEY_PW.into(), ALIAS.into(), r.keystore_path.clone()]
}

#[tokio::test]
async fn echoed_keystore_secrets_are_masked_in_events_errors_and_the_api() {
    let Some(r) = run_job(true).await else {
        eprintln!("skipped: no keytool (set JAVA_HOME)");
        return;
    };
    let events = r.h.events(r.job).await;
    assert!(events.iter().any(|e| e.message.contains("adapter says")), "{events:#?}");
    assert!(
        events.iter().any(|e| e.message.contains("gradle -P")),
        "tool output present"
    );
    let job = r.h.db.get_job(r.job).await.unwrap();
    let stored = format!("{events:?} {:?}", job.error_message);
    for needle in secret_needles(&r) {
        assert!(!stored.contains(&needle), "{needle} leaked in stored rows: {stored}");
    }
    assert!(stored.contains("***"));
    let surface = api_surface(&r).await;
    let surface_check = surface.replace('\\', "/");
    for needle in secret_needles(&r) {
        let needle = needle.replace('\\', "/");
        assert!(!surface_check.contains(&needle), "{needle} leaked in the API surface");
    }
}

#[tokio::test]
async fn without_the_per_job_redactor_the_same_job_leaks_proving_the_test_is_meaningful() {
    let Some(r) = run_job(false).await else { return };
    let events = r.h.events(r.job).await;
    assert!(format!("{events:?}").contains(STORE_PW) && format!("{events:?}").contains(KEY_PW));
}

#[tokio::test]
async fn android_secrets_are_not_registered_for_ios_jobs() {
    use jbb_orchestrator::JobSecretSource;
    let d = tempfile::tempdir().unwrap();
    let src = AndroidKeystoreSecrets::new(d.path());
    let m = jbb_config::Manifest::parse(jbb_integration_tests::MANIFEST_YAML).unwrap();
    assert!(src.secrets_for(&m).await.is_empty());
    assert!(src.passwords_for(&m).await.is_empty());
    let a = jbb_config::Manifest::parse(ANDROID_YAML).unwrap();
    assert!(
        src.secrets_for(&a).await.is_empty(),
        "unknown keystore means nothing to register"
    );
}

/// A secret source whose store cannot be read for the first `fail_first` loads (a transient DPAPI failure).
struct FlakySource {
    fail_first: usize,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl jbb_orchestrator::JobSecretSource for FlakySource {
    async fn secrets_for(&self, _: &jbb_config::Manifest) -> Vec<String> {
        Vec::new()
    }
    async fn load(&self, _: &jbb_config::Manifest) -> Result<jbb_orchestrator::JobSecretValues, String> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n < self.fail_first {
            Err("the signing profile `example-android` exists but could not be read".into())
        } else {
            Ok(jbb_orchestrator::JobSecretValues {
                secrets: Vec::new(),
                passwords: vec![STORE_PW.into()],
            })
        }
    }
}

struct CountingAdapter(Arc<std::sync::atomic::AtomicUsize>);

#[async_trait]
impl BuildAdapter for CountingAdapter {
    fn name(&self) -> &'static str {
        "counting"
    }
    async fn validate(&self, _: &BuildContext) -> Result<(), BuildError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn prepare(&self, _: &BuildContext) -> Result<(), BuildError> {
        Ok(())
    }
    async fn build(&self, _: &BuildContext) -> Result<Artifacts, BuildError> {
        Err(BuildError::failed("build_failed", "stop here"))
    }
}

/// Runs one Android job against `source`; returns the job and how often the adapter was reached.
async fn run_with_source(source: FlakySource) -> (jbb_database::JobRecord, usize, usize) {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let reached = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut registry = AdapterRegistry::new();
    registry.register(
        jbb_core::Framework::Flutter,
        Platform::Android,
        Arc::new(CountingAdapter(reached.clone())),
    );
    let source = Arc::new(source);
    let s2 = source.clone();
    let h = Harness::start_in_hooked(dir, default_cfg(), registry, async move |orch, _, _| {
        orch.set_secret_source(s2);
    })
    .await;
    let api = ApiFixture::start(&h).await;
    let project = api.client.register_project(ANDROID_YAML).await.unwrap();
    let req = CreateJobRequest {
        project_id: project.id,
        target: Target::Build,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(json!({})),
    };
    let (job, _) = api.client.create_job("k1", &req).await.unwrap();
    api.client.commit_job(job.id, None).await.unwrap();
    let rec = h.wait_terminal(job.id).await;
    (
        rec,
        reached.load(std::sync::atomic::Ordering::SeqCst),
        source.calls.load(std::sync::atomic::Ordering::SeqCst),
    )
}

#[tokio::test]
async fn a_signing_profile_that_cannot_be_read_fails_the_job_before_anything_is_built() {
    // Never readable: the job fails in preflight, the adapter is never reached, the message holds no secret.
    let (rec, reached, calls) = run_with_source(FlakySource {
        fail_first: usize::MAX,
        calls: Default::default(),
    })
    .await;
    assert_eq!(rec.state, JobState::Failed, "{rec:?}");
    assert_eq!(reached, 0, "no build may start without the job's passwords");
    assert!(calls >= 2, "the load is retried ({calls} tries)");
    assert_eq!(rec.error_code.as_deref(), Some("preflight_failed"), "{rec:?}");
    let msg = rec.error_message.clone().unwrap_or_default();
    assert!(msg.contains("could not be read") && !msg.contains(STORE_PW), "{msg}");
}

#[tokio::test]
async fn a_transient_failure_to_read_the_signing_profile_is_retried() {
    let (rec, reached, calls) = run_with_source(FlakySource {
        fail_first: 2,
        calls: Default::default(),
    })
    .await;
    assert_eq!(calls, 3);
    assert_eq!(reached, 1, "the job ran once the profile could be read");
    assert_eq!(rec.error_code.as_deref(), Some("build_failed"), "{rec:?}");
}

/// Plays an adapter whose `build` writes a secret-bearing file and then hangs, so the job times out and the
/// pipeline drops the future; the adapter's own cleanup lives only in `cleanup_secrets`.
struct DroppedBuildAdapter {
    cleaned: Arc<std::sync::atomic::AtomicBool>,
    cleanup_hangs: bool,
}

#[async_trait]
impl BuildAdapter for DroppedBuildAdapter {
    fn name(&self) -> &'static str {
        "dropped"
    }
    async fn validate(&self, _: &BuildContext) -> Result<(), BuildError> {
        Ok(())
    }
    async fn prepare(&self, _: &BuildContext) -> Result<(), BuildError> {
        Ok(())
    }
    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let gen_dir = ctx.workspace.src_dir().join("Temp");
        tokio::fs::create_dir_all(&gen_dir).await?;
        tokio::fs::write(gen_dir.join("build.gradle"), "storePassword 'hunter2-hunter2'").await?;
        // Never returns: the job's deadline drops this future.
        std::future::pending::<()>().await;
        unreachable!()
    }
    async fn cleanup_secrets(&self, ctx: &BuildContext) -> bool {
        if self.cleanup_hangs {
            std::future::pending::<()>().await;
        }
        let _ = tokio::fs::remove_dir_all(ctx.workspace.src_dir().join("Temp")).await;
        self.cleaned.store(true, std::sync::atomic::Ordering::SeqCst);
        true
    }
}

/// The temp dir is returned so the caller keeps it alive while it inspects the workspace (dropping it deletes the
/// root; on Windows that deletion quietly fails while files are open, on macOS and Linux it succeeds).
async fn run_dropped(cleanup_hangs: bool) -> (JobState, bool, std::path::PathBuf, Arc<tempfile::TempDir>) {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let keep_alive = Arc::clone(&dir);
    let cleaned = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut registry = AdapterRegistry::new();
    registry.register(
        jbb_core::Framework::Flutter,
        Platform::Android,
        Arc::new(DroppedBuildAdapter {
            cleaned: cleaned.clone(),
            cleanup_hangs,
        }),
    );
    let mut cfg = default_cfg();
    cfg.job_timeout = std::time::Duration::from_millis(600);
    cfg.kill_grace = std::time::Duration::from_millis(50);
    cfg.secret_cleanup_timeout = std::time::Duration::from_millis(400);
    let h = Harness::start_in_hooked(dir, cfg, registry, async |_, _, _| {}).await;
    let api = ApiFixture::start(&h).await;
    let project = api.client.register_project(ANDROID_YAML).await.unwrap();
    let req = CreateJobRequest {
        project_id: project.id,
        target: Target::Build,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(json!({})),
    };
    let (job, _) = api.client.create_job("k1", &req).await.unwrap();
    api.client.commit_job(job.id, None).await.unwrap();
    let rec = h.wait_terminal(job.id).await;
    let ws = h.root.workspaces_dir().join(job.id.to_string());
    (
        rec.state,
        cleaned.load(std::sync::atomic::Ordering::SeqCst),
        ws,
        keep_alive,
    )
}

#[tokio::test]
async fn a_timed_out_job_has_its_secret_bearing_files_removed_by_the_pipeline_even_though_the_build_was_dropped() {
    let (state, cleaned, ws, _dir) = run_dropped(false).await;
    assert_eq!(state, JobState::Failed);
    assert!(cleaned, "the pipeline called the adapter's cleanup");
    assert!(!ws.join("src/Temp/build.gradle").exists(), "the generated file is gone");
    assert!(ws.exists(), "the failed job's workspace is still kept for inspection");
}

#[tokio::test]
async fn a_cleanup_that_does_not_finish_deletes_the_whole_workspace() {
    let (state, cleaned, ws, _dir) = run_dropped(true).await;
    assert_eq!(state, JobState::Failed);
    assert!(!cleaned);
    assert!(
        !ws.exists(),
        "fail closed: a workspace that may hold a secret is not kept"
    );
}
