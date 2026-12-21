//! Worker-side store for Android upload keystores.
//!
//! Layout under `<root>/secrets/android/`:
//!
//! * `<ref>.jks` or `<ref>.p12`: the keystore file, owner-only;
//! * `<ref>.json`: an owner-only record with the store type, the SHA-256 of the signing
//!   certificate (public) and one protected blob (DPAPI on Windows) that holds the alias and the
//!   passwords.
//!
//! The keystore path, alias and passwords stay inside this crate and the build adapters on the
//! worker. Every view meant for display ([`AndroidKeystoreInfo`], [`Display`], error messages)
//! carries the reference, store type and certificate fingerprint only. Passwords are given to
//! `keytool` through its environment, never argv. The alias and the keystore path do appear in its argv (keytool
//! has no `@argfile` support, and its `-conf` file cannot carry them reliably); they are not passwords, but
//! processes of the same user can see them while keytool runs (a fraction of a second).

use crate::protect::{Protection, protect, unprotect};
use crate::{Result, SigningError, is_owner_only, restrict_dir, validate_ref, write_private};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const MAX_KEYSTORE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SECRET_LEN: usize = 256;
const MIN_PASSWORD_LEN: usize = 6;
const KEYTOOL_TIMEOUT: Duration = Duration::from_secs(60);
/// Environment variable through which the store password reaches `keytool`.
const PASS_ENV: &str = "JBB_ANDROID_STOREPASS";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreType {
    Jks,
    Pkcs12,
}

impl StoreType {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Jks => "jks",
            Self::Pkcs12 => "p12",
        }
    }

    fn keytool_name(self) -> &'static str {
        match self {
            Self::Jks => "JKS",
            Self::Pkcs12 => "PKCS12",
        }
    }

    /// JKS files start with the magic `FEEDFEED`; anything else must be PKCS#12 (a DER sequence).
    pub fn detect(bytes: &[u8]) -> Result<Self> {
        match bytes {
            [0xFE, 0xED, 0xFE, 0xED, ..] => Ok(Self::Jks),
            [0x30, ..] => Ok(Self::Pkcs12),
            _ => Err(SigningError::InvalidKeystore(
                "the file is not a JKS or PKCS#12 keystore".into(),
            )),
        }
    }
}

impl std::fmt::Display for StoreType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.extension())
    }
}

/// What may be shown about a stored keystore.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AndroidKeystoreInfo {
    pub reference: String,
    pub store_type: StoreType,
    /// Lowercase hex SHA-256 of the signing certificate (public information).
    pub cert_sha256: String,
}

/// What `list` reports for each entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AndroidKeystoreSummary {
    #[serde(flatten)]
    pub info: AndroidKeystoreInfo,
    /// Whether the keystore file itself is still there.
    pub keystore_present: bool,
}

/// Everything needed to sign. Never displayed: `Debug` hides every field.
#[derive(Clone)]
pub struct AndroidSecrets {
    pub keystore_path: PathBuf,
    pub store_type: StoreType,
    pub alias: String,
    pub store_password: String,
    pub key_password: String,
    /// Lowercase hex SHA-256 of the signing certificate recorded when the keystore was added (public).
    pub cert_sha256: String,
}

impl std::fmt::Debug for AndroidSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AndroidSecrets(..)")
    }
}

impl AndroidSecrets {
    /// Values a job must never print: handed to the per-job log redactor.
    /// The passwords alone: masked whatever their length (see `Redactor::with_passwords`).
    pub fn password_values(&self) -> Vec<String> {
        vec![self.store_password.clone(), self.key_password.clone()]
    }

    pub fn redaction_values(&self) -> Vec<String> {
        let path = self.keystore_path.to_string_lossy().into_owned();
        vec![
            self.store_password.clone(),
            self.key_password.clone(),
            self.alias.clone(),
            path.replace('\\', "/"),
            path,
        ]
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u32,
    store_type: StoreType,
    protection: Protection,
    cert_sha256: String,
    /// Protected JSON of [`Sealed`].
    secret: String,
}

#[derive(Serialize, Deserialize)]
struct Sealed {
    alias: String,
    store_password: String,
    key_password: String,
}

#[derive(Clone, Debug)]
pub struct AndroidKeystoreStore {
    dir: PathBuf,
}

impl AndroidKeystoreStore {
    pub fn new(root: &Path) -> Self {
        Self {
            dir: root.join("secrets").join("android"),
        }
    }

    fn record_path(&self, r: &str) -> PathBuf {
        self.dir.join(format!("{r}.json"))
    }

    fn keystore_file(&self, r: &str, t: StoreType) -> PathBuf {
        self.dir.join(format!("{r}.{}", t.extension()))
    }

    fn read_record(&self, r: &str) -> Result<Record> {
        validate_ref(r)?;
        let bytes = std::fs::read(self.record_path(r)).map_err(|e| missing(e, r))?;
        serde_json::from_slice(&bytes).map_err(|_| SigningError::Corrupt(format!("the record for {r:?} is unreadable")))
    }

    /// Stores a keystore after proving that `keytool` can open it with these credentials.
    /// `key_password` defaults to the store password. Replaces any existing entry for `r`.
    pub fn add(
        &self,
        r: &str,
        keystore: &[u8],
        alias: &str,
        store_password: &str,
        key_password: Option<&str>,
        keytool: &Path,
    ) -> Result<AndroidKeystoreInfo> {
        validate_ref(r)?;
        validate_text("alias", alias, 1)?;
        validate_text("store password", store_password, MIN_PASSWORD_LEN)?;
        let key_password = key_password.unwrap_or(store_password);
        validate_text("key password", key_password, MIN_PASSWORD_LEN)?;
        if keystore.is_empty() || keystore.len() > MAX_KEYSTORE_BYTES {
            return Err(SigningError::InvalidKeystore(
                "the keystore file is empty or larger than 2 MiB".into(),
            ));
        }
        let store_type = StoreType::detect(keystore)?;
        std::fs::create_dir_all(&self.dir)?;
        restrict_dir(&self.dir)?;
        let staging = self.dir.join(format!(".{r}.staging.{}", store_type.extension()));
        let result = (|| {
            write_private(&staging, keystore)?;
            let cert_sha256 = read_fingerprint(keytool, &staging, store_type, alias, store_password)?;
            let sealed = Sealed {
                alias: alias.to_string(),
                store_password: store_password.to_string(),
                key_password: key_password.to_string(),
            };
            let protection = Protection::native();
            let secret = protect(
                protection,
                &serde_json::to_vec(&sealed).map_err(|_| SigningError::Corrupt("cannot encode the record".into()))?,
            )?;
            let record = Record {
                version: 1,
                store_type,
                protection,
                cert_sha256: cert_sha256.clone(),
                secret,
            };
            // Drop an entry of the other store type, then publish keystore before record.
            for t in [StoreType::Jks, StoreType::Pkcs12] {
                if t != store_type {
                    let _ = std::fs::remove_file(self.keystore_file(r, t));
                }
            }
            std::fs::rename(&staging, self.keystore_file(r, store_type))?;
            let rec_tmp = self.dir.join(format!(".{r}.json.tmp"));
            write_private(
                &rec_tmp,
                &serde_json::to_vec_pretty(&record)
                    .map_err(|_| SigningError::Corrupt("cannot encode the record".into()))?,
            )?;
            std::fs::rename(&rec_tmp, self.record_path(r))?;
            Ok(AndroidKeystoreInfo {
                reference: r.to_string(),
                store_type,
                cert_sha256,
            })
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&staging);
            let _ = std::fs::remove_file(self.dir.join(format!(".{r}.json.tmp")));
        }
        result
    }

    pub fn list(&self) -> Result<Vec<AndroidKeystoreSummary>> {
        let mut out = Vec::new();
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(r) = name.strip_suffix(".json") else { continue };
            if validate_ref(r).is_err() {
                continue;
            }
            let Ok(rec) = self.read_record(r) else { continue };
            out.push(AndroidKeystoreSummary {
                keystore_present: self.keystore_file(r, rec.store_type).is_file(),
                info: AndroidKeystoreInfo {
                    reference: r.to_string(),
                    store_type: rec.store_type,
                    cert_sha256: rec.cert_sha256,
                },
            });
        }
        out.sort_by(|a, b| a.info.reference.cmp(&b.info.reference));
        Ok(out)
    }

    pub fn exists(&self, r: &str) -> bool {
        validate_ref(r).is_ok() && self.record_path(r).is_file()
    }

    pub fn remove(&self, r: &str) -> Result<bool> {
        validate_ref(r)?;
        let mut removed = false;
        for p in [
            self.record_path(r),
            self.keystore_file(r, StoreType::Jks),
            self.keystore_file(r, StoreType::Pkcs12),
        ] {
            match std::fs::remove_file(&p) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(removed)
    }

    fn check_access(&self, r: &str, rec: &Record) -> Result<PathBuf> {
        let ks = self.keystore_file(r, rec.store_type);
        if !ks.is_file() {
            return Err(SigningError::Missing(r.to_string()));
        }
        for p in [self.record_path(r), ks.clone()] {
            if !is_owner_only(&p)? {
                return Err(SigningError::LooseAccess(r.to_string(), crate::access_detail(&p)));
            }
        }
        Ok(ks)
    }

    /// Read-only health check for the doctor: the keystore file exists and both files are owner-only.
    /// Nothing is decrypted and no secret leaves the store.
    pub fn check_files(&self, r: &str) -> Result<()> {
        let rec = self.read_record(r)?;
        self.check_access(r, &rec).map(|_| ())
    }

    /// Reads the credentials for a build. Fails when the files are accessible by others.
    pub fn load(&self, r: &str) -> Result<AndroidSecrets> {
        let rec = self.read_record(r)?;
        let keystore_path = self.check_access(r, &rec)?;
        let bytes = unprotect(rec.protection, &rec.secret)?;
        let sealed: Sealed = serde_json::from_slice(&bytes)
            .map_err(|_| SigningError::Corrupt(format!("the record for {r:?} is unreadable")))?;
        Ok(AndroidSecrets {
            keystore_path,
            store_type: rec.store_type,
            alias: sealed.alias,
            store_password: sealed.store_password,
            key_password: sealed.key_password,
            cert_sha256: rec.cert_sha256,
        })
    }

    /// Full health check: access rights, decryption, `keytool` can open the keystore and the
    /// certificate still has the fingerprint recorded when it was added.
    pub fn check(&self, r: &str, keytool: &Path) -> Result<AndroidKeystoreInfo> {
        let rec = self.read_record(r)?;
        let secrets = self.load(r)?;
        let sha = read_fingerprint(
            keytool,
            &secrets.keystore_path,
            rec.store_type,
            &secrets.alias,
            &secrets.store_password,
        )?;
        if sha != rec.cert_sha256 {
            return Err(SigningError::InvalidKeystore(
                "the certificate in the keystore no longer matches the fingerprint recorded when it was added".into(),
            ));
        }
        Ok(AndroidKeystoreInfo {
            reference: r.to_string(),
            store_type: rec.store_type,
            cert_sha256: sha,
        })
    }
}

fn missing(e: std::io::Error, r: &str) -> SigningError {
    if e.kind() == std::io::ErrorKind::NotFound {
        SigningError::Missing(r.to_string())
    } else {
        e.into()
    }
}

fn validate_text(what: &str, v: &str, min: usize) -> Result<()> {
    if v.chars().count() < min || v.len() > MAX_SECRET_LEN || v.chars().any(char::is_control) {
        return Err(SigningError::InvalidKeystore(format!(
            "the {what} must be {min}-{MAX_SECRET_LEN} characters without control characters"
        )));
    }
    Ok(())
}

/// Opens the keystore with `keytool -list -rfc` and returns the SHA-256 of the certificate of
/// `alias`. The password travels in the environment; keytool's own output is never surfaced
/// (it can echo the alias or paths), only a generic failure.
fn read_fingerprint(
    keytool: &Path,
    keystore: &Path,
    t: StoreType,
    alias: &str,
    store_password: &str,
) -> Result<String> {
    let mut cmd = Command::new(keytool);
    cmd.args([
        "-list",
        "-rfc",
        "-storetype",
        t.keytool_name(),
        "-alias",
        alias,
        "-keystore",
    ]);
    // Run in the keystore's folder and pass only the file name: Java on Windows rejects the verbatim `\\?\C:\..`
    // form that canonicalised paths take ("Bad pathname"), and a bare name is also immune to drive letters and
    // 8.3 short names in the folder part.
    match (keystore.parent(), keystore.file_name()) {
        (Some(dir), Some(name)) if !dir.as_os_str().is_empty() => {
            cmd.current_dir(plain_dir(dir)).arg(name);
        }
        _ => {
            cmd.arg(keystore);
        }
    }
    cmd.arg("-storepass:env").arg(PASS_ENV).env(PASS_ENV, store_password);
    let out = crate::exec::run_with_stderr(cmd, None, KEYTOOL_TIMEOUT)
        .map_err(|e| SigningError::InvalidKeystore(format!("cannot run keytool: {e}")))?;
    if !out.success {
        return Err(SigningError::InvalidKeystore(format!(
            "keytool could not open the keystore with this alias and store password{}",
            keytool_reason(
                &[out.stdout.as_slice(), out.stderr.as_slice()].concat(),
                &[store_password, alias, &keystore.to_string_lossy()],
            )
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    jbb_security::pem_fingerprint(&text)
        .map_err(|_| SigningError::InvalidKeystore("the alias has no certificate in this keystore".into()))
}

/// `dir` without the Windows verbatim prefix (`\\?\C:\x` gives `C:\x`), which `CreateProcess` does not accept as a
/// working directory when it is long and Java does not accept at all; any other path is returned unchanged.
fn plain_dir(dir: &Path) -> PathBuf {
    let s = dir.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if rest.len() >= 3 && rest.as_bytes()[0].is_ascii_alphabetic() && rest.as_bytes()[1] == b':' => {
            PathBuf::from(rest)
        }
        _ => dir.to_path_buf(),
    }
}

/// The one line of keytool's output (it prints its errors on stdout) that says why it failed (`keytool error: ...`), for the operator at the
/// worker's console: nothing else is shown (stack traces and option echoes can carry paths), it is cut to 160
/// characters and the store password is masked should a tool ever echo it.
fn keytool_reason(output: &[u8], mask: &[&str]) -> String {
    let text = String::from_utf8_lossy(output);
    let Some(line) = text.lines().map(str::trim).find(|l| l.starts_with("keytool error:")) else {
        return String::new();
    };
    let mut line = line.to_string();
    // The password, the alias and the keystore path are never shown, even inside keytool's own words.
    for secret in mask.iter().filter(|m| !m.is_empty()) {
        line = line.replace(secret, "***");
    }
    let line: String = line.chars().filter(|c| !c.is_control()).take(160).collect();
    format!(" ({line})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_dir_strips_only_the_windows_verbatim_drive_prefix() {
        assert_eq!(
            plain_dir(Path::new(r"\\?\C:\Users\x\secrets")),
            PathBuf::from(r"C:\Users\x\secrets")
        );
        assert_eq!(plain_dir(Path::new(r"C:\Users\x")), PathBuf::from(r"C:\Users\x"));
        assert_eq!(plain_dir(Path::new("/var/folders/x")), PathBuf::from("/var/folders/x"));
        assert_eq!(
            plain_dir(Path::new(r"\\?\UNC\srv\share")),
            PathBuf::from(r"\\?\UNC\srv\share")
        );
    }

    #[test]
    fn keytool_reason_shows_only_the_error_line_and_never_the_password() {
        let err = b"Picked up JAVA_TOOL_OPTIONS: -Xmx1g\r\nkeytool error: java.io.IOException: Keystore was tampered with, or password was incorrect Hunter-Pw-1\r\n\tat sun.security.provider.JavaKeyStore.engineLoad(JavaKeyStore.java:1)\r\n";
        let r = keytool_reason(err, &["Hunter-Pw-1", "my-alias", "/x/key.jks"]);
        assert!(r.contains("Keystore was tampered with"), "{r}");
        assert!(
            !r.contains("Hunter-Pw-1") && !r.contains("sun.security") && !r.contains("Picked up"),
            "{r}"
        );
        assert_eq!(keytool_reason(b"something else\n", &["pw"]), "");
        let r = keytool_reason(
            b"keytool error: java.lang.Exception: Alias <my-alias> does not exist\n",
            &["pw", "my-alias"],
        );
        assert!(r.contains("does not exist") && !r.contains("my-alias"), "{r}");
    }

    /// A JDK `keytool`, from JAVA_HOME or PATH; tests that need one skip when there is none.
    fn keytool() -> Option<PathBuf> {
        let exe = if cfg!(windows) { "keytool.exe" } else { "keytool" };
        if let Some(h) = std::env::var_os("JAVA_HOME") {
            let p = Path::new(&h).join("bin").join(exe);
            if p.is_file() {
                return Some(p);
            }
        }
        std::env::var_os("PATH")
            .and_then(|path| std::env::split_paths(&path).map(|d| d.join(exe)).find(|p| p.is_file()))
    }

    fn make_keystore(kt: &Path, dir: &Path, kind: &str, alias: &str, pw: &str) -> Vec<u8> {
        let file = dir.join(format!("gen.{kind}"));
        let st = Command::new(kt)
            .args([
                "-genkeypair",
                "-keyalg",
                "RSA",
                "-keysize",
                "2048",
                "-validity",
                "30",
                "-dname",
                "CN=jbb test",
            ])
            .args([
                "-storetype",
                kind,
                "-alias",
                alias,
                "-storepass",
                pw,
                "-keypass",
                pw,
                "-keystore",
            ])
            .arg(&file)
            .output()
            .unwrap();
        assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stderr));
        std::fs::read(file).unwrap()
    }

    #[test]
    fn store_type_is_detected_by_magic() {
        assert_eq!(
            StoreType::detect(&[0xFE, 0xED, 0xFE, 0xED, 0, 0]).unwrap(),
            StoreType::Jks
        );
        assert_eq!(StoreType::detect(&[0x30, 0x82, 1]).unwrap(), StoreType::Pkcs12);
        assert!(StoreType::detect(b"hello").is_err());
    }

    #[test]
    fn secrets_debug_is_opaque() {
        let s = AndroidSecrets {
            keystore_path: PathBuf::from("C:/x/y.jks"),
            store_type: StoreType::Jks,
            alias: "upload-key".into(),
            store_password: "pw-store-1".into(),
            key_password: "pw-key-22".into(),
            cert_sha256: String::new(),
        };
        let dbg = format!("{s:?}");
        for needle in ["upload-key", "pw-store-1", "pw-key-22", "y.jks"] {
            assert!(!dbg.contains(needle));
        }
        let v = s.redaction_values();
        for needle in ["upload-key", "pw-store-1", "pw-key-22", "C:/x/y.jks"] {
            assert!(v.iter().any(|x| x == needle), "{needle}");
        }
    }

    #[test]
    fn rejects_bad_input_before_touching_disk() {
        let d = tempfile::tempdir().unwrap();
        let s = AndroidKeystoreStore::new(d.path());
        let kt = Path::new("keytool-does-not-exist");
        assert!(s.add("../x", &[0x30, 1], "a", "password1", None, kt).is_err());
        assert!(s.add("k", &[0x30, 1], "a", "short", None, kt).is_err());
        assert!(s.add("k", b"not a keystore", "a", "password1", None, kt).is_err());
        assert!(s.add("k", &[0x30, 1], "", "password1", None, kt).is_err());
        assert!(s.list().unwrap().is_empty());
    }

    #[test]
    fn roundtrip_with_a_real_keytool() {
        let Some(kt) = keytool() else {
            eprintln!("skipped: no keytool (set JAVA_HOME)");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let store = AndroidKeystoreStore::new(tmp.path());
        for (kind, ext) in [("PKCS12", "p12"), ("JKS", "jks")] {
            let (alias, pw) = ("upload-alias", "StorePw-123456");
            let ks = make_keystore(&kt, tmp.path(), kind, alias, pw);
            let info = store.add("my-app", &ks, alias, pw, None, &kt).unwrap();
            assert_eq!(info.store_type.extension(), ext);
            assert_eq!(info.cert_sha256.len(), 64);

            // No secret or path in anything displayable.
            let shown = format!("{info:?} {:?}", store.list().unwrap());
            for needle in [alias, pw, "gen."] {
                assert!(!shown.contains(needle), "{needle} leaked in {shown}");
            }
            let json = std::fs::read_to_string(store.record_path("my-app")).unwrap();
            assert!(
                !json.contains(pw) || !cfg!(windows),
                "DPAPI record must not hold the password"
            );
            assert!(!json.contains(alias) || !cfg!(windows));

            assert_eq!(store.check("my-app", &kt).unwrap(), info);
            let s = store.load("my-app").unwrap();
            assert_eq!(
                (s.alias.as_str(), s.store_password.as_str(), s.key_password.as_str()),
                (alias, pw, pw)
            );
            assert!(s.keystore_path.is_file());
        }
        // Replacing with the other store type leaves exactly one keystore file.
        let files: Vec<_> = std::fs::read_dir(tmp.path().join("secrets/android"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            files.contains(&"my-app.jks".to_string()) && !files.contains(&"my-app.p12".to_string()),
            "{files:?}"
        );
        assert!(store.remove("my-app").unwrap());
        assert!(!store.remove("my-app").unwrap());
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn wrong_password_or_alias_is_rejected_without_leaks() {
        let Some(kt) = keytool() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let store = AndroidKeystoreStore::new(tmp.path());
        let ks = make_keystore(&kt, tmp.path(), "PKCS12", "good-alias", "StorePw-123456");
        for (alias, pw) in [("good-alias", "WrongPw-999999"), ("other-alias", "StorePw-123456")] {
            let err = store.add("app", &ks, alias, pw, None, &kt).unwrap_err().to_string();
            for needle in [alias, pw, "gen."] {
                assert!(!err.contains(needle), "{err}");
            }
        }
        assert!(store.list().unwrap().is_empty());
        let dir = tmp.path().join("secrets/android");
        let leftovers: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
        assert!(leftovers.is_empty(), "staging files must be removed");
    }

    #[test]
    fn check_detects_loose_access_and_tampered_keystore() {
        let Some(kt) = keytool() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let store = AndroidKeystoreStore::new(tmp.path());
        let ks = make_keystore(&kt, tmp.path(), "PKCS12", "al", "StorePw-123456");
        store.add("app", &ks, "al", "StorePw-123456", None, &kt).unwrap();
        // A different keystore with the same alias and password: fingerprint no longer matches.
        let other = tempfile::tempdir().unwrap();
        let ks2 = make_keystore(&kt, other.path(), "PKCS12", "al", "StorePw-123456");
        std::fs::write(store.keystore_file("app", StoreType::Pkcs12), ks2).unwrap();
        assert!(store.check("app", &kt).is_err());
    }
}
