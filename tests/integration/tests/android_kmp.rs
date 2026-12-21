#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Kotlin Multiplatform on Android through the real pipeline: `jbb-fake-gradle` stands in for java+Gradle,
//! bundletool, apksigner, aapt2 and keytool (see tools/fake-gradle). Covers the module names KMP templates use,
//! flavors, the machine-specific `local.properties`, and the choice of JDK.
//!
//! The one test against the real toolchain is `#[ignore]` and gated by `JBB_ANDROID_E2E=1`.

use jbb_adapter_android::{AndroidConfig, AndroidEngine, KmpAndroidAdapter};
use jbb_core::{Framework, JobId, JobState, Platform, Target};
use jbb_database::ArtifactRecord;
use jbb_integration_tests::{ApiFixture, FAKE_GRADLE_CERT_SHA256, Harness, default_cfg, fake_gradle_path};
use jbb_orchestrator::{AdapterRegistry, AndroidKeystoreSecrets, ManagedRoot, OrchestratorConfig};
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

struct Spec {
    module: &'static str,
    outputs: &'static str,
    flavor: Option<&'static str>,
    jdk: Option<&'static str>,
    /// Majors installed as `java@<major>`.
    installed: &'static [u32],
}

impl Default for Spec {
    fn default() -> Self {
        Self {
            module: "androidApp",
            outputs: "aab",
            flavor: None,
            jdk: None,
            installed: &[17],
        }
    }
}

fn yaml(s: &Spec) -> String {
    let flavor = s.flavor.map(|f| format!("  flavor: {f}\n")).unwrap_or_default();
    let toolchain = s
        .jdk
        .map(|j| format!("toolchain:\n  jdk: \"{j}\"\n"))
        .unwrap_or_default();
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
  module: {module}
  outputs: {outputs}
{flavor}{toolchain}signing:
  profileRef: jumbox-android
distribution:
  target: build
"#,
        module = s.module,
        outputs = s.outputs,
    )
}

struct Rig {
    h: Harness,
    api: ApiFixture,
    holder: tempfile::TempDir,
    sdk: PathBuf,
    jdk_default: PathBuf,
    jdks: PathBuf,
    gradle_home: PathBuf,
}

async fn rig(s: Spec) -> Rig {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let root = dir.path().join("jbb");
    ManagedRoot::init(&root).await.unwrap();
    let fake = fake_gradle_path();
    let info = AndroidKeystoreStore::new(&root)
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
    let jar = tools.join("bundletool-all-fake.jar");
    std::fs::write(&jar, BUNDLETOOL_BYTES).unwrap();
    let signer = tools.join("apksigner.jar");
    std::fs::write(&signer, b"x").unwrap();
    let sdk = dir.path().join("android-sdk");
    std::fs::create_dir_all(&sdk).unwrap();
    let jdk_default = dir.path().join("jdk-default");
    let jdks = dir.path().join("jdks");
    let exe = if cfg!(windows) { "java.exe" } else { "java" };
    let mut ocfg: OrchestratorConfig = default_cfg();
    for major in s.installed {
        let bin = jdks.join(major.to_string()).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::copy(&fake, bin.join(exe)).unwrap();
        ocfg.tools.insert(format!("java@{major}"), bin.join(exe));
    }
    let gradle_home = dir.path().join("gradle-home");
    let cfg = AndroidConfig::new(&root)
        .with_gradle_user_home(&gradle_home)
        .with_java_home(&jdk_default)
        .with_android_home(&sdk)
        .with_bundletool(jar, Some(hex::encode(Sha256::digest(BUNDLETOOL_BYTES))))
        .with_apksigner(signer);
    let mut registry = AdapterRegistry::new();
    registry.register(
        Framework::Kmp,
        Platform::Android,
        Arc::new(KmpAndroidAdapter::new(AndroidEngine::new(cfg))),
    );
    for tool in ["java", "keytool", "aapt2"] {
        ocfg.tools.insert(tool.into(), fake.clone());
    }
    let root2 = root.clone();
    let h = Harness::start_in_hooked(dir, ocfg, registry, async move |orch, _, _| {
        orch.set_secret_source(Arc::new(AndroidKeystoreSecrets::new(&root2)));
    })
    .await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(&yaml(&s)).await.unwrap();
    Rig {
        h,
        api,
        holder: tempfile::tempdir().unwrap(),
        sdk,
        jdk_default,
        jdks,
        gradle_home,
    }
}

/// A small KMP repository: shared module, the Android app module, wrapper jar, a `local.properties` of the
/// developer's machine and a `key.properties`. `extra` are more files (path, contents).
fn project(module: &str, extra: &[(&str, &str)]) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    std::fs::create_dir_all(p.join("gradle/wrapper")).unwrap();
    std::fs::write(p.join("gradle/wrapper/gradle-wrapper.jar"), b"jar").unwrap();
    std::fs::write(
        p.join("gradle/wrapper/gradle-wrapper.properties"),
        "distributionUrl=https\\://services.gradle.org/distributions/gradle-8.9-bin.zip\n",
    )
    .unwrap();
    std::fs::write(
        p.join("settings.gradle.kts"),
        format!("include(\":shared\", \":{module}\")\n"),
    )
    .unwrap();
    std::fs::create_dir_all(p.join("shared")).unwrap();
    std::fs::write(p.join("shared/build.gradle.kts"), "// kotlin multiplatform\n").unwrap();
    std::fs::write(p.join("FakeGradleMode.txt"), "").unwrap();
    std::fs::write(p.join("local.properties"), "sdk.dir=C\\:\\\\Users\\\\dev\\\\sdk\n").unwrap();
    std::fs::write(p.join("key.properties"), "storePassword=from-the-repo\n").unwrap();
    for (path, text) in extra {
        let f = p.join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    }
    d
}

struct Outcome {
    state: JobState,
    code: Option<String>,
    error: String,
    log: String,
    artifacts: Vec<ArtifactRecord>,
}

async fn outcome(rig: &Rig, key: &str, p: &tempfile::TempDir) -> Outcome {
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
    let job = rig.h.wait_terminal(job.id).await;
    let log = rig
        .h
        .events(job.id)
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
        artifacts: rig.h.db.list_artifacts(job.id).await.unwrap(),
    }
}

fn kinds(o: &Outcome) -> Vec<String> {
    let mut v: Vec<String> = o.artifacts.iter().map(|a| a.kind.clone()).collect();
    v.sort();
    v
}

/// The module's directory from the manifest text (`module: :feature:app` gives `feature/app`).
fn module_dir_of(manifest: &str) -> String {
    let m = manifest
        .lines()
        .find_map(|l| l.trim().strip_prefix("module:"))
        .unwrap()
        .trim();
    m.trim_start_matches(':').replace(':', "/")
}

fn copy_tree(from: &Path, to: &Path) {
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let name = e.file_name().to_string_lossy().to_string();
        if matches!(name.as_str(), "build" | ".gradle" | ".git") {
            continue;
        }
        if src.is_dir() {
            std::fs::create_dir_all(&dst).unwrap();
            copy_tree(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}

fn slash(p: impl AsRef<Path>) -> String {
    p.as_ref().to_string_lossy().replace('\\', "/")
}

fn assert_no_secrets(text: &str) {
    for secret in [STORE_PW, KEY_PW, ALIAS, "from-the-repo"] {
        assert!(!text.contains(secret), "`{secret}` leaked in:\n{text}");
    }
}

#[tokio::test]
async fn every_module_name_a_kmp_template_uses_builds_and_publishes() {
    for module in ["androidApp", "composeApp", "app"] {
        let rig = rig(Spec {
            module,
            ..Spec::default()
        })
        .await;
        let o = outcome(&rig, "m-1", &project(module, &[])).await;
        assert_eq!(o.state, JobState::Completed, "{module}: {}\n{}", o.error, o.log);
        assert_eq!(kinds(&o), ["aab", "mapping"], "{module}");
        assert!(
            o.log.contains(&format!("android: gradle :{module}:bundleRelease")),
            "{module}: {}",
            o.log
        );
        assert!(o.log.contains("verified kmp-fixture-android-1.0.0-1.aab"), "{}", o.log);
        assert_no_secrets(&o.log);
    }
}

#[tokio::test]
async fn a_flavor_and_apk_output_run_the_flavored_assemble_task() {
    let rig = rig(Spec {
        module: "composeApp",
        outputs: "apk",
        flavor: Some("free"),
        ..Spec::default()
    })
    .await;
    let o = outcome(&rig, "f-1", &project("composeApp", &[])).await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert_eq!(kinds(&o), ["apk", "mapping"]);
    assert!(
        o.log.contains("android: gradle :composeApp:assembleFreeRelease"),
        "{}",
        o.log
    );
}

#[tokio::test]
async fn the_uploaded_local_properties_is_replaced_by_one_for_the_workers_sdk() {
    let rig = rig(Spec::default()).await;
    // Both the project directory and the repository root carry one; both go.
    let o = outcome(&rig, "l-1", &project("androidApp", &[])).await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert!(
        o.log.contains("kmp-android: removed the uploaded local.properties"),
        "{}",
        o.log
    );
    // What Gradle saw: the worker's SDK, not the developer's.
    assert!(
        o.log
            .contains(&format!("fake-gradle: local.properties sdk.dir={}", slash(&rig.sdk))),
        "{}",
        o.log
    );
    assert!(
        !o.log.contains("Users\\dev") && !o.log.contains("Users/dev"),
        "the developer's path reached the build:\n{}",
        o.log
    );
    assert_no_secrets(&o.log);
}

#[tokio::test]
async fn the_jdk_the_project_pins_is_the_one_gradle_runs_on() {
    let rig = rig(Spec {
        installed: &[17, 21],
        ..Spec::default()
    })
    .await;
    let o = outcome(&rig, "j-1", &project("androidApp", &[(".java-version", "17\n")])).await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert!(
        slash(&o.log).contains(&format!("fake-gradle: JAVA_HOME {}", slash(rig.jdks.join("17")))),
        "{}",
        o.log
    );
    assert!(o.log.contains("kmp-android: building with JDK 17"), "{}", o.log);
    assert!(o.log.contains("kmp-android: Gradle 8.9"), "{}", o.log);
    // The pinned Gradle daemon JVM beats a stale `.java-version`; the manifest beats both.
    let o = outcome(
        &rig,
        "j-2",
        &project(
            "androidApp",
            &[
                (".java-version", "17\n"),
                ("gradle/gradle-daemon-jvm.properties", "toolchainVersion=21\n"),
            ],
        ),
    )
    .await;
    assert!(o.log.contains("kmp-android: building with JDK 21"), "{}", o.log);
}

#[tokio::test]
async fn the_manifest_can_choose_the_jdk() {
    let rig = rig(Spec {
        jdk: Some("21"),
        installed: &[17, 21],
        ..Spec::default()
    })
    .await;
    let o = outcome(&rig, "j-3", &project("androidApp", &[(".java-version", "17\n")])).await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert!(o.log.contains("kmp-android: building with JDK 21"), "{}", o.log);
}

#[tokio::test]
async fn without_a_pin_the_workers_default_jdk_is_used() {
    let rig = rig(Spec::default()).await;
    let o = outcome(&rig, "j-4", &project("androidApp", &[])).await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert!(
        slash(&o.log).contains(&format!("fake-gradle: JAVA_HOME {}", slash(&rig.jdk_default))),
        "{}",
        o.log
    );
}

#[tokio::test]
async fn a_pinned_jdk_the_worker_does_not_have_fails_before_building() {
    let rig = rig(Spec::default()).await;
    let o = outcome(&rig, "j-5", &project("androidApp", &[(".java-version", "21\n")])).await;
    assert_eq!(o.state, JobState::Failed, "{}", o.log);
    assert_eq!(o.code.as_deref(), Some("preflight_failed"), "{}", o.error);
    assert!(
        o.error
            .contains("JDK 21 is not installed on this worker (installed: 17)"),
        "{}",
        o.error
    );
    assert!(!o.log.contains("fake-gradle: task"), "Gradle must not have started");
    assert!(o.artifacts.is_empty());
}

/// One worker Gradle home serves Flutter jobs (the init script lives in its `init.d`) and these (`-I`): Gradle
/// then loads the script twice. A copy left by an older worker, which is not idempotent, is brought up to date
/// before the build instead of failing it with "SigningConfig 'jbbUpload' already exists".
#[tokio::test]
async fn a_kmp_job_after_a_flutter_job_loads_the_init_script_twice_and_still_builds() {
    let rig = rig(Spec::default()).await;
    let installed = rig
        .gradle_home
        .join("init.d")
        .join(jbb_adapter_android::gradle::INIT_SCRIPT_NAME);
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();

    // What the Flutter adapter leaves behind with the current worker.
    std::fs::write(&installed, jbb_adapter_android::gradle::INIT_SCRIPT).unwrap();
    let o = outcome(&rig, "t-1", &project("androidApp", &[])).await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert!(o.log.contains("fake-gradle: init scripts loaded 2"), "{}", o.log);

    // What an older worker left behind: not idempotent. It is replaced by the current text.
    std::fs::write(&installed, "// old jbb init script\nallprojects { }\n").unwrap();
    let o = outcome(&rig, "t-2", &project("androidApp", &[])).await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert_eq!(
        std::fs::read_to_string(&installed).unwrap(),
        jbb_adapter_android::gradle::INIT_SCRIPT
    );

    // Without a copy in the Gradle home nothing is installed there by this adapter and the script loads once.
    std::fs::remove_file(&installed).unwrap();
    let o = outcome(&rig, "t-3", &project("androidApp", &[])).await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert!(!installed.exists());
    assert!(!o.log.contains("init scripts loaded"), "{}", o.log);
}

#[tokio::test]
async fn a_gradle_failure_is_reported_without_secrets() {
    let rig = rig(Spec::default()).await;
    let o = outcome(&rig, "g-1", &project("androidApp", &[("FakeGradleMode.txt", "fail")])).await;
    assert_eq!(o.state, JobState::Failed);
    assert_eq!(o.code.as_deref(), Some("build_failed"), "{}", o.error);
    assert_no_secrets(&o.error);
    assert_no_secrets(&o.log);
}

/// The real toolchain: a minimal Android-only Gradle project with an `androidApp` module (what a KMP project's
/// Android app is to Gradle). Environment: `JBB_ANDROID_E2E=1`, `JBB_E2E_PROJECT` (the project directory with its
/// wrapper), `JBB_E2E_APP_ID`, `JAVA_HOME`, `ANDROID_HOME`, `JBB_BUNDLETOOL_JAR`, `JBB_E2E_GRADLE_HOME`;
/// optional `JBB_E2E_MODULE` (default `androidApp`), `JBB_E2E_OUTPUTS`, `JBB_E2E_BUILD_NUMBER`,
/// `JBB_E2E_KEEP_DIR`. With `JBB_E2E_OVERRIDE_VERSION_CODE=1` the project is copied and its module's build script
/// gets its own `androidComponents.onVariants` block that sets versionCode 999 and a versionName: the worker's
/// values must still win (the init script registers its callback last). Point `JBB_E2E_GRADLE_HOME` at a Gradle
/// home that a Flutter job already used to also load the init script from `init.d` and `-I` in one build.
///
/// Run: `JBB_ANDROID_E2E=1 ... cargo test -p jbb-integration-tests --test android_kmp -- --ignored real_toolchain`
#[tokio::test]
#[ignore = "needs a JDK, the Android SDK, bundletool and network; set JBB_ANDROID_E2E=1"]
async fn real_toolchain_builds_a_kmp_style_android_app() {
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
    let module = std::env::var("JBB_E2E_MODULE").unwrap_or_else(|_| "androidApp".into());
    let outputs = std::env::var("JBB_E2E_OUTPUTS").unwrap_or_else(|_| "aab".into());

    let dir = Arc::new(tempfile::tempdir().unwrap());
    let root = dir.path().join("jbb");
    ManagedRoot::init(&root).await.unwrap();
    let ks = dir.path().join("upload.jks");
    let st = std::process::Command::new(&keytool)
        .args(["-genkeypair", "-keyalg", "RSA", "-keysize", "2048", "-validity", "30"])
        .args(["-dname", "CN=jbb e2e upload", "-storetype", "JKS", "-alias", ALIAS])
        .args(["-storepass", STORE_PW, "-keypass", KEY_PW, "-keystore"])
        .arg(&ks)
        .output()
        .unwrap();
    assert!(st.status.success());
    AndroidKeystoreStore::new(&root)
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
        .with_bundletool(var("JBB_BUNDLETOOL_JAR"), std::env::var("JBB_BUNDLETOOL_SHA256").ok());
    cfg.gradle_timeout = std::time::Duration::from_secs(40 * 60);
    let mut registry = AdapterRegistry::new();
    registry.register(
        Framework::Kmp,
        Platform::Android,
        Arc::new(KmpAndroidAdapter::new(AndroidEngine::new(cfg))),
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
    let manifest = yaml(&Spec {
        module: Box::leak(module.into_boxed_str()),
        outputs: Box::leak(outputs.into_boxed_str()),
        ..Spec::default()
    })
    .replace("com.example.fx", &var("JBB_E2E_APP_ID"))
    .replace(
        "buildNumber: auto",
        &format!(
            "buildNumber: {}",
            std::env::var("JBB_E2E_BUILD_NUMBER").unwrap_or_else(|_| "auto".into())
        ),
    );
    api.client.register_project(&manifest).await.unwrap();

    let started = std::time::Instant::now();
    let archive = tempfile::tempdir().unwrap().keep().join("real.tar.zst");
    let mut source = PathBuf::from(var("JBB_E2E_PROJECT"));
    let _copy_guard;
    if std::env::var("JBB_E2E_OVERRIDE_VERSION_CODE").as_deref() == Ok("1") {
        let copy = tempfile::tempdir().unwrap();
        copy_tree(&source, copy.path());
        let dir = copy.path().join(module_dir_of(&manifest));
        let script = ["build.gradle.kts", "build.gradle"]
            .iter()
            .map(|n| dir.join(n))
            .find(|f| f.is_file())
            .expect("the module has a build script");
        let own = if script.extension().is_some_and(|e| e == "kts") {
            "\nandroidComponents {\n    onVariants { v -> v.outputs.forEach { it.versionCode.set(999); it.versionName.set(\"own-name\") } }\n}\n"
        } else {
            "\nandroidComponents {\n    onVariants(selector().all()) { v -> v.outputs.each { it.versionCode.set(999); it.versionName.set('own-name') } }\n}\n"
        };
        let mut text = std::fs::read_to_string(&script).unwrap();
        text.push_str(own);
        std::fs::write(&script, text).unwrap();
        source = copy.path().to_path_buf();
        _copy_guard = copy;
    }
    let packed = pack_dir(&source, &archive, &PackOptions::default()).unwrap();
    let (job, _) = api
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
    api.client
        .upload_snapshot(job.id, &archive, &packed.sha256, packed.compressed_bytes)
        .await
        .unwrap();
    api.client.commit_job(job.id, None).await.unwrap();
    let id: JobId = job.id;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45 * 60);
    let job = loop {
        let j = h.db.get_job(id).await.unwrap();
        if j.state.is_terminal() {
            break j;
        }
        assert!(std::time::Instant::now() < deadline, "the real build did not finish");
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    };
    let log = h
        .events(id)
        .await
        .iter()
        .map(|e| e.message.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    eprintln!("---- job log ----\n{log}\n---- end ----");
    assert_eq!(job.state, JobState::Completed, "{:?}\n{log}", job.error_message);
    assert_no_secrets(&log);
    for a in h.db.list_artifacts(id).await.unwrap() {
        let p = h.root.artifacts_dir().join(&a.rel_path);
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
    eprintln!("duration {:?}", started.elapsed());
}
