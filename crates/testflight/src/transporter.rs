//! Upload of an IPA with Apple's Transporter CLI (ADR-006: build and upload are
//! separate steps).
//!
//! The command is `<tool> <prefix args> -m upload -assetFile <ipa> -apiKey <id>
//! -apiIssuer <issuer>`; on a Mac the tool is `xcrun` with prefix `iTMSTransporter`.
//! The private key is exposed to Transporter only through a per-upload `private_keys` directory
//! (the working directory, plus `API_PRIVATE_KEYS_DIR`) holding `AuthKey_<id>.p8` with owner-only
//! permissions; the directory is removed afterwards, success or not.
//!
//! UNVERIFIED against real Transporter: flag names are recalled from Apple's
//! documentation (see ADR 0003).

use async_trait::async_trait;
use jbb_core::JobId;
use jbb_orchestrator::{EventSink, RunSpec, Runner, RunnerError};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Allowlist key of the upload tool.
pub const TRANSPORTER_TOOL: &str = "transporter";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadOutcome {
    /// Transporter exited 0: Apple accepted the binary.
    Accepted,
    /// Failed before anything could have been sent (e.g. the tool did not start).
    NotSent(String),
    /// The upload may or may not have reached Apple (non-zero exit, signal, timeout).
    Uncertain(String),
    /// Stopped by shutdown/cancel.
    Stopped,
}

pub struct UploadRequest<'a> {
    pub job_id: JobId,
    pub ipa: &'a Path,
    pub key_id: &'a str,
    pub issuer_id: &'a str,
    pub key_pem: &'a str,
    pub events: &'a EventSink,
    pub cancel: &'a CancellationToken,
}

#[async_trait]
pub trait Uploader: Send + Sync {
    async fn upload(&self, req: UploadRequest<'_>) -> UploadOutcome;
}

pub struct TransporterUploader {
    tools: Arc<HashMap<String, PathBuf>>,
    prefix_args: Vec<String>,
    scratch_root: PathBuf,
    timeout: Duration,
    kill_grace: Duration,
}

impl TransporterUploader {
    pub fn new(
        tools: Arc<HashMap<String, PathBuf>>,
        prefix_args: Vec<String>,
        scratch_root: PathBuf,
        timeout: Duration,
        kill_grace: Duration,
    ) -> Self {
        Self {
            tools,
            prefix_args,
            scratch_root,
            timeout,
            kill_grace,
        }
    }

    pub fn is_configured(&self) -> bool {
        self.tools.contains_key(TRANSPORTER_TOOL)
    }
}

/// Identifiers that become command-line values or file names.
pub fn safe_identifier(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && !v.starts_with('-')
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn upload_args(prefix: &[String], ipa: &Path, key_id: &str, issuer_id: &str) -> Vec<String> {
    let mut args: Vec<String> = prefix.to_vec();
    args.extend(
        [
            "-m",
            "upload",
            "-assetFile",
            &ipa.to_string_lossy(),
            "-apiKey",
            key_id,
            "-apiIssuer",
            issuer_id,
        ]
        .map(String::from),
    );
    args
}

struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[async_trait]
impl Uploader for TransporterUploader {
    async fn upload(&self, req: UploadRequest<'_>) -> UploadOutcome {
        if !safe_identifier(req.key_id) || !safe_identifier(req.issuer_id) {
            return UploadOutcome::NotSent("the signing profile has an invalid API key id or issuer id".into());
        }
        if !self.is_configured() {
            return UploadOutcome::NotSent("no Transporter tool is configured on this worker".into());
        }
        let scope = self.scratch_root.join(req.job_id.to_string());
        // Transporter (the app) searches `./private_keys` relative to its working directory,
        // which is `scope`; `API_PRIVATE_KEYS_DIR` is kept for the older tools.
        let keys = scope.join("private_keys");
        let _ = std::fs::remove_dir_all(&scope);
        if let Err(e) = std::fs::create_dir_all(&keys) {
            return UploadOutcome::NotSent(format!("cannot create upload scratch directory: {e}"));
        }
        let _cleanup = Cleanup(scope.clone());
        if let Err(e) =
            jbb_signing::write_private(&keys.join(format!("AuthKey_{}.p8", req.key_id)), req.key_pem.as_bytes())
        {
            return UploadOutcome::NotSent(format!("cannot stage the API key: {e}"));
        }

        let runner = Runner::new(Arc::clone(&self.tools), scope.clone(), self.kill_grace);
        let mut spec = RunSpec::new(TRANSPORTER_TOOL)
            .args(upload_args(&self.prefix_args, req.ipa, req.key_id, req.issuer_id))
            .env("API_PRIVATE_KEYS_DIR", keys.to_string_lossy())
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("LANG", "en_US.UTF-8")
            .env("TMPDIR", scope.to_string_lossy())
            .timeout(self.timeout);
        for key in ["HOME", "USER"] {
            if let Ok(v) = std::env::var(key) {
                spec = spec.env(key, v);
            }
        }
        req.events.info("Uploading the IPA with Transporter").await;
        match runner.run(spec, req.events, req.cancel).await {
            Ok(_) => UploadOutcome::Accepted,
            Err(RunnerError::Cancelled) => UploadOutcome::Stopped,
            Err(RunnerError::Spawn { tool, source }) => {
                UploadOutcome::NotSent(format!("could not start `{tool}`: {source}"))
            }
            Err(RunnerError::ToolNotAllowed(t)) => {
                UploadOutcome::NotSent(format!("tool `{t}` is not on the allowlist"))
            }
            Err(e) => UploadOutcome::Uncertain(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_cannot_inject_options() {
        assert!(safe_identifier("ABC123XYZ"));
        assert!(safe_identifier("69a6de80-1234-47e3-e053-5b8c7c11a4d1"));
        for bad in ["", "-x", "a b", "a;b", "a/b", "a\"b", &"x".repeat(65)] {
            assert!(!safe_identifier(bad), "{bad}");
        }
    }

    #[test]
    fn args_follow_the_documented_shape() {
        let args = upload_args(&["iTMSTransporter".into()], Path::new("/a/b.ipa"), "KID", "ISS");
        assert_eq!(
            args,
            [
                "iTMSTransporter",
                "-m",
                "upload",
                "-assetFile",
                "/a/b.ipa",
                "-apiKey",
                "KID",
                "-apiIssuer",
                "ISS"
            ]
        );
    }
}
