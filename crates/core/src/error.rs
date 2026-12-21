use serde::{Deserialize, Serialize};
use std::fmt;

/// Stable, machine readable error codes shared by API, CLI and logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidInput,
    InvalidManifest,
    Unauthorized,
    /// The client is known but has no access to the project.
    Forbidden,
    NotFound,
    Conflict,
    IdempotencyKeyReuse,
    BuildNumberTaken,
    InvalidTransition,
    PayloadTooLarge,
    UnsupportedTarget,
    /// The project's platform is not supported by this worker or operation.
    UnsupportedPlatform,
    AdapterUnavailable,
    PreflightFailed,
    DiskLow,
    BuildFailed,
    Timeout,
    Cancelled,
    Interrupted,
    Internal,
    /// App Store Connect could not be reached or answered unexpectedly.
    AppleUnavailable,
    /// Apple rejected the build (processing failed/invalid).
    AppleRejected,
    /// The upload to Apple failed.
    UploadFailed,
    /// A person must act in App Store Connect (or fix credentials), then resume.
    NeedsAction,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::InvalidManifest => "invalid_manifest",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::IdempotencyKeyReuse => "idempotency_key_reuse",
            Self::BuildNumberTaken => "build_number_taken",
            Self::InvalidTransition => "invalid_transition",
            Self::PayloadTooLarge => "payload_too_large",
            Self::UnsupportedTarget => "unsupported_target",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::AdapterUnavailable => "adapter_unavailable",
            Self::PreflightFailed => "preflight_failed",
            Self::DiskLow => "disk_low",
            Self::BuildFailed => "build_failed",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
            Self::Internal => "internal",
            Self::AppleUnavailable => "apple_unavailable",
            Self::AppleRejected => "apple_rejected",
            Self::UploadFailed => "upload_failed",
            Self::NeedsAction => "needs_action",
        }
    }

    /// Whether an automatic or explicit retry may reasonably succeed.
    pub fn retryable(self) -> bool {
        matches!(
            self,
            Self::Timeout
                | Self::Interrupted
                | Self::DiskLow
                | Self::Internal
                | Self::AppleUnavailable
                | Self::UploadFailed
        )
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A sanitized error that is safe to persist and show to users.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorInfo {
    pub code: String,
    pub message: String,
}

impl ErrorInfo {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}
