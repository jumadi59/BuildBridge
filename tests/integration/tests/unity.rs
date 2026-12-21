#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Unity support end to end: the client runs a (fake) Unity Editor in batch mode, the
//! exported Xcode project is uploaded, and the worker builds it with the fake `xcodebuild`.
//!
//! NOTE: no real Unity or Xcode is involved here; see ADR 0004 for what that leaves unproven.

use jbb_client::unity::{self, ExportRequest, UnityError};
use jbb_core::{JobState, Target};
use jbb_integration_tests::{ApiFixture, Harness, UNITY_MANIFEST_YAML, fake_unity_path, native_cfg, unity_registry};
use jbb_protocol::CreateJobRequest;
use jbb_transfer::{PackOptions, pack_dir};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A minimal Unity project directory the fake Editor accepts.
fn unity_project(bundle: &str, mode: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("ProjectSettings")).unwrap();
    std::fs::write(
        dir.path().join("ProjectSettings/ProjectVersion.txt"),
        "m_EditorVersion: 6000.0.23f1\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("ProjectSettings/FakeBundleId.txt"), bundle).unwrap();
    if let Some(m) = mode {
        std::fs::write(dir.path().join("ProjectSettings/FakeMode.txt"), m).unwrap();
    }
    unity::install_exporter(dir.path()).unwrap();
    dir
}

fn request(project: &Path, output: &Path, bundle: &str) -> ExportRequest {
    ExportRequest {
        project: project.to_path_buf(),
        editor: fake_unity_path(),
        output: output.to_path_buf(),
        version: "1.0.0".into(),
        build_number: 1,
        expected_bundle_id: bundle.into(),
        timeout: Duration::from_secs(60),
    }
}

#[tokio::test]
async fn editor_export_is_checked_before_anything_is_uploaded() {
    let out = tempfile::tempdir().unwrap();
    let ok = unity_project("com.example.unity", None);
    let name = unity::export_xcode_project(&request(ok.path(), &out.path().join("x"), "com.example.unity"))
        .await
        .unwrap();
    assert_eq!(name, "Unity-iPhone.xcodeproj");
    assert!(out.path().join("x/Data/level0").is_file());

    // A bundle id that differs from the manifest is refused with both values named.
    let o2 = out.path().join("mismatch");
    let e = unity::export_xcode_project(&request(ok.path(), &o2, "com.other.app"))
        .await
        .unwrap_err();
    assert!(matches!(e, UnityError::Invalid(_)), "{e}");
    assert!(
        e.to_string().contains("com.example.unity") && e.to_string().contains("com.other.app"),
        "{e}"
    );

    // The Editor reporting a failure surfaces its message.
    let failing = unity_project("com.example.unity", Some("fail"));
    let e = unity::export_xcode_project(&request(failing.path(), &out.path().join("f"), "com.example.unity"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("no enabled scenes"), "{e}");

    // A crash without a result file shows the end of the Editor log.
    let crashing = unity_project("com.example.unity", Some("crash"));
    let e = unity::export_xcode_project(&request(crashing.path(), &out.path().join("c"), "com.example.unity"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("Importing assets"), "{e}");

    // No bundle id in the result is not trusted.
    let nobundle = unity_project("com.example.unity", Some("nobundle"));
    assert!(
        unity::export_xcode_project(&request(nobundle.path(), &out.path().join("n"), "com.example.unity"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn hung_editor_is_stopped_at_the_timeout() {
    let out = tempfile::tempdir().unwrap();
    let hung = unity_project("com.example.unity", Some("hang"));
    let mut req = request(hung.path(), &out.path().join("h"), "com.example.unity");
    req.timeout = Duration::from_millis(500);
    let e = unity::export_xcode_project(&req).await.unwrap_err();
    assert!(e.to_string().contains("did not finish"), "{e}");
}

#[tokio::test]
async fn preconditions_protect_the_project_and_the_output() {
    let out = tempfile::tempdir().unwrap();
    // Exporter not installed: told how to install, nothing is touched.
    let bare = tempfile::tempdir().unwrap();
    let e = unity::export_xcode_project(&request(bare.path(), &out.path().join("a"), "x"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("jbb unity install"), "{e}");
    assert!(!bare.path().join("Assets/Editor").exists());

    // A project another Editor instance has open is not touched.
    let open = unity_project("com.example.unity", None);
    std::fs::create_dir_all(open.path().join("Temp")).unwrap();
    std::fs::write(open.path().join("Temp/UnityLockfile"), b"").unwrap();
    let e = unity::export_xcode_project(&request(open.path(), &out.path().join("b"), "com.example.unity"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("open"), "{e}");

    // Never exports into a directory that already holds files.
    let busy = out.path().join("busy");
    std::fs::create_dir_all(&busy).unwrap();
    std::fs::write(busy.join("old.txt"), b"x").unwrap();
    let ok = unity_project("com.example.unity", None);
    let e = unity::export_xcode_project(&request(ok.path(), &busy, "com.example.unity"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("not empty"), "{e}");
    assert!(busy.join("old.txt").is_file());
}

struct Export {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

async fn export() -> Export {
    let project = unity_project("com.example.unity", None);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("export");
    unity::export_xcode_project(&request(project.path(), &root, "com.example.unity"))
        .await
        .unwrap();
    Export { _dir: dir, root }
}

async fn run_job(h: &Harness, api: &ApiFixture, key: &str, root: &Path) -> jbb_core::JobId {
    api.client.register_project(UNITY_MANIFEST_YAML).await.unwrap();
    let archive = root.parent().unwrap().join(format!("{key}.tar.zst"));
    let packed = pack_dir(root, &archive, &PackOptions::default()).unwrap();
    let (job, _) = api
        .client
        .create_job(
            key,
            &CreateJobRequest {
                project_id: "unity-fixture".into(),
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
    let _ = h;
    job.id
}

fn log(events: &[jbb_database::EventRecord]) -> String {
    events.iter().map(|e| e.message.as_str()).collect::<Vec<_>>().join("\n")
}

#[tokio::test]
async fn exported_unity_project_builds_a_verified_ipa() {
    let h = Harness::start_with(native_cfg(), unity_registry()).await;
    let api = ApiFixture::start(&h).await;
    assert!(
        api.client
            .worker()
            .await
            .unwrap()
            .snapshot_frameworks
            .contains(&jbb_core::Framework::Unity)
    );
    let ex = export().await;
    let id = run_job(&h, &api, "u-1", &ex.root).await;
    let job = h.wait_terminal(id).await;
    let events = h.events(id).await;
    assert_eq!(
        job.state,
        JobState::Completed,
        "{:?}\n{}",
        job.error_message,
        log(&events)
    );
    let text = log(&events);
    assert!(
        text.contains("unity: version/build now follow the build settings in 1 Info.plist file(s)"),
        "{text}"
    );
    assert!(text.contains("unity: dSYMs: Unity-iPhone.app.dSYM"), "{text}");
    assert!(text.contains("verified unity-fixture-1.0.0-1.ipa"), "{text}");
    let artifacts = api.client.artifacts(id).await.unwrap();
    assert!(artifacts.artifacts.iter().any(|a| a.kind == "ipa"));
}

#[tokio::test]
async fn an_upload_that_is_not_a_unity_export_is_refused_with_a_hint() {
    let h = Harness::start_with(native_cfg(), unity_registry()).await;
    let api = ApiFixture::start(&h).await;
    let ex = export().await;
    std::fs::remove_dir_all(ex.root.join("Data")).unwrap();
    let id = run_job(&h, &api, "u-2", &ex.root).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert!(
        job.error_message.unwrap_or_default().contains("Unity iOS export"),
        "message"
    );

    // Uploading the Unity *project* instead of its export names the missing entry.
    let project = unity_project("com.example.unity", None);
    let id = run_job(&h, &api, "u-3", project.path()).await;
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert!(
        job.error_message.unwrap_or_default().contains("not the Unity project"),
        "message"
    );
}

#[tokio::test]
async fn a_unity_block_on_a_native_manifest_is_rejected() {
    let h = Harness::start_with(native_cfg(), unity_registry()).await;
    let api = ApiFixture::start(&h).await;
    let flutter_like = UNITY_MANIFEST_YAML.replace("framework: unity", "framework: native-ios");
    // The manifest itself is invalid for native-ios (unity block), so validation refuses it.
    assert!(api.client.register_project(&flutter_like).await.is_err());
}

/// Relative paths of Info.plist files up to two levels deep (diagnostics for the real-Editor test).
fn walk_info_plists(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(root).unwrap().flatten() {
        let p = e.path();
        if p.join("Info.plist").is_file() {
            out.push(format!("{}/Info.plist", e.file_name().to_string_lossy()));
        }
    }
    out.sort();
    out
}

/// Opt-in check against a REAL Unity Editor (not run by default; needs iOS Build Support and a
/// license). `JBB_REAL_UNITY_PROJECT` = project dir (with an enabled scene), `JBB_REAL_UNITY_BUNDLE_ID`
/// = its iOS bundle id. Run: `cargo test -p jbb-integration-tests --test unity -- --ignored real_unity`.
#[tokio::test]
#[ignore = "needs a real Unity Editor"]
async fn real_unity_editor_exports_an_xcode_project() {
    let project = PathBuf::from(std::env::var("JBB_REAL_UNITY_PROJECT").expect("JBB_REAL_UNITY_PROJECT"));
    let bundle = std::env::var("JBB_REAL_UNITY_BUNDLE_ID").expect("JBB_REAL_UNITY_BUNDLE_ID");
    let version = unity::read_project_version(&project).unwrap();
    let editor = unity::find_editor(&version, None).unwrap();
    unity::install_exporter(&project).unwrap();
    let out = tempfile::tempdir().unwrap();
    let dest = out.path().join("export");
    let name = unity::export_xcode_project(&ExportRequest {
        project: project.clone(),
        editor,
        output: dest.clone(),
        version: "1.2.3".into(),
        build_number: 45,
        expected_bundle_id: bundle,
        timeout: Duration::from_secs(1800),
    })
    .await
    .unwrap();
    assert_eq!(name, "Unity-iPhone.xcodeproj");
    for p in [
        "Data",
        "Libraries",
        "Info.plist",
        "Unity-iPhone.xcodeproj/project.pbxproj",
    ] {
        assert!(dest.join(p).exists(), "{p} missing from the real export");
    }
    let plist = plist::Value::from_file(dest.join("Info.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    println!(
        "CFBundleShortVersionString={:?} CFBundleVersion={:?}",
        plist.get("CFBundleShortVersionString"),
        plist.get("CFBundleVersion")
    );
    println!(
        "{:?}",
        std::fs::read_dir(&dest)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>()
    );
    let changed = jbb_adapter_unity::propagate_version_variables(&dest).unwrap();
    println!(
        "patched: {:?}",
        changed
            .iter()
            .map(|p| p.strip_prefix(&dest).unwrap().to_path_buf())
            .collect::<Vec<_>>()
    );
    let after = plist::Value::from_file(dest.join("Info.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    assert_eq!(after["CFBundleVersion"].as_string(), Some("$(CURRENT_PROJECT_VERSION)"));
    assert_eq!(
        after["CFBundleShortVersionString"].as_string(),
        Some("$(MARKETING_VERSION)")
    );
    for e in walk_info_plists(&dest) {
        println!("plist {}", e);
    }
}
