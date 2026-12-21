//! Kotlin Multiplatform adapter (direct integration).
//!
//! The Xcode project already runs `./gradlew :<module>:embedAndSignAppleFrameworkForXcode` in a Run Script
//! phase; this adapter never adds a second script. It prepares what that script needs on the worker (a pinned
//! JDK as `JAVA_HOME`, an executable `gradlew` with Unix line endings, a shared Gradle cache, optionally an
//! Android SDK), checks compatibility, then archives/exports through the shared native engine with that
//! environment. CocoaPods/SPM integration is refused until fixtures exist (spec §4 KMP).

use async_trait::async_trait;
use jbb_adapter_native_ios::NativeIosAdapter;
use jbb_config::DependencyMode;
use jbb_core::Framework;
use jbb_orchestrator::{Artifacts, BuildAdapter, BuildContext, BuildError, join_path_dirs};
use std::path::{Path, PathBuf};

pub const ADAPTER_NAME: &str = "kmp";
/// Allowlist-map keys that carry directories (not executables): the default `JAVA_HOME`, versioned ones
/// (`jdk@17`), the shared Gradle user home and the Android SDK.
pub const JDK_TOOL: &str = "jdk";
pub const JDK_PREFIX: &str = "jdk@";
pub const GRADLE_HOME_TOOL: &str = "gradle-home";
pub const ANDROID_SDK_TOOL: &str = "android-sdk";

pub struct KmpAdapter {
    inner: NativeIosAdapter,
    path_dirs: Vec<PathBuf>,
}

impl KmpAdapter {
    pub fn new(engine: NativeIosAdapter) -> Self {
        Self {
            inner: engine.for_framework(Framework::Kmp, ADAPTER_NAME),
            path_dirs: Vec::new(),
        }
    }

    /// Extra directories on `PATH` for the Gradle run script (e.g. `/opt/homebrew/bin`).
    pub fn with_path_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.path_dirs = dirs;
        self
    }
}

fn invalid(msg: impl Into<String>) -> BuildError {
    BuildError::Invalid(msg.into())
}

// ---- pure helpers -----------------------------------------------------------------------------

/// Major Java version of `17`, `17.0.9`, `1.8.0_392` (-> 8), `21-ea`.
pub fn jdk_major(v: &str) -> Option<u32> {
    let v = v.trim();
    let mut parts = v.split(['.', '-', '+', '_']);
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 {
        parts.next()?.parse().ok()
    } else {
        Some(first)
    }
    .filter(|m| (6..=99).contains(m))
}

/// The JDK a project pins: Gradle's `gradle/gradle-daemon-jvm.properties` (`toolchainVersion=17`) or `.java-version`.
pub fn parse_jdk_pin(daemon_props: Option<&str>, java_version_file: Option<&str>) -> Option<u32> {
    let from_props = daemon_props.and_then(|t| {
        t.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == "toolchainVersion").then(|| jdk_major(v))?
        })
    });
    from_props.or_else(|| java_version_file.and_then(|t| t.lines().next()).and_then(jdk_major))
}

/// What the job asks of the JDK: `project-pinned`/absent → the project's pin → the default JDK.
pub fn wanted_jdk(manifest: Option<&str>, pin: Option<u32>) -> Result<Option<u32>, String> {
    match manifest {
        Some(v) if v != "project-pinned" => jdk_major(v)
            .map(Some)
            .ok_or_else(|| format!("`toolchain.jdk: {v}` is not a Java version")),
        _ => Ok(pin),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct WrapperInfo {
    pub url: String,
    pub gradle_version: Option<String>,
    pub has_sha256: bool,
}

pub fn parse_wrapper_properties(text: &str) -> Option<WrapperInfo> {
    let mut url = None;
    let mut has_sha256 = false;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                // Properties files escape `:` as `\:`.
                "distributionUrl" => url = Some(v.trim().replace("\\:", ":")),
                "distributionSha256Sum" => has_sha256 = !v.trim().is_empty(),
                _ => {}
            }
        }
    }
    let url = url?;
    let gradle_version = url
        .rsplit('/')
        .next()
        .and_then(|f| f.strip_prefix("gradle-"))
        .and_then(|f| f.strip_suffix("-bin.zip").or_else(|| f.strip_suffix("-all.zip")))
        .map(str::to_string);
    Some(WrapperInfo {
        url,
        gradle_version,
        has_sha256,
    })
}

/// Newest JDK a Gradle release can run on (Gradle's published compatibility matrix, recalled — advisory only).
pub fn max_jdk_for_gradle(version: &str) -> Option<u32> {
    let mut it = version.split(['.', '-']);
    let (major, minor): (u32, u32) = (it.next()?.parse().ok()?, it.next().map_or(Some(0), |m| m.parse().ok())?);
    const TABLE: [((u32, u32), u32); 9] = [
        ((7, 3), 17),
        ((7, 5), 18),
        ((7, 6), 19),
        ((8, 3), 20),
        ((8, 5), 21),
        ((8, 8), 22),
        ((8, 10), 23),
        ((8, 14), 24),
        ((9, 0), 25),
    ];
    TABLE
        .iter()
        .rev()
        .find(|((ma, mi), _)| (major, minor) >= (*ma, *mi))
        .map(|(_, j)| *j)
}

/// Kotlin plugin version from a version catalog (`kotlin = "2.0.20"`) or a build script.
pub fn parse_kotlin_version(texts: &[&str]) -> Option<String> {
    for t in texts {
        for line in t.lines() {
            let l = line.trim();
            let quoted = |s: &str| s.split('"').nth(1).map(str::to_string);
            if let Some(rest) = l.strip_prefix("kotlin") {
                let rest = rest.trim_start();
                if let Some(v) = rest.strip_prefix('=')
                    && let Some(q) = quoted(v)
                {
                    return Some(q);
                }
            }
            if (l.contains("kotlin(\"multiplatform\")") || l.contains("org.jetbrains.kotlin.multiplatform"))
                && let Some((_, after)) = l.split_once(" version ")
                && let Some(q) = quoted(after)
            {
                return Some(q);
            }
        }
    }
    None
}

pub fn uses_cocoapods_plugin(build_files: &[&str]) -> bool {
    build_files.iter().any(|t| {
        t.contains("native.cocoapods") || t.contains("cocoapods {") || t.contains("kotlin(\"native.cocoapods\")")
    })
}

/// Whether the Xcode project already embeds the Kotlin framework itself (the direct-integration Run Script).
pub fn has_embed_script(pbxproj: &str) -> bool {
    pbxproj.contains("embedAndSignAppleFrameworkForXcode")
}

/// Windows checkouts often carry CRLF in `gradlew`; `#!/bin/sh\r` cannot run. Returns the fixed bytes if needed.
pub fn normalize_script(bytes: &[u8]) -> Option<Vec<u8>> {
    if !bytes.windows(2).any(|w| w == b"\r\n") {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(out)
}

// ---- adapter ----------------------------------------------------------------------------------

struct Jdk {
    home: PathBuf,
    /// `None` when the default JDK's version is not known.
    major: Option<u32>,
}

async fn read(path: &Path) -> Option<String> {
    tokio::fs::read_to_string(path).await.ok()
}

fn java_exe(home: &Path) -> PathBuf {
    home.join("bin").join(if cfg!(windows) { "java.exe" } else { "java" })
}

impl KmpAdapter {
    async fn pick_jdk(&self, ctx: &BuildContext) -> Result<Jdk, BuildError> {
        let src = ctx.workspace.src_dir();
        let pin = parse_jdk_pin(
            read(&src.join("gradle/gradle-daemon-jvm.properties")).await.as_deref(),
            read(&src.join(".java-version")).await.as_deref(),
        );
        let wanted = wanted_jdk(ctx.job.manifest.toolchain.jdk.as_deref(), pin).map_err(invalid)?;
        let installed: Vec<u32> = ctx
            .runner
            .tools_with_prefix(JDK_PREFIX)
            .iter()
            .filter_map(|t| t.strip_prefix(JDK_PREFIX)?.parse().ok())
            .collect();
        let list = || {
            if installed.is_empty() {
                "none".to_string()
            } else {
                installed.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")
            }
        };
        let (name, major) = match wanted {
            Some(m) if ctx.runner.allows(&format!("{JDK_PREFIX}{m}")) => (format!("{JDK_PREFIX}{m}"), Some(m)),
            Some(m) => {
                return Err(BuildError::failed(
                    "preflight_failed",
                    format!("JDK {m} is not installed on this worker (installed: {})", list()),
                ));
            }
            None if ctx.runner.allows(JDK_TOOL) => (JDK_TOOL.to_string(), None),
            None => {
                return Err(BuildError::failed(
                    "preflight_failed",
                    format!(
                        "the project pins no JDK and the worker has no default JDK (installed: {})",
                        list()
                    ),
                ));
            }
        };
        let home = ctx.runner.tool_path(&name).map(Path::to_path_buf).unwrap_or_default();
        if !java_exe(&home).is_file() {
            return Err(BuildError::failed(
                "preflight_failed",
                format!("`{name}` points at {} which has no bin/java", home.display()),
            ));
        }
        Ok(Jdk { home, major })
    }

    fn gradle_env(&self, ctx: &BuildContext, jdk: &Jdk) -> Vec<(String, String)> {
        let mut path: Vec<PathBuf> = vec![jdk.home.join("bin")];
        path.extend(self.path_dirs.iter().cloned());
        #[cfg(unix)]
        path.extend(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
        let mut env = vec![
            ("JAVA_HOME".to_string(), jdk.home.to_string_lossy().into_owned()),
            ("PATH".to_string(), join_path_dirs(&path)),
            // One build at a time on the worker; a daemon would outlive the job.
            ("GRADLE_OPTS".to_string(), "-Dorg.gradle.daemon=false".to_string()),
        ];
        if let Some(p) = ctx.runner.tool_path(GRADLE_HOME_TOOL) {
            env.push(("GRADLE_USER_HOME".to_string(), p.to_string_lossy().into_owned()));
        }
        if let Some(p) = ctx.runner.tool_path(ANDROID_SDK_TOOL) {
            let p = p.to_string_lossy().into_owned();
            env.push(("ANDROID_HOME".to_string(), p.clone()));
            env.push(("ANDROID_SDK_ROOT".to_string(), p));
        }
        env
    }
}

#[async_trait]
impl BuildAdapter for KmpAdapter {
    fn name(&self) -> &'static str {
        ADAPTER_NAME
    }

    fn requires_snapshot(&self) -> bool {
        true
    }

    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        self.inner.validate(ctx).await?;
        match ctx.job.manifest.build.dependency_mode {
            DependencyMode::Direct | DependencyMode::ProjectDefined => {}
            other => {
                return Err(invalid(format!(
                    "build.dependencyMode `{}` is not supported for KMP yet; use `direct` (the Xcode project runs Gradle itself)",
                    serde_name(other)
                )));
            }
        }
        if !ctx.runner.allows(JDK_TOOL) && ctx.runner.tools_with_prefix(JDK_PREFIX).is_empty() {
            return Err(invalid(
                "no JDK is configured on this worker (start the agent with --jdk or --jdk-dir)",
            ));
        }
        Ok(())
    }

    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let src = ctx.workspace.src_dir();

        // Gradle wrapper: present, runnable after a Windows transfer, from a trustworthy place.
        let gradlew = src.join("gradlew");
        let script = tokio::fs::read(&gradlew).await.map_err(|_| {
            invalid("`gradlew` was not found at the root of the uploaded source (the Gradle wrapper is required)")
        })?;
        if let Some(fixed) = normalize_script(&script) {
            tokio::fs::write(&gradlew, fixed).await?;
            ctx.events.info("kmp: converted gradlew line endings to LF").await;
        }
        make_executable(&gradlew).await?;
        for f in [
            "gradle/wrapper/gradle-wrapper.jar",
            "gradle/wrapper/gradle-wrapper.properties",
        ] {
            if tokio::fs::metadata(src.join(f)).await.is_err() {
                return Err(invalid(format!("`{f}` is missing; commit the Gradle wrapper files")));
            }
        }
        let props = read(&src.join("gradle/wrapper/gradle-wrapper.properties"))
            .await
            .unwrap_or_default();
        let wrapper = parse_wrapper_properties(&props)
            .ok_or_else(|| invalid("gradle-wrapper.properties has no distributionUrl"))?;
        if !wrapper.url.starts_with("https://") {
            return Err(invalid("the Gradle distributionUrl must use https"));
        }
        if !wrapper.url.starts_with("https://services.gradle.org/") {
            ctx.events
                .warn(&format!(
                    "kmp: Gradle is downloaded from {} (not services.gradle.org)",
                    wrapper.url
                ))
                .await;
        }
        if !wrapper.has_sha256 {
            ctx.events
                .warn(
                    "kmp: gradle-wrapper.properties has no distributionSha256Sum; the Gradle download is not verified",
                )
                .await;
        }

        // A Windows `local.properties` (sdk.dir=C\:\...) would break Gradle on the Mac.
        if tokio::fs::remove_file(src.join("local.properties")).await.is_ok() {
            ctx.events
                .info("kmp: removed local.properties (machine-specific)")
                .await;
        }

        // Dependency integration follows the project and is never mixed.
        let mut build_files = Vec::new();
        for f in [
            "build.gradle.kts",
            "build.gradle",
            "shared/build.gradle.kts",
            "shared/build.gradle",
            "gradle/libs.versions.toml",
        ] {
            if let Some(t) = read(&src.join(f)).await {
                build_files.push(t);
            }
        }
        let texts: Vec<&str> = build_files.iter().map(String::as_str).collect();
        if uses_cocoapods_plugin(&texts) {
            return Err(invalid(
                "the project uses the Kotlin CocoaPods plugin; only direct integration is supported for now (spec: CocoaPods and direct integration are not mixed)",
            ));
        }
        let entry = ctx.job.manifest.build.entry.trim_start_matches("./").to_string();
        if entry.ends_with(".xcodeproj")
            && let Some(pbx) = read(&src.join(&entry).join("project.pbxproj")).await
            && !has_embed_script(&pbx)
        {
            ctx.events
                .warn("kmp: the Xcode project has no `embedAndSignAppleFrameworkForXcode` Run Script; JBB does not add one")
                .await;
        }

        // JDK and compatibility advice.
        let jdk = self.pick_jdk(ctx).await?;
        let jdk_label = jdk.major.map_or_else(|| "default".to_string(), |m| m.to_string());
        ctx.events
            .info(&format!("kmp: JDK {jdk_label} ({})", jdk.home.display()))
            .await;
        if let (Some(g), Some(m)) = (wrapper.gradle_version.as_deref(), jdk.major)
            && let Some(max) = max_jdk_for_gradle(g)
            && m > max
        {
            ctx.events
                .warn(&format!(
                    "kmp: Gradle {g} supports JDK up to {max}, but JDK {m} was selected"
                ))
                .await;
        }
        if let Some(g) = &wrapper.gradle_version {
            ctx.events.info(&format!("kmp: Gradle {g}")).await;
        }
        match parse_kotlin_version(&texts) {
            Some(k) => ctx.events.info(&format!("kmp: Kotlin {k}")).await,
            None => {
                ctx.events
                    .warn("kmp: could not determine the Kotlin version; pin it in libs.versions.toml")
                    .await
            }
        }
        if !ctx.runner.allows(ANDROID_SDK_TOOL) {
            ctx.events
                .info("kmp: no Android SDK configured; Gradle must not need one for the iOS targets")
                .await;
        }
        self.inner.prepare(ctx).await
    }

    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let jdk = self.pick_jdk(ctx).await?;
        let env = self.gradle_env(ctx, &jdk);
        self.inner.build_with_env(ctx, &env).await
    }
}

fn serde_name(m: DependencyMode) -> &'static str {
    match m {
        DependencyMode::ProjectDefined => "project-defined",
        DependencyMode::Direct => "direct",
        DependencyMode::Cocoapods => "cocoapods",
        DependencyMode::Spm => "spm",
    }
}

#[cfg(unix)]
async fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).await
}

#[cfg(not(unix))]
async fn make_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_versions_reduce_to_the_major() {
        assert_eq!(jdk_major("17"), Some(17));
        assert_eq!(jdk_major("17.0.9"), Some(17));
        assert_eq!(jdk_major("1.8.0_392"), Some(8));
        assert_eq!(jdk_major("21-ea"), Some(21));
        for bad in ["", "abc", "0", "../17", "200"] {
            assert_eq!(jdk_major(bad), None, "{bad}");
        }
    }

    #[test]
    fn jdk_pins_and_choice() {
        assert_eq!(
            parse_jdk_pin(Some("toolchainVersion=17\ntoolchainVendor=ADOPTIUM"), None),
            Some(17)
        );
        assert_eq!(parse_jdk_pin(None, Some("21.0.2\n")), Some(21));
        assert_eq!(parse_jdk_pin(Some("x=1"), Some("11")), Some(11));
        assert_eq!(parse_jdk_pin(None, None), None);
        assert_eq!(wanted_jdk(Some("project-pinned"), Some(17)), Ok(Some(17)));
        assert_eq!(wanted_jdk(Some("21"), Some(17)), Ok(Some(21)));
        assert_eq!(wanted_jdk(None, None), Ok(None));
        assert!(wanted_jdk(Some("jdk-latest"), None).is_err());
    }

    #[test]
    fn wrapper_properties_are_understood() {
        let p = "distributionBase=GRADLE_USER_HOME\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-8.10-bin.zip\ndistributionSha256Sum=abc\n";
        let w = parse_wrapper_properties(p).unwrap();
        assert_eq!(w.url, "https://services.gradle.org/distributions/gradle-8.10-bin.zip");
        assert_eq!(w.gradle_version.as_deref(), Some("8.10"));
        assert!(w.has_sha256);
        let w = parse_wrapper_properties("distributionUrl=http\\://evil/gradle-7.6.1-all.zip").unwrap();
        assert_eq!(w.gradle_version.as_deref(), Some("7.6.1"));
        assert!(!w.has_sha256 && !w.url.starts_with("https://"));
        assert_eq!(parse_wrapper_properties("nothing=here"), None);
    }

    #[test]
    fn gradle_to_jdk_compatibility_table() {
        assert_eq!(max_jdk_for_gradle("7.2"), None);
        assert_eq!(max_jdk_for_gradle("7.6.1"), Some(19));
        assert_eq!(max_jdk_for_gradle("8.5"), Some(21));
        assert_eq!(max_jdk_for_gradle("8.9"), Some(22));
        assert_eq!(max_jdk_for_gradle("8.14.1"), Some(24));
        assert_eq!(max_jdk_for_gradle("garbage"), None);
    }

    #[test]
    fn kotlin_version_and_cocoapods_detection() {
        assert_eq!(
            parse_kotlin_version(&["[versions]\nagp = \"8.5.0\"\nkotlin = \"2.0.20\"\n"]).as_deref(),
            Some("2.0.20")
        );
        assert_eq!(
            parse_kotlin_version(&["plugins {\n    kotlin(\"multiplatform\") version \"1.9.24\"\n}"]).as_deref(),
            Some("1.9.24")
        );
        assert_eq!(parse_kotlin_version(&["plugins { }"]), None);
        assert!(uses_cocoapods_plugin(&["plugins { kotlin(\"native.cocoapods\") }"]));
        assert!(uses_cocoapods_plugin(&["kotlin { cocoapods { summary = \"x\" } }"]));
        assert!(!uses_cocoapods_plugin(&["kotlin { iosArm64() }"]));
        assert!(has_embed_script(
            "shellScript = \"./gradlew :shared:embedAndSignAppleFrameworkForXcode\";"
        ));
        assert!(!has_embed_script("nothing"));
    }

    #[test]
    fn crlf_scripts_are_fixed_and_lf_scripts_left_alone() {
        assert_eq!(
            normalize_script(b"#!/bin/sh\r\necho hi\r\n").unwrap(),
            b"#!/bin/sh\necho hi\n"
        );
        assert_eq!(
            normalize_script(b"a\r\nb\rc\r\n").unwrap(),
            b"a\nb\rc\n",
            "lone CR kept"
        );
        assert!(normalize_script(b"#!/bin/sh\necho hi\n").is_none());
    }
}
