use crate::export::valid_team_id;
use crate::{Result, invalid};
use jbb_core::paths::validate_relative_path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildConfiguration {
    Debug,
    Release,
}

impl BuildConfiguration {
    fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "Debug",
            Self::Release => "Release",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Project,
    Workspace,
}

impl EntryKind {
    /// Chosen from the entry's extension: `.xcodeproj` or `.xcworkspace`.
    pub fn from_entry(entry: &str) -> Result<Self> {
        let trimmed = entry.trim_end_matches('/');
        if trimmed.ends_with(".xcworkspace") {
            Ok(Self::Workspace)
        } else if trimmed.ends_with(".xcodeproj") {
            Ok(Self::Project)
        } else {
            Err(invalid("build entry", "must end in .xcodeproj or .xcworkspace"))
        }
    }

    fn flag(self) -> &'static str {
        match self {
            Self::Project => "-project",
            Self::Workspace => "-workspace",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ArchiveSpec {
    /// Path to the project/workspace, relative to the working directory.
    pub entry: String,
    pub scheme: String,
    pub configuration: BuildConfiguration,
    /// Flutter/Xcode flavor: selects the `<Configuration>-<flavor>` build configuration.
    pub flavor: Option<String>,
    /// Relative paths inside the job workspace.
    pub derived_data: String,
    pub archive_path: String,
    pub marketing_version: String,
    pub build_number: u64,
    /// Apple team id forced for this invocation (`DEVELOPMENT_TEAM` plus
    /// `CODE_SIGN_STYLE=Automatic`). `None` leaves the project's own signing settings alone.
    pub signing_team: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ExportSpec {
    pub archive_path: String,
    pub export_path: String,
    pub options_plist: String,
}

/// Values that start with `-` could be read as options by `xcodebuild`;
/// control characters have no business in arguments.
fn check_value(what: &'static str, v: &str) -> Result<()> {
    if v.is_empty() || v.len() > 256 {
        return Err(invalid(what, "must be 1-256 characters"));
    }
    if v.starts_with('-') {
        return Err(invalid(what, "must not start with `-`"));
    }
    if v.chars().any(|c| c.is_control()) {
        return Err(invalid(what, "contains control characters"));
    }
    Ok(())
}

fn check_path(what: &'static str, v: &str) -> Result<()> {
    check_value(what, v)?;
    validate_relative_path(v).map_err(|e| invalid(what, e.to_string()))
}

fn check_scheme(v: &str) -> Result<()> {
    check_value("scheme", v)?;
    if v.contains('=') {
        return Err(invalid("scheme", "must not contain `=`"));
    }
    Ok(())
}

fn check_version(v: &str) -> Result<()> {
    let ok = !v.is_empty()
        && v.len() <= 32
        && v.split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    if ok {
        Ok(())
    } else {
        Err(invalid("version", "must look like 1, 1.2 or 1.2.3"))
    }
}

/// `xcodebuild … archive` for an unsigned-by-us, automatically/manually signed build.
///
/// Version and build number are overridden on the command line so the job's
/// reserved build number always wins over what the project file says.
pub fn archive_args(spec: &ArchiveSpec) -> Result<Vec<String>> {
    let kind = EntryKind::from_entry(&spec.entry)?;
    check_path("build entry", &spec.entry)?;
    check_scheme(&spec.scheme)?;
    let configuration = match &spec.flavor {
        None => spec.configuration.as_str().to_string(),
        Some(f) => {
            check_value("flavor", f)?;
            if !f.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                return Err(invalid("flavor", "may only contain letters, digits, `_` and `-`"));
            }
            format!("{}-{f}", spec.configuration.as_str())
        }
    };
    check_path("derived data path", &spec.derived_data)?;
    check_path("archive path", &spec.archive_path)?;
    check_version(&spec.marketing_version)?;
    if spec.build_number == 0 {
        return Err(invalid("build number", "must be positive"));
    }
    if let Some(t) = &spec.signing_team
        && !valid_team_id(t)
    {
        return Err(invalid("team id", "must be 10 uppercase letters/digits"));
    }
    let mut args = vec![
        kind.flag().into(),
        spec.entry.clone(),
        "-scheme".into(),
        spec.scheme.clone(),
        "-configuration".into(),
        configuration,
        "-destination".into(),
        "generic/platform=iOS".into(),
        "-derivedDataPath".into(),
        spec.derived_data.clone(),
        "-archivePath".into(),
        spec.archive_path.clone(),
        "archive".into(),
        format!("MARKETING_VERSION={}", spec.marketing_version),
        format!("CURRENT_PROJECT_VERSION={}", spec.build_number),
    ];
    if let Some(t) = &spec.signing_team {
        args.push(format!("DEVELOPMENT_TEAM={t}"));
        args.push("CODE_SIGN_STYLE=Automatic".into());
    }
    Ok(args)
}

/// `xcodebuild -exportArchive …`.
pub fn export_args(spec: &ExportSpec) -> Result<Vec<String>> {
    check_path("archive path", &spec.archive_path)?;
    check_path("export path", &spec.export_path)?;
    check_path("export options plist", &spec.options_plist)?;
    Ok(vec![
        "-exportArchive".into(),
        "-archivePath".into(),
        spec.archive_path.clone(),
        "-exportPath".into(),
        spec.export_path.clone(),
        "-exportOptionsPlist".into(),
        spec.options_plist.clone(),
    ])
}

/// App Store Connect API key authentication for automatic signing
/// (`-allowProvisioningUpdates` with `-authenticationKey*`). The key itself is
/// a file on the worker; only its path and identifiers appear on the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthSpec {
    /// Absolute path of the `.p8` key file.
    pub key_path: String,
    pub key_id: String,
    pub issuer_id: String,
}

/// Flags to append to `archive`/`-exportArchive` invocations.
pub fn auth_args(auth: &AuthSpec) -> Result<Vec<String>> {
    check_value("authentication key path", &auth.key_path)?;
    if !std::path::Path::new(&auth.key_path).is_absolute() {
        return Err(invalid("authentication key path", "must be absolute"));
    }
    check_value("authentication key id", &auth.key_id)?;
    check_value("authentication issuer id", &auth.issuer_id)?;
    for (what, v) in [
        ("authentication key id", &auth.key_id),
        ("authentication issuer id", &auth.issuer_id),
    ] {
        if !v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
            return Err(invalid(what, "may only contain letters, digits, '-' and '_'"));
        }
    }
    Ok(vec![
        "-allowProvisioningUpdates".into(),
        "-authenticationKeyPath".into(),
        auth.key_path.clone(),
        "-authenticationKeyID".into(),
        auth.key_id.clone(),
        "-authenticationKeyIssuerID".into(),
        auth.issuer_id.clone(),
    ])
}
