//! The Android toolchain a Unity Editor builds with (SDK, JDK, NDK), and the checks that tell the operator, before a
//! job starts, whether this Editor will accept it.
//!
//! Why this exists: the Editor does not use "any Android SDK". Before every build it runs its own SDK check, which
//! runs the SDK's `sdkmanager --list_installed` and parses the answer. If it finds something missing, outdated, or
//! cannot read the answer (the command-line tools 23.0 `sdkmanager` is a deprecated wrapper around the Android CLI
//! and prints another format, so every package reads as version 0.0), it installs the packages with
//! `sdkmanager` through an *elevated* PowerShell on Windows. A headless worker cannot answer that UAC prompt, and
//! the build fails with "Unable to update the SDK". The Editor also refuses a JDK of another major version than
//! its own (17 for Unity 6). So the worker checks all of this beforehand, refuses the job with the exact action
//! the operator has to take, and never installs anything or accepts a licence itself.
//!
//! Nothing here starts a process: everything is read from the files of the SDK, the JDK and the NDK.

use std::path::{Path, PathBuf};

/// The tools one Editor build uses. They are applied to the Editor's External Tools settings by the exporter and
/// to its process environment by the adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AndroidTools {
    pub sdk: PathBuf,
    pub jdk: PathBuf,
    pub ndk: Option<PathBuf>,
}

/// What an Editor version requires of the toolchain (the values the Editor itself checks).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Needs {
    /// Major version of the JDK the Editor accepts.
    pub jdk_major: Option<u32>,
    /// Lowest command-line tools revision (major).
    pub cmdline_tools_min: u32,
    /// Lowest platform-tools revision (major).
    pub platform_tools_min: u32,
    /// The exact build-tools the Editor looks for.
    pub build_tools: Option<&'static str>,
    /// Lowest Android platform (API level) the Editor accepts.
    pub platform_min: u32,
    /// The NDK revision (`Pkg.Revision` prefix) the Editor is built against.
    pub ndk_revision: Option<&'static str>,
    /// The NDK's marketing name, for messages.
    pub ndk_name: Option<&'static str>,
}

/// The requirements of an Editor version. Only the versions that were measured have exact numbers (Unity
/// 6000.5: `AndroidSDKTools.kMinAndroidSDK*`, `AndroidNDKRoot.k_Version`); any other Unity 6 gets the JDK major
/// and the `sdkmanager` readability check, and an older Editor only the structural checks.
pub fn needs(unity_version: &str) -> Needs {
    let unity6 = unity_version.starts_with("6000.");
    if unity_version.starts_with("6000.5.") {
        Needs {
            jdk_major: Some(17),
            cmdline_tools_min: 16,
            platform_tools_min: 36,
            build_tools: Some("36.0.0"),
            platform_min: 26,
            ndk_revision: Some("27.2."),
            ndk_name: Some("r27c (27.2.12479018)"),
        }
    } else {
        Needs {
            jdk_major: unity6.then_some(17),
            cmdline_tools_min: 0,
            platform_tools_min: 0,
            build_tools: None,
            platform_min: 0,
            ndk_revision: None,
            ndk_name: None,
        }
    }
}

/// The tools the Unity Hub installs with the Editor's Android Build Support (modules "Android SDK & NDK Tools" and
/// "OpenJDK"): `<Editor>/Data/PlaybackEngines/AndroidPlayer/{SDK,OpenJDK,NDK}`. `editor` is `Unity.exe`.
pub fn embedded_tools(editor: &Path) -> Option<AndroidTools> {
    let player = editor.parent()?.join("Data/PlaybackEngines/AndroidPlayer");
    let sdk = player.join("SDK");
    let jdk = player.join("OpenJDK");
    if !sdk.is_dir() || !jdk.is_dir() {
        return None;
    }
    let ndk = Some(player.join("NDK")).filter(|p| p.is_dir());
    Some(AndroidTools { sdk, jdk, ndk })
}

/// Where the operator pointed the worker at (each part optional: the rest comes from the Editor or the engine).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    pub sdk: Option<PathBuf>,
    pub jdk: Option<PathBuf>,
    pub ndk: Option<PathBuf>,
}

/// The toolchain of one Editor build: per part, the operator's choice, else what the Unity Hub installed next to
/// the Editor, else (SDK and JDK only) the worker's general Android SDK and JDK, which [`check`] then judges. The
/// NDK, when nothing names it, is the best one under the chosen SDK's `ndk/`: the revision the Editor is built
/// against, else the newest.
pub fn resolve(
    editor: &Path,
    over: &Overrides,
    fallback_sdk: Option<&Path>,
    fallback_jdk: Option<&Path>,
    unity_version: &str,
) -> Result<AndroidTools, String> {
    let embedded = embedded_tools(editor);
    let sdk = over
        .sdk
        .clone()
        .or_else(|| embedded.as_ref().map(|e| e.sdk.clone()))
        .or_else(|| fallback_sdk.map(Path::to_path_buf))
        .ok_or("no Android SDK for Unity: install the Unity Hub module \"Android SDK & NDK Tools\" for this Editor or pass --unity-android-sdk")?;
    let jdk = over
        .jdk
        .clone()
        .or_else(|| embedded.as_ref().map(|e| e.jdk.clone()))
        .or_else(|| fallback_jdk.map(Path::to_path_buf))
        .ok_or(
            "no JDK for Unity: install the Unity Hub module \"OpenJDK\" for this Editor or pass --unity-android-jdk",
        )?;
    let ndk = over
        .ndk
        .clone()
        .or_else(|| embedded.as_ref().and_then(|e| e.ndk.clone()))
        .or_else(|| pick_ndk(&sdk, &needs(unity_version)));
    Ok(AndroidTools { sdk, jdk, ndk })
}

/// The NDK under `<sdk>/ndk` the Editor is built against, else the newest.
pub fn pick_ndk(sdk: &Path, needs: &Needs) -> Option<PathBuf> {
    let mut versions: Vec<(Vec<u64>, PathBuf)> = std::fs::read_dir(sdk.join("ndk"))
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let key = e
                .file_name()
                .to_string_lossy()
                .split('.')
                .map(|p| p.parse().unwrap_or(0))
                .collect();
            (key, e.path())
        })
        .collect();
    versions.sort();
    if let Some(want) = needs.ndk_revision
        && let Some((_, p)) = versions
            .iter()
            .rev()
            .find(|(_, p)| ndk_revision(p).is_some_and(|r| r.starts_with(want)))
    {
        return Some(p.clone());
    }
    versions.pop().map(|(_, p)| p)
}

/// `Pkg.Revision` of a `source.properties` file.
fn revision(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("source.properties")).ok()?;
    text.lines().find_map(|l| {
        let v = l.trim().strip_prefix("Pkg.Revision=")?;
        // `36.0.0 rc5` and the like.
        Some(v.split_whitespace().next()?.to_string())
    })
}

/// The revision of an NDK: its `source.properties`, else (an NDK unpacked from the zip, which has none) the version
/// in its directory name, provided it is an NDK at all (`ndk-build`).
fn ndk_revision(dir: &Path) -> Option<String> {
    if let Some(r) = revision(dir) {
        return Some(r);
    }
    let is_ndk = ["ndk-build", "ndk-build.cmd"].iter().any(|n| dir.join(n).is_file());
    let name = dir.file_name()?.to_string_lossy().into_owned();
    (is_ndk && name.split('.').count() == 3 && name.split('.').all(|p| p.parse::<u32>().is_ok())).then_some(name)
}

fn major(version: &str) -> Option<u32> {
    version.split('.').next()?.parse().ok()
}

/// The major version of a JDK, from its `release` file (`JAVA_VERSION="17.0.18"`, `"1.8.0_402"`).
pub fn jdk_major(jdk: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(jdk.join("release")).ok()?;
    let v = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("JAVA_VERSION="))?
        .trim()
        .trim_matches('"');
    let mut parts = v.split(['.', '_', '-', '+']);
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 {
        parts.next()?.parse().ok()
    } else {
        Some(first)
    }
}

/// `AndroidTargetSdkVersion` of a project (`0` is "automatic": the highest installed platform).
pub fn read_target_api(project: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(project.join("ProjectSettings/ProjectSettings.asset")).ok()?;
    text.lines()
        .find_map(|l| l.trim().strip_prefix("AndroidTargetSdkVersion:"))
        .and_then(|v| v.trim().parse().ok())
}

fn exe(name: &str, windows: bool) -> String {
    if windows {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

fn sdkmanager(sdk: &Path, windows: bool) -> PathBuf {
    let bin = sdk.join("cmdline-tools/latest/bin");
    if windows {
        bin.join("sdkmanager.bat")
    } else {
        bin.join("sdkmanager")
    }
}

/// The platform API levels installed (`platforms/android-36` and `platforms/android-36.1` both read as 36).
fn platforms(sdk: &Path) -> Vec<u32> {
    let mut v: Vec<u32> = std::fs::read_dir(sdk.join("platforms"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("android.jar").is_file())
        .filter_map(|e| {
            e.file_name()
                .to_string_lossy()
                .strip_prefix("android-")
                .and_then(|n| n.split('.').next().and_then(|m| m.parse().ok()))
        })
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The `sdkmanager` command the operator runs, once, as the agent's user (no elevation: the SDK belongs to that
/// user). The worker never runs it.
pub fn sdkmanager_command(sdk: &Path, packages: &[String], windows: bool) -> String {
    let manager = sdkmanager(sdk, windows);
    let quoted: Vec<String> = packages.iter().map(|p| format!("\"{p}\"")).collect();
    format!(
        "\"{}\" --sdk_root=\"{}\" {}",
        manager.display(),
        sdk.display(),
        quoted.join(" ")
    )
}

/// Windows tools in the Editor's native build (ninja) fail on a path of 260 characters or more, whatever the system's
/// long path setting says; Gradle's transformed dependencies add about 160 to the Gradle user home. A warning, not
/// a refusal: it depends on the dependencies of the project.
pub fn long_path_warning(gradle_home: &Path, windows: bool) -> Option<String> {
    const LIMIT: usize = 90;
    let len = gradle_home.as_os_str().len();
    (windows && len > LIMIT).then(|| {
        format!(
            "the Gradle home {} is {len} characters long; the Editor's native build (ninja) fails on paths of 260 characters or more (\"Filename longer than 260 characters\"); use a short one such as C:\\jbb\\gradle (--gradle-home)",
            gradle_home.display()
        )
    })
}

/// What the check found. `problems` make the Editor build fail (the job is refused); `warnings` do not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub problems: Vec<String>,
    pub warnings: Vec<String>,
}

impl Report {
    pub fn is_ok(&self) -> bool {
        self.problems.is_empty()
    }

    /// One line per problem, the way the job's preflight error and the doctor print them.
    pub fn summary(&self) -> String {
        self.problems.join("; ")
    }
}

const HUB_ADVICE: &str = "give the worker the tools the Unity Hub installs with the Editor (modules \"Android SDK & NDK Tools\" \
and \"OpenJDK\"; the agent finds them inside the Editor) or point --unity-android-sdk, --unity-android-jdk and \
--unity-android-ndk at a Unity-compatible SDK, JDK 17 and NDK";

/// Checks `tools` against what the Editor of `unity_version` requires. `target_api` is the project's
/// `AndroidTargetSdkVersion` when known (`None` or `0`: any installed platform of at least the minimum).
pub fn check(tools: &AndroidTools, unity_version: &str, target_api: Option<u32>) -> Report {
    check_for(tools, unity_version, target_api, cfg!(windows))
}

/// [`check`] with the host OS passed in, so the result does not depend on the OS the tests run on.
pub fn check_for(tools: &AndroidTools, unity_version: &str, target_api: Option<u32>, windows: bool) -> Report {
    let needs = needs(unity_version);
    let mut r = Report::default();
    let sdk = &tools.sdk;

    // ---- JDK
    if !tools.jdk.join("bin").join(exe("java", windows)).is_file() {
        r.problems.push(format!(
            "the Unity JDK {} has no bin/{} (a JRE, or not a JAVA_HOME)",
            tools.jdk.display(),
            exe("java", windows)
        ));
    } else if let Some(want) = needs.jdk_major {
        match jdk_major(&tools.jdk) {
            Some(have) if have == want => {}
            Some(have) => r.problems.push(format!(
                "Unity {unity_version} accepts only JDK {want}, but {} is JDK {have} (the Editor refuses it); {HUB_ADVICE}",
                tools.jdk.display()
            )),
            None => r.problems.push(format!(
                "cannot tell the version of the Unity JDK {} (no readable `release` file); Unity {unity_version} needs JDK {want}",
                tools.jdk.display()
            )),
        }
    }

    // ---- SDK
    if !sdk.is_dir() {
        r.problems
            .push(format!("the Unity Android SDK {} does not exist", sdk.display()));
        return r;
    }
    let cmdline = sdk.join("cmdline-tools/latest");
    let manager = sdkmanager(sdk, windows);
    let mut missing: Vec<String> = Vec::new();
    let mut readable = true;
    if !manager.is_file() {
        r.problems.push(format!(
            "the Unity Android SDK {} has no cmdline-tools/latest/bin/sdkmanager (the Editor looks for exactly that); {HUB_ADVICE}",
            sdk.display()
        ));
        readable = false;
    } else if cmdline.join("bin").join(exe("android", windows)).is_file() {
        // Command-line tools 23.0 and newer: `sdkmanager` forwards to the Android CLI and its table is not the
        // one the Editor parses. It would read every package as version 0.0 and try to reinstall them elevated.
        let rev = revision(&cmdline).unwrap_or_else(|| "a newer revision".into());
        r.problems.push(format!(
            "the command-line tools of {} ({rev}) have a `sdkmanager` that only forwards to the Android CLI; Unity {unity_version} \
cannot read its package list, would take every package for missing and run `sdkmanager` elevated (which fails on a \
headless worker with \"Unable to update the SDK\"); {HUB_ADVICE}",
            sdk.display()
        ));
        readable = false;
    } else if needs.cmdline_tools_min > 0 {
        match revision(&cmdline).as_deref().and_then(major) {
            Some(m) if m >= needs.cmdline_tools_min => {}
            _ => {
                missing.push(format!("cmdline-tools;{}.0", needs.cmdline_tools_min));
                r.problems.push(format!(
                    "the command-line tools of {} are older than {}.0 (or unreadable)",
                    sdk.display(),
                    needs.cmdline_tools_min
                ));
            }
        }
    }
    if needs.platform_tools_min > 0 {
        match revision(&sdk.join("platform-tools")).as_deref().and_then(major) {
            Some(m) if m >= needs.platform_tools_min => {}
            Some(m) => {
                missing.push("platform-tools".into());
                r.problems.push(format!(
                    "platform-tools {m} is older than the {} Unity {unity_version} requires",
                    needs.platform_tools_min
                ));
            }
            None => {
                missing.push("platform-tools".into());
                r.problems
                    .push("platform-tools are not installed in the Unity Android SDK".into());
            }
        }
    }
    if let Some(bt) = needs.build_tools
        && !sdk.join("build-tools").join(bt).join(exe("aapt2", windows)).is_file()
    {
        missing.push(format!("build-tools;{bt}"));
        r.problems.push(format!(
            "build-tools {bt} (the exact version Unity {unity_version} looks for) are not installed in the Unity Android SDK"
        ));
    }
    let installed = platforms(sdk);
    match target_api.filter(|a| *a > 0) {
        Some(api) => {
            if !installed.contains(&api) {
                missing.push(format!("platforms;android-{api}"));
                r.problems.push(format!(
                    "the project targets API level {api} but the Unity Android SDK has no platforms/android-{api}"
                ));
            }
        }
        None => {
            if !installed.iter().any(|a| *a >= needs.platform_min.max(1)) {
                missing.push("platforms;android-36".into());
                r.problems
                    .push("the Unity Android SDK has no Android platform installed".into());
            }
        }
    }
    if !missing.is_empty() && readable {
        r.problems.push(format!(
            "the operator installs what is missing, once, as the agent's user and without elevation: {}",
            sdkmanager_command(sdk, &missing, windows)
        ));
    }
    let accepted = std::fs::metadata(sdk.join("licenses/android-sdk-license")).is_ok_and(|m| m.len() > 0);
    if !accepted {
        r.warnings.push(format!(
            "the licences of {} are not accepted (licenses/android-sdk-license); the operator reviews and accepts them with `sdkmanager --licenses --sdk_root=\"{}\"`",
            sdk.display(),
            sdk.display()
        ));
    }

    // ---- NDK
    match &tools.ndk {
        None => r.problems.push(format!(
            "no Android NDK was found for the Editor (IL2CPP builds need {}); install it with the Unity Hub (\"Android SDK & NDK Tools\") or pass --unity-android-ndk",
            needs.ndk_name.unwrap_or("the NDK of the Editor")
        )),
        Some(ndk) => match ndk_revision(ndk) {
            None => r.problems.push(format!(
                "{} is not an Android NDK (no source.properties and no ndk-build)",
                ndk.display()
            )),
            Some(rev) => {
                if let Some(want) = needs.ndk_revision
                    && !rev.starts_with(want)
                {
                    r.warnings.push(format!(
                        "the NDK {} is {rev}, but Unity {unity_version} is built against {}; the build may fail or warn",
                        ndk.display(),
                        needs.ndk_name.unwrap_or(want)
                    ));
                }
            }
        },
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(p: &Path, text: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    struct Fixture {
        _d: tempfile::TempDir,
        tools: AndroidTools,
    }

    /// A toolchain that satisfies Unity 6000.5 (Windows layout).
    fn good(jdk_version: &str, cmdline_rev: &str, android_cli: bool) -> Fixture {
        let d = tempfile::tempdir().unwrap();
        let sdk = d.path().join("sdk");
        let jdk = d.path().join("jdk");
        let ndk = d.path().join("ndk");
        write(&jdk.join("bin/java.exe"), "");
        write(&jdk.join("release"), &format!("JAVA_VERSION=\"{jdk_version}\"\n"));
        write(&sdk.join("cmdline-tools/latest/bin/sdkmanager.bat"), "");
        if android_cli {
            write(&sdk.join("cmdline-tools/latest/bin/android.exe"), "");
        }
        write(
            &sdk.join("cmdline-tools/latest/source.properties"),
            &format!("Pkg.Revision={cmdline_rev}\n"),
        );
        write(&sdk.join("platform-tools/source.properties"), "Pkg.Revision=37.0.3\n");
        write(&sdk.join("build-tools/36.0.0/aapt2.exe"), "");
        write(&sdk.join("platforms/android-36/android.jar"), "");
        write(&sdk.join("licenses/android-sdk-license"), "abc");
        write(&ndk.join("source.properties"), "Pkg.Revision=27.2.12479018\n");
        Fixture {
            tools: AndroidTools {
                sdk,
                jdk,
                ndk: Some(ndk),
            },
            _d: d,
        }
    }

    fn run(f: &Fixture, api: Option<u32>) -> Report {
        check_for(&f.tools, "6000.5.4f1", api, true)
    }

    #[test]
    fn a_unity_compatible_toolchain_passes() {
        let f = good("17.0.18", "19.0", false);
        let r = run(&f, Some(36));
        assert!(r.is_ok(), "{r:?}");
        assert!(r.warnings.is_empty(), "{r:?}");
    }

    #[test]
    fn jdk_21_is_refused_with_the_editors_reason() {
        let f = good("21.0.12.1", "19.0", false);
        let r = run(&f, Some(36));
        assert!(!r.is_ok());
        assert!(r.summary().contains("accepts only JDK 17"), "{}", r.summary());
        assert!(r.summary().contains("JDK 21"));
    }

    #[test]
    fn the_android_cli_sdkmanager_is_refused_and_no_command_is_suggested_for_it() {
        // Reproduces the real failure: cmdline-tools 23.0 forwards to the Android CLI, so the Editor reads every
        // package as 0.0 and tries an elevated sdkmanager.
        let f = good("17.0.14", "23.0", true);
        let r = run(&f, Some(36));
        assert!(!r.is_ok());
        let s = r.summary();
        assert!(s.contains("forwards to the Android CLI"), "{s}");
        assert!(s.contains("Unable to update the SDK"), "{s}");
        assert!(s.contains("OpenJDK"), "{s}");
        assert!(!s.contains("--sdk_root"), "an install cannot fix this SDK: {s}");
    }

    #[test]
    fn missing_packages_name_the_exact_sdkmanager_command() {
        let f = good("17.0.18", "19.0", false);
        fs::remove_dir_all(f.tools.sdk.join("build-tools")).unwrap();
        fs::write(
            f.tools.sdk.join("platform-tools/source.properties"),
            "Pkg.Revision=35.0.1\n",
        )
        .unwrap();
        let r = run(&f, Some(37));
        assert!(!r.is_ok());
        let s = r.summary();
        assert!(s.contains("sdkmanager.bat"), "{s}");
        assert!(s.contains("\"platform-tools\""), "{s}");
        assert!(s.contains("\"build-tools;36.0.0\""), "{s}");
        assert!(s.contains("\"platforms;android-37\""), "{s}");
        assert!(s.contains("without elevation"), "{s}");
    }

    #[test]
    fn a_target_api_without_a_platform_is_refused_and_auto_needs_any() {
        let f = good("17.0.18", "19.0", false);
        assert!(!run(&f, Some(35)).is_ok());
        assert!(run(&f, Some(0)).is_ok());
        assert!(run(&f, None).is_ok());
        fs::remove_dir_all(f.tools.sdk.join("platforms")).unwrap();
        assert!(!run(&f, None).is_ok());
    }

    #[test]
    fn old_command_line_tools_are_refused() {
        let f = good("17.0.18", "11.0", false);
        let r = run(&f, Some(36));
        assert!(!r.is_ok());
        assert!(r.summary().contains("cmdline-tools;16.0"), "{}", r.summary());
    }

    #[test]
    fn an_sdk_without_sdkmanager_is_refused() {
        let f = good("17.0.18", "19.0", false);
        fs::remove_file(f.tools.sdk.join("cmdline-tools/latest/bin/sdkmanager.bat")).unwrap();
        let r = run(&f, Some(36));
        assert!(!r.is_ok());
        assert!(r.summary().contains("no cmdline-tools/latest/bin/sdkmanager"));
    }

    #[test]
    fn an_ndk_is_required_and_a_wrong_revision_only_warns() {
        let mut f = good("17.0.18", "19.0", false);
        fs::write(
            f.tools.ndk.as_ref().unwrap().join("source.properties"),
            "Pkg.Revision=27.1.12297006\n",
        )
        .unwrap();
        let r = run(&f, Some(36));
        assert!(r.is_ok());
        assert!(r.warnings.iter().any(|w| w.contains("r27c")), "{r:?}");
        f.tools.ndk = None;
        let r = run(&f, Some(36));
        assert!(!r.is_ok());
        assert!(r.summary().contains("no Android NDK"));
    }

    #[test]
    fn an_ndk_unpacked_from_the_zip_has_no_source_properties_but_is_still_an_ndk() {
        // The NDK of the Unity Hub's SDK on a real machine: ndk/27.2.12479018 with ndk-build.cmd and no
        // source.properties. The Editor accepts it, so the worker must too.
        let mut f = good("17.0.18", "19.0", false);
        let ndk = f.tools.sdk.join("ndk/27.2.12479018");
        write(&ndk.join("ndk-build.cmd"), "");
        f.tools.ndk = Some(ndk);
        let r = run(&f, Some(36));
        assert!(r.is_ok() && r.warnings.is_empty(), "{r:?}");
        // A directory that merely has a version-like name is not one.
        let fake = f.tools.sdk.join("ndk/27.2.99999999");
        fs::create_dir_all(&fake).unwrap();
        f.tools.ndk = Some(fake);
        assert!(run(&f, Some(36)).summary().contains("is not an Android NDK"));
    }

    #[test]
    fn a_deep_gradle_home_warns_on_windows_only() {
        let deep = PathBuf::from(
            "C:\\Users\\someone\\AppData\\Local\\Temp\\claude\\1f8649c09ca8f2ff\\scratchpad\\unity-e2e\\work\\gradle-home",
        );
        assert!(
            long_path_warning(&deep, true)
                .unwrap()
                .contains("Filename longer than 260")
        );
        assert!(long_path_warning(&deep, false).is_none());
        assert!(long_path_warning(Path::new("C:\\jbb\\gradle"), true).is_none());
    }

    #[test]
    fn unaccepted_licences_warn_and_never_block() {
        let f = good("17.0.18", "19.0", false);
        fs::remove_file(f.tools.sdk.join("licenses/android-sdk-license")).unwrap();
        let r = run(&f, Some(36));
        assert!(r.is_ok());
        assert!(r.warnings.iter().any(|w| w.contains("sdkmanager --licenses")));
    }

    #[test]
    fn a_jre_or_a_missing_directory_is_refused() {
        let f = good("17.0.18", "19.0", false);
        fs::remove_file(f.tools.jdk.join("bin/java.exe")).unwrap();
        assert!(run(&f, Some(36)).summary().contains("has no bin/java.exe"));
        let gone = AndroidTools {
            sdk: f.tools.sdk.join("nope"),
            ..f.tools.clone()
        };
        assert!(
            check_for(&gone, "6000.5.4f1", None, true)
                .summary()
                .contains("does not exist")
        );
    }

    #[test]
    fn other_unity_versions_get_only_the_structural_checks() {
        let f = good("17.0.18", "23.0", false);
        fs::write(
            f.tools.sdk.join("platform-tools/source.properties"),
            "Pkg.Revision=1.0.0\n",
        )
        .unwrap();
        assert!(check_for(&f.tools, "2022.3.10f1", None, true).is_ok());
        assert_eq!(needs("2022.3.10f1").jdk_major, None);
        assert_eq!(needs("6000.0.30f1").jdk_major, Some(17));
        assert_eq!(needs("6000.5.4f1").build_tools, Some("36.0.0"));
    }

    #[test]
    fn jdk_versions_and_target_api_are_parsed() {
        let d = tempfile::tempdir().unwrap();
        for (text, want) in [
            ("JAVA_VERSION=\"17.0.18\"", Some(17)),
            ("JAVA_VERSION=\"21\"", Some(21)),
            ("JAVA_VERSION=\"1.8.0_402\"", Some(8)),
            ("IMPLEMENTOR=\"x\"", None),
        ] {
            fs::write(d.path().join("release"), text).unwrap();
            assert_eq!(jdk_major(d.path()), want, "{text}");
        }
        write(
            &d.path().join("ProjectSettings/ProjectSettings.asset"),
            "  AndroidMinSdkVersion: 26\n  AndroidTargetSdkVersion: 36\n",
        );
        assert_eq!(read_target_api(d.path()), Some(36));
        assert_eq!(read_target_api(&d.path().join("none")), None);
    }

    #[test]
    fn resolve_prefers_the_operator_then_the_editors_own_then_the_workers_general_tools() {
        let d = tempfile::tempdir().unwrap();
        let editor = d.path().join("6000.5.4f1/Editor/Unity.exe");
        let player = d.path().join("6000.5.4f1/Editor/Data/PlaybackEngines/AndroidPlayer");
        let (general_sdk, general_jdk) = (d.path().join("gsdk"), d.path().join("gjdk"));
        let general = |o: &Overrides| resolve(&editor, o, Some(&general_sdk), Some(&general_jdk), "6000.5.4f1");
        // Nothing of the Editor's own: the worker's general SDK and JDK.
        let t = general(&Overrides::default()).unwrap();
        assert_eq!(
            (t.sdk.clone(), t.jdk.clone()),
            (general_sdk.clone(), general_jdk.clone())
        );
        assert!(
            resolve(&editor, &Overrides::default(), None, None, "6000.5.4f1")
                .unwrap_err()
                .contains("no Android SDK")
        );
        // The Hub's own tools win over the general ones.
        fs::create_dir_all(player.join("SDK")).unwrap();
        fs::create_dir_all(player.join("OpenJDK")).unwrap();
        fs::create_dir_all(player.join("NDK")).unwrap();
        let t = general(&Overrides::default()).unwrap();
        assert_eq!(t.sdk, player.join("SDK"));
        assert_eq!(t.jdk, player.join("OpenJDK"));
        assert_eq!(t.ndk, Some(player.join("NDK")));
        // The operator wins over both, part by part.
        let o = Overrides {
            jdk: Some(d.path().join("mine")),
            ..Overrides::default()
        };
        let t = general(&o).unwrap();
        assert_eq!(t.jdk, d.path().join("mine"));
        assert_eq!(t.sdk, player.join("SDK"));
    }

    #[test]
    fn the_ndk_under_the_sdk_is_the_editors_revision_else_the_newest() {
        let d = tempfile::tempdir().unwrap();
        let sdk = d.path();
        assert_eq!(pick_ndk(sdk, &needs("6000.5.4f1")), None);
        for (n, rev) in [
            ("26.1.10909125", "26.1.10909125"),
            ("27.2.12479018", "27.2.12479018"),
            ("28.2.13676358", "28.2.13676358"),
        ] {
            write(
                &sdk.join("ndk").join(n).join("source.properties"),
                &format!("Pkg.Revision={rev}\n"),
            );
        }
        assert_eq!(pick_ndk(sdk, &needs("6000.5.4f1")), Some(sdk.join("ndk/27.2.12479018")));
        assert_eq!(pick_ndk(sdk, &needs("2022.3.1f1")), Some(sdk.join("ndk/28.2.13676358")));
    }

    #[test]
    fn the_editors_own_tools_are_found_next_to_it() {
        let d = tempfile::tempdir().unwrap();
        let editor = d.path().join("6000.5.4f1/Editor/Unity.exe");
        assert!(embedded_tools(&editor).is_none());
        let player = d.path().join("6000.5.4f1/Editor/Data/PlaybackEngines/AndroidPlayer");
        fs::create_dir_all(player.join("SDK")).unwrap();
        fs::create_dir_all(player.join("OpenJDK")).unwrap();
        let t = embedded_tools(&editor).unwrap();
        assert_eq!(t.sdk, player.join("SDK"));
        assert_eq!(t.ndk, None);
        fs::create_dir_all(player.join("NDK")).unwrap();
        assert_eq!(embedded_tools(&editor).unwrap().ndk, Some(player.join("NDK")));
    }
}
