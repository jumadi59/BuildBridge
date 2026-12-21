//! Streaming source snapshot transfer: deterministic `tar` + Zstandard.
//!
//! * [`pack_dir`] (client) walks a directory in sorted order and streams it
//!   through tar -> zstd -> a hashing file writer. Memory use is a few buffers
//!   regardless of project size.
//! * [`unpack`] (worker) treats the archive as hostile: it rejects absolute and
//!   traversal paths, backslashes, hard links, device nodes, symlinks that point
//!   outside the tree, writes through symlinks and duplicate entries, enforces
//!   file-count / expanded-size limits while streaming, and only restores a safe
//!   executable bit.

mod pack;
mod unpack;

pub use pack::{ExcludeSet, ExportReport, PackOptions, PackResult, check_export_tree, pack_dir, pack_xcode_export};
pub use unpack::{UnpackLimits, UnpackResult, unpack};

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

/// Default exclusions applied in addition to the manifest's `source.exclude`.
pub const DEFAULT_EXCLUDES: [&str; 3] = [".git", ".DS_Store", "Thumbs.db"];

/// Signing material that must never travel in, or stay in, an Android snapshot: the keystore lives on the worker.
/// The client leaves these out of the archive and the worker deletes them again after extracting it, so a client
/// that skips the CLI cannot plant a key in the workspace. `google-services.json` is not secret and is not listed.
/// Directory names are anchored at the project root (a source package called `keystore` must keep building).
pub const ANDROID_SECRET_EXCLUDES: &[&str] = &[
    "**/key.properties",
    "**/keystore.properties",
    "**/signing.properties",
    "**/*.jks",
    "**/*.keystore",
    "**/*.jceks",
    "**/*.p12",
    "**/*.pfx",
    "**/upload-keystore.*",
    "/keystore",
    "/keystores",
    "/app/keystore",
    "/app/keystores",
    "/android/keystore",
    "/android/keystores",
    "/android/app/keystore",
    "/android/app/keystores",
];

/// Apple signing and upload material that must never travel in, or stay in, the snapshot of an `export-ios` job: the
/// Windows worker never holds Apple credentials (the Mac signs). Matched like [`ANDROID_SECRET_EXCLUDES`]
/// (ASCII-case-insensitively, anywhere in the tree); the client leaves them out and the worker deletes them after
/// extracting, so a stale client cannot plant them.
pub const APPLE_SECRET_EXCLUDES: &[&str] = &[
    "**/*.p8",
    "**/AuthKey_*",
    "**/*.mobileprovision",
    "**/*.provisionprofile",
    "**/*.cer",
    "**/*.certSigningRequest",
    "**/*.p12",
    "**/*.pfx",
    "**/ExportOptions*.plist",
];

#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsafe archive entry `{path}`: {reason}")]
    Unsafe { path: String, reason: &'static str },
    #[error("archive exceeds a limit: {0}")]
    Limit(&'static str),
    #[error("cancelled")]
    Cancelled,
    #[error("cannot pack `{path}`: {reason}")]
    Pack { path: String, reason: String },
}

pub type Result<T, E = TransferError> = std::result::Result<T, E>;

/// Streaming SHA-256 of a file; returns `(hex, bytes)`.
pub fn sha256_file(path: &Path) -> std::io::Result<(String, u64)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

#[cfg(test)]
mod tests;
