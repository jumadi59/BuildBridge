//! Flutter adapter.
//!
//! Source arrives as a snapshot (pubspec.yaml, pubspec.lock, `ios/`). The worker pins
//! the SDK, runs `flutter pub get` and `flutter build ios --config-only` (which writes
//! the version/build into `ios/Flutter/Generated.xcconfig`), makes sure CocoaPods are
//! installed when the project uses them, and then archives/exports through the shared
//! native engine. That keeps App Store Connect API-key signing, IPA verification and
//! dSYM handling identical to every other framework; see ADR 0005 for why this is not
//! `flutter build ipa`.

use async_trait::async_trait;
use jbb_adapter_native_ios::NativeIosAdapter;
use jbb_config::{Configuration, DependencyMode};
use jbb_core::Framework;
use jbb_orchestrator::{Artifacts, BuildAdapter, BuildContext, BuildError, RunSpec, join_path_dirs};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const ADAPTER_NAME: &str = "flutter";
/// Allowlist key of the default SDK; versioned SDKs are `flutter@<version>`.
pub const FLUTTER_TOOL: &str = "flutter";
pub const VERSIONED_PREFIX: &str = "flutter@";
/// Optional CocoaPods executable.
pub const POD_TOOL: &str = "pod";

const STEP_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const SRC: &str = "src";

pub struct FlutterAdapter {
    inner: NativeIosAdapter,
    path_dirs: Vec<PathBuf>,
}

impl FlutterAdapter {
    /// Wraps a configured native engine (signing auth, OS check) for Flutter projects.
    pub fn new(engine: NativeIosAdapter) -> Self {
        Self {
            inner: engine.for_framework(Framework::Flutter, ADAPTER_NAME),
            path_dirs: Vec::new(),
        }
    }

    /// Extra directories on `PATH` for Flutter/CocoaPods (e.g. Homebrew's, the Ruby of `pod`).
    pub fn with_path_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.path_dirs = dirs;
        self
    }

    fn env(&self, ctx: &BuildContext) -> Vec<(String, String)> {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut path: Vec<PathBuf> = self.path_dirs.clone();
        #[cfg(unix)]
        path.extend(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
        let mut env = vec![
            ("PATH".to_string(), join_path_dirs(&path)),
            ("LANG".to_string(), "en_US.UTF-8".to_string()),
            ("CI".to_string(), "true".to_string()),
            ("FLUTTER_SUPPRESS_ANALYTICS".to_string(), "true".to_string()),
            (
                "TMPDIR".to_string(),
                ctx.workspace.scratch_dir().to_string_lossy().into_owned(),
            ),
        ];
        for key in ["HOME", "USER"] {
            if let Ok(v) = std::env::var(key) {
                env.push((key.to_string(), v));
            }
        }
        env
    }

    fn spec(&self, ctx: &BuildContext, tool: &str, cwd: &str, args: Vec<String>) -> RunSpec {
        let mut spec = RunSpec::new(tool).args(args).cwd(cwd).timeout(STEP_TIMEOUT);
        for (k, v) in self.env(ctx) {
            spec = spec.env(k, v);
        }
        spec
    }
}

fn invalid(msg: impl Into<String>) -> BuildError {
    BuildError::Invalid(msg.into())
}

/// `build.flavor` reaches `flutter build --flavor`: letters, digits, `_` and `-`, never starting with `-`.
pub fn check_flavor(f: &str) -> Result<(), String> {
    if f.is_empty() || f.starts_with('-') || !f.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return Err("build.flavor may only contain letters, digits, `_` and `-`".to_string());
    }
    Ok(())
}

/// A Flutter version such as `3.24.0` or `3.24.0-0.2.pre`.
pub fn is_version(v: &str) -> bool {
    let core = v.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && v.len() <= 32
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// The SDK version a project pins through FVM (`.fvmrc` or `.fvm/fvm_config.json`).
/// Channels (`stable`) are not versions and are reported as an error by the caller.
pub fn parse_pin(fvmrc: Option<&str>, legacy: Option<&str>) -> Option<String> {
    let from = |text: Option<&str>, key: &str| {
        let v: serde_json::Value = serde_json::from_str(text?).ok()?;
        v.get(key)?.as_str().map(str::to_string)
    };
    from(fvmrc, "flutter").or_else(|| from(legacy, "flutterSdkVersion"))
}

/// What the job asks of the SDK.
#[derive(Debug, PartialEq, Eq)]
pub enum Wanted {
    /// No pin anywhere: the worker's default SDK.
    Default,
    Version(String),
}

pub fn wanted_sdk(manifest: Option<&str>, pin: Option<String>) -> Result<Wanted, String> {
    let chosen = match manifest {
        Some(v) if v != "project-pinned" => Some(v.to_string()),
        _ => pin,
    };
    match chosen {
        None => Ok(Wanted::Default),
        Some(v) if is_version(&v) => Ok(Wanted::Version(v)),
        Some(v) => Err(format!(
            "the Flutter SDK pin `{v}` is not an exact version (channels and branches are not supported); pin a release such as 3.24.0"
        )),
    }
}

/// The SDK's own version: `frameworkVersion` of `bin/cache/flutter.version.json` (written by the
/// tool on first run), else the first line of the legacy top-level `version` file.
pub fn parse_sdk_version(version_json: Option<&str>, legacy: Option<&str>) -> Option<String> {
    let from_json = version_json
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
        .and_then(|v| v.get("frameworkVersion")?.as_str().map(str::to_string));
    from_json
        .or_else(|| legacy.and_then(|t| t.lines().next()).map(|l| l.trim().to_string()))
        .filter(|v| is_version(v))
}

pub async fn read_optional(path: &Path) -> Option<String> {
    tokio::fs::read_to_string(path).await.ok()
}

pub async fn sha(path: &Path) -> Option<String> {
    let data = tokio::fs::read(path).await.ok()?;
    Some(hex::encode(Sha256::digest(data)))
}

#[async_trait]
impl BuildAdapter for FlutterAdapter {
    fn name(&self) -> &'static str {
        ADAPTER_NAME
    }

    fn requires_snapshot(&self) -> bool {
        true
    }

    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        self.inner.validate(ctx).await?;
        if !ctx.runner.allows(FLUTTER_TOOL) && ctx.runner.tools_with_prefix(VERSIONED_PREFIX).is_empty() {
            return Err(invalid(
                "no Flutter SDK is configured on this worker (start the agent with --flutter or --flutter-sdk-dir)",
            ));
        }
        if let Some(f) = &ctx.job.manifest.build.flavor {
            check_flavor(f).map_err(invalid)?;
        }
        Ok(())
    }

    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let src = ctx.workspace.src_dir();
        let m = &ctx.job.manifest;

        if tokio::fs::metadata(src.join("pubspec.yaml")).await.is_err() {
            return Err(invalid(
                "pubspec.yaml was not found at the root of the uploaded source (is `source.root` the Flutter project?)",
            ));
        }
        let before = sha(&src.join("pubspec.lock")).await;
        if before.is_none() {
            ctx.events
                .warn("flutter: no pubspec.lock was uploaded; dependency versions are not pinned")
                .await;
        }

        // SDK selection.
        let tool = choose_sdk(ctx, true).await?;

        // Dependency mode follows the project; it is never migrated.
        let podfile = tokio::fs::metadata(src.join("ios/Podfile")).await.is_ok();
        if m.build.dependency_mode == DependencyMode::Cocoapods && !podfile {
            return Err(invalid(
                "build.dependencyMode is `cocoapods` but ios/Podfile was not uploaded",
            ));
        }
        ctx.events
            .info(&format!(
                "flutter: native dependencies via {}",
                if podfile {
                    "CocoaPods (ios/Podfile)"
                } else {
                    "the project's own configuration (no Podfile)"
                }
            ))
            .await;

        // flutter pub get
        ctx.events.info("flutter: pub get").await;
        ctx.runner
            .run(
                self.spec(ctx, &tool, SRC, vec!["pub".into(), "get".into()]),
                &ctx.events,
                &ctx.cancel,
            )
            .await?;
        ctx.check_cancelled()?;
        let after = sha(&src.join("pubspec.lock")).await;
        if before.is_some() && before != after {
            ctx.events
                .warn(
                    "flutter: pubspec.lock changed during `pub get`; the build used versions the lockfile did not pin",
                )
                .await;
        }

        // Version, build number and flavor into the Xcode configuration.
        ctx.events.info("flutter: build ios --config-only").await;
        let mut args = vec![
            "build".to_string(),
            "ios".to_string(),
            "--config-only".to_string(),
            match m.build.configuration {
                Configuration::Release => "--release".to_string(),
                Configuration::Debug => "--debug".to_string(),
            },
            "--build-name".to_string(),
            ctx.job.version.clone(),
            "--build-number".to_string(),
            ctx.job.build_number.to_string(),
        ];
        if let Some(f) = &m.build.flavor {
            args.push("--flavor".into());
            args.push(f.clone());
        }
        ctx.runner
            .run(self.spec(ctx, &tool, SRC, args), &ctx.events, &ctx.cancel)
            .await?;
        ctx.check_cancelled()?;

        // CocoaPods: Flutter normally installs them; make sure they exist before archiving.
        if podfile && tokio::fs::metadata(src.join("ios/Pods/Manifest.lock")).await.is_err() {
            if !ctx.runner.allows(POD_TOOL) {
                return Err(BuildError::failed(
                    "preflight_failed",
                    "the project uses CocoaPods but they were not installed and no `pod` tool is configured (start the agent with --pod)",
                ));
            }
            ctx.events.info("flutter: pod install").await;
            ctx.runner
                .run(
                    self.spec(ctx, POD_TOOL, "src/ios", vec!["install".into()]),
                    &ctx.events,
                    &ctx.cancel,
                )
                .await?;
            ctx.check_cancelled()?;
        }
        self.inner.prepare(ctx).await
    }

    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        self.inner.build(ctx).await
    }
}

/// Picks the SDK for the job (manifest, then the project's FVM pin, then the worker's default) and returns its
/// allowlist key; the SDK's own version is cross-checked against the registered one. `log` is false when a later
/// stage repeats the choice. Shared with the Android adapter.
pub async fn choose_sdk(ctx: &BuildContext, log: bool) -> Result<String, BuildError> {
    let src = ctx.workspace.src_dir();
    let pin = parse_pin(
        read_optional(&src.join(".fvmrc")).await.as_deref(),
        read_optional(&src.join(".fvm/fvm_config.json")).await.as_deref(),
    );
    let wanted = wanted_sdk(ctx.job.manifest.toolchain.flutter.as_deref(), pin).map_err(invalid)?;
    pick_sdk(ctx, &wanted, log).await
}

/// Picks the allowlisted SDK tool for `wanted` and checks the SDK's own `version` file.
async fn pick_sdk(ctx: &BuildContext, wanted: &Wanted, log: bool) -> Result<String, BuildError> {
    let available = ctx.runner.tools_with_prefix(VERSIONED_PREFIX);
    let list = || {
        let v: Vec<&str> = available
            .iter()
            .filter_map(|t| t.strip_prefix(VERSIONED_PREFIX))
            .collect();
        if v.is_empty() { "none".to_string() } else { v.join(", ") }
    };
    let (tool, expect) = match wanted {
        Wanted::Version(v) => {
            let name = format!("{VERSIONED_PREFIX}{v}");
            if ctx.runner.allows(&name) {
                (name, Some(v.clone()))
            } else {
                return Err(BuildError::failed(
                    "preflight_failed",
                    format!(
                        "Flutter SDK {v} is not installed on this worker (installed: {})",
                        list()
                    ),
                ));
            }
        }
        Wanted::Default => {
            if ctx.runner.allows(FLUTTER_TOOL) {
                (FLUTTER_TOOL.to_string(), None)
            } else {
                return Err(BuildError::failed(
                    "preflight_failed",
                    format!(
                        "the project does not pin a Flutter version and the worker has no default SDK (installed: {})",
                        list()
                    ),
                ));
            }
        }
    };
    // `<sdk>/bin/flutter` -> `<sdk>/bin/cache/flutter.version.json` (or the legacy `<sdk>/version`)
    let sdk_version = match ctx.runner.tool_path(&tool).and_then(|p| p.parent()?.parent()) {
        Some(root) => parse_sdk_version(
            read_optional(&root.join("bin/cache/flutter.version.json"))
                .await
                .as_deref(),
            read_optional(&root.join("version")).await.as_deref(),
        ),
        None => None,
    };
    match (expect, sdk_version) {
        (Some(want), Some(have)) if have != want => Err(BuildError::failed(
            "preflight_failed",
            format!("the SDK registered as Flutter {want} reports version {have}"),
        )),
        (_, Some(have)) => {
            if log {
                ctx.events.info(&format!("flutter: SDK {have} ({tool})")).await;
            }
            Ok(tool)
        }
        (_, None) => {
            if log {
                ctx.events
                    .warn(&format!("flutter: cannot read the SDK version of `{tool}`; continuing"))
                    .await;
            }
            Ok(tool)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flavors_are_plain_tokens_shared_with_the_android_adapter() {
        for ok in ["free", "paid-pro", "Staging_1"] {
            assert!(check_flavor(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-x", "a b", "a;b", "a&b", "a\"b", "a%b", "../x"] {
            assert!(check_flavor(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn versions_are_exact_releases() {
        for ok in ["3.24.0", "3.0.5", "3.27.0-0.1.pre", "10.2.30"] {
            assert!(is_version(ok), "{ok}");
        }
        for bad in [
            "stable",
            "3.24",
            "3.x.0",
            "../3.24.0",
            "3.24.0/../x",
            "",
            "-3.24.0",
            "3.24.0 ",
        ] {
            assert!(!is_version(bad), "{bad}");
        }
    }

    #[test]
    fn sdk_version_comes_from_the_cache_json_or_the_legacy_file() {
        assert_eq!(
            parse_sdk_version(Some(r#"{"frameworkVersion":"3.47.9","channel":"stable"}"#), None).as_deref(),
            Some("3.47.9")
        );
        assert_eq!(parse_sdk_version(None, Some("3.24.0\n")).as_deref(), Some("3.24.0"));
        assert_eq!(
            parse_sdk_version(Some("garbage"), Some("3.22.1")).as_deref(),
            Some("3.22.1")
        );
        assert_eq!(parse_sdk_version(Some(r#"{"frameworkVersion":"main"}"#), None), None);
        assert_eq!(parse_sdk_version(None, None), None);
    }

    #[test]
    fn pins_come_from_fvm_files() {
        assert_eq!(
            parse_pin(Some(r#"{"flutter":"3.24.0"}"#), None).as_deref(),
            Some("3.24.0")
        );
        assert_eq!(
            parse_pin(None, Some(r#"{"flutterSdkVersion":"3.19.6","flavors":{}}"#)).as_deref(),
            Some("3.19.6")
        );
        assert_eq!(
            parse_pin(
                Some(r#"{"flutter":"3.24.0"}"#),
                Some(r#"{"flutterSdkVersion":"3.19.6"}"#)
            )
            .as_deref(),
            Some("3.24.0"),
            ".fvmrc wins"
        );
        assert_eq!(parse_pin(Some("not json"), None), None);
        assert_eq!(parse_pin(None, None), None);
    }

    #[test]
    fn sdk_choice_prefers_the_manifest_then_the_pin_then_the_default() {
        assert_eq!(wanted_sdk(None, None), Ok(Wanted::Default));
        assert_eq!(wanted_sdk(Some("project-pinned"), None), Ok(Wanted::Default));
        assert_eq!(
            wanted_sdk(Some("project-pinned"), Some("3.24.0".into())),
            Ok(Wanted::Version("3.24.0".into()))
        );
        assert_eq!(
            wanted_sdk(Some("3.22.0"), Some("3.24.0".into())),
            Ok(Wanted::Version("3.22.0".into()))
        );
        assert!(
            wanted_sdk(Some("project-pinned"), Some("stable".into()))
                .unwrap_err()
                .contains("not an exact version")
        );
        assert!(wanted_sdk(Some("3.24"), None).is_err());
    }
}
