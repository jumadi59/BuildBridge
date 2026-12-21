//! `export-ios` on a Windows (or any) worker: the worker runs the Unity Editor in batch mode on the project snapshot
//! and publishes the exported Xcode project as an `xcode-project` artifact. The Mac then builds that project as an
//! ordinary Unity iOS job; nothing here builds, signs or uploads anything.
//!
//! * Registered as an exporter ([`jbb_orchestrator::AdapterRegistry::register_exporter`]), never as a build adapter:
//!   the worker does not become an iOS builder and gets no distribution.
//! * The manifest is the iOS Unity manifest unchanged (`source.mode: unity-export`); for this adapter the snapshot is
//!   the Unity project. Its `unity.projectVersion` must equal `ProjectSettings/ProjectVersion.txt` and name an Editor
//!   registered as `unity@<version>`; a project is never silently built with another Editor.
//! * No secrets: the Editor gets a dedicated environment with no signing values and no Android toolchain variables
//!   (only the Windows profile variables its licence needs), and the manifest's `signing.*` is ignored. Apple
//!   credentials never exist on this worker.
//! * The exporter script is written by the worker into its own copy of the project on every run.
//! * The exporter needs a build number; the placeholder it gets is not what ships (see
//!   [`jbb_unity_editor::IOS_EXPORT_PLACEHOLDER_BUILD`]) and the result must show it.
//! * The Library cache is keyed by project, Editor version and target, so an Android build of the same project does
//!   not thrash it. `Temp` and `Logs` are deleted after every run, before the Library is kept.
//! * Trust: the exported project holds Mach-O binaries (il2cpp, bee_backend) that the Mac executes during
//!   `xcodebuild`, so this worker sits inside the Mac's trust boundary.

use async_trait::async_trait;
use jbb_core::{EXPORT_IOS_TIMEOUT, Framework, Platform, Target};
use jbb_orchestrator::{
    ArtifactKind, ArtifactOutput, Artifacts, BuildAdapter, BuildContext, BuildError, strip_verbatim,
};
use jbb_unity_editor::{
    IOS_EXPORT_PLACEHOLDER_BUILD, VERSIONED_PREFIX, check_ios_export_result, ios_args, ios_support_dir, is_version,
    read_project_version,
};
use jbb_unity_worker::{
    CacheTarget, EditorRun, IOS_EXPORT_GENERATED_DIRS, LibraryCache, PURGE_ATTEMPTS, PURGE_RETRY_DELAY, editor_version,
    install_exporter, purge_dirs, run_editor, unity_error,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const UNITY_IOS_EXPORT_ADAPTER_NAME: &str = "unity-ios-export";
/// Name of the published artifact.
pub const ARTIFACT_NAME: &str = "xcode-project.tar.zst";
/// The snapshot is extracted into `<workspace>/src`.
const SRC: &str = "src";
/// The environment names that must never reach the Editor of an export: the Android signing values and toolchain
/// (the Editor of an Android build gets them, an iOS export has no use for them).
pub const FORBIDDEN_ENV_PREFIXES: [&str; 4] = ["JBB_", "ANDROID_", "JAVA_", "GRADLE_"];

fn invalid(msg: impl Into<String>) -> BuildError {
    BuildError::Invalid(msg.into())
}

/// The Editor's environment. The runner clears the environment of every process, so this is everything the Editor
/// sees: a system `PATH`, locale and temp directory, the user's `HOME`/`USER` and (Windows) the profile variables its
/// licence needs. `lookup` reads the worker's own environment; `windows` selects the system path and the profile
/// variables (both parameters so the choice is testable on every host).
pub fn export_env(scratch: &str, windows: bool, lookup: &dyn Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let path = if windows {
        let root = lookup("SystemRoot").unwrap_or_else(|| "C:\\Windows".to_string());
        format!("{root}\\System32")
    } else {
        "/usr/bin:/bin:/usr/sbin:/sbin".to_string()
    };
    let mut env = vec![
        ("PATH".to_string(), path),
        ("LANG".to_string(), "en_US.UTF-8".to_string()),
        ("CI".to_string(), "true".to_string()),
        ("TMPDIR".to_string(), scratch.to_string()),
    ];
    for key in ["HOME", "USER"] {
        if let Some(v) = lookup(key) {
            env.push((key.to_string(), v));
        }
    }
    env.extend(jbb_unity_worker::profile_env(windows, lookup));
    env
}

pub struct UnityIosExportAdapter {
    cache_root: PathBuf,
    timeout: Duration,
}

impl UnityIosExportAdapter {
    /// `cache_root`: where Library caches are kept (`<data-dir>/cache/unity`, shared with the Android adapter; the
    /// keys differ by target).
    pub fn new(cache_root: impl Into<PathBuf>) -> Self {
        Self {
            cache_root: cache_root.into(),
            timeout: EXPORT_IOS_TIMEOUT,
        }
    }

    /// The Editor's run limit (default: the one value the worker and the client agree on).
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    /// The Editor version the manifest asks for and its tool key. Touches nothing.
    fn request(ctx: &BuildContext) -> Result<(String, String), BuildError> {
        let m = &ctx.job.manifest;
        if ctx.job.target != Target::ExportIos {
            return Err(invalid(format!(
                "the {UNITY_IOS_EXPORT_ADAPTER_NAME} adapter runs `export-ios` jobs, not `{}`",
                ctx.job.target.as_str()
            )));
        }
        if m.project.framework != Framework::Unity || m.build.platform != Platform::Ios {
            return Err(invalid(format!(
                "the {UNITY_IOS_EXPORT_ADAPTER_NAME} adapter exports Unity projects for iOS, not {} on {}",
                m.project.framework,
                m.build.platform.as_str()
            )));
        }
        match &ctx.job.adapter_options {
            serde_json::Value::Null => {}
            serde_json::Value::Object(o) if o.is_empty() => {}
            _ => {
                return Err(invalid(format!(
                    "the {UNITY_IOS_EXPORT_ADAPTER_NAME} adapter takes no adapter options"
                )));
            }
        }
        let version = m
            .unity
            .as_ref()
            .map(|u| u.project_version.clone())
            .ok_or_else(|| invalid("unity.projectVersion is required for Unity exports"))?;
        if !is_version(&version) {
            return Err(invalid(format!(
                "unity.projectVersion `{version}` is not an Editor version"
            )));
        }
        let entry = m.build.entry.trim_start_matches("./").trim_end_matches('/');
        if !entry.ends_with(".xcodeproj") || entry.contains(['/', '\\']) {
            return Err(invalid(format!(
                "build.entry `{}` must be the name of the exported Xcode project (for example `Unity-iPhone.xcodeproj`)",
                m.build.entry
            )));
        }
        if ctx.job.version.trim().is_empty() {
            return Err(invalid("the export needs a version"));
        }
        Ok((format!("{VERSIONED_PREFIX}{version}"), version))
    }

    fn editor_tool(ctx: &BuildContext, tool: &str, version: &str) -> Result<(), BuildError> {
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
                "Unity Editor {version} is not installed on this worker (installed: {}); install that exact version with iOS Build Support",
                if have.is_empty() {
                    "none".to_string()
                } else {
                    have.join(", ")
                }
            ),
        ))
    }

    fn project_dir(ctx: &BuildContext) -> PathBuf {
        ctx.workspace.dir().join(SRC)
    }

    fn cache(&self, ctx: &BuildContext, version: &str) -> LibraryCache {
        LibraryCache::new(&self.cache_root, &ctx.job.project_id, version, CacheTarget::IosExport)
    }

    async fn run(
        &self,
        ctx: &BuildContext,
        tool: &str,
        staging: &Path,
        ended: &mut bool,
    ) -> Result<String, BuildError> {
        let project = Self::project_dir(ctx);
        let project_arg = strip_verbatim(&project);
        let log = ctx.workspace.tmp_dir().join("unity.log");
        let result_file = ctx.workspace.tmp_dir().join("unity-result.json");
        let args = ios_args(
            &project_arg,
            &strip_verbatim(staging),
            &ctx.job.version,
            IOS_EXPORT_PLACEHOLDER_BUILD,
            &strip_verbatim(&log),
            &strip_verbatim(&result_file),
        );
        ctx.events
            .info(&format!(
                "unity-ios-export: {} {} (Unity {}, Xcode project export; the build number is chosen by the Mac)",
                ctx.job.manifest.project.bundle_id,
                ctx.job.version,
                editor_version(tool)
            ))
            .await;
        let scratch = ctx.workspace.scratch_dir().to_string_lossy().into_owned();
        let run = EditorRun {
            tool,
            args,
            cwd: SRC,
            timeout: self.timeout,
            env: export_env(&scratch, cfg!(windows), &|k| std::env::var(k).ok()),
            log: &log,
            result_file: &result_file,
        };
        run_editor(ctx, run, ended, &|r| {
            check_ios_export_result(r, &ctx.job.manifest.project.bundle_id, &ctx.job.manifest.build.entry)
        })
        .await
    }
}

/// Packs the export root. Isolated so the archive format can be tightened in one place.
async fn pack_export(dir: &Path, out: &Path) -> Result<jbb_transfer::ExportReport, BuildError> {
    let (dir, out) = (dir.to_path_buf(), out.to_path_buf());
    tokio::task::spawn_blocking(move || {
        jbb_transfer::pack_xcode_export(&dir, &out, &jbb_transfer::PackOptions::default())
    })
    .await
    .map_err(|e| BuildError::failed("build_failed", format!("packing task failed: {e}")))?
    .map(|(_, report)| report)
    .map_err(|e| BuildError::failed("build_failed", format!("cannot package the Xcode project: {e}")))
}

#[async_trait]
impl BuildAdapter for UnityIosExportAdapter {
    fn name(&self) -> &'static str {
        UNITY_IOS_EXPORT_ADAPTER_NAME
    }

    fn requires_snapshot(&self) -> bool {
        true
    }

    fn timeout(&self) -> Option<Duration> {
        Some(self.timeout)
    }

    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let (tool, version) = Self::request(ctx)?;
        Self::editor_tool(ctx, &tool, &version)?;
        // The snapshot is not extracted yet: the project's own version is checked in `prepare`.
        if let Some(editor) = ctx.runner.tool_path(&tool)
            && ios_support_dir(editor).is_none()
            && looks_like_hub_editor(editor)
        {
            return Err(BuildError::failed(
                "preflight_failed",
                format!(
                    "Unity Editor {version} on this worker has no iOS Build Support module; add it in the Unity Hub (Installs, Add modules, iOS Build Support). Nothing is installed automatically."
                ),
            ));
        }
        Ok(())
    }

    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let (_, version) = Self::request(ctx)?;
        let project = Self::project_dir(ctx);
        // A project is never silently built with another Editor than its own.
        let actual = read_project_version(&project).map_err(unity_error)?;
        if actual != version {
            return Err(invalid(format!(
                "ProjectSettings/ProjectVersion.txt says Unity {actual} but the manifest (unity.projectVersion) says {version}"
            )));
        }
        install_exporter(ctx, &project).await?;
        ctx.events
            .info("unity-ios-export: installed the exporter into the worker's copy of the project")
            .await;
        Ok(())
    }

    async fn cleanup_secrets(&self, ctx: &BuildContext) -> bool {
        // There are no secrets in an export; this only makes sure the editor's scratch never stays in a retained
        // workspace (it runs even when `build` was dropped by a timeout or a cancel).
        purge_dirs(
            &Self::project_dir(ctx),
            &IOS_EXPORT_GENERATED_DIRS,
            &|p| std::fs::remove_dir_all(p),
            PURGE_ATTEMPTS,
            PURGE_RETRY_DELAY,
        )
        .await
    }

    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let (tool, version) = Self::request(ctx)?;
        Self::editor_tool(ctx, &tool, &version)?;
        let project = Self::project_dir(ctx);
        let staging = ctx.workspace.tmp_dir().join("unity-ios-export");
        let _ = tokio::fs::remove_dir_all(&staging).await;
        tokio::fs::create_dir_all(&staging).await?;

        let cache = self.cache(ctx, &version);
        let warm = cache.restore(&project).await;
        ctx.events
            .info(if warm {
                "unity-ios-export: reusing the cached Library (incremental import)"
            } else {
                "unity-ios-export: no cached Library; this export imports every asset"
            })
            .await;

        let mut ended = false;
        let outcome = self.run(ctx, &tool, &staging, &mut ended).await;
        // Whatever happened, the editor's scratch does not stay and is never kept with the Library.
        let purged = purge_dirs(
            &project,
            &IOS_EXPORT_GENERATED_DIRS,
            &|p| std::fs::remove_dir_all(p),
            PURGE_ATTEMPTS,
            PURGE_RETRY_DELAY,
        )
        .await;
        if purged && ended {
            if cache.store(&project).await {
                ctx.events
                    .info("unity-ios-export: kept the Library for the next export")
                    .await;
            }
        } else {
            let _ = tokio::fs::remove_dir_all(project.join("Library")).await;
        }
        let name = outcome?;

        let exported = staging.join(&name);
        if !tokio::fs::symlink_metadata(&exported).await.is_ok_and(|m| m.is_dir()) {
            return Err(BuildError::failed(
                "build_failed",
                "the exporter reported an Xcode project that is not in its output directory",
            ));
        }
        let out = ctx.workspace.out_dir().join(ARTIFACT_NAME);
        let report = pack_export(&staging, &out).await?;
        ctx.events
            .info(&format!(
                "unity-ios-export: {} files marked executable, {} scripts with CRLF line endings rewritten to LF",
                report.executables.len(),
                report.crlf_normalised.len()
            ))
            .await;
        for path in report.crlf_normalised.iter().take(20) {
            ctx.events
                .info(&format!("unity-ios-export: normalised line endings of {path}"))
                .await;
        }
        ctx.events
            .info(&format!("unity-ios-export: packed {name} as {ARTIFACT_NAME}"))
            .await;
        Ok(Artifacts {
            items: vec![ArtifactOutput {
                kind: ArtifactKind::XcodeProject,
                path: out,
            }],
        })
    }
}

/// Whether `editor` sits in a Unity Hub layout, where a missing iOS module is knowable. An Editor anywhere else (a
/// test double, a custom install) has no module directory to probe, so it is not refused for lacking one.
fn looks_like_hub_editor(editor: &Path) -> bool {
    editor.parent().is_some_and(|d| d.join("Data").is_dir())
        || editor.ancestors().any(|a| a.extension().is_some_and(|e| e == "app"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process environment that has planted signing and toolchain values under every name there is.
    fn planted(k: &str) -> Option<String> {
        Some(format!("planted-{k}"))
    }

    fn names(env: &[(String, String)]) -> Vec<&str> {
        env.iter().map(|(k, _)| k.as_str()).collect()
    }

    #[test]
    fn the_export_environment_carries_no_signing_and_no_android_toolchain() {
        for windows in [false, true] {
            let env = export_env("/scratch", windows, &planted);
            for (k, v) in &env {
                let upper = k.to_ascii_uppercase();
                assert!(
                    FORBIDDEN_ENV_PREFIXES.iter().all(|p| !upper.starts_with(p))
                        && !upper.contains("PASSWORD")
                        && !upper.contains("KEYSTORE"),
                    "{k} reached the export environment (windows: {windows})"
                );
                assert!(!v.contains("JBB_ANDROID"), "{k}={v}");
            }
            assert!(names(&env).contains(&"PATH") && names(&env).contains(&"TMPDIR"));
        }
    }

    #[test]
    fn the_windows_profile_variables_are_passed_on_windows_only() {
        let off = export_env("/s", false, &planted);
        assert!(!names(&off).contains(&"USERPROFILE") && !names(&off).contains(&"LOCALAPPDATA"));
        let on = export_env("/s", true, &planted);
        for k in ["USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
            assert!(names(&on).contains(&k), "{k} missing: {:?}", names(&on));
        }
        // The system PATH follows the flag, not the host the test runs on.
        let path = |env: &[(String, String)]| env.iter().find(|(k, _)| k == "PATH").unwrap().1.clone();
        assert!(path(&on).contains("System32") && !path(&on).contains("/usr/bin"));
        assert!(path(&off).contains("/usr/bin") && !path(&off).contains("System32"));
    }

    #[test]
    fn the_export_runs_with_the_agreed_timeout_unless_told_otherwise() {
        let a = UnityIosExportAdapter::new("/cache");
        assert_eq!(a.timeout(), Some(EXPORT_IOS_TIMEOUT));
        let b = UnityIosExportAdapter::new("/cache").with_timeout(Duration::from_secs(5));
        assert_eq!(b.timeout(), Some(Duration::from_secs(5)));
    }

    #[test]
    fn only_hub_shaped_editors_are_judged_for_the_ios_module() {
        let d = tempfile::tempdir().unwrap();
        // A bare executable (a test double, a custom install): nothing to probe.
        let bare = d.path().join("Unity");
        assert!(!looks_like_hub_editor(&bare));
        // A Hub layout without the module is known to lack it.
        std::fs::create_dir_all(d.path().join("Editor/Data")).unwrap();
        assert!(looks_like_hub_editor(&d.path().join("Editor/Unity.exe")));
        assert!(looks_like_hub_editor(Path::new(
            "/Applications/Unity/Hub/Editor/6000.0.1f1/Unity.app/Contents/MacOS/Unity"
        )));
    }
}
