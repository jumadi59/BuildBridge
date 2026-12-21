use jbb_core::{BuildNumberSpec, Framework, Platform, Target};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    pub project: Project,
    #[serde(default)]
    pub source: Source,
    #[serde(default)]
    pub toolchain: Toolchain,
    /// Required (and only allowed) for the Unity framework.
    #[serde(default)]
    pub unity: Option<Unity>,
    pub build: Build,
    /// Android specific build options; must be absent on iOS. Older workers
    /// reject manifests containing it (`deny_unknown_fields`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub android: Option<Android>,
    pub signing: Signing,
    pub distribution: Distribution,
    #[serde(default)]
    pub storage: Storage,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub framework: Framework,
    pub bundle_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SourceMode {
    #[default]
    Snapshot,
    UnityExport,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Source {
    #[serde(default)]
    pub mode: SourceMode,
    #[serde(default = "default_root")]
    pub root: String,
    #[serde(default)]
    pub exclude: Vec<String>,
}

fn default_root() -> String {
    ".".to_string()
}

impl Default for Source {
    fn default() -> Self {
        Self {
            mode: SourceMode::Snapshot,
            root: default_root(),
            exclude: Vec::new(),
        }
    }
}

/// Toolchain selection. `project-pinned` means "use what the project pins".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Toolchain {
    #[serde(default)]
    pub xcode: Option<String>,
    #[serde(default)]
    pub flutter: Option<String>,
    #[serde(default)]
    pub jdk: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Unity {
    pub project_version: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Configuration {
    Debug,
    #[default]
    Release,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DependencyMode {
    #[default]
    ProjectDefined,
    Direct,
    Cocoapods,
    Spm,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Build {
    #[serde(default)]
    pub platform: Platform,
    #[serde(default)]
    pub configuration: Configuration,
    pub version: String,
    #[serde(default)]
    pub build_number: BuildNumberSpec,
    /// Xcode project/workspace on iOS; a relative project directory on Android.
    pub entry: String,
    /// Xcode scheme. Required on iOS, must be absent on Android.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub scheme: String,
    #[serde(default)]
    pub flavor: Option<String>,
    #[serde(default)]
    pub dependency_mode: DependencyMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SigningMode {
    Automatic,
    Manual,
}

/// Signing references only: names resolved against the worker-side allowlist.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Signing {
    /// Apple profile name on iOS, Android keystore slug on Android.
    pub profile_ref: String,
    /// Required on iOS, ignored on Android.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SigningMode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AndroidOutput {
    #[default]
    Aab,
    Apk,
}

/// Android specific options.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Android {
    /// Gradle module, for example `app`.
    #[serde(default)]
    pub module: Option<String>,
    #[serde(default)]
    pub outputs: AndroidOutput,
    /// Gradle build type, for example `release`.
    #[serde(default)]
    pub build_type: Option<String>,
    #[serde(default)]
    pub flavor: Option<String>,
    /// The generated versionCode is never lower than this.
    #[serde(default)]
    pub version_code_floor: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Distribution {
    pub target: Target,
    #[serde(default)]
    pub beta_group_ref: Option<String>,
    #[serde(default = "default_true")]
    pub wait_for_processing: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Storage {
    #[serde(default = "default_retention")]
    pub retention_policy_ref: String,
}

fn default_retention() -> String {
    "default".to_string()
}

impl Default for Storage {
    fn default() -> Self {
        Self {
            retention_policy_ref: default_retention(),
        }
    }
}
