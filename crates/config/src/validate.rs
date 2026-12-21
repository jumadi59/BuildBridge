use crate::SUPPORTED_SCHEMA_VERSION;
use crate::manifest::{DependencyMode, Manifest, SourceMode};
use jbb_core::paths::validate_relative_path;
use jbb_core::{BuildNumberSpec, Framework, Platform, Target};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    /// Dotted manifest path, e.g. `build.entry`.
    pub path: String,
    pub message: String,
}

impl fmt::Display for ValidationIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("manifest exceeds the {max} byte limit")]
    TooLarge { max: usize },
    #[error("manifest is not valid YAML or does not match the schema: {0}")]
    Syntax(String),
    #[error("manifest validation failed with {} issue(s): {}", .0.len(), join(.0))]
    Invalid(Vec<ValidationIssue>),
}

fn join(issues: &[ValidationIssue]) -> String {
    issues.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")
}

impl ManifestError {
    pub fn issues(&self) -> &[ValidationIssue] {
        match self {
            Self::Invalid(i) => i,
            _ => &[],
        }
    }
}

struct Collector(Vec<ValidationIssue>);

impl Collector {
    fn add(&mut self, path: &str, message: impl Into<String>) {
        self.0.push(ValidationIssue {
            path: path.to_string(),
            message: message.into(),
        });
    }

    fn rel_path(&mut self, path: &str, value: &str) {
        if let Err(e) = validate_relative_path(value) {
            self.add(path, e.to_string());
        }
    }
}

/// Slug used for project ids and worker-side reference names.
fn is_slug(s: &str) -> bool {
    let len = s.len();
    (2..=63).contains(&len)
        && s.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_' || b == b'.')
}

/// `1`, `1.2` or `1.2.3`, each part 0..=999999999 (CFBundleShortVersionString shape).
pub fn is_valid_version(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    (1..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 9 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Scheme / flavor names are passed as single argv elements, never to a shell,
/// but we still reject option-like and control-character values.
fn is_safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.trim() == s
        && s.chars().all(|c| !c.is_control())
        && !s.contains(['"', '\'', '`', '$', ';', '&', '|', '<', '>', '\\', '\n'])
}

fn is_tool_version(s: &str) -> bool {
    s == "project-pinned"
        || (!s.is_empty()
            && s.len() <= 32
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'+'))
}

pub(crate) fn validate(m: &Manifest) -> Vec<ValidationIssue> {
    let mut c = Collector(Vec::new());

    if m.schema_version != SUPPORTED_SCHEMA_VERSION {
        c.add(
            "schemaVersion",
            format!(
                "unsupported schema version {} (supported: {SUPPORTED_SCHEMA_VERSION})",
                m.schema_version
            ),
        );
    }

    if !is_slug(&m.project.id) {
        c.add(
            "project.id",
            "must be 2-63 chars of lowercase letters, digits, `-`, `_` or `.` and start with a letter or digit",
        );
    }
    if m.project.name.trim().is_empty() || m.project.name.len() > 128 || m.project.name.chars().any(char::is_control) {
        c.add("project.name", "must be 1-128 printable characters");
    }
    let platform = m.build.platform;
    if !platform.is_valid_app_id(&m.project.bundle_id) {
        c.add(
            "project.bundleId",
            match platform {
                Platform::Ios => "must be a reverse-DNS identifier such as com.example.app",
                Platform::Android => {
                    "must be an Android applicationId such as com.example.app (letters, digits and `_`; every segment starts with a letter; no `-`)"
                }
            },
        );
    }

    c.rel_path("source.root", &m.source.root);
    if m.source.exclude.len() > 256 {
        c.add("source.exclude", "at most 256 patterns are allowed");
    }
    for (i, pat) in m.source.exclude.iter().enumerate() {
        let path = format!("source.exclude[{i}]");
        c.rel_path(&path, pat.trim_start_matches("**/"));
    }

    for (name, v) in [
        ("toolchain.xcode", &m.toolchain.xcode),
        ("toolchain.flutter", &m.toolchain.flutter),
        ("toolchain.jdk", &m.toolchain.jdk),
    ] {
        if let Some(v) = v
            && !is_tool_version(v)
        {
            c.add(name, "must be `project-pinned` or a version such as 26.3");
        }
    }

    if !is_valid_version(&m.build.version) {
        c.add("build.version", "must look like 1, 1.2 or 1.2.3 (digits only)");
    }
    c.rel_path("build.entry", &m.build.entry);
    let is_xcode_entry = [".xcodeproj", ".xcworkspace"]
        .iter()
        .any(|ext| m.build.entry.ends_with(ext));
    match platform {
        Platform::Ios => {
            if !is_xcode_entry {
                c.add("build.entry", "must point to an .xcodeproj or .xcworkspace");
            }
            if !is_safe_name(&m.build.scheme) {
                c.add(
                    "build.scheme",
                    "must be a plain name without shell metacharacters or a leading `-`",
                );
            }
        }
        Platform::Android => {
            if is_xcode_entry {
                c.add(
                    "build.entry",
                    "must be the Android project directory, not an Xcode project",
                );
            }
            if !m.build.scheme.is_empty() {
                c.add("build.scheme", "is an Xcode setting and must be absent for android");
            }
        }
    }
    if let Some(flavor) = &m.build.flavor
        && !is_safe_name(flavor)
    {
        c.add(
            "build.flavor",
            "must be a plain name without shell metacharacters or a leading `-`",
        );
    }

    if !is_slug(&m.signing.profile_ref) {
        c.add(
            "signing.profileRef",
            "must be a reference name (slug), never a path or secret",
        );
    }
    if platform == Platform::Ios && m.signing.mode.is_none() {
        c.add("signing.mode", "is required (automatic or manual) for ios");
    }
    if let Some(group) = &m.distribution.beta_group_ref
        && !is_slug(group)
    {
        c.add("distribution.betaGroupRef", "must be a reference name (slug)");
    }
    if !is_slug(&m.storage.retention_policy_ref) {
        c.add("storage.retentionPolicyRef", "must be a reference name (slug)");
    }

    if m.distribution.target == Target::ExportIos {
        c.add(
            "distribution.target",
            "must be `build` or `testflight`; `export-ios` is a job role, not a manifest value",
        );
    }
    if m.distribution.target == Target::Testflight && m.distribution.beta_group_ref.is_none() {
        c.add("distribution.betaGroupRef", "is required when target is `testflight`");
    }

    // Platform specific rules.
    match platform {
        Platform::Ios => {
            if m.android.is_some() {
                c.add("android", "is only allowed when build.platform is android");
            }
        }
        Platform::Android => validate_android(m, &mut c),
    }

    // Framework specific rules.
    match m.project.framework {
        Framework::Unity => {
            let want = if platform == Platform::Android {
                (SourceMode::Snapshot, "snapshot")
            } else {
                (SourceMode::UnityExport, "unity-export")
            };
            if m.source.mode != want.0 {
                c.add(
                    "source.mode",
                    format!("must be `{}` for the unity framework on {}", want.1, platform.as_str()),
                );
            }
            match &m.unity {
                None => c.add("unity.projectVersion", "is required for the unity framework"),
                Some(u) => {
                    if u.project_version.is_empty()
                        || u.project_version.len() > 32
                        || !u
                            .project_version
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
                    {
                        c.add("unity.projectVersion", "must look like 6000.0.23f1");
                    }
                }
            }
        }
        _ => {
            if m.source.mode == SourceMode::UnityExport {
                c.add("source.mode", "`unity-export` is only valid for the unity framework");
            }
            if m.unity.is_some() {
                c.add("unity", "is only allowed for the unity framework");
            }
        }
    }
    if m.project.framework != Framework::Flutter && m.toolchain.flutter.is_some() {
        c.add("toolchain.flutter", "is only allowed for the flutter framework");
    }
    if m.project.framework != Framework::Kmp && platform == Platform::Ios && m.toolchain.jdk.is_some() {
        c.add("toolchain.jdk", "is only allowed for the kmp framework");
    }

    c.0
}

/// Android applicationId-independent rules; Gradle names are single argv elements.
fn validate_android(m: &Manifest, c: &mut Collector) {
    if m.project.framework == Framework::NativeIos {
        c.add("project.framework", "native-ios cannot be built for android");
    }
    if m.toolchain.xcode.is_some() {
        c.add("toolchain.xcode", "is an Xcode setting and must be absent for android");
    }
    if matches!(m.build.dependency_mode, DependencyMode::Cocoapods | DependencyMode::Spm) {
        c.add(
            "build.dependencyMode",
            "cocoapods and spm are iOS dependency managers and are not valid for android",
        );
    }
    if m.distribution.target != Target::Build {
        c.add(
            "distribution.target",
            "must be `build` for android (TestFlight is iOS only)",
        );
    }
    if let BuildNumberSpec::Fixed(n) = m.build.build_number
        && !(1..=MAX_VERSION_CODE).contains(&n)
    {
        c.add(
            "build.buildNumber",
            "is the Android versionCode and must be 1..=2100000000",
        );
    }
    if let Some(a) = &m.android {
        if let Some(floor) = a.version_code_floor
            && !(1..=MAX_VERSION_CODE).contains(&floor)
        {
            c.add("android.versionCodeFloor", "must be an integer within 1..=2100000000");
        }
        for (path, v) in [
            ("android.module", &a.module),
            ("android.buildType", &a.build_type),
            ("android.flavor", &a.flavor),
        ] {
            if let Some(v) = v
                && !is_safe_name(v)
            {
                c.add(
                    path,
                    "must be a plain name without shell metacharacters or a leading `-`",
                );
            }
        }
        if let (Some(f), Some(g)) = (&a.flavor, &m.build.flavor)
            && f != g
        {
            c.add("android.flavor", "conflicts with build.flavor; set only one");
        }
    }
}

/// Google Play's upper bound for versionCode.
const MAX_VERSION_CODE: u32 = 2_100_000_000;
