use crate::{Result, XcodeError};
use std::io::Read;
use std::path::Path;

/// Hard caps so a hostile or corrupt IPA cannot exhaust memory.
const MAX_PLIST_BYTES: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 200_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpaInfo {
    pub bundle_id: String,
    pub version: String,
    pub build: String,
    pub app_dir: String,
    pub has_code_signature: bool,
    pub has_provisioning_profile: bool,
}

#[derive(Clone, Debug)]
pub struct IpaExpectation {
    pub bundle_id: String,
    pub version: String,
    pub build: String,
}

fn err(msg: impl Into<String>) -> XcodeError {
    XcodeError::Ipa(msg.into())
}

/// Reads an IPA (a zip) without extracting it and checks that it is a signed
/// app with the expected bundle id, version and build number.
pub fn verify_ipa(path: &Path, expect: &IpaExpectation) -> Result<IpaInfo> {
    let file = std::fs::File::open(path)?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| err(format!("not a valid zip archive: {e}")))?;
    if zip.len() > MAX_ENTRIES {
        return Err(err("archive has too many entries"));
    }

    // Locate Payload/<Name>.app/ from the entry names.
    let mut app_dir: Option<String> = None;
    let mut names = Vec::with_capacity(zip.len());
    for i in 0..zip.len() {
        let name = zip
            .name_for_index(i)
            .ok_or_else(|| err("unreadable entry name"))?
            .map_err(|e| err(format!("unreadable entry name: {e}")))?
            .to_string();
        if name.contains("..") || name.starts_with('/') || name.contains('\\') {
            return Err(err(format!("unsafe entry name `{name}`")));
        }
        if app_dir.is_none()
            && let Some(rest) = name.strip_prefix("Payload/")
            && let Some((app, _)) = rest.split_once('/')
            && app.ends_with(".app")
        {
            app_dir = Some(format!("Payload/{app}/"));
        }
        names.push(name);
    }
    let app_dir = app_dir.ok_or_else(|| err("no Payload/<name>.app found"))?;
    let has = |suffix: &str| {
        names
            .iter()
            .any(|n| n.starts_with(&app_dir) && n[app_dir.len()..].starts_with(suffix))
    };

    let plist_name = format!("{app_dir}Info.plist");
    let mut entry = zip
        .by_name(&plist_name)
        .map_err(|_| err("Info.plist is missing from the app bundle"))?;
    if entry.size() > MAX_PLIST_BYTES {
        return Err(err("Info.plist is unreasonably large"));
    }
    let mut buf = Vec::with_capacity(entry.size() as usize);
    entry.by_ref().take(MAX_PLIST_BYTES + 1).read_to_end(&mut buf)?;
    drop(entry);
    let value = plist::Value::from_reader(std::io::Cursor::new(buf))
        .map_err(|e| err(format!("Info.plist is unreadable: {e}")))?;
    let dict = value
        .as_dictionary()
        .ok_or_else(|| err("Info.plist is not a dictionary"))?;
    let field = |key: &str| {
        dict.get(key)
            .and_then(|v| v.as_string())
            .map(str::to_string)
            .ok_or_else(|| err(format!("Info.plist has no {key}")))
    };
    let info = IpaInfo {
        bundle_id: field("CFBundleIdentifier")?,
        version: field("CFBundleShortVersionString")?,
        build: field("CFBundleVersion")?,
        has_code_signature: has("_CodeSignature/CodeResources"),
        has_provisioning_profile: has("embedded.mobileprovision"),
        app_dir,
    };

    if info.bundle_id != expect.bundle_id {
        return Err(err(format!(
            "bundle id is `{}`, expected `{}`",
            info.bundle_id, expect.bundle_id
        )));
    }
    if info.version != expect.version {
        return Err(err(format!(
            "version is `{}`, expected `{}`",
            info.version, expect.version
        )));
    }
    if info.build != expect.build {
        return Err(err(format!(
            "build number is `{}`, expected `{}`",
            info.build, expect.build
        )));
    }
    if !info.has_code_signature {
        return Err(err("the app is not code signed (_CodeSignature/CodeResources missing)"));
    }
    if !info.has_provisioning_profile {
        return Err(err("embedded.mobileprovision is missing"));
    }
    Ok(info)
}
