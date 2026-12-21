use super::*;

fn input(adapters: &[&str], tools: &[(&str, PathBuf)], mac: bool) -> DoctorInput {
    DoctorInput {
        root: std::env::temp_dir(),
        min_free_bytes: 0,
        adapters: adapters.iter().map(|s| s.to_string()).collect(),
        tools: tools.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
        is_macos: Some(mac),
    }
}

fn get<'a>(r: &'a DoctorReport, name: &str) -> &'a DoctorCheck {
    r.checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no check {name}: {r:?}"))
}

#[tokio::test]
async fn no_adapters_fails() {
    let r = run_doctor(&input(&[], &[], false)).await;
    assert!(!r.ok);
    assert_eq!(get(&r, "adapters").status, CheckStatus::Fail);
}

#[tokio::test]
async fn mock_only_worker_does_not_need_xcode() {
    let r = run_doctor(&input(&["mock"], &[], false)).await;
    assert!(r.ok, "{r:?}");
    assert!(r.checks.iter().all(|c| c.name != "xcodebuild"));
    assert_eq!(get(&r, "disk").status, CheckStatus::Pass);
}

#[tokio::test]
async fn disk_threshold_is_enforced() {
    let mut i = input(&["mock"], &[], false);
    i.min_free_bytes = u64::MAX;
    let r = run_doctor(&i).await;
    assert!(!r.ok);
    assert!(get(&r, "disk").hint.is_some());
}

#[tokio::test]
async fn native_adapter_on_a_non_mac_fails_with_a_hint() {
    let r = run_doctor(&input(&["native-ios"], &[], false)).await;
    assert!(!r.ok);
    assert_eq!(get(&r, "os").status, CheckStatus::Fail);
    assert_eq!(get(&r, "xcodebuild").status, CheckStatus::Fail);
    assert_eq!(get(&r, "xcode-select").status, CheckStatus::Fail);
}

#[tokio::test]
async fn unity_adapter_needs_the_same_toolchain_as_native_ios() {
    let r = run_doctor(&input(&["unity"], &[], false)).await;
    assert!(!r.ok);
    assert_eq!(get(&r, "xcodebuild").status, CheckStatus::Fail);
}
#[tokio::test]
async fn failing_or_missing_tools_are_reported_not_panicked() {
    // The test harness binary is not xcodebuild: `-version` makes it exit non-zero.
    let t = std::env::current_exe().unwrap();
    let r = run_doctor(&input(
        &["native-ios"],
        &[
            ("xcodebuild", t.clone()),
            ("xcode-select", PathBuf::from("/definitely/not/here")),
        ],
        true,
    ))
    .await;
    assert!(!r.ok);
    assert_eq!(get(&r, "os").status, CheckStatus::Pass);
    assert_eq!(get(&r, "xcodebuild").status, CheckStatus::Fail);
    assert_eq!(get(&r, "xcode-select").status, CheckStatus::Fail);
}

#[test]
fn identity_count_is_parsed() {
    assert_eq!(
        parse_identity_count("  1) ABC \"Apple Distribution: X\"\n     1 valid identities found"),
        Some(1)
    );
    assert_eq!(parse_identity_count("     0 valid identities found\n"), Some(0));
    assert_eq!(parse_identity_count("garbage"), None);
}

#[tokio::test]
async fn flutter_adapter_reports_the_sdk_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let sdk = dir.path().join("3.24.0");
    std::fs::create_dir_all(sdk.join("bin")).unwrap();
    std::fs::write(sdk.join("bin/flutter"), b"x").unwrap();
    std::fs::create_dir_all(sdk.join("bin/cache")).unwrap();
    std::fs::write(
        sdk.join("bin/cache/flutter.version.json"),
        "{\"frameworkVersion\":\"3.24.0\"}",
    )
    .unwrap();
    let missing = run_doctor(&input(&["flutter"], &[], true)).await;
    assert_eq!(get(&missing, "flutter").status, CheckStatus::Fail);
    assert_eq!(get(&missing, "pod").status, CheckStatus::Warn);

    let r = run_doctor(&input(
        &["flutter"],
        &[("flutter@3.24.0", sdk.join("bin/flutter"))],
        true,
    ))
    .await;
    assert_eq!(get(&r, "flutter").status, CheckStatus::Pass);
    assert!(
        get(&r, "flutter").message.contains("3.24.0"),
        "{:?}",
        get(&r, "flutter")
    );

    let gone = run_doctor(&input(
        &["flutter"],
        &[("flutter", dir.path().join("nope/bin/flutter"))],
        true,
    ))
    .await;
    assert_eq!(get(&gone, "flutter").status, CheckStatus::Fail);
}

#[tokio::test]
async fn kmp_adapter_reports_the_jdk_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("17");
    std::fs::create_dir_all(home.join("bin")).unwrap();
    std::fs::write(
        home.join("bin").join(if cfg!(windows) { "java.exe" } else { "java" }),
        b"x",
    )
    .unwrap();
    let none = run_doctor(&input(&["kmp"], &[], true)).await;
    assert_eq!(get(&none, "jdk").status, CheckStatus::Fail);
    let ok = run_doctor(&input(&["kmp"], &[("jdk@17", home.clone())], true)).await;
    assert_eq!(get(&ok, "jdk").status, CheckStatus::Pass);
    assert!(get(&ok, "jdk").message.contains("17"));
    let bad = run_doctor(&input(&["kmp"], &[("jdk", dir.path().join("missing"))], true)).await;
    assert_eq!(get(&bad, "jdk").status, CheckStatus::Fail);
}

// ---- Android ----

struct AndroidFixture {
    dir: tempfile::TempDir,
}

impl AndroidFixture {
    fn exe(n: &str) -> String {
        if cfg!(windows) {
            format!("{n}.exe")
        } else {
            n.to_string()
        }
    }

    /// A complete fake worker: JDK, SDK with a platform, build-tools and accepted licenses, bundletool, aapt2 and
    /// one owner-only keystore. Nothing here is executed by the doctor.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("jdk/bin")).unwrap();
        for t in ["java", "keytool"] {
            std::fs::write(p.join("jdk/bin").join(Self::exe(t)), "").unwrap();
        }
        std::fs::create_dir_all(p.join("sdk/platforms/android-35")).unwrap();
        std::fs::create_dir_all(p.join("sdk/build-tools/35.0.0")).unwrap();
        std::fs::create_dir_all(p.join("sdk/licenses")).unwrap();
        std::fs::write(
            p.join("sdk/licenses/android-sdk-license"),
            "24333f8a63b6825ea9c5514f83c2829b004d1fee\n",
        )
        .unwrap();
        std::fs::write(p.join("sdk/build-tools/35.0.0").join(Self::exe("aapt2")), "").unwrap();
        std::fs::write(p.join("bundletool.jar"), "PK").unwrap();
        let ks = p.join("root/secrets/android");
        std::fs::create_dir_all(&ks).unwrap();
        jbb_signing::restrict_dir(&ks).unwrap();
        let f = Self { dir };
        f.add_keystore("upload", true);
        f
    }

    /// What a Unity 6000.5 Editor needs of the Android tools, in the worker's own SDK and JDK: the command-line tools
    /// with a `sdkmanager` it can read, platform-tools, the build-tools it looks for, a platform and its NDK.
    fn make_unity_ready(&self, jdk_version: &str, android_cli: bool) {
        let p = self.dir.path();
        let write = |rel: &str, text: &str| {
            let path = p.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("jdk/release", &format!("JAVA_VERSION=\"{jdk_version}\"\n"));
        write("sdk/cmdline-tools/latest/bin/sdkmanager", "");
        write("sdk/cmdline-tools/latest/bin/sdkmanager.bat", "");
        if android_cli {
            write("sdk/cmdline-tools/latest/bin/android", "");
            write("sdk/cmdline-tools/latest/bin/android.exe", "");
        }
        write(
            "sdk/cmdline-tools/latest/source.properties",
            if android_cli {
                "Pkg.Revision=23.0\n"
            } else {
                "Pkg.Revision=19.0\n"
            },
        );
        write("sdk/platform-tools/source.properties", "Pkg.Revision=37.0.1\n");
        write("sdk/build-tools/36.0.0/aapt2", "");
        write("sdk/build-tools/36.0.0/aapt2.exe", "");
        write("sdk/platforms/android-36/android.jar", "");
        write(
            "sdk/ndk/27.2.12479018/source.properties",
            "Pkg.Revision=27.2.12479018\n",
        );
    }

    /// Writes the files of one stored keystore; `private` false leaves the inherited (loose) access.
    fn add_keystore(&self, r: &str, private: bool) {
        let ks = self.dir.path().join("root/secrets/android");
        let record = r#"{"version":1,"store_type":"jks","protection":"file","cert_sha256":"ab","secret":"x"}"#;
        for (name, data) in [
            (format!("{r}.json"), record.as_bytes()),
            (format!("{r}.jks"), b"\xfe\xed\xfe\xed"),
        ] {
            if private {
                jbb_signing::write_private(&ks.join(name), data).unwrap();
            } else {
                std::fs::write(ks.join(name), data).unwrap();
            }
        }
    }

    fn input(&self, adapters: &[&str]) -> DoctorInput {
        let p = self.dir.path();
        let mut tools = HashMap::new();
        tools.insert("jdk".to_string(), p.join("jdk"));
        tools.insert("android-sdk".to_string(), p.join("sdk"));
        tools.insert(BUNDLETOOL_TOOL.to_string(), p.join("bundletool.jar"));
        tools.insert(
            "aapt2".to_string(),
            p.join("sdk/build-tools/35.0.0").join(Self::exe("aapt2")),
        );
        DoctorInput {
            root: p.join("root"),
            min_free_bytes: 0,
            adapters: adapters.iter().map(|s| (*s).to_string()).collect(),
            tools,
            is_macos: Some(false),
        }
    }
}

#[tokio::test]
async fn a_complete_android_worker_is_ok_on_a_non_mac_without_any_ios_check() {
    let f = AndroidFixture::new();
    let r = run_doctor(&f.input(&["kmp-android", "flutter-android"])).await;
    // flutter-android also needs a Flutter SDK; add one for this test.
    assert_eq!(get(&r, "flutter").status, CheckStatus::Fail);
    let r = run_doctor(&f.input(&["kmp-android"])).await;
    assert!(r.ok, "{r:?}");
    for ios in [
        "os",
        "xcodebuild",
        "xcode-select",
        "pod",
        "keychain",
        "signing identities",
    ] {
        assert!(
            r.checks.iter().all(|c| c.name != ios),
            "unexpected iOS check {ios}: {r:?}"
        );
    }
    assert_eq!(get(&r, "android keystore").status, CheckStatus::Pass);
    assert!(get(&r, "android keystore").message.contains("upload"));
}

#[tokio::test]
async fn each_missing_android_prerequisite_fails_with_a_named_check() {
    let f = AndroidFixture::new();
    let p = f.dir.path();
    type Break<'a> = Box<dyn Fn(&mut DoctorInput) + 'a>;
    let cases: Vec<(&str, Break)> = vec![
        (
            "android jdk",
            Box::new(|i| {
                i.tools.remove("jdk");
            }),
        ),
        (
            "android jdk",
            Box::new(move |i| {
                i.tools.insert("jdk".into(), p.join("nowhere"));
            }),
        ),
        (
            "android sdk",
            Box::new(|i| {
                i.tools.remove("android-sdk");
            }),
        ),
        (
            "android sdk",
            Box::new(move |i| {
                i.tools.insert("android-sdk".into(), p.join("nowhere"));
            }),
        ),
        (
            "bundletool",
            Box::new(|i| {
                i.tools.remove(BUNDLETOOL_TOOL);
            }),
        ),
        (
            "bundletool",
            Box::new(move |i| {
                i.tools.insert(BUNDLETOOL_TOOL.into(), p.join("gone.jar"));
            }),
        ),
    ];
    for (name, mutate) in cases {
        let mut i = f.input(&["kmp-android"]);
        mutate(&mut i);
        let r = run_doctor(&i).await;
        assert!(!r.ok, "{name}: {r:?}");
        assert_eq!(get(&r, name).status, CheckStatus::Fail, "{name}: {r:?}");
        assert!(get(&r, name).hint.is_some());
    }
}

#[tokio::test]
async fn an_sdk_without_platform_build_tools_or_licenses_fails_by_name() {
    let f = AndroidFixture::new();
    let sdk = f.dir.path().join("sdk");
    std::fs::remove_dir_all(sdk.join("platforms/android-35")).unwrap();
    let r = run_doctor(&f.input(&["kmp-android"])).await;
    assert_eq!(get(&r, "android platforms").status, CheckStatus::Fail);
    assert_eq!(get(&r, "android build-tools").status, CheckStatus::Pass);

    std::fs::create_dir_all(sdk.join("platforms/android-35")).unwrap();
    std::fs::remove_dir_all(sdk.join("build-tools/35.0.0")).unwrap();
    let r = run_doctor(&f.input(&["kmp-android"])).await;
    assert_eq!(get(&r, "android build-tools").status, CheckStatus::Fail);

    std::fs::create_dir_all(sdk.join("build-tools/35.0.0")).unwrap();
    std::fs::remove_file(sdk.join("licenses/android-sdk-license")).unwrap();
    let r = run_doctor(&f.input(&["kmp-android"])).await;
    assert!(!r.ok);
    assert_eq!(get(&r, "android licenses").status, CheckStatus::Fail);
    assert!(get(&r, "android licenses").message.contains("licenses"));
}

#[tokio::test]
async fn a_jre_without_keytool_is_not_a_jdk() {
    let f = AndroidFixture::new();
    std::fs::remove_file(f.dir.path().join("jdk/bin").join(AndroidFixture::exe("keytool"))).unwrap();
    let r = run_doctor(&f.input(&["kmp-android"])).await;
    assert_eq!(get(&r, "android jdk").status, CheckStatus::Fail);
    assert!(get(&r, "android jdk").message.contains("keytool"));
}

#[tokio::test]
async fn a_missing_aapt2_only_warns() {
    let f = AndroidFixture::new();
    let mut i = f.input(&["kmp-android"]);
    i.tools.remove("aapt2");
    let r = run_doctor(&i).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(get(&r, "aapt2").status, CheckStatus::Warn);
}

#[tokio::test]
async fn keystore_problems_are_named_and_fail() {
    let f = AndroidFixture::new();
    let root = f.dir.path().join("root");

    // No keystore at all.
    let empty = tempfile::tempdir().unwrap();
    let mut i = f.input(&["kmp-android"]);
    i.root = empty.path().to_path_buf();
    let r = run_doctor(&i).await;
    assert!(!r.ok);
    assert!(get(&r, "android keystore").message.contains("no Android keystore"));

    // A keystore that other users can read.
    f.add_keystore("loose", false);
    let r = run_doctor(&f.input(&["kmp-android"])).await;
    assert!(!r.ok, "{r:?}");
    let c = get(&r, "android keystore");
    assert_eq!(c.status, CheckStatus::Fail);
    assert!(
        c.message.contains("`loose`") && c.message.contains("other users"),
        "{c:?}"
    );
    assert!(!c.message.contains("upload"), "the healthy one is not blamed: {c:?}");

    // A record whose keystore file is gone.
    std::fs::remove_file(root.join("secrets/android/loose.jks")).unwrap();
    std::fs::remove_file(root.join("secrets/android/loose.json")).unwrap();
    std::fs::remove_file(root.join("secrets/android/upload.jks")).unwrap();
    let r = run_doctor(&f.input(&["kmp-android"])).await;
    assert!(get(&r, "android keystore").message.contains("`upload`"));
    assert!(get(&r, "android keystore").message.contains("missing"));
}

#[tokio::test]
async fn unity_android_needs_an_editor_and_flutter_android_a_sdk() {
    let f = AndroidFixture::new();
    let r = run_doctor(&f.input(&["unity-android"])).await;
    assert_eq!(get(&r, "unity").status, CheckStatus::Fail);
    let editor = f.dir.path().join("Unity.exe");
    let mut i = f.input(&["unity-android"]);
    i.tools.insert("unity@2022.3.10f1".into(), editor.clone());
    assert_eq!(get(&run_doctor(&i).await, "unity").status, CheckStatus::Fail);
    std::fs::write(&editor, "").unwrap();
    // The Editor's Android tools are judged too (here: the worker's own SDK has no sdkmanager).
    let r = run_doctor(&i).await;
    assert!(!r.ok, "{r:?}");
    assert_eq!(get(&r, "unity 2022.3.10f1 android tools").status, CheckStatus::Fail);
    f.make_unity_ready("17.0.18", false);
    let r = run_doctor(&i).await;
    assert!(r.ok, "{r:?}");
    assert!(get(&r, "unity").message.contains("2022.3.10f1"));

    let sdk = f.dir.path().join("flutter/bin");
    std::fs::create_dir_all(&sdk).unwrap();
    std::fs::write(sdk.join("flutter.bat"), "").unwrap();
    let mut i = f.input(&["flutter-android"]);
    i.tools.insert("flutter".into(), sdk.join("flutter.bat"));
    let r = run_doctor(&i).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(get(&r, "flutter").status, CheckStatus::Pass);
}

#[tokio::test]
async fn an_ios_and_an_android_adapter_together_keep_both_sets_of_checks() {
    let f = AndroidFixture::new();
    let r = run_doctor(&f.input(&["native-ios", "kmp-android"])).await;
    assert_eq!(
        get(&r, "os").status,
        CheckStatus::Fail,
        "the iOS side still needs a Mac"
    );
    assert!(r.checks.iter().any(|c| c.name == "android sdk"));
}

#[tokio::test]
async fn the_android_doctor_reports_the_bundletool_digest_and_checks_the_pin() {
    use sha2::{Digest, Sha256};
    let f = AndroidFixture::new();
    let digest = hex::encode(Sha256::digest(b"PK"));
    // Unpinned: still usable (the engine allows it), but the digest is shown and the pin is suggested.
    let r = run_doctor(&f.input(&["kmp-android"])).await;
    let c = get(&r, "bundletool");
    assert_eq!(c.status, CheckStatus::Pass);
    assert!(c.message.contains(&digest) && c.message.contains("not pinned"), "{c:?}");
    // A matching pin passes, case-insensitively.
    let mut i = f.input(&["kmp-android"]);
    i.tools
        .insert(BUNDLETOOL_SHA256_KEY.into(), PathBuf::from(digest.to_ascii_uppercase()));
    let c = get(&run_doctor(&i).await, "bundletool").clone();
    assert_eq!(c.status, CheckStatus::Pass);
    assert!(c.message.contains("matches the pin"), "{c:?}");
    // A replaced jar fails the whole report, naming both digests.
    i.tools
        .insert(BUNDLETOOL_SHA256_KEY.into(), PathBuf::from("0".repeat(64)));
    let r = run_doctor(&i).await;
    assert!(!r.ok);
    let c = get(&r, "bundletool");
    assert_eq!(c.status, CheckStatus::Fail);
    assert!(
        c.message.contains(&digest) && c.message.contains(&"0".repeat(64)),
        "{c:?}"
    );
}

#[tokio::test]
async fn the_android_doctor_checks_apksigner_and_the_gradle_home_volume() {
    let f = AndroidFixture::new();
    let p = f.dir.path();
    let mut i = f.input(&["kmp-android"]);
    // No apksigner: a warning (only APK outputs need it), and no gradle-home entry means no such check.
    let r = run_doctor(&i).await;
    assert_eq!(get(&r, "apksigner").status, CheckStatus::Warn);
    assert!(r.checks.iter().all(|c| c.name != "gradle home"));
    let jar = p.join("sdk/build-tools/35.0.0/lib/apksigner.jar");
    std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
    std::fs::write(&jar, "j").unwrap();
    i.tools.insert(APKSIGNER_TOOL.into(), jar);
    // The Gradle home does not exist yet: the nearest existing parent's volume is measured.
    i.tools.insert(GRADLE_HOME_KEY.into(), p.join("root/cache/gradle"));
    let r = run_doctor(&i).await;
    assert_eq!(get(&r, "apksigner").status, CheckStatus::Pass);
    let c = get(&r, "gradle home");
    assert_eq!(c.status, CheckStatus::Pass, "{c:?}");
    assert!(c.message.contains("GiB free"), "{c:?}");
    i.min_free_bytes = u64::MAX;
    let r = run_doctor(&i).await;
    assert_eq!(get(&r, "gradle home").status, CheckStatus::Fail);
    assert!(!r.ok);
}

#[test]
fn windows_starts_flutter_bat_never_the_shell_script() {
    let sh = Path::new("C:/flutter/bin/flutter");
    assert!(flutter_launcher_problem(sh, true).unwrap().contains("flutter.bat"));
    assert!(flutter_launcher_problem(Path::new("C:/f/bin/flutter.bat"), true).is_none());
    assert!(flutter_launcher_problem(Path::new("C:/f/bin/FLUTTER.BAT"), true).is_none());
    // Elsewhere the script is the launcher.
    assert!(flutter_launcher_problem(sh, false).is_none());
    // The doctor applies it only to the Android adapters' view of Flutter.
    let tools: HashMap<String, PathBuf> = [("flutter".to_string(), std::env::current_exe().unwrap())].into();
    assert_eq!(flutter_check(&tools, false).status, CheckStatus::Pass);
    let c = flutter_check(&tools, true);
    assert_eq!(c.status, CheckStatus::Fail);
    assert!(c.message.contains("flutter.bat"), "{c:?}");
}

fn unity_input(f: &AndroidFixture, editor: &str) -> DoctorInput {
    let p = f.dir.path();
    let exe = p.join("Unity.exe");
    std::fs::write(&exe, "").unwrap();
    let mut i = f.input(&["unity-android"]);
    i.tools.insert(format!("unity@{editor}"), exe);
    i
}

#[tokio::test]
async fn the_doctor_passes_a_toolchain_unity_accepts_and_names_the_tools() {
    let f = AndroidFixture::new();
    f.make_unity_ready("17.0.18", false);
    let r = run_doctor(&unity_input(&f, "6000.5.4f1")).await;
    assert!(r.ok, "{r:?}");
    let c = get(&r, "unity 6000.5.4f1 android tools");
    assert_eq!(c.status, CheckStatus::Pass, "{c:?}");
    assert!(c.message.contains("SDK") && c.message.contains("JDK"), "{c:?}");
}

#[tokio::test]
async fn the_doctor_fails_a_jdk_21_and_an_android_cli_sdkmanager_like_the_real_failure() {
    // JDK 21 (the Editor accepts only 17) ...
    let f = AndroidFixture::new();
    f.make_unity_ready("21.0.12.1", false);
    let r = run_doctor(&unity_input(&f, "6000.5.4f1")).await;
    assert!(!r.ok);
    let c = get(&r, "unity 6000.5.4f1 android tools");
    assert_eq!(c.status, CheckStatus::Fail);
    assert!(c.message.contains("accepts only JDK 17"), "{c:?}");

    // ... and command-line tools 23.0, whose sdkmanager the Editor cannot parse.
    let f = AndroidFixture::new();
    f.make_unity_ready("17.0.18", true);
    let r = run_doctor(&unity_input(&f, "6000.5.4f1")).await;
    let c = get(&r, "unity 6000.5.4f1 android tools");
    assert_eq!(c.status, CheckStatus::Fail);
    assert!(c.message.contains("forwards to the Android CLI"), "{c:?}");
    assert!(c.message.contains("Unable to update the SDK"), "{c:?}");
}

#[tokio::test]
async fn the_doctor_names_the_exact_sdkmanager_command_for_missing_packages() {
    let f = AndroidFixture::new();
    f.make_unity_ready("17.0.18", false);
    std::fs::remove_dir_all(f.dir.path().join("sdk/build-tools/36.0.0")).unwrap();
    let r = run_doctor(&unity_input(&f, "6000.5.4f1")).await;
    let c = get(&r, "unity 6000.5.4f1 android tools");
    assert_eq!(c.status, CheckStatus::Fail);
    assert!(c.message.contains("\"build-tools;36.0.0\""), "{c:?}");
    assert!(c.message.contains("--sdk_root="), "{c:?}");
    assert!(c.message.contains("without elevation"), "{c:?}");
}

#[tokio::test]
async fn an_explicit_unity_toolchain_replaces_the_workers_general_one() {
    // The worker's general SDK/JDK are unusable for Unity; the operator points Unity at its own.
    let f = AndroidFixture::new();
    f.make_unity_ready("21.0.12.1", true);
    let own = tempfile::tempdir().unwrap();
    let u = own.path();
    let write = |rel: &str, text: &str| {
        let path = u.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("jdk/bin/java", "");
    write("jdk/bin/java.exe", "");
    write("jdk/release", "JAVA_VERSION=\"17.0.18\"\n");
    write("sdk/cmdline-tools/latest/bin/sdkmanager", "");
    write("sdk/cmdline-tools/latest/bin/sdkmanager.bat", "");
    write("sdk/cmdline-tools/latest/source.properties", "Pkg.Revision=19.0\n");
    write("sdk/platform-tools/source.properties", "Pkg.Revision=37.0.3\n");
    write("sdk/build-tools/36.0.0/aapt2", "");
    write("sdk/build-tools/36.0.0/aapt2.exe", "");
    write("sdk/platforms/android-36/android.jar", "");
    write("ndk/source.properties", "Pkg.Revision=27.2.12479018\n");
    write("sdk/licenses/android-sdk-license", "accepted");
    let mut i = unity_input(&f, "6000.5.4f1");
    assert!(!run_doctor(&i).await.ok);
    i.tools.insert(UNITY_ANDROID_SDK_KEY.into(), u.join("sdk"));
    i.tools.insert(UNITY_ANDROID_JDK_KEY.into(), u.join("jdk"));
    i.tools.insert(UNITY_ANDROID_NDK_KEY.into(), u.join("ndk"));
    let r = run_doctor(&i).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(get(&r, "unity 6000.5.4f1 android tools").status, CheckStatus::Pass);
}

fn hub_editor(root: &Path, version: &str, ios_support: bool) -> PathBuf {
    let editor = root.join(version).join("Editor");
    std::fs::create_dir_all(editor.join("Data/PlaybackEngines/AndroidPlayer")).unwrap();
    if ios_support {
        std::fs::create_dir_all(editor.join("Data/PlaybackEngines/iOSSupport")).unwrap();
    }
    let exe = editor.join("Unity.exe");
    std::fs::write(&exe, "").unwrap();
    exe
}

#[tokio::test]
async fn the_ios_export_adapter_needs_unity_with_ios_support_and_no_xcode_or_mac() {
    let d = tempfile::tempdir().unwrap();
    let with = hub_editor(d.path(), "6000.0.1f1", true);
    let without = hub_editor(d.path(), "6000.0.2f1", false);

    // No Editor at all.
    let r = run_doctor(&input(&["unity-ios-export"], &[], false)).await;
    assert_eq!(get(&r, "unity").status, CheckStatus::Fail);

    // An Editor with the module: the doctor passes on a non-Mac, and asks for no Xcode, no os check, no keystore.
    let ok = run_doctor(&input(
        &["unity-ios-export"],
        &[("unity@6000.0.1f1", with.clone())],
        false,
    ))
    .await;
    assert!(ok.ok, "{ok:?}");
    assert_eq!(get(&ok, "unity 6000.0.1f1 iOS support").status, CheckStatus::Pass);
    for absent in ["xcodebuild", "xcode-select", "os", "android keystore", "java"] {
        assert!(
            ok.checks.iter().all(|c| c.name != absent),
            "{absent} was checked: {ok:?}"
        );
    }

    // An Editor without it: a failure that says what to do and that nothing is installed automatically.
    let bad = run_doctor(&input(
        &["unity-ios-export"],
        &[("unity@6000.0.1f1", with), ("unity@6000.0.2f1", without)],
        false,
    ))
    .await;
    assert!(!bad.ok);
    assert_eq!(get(&bad, "unity 6000.0.1f1 iOS support").status, CheckStatus::Pass);
    let c = get(&bad, "unity 6000.0.2f1 iOS support");
    assert_eq!(c.status, CheckStatus::Fail);
    assert!(c.message.contains("no iOS Build Support"), "{}", c.message);
    let hint = c.hint.as_deref().unwrap();
    assert!(hint.contains("Unity Hub") && hint.contains("never installs"), "{hint}");
}

#[tokio::test]
async fn the_ios_export_next_to_unity_android_reports_the_editors_once() {
    let d = tempfile::tempdir().unwrap();
    let editor = hub_editor(d.path(), "6000.0.1f1", true);
    let r = run_doctor(&input(
        &["unity-ios-export", "mock"],
        &[("unity@6000.0.1f1", editor)],
        false,
    ))
    .await;
    assert_eq!(r.checks.iter().filter(|c| c.name == "unity").count(), 1, "{r:?}");
}
