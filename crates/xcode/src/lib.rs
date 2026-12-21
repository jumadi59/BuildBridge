//! Pure, side-effect-free helpers for driving `xcodebuild`.
//!
//! Nothing here spawns a process: argument builders return argv vectors for the
//! allowlisted runner, the export plist is generated as text, and IPA
//! verification reads the archive with hard size limits. That keeps all of it
//! unit-testable on any OS.

mod args;
mod export;
mod ipa;

pub use args::{
    ArchiveSpec, AuthSpec, BuildConfiguration, EntryKind, ExportSpec, archive_args, auth_args, export_args,
};
pub use export::{ExportOptions, SigningStyle, export_options_plist, valid_team_id};
pub use ipa::{IpaExpectation, IpaInfo, verify_ipa};

#[derive(Debug, thiserror::Error)]
pub enum XcodeError {
    #[error("invalid {what}: {reason}")]
    Invalid { what: &'static str, reason: String },
    #[error("IPA verification failed: {0}")]
    Ipa(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = XcodeError> = std::result::Result<T, E>;

fn invalid(what: &'static str, reason: impl Into<String>) -> XcodeError {
    XcodeError::Invalid {
        what,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests;
