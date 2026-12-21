#![allow(clippy::unwrap_used, clippy::expect_used)]
//! KMP adapter (direct integration) end to end against the fake `xcodebuild`.
//!
//! NOTE: Gradle itself never runs here (the real Xcode Run Script would run it); these tests prove the
//! adapter's preparation, checks and environment hand-off. See ADR 0006.

use jbb_core::{JobId, JobState, Target};
use jbb_integration_tests::{
    ApiFixture, Harness, KMP_MANIFEST_YAML, default_cfg, fake_java_home, fake_xcodebuild_path, kmp_registry,
};
use jbb_protocol::CreateJobRequest;
use jbb_transfer::{PackOptions, pack_dir};
use std::path::{Path, PathBuf};

const PBX_WITH_SCRIPT: &str = "\t\tPRODUCT_BUNDLE_IDENTIFIER = com.example.kmpfx;\n\t\tshellScript = \"./gradlew :shared:embedAndSignAppleFrameworkForXcode\";\n";
const WRAPPER_OK: &str = "distributionBase=GRADLE_USER_HOME\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-8.10-bin.zip\ndistributionSha256Sum=abc123\n";

struct Opts {
    pbx: &'static str,
    wrapper: &'static str,
    java_version: Option<&'static str>,
    gradlew: bool,
    wrapper_jar: bool,
    build_script: &'static str,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            pbx: PBX_WITH_SCRIPT,
            wrapper: WRAPPER_OK,
            java_version: Some("17"),
            gradlew: true,
            wrapper_jar: true,
            build_script: "plugins { kotlin(\"multiplatform\") version \"2.0.20\" }\n",
        }
    }
}

fn project(o: &Opts) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::create_dir_all(p.join("gradle/wrapper")).unwrap();
    if o.gradlew {
        std::fs::write(p.join("gradlew"), "#!/bin/sh\r\necho gradle\r\n").unwrap();
    }
    if o.wrapper_jar {
        std::fs::write(p.join("gradle/wrapper/gradle-wrapper.jar"), b"jar").unwrap();
    }
    std::fs::write(p.join("gradle/wrapper/gradle-wrapper.properties"), o.wrapper).unwrap();
    std::fs::write(p.join("build.gradle.kts"), o.build_script).unwrap();
    std::fs::write(p.join("local.properties"), "sdk.dir=C\\:\\\\Users\\\\dev\\\\Android\n").unwrap();
    if let Some(v) = o.java_version {
        std::fs::write(p.join(".java-version"), v).unwrap();
    }
    std::fs::create_dir_all(p.join("iosApp/iosApp.xcodeproj")).unwrap();
    std::fs::write(p.join("iosApp/iosApp.xcodeproj/project.pbxproj"), o.pbx).unwrap();
    dir
}

struct Rig {
    h: Harness,
    api: ApiFixture,
    _dirs: tempfile::TempDir,
    root: PathBuf,
}

/// Worker with JDK 17 and 21 (default = 21 under `jdk`), a Gradle home and an Android SDK.
async fn rig(yaml: &str, jdks: &[&str], default_jdk: bool) -> Rig {
    let dirs = tempfile::tempdir().unwrap();
    let mut cfg = default_cfg();
    cfg.tools.insert("xcodebuild".into(), fake_xcodebuild_path());
    for v in jdks {
        cfg.tools.insert(format!("jdk@{v}"), fake_java_home(dirs.path(), v));
    }
    if default_jdk {
        cfg.tools
            .insert("jdk".into(), fake_java_home(dirs.path(), "default-jdk"));
    }
    cfg.tools.insert("gradle-home".into(), dirs.path().join("gradle-home"));
    cfg.tools.insert("android-sdk".into(), dirs.path().join("android-sdk"));
    let h = Harness::start_with(cfg, kmp_registry()).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(yaml).await.unwrap();
    let root = dirs.path().to_path_buf();
    Rig {
        h,
        api,
        _dirs: dirs,
        root,
    }
}

async fn submit(rig: &Rig, key: &str, p: &Path) -> JobId {
    let holder = tempfile::tempdir().unwrap();
    let archive = holder.path().join("s.tar.zst");
    let packed = pack_dir(p, &archive, &PackOptions::default()).unwrap();
    let (job, _) = rig
        .api
        .client
        .create_job(
            key,
            &CreateJobRequest {
                project_id: "kmp-fixture".into(),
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

async fn outcome(rig: &Rig, key: &str, o: &Opts) -> (JobState, String, String) {
    let p = project(o);
    let id = submit(rig, key, p.path()).await;
    let job = rig.h.wait_terminal(id).await;
    let log = rig
        .h
        .events(id)
        .await
        .iter()
        .map(|e| e.message.clone())
        .collect::<Vec<_>>()
        .join("\n");
    (job.state, job.error_message.unwrap_or_default(), log)
}

#[tokio::test]
async fn pinned_jdk_and_gradle_environment_reach_xcodebuild() {
    let rig = rig(KMP_MANIFEST_YAML, &["17", "21"], true).await;
    let (state, err, log) = outcome(&rig, "k-1", &Opts::default()).await;
    assert_eq!(state, JobState::Completed, "{err}\n{log}");
    let jdk17 = rig.root.join("17").to_string_lossy().into_owned();
    for expect in [
        "kmp: converted gradlew line endings to LF",
        "kmp: removed local.properties",
        "kmp: Gradle 8.10",
        "kmp: Kotlin 2.0.20",
        "kmp: JDK 17",
        &format!("env JAVA_HOME={jdk17}"),
        "env GRADLE_USER_HOME=",
        "env ANDROID_HOME=",
        "env GRADLE_OPTS=-Dorg.gradle.daemon=false",
        "verified kmp-fixture-1.0.0-1.ipa",
    ] {
        assert!(log.contains(expect), "missing `{expect}` in\n{log}");
    }
    let path_line = log.lines().find(|l| l.contains("env PATH=")).unwrap();
    assert!(path_line.contains(&jdk17), "JAVA_HOME/bin leads PATH: {path_line}");
    assert!(
        !log.contains("no `embedAndSignAppleFrameworkForXcode`") && !log.contains("distributionSha256Sum"),
        "{log}"
    );
}

#[tokio::test]
async fn without_a_pin_the_default_jdk_is_used_and_missing_pins_are_listed() {
    let rig = rig(KMP_MANIFEST_YAML, &["17", "21"], true).await;
    let (state, err, log) = outcome(
        &rig,
        "k-2",
        &Opts {
            java_version: None,
            ..Opts::default()
        },
    )
    .await;
    assert_eq!(state, JobState::Completed, "{err}\n{log}");
    assert!(log.contains("kmp: JDK default"), "{log}");

    let (state, err, _) = outcome(
        &rig,
        "k-3",
        &Opts {
            java_version: Some("11"),
            ..Opts::default()
        },
    )
    .await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("JDK 11") && err.contains("17, 21"), "{err}");

    let no_default = self::rig(KMP_MANIFEST_YAML, &["17"], false).await;
    let (state, err, _) = outcome(
        &no_default,
        "k-4",
        &Opts {
            java_version: None,
            ..Opts::default()
        },
    )
    .await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("no default JDK"), "{err}");
}

#[tokio::test]
async fn explicit_manifest_jdk_wins_over_the_project_pin() {
    let yaml = KMP_MANIFEST_YAML.replace("jdk: project-pinned", "jdk: \"21\"");
    let rig = rig(&yaml, &["17", "21"], false).await;
    let (state, err, log) = outcome(&rig, "k-5", &Opts::default()).await;
    assert_eq!(state, JobState::Completed, "{err}\n{log}");
    assert!(log.contains("kmp: JDK 21"), "{log}");
}

#[tokio::test]
async fn wrapper_problems_are_refused_or_warned_about() {
    let rig = rig(KMP_MANIFEST_YAML, &["17"], false).await;
    let (state, err, _) = outcome(
        &rig,
        "k-6",
        &Opts {
            gradlew: false,
            ..Opts::default()
        },
    )
    .await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("gradlew"), "{err}");

    let (state, err, _) = outcome(
        &rig,
        "k-7",
        &Opts {
            wrapper_jar: false,
            ..Opts::default()
        },
    )
    .await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("gradle-wrapper.jar"), "{err}");

    let http = "distributionUrl=http\\://example.com/gradle-8.10-bin.zip\n";
    let (state, err, _) = outcome(
        &rig,
        "k-8",
        &Opts {
            wrapper: http,
            ..Opts::default()
        },
    )
    .await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("https"), "{err}");

    let nosum = "distributionUrl=https\\://mirror.example.com/gradle-7.6.1-bin.zip\n";
    let big = self::rig(KMP_MANIFEST_YAML, &["21"], false).await;
    let (state, _, log) = outcome(
        &big,
        "k-9",
        &Opts {
            wrapper: nosum,
            java_version: Some("21"),
            ..Opts::default()
        },
    )
    .await;
    assert_eq!(state, JobState::Completed, "{log}");
    for expect in [
        "no distributionSha256Sum",
        "not services.gradle.org",
        "Gradle 7.6.1 supports JDK up to 19, but JDK 21 was selected",
    ] {
        assert!(log.contains(expect), "missing `{expect}` in\n{log}");
    }
}

#[tokio::test]
async fn integration_style_is_never_mixed_or_added() {
    let rig = rig(KMP_MANIFEST_YAML, &["17"], false).await;
    let (state, err, _) = outcome(
        &rig,
        "k-10",
        &Opts {
            build_script: "plugins { kotlin(\"native.cocoapods\") }\n",
            ..Opts::default()
        },
    )
    .await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("CocoaPods plugin"), "{err}");

    // No Run Script: warned, never silently added.
    let (state, _, log) = outcome(
        &rig,
        "k-11",
        &Opts {
            pbx: "\t\tPRODUCT_BUNDLE_IDENTIFIER = com.example.kmpfx;\n",
            ..Opts::default()
        },
    )
    .await;
    assert_eq!(state, JobState::Completed);
    assert!(log.contains("JBB does not add one"), "{log}");

    // The manifest cannot ask for an unsupported integration.
    let pods = KMP_MANIFEST_YAML.replace("dependencyMode: direct", "dependencyMode: cocoapods");
    let strict = self::rig(&pods, &["17"], false).await;
    let (state, err, _) = outcome(&strict, "k-12", &Opts::default()).await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("not supported for KMP yet"), "{err}");
}

#[tokio::test]
async fn a_worker_without_any_jdk_refuses_the_job_up_front() {
    let rig = rig(KMP_MANIFEST_YAML, &[], false).await;
    let (state, err, _) = outcome(&rig, "k-13", &Opts::default()).await;
    assert_eq!(state, JobState::Failed);
    assert!(err.contains("no JDK is configured"), "{err}");
}
