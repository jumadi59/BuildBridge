//! Saved worker profiles: connection settings plus the API token.
//!
//! The token lives apart from the profile, in one of two places:
//! * a separate owner-only file (mode 0600 on Unix; under the user's profile directory on Windows);
//! * the macOS Keychain (`ProfileStore::for_user` on macOS), service `dev.jumbox.jbb`, account =
//!   profile name. A token left in a file by an older version is moved into the Keychain the first
//!   time it is read, and the file is removed only after the Keychain accepted it.
//!
//! `ProfileStore::new` always uses files, so tests and `--config-dir` are deterministic. The Keychain
//! is never silently replaced by a file: if it is unavailable the call fails with a message that
//! says so. `JBB_TOKEN_STORE=file` is the explicit way to choose files.

use crate::{ApiClient, ClientError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub url: String,
    /// Pinned CA (PEM) for `https://` workers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_pem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

impl Profile {
    pub fn client(&self, token: &str) -> Result<ApiClient> {
        ApiClient::with_ca(&self.url, token, self.ca_pem.as_deref())
    }
}

/// Where the API tokens are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenStorage {
    File,
    #[cfg(target_os = "macos")]
    Keychain,
}

pub struct ProfileStore {
    dir: PathBuf,
    storage: TokenStorage,
}

#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "dev.jumbox.jbb";

#[cfg(target_os = "macos")]
fn keychain_error(action: &str, e: &security_framework::base::Error) -> ClientError {
    ClientError::Unexpected(format!(
        "the macOS Keychain could not {action} the token ({e}). If this is an SSH or locked session, \
         unlock the Keychain or set JBB_TOKEN_STORE=file to keep tokens in a private file instead"
    ))
}

/// errSecItemNotFound
#[cfg(target_os = "macos")]
const KEYCHAIN_NOT_FOUND: i32 = -25300;

fn valid_name(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && !name.starts_with('.')
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(data)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)
    }
}

impl ProfileStore {
    /// Tokens in files under `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            storage: TokenStorage::File,
        }
    }

    /// The user's own store: tokens in the macOS Keychain on macOS (unless `JBB_TOKEN_STORE=file`),
    /// in files elsewhere.
    pub fn for_user(dir: impl Into<PathBuf>) -> Self {
        #[cfg(target_os = "macos")]
        {
            let mut store = Self::new(dir);
            if std::env::var("JBB_TOKEN_STORE").ok().as_deref() != Some("file") {
                store.storage = TokenStorage::Keychain;
            }
            store
        }
        #[cfg(not(target_os = "macos"))]
        Self::new(dir)
    }

    pub fn storage(&self) -> TokenStorage {
        self.storage
    }

    fn put_token(&self, name: &str, token: &str) -> Result<()> {
        match self.storage {
            TokenStorage::File => {
                std::fs::create_dir_all(self.dir.join("tokens"))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(self.dir.join("tokens"), std::fs::Permissions::from_mode(0o700))?;
                }
                write_private(&self.token_path(name), token.as_bytes())?;
                Ok(())
            }
            #[cfg(target_os = "macos")]
            TokenStorage::Keychain => {
                security_framework::passwords::set_generic_password(KEYCHAIN_SERVICE, name, token.as_bytes())
                    .map_err(|e| keychain_error("store", &e))?;
                // The Keychain holds it now; a copy left by an older version must not linger.
                let _ = std::fs::remove_file(self.token_path(name));
                Ok(())
            }
        }
    }

    fn get_token(&self, name: &str) -> Result<String> {
        match self.storage {
            TokenStorage::File => Ok(std::fs::read_to_string(self.token_path(name))?.trim().to_string()),
            #[cfg(target_os = "macos")]
            TokenStorage::Keychain => {
                match security_framework::passwords::get_generic_password(KEYCHAIN_SERVICE, name) {
                    Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).trim().to_string()),
                    Err(e) if e.code() == KEYCHAIN_NOT_FOUND => {
                        // Written by an older version: move it into the Keychain.
                        let legacy = std::fs::read_to_string(self.token_path(name))
                            .map_err(|_| {
                                ClientError::InvalidInput(format!("no saved token for worker profile `{name}`"))
                            })?
                            .trim()
                            .to_string();
                        self.put_token(name, &legacy)?;
                        Ok(legacy)
                    }
                    Err(e) => Err(keychain_error("read", &e)),
                }
            }
        }
    }

    fn drop_token(&self, name: &str) {
        let _ = std::fs::remove_file(self.token_path(name));
        #[cfg(target_os = "macos")]
        if self.storage == TokenStorage::Keychain {
            let _ = security_framework::passwords::delete_generic_password(KEYCHAIN_SERVICE, name);
        }
    }

    /// Per-user default location.
    pub fn default_dir() -> PathBuf {
        let var = |v: &str| std::env::var_os(v).map(PathBuf::from);
        if cfg!(target_os = "macos") {
            var("HOME").map(|h| h.join("Library/Application Support/JumboxBuildBridge/client"))
        } else if cfg!(windows) {
            var("APPDATA").map(|h| h.join("JumboxBuildBridge").join("client"))
        } else {
            var("XDG_CONFIG_HOME")
                .or_else(|| var("HOME").map(|h| h.join(".config")))
                .map(|h| h.join("jumbox-build-bridge"))
        }
        .unwrap_or_else(|| PathBuf::from(".jbb-client"))
    }

    fn profile_path(&self, name: &str) -> PathBuf {
        self.dir.join("profiles").join(format!("{name}.json"))
    }

    fn token_path(&self, name: &str) -> PathBuf {
        self.dir.join("tokens").join(format!("{name}.token"))
    }

    fn check(name: &str) -> Result<()> {
        if valid_name(name) {
            Ok(())
        } else {
            Err(ClientError::InvalidInput(
                "profile names are 1-48 characters of [A-Za-z0-9._-]".into(),
            ))
        }
    }

    pub fn save(&self, profile: &Profile, token: &str) -> Result<()> {
        Self::check(&profile.name)?;
        std::fs::create_dir_all(self.dir.join("profiles"))?;
        let json = serde_json::to_vec_pretty(profile).map_err(|e| ClientError::Unexpected(e.to_string()))?;
        // The token first: a profile without a usable token is worse than no profile.
        self.put_token(&profile.name, token)?;
        std::fs::write(self.profile_path(&profile.name), json)?;
        Ok(())
    }

    pub fn load(&self, name: &str) -> Result<(Profile, String)> {
        Self::check(name)?;
        let json = std::fs::read(self.profile_path(name))
            .map_err(|_| ClientError::InvalidInput(format!("no saved worker profile named `{name}`")))?;
        let profile: Profile = serde_json::from_slice(&json)
            .map_err(|e| ClientError::InvalidInput(format!("profile `{name}` is corrupt: {e}")))?;
        let token = self.get_token(name)?;
        Ok((profile, token))
    }

    pub fn list(&self) -> Result<Vec<Profile>> {
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(self.dir.join("profiles")) else {
            return Ok(out);
        };
        for entry in rd.flatten() {
            if let Ok(json) = std::fs::read(entry.path())
                && let Ok(p) = serde_json::from_slice::<Profile>(&json)
            {
                out.push(p);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Points an existing profile at a new address. The token and the pinned CA are not touched, so the
    /// worker keeps its client identity (and its project access); the pinned CA still has to vouch for
    /// the new address, which is what stops a profile being redirected to an impostor.
    pub fn set_url(&self, name: &str, url: &str) -> Result<Profile> {
        Self::check(name)?;
        let url = url.trim().trim_end_matches('/');
        let parsed = reqwest::Url::parse(url)
            .map_err(|e| ClientError::InvalidInput(format!("`{url}` is not a valid address: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(ClientError::InvalidInput(
                "the address must look like https://<host>:7878".into(),
            ));
        }
        let json = std::fs::read(self.profile_path(name))
            .map_err(|_| ClientError::InvalidInput(format!("no saved worker profile named `{name}`")))?;
        let mut profile: Profile = serde_json::from_slice(&json)
            .map_err(|e| ClientError::InvalidInput(format!("profile `{name}` is corrupt: {e}")))?;
        if profile.ca_pem.is_some() && parsed.scheme() != "https" {
            return Err(ClientError::InvalidInput(
                "this profile pins a CA, so the address must be https://".into(),
            ));
        }
        profile.url = url.to_string();
        let out = serde_json::to_vec_pretty(&profile).map_err(|e| ClientError::Unexpected(e.to_string()))?;
        std::fs::write(self.profile_path(name), out)?;
        Ok(profile)
    }

    pub fn delete(&self, name: &str) -> Result<bool> {
        Self::check(name)?;
        let existed = self.profile_path(name).exists();
        let _ = std::fs::remove_file(self.profile_path(name));
        self.drop_token(name);
        Ok(existed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs against the real macOS Keychain, so it is opt-in:
    /// `cargo test -p jbb-client keychain -- --ignored` on a Mac (the first run may ask for access).
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "uses the real macOS Keychain"]
    fn keychain_round_trip_and_legacy_migration() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::new(dir.path());
        store.storage = TokenStorage::Keychain;
        let name = format!("jbb-test-{}", std::process::id());
        let p = Profile {
            name: name.clone(),
            url: "https://10.0.0.5:7878".into(),
            ca_pem: None,
            fingerprint: None,
        };
        // A token left by an older version is moved into the Keychain on first read.
        std::fs::create_dir_all(dir.path().join("profiles")).unwrap();
        std::fs::create_dir_all(dir.path().join("tokens")).unwrap();
        std::fs::write(
            dir.path().join(format!("profiles/{name}.json")),
            serde_json::to_vec(&p).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.path().join(format!("tokens/{name}.token")), "jbb_legacy").unwrap();
        assert_eq!(store.load(&name).unwrap().1, "jbb_legacy");
        assert!(
            !dir.path().join(format!("tokens/{name}.token")).exists(),
            "legacy file removed"
        );
        assert_eq!(
            store.load(&name).unwrap().1,
            "jbb_legacy",
            "now served from the Keychain"
        );
        // Saving replaces it, and nothing is written to disk.
        store.save(&p, "jbb_new").unwrap();
        assert_eq!(store.load(&name).unwrap().1, "jbb_new");
        assert!(!dir.path().join(format!("tokens/{name}.token")).exists());
        assert!(store.delete(&name).unwrap());
        assert!(store.load(&name).is_err());
    }

    #[test]
    fn set_url_keeps_token_and_pin_and_rejects_bad_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(dir.path());
        let p = Profile {
            name: "mac".into(),
            url: "https://10.0.0.5:7878".into(),
            ca_pem: Some("PEM".into()),
            fingerprint: Some("ab".repeat(32)),
        };
        store.save(&p, "jbb_secret").unwrap();
        let updated = store.set_url("mac", " https://build-mac.local:7878/ ").unwrap();
        assert_eq!(updated.url, "https://build-mac.local:7878");
        let (loaded, token) = store.load("mac").unwrap();
        assert_eq!(loaded.url, "https://build-mac.local:7878");
        assert_eq!(loaded.ca_pem, p.ca_pem);
        assert_eq!(loaded.fingerprint, p.fingerprint);
        assert_eq!(token, "jbb_secret");
        for bad in ["", "build-mac.local", "ftp://x:1", "http://10.0.0.5:7878"] {
            assert!(store.set_url("mac", bad).is_err(), "{bad}");
        }
        assert!(store.set_url("missing", "https://x:1").is_err());
        assert_eq!(store.load("mac").unwrap().0.url, "https://build-mac.local:7878");
    }

    #[test]
    fn save_load_list_delete_and_name_rules() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(dir.path());
        let p = Profile {
            name: "mac-mini".into(),
            url: "https://10.0.0.5:7878".into(),
            ca_pem: Some("PEM".into()),
            fingerprint: Some("ab".repeat(32)),
        };
        store.save(&p, "jbb_secret").unwrap();
        let (loaded, token) = store.load("mac-mini").unwrap();
        assert_eq!(loaded, p);
        assert_eq!(token, "jbb_secret");
        // The profile file never contains the token.
        let json = std::fs::read_to_string(dir.path().join("profiles/mac-mini.json")).unwrap();
        assert!(!json.contains("jbb_secret"));
        assert_eq!(store.list().unwrap(), vec![p]);
        assert!(store.delete("mac-mini").unwrap());
        assert!(store.load("mac-mini").is_err());
        for bad in ["", "../x", ".hidden", "a/b", "a b"] {
            assert!(
                store
                    .save(
                        &Profile {
                            name: bad.into(),
                            url: "u".into(),
                            ca_pem: None,
                            fingerprint: None
                        },
                        "t"
                    )
                    .is_err(),
                "{bad}"
            );
        }
    }
}
