//! Everything about the Unity Editor that does not depend on who runs it: finding the Editor for a project's exact
//! version, the batch-mode argument vectors, and reading and checking the exporter's `result.json`.
//!
//! The client uses it to export an Xcode project on the user's PC (iOS); the worker uses it to build an AAB or APK
//! from a snapshot (Android). Nothing here starts a process.
//!
//! Secrets never pass through here: Unity logs its command line, so the Android keystore and passwords reach the
//! exporter through the environment of the Editor process only. [`android_args`] has no parameter that could carry
//! one, and the exporter source reads them with `Environment.GetEnvironmentVariable`.

pub mod android_tools;

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// The exporter, embedded so `jbb unity install` (client) and the worker's Android build (which writes it into
/// its own copy of the project) need no extra files.
pub const EXPORTER_SOURCE: &str = include_str!("../../../integrations/unity/JbbExporter.cs");
/// Where the exporter lives inside a Unity project.
pub const EXPORTER_RELATIVE: &str = "Assets/Editor/JumboxBuildBridge/JbbExporter.cs";
/// Unity method that exports an Xcode project (`-executeMethod`).
pub const EXPORT_METHOD: &str = "JumboxBuildBridge.Exporter.Export";
/// Unity method that builds an AAB or APK.
pub const EXPORT_ANDROID_METHOD: &str = "JumboxBuildBridge.Exporter.ExportAndroid";
/// Allowlist key prefix of the worker's Editors: `unity@<exact version>`.
pub const VERSIONED_PREFIX: &str = "unity@";

/// Environment variables the Android exporter reads. Only the first group is public. The second group is secret:
/// it is given to the Editor process through its environment and never appears in an argument or a file.
pub mod env {
    pub const KEYSTORE: &str = "JBB_ANDROID_KEYSTORE";
    pub const STORE_PASSWORD: &str = "JBB_ANDROID_STORE_PASSWORD";
    pub const KEY_ALIAS: &str = "JBB_ANDROID_KEY_ALIAS";
    pub const KEY_PASSWORD: &str = "JBB_ANDROID_KEY_PASSWORD";
    /// Non-secret locations of the worker's toolchain, for the Editor's External Tools settings.
    pub const SDK: &str = "JBB_UNITY_ANDROID_SDK";
    pub const JDK: &str = "JBB_UNITY_ANDROID_JDK";
    pub const NDK: &str = "JBB_UNITY_ANDROID_NDK";
}

#[derive(Debug, thiserror::Error)]
pub enum UnityError {
    #[error("{0}")]
    Invalid(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Unity export failed: {0}")]
    Failed(String),
}

/// Reads `m_EditorVersion` from `ProjectSettings/ProjectVersion.txt`.
pub fn read_project_version(project: &Path) -> Result<String, UnityError> {
    let file = project.join("ProjectSettings/ProjectVersion.txt");
    let text = std::fs::read_to_string(&file)
        .map_err(|_| UnityError::Invalid(format!("{} not found: is this a Unity project?", file.display())))?;
    parse_project_version(&text).ok_or_else(|| UnityError::Invalid(format!("no m_EditorVersion in {}", file.display())))
}

pub fn parse_project_version(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let v = l.strip_prefix("m_EditorVersion:")?.trim();
        is_version(v).then(|| v.to_string())
    })
}

/// An Editor version such as `6000.0.23f1`: plain characters only, so it can name a directory and a tool key.
pub fn is_version(v: &str) -> bool {
    !v.is_empty() && v.len() <= 32 && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') && !v.starts_with('.')
}

/// Standard Unity Hub locations for an Editor version, most likely first.
pub fn editor_candidates(version: &str, home: Option<&Path>, program_files: Option<&Path>) -> Vec<PathBuf> {
    let mut c = Vec::new();
    if let Some(pf) = program_files {
        c.push(pf.join(format!("Unity/Hub/Editor/{version}/Editor/Unity.exe")));
    }
    c.push(PathBuf::from(format!(
        "/Applications/Unity/Hub/Editor/{version}/Unity.app/Contents/MacOS/Unity"
    )));
    if let Some(h) = home {
        c.push(h.join(format!("Unity/Hub/Editor/{version}/Editor/Unity")));
    }
    c
}

/// An explicit path wins (flag, then `JBB_UNITY_EDITOR`), else the Hub install for exactly the project's
/// version. A different Editor version is never used.
pub fn find_editor(version: &str, explicit: Option<&Path>) -> Result<PathBuf, UnityError> {
    let from_env = std::env::var_os("JBB_UNITY_EDITOR").map(PathBuf::from);
    if let Some(p) = explicit.map(Path::to_path_buf).or(from_env) {
        return if p.is_file() {
            Ok(p)
        } else {
            Err(UnityError::Invalid(format!(
                "Unity Editor not found at {}",
                p.display()
            )))
        };
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let candidates = editor_candidates(version, home.as_deref(), pf.as_deref());
    candidates.iter().find(|p| p.is_file()).cloned().ok_or_else(|| {
        UnityError::Invalid(format!(
            "Unity Editor {version} (the project's version) is not installed in a standard Unity Hub location; \
             install it with iOS Build Support or pass --unity-editor <path>"
        ))
    })
}

/// The Editors installed in a Hub directory (`<dir>/<version>/Editor/Unity.exe` and the macOS/Linux layouts):
/// `(version, executable)`, sorted by version. Directories that are not versions or hold no executable are skipped.
pub fn discover_editors(hub_editor_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut found: Vec<(String, PathBuf)> = std::fs::read_dir(hub_editor_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let version = e.file_name().to_string_lossy().into_owned();
            if !is_version(&version) {
                return None;
            }
            let root = e.path();
            [
                root.join("Editor/Unity.exe"),
                root.join("Editor/Unity"),
                root.join("Unity.app/Contents/MacOS/Unity"),
            ]
            .into_iter()
            .find(|p| p.is_file())
            .map(|exe| (version, exe))
        })
        .collect();
    found.sort();
    found
}

/// The default Hub directory of this machine, when it exists.
pub fn default_hub_editor_dir() -> Option<PathBuf> {
    let candidates = [
        std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join("Unity/Hub/Editor")),
        Some(PathBuf::from("/Applications/Unity/Hub/Editor")),
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Unity/Hub/Editor")),
    ];
    candidates.into_iter().flatten().find(|p| p.is_dir())
}

/// What the exporter reports in `result.json`. The Android fields are file names inside the output directory
/// the worker passed (`-jbbOutput`), never paths.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub ok: bool,
    #[serde(default)]
    pub unity_version: Option<String>,
    #[serde(default)]
    pub bundle_id: Option<String>,
    #[serde(default)]
    pub xcode_project: Option<String>,
    /// The build number the iOS exporter ran with (it writes it as a string).
    #[serde(default)]
    pub build: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub version_code: Option<u64>,
    #[serde(default)]
    pub artifact: Option<String>,
    #[serde(default)]
    pub mapping: Option<String>,
    #[serde(default)]
    pub symbols: Option<String>,
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Arguments for the iOS batch-mode export (an argv array, never a shell string).
pub fn ios_args(project: &Path, output: &Path, version: &str, build: u64, log: &Path, result: &Path) -> Vec<String> {
    vec![
        "-batchmode".into(),
        "-nographics".into(),
        "-quit".into(),
        "-projectPath".into(),
        s(project),
        "-buildTarget".into(),
        "iOS".into(),
        "-logFile".into(),
        s(log),
        "-executeMethod".into(),
        EXPORT_METHOD.into(),
        "-jbbOutput".into(),
        s(output),
        "-jbbVersion".into(),
        version.to_string(),
        "-jbbBuild".into(),
        build.to_string(),
        "-jbbResult".into(),
        s(result),
    ]
}

/// What an Android build asks of the Editor. Nothing secret: see the module documentation.
#[derive(Debug, Clone)]
pub struct AndroidRequest<'a> {
    pub project: &'a Path,
    /// Directory the exporter copies the artifact, mapping and symbols into.
    pub output: &'a Path,
    pub log: &'a Path,
    pub result: &'a Path,
    pub version: &'a str,
    pub version_code: u32,
    /// `aab` or `apk`.
    pub kind: &'a str,
    /// `release` or `debug` (debug sets the Development flag).
    pub build_type: &'a str,
}

/// Arguments for the Android batch-mode build.
pub fn android_args(r: &AndroidRequest<'_>) -> Vec<String> {
    vec![
        "-batchmode".into(),
        "-nographics".into(),
        "-quit".into(),
        "-projectPath".into(),
        s(r.project),
        "-buildTarget".into(),
        "Android".into(),
        "-logFile".into(),
        s(r.log),
        "-executeMethod".into(),
        EXPORT_ANDROID_METHOD.into(),
        "-jbbOutput".into(),
        s(r.output),
        "-jbbVersion".into(),
        r.version.to_string(),
        "-jbbBuild".into(),
        r.version_code.to_string(),
        "-jbbKind".into(),
        r.kind.to_string(),
        "-jbbBuildType".into(),
        r.build_type.to_string(),
        "-jbbResult".into(),
        s(r.result),
    ]
}

/// Parses `result.json`, tolerating a UTF-8 byte order mark.
pub fn parse_result(bytes: &[u8]) -> Option<ExportResult> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    serde_json::from_slice(bytes).ok()
}

fn failure(result: &ExportResult) -> UnityError {
    UnityError::Failed(
        result
            .error
            .clone()
            .unwrap_or_else(|| "the exporter reported a failure".into()),
    )
}

/// Checks Unity's own result file against what the manifest promised (iOS export). Returns the project name.
pub fn check_result(result: &ExportResult, expected_bundle_id: &str) -> Result<String, UnityError> {
    if !result.ok {
        return Err(failure(result));
    }
    match result.bundle_id.as_deref() {
        Some(b) if b == expected_bundle_id => {}
        Some(b) => {
            return Err(UnityError::Invalid(format!(
                "the Unity project's iOS bundle id is `{b}` but the manifest says `{expected_bundle_id}`"
            )));
        }
        None => return Err(UnityError::Failed("the exporter did not report a bundle id".into())),
    }
    result
        .xcode_project
        .clone()
        .ok_or_else(|| UnityError::Failed("the exporter did not report an Xcode project".into()))
}

/// The build number a worker's iOS export runs with. The exporter requires one, but the exported project does not
/// ship it: the Mac build that follows rewrites the plists to build-setting variables and reserves the real number.
pub const IOS_EXPORT_PLACEHOLDER_BUILD: u64 = 1;

/// Checks the iOS exporter's result against what an `export-ios` job promised: the bundle id, the Xcode project
/// name (the manifest's `build.entry`) and the placeholder build number the worker passed. Returns the project name.
pub fn check_ios_export_result(
    result: &ExportResult,
    expected_bundle_id: &str,
    expected_entry: &str,
) -> Result<String, UnityError> {
    let project = check_result(result, expected_bundle_id)?;
    let entry = expected_entry.trim_start_matches("./").trim_end_matches('/');
    if !is_plain_file_name(&project) || project != entry {
        return Err(UnityError::Invalid(format!(
            "the Unity export produced `{project}` but the manifest's build.entry is `{entry}`"
        )));
    }
    let want = IOS_EXPORT_PLACEHOLDER_BUILD.to_string();
    if result.build.as_deref() != Some(want.as_str()) {
        return Err(UnityError::Failed(format!(
            "the exporter ran with build number `{}` instead of the placeholder `{want}`",
            result.build.as_deref().unwrap_or("(none)")
        )));
    }
    Ok(project)
}

/// Where an Editor keeps iOS Build Support, most likely first: `<Editor>/Data/PlaybackEngines/iOSSupport` (Windows,
/// Linux; `editor` is `Unity.exe`) and `<version>/PlaybackEngines/iOSSupport` next to `Unity.app` (macOS).
pub fn ios_support_candidates(editor: &Path) -> Vec<PathBuf> {
    let mut c = Vec::new();
    if let Some(dir) = editor.parent() {
        c.push(dir.join("Data/PlaybackEngines/iOSSupport"));
    }
    if let Some(app) = editor
        .ancestors()
        .find(|a| a.extension().is_some_and(|e| e == "app"))
        .and_then(Path::parent)
    {
        c.push(app.join("PlaybackEngines/iOSSupport"));
    }
    c
}

/// The directory of the Editor's iOS Build Support module, when it is installed. A path probe only: it cannot tell a
/// broken module, which Unity reports when it runs.
pub fn ios_support_dir(editor: &Path) -> Option<PathBuf> {
    ios_support_candidates(editor).into_iter().find(|p| p.is_dir())
}

/// The files an Android build left in the output directory (names, already validated).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AndroidFiles {
    pub artifact: String,
    pub mapping: Option<String>,
    pub symbols: Option<String>,
}

/// A name the exporter reports: one plain path component, so it can only name a file in the output directory.
pub fn is_plain_file_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 255
        && n != "."
        && n != ".."
        && !n.contains(['/', '\\', ':', '\0'])
        && !n.chars().any(char::is_control)
}

/// Checks the Android result against the job: the exporter's own report of what it built must agree with the
/// manifest before the artifact is even opened. (The artifact itself is verified afterwards, independently.)
pub fn check_android_result(
    result: &ExportResult,
    expected_package: &str,
    expected_version: &str,
    expected_code: u32,
) -> Result<AndroidFiles, UnityError> {
    if !result.ok {
        return Err(failure(result));
    }
    match result.bundle_id.as_deref() {
        Some(b) if b == expected_package => {}
        Some(b) => {
            return Err(UnityError::Invalid(format!(
                "the Unity project's Android application id is `{b}` but the manifest says `{expected_package}` (project.bundleId)"
            )));
        }
        None => {
            return Err(UnityError::Failed(
                "the exporter did not report an application id".into(),
            ));
        }
    }
    match result.version_code {
        Some(c) if c == u64::from(expected_code) => {}
        Some(c) => {
            return Err(UnityError::Failed(format!(
                "the exporter built versionCode {c} but the job's build number is {expected_code}"
            )));
        }
        None => return Err(UnityError::Failed("the exporter did not report a versionCode".into())),
    }
    if result.version.as_deref() != Some(expected_version) {
        return Err(UnityError::Failed(format!(
            "the exporter built version `{}` but the job's version is `{expected_version}`",
            result.version.as_deref().unwrap_or("(none)")
        )));
    }
    let name = |field: &Option<String>, what: &str| -> Result<Option<String>, UnityError> {
        match field {
            None => Ok(None),
            Some(n) if is_plain_file_name(n) => Ok(Some(n.clone())),
            Some(_) => Err(UnityError::Failed(format!(
                "the exporter reported an invalid {what} file name"
            ))),
        }
    };
    let artifact = name(&result.artifact, "artifact")?
        .ok_or_else(|| UnityError::Failed("the exporter did not report an artifact".into()))?;
    Ok(AndroidFiles {
        artifact,
        mapping: name(&result.mapping, "mapping")?,
        symbols: name(&result.symbols, "symbols")?,
    })
}

/// The last `lines` lines of a log file (empty when unreadable).
pub fn log_tail(path: &Path, lines: usize) -> String {
    let text = std::fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// The longest an error line is shown.
pub const ERROR_LINE_CHARS: usize = 400;

/// The first `max` lines of a log that look like errors (Unity's build errors are far above the log's tail). A line
/// is masked by `redact` BEFORE it is cut to [`ERROR_LINE_CHARS`], and is read `holdback` bytes past that limit, so a
/// secret that straddles the cut is masked whole and never shown as a prefix. `holdback` is the longest value
/// `redact` masks.
pub fn log_errors(path: &Path, max: usize, redact: &dyn Fn(&str) -> String, holdback: usize) -> Vec<String> {
    let text = std::fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    text.lines()
        .filter(|l| {
            let l = l.to_ascii_lowercase();
            l.contains("error") || l.contains("exception") || l.contains("failed:") || l.contains("what went wrong")
        })
        .take(max)
        .map(|l| {
            let window: String = l.chars().take(ERROR_LINE_CHARS.saturating_add(holdback)).collect();
            redact(&window).chars().take(ERROR_LINE_CHARS).collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_version_is_parsed_and_validated() {
        assert_eq!(
            parse_project_version("m_EditorVersion: 6000.0.23f1\nm_EditorVersionWithRevision: 6000.0.23f1 (abc)\n")
                .as_deref(),
            Some("6000.0.23f1")
        );
        assert_eq!(
            parse_project_version("m_EditorVersion: 2022.3.10f1\r\n").as_deref(),
            Some("2022.3.10f1")
        );
        assert_eq!(parse_project_version("m_EditorVersion: ../../evil\n"), None);
        assert_eq!(parse_project_version("nothing"), None);
    }

    #[test]
    fn discovery_lists_only_complete_version_directories() {
        let d = tempfile::tempdir().unwrap();
        for (dir, exe) in [
            ("6000.0.1f1", true),
            ("2022.3.9f1", true),
            ("6000.0.2f1", false),
            ("not a version", true),
        ] {
            let editor = d.path().join(dir).join("Editor");
            std::fs::create_dir_all(&editor).unwrap();
            if exe {
                std::fs::write(editor.join(if cfg!(windows) { "Unity.exe" } else { "Unity" }), b"x").unwrap();
            }
        }
        let found = discover_editors(d.path());
        let names: Vec<&str> = found.iter().map(|(v, _)| v.as_str()).collect();
        assert_eq!(names, ["2022.3.9f1", "6000.0.1f1"]);
        assert!(discover_editors(&d.path().join("missing")).is_empty());
    }

    #[test]
    fn editor_candidates_cover_the_hub_layouts_for_the_exact_version() {
        let c = editor_candidates(
            "6000.0.23f1",
            Some(Path::new("/home/u")),
            Some(Path::new("C:/Program Files")),
        );
        let s: Vec<String> = c.iter().map(|p| p.to_string_lossy().replace('\\', "/")).collect();
        assert!(
            s.iter()
                .any(|p| p.ends_with("Unity/Hub/Editor/6000.0.23f1/Editor/Unity.exe"))
        );
        assert!(
            s.iter()
                .any(|p| p.ends_with("Hub/Editor/6000.0.23f1/Unity.app/Contents/MacOS/Unity"))
        );
        assert!(
            s.iter()
                .any(|p| p.ends_with("Unity/Hub/Editor/6000.0.23f1/Editor/Unity"))
        );
    }

    #[test]
    fn an_error_line_is_masked_before_it_is_cut_so_a_straddling_password_never_leaks_a_prefix() {
        let d = tempfile::tempdir().unwrap();
        let pw = "Sup3r-S3cret-P4ssw0rd";
        // The password starts 10 characters before the 400-character cut.
        let line = format!(
            "error CS0001: {}{pw} tail",
            "x".repeat(400 - 10 - "error CS0001: ".len())
        );
        let log = d.path().join("unity.log");
        std::fs::write(&log, format!("fine\n{line}\n")).unwrap();
        let mask = |l: &str| l.replace(pw, "***");
        let out = log_errors(&log, 30, &mask, pw.len());
        assert_eq!(out.len(), 1);
        assert!(out[0].chars().count() <= ERROR_LINE_CHARS);
        let shown = &out[0];
        for n in 4..=pw.len() {
            assert!(
                !shown.contains(&pw[..n]),
                "a {n}-character prefix of the password leaked: {shown}"
            );
        }
        assert!(shown.contains("***"), "{shown}");
        // Cutting first (the old behaviour) would have shown the prefix.
        let old: String = line.chars().take(ERROR_LINE_CHARS).collect();
        assert!(old.contains(&pw[..10]));
    }

    fn android_ok() -> ExportResult {
        ExportResult {
            ok: true,
            bundle_id: Some("com.example.demo".into()),
            version: Some("1.2.3".into()),
            version_code: Some(42),
            artifact: Some("app.aab".into()),
            mapping: Some("mapping.txt".into()),
            ..ExportResult::default()
        }
    }

    #[test]
    fn android_result_must_agree_with_the_job() {
        let ok = android_ok();
        let files = check_android_result(&ok, "com.example.demo", "1.2.3", 42).unwrap();
        assert_eq!(files.artifact, "app.aab");
        assert_eq!(files.mapping.as_deref(), Some("mapping.txt"));
        assert!(files.symbols.is_none());
        let e = |r: &ExportResult| {
            check_android_result(r, "com.example.demo", "1.2.3", 42)
                .unwrap_err()
                .to_string()
        };
        assert!(
            check_android_result(&ok, "com.other", "1.2.3", 42)
                .unwrap_err()
                .to_string()
                .contains("com.example.demo")
        );
        assert!(
            e(&ExportResult {
                version_code: Some(7),
                ..android_ok()
            })
            .contains("versionCode 7")
        );
        assert!(
            e(&ExportResult {
                version_code: None,
                ..android_ok()
            })
            .contains("did not report a versionCode")
        );
        assert!(
            e(&ExportResult {
                version: Some("9.9".into()),
                ..android_ok()
            })
            .contains("version `9.9`")
        );
        assert!(
            e(&ExportResult {
                artifact: None,
                ..android_ok()
            })
            .contains("did not report an artifact")
        );
        assert!(
            e(&ExportResult {
                ok: false,
                error: Some("boom".into()),
                ..android_ok()
            })
            .contains("boom")
        );
    }

    #[test]
    fn reported_file_names_cannot_leave_the_output_directory() {
        for bad in [
            "../app.aab",
            "a/b.aab",
            "a\\b.aab",
            "C:evil.aab",
            "",
            "..",
            "x\u{0}y",
            "a\nb",
        ] {
            let r = ExportResult {
                artifact: Some(bad.into()),
                ..android_ok()
            };
            assert!(
                check_android_result(&r, "com.example.demo", "1.2.3", 42).is_err(),
                "{bad:?}"
            );
        }
        assert!(is_plain_file_name("my app-1.aab"));
    }

    #[test]
    fn android_arguments_carry_no_secret_and_no_shell() {
        let a = android_args(&AndroidRequest {
            project: Path::new("/p"),
            output: Path::new("/o"),
            log: Path::new("/l"),
            result: Path::new("/r"),
            version: "1.2.3",
            version_code: 42,
            kind: "aab",
            build_type: "release",
        });
        let pos = |k: &str| a.iter().position(|x| x == k).unwrap();
        assert_eq!(a[pos("-buildTarget") + 1], "Android");
        assert_eq!(a[pos("-executeMethod") + 1], EXPORT_ANDROID_METHOD);
        assert_eq!(a[pos("-jbbBuild") + 1], "42");
        assert_eq!(a[pos("-jbbKind") + 1], "aab");
        for forbidden in [
            "password",
            "Password",
            "keystore",
            "Keystore",
            "alias",
            "-jbbStore",
            "-jbbKey",
        ] {
            assert!(a.iter().all(|x| !x.contains(forbidden)), "{forbidden}");
        }
    }

    #[test]
    fn the_exporter_reads_secrets_only_from_the_environment() {
        for name in [env::KEYSTORE, env::STORE_PASSWORD, env::KEY_ALIAS, env::KEY_PASSWORD] {
            assert!(EXPORTER_SOURCE.contains(&format!("\"{name}\"")), "{name}");
        }
        assert!(EXPORTER_SOURCE.contains("GetEnvironmentVariable"));
        assert!(!EXPORTER_SOURCE.contains("Arg(\"-jbbPass"));
        assert!(!EXPORTER_SOURCE.contains("Arg(\"-jbbKeystore"));
    }

    #[test]
    fn the_ios_arguments_carry_the_placeholder_build_and_no_signing() {
        let a = ios_args(
            Path::new("/p"),
            Path::new("/o"),
            "1.2.3",
            IOS_EXPORT_PLACEHOLDER_BUILD,
            Path::new("/l"),
            Path::new("/r"),
        );
        let pos = |k: &str| a.iter().position(|x| x == k).unwrap();
        assert_eq!(a[pos("-buildTarget") + 1], "iOS");
        assert_eq!(a[pos("-executeMethod") + 1], EXPORT_METHOD);
        assert_eq!(a[pos("-jbbBuild") + 1], IOS_EXPORT_PLACEHOLDER_BUILD.to_string());
        assert_eq!(a[pos("-jbbVersion") + 1], "1.2.3");
        assert!(a.iter().all(|x| !x.to_ascii_lowercase().contains("password")));
    }

    fn ios_ok() -> ExportResult {
        ExportResult {
            ok: true,
            bundle_id: Some("com.example.demo".into()),
            xcode_project: Some("Unity-iPhone.xcodeproj".into()),
            build: Some(IOS_EXPORT_PLACEHOLDER_BUILD.to_string()),
            ..ExportResult::default()
        }
    }

    #[test]
    fn the_ios_export_result_must_agree_with_the_job_and_show_the_placeholder_build() {
        let check = |r: &ExportResult, entry: &str| {
            check_ios_export_result(r, "com.example.demo", entry).map_err(|e| e.to_string())
        };
        assert_eq!(
            check(&ios_ok(), "Unity-iPhone.xcodeproj").unwrap(),
            "Unity-iPhone.xcodeproj"
        );
        assert!(check(&ios_ok(), "./Unity-iPhone.xcodeproj/").is_ok());
        assert!(check(&ios_ok(), "Other.xcodeproj").unwrap_err().contains("build.entry"));
        assert!(
            check_ios_export_result(&ios_ok(), "com.other", "Unity-iPhone.xcodeproj")
                .unwrap_err()
                .to_string()
                .contains("com.example.demo")
        );
        let e = check(
            &ExportResult {
                build: Some("77".into()),
                ..ios_ok()
            },
            "Unity-iPhone.xcodeproj",
        )
        .unwrap_err();
        assert!(e.contains("placeholder"), "{e}");
        assert!(
            check(
                &ExportResult {
                    build: None,
                    ..ios_ok()
                },
                "Unity-iPhone.xcodeproj"
            )
            .is_err()
        );
        assert!(
            check(
                &ExportResult {
                    xcode_project: Some("../x.xcodeproj".into()),
                    ..ios_ok()
                },
                "../x.xcodeproj"
            )
            .is_err(),
            "a path is not a project name"
        );
    }

    #[test]
    fn ios_build_support_is_found_in_both_editor_layouts_and_only_when_it_is_there() {
        let d = tempfile::tempdir().unwrap();
        let win = d.path().join("6000.0.1f1/Editor/Unity.exe");
        assert!(ios_support_dir(&win).is_none());
        std::fs::create_dir_all(d.path().join("6000.0.1f1/Editor/Data/PlaybackEngines/AndroidPlayer")).unwrap();
        assert!(ios_support_dir(&win).is_none(), "another module is not iOS support");
        let ios = d.path().join("6000.0.1f1/Editor/Data/PlaybackEngines/iOSSupport");
        std::fs::create_dir_all(&ios).unwrap();
        assert_eq!(ios_support_dir(&win), Some(ios));
        let mac = d.path().join("6000.0.2f1/Unity.app/Contents/MacOS/Unity");
        assert!(ios_support_dir(&mac).is_none());
        let mac_ios = d.path().join("6000.0.2f1/PlaybackEngines/iOSSupport");
        std::fs::create_dir_all(&mac_ios).unwrap();
        assert_eq!(ios_support_dir(&mac), Some(mac_ios));
    }

    #[test]
    fn a_byte_order_mark_does_not_hide_a_result() {
        let mut b = vec![0xEF, 0xBB, 0xBF];
        b.extend_from_slice(br#"{"ok":true,"versionCode":5}"#);
        assert_eq!(parse_result(&b).unwrap().version_code, Some(5));
        assert!(parse_result(b"not json").is_none());
    }
}
