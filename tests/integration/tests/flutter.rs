#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Flutter adapter end to end against the fake `flutter`, `pod` and `xcodebuild`.
//!
//! NOTE: no real Flutter, CocoaPods or Xcode is involved; see ADR 0005.

use jbb_core::{JobId, JobState, Target};
use jbb_integration_tests::{
    ApiFixture, FLUTTER_MANIFEST_YAML, Harness, default_cfg, fake_flutter_path, fake_xcodebuild_path, flutter_registry,
    install_fake_sdk,
};
use jbb_orchestrator::OrchestratorConfig;
use jbb_protocol::CreateJobRequest;
use jbb_transfer::{PackOptions, pack_dir};
use std::path::Path;

struct Project {
    dir: tempfile::TempDir,
}

/// A tiny Flutter project: the fake xcodebuild reads the bundle id from `<entry>/project.pbxproj`.
fn project(pod: bool, fvm_pin: Option<&str>, mode: Option<&str>) -> Project {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::create_dir_all(p.join("lib")).unwrap();
    std::fs::write(p.join("pubspec.yaml"), "name: fixture\n").unwrap();
    std::fs::write(p.join("pubspec.lock"), "# lock\n").unwrap();
    std::fs::write(p.join("lib/main.dart"), "void main() {}\n").unwrap();
    std::fs::create_dir_all(p.join("ios/Runner.xcworkspace")).unwrap();
    std::fs::write(
        p.join("ios/Runner.xcworkspace/project.pbxproj"),
        "\t\tPRODUCT_BUNDLE_IDENTIFIER = com.example.flutterfx;\n",
    )
    .unwrap();
    if pod {
        std::fs::write(p.join("ios/Podfile"), "platform :ios, '13.0'\n").unwrap();
    }
    if let Some(v) = fvm_pin {
        std::fs::write(p.join(".fvmrc"), format!("{{\"flutter\":\"{v}\"}}")).unwrap();
    }
    if let Some(m) = mode {
        std::fs::write(p.join("FakeFlutterMode.txt"), m).unwrap();
    }
    Project { dir }
}

struct Rig {
    h: Harness,
    api: ApiFixture,
    _sdks: tempfile::TempDir,
}

/// Worker with SDKs 3.22.0 (the default) and 3.24.0, and `pod` when asked.
async fn rig(with_pod: bool, yaml: &str) -> Rig {
    let sdks = tempfile::tempdir().unwrap();
    let default = install_fake_sdk(sdks.path(), "3.22.0", "3.22.0");
    let v324 = install_fake_sdk(sdks.path(), "3.24.0", "3.24.0");
    let mut cfg: OrchestratorConfig = default_cfg();
    cfg.tools.insert("xcodebuild".into(), fake_xcodebuild_path());
    cfg.tools.insert("flutter".into(), default.clone());
    cfg.tools.insert("flutter@3.22.0".into(), default);
    cfg.tools.insert("flutter@3.24.0".into(), v324);
    if with_pod {
        cfg.tools.insert("pod".into(), fake_flutter_path());
    }
    let h = Harness::start_with(cfg, flutter_registry()).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(yaml).await.unwrap();
    Rig { h, api, _sdks: sdks }
}

async fn run(rig: &Rig, key: &str, root: &Path) -> JobId {
    let archive = root.parent().unwrap().join(format!("{key}.tar.zst"));
    let packed = pack_dir(root, &archive, &PackOptions::default()).unwrap();
    let (job, _) = rig
        .api
        .client
        .create_job(
            key,
            &CreateJobRequest {
                project_id: "flutter-fixture".into(),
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

fn log(events: &[jbb_database::EventRecord]) -> String {
    events.iter().map(|e| e.message.as_str()).collect::<Vec<_>>().join("\n")
}

/// Builds the project and returns (final state, failure message, whole log).
async fn outcome(rig: &Rig, key: &str, p: &Project) -> (JobState, String, String) {
    let root = p.dir.path().to_path_buf();
    // The archive is written next to the project, so pack a copy under a sub-directory.
    let holder = tempfile::tempdir().unwrap();
    let src = holder.path().join("src");
    copy_dir(&root, &src);
    let id = run(rig, key, &src).await;
    let job = rig.h.wait_terminal(id).await;
    (
        job.state,
        job.error_message.unwrap_or_default(),
        log(&rig.h.events(id).await),
    )
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type().unwrap().is_dir() {
            copy_dir(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}

#[tokio::test]
async fn builds_a_verified_ipa_with_the_default_sdk() {
    let rig = rig(false, FLUTTER_MANIFEST_YAML).await;
    let (state, err, text) = outcome(&rig, "f-1", &project(true, None, None)).await;
    assert_eq!(state, JobState::Completed, "{err}\n{text}");
    for expect in [
        "flutter: SDK 3.22.0 (flutter)",
        "native dependencies via CocoaPods",
        "flutter: pub get",
        "flutter: build ios --config-only",
        "FLUTTER_BUILD_NAME=1.0.0",
        "FLUTTER_BUILD_NUMBER=1",
        "** ARCHIVE SUCCEEDED **",
        "verified flutter-fixture-1.0.0-1.ipa",
        "flutter: dSYMs: Runner.app.dSYM",
    ] {
        assert!(text.contains(expect), "missing `{expect}` in\n{text}");
    }
    assert!(!text.contains("pod install"), "Flutter installed the pods itself");
}

#[tokio::test]
async fn project_pin_selects_the_matching_sdk() {
    let rig = rig(false, FLUTTER_MANIFEST_YAML).await;
    let (state, err, text) = outcome(&rig, "f-2", &project(false, Some("3.24.0"), None)).await;
    assert_eq!(state, JobState::Completed, "{err}\n{text}");
    assert!(text.contains("flutter: SDK 3.24.0 (flutter@3.24.0)"), "{text}");
    assert!(text.contains("no Podfile"), "{text}");
}

#[tokio::test]
async fn an_sdk_that_is_not_installed_is_refused_with_the_inventory() {
    let rig = rig(false, FLUTTER_MANIFEST_YAML).await;
    let (state, err, _) = outcome(&rig, "f-3", &project(false, Some("3.19.6"), None)).await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("3.19.6") && err.contains("3.22.0, 3.24.0"), "{err}");

    let (state, err, _) = outcome(&rig, "f-4", &project(false, Some("stable"), None)).await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("not an exact version"), "{err}");
}

#[tokio::test]
async fn an_sdk_registered_under_the_wrong_version_is_caught() {
    let sdks = tempfile::tempdir().unwrap();
    // Directory says 3.24.0 but the SDK itself reports 3.10.0.
    let liar = install_fake_sdk(sdks.path(), "3.24.0", "3.10.0");
    let mut cfg = default_cfg();
    cfg.tools.insert("xcodebuild".into(), fake_xcodebuild_path());
    cfg.tools.insert("flutter@3.24.0".into(), liar);
    let h = Harness::start_with(cfg, flutter_registry()).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(FLUTTER_MANIFEST_YAML).await.unwrap();
    let rig = Rig { h, api, _sdks: sdks };
    let (state, err, _) = outcome(&rig, "f-5", &project(false, Some("3.24.0"), None)).await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("reports version 3.10.0"), "{err}");
}

#[tokio::test]
async fn flavor_reaches_flutter_and_the_xcode_configuration() {
    let yaml = FLUTTER_MANIFEST_YAML.replace("  scheme: Runner\n", "  scheme: Runner\n  flavor: staging\n");
    let rig = rig(false, &yaml).await;
    let (state, err, text) = outcome(&rig, "f-6", &project(false, None, None)).await;
    assert_eq!(state, JobState::Completed, "{err}\n{text}");
    assert!(text.contains("FLUTTER_FLAVOR=staging"), "{text}");
}

#[tokio::test]
async fn pod_install_runs_only_when_flutter_left_the_pods_missing() {
    let with = rig(true, FLUTTER_MANIFEST_YAML).await;
    let (state, err, text) = outcome(&with, "f-7", &project(true, None, Some("nopods"))).await;
    assert_eq!(state, JobState::Completed, "{err}\n{text}");
    assert!(
        text.contains("flutter: pod install") && text.contains("Installing fake pods"),
        "{text}"
    );

    let without = rig(false, FLUTTER_MANIFEST_YAML).await;
    let (state, err, _) = outcome(&without, "f-8", &project(true, None, Some("nopods"))).await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("--pod"), "{err}");
}

#[tokio::test]
async fn failures_name_the_cause() {
    let rig = rig(false, FLUTTER_MANIFEST_YAML).await;
    let (state, err, text) = outcome(&rig, "f-9", &project(false, None, Some("pubfail"))).await;
    assert_eq!(state, JobState::Failed);
    assert!(text.contains("version solving failed"), "{err}\n{text}");

    let (state, _, text) = outcome(&rig, "f-10", &project(false, None, Some("buildfail"))).await;
    assert_eq!(state, JobState::Failed);
    assert!(text.contains("fake flutter build failure"), "{text}");

    // Not a Flutter project at all.
    let bare = project(false, None, None);
    std::fs::remove_file(bare.dir.path().join("pubspec.yaml")).unwrap();
    let (state, err, _) = outcome(&rig, "f-11", &bare).await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("pubspec.yaml"), "{err}");

    // dependencyMode cocoapods needs a Podfile.
    let yaml = FLUTTER_MANIFEST_YAML.replace("  scheme: Runner\n", "  scheme: Runner\n  dependencyMode: cocoapods\n");
    let strict = self::rig(false, &yaml).await;
    let (state, err, _) = outcome(&strict, "f-12", &project(false, None, None)).await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("ios/Podfile"), "{err}");
}

#[tokio::test]
async fn lockfile_drift_and_a_missing_lockfile_are_warned_about() {
    let rig = rig(false, FLUTTER_MANIFEST_YAML).await;
    let (state, _, text) = outcome(&rig, "f-13", &project(false, None, Some("lockchange"))).await;
    assert_eq!(state, JobState::Completed);
    assert!(text.contains("pubspec.lock changed during `pub get`"), "{text}");

    let nolock = project(false, None, None);
    std::fs::remove_file(nolock.dir.path().join("pubspec.lock")).unwrap();
    let (state, _, text) = outcome(&rig, "f-14", &nolock).await;
    assert_eq!(state, JobState::Completed);
    assert!(text.contains("no pubspec.lock was uploaded"), "{text}");
}
