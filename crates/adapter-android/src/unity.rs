//! Unity on Android: the worker runs the Unity Editor in batch mode on a full snapshot of the project and gets an
//! AAB or APK out of one `BuildPipeline.BuildPlayer` call, signed with the worker's keystore.
//!
//! * The Editor is the exact version in the manifest (`unity.projectVersion`), registered as `unity@<version>`
//!   from the Unity Hub directory. `ProjectSettings/ProjectVersion.txt` of the snapshot must say the same: a
//!   project is never silently upgraded or downgraded.
//! * The exporter script is written by the worker into its own copy of the project on every build (the client
//!   needs no `jbb unity install` for Android), so a stale or tampered copy in the snapshot cannot run.
//! * Secrets: Unity logs its command line, so the keystore, alias and passwords reach the Editor through its
//!   environment only ([`jbb_unity_editor::env`]). Unity's own generated Gradle project (`Library/Bee/Android/Prj`)
//!   and `Temp` can hold what the build was given, so both are deleted after every run, before the Library is
//!   kept for the next build and before a failed job's workspace is retained.
//! * The Library (the import cache that makes a second build take minutes instead of an hour) is kept under
//!   `<root>/cache/unity/<project>/<version>/Library` and moved (renamed, never copied) into the workspace for a
//!   build and back afterwards. A build that is killed (timeout, cancel) does not return its Library.
//! * Gradle is not started by the worker here: Unity runs its own, with the worker's SDK, JDK and NDK taken from
//!   the environment and applied to the Editor's External Tools by the exporter.

use crate::{AndroidEngine, Plan, Signing, locate::Located, move_into};
use async_trait::async_trait;
use jbb_config::AndroidOutput;
use jbb_core::Framework;
use jbb_orchestrator::{
    ArtifactKind, ArtifactOutput, Artifacts, BuildAdapter, BuildContext, BuildError, strip_verbatim,
};
use jbb_unity_editor::android_tools::{self, AndroidTools, Overrides};
use jbb_unity_editor::{
    AndroidFiles, AndroidRequest, VERSIONED_PREFIX, android_args, check_android_result, env as unity_env, is_version,
    read_project_version,
};
use jbb_unity_worker::{
    ANDROID_GENERATED_DIRS, CacheTarget, EditorRun, LibraryCache, PURGE_ATTEMPTS, PURGE_RETRY_DELAY, editor_version,
    host_profile_env, install_exporter, purge_dirs, run_editor, unity_error,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const UNITY_ANDROID_ADAPTER_NAME: &str = "unity-android";
/// A cold Unity import plus an IL2CPP player build takes far longer than a Flutter build (30 minutes).
pub const DEFAULT_UNITY_TIMEOUT: Duration = Duration::from_secs(90 * 60);
/// Library files bigger than this, and these kinds of binary, are not searched for the signing values: they are
/// compiler output and imported assets, which the Editor never fills with player settings.
const SCRUB_MAX_BYTES: u64 = 64 * 1024 * 1024;
const SCRUB_SKIP_EXTENSIONS: [&str; 12] = [
    "o", "obj", "a", "so", "lib", "pdb", "dll", "png", "jpg", "mp4", "ogg", "wav",
];
/// Directories of the Library that are the import cache and never hold build settings.
const SCRUB_SKIP_DIRS: [&str; 3] = ["Artifacts", "PackageCache", "ShaderCache"];
fn invalid(msg: impl Into<String>) -> BuildError {
    BuildError::Invalid(msg.into())
}

/// Deletes what Unity generated inside the project that may hold the signing values (see the module docs),
/// retrying a few times. Returns true only when every such path is gone; on false the caller must not keep
/// the Library.
pub async fn purge_secret_bearing(project: &Path) -> bool {
    purge_with(
        project,
        &|p| std::fs::remove_dir_all(p),
        PURGE_ATTEMPTS,
        PURGE_RETRY_DELAY,
    )
    .await
}

/// Everything that may hold the signing values after a build: the generated Gradle project and temp paths are
/// purged, and the Library's files that record `passwords` (in any spelling) are deleted. `passwords: None` (they
/// cannot be read) deletes the whole Library instead. True only when nothing that may hold a secret is left.
pub async fn scrub_project(project: &Path, passwords: Option<&[String]>) -> bool {
    let mut clean = purge_secret_bearing(project).await;
    match passwords {
        Some(p) => clean &= scrub_secrets(project, p).await,
        None => {
            clean &= match tokio::fs::remove_dir_all(project.join("Library")).await {
                Ok(()) => true,
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            };
        }
    }
    clean
}

/// [`purge_secret_bearing`] with an injectable remover (tests make it fail).
pub async fn purge_with(
    project: &Path,
    remove: &(dyn Fn(&Path) -> std::io::Result<()> + Sync),
    attempts: u32,
    delay: Duration,
) -> bool {
    purge_dirs(project, &ANDROID_GENERATED_DIRS, remove, attempts, delay).await
}

/// Deletes every file of the project's Library that holds one of the signing values. The Editor records its player
/// settings (the keystore passwords included) in its build graph (`Library/Bee/*.dag`, `*-inputdata.json`, the
/// generated Gradle project's copies) and in `LastBuild.buildreport`; those files are cache, rebuilt by the next
/// build, but the Library is kept for the next build and a failed job's workspace is retained, and neither may keep
/// a password. Returns true only when no such file is left and every candidate could be read; on false the caller
/// must delete the whole Library.
pub async fn scrub_secrets(project: &Path, secrets: &[String]) -> bool {
    let library = project.join("Library");
    let secrets: Vec<String> = secrets.iter().filter(|s| !s.is_empty()).cloned().collect();
    tokio::task::spawn_blocking(move || scrub_dir(&library, &secrets))
        .await
        .unwrap_or(false)
}

fn scrub_dir(dir: &Path, secrets: &[String]) -> bool {
    if secrets.is_empty() {
        return true;
    }
    let needles = needles(secrets);
    let mut clean = true;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            // A directory that cannot be listed cannot be shown clean.
            clean &= !d.exists();
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                clean = false;
                continue;
            };
            if meta.is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let top = path.parent() == Some(dir);
                if !(top && SCRUB_SKIP_DIRS.contains(&name.as_str())) {
                    stack.push(path);
                }
                continue;
            }
            if !meta.is_file() || meta.len() > SCRUB_MAX_BYTES {
                continue;
            }
            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if SCRUB_SKIP_EXTENSIONS.contains(&ext.as_str()) {
                continue;
            }
            match std::fs::read(&path) {
                Ok(bytes) => {
                    if needles.iter().any(|n| contains(&bytes, n)) && std::fs::remove_file(&path).is_err() {
                        clean = false;
                    }
                }
                Err(_) => clean = false,
            }
        }
    }
    clean
}

/// What to look for per secret: every spelling the log redaction masks (JSON- and quote-escaped, backslash-doubled,
/// percent-encoded, base64 at each alignment, hex), each as UTF-8 and as UTF-16LE (a build graph or a report may use
/// either).
fn needles(secrets: &[String]) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = secrets
        .iter()
        .flat_map(|s| jbb_security::secret_forms(s))
        .flat_map(|f| {
            [
                f.as_bytes().to_vec(),
                f.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>(),
            ]
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

pub struct UnityAndroidAdapter {
    engine: AndroidEngine,
    timeout: Duration,
    over: Overrides,
}

impl UnityAndroidAdapter {
    pub fn new(engine: AndroidEngine) -> Self {
        Self {
            engine,
            timeout: DEFAULT_UNITY_TIMEOUT,
            over: Overrides::default(),
        }
    }

    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    /// The NDK the Editor builds IL2CPP with (default: the one the Unity Hub installed with the Editor, else the
    /// one the Editor is built against under the Unity SDK's `ndk/`, else the newest there).
    pub fn with_ndk(mut self, p: impl Into<PathBuf>) -> Self {
        self.over.ndk = Some(p.into());
        self
    }

    /// The Android SDK the Editor uses. It is NOT necessarily the worker's general Android SDK: the Editor checks
    /// its SDK with its own `sdkmanager` parser and installs what it believes missing through an elevated
    /// `sdkmanager`, so it needs a Unity-compatible one (default: the Hub's, next to the Editor).
    pub fn with_unity_sdk(mut self, p: impl Into<PathBuf>) -> Self {
        self.over.sdk = Some(p.into());
        self
    }

    /// The JDK the Editor uses (Unity 6 accepts only JDK 17; default: the Hub's OpenJDK, next to the Editor).
    pub fn with_unity_jdk(mut self, p: impl Into<PathBuf>) -> Self {
        self.over.jdk = Some(p.into());
        self
    }

    pub fn engine(&self) -> &AndroidEngine {
        &self.engine
    }

    fn cache_root(&self) -> PathBuf {
        self.engine.config().store_root.join("cache").join("unity")
    }

    /// The toolchain this Editor builds with, and whether it accepts it. `project` is the extracted project when
    /// known (its target API level must be installed). Nothing is installed or changed here: a toolchain the Editor
    /// would try to repair through an elevated `sdkmanager` is refused, with what the operator has to do.
    async fn tools(
        &self,
        ctx: &BuildContext,
        tool: &str,
        version: &str,
        project: Option<&Path>,
    ) -> Result<AndroidTools, BuildError> {
        let refuse = |m: String| BuildError::failed("preflight_failed", m);
        let editor = ctx
            .runner
            .tool_path(tool)
            .ok_or_else(|| refuse(format!("Unity Editor {version} is not configured on this worker")))?;
        let cfg = self.engine.config();
        let java_home = cfg.java_home.as_deref();
        let tools = android_tools::resolve(editor, &self.over, cfg.android_home.as_deref(), java_home, version)
            .map_err(refuse)?;
        if let Some(w) = cfg
            .gradle_user_home
            .as_deref()
            .and_then(|g| android_tools::long_path_warning(g, cfg!(windows)))
        {
            ctx.events.warn(&format!("unity-android: {w}")).await;
        }
        let target = project.and_then(android_tools::read_target_api);
        let report = android_tools::check(&tools, version, target);
        for w in &report.warnings {
            ctx.events.warn(&format!("unity-android: {w}")).await;
        }
        if !report.is_ok() {
            return Err(refuse(format!(
                "this worker's Android tools are not usable by Unity Editor {version}: {}",
                report.summary()
            )));
        }
        Ok(tools)
    }

    /// Reads and checks what the job asks of Unity; nothing here touches the disk.
    fn request(&self, ctx: &BuildContext, plan: &Plan) -> Result<(String, String), BuildError> {
        if plan.variant.flavor.is_some() {
            return Err(invalid(
                "Unity builds have no product flavors (remove android.flavor / build.flavor)",
            ));
        }
        if !matches!(plan.variant.build_type.as_str(), "release" | "debug") {
            return Err(invalid(format!(
                "a Unity Android build is `release` or `debug`, not `{}` (set android.buildType)",
                plan.variant.build_type
            )));
        }
        let version = ctx
            .job
            .manifest
            .unity
            .as_ref()
            .map(|u| u.project_version.clone())
            .ok_or_else(|| invalid("unity.projectVersion is required for Unity builds"))?;
        if !is_version(&version) {
            return Err(invalid(format!(
                "unity.projectVersion `{version}` is not an Editor version"
            )));
        }
        Ok((format!("{VERSIONED_PREFIX}{version}"), version))
    }

    /// The Editor tool key for the manifest's version, or the list of what this worker has.
    fn editor_tool(&self, ctx: &BuildContext, tool: &str, version: &str) -> Result<(), BuildError> {
        if ctx.runner.allows(tool) {
            return Ok(());
        }
        let have: Vec<String> = ctx
            .runner
            .tools_with_prefix(VERSIONED_PREFIX)
            .iter()
            .filter_map(|k| k.strip_prefix(VERSIONED_PREFIX).map(str::to_string))
            .collect();
        Err(BuildError::failed(
            "preflight_failed",
            format!(
                "Unity Editor {version} is not installed on this worker (installed: {}); install that exact version with Android Build Support",
                if have.is_empty() {
                    "none".to_string()
                } else {
                    have.join(", ")
                }
            ),
        ))
    }

    fn project_dir(ctx: &BuildContext, plan: &Plan) -> PathBuf {
        ctx.workspace.dir().join(&plan.project_dir)
    }

    /// The environment of the Editor: the engine's JDK/SDK/caches, the job's signing values, and the locations
    /// the exporter applies to the Editor's External Tools. The Editor's licence belongs to the user the agent
    /// runs as, so on Windows that user's profile variables are passed through instead of a worker-private one.
    fn env(&self, ctx: &BuildContext, signing: &Signing, tools: &AndroidTools) -> Vec<(String, String)> {
        let mut env = self.engine.gradle_env(ctx);
        let path = |p: &Path| strip_verbatim(p).to_string_lossy().into_owned();
        // The Editor's tools replace the engine's: its JDK first on PATH, and the variables Unity and the tools it
        // starts read (the later entry of a key wins).
        let java_bin = path(&tools.jdk.join("bin"));
        let old_path = env.iter().rev().find(|(k, _)| k == "PATH").map(|(_, v)| v.clone());
        env.push((
            "PATH".into(),
            match old_path.filter(|p| !p.is_empty()) {
                Some(p) => format!("{java_bin}{}{p}", if cfg!(windows) { ";" } else { ":" }),
                None => java_bin,
            },
        ));
        env.push(("JAVA_HOME".into(), path(&tools.jdk)));
        env.push(("ANDROID_HOME".into(), path(&tools.sdk)));
        env.push(("ANDROID_SDK_ROOT".into(), path(&tools.sdk)));
        env.push((unity_env::SDK.into(), path(&tools.sdk)));
        env.push((unity_env::JDK.into(), path(&tools.jdk)));
        if let Some(p) = &tools.ndk {
            env.push((unity_env::NDK.into(), path(p)));
        }
        env.extend(host_profile_env());
        env.extend(signing.env().iter().cloned());
        env
    }

    /// The run: Unity, then the result. The Library cache and the purge are the caller's.
    #[allow(clippy::too_many_arguments)] // one call site; the run's inputs are separate on purpose
    async fn run_editor(
        &self,
        ctx: &BuildContext,
        plan: &Plan,
        tool: &str,
        signing: &Signing,
        tools: &AndroidTools,
        staging: &Path,
        ended: &mut bool,
    ) -> Result<AndroidFiles, BuildError> {
        let project = Self::project_dir(ctx, plan);
        let project_arg = strip_verbatim(&project);
        let log = ctx.workspace.tmp_dir().join("unity.log");
        let result_file = ctx.workspace.tmp_dir().join("unity-result.json");
        let args = android_args(&AndroidRequest {
            project: &project_arg,
            output: &strip_verbatim(staging),
            log: &strip_verbatim(&log),
            result: &strip_verbatim(&result_file),
            version: &ctx.job.version,
            version_code: ctx.job.build_number,
            kind: match plan.output {
                AndroidOutput::Aab => "aab",
                AndroidOutput::Apk => "apk",
            },
            build_type: &plan.variant.build_type,
        });
        ctx.events
            .info(&format!(
                "unity-android: {} {} versionCode {} ({} {}, Unity {})",
                ctx.job.manifest.project.bundle_id,
                ctx.job.version,
                ctx.job.build_number,
                match plan.output {
                    AndroidOutput::Aab => "aab",
                    AndroidOutput::Apk => "apk",
                },
                plan.variant.build_type,
                editor_version(tool)
            ))
            .await;
        let run = EditorRun {
            tool,
            args,
            cwd: &plan.project_dir,
            timeout: self.timeout,
            env: self.env(ctx, signing, tools),
            log: &log,
            result_file: &result_file,
        };
        // The Library is only kept when the Editor exited by itself.
        run_editor(ctx, run, ended, &|r| {
            check_android_result(
                r,
                &ctx.job.manifest.project.bundle_id,
                &ctx.job.version,
                ctx.job.build_number,
            )
        })
        .await
    }
}

#[async_trait]
impl BuildAdapter for UnityAndroidAdapter {
    fn name(&self) -> &'static str {
        UNITY_ANDROID_ADAPTER_NAME
    }

    fn requires_snapshot(&self) -> bool {
        true
    }

    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let plan = self
            .engine
            .validate(ctx, Framework::Unity, UNITY_ANDROID_ADAPTER_NAME)
            .await?;
        let (tool, version) = self.request(ctx, &plan)?;
        self.editor_tool(ctx, &tool, &version)?;
        // The toolchain is judged before anything is built (the project's target API level, once it is extracted,
        // in `prepare`).
        self.tools(ctx, &tool, &version, None).await?;
        // The snapshot is not extracted yet: the project's own version is checked in `prepare`.
        Ok(())
    }

    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let plan = self.engine.plan(ctx)?;
        let (tool, version) = self.request(ctx, &plan)?;
        let project = Self::project_dir(ctx, &plan);
        // A project is never silently built with another Editor than its own.
        let actual = read_project_version(&project).map_err(unity_error)?;
        if actual != version {
            return Err(invalid(format!(
                "ProjectSettings/ProjectVersion.txt says Unity {actual} but the manifest (unity.projectVersion) says {version}"
            )));
        }
        self.tools(ctx, &tool, &version, Some(&project)).await?;
        install_exporter(ctx, &project).await?;
        ctx.events
            .info("unity-android: installed the exporter into the worker's copy of the project")
            .await;
        Ok(())
    }

    async fn cleanup_secrets(&self, ctx: &BuildContext) -> bool {
        // Runs from the pipeline, so it holds even when `build` was dropped half-way (timeout, cancellation).
        let Ok(plan) = self.engine.plan(ctx) else {
            return true;
        };
        let project = Self::project_dir(ctx, &plan);
        let passwords = self.engine.signing_passwords(ctx).await;
        scrub_project(&project, passwords.as_deref()).await
    }

    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let plan = self.engine.plan(ctx)?;
        let (tool, version) = self.request(ctx, &plan)?;
        self.editor_tool(ctx, &tool, &version)?;
        let project = Self::project_dir(ctx, &plan);
        // Again, with the project: nothing between preflight and now may have made the Editor run an elevated
        // `sdkmanager` (which would block a headless worker on a UAC prompt).
        let tools = self.tools(ctx, &tool, &version, Some(&project)).await?;
        let signing = self.engine.signing(ctx).await?;
        let staging = ctx.workspace.tmp_dir().join("unity-out");
        let _ = tokio::fs::remove_dir_all(&staging).await;
        tokio::fs::create_dir_all(&staging).await?;

        let cache = LibraryCache::new(&self.cache_root(), &ctx.job.project_id, &version, CacheTarget::Android);
        let warm = cache.restore(&project).await;
        ctx.events
            .info(if warm {
                "unity-android: reusing the cached Library (incremental import)"
            } else {
                "unity-android: no cached Library; this build imports every asset"
            })
            .await;

        let mut ended = false;
        let outcome = self
            .run_editor(ctx, &plan, &tool, &signing, &tools, &staging, &mut ended)
            .await;
        // Whatever happened, nothing Unity generated that could hold the signing values stays in the workspace.
        // The Editor's build graph and report record the player settings, passwords included.
        let passwords: Vec<String> = signing
            .env()
            .iter()
            .filter(|(k, _)| k == unity_env::STORE_PASSWORD || k == unity_env::KEY_PASSWORD)
            .map(|(_, v)| v.clone())
            .collect();
        let purged = scrub_project(&project, Some(&passwords)).await;
        if !purged {
            ctx.events
                .warn(
                    "unity-android: could not delete everything Unity generated that may hold the signing values; \
                     the Library is not kept for the next build",
                )
                .await;
            // Best effort: nothing that may hold signing values is moved into the persistent cache.
            let _ = tokio::fs::remove_dir_all(project.join("Library")).await;
        } else if ended {
            if cache.store(&project).await {
                ctx.events
                    .info("unity-android: kept the Library for the next build")
                    .await;
            }
        } else {
            let _ = tokio::fs::remove_dir_all(project.join("Library")).await;
        }
        let files = outcome?;

        let staged = |name: &str| staging.join(name);
        let is_file = |p: PathBuf| async move { tokio::fs::symlink_metadata(&p).await.is_ok_and(|m| m.is_file()) };
        if !is_file(staged(&files.artifact)).await {
            return Err(BuildError::failed(
                "build_failed",
                "the exporter reported an artifact that is not in its output directory",
            ));
        }
        let mapping = match &files.mapping {
            Some(n) if is_file(staged(n)).await => Some(staged(n)),
            Some(_) => {
                return Err(BuildError::failed(
                    "build_failed",
                    "the exporter reported a mapping file that is not in its output directory",
                ));
            }
            None => None,
        };
        let located = Located {
            artifact: staged(&files.artifact),
            mapping,
        };
        let mut artifacts = self.engine.collect_located(ctx, &plan, located, &signing).await?;
        if let Some(n) = &files.symbols
            && is_file(staged(n)).await
        {
            let name = format!(
                "{}-{}-{}.symbols.zip",
                ctx.job.project_id, ctx.job.version, ctx.job.build_number
            );
            let dest = ctx.workspace.out_dir().join(&name);
            move_into(&staged(n), &dest).await?;
            ctx.events
                .info(&format!("unity-android: keeping {name} with the aab"))
                .await;
            artifacts.items.push(ArtifactOutput {
                kind: ArtifactKind::Symbols,
                path: dest,
            });
        }
        Ok(artifacts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_library_is_moved_in_and_back_and_cold_start_is_not_an_error() {
        let d = tempfile::tempdir().unwrap();
        let cache = LibraryCache::new(&d.path().join("cache"), "p", "6000.0.1f1", CacheTarget::Android);
        let project = d.path().join("ws");
        std::fs::create_dir_all(&project).unwrap();
        assert!(!cache.restore(&project).await, "nothing cached yet");
        assert!(!cache.store(&project).await, "no Library was produced");

        std::fs::create_dir_all(project.join("Library/Bee/Android/Prj/launcher")).unwrap();
        std::fs::create_dir_all(project.join("Library/Artifacts")).unwrap();
        std::fs::write(project.join("Library/Artifacts/a"), b"imported").unwrap();
        std::fs::write(
            project.join("Library/Bee/Android/Prj/launcher/build.gradle"),
            b"storePassword 'x'",
        )
        .unwrap();
        purge_secret_bearing(&project).await;
        assert!(cache.store(&project).await);
        assert!(!project.join("Library").exists(), "moved, not copied");

        assert!(cache.restore(&project).await);
        assert_eq!(std::fs::read(project.join("Library/Artifacts/a")).unwrap(), b"imported");
        assert!(
            !project.join("Library/Bee/Android/Prj").exists(),
            "the generated Gradle project is gone"
        );
    }

    #[tokio::test]
    async fn a_library_in_the_snapshot_wins_and_the_cache_is_left_alone() {
        let d = tempfile::tempdir().unwrap();
        let cache = LibraryCache::new(&d.path().join("cache"), "p", "1.0f1", CacheTarget::Android);
        std::fs::create_dir_all(cache.library()).unwrap();
        std::fs::write(cache.library().join("kept"), b"k").unwrap();
        let project = d.path().join("ws");
        std::fs::create_dir_all(project.join("Library")).unwrap();
        assert!(!cache.restore(&project).await);
        assert!(cache.library().join("kept").exists());
    }

    #[tokio::test]
    async fn storing_replaces_an_older_library() {
        let d = tempfile::tempdir().unwrap();
        let cache = LibraryCache::new(&d.path().join("cache"), "p", "1.0f1", CacheTarget::Android);
        std::fs::create_dir_all(cache.library()).unwrap();
        std::fs::write(cache.library().join("old"), b"o").unwrap();
        let project = d.path().join("ws");
        std::fs::create_dir_all(project.join("Library")).unwrap();
        std::fs::write(project.join("Library/new"), b"n").unwrap();
        assert!(cache.store(&project).await);
        assert!(cache.library().join("new").exists() && !cache.library().join("old").exists());
    }

    #[tokio::test]
    async fn the_purge_removes_generated_gradle_and_temp_only() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        for dir in [
            "Library/Bee/Android/Prj/x",
            "Library/Bee/artifacts/Android/Gradle/launcher",
            "Temp/gradleOut",
            "Library/Artifacts",
            "Assets",
        ] {
            std::fs::create_dir_all(p.join(dir)).unwrap();
        }
        purge_secret_bearing(p).await;
        assert!(!p.join("Library/Bee/Android/Prj").exists() && !p.join("Temp").exists());
        assert!(!p.join("Library/Bee/artifacts/Android/Gradle").exists());
        assert!(p.join("Library/Artifacts").exists() && p.join("Assets").exists());
    }
}

#[cfg(test)]
mod scrub_tests {
    use super::*;

    fn write(p: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    #[tokio::test]
    async fn files_that_record_the_passwords_are_deleted_and_the_rest_of_the_cache_stays() {
        let d = tempfile::tempdir().unwrap();
        let lib = d.path().join("Library");
        // What the real Unity 6000.5 left behind in the cache after a signed build.
        write(&lib.join("Bee/Playerfb2a7493.dag"), b"..storePass=Store-Pw-4812-qk..");
        write(
            &lib.join("Bee/Playerfb2a7493-inputdata.json"),
            b"{\"keyaliasPass\":\"Key-Pw-9275-zr\"}",
        );
        write(
            &lib.join("Bee/artifacts/csharpactions/IntermediateFiles.txt_ri9j.info"),
            b"x Key-Pw-9275-zr y",
        );
        write(&lib.join("LastBuild.buildreport"), b"\x00Store-Pw-4812-qk");
        let wide: Vec<u8> = "Store-Pw-4812-qk".encode_utf16().flat_map(u16::to_le_bytes).collect();
        write(&lib.join("Bee/wide.dat"), &wide);
        write(&lib.join("Bee/artifacts/Android/lib.o"), b"Store-Pw-4812-qk"); // compiler output: not searched
        write(&lib.join("Bee/keep.json"), b"{\"nothing\":true}");
        write(&lib.join("Artifacts/ab/cd"), b"Store-Pw-4812-qk"); // the import cache is never searched
        let secrets = vec!["Store-Pw-4812-qk".to_string(), "Key-Pw-9275-zr".to_string()];
        assert!(scrub_secrets(d.path(), &secrets).await);
        for gone in [
            "Bee/Playerfb2a7493.dag",
            "Bee/Playerfb2a7493-inputdata.json",
            "Bee/artifacts/csharpactions/IntermediateFiles.txt_ri9j.info",
            "LastBuild.buildreport",
            "Bee/wide.dat",
        ] {
            assert!(!lib.join(gone).exists(), "{gone} still holds a password");
        }
        for kept in ["Bee/keep.json", "Bee/artifacts/Android/lib.o", "Artifacts/ab/cd"] {
            assert!(lib.join(kept).exists(), "{kept} was deleted");
        }
    }

    #[tokio::test]
    async fn a_password_with_quotes_and_backslashes_is_found_in_every_form_the_editor_writes_it() {
        let pw = r#"p"ss\w0rd-Zq81"#;
        let d = tempfile::tempdir().unwrap();
        let lib = d.path().join("Library");
        let json = jbb_security::secret_forms(pw);
        // A build graph (JSON string): `p\"ss\\w0rd-Zq81`.
        write(
            &lib.join("Bee/a.dag"),
            format!(
                "{{\"storePass\":\"{}\"}}",
                pw.replace('\\', "\\\\").replace('"', "\\\"")
            )
            .as_bytes(),
        );
        // A Gradle script (Java string): backslash-doubled and quote-escaped.
        write(
            &lib.join("Bee/b.gradle"),
            format!("storePassword '{}'", pw.replace('\\', "\\\\")).as_bytes(),
        );
        // Percent-encoded in a URL-like field.
        let pct = json.iter().find(|f| f.contains("%22")).expect("a percent form").clone();
        write(&lib.join("c.txt"), format!("x?pw={pct}").as_bytes());
        write(&lib.join("d.txt"), b"nothing here");
        assert!(scrub_secrets(d.path(), &[pw.to_string()]).await);
        for gone in ["Bee/a.dag", "Bee/b.gradle", "c.txt"] {
            assert!(
                !lib.join(gone).exists(),
                "{gone} still holds the password in an escaped form"
            );
        }
        assert!(lib.join("d.txt").exists());
        // The raw-only search of the old code would have kept the first two files.
        assert!(!contains(b"{\"p\\\"ss\\\\w0rd-Zq81\"}", pw.as_bytes()));
    }

    #[tokio::test]
    async fn the_cleanup_of_a_dropped_build_purges_the_gradle_project_and_the_library_files_or_the_whole_library() {
        let pw = "Store-Pw-4812-qk";
        let make = |d: &Path| {
            write(
                &d.join("Library/Bee/Android/Prj/launcher/build.gradle"),
                format!("storePassword '{pw}'").as_bytes(),
            );
            write(&d.join("Library/Bee/a.dag"), pw.as_bytes());
            write(&d.join("Library/Bee/keep.json"), b"{}");
        };
        let d = tempfile::tempdir().unwrap();
        make(d.path());
        assert!(scrub_project(d.path(), Some(&[pw.to_string()])).await);
        assert!(!d.path().join("Library/Bee/Android/Prj").exists());
        assert!(!d.path().join("Library/Bee/a.dag").exists());
        assert!(d.path().join("Library/Bee/keep.json").exists());
        // Passwords that cannot be read: the whole Library goes.
        let d = tempfile::tempdir().unwrap();
        make(d.path());
        assert!(scrub_project(d.path(), None).await);
        assert!(!d.path().join("Library").exists());
        // Nothing was ever generated: clean.
        assert!(scrub_project(tempfile::tempdir().unwrap().path(), None).await);
    }

    #[tokio::test]
    async fn no_secrets_or_no_library_is_a_clean_scrub() {
        let d = tempfile::tempdir().unwrap();
        assert!(scrub_secrets(d.path(), &["x-secret".into()]).await);
        write(&d.path().join("Library/a.txt"), b"hello");
        assert!(scrub_secrets(d.path(), &[]).await);
        assert!(d.path().join("Library/a.txt").exists());
    }
}

#[cfg(test)]
mod fail_closed_tests {
    use super::*;

    fn project_with_gradle(d: &Path) -> PathBuf {
        let project = d.join("ws");
        std::fs::create_dir_all(project.join("Library/Bee/Android/Prj/launcher")).unwrap();
        std::fs::create_dir_all(project.join("Library/Artifacts")).unwrap();
        std::fs::write(
            project.join("Library/Bee/Android/Prj/launcher/build.gradle"),
            b"storePassword 'hunter2hunter2'",
        )
        .unwrap();
        project
    }

    #[tokio::test]
    async fn a_failing_purge_reports_failure_and_store_refuses_the_library() {
        let d = tempfile::tempdir().unwrap();
        let project = project_with_gradle(d.path());
        let calls = std::sync::atomic::AtomicU32::new(0);
        let fail = |_: &Path| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(std::io::Error::other("locked"))
        };
        assert!(!purge_with(&project, &fail, 3, Duration::from_millis(1)).await);
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 3, "retried");
        let cache = LibraryCache::new(&d.path().join("cache"), "p", "1.0f1", CacheTarget::Android);
        assert!(
            !cache.store(&project).await,
            "store must refuse while the Gradle project exists"
        );
        assert!(project.join("Library/Bee/Android/Prj/launcher/build.gradle").exists());
        assert!(!cache.library().exists(), "nothing reached the persistent cache");
    }

    #[tokio::test]
    async fn a_purge_that_succeeds_on_a_retry_is_a_success() {
        let d = tempfile::tempdir().unwrap();
        let project = project_with_gradle(d.path());
        let n = std::sync::atomic::AtomicU32::new(0);
        let flaky = |p: &Path| {
            if n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                Err(std::io::Error::other("locked"))
            } else {
                std::fs::remove_dir_all(p)
            }
        };
        assert!(purge_with(&project, &flaky, 4, Duration::from_millis(1)).await);
        assert!(!project.join("Library/Bee/Android/Prj").exists());
    }

    #[tokio::test]
    async fn store_refuses_when_temp_remains_even_without_a_purge_call() {
        let d = tempfile::tempdir().unwrap();
        let project = d.path().join("ws");
        std::fs::create_dir_all(project.join("Library/Artifacts")).unwrap();
        std::fs::create_dir_all(project.join("Temp")).unwrap();
        let cache = LibraryCache::new(&d.path().join("cache"), "p", "1.0f1", CacheTarget::Android);
        assert!(!cache.store(&project).await);
        assert!(project.join("Library").exists());
    }
}
