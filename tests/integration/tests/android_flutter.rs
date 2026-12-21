#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Flutter on Android through the real pipeline. `jbb-fake-gradle` plays `flutter` (its `pub get` and
//! `build appbundle|apk` verbs), java/Gradle, bundletool, apksigner, aapt2 and keytool, so no SDK is needed.
//! The fake refuses a build whose argv or init script holds a secret, whose init script is not in the Gradle
//! home's `init.d`, or whose project still has an uploaded `key.properties`.
//!
//! The one test against the real toolchain is `#[ignore]` and gated by `JBB_ANDROID_E2E=1`.

use jbb_adapter_android::{AndroidConfig, AndroidEngine, FlutterAndroidAdapter, gradle};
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

fn yaml(outputs: &str, extra_android: &str) -> String {
    format!(
        r#"schemaVersion: 1
project:
  id: flutter-fixture-android
  name: Flutter Fixture (Android)
  framework: flutter
  bundleId: com.example.fx
build:
  platform: android
  version: "1.0.0"
  buildNumber: auto
  entry: .
android:
  outputs: {outputs}
{extra_android}signing:
  profileRef: jumbox-android
distribution:
  target: build
"#
    )
}

struct Rig {
    h: Harness,
    api: ApiFixture,
    gradle_home: PathBuf,
    holder: tempfile::TempDir,
}

struct Options {
    outputs: &'static str,
    extra_android: &'static str,
    with_flutter: bool,
    with_gradle_home: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            outputs: "aab",
            extra_android: "",
            with_flutter: true,
            with_gradle_home: true,
        }
    }
}

async fn rig(opts: Options) -> Rig {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let root = dir.path().join("jbb");
    ManagedRoot::init(&root).await.unwrap();
    let fake = fake_gradle_path();
    AndroidKeystoreStore::new(&root)
        .add(
            "jumbox-android",
            &[0xFE, 0xED, 0xFE, 0xED, 0, 0, 0, 2, 1, 2, 3, 4],
            ALIAS,
            STORE_PW,
            Some(KEY_PW),
            &fake,
        )
        .unwrap();

    let tools = dir.path().join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let jar = tools.join("bundletool-all-fake.jar");
    std::fs::write(&jar, BUNDLETOOL_BYTES).unwrap();
    let signer = tools.join("apksigner.jar");
    std::fs::write(&signer, b"x").unwrap();
    let gradle_home = dir.path().join("gradle-home");
    let mut cfg = AndroidConfig::new(&root)
        .with_bundletool(jar, Some(hex::encode(Sha256::digest(BUNDLETOOL_BYTES))))
        .with_apksigner(signer);
    if opts.with_gradle_home {
        cfg = cfg.with_gradle_user_home(&gradle_home);
    }
    let adapter = FlutterAndroidAdapter::new(AndroidEngine::new(cfg)).with_pub_cache(dir.path().join("pub-cache"));
    let mut registry = AdapterRegistry::new();
    registry.register(Framework::Flutter, Platform::Android, Arc::new(adapter));

    let mut ocfg: OrchestratorConfig = default_cfg();
    let mut tool_names = vec!["java", "keytool", "aapt2"];
    if opts.with_flutter {
        tool_names.push("flutter");
    }
    for tool in tool_names {
        ocfg.tools.insert(tool.into(), fake.clone());
    }
    let root2 = root.clone();
    let h = Harness::start_in_hooked(dir, ocfg, registry, async move |orch, _, _| {
        orch.set_secret_source(Arc::new(AndroidKeystoreSecrets::new(&root2)));
    })
    .await;
    let api = ApiFixture::start(&h).await;
    api.client
        .register_project(&yaml(opts.outputs, opts.extra_android))
        .await
        .unwrap();
    Rig {
        h,
        api,
        gradle_home,
        holder: tempfile::tempdir().unwrap(),
    }
}

/// A Flutter project: `pubspec.yaml`, an `android/` directory with an uploaded `key.properties` that must be
/// deleted before the build, and the fake's behaviour switches.
fn project(mode: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    std::fs::create_dir_all(p.join("android/app")).unwrap();
    std::fs::write(p.join("pubspec.yaml"), "name: fx\n").unwrap();
    std::fs::write(p.join("pubspec.lock"), "# lock\n").unwrap();
    std::fs::write(p.join("android/settings.gradle"), "include ':app'\n").unwrap();
    std::fs::write(p.join("android/key.properties"), "storePassword=from-the-repo\n").unwrap();
    std::fs::write(p.join("FakeGradleMode.txt"), mode).unwrap();
    d
}

async fn run(rig: &Rig, key: &str, p: &Path) -> JobId {
    let archive = rig.holder.path().join(format!("{key}.tar.zst"));
    let packed = pack_dir(p, &archive, &PackOptions::default()).unwrap();
    let (job, _) = rig
        .api
        .client
        .create_job(
            key,
            &CreateJobRequest {
                project_id: "flutter-fixture-android".into(),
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
    let id = run(rig, key, p.path()).await;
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
async fn flutter_builds_a_signed_verified_aab_and_publishes_it_with_its_mapping() {
    let rig = rig(Options::default()).await;
    let o = outcome(&rig, "f-1", "").await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert_eq!(
        names(&o),
        vec![
            ("aab".to_string(), "flutter-fixture-android-1.0.0-1.aab".to_string()),
            (
                "mapping".to_string(),
                "flutter-fixture-android-1.0.0-1.mapping.txt".to_string()
            ),
        ]
    );
    for expect in [
        "flutter: pub get",
        "Removed 1 signing file(s) found in the uploaded Android snapshot",
        "flutter: build appbundle --release (versionCode 1, versionName 1.0.0)",
        "fake-flutter: build appbundle Release",
        "android: verified flutter-fixture-android-1.0.0-1.aab (com.example.fx 1.0.0 versionCode 1, signed with certificate 4cf02172d010)",
    ] {
        assert!(o.log.contains(expect), "missing `{expect}` in\n{}", o.log);
    }
    assert!(FAKE_GRADLE_CERT_SHA256.starts_with("4cf02172d010"));
    // The init script is in the worker's Gradle home, constant and free of secrets. The fake would have failed
    // the build otherwise (nothing in argv, nothing in the script).
    let script = std::fs::read_to_string(rig.gradle_home.join("init.d").join(gradle::INIT_SCRIPT_NAME)).unwrap();
    assert_eq!(script, gradle::INIT_SCRIPT);
    assert_no_secrets(&script);
    assert_no_secrets(&o.log);
    assert_no_secrets(&format!("{:?}", rig.h.db.get_job(o.artifacts[0].job_id).await.unwrap()));
}

#[tokio::test]
async fn flutter_builds_a_flavored_apk() {
    let rig = rig(Options {
        outputs: "apk",
        extra_android: "  flavor: free\n",
        ..Options::default()
    })
    .await;
    let o = outcome(&rig, "f-2", "").await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert_eq!(names(&o)[0].0, "apk");
    assert!(
        o.log.contains("flutter: build apk --release (versionCode 1"),
        "{}",
        o.log
    );
    assert!(o.log.contains("fake-flutter: build apk freeRelease"), "{}", o.log);
    assert_no_secrets(&o.log);
}

#[tokio::test]
async fn a_flutter_build_that_reports_the_wrong_version_or_signer_is_refused() {
    for (key, mode, why) in [
        ("f-3", "wrongcode", "versionCode is 1001"),
        ("f-4", "debugsigned", "debug certificate"),
        ("f-5", "unsigned", "not signed"),
    ] {
        let rig = rig(Options::default()).await;
        let o = outcome(&rig, key, mode).await;
        assert_eq!(o.state, JobState::Failed, "{mode}: {}", o.log);
        assert!(o.error.contains(why), "{mode}: `{}`", o.error);
        assert!(o.artifacts.is_empty(), "{mode}: nothing is published");
        assert_no_secrets(&o.error);
    }
}

#[tokio::test]
async fn a_flutter_build_failure_is_a_build_failure_without_secrets() {
    let rig = rig(Options::default()).await;
    let o = outcome(&rig, "f-6", "fail").await;
    assert_eq!(o.state, JobState::Failed);
    assert_eq!(o.code.as_deref(), Some("build_failed"));
    assert!(o.error.contains("flutter build failed (exit status 1)"), "{}", o.error);
    assert_no_secrets(&o.error);
    assert_no_secrets(&o.log);
}

#[tokio::test]
async fn a_worker_without_flutter_or_a_gradle_home_refuses_before_building() {
    let rig_a = rig(Options {
        with_flutter: false,
        ..Options::default()
    })
    .await;
    let o = outcome(&rig_a, "f-7", "").await;
    assert_eq!(o.state, JobState::Failed);
    assert!(o.error.contains("no Flutter SDK is configured"), "{}", o.error);
    assert!(!o.log.contains("flutter: pub get"), "{}", o.log);

    let rig_b = rig(Options {
        with_gradle_home: false,
        ..Options::default()
    })
    .await;
    let o = outcome(&rig_b, "f-8", "").await;
    assert_eq!(o.state, JobState::Failed);
    assert!(o.error.contains("no Gradle home"), "{}", o.error);
    assert!(!o.log.contains("flutter: pub get"), "{}", o.log);
}

#[tokio::test]
async fn a_project_without_android_or_pubspec_is_refused() {
    let rig = rig(Options::default()).await;
    let p = project("");
    std::fs::remove_dir_all(p.path().join("android")).unwrap();
    let id = run(&rig, "f-9", p.path()).await;
    let job = rig.h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert!(
        job.error_message.unwrap_or_default().contains("no android/ directory"),
        "{:?}",
        rig.h.events(id).await.last().map(|e| e.message.clone())
    );
}

/// The real toolchain: `flutter create --platforms=android`, the real Gradle build with a throwaway keystore made
/// by `keytool`, the pinned bundletool. Environment:
///
/// * `JBB_ANDROID_E2E=1`, `JBB_E2E_FLUTTER` (path of `flutter` / `flutter.bat`)
/// * `JAVA_HOME`, `ANDROID_HOME`, `JBB_BUNDLETOOL_JAR` (and optionally `JBB_BUNDLETOOL_SHA256`)
/// * `JBB_E2E_WORK`: a scratch directory for the project, the Gradle home and the pub cache
/// * optional `JBB_E2E_OUTPUTS` (`aab`|`apk`), `JBB_E2E_BUILD_NUMBER`, `JBB_E2E_EXTRA_PATH` (directory of `git`)
///
/// Run: `JBB_ANDROID_E2E=1 ... cargo test -p jbb-integration-tests --test android_flutter -- --ignored real_flutter_android_aab`
#[tokio::test]
#[ignore = "needs Flutter, a JDK, the Android SDK, bundletool and network; set JBB_ANDROID_E2E=1"]
async fn real_flutter_android_aab() {
    if std::env::var("JBB_ANDROID_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: JBB_ANDROID_E2E is not 1");
        return;
    }
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} must be set"));
    let java_home = PathBuf::from(var("JAVA_HOME"));
    let android_home = PathBuf::from(var("ANDROID_HOME"));
    let flutter = PathBuf::from(var("JBB_E2E_FLUTTER"));
    let work = PathBuf::from(var("JBB_E2E_WORK"));
    let outputs = std::env::var("JBB_E2E_OUTPUTS").unwrap_or_else(|_| "aab".into());
    let exe = |n: &str| {
        if cfg!(windows) {
            format!("{n}.exe")
        } else {
            n.to_string()
        }
    };
    let keytool = java_home.join("bin").join(exe("keytool"));
    let extra_path: Vec<PathBuf> = std::env::var_os("JBB_E2E_EXTRA_PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();

    // A fresh project from the real `flutter create`.
    let project_dir = work.join("e2e_app");
    if project_dir.exists() {
        std::fs::remove_dir_all(&project_dir).unwrap();
    }
    std::fs::create_dir_all(&work).unwrap();
    let mut path = vec![java_home.join("bin")];
    path.extend(extra_path.iter().cloned());
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
    let created = std::process::Command::new(&flutter)
        .current_dir(&work)
        .args([
            "create",
            "--platforms=android",
            "--org",
            "com.jbbtest",
            "--project-name",
            "e2e_app",
            "e2e_app",
        ])
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("CI", "true")
        .env("FLUTTER_SUPPRESS_ANALYTICS", "true")
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "flutter create failed:\n{}\n{}",
        String::from_utf8_lossy(&created.stdout),
        String::from_utf8_lossy(&created.stderr)
    );
    // Build outputs of an earlier run must not be uploaded.
    let _ = std::fs::remove_dir_all(project_dir.join("build"));
    let _ = std::fs::remove_dir_all(project_dir.join(".dart_tool"));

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
        .with_gradle_user_home(work.join("gradle-home"))
        .with_bundletool(var("JBB_BUNDLETOOL_JAR"), std::env::var("JBB_BUNDLETOOL_SHA256").ok())
        .with_extra_path_dirs(extra_path.clone());
    cfg.gradle_timeout = std::time::Duration::from_secs(40 * 60);
    let adapter = FlutterAndroidAdapter::new(AndroidEngine::new(cfg))
        .with_path_dirs(extra_path)
        .with_pub_cache(work.join("pub-cache"));
    let mut registry = AdapterRegistry::new();
    registry.register(Framework::Flutter, Platform::Android, Arc::new(adapter));
    let mut ocfg: OrchestratorConfig = default_cfg();
    ocfg.tools
        .insert("java".into(), java_home.join("bin").join(exe("java")));
    ocfg.tools.insert("keytool".into(), keytool);
    ocfg.tools.insert("flutter".into(), flutter);
    let aapt2 = std::fs::read_dir(android_home.join("build-tools"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join(exe("aapt2")))
        .filter(|p| p.is_file())
        .max();
    if let Some(a) = aapt2 {
        ocfg.tools.insert("aapt2".into(), a);
    }
    let root2 = root.clone();
    let h = Harness::start_in_hooked(dir, ocfg, registry, async move |orch, _, _| {
        orch.set_secret_source(Arc::new(AndroidKeystoreSecrets::new(&root2)));
    })
    .await;
    let api = ApiFixture::start(&h).await;
    let manifest = yaml(&outputs, "")
        .replace("com.example.fx", "com.jbbtest.e2e_app")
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
        gradle_home: work.join("gradle-home"),
        holder: tempfile::tempdir().unwrap(),
    };
    let started = std::time::Instant::now();
    let id = run(&rig, "real-1", &project_dir).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45 * 60);
    let job = loop {
        let j = rig.h.db.get_job(id).await.unwrap();
        if j.state.is_terminal() {
            break j;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the build did not finish in 45 minutes"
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
    let artifacts = rig.h.db.list_artifacts(id).await.unwrap();
    assert!(
        artifacts.iter().any(|a| a.kind == outputs),
        "no {outputs} artifact: {artifacts:?}"
    );
    for a in &artifacts {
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
    assert!(
        artifacts.iter().any(|a| a.kind == "mapping"),
        "a release build must keep its mapping.txt: {artifacts:?}"
    );
    eprintln!("cert {} duration {:?}", info.cert_sha256, started.elapsed());
}
