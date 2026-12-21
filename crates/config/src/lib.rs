//! Strict `buildbridge.yaml` manifest parsing and validation (spec §6).
//!
//! Parsing is schema-strict (unknown fields are errors) and validation collects
//! *all* problems so users can fix a manifest in one pass. Manifest values are
//! metadata only: they are never interpolated into a shell.

mod manifest;
mod validate;

pub use manifest::{
    Android, AndroidOutput, Build, Configuration, DependencyMode, Distribution, Manifest, Project, Signing,
    SigningMode, Source, SourceMode, Storage, Toolchain, Unity,
};
pub use validate::{ManifestError, ValidationIssue, is_valid_version};

/// Hard cap on manifest size; manifests are tiny and this bounds YAML expansion.
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
pub const SUPPORTED_SCHEMA_VERSION: u32 = 1;
pub const MANIFEST_FILE_NAME: &str = "buildbridge.yaml";

impl Manifest {
    /// Parses and fully validates a manifest.
    pub fn parse(yaml: &str) -> Result<Manifest, ManifestError> {
        if yaml.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::TooLarge {
                max: MAX_MANIFEST_BYTES,
            });
        }
        let manifest: Manifest = serde_norway::from_str(yaml).map_err(|e| ManifestError::Syntax(e.to_string()))?;
        let issues = validate::validate(&manifest);
        if issues.is_empty() {
            Ok(manifest)
        } else {
            Err(ManifestError::Invalid(issues))
        }
    }
}

#[cfg(test)]
mod tests;
