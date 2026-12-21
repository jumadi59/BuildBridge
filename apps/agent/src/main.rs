//! `jbb-agent`: the headless build worker.
//!
//! Runs the job queue + orchestrator and the authenticated HTTP API. Contains
//! no UI, no desktop WebView and no Go/Docker/external-database dependencies.
//! Credentials for Apple services are never read from the network: they live
//! only on this machine (arrive with the signing milestone).

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use jbb_adapter_android::{
    AndroidConfig, AndroidEngine, FlutterAndroidAdapter, KmpAndroidAdapter, UnityAndroidAdapter,
};
use jbb_adapter_flutter::FlutterAdapter;
use jbb_adapter_kmp::KmpAdapter;
use jbb_adapter_mock::MockAdapter;
use jbb_adapter_native_ios::NativeIosAdapter;
use jbb_adapter_unity::UnityAdapter;
use jbb_adapter_unity_export::UnityIosExportAdapter;
use jbb_core::{ClientId, Framework, Platform};
use jbb_database::Db;
use jbb_orchestrator::{AdapterRegistry, ManagedRoot, Orchestrator, OrchestratorConfig};
use jbb_security::Redactor;
use jbb_server::AppState;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

mod launchagent;
mod mode;
mod windows_task;

const DEFAULT_LISTEN: &str = "127.0.0.1:7878";
/// The Transporter app from the Mac App Store (its bundled command-line tool).
const TRANSPORTER_APP: &str = "/Applications/Transporter.app/Contents/itms/bin/iTMSTransporter";

#[derive(Parser)]
#[command(name = "jbb-agent", version, about = "Jumbox Build Bridge build worker (headless)")]
struct Cli {
    /// Managed data root (database, workspaces, artifacts, logs).
    #[arg(long, env = "JBB_ROOT", global = true)]
    root: Option<PathBuf>,
    /// Append the log to this file instead of stderr (a Windows scheduled task has no console). A file over
    /// 10 MiB is moved to `<file>.1` when the agent starts.
    #[arg(long, env = "JBB_LOG_FILE", global = true)]
    log_file: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the agent.
    Run(Box<RunArgs>),
    /// Create one-time pairing codes for new clients (local administration).
    PairCode {
        #[command(subcommand)]
        action: PairCodeCommand,
    },
    /// Manage client API tokens (local administration; works while the agent runs).
    Token {
        #[command(subcommand)]
        action: TokenCommand,
    },
    /// Manage which clients may use which projects (local administration; works while the agent runs).
    Access {
        #[command(subcommand)]
        action: AccessCommand,
    },
    /// Manage App Store Connect signing/distribution profiles (stored only on this machine).
    Signing {
        #[command(subcommand)]
        action: SigningCommand,
    },
    /// Network mode (M7): `home` serves on the LAN and announces itself; `travel` serves on loopback only.
    /// Works while the agent runs; a running agent applies changes within seconds.
    Mode {
        #[command(subcommand)]
        action: mode::ModeCommand,
    },
    /// TLS certificate diagnostics (which addresses the server certificate covers).
    Tls {
        #[command(subcommand)]
        action: TlsCommand,
    },
    /// Print the Windows Task Scheduler definition that keeps the agent running (does not install anything).
    InstallTask {
        /// Print the task XML to stdout (UTF-16 declared; use --output for the file `schtasks` reads).
        #[arg(long, required_unless_present = "output")]
        print: bool,
        /// Write the task XML (UTF-16 with a byte order mark) to this file.
        #[arg(long)]
        output: Option<PathBuf>,
        /// The LAN or VPN address and port to serve on (a specific address; 0.0.0.0 is refused because a
        /// Windows worker has no network detection to close it on a public network).
        #[arg(long)]
        listen: SocketAddr,
        /// Path of jbb-agent.exe (default: this executable).
        #[arg(long)]
        binary: Option<PathBuf>,
        /// The interactive user that runs the task, `DOMAIN\user` (default: the current user).
        #[arg(long)]
        user: Option<String>,
        /// Extra arguments appended to `run` (e.g. `--adapter kmp-android --jdk C:\jdk-21`).
        #[arg(last = true)]
        extra: Vec<String>,
    },
    /// Print the macOS LaunchAgent plist that keeps the agent running (does not touch the system).
    LaunchAgent {
        /// Path of the jbb-agent binary.
        #[arg(long, default_value = "/usr/local/bin/jbb-agent")]
        binary: String,
        /// Address the agent listens on.
        #[arg(long, default_value = "0.0.0.0:7878")]
        listen: String,
        /// Directory for stdout/stderr logs.
        #[arg(long, default_value = "~/Library/Logs/JBB")]
        log_dir: String,
        /// Extra arguments appended to `run` (e.g. `--backup-dir /Volumes/Backup/jbb`).
        #[arg(last = true)]
        extra: Vec<String>,
    },
}

#[derive(clap::Args)]
struct RunArgs {
    /// Address to listen on. Serves HTTPS with a private CA unless --no-tls is given.
    #[arg(long, env = "JBB_LISTEN", default_value = DEFAULT_LISTEN)]
    listen: SocketAddr,
    /// Serve plain HTTP (loopback development and tests only).
    #[arg(long)]
    no_tls: bool,
    /// Permit plain HTTP (--no-tls) on a non-loopback address (trusted LAN/VPN only).
    #[arg(long)]
    insecure_allow_remote: bool,
    /// Windows: closing the console window does not start the agent's orderly stop (Ctrl+C, Ctrl+Break, logoff
    /// and shutdown still do). The scheduled task sets it. Windows itself may still end a console process a few
    /// seconds after its window closes, which the task's restart-on-failure then undoes; minimise the window.
    #[arg(long)]
    ignore_console_close: bool,
    /// Extra DNS names or IP addresses the TLS certificate must cover (repeatable).
    #[arg(long = "tls-san")]
    tls_sans: Vec<String>,
    /// Largest accepted source snapshot (compressed GiB).
    #[arg(long, env = "JBB_MAX_SNAPSHOT_GIB", default_value_t = 16)]
    max_snapshot_gib: u64,
    /// Build adapters to register. `mock` produces fake artifacts for development;
    /// `native-ios`, `unity`, `flutter` and `kmp` run xcodebuild (macOS only); `flutter-android`, `kmp-android`
    /// and `unity-android` build Android apps (Windows, macOS or Linux); `unity-ios-export` exports Unity projects to
    /// Xcode projects for the Mac (no Xcode needed).
    #[arg(long = "adapter", value_enum)]
    adapters: Vec<AdapterKind>,
    /// Platforms the `mock` adapter claims, comma separated (e.g. `android` for a worker that only
    /// builds Android). Defaults to every platform. Real adapters register their own platform.
    #[arg(long = "mock-platforms", value_delimiter = ',', default_values_t = Platform::ALL.map(|p| p.as_str().to_string()))]
    mock_platforms: Vec<String>,
    /// Path to `xcodebuild` (default: /usr/bin/xcodebuild on macOS).
    #[arg(long, env = "JBB_XCODEBUILD")]
    xcodebuild: Option<PathBuf>,
    /// Path to `xcode-select` (default: /usr/bin/xcode-select on macOS).
    #[arg(long, env = "JBB_XCODE_SELECT")]
    xcode_select: Option<PathBuf>,
    /// Durable backup destination (e.g. an external volume) for artifacts and database snapshots.
    #[arg(long, env = "JBB_BACKUP_DIR")]
    backup_dir: Option<PathBuf>,
    /// Minutes between automatic backups (0 disables; `jbb storage backup` still works).
    #[arg(long, env = "JBB_BACKUP_INTERVAL_MINS", default_value_t = 10)]
    backup_interval_mins: u64,
    /// Newest xcarchive artifacts kept locally per project (older ones are pruned only if backed up, on request).
    #[arg(long, env = "JBB_KEEP_ARCHIVES", default_value_t = 2)]
    keep_archives: usize,
    /// Newest exported Xcode projects (`export-ios` artifacts) kept per project; older ones are pruned on request
    /// without any backup (they can be exported again).
    #[arg(long, env = "JBB_KEEP_XCODE_PROJECTS", default_value_t = 2)]
    keep_xcode_projects: usize,
    /// Days after which an exported Xcode project is pruned on request even among the newest ones (0: no age limit).
    #[arg(long, env = "JBB_XCODE_PROJECT_TTL_DAYS", default_value_t = 7)]
    xcode_project_ttl_days: u64,
    /// Hours failed job workspaces are kept for inspection before `storage prune` offers them.
    #[arg(long, env = "JBB_FAILED_WORKSPACE_TTL_HOURS", default_value_t = 48)]
    failed_workspace_ttl_hours: u64,
    /// Default Flutter SDK: path to its `bin/flutter` (used when a project pins no version).
    #[arg(long, env = "JBB_FLUTTER")]
    flutter: Option<PathBuf>,
    /// Directory of installed Flutter SDKs, one sub-directory per exact version (`3.24.0/bin/flutter`).
    #[arg(long, env = "JBB_FLUTTER_SDK_DIR")]
    flutter_sdk_dir: Option<PathBuf>,
    /// CocoaPods `pod` executable, used only when Flutter did not install the pods itself.
    #[arg(long, env = "JBB_POD")]
    pod: Option<PathBuf>,
    /// Default JDK for KMP builds: a JAVA_HOME directory (with bin/java).
    #[arg(long, env = "JBB_JDK")]
    jdk: Option<PathBuf>,
    /// Directory of JDKs, one sub-directory per major version (`17`, `21`; each a JAVA_HOME).
    #[arg(long, env = "JBB_JDK_DIR")]
    jdk_dir: Option<PathBuf>,
    /// Android SDK directory (ANDROID_HOME) for KMP projects whose Gradle build evaluates Android targets.
    #[arg(long, env = "JBB_ANDROID_SDK")]
    android_sdk: Option<PathBuf>,
    /// Directory of installed Unity Editors (the Unity Hub's `Editor` directory: one sub-directory per exact version,
    /// `<version>/Editor/Unity.exe`). Default: the Hub directory under Program Files, when it exists.
    #[arg(long, env = "JBB_UNITY_EDITORS_DIR")]
    unity_editors_dir: Option<PathBuf>,
    /// Android NDK directory for Unity Android builds (default: the one the Unity Hub installed with the Editor, else
    /// the Editor's own revision under `<unity-android-sdk>/ndk`, else the newest there).
    #[arg(long, env = "JBB_ANDROID_NDK", alias = "unity-android-ndk")]
    android_ndk: Option<PathBuf>,
    /// Android SDK the Unity Editor builds with (default: the one the Unity Hub installed next to the Editor, else
    /// --android-sdk). The Editor reads its SDK with its own `sdkmanager` parser and repairs it through an ELEVATED
    /// `sdkmanager`, which a headless worker cannot do, so this must be a Unity-compatible SDK (command-line tools
    /// older than 23.0): a job is refused, naming what to fix, when it is not.
    #[arg(long, env = "JBB_UNITY_ANDROID_SDK_DIR")]
    unity_android_sdk: Option<PathBuf>,
    /// JDK the Unity Editor builds with (Unity 6 accepts only JDK 17; default: the Hub's OpenJDK next to the Editor,
    /// else --jdk).
    #[arg(long, env = "JBB_UNITY_ANDROID_JDK_DIR")]
    unity_android_jdk: Option<PathBuf>,
    /// Shared Gradle user home / cache (default: `<data-dir>/cache/gradle`).
    #[arg(long, env = "JBB_GRADLE_HOME")]
    gradle_home: Option<PathBuf>,
    /// The pinned `bundletool-all-<version>.jar` that verifies AABs (Android builds).
    #[arg(long, env = "JBB_BUNDLETOOL_JAR")]
    bundletool_jar: Option<PathBuf>,
    /// SHA-256 the bundletool jar must have (checked before every use).
    #[arg(long, env = "JBB_BUNDLETOOL_SHA256")]
    bundletool_sha256: Option<String>,
    /// Dart package cache (`PUB_CACHE`) for Flutter Android builds (default: `<data-dir>/cache/pub`).
    #[arg(long, env = "JBB_PUB_CACHE")]
    pub_cache: Option<PathBuf>,
    /// Extra directory on PATH for Flutter/CocoaPods (e.g. /opt/homebrew/bin). Repeatable.
    #[arg(long = "tool-path")]
    tool_paths: Vec<PathBuf>,
    /// Refuse to start jobs when less than this many GiB are free (0 disables).
    #[arg(long, env = "JBB_MIN_FREE_GIB", default_value_t = 15)]
    min_free_gib: u64,
    /// Wall-clock limit for the local stages of one job. An `export-ios` job runs under the timeout its exporter
    /// declares instead (60 minutes), because a cold Unity import outlasts this default.
    #[arg(long, env = "JBB_JOB_TIMEOUT_SECS", default_value_t = 3600)]
    job_timeout_secs: u64,
    /// Cancel jobs that were created but never committed after this many hours.
    #[arg(long, env = "JBB_CREATED_TTL_HOURS", default_value_t = 24)]
    created_ttl_hours: u64,
    /// Transporter executable used for TestFlight uploads (default on macOS: /usr/bin/xcrun).
    /// Setting it (or running on macOS) enables `testflight` jobs.
    #[arg(long, env = "JBB_TRANSPORTER")]
    transporter: Option<PathBuf>,
    /// Arguments placed before `-m upload ...` (default with xcrun: `iTMSTransporter`). Repeatable.
    #[arg(long = "transporter-arg")]
    transporter_args: Vec<String>,
    /// App Store Connect API base URL (https only; http is accepted for loopback test servers).
    #[arg(long, env = "JBB_ASC_BASE_URL", default_value = jbb_testflight::DEFAULT_BASE_URL)]
    asc_base_url: String,
    /// How long one run waits for Apple to process a build before leaving the job pending.
    #[arg(long, env = "JBB_PROCESSING_TIMEOUT_MINS", default_value_t = 120)]
    processing_timeout_mins: u64,
    /// Upload time limit.
    #[arg(long, env = "JBB_UPLOAD_TIMEOUT_MINS", default_value_t = 60)]
    upload_timeout_mins: u64,
    /// First delay between Apple status polls (doubles up to the maximum, with jitter).
    #[arg(long, env = "JBB_POLL_INITIAL_SECS", default_value_t = 15)]
    poll_initial_secs: u64,
    #[arg(long, env = "JBB_POLL_MAX_SECS", default_value_t = 120)]
    poll_max_secs: u64,
    /// Name reported by GET /api/v1/worker.
    #[arg(long, default_value = "jbb-agent")]
    name: String,
}

#[derive(Clone, Copy, ValueEnum)]
enum AdapterKind {
    Mock,
    #[value(name = "native-ios")]
    NativeIos,
    /// Builds a Unity-exported Xcode project uploaded by the client (macOS only).
    Unity,
    /// Builds Flutter projects uploaded as source (macOS only).
    Flutter,
    /// Builds Kotlin Multiplatform projects with direct Xcode/Gradle integration (macOS only).
    Kmp,
    /// Builds Flutter projects for Android (AAB/APK) with the worker's keystore. Needs --flutter (or
    /// --flutter-sdk-dir), --jdk, --android-sdk and --bundletool-jar; works on Windows, macOS and Linux.
    #[value(name = "flutter-android")]
    FlutterAndroid,
    /// Builds Kotlin Multiplatform projects for Android (AAB/APK) with the worker's keystore. Needs --jdk,
    /// --android-sdk and --bundletool-jar; --jdk-dir adds the JDKs a project may pin (`17`, `21`). Works on
    /// Windows, macOS and Linux.
    #[value(name = "kmp-android")]
    KmpAndroid,
    /// Builds Unity projects for Android (AAB/APK) from a full project snapshot, with the worker's keystore. Needs
    /// the project's exact Unity Editor with Android Build Support (--unity-editors-dir), --jdk, --android-sdk
    /// and --bundletool-jar, plus a Unity-compatible SDK, JDK 17 and NDK (the Hub's, next to the Editor, or
    /// --unity-android-sdk/--unity-android-jdk/--unity-android-ndk). Works on Windows, macOS and Linux.
    #[value(name = "unity-android")]
    UnityAndroid,
    /// Exports Unity projects to Xcode projects for `export-ios` jobs (the Mac then builds them): runs the project's
    /// exact Unity Editor with iOS Build Support (--unity-editors-dir) on a project snapshot. It needs no Xcode, no
    /// Android tools and no signing material, and does not make this worker an iOS builder. The Mac executes
    /// binaries from the export, so the worker must be one the Mac's operator trusts. Works on Windows, macOS and Linux.
    #[value(name = "unity-ios-export")]
    UnityIosExport,
}

#[derive(Subcommand)]
enum TlsCommand {
    /// Show the CA fingerprint, the addresses the server certificate covers, and any address this
    /// machine has now that it does not cover.
    Status {
        /// The `--tls-san` values the agent runs with (e.g. a VPN host name), to include in the check.
        #[arg(long = "tls-san")]
        tls_sans: Vec<String>,
    },
}

#[derive(Subcommand)]
enum PairCodeCommand {
    /// Print a short single-use pairing code to type on the client (valid for 2 minutes by default).
    Create {
        /// Name of the client that will be created when the code is used.
        #[arg(long)]
        name: String,
        /// Seconds until the code expires.
        #[arg(long, default_value_t = 120)]
        ttl_seconds: u64,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Create a client token. The token is printed once and never stored.
    Create {
        #[arg(long)]
        name: String,
    },
    List,
    Revoke {
        /// Client id (see `token list`).
        id: String,
    },
}

#[derive(Subcommand)]
enum AccessCommand {
    /// Show who has access to which project.
    List,
    /// Give a client access to a project (or to every project that exists now).
    Grant {
        /// Client id (see `token list`).
        client_id: String,
        #[arg(required_unless_present = "all")]
        project_id: Option<String>,
        /// Every project, e.g. after a computer was paired again and got a new client id.
        #[arg(long, conflicts_with = "project_id")]
        all: bool,
    },
    /// Take a client's access to a project away.
    Revoke { client_id: String, project_id: String },
}

#[derive(Subcommand)]
enum SigningCommand {
    /// Add or replace a signing/distribution profile. The API key file is copied into
    /// the agent's private secrets directory (owner-only); the key is never printed.
    Add {
        /// Profile reference used by manifests (`signing.profileRef`).
        #[arg(long = "ref")]
        id: String,
        #[arg(long)]
        team_id: String,
        /// App Store Connect API key id (e.g. ABC123DEFG).
        #[arg(long)]
        key_id: String,
        /// App Store Connect issuer id (a UUID).
        #[arg(long)]
        issuer_id: String,
        /// Path to the downloaded `AuthKey_<id>.p8` file.
        #[arg(long)]
        key_file: PathBuf,
        /// `automatic` (API key) or `manual` (certificate in the keychain).
        #[arg(long, default_value = "automatic")]
        mode: String,
        /// Reference of a keychain holding the distribution certificate (manual signing).
        #[arg(long)]
        keychain_ref: Option<String>,
        /// Allowed internal beta group as `ref=App Store Connect group name` (repeatable).
        #[arg(long = "group")]
        groups: Vec<String>,
    },
    /// List profiles (identifiers only, never key material).
    List,
    /// Remove a profile and its key file.
    Remove { id: String },
    /// Check that a profile's key file is present, owner-only and a usable P-256 key.
    Check { id: String },
    /// Android upload keystores (stored only on this machine; passwords never go on the command line).
    Android {
        #[command(subcommand)]
        action: AndroidSigningCommand,
    },
}

#[derive(Subcommand)]
enum AndroidSigningCommand {
    /// Add or replace an Android keystore. The keystore is copied into the agent's private secrets
    /// directory; its passwords are protected with DPAPI on Windows (owner-only files elsewhere).
    /// Passwords are read from files or prompted for, never taken from arguments.
    Add {
        /// Keystore reference used by manifests (`signing.profileRef`).
        #[arg(long = "ref")]
        id: String,
        /// The `.jks` or `.p12` file.
        #[arg(long)]
        keystore: PathBuf,
        /// Alias of the signing key inside the keystore.
        #[arg(long)]
        alias: String,
        /// File whose first line is the store password (prompted for when absent).
        #[arg(long)]
        store_password_file: Option<PathBuf>,
        /// File whose first line is the key password (prompted for when absent; empty = store password).
        #[arg(long)]
        key_password_file: Option<PathBuf>,
        /// Path to the JDK `keytool` (default: `bin/keytool` of --jdk, then of `$JAVA_HOME`; the PATH is never searched).
        #[arg(long)]
        keytool: Option<PathBuf>,
        /// A JDK directory (JAVA_HOME) to take `keytool` from.
        #[arg(long)]
        jdk: Option<PathBuf>,
    },
    /// List stored keystores (reference, type, certificate SHA-256 only).
    List,
    /// Verify access rights, decryption, keytool and the certificate fingerprint.
    Check {
        id: String,
        #[arg(long)]
        keytool: Option<PathBuf>,
        /// A JDK directory (JAVA_HOME) to take `keytool` from.
        #[arg(long)]
        jdk: Option<PathBuf>,
    },
    /// Remove a keystore and its record.
    Remove { id: String },
}
fn default_root() -> PathBuf {
    let home = |var: &str| std::env::var_os(var).map(PathBuf::from);
    if cfg!(target_os = "macos") {
        home("HOME").map(|h| h.join("Library/Application Support/JumboxBuildBridge"))
    } else if cfg!(windows) {
        home("LOCALAPPDATA").map(|h| h.join("JumboxBuildBridge"))
    } else {
        home("XDG_DATA_HOME")
            .or_else(|| home("HOME").map(|h| h.join(".local/share")))
            .map(|h| h.join("jumbox-build-bridge"))
    }
    .unwrap_or_else(|| PathBuf::from("jbb-data"))
}

/// Registers directory-valued entries for the KMP adapter: `jdk`, `jdk@<major>`, `gradle-home`, `android-sdk`.
fn register_kmp_dirs(args: &RunArgs, root: &Path, tools: &mut std::collections::HashMap<String, PathBuf>) {
    let home = |p: PathBuf| {
        // macOS JDK bundles keep JAVA_HOME in Contents/Home.
        let mac = p.join("Contents/Home");
        if mac.join("bin").is_dir() { mac } else { p }
    };
    if let Some(p) = &args.jdk {
        tools.insert(jbb_adapter_kmp::JDK_TOOL.to_string(), home(p.clone()));
    }
    if let Some(dir) = &args.jdk_dir
        && let Ok(rd) = std::fs::read_dir(dir)
    {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.parse::<u32>().is_ok() {
                tools.insert(format!("{}{name}", jbb_adapter_kmp::JDK_PREFIX), home(entry.path()));
            }
        }
    }
    if let Some(p) = &args.android_sdk {
        tools.insert(jbb_adapter_kmp::ANDROID_SDK_TOOL.to_string(), p.clone());
    }
    let gradle = args.gradle_home.clone().unwrap_or_else(|| root.join("cache/gradle"));
    if args.adapters.iter().any(|a| matches!(a, AdapterKind::Kmp)) {
        if let Err(e) = std::fs::create_dir_all(&gradle) {
            tracing::warn!(dir = %gradle.display(), "cannot create the Gradle home: {e}");
        }
        tools.insert(jbb_adapter_kmp::GRADLE_HOME_TOOL.to_string(), gradle);
    }
}

/// Registers `java@<major>` for each JDK under `--jdk-dir` (a sub-directory named by its major version): the
/// launchers a KMP Android build runs Gradle on when the project pins a JDK.
fn register_java_versions(args: &RunArgs, tools: &mut std::collections::HashMap<String, PathBuf>) {
    let Some(dir) = &args.jdk_dir else { return };
    let exe = if cfg!(windows) { "java.exe" } else { "java" };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.parse::<u32>().is_err() {
            continue;
        }
        let home = {
            // macOS JDK bundles keep JAVA_HOME in Contents/Home.
            let mac = entry.path().join("Contents/Home");
            if mac.join("bin").is_dir() { mac } else { entry.path() }
        };
        let java = home.join("bin").join(exe);
        if java.is_file() {
            tools.insert(format!("{}{name}", jbb_adapter_android::JAVA_VERSIONED_PREFIX), java);
        } else {
            tracing::warn!(jdk = %name, "--jdk-dir: no bin/{exe} in this JDK; it is ignored");
        }
    }
}

/// The launcher of a Flutter SDK: `bin/flutter` on Unix, `bin/flutter.bat` on Windows (a path given without an
/// extension is completed; the shell script `flutter` cannot be started there). This is the one batch file the
/// worker runs; the adapters pass it only validated tokens.
fn flutter_launcher(given: &Path) -> PathBuf {
    flutter_launcher_for(given, cfg!(windows))
}

/// [`flutter_launcher`] with the OS passed in (testable on any OS).
fn flutter_launcher_for(given: &Path, windows: bool) -> PathBuf {
    if windows && given.extension().is_none() {
        let bat = given.with_extension("bat");
        if bat.is_file() {
            return bat;
        }
    }
    given.to_path_buf()
}

/// Registers the tools of the Android engine (`java`, `keytool`, `aapt2`) and returns its configuration.
/// The JDK is `--jdk` (a JAVA_HOME), the SDK is `--android-sdk`; nothing is taken from the agent's own `PATH`.
fn android_setup(
    args: &RunArgs,
    root: &Path,
    tools: &mut std::collections::HashMap<String, PathBuf>,
) -> Result<AndroidConfig> {
    let exe = |n: &str| {
        if cfg!(windows) {
            format!("{n}.exe")
        } else {
            n.to_string()
        }
    };
    let Some(jdk) = args.jdk.clone() else {
        bail!("an Android adapter needs --jdk (a JAVA_HOME directory)");
    };
    let jdk = if jdk.join("Contents/Home/bin").is_dir() {
        jdk.join("Contents/Home")
    } else {
        jdk
    };
    for tool in ["java", "keytool"] {
        let p = jdk.join("bin").join(exe(tool));
        if !p.is_file() {
            bail!("{} was not found (is --jdk a JDK, not a JRE?)", p.display());
        }
        tools.insert(tool.to_string(), p);
    }
    let Some(sdk) = args.android_sdk.clone() else {
        bail!("an Android adapter needs --android-sdk (ANDROID_HOME)");
    };
    let mut cfg = AndroidConfig::new(root).with_java_home(&jdk).with_android_home(&sdk);
    // aapt2 of the newest build-tools (reads the manifest of an APK).
    let aapt2 = std::fs::read_dir(sdk.join("build-tools"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| {
            let key: Vec<u64> = e
                .file_name()
                .to_string_lossy()
                .split('.')
                .map(|p| p.parse().unwrap_or(0))
                .collect();
            (key, e.path().join(exe("aapt2")))
        })
        .filter(|(_, p)| p.is_file())
        .max();
    if let Some((_, p)) = aapt2 {
        tools.insert(jbb_adapter_android::AAPT2_TOOL.to_string(), p);
    }
    let gradle = args.gradle_home.clone().unwrap_or_else(|| root.join("cache/gradle"));
    std::fs::create_dir_all(&gradle).with_context(|| format!("cannot create the Gradle home {}", gradle.display()))?;
    tools.insert(jbb_toolchain::GRADLE_HOME_KEY.to_string(), gradle.clone());
    cfg = cfg.with_gradle_user_home(gradle);
    if let Some(jar) = &args.bundletool_jar {
        cfg = cfg.with_bundletool(jar, args.bundletool_sha256.clone());
        // Listed for the doctor only; the engine runs it through `java`.
        tools.insert(jbb_toolchain::BUNDLETOOL_TOOL.to_string(), jar.clone());
        if let Some(sha) = &args.bundletool_sha256 {
            tools.insert(jbb_toolchain::BUNDLETOOL_SHA256_KEY.to_string(), PathBuf::from(sha));
        }
    }
    if let Some(jar) = &cfg.apksigner_jar {
        tools.insert(jbb_toolchain::APKSIGNER_TOOL.to_string(), jar.clone());
    }
    // A worker that could verify neither an AAB (bundletool) nor an APK (aapt2 + apksigner) builds nothing it may
    // publish, so it must not claim the platform.
    let aab_ok = args.bundletool_jar.as_deref().is_some_and(Path::is_file);
    let apk_ok =
        tools.contains_key(jbb_adapter_android::AAPT2_TOOL) && cfg.apksigner_jar.as_deref().is_some_and(Path::is_file);
    if !aab_ok && !apk_ok {
        bail!(
            "an Android adapter needs --bundletool-jar (to verify AABs) or an SDK with build-tools that hold aapt2 \
             and lib/apksigner.jar (to verify APKs); without either this worker cannot publish an Android build"
        );
    }
    cfg = cfg.with_extra_path_dirs(args.tool_paths.clone());
    Ok(cfg)
}

/// Registers `unity@<version>` for every Editor in the Unity Hub directory and returns the versions. An Editor is
/// used only for a project of exactly its version; a worker with no Editor refuses Unity Android jobs.
fn register_unity_editors(
    args: &RunArgs,
    tools: &mut std::collections::HashMap<String, PathBuf>,
) -> Result<Vec<String>> {
    let dir = args
        .unity_editors_dir
        .clone()
        .or_else(jbb_unity_editor::default_hub_editor_dir)
        .context("the unity-android and unity-ios-export adapters need --unity-editors-dir (the Unity Hub's Editor directory)")?;
    let found = jbb_unity_editor::discover_editors(&dir);
    if found.is_empty() {
        bail!(
            "no Unity Editor was found in {} (expected <version>/Editor/Unity.exe)",
            dir.display()
        );
    }
    let mut versions = Vec::new();
    for (version, exe) in found {
        tools.insert(format!("{}{version}", jbb_unity_editor::VERSIONED_PREFIX), exe);
        versions.push(version);
    }
    Ok(versions)
}

/// Why the Flutter SDK the operator gave cannot build for Android, or `None` when it can: `--flutter` must be an existing
/// launcher (`bin\flutter.bat` on Windows, never the shell script) and `--flutter-sdk-dir` must hold at least one
/// `<version>/bin/flutter(.bat)`. A worker that skips this would advertise Android and fail every job.
fn flutter_android_problem(flutter: Option<&Path>, sdk_dir: Option<&Path>, windows: bool) -> Option<String> {
    if flutter.is_none() && sdk_dir.is_none() {
        return Some("needs --flutter (bin\\flutter.bat on Windows) or --flutter-sdk-dir".into());
    }
    if let Some(p) = flutter {
        let launcher = flutter_launcher_for(p, windows);
        if !launcher.is_file() {
            return Some(format!("--flutter {} is not an existing file", p.display()));
        }
        let ext = launcher
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if windows && ext != "bat" && ext != "cmd" {
            return Some(format!(
                "--flutter {} is not a Windows launcher; use bin\\flutter.bat",
                p.display()
            ));
        }
    }
    if let Some(dir) = sdk_dir {
        let any = std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
            jbb_adapter_flutter::is_version(&e.file_name().to_string_lossy())
                && flutter_launcher_for(&e.path().join("bin/flutter"), windows).is_file()
        });
        if !any {
            return Some(format!(
                "--flutter-sdk-dir {} holds no <version>/bin/flutter(.bat)",
                dir.display()
            ));
        }
    }
    None
}

/// Registers `flutter`, `flutter@<version>`/ for every SDK in `--flutter-sdk-dir`, and `pod`.
fn register_flutter_tools(args: &RunArgs, tools: &mut std::collections::HashMap<String, PathBuf>) {
    if let Some(p) = &args.flutter {
        tools.insert(jbb_adapter_flutter::FLUTTER_TOOL.to_string(), flutter_launcher(p));
    }
    if let Some(p) = &args.pod {
        tools.insert(jbb_adapter_flutter::POD_TOOL.to_string(), p.clone());
    }
    let Some(dir) = &args.flutter_sdk_dir else { return };
    let Ok(rd) = std::fs::read_dir(dir) else {
        tracing::warn!(dir = %dir.display(), "cannot read --flutter-sdk-dir");
        return;
    };
    for entry in rd.flatten() {
        let version = entry.file_name().to_string_lossy().into_owned();
        let exe = flutter_launcher(&entry.path().join("bin/flutter"));
        if jbb_adapter_flutter::is_version(&version) && exe.is_file() {
            tools.insert(format!("{}{version}", jbb_adapter_flutter::VERSIONED_PREFIX), exe);
        }
    }
}

/// Opens the log file for appending; a file over 10 MiB is first moved to `<file>.1`.
fn open_log_file(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > 10 * 1024 * 1024) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(path, &old);
    }
    std::fs::OpenOptions::new().create(true).append(true).open(path)
}

fn init_logging(log_file: Option<&Path>) {
    let filter = EnvFilter::try_from_env("JBB_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let file = log_file.and_then(|p| match open_log_file(p) {
        Ok(f) => Some(f),
        Err(e) => {
            eprintln!(
                "warning: cannot open the log file {}: {e}; logging to stderr",
                p.display()
            );
            None
        }
    });
    match file {
        Some(f) => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(f))
            .init(),
        None => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init(),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.log_file.as_deref());

    // A small, fixed runtime: the agent's RSS budget is tight and compilation
    // happens in child processes, not on these threads.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .thread_name("jbb-agent")
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: cannot start async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(real_main(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// `install-task`: renders the Task Scheduler XML (and guidance on stderr). Installs nothing.
fn install_task(
    root: Option<&Path>,
    print: bool,
    output: Option<&Path>,
    listen: SocketAddr,
    binary: Option<&Path>,
    user: Option<String>,
    extra: &[String],
) -> Result<()> {
    if !cfg!(windows) {
        bail!(
            "install-task defines a Windows scheduled task and is not available on {}; on macOS use `launch-agent`",
            std::env::consts::OS
        );
    }
    if listen.ip().is_unspecified() {
        bail!(
            "--listen must be a specific LAN or VPN address (for example 192.168.1.20:7878): a Windows worker has no \
             network detection, so a wildcard address would be exposed on every network, and the agent keeps to \
             loopback when it is given one"
        );
    }
    let binary = match binary {
        Some(b) => b.to_path_buf(),
        None => std::env::current_exe().context("cannot find this executable; pass --binary")?,
    };
    let root = root.map(Path::to_path_buf).unwrap_or_else(default_root);
    let log_file = root.join("logs").join("agent.log");
    let user = user.unwrap_or_else(|| match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) if !d.is_empty() && !u.is_empty() => format!("{d}\\{u}"),
        (_, Ok(u)) => u,
        _ => String::new(),
    });
    if user.is_empty() || user.chars().any(char::is_control) {
        bail!("cannot tell which user runs the task; pass --user DOMAIN\\user");
    }
    let (binary, root, log_file) = (
        binary.to_string_lossy().into_owned(),
        root.to_string_lossy().into_owned(),
        log_file.to_string_lossy().into_owned(),
    );
    let listen = listen.to_string();
    let task = windows_task::WindowsTask {
        user: &user,
        binary: &binary,
        root: &root,
        listen: &listen,
        log_file: &log_file,
        extra_args: extra,
    };
    let shown = output.map_or("<file>".to_string(), |p| p.display().to_string());
    if let Some(path) = output {
        std::fs::write(path, task.render_utf16()).with_context(|| format!("cannot write {}", path.display()))?;
        eprintln!("Wrote {}", path.display());
    }
    if print {
        print!("{}", task.render());
    }
    eprint!("{}", windows_task::guidance(&shown, &binary, &listen));
    Ok(())
}

async fn real_main(cli: Cli) -> Result<()> {
    if let Command::InstallTask {
        print,
        output,
        listen,
        binary,
        user,
        extra,
    } = &cli.command
    {
        return install_task(
            cli.root.as_deref(),
            *print,
            output.as_deref(),
            *listen,
            binary.as_deref(),
            user.clone(),
            extra,
        );
    }
    if let Command::LaunchAgent {
        binary,
        listen,
        log_dir,
        extra,
    } = &cli.command
    {
        if !cfg!(target_os = "macos") {
            bail!(
                "launch-agent writes a macOS LaunchAgent and is not available on {}{}",
                std::env::consts::OS,
                if cfg!(windows) { "; use `install-task`" } else { "" }
            );
        }
        let root = cli
            .root
            .clone()
            .unwrap_or_else(|| PathBuf::from("~/Library/Application Support/JumboxBuildBridge"));
        let root = root.to_string_lossy().into_owned();
        print!(
            "{}",
            launchagent::LaunchAgent {
                binary,
                root: &root,
                listen,
                extra_args: extra,
                log_dir,
            }
            .render()
        );
        return Ok(());
    }
    let root_path = cli.root.unwrap_or_else(default_root);
    let root = ManagedRoot::init(&root_path)
        .await
        .with_context(|| format!("cannot initialise data root {}", root_path.display()))?;
    root.sweep_stale_workspaces(jbb_orchestrator::STALE_MIN_AGE).await;
    if let Command::Mode { action } = cli.command {
        return mode::command(action, root.path());
    }
    if let Command::Tls {
        action: TlsCommand::Status { tls_sans },
    } = cli.command
    {
        return tls_status(&root, &tls_sans);
    }
    let db = Db::open(&root.db_path()).await.context("cannot open database")?;
    match cli.command {
        Command::LaunchAgent { .. } | Command::InstallTask { .. } => Ok(()),
        Command::Mode { .. } | Command::Tls { .. } => Ok(()),
        Command::Run(args) => run(*args, root, db).await,
        Command::PairCode { action } => {
            let result = pair_code_command(action, &root, &db).await;
            db.close().await;
            result
        }
        Command::Token { action } => {
            let result = token_command(action, &db).await;
            db.close().await;
            result
        }
        Command::Access { action } => {
            let result = access_command(action, &db).await;
            db.close().await;
            result
        }
        Command::Signing { action } => {
            let result = signing_command(action, &root, &db).await;
            db.close().await;
            result
        }
    }
}

fn valid_client_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
        bail!("--name must be 1-64 printable characters");
    }
    Ok(name)
}

async fn pair_code_command(action: PairCodeCommand, root: &ManagedRoot, db: &Db) -> Result<()> {
    match action {
        PairCodeCommand::Create { name, ttl_seconds } => {
            let name = valid_client_name(&name)?;
            let fingerprint = jbb_server::TlsMaterial::ca_fingerprint(&root.path().join("tls"))
                .context("cannot prepare TLS material")?;
            let pc = db.create_pairing_code(name, ttl_seconds.clamp(30, 24 * 3600)).await?;
            eprintln!(
                "Pairing code for client `{}` (single use, valid for {} seconds, until {}):",
                pc.name,
                ttl_seconds.clamp(30, 24 * 3600),
                pc.expires_at
            );
            eprintln!();
            eprintln!("    {}", pc.code);
            eprintln!();
            eprintln!(
                "Type it on the other computer: desktop app -> Pairing, or `jbb worker pair --code {}`.",
                pc.code
            );
            eprintln!("(Manual method only: CA fingerprint {fingerprint})");
            println!("{}", pc.code);
        }
    }
    Ok(())
}

async fn token_command(action: TokenCommand, db: &Db) -> Result<()> {
    match action {
        TokenCommand::Create { name } => {
            let name = valid_client_name(&name)?;
            let (client, token) = db.create_client(name).await?;
            eprintln!(
                "Created client {} ({}). Store this token now; it cannot be shown again.",
                client.id, client.name
            );
            println!("{token}");
        }
        TokenCommand::List => {
            for c in db.list_clients().await? {
                let status = c
                    .revoked_at
                    .as_deref()
                    .map_or("active".to_string(), |t| format!("revoked {t}"));
                println!("{}  {:<24}  created {}  {status}", c.id, c.name, c.created_at);
            }
        }
        TokenCommand::Revoke { id } => {
            let id: ClientId = id.parse().context("invalid client id")?;
            if db.revoke_client(id).await? {
                eprintln!("Revoked client {id}");
            } else {
                bail!("client {id} not found or already revoked");
            }
        }
    }
    Ok(())
}

async fn access_command(action: AccessCommand, db: &Db) -> Result<()> {
    let parse = |id: &str| id.parse::<ClientId>().context("invalid client id");
    match action {
        AccessCommand::List => {
            let clients = db.list_clients().await?;
            let access = db.list_access().await?;
            for project in db.list_projects().await? {
                let members: Vec<_> = access.iter().filter(|a| a.project_id == project.id).collect();
                let uses = format!("profile {}, bundle {}", project.profile_ref, project.bundle_id);
                if members.is_empty() {
                    println!(
                        "{}  (no members: the next client to register it claims it)  {uses}",
                        project.id
                    );
                }
                for a in members {
                    let client = clients.iter().find(|c| c.id == a.client_id);
                    let name = client.map_or("?", |c| c.name.as_str());
                    let revoked = if client.is_some_and(|c| c.revoked_at.is_some()) {
                        "  (token revoked)"
                    } else {
                        ""
                    };
                    println!(
                        "{}  {}  {name}  granted {}{revoked}  {uses}",
                        project.id, a.client_id, a.granted_at
                    );
                }
            }
        }
        AccessCommand::Grant {
            client_id,
            project_id,
            all: _,
        } => {
            let client = parse(&client_id)?;
            match project_id {
                Some(project) => {
                    if db.grant_access(client, &project).await? {
                        eprintln!("Granted {client} access to {project}");
                    } else {
                        eprintln!("{client} already has access to {project}");
                    }
                }
                // clap guarantees `--all` here.
                None => {
                    let added = db.grant_all_access(client).await?;
                    eprintln!("Granted {client} access to {added} more project(s)");
                }
            }
        }
        AccessCommand::Revoke { client_id, project_id } => {
            let client = parse(&client_id)?;
            if !db.revoke_access(client, &project_id).await? {
                bail!("{client} has no access to {project_id}");
            }
            eprintln!("Revoked {client} from {project_id}");
            if !db.list_access().await?.iter().any(|a| a.project_id == project_id) {
                eprintln!("warning: {project_id} has no members left; the next client to register it claims it");
            }
        }
    }
    Ok(())
}

fn slug_ok(s: &str) -> bool {
    jbb_signing::validate_ref(s).is_ok()
}

/// First line of a secret file (trailing CR/LF removed, nothing else trimmed).
fn read_secret_file(path: &Path) -> Result<String> {
    let meta = std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
    if meta.len() > 4096 {
        bail!("{} is too large to be a password file", path.display());
    }
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(text.lines().next().unwrap_or("").to_string())
}

/// The JDK `keytool` that signing commands run: `--keytool`, or `bin/keytool` of `--jdk` or of `JAVA_HOME`. Never a
/// search through `PATH` and never a bare name (which the OS could resolve in the current directory): the
/// keystore passwords are handed to this program.
fn resolve_keytool(given: Option<PathBuf>, jdk: Option<PathBuf>) -> Result<PathBuf> {
    resolve_keytool_from(given, jdk, std::env::var_os("JAVA_HOME").map(PathBuf::from))
}

fn resolve_keytool_from(given: Option<PathBuf>, jdk: Option<PathBuf>, java_home: Option<PathBuf>) -> Result<PathBuf> {
    let exe = if cfg!(windows) { "keytool.exe" } else { "keytool" };
    if let Some(p) = given {
        if p.parent().is_none_or(|d| d.as_os_str().is_empty()) {
            bail!(
                "--keytool must be a path to the file (for example <JDK>/bin/{exe}), not a bare name that would be searched for"
            );
        }
        if !p.is_file() {
            bail!("--keytool {} is not a file", p.display());
        }
        return std::fs::canonicalize(&p).with_context(|| format!("cannot resolve {}", p.display()));
    }
    for (origin, home) in [("--jdk", jdk), ("JAVA_HOME", java_home)] {
        let Some(home) = home else { continue };
        let home = if home.join("Contents/Home/bin").is_dir() {
            home.join("Contents/Home")
        } else {
            home
        };
        let p = home.join("bin").join(exe);
        if home.is_absolute() && p.is_file() {
            return Ok(p);
        }
        bail!(
            "no keytool at {} (from {origin}); point --keytool or --jdk at a JDK (an absolute directory)",
            p.display()
        );
    }
    bail!(
        "keytool not found: pass --keytool <JDK>/bin/{exe} or --jdk <JDK directory>, or set JAVA_HOME (the PATH is not searched)"
    )
}

fn print_android_info(i: &jbb_signing::android::AndroidKeystoreInfo) {
    println!(
        "{:<20} {:<5} certificate SHA-256 {}",
        i.reference, i.store_type, i.cert_sha256
    );
}

fn android_signing_command(action: AndroidSigningCommand, root: &ManagedRoot) -> Result<()> {
    let store = jbb_signing::android::AndroidKeystoreStore::new(root.path());
    match action {
        AndroidSigningCommand::Add {
            id,
            keystore,
            alias,
            store_password_file,
            key_password_file,
            keytool,
            jdk,
        } => {
            if !slug_ok(&id) {
                bail!("--ref must be 1-64 characters of [A-Za-z0-9._-]");
            }
            let meta = std::fs::metadata(&keystore).with_context(|| format!("cannot read {}", keystore.display()))?;
            if meta.len() > 2 * 1024 * 1024 {
                bail!("{} is too large to be a keystore", keystore.display());
            }
            let bytes = std::fs::read(&keystore).with_context(|| format!("cannot read {}", keystore.display()))?;
            let store_pw = match store_password_file {
                Some(f) => read_secret_file(&f)?,
                None => rpassword::prompt_password("Keystore password: ").context("cannot read the password")?,
            };
            let key_pw = match key_password_file {
                Some(f) => Some(read_secret_file(&f)?),
                None => {
                    let v = rpassword::prompt_password("Key password (Enter = same as the keystore password): ")
                        .context("cannot read the password")?;
                    (!v.is_empty()).then_some(v)
                }
            };
            let info = store
                .add(
                    &id,
                    &bytes,
                    &alias,
                    &store_pw,
                    key_pw.as_deref(),
                    &resolve_keytool(keytool, jdk)?,
                )
                .map_err(|e| anyhow::anyhow!("cannot store the keystore: {e}"))?;
            print_android_info(&info);
            eprintln!(
                "Keystore `{id}` saved in the agent's private store; you may delete your copy and the password files."
            );
        }
        AndroidSigningCommand::List => {
            for s in store.list()? {
                let note = if s.keystore_present { "" } else { "  KEYSTORE MISSING" };
                println!(
                    "{:<20} {:<5} certificate SHA-256 {}{note}",
                    s.info.reference, s.info.store_type, s.info.cert_sha256
                );
            }
        }
        AndroidSigningCommand::Check { id, keytool, jdk } => {
            let info = store
                .check(&id, &resolve_keytool(keytool, jdk)?)
                .map_err(|e| anyhow::anyhow!("keystore `{id}` failed the check: {e}"))?;
            print_android_info(&info);
            eprintln!("Keystore `{id}` OK: owner-only, passwords readable, keytool opens it, fingerprint unchanged");
        }
        AndroidSigningCommand::Remove { id } => {
            if !store.remove(&id)? {
                bail!("keystore `{id}` not found");
            }
            eprintln!("Removed keystore `{id}`");
        }
    }
    Ok(())
}

async fn signing_command(action: SigningCommand, root: &ManagedRoot, db: &Db) -> Result<()> {
    let store = jbb_signing::SecretStore::new(root.path());
    match action {
        SigningCommand::Android { action } => return android_signing_command(action, root),
        SigningCommand::Add {
            id,
            team_id,
            key_id,
            issuer_id,
            key_file,
            mode,
            keychain_ref,
            groups,
        } => {
            if !slug_ok(&id) {
                bail!("--ref must be 1-64 characters of [A-Za-z0-9._-]");
            }
            if !jbb_testflight::transporter::safe_identifier(&key_id)
                || !jbb_testflight::transporter::safe_identifier(&issuer_id)
            {
                bail!("--key-id and --issuer-id may only contain letters, digits, '-' and '_'");
            }
            if !jbb_testflight::transporter::safe_identifier(&team_id) {
                bail!("--team-id may only contain letters, digits, '-' and '_'");
            }
            if !matches!(mode.as_str(), "automatic" | "manual") {
                bail!("--mode must be `automatic` or `manual`");
            }
            let meta = std::fs::metadata(&key_file).with_context(|| format!("cannot read {}", key_file.display()))?;
            if meta.len() > 16 * 1024 {
                bail!("{} is too large to be an API key", key_file.display());
            }
            let pem =
                std::fs::read_to_string(&key_file).with_context(|| format!("cannot read {}", key_file.display()))?;
            let mut beta_groups = std::collections::BTreeMap::new();
            for g in groups {
                let (r, name) = g.split_once('=').context("--group must look like ref=Group Name")?;
                if !slug_ok(r) || name.trim().is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
                    bail!("invalid --group `{g}`");
                }
                beta_groups.insert(r.to_string(), name.trim().to_string());
            }
            store.put_key(&id, &pem).context("cannot store the API key")?;
            // The JWT signer must accept it, otherwise uploads would fail later.
            jbb_testflight::jwt::JwtSigner::new(&pem, &key_id, &issuer_id).context("API key rejected")?;
            let now = jbb_core::time_util::now_rfc3339();
            db.upsert_signing_profile(&jbb_database::SigningProfile {
                id: id.clone(),
                team_id,
                signing_mode: mode,
                keychain_ref,
                api_key_id: key_id,
                issuer_id,
                api_key_ref: id.clone(),
                beta_groups,
                created_at: now.clone(),
                updated_at: now,
            })
            .await?;
            eprintln!(
                "Signing profile `{id}` saved. The key file in {} is stored with owner-only permissions on Unix and macOS (on Windows it relies on the folder ACL); you may delete your copy.",
                root.path().join("secrets").display()
            );
        }
        SigningCommand::List => {
            for p in db.list_signing_profiles().await? {
                let key = if store.exists(&p.api_key_ref) {
                    "key present"
                } else {
                    "KEY MISSING"
                };
                let groups: Vec<String> = p.beta_groups.iter().map(|(r, n)| format!("{r}={n}")).collect();
                println!(
                    "{:<20} team {}  {}  key {} issuer {}  {key}  groups [{}]",
                    p.id,
                    p.team_id,
                    p.signing_mode,
                    p.api_key_id,
                    p.issuer_id,
                    groups.join(", ")
                );
            }
        }
        SigningCommand::Remove { id } => {
            let removed = db.delete_signing_profile(&id).await?;
            let _ = store.remove(&id);
            if !removed {
                bail!("profile `{id}` not found");
            }
            eprintln!("Removed signing profile `{id}`");
        }
        SigningCommand::Check { id } => {
            let p = db.get_signing_profile(&id).await.context("profile not found")?;
            store.check_permissions(&p.api_key_ref)?;
            let pem = store.read_key(&p.api_key_ref)?;
            jbb_testflight::jwt::JwtSigner::new(&pem, &p.api_key_id, &p.issuer_id).context("key is not usable")?;
            eprintln!("Profile `{id}` OK: key present, owner-only, usable for signing tokens");
        }
    }
    Ok(())
}

/// Installs TestFlight distribution when a Transporter tool is available.
fn install_distribution(
    args: &RunArgs,
    cfg: &mut OrchestratorConfig,
    root: &ManagedRoot,
    db: &Db,
) -> Result<Option<Arc<dyn jbb_orchestrator::Distributor>>> {
    // `iTMSTransporter` no longer ships with Xcode: Apple's current tool is the Transporter app
    // (Mac App Store). Prefer it; `xcrun iTMSTransporter` is only a fallback for older setups.
    let transporter_app = Path::new(TRANSPORTER_APP);
    let app_installed = cfg!(target_os = "macos") && transporter_app.is_file();
    let default_tool = if app_installed {
        Some(transporter_app.to_path_buf())
    } else {
        cfg!(target_os = "macos").then(|| PathBuf::from("/usr/bin/xcrun"))
    };
    let using_xcrun_default = args.transporter.is_none() && !app_installed;
    if cfg!(target_os = "macos") && args.transporter.is_none() {
        if app_installed {
            tracing::info!(
                tool = TRANSPORTER_APP,
                "using the Transporter app for TestFlight uploads"
            );
        } else {
            tracing::warn!(
                "Transporter app not found; install it from the Mac App Store \
                 (https://apps.apple.com/app/transporter/id1450874784) and restart the agent, or TestFlight uploads will fail"
            );
        }
    }
    let Some(tool) = args.transporter.clone().or(default_tool) else {
        return Ok(None);
    };
    let mut prefix = args.transporter_args.clone();
    if using_xcrun_default && prefix.is_empty() {
        prefix.push("iTMSTransporter".to_string());
    }
    let url = args.asc_base_url.trim_end_matches('/').to_string();
    let https = url.starts_with("https://");
    let loopback_http = ["http://127.0.0.1", "http://localhost", "http://[::1]"]
        .iter()
        .any(|p| {
            url.strip_prefix(p)
                .is_some_and(|r| r.is_empty() || r.starts_with(':') || r.starts_with('/'))
        });
    if !https && !loopback_http {
        bail!("--asc-base-url must use https (plain http is only accepted for loopback test servers)");
    }
    cfg.tools.insert(jbb_testflight::TRANSPORTER_TOOL.to_string(), tool);
    let uploader = jbb_testflight::TransporterUploader::new(
        Arc::new(cfg.tools.clone()),
        prefix,
        root.path().join("deploy"),
        Duration::from_secs(args.upload_timeout_mins.max(1) * 60),
        cfg.kill_grace,
    );
    let deploy_cfg = jbb_testflight::DeployConfig {
        poll: jbb_testflight::BackoffPolicy {
            initial: Duration::from_secs(args.poll_initial_secs),
            max: Duration::from_secs(args.poll_max_secs.max(args.poll_initial_secs)),
            ..jbb_testflight::BackoffPolicy::default()
        },
        processing_timeout: Duration::from_secs(args.processing_timeout_mins.max(1) * 60),
        ..jbb_testflight::DeployConfig::default()
    };
    Ok(Some(Arc::new(jbb_testflight::TestflightDistributor::new(
        db.clone(),
        jbb_signing::SecretStore::new(root.path()),
        Arc::new(jbb_testflight::HttpAscFactory { base_url: url }),
        Arc::new(uploader),
        deploy_cfg,
    ))))
}
async fn run(args: RunArgs, root: ManagedRoot, db: Db) -> Result<()> {
    if args.no_tls && !args.listen.ip().is_loopback() {
        if !args.insecure_allow_remote {
            bail!(
                "refusing to serve plain HTTP on {}: drop --no-tls to use TLS, or pass --insecure-allow-remote on a trusted private network",
                args.listen
            );
        }
        tracing::warn!(listen = %args.listen, "serving plain HTTP on a non-loopback address; tokens are sent unencrypted");
    }

    if args.listen.ip().is_unspecified() && !jbb_netmode::detection_supported() {
        tracing::warn!(
            listen = %args.listen,
            "--listen is a wildcard and this OS has no network detection: the API is reachable on EVERY network this \
             machine joins (including public ones) and is closed only by `mode set travel`. Prefer a specific LAN or \
             VPN address, and a firewall rule limited to the Mac"
        );
    }

    let mut adapters = AdapterRegistry::new();
    let mut android_tools = std::collections::HashMap::new();
    for kind in &args.adapters {
        match kind {
            AdapterKind::Mock => {
                for name in &args.mock_platforms {
                    let platform: Platform = name
                        .parse()
                        .map_err(|e: String| anyhow::anyhow!("--mock-platforms: {e}"))?;
                    for framework in Framework::ALL {
                        adapters.register(framework, platform, Arc::new(MockAdapter));
                    }
                }
                tracing::warn!("mock adapter enabled: builds produce fake artifacts");
            }
            AdapterKind::FlutterAndroid => {
                if let Some(why) =
                    flutter_android_problem(args.flutter.as_deref(), args.flutter_sdk_dir.as_deref(), cfg!(windows))
                {
                    bail!(
                        "the flutter-android adapter is not registered (this worker would advertise Android for Flutter and fail every job): {why}"
                    );
                }
                let mut tools = std::collections::HashMap::new();
                let cfg = android_setup(&args, root.path(), &mut tools)?;
                android_tools.extend(tools);
                let pub_cache = args.pub_cache.clone().unwrap_or_else(|| root.path().join("cache/pub"));
                adapters.register(
                    Framework::Flutter,
                    Platform::Android,
                    Arc::new(
                        FlutterAndroidAdapter::new(AndroidEngine::new(cfg))
                            .with_path_dirs(args.tool_paths.clone())
                            .with_pub_cache(pub_cache),
                    ),
                );
            }
            AdapterKind::KmpAndroid => {
                let mut tools = std::collections::HashMap::new();
                let cfg = android_setup(&args, root.path(), &mut tools)?;
                register_java_versions(&args, &mut tools);
                android_tools.extend(tools);
                adapters.register(
                    Framework::Kmp,
                    Platform::Android,
                    Arc::new(KmpAndroidAdapter::new(AndroidEngine::new(cfg))),
                );
            }
            AdapterKind::UnityAndroid => {
                let mut tools = std::collections::HashMap::new();
                let cfg = android_setup(&args, root.path(), &mut tools)?;
                let editors = register_unity_editors(&args, &mut tools)?;
                tracing::info!(editors = ?editors, "Unity Editors available for Android builds");
                android_tools.extend(tools);
                for (key, dir) in [
                    (jbb_toolchain::UNITY_ANDROID_SDK_KEY, &args.unity_android_sdk),
                    (jbb_toolchain::UNITY_ANDROID_JDK_KEY, &args.unity_android_jdk),
                    (jbb_toolchain::UNITY_ANDROID_NDK_KEY, &args.android_ndk),
                ] {
                    if let Some(dir) = dir {
                        android_tools.insert(key.to_string(), dir.clone());
                    }
                }
                let mut adapter = UnityAndroidAdapter::new(AndroidEngine::new(cfg));
                if let Some(ndk) = &args.android_ndk {
                    adapter = adapter.with_ndk(ndk);
                }
                if let Some(sdk) = &args.unity_android_sdk {
                    adapter = adapter.with_unity_sdk(sdk);
                }
                if let Some(jdk) = &args.unity_android_jdk {
                    adapter = adapter.with_unity_jdk(jdk);
                }
                adapters.register(Framework::Unity, Platform::Android, Arc::new(adapter));
            }
            AdapterKind::UnityIosExport => {
                let mut tools = std::collections::HashMap::new();
                let editors = register_unity_editors(&args, &mut tools)?;
                tracing::info!(editors = ?editors, "Unity Editors available for iOS exports");
                android_tools.extend(tools);
                // A separate role: this worker exports Xcode projects, it does not advertise iOS or distribute.
                adapters.register_exporter(
                    Framework::Unity,
                    Platform::Ios,
                    Arc::new(UnityIosExportAdapter::new(root.path().join("cache").join("unity"))),
                );
            }
            AdapterKind::NativeIos | AdapterKind::Unity | AdapterKind::Flutter | AdapterKind::Kmp => {
                let auth = ProfileSigningAuth {
                    db: db.clone(),
                    store: jbb_signing::SecretStore::new(root.path()),
                };
                let engine = NativeIosAdapter::new().with_signing_auth(Arc::new(auth));
                if matches!(kind, AdapterKind::Unity) {
                    adapters.register(Framework::Unity, Platform::Ios, Arc::new(UnityAdapter::new(engine)));
                } else if matches!(kind, AdapterKind::Kmp) {
                    adapters.register(
                        Framework::Kmp,
                        Platform::Ios,
                        Arc::new(KmpAdapter::new(engine).with_path_dirs(args.tool_paths.clone())),
                    );
                } else if matches!(kind, AdapterKind::Flutter) {
                    let mut dirs = args.tool_paths.clone();
                    dirs.extend(args.pod.as_ref().and_then(|p| p.parent()).map(Path::to_path_buf));
                    adapters.register(
                        Framework::Flutter,
                        Platform::Ios,
                        Arc::new(FlutterAdapter::new(engine).with_path_dirs(dirs)),
                    );
                } else {
                    adapters.register(Framework::NativeIos, Platform::Ios, Arc::new(engine));
                }
            }
        }
    }
    if args.adapters.is_empty() {
        tracing::warn!("no build adapters registered; jobs will be rejected until adapters are enabled");
    }

    let mut cfg = OrchestratorConfig {
        min_free_bytes: args.min_free_gib.saturating_mul(1024 * 1024 * 1024),
        job_timeout: Duration::from_secs(args.job_timeout_secs.max(1)),
        created_ttl: Duration::from_secs(args.created_ttl_hours.max(1) * 3600),
        failed_snapshot_ttl: Duration::from_secs(args.failed_workspace_ttl_hours.saturating_mul(3600)),
        ..OrchestratorConfig::default()
    };
    let default_tool = |name: &str| cfg!(target_os = "macos").then(|| PathBuf::from("/usr/bin").join(name));
    for (key, given) in [("xcodebuild", &args.xcodebuild), ("xcode-select", &args.xcode_select)] {
        if let Some(path) = given.clone().or_else(|| default_tool(key)) {
            cfg.tools.insert(key.to_string(), path);
        }
    }
    register_flutter_tools(&args, &mut cfg.tools);
    cfg.tools.extend(android_tools);
    register_kmp_dirs(&args, root.path(), &mut cfg.tools);
    if let Some(p) = default_tool("security") {
        cfg.tools.insert("security".to_string(), p);
    }
    // TestFlight is an iOS concern: an Android-only worker (even on a Mac) has no Apple signing
    // profiles to check and must not fail its doctor because of them.
    let distributor = if adapters.platforms().contains(&Platform::Ios) {
        install_distribution(&args, &mut cfg, &root, &db)?
    } else {
        None
    };
    let orchestrator = Orchestrator::new(db.clone(), adapters, root.clone(), cfg, Redactor::default());
    orchestrator.set_secret_source(Arc::new(jbb_orchestrator::AndroidKeystoreSecrets::new(root.path())));
    match distributor {
        Some(d) => {
            orchestrator.set_distributor(d);
            tracing::info!("TestFlight distribution enabled");
        }
        None => tracing::info!("TestFlight distribution disabled (no Transporter tool configured)"),
    }
    let copies = jbb_orchestrator::sweep_orphan_keystore_copies();
    if copies > 0 {
        tracing::warn!(files = copies, "removed keystore copies left behind by an earlier run");
    }
    let swept = orchestrator.sweep_incoming().await;
    if swept > 0 {
        tracing::info!(files = swept, "removed stale uploads");
    }

    let (mut tls, mut tls_names) = if args.no_tls {
        (None, Vec::new())
    } else {
        let (material, names) = load_tls(&root, &args.tls_sans)?;
        (Some(material), names)
    };

    let mode_dir = root.path().to_path_buf();
    let initial = mode::evaluate_async(mode_dir.clone(), args.listen.ip()).await;
    let bind_addr = addr_for(initial.effective, args.listen);
    let listener = match tokio::net::TcpListener::bind(bind_addr).await {
        Ok(l) => l,
        Err(err) if mode::listen_address_unassigned(bind_addr.ip(), &jbb_discovery::local_ipv4s()) => {
            return Err(err).with_context(|| mode::address_unavailable_message(bind_addr));
        }
        Err(err) => return Err(err).with_context(|| format!("cannot bind {bind_addr}")),
    };
    tracing::info!(
        listen = %listener.local_addr()?,
        mode = %initial.effective,
        reason = %initial.reason,
        tls = tls.is_some(),
        root = %root.path().display(),
        "jbb-agent ready"
    );
    if let Some(t) = &tls {
        tracing::info!(fingerprint = %t.ca_fingerprint, "CA fingerprint (clients verify this when pairing)");
    }

    let shutdown = CancellationToken::new();
    let storage = jbb_storage::Storage::new(
        db.clone(),
        root.path(),
        jbb_storage::StorageConfig {
            backup_dir: args.backup_dir.clone(),
            failed_workspace_ttl: Duration::from_secs(args.failed_workspace_ttl_hours.saturating_mul(3600)),
            keep_archives: args.keep_archives,
            keep_xcode_projects: args.keep_xcode_projects,
            xcode_project_ttl: Duration::from_secs(args.xcode_project_ttl_days.saturating_mul(24 * 3600)),
            ..jbb_storage::StorageConfig::default()
        },
    );
    if args.backup_dir.is_some() && args.backup_interval_mins > 0 {
        let (storage, token) = (storage.clone(), shutdown.clone());
        let every = Duration::from_secs(args.backup_interval_mins.saturating_mul(60));
        tokio::spawn(async move {
            loop {
                let r = storage.backup().await;
                match (&r.unavailable, r.failed.len()) {
                    (Some(why), _) => tracing::warn!("backup skipped: {why}"),
                    (None, 0) => tracing::debug!(copied = r.copied, "backup finished"),
                    (None, n) => tracing::warn!(copied = r.copied, failed = n, "backup finished with failures"),
                }
                tokio::select! {
                    () = tokio::time::sleep(every) => {}
                    () = token.cancelled() => break,
                }
            }
        });
    }
    let orch_task = {
        let orch = orchestrator.clone();
        tokio::spawn(async move { orch.run().await })
    };
    let mut state = AppState::new(orchestrator.clone(), args.name.as_str())
        .with_max_snapshot_bytes(args.max_snapshot_gib.max(1).saturating_mul(1024 * 1024 * 1024))
        .with_storage(storage);
    if let Some(material) = &tls {
        state = state.with_tls(material);
    }
    state.set_network_mode(&initial.label());
    let announce_name = machine_name().unwrap_or_else(|| args.name.clone());

    // The network mode decides where the API listens: the configured address at home, loopback only
    // when travelling (and nothing is announced). The watcher re-checks the network every few
    // seconds; on a change the listener is replaced, running jobs are not touched.
    let (mode_tx, mode_rx) = tokio::sync::watch::channel(initial.clone());
    tokio::spawn(mode::watch_network(
        mode_dir,
        args.listen.ip(),
        mode_tx,
        shutdown.clone(),
    ));
    let mut serving = Some(start_serving(
        listener,
        initial.effective,
        tls.as_ref(),
        &state,
        &shutdown,
        &announce_name,
    )?);
    let mut applied = initial.effective;
    let mut mode_rx = mode_rx;
    let mut watcher_ok = true;
    // The certificate must cover the addresses clients use. IPs change (DHCP at home, a VPN that comes
    // up later), so at home the names are re-checked and the listener restarted with a renewed leaf.
    let mut names_tick = tokio::time::interval(Duration::from_secs(15));
    names_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    names_tick.tick().await;
    let mut bind_log = mode::Throttle::new(Duration::from_secs(60));
    let signal = wait_for_signal(args.ignore_console_close);
    tokio::pin!(signal);
    loop {
        let retry = serving.is_none();
        let mut renew = false;
        tokio::select! {
            () = &mut signal => break,
            _ = names_tick.tick(), if tls.is_some() && applied == jbb_netmode::Effective::Home => {
                renew = desired_tls_names(&args.tls_sans) != tls_names;
            }
            changed = mode_rx.changed(), if watcher_ok => {
                if changed.is_err() {
                    tracing::error!("the network watcher stopped; falling back to travel mode");
                    watcher_ok = false;
                }
            }
            () = tokio::time::sleep(Duration::from_secs(5)), if retry => {}
            res = serving_finished(&mut serving) => {
                tracing::error!(result = ?res, "the API server stopped unexpectedly; restarting it");
                serving = None;
            }
        }
        let want = if watcher_ok {
            mode_rx.borrow().clone()
        } else {
            mode::Eval {
                effective: jbb_netmode::Effective::Travel,
                reason: "the network watcher stopped; fail-closed".into(),
                uncertain: false,
                modeless: false,
            }
        };
        if serving.is_some() && want.effective == applied && !renew {
            // The listener stays; only the reported label can differ (a forced mode replacing "none").
            state.set_network_mode(&want.label());
            continue;
        }
        if let Some(old) = serving.take() {
            if renew {
                tracing::info!(
                    "the machine's addresses changed; renewing the TLS certificate and restarting the listener"
                );
            } else {
                tracing::info!(from = %applied, to = %want.effective, reason = %want.reason, "network mode changed");
            }
            stop_serving(old).await;
        }
        if tls.is_some() {
            // Cheap when nothing changed; issues a new leaf under the same CA when the names did.
            match load_tls(&root, &args.tls_sans) {
                Ok((material, names)) => {
                    tls = Some(material);
                    tls_names = names;
                }
                Err(err) => tracing::warn!(%err, "could not refresh the TLS certificate; keeping the current one"),
            }
        }
        let addr = addr_for(want.effective, args.listen);
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => match start_serving(l, want.effective, tls.as_ref(), &state, &shutdown, &announce_name) {
                Ok(s) => {
                    bind_log.reset();
                    serving = Some(s);
                    applied = want.effective;
                    state.set_network_mode(&want.label());
                    tracing::info!(listen = %addr, mode = %want.effective, "API listener ready");
                }
                Err(err) => tracing::error!(%err, "cannot start the API server; retrying"),
            },
            Err(err) => {
                // A fixed address that no interface carries any more (DHCP, VPN) can never bind: say so
                // once a minute, report it in `network_mode`, and keep retrying the same address only.
                let gone = mode::listen_address_unassigned(addr.ip(), &jbb_discovery::local_ipv4s());
                if gone {
                    state.set_network_mode(mode::ADDRESS_UNAVAILABLE);
                }
                if bind_log.allow(std::time::Instant::now()) {
                    if gone {
                        tracing::error!(%err, listen = %addr, "{}", mode::address_unavailable_message(addr));
                    } else {
                        tracing::error!(%err, listen = %addr, "cannot bind the API address; retrying");
                    }
                }
            }
        }
    }
    tracing::info!("shutdown requested");
    shutdown.cancel();
    orchestrator.shutdown();

    let drain = async {
        if let Some(s) = serving.take() {
            stop_serving(s).await;
        }
        let _ = orch_task.await;
    };
    if tokio::time::timeout(Duration::from_secs(30), drain).await.is_err() {
        tracing::warn!("timed out waiting for shutdown; exiting anyway");
    }
    db.close().await;
    Ok(())
}

/// The machine's name (env first, then `hostname`), lower-cased; `None` when unknown.
fn machine_name() -> Option<String> {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| {
            let out = std::process::Command::new("hostname").output().ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        })
        .map(|h| h.trim().trim_end_matches(".local").to_ascii_lowercase())
        .filter(|h| !h.is_empty())
}

/// TLS material covering localhost, the machine name and any `--tls-san` values.
/// The names the server certificate should cover: the explicit `--tls-san` values, every local IPv4
/// (clients reach the worker by the address discovery or a VPN gave them) and the machine name.
/// Sorted and de-duplicated, so two calls with the same machine state compare equal.
fn tls_names(extra: &[String], ips: &[std::net::Ipv4Addr], host: Option<&str>) -> Vec<String> {
    let mut names: Vec<String> = extra.to_vec();
    names.extend(ips.iter().map(ToString::to_string));
    if let Some(h) = host {
        names.push(h.to_string());
        names.push(format!("{h}.local"));
    }
    names.sort();
    names.dedup();
    names
}

fn tls_status(root: &ManagedRoot, extra: &[String]) -> Result<()> {
    let dir = root.path().join("tls");
    let Some(info) = jbb_server::TlsMaterial::describe(&dir) else {
        println!("no server certificate has been issued yet; start the agent once (`jbb-agent run`)");
        return Ok(());
    };
    println!(
        "CA fingerprint: {}",
        jbb_server::TlsMaterial::ca_fingerprint(&dir).context("cannot read the CA")?
    );
    println!("covers:         {}", info.sans.join(", "));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    println!("expires in:     {} days", (info.expires_unix - now) / 86_400);
    let missing: Vec<String> = desired_tls_names(extra)
        .into_iter()
        .filter(|n| !info.sans.contains(n))
        .collect();
    if missing.is_empty() {
        println!("status:         covers every address and name this machine has now");
    } else {
        println!("status:         NOT covered: {}", missing.join(", "));
        println!("                a client using one of these gets a certificate error. A running agent at home");
        println!("                renews the certificate within ~15 s; otherwise restart it. Names of a VPN host");
        println!("                (e.g. a MagicDNS name) need `--tls-san <name>` on `jbb-agent run`.");
    }
    Ok(())
}

/// `tls_names` for this machine right now.
fn desired_tls_names(extra: &[String]) -> Vec<String> {
    tls_names(extra, &jbb_discovery::local_ipv4s(), machine_name().as_deref())
}

/// TLS material covering localhost and `desired_tls_names`. Returns the names it was asked to cover
/// (also when it had to fall back), so callers can tell later whether the machine's addresses moved.
fn load_tls(root: &ManagedRoot, extra: &[String]) -> Result<(jbb_server::TlsMaterial, Vec<String>)> {
    let dir = root.path().join("tls");
    let names = desired_tls_names(extra);
    let material = match jbb_server::TlsMaterial::load_or_create(&dir, &names) {
        Ok(m) => m,
        // An odd machine name must not stop the agent; fall back to explicit names only.
        Err(_) if machine_name().is_some() => {
            jbb_server::TlsMaterial::load_or_create(&dir, extra).context("cannot prepare TLS material")?
        }
        Err(e) => return Err(e).context("cannot prepare TLS material"),
    };
    Ok((material, names))
}

/// Whether closing the console window asks for an orderly stop. A scheduled task passes
/// `--ignore-console-close`: a visible console that someone closes must not take the worker down.
#[cfg_attr(not(windows), allow(dead_code))]
fn console_close_stops(ignore_console_close: bool) -> bool {
    !ignore_console_close
}

async fn wait_for_signal(ignore_console_close: bool) {
    #[cfg(not(windows))]
    let _ = ignore_console_close;
    #[cfg(windows)]
    {
        // Console control events: Ctrl+C and Ctrl+Break, closing the console window, and (delivered to
        // processes that get them) logoff and shutdown. Each asks for the same orderly stop, except the
        // console close when `--ignore-console-close` is set (it is then only swallowed).
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};
        if let (Ok(mut c), Ok(mut b), Ok(mut close), Ok(mut off), Ok(mut down)) =
            (ctrl_c(), ctrl_break(), ctrl_close(), ctrl_logoff(), ctrl_shutdown())
        {
            let closed = async {
                loop {
                    close.recv().await;
                    if console_close_stops(ignore_console_close) {
                        break;
                    }
                    tracing::warn!("the console window was closed; ignoring it (--ignore-console-close)");
                }
            };
            let which = tokio::select! {
                _ = c.recv() => "ctrl-c",
                _ = b.recv() => "ctrl-break",
                () = closed => "console close",
                _ = off.recv() => "logoff",
                _ = down.recv() => "shutdown",
            };
            tracing::info!(signal = which, "stop requested");
            return;
        }
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Hands the native adapter the API key *file path* of a signing profile for
/// automatic signing; key material never passes through the adapter.
struct ProfileSigningAuth {
    db: Db,
    store: jbb_signing::SecretStore,
}

#[async_trait::async_trait]
impl jbb_adapter_native_ios::SigningAuth for ProfileSigningAuth {
    async fn api_key(&self, profile_ref: &str) -> Result<Option<jbb_xcode::AuthSpec>, String> {
        let Ok(p) = self.db.get_signing_profile(profile_ref).await else {
            return Ok(None); // no worker-side profile: fall back to the keychain
        };
        self.store
            .check_permissions(&p.api_key_ref)
            .map_err(|e| e.to_string())?;
        let path = self.store.key_path(&p.api_key_ref).map_err(|e| e.to_string())?;
        let path = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
        Ok(Some(jbb_xcode::AuthSpec {
            key_path: path.to_string_lossy().into_owned(),
            key_id: p.api_key_id,
            issuer_id: p.issuer_id,
        }))
    }

    async fn team_id(&self, profile_ref: &str) -> Result<Option<String>, String> {
        // No worker-side profile or no team on it: leave the project's signing settings alone.
        Ok(self
            .db
            .get_signing_profile(profile_ref)
            .await
            .ok()
            .map(|p| p.team_id)
            .filter(|t| !t.is_empty()))
    }
}

/// Where the API listens in a network mode: the configured address at home, loopback only when
/// travelling (nothing but this machine can connect, so nothing is exposed).
fn addr_for(mode: jbb_netmode::Effective, configured: SocketAddr) -> SocketAddr {
    if mode == jbb_netmode::Effective::Travel && !configured.ip().is_loopback() {
        SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), configured.port())
    } else {
        configured
    }
}

/// One running API server and the mDNS announcement that belongs to it.
struct Serving {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
    _advertiser: Option<jbb_discovery::Advertiser>,
}

/// Starts the API on an already bound listener. The announcement exists only at home, over TLS,
/// on a non-loopback address; it carries no secret and pairing still pins the CA.
fn start_serving(
    listener: tokio::net::TcpListener,
    mode: jbb_netmode::Effective,
    tls: Option<&jbb_server::TlsMaterial>,
    state: &AppState,
    parent: &CancellationToken,
    announce_name: &str,
) -> Result<Serving> {
    let addr = listener.local_addr()?;
    let advertiser = if mode == jbb_netmode::Effective::Home && tls.is_some() && !addr.ip().is_loopback() {
        match jbb_discovery::Advertiser::start(announce_name, addr.port(), true, &[]) {
            Ok(adv) => {
                tracing::info!(name = %announce_name, "announcing on the local network (mDNS)");
                Some(adv)
            }
            Err(err) => {
                tracing::warn!(%err, "could not announce on the local network; clients must use the address");
                None
            }
        }
    } else {
        None
    };
    let cancel = parent.child_token();
    let token = cancel.clone();
    let state = state.clone();
    let task = match tls.cloned() {
        Some(material) => tokio::spawn(async move { jbb_server::serve_tls(listener, state, &material, token).await }),
        None => tokio::spawn(async move { jbb_server::serve(listener, state, token).await }),
    };
    Ok(Serving {
        cancel,
        task,
        _advertiser: advertiser,
    })
}

/// Stops a server: graceful first (open log streams close), then forcibly after a few seconds so a
/// stuck connection cannot keep the old address open.
async fn stop_serving(mut s: Serving) {
    s.cancel.cancel();
    if tokio::time::timeout(Duration::from_secs(5), &mut s.task).await.is_err() {
        s.task.abort();
        let _ = (&mut s.task).await;
    }
}

/// Completes when the running server ends; never completes while there is none.
async fn serving_finished(s: &mut Option<Serving>) -> Result<std::io::Result<()>, tokio::task::JoinError> {
    match s {
        Some(s) => (&mut s.task).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn closing_the_console_stops_the_agent_unless_told_to_ignore_it() {
        assert!(console_close_stops(false));
        assert!(!console_close_stops(true));
        let parse = |extra: &[&str]| {
            let mut v = vec!["jbb-agent", "run", "--listen", "192.168.1.20:7878"];
            v.extend_from_slice(extra);
            <Cli as clap::Parser>::try_parse_from(v).unwrap()
        };
        let flag = |c: Cli| match c.command {
            Command::Run(r) => r.ignore_console_close,
            _ => panic!("not run"),
        };
        assert!(!flag(parse(&[])));
        assert!(flag(parse(&["--ignore-console-close"])));
        // The arguments the scheduled task renders parse, with the flag on.
        let t = windows_task::WindowsTask {
            user: "u",
            binary: "b",
            root: "r",
            listen: "192.168.1.20:7878",
            log_file: "l",
            extra_args: &[],
        };
        let args = t.arguments();
        let mut v = vec!["jbb-agent"];
        v.extend(args.split(' '));
        assert!(flag(<Cli as clap::Parser>::try_parse_from(v).unwrap()));
    }

    #[test]
    fn the_flutter_launcher_is_the_batch_file_on_windows_only() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("flutter"), "#!/bin/sh").unwrap();
        std::fs::write(bin.join("flutter.bat"), "@echo off").unwrap();
        let got = flutter_launcher(&bin.join("flutter"));
        if cfg!(windows) {
            assert_eq!(got, bin.join("flutter.bat"));
            // A path that already names a file is left alone.
            assert_eq!(flutter_launcher(&bin.join("flutter.bat")), bin.join("flutter.bat"));
        } else {
            assert_eq!(got, bin.join("flutter"));
        }
    }

    #[test]
    fn flutter_android_is_registered_only_with_a_real_flutter_sdk() {
        let d = tempfile::tempdir().unwrap();
        let w = |rel: &str| {
            let p = d.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").unwrap();
            p
        };
        // Nothing given, a missing file, an empty SDK directory: refused.
        assert!(flutter_android_problem(None, None, false).is_some());
        assert!(flutter_android_problem(Some(&d.path().join("nope/flutter")), None, false).is_some());
        std::fs::create_dir_all(d.path().join("sdks/not-a-sdk/bin")).unwrap();
        std::fs::create_dir_all(d.path().join("sdks/3.27.1")).unwrap();
        let why = flutter_android_problem(None, Some(&d.path().join("sdks")), false).unwrap();
        assert!(why.contains("holds no"), "{why}");
        assert!(flutter_android_problem(None, Some(&d.path().join("missing")), false).is_some());
        // A real launcher / a real SDK directory: accepted.
        let unix = w("sdk1/bin/flutter");
        assert_eq!(flutter_android_problem(Some(&unix), None, false), None);
        w("sdks/3.27.1/bin/flutter");
        assert_eq!(flutter_android_problem(None, Some(&d.path().join("sdks")), false), None);
        // One good and one bad input is still refused.
        assert!(flutter_android_problem(Some(&unix), Some(&d.path().join("missing")), false).is_some());
        // Windows starts `flutter.bat`; the bare shell script is not a launcher there, the batch file is.
        let why = flutter_android_problem(Some(&unix), None, true).unwrap();
        assert!(why.contains("flutter.bat"), "{why}");
        // ... unless the batch file sits next to it: a path without an extension is completed.
        w("sdk1/bin/flutter.bat");
        assert_eq!(flutter_android_problem(Some(&unix), None, true), None);
        let bat = w("sdk2/bin/flutter.bat");
        assert_eq!(flutter_android_problem(Some(&bat), None, true), None);
    }

    #[test]
    fn tls_names_cover_ips_host_and_explicit_names_in_a_stable_order() {
        let ips = [Ipv4Addr::new(192, 168, 1, 7), Ipv4Addr::new(100, 64, 0, 9)];
        let a = tls_names(&["mac.tailnet.ts.net".into()], &ips, Some("macbook"));
        assert_eq!(
            a,
            [
                "100.64.0.9",
                "192.168.1.7",
                "mac.tailnet.ts.net",
                "macbook",
                "macbook.local"
            ]
        );
        // Same machine state in another order, plus a duplicate, is the same list.
        let b = tls_names(
            &["mac.tailnet.ts.net".into(), "macbook".into()],
            &[ips[1], ips[0]],
            Some("macbook"),
        );
        assert_eq!(a, b);
    }

    #[test]
    fn a_new_address_changes_the_names_and_so_triggers_a_renewal() {
        let before = tls_names(&[], &[Ipv4Addr::new(192, 168, 1, 7)], Some("mac"));
        let after_dhcp = tls_names(&[], &[Ipv4Addr::new(192, 168, 1, 23)], Some("mac"));
        let with_vpn = tls_names(
            &[],
            &[Ipv4Addr::new(192, 168, 1, 7), Ipv4Addr::new(100, 64, 0, 9)],
            Some("mac"),
        );
        assert_ne!(before, after_dhcp);
        assert_ne!(before, with_vpn);
    }
}

#[cfg(test)]
mod keytool_tests {
    use super::*;

    fn jdk(dir: &Path) -> PathBuf {
        let exe = if cfg!(windows) { "keytool.exe" } else { "keytool" };
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin").join(exe), b"x").unwrap();
        dir.to_path_buf()
    }

    #[test]
    fn keytool_comes_from_the_flag_the_jdk_or_java_home_and_never_from_the_path() {
        let d = tempfile::tempdir().unwrap();
        let a = jdk(&d.path().join("a"));
        let b = jdk(&d.path().join("b"));
        let exe = if cfg!(windows) { "keytool.exe" } else { "keytool" };
        let flag = resolve_keytool_from(Some(a.join("bin").join(exe)), Some(b.clone()), None).unwrap();
        assert!(flag.ends_with(exe) && flag.is_absolute());
        let from_jdk = resolve_keytool_from(None, Some(a.clone()), Some(b.clone())).unwrap();
        assert_eq!(from_jdk, a.join("bin").join(exe), "--jdk wins over JAVA_HOME");
        let from_home = resolve_keytool_from(None, None, Some(b.clone())).unwrap();
        assert_eq!(from_home, b.join("bin").join(exe));
    }

    #[test]
    fn a_missing_keytool_is_a_clear_error_not_a_path_lookup() {
        let d = tempfile::tempdir().unwrap();
        let e = resolve_keytool_from(None, None, None).unwrap_err().to_string();
        assert!(e.contains("PATH is not searched"), "{e}");
        let e = resolve_keytool_from(None, None, Some(d.path().to_path_buf()))
            .unwrap_err()
            .to_string();
        assert!(e.contains("no keytool at") && e.contains("JAVA_HOME"), "{e}");
        let e = resolve_keytool_from(Some(PathBuf::from("keytool")), None, None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("bare name"), "{e}");
        let e = resolve_keytool_from(Some(d.path().join("nope")), None, None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not a file"), "{e}");
        let e = resolve_keytool_from(None, Some(PathBuf::from("relative/jdk")), None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("no keytool at"), "{e}");
    }
}
