//! Worker-side storage for App Store Connect API keys.
//!
//! The key (`.p8`) lives in an owner-only file under `<root>/secrets/`, outside
//! any job workspace. The database only holds the *reference* (file stem).
//! Nothing here ever logs or returns key material except `read_key`, which is
//! meant for the JWT signer and the per-upload Transporter key directory.

mod acl;
pub mod android;
mod exec;
pub mod protect;

use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum SigningError {
    #[error("invalid reference {0:?}: use 1-64 of [A-Za-z0-9._-], not starting with '.'")]
    InvalidRef(String),
    #[error("the key is not a PEM PKCS#8 ECDSA P-256 private key")]
    InvalidKey,
    #[error("no key stored for reference {0:?}")]
    Missing(String),
    #[error("key file {0} is accessible by other users; expected owner-only (0600)")]
    Permissions(PathBuf),
    #[error("the keystore for {0:?} is accessible by other users; expected owner-only{1}")]
    LooseAccess(String, String),
    #[error("{0}")]
    InvalidKeystore(String),
    #[error("{0}")]
    Protect(String),
    #[error("{0}")]
    Corrupt(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, SigningError>;

pub fn validate_ref(r: &str) -> Result<()> {
    let ok = !r.is_empty()
        && r.len() <= 64
        && !r.starts_with('.')
        && r.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(SigningError::InvalidRef(r.to_string()))
    }
}

/// Checks that `pem` is an ECDSA P-256 private key (what App Store Connect issues).
pub fn validate_key_pem(pem: &str) -> Result<()> {
    let kp = rcgen::KeyPair::from_pem(pem).map_err(|_| SigningError::InvalidKey)?;
    if kp.algorithm() == &rcgen::PKCS_ECDSA_P256_SHA256 {
        Ok(())
    } else {
        Err(SigningError::InvalidKey)
    }
}

#[derive(Clone, Debug)]
pub struct SecretStore {
    dir: PathBuf,
}

impl SecretStore {
    pub fn new(root: &Path) -> Self {
        Self {
            dir: root.join("secrets"),
        }
    }

    pub fn key_path(&self, r: &str) -> Result<PathBuf> {
        validate_ref(r)?;
        Ok(self.dir.join(format!("{r}.p8")))
    }

    /// Validates and stores the key, replacing any existing one atomically.
    pub fn put_key(&self, r: &str, pem: &str) -> Result<()> {
        validate_key_pem(pem)?;
        let target = self.key_path(r)?;
        std::fs::create_dir_all(&self.dir)?;
        restrict_dir(&self.dir)?;
        let tmp = self.dir.join(format!(".{r}.tmp"));
        write_private(&tmp, pem.as_bytes())?;
        std::fs::rename(&tmp, &target)?;
        Ok(())
    }

    pub fn read_key(&self, r: &str) -> Result<String> {
        let p = self.key_path(r)?;
        self.check_permissions(r)?;
        std::fs::read_to_string(&p).map_err(|e| missing_or_io(e, r))
    }

    pub fn exists(&self, r: &str) -> bool {
        self.key_path(r).map(|p| p.is_file()).unwrap_or(false)
    }

    pub fn remove(&self, r: &str) -> Result<bool> {
        let p = self.key_path(r)?;
        match std::fs::remove_file(&p) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Fails when anyone but the owner can read the key: group/other bits on Unix, any other
    /// trustee (or inherited ACL) on Windows.
    pub fn check_permissions(&self, r: &str) -> Result<()> {
        let p = self.key_path(r)?;
        std::fs::metadata(&p).map_err(|e| missing_or_io(e, r))?;
        if !is_owner_only(&p)? {
            return Err(SigningError::Permissions(p));
        }
        Ok(())
    }
}

fn missing_or_io(e: std::io::Error, r: &str) -> SigningError {
    if e.kind() == std::io::ErrorKind::NotFound {
        SigningError::Missing(r.to_string())
    } else {
        e.into()
    }
}

/// Writes a new file readable only by the owner (0600 on Unix, a protected owner-only ACL on
/// Windows). The file is locked down while still empty, before any secret is written.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    #[cfg(windows)]
    acl::restrict(path, false)?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(())
}

/// Makes `dir` owner-only (0700 on Unix; protected ACL with inheritable entries on Windows).
pub fn restrict_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    acl::restrict(dir, true)?;
    let _ = dir;
    Ok(())
}

/// Whether only the owner (plus SYSTEM/Administrators on Windows) can access `path`.
/// Why [`is_owner_only`] said no, for the operator: on Windows the trustees (SIDs and well-known aliases, no
/// secrets) of the unexpected allow entries and whether inheritance is cut; empty elsewhere.
pub(crate) fn access_detail(path: &Path) -> String {
    #[cfg(windows)]
    {
        acl::explain(path).map(|d| format!(" ({d})")).unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        String::new()
    }
}

pub fn is_owner_only(path: &Path) -> Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)?.permissions().mode();
        Ok(mode & 0o077 == 0)
    }
    #[cfg(windows)]
    {
        Ok(acl::is_owner_only(path)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> String {
        rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .unwrap()
            .serialize_pem()
    }

    #[test]
    fn refs_are_validated() {
        for bad in ["", ".hidden", "a/b", "a\\b", "..", "x y", &"a".repeat(65)] {
            assert!(validate_ref(bad).is_err(), "{bad}");
        }
        assert!(validate_ref("team-A.1_x").is_ok());
    }

    #[test]
    fn stores_reads_and_removes() {
        let d = tempfile::tempdir().unwrap();
        let s = SecretStore::new(d.path());
        let pem = test_key();
        s.put_key("k1", &pem).unwrap();
        assert!(s.exists("k1"));
        assert_eq!(s.read_key("k1").unwrap(), pem);
        assert!(s.remove("k1").unwrap());
        assert!(!s.remove("k1").unwrap());
        assert!(matches!(s.read_key("k1"), Err(SigningError::Missing(_))));
    }

    #[test]
    fn rejects_non_p256_or_garbage_keys() {
        let d = tempfile::tempdir().unwrap();
        let s = SecretStore::new(d.path());
        assert!(matches!(s.put_key("k", "not a key"), Err(SigningError::InvalidKey)));
        let p384 = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384)
            .unwrap()
            .serialize_pem();
        assert!(matches!(s.put_key("k", &p384), Err(SigningError::InvalidKey)));
        assert!(!s.exists("k"));
    }

    #[cfg(unix)]
    #[test]
    fn loose_permissions_are_refused() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let s = SecretStore::new(d.path());
        s.put_key("k", &test_key()).unwrap();
        let p = s.key_path("k").unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(s.read_key("k"), Err(SigningError::Permissions(_))));
    }

    #[cfg(windows)]
    fn icacls_out(args: &[&std::ffi::OsStr]) -> String {
        let out = std::process::Command::new(exec::system32("icacls.exe"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[cfg(windows)]
    #[test]
    fn windows_private_files_have_no_users_or_everyone_entries() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("secret.bin");
        write_private(&f, b"top secret").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"top secret");
        assert!(is_owner_only(&f).unwrap());
        let listing = icacls_out(&[f.as_os_str()]);
        for broad in ["Everyone", "BUILTIN\\Users", "Authenticated Users", "(I)"] {
            assert!(!listing.contains(broad), "{broad} in\n{listing}");
        }
        assert!(listing.contains("NT AUTHORITY\\SYSTEM"), "{listing}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_check_fails_when_another_group_gets_access() {
        let d = tempfile::tempdir().unwrap();
        let s = SecretStore::new(d.path());
        s.put_key("k", &test_key()).unwrap();
        s.check_permissions("k").unwrap();
        let p = s.key_path("k").unwrap();
        icacls_out(&[p.as_os_str(), "/grant".as_ref(), "*S-1-5-32-545:R".as_ref()]);
        assert!(matches!(s.check_permissions("k"), Err(SigningError::Permissions(_))));
        assert!(matches!(s.read_key("k"), Err(SigningError::Permissions(_))));
        // Re-writing the key resets the ACL.
        s.put_key("k", &test_key()).unwrap();
        s.check_permissions("k").unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_inherited_acl_is_not_private() {
        // A plain file in the temp dir inherits its parent's entries (other users/groups).
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("plain.txt");
        std::fs::write(&f, b"x").unwrap();
        assert!(!is_owner_only(&f).unwrap());
        restrict_dir(d.path()).unwrap();
        let g = d.path().join("inside.txt");
        std::fs::write(&g, b"x").unwrap();
        // Inherits from the restricted dir, so it is not marked protected.
        assert!(!is_owner_only(&g).unwrap());
        assert!(is_owner_only(d.path()).unwrap());
    }
}
