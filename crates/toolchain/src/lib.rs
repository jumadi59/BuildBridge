//! `worker doctor`: read-only checks that explain why a worker cannot build.
//!
//! Only fixed, allowlisted commands are run (`xcodebuild -version`,
//! `xcode-select -p`), with a timeout, an empty environment (plus `PATH`) and
//! bounded output. Nothing here modifies the machine.

use jbb_protocol::{CheckStatus, DoctorCheck, DoctorReport};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OUTPUT_BYTES: u64 = 16 * 1024;
/// Adapter name that needs Xcode (and therefore macOS).
pub const NATIVE_ADAPTER: &str = "native-ios";
/// The Unity adapter builds the exported Xcode project with the same toolchain.
pub const UNITY_ADAPTER: &str = "unity";
/// The Flutter adapter also archives with Xcode and needs a Flutter SDK inventory.
pub const FLUTTER_ADAPTER: &str = "flutter";
/// The KMP adapter also archives with Xcode (whose Run Script runs Gradle) and needs a JDK inventory.
pub const KMP_ADAPTER: &str = "kmp";
/// The Android adapters (distinct names, so the doctor tells them apart from the iOS ones). They need no
/// Xcode, no Keychain and no macOS: a JDK, the Android SDK, a bundletool jar and a worker-side keystore.
pub const FLUTTER_ANDROID_ADAPTER: &str = "flutter-android";
pub const KMP_ANDROID_ADAPTER: &str = "kmp-android";
pub const UNITY_ANDROID_ADAPTER: &str = "unity-android";
pub const GRADLE_ANDROID_ADAPTER: &str = "android-gradle";
/// The worker-side Unity iOS export (`export-ios` jobs). It runs the Editor and nothing else: no Xcode, no macOS,
/// no Apple credentials, so it is deliberately not one of the names that trigger the Xcode checks.
pub const UNITY_IOS_EXPORT_ADAPTER: &str = "unity-ios-export";
const ANDROID_ADAPTERS: [&str; 4] = [
    FLUTTER_ANDROID_ADAPTER,
    KMP_ANDROID_ADAPTER,
    UNITY_ANDROID_ADAPTER,
    GRADLE_ANDROID_ADAPTER,
];
/// Allowlist key of the bundletool jar (a file, not a program; the agent registers it for the doctor).
pub const BUNDLETOOL_TOOL: &str = "bundletool-jar";
/// The SHA-256 the bundletool jar is pinned to. The tool map holds paths, so the agent carries the lowercase
/// hex digest here as a path-typed value; it is only ever compared, never opened.
pub const BUNDLETOOL_SHA256_KEY: &str = "bundletool-sha256";
/// Allowlist key of `apksigner.jar` of the SDK's build-tools (needed to verify an APK).
pub const APKSIGNER_TOOL: &str = "apksigner-jar";
/// Where the operator pointed the Unity Editor's Android tools at (the Editor needs a Unity-compatible SDK, a JDK 17
/// and its NDK, not necessarily the worker's general ones). Directories, like `android-sdk`; absent = the Editor's own.
pub const UNITY_ANDROID_SDK_KEY: &str = "unity-android-sdk";
pub const UNITY_ANDROID_JDK_KEY: &str = "unity-android-jdk";
pub const UNITY_ANDROID_NDK_KEY: &str = "unity-android-ndk";
/// Allowlist key of the Gradle user home (its volume needs free space for the dependency cache).
pub const GRADLE_HOME_KEY: &str = "gradle-home";

#[derive(Clone, Debug)]
pub struct DoctorInput {
    pub root: PathBuf,
    pub min_free_bytes: u64,
    pub adapters: Vec<String>,
    /// Allowlisted tools: name -> absolute path (`xcodebuild`, `xcode-select`).
    pub tools: HashMap<String, PathBuf>,
    /// Override of the OS check, for tests (`None` = the real OS).
    pub is_macos: Option<bool>,
}

fn check(name: &str, status: CheckStatus, message: impl Into<String>, hint: Option<&str>) -> DoctorCheck {
    DoctorCheck {
        name: name.to_string(),
        status,
        message: message.into(),
        hint: hint.map(str::to_string),
    }
}

/// Runs a fixed command and returns trimmed stdout, or an explanation.
async fn capture(program: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    // Windows tools fail without these (the runner adds the same ones for builds).
    if cfg!(windows) {
        for var in ["SystemRoot", "SYSTEMROOT", "WINDIR"] {
            if let Some(v) = std::env::var_os(var) {
                cmd.env(var, v);
            }
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", program.display()))?;
    let mut out = Vec::new();
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let run = async {
        (&mut stdout)
            .take(MAX_OUTPUT_BYTES)
            .read_to_end(&mut out)
            .await
            .map_err(|e| e.to_string())?;
        child.wait().await.map_err(|e| e.to_string())
    };
    let status = tokio::time::timeout(COMMAND_TIMEOUT, run)
        .await
        .map_err(|_| format!("timed out after {}s", COMMAND_TIMEOUT.as_secs()))??;
    if !status.success() {
        return Err(format!("exited with {status}"));
    }
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

pub async fn run_doctor(input: &DoctorInput) -> DoctorReport {
    let mut checks = Vec::new();

    // Adapters.
    if input.adapters.is_empty() {
        checks.push(check(
            "adapters",
            CheckStatus::Fail,
            "no build adapters are enabled",
            Some("start the agent with --adapter native-ios (or unity)"),
        ));
    } else {
        checks.push(check("adapters", CheckStatus::Pass, input.adapters.join(", "), None));
    }

    // Disk.
    let root = input.root.clone();
    let free = tokio::task::spawn_blocking(move || jbb_orchestrator::disk::free_space(&root))
        .await
        .ok()
        .flatten();
    let gib = |b: u64| b / (1024 * 1024 * 1024);
    checks.push(match free {
        None => check("disk", CheckStatus::Warn, "free space could not be determined", None),
        Some(f) if f < input.min_free_bytes => check(
            "disk",
            CheckStatus::Fail,
            format!(
                "{} GiB free, at least {} GiB required",
                gib(f),
                gib(input.min_free_bytes)
            ),
            Some("free space or lower --min-free-gib; clean old workspaces and artifacts"),
        ),
        Some(f) => check("disk", CheckStatus::Pass, format!("{} GiB free", gib(f)), None),
    });

    // Xcode is only needed when a native-engine adapter (native-ios, unity) is enabled.
    if input
        .adapters
        .iter()
        .any(|a| a == NATIVE_ADAPTER || a == UNITY_ADAPTER || a == FLUTTER_ADAPTER || a == KMP_ADAPTER)
    {
        let mac = input.is_macos.unwrap_or(cfg!(target_os = "macos"));
        checks.push(if mac {
            check("os", CheckStatus::Pass, "macOS", None)
        } else {
            check(
                "os",
                CheckStatus::Fail,
                "iOS builds need macOS; this worker is not running on macOS",
                Some("run the agent on the Mac build worker"),
            )
        });

        match input.tools.get("xcode-select") {
            None => checks.push(check(
                "xcode-select",
                CheckStatus::Fail,
                "`xcode-select` is not configured",
                Some("pass --xcode-select <path> or run the agent on macOS"),
            )),
            Some(p) => checks.push(match capture(p, &["-p"]).await {
                Ok(dir) if !dir.is_empty() => check("xcode-select", CheckStatus::Pass, dir, None),
                Ok(_) => check(
                    "xcode-select",
                    CheckStatus::Fail,
                    "no developer directory selected",
                    Some("run `sudo xcode-select -s /Applications/Xcode.app`"),
                ),
                Err(e) => check(
                    "xcode-select",
                    CheckStatus::Fail,
                    e,
                    Some("install Xcode and select it with xcode-select"),
                ),
            }),
        }
        match input.tools.get("xcodebuild") {
            None => checks.push(check(
                "xcodebuild",
                CheckStatus::Fail,
                "`xcodebuild` is not configured",
                Some("pass --xcodebuild <path> or run the agent on macOS"),
            )),
            Some(p) => checks.push(match capture(p, &["-version"]).await {
                Ok(v) => {
                    let first = v.lines().next().unwrap_or("").trim().to_string();
                    if first.starts_with("Xcode") {
                        check("xcodebuild", CheckStatus::Pass, first, None)
                    } else {
                        check(
                            "xcodebuild",
                            CheckStatus::Fail,
                            format!("unexpected output: {first}"),
                            Some("accept the Xcode license: `sudo xcodebuild -license accept`"),
                        )
                    }
                }
                Err(e) => check(
                    "xcodebuild",
                    CheckStatus::Fail,
                    e,
                    Some("install Xcode and accept its license"),
                ),
            }),
        }

        // Keychain preflight (ADR-005): only when the `security` tool is allowlisted.
        if let Some(p) = input.tools.get("security") {
            checks.push(match capture(p, &["find-identity", "-v", "-p", "codesigning"]).await {
                Ok(out) => match parse_identity_count(&out) {
                    Some(n) if n > 0 => check("signing identities", CheckStatus::Pass, format!("{n} valid code-signing identit{}", if n == 1 { "y" } else { "ies" }), None),
                    Some(_) => check(
                        "signing identities",
                        CheckStatus::Warn,
                        "no valid code-signing identities found",
                        Some("import the distribution certificate into the login keychain (manual signing), or use automatic signing with an API key"),
                    ),
                    None => check("signing identities", CheckStatus::Warn, "could not read the identity list", None),
                },
                Err(e) => check("signing identities", CheckStatus::Warn, e, Some("check that the `security` tool works for the agent user")),
            });
            checks.push(match capture(p, &["show-keychain-info"]).await {
                Ok(_) => check("keychain", CheckStatus::Pass, "default keychain is unlocked", None),
                Err(e) => check(
                    "keychain",
                    CheckStatus::Warn,
                    format!("keychain may be locked ({e})"),
                    Some("unlock it for the agent session: `security unlock-keychain ~/Library/Keychains/login.keychain-db`"),
                ),
            });
        }
    }

    if input.adapters.iter().any(|a| a == FLUTTER_ADAPTER) {
        checks.push(flutter_check(&input.tools, false));
        checks.push(match input.tools.get("pod") {
            Some(p) if p.is_file() => check("pod", CheckStatus::Pass, p.display().to_string(), None),
            Some(p) => check(
                "pod",
                CheckStatus::Warn,
                format!("{} does not exist", p.display()),
                Some("fix --pod"),
            ),
            None => check(
                "pod",
                CheckStatus::Warn,
                "no CocoaPods tool configured (only needed if Flutter does not install the pods itself)",
                Some("pass --pod <path> for projects with an ios/Podfile"),
            ),
        });
    }

    if input.adapters.iter().any(|a| a == KMP_ADAPTER) {
        checks.push(jdk_check(&input.tools));
        checks.push(match input.tools.get("android-sdk") {
            Some(p) if p.is_dir() => check("android sdk", CheckStatus::Pass, p.display().to_string(), None),
            Some(p) => check(
                "android sdk",
                CheckStatus::Warn,
                format!("{} does not exist", p.display()),
                Some("fix --android-sdk"),
            ),
            None => check(
                "android sdk",
                CheckStatus::Pass,
                "not configured (only needed if Gradle evaluates Android targets)",
                None,
            ),
        });
    }

    let android: Vec<&str> = input
        .adapters
        .iter()
        .map(String::as_str)
        .filter(|a| ANDROID_ADAPTERS.contains(a))
        .collect();
    if !android.is_empty() {
        checks.extend(android_checks(input, &android));
    }

    if input.adapters.iter().any(|a| a == UNITY_IOS_EXPORT_ADAPTER) {
        // Only if `unity-android` did not already report the Editors.
        if !input.adapters.iter().any(|a| a == UNITY_ANDROID_ADAPTER) {
            checks.push(unity_check(&input.tools));
        }
        checks.extend(unity_ios_support_checks(&input.tools));
    }

    let ok = checks.iter().all(|c| c.status != CheckStatus::Fail);
    tracing::debug!(ok, "doctor finished");
    DoctorReport { ok, checks }
}

/// Android checks, read-only and without running anything: file and directory presence and the keystore's
/// access rights. Passwords are never read.
fn android_checks(input: &DoctorInput, adapters: &[&str]) -> Vec<DoctorCheck> {
    let exe = |n: &str| {
        if cfg!(windows) {
            format!("{n}.exe")
        } else {
            n.to_string()
        }
    };
    let mut checks = Vec::new();

    checks.push(match input.tools.get("jdk") {
        None => check(
            "android jdk",
            CheckStatus::Fail,
            "no JDK is configured",
            Some("pass --jdk <JAVA_HOME of a JDK 17 or newer>"),
        ),
        Some(home) => {
            let missing: Vec<String> = ["java", "keytool"]
                .iter()
                .map(|t| exe(t))
                .filter(|t| !home.join("bin").join(t).is_file())
                .collect();
            if missing.is_empty() {
                check("android jdk", CheckStatus::Pass, home.display().to_string(), None)
            } else {
                check(
                    "android jdk",
                    CheckStatus::Fail,
                    format!(
                        "{} has no bin/{} (a JRE, or not a JAVA_HOME)",
                        home.display(),
                        missing.join(", bin/")
                    ),
                    Some("fix --jdk: it must be a JDK, not a JRE"),
                )
            }
        }
    });

    let sdk = input.tools.get("android-sdk");
    checks.push(match sdk {
        None => check(
            "android sdk",
            CheckStatus::Fail,
            "no Android SDK is configured",
            Some("pass --android-sdk <ANDROID_HOME>"),
        ),
        Some(p) if !p.is_dir() => check(
            "android sdk",
            CheckStatus::Fail,
            format!("{} does not exist", p.display()),
            Some("fix --android-sdk"),
        ),
        Some(p) => check("android sdk", CheckStatus::Pass, p.display().to_string(), None),
    });
    if let Some(sdk) = sdk.filter(|p| p.is_dir()) {
        let has_entry = |sub: &str, prefix: &str| {
            std::fs::read_dir(sdk.join(sub))
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| e.path().is_dir() && e.file_name().to_string_lossy().starts_with(prefix))
        };
        checks.push(if has_entry("platforms", "android-") {
            check(
                "android platforms",
                CheckStatus::Pass,
                "an Android platform is installed",
                None,
            )
        } else {
            check(
                "android platforms",
                CheckStatus::Fail,
                "no platforms/android-* directory in the SDK",
                Some("install a platform with sdkmanager (for example `platforms;android-35`)"),
            )
        });
        checks.push(if has_entry("build-tools", "") {
            check(
                "android build-tools",
                CheckStatus::Pass,
                "build-tools are installed",
                None,
            )
        } else {
            check(
                "android build-tools",
                CheckStatus::Fail,
                "no build-tools directory in the SDK",
                Some("install build-tools with sdkmanager (for example `build-tools;35.0.0`)"),
            )
        });
        let accepted = std::fs::metadata(sdk.join("licenses").join("android-sdk-license")).is_ok_and(|m| m.len() > 0);
        checks.push(if accepted {
            check("android licenses", CheckStatus::Pass, "SDK licenses are accepted", None)
        } else {
            check(
                "android licenses",
                CheckStatus::Fail,
                "the Android SDK licenses are not accepted (licenses/android-sdk-license is missing)",
                Some("run `sdkmanager --licenses` as the agent's user and accept them"),
            )
        });
    }

    checks.push(match input.tools.get(BUNDLETOOL_TOOL) {
        Some(p) if p.is_file() => bundletool_check(
            p,
            input
                .tools
                .get(BUNDLETOOL_SHA256_KEY)
                .map(|v| v.to_string_lossy().to_ascii_lowercase()),
        ),
        Some(p) => check(
            "bundletool",
            CheckStatus::Fail,
            format!("{} does not exist; AAB versionCode cannot be verified", p.display()),
            Some("fix --bundletool-jar"),
        ),
        None => check(
            "bundletool",
            CheckStatus::Fail,
            "no bundletool jar is configured; AAB versionCode cannot be verified",
            Some("pass --bundletool-jar <bundletool-all-x.y.z.jar> (and --bundletool-sha256)"),
        ),
    });
    checks.push(match input.tools.get("aapt2") {
        Some(p) if p.is_file() => check("aapt2", CheckStatus::Pass, p.display().to_string(), None),
        _ => check(
            "aapt2",
            CheckStatus::Warn,
            "aapt2 was not found in the SDK build-tools; APK versionCode cannot be verified",
            Some("install build-tools with sdkmanager (needed for apk outputs)"),
        ),
    });

    checks.push(match input.tools.get(APKSIGNER_TOOL) {
        Some(p) if p.is_file() => check("apksigner", CheckStatus::Pass, p.display().to_string(), None),
        _ => check(
            "apksigner",
            CheckStatus::Warn,
            "apksigner.jar was not found in the SDK build-tools; the signature of an APK cannot be verified",
            Some("install build-tools with sdkmanager (needed for apk outputs)"),
        ),
    });
    if let Some(home) = input.tools.get(GRADLE_HOME_KEY) {
        checks.push(gradle_home_check(home, input.min_free_bytes));
    }

    if adapters.contains(&FLUTTER_ANDROID_ADAPTER) {
        checks.push(flutter_check(&input.tools, cfg!(windows)));
    }
    if adapters.contains(&UNITY_ANDROID_ADAPTER) {
        checks.push(unity_check(&input.tools));
        checks.extend(unity_android_tools_checks(&input.tools));
    }
    checks.push(keystore_check(&input.root));
    checks
}

/// SHA-256 of a file, hex, read in chunks.
fn sha256_file(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// The bundletool jar with its SHA-256; a configured pin must match (the engine refuses a jar that differs).
fn bundletool_check(jar: &Path, pin: Option<String>) -> DoctorCheck {
    let got = match sha256_file(jar) {
        Ok(h) => h,
        Err(e) => {
            return check(
                "bundletool",
                CheckStatus::Fail,
                format!("cannot read {}: {e}", jar.display()),
                Some("fix --bundletool-jar"),
            );
        }
    };
    match pin {
        Some(want) if want != got => check(
            "bundletool",
            CheckStatus::Fail,
            format!(
                "{} has sha256 {got}, which does not match the pinned {want}; builds refuse to run it",
                jar.display()
            ),
            Some("download the pinned bundletool release again, or fix --bundletool-sha256"),
        ),
        Some(_) => check(
            "bundletool",
            CheckStatus::Pass,
            format!("{} (sha256 {got}, matches the pin)", jar.display()),
            None,
        ),
        None => check(
            "bundletool",
            CheckStatus::Pass,
            format!("{} (sha256 {got}, not pinned)", jar.display()),
            Some("pass --bundletool-sha256 <digest> so a replaced jar is refused"),
        ),
    }
}

/// Free space on the volume of the Gradle user home (the dependency cache grows there).
fn gradle_home_check(home: &Path, min_free_bytes: u64) -> DoctorCheck {
    let gib = |b: u64| b / (1024 * 1024 * 1024);
    // The directory is created on first use; measure the nearest existing parent until then.
    let probe = home.ancestors().find(|a| a.is_dir()).unwrap_or(home);
    match jbb_orchestrator::disk::free_space(probe) {
        None => check(
            "gradle home",
            CheckStatus::Warn,
            format!("{}: free space could not be determined", home.display()),
            None,
        ),
        Some(f) if f < min_free_bytes => check(
            "gradle home",
            CheckStatus::Fail,
            format!(
                "{} has {} GiB free, at least {} GiB required",
                home.display(),
                gib(f),
                gib(min_free_bytes)
            ),
            Some("free space, or point --gradle-home at a larger volume"),
        ),
        Some(f) => check(
            "gradle home",
            CheckStatus::Pass,
            format!("{} ({} GiB free)", home.display(), gib(f)),
            None,
        ),
    }
}

/// Why `path` cannot be the Flutter launcher on this OS: Windows starts `flutter.bat`, never the `flutter`
/// shell script. `windows` is injected so both cases are testable anywhere.
fn flutter_launcher_problem(path: &Path, windows: bool) -> Option<String> {
    if !windows {
        return None;
    }
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    (ext != "bat" && ext != "cmd").then(|| {
        format!(
            "{} is not a Windows launcher (the shell script `flutter` cannot be started); use bin\\flutter.bat",
            path.display()
        )
    })
}

/// Unity Editors registered as `unity@<version>`; each must exist.
fn unity_check(tools: &HashMap<String, PathBuf>) -> DoctorCheck {
    let mut names: Vec<&String> = tools.keys().filter(|k| k.starts_with("unity@")).collect();
    names.sort();
    if names.is_empty() {
        return check(
            "unity",
            CheckStatus::Fail,
            "no Unity Editor is configured",
            Some("pass --unity-editors-dir <Unity Hub Editor directory>"),
        );
    }
    for name in &names {
        if !tools[*name].is_file() {
            return check(
                "unity",
                CheckStatus::Fail,
                format!("`{name}` points at {} which does not exist", tools[*name].display()),
                Some("reinstall that Editor or fix --unity-editors-dir"),
            );
        }
    }
    let versions: Vec<&str> = names.iter().map(|n| n.trim_start_matches("unity@")).collect();
    check(
        "unity",
        CheckStatus::Pass,
        format!("Editors: {}", versions.join(", ")),
        None,
    )
}

/// Each registered Unity Editor must have iOS Build Support (`<Editor>/Data/PlaybackEngines/iOSSupport`). Nothing is
/// installed automatically; the message says what the operator does. A path probe only: it cannot tell a broken module.
fn unity_ios_support_checks(tools: &HashMap<String, PathBuf>) -> Vec<DoctorCheck> {
    let mut editors: Vec<(&str, &PathBuf)> = tools
        .iter()
        .filter_map(|(k, v)| k.strip_prefix("unity@").map(|ver| (ver, v)))
        .collect();
    editors.sort();
    editors
        .into_iter()
        .map(|(version, editor)| {
            let name = format!("unity {version} iOS support");
            match jbb_unity_editor::ios_support_dir(editor) {
                Some(dir) => check(&name, CheckStatus::Pass, dir.display().to_string(), None),
                None => check(
                    &name,
                    CheckStatus::Fail,
                    format!(
                        "Unity Editor {version} has no iOS Build Support module (no PlaybackEngines/iOSSupport next to {})",
                        editor.display()
                    ),
                    Some("add the module in the Unity Hub (Installs, the Editor, Add modules, iOS Build Support); the worker never installs it"),
                ),
            }
        })
        .collect()
}

/// The Android tools each registered Unity Editor will build with. The Editor repairs an SDK it cannot read through
/// an elevated `sdkmanager`, which a headless worker cannot do, so a toolchain it would reject is a failure here,
/// with the exact thing the operator has to do (the same text the job's preflight gives).
fn unity_android_tools_checks(tools: &HashMap<String, PathBuf>) -> Vec<DoctorCheck> {
    use jbb_unity_editor::android_tools::{self, Overrides};
    let mut editors: Vec<(&str, &PathBuf)> = tools
        .iter()
        .filter_map(|(k, v)| k.strip_prefix("unity@").map(|ver| (ver, v)))
        .collect();
    editors.sort();
    let over = Overrides {
        sdk: tools.get(UNITY_ANDROID_SDK_KEY).cloned(),
        jdk: tools.get(UNITY_ANDROID_JDK_KEY).cloned(),
        ndk: tools.get(UNITY_ANDROID_NDK_KEY).cloned(),
    };
    let long_path = tools
        .get(GRADLE_HOME_KEY)
        .and_then(|g| jbb_unity_editor::android_tools::long_path_warning(g, cfg!(windows)));
    editors
        .into_iter()
        .map(|(version, editor)| {
            let name = format!("unity {version} android tools");
            let resolved = android_tools::resolve(
                editor,
                &over,
                tools.get("android-sdk").map(PathBuf::as_path),
                tools.get("jdk").map(PathBuf::as_path),
                version,
            );
            match resolved {
                Err(e) => check(&name, CheckStatus::Fail, e, None),
                Ok(t) => {
                    let report = android_tools::check(&t, version, None);
                    if !report.is_ok() {
                        check(
                            &name,
                            CheckStatus::Fail,
                            report.summary(),
                            Some("Unity would run an elevated sdkmanager (or refuse the JDK) and fail; fix the tools as said"),
                        )
                    } else if !report.warnings.is_empty() || long_path.is_some() {
                        let mut all = report.warnings.clone();
                        all.extend(long_path.clone());
                        check(&name, CheckStatus::Warn, all.join("; "), None)
                    } else {
                        check(
                            &name,
                            CheckStatus::Pass,
                            format!("SDK {}, JDK {}", t.sdk.display(), t.jdk.display()),
                            None,
                        )
                    }
                }
            }
        })
        .collect()
}

/// The worker's keystores: at least one, each present and owner-only. Only references are named.
fn keystore_check(root: &Path) -> DoctorCheck {
    let store = jbb_signing::android::AndroidKeystoreStore::new(root);
    let list = match store.list() {
        Ok(l) => l,
        Err(e) => {
            return check(
                "android keystore",
                CheckStatus::Fail,
                format!("cannot read the keystore store: {e}"),
                None,
            );
        }
    };
    if list.is_empty() {
        return check(
            "android keystore",
            CheckStatus::Fail,
            "no Android keystore is stored on this worker",
            Some("run `jbb-agent signing android add --ref <name> --keystore <file> --alias <alias>`"),
        );
    }
    let mut problems = Vec::new();
    for s in &list {
        let r = &s.info.reference;
        match store.check_files(r) {
            Ok(()) => {}
            Err(jbb_signing::SigningError::LooseAccess(_, detail)) => problems.push(format!(
                "keystore `{r}` is accessible by other users{detail}; add it again to restore owner-only access"
            )),
            Err(jbb_signing::SigningError::Missing(_)) => {
                problems.push(format!("keystore `{r}` has a record but its keystore file is missing"));
            }
            Err(e) => problems.push(format!("keystore `{r}`: {e}")),
        }
    }
    if problems.is_empty() {
        let names: Vec<&str> = list.iter().map(|s| s.info.reference.as_str()).collect();
        check(
            "android keystore",
            CheckStatus::Pass,
            format!("{} (owner-only)", names.join(", ")),
            None,
        )
    } else {
        check(
            "android keystore",
            CheckStatus::Fail,
            problems.join("; "),
            Some("`jbb-agent signing android check <ref>` shows the details"),
        )
    }
}

/// `frameworkVersion` from `<sdk>/bin/cache/flutter.version.json`, else the legacy `<sdk>/version` file.
fn sdk_version(root: &Path) -> Option<String> {
    let json = std::fs::read_to_string(root.join("bin/cache/flutter.version.json")).ok();
    if let Some(v) = json
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["frameworkVersion"].as_str().map(str::to_string))
    {
        return Some(v);
    }
    std::fs::read_to_string(root.join("version"))
        .ok()
        .map(|s| s.lines().next().unwrap_or("").trim().to_string())
}

/// JDK inventory for KMP: the default `jdk` plus `jdk@<major>`; every entry must contain `bin/java`.
fn jdk_check(tools: &HashMap<String, PathBuf>) -> DoctorCheck {
    let mut names: Vec<&String> = tools.keys().filter(|k| *k == "jdk" || k.starts_with("jdk@")).collect();
    names.sort();
    let mut found = Vec::new();
    for name in names {
        let home = &tools[name];
        let java = home.join("bin").join(if cfg!(windows) { "java.exe" } else { "java" });
        if !java.is_file() {
            return check(
                "jdk",
                CheckStatus::Fail,
                format!("`{name}` points at {} which has no bin/java", home.display()),
                Some("fix --jdk / --jdk-dir (each must be a JAVA_HOME)"),
            );
        }
        found.push(if name == "jdk" {
            "default".to_string()
        } else {
            name.trim_start_matches("jdk@").to_string()
        });
    }
    if found.is_empty() {
        check(
            "jdk",
            CheckStatus::Fail,
            "no JDK is configured",
            Some("pass --jdk <JAVA_HOME> and/or --jdk-dir <dir of JDKs named by major version>"),
        )
    } else {
        check("jdk", CheckStatus::Pass, format!("JDKs: {}", found.join(", ")), None)
    }
}

/// Inventory of Flutter SDKs: the default plus every `flutter@<version>`; versions come from each SDK itself.
fn flutter_check(tools: &HashMap<String, PathBuf>, windows_launcher: bool) -> DoctorCheck {
    let mut found: Vec<String> = Vec::new();
    let mut names: Vec<&String> = tools
        .keys()
        .filter(|k| *k == "flutter" || k.starts_with("flutter@"))
        .collect();
    names.sort();
    for name in names {
        let path = &tools[name];
        let version = path
            .parent()
            .and_then(Path::parent)
            .and_then(sdk_version)
            .unwrap_or_else(|| "version unknown".to_string());
        if !path.is_file() {
            return check(
                "flutter",
                CheckStatus::Fail,
                format!("`{name}` points at {} which does not exist", path.display()),
                Some("fix --flutter / --flutter-sdk-dir"),
            );
        }
        if let Some(problem) = flutter_launcher_problem(path, windows_launcher) {
            return check(
                "flutter",
                CheckStatus::Fail,
                format!("`{name}`: {problem}"),
                Some("fix --flutter / --flutter-sdk-dir"),
            );
        }
        found.push(if name == "flutter" {
            format!("default {version}")
        } else {
            version
        });
    }
    if found.is_empty() {
        check(
            "flutter",
            CheckStatus::Fail,
            "no Flutter SDK is configured",
            Some("pass --flutter <path to bin/flutter> and/or --flutter-sdk-dir <dir of versioned SDKs>"),
        )
    } else {
        check(
            "flutter",
            CheckStatus::Pass,
            format!("SDKs: {}", found.join(", ")),
            None,
        )
    }
}

/// Parses `security find-identity` output ("  2 valid identities found").
pub fn parse_identity_count(output: &str) -> Option<usize> {
    output.lines().rev().find_map(|l| {
        l.split_whitespace()
            .next()
            .and_then(|n| n.parse().ok())
            .filter(|_| l.contains("identit"))
    })
}

#[cfg(test)]
mod tests;
