//! Validation of untrusted relative paths (manifest fields, archive entries).

use std::fmt;

pub const MAX_PATH_LEN: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    Empty,
    TooLong,
    Absolute,
    DriveLetter,
    Traversal,
    Backslash,
    ControlChar,
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "path is empty",
            Self::TooLong => "path is too long",
            Self::Absolute => "path must be relative",
            Self::DriveLetter => "path must not contain a drive letter",
            Self::Traversal => "path must not contain `..` components",
            Self::Backslash => "path must use `/` separators",
            Self::ControlChar => "path contains control characters",
        })
    }
}

impl std::error::Error for PathError {}

/// Validates that `p` is a safe, workspace-relative path using `/` separators.
///
/// `.` alone (the workspace root) is accepted. This is a purely lexical check;
/// callers that touch the filesystem must additionally enforce symlink safety.
pub fn validate_relative_path(p: &str) -> Result<(), PathError> {
    if p.is_empty() {
        return Err(PathError::Empty);
    }
    if p.len() > MAX_PATH_LEN {
        return Err(PathError::TooLong);
    }
    if p.chars().any(|c| c.is_control()) {
        return Err(PathError::ControlChar);
    }
    if p.contains('\\') {
        return Err(PathError::Backslash);
    }
    if p.starts_with('/') {
        return Err(PathError::Absolute);
    }
    let bytes = p.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PathError::DriveLetter);
    }
    if p.split('/').any(|c| c == "..") {
        return Err(PathError::Traversal);
    }
    Ok(())
}

/// Windows-only hazards in a relative path that the portable check accepts: alternate data streams (`:`),
/// reserved device names (`CON`, `NUL`, `COM1` ..., also with an extension) and names ending in a dot or space,
/// which Windows silently strips. Returns the reason for the first offending component. Callers apply it
/// when materializing paths on a Windows host.
pub fn windows_unsafe_component(p: &str) -> Option<&'static str> {
    for c in p.split('/') {
        if c.is_empty() || c == "." {
            continue;
        }
        if c.contains(':') {
            return Some("name contains `:` (alternate data stream)");
        }
        if c.ends_with('.') || c.ends_with(' ') {
            return Some("name ends with a dot or space");
        }
        if c.contains(['<', '>', '"', '|', '?', '*']) {
            return Some("name contains a character Windows forbids");
        }
        let stem = c.split('.').next().unwrap_or(c).trim_end().to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || ((stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.len() == 4
                && matches!(stem.as_bytes()[3], b'1'..=b'9'));
        if reserved {
            return Some("name is a reserved Windows device name");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_safe_paths() {
        for p in [".", "ios/Runner.xcworkspace", "a/b/c.txt", "./x", "dir with space/file"] {
            assert_eq!(validate_relative_path(p), Ok(()), "{p}");
        }
    }

    #[test]
    fn windows_hazards_are_detected() {
        for bad in [
            "a.txt:s",
            "CON",
            "dir/nul.txt",
            "x.",
            "x ",
            "a/COM1",
            "lpt9.log",
            "a/b?c",
        ] {
            assert!(windows_unsafe_component(bad).is_some(), "{bad}");
        }
        for ok in [
            "a/b.txt",
            ".gitignore",
            "console",
            "COM10",
            "COM0",
            "dir/.hidden",
            "./x",
        ] {
            assert_eq!(windows_unsafe_component(ok), None, "{ok}");
        }
    }

    #[test]
    fn rejects_unsafe_paths() {
        assert_eq!(validate_relative_path(""), Err(PathError::Empty));
        assert_eq!(validate_relative_path("/etc/passwd"), Err(PathError::Absolute));
        assert_eq!(validate_relative_path("C:/Windows"), Err(PathError::DriveLetter));
        assert_eq!(validate_relative_path("c:foo"), Err(PathError::DriveLetter));
        assert_eq!(validate_relative_path("../x"), Err(PathError::Traversal));
        assert_eq!(validate_relative_path("a/../../x"), Err(PathError::Traversal));
        assert_eq!(validate_relative_path("a\\b"), Err(PathError::Backslash));
        assert_eq!(validate_relative_path("\\\\server\\share"), Err(PathError::Backslash));
        assert_eq!(validate_relative_path("a\0b"), Err(PathError::ControlChar));
        assert_eq!(validate_relative_path(&"a/".repeat(300)), Err(PathError::TooLong));
    }
}
