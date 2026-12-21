//! Protection of small secrets at rest.
//!
//! Windows: DPAPI (`CryptProtectData`, current-user scope, fixed application entropy), reached
//! through the system Windows PowerShell with the data on stdin so nothing secret appears in argv.
//! The blob only decrypts for the same Windows user on the same machine profile.
//!
//! Elsewhere there is no OS key store to lean on: the value is stored as-is in a file that the
//! caller keeps owner-only (0600), and the record says so (`Protection::File`).

use crate::{Result, SigningError};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protection {
    /// Windows DPAPI, current-user scope.
    Dpapi,
    /// Plain value in an owner-only file.
    File,
}

impl Protection {
    /// The protection this platform applies to new secrets.
    pub fn native() -> Self {
        if cfg!(windows) { Self::Dpapi } else { Self::File }
    }
}

/// Protects `data`, returning an opaque text blob that [`unprotect`] reverses.
pub fn protect(method: Protection, data: &[u8]) -> Result<String> {
    match method {
        Protection::File => Ok(STANDARD.encode(data)),
        Protection::Dpapi => dpapi(data, true),
    }
}

/// Reverses [`protect`].
pub fn unprotect(method: Protection, blob: &str) -> Result<Vec<u8>> {
    match method {
        Protection::File => STANDARD
            .decode(blob.trim())
            .map_err(|_| SigningError::Corrupt("the stored secret is not valid".into())),
        Protection::Dpapi => {
            let b64 = dpapi(blob.trim().as_bytes(), false)?;
            STANDARD
                .decode(b64.trim())
                .map_err(|_| SigningError::Corrupt("the stored secret is not valid".into()))
        }
    }
}

#[cfg(windows)]
fn dpapi(input: &[u8], protect: bool) -> Result<String> {
    use std::process::Command;
    use std::time::Duration;
    // `input` is base64 text in both directions. Single quotes only: no shell quoting issues.
    let (fun, arg) = if protect {
        ("Protect", "$b")
    } else {
        ("Unprotect", "$b")
    };
    let script = format!(
        "$ErrorActionPreference='Stop';Add-Type -AssemblyName System.Security;\
         $e=[Text.Encoding]::UTF8.GetBytes('jbb-android-keystore-v1');\
         $b=[Convert]::FromBase64String([Console]::In.ReadToEnd().Trim());\
         [Console]::Out.Write([Convert]::ToBase64String([Security.Cryptography.ProtectedData]::{fun}({arg},$e,\
         [Security.Cryptography.DataProtectionScope]::CurrentUser)))"
    );
    let mut cmd = Command::new(crate::exec::system32("WindowsPowerShell/v1.0/powershell.exe"));
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    let stdin = if protect {
        STANDARD.encode(input).into_bytes()
    } else {
        input.to_vec()
    };
    let out = crate::exec::run(cmd, Some(&stdin), Duration::from_secs(60))
        .map_err(|e| SigningError::Protect(format!("DPAPI helper failed to run: {e}")))?;
    if !out.success {
        return Err(SigningError::Protect(
            "DPAPI could not process the secret (was it stored by another Windows user?)".into(),
        ));
    }
    String::from_utf8(out.stdout).map_err(|_| SigningError::Protect("DPAPI returned unexpected output".into()))
}

#[cfg(not(windows))]
fn dpapi(_input: &[u8], _protect: bool) -> Result<String> {
    Err(SigningError::Protect(
        "this secret is protected with Windows DPAPI and cannot be used on this platform".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_protection_roundtrips() {
        let b = protect(Protection::File, b"s3cret-pw").unwrap();
        assert_eq!(unprotect(Protection::File, &b).unwrap(), b"s3cret-pw");
        assert!(unprotect(Protection::File, "!!!").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_roundtrips_and_hides_the_value() {
        let secret = b"hunter2-correct-horse";
        let blob = protect(Protection::Dpapi, secret).unwrap();
        assert!(!blob.contains("hunter2"));
        assert!(!STANDARD.decode(&blob).unwrap().windows(7).any(|w| w == b"hunter2"));
        assert_eq!(unprotect(Protection::Dpapi, &blob).unwrap(), secret);
        assert!(unprotect(Protection::Dpapi, "AAAA").is_err());
    }
}
