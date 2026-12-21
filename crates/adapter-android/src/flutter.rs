//! Flutter on Android: `flutter build appbundle|apk` on the worker, signed with the worker's keystore.
//!
//! The Flutter specific parts (SDK pin, version cross-check, `pub get`, flavor rules) are the iOS adapter's
//! (`jbb-adapter-flutter`); everything after the build (signing, locating, naming, verifying) is the shared Android
//! engine. What differs from plain Gradle: `flutter` starts Gradle itself (through the project's `gradlew.bat`),
//! so the init script cannot be given with `-I`; it is installed in the worker's private Gradle home instead
//! ([`AndroidEngine::install_init_script_in_gradle_home`]) and takes its values from the environment, which
//! `flutter` and Gradle inherit. The keystore, its passwords and the alias travel in that environment only.
//!
//! `flutter.bat` is the one batch file the worker starts; every argument is validated first (version, flavor and
//! build number are plain tokens), so nothing manifest-derived can be read as `cmd.exe` syntax.

use crate::{AndroidEngine, Plan, Signing, gradle};
use async_trait::async_trait;
use jbb_adapter_flutter::{FLUTTER_TOOL, VERSIONED_PREFIX, check_flavor, choose_sdk, sha};
use jbb_core::Framework;
use jbb_orchestrator::{Artifacts, BuildAdapter, BuildContext, BuildError, RunSpec, RunnerError};
use std::path::PathBuf;
use std::time::Duration;

pub const FLUTTER_ANDROID_ADAPTER_NAME: &str = "flutter-android";
const STEP_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn invalid(msg: impl Into<String>) -> BuildError {
    BuildError::Invalid(msg.into())
}

/// A build name for `--build-name`: plain characters only, never an option.
pub fn valid_build_name(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && !v.starts_with(['-', '.', '+'])
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
}

/// The flutter mode for a Gradle build type. Flutter builds exactly these three.
pub fn flutter_mode(build_type: &str) -> Option<&'static str> {
    match build_type {
        "release" => Some("--release"),
        "debug" => Some("--debug"),
        "profile" => Some("--profile"),
        _ => None,
    }
}

/// The arguments after `flutter`: `build appbundle|apk --release --build-name V --build-number N [--flavor F]`.
pub fn build_args(plan: &Plan, version: &str, build_number: u32) -> Result<Vec<String>, String> {
    let mode = flutter_mode(&plan.variant.build_type).ok_or_else(|| {
        format!(
            "Flutter builds `release`, `debug` or `profile`, not `{}` (set android.buildType)",
            plan.variant.build_type
        )
    })?;
    if !valid_build_name(version) {
        return Err(format!(
            "the version `{version}` cannot be passed to `flutter build --build-name` (letters, digits, `.`, `-`, `+`, `_`)"
        ));
    }
    let mut args = vec![
        "build".to_string(),
        match plan.output {
            jbb_config::AndroidOutput::Aab => "appbundle",
            jbb_config::AndroidOutput::Apk => "apk",
        }
        .to_string(),
        mode.to_string(),
        "--build-name".to_string(),
        version.to_string(),
        "--build-number".to_string(),
        build_number.to_string(),
    ];
    if let Some(f) = &plan.variant.flavor {
        check_flavor(f)?;
        args.push("--flavor".into());
        args.push(f.clone());
    }
    Ok(args)
}

pub struct FlutterAndroidAdapter {
    engine: AndroidEngine,
    path_dirs: Vec<PathBuf>,
    pub_cache: Option<PathBuf>,
}

impl FlutterAndroidAdapter {
    pub fn new(engine: AndroidEngine) -> Self {
        Self {
            engine,
            path_dirs: Vec::new(),
            pub_cache: None,
        }
    }

    /// Extra directories on `PATH` (the directory of `git`, which `flutter` needs).
    pub fn with_path_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.path_dirs = dirs;
        self
    }

    /// `PUB_CACHE`: where Dart packages are cached (shared by the worker's jobs).
    pub fn with_pub_cache(mut self, dir: impl Into<PathBuf>) -> Self {
        self.pub_cache = Some(dir.into());
        self
    }

    pub fn engine(&self) -> &AndroidEngine {
        &self.engine
    }

    /// Environment of a `flutter` process: the engine's Gradle environment (JDK, SDK, Gradle home, version) plus
    /// Flutter's own. The job's signing variables are added by the caller for the build step only.
    fn env(&self, ctx: &BuildContext) -> Vec<(String, String)> {
        let mut env = self.engine.gradle_env(ctx);
        let extra: Vec<PathBuf> = self.path_dirs.clone();
        if !extra.is_empty()
            && let Some(slot) = env.iter_mut().find(|(k, _)| k == "PATH")
        {
            let mut dirs = extra;
            dirs.extend(std::env::split_paths(&slot.1));
            slot.1 = jbb_orchestrator::join_path_dirs(&dirs);
        }
        env.push(("FLUTTER_SUPPRESS_ANALYTICS".to_string(), "true".to_string()));
        env.push(("PUB_ENVIRONMENT".to_string(), "jumbox_build_bridge".to_string()));
        if let Some(p) = &self.pub_cache {
            env.push((
                "PUB_CACHE".to_string(),
                jbb_orchestrator::strip_verbatim(p).to_string_lossy().into_owned(),
            ));
        }
        env
    }

    fn spec(&self, ctx: &BuildContext, tool: &str, cwd: &str, args: Vec<String>, signing: Option<&Signing>) -> RunSpec {
        let mut spec = RunSpec::new(tool).args(args).cwd(cwd).timeout(
            // A build is bounded by the engine's Gradle limit, `pub get` by the short one.
            if signing.is_some() {
                self.engine.config().gradle_timeout
            } else {
                STEP_TIMEOUT
            },
        );
        for (k, v) in self.env(ctx) {
            spec = spec.env(k, v);
        }
        if let Some(s) = signing {
            for (k, v) in s.env() {
                spec = spec.env(k.clone(), v.clone());
            }
        }
        spec
    }

    async fn run_step(&self, ctx: &BuildContext, spec: RunSpec, what: &str) -> Result<(), BuildError> {
        match ctx.runner.run(spec, &ctx.events, &ctx.cancel).await {
            Ok(_) => ctx.check_cancelled(),
            Err(RunnerError::NonZeroExit { code, .. }) => Err(BuildError::failed(
                "build_failed",
                format!(
                    "{what} failed ({})",
                    code.map_or("killed by a signal".to_string(), |c| format!("exit status {c}"))
                ),
            )),
            Err(e) => Err(e.into()),
        }
    }
}

#[async_trait]
impl BuildAdapter for FlutterAndroidAdapter {
    fn name(&self) -> &'static str {
        FLUTTER_ANDROID_ADAPTER_NAME
    }

    fn requires_snapshot(&self) -> bool {
        true
    }

    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let plan = self
            .engine
            .validate(ctx, Framework::Flutter, FLUTTER_ANDROID_ADAPTER_NAME)
            .await?;
        if !ctx.runner.allows(FLUTTER_TOOL) && ctx.runner.tools_with_prefix(VERSIONED_PREFIX).is_empty() {
            return Err(invalid(
                "no Flutter SDK is configured on this worker (start the agent with --flutter or --flutter-sdk-dir)",
            ));
        }
        if self.engine.config().gradle_user_home.is_none() {
            return Err(invalid(
                "this worker has no Gradle home configured (start the agent with --gradle-home)",
            ));
        }
        build_args(&plan, &ctx.job.version, ctx.job.build_number).map_err(invalid)?;
        ctx.events
            .info(&format!(
                "{FLUTTER_ANDROID_ADAPTER_NAME}: {} {} versionCode {} (flutter build {})",
                ctx.job.manifest.project.bundle_id,
                ctx.job.version,
                ctx.job.build_number,
                match plan.output {
                    jbb_config::AndroidOutput::Aab => "appbundle",
                    jbb_config::AndroidOutput::Apk => "apk",
                }
            ))
            .await;
        Ok(())
    }

    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let plan = self.engine.plan(ctx)?;
        let root = ctx.workspace.dir().join(&plan.project_dir);
        if tokio::fs::metadata(root.join("pubspec.yaml")).await.is_err() {
            return Err(invalid(
                "pubspec.yaml was not found in the uploaded source (is `source.root` / `build.entry` the Flutter project?)",
            ));
        }
        if !tokio::fs::metadata(root.join("android"))
            .await
            .is_ok_and(|m| m.is_dir())
        {
            return Err(invalid(
                "the Flutter project has no android/ directory (it was created without the Android platform)",
            ));
        }
        let before = sha(&root.join("pubspec.lock")).await;
        if before.is_none() {
            ctx.events
                .warn("flutter: no pubspec.lock was uploaded; dependency versions are not pinned")
                .await;
        }
        let tool = choose_sdk(ctx, true).await?;
        crate::scrub_key_properties(ctx, &[root.join("android"), root.clone()]).await;

        ctx.events.info("flutter: pub get").await;
        let spec = self.spec(ctx, &tool, &plan.project_dir, vec!["pub".into(), "get".into()], None);
        self.run_step(ctx, spec, "flutter pub get").await?;
        let after = sha(&root.join("pubspec.lock")).await;
        if before.is_some() && before != after {
            ctx.events
                .warn(
                    "flutter: pubspec.lock changed during `pub get`; the build used versions the lockfile did not pin",
                )
                .await;
        }
        Ok(())
    }

    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let plan = self.engine.plan(ctx)?;
        let tool = choose_sdk(ctx, false).await?;
        let args = build_args(&plan, &ctx.job.version, ctx.job.build_number).map_err(invalid)?;
        // A job's variables in a shared Gradle home are only read by builds that carry them.
        self.engine.install_init_script_in_gradle_home().await?;
        let signing = self.engine.signing(ctx).await?;
        ctx.events
            .info(&format!(
                "flutter: {} (versionCode {}, versionName {})",
                args[..3].join(" "),
                ctx.job.build_number,
                ctx.job.version
            ))
            .await;
        let spec = self.spec(ctx, &tool, &plan.project_dir, args, Some(&signing));
        self.run_step(ctx, spec, "flutter build").await?;
        // Flutter's Gradle setup moves each module's build directory to `<project>/build/<module>`.
        let module = gradle::module_dir(&plan.module);
        let leaf = module.rsplit('/').next().unwrap_or("app");
        let build_dir = ctx.workspace.dir().join(&plan.project_dir).join("build").join(leaf);
        self.engine.collect(ctx, &plan, &build_dir, &signing).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gradle::Variant;
    use jbb_config::AndroidOutput;

    fn plan(output: AndroidOutput, flavor: Option<&str>, bt: &str) -> Plan {
        Plan {
            project_dir: "src".into(),
            module: "app".into(),
            variant: Variant::new(flavor, bt).unwrap(),
            output,
        }
    }

    #[test]
    fn arguments_are_plain_tokens() {
        let a = build_args(&plan(AndroidOutput::Aab, None, "release"), "1.2.3", 42).unwrap();
        assert_eq!(
            a,
            [
                "build",
                "appbundle",
                "--release",
                "--build-name",
                "1.2.3",
                "--build-number",
                "42"
            ]
        );
        let a = build_args(&plan(AndroidOutput::Apk, Some("free"), "release"), "1.2.3+1", 7).unwrap();
        assert_eq!(a[1], "apk");
        assert_eq!(a[a.len() - 2..], ["--flavor", "free"]);
        // Only Flutter's three modes exist.
        assert!(build_args(&plan(AndroidOutput::Aab, None, "staging"), "1.0.0", 1).is_err());
        assert_eq!(
            build_args(&plan(AndroidOutput::Aab, None, "profile"), "1.0.0", 1).unwrap()[2],
            "--profile"
        );
    }

    #[test]
    fn a_version_that_could_reach_cmd_exe_or_flutter_options_is_refused() {
        for bad in [
            "",
            "-1.0",
            "1.0 & calc",
            "1.0\"",
            "1.0%PATH%",
            "a|b",
            "1;2",
            "1.0\n",
            "^x",
            "+1",
        ] {
            assert!(!valid_build_name(bad), "{bad:?}");
            assert!(
                build_args(&plan(AndroidOutput::Aab, None, "release"), bad, 1).is_err(),
                "{bad:?}"
            );
        }
        assert!(valid_build_name("1.2.3-beta.1+45"));
    }
}
