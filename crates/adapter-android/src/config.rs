//! Worker-side configuration of the Android build engine. Everything here is a path or a pin chosen by
//! the operator; nothing comes from a manifest or a client.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Allowlist key of the JDK launcher. Gradle (through the wrapper jar), bundletool and apksigner all run on it.
pub const JAVA_TOOL: &str = "java";
/// Allowlist key of the JDK's `keytool` (reads the signing certificate of an AAB).
pub const KEYTOOL_TOOL: &str = "keytool";
/// Allowlist key of the SDK's `aapt2` (reads the manifest of an APK).
pub const AAPT2_TOOL: &str = "aapt2";

/// Default limit of one Gradle run.
pub const DEFAULT_GRADLE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Debug)]
pub struct AndroidConfig {
    /// The managed root: keystores live under `<root>/secrets/android`.
    pub store_root: PathBuf,
    /// `JAVA_HOME` of the JDK that runs Gradle.
    pub java_home: Option<PathBuf>,
    /// `ANDROID_HOME` / `ANDROID_SDK_ROOT`.
    pub android_home: Option<PathBuf>,
    /// `GRADLE_USER_HOME` (dependency and distribution caches); the default of Gradle when `None`.
    pub gradle_user_home: Option<PathBuf>,
    /// The pinned `bundletool-all-<version>.jar` that reads AAB manifests.
    pub bundletool_jar: Option<PathBuf>,
    /// Lowercase hex SHA-256 the bundletool jar must have; checked before every use.
    pub bundletool_sha256: Option<String>,
    /// `apksigner.jar` of the SDK's build-tools (`build-tools/<version>/lib/apksigner.jar`).
    pub apksigner_jar: Option<PathBuf>,
    /// Directories appended to the `PATH` of Gradle (for build steps that run other tools, such as `git` for
    /// Flutter's Gradle plugin). Nothing else of the agent's `PATH` is inherited.
    pub extra_path_dirs: Vec<PathBuf>,
    pub gradle_timeout: Duration,
}

impl AndroidConfig {
    pub fn new(store_root: impl Into<PathBuf>) -> Self {
        Self {
            store_root: store_root.into(),
            java_home: None,
            android_home: None,
            gradle_user_home: None,
            bundletool_jar: None,
            bundletool_sha256: None,
            apksigner_jar: None,
            extra_path_dirs: Vec::new(),
            gradle_timeout: DEFAULT_GRADLE_TIMEOUT,
        }
    }

    pub fn with_java_home(mut self, p: impl Into<PathBuf>) -> Self {
        self.java_home = Some(p.into());
        self
    }

    /// Sets the SDK and, unless one was given already, finds `apksigner.jar` in its newest build-tools.
    pub fn with_android_home(mut self, p: impl Into<PathBuf>) -> Self {
        let home = p.into();
        if self.apksigner_jar.is_none() {
            self.apksigner_jar = discover_apksigner(&home);
        }
        self.android_home = Some(home);
        self
    }

    pub fn with_gradle_user_home(mut self, p: impl Into<PathBuf>) -> Self {
        self.gradle_user_home = Some(p.into());
        self
    }

    pub fn with_bundletool(mut self, jar: impl Into<PathBuf>, sha256: Option<String>) -> Self {
        self.bundletool_jar = Some(jar.into());
        self.bundletool_sha256 = sha256.map(|s| s.to_ascii_lowercase());
        self
    }

    pub fn with_apksigner(mut self, jar: impl Into<PathBuf>) -> Self {
        self.apksigner_jar = Some(jar.into());
        self
    }

    pub fn with_extra_path_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.extra_path_dirs = dirs;
        self
    }

    pub fn with_gradle_timeout(mut self, t: Duration) -> Self {
        self.gradle_timeout = t;
        self
    }
}

/// `<sdk>/build-tools/<newest>/lib/apksigner.jar`, comparing version directories numerically.
pub fn discover_apksigner(android_home: &Path) -> Option<PathBuf> {
    let mut versions: Vec<(Vec<u64>, PathBuf)> = std::fs::read_dir(android_home.join("build-tools"))
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let key: Vec<u64> = name.split('.').map(|p| p.parse().unwrap_or(0)).collect();
            let jar = e.path().join("lib").join("apksigner.jar");
            jar.is_file().then_some((key, jar))
        })
        .collect();
    versions.sort();
    versions.pop().map(|(_, jar)| jar)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_build_tools_win_numerically() {
        let d = tempfile::tempdir().unwrap();
        for v in ["9.0.0", "34.0.0", "36.1.0", "35.0.0"] {
            let lib = d.path().join("build-tools").join(v).join("lib");
            std::fs::create_dir_all(&lib).unwrap();
            std::fs::write(lib.join("apksigner.jar"), b"j").unwrap();
        }
        // A version without the jar is ignored even when it is the highest.
        std::fs::create_dir_all(d.path().join("build-tools/37.0.0")).unwrap();
        let jar = discover_apksigner(d.path()).unwrap();
        assert!(jar.to_string_lossy().replace('\\', "/").contains("36.1.0"), "{jar:?}");
        assert!(discover_apksigner(&d.path().join("missing")).is_none());
    }
}
