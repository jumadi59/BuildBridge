//! Android build engine: runs Gradle on the worker, signs with the worker's keystore, locates the AAB/APK and its
//! `mapping.txt`, names them, and verifies what came out before it is published.
//!
//! The engine is shared by every framework that builds Android through Gradle. [`AndroidGradleAdapter`] is the
//! plain Gradle adapter (a project whose Android module is built with `:<module>:bundleRelease`); framework
//! adapters that need to run something else first (`flutter build`, the Unity Editor) use the same pieces:
//! [`AndroidEngine::plan`], [`AndroidEngine::prepare_workspace`], [`AndroidEngine::signing`], [`gradle::INIT_SCRIPT`],
//! [`locate::locate`] and [`AndroidEngine::collect`].
//!
//! Secrets: the keystore path, alias and passwords are read from the worker's store at build time and handed to
//! the Gradle process through its environment only. They are never an argument, never written to the workspace
//! (the init script holds names of environment variables, not values) and never part of a message built here.

pub mod config;
pub mod flutter;
pub mod gradle;
pub mod kmp;
pub mod locate;
pub mod unity;
pub mod verify;

pub use config::{AAPT2_TOOL, AndroidConfig, JAVA_TOOL, KEYTOOL_TOOL, discover_apksigner};
pub use flutter::{FLUTTER_ANDROID_ADAPTER_NAME, FlutterAndroidAdapter};
pub use gradle::Variant;
pub use kmp::{JAVA_VERSIONED_PREFIX, KMP_ANDROID_ADAPTER_NAME, KmpAndroidAdapter};
pub use unity::{UNITY_ANDROID_ADAPTER_NAME, UnityAndroidAdapter};
pub use verify::{Expected, Verified};

use async_trait::async_trait;
use jbb_config::{AndroidOutput, Configuration};
use jbb_core::{Framework, Platform};
use jbb_orchestrator::{
    ArtifactKind, ArtifactOutput, Artifacts, BuildAdapter, BuildContext, BuildError, RunSpec, RunnerError,
    join_path_dirs, strip_verbatim,
};
use jbb_signing::SigningError;
use jbb_signing::android::{AndroidKeystoreStore, StoreType};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const ADAPTER_NAME: &str = "android-gradle";
/// Prefix of the project directory inside the workspace; the snapshot is extracted into `src/`.
const SRC: &str = "src";
const KEY_PROPERTIES: &str = "key.properties";

fn invalid(msg: impl Into<String>) -> BuildError {
    BuildError::Invalid(msg.into())
}

/// What a job asks of the Android engine, derived from its manifest.
#[derive(Clone, Debug)]
pub struct Plan {
    /// The Gradle project directory, relative to the workspace (`src`, `src/android`): the working directory of Gradle.
    pub project_dir: String,
    /// The module as written in the manifest (`app`, `:feature:app`).
    pub module: String,
    pub variant: Variant,
    pub output: AndroidOutput,
}

impl Plan {
    /// `<project>/<module>/build`, absolute.
    pub fn build_dir(&self, ctx: &BuildContext) -> PathBuf {
        ctx.workspace
            .dir()
            .join(&self.project_dir)
            .join(gradle::module_dir(&self.module))
            .join("build")
    }

    pub fn task(&self) -> String {
        gradle::task_path(&self.module, self.output == AndroidOutput::Aab, &self.variant)
    }
}

/// The worker's signing material for one job. `Debug` hides everything.
pub struct Signing {
    env: Vec<(String, String)>,
    cert_sha256: String,
    /// The job's own copy of the keystore (in its scratch directory, outside the workspace and every archive);
    /// deleted when this value is dropped, whatever way the build ended.
    keystore_copy: PathBuf,
}

impl Drop for Signing {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.keystore_copy);
    }
}

impl std::fmt::Debug for Signing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Signing(..)")
    }
}

impl Signing {
    /// The environment variables the init script reads. Secret: to be given to the Gradle process only.
    pub fn env(&self) -> &[(String, String)] {
        &self.env
    }

    /// Lowercase hex SHA-256 of the certificate the artifact must be signed with (public).
    pub fn cert_sha256(&self) -> &str {
        &self.cert_sha256
    }
}

#[derive(Clone)]
pub struct AndroidEngine {
    cfg: Arc<AndroidConfig>,
    /// Allowlist key of the `java` that runs Gradle: [`JAVA_TOOL`] unless a job picked another JDK.
    java_tool: String,
}

impl AndroidEngine {
    pub fn new(cfg: AndroidConfig) -> Self {
        Self {
            cfg: Arc::new(cfg),
            java_tool: JAVA_TOOL.to_string(),
        }
    }

    /// A copy of this engine that runs Gradle on another JDK: `java_tool` is the allowlist key of its `java`
    /// and `java_home` its `JAVA_HOME`. Verification keeps using the worker's default JDK.
    pub fn with_jdk(&self, java_tool: impl Into<String>, java_home: impl Into<PathBuf>) -> Self {
        let mut cfg = (*self.cfg).clone();
        cfg.java_home = Some(java_home.into());
        Self {
            cfg: Arc::new(cfg),
            java_tool: java_tool.into(),
        }
    }

    pub fn config(&self) -> &AndroidConfig {
        &self.cfg
    }

    fn store(&self) -> AndroidKeystoreStore {
        AndroidKeystoreStore::new(&self.cfg.store_root)
    }

    /// Reads and checks what the manifest says about the Android build. Nothing here touches the disk.
    pub fn plan(&self, ctx: &BuildContext) -> Result<Plan, BuildError> {
        let m = &ctx.job.manifest;
        if m.build.platform != Platform::Android {
            return Err(invalid(format!(
                "the Android engine cannot build a {} project",
                m.build.platform.as_str()
            )));
        }
        let android = m.android.clone().unwrap_or_default();
        let module = android.module.clone().unwrap_or_else(|| "app".to_string());
        if !gradle::valid_module(&module) {
            return Err(invalid(format!(
                "android.module `{module}` is not a Gradle project path (letters, digits, `_`, `.`, `-` and `:`)"
            )));
        }
        let build_type = android.build_type.clone().unwrap_or_else(|| {
            match m.build.configuration {
                Configuration::Release => "release",
                Configuration::Debug => "debug",
            }
            .to_string()
        });
        let flavor = android.flavor.clone().or_else(|| m.build.flavor.clone());
        let variant = Variant::new(flavor.as_deref(), &build_type).map_err(invalid)?;
        let entry = m.build.entry.trim_start_matches("./").trim_end_matches('/');
        let project_dir = if entry.is_empty() || entry == "." {
            SRC.to_string()
        } else {
            jbb_core::paths::validate_relative_path(entry).map_err(|e| invalid(format!("build.entry: {e}")))?;
            format!("{SRC}/{entry}")
        };
        Ok(Plan {
            project_dir,
            module,
            variant,
            output: android.outputs,
        })
    }

    /// Cheap checks before any heavy work: the job's platform and options, the tools of the build and of its
    /// verification, and the keystore reference. Fails closed when the artifact could not be verified afterwards.
    pub async fn validate(&self, ctx: &BuildContext, framework: Framework, adapter: &str) -> Result<Plan, BuildError> {
        let m = &ctx.job.manifest;
        if m.project.framework != framework {
            return Err(invalid(format!(
                "the {adapter} adapter cannot build `{}` projects",
                m.project.framework
            )));
        }
        match &ctx.job.adapter_options {
            serde_json::Value::Null => {}
            serde_json::Value::Object(o) if o.is_empty() => {}
            _ => return Err(invalid(format!("the {adapter} adapter takes no adapter options"))),
        }
        let plan = self.plan(ctx)?;
        if !ctx.runner.allows(&self.java_tool) {
            return Err(invalid(
                "`java` is not configured on this worker (a JDK is required for Gradle)",
            ));
        }
        let missing = verify::missing_tools(&self.cfg, &ctx.runner, plan.output);
        if !missing.is_empty() {
            return Err(invalid(verify::missing_tools_message(plan.output, &missing)));
        }
        let reference = &m.signing.profile_ref;
        if !self.store().exists(reference) {
            return Err(BuildError::failed(
                "preflight_failed",
                format!(
                    "no Android keystore is registered under `{reference}` on this worker (add it with `jbb-agent signing android add`)"
                ),
            ));
        }
        Ok(plan)
    }

    /// Before Gradle runs: the project must carry its wrapper jar, an uploaded `key.properties` is deleted (the
    /// worker's keystore is the only signing source), and the init script is written to the job's `tmp` directory.
    /// Returns the absolute, forward-slash path of the init script.
    pub async fn prepare_workspace(&self, ctx: &BuildContext, plan: &Plan) -> Result<String, BuildError> {
        let project = ctx.workspace.dir().join(&plan.project_dir);
        let jar = project.join(gradle::WRAPPER_JAR);
        let jar = ctx.workspace.ensure_inside(&jar).await.map_err(|_| {
            invalid(format!(
                "{} was not found in the uploaded project (commit the Gradle wrapper)",
                gradle::WRAPPER_JAR
            ))
        })?;
        if !tokio::fs::metadata(&jar).await.is_ok_and(|m| m.is_file()) {
            return Err(invalid(format!("{} is not a file", gradle::WRAPPER_JAR)));
        }

        let src = ctx.workspace.dir().join(SRC);
        scrub_key_properties(ctx, &[project.clone(), src.clone(), src.join("android")]).await;

        // One worker Gradle home serves Flutter jobs (init script in its `init.d`) and these (`-I`), so Gradle may
        // load the script twice. The current text is idempotent; a copy left by an older worker is not, so it is
        // brought up to date (it is only ever the worker's own file) instead of failing the job.
        if self
            .cfg
            .gradle_user_home
            .as_ref()
            .is_some_and(|h| h.join("init.d").join(gradle::INIT_SCRIPT_NAME).is_file())
        {
            self.install_init_script_in_gradle_home().await?;
        }

        let script = ctx.workspace.tmp_dir().join(gradle::INIT_SCRIPT_NAME);
        tokio::fs::write(&script, gradle::INIT_SCRIPT).await?;
        Ok(strip_verbatim(&script).to_string_lossy().replace('\\', "/"))
    }

    /// For builds where another tool starts Gradle (`flutter build`) and so `-I` cannot be given: installs the
    /// init script as `<GRADLE_USER_HOME>/init.d/jbb-init.gradle`, which Gradle applies to every build that uses
    /// that home. The text is constant and secret free, and does nothing unless the job's `JBB_*` variables are
    /// set, so it is safe in the worker's private Gradle home (never the user's `~/.gradle`, which is why a
    /// configured home is required).
    pub async fn install_init_script_in_gradle_home(&self) -> Result<(), BuildError> {
        let Some(home) = &self.cfg.gradle_user_home else {
            return Err(invalid(
                "this build needs a worker Gradle home (start the agent with --gradle-home); the job's signing is injected through its init.d",
            ));
        };
        let dir = home.join("init.d");
        tokio::fs::create_dir_all(&dir).await?;
        let file = dir.join(gradle::INIT_SCRIPT_NAME);
        if tokio::fs::read(&file)
            .await
            .is_ok_and(|b| b == gradle::INIT_SCRIPT.as_bytes())
        {
            return Ok(());
        }
        let tmp = dir.join(format!("{}.{}.tmp", gradle::INIT_SCRIPT_NAME, std::process::id()));
        tokio::fs::write(&tmp, gradle::INIT_SCRIPT).await?;
        if let Err(e) = tokio::fs::rename(&tmp, &file).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.into());
        }
        Ok(())
    }

    /// Loads the job's keystore from the worker's store (off the async threads: DPAPI may run a helper process).
    /// The job's keystore passwords, read straight from the store (no keystore copy is made), for a cleanup that has to
    /// find them in files. `None` when they cannot be read.
    pub async fn signing_passwords(&self, ctx: &BuildContext) -> Option<Vec<String>> {
        let store = self.store();
        let reference = ctx.job.manifest.signing.profile_ref.clone();
        tokio::task::spawn_blocking(move || store.load(&reference).map(|s| s.password_values()))
            .await
            .ok()?
            .ok()
    }

    pub async fn signing(&self, ctx: &BuildContext) -> Result<Signing, BuildError> {
        let store = self.store();
        let reference = ctx.job.manifest.signing.profile_ref.clone();
        let wanted = reference.clone();
        let secrets = tokio::task::spawn_blocking(move || store.load(&wanted))
            .await
            .map_err(|e| BuildError::failed("preflight_failed", format!("keystore task failed: {e}")))?
            .map_err(|e| match e {
                SigningError::Missing(_) => BuildError::failed(
                    "preflight_failed",
                    format!("no Android keystore is registered under `{reference}` on this worker"),
                ),
                other => BuildError::failed("preflight_failed", format!("keystore `{reference}`: {other}")),
            })?;
        // The build gets a private copy in the job's scratch directory: whatever its scripts do to the file, the
        // worker's own keystore is untouched, and the copy is gone when the job ends.
        let copy = ctx.workspace.scratch_dir().join(format!(
            "{}{}",
            jbb_orchestrator::KEYSTORE_COPY_PREFIX,
            secrets.store_type.extension()
        ));
        {
            let (from, to) = (secrets.keystore_path.clone(), copy.clone());
            tokio::task::spawn_blocking(move || {
                let bytes = std::fs::read(&from).map_err(|e| e.to_string())?;
                jbb_signing::write_private(&to, &bytes).map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| BuildError::failed("preflight_failed", format!("keystore task failed: {e}")))?
            .map_err(|_| {
                BuildError::failed(
                    "preflight_failed",
                    format!("cannot prepare keystore `{reference}` for the build"),
                )
            })?;
        }
        let keystore = strip_verbatim(&copy).to_string_lossy().replace('\\', "/");
        let plan = self.plan(ctx)?;
        let env = vec![
            (gradle::ENV_KEYSTORE.to_string(), keystore),
            (
                gradle::ENV_STORE_TYPE.to_string(),
                match secrets.store_type {
                    StoreType::Jks => "jks",
                    StoreType::Pkcs12 => "pkcs12",
                }
                .to_string(),
            ),
            (gradle::ENV_STORE_PASSWORD.to_string(), secrets.store_password.clone()),
            (gradle::ENV_KEY_ALIAS.to_string(), secrets.alias.clone()),
            (gradle::ENV_KEY_PASSWORD.to_string(), secrets.key_password.clone()),
            (gradle::ENV_BUILD_TYPE.to_string(), plan.variant.build_type.clone()),
        ];
        Ok(Signing {
            env,
            cert_sha256: secrets.cert_sha256,
            keystore_copy: copy,
        })
    }

    /// The environment of a Gradle process: the JDK, the SDK, caches, UTF-8 and the job's version. Signing
    /// variables are added by the caller from [`Signing::env`].
    pub fn gradle_env(&self, ctx: &BuildContext) -> Vec<(String, String)> {
        let mut path: Vec<PathBuf> = Vec::new();
        if let Some(h) = &self.cfg.java_home {
            path.push(h.join("bin"));
        }
        path.extend(self.cfg.extra_path_dirs.iter().cloned());
        #[cfg(unix)]
        path.extend(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            // `flutter.bat` runs PowerShell.
            path.push(Path::new(&root).join("System32"));
            path.push(Path::new(&root).join("System32").join("WindowsPowerShell").join("v1.0"));
        }
        let mut env = vec![
            ("PATH".to_string(), join_path_dirs(&path)),
            ("LANG".to_string(), "en_US.UTF-8".to_string()),
            ("CI".to_string(), "true".to_string()),
            (
                "JAVA_TOOL_OPTIONS".to_string(),
                "-Dfile.encoding=UTF-8 -Duser.language=en -Duser.country=US".to_string(),
            ),
            (
                "TMPDIR".to_string(),
                ctx.workspace.scratch_dir().to_string_lossy().into_owned(),
            ),
            // Tools that start Gradle themselves (flutter) get no daemon that would outlive the job.
            (
                "GRADLE_OPTS".to_string(),
                "-Dorg.gradle.daemon=false -Dkotlin.compiler.execution.strategy=in-process -Dfile.encoding=UTF-8"
                    .to_string(),
            ),
            (gradle::ENV_VERSION_CODE.to_string(), ctx.job.build_number.to_string()),
            (gradle::ENV_VERSION_NAME.to_string(), ctx.job.version.clone()),
        ];
        let mut path_var = |key: &str, p: &Option<PathBuf>| {
            if let Some(p) = p {
                env.push((key.to_string(), strip_verbatim(p).to_string_lossy().into_owned()));
            }
        };
        path_var("JAVA_HOME", &self.cfg.java_home);
        path_var("ANDROID_HOME", &self.cfg.android_home);
        path_var("ANDROID_SDK_ROOT", &self.cfg.android_home);
        path_var("GRADLE_USER_HOME", &self.cfg.gradle_user_home);
        for key in ["HOME", "USER"] {
            if let Ok(v) = std::env::var(key) {
                env.push((key.to_string(), v));
            }
        }
        env
    }

    /// Runs Gradle for the plan's task with the worker's signing.
    pub async fn run_gradle(
        &self,
        ctx: &BuildContext,
        plan: &Plan,
        init_script: &str,
        signing: &Signing,
    ) -> Result<(), BuildError> {
        let task = plan.task();
        ctx.events
            .info(&format!(
                "android: gradle {task} (versionCode {}, versionName {})",
                ctx.job.build_number, ctx.job.version
            ))
            .await;
        let mut spec = RunSpec::new(self.java_tool.as_str())
            .args(gradle::gradle_args(init_script, &task))
            .cwd(&plan.project_dir)
            .timeout(self.cfg.gradle_timeout);
        for (k, v) in self.gradle_env(ctx).into_iter().chain(signing.env().iter().cloned()) {
            spec = spec.env(k, v);
        }
        match ctx.runner.run(spec, &ctx.events, &ctx.cancel).await {
            Ok(_) => {}
            Err(RunnerError::NonZeroExit { code, .. }) => {
                return Err(BuildError::failed(
                    "build_failed",
                    format!(
                        "Gradle {task} failed ({})",
                        code.map_or("killed by a signal".to_string(), |c| format!("exit status {c}"))
                    ),
                ));
            }
            Err(e) => return Err(e.into()),
        }
        ctx.check_cancelled()
    }

    /// Finds the artifact and its mapping under `build_dir`, moves them to the job's `out/` directory under their
    /// final names, verifies the artifact against the job and the keystore, and lists what to publish.
    pub async fn collect(
        &self,
        ctx: &BuildContext,
        plan: &Plan,
        build_dir: &Path,
        signing: &Signing,
    ) -> Result<Artifacts, BuildError> {
        let located = locate::locate(build_dir, plan.output, &plan.variant).await?;
        self.collect_located(ctx, plan, located, signing).await
    }

    /// The second half of [`AndroidEngine::collect`] for builds that found their output another way (the Unity
    /// Editor copies it to a directory of its own): names, verifies and lists the artifact and its mapping.
    pub async fn collect_located(
        &self,
        ctx: &BuildContext,
        plan: &Plan,
        located: locate::Located,
        signing: &Signing,
    ) -> Result<Artifacts, BuildError> {
        let m = &ctx.job.manifest;
        let (project, version, code) = (&ctx.job.project_id, &ctx.job.version, ctx.job.build_number);
        let name = locate::artifact_name(project, version, code, plan.output);
        let final_path = ctx.workspace.out_dir().join(&name);
        move_into(&located.artifact, &final_path).await?;

        let expect = Expected {
            package: m.project.bundle_id.clone(),
            version_code: code,
            version_name: version.clone(),
            cert_sha256: signing.cert_sha256().to_string(),
        };
        let v = verify::verify_artifact(&self.cfg, ctx, plan.output, &final_path, &expect).await?;
        ctx.check_cancelled()?;
        ctx.events
            .info(&format!(
                "android: verified {name} ({} {} versionCode {}, signed with certificate {})",
                v.package,
                v.version_name,
                v.version_code,
                v.cert_sha256.get(..12).unwrap_or(&v.cert_sha256)
            ))
            .await;

        let mut items = vec![ArtifactOutput {
            kind: match plan.output {
                AndroidOutput::Aab => ArtifactKind::Aab,
                AndroidOutput::Apk => ArtifactKind::Apk,
            },
            path: final_path,
        }];
        match located.mapping {
            Some(mapping) => {
                let mapping_name = locate::mapping_name(project, version, code);
                let dest = ctx.workspace.out_dir().join(&mapping_name);
                move_into(&mapping, &dest).await?;
                ctx.events
                    .info(&format!(
                        "android: keeping {mapping_name} with the {}",
                        name.rsplit('.').next().unwrap_or("artifact")
                    ))
                    .await;
                items.push(ArtifactOutput {
                    kind: ArtifactKind::Mapping,
                    path: dest,
                });
            }
            None => {
                ctx.events
                    .info("android: the build produced no mapping.txt (code shrinking is off)")
                    .await;
            }
        }
        Ok(Artifacts { items })
    }
}

/// Deletes an uploaded `key.properties` in each of `dirs`: the worker's keystore is the only signing source.
pub async fn scrub_key_properties(ctx: &BuildContext, dirs: &[PathBuf]) {
    let mut removed = 0;
    for dir in dirs {
        let file = dir.join(KEY_PROPERTIES);
        if tokio::fs::symlink_metadata(&file).await.is_ok_and(|m| !m.is_dir())
            && tokio::fs::remove_file(&file).await.is_ok()
        {
            removed += 1;
        }
    }
    if removed > 0 {
        ctx.events
            .info("android: removed the uploaded key.properties; signing uses the worker's keystore only")
            .await;
    }
}

pub(crate) async fn move_into(from: &Path, to: &Path) -> Result<(), BuildError> {
    if tokio::fs::rename(from, to).await.is_ok() {
        return Ok(());
    }
    tokio::fs::copy(from, to).await?;
    tokio::fs::remove_file(from).await?;
    Ok(())
}

/// The plain Gradle adapter: `:<module>:bundle<Variant>` / `assemble<Variant>` in the uploaded project, signed
/// with the worker's keystore, verified, published as AAB or APK plus `mapping.txt`.
pub struct AndroidGradleAdapter {
    engine: AndroidEngine,
    framework: Framework,
    name: &'static str,
}

impl AndroidGradleAdapter {
    /// An adapter for Kotlin Multiplatform projects (the framework whose Android app is a plain Gradle module).
    pub fn new(cfg: AndroidConfig) -> Self {
        Self {
            engine: AndroidEngine::new(cfg),
            framework: Framework::Kmp,
            name: ADAPTER_NAME,
        }
    }

    /// Serves another framework whose Android app is a plain Gradle project.
    pub fn for_framework(mut self, framework: Framework, name: &'static str) -> Self {
        self.framework = framework;
        self.name = name;
        self
    }

    pub fn engine(&self) -> &AndroidEngine {
        &self.engine
    }
}

#[async_trait]
impl BuildAdapter for AndroidGradleAdapter {
    fn name(&self) -> &'static str {
        self.name
    }

    fn requires_snapshot(&self) -> bool {
        true
    }

    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let plan = self.engine.validate(ctx, self.framework, self.name).await?;
        ctx.events
            .info(&format!(
                "{}: {} {} versionCode {} ({})",
                self.name,
                ctx.job.manifest.project.bundle_id,
                ctx.job.version,
                ctx.job.build_number,
                plan.task()
            ))
            .await;
        Ok(())
    }

    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let plan = self.engine.plan(ctx)?;
        self.engine.prepare_workspace(ctx, &plan).await?;
        Ok(())
    }

    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let plan = self.engine.plan(ctx)?;
        let init = self.engine.prepare_workspace(ctx, &plan).await?;
        let signing = self.engine.signing(ctx).await?;
        self.engine.run_gradle(ctx, &plan, &init, &signing).await?;
        self.engine.collect(ctx, &plan, &plan.build_dir(ctx), &signing).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_jobs_keystore_copy_is_deleted_when_the_signing_value_is_dropped() {
        let d = tempfile::tempdir().unwrap();
        let copy = d.path().join("jbb-keystore.jks");
        std::fs::write(&copy, b"key").unwrap();
        let s = Signing {
            env: Vec::new(),
            cert_sha256: String::new(),
            keystore_copy: copy.clone(),
        };
        assert!(copy.exists());
        drop(s);
        assert!(!copy.exists(), "also on every early return and failed build");
    }
}
