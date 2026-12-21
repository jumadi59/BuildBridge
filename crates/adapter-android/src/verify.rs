//! What was built is read back from the artifact and compared with what the job asked for, like `verify_ipa` on
//! iOS: the application id, `versionCode` and `versionName` must be the job's, and the artifact must be signed with
//! the stored certificate (never unsigned or debug signed).
//!
//! * AAB: `bundletool dump manifest` (the pinned jar, run on the allowlisted `java`) and `keytool -printcert -jarfile`.
//! * APK: `aapt2 dump badging` and `apksigner verify --print-certs` (the SDK's jar, run on `java`).
//!
//! A tool that is missing fails the job here with a clear message; nothing is ever skipped silently.

use crate::config::{AAPT2_TOOL, AndroidConfig, JAVA_TOOL, KEYTOOL_TOOL};
use jbb_config::AndroidOutput;
use jbb_orchestrator::{BuildContext, BuildError, RunSpec};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;

const TOOL_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_TOOL_OUTPUT: usize = 1024 * 1024;

/// What the artifact must say.
#[derive(Clone, Debug)]
pub struct Expected {
    pub package: String,
    pub version_code: u32,
    pub version_name: String,
    /// Lowercase hex SHA-256 of the signing certificate recorded in the keystore store.
    pub cert_sha256: String,
}

/// What the artifact says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    pub package: String,
    pub version_code: u64,
    pub version_name: String,
    pub cert_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ManifestInfo {
    pub package: Option<String>,
    pub version_code: Option<u64>,
    pub version_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignerCert {
    pub sha256: String,
    pub subject: String,
}

fn failed(msg: impl Into<String>) -> BuildError {
    BuildError::failed("build_failed", msg)
}

/// Names the tools `verify` needs for `output` that this worker lacks. Empty when verification can run.
/// The agent's doctor reports this list; the pipeline refuses a job with a non-empty one.
pub fn missing_tools(cfg: &AndroidConfig, runner: &jbb_orchestrator::Runner, output: AndroidOutput) -> Vec<String> {
    let mut missing = Vec::new();
    if !runner.allows(JAVA_TOOL) {
        missing.push(format!("`{JAVA_TOOL}` (a JDK)"));
    }
    match output {
        AndroidOutput::Aab => {
            if !runner.allows(KEYTOOL_TOOL) {
                missing.push(format!("`{KEYTOOL_TOOL}` (a JDK)"));
            }
            if !cfg.bundletool_jar.as_deref().is_some_and(Path::is_file) {
                missing.push("the pinned bundletool jar".to_string());
            }
        }
        AndroidOutput::Apk => {
            if !runner.allows(AAPT2_TOOL) {
                missing.push(format!("`{AAPT2_TOOL}` (Android SDK build-tools)"));
            }
            if !cfg.apksigner_jar.as_deref().is_some_and(Path::is_file) {
                missing.push("apksigner.jar (Android SDK build-tools)".to_string());
            }
        }
    }
    missing
}

/// The message of a refusal because verification tooling is missing.
pub fn missing_tools_message(output: AndroidOutput, missing: &[String]) -> String {
    format!(
        "cannot verify the {} this job would produce: this worker lacks {}; refusing to publish an unverified artifact",
        match output {
            AndroidOutput::Aab => "AAB",
            AndroidOutput::Apk => "APK",
        },
        missing.join(", ")
    )
}

fn tool_env(cfg: &AndroidConfig, ctx: &BuildContext, mut spec: RunSpec) -> RunSpec {
    spec = spec
        .env("LANG", "en_US.UTF-8")
        // keytool localizes its labels; ask for English and UTF-8 so the output parses the same everywhere.
        .env(
            "JAVA_TOOL_OPTIONS",
            "-Dfile.encoding=UTF-8 -Duser.language=en -Duser.country=US",
        )
        .env("TMPDIR", ctx.workspace.scratch_dir().to_string_lossy().into_owned());
    if let Some(h) = &cfg.java_home {
        spec = spec.env("JAVA_HOME", h.to_string_lossy().into_owned());
    }
    spec.timeout(TOOL_TIMEOUT)
}

async fn capture(cfg: &AndroidConfig, ctx: &BuildContext, spec: RunSpec, what: &str) -> Result<String, BuildError> {
    let spec = tool_env(cfg, ctx, spec);
    ctx.runner
        .run_capture(spec, &ctx.events, &ctx.cancel, MAX_TOOL_OUTPUT)
        .await
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .map_err(|e| match e {
            jbb_orchestrator::RunnerError::Cancelled => BuildError::Cancelled,
            jbb_orchestrator::RunnerError::Timeout(d) => BuildError::Timeout(d),
            other => failed(format!("{what} failed: {other}")),
        })
}

fn arg(p: &Path) -> String {
    jbb_orchestrator::strip_verbatim(p).to_string_lossy().into_owned()
}

/// Checks the pinned bundletool jar against its configured SHA-256 (when one is configured).
async fn check_bundletool(cfg: &AndroidConfig) -> Result<std::path::PathBuf, BuildError> {
    let Some(jar) = cfg.bundletool_jar.clone().filter(|p| p.is_file()) else {
        return Err(failed(missing_tools_message(
            AndroidOutput::Aab,
            &["the pinned bundletool jar".to_string()],
        )));
    };
    if let Some(want) = cfg.bundletool_sha256.clone() {
        let path = jar.clone();
        let got = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
            use std::io::Read;
            let mut file = std::fs::File::open(path)?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            Ok(hex::encode(hasher.finalize()))
        })
        .await
        .map_err(|e| failed(format!("bundletool check task failed: {e}")))?
        .map_err(|e| failed(format!("cannot read the bundletool jar: {e}")))?;
        if got != want {
            return Err(failed(
                "the bundletool jar on this worker does not match its pinned SHA-256; refusing to run it",
            ));
        }
    }
    Ok(jar)
}

/// Reads the artifact's identity and signer and compares them with `expect`.
pub async fn verify_artifact(
    cfg: &AndroidConfig,
    ctx: &BuildContext,
    output: AndroidOutput,
    artifact: &Path,
    expect: &Expected,
) -> Result<Verified, BuildError> {
    let missing = missing_tools(cfg, &ctx.runner, output);
    if !missing.is_empty() {
        return Err(failed(missing_tools_message(output, &missing)));
    }
    let file = arg(artifact);
    let (info, certs) = match output {
        AndroidOutput::Aab => {
            let jar = check_bundletool(cfg).await?;
            let xml = capture(
                cfg,
                ctx,
                RunSpec::new(JAVA_TOOL).args([
                    "-jar".to_string(),
                    arg(&jar),
                    "dump".to_string(),
                    "manifest".to_string(),
                    format!("--bundle={file}"),
                ]),
                "bundletool",
            )
            .await?;
            let certs = capture(
                cfg,
                ctx,
                RunSpec::new(KEYTOOL_TOOL).args(["-printcert".to_string(), "-jarfile".to_string(), file.clone()]),
                "keytool -printcert",
            )
            .await?;
            (parse_manifest_xml(&xml), parse_printcert(&certs))
        }
        AndroidOutput::Apk => {
            let badging = capture(
                cfg,
                ctx,
                RunSpec::new(AAPT2_TOOL).args(["dump".to_string(), "badging".to_string(), file.clone()]),
                "aapt2 dump badging",
            )
            .await?;
            let jar = cfg.apksigner_jar.clone().unwrap_or_default();
            let signer = capture(
                cfg,
                ctx,
                RunSpec::new(JAVA_TOOL).args([
                    "-jar".to_string(),
                    arg(&jar),
                    "verify".to_string(),
                    "--print-certs".to_string(),
                    file,
                ]),
                "apksigner verify (the APK is unsigned or its signature is invalid)",
            )
            .await?;
            (parse_badging(&badging), parse_apksigner(&signer))
        }
    };
    judge(&info, &certs, expect)
}

/// The comparison itself, free of any process: unsigned and debug-signed artifacts are refused first, then the
/// signer, then the identity.
pub fn judge(info: &ManifestInfo, certs: &[SignerCert], expect: &Expected) -> Result<Verified, BuildError> {
    let Some(signer) = certs.first() else {
        return Err(failed(
            "the artifact is not signed; refusing to publish an unsigned release build",
        ));
    };
    if is_debug_cert(&signer.subject) {
        return Err(failed(
            "the artifact is signed with the Android debug certificate; refusing to publish it as a release build",
        ));
    }
    if signer.sha256 != expect.cert_sha256 {
        return Err(failed(format!(
            "the artifact is signed with certificate {} but the worker's keystore certificate is {}",
            short(&signer.sha256),
            short(&expect.cert_sha256)
        )));
    }
    let package = info
        .package
        .clone()
        .ok_or_else(|| failed("the artifact's manifest names no package"))?;
    if package != expect.package {
        return Err(failed(format!(
            "the artifact's application id is `{package}` but the project's bundleId is `{}`",
            expect.package
        )));
    }
    let code = info
        .version_code
        .ok_or_else(|| failed("the artifact's manifest has no versionCode"))?;
    if code != u64::from(expect.version_code) {
        return Err(failed(format!(
            "the artifact's versionCode is {code} but the job reserved {}; the worker sets the versionCode while building, so the project overrides it after that (a versionCode assigned in a task, a manifest-merge step or a custom variant API callback); remove that override",
            expect.version_code
        )));
    }
    let name = info
        .version_name
        .clone()
        .ok_or_else(|| failed("the artifact's manifest has no versionName"))?;
    if name != expect.version_name {
        return Err(failed(format!(
            "the artifact's versionName is `{name}` but the job's version is `{}`",
            expect.version_name
        )));
    }
    Ok(Verified {
        package,
        version_code: code,
        version_name: name,
        cert_sha256: signer.sha256.clone(),
    })
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

fn is_debug_cert(subject: &str) -> bool {
    subject
        .replace(' ', "")
        .to_ascii_lowercase()
        .contains("cn=androiddebug")
}

/// Lowercase hex without separators; `None` unless it is a SHA-256.
pub fn normalize_sha256(s: &str) -> Option<String> {
    let hex: String = s
        .chars()
        .filter(|c| !matches!(c, ':' | ' ' | '\t'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
}

// ------------------------------------------------------------------------------------------------------- parsers

fn unescape(v: &str) -> String {
    v.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// The attributes of the first `<manifest ...>` start tag.
fn manifest_attributes(xml: &str) -> Vec<(String, String)> {
    let Some(start) = xml.find("<manifest") else {
        return Vec::new();
    };
    let rest = &xml[start + "<manifest".len()..];
    let b = rest.as_bytes();
    let mut attrs = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'>' | b'/' => break,
            c if c.is_ascii_whitespace() => i += 1,
            _ => {
                let name_start = i;
                while i < b.len() && b[i] != b'=' && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                    i += 1;
                }
                let name = &rest[name_start..i];
                while i < b.len() && b[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i >= b.len() || b[i] != b'=' {
                    continue;
                }
                i += 1;
                while i < b.len() && b[i].is_ascii_whitespace() {
                    i += 1;
                }
                let Some(&q) = b.get(i).filter(|q| matches!(q, b'"' | b'\'')) else {
                    break;
                };
                i += 1;
                let value_start = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                if i >= b.len() {
                    break;
                }
                attrs.push((name.to_string(), unescape(&rest[value_start..i])));
                i += 1;
            }
        }
    }
    attrs
}

/// `bundletool dump manifest` output (the manifest as XML).
pub fn parse_manifest_xml(xml: &str) -> ManifestInfo {
    let attrs = manifest_attributes(xml);
    let get = |k: &str| attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    ManifestInfo {
        package: get("package"),
        version_code: get("android:versionCode").and_then(|v| v.parse().ok()),
        version_name: get("android:versionName"),
    }
}

/// `aapt2 dump badging` output: `package: name='..' versionCode='..' versionName='..' ...`.
pub fn parse_badging(text: &str) -> ManifestInfo {
    let Some(line) = text.lines().find(|l| l.starts_with("package:")) else {
        return ManifestInfo::default();
    };
    let get = |key: &str| -> Option<String> {
        let marker = format!(" {key}='");
        let at = line.find(&marker)? + marker.len();
        let end = line[at..].find('\'')?;
        Some(line[at..at + end].to_string())
    };
    ManifestInfo {
        package: get("name"),
        version_code: get("versionCode").and_then(|v| v.parse().ok()),
        version_name: get("versionName"),
    }
}

/// `keytool -printcert -jarfile` output. A jar without signature yields no certificate (keytool says "Not a signed
/// jar file", in the language of the JVM, so only the absence of fingerprints is relied on).
pub fn parse_printcert(text: &str) -> Vec<SignerCert> {
    let mut certs = Vec::new();
    let mut subject = String::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Owner:") {
            subject = rest.trim().to_string();
        } else if let Some(rest) = t.strip_prefix("SHA256:")
            && let Some(sha256) = normalize_sha256(rest)
        {
            certs.push(SignerCert {
                sha256,
                subject: std::mem::take(&mut subject),
            });
        }
    }
    certs
}

/// `apksigner verify --print-certs` output.
pub fn parse_apksigner(text: &str) -> Vec<SignerCert> {
    let mut by_signer: Vec<(String, Option<String>, String)> = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("Signer #") else {
            continue;
        };
        let Some((n, tail)) = rest.split_once(' ') else {
            continue;
        };
        let entry = match by_signer.iter().position(|(id, _, _)| id == n) {
            Some(i) => i,
            None => {
                by_signer.push((n.to_string(), None, String::new()));
                by_signer.len() - 1
            }
        };
        if let Some(v) = tail.strip_prefix("certificate SHA-256 digest:") {
            by_signer[entry].1 = normalize_sha256(v);
        } else if let Some(v) = tail.strip_prefix("certificate DN:") {
            by_signer[entry].2 = v.trim().to_string();
        }
    }
    by_signer
        .into_iter()
        .filter_map(|(_, sha, subject)| sha.map(|sha256| SignerCert { sha256, subject }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "4cf02172d01047638f7053b1364863cfbaae60764e1fee7c8b16493626c0f15a";

    fn expect() -> Expected {
        Expected {
            package: "com.example.app".into(),
            version_code: 42,
            version_name: "1.2.3".into(),
            cert_sha256: SHA.into(),
        }
    }

    fn info(code: u64) -> ManifestInfo {
        ManifestInfo {
            package: Some("com.example.app".into()),
            version_code: Some(code),
            version_name: Some("1.2.3".into()),
        }
    }

    fn signer(sha: &str, subject: &str) -> Vec<SignerCert> {
        vec![SignerCert {
            sha256: sha.into(),
            subject: subject.into(),
        }]
    }

    fn msg(e: BuildError) -> String {
        match e {
            BuildError::Failed { code, message } => {
                assert_eq!(code, "build_failed");
                message
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn bundletool_manifest_output_is_parsed() {
        let xml = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\"\n    android:versionCode=\"42\"\n    android:versionName=\"1.2.3\"\n    package=\"com.example.app\"\n    platformBuildVersionCode=\"34\">\n  <uses-sdk android:minSdkVersion=\"24\" package=\"not.this.one\" />\n</manifest>\n";
        assert_eq!(parse_manifest_xml(xml), info(42));
        // Single quotes, entities, attributes in any order, the tag on one line.
        let one = "<manifest package='a.b' android:versionName='1 &amp; 2' android:versionCode='7'>";
        let i = parse_manifest_xml(one);
        assert_eq!(
            (i.package.as_deref(), i.version_code, i.version_name.as_deref()),
            (Some("a.b"), Some(7), Some("1 & 2"))
        );
        assert_eq!(parse_manifest_xml("no xml here"), ManifestInfo::default());
        assert_eq!(
            parse_manifest_xml("<manifest package=\"unterminated"),
            ManifestInfo::default()
        );
    }

    #[test]
    fn aapt2_badging_output_is_parsed() {
        let t = "package: name='com.example.app' versionCode='42' versionName='1.2.3' platformBuildVersionName='14' platformBuildVersionCode='34' compileSdkVersion='34'\nsdkVersion:'24'\n";
        assert_eq!(parse_badging(t), info(42));
        assert_eq!(parse_badging("ERROR: nope"), ManifestInfo::default());
    }

    #[test]
    fn keytool_printcert_output_is_parsed() {
        let t = "Signer #1:\n\nSignature:\n\nOwner: CN=Me, O=X\nIssuer: CN=Me, O=X\nSerial number: 1\nValid from: a until: b\nCertificate fingerprints:\n\t SHA1: AA:BB\n\t SHA256: 4C:F0:21:72:D0:10:47:63:8F:70:53:B1:36:48:63:CF:BA:AE:60:76:4E:1F:EE:7C:8B:16:49:36:26:C0:F1:5A\nSignature algorithm name: SHA256withRSA\n";
        let c = parse_printcert(t);
        assert_eq!(c, signer(SHA, "CN=Me, O=X"));
        assert!(parse_printcert("Not a signed jar file\n").is_empty());
        assert!(parse_printcert("").is_empty());
    }

    #[test]
    fn apksigner_output_is_parsed() {
        let t = "Verifies\nVerified using v1 scheme (JAR signing): false\nSigner #1 certificate DN: CN=Me, O=X\nSigner #1 certificate SHA-256 digest: 4cf02172d01047638f7053b1364863cfbaae60764e1fee7c8b16493626c0f15a\nSigner #1 certificate SHA-1 digest: 00\nWARNING: x\n";
        assert_eq!(parse_apksigner(t), signer(SHA, "CN=Me, O=X"));
        assert!(parse_apksigner("DOES NOT VERIFY\n").is_empty());
    }

    #[test]
    fn matching_artifacts_pass() {
        let v = judge(&info(42), &signer(SHA, "CN=Me"), &expect()).unwrap();
        assert_eq!(v.version_code, 42);
        assert_eq!(v.cert_sha256, SHA);
    }

    #[test]
    fn every_mismatch_is_a_build_failure_with_its_own_message() {
        let ok_signer = signer(SHA, "CN=Me");
        let m = msg(judge(&info(1042), &ok_signer, &expect()).unwrap_err());
        assert!(m.contains("versionCode is 1042") && m.contains("reserved 42"), "{m}");
        assert!(
            m.contains("project overrides it"),
            "the message says why the code can differ: {m}"
        );
        let mut wrong = info(42);
        wrong.package = Some("com.other".into());
        assert!(msg(judge(&wrong, &ok_signer, &expect()).unwrap_err()).contains("application id is `com.other`"));
        let mut wrong = info(42);
        wrong.version_name = Some("9.9.9".into());
        assert!(msg(judge(&wrong, &ok_signer, &expect()).unwrap_err()).contains("versionName is `9.9.9`"));
        let mut missing = info(42);
        missing.version_code = None;
        assert!(msg(judge(&missing, &ok_signer, &expect()).unwrap_err()).contains("no versionCode"));
    }

    #[test]
    fn unsigned_debug_and_foreign_signatures_are_refused_before_the_manifest_is_compared() {
        // The identity is also wrong; the signature problem is reported first.
        let bad = info(1);
        assert!(msg(judge(&bad, &[], &expect()).unwrap_err()).contains("not signed"));
        let dbg = signer(&"9".repeat(64), "C=US, O=Android, CN=Android Debug");
        assert!(msg(judge(&bad, &dbg, &expect()).unwrap_err()).contains("debug certificate"));
        let other = signer(&"a".repeat(64), "CN=Other");
        let m = msg(judge(&bad, &other, &expect()).unwrap_err());
        assert!(m.contains("aaaaaaaaaaaa") && m.contains("4cf02172d010"), "{m}");
    }

    #[test]
    fn fingerprints_normalize() {
        assert_eq!(
            normalize_sha256(
                "4C:F0:21:72:D0:10:47:63:8F:70:53:B1:36:48:63:CF:BA:AE:60:76:4E:1F:EE:7C:8B:16:49:36:26:C0:F1:5A"
            )
            .as_deref(),
            Some(SHA)
        );
        assert_eq!(normalize_sha256("zz"), None);
        assert_eq!(normalize_sha256(&"a".repeat(63)), None);
    }
}
