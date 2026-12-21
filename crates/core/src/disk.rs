//! Free disk space; kept in `jbb-core` so the worker and the client share one implementation.

use std::path::{Path, PathBuf};
use sysinfo::Disks;

/// Free bytes on the volume that holds `path`, if it can be determined.
pub fn free_space(path: &Path) -> Option<u64> {
    let canonical = std::fs::canonicalize(path).ok()?;
    let canonical = strip_verbatim(canonical);
    let disks = Disks::new_with_refreshed_list().ok()?;
    disks
        .iter()
        .filter(|d| canonical.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| d.available_space())
}

/// Windows `canonicalize` returns `\\?\C:\...`; mount points are plain `C:\`.
fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => p,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_free_space_for_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let free = free_space(dir.path());
        assert!(free.is_some_and(|f| f > 0), "{free:?}");
    }

    #[test]
    fn unknown_path_is_none() {
        assert!(free_space(Path::new("/definitely/not/here/xyz")).is_none());
    }
}
