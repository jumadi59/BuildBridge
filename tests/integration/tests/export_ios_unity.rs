#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `export-ios` with the real `unity-ios-export` adapter and the fake Unity Editor: argv, environment, Library cache
//! keyed by target, `Temp`/`Logs` purge, the checks of the result against the job, cancel, and the published
//! `xcode-project` artifact. The real Editor test is `#[ignore]` and env-gated (`JBB_REAL_UNITY=1`).

use jbb_adapter_unity_export::{FORBIDDEN_ENV_PREFIXES, UnityIosExportAdapter};
use jbb_core::{Framework, JobId, JobState, Platform, Target};
use jbb_database::ArtifactRecord;
use jbb_integration_tests::{ApiFixture, Harness, default_cfg, fake_unity_path};
use jbb_orchestrator::{AdapterRegistry, OrchestratorConfig};
use jbb_protocol::CreateJobRequest;
use jbb_transfer::{PackOptions, pack_dir};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const UNITY: &str = "6000.0.23f1";
const PROJECT_ID: &str = "unity-export-fixture";

fn yaml(entry: &str) -> String {
    format!(
        r#"schemaVersion: 1
project:
  id: {PROJECT_ID}
  name: Unity Export Fixture
  framework: unity
  bundleId: com.example.unity
source:
  mode: unity-export
unity:
  projectVersion: {UNITY}
build:
  version: "1.0.0"
  entry: {entry}
  scheme: Unity-iPhone
signing:
  profileRef: jumbox-apple
  mode: automatic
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

/// A worker that only exports: the exporter slot holds the adapter, nothing else is registered.
async fn rig(with_editor: bool, entry: &str) -> Rig {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let cache = dir.path().join("jbb").join("cache").join("unity");
    let mut registry = AdapterRegistry::new();
    registry.register_exporter(
        Framework::Unity,
        Platform::Ios,
        Arc::new(UnityIosExportAdapter::new(cache)),
    );
    let mut ocfg: OrchestratorConfig = default_cfg();
    if with_editor {
        ocfg.tools.insert(format!("unity@{UNITY}"), fake_unity_path());
    }
    let h = Harness::start_in_hooked(dir, ocfg, registry, async move |_, _, _| {}).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(&yaml(entry)).await.unwrap();
    Rig {
        h,
        api,
        holder: tempfile::tempdir().unwrap(),
    }
}

/// A Unity project: its version file and the fake Editor's behaviour switches.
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
    std::fs::write(p.join("ProjectSettings/FakeBundleId.txt"), "com.example.unity").unwrap();
    // A stale exporter in the snapshot is overwritten by the worker's.
    std::fs::create_dir_all(p.join("Assets/Editor/JumboxBuildBridge")).unwrap();
    std::fs::write(p.join("Assets/Editor/JumboxBuildBridge/JbbExporter.cs"), "// stale").unwrap();
    d
}

async fn submit(rig: &Rig, key: &str, p: &Path) -> JobId {
    let archive = rig.holder.path().join(format!("{key}.tar.zst"));
    let packed = pack_dir(p, &archive, &PackOptions::default()).unwrap();
    let (job, _) = rig
        .api
        .client
        .create_job(
            key,
            &CreateJobRequest {
                project_id: PROJECT_ID.into(),
                target: Target::ExportIos,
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
    id: JobId,
    state: JobState,
    code: Option<String>,
    error: String,
    log: String,
    artifacts: Vec<ArtifactRecord>,
    build_number: Option<u32>,
}

async fn finish(rig: &Rig, id: JobId) -> Outcome {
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
        id,
        state: job.state,
        code: job.error_code,
        error: job.error_message.unwrap_or_default(),
        log,
        artifacts: rig.h.db.list_artifacts(id).await.unwrap(),
        build_number: job.build_number,
    }
}

async fn outcome(rig: &Rig, key: &str, mode: &str) -> Outcome {
    let p = project(mode, UNITY);
    let id = submit(rig, key, p.path()).await;
    finish(rig, id).await
}

fn cache_library(rig: &Rig) -> PathBuf {
    rig.h
        .root
        .path()
        .join("cache/unity")
        .join(PROJECT_ID)
        .join(UNITY)
        .join("ios-export/Library")
}

fn entries(archive: &Path) -> Vec<(String, Vec<u8>)> {
    let f = std::fs::File::open(archive).unwrap();
    let mut tar = tar::Archive::new(zstd::stream::read::Decoder::new(f).unwrap());
    let mut out = Vec::new();
    for e in tar.entries().unwrap() {
        let mut e = e.unwrap();
        let name = e.path().unwrap().to_string_lossy().replace('\\', "/");
        let mut data = Vec::new();
        e.read_to_end(&mut data).unwrap();
        out.push((name, data));
    }
    out
}

#[tokio::test]
async fn an_export_publishes_the_xcode_project_and_reserves_no_build_number() {
    let rig = rig(true, "Unity-iPhone.xcodeproj").await;
    // The exporter makes the worker neither an iOS builder nor a distributor.
    let info = rig.api.client.worker().await.unwrap();
    assert!(info.platforms.is_empty(), "{:?}", info.platforms);
    assert!(!info.distribution);
    assert!(info.targets.contains(&Target::ExportIos));

    // The fake Editor checks the argument vector strictly (batch switches, -buildTarget iOS, the Export method,
    // an integer -jbbBuild), so a completed job means the worker passed what the exporter needs.
    let o = outcome(&rig, "x-1", "").await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    assert_eq!(o.build_number, None, "an export reserves nothing");
    for expect in [
        "unity-ios-export: installed the exporter into the worker's copy of the project",
        "unity-ios-export: no cached Library",
        "unity-ios-export: com.example.unity 1.0.0 (Unity 6000.0.23f1",
        "unity-ios-export: packed Unity-iPhone.xcodeproj as xcode-project.tar.zst",
    ] {
        assert!(o.log.contains(expect), "missing `{expect}` in\n{}", o.log);
    }
    let kinds: Vec<&str> = o.artifacts.iter().map(|a| a.kind.as_str()).collect();
    assert_eq!(kinds, ["xcode-project"]);
    let a = &o.artifacts[0];
    let packed = rig.h.root.artifacts_dir().join(&a.rel_path);
    let names: Vec<String> = entries(&packed).into_iter().map(|(n, _)| n).collect();
    assert!(
        names
            .iter()
            .any(|n| n.ends_with("Unity-iPhone.xcodeproj/project.pbxproj")),
        "{names:?}"
    );
    assert!(names.iter().any(|n| n.ends_with("Data/level0")), "{names:?}");
    // The fake's Info.plist carries the placeholder build number: the Mac job rewrites it, nothing ships it.
    let plist = entries(&packed)
        .into_iter()
        .find(|(n, _)| n.ends_with("Info.plist"))
        .map(|(_, d)| String::from_utf8(d).unwrap())
        .unwrap();
    assert!(plist.contains("<string>1</string>"), "{plist}");
}

#[tokio::test]
async fn the_editor_sees_no_signing_and_no_android_environment() {
    let rig = rig(true, "Unity-iPhone.xcodeproj").await;
    // `strictenv`: the fake fails the export when any signing or Android toolchain variable reaches it.
    // `trace`: it records the names of the variables it did get, into its Library (which the cache keeps).
    let o = outcome(&rig, "e-1", "strictenv trace").await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
    let names = std::fs::read_to_string(cache_library(&rig).join("fake-env")).unwrap();
    let names: Vec<&str> = names.lines().collect();
    assert!(names.contains(&"PATH"), "{names:?}");
    for n in &names {
        let upper = n.to_ascii_uppercase();
        assert!(
            FORBIDDEN_ENV_PREFIXES.iter().all(|p| !upper.starts_with(p))
                && !upper.contains("PASSWORD")
                && !upper.contains("KEYSTORE")
                && !upper.contains("SIGN"),
            "`{n}` reached the Editor of an export: {names:?}"
        );
    }
    assert_eq!(o.artifacts.len(), 1);
}

#[tokio::test]
async fn the_library_is_kept_per_target_and_temp_and_logs_never_stay() {
    let rig = rig(true, "Unity-iPhone.xcodeproj").await;
    let first = outcome(&rig, "c-1", "trace").await;
    assert_eq!(first.state, JobState::Completed, "{}\n{}", first.error, first.log);
    assert!(
        first.log.contains("kept the Library for the next export"),
        "{}",
        first.log
    );
    let lib = cache_library(&rig);
    assert_eq!(std::fs::read_to_string(lib.join("fake-imports")).unwrap(), "1");
    // The export's Library is not where an Android build of this project and version keeps its own.
    let android_lib = rig
        .h
        .root
        .path()
        .join("cache/unity")
        .join(PROJECT_ID)
        .join(UNITY)
        .join("Library");
    assert!(!android_lib.exists(), "the iOS export wrote into the Android cache key");
    // Temp (with the editor's lock file) and Logs were deleted before the Library was kept, and not cached.
    let ws = rig.h.root.workspaces_dir().join(first.id.to_string());
    for gone in ["src/Temp", "src/Logs"] {
        assert!(!ws.join(gone).exists(), "{gone} stayed in the workspace");
    }
    assert!(!lib.join("Temp").exists() && !lib.parent().unwrap().join("Temp").exists());

    let second = outcome(&rig, "c-2", "trace").await;
    assert_eq!(second.state, JobState::Completed, "{}\n{}", second.error, second.log);
    assert!(second.log.contains("reusing the cached Library"), "{}", second.log);
    assert_eq!(std::fs::read_to_string(lib.join("fake-imports")).unwrap(), "2");
}

#[tokio::test]
async fn a_lock_file_from_the_snapshot_does_not_stop_the_editor() {
    let rig = rig(true, "Unity-iPhone.xcodeproj").await;
    let p = project("", UNITY);
    std::fs::create_dir_all(p.path().join("Temp")).unwrap();
    std::fs::write(p.path().join("Temp/UnityLockfile"), "other machine").unwrap();
    let id = submit(&rig, "l-1", p.path()).await;
    let o = finish(&rig, id).await;
    assert_eq!(o.state, JobState::Completed, "{}\n{}", o.error, o.log);
}

async fn refused(rig: &Rig, key: &str, mode: &str, editor_version: &str) -> Outcome {
    let p = project(mode, editor_version);
    let id = submit(rig, key, p.path()).await;
    let o = finish(rig, id).await;
    assert_eq!(o.state, JobState::Failed, "{}", o.log);
    assert!(o.artifacts.is_empty(), "{:?}", o.artifacts);
    o
}

#[tokio::test]
async fn a_project_of_another_editor_version_is_refused_before_unity_starts() {
    let rig = rig(true, "Unity-iPhone.xcodeproj").await;
    let o = refused(&rig, "v-1", "trace", "6000.0.1f1").await;
    assert!(
        o.error.contains("ProjectVersion.txt says Unity 6000.0.1f1"),
        "{}",
        o.error
    );
    assert!(!cache_library(&rig).exists(), "Unity must not have run");
}

#[tokio::test]
async fn a_worker_without_that_editor_refuses_and_names_what_it_has() {
    let rig = rig(false, "Unity-iPhone.xcodeproj").await;
    let o = refused(&rig, "n-1", "", UNITY).await;
    assert!(o.error.contains("not installed on this worker"), "{}", o.error);
    assert!(o.error.contains("iOS Build Support"), "{}", o.error);
    assert!(o.error.contains("installed: none"), "{}", o.error);
}

#[tokio::test]
async fn what_the_exporter_reports_must_match_the_job() {
    let rig = rig(true, "Unity-iPhone.xcodeproj").await;
    // Another project name than the manifest's build.entry.
    let o = refused(&rig, "r-1", "wrongproject", UNITY).await;
    assert!(o.error.contains("build.entry"), "{}", o.error);
    // A build number that is not the placeholder the worker passed.
    let o = refused(&rig, "r-2", "wrongbuild", UNITY).await;
    assert!(o.error.contains("placeholder"), "{}", o.error);
    // No bundle id reported.
    let o = refused(&rig, "r-3", "nobundle", UNITY).await;
    assert!(o.error.contains("bundle id"), "{}", o.error);
    // A project the exporter reports but did not write.
    let o = refused(&rig, "r-4", "noproject", UNITY).await;
    assert!(o.error.contains("not in its output directory"), "{}", o.error);
}

#[tokio::test]
async fn editor_failures_are_build_failures_and_a_failed_run_does_not_keep_its_library() {
    let rig = rig(true, "Unity-iPhone.xcodeproj").await;
    let o = refused(&rig, "f-1", "trace fail", UNITY).await;
    assert_eq!(o.code.as_deref(), Some("build_failed"));
    assert!(o.error.contains("no enabled scenes"), "{}", o.error);
    let o = refused(&rig, "f-2", "trace crash", UNITY).await;
    assert!(o.error.contains("without a usable result"), "{}", o.error);
    assert!(o.log.contains("unity log"), "the log tail is reported: {}", o.log);
}

#[tokio::test]
async fn cancelling_an_export_stops_the_editor_and_leaves_no_temp_or_cache() {
    let rig = rig(true, "Unity-iPhone.xcodeproj").await;
    let p = project("trace hang", UNITY);
    let id = submit(&rig, "k-1", p.path()).await;
    let _ = rig
        .h
        .wait_for(id, "the export to start", |j| j.state == JobState::Building)
        .await;
    let lock = rig
        .h
        .root
        .workspaces_dir()
        .join(id.to_string())
        .join("src/Temp/UnityLockfile");
    for _ in 0..400 {
        if lock.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(lock.exists(), "the fake Editor never started");
    rig.api.client.cancel(id).await.unwrap();
    assert_eq!(rig.h.wait_terminal(id).await.state, JobState::Cancelled);
    // A killed Editor does not hand its Library to the cache.
    assert!(!cache_library(&rig).exists());
    let ws = rig.h.root.workspaces_dir().join(id.to_string());
    for gone in ["src/Temp", "src/Logs"] {
        assert!(!ws.join(gone).exists(), "{gone} stayed after the cancel");
    }
}

#[tokio::test]
async fn the_timeout_is_the_one_value_the_worker_and_the_client_agree_on() {
    use jbb_orchestrator::BuildAdapter;
    let a = UnityIosExportAdapter::new("/c");
    assert_eq!(a.timeout(), Some(jbb_core::EXPORT_IOS_TIMEOUT));
    assert_eq!(a.name(), "unity-ios-export");
    assert!(a.requires_snapshot());
}

#[tokio::test]
async fn an_entry_that_is_not_an_xcode_project_name_is_refused_at_preflight() {
    let rig = rig(true, "Build/Unity-iPhone.xcodeproj").await;
    let o = refused(&rig, "p-1", "", UNITY).await;
    assert!(o.error.contains("build.entry"), "{}", o.error);
}

/// The real Editor on the throwaway project of `JBB_E2E_UNITY_PROJECT`: exports it, then checks the archive.
/// Needs `JBB_REAL_UNITY=1`, `JBB_E2E_UNITY_PROJECT` (copied without Library, never modified), `JBB_E2E_UNITY_EDITOR`
/// (Unity.exe of the project's version, with iOS Build Support), `JBB_E2E_UNITY_BUNDLE_ID` (the project's iOS bundle
/// id) and `JBB_E2E_WORK`. Optional `JBB_E2E_KEEP_DIR` receives the archive.
#[tokio::test]
#[ignore = "needs the Unity Editor with iOS Build Support; set JBB_REAL_UNITY=1"]
async fn real_unity_ios_export() {
    if std::env::var("JBB_REAL_UNITY").as_deref() != Ok("1") {
        eprintln!("skipped: JBB_REAL_UNITY is not 1");
        return;
    }
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} must be set"));
    let source = PathBuf::from(var("JBB_E2E_UNITY_PROJECT"));
    let editor = PathBuf::from(var("JBB_E2E_UNITY_EDITOR"));
    let bundle_id = var("JBB_E2E_UNITY_BUNDLE_ID");
    let work = PathBuf::from(var("JBB_E2E_WORK"));
    let version = jbb_unity_editor::read_project_version(&source).unwrap();

    let project_dir = work.join("unity_ios_export_project");
    if project_dir.exists() {
        std::fs::remove_dir_all(&project_dir).unwrap();
    }
    copy_project(&source, &project_dir);

    let dir = Arc::new(tempfile::tempdir().unwrap());
    let cache = dir.path().join("jbb").join("cache").join("unity");
    let mut registry = AdapterRegistry::new();
    registry.register_exporter(
        Framework::Unity,
        Platform::Ios,
        Arc::new(UnityIosExportAdapter::new(cache)),
    );
    let mut ocfg: OrchestratorConfig = default_cfg();
    ocfg.tools.insert(format!("unity@{version}"), editor);
    let h = Harness::start_in_hooked(dir, ocfg, registry, async move |_, _, _| {}).await;
    let api = ApiFixture::start(&h).await;
    let manifest = yaml("Unity-iPhone.xcodeproj")
        .replace("com.example.unity", &bundle_id)
        .replace(UNITY, &version);
    api.client.register_project(&manifest).await.unwrap();
    let rig = Rig {
        h,
        api,
        holder: tempfile::tempdir().unwrap(),
    };
    let started = std::time::Instant::now();
    let id = submit(&rig, "real-1", &project_dir).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(100 * 60);
    let job = loop {
        let j = rig.h.db.get_job(id).await.unwrap();
        if j.state.is_terminal() {
            break j;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the export did not finish in 100 minutes"
        );
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    };
    let o = finish(&rig, id).await;
    eprintln!("---- job log ----\n{}\n---- end ----", o.log);
    eprintln!("state {:?} duration {:?}", job.state, started.elapsed());
    assert_eq!(job.state, JobState::Completed, "{:?}\n{}", job.error_message, o.log);
    let a = o
        .artifacts
        .iter()
        .find(|a| a.kind == "xcode-project")
        .expect("an xcode-project");
    let packed = rig.h.root.artifacts_dir().join(&a.rel_path);
    let all = entries(&packed);
    eprintln!(
        "ARTIFACT {} {} bytes sha256 {} ({} entries)",
        a.name,
        a.size,
        a.sha256,
        all.len()
    );
    for must in ["Unity-iPhone.xcodeproj/project.pbxproj", "Info.plist"] {
        assert!(all.iter().any(|(n, _)| n.ends_with(must)), "no {must}");
    }
    if let Some(keep) = std::env::var_os("JBB_E2E_KEEP_DIR") {
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::copy(&packed, Path::new(&keep).join(&a.name)).unwrap();
    }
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
