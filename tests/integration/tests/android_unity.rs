#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Unity on Android through the real pipeline. `jbb-fake-unity` plays the Editor (`unity@6000.0.23f1`) and
//! `jbb-fake-gradle` plays java (bundletool, apksigner), aapt2 and keytool, so neither Unity nor an SDK is needed.
//! The fake Editor refuses a command line that holds a secret or mentions signing, an environment without the
//! signing values, and a project without the exporter (which the worker writes into its own copy).
//!
//! The one test against the real Editor is `#[ignore]` and gated by `JBB_ANDROID_E2E=1`.

use jbb_adapter_android::{AndroidConfig, AndroidEngine, UnityAndroidAdapter};
use jbb_core::{Framework, JobId, JobState, Platform, Target};
use jbb_database::ArtifactRecord;
use jbb_integration_tests::{ApiFixture, Harness, default_cfg, fake_gradle_path, fake_unity_path};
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
const UNITY: &str = "6000.0.23f1";

fn yaml(outputs: &str, extra_android: &str) -> String {
    format!(
        r#"schemaVersion: 1
project:
  id: unity-fixture-android
  name: Unity Fixture (Android)
  framework: unity
  bundleId: com.example.unity
source:
  mode: snapshot
unity:
  projectVersion: {UNITY}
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
    holder: tempfile::TempDir,
}

struct Options {
    outputs: &'static str,
    extra_android: &'static str,
    with_editor: bool,
    /// `JAVA_VERSION` of the Editor's JDK.
    jdk_version: &'static str,
    /// The Editor's SDK has command-line tools whose `sdkmanager` only forwards to the Android CLI (23.0).
    android_cli: bool,
    /// The Editor's SDK has an Android platform.
    platform: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            outputs: "aab",
            extra_android: "",
            with_editor: true,
            jdk_version: "17.0.18",
            android_cli: false,
            platform: true,
        }
    }
}

/// The Editor's own Android tools (they are not the worker's general ones): a JDK, an SDK and an NDK laid out the
/// way the Editor checks them (both spellings of `sdkmanager`, so the fixture serves any host).
fn unity_tools(dir: &Path, opts: &Options) -> (PathBuf, PathBuf, PathBuf) {
    let write = |p: PathBuf, text: &str| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    let jdk = dir.join("unity-jdk");
    write(jdk.join("bin/java"), "");
    write(jdk.join("bin/java.exe"), "");
    write(jdk.join("release"), &format!("JAVA_VERSION=\"{}\"\n", opts.jdk_version));
    let sdk = dir.join("unity-sdk");
    write(sdk.join("cmdline-tools/latest/bin/sdkmanager"), "");
    write(sdk.join("cmdline-tools/latest/bin/sdkmanager.bat"), "");
    if opts.android_cli {
        write(sdk.join("cmdline-tools/latest/bin/android"), "");
        write(sdk.join("cmdline-tools/latest/bin/android.exe"), "");
    }
    write(
        sdk.join("cmdline-tools/latest/source.properties"),
        if opts.android_cli {
            "Pkg.Revision=23.0\n"
        } else {
            "Pkg.Revision=19.0\n"
        },
    );
    if opts.platform {
        write(sdk.join("platforms/android-36/android.jar"), "");
    }
    write(sdk.join("licenses/android-sdk-license"), "accepted");
    let ndk = dir.join("unity-ndk");
    write(ndk.join("source.properties"), "Pkg.Revision=27.2.12479018\n");
    (sdk, jdk, ndk)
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
    let cfg = AndroidConfig::new(&root)
        .with_bundletool(jar, Some(hex::encode(Sha256::digest(BUNDLETOOL_BYTES))))
        .with_apksigner(signer);
    let (sdk, jdk, ndk) = unity_tools(dir.path(), &opts);
    let adapter = UnityAndroidAdapter::new(AndroidEngine::new(cfg))
        .with_unity_sdk(sdk)
        .with_unity_jdk(jdk)
        .with_ndk(ndk);
    let mut registry = AdapterRegistry::new();
    registry.register(Framework::Unity, Platform::Android, Arc::new(adapter));

    let mut ocfg: OrchestratorConfig = default_cfg();
    for tool in ["java", "keytool", "aapt2"] {
        ocfg.tools.insert(tool.into(), fake.clone());
    }
    if opts.with_editor {
        ocfg.tools.insert(format!("unity@{UNITY}"), fake_unity_path());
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
        holder: tempfile::tempdir().unwrap(),
    }
}

/// A Unity project: `ProjectSettings/ProjectVersion.txt` and the fake Editor's behaviour switches.
fn project(mode: &str, editor_version: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    std::fs::create_dir_all(p.join("ProjectSettings")).unwrap();
    std::fs::create_dir_all(p.join("Assets")).unwrap();
    std::fs::write(
        p.join("ProjectSettings/ProjectVersion.txt"),
        format!("m_EditorVersion: {editor_version}\n"),
    )
    .unwrap();
    std::fs::write(p.join("ProjectSettings/FakeMode.txt"), mode).unwrap();
    // A stale exporter in the snapshot is overwritten by the worker's.
    std::fs::create_dir_all(p.join("Assets/Editor/JumboxBuildBridge")).unwrap();
    std::fs::write(p.join("Assets/Editor/JumboxBuildBridge/JbbExporter.cs"), "// stale").unwrap();
    d
}

async fn run(rig: &Rig, key: &str, p: &Path) -> JobId {
    run_project(rig, key, "unity-fixture-android", p).await
}

async fn run_project(rig: &Rig, key: &str, project_id: &str, p: &Path) -> JobId {
    let archive = rig.holder.path().join(format!("{key}.tar.zst"));
    let packed = pack_dir(p, &archive, &PackOptions::default()).unwrap();
    let (job, _) = rig
        .api
        .client
        .create_job(
            key,
            &CreateJobRequest {
                project_id: project_id.into(),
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
    let p = project(mode, UNITY);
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
    for secret in [STORE_PW, KEY_PW, ALIAS] {
        assert!(!text.contains(secret), "`{secret}` leaked in:\n{text}");
    }
}

/// Every file under the managed root (the agent's own state, caches and retained workspaces) except the keystore
/// store, which is where the secrets legitimately live.
fn root_leaks(rig: &Rig) -> Vec<String> {
    fn walk(dir: &Path, secrets: &Path, hits: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.starts_with(secrets) {
                continue;
            }
            if p.is_dir() {
                walk(&p, secrets, hits);
            } else if let Ok(bytes) = std::fs::read(&p) {
                let text = String::from_utf8_lossy(&bytes);
                for s in [STORE_PW, KEY_PW] {
                    if text.contains(s) {
                        hits.push(format!("{} holds a secret", p.display()));
                    }
                }
            }
        }
    }
    let root = rig.h.root.path().to_path_buf();
    let mut hits = Vec::new();
    walk(&root, &root.join("secrets"), &mut hits);
    hits
}

fn imports(rig: &Rig) -> Option<String> {
    let lib = rig
        .h
        .root
        .path()
        .join("cache/unity/unity-fixture-android")
        .join(UNITY)
        .join("Library/fake-imports");
    std::fs::read_to_string(lib).ok()
}

#[tokio::test]
async fn unity_builds_a_signed_verified_aab_and_publishes_it_with_mapping_and_symbols() {
    let rig = rig(Options::default()).await;
    let o = outcome(&rig, "u-1", "").await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert_eq!(
        names(&o),
        vec![
            ("aab".to_string(), "unity-fixture-android-1.0.0-1.aab".to_string()),
            (
                "mapping".to_string(),
                "unity-fixture-android-1.0.0-1.mapping.txt".to_string()
            ),
            (
                "symbols".to_string(),
                "unity-fixture-android-1.0.0-1.symbols.zip".to_string()
            ),
        ]
    );
    for expect in [
        "unity-android: installed the exporter into the worker's copy of the project",
        "unity-android: no cached Library",
        "unity-android: com.example.unity 1.0.0 versionCode 1 (aab release, Unity 6000.0.23f1)",
        "android: verified unity-fixture-android-1.0.0-1.aab (com.example.unity 1.0.0 versionCode 1, signed with certificate 4cf02172d010)",
        "unity-android: kept the Library for the next build",
    ] {
        assert!(o.log.contains(expect), "missing `{expect}` in\n{}", o.log);
    }
    assert_no_secrets(&o.log);
    assert_no_secrets(&format!("{:?}", rig.h.db.get_job(o.artifacts[0].job_id).await.unwrap()));
    assert_eq!(imports(&rig).as_deref(), Some("1"));
}

fn fake_tools(rig: &Rig) -> Vec<String> {
    let p = rig
        .h
        .root
        .path()
        .join("cache/unity/unity-fixture-android")
        .join(UNITY)
        .join("Library/fake-tools");
    std::fs::read_to_string(p)
        .map(|t| t.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn the_editor_builds_with_its_own_tools_not_the_workers_general_ones() {
    let rig = rig(Options::default()).await;
    let o = outcome(&rig, "u-t1", "").await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    // The fake Editor already refused a JAVA_HOME / ANDROID_HOME / PATH that were not these.
    let tools = fake_tools(&rig);
    assert_eq!(tools.len(), 3, "{tools:?}");
    assert!(tools[0].ends_with("unity-sdk"), "{tools:?}");
    assert!(tools[1].ends_with("unity-jdk"), "{tools:?}");
    assert!(tools[2].ends_with("unity-ndk"), "{tools:?}");
}

/// Reproduces the real failure: with the wrong tools the Editor runs an elevated `sdkmanager` and dies with
/// "Unable to update the SDK". The worker refuses the job before the Editor starts and says what to do.
async fn refused_before_the_editor_starts(opts: Options, key: &str) -> Outcome {
    let rig = rig(opts).await;
    let o = outcome(&rig, key, "").await;
    assert_eq!(o.state, JobState::Failed, "{}", o.log);
    assert_eq!(o.code.as_deref(), Some("preflight_failed"), "{}", o.error);
    assert!(imports(&rig).is_none(), "the Editor must not start: {}", o.log);
    assert!(o.artifacts.is_empty());
    assert_no_secrets(&o.error);
    o
}

#[tokio::test]
async fn a_jdk_the_editor_would_refuse_fails_the_preflight() {
    let o = refused_before_the_editor_starts(
        Options {
            jdk_version: "21.0.12.1",
            ..Options::default()
        },
        "u-t2",
    )
    .await;
    assert!(o.error.contains("accepts only JDK 17"), "{}", o.error);
    assert!(o.error.contains("JDK 21"), "{}", o.error);
}

#[tokio::test]
async fn an_sdk_whose_sdkmanager_the_editor_cannot_read_fails_the_preflight() {
    let o = refused_before_the_editor_starts(
        Options {
            android_cli: true,
            ..Options::default()
        },
        "u-t3",
    )
    .await;
    assert!(o.error.contains("forwards to the Android CLI"), "{}", o.error);
    assert!(o.error.contains("Unable to update the SDK"), "{}", o.error);
}

#[tokio::test]
async fn an_sdk_without_a_platform_names_the_command_the_operator_runs() {
    let o = refused_before_the_editor_starts(
        Options {
            platform: false,
            ..Options::default()
        },
        "u-t4",
    )
    .await;
    assert!(o.error.contains("no Android platform"), "{}", o.error);
    assert!(o.error.contains("sdkmanager"), "{}", o.error);
    assert!(o.error.contains("\"platforms;android-36\""), "{}", o.error);
    assert!(o.error.contains("without elevation"), "{}", o.error);
}

#[tokio::test]
async fn the_second_build_reuses_the_library() {
    let rig = rig(Options::default()).await;
    let first = outcome(&rig, "u-2a", "").await;
    assert_eq!(first.state, JobState::Completed, "{}\n{}", first.error, first.log);
    let second = outcome(&rig, "u-2b", "").await;
    assert_eq!(second.state, JobState::Completed, "{}\n{}", second.error, second.log);
    assert!(second.log.contains("reusing the cached Library"), "{}", second.log);
    assert_eq!(imports(&rig).as_deref(), Some("2"), "one Library, imported into twice");
}

#[tokio::test]
async fn unity_generated_files_with_the_signing_values_never_survive_the_build() {
    // The fake writes the passwords into Library/Bee/Android/Prj/... and Temp/ like the real Editor's generated
    // Gradle project may. Neither the cache nor any retained workspace may keep them, on success or failure.
    for (key, mode) in [("u-3a", "leak"), ("u-3b", "leak fail"), ("u-3c", "leak crash")] {
        let rig = rig(Options::default()).await;
        let o = outcome(&rig, key, mode).await;
        assert!(o.state.is_terminal());
        let leaks = root_leaks(&rig);
        assert!(leaks.is_empty(), "{mode}: {leaks:?}");
        assert_no_secrets(&o.log);
        assert_no_secrets(&o.error);
    }
}

#[tokio::test]
async fn a_debug_build_and_an_apk_are_requested_from_the_editor() {
    let rig = rig(Options {
        outputs: "apk",
        extra_android: "  buildType: debug\n",
        ..Options::default()
    })
    .await;
    let o = outcome(&rig, "u-4", "nomapping").await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert!(o.log.contains("(apk debug, Unity 6000.0.23f1)"), "{}", o.log);
    assert_eq!(
        names(&o),
        vec![("apk".to_string(), "unity-fixture-android-1.0.0-1.apk".to_string())]
    );
}

#[tokio::test]
async fn a_project_of_another_editor_version_is_refused_before_unity_starts() {
    let rig = rig(Options::default()).await;
    let p = project("", "2022.3.10f1");
    let id = run(&rig, "u-5", p.path()).await;
    let job = rig.h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    let msg = job.error_message.unwrap_or_default();
    assert!(msg.contains("2022.3.10f1") && msg.contains(UNITY), "{msg}");
    let log = rig
        .h
        .events(id)
        .await
        .iter()
        .map(|e| e.message.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!log.contains("unity-android: no cached Library"), "{log}");
}

#[tokio::test]
async fn a_worker_without_that_editor_refuses_and_names_what_it_has() {
    let rig = rig(Options {
        with_editor: false,
        ..Options::default()
    })
    .await;
    let o = outcome(&rig, "u-6", "").await;
    assert_eq!(o.state, JobState::Failed);
    assert!(
        o.error.contains("Unity Editor 6000.0.23f1 is not installed"),
        "{}",
        o.error
    );
    assert!(o.error.contains("installed: none"), "{}", o.error);
}

#[tokio::test]
async fn a_flavor_is_refused_for_unity() {
    let rig = rig(Options {
        extra_android: "  flavor: free\n",
        ..Options::default()
    })
    .await;
    let o = outcome(&rig, "u-7", "").await;
    assert_eq!(o.state, JobState::Failed);
    assert!(o.error.contains("no product flavors"), "{}", o.error);
}

#[tokio::test]
async fn an_artifact_that_does_not_match_the_job_is_refused_at_verification() {
    for (key, mode, why) in [
        ("u-8a", "wrongcode", "versionCode is 1001"),
        ("u-8b", "unsigned", "not signed"),
        (
            "u-8c",
            "resultcode",
            "built versionCode 2 but the job's build number is 1",
        ),
        ("u-8d", "ignoreversion", "built version `0.0.0`"),
        ("u-8e", "evilname", "invalid artifact file name"),
    ] {
        let rig = rig(Options::default()).await;
        let o = outcome(&rig, key, mode).await;
        assert_eq!(o.state, JobState::Failed, "{mode}: {}", o.log);
        assert!(o.error.contains(why), "{mode}: `{}`", o.error);
        assert!(o.artifacts.is_empty(), "{mode}: nothing is published");
        assert_no_secrets(&o.error);
        assert_no_secrets(&o.log);
    }
}

#[tokio::test]
async fn editor_failures_are_build_failures_with_the_log_tail_and_no_secrets() {
    let rig_a = rig(Options::default()).await;
    let o = outcome(&rig_a, "u-9a", "fail").await;
    assert_eq!(o.state, JobState::Failed);
    assert_eq!(o.code.as_deref(), Some("build_failed"));
    assert!(o.error.contains("BuildPlayer finished with Failed"), "{}", o.error);

    let rig_b = rig(Options::default()).await;
    let o = outcome(&rig_b, "u-9b", "crash").await;
    assert_eq!(o.state, JobState::Failed);
    assert!(o.error.contains("without a usable result"), "{}", o.error);
    assert!(o.log.contains("unity log: Importing assets..."), "{}", o.log);
    assert_no_secrets(&o.error);
    assert_no_secrets(&o.log);
}

/// The real Editor: a throwaway Unity project, a throwaway keystore made by `keytool`, the pinned bundletool.
/// Environment: `JBB_ANDROID_E2E=1`, `JBB_E2E_UNITY_PROJECT` (a project directory; it is copied, never built in
/// place), `JBB_E2E_UNITY_EDITOR` (Unity.exe, whose version must be the project's), `JBB_E2E_UNITY_BUNDLE_ID`,
/// `JAVA_HOME`, `ANDROID_HOME`, `JBB_BUNDLETOOL_JAR`, `JBB_E2E_WORK`; optional `JBB_E2E_OUTPUTS`,
/// `JBB_E2E_NDK`, `JBB_E2E_UNITY_SDK`, `JBB_E2E_UNITY_JDK` (the Editor's Unity-compatible SDK and JDK 17 when the
/// Hub did not install them next to it), `JBB_E2E_KEEP_DIR`.
#[tokio::test]
#[ignore = "needs the Unity Editor with Android Build Support, a JDK, the Android SDK/NDK, bundletool; set JBB_ANDROID_E2E=1"]
async fn real_unity_android_aab() {
    if std::env::var("JBB_ANDROID_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: JBB_ANDROID_E2E is not 1");
        return;
    }
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} must be set"));
    let java_home = PathBuf::from(var("JAVA_HOME"));
    let android_home = PathBuf::from(var("ANDROID_HOME"));
    let editor = PathBuf::from(var("JBB_E2E_UNITY_EDITOR"));
    let source = PathBuf::from(var("JBB_E2E_UNITY_PROJECT"));
    let bundle_id = var("JBB_E2E_UNITY_BUNDLE_ID");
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
    let version = jbb_unity_editor::read_project_version(&source).unwrap();

    // Never build in the given directory: copy it without its caches.
    let project_dir = work.join("unity_project");
    if project_dir.exists() {
        std::fs::remove_dir_all(&project_dir).unwrap();
    }
    copy_project(&source, &project_dir);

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

    let cfg = AndroidConfig::new(&root)
        .with_java_home(&java_home)
        .with_android_home(&android_home)
        .with_gradle_user_home(work.join("gradle-home"))
        .with_bundletool(var("JBB_BUNDLETOOL_JAR"), std::env::var("JBB_BUNDLETOOL_SHA256").ok());
    let mut adapter = UnityAndroidAdapter::new(AndroidEngine::new(cfg));
    if let Ok(ndk) = std::env::var("JBB_E2E_NDK") {
        adapter = adapter.with_ndk(ndk);
    }
    // The Editor's own tools: a Unity-compatible SDK, JDK 17, NDK (default: the Hub's, next to the Editor).
    if let Ok(sdk) = std::env::var("JBB_E2E_UNITY_SDK") {
        adapter = adapter.with_unity_sdk(sdk);
    }
    if let Ok(jdk) = std::env::var("JBB_E2E_UNITY_JDK") {
        adapter = adapter.with_unity_jdk(jdk);
    }
    let mut registry = AdapterRegistry::new();
    registry.register(Framework::Unity, Platform::Android, Arc::new(adapter));
    let mut ocfg: OrchestratorConfig = default_cfg();
    ocfg.tools
        .insert("java".into(), java_home.join("bin").join(exe("java")));
    ocfg.tools.insert("keytool".into(), keytool);
    ocfg.tools.insert(format!("unity@{version}"), editor);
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
        .replace("com.example.unity", &bundle_id)
        .replace(UNITY, &version)
        .replace("unity-fixture-android", "unity-e2e-android");
    api.client.register_project(&manifest).await.unwrap();
    let rig = Rig {
        h,
        api,
        holder: tempfile::tempdir().unwrap(),
    };
    let started = std::time::Instant::now();
    let id = run_project(&rig, "real-1", "unity-e2e-android", &project_dir).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(100 * 60);
    let job = loop {
        let j = rig.h.db.get_job(id).await.unwrap();
        if j.state.is_terminal() {
            break j;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the build did not finish in 100 minutes"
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
    eprintln!("state {:?} duration {:?}", job.state, started.elapsed());
    assert_no_secrets(&log);
    let leaks = root_leaks(&rig);
    assert!(leaks.is_empty(), "{leaks:?}");
    assert_eq!(job.state, JobState::Completed, "{:?}\n{log}", job.error_message);
    let artifacts = rig.h.db.list_artifacts(id).await.unwrap();
    assert!(
        artifacts.iter().any(|a| a.kind == outputs),
        "no {outputs}: {artifacts:?}"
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
    eprintln!("cert {}", info.cert_sha256);
}

/// A copy of a Unity project without `Library`, `Temp`, `Logs`, `Builds` and `obj`.
fn copy_project(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if matches!(
            name.as_str(),
            "Library" | "Temp" | "Logs" | "Builds" | "obj" | ".git" | "UserSettings"
        ) {
            continue;
        }
        let dest = to.join(&name);
        if e.path().is_dir() {
            copy_project(&e.path(), &dest);
        } else {
            std::fs::copy(e.path(), dest).unwrap();
        }
    }
}
