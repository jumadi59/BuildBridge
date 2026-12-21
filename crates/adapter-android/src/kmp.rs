//! Kotlin Multiplatform on Android: the Android application module of a KMP project (`androidApp`, `composeApp`,
//! `app`: whatever `android.module` names) built by Gradle with `:<module>:bundleRelease` / `assembleRelease`,
//! signed with the worker's keystore and verified by the shared Android engine.
//!
//! What this adds to the plain Gradle adapter is what a KMP repository needs on a worker:
//!
//! * the JDK: the one the project pins (`gradle/gradle-daemon-jvm.properties`, `.java-version`) or the manifest's
//!   `toolchain.jdk`, taken from the worker's JDK directory (`java@<major>`), else the worker's default JDK;
//! * `local.properties` is machine specific (`sdk.dir=C\:\Users\...` of whoever committed it): it is deleted and
//!   replaced by one that points to the worker's SDK;
//! * advice on the Gradle/JDK combination, from the wrapper properties.
//!
//! No iOS pieces are involved: nothing here knows CocoaPods, Xcode or an Apple SDK.

use crate::{AndroidEngine, Plan};
use async_trait::async_trait;
use jbb_adapter_kmp::{max_jdk_for_gradle, parse_jdk_pin, parse_wrapper_properties, wanted_jdk};
use jbb_core::Framework;
use jbb_orchestrator::{Artifacts, BuildAdapter, BuildContext, BuildError, strip_verbatim};
use std::path::{Path, PathBuf};

pub const KMP_ANDROID_ADAPTER_NAME: &str = "kmp-android";
/// Prefix of the allowlist keys of the worker's per-version `java` launchers (`java@17`).
pub const JAVA_VERSIONED_PREFIX: &str = "java@";
const LOCAL_PROPERTIES: &str = "local.properties";

fn invalid(msg: impl Into<String>) -> BuildError {
    BuildError::Invalid(msg.into())
}

/// The `local.properties` the worker writes: the SDK as a forward-slash path (valid on every OS). `None` when the
/// path could not be written as one properties line.
pub fn local_properties(sdk: &Path) -> Option<String> {
    let p = strip_verbatim(sdk).to_string_lossy().replace('\\', "/");
    // A newline would start a second property; a leading blank would be dropped by the parser.
    if p.is_empty() || p.contains(['\n', '\r']) || p.starts_with(char::is_whitespace) {
        return None;
    }
    Some(format!("sdk.dir={p}\n"))
}

/// The JDK a build runs on: its major (None: the worker's default) and the engine that uses it.
struct Chosen {
    engine: AndroidEngine,
    major: Option<u32>,
}

impl Chosen {
    fn label(&self) -> String {
        self.major
            .map_or_else(|| "the worker's default JDK".to_string(), |m| format!("JDK {m}"))
    }
}

pub struct KmpAndroidAdapter {
    engine: AndroidEngine,
}

impl KmpAndroidAdapter {
    pub fn new(engine: AndroidEngine) -> Self {
        Self { engine }
    }

    pub fn engine(&self) -> &AndroidEngine {
        &self.engine
    }

    /// The engine to build with: on the JDK the project or manifest asks for, or the worker's default one.
    async fn choose_jdk(&self, ctx: &BuildContext, plan: &Plan) -> Result<Chosen, BuildError> {
        let project = ctx.workspace.dir().join(&plan.project_dir);
        let read = |rel: &str| {
            let p = project.join(rel);
            async move { tokio::fs::read_to_string(p).await.ok() }
        };
        let pin = parse_jdk_pin(
            read("gradle/gradle-daemon-jvm.properties").await.as_deref(),
            read(".java-version").await.as_deref(),
        );
        let wanted = wanted_jdk(ctx.job.manifest.toolchain.jdk.as_deref(), pin).map_err(invalid)?;
        let Some(major) = wanted else {
            return Ok(Chosen {
                engine: self.engine.clone(),
                major: None,
            });
        };
        let key = format!("{JAVA_VERSIONED_PREFIX}{major}");
        let Some(java) = ctx.runner.tool_path(&key).map(Path::to_path_buf) else {
            let installed: Vec<String> = ctx
                .runner
                .tools_with_prefix(JAVA_VERSIONED_PREFIX)
                .iter()
                .filter_map(|k| k.strip_prefix(JAVA_VERSIONED_PREFIX).map(str::to_string))
                .collect();
            return Err(BuildError::failed(
                "preflight_failed",
                format!(
                    "JDK {major} is not installed on this worker (installed: {})",
                    if installed.is_empty() {
                        "none".to_string()
                    } else {
                        installed.join(", ")
                    }
                ),
            ));
        };
        // `<home>/bin/java`.
        let home: PathBuf = java
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                BuildError::failed(
                    "preflight_failed",
                    format!("`{key}` is not a path of the form <JAVA_HOME>/bin/java"),
                )
            })?;
        Ok(Chosen {
            engine: self.engine.with_jdk(key, home),
            major: Some(major),
        })
    }

    /// Deletes the uploaded `local.properties` (project directory and repository root) and writes the worker's.
    async fn fix_local_properties(&self, ctx: &BuildContext, plan: &Plan) -> Result<(), BuildError> {
        let project = ctx.workspace.dir().join(&plan.project_dir);
        let ours = match &self.engine.config().android_home {
            Some(sdk) => Some(
                local_properties(sdk)
                    .ok_or_else(|| invalid("the worker's Android SDK path cannot be written to local.properties"))?,
            ),
            None => None,
        };
        let mut removed = false;
        for dir in [project.clone(), ctx.workspace.dir().join("src")] {
            let file = dir.join(LOCAL_PROPERTIES);
            // The worker's own file from an earlier step of this job stays.
            if let Some(text) = &ours
                && tokio::fs::read_to_string(&file).await.is_ok_and(|t| &t == text)
            {
                continue;
            }
            if tokio::fs::symlink_metadata(&file).await.is_ok_and(|m| !m.is_dir())
                && tokio::fs::remove_file(&file).await.is_ok()
            {
                removed = true;
            }
        }
        if removed {
            ctx.events
                .info("kmp-android: removed the uploaded local.properties (machine-specific)")
                .await;
        }
        if let Some(text) = ours {
            tokio::fs::write(project.join(LOCAL_PROPERTIES), text).await?;
        }
        Ok(())
    }

    /// Everything that must hold before Gradle runs; returns the init script path.
    async fn prepare_all(&self, ctx: &BuildContext, plan: &Plan) -> Result<String, BuildError> {
        let init = self.engine.prepare_workspace(ctx, plan).await?;
        self.fix_local_properties(ctx, plan).await?;
        Ok(init)
    }
}

#[async_trait]
impl BuildAdapter for KmpAndroidAdapter {
    fn name(&self) -> &'static str {
        KMP_ANDROID_ADAPTER_NAME
    }

    fn requires_snapshot(&self) -> bool {
        true
    }

    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let plan = self
            .engine
            .validate(ctx, Framework::Kmp, KMP_ANDROID_ADAPTER_NAME)
            .await?;
        // The JDK may only be known once the snapshot is there; validate runs after extraction.
        let jdk = self.choose_jdk(ctx, &plan).await?;
        ctx.events
            .info(&format!(
                "{KMP_ANDROID_ADAPTER_NAME}: {} {} versionCode {} ({}, {})",
                ctx.job.manifest.project.bundle_id,
                ctx.job.version,
                ctx.job.build_number,
                plan.task(),
                jdk.label()
            ))
            .await;
        Ok(())
    }

    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let plan = self.engine.plan(ctx)?;
        self.prepare_all(ctx, &plan).await?;
        let jdk = self.choose_jdk(ctx, &plan).await?;
        let wrapper = tokio::fs::read_to_string(
            ctx.workspace
                .dir()
                .join(&plan.project_dir)
                .join("gradle/wrapper/gradle-wrapper.properties"),
        )
        .await
        .ok()
        .and_then(|t| parse_wrapper_properties(&t));
        let Some(w) = wrapper else {
            ctx.events
                .warn("kmp-android: gradle/wrapper/gradle-wrapper.properties is missing or has no distributionUrl")
                .await;
            return Ok(());
        };
        if let Some(g) = &w.gradle_version {
            ctx.events.info(&format!("kmp-android: Gradle {g}")).await;
        }
        if !w.has_sha256 {
            ctx.events
                .warn("kmp-android: gradle-wrapper.properties has no distributionSha256Sum; the Gradle download is not pinned")
                .await;
        }
        if let (Some(g), Some(m)) = (w.gradle_version.as_deref(), jdk.major)
            && let Some(max) = max_jdk_for_gradle(g)
            && m > max
        {
            ctx.events
                .warn(&format!(
                    "kmp-android: Gradle {g} supports JDK up to {max}, but JDK {m} was selected"
                ))
                .await;
        }
        Ok(())
    }

    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let plan = self.engine.plan(ctx)?;
        let jdk = self.choose_jdk(ctx, &plan).await?;
        let init = self.prepare_all(ctx, &plan).await?;
        let signing = jdk.engine.signing(ctx).await?;
        ctx.events
            .info(&format!("kmp-android: building with {}", jdk.label()))
            .await;
        jdk.engine.run_gradle(ctx, &plan, &init, &signing).await?;
        jdk.engine.collect(ctx, &plan, &plan.build_dir(ctx), &signing).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_properties_points_at_the_sdk_with_forward_slashes() {
        assert_eq!(
            local_properties(Path::new(r"C:\Users\w\AppData\Local\Android\Sdk")).unwrap(),
            "sdk.dir=C:/Users/w/AppData/Local/Android/Sdk\n"
        );
        assert_eq!(
            local_properties(Path::new("/opt/android-sdk")).unwrap(),
            "sdk.dir=/opt/android-sdk\n"
        );
    }

    #[test]
    fn a_path_that_would_break_the_properties_line_is_refused() {
        assert!(local_properties(Path::new("/sdk\nsdk.dir=/evil")).is_none());
        assert!(local_properties(Path::new(" /sdk")).is_none());
        assert!(local_properties(Path::new("")).is_none());
    }
}
