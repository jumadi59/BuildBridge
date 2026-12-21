use crate::{Result, TransferError};
use jbb_core::paths::{validate_relative_path, windows_unsafe_component};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug)]
pub struct UnpackLimits {
    pub max_files: u64,
    /// Total expanded file bytes.
    pub max_bytes: u64,
    /// Largest zstd window the decoder may allocate, as a power of two (27 = 128 MiB).
    pub max_window_log: u32,
}

impl Default for UnpackLimits {
    fn default() -> Self {
        Self {
            max_files: 500_000,
            max_bytes: 16 * 1024 * 1024 * 1024,
            max_window_log: 27,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnpackResult {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    /// Symlinks inside generated directories that were skipped (Windows cannot create them).
    pub skipped_links: u64,
}

/// Directories whose symlinks are build output that the build regenerates; skipped on hosts without symlink
/// support instead of failing the whole unpack.
const GENERATED_DIRS: &[&str] = &[
    "node_modules",
    "Pods",
    ".symlinks",
    ".dart_tool",
    ".gradle",
    "build",
    "DerivedData",
    "Library",
    "Temp",
];

fn in_generated_dir(rel: &str) -> bool {
    let comps: Vec<&str> = rel.split('/').collect();
    comps[..comps.len().saturating_sub(1)]
        .iter()
        .any(|c| GENERATED_DIRS.contains(c))
}

fn unsafe_entry(path: &[u8], reason: &'static str) -> TransferError {
    TransferError::Unsafe {
        path: String::from_utf8_lossy(path).chars().take(200).collect(),
        reason,
    }
}

/// Fails if any existing ancestor of `target` (below `root`) is a symlink.
fn ensure_no_symlink_ancestors(root: &Path, target: &Path, raw: &[u8]) -> Result<()> {
    let rel = target
        .strip_prefix(root)
        .map_err(|_| unsafe_entry(raw, "path escapes the destination"))?;
    let mut cur = root.to_path_buf();
    let comps: Vec<_> = rel.components().collect();
    for c in comps.iter().take(comps.len().saturating_sub(1)) {
        cur.push(c);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => return Err(unsafe_entry(raw, "path traverses a symlink")),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn symlink_target_is_safe(entry_rel: &str, target: &[u8]) -> bool {
    let Ok(target) = std::str::from_utf8(target) else {
        return false;
    };
    if target.is_empty()
        || target.starts_with('/')
        || target.contains('\\')
        || target.contains(':')
        || target.chars().any(char::is_control)
    {
        return false;
    }
    let mut depth = entry_rel.trim_end_matches('/').matches('/').count() as i64;
    for c in Path::new(target).components() {
        match c {
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            _ => return false,
        }
        if depth < 0 {
            return false;
        }
    }
    true
}

/// Most links followed while resolving one target; more is a loop or a deliberate maze.
const MAX_LINK_HOPS: u32 = 40;

/// Whether the symlink at `entry` (relative to the root), with `links` (path -> target) as the archive created
/// them, resolves to somewhere outside the root. Every component that is itself an archive link is followed, so
/// `d/a -> ..` followed by `d/b -> a/..` (which looks like it stays inside) is caught.
fn link_escapes(links: &HashMap<String, String>, entry: &str) -> bool {
    let Some(target) = links.get(entry) else {
        return false;
    };
    let mut stack: Vec<String> = entry.split('/').map(str::to_string).collect();
    stack.pop();
    let mut work: VecDeque<String> = split_target(target).collect();
    let mut hops = 0;
    while let Some(c) = work.pop_front() {
        if c == ".." {
            if stack.pop().is_none() {
                return true;
            }
            continue;
        }
        stack.push(c);
        if let Some(next) = links.get(&stack.join("/")) {
            hops += 1;
            if hops > MAX_LINK_HOPS {
                return true;
            }
            stack.pop();
            let parts: Vec<String> = split_target(next).collect();
            for p in parts.into_iter().rev() {
                work.push_front(p);
            }
        }
    }
    false
}

fn split_target(target: &str) -> impl Iterator<Item = String> + '_ {
    target
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .map(str::to_string)
}

#[cfg(unix)]
fn set_mode(path: &Path, exec: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(if exec { 0o755 } else { 0o644 }))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _exec: bool) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn make_symlink(target: &str, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn make_symlink(_target: &str, _link: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "symlinks are not supported on this platform",
    ))
}

/// Extracts `archive` (tar+zstd) into the existing directory `dest`.
///
/// `cancel` is polled between entries and between copy chunks.
pub fn unpack(archive: &Path, dest: &Path, limits: &UnpackLimits, cancel: &AtomicBool) -> Result<UnpackResult> {
    let dest = fs::canonicalize(dest)?;
    let file = io::BufReader::with_capacity(256 * 1024, fs::File::open(archive)?);
    let mut decoder = zstd::stream::read::Decoder::new(file)?;
    decoder.window_log_max(limits.max_window_log)?;
    let mut archive = tar::Archive::new(decoder);
    archive.set_preserve_permissions(false);
    archive.set_unpack_xattrs(false);

    let mut result = UnpackResult::default();
    let mut buf = vec![0u8; 64 * 1024];
    let mut verified_parent: Option<PathBuf> = None;
    let mut links: HashMap<String, String> = HashMap::new();

    for entry in archive.entries()? {
        if cancel.load(Ordering::Relaxed) {
            return Err(TransferError::Cancelled);
        }
        let mut entry = entry?;
        let raw = entry.path_bytes().into_owned();
        let name = std::str::from_utf8(&raw).map_err(|_| unsafe_entry(&raw, "path is not valid UTF-8"))?;
        let rel = name.trim_end_matches('/');
        if rel.is_empty() || rel == "." {
            continue;
        }
        validate_relative_path(rel).map_err(|_| unsafe_entry(&raw, "unsafe path"))?;
        if cfg!(windows)
            && let Some(reason) = windows_unsafe_component(rel)
        {
            return Err(unsafe_entry(&raw, reason));
        }
        let target = dest.join(rel);
        let parent = target.parent().map(Path::to_path_buf).unwrap_or_else(|| dest.clone());
        if verified_parent.as_deref() != Some(parent.as_path()) {
            ensure_no_symlink_ancestors(&dest, &target, &raw)?;
            verified_parent = Some(parent.clone());
        }

        let kind = entry.header().entry_type();
        match kind {
            tar::EntryType::Directory => {
                result.dirs += 1;
                if result.files + result.dirs > limits.max_files {
                    return Err(TransferError::Limit("too many files"));
                }
                fs::create_dir_all(&target)?;
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                result.files += 1;
                if result.files + result.dirs > limits.max_files {
                    return Err(TransferError::Limit("too many files"));
                }
                let declared = entry.header().size()?;
                if result.bytes.saturating_add(declared) > limits.max_bytes {
                    return Err(TransferError::Limit("expanded size is too large"));
                }
                fs::create_dir_all(&parent)?;
                // create_new rejects duplicate entries and pre-existing files/links.
                let mut out = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map_err(|e| {
                        if e.kind() == io::ErrorKind::AlreadyExists {
                            unsafe_entry(&raw, "duplicate entry")
                        } else {
                            e.into()
                        }
                    })?;
                let mut remaining = declared;
                while remaining > 0 {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(TransferError::Cancelled);
                    }
                    let want = remaining.min(buf.len() as u64) as usize;
                    let n = entry.read(&mut buf[..want])?;
                    if n == 0 {
                        return Err(TransferError::Io(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "truncated archive",
                        )));
                    }
                    out.write_all(&buf[..n])?;
                    remaining -= n as u64;
                    result.bytes += n as u64;
                }
                out.flush()?;
                drop(out);
                let exec = entry.header().mode().map(|m| m & 0o111 != 0).unwrap_or(false);
                set_mode(&target, exec)?;
            }
            tar::EntryType::Symlink => {
                let link = entry
                    .link_name_bytes()
                    .ok_or_else(|| unsafe_entry(&raw, "symlink without target"))?
                    .into_owned();
                if !symlink_target_is_safe(rel, &link) {
                    return Err(unsafe_entry(&raw, "symlink target is unsafe"));
                }
                let link = std::str::from_utf8(&link).map_err(|_| unsafe_entry(&raw, "symlink target is not UTF-8"))?;
                if links.insert(rel.to_string(), link.to_string()).is_some() {
                    return Err(unsafe_entry(&raw, "duplicate entry"));
                }
                if link_escapes(&links, rel) {
                    return Err(unsafe_entry(&raw, "symlink target is unsafe"));
                }
                if result.files + result.dirs + 1 > limits.max_files {
                    return Err(TransferError::Limit("too many files"));
                }
                fs::create_dir_all(&parent)?;
                match make_symlink(link, &target) {
                    Ok(()) => result.files += 1,
                    Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                        if in_generated_dir(rel) {
                            // Documented behavior: links inside generated directories are regenerated by the
                            // build, so a host without symlink support skips them.
                            result.skipped_links += 1;
                        } else {
                            return Err(unsafe_entry(
                                &raw,
                                "symbolic links cannot be created on this host; remove the link from the project or exclude it",
                            ));
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        return Err(unsafe_entry(&raw, "duplicate entry"));
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            tar::EntryType::XGlobalHeader
            | tar::EntryType::XHeader
            | tar::EntryType::GNULongName
            | tar::EntryType::GNULongLink => {}
            tar::EntryType::Link => return Err(unsafe_entry(&raw, "hard links are not allowed")),
            _ => return Err(unsafe_entry(&raw, "unsupported entry type")),
        }
    }
    // A link made later can change where an earlier one points (`a/L -> b/../../z`, then `a/b -> .`): the whole
    // set is judged once the archive is complete.
    if let Some(bad) = links.keys().find(|k| link_escapes(&links, k)) {
        return Err(unsafe_entry(bad.as_bytes(), "symlink target is unsafe"));
    }
    Ok(result)
}

#[cfg(test)]
mod link_tests {
    use super::*;

    fn set(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn a_link_through_an_earlier_link_is_resolved_before_it_is_judged() {
        // Lexically `a/..` from d/b stays in d; but d/a is the root, so it leaves it.
        let links = set(&[("d/a", ".."), ("d/b", "a/..")]);
        assert!(!link_escapes(&links, "d/a"));
        assert!(link_escapes(&links, "d/b"));
        // Without the earlier link it is plain and safe.
        assert!(!link_escapes(&set(&[("d/b", "a/..")]), "d/b"));
    }

    #[test]
    fn a_later_link_redirects_an_earlier_one_and_the_whole_set_is_judged() {
        let before = set(&[("a/L", "b/../../z")]);
        assert!(!link_escapes(&before, "a/L"));
        let after = set(&[("a/L", "b/../../z"), ("a/b", ".")]);
        assert!(link_escapes(&after, "a/L"));
    }

    #[test]
    fn links_inside_the_root_loops_and_long_chains() {
        let ok = set(&[("d/a", ".."), ("d/b", "a/real"), ("c", "d/b")]);
        for k in ok.keys() {
            assert!(!link_escapes(&ok, k), "{k}");
        }
        assert!(link_escapes(&set(&[("d/x", "y"), ("d/y", "x")]), "d/x"));
        assert!(!link_escapes(&set(&[("a/.symlinks/p", "../..")]), "a/.symlinks/p"));
        assert!(link_escapes(&set(&[("p", "..")]), "p"));
    }
}
