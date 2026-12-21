use crate::{Result, XcodeError, invalid};
use plist::Dictionary;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigningStyle {
    Automatic,
    Manual,
}

#[derive(Clone, Debug)]
pub struct ExportOptions {
    pub signing: SigningStyle,
    /// Apple team id (e.g. `ABCDE12345`); optional until credentials exist (M2).
    pub team_id: Option<String>,
}

pub fn valid_team_id(t: &str) -> bool {
    t.len() == 10 && t.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Export options for an App Store Connect IPA that is exported to disk (the
/// upload itself is a separate, later step). Build/version numbers are never
/// changed by Xcode (`manageAppVersionAndBuildNumber = false`).
pub fn export_options_plist(opts: &ExportOptions) -> Result<String> {
    if let Some(t) = &opts.team_id
        && !valid_team_id(t)
    {
        return Err(invalid("team id", "must be 10 uppercase letters/digits"));
    }
    let mut d = Dictionary::new();
    d.insert("method".into(), "app-store-connect".into());
    d.insert("destination".into(), "export".into());
    d.insert("manageAppVersionAndBuildNumber".into(), false.into());
    d.insert("uploadSymbols".into(), true.into());
    d.insert(
        "signingStyle".into(),
        match opts.signing {
            SigningStyle::Automatic => "automatic",
            SigningStyle::Manual => "manual",
        }
        .into(),
    );
    if let Some(t) = &opts.team_id {
        d.insert("teamID".into(), t.clone().into());
    }
    let mut out = Vec::new();
    plist::to_writer_xml(&mut out, &plist::Value::Dictionary(d))
        .map_err(|e| XcodeError::Ipa(format!("cannot write plist: {e}")))?;
    String::from_utf8(out).map_err(|e| XcodeError::Ipa(e.to_string()))
}
