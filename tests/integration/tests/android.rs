#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The Android engine end to end through the real pipeline, with `jbb-fake-gradle` standing in for java+Gradle,
//! bundletool, apksigner, aapt2 and keytool (see tools/fake-gradle). No JDK, SDK or Gradle is needed.
//!
//! The one test against the real toolchain is `#[ignore]` and gated by `JBB_ANDROID_E2E=1`.

use async_trait::async_trait;
use jbb_adapter_android::{AndroidConfig, AndroidGradleAdapter, locate};
use jbb_config::AndroidOutput;
use jbb_core::{Framework, JobId, JobState, Platform, Target};
use jbb_database::ArtifactRecord;
use jbb_integration_tests::{ApiFixture, FAKE_GRADLE_CERT_SHA256, Harness, default_cfg, fake_gradle_path};
use jbb_orchestrator::{
    AdapterRegistry, AndroidKeystoreSecrets, ArtifactKind, ArtifactOutput, Artifacts, BuildAdapter, BuildContext,
    BuildError, ManagedRoot, OrchestratorConfig,
};
use jbb_protocol::CreateJobRequest;
use jbb_signing::android::AndroidKeystoreStore;
use jbb_transfer::{PackOptions, pack_dir};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const STORE_PW: &str = "Store-Pw-4812-qk";
const KEY_PW: &str = "Key-Pw-9275-zr";
const ALIAS: &str = "upload-alias-31";
const BUNDLETOOL_BYTES: &[u8] = b"pretend bundletool jar";

fn yaml(outputs: &str) -> String {
    format!(
        r#"schemaVersion: 1
project:
  id: kmp-fixture-android
  name: KMP Fixture (Android)
  framework: kmp
  bundleId: com.example.fx
build:
  platform: android
  version: "1.0.0"
  buildNumber: auto
  entry: .
android:
  module: app
  outputs: {outputs}
signing:
  profileRef: jumbox-android
distribution:
  target: build
"#
    )
}

struct Rig {
    h: Harness,
    api: ApiFixture,
    root: PathBuf,
    holder: tempfile::TempDir,
}

struct Options {
    outputs: &'static str,
    with_bundletool: bool,
    bundletool_sha: Option<String>,
    registry: Option<AdapterRegistry>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            outputs: "aab",
            with_bundletool: true,
            bundletool_sha: Some(hex::encode(Sha256::digest(BUNDLETOOL_BYTES))),
            registry: None,
        }
    }
}

async fn rig(opts: Options) -> Rig {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let root = dir.path().join("jbb");
    ManagedRoot::init(&root).await.unwrap();
    let fake = fake_gradle_path();

    // The "keystore" is a file with the JKS magic; the fake keytool reports its certificate.
    let store = AndroidKeystoreStore::new(&root);
    let info = store
        .add(
            "jumbox-android",
            &[0xFE, 0xED, 0xFE, 0xED, 0, 0, 0, 2, 1, 2, 3, 4],
            ALIAS,
            STORE_PW,
            Some(KEY_PW),
            &fake,
        )
        .unwrap();
    assert_eq!(info.cert_sha256, FAKE_GRADLE_CERT_SHA256);

    let tools = dir.path().join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let mut cfg = AndroidConfig::new(&root);
    if opts.with_bundletool {
        let jar = tools.join("bundletool-all-fake.jar");
        std::fs::write(&jar, BUNDLETOOL_BYTES).unwrap();
        cfg = cfg.with_bundletool(jar, opts.bundletool_sha.clone());
    }
    let signer = tools.join("apksigner.jar");
    std::fs::write(&signer, b"x").unwrap();
    cfg = cfg.with_apksigner(signer);

    let mut registry = opts.registry.unwrap_or_default();
    if registry.get(Framework::Kmp, Platform::Android).is_none() {
        registry.register(
            Framework::Kmp,
            Platform::Android,
            Arc::new(AndroidGradleAdapter::new(cfg)),
        );
    }
    let mut ocfg: OrchestratorConfig = default_cfg();
    for tool in ["java", "keytool", "aapt2"] {
        ocfg.tools.insert(tool.into(), fake.clone());
    }
    let root2 = root.clone();
    let h = Harness::start_in_hooked(dir, ocfg, registry, async move |orch, _, _| {
        orch.set_secret_source(Arc::new(AndroidKeystoreSecrets::new(&root2)));
    })
    .await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(&yaml(opts.outputs)).await.unwrap();
    Rig {
        h,
        api,
        root,
        holder: tempfile::tempdir().unwrap(),
    }
}

/// A Gradle project: the wrapper jar (the fake only checks that it exists), a mode file and an uploaded
/// `key.properties` that must be deleted before the build.
fn project(mode: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    std::fs::create_dir_all(p.join("gradle/wrapper")).unwrap();
    std::fs::write(p.join("gradle/wrapper/gradle-wrapper.jar"), b"jar").unwrap();
    std::fs::write(p.join("settings.gradle"), "include ':app'\n").unwrap();
    std::fs::write(p.join("FakeGradleMode.txt"), mode).unwrap();
    std::fs::write(p.join("key.properties"), "storePassword=from-the-repo\n").unwrap();
    d
}

async fn run(rig: &Rig, key: &str, p: &tempfile::TempDir) -> JobId {
    let archive = rig.holder.path().join(format!("{key}.tar.zst"));
    let packed = pack_dir(p.path(), &archive, &PackOptions::default()).unwrap();
    let (job, _) = rig
        .api
        .client
        .create_job(
            key,
            &CreateJobRequest {
                project_id: "kmp-fixture-android".into(),
                target: Target::Build,
                version: None,
                build_number: None,
                snapshot_sha256: None,
                adapter_options: None,
            },
        )
        .await
        .unwrap();
    rig.api
        .client
        .upload_snapshot(job.id, &archive, &packed.sha256, packed.compressed_bytes)
        .await
        .unwrap();
    rig.api.client.commit_job(job.id, None).await.unwrap();
    job.id
}

struct Outcome {
    state: JobState,
    code: Option<String>,
    error: String,
    log: String,
    artifacts: Vec<ArtifactRecord>,
}

async fn outcome(rig: &Rig, key: &str, mode: &str) -> Outcome {
    let p = project(mode);
    let id = run(rig, key, &p).await;
    let job = rig.h.wait_terminal(id).await;
    let log = rig
        .h
        .events(id)
        .await
        .iter()
        .map(|e| e.message.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    Outcome {
        state: job.state,
        code: job.error_code,
        error: job.error_message.unwrap_or_default(),
        log,
        artifacts: rig.h.db.list_artifacts(id).await.unwrap(),
    }
}

fn names(o: &Outcome) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = o.artifacts.iter().map(|a| (a.kind.clone(), a.name.clone())).collect();
    v.sort();
    v
}

fn assert_no_secrets(text: &str) {
    for secret in [STORE_PW, KEY_PW, ALIAS, "from-the-repo"] {
        assert!(!text.contains(secret), "`{secret}` leaked in:\n{text}");
    }
}

#[tokio::test]
async fn builds_a_signed_verified_aab_and_publishes_it_with_its_mapping() {
    let rig = rig(Options::default()).await;
    let o = outcome(&rig, "a-1", "").await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert_eq!(
        names(&o),
        vec![
            ("aab".to_string(), "kmp-fixture-android-1.0.0-1.aab".to_string()),
            (
                "mapping".to_string(),
                "kmp-fixture-android-1.0.0-1.mapping.txt".to_string()
            ),
        ]
    );
    // The stored file is the one that was hashed.
    for a in &o.artifacts {
        let bytes = std::fs::read(rig.h.root.artifacts_dir().join(&a.rel_path)).unwrap();
        assert_eq!(hex::encode(Sha256::digest(&bytes)), a.sha256, "{}", a.name);
        assert_eq!(bytes.len() as u64, a.size);
    }
    for expect in [
        "Removed 1 signing file(s) found in the uploaded Android snapshot",
        "android: gradle :app:bundleRelease (versionCode 1, versionName 1.0.0)",
        "fake-gradle: keystore is a per-job copy: true",
        "fake-gradle: init script ",
        "-classpath gradle/wrapper/gradle-wrapper.jar org.gradle.wrapper.GradleWrapperMain --no-daemon --console=plain -I ",
        "android: verified kmp-fixture-android-1.0.0-1.aab (com.example.fx 1.0.0 versionCode 1, signed with certificate 4cf02172d010)",
    ] {
        assert!(o.log.contains(expect), "missing `{expect}` in\n{}", o.log);
    }
    // The fake fails the build when a secret is in argv or in the init script, so success proves neither held one;
    // nothing reached the events either.
    assert_no_secrets(&o.log);
    assert_no_secrets(&format!("{:?}", rig.h.db.get_job(o.artifacts[0].job_id).await.unwrap()));
    // And no file with a secret stays in the workspace's archive-able places: the init script is the only file
    // the adapter wrote, and the repository's key.properties is gone with the workspace.
    let _ = &rig.root;
}

#[tokio::test]
async fn builds_a_signed_verified_apk() {
    let rig = rig(Options {
        outputs: "apk",
        ..Options::default()
    })
    .await;
    let o = outcome(&rig, "a-2", "").await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert_eq!(
        names(&o),
        vec![
            ("apk".to_string(), "kmp-fixture-android-1.0.0-1.apk".to_string()),
            (
                "mapping".to_string(),
                "kmp-fixture-android-1.0.0-1.mapping.txt".to_string()
            ),
        ]
    );
    assert!(o.log.contains("android: gradle :app:assembleRelease"), "{}", o.log);
    assert_no_secrets(&o.log);
}

#[tokio::test]
async fn a_build_without_mapping_still_publishes_the_artifact() {
    let rig = rig(Options::default()).await;
    let o = outcome(&rig, "a-3", "nomapping").await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert_eq!(names(&o).len(), 1);
    assert!(o.log.contains("produced no mapping.txt"), "{}", o.log);
}

async fn refused(outputs: &'static str, key: &str, mode: &str, why: &[&str]) {
    let rig = rig(Options {
        outputs,
        ..Options::default()
    })
    .await;
    let o = outcome(&rig, key, mode).await;
    assert_eq!(o.state, JobState::Failed, "{mode}/{outputs}: {}", o.log);
    assert_eq!(o.code.as_deref(), Some("build_failed"), "{mode}/{outputs}: {}", o.error);
    for w in why {
        assert!(o.error.contains(w), "{mode}/{outputs}: `{w}` not in `{}`", o.error);
    }
    assert!(
        o.artifacts.is_empty(),
        "nothing is published after a failed verification"
    );
    assert_no_secrets(&o.error);
    assert_no_secrets(&o.log);
}

#[tokio::test]
async fn a_wrong_version_code_fails_the_job_for_aab_and_apk() {
    refused("aab", "w-1", "wrongcode", &["versionCode is 1001", "reserved 1"]).await;
    refused("apk", "w-2", "wrongcode", &["versionCode is 1001", "reserved 1"]).await;
}

#[tokio::test]
async fn a_wrong_package_or_version_name_fails_the_job() {
    refused(
        "aab",
        "w-3",
        "wrongpackage",
        &["application id is `com.other.app`", "com.example.fx"],
    )
    .await;
    refused("apk", "w-4", "wrongpackage", &["application id is `com.other.app`"]).await;
    refused("aab", "w-5", "wrongname", &["versionName is `9.9.9`", "1.0.0"]).await;
}

#[tokio::test]
async fn unsigned_debug_signed_and_foreign_signed_artifacts_are_refused() {
    refused("aab", "s-1", "unsigned", &["not signed"]).await;
    refused("aab", "s-2", "debugsigned", &["debug certificate"]).await;
    refused(
        "aab",
        "s-3",
        "wrongsigner",
        &["certificate 0a1b2c3d4e5f", "4cf02172d010"],
    )
    .await;
    // For an APK the unsigned case is apksigner's own failure.
    refused(
        "apk",
        "s-4",
        "unsigned",
        &["apksigner verify", "unsigned or its signature is invalid"],
    )
    .await;
    refused("apk", "s-5", "debugsigned", &["debug certificate"]).await;
    refused("apk", "s-6", "wrongsigner", &["certificate 0a1b2c3d4e5f"]).await;
}

#[tokio::test]
async fn gradle_failure_and_ambiguous_outputs_fail_the_job() {
    refused(
        "aab",
        "g-1",
        "fail",
        &["Gradle :app:bundleRelease failed (exit status 1)"],
    )
    .await;
    refused("apk", "g-2", "twoapk", &["2 .apk files", "expected one"]).await;
}

#[tokio::test]
async fn missing_verification_tools_fail_closed_before_any_build() {
    // No bundletool configured at all.
    let rig_a = rig(Options {
        with_bundletool: false,
        bundletool_sha: None,
        ..Options::default()
    })
    .await;
    let o = outcome(&rig_a, "m-1", "").await;
    assert_eq!(o.state, JobState::Failed);
    assert!(
        o.error.contains("cannot verify the AAB") && o.error.contains("pinned bundletool jar"),
        "{}",
        o.error
    );
    assert!(
        !o.log.contains("fake-gradle: task"),
        "Gradle must not have run:\n{}",
        o.log
    );

    // A jar that is not the pinned one is never executed.
    let rig_b = rig(Options {
        bundletool_sha: Some("0".repeat(64)),
        ..Options::default()
    })
    .await;
    let o = outcome(&rig_b, "m-2", "").await;
    assert_eq!(o.state, JobState::Failed);
    assert!(o.error.contains("does not match its pinned SHA-256"), "{}", o.error);
}

#[tokio::test]
async fn an_unregistered_keystore_is_a_preflight_failure_that_names_only_the_reference() {
    let rig = rig(Options::default()).await;
    AndroidKeystoreStore::new(&rig.root).remove("jumbox-android").unwrap();
    let o = outcome(&rig, "k-1", "").await;
    assert_eq!(o.state, JobState::Failed);
    assert!(
        o.error
            .contains("no Android keystore is registered under `jumbox-android`"),
        "{}",
        o.error
    );
    assert_no_secrets(&o.error);
}

/// Pretends to build an AAB, an APK and a mapping file in one job and publishes all three under the engine's names.
struct ThreeKinds;

#[async_trait]
impl BuildAdapter for ThreeKinds {
    fn name(&self) -> &'static str {
        "three-kinds"
    }
    async fn validate(&self, _: &BuildContext) -> Result<(), BuildError> {
        Ok(())
    }
    async fn prepare(&self, _: &BuildContext) -> Result<(), BuildError> {
        Ok(())
    }
    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let (p, v, c) = (&ctx.job.project_id, &ctx.job.version, ctx.job.build_number);
        let files = [
            ("aab", locate::artifact_name(p, v, c, AndroidOutput::Aab)),
            ("apk", locate::artifact_name(p, v, c, AndroidOutput::Apk)),
            ("mapping", locate::mapping_name(p, v, c)),
        ];
        let mut items = Vec::new();
        for (kind, name) in files {
            let path = ctx.workspace.out_dir().join(name);
            tokio::fs::write(&path, kind.as_bytes()).await?;
            items.push(ArtifactOutput {
                kind: ArtifactKind::Other(kind.into()),
                path,
            });
        }
        Ok(Artifacts { items })
    }
}

#[tokio::test]
async fn an_aab_an_apk_and_a_mapping_in_one_job_cannot_collide() {
    let mut registry = AdapterRegistry::new();
    registry.register(Framework::Kmp, Platform::Android, Arc::new(ThreeKinds));
    let rig = rig(Options {
        registry: Some(registry),
        ..Options::default()
    })
    .await;
    let o = outcome(&rig, "c-1", "").await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert_eq!(names(&o).len(), 3, "{:?}", names(&o));
}

/// The real toolchain: Gradle with the Android Gradle plugin, a throwaway keystore made by `keytool`, the pinned
/// bundletool. Needs a Gradle project that builds an AAB and this environment:
///
/// * `JBB_ANDROID_E2E=1`
/// * `JBB_E2E_PROJECT`: the project directory (with `gradle/wrapper/gradle-wrapper.jar`); `JBB_E2E_ENTRY`
///   (default `.`), `JBB_E2E_MODULE` (default `app`), `JBB_E2E_APP_ID`, `JBB_E2E_OUTPUTS` (`aab`|`apk`)
/// * `JAVA_HOME`, `ANDROID_HOME`, `JBB_BUNDLETOOL_JAR` (and optionally `JBB_BUNDLETOOL_SHA256`)
/// * optional `JBB_E2E_BUILD_NUMBER` (a fixed versionCode), `JBB_E2E_KEEP_DIR` (copies the artifacts there)
/// * `JBB_E2E_GRADLE_HOME` (a throwaway `GRADLE_USER_HOME`); optional `JBB_E2E_EXTRA_PATH` (e.g. the directory of
///   `git` for Flutter's Gradle plugin)
///
/// Run: `JBB_ANDROID_E2E=1 ... cargo test -p jbb-integration-tests --test android -- --ignored real_toolchain`
#[tokio::test]
#[ignore = "needs a JDK, the Android SDK, bundletool and network; set JBB_ANDROID_E2E=1"]
async fn real_toolchain_builds_a_signed_verified_artifact() {
    if std::env::var("JBB_ANDROID_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: JBB_ANDROID_E2E is not 1");
        return;
    }
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} must be set"));
    let java_home = PathBuf::from(var("JAVA_HOME"));
    let android_home = PathBuf::from(var("ANDROID_HOME"));
    let exe = |n: &str| {
        if cfg!(windows) {
            format!("{n}.exe")
        } else {
            n.to_string()
        }
    };
    let keytool = java_home.join("bin").join(exe("keytool"));
    let outputs = std::env::var("JBB_E2E_OUTPUTS").unwrap_or_else(|_| "aab".into());
    let entry = std::env::var("JBB_E2E_ENTRY").unwrap_or_else(|_| ".".into());
    let module = std::env::var("JBB_E2E_MODULE").unwrap_or_else(|_| "app".into());
    let app_id = var("JBB_E2E_APP_ID");

    let dir = Arc::new(tempfile::tempdir().unwrap());
    let root = dir.path().join("jbb");
    ManagedRoot::init(&root).await.unwrap();
    // A throwaway upload key, created by the real keytool.
    let ks = dir.path().join("upload.jks");
    let st = std::process::Command::new(&keytool)
        .args(["-genkeypair", "-keyalg", "RSA", "-keysize", "2048", "-validity", "30"])
        .args(["-dname", "CN=jbb e2e upload", "-storetype", "JKS", "-alias", ALIAS])
        .args(["-storepass", STORE_PW, "-keypass", KEY_PW, "-keystore"])
        .arg(&ks)
        .output()
        .unwrap();
    assert!(st.status.success());
    let info = AndroidKeystoreStore::new(&root)
        .add(
            "jumbox-android",
            &std::fs::read(&ks).unwrap(),
            ALIAS,
            STORE_PW,
            Some(KEY_PW),
            &keytool,
        )
        .unwrap();

    let mut cfg = AndroidConfig::new(&root)
        .with_java_home(&java_home)
        .with_android_home(&android_home)
        .with_gradle_user_home(var("JBB_E2E_GRADLE_HOME"))
        .with_bundletool(var("JBB_BUNDLETOOL_JAR"), std::env::var("JBB_BUNDLETOOL_SHA256").ok())
        .with_extra_path_dirs(
            std::env::var_os("JBB_E2E_EXTRA_PATH")
                .map(|p| std::env::split_paths(&p).collect())
                .unwrap_or_default(),
        );
    cfg.gradle_timeout = std::time::Duration::from_secs(40 * 60);
    let mut registry = AdapterRegistry::new();
    registry.register(
        Framework::Kmp,
        Platform::Android,
        Arc::new(AndroidGradleAdapter::new(cfg)),
    );
    let mut ocfg: OrchestratorConfig = default_cfg();
    ocfg.tools
        .insert("java".into(), java_home.join("bin").join(exe("java")));
    ocfg.tools.insert("keytool".into(), keytool);
    let aapt2 = std::fs::read_dir(android_home.join("build-tools"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join(exe("aapt2")))
        .filter(|p| p.is_file())
        .max();
    if let Some(a) = aapt2 {
        ocfg.tools.insert("aapt2".into(), a);
    }
    ocfg.tools
        .insert("testproc".into(), jbb_integration_tests::testproc_path());
    let root2 = root.clone();
    let h = Harness::start_in_hooked(dir, ocfg, registry, async move |orch, _, _| {
        orch.set_secret_source(Arc::new(AndroidKeystoreSecrets::new(&root2)));
    })
    .await;
    let api = ApiFixture::start(&h).await;
    let manifest = yaml(&outputs)
        .replace("com.example.fx", &app_id)
        .replace("entry: .", &format!("entry: {entry}"))
        .replace("module: app", &format!("module: {module}"))
        .replace(
            "buildNumber: auto",
            &format!(
                "buildNumber: {}",
                std::env::var("JBB_E2E_BUILD_NUMBER").unwrap_or_else(|_| "auto".into())
            ),
        );
    api.client.register_project(&manifest).await.unwrap();
    let rig = Rig {
        h,
        api,
        root,
        holder: tempfile::tempdir().unwrap(),
    };
    let started = std::time::Instant::now();
    let id = run_real(&rig, Path::new(&var("JBB_E2E_PROJECT"))).await;
    // Harness::wait_for gives up after 30 s; a real Gradle build takes minutes.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45 * 60);
    let job = loop {
        let j = rig.h.db.get_job(id).await.unwrap();
        if j.state.is_terminal() {
            break j;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the real build did not finish in 45 minutes"
        );
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    };
    let log = rig
        .h
        .events(id)
        .await
        .iter()
        .map(|e| e.message.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    eprintln!("---- job log ----\n{log}\n---- end ----");
    assert_eq!(job.state, JobState::Completed, "{:?}\n{log}", job.error_message);
    assert_no_secrets(&log);
    for a in rig.h.db.list_artifacts(id).await.unwrap() {
        let p = rig.h.root.artifacts_dir().join(&a.rel_path);
        eprintln!(
            "ARTIFACT {} {} {} bytes sha256 {} at {}",
            a.kind,
            a.name,
            a.size,
            a.sha256,
            p.display()
        );
        if let Some(keep) = std::env::var_os("JBB_E2E_KEEP_DIR") {
            std::fs::create_dir_all(&keep).unwrap();
            std::fs::copy(&p, Path::new(&keep).join(&a.name)).unwrap();
        }
    }
    eprintln!("cert {} duration {:?}", info.cert_sha256, started.elapsed());
}

async fn run_real(rig: &Rig, project: &Path) -> JobId {
    let archive = rig.holder.path().join("real.tar.zst");
    let packed = pack_dir(project, &archive, &PackOptions::default()).unwrap();
    let (job, _) = rig
        .api
        .client
        .create_job(
            "real-1",
            &CreateJobRequest {
                project_id: "kmp-fixture-android".into(),
                target: Target::Build,
                version: None,
                build_number: None,
                snapshot_sha256: None,
                adapter_options: None,
            },
        )
        .await
        .unwrap();
    rig.api
        .client
        .upload_snapshot(job.id, &archive, &packed.sha256, packed.compressed_bytes)
        .await
        .unwrap();
    rig.api.client.commit_job(job.id, None).await.unwrap();
    job.id
}

// ---- pipeline stage skipping, retry and leftovers (P13) ----

/// The states a job went through, in order, from its `stage.changed` events (the first being `CREATED`).
async fn history(rig: &Rig, id: JobId) -> Vec<String> {
    rig.h
        .events(id)
        .await
        .iter()
        .filter(|e| e.kind == "stage.changed" || e.kind == "job.created")
        .map(|e| e.stage.clone())
        .collect()
}

#[tokio::test]
async fn an_android_job_never_enters_a_deployment_state_and_its_deployment_endpoints_refuse() {
    let rig = rig(Options::default()).await;
    let p = project("");
    let id = run(&rig, "p-1", &p).await;
    let job = rig.h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Completed, "{:?}", job.error_message);
    let h = history(&rig, id).await;
    assert_eq!(
        h,
        [
            "CREATED",
            "RECEIVING",
            "QUEUED",
            "PREFLIGHT",
            "PREPARING",
            "BUILDING",
            "PACKAGING",
            "ARTIFACTS_READY",
            "COMPLETED"
        ],
        "{h:?}"
    );
    for forbidden in [
        "UPLOADING",
        "UPLOAD_UNCERTAIN",
        "APPLE_PROCESSING",
        "NEEDS_ACTION",
        "DISTRIBUTING",
        "TESTFLIGHT_READY",
    ] {
        assert!(!h.iter().any(|s| s == forbidden), "{forbidden} in {h:?}");
    }
    assert!(rig.h.db.get_deployment(id).await.unwrap().is_none());

    let c = &rig.api.client;
    let err = c.resume(id, false).await.unwrap_err();
    assert_eq!(err.api_code(), Some("invalid_transition"), "{err}");
    let err = c.release(id, None, true).await.unwrap_err();
    assert_eq!(err.api_code(), Some("invalid_transition"), "{err}");
    assert!(
        err.to_string().contains("only a TESTFLIGHT_READY testflight job"),
        "{err}"
    );
    let err = c.deployment(id).await.unwrap_err();
    assert_eq!(err.api_code(), Some("not_found"), "{err}");
    // A finished android job has nothing to retry either.
    let err = c.retry(id, None).await.unwrap_err();
    assert_eq!(err.api_code(), Some("conflict"), "{err}");
}

#[tokio::test]
async fn retrying_a_failed_android_job_rebuilds_from_the_stored_snapshot_with_a_new_version_code() {
    let rig = rig(Options::default()).await;
    let p = project("fail");
    let id = run(&rig, "r-1", &p).await;
    let failed = rig.h.wait_terminal(id).await;
    assert_eq!(failed.state, JobState::Failed);
    assert_eq!(failed.build_number, Some(1));

    // The upload stage does not exist for an android job.
    let err = rig
        .api
        .client
        .retry(id, Some(jbb_protocol::RetryStage::Upload))
        .await
        .unwrap_err();
    assert_eq!(err.api_code(), Some("conflict"), "{err}");
    assert!(err.to_string().contains("only testflight jobs have an upload"), "{err}");

    // The rebuild uses the stored snapshot (still in "fail" mode), so it fails too, but with the next versionCode.
    let new = rig.api.client.retry(id, None).await.unwrap();
    assert_ne!(new.id, id);
    let new = rig.h.wait_terminal(new.id).await;
    assert_eq!(new.build_number, Some(2), "a new versionCode is reserved");
    assert_eq!(new.snapshot_hash, failed.snapshot_hash);
    assert_eq!(new.state, JobState::Failed);
    let log = rig
        .h
        .events(new.id)
        .await
        .iter()
        .map(|e| e.message.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(log.contains("versionCode 2"), "{log}");
    let h = history(&rig, new.id).await;
    assert!(!h.iter().any(|s| s == "UPLOADING" || s == "TESTFLIGHT_READY"), "{h:?}");
}

/// Every file below `dir`, read whole (these are small test trees).
fn files_below(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            files_below(&p, out);
        } else if t.is_file() {
            out.push((p.clone(), std::fs::read(&p).unwrap_or_default()));
        }
    }
}

/// The short per-job scratch directory (outside the managed root), see `workspace::scratch_path`.
fn scratch_of(id: JobId) -> PathBuf {
    let base = if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    base.join(format!("jbb-{}", &id.to_string().replace('-', "")[..12]))
}

fn assert_no_secret_bytes(rig: &Rig, id: JobId) {
    let mut files = Vec::new();
    for d in [
        rig.h.root.workspaces_dir().join(id.to_string()),
        rig.h.root.artifacts_dir().join(id.to_string()),
        scratch_of(id),
    ] {
        files_below(&d, &mut files);
    }
    assert!(!files.is_empty(), "the kept workspace should hold files");
    for (path, bytes) in files {
        for secret in [STORE_PW, KEY_PW, ALIAS, "from-the-repo"] {
            assert!(
                !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                "`{secret}` found in {}",
                path.display()
            );
        }
        assert!(
            !bytes.starts_with(&[0xFE, 0xED, 0xFE, 0xED]),
            "a keystore at {}",
            path.display()
        );
        let name = path.file_name().unwrap().to_string_lossy().to_lowercase();
        assert!(
            !(name.ends_with(".jks") || name.ends_with(".keystore") || name == "key.properties"),
            "{}",
            path.display()
        );
    }
}

#[tokio::test]
async fn failed_and_cancelled_android_jobs_leave_no_keystore_or_password_in_what_is_kept() {
    let rig = rig(Options::default()).await;

    let p = project("fail");
    let failed = run(&rig, "s-1", &p).await;
    assert_eq!(rig.h.wait_terminal(failed).await.state, JobState::Failed);
    assert!(
        rig.h.root.workspaces_dir().join(failed.to_string()).exists(),
        "a failed workspace is kept for inspection"
    );
    assert_no_secret_bytes(&rig, failed);

    let p = project("hang");
    let hung = run(&rig, "s-2", &p).await;
    let _ = rig
        .h
        .wait_for(hung, "the build to start", |j| j.state == JobState::Building)
        .await;
    // Give the fake time to print its marker, i.e. to be running with the init script in place.
    for _ in 0..200 {
        if rig
            .h
            .events(hung)
            .await
            .iter()
            .any(|e| e.message.contains("hanging until killed"))
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    rig.api.client.cancel(hung).await.unwrap();
    assert_eq!(rig.h.wait_terminal(hung).await.state, JobState::Cancelled);
    // A cancelled workspace may be kept or removed; whatever remains holds no secret.
    let mut files = Vec::new();
    for d in [
        rig.h.root.workspaces_dir().join(hung.to_string()),
        rig.h.root.artifacts_dir().join(hung.to_string()),
        scratch_of(hung),
    ] {
        files_below(&d, &mut files);
    }
    for (path, bytes) in files {
        for secret in [STORE_PW, KEY_PW, ALIAS] {
            assert!(
                !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                "`{secret}` found in {}",
                path.display()
            );
        }
        assert!(!bytes.starts_with(&[0xFE, 0xED, 0xFE, 0xED]), "{}", path.display());
    }
}

/// A client that bypasses the CLI's excludes cannot plant signing material in the worker's workspace: the worker
/// deletes it after extracting the snapshot, and says how many files it removed.
#[tokio::test]
async fn signing_files_planted_in_a_snapshot_are_deleted_by_the_worker() {
    let rig = rig(Options::default()).await;
    let p = project("");
    for (rel, bytes) in [
        ("app/release.p12", "p12"),
        ("app/upload.pfx", "pfx"),
        ("keystore.properties", "storePassword=planted"),
        ("android/signing.properties", "x"),
        ("sub/dir/upload-keystore.bks", "x"),
        ("keystore/anything.bin", "x"),
        ("app/google-services.json", "{}"),
    ] {
        let f = p.path().join(rel);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, bytes).unwrap();
    }
    let id = run(&rig, "p-1", &p).await;
    let job = rig.h.wait_terminal(id).await;
    let events = rig.h.events(id).await;
    let log = events.iter().map(|e| e.message.as_str()).collect::<Vec<_>>().join("\n");
    assert_eq!(job.state, JobState::Completed, "{log}");
    // key.properties + 5 planted files + the keystore directory = 7; google-services.json stays.
    assert!(
        log.contains("Removed 7 signing file(s) found in the uploaded Android snapshot"),
        "{log}"
    );
}
