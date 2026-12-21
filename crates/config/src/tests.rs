use super::*;
use jbb_core::{BuildNumberSpec, Framework, Target};

const FLUTTER: &str = r#"
schemaVersion: 1
project:
  id: my-flutter-app
  name: My Flutter App
  framework: flutter
  bundleId: com.example.myapp
source:
  mode: snapshot
  root: .
  exclude: []
toolchain:
  xcode: "26.3"
  flutter: project-pinned
  jdk: null
build:
  platform: ios
  configuration: Release
  version: "1.0.0"
  buildNumber: auto
  entry: ios/Runner.xcworkspace
  scheme: Runner
  flavor: null
  dependencyMode: project-defined
signing:
  profileRef: jumbox-apple
  mode: automatic
distribution:
  target: testflight
  betaGroupRef: internal-team
  waitForProcessing: true
storage:
  retentionPolicyRef: default
"#;

fn flutter_with(replace: &str, with: &str) -> String {
    assert!(FLUTTER.contains(replace), "fixture does not contain {replace}");
    FLUTTER.replacen(replace, with, 1)
}

fn issues_of(yaml: &str) -> Vec<ValidationIssue> {
    match Manifest::parse(yaml) {
        Err(ManifestError::Invalid(i)) => i,
        other => panic!("expected validation issues, got {other:?}"),
    }
}

fn has_issue(issues: &[ValidationIssue], path: &str) -> bool {
    issues.iter().any(|i| i.path == path)
}

#[test]
fn export_ios_is_not_a_manifest_distribution_target() {
    let yaml = flutter_with("target: testflight", "target: export-ios");
    assert!(has_issue(&issues_of(&yaml), "distribution.target"));
}

#[test]
fn spec_example_parses() {
    let m = Manifest::parse(FLUTTER).expect("spec example must be valid");
    assert_eq!(m.project.framework, Framework::Flutter);
    assert_eq!(m.build.build_number, BuildNumberSpec::Auto);
    assert_eq!(m.distribution.target, Target::Testflight);
    assert_eq!(m.toolchain.jdk, None);
}

#[test]
fn minimal_manifest_gets_defaults() {
    let yaml = r#"
schemaVersion: 1
project: {id: app-one, name: App, framework: native-ios, bundleId: com.example.one}
build: {version: "2", entry: App.xcodeproj, scheme: App}
signing: {profileRef: local, mode: manual}
distribution: {target: build}
"#;
    let m = Manifest::parse(yaml).unwrap();
    assert_eq!(m.source.root, ".");
    assert!(m.distribution.wait_for_processing);
    assert_eq!(m.storage.retention_policy_ref, "default");
    assert_eq!(m.build.build_number, BuildNumberSpec::Auto);
}

#[test]
fn fixed_build_number_accepts_int_and_string() {
    for v in ["42", "\"42\""] {
        let yaml = flutter_with("buildNumber: auto", &format!("buildNumber: {v}"));
        assert_eq!(
            Manifest::parse(&yaml).unwrap().build.build_number,
            BuildNumberSpec::Fixed(42)
        );
    }
    assert!(matches!(
        Manifest::parse(&flutter_with("buildNumber: auto", "buildNumber: 0")),
        Err(ManifestError::Syntax(_))
    ));
}

#[test]
fn unknown_fields_are_rejected() {
    let yaml = flutter_with("schemaVersion: 1", "schemaVersion: 1\nsurprise: true");
    assert!(matches!(Manifest::parse(&yaml), Err(ManifestError::Syntax(_))));
    let yaml = flutter_with("scheme: Runner", "scheme: Runner\n  command: rm -rf /");
    assert!(matches!(Manifest::parse(&yaml), Err(ManifestError::Syntax(_))));
}

#[test]
fn malformed_yaml_is_syntax_error() {
    assert!(matches!(Manifest::parse("a: [unclosed"), Err(ManifestError::Syntax(_))));
    assert!(matches!(Manifest::parse(""), Err(ManifestError::Syntax(_))));
}

#[test]
fn oversize_manifest_rejected() {
    let big = "#".repeat(MAX_MANIFEST_BYTES + 1);
    assert!(matches!(Manifest::parse(&big), Err(ManifestError::TooLarge { .. })));
}

#[test]
fn unsupported_schema_version() {
    let issues = issues_of(&flutter_with("schemaVersion: 1", "schemaVersion: 2"));
    assert!(has_issue(&issues, "schemaVersion"));
}

#[test]
fn path_traversal_and_absolute_paths_rejected() {
    for bad in [
        "../Runner.xcworkspace",
        "/abs/Runner.xcworkspace",
        "C:/x/Runner.xcworkspace",
        "a\\\\b.xcodeproj",
    ] {
        let yaml = flutter_with("entry: ios/Runner.xcworkspace", &format!("entry: \"{bad}\""));
        assert!(has_issue(&issues_of(&yaml), "build.entry"), "{bad}");
    }
    let yaml = flutter_with("root: .", "root: ../other");
    assert!(has_issue(&issues_of(&yaml), "source.root"));
    let yaml = flutter_with("exclude: []", "exclude: ['../secret']");
    assert!(has_issue(&issues_of(&yaml), "source.exclude[0]"));
}

#[test]
fn entry_must_be_xcode_container() {
    let yaml = flutter_with("entry: ios/Runner.xcworkspace", "entry: ios/run.sh");
    assert!(has_issue(&issues_of(&yaml), "build.entry"));
}

#[test]
fn shell_metacharacters_in_names_rejected() {
    for bad in [
        "Runner; rm -rf /",
        "$(whoami)",
        "-allowProvisioningUpdates",
        "a`b`",
        "x|y",
        "a&b",
    ] {
        let yaml = flutter_with("scheme: Runner", &format!("scheme: '{bad}'"));
        assert!(has_issue(&issues_of(&yaml), "build.scheme"), "{bad}");
    }
    let yaml = flutter_with("flavor: null", "flavor: '$(id)'");
    assert!(has_issue(&issues_of(&yaml), "build.flavor"));
    // Spaces are fine: argv elements are never shell-parsed.
    let yaml = flutter_with("scheme: Runner", "scheme: My App");
    Manifest::parse(&yaml).unwrap();
}

#[test]
fn identifiers_are_validated() {
    assert!(has_issue(
        &issues_of(&flutter_with("id: my-flutter-app", "id: My App!")),
        "project.id"
    ));
    assert!(has_issue(
        &issues_of(&flutter_with("id: my-flutter-app", "id: x")),
        "project.id"
    ));
    assert!(has_issue(
        &issues_of(&flutter_with("bundleId: com.example.myapp", "bundleId: nodots")),
        "project.bundleId"
    ));
    assert!(has_issue(
        &issues_of(&flutter_with("bundleId: com.example.myapp", "bundleId: com..app")),
        "project.bundleId"
    ));
    assert!(has_issue(
        &issues_of(&flutter_with("version: \"1.0.0\"", "version: \"1.0.0-beta\"")),
        "build.version"
    ));
    assert!(has_issue(
        &issues_of(&flutter_with("version: \"1.0.0\"", "version: \"1.2.3.4\"")),
        "build.version"
    ));
}

#[test]
fn signing_refs_must_not_be_paths_or_secrets() {
    assert!(has_issue(
        &issues_of(&flutter_with(
            "profileRef: jumbox-apple",
            "profileRef: /Users/me/key.p8"
        )),
        "signing.profileRef"
    ));
    assert!(has_issue(
        &issues_of(&flutter_with(
            "betaGroupRef: internal-team",
            "betaGroupRef: 'Has Spaces'"
        )),
        "distribution.betaGroupRef"
    ));
}

#[test]
fn testflight_requires_beta_group() {
    let yaml = flutter_with("betaGroupRef: internal-team", "betaGroupRef: null");
    assert!(has_issue(&issues_of(&yaml), "distribution.betaGroupRef"));
    let yaml = flutter_with("target: testflight", "target: build")
        .replace("betaGroupRef: internal-team", "betaGroupRef: null");
    Manifest::parse(&yaml).unwrap();
}

#[test]
fn unity_rules() {
    let unity = r#"
schemaVersion: 1
project: {id: demo-game, name: Demo Game, framework: unity, bundleId: com.example.demo}
source: {mode: unity-export}
unity: {projectVersion: 6000.0.23f1}
build: {version: "1.0", entry: Unity-iPhone.xcodeproj, scheme: Unity-iPhone}
signing: {profileRef: local, mode: automatic}
distribution: {target: build}
"#;
    Manifest::parse(unity).unwrap();
    let no_mode = unity.replace("source: {mode: unity-export}\n", "");
    assert!(has_issue(&issues_of(&no_mode), "source.mode"));
    let no_unity = unity.replace("unity: {projectVersion: 6000.0.23f1}\n", "");
    assert!(has_issue(&issues_of(&no_unity), "unity.projectVersion"));
    let wrong = FLUTTER.replacen("mode: snapshot", "mode: unity-export", 1);
    assert!(has_issue(&issues_of(&wrong), "source.mode"));
}

#[test]
fn toolchain_scoping() {
    let kmp = r#"
schemaVersion: 1
project: {id: kmp-app, name: Kmp, framework: kmp, bundleId: com.example.kmp}
toolchain: {jdk: "17", flutter: "3.27.0"}
build: {version: "1", entry: iosApp/iosApp.xcodeproj, scheme: iosApp, dependencyMode: direct}
signing: {profileRef: local, mode: automatic}
distribution: {target: build}
"#;
    let issues = issues_of(kmp);
    assert!(has_issue(&issues, "toolchain.flutter"));
    assert!(!has_issue(&issues, "toolchain.jdk"));
}

#[test]
fn all_issues_are_reported_together() {
    let yaml = FLUTTER
        .replace("id: my-flutter-app", "id: BAD ID")
        .replace("version: \"1.0.0\"", "version: nope")
        .replace("scheme: Runner", "scheme: '-x'");
    let issues = issues_of(&yaml);
    for p in ["project.id", "build.version", "build.scheme"] {
        assert!(has_issue(&issues, p), "missing {p} in {issues:?}");
    }
}

#[test]
fn manifest_roundtrips_through_json() {
    let m = Manifest::parse(FLUTTER).unwrap();
    let json = serde_json::to_string(&m).unwrap();
    let back: Manifest = serde_json::from_str(&json).unwrap();
    assert_eq!(m, back);
}

#[test]
fn shipped_example_manifests_are_valid() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../configs/examples");
    let mut seen = 0;
    for entry in std::fs::read_dir(&dir).expect("examples dir") {
        let path = entry.expect("entry").path();
        if path.extension().is_some_and(|e| e == "yaml") {
            let yaml = std::fs::read_to_string(&path).expect("read example");
            Manifest::parse(&yaml).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            seen += 1;
        }
    }
    assert_eq!(seen, 7, "expected one example per framework and platform");
}

const ANDROID: &str = r#"
schemaVersion: 1
project: {id: my-app-android, name: App, framework: flutter, bundleId: com.example.my_app}
toolchain: {flutter: project-pinned}
build: {platform: android, version: "1.0.0", entry: android}
android: {module: app, outputs: aab, versionCodeFloor: 10}
signing: {profileRef: upload-key}
distribution: {target: build}
"#;

fn android_with(replace: &str, with: &str) -> String {
    assert!(ANDROID.contains(replace), "fixture does not contain {replace}");
    ANDROID.replacen(replace, with, 1)
}

#[test]
fn android_manifest_parses_and_roundtrips() {
    let m = Manifest::parse(ANDROID).unwrap();
    assert_eq!(m.build.platform, jbb_core::Platform::Android);
    assert_eq!(m.signing.mode, None);
    assert!(m.build.scheme.is_empty());
    let a = m.android.clone().unwrap();
    assert_eq!(a.outputs, AndroidOutput::Aab);
    assert_eq!(a.version_code_floor, Some(10));
    let back: Manifest = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
    assert_eq!(m, back);
    // Roundtrip through YAML stays valid too (scheme/mode are not emitted).
    Manifest::parse(&serde_norway::to_string(&m).unwrap()).unwrap();
}

#[test]
fn android_rejections() {
    let cases: Vec<(String, &str)> = vec![
        (
            android_with("target: build", "target: testflight, betaGroupRef: g"),
            "distribution.target",
        ),
        (
            android_with("entry: android}", "entry: android, scheme: Runner}"),
            "build.scheme",
        ),
        (
            android_with("entry: android}", "entry: android, dependencyMode: cocoapods}"),
            "build.dependencyMode",
        ),
        (
            android_with("entry: android}", "entry: android, dependencyMode: spm}"),
            "build.dependencyMode",
        ),
        (
            android_with("toolchain: {flutter", "toolchain: {xcode: '26.3', flutter"),
            "toolchain.xcode",
        ),
        (
            android_with("framework: flutter", "framework: native-ios"),
            "project.framework",
        ),
        (android_with("entry: android}", "entry: App.xcodeproj}"), "build.entry"),
        (android_with("entry: android}", "entry: ../android}"), "build.entry"),
        (
            android_with("com.example.my_app", "com.example.my-app"),
            "project.bundleId",
        ),
        (
            android_with("com.example.my_app", "com.1example.app"),
            "project.bundleId",
        ),
        (
            android_with("entry: android}", "entry: android, buildNumber: 2100000001}"),
            "build.buildNumber",
        ),
        (
            android_with("versionCodeFloor: 10", "versionCodeFloor: 2100000001"),
            "android.versionCodeFloor",
        ),
        (
            android_with("versionCodeFloor: 10", "versionCodeFloor: 0"),
            "android.versionCodeFloor",
        ),
        (android_with("module: app", "module: '-x'"), "android.module"),
        (android_with("module: app", "module: app, flavor: a"), "<ok>"),
    ];
    for (yaml, path) in cases {
        if path == "<ok>" {
            Manifest::parse(&yaml).unwrap();
            continue;
        }
        assert!(has_issue(&issues_of(&yaml), path), "{path}: {yaml}");
    }
    let both =
        android_with("entry: android}", "entry: android, flavor: b}").replace("module: app", "module: app, flavor: a");
    assert!(has_issue(&issues_of(&both), "android.flavor"));
    // Unknown android keys are schema errors.
    assert!(matches!(
        Manifest::parse(&android_with("module: app", "module: app, cmd: x")),
        Err(ManifestError::Syntax(_))
    ));
    // A valid fixed versionCode.
    Manifest::parse(&android_with(
        "entry: android}",
        "entry: android, buildNumber: 2100000000}",
    ))
    .unwrap();
}

#[test]
fn ios_rules_unchanged_by_android_support() {
    // android section on iOS
    let yaml = format!("{FLUTTER}android: {{module: app}}\n");
    assert!(has_issue(&issues_of(&yaml), "android"));
    // signing.mode still required on iOS
    let yaml = flutter_with("  mode: automatic\ndistribution", "distribution");
    assert!(has_issue(&issues_of(&yaml), "signing.mode"));
    // scheme still required on iOS
    let yaml = flutter_with("  scheme: Runner\n", "");
    assert!(has_issue(&issues_of(&yaml), "build.scheme"));
    // underscore stays invalid for iOS bundle ids
    let yaml = flutter_with("bundleId: com.example.myapp", "bundleId: com.example.my_app");
    assert!(has_issue(&issues_of(&yaml), "project.bundleId"));
    // missing platform defaults to ios
    let yaml = flutter_with("  platform: ios\n", "");
    assert_eq!(Manifest::parse(&yaml).unwrap().build.platform, jbb_core::Platform::Ios);
}

#[test]
fn unity_android_requires_snapshot() {
    let unity = r#"
schemaVersion: 1
project: {id: demo-android, name: Demo, framework: unity, bundleId: com.example.demo}
source: {mode: snapshot}
unity: {projectVersion: 6000.0.23f1}
build: {platform: android, version: "1", entry: .}
signing: {profileRef: upload-key}
distribution: {target: build}
"#;
    Manifest::parse(unity).unwrap();
    let export = unity.replace("mode: snapshot", "mode: unity-export");
    assert!(has_issue(&issues_of(&export), "source.mode"));
}
