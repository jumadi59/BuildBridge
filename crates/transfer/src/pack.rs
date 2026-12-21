use crate::{DEFAULT_EXCLUDES, Result, TransferError};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

/// Simple exclusion rules:
/// * a pattern without `/` matches any path component (`*.log` suffix globs allowed);
/// * a pattern containing `/` matches that path and everything below it.
#[derive(Clone, Debug, Default)]
pub struct ExcludeSet {
    patterns: Vec<String>,
    /// The built-in Android secret list: matched ASCII-case-insensitively (NTFS and APFS treat `KEY.PROPERTIES` and
    /// `key.properties` as one file) and with a general `*` glob. Kept apart from `patterns`, which keep their
    /// exact, case-sensitive meaning for user and iOS manifests.
    secrets: Vec<String>,
}

impl ExcludeSet {
    /// Only the given patterns, without [`DEFAULT_EXCLUDES`] (for deleting files from a tree, where `.git` etc.
    /// must stay).
    pub fn only<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut set = Self::new(patterns);
        set.patterns.drain(..DEFAULT_EXCLUDES.len());
        set
    }

    /// Only the built-in Android secret list ([`crate::ANDROID_SECRET_EXCLUDES`]), for deleting key material from a
    /// worker workspace.
    pub fn only_android_secrets() -> Self {
        Self::default().with_android_secrets()
    }

    /// Adds the built-in Android secret list. Those entries match ASCII-case-insensitively and may hold a `*` glob
    /// anywhere in a name (`upload-keystore.*`); the entries given to [`ExcludeSet::new`] are unaffected.
    pub fn with_android_secrets(mut self) -> Self {
        self.secrets.extend(
            crate::ANDROID_SECRET_EXCLUDES
                .iter()
                .map(|s| Self::normalize(s).to_ascii_lowercase()),
        );
        self
    }

    /// Only the built-in Apple secret list ([`crate::APPLE_SECRET_EXCLUDES`]), for deleting credentials from the
    /// workspace of an `export-ios` job.
    pub fn only_apple_secrets() -> Self {
        Self::default().with_apple_secrets()
    }

    /// Adds the built-in Apple secret list ([`crate::APPLE_SECRET_EXCLUDES`]); same case-insensitive glob matching as
    /// the Android list.
    pub fn with_apple_secrets(mut self) -> Self {
        self.secrets.extend(
            crate::APPLE_SECRET_EXCLUDES
                .iter()
                .map(|s| Self::normalize(s).to_ascii_lowercase()),
        );
        self
    }

    /// Deletes everything under `root` that the set matches (a matching directory goes with its content) and
    /// returns how many files and directories were removed. Symlinks are removed, never followed.
    pub fn remove_matching(&self, root: &Path) -> io::Result<usize> {
        fn walk(set: &ExcludeSet, dir: &Path, rel: &str, removed: &mut usize) -> io::Result<()> {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                let rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                let path = entry.path();
                let meta = fs::symlink_metadata(&path)?;
                let real_dir = meta.is_dir() && !meta.file_type().is_symlink();
                if set.is_excluded(&rel) {
                    let res = if real_dir {
                        fs::remove_dir_all(&path)
                    } else {
                        fs::remove_file(&path).or_else(|_| fs::remove_dir(&path))
                    };
                    res?;
                    *removed += 1;
                } else if real_dir {
                    walk(set, &path, &rel, removed)?;
                }
            }
            Ok(())
        }
        let mut removed = 0;
        walk(self, root, "", &mut removed)?;
        Ok(removed)
    }

    pub fn new<I, S>(user: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut patterns: Vec<String> = DEFAULT_EXCLUDES.iter().map(|s| (*s).to_string()).collect();
        patterns.extend(user.into_iter().map(|s| Self::normalize(s.as_ref())));
        Self {
            patterns,
            secrets: Vec::new(),
        }
    }

    fn normalize(s: &str) -> String {
        // A leading `/` anchors the pattern at the archive root (it keeps the `/`).
        let rooted = s.starts_with('/');
        let body = s
            .trim_start_matches('/')
            .trim_start_matches("./")
            .trim_start_matches("**/")
            .trim_end_matches('/');
        if rooted { format!("/{body}") } else { body.to_string() }
    }

    pub fn is_excluded(&self, rel: &str) -> bool {
        let user = self.patterns.iter().any(|p| matches_pattern(p, rel, component_matches));
        user || (!self.secrets.is_empty() && {
            let lower = rel.to_ascii_lowercase();
            self.secrets.iter().any(|p| matches_pattern(p, &lower, glob_matches))
        })
    }
}

/// One pattern against a relative path; `component` decides how a name without `/` matches.
fn matches_pattern(p: &str, rel: &str, component: fn(&str, &str) -> bool) -> bool {
    if let Some(root) = p.strip_prefix('/') {
        rooted_match(root, rel)
    } else if p.contains('/') {
        rel == p || rel.strip_prefix(p).is_some_and(|rest| rest.starts_with('/'))
    } else {
        rel.split('/').any(|comp| component(p, comp))
    }
}

/// A rooted pattern matches `rel` or anything below it; a `*` segment stands for any one directory
/// name (`/*/build` = the `build` folder of every top-level module).
fn rooted_match(pattern: &str, rel: &str) -> bool {
    let mut p = pattern.split('/');
    let mut r = rel.split('/');
    loop {
        match (p.next(), r.next()) {
            (None, _) => return true,
            (Some(_), None) => return false,
            (Some(ps), Some(rs)) => {
                if ps != "*" && ps != rs {
                    return false;
                }
            }
        }
    }
}

/// `name` or `*suffix`: the exact rules user and iOS excludes have always had (a `*` anywhere else is literal).
fn component_matches(pattern: &str, comp: &str) -> bool {
    match pattern.strip_prefix('*') {
        Some(suffix) => comp.ends_with(suffix),
        None => pattern == comp,
    }
}

/// `name`, `*suffix`, `prefix*` or `prefix*suffix` (one `*`); used by the built-in secret list only.
fn glob_matches(pattern: &str, comp: &str) -> bool {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => {
            comp.len() >= prefix.len() + suffix.len() && comp.starts_with(prefix) && comp.ends_with(suffix)
        }
        None => pattern == comp,
    }
}

#[derive(Clone, Debug)]
pub struct PackOptions {
    pub excludes: ExcludeSet,
    pub zstd_level: i32,
    pub max_files: u64,
    pub max_bytes: u64,
}

impl Default for PackOptions {
    fn default() -> Self {
        Self {
            excludes: ExcludeSet::new(Vec::<String>::new()),
            zstd_level: 3,
            max_files: 500_000,
            max_bytes: 16 * 1024 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackResult {
    /// SHA-256 of the *compressed* archive (what is transferred).
    pub sha256: String,
    pub compressed_bytes: u64,
    pub files: u64,
    pub uncompressed_bytes: u64,
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    bytes: u64,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn is_executable_name(name: &str) -> bool {
    name == "gradlew" || name.ends_with(".sh") || name.ends_with(".command")
}

fn wants_exec(path: &Path, name: &str, #[allow(unused)] meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return true;
        }
    }
    if is_executable_name(name) {
        return true;
    }
    // Windows has no exec bit: honour shebang scripts so Gradle/Pods helpers still run.
    let mut head = [0u8; 2];
    fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"#!"
}

/// Mach-O (thin, either byte order, or fat) and ELF magic. A fat Mach-O shares `cafebabe` with Java classes; the
/// architecture count (a small number) tells them apart from a class file's version (45 and up).
fn is_native_binary(head: &[u8; 8]) -> bool {
    match head[..4] {
        [0xfe, 0xed, 0xfa, 0xce] | [0xfe, 0xed, 0xfa, 0xcf] | [0xce, 0xfa, 0xed, 0xfe] | [0xcf, 0xfa, 0xed, 0xfe] => {
            true
        }
        [0xca, 0xfe, 0xba, 0xbe] => u32::from_be_bytes([head[4], head[5], head[6], head[7]]) <= 30,
        [0x7f, b'E', b'L', b'F'] => true,
        _ => false,
    }
}

fn read_head(path: &Path) -> ([u8; 8], usize) {
    let mut head = [0u8; 8];
    let mut n = 0;
    if let Ok(mut f) = fs::File::open(path) {
        while n < head.len() {
            match f.read(&mut head[n..]) {
                Ok(0) | Err(_) => break,
                Ok(k) => n += k,
            }
        }
    }
    (head, n)
}

/// Text files that must have LF line endings to run on the Mac: scripts by name or by shebang.
fn is_script(name: &str, head: &[u8]) -> bool {
    is_executable_name(name) || head.starts_with(b"#!")
}

/// Largest script that is normalised in memory; a bigger one is packed as it is.
const MAX_NORMALISED_SCRIPT: u64 = 8 * 1024 * 1024;

fn crlf_to_lf(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\r' && data.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        out.push(data[i]);
        i += 1;
    }
    out
}

/// What an export pack did beyond copying bytes, for the job log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportReport {
    /// Relative paths packed with the executable bit.
    pub executables: Vec<String>,
    /// Scripts whose CRLF line endings were rewritten to LF.
    pub crlf_normalised: Vec<String>,
}

/// Whether a file name is Apple signing or upload material that must never be inside an exported Xcode project.
fn is_apple_secret(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [".p8", ".mobileprovision", ".p12", ".cer"]
        .iter()
        .any(|e| n.ends_with(e))
        || n.starts_with("authkey_")
        || (n.starts_with("exportoptions") && n.ends_with(".plist"))
}

fn pack_err(path: &str, reason: impl Into<String>) -> TransferError {
    TransferError::Pack {
        path: path.to_string(),
        reason: reason.into(),
    }
}

/// Everything about an export tree that can be known without packing it, so a bad tree fails on the worker with
/// a clear reason instead of on the Mac: path length, control characters and backslashes, names that collide on a
/// case-insensitive disk, symlinks that leave the tree, Apple secrets, and the file count and size against the
/// limits the receiving side enforces when it unpacks.
pub fn check_export_tree(src_root: &Path, opts: &PackOptions) -> Result<()> {
    let (mut files, mut bytes) = (0u64, 0u64);
    let mut stack: Vec<PathBuf> = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for entry in fs::read_dir(src_root.join(&rel_dir))? {
            let entry = entry?;
            let rel = rel_dir.join(entry.file_name());
            let rel_str = rel_string(&rel);
            if rel_str.is_empty() || opts.excludes.is_excluded(&rel_str) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if rel_str.len() > jbb_core::paths::MAX_PATH_LEN {
                return Err(pack_err(
                    &rel_str.chars().take(120).collect::<String>(),
                    format!(
                        "path is {} characters long; the limit is {}",
                        rel_str.len(),
                        jbb_core::paths::MAX_PATH_LEN
                    ),
                ));
            }
            if name.chars().any(char::is_control) || name.contains('\\') {
                return Err(pack_err(&rel_str, "name contains control characters or backslash"));
            }
            if let Some(other) = seen.insert(name.to_lowercase(), name.clone()) {
                return Err(pack_err(
                    &rel_str,
                    format!("name differs only in case from `{other}` (the Mac's disk is case-insensitive)"),
                ));
            }
            let meta = fs::symlink_metadata(entry.path())?;
            let ft = meta.file_type();
            if ft.is_dir() {
                stack.push(rel);
            } else if ft.is_file() {
                if is_apple_secret(&name) {
                    return Err(pack_err(
                        &rel_str,
                        "Apple signing or upload material must not be part of an export",
                    ));
                }
                files += 1;
                bytes += meta.len();
            } else if ft.is_symlink() {
                let target = fs::read_link(entry.path())?;
                if !safe_link_target(&rel_str, &target) {
                    return Err(pack_err(&rel_str, "symlink points outside the project"));
                }
            } else {
                return Err(pack_err(&rel_str, "unsupported file type"));
            }
        }
    }
    let limits = crate::UnpackLimits::default();
    if files > limits.max_files.min(opts.max_files) {
        return Err(TransferError::Limit("too many files"));
    }
    if bytes > limits.max_bytes.min(opts.max_bytes) {
        return Err(TransferError::Limit("source tree is too large"));
    }
    Ok(())
}

/// Packs an exported Xcode project for the Mac: the checks of [`check_export_tree`] run first (nothing is
/// written when they fail); then the tree is packed like [`pack_dir`], except that native executables (Mach-O,
/// ELF) and scripts get the executable bit even when the export was made on Windows, and scripts with CRLF line
/// endings are rewritten to LF (binaries and other text are never touched). The container is deterministic; the
/// bytes of a Unity export are not promised to be identical from one Editor run to the next.
pub fn pack_xcode_export(src_root: &Path, dest: &Path, opts: &PackOptions) -> Result<(PackResult, ExportReport)> {
    check_export_tree(src_root, opts)?;
    let mut report = ExportReport::default();
    let result = pack_impl(src_root, dest, opts, Some(&mut report))?;
    Ok((result, report))
}

fn rel_string(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// A symlink is only archived if it is relative and stays inside the tree.
fn safe_link_target(rel: &str, target: &Path) -> bool {
    if target.is_absolute() || target.has_root() {
        return false;
    }
    let mut depth = rel.matches('/').count() as i64; // directories above the link
    for c in target.components() {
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

/// Packs `src_root` into `dest` (a new file). Deterministic: sorted entries,
/// zeroed ownership and timestamps, normalised modes.
pub fn pack_dir(src_root: &Path, dest: &Path, opts: &PackOptions) -> Result<PackResult> {
    pack_impl(src_root, dest, opts, None)
}

fn pack_impl(
    src_root: &Path,
    dest: &Path,
    opts: &PackOptions,
    mut export: Option<&mut ExportReport>,
) -> Result<PackResult> {
    let file = fs::File::create(dest)?;
    let hashing = HashingWriter {
        inner: io::BufWriter::with_capacity(256 * 1024, file),
        hasher: Sha256::new(),
        bytes: 0,
    };
    let mut encoder = zstd::stream::write::Encoder::new(hashing, opts.zstd_level)?;
    encoder.include_checksum(true)?;
    let mut builder = tar::Builder::new(encoder);
    builder.follow_symlinks(false);

    let mut stats = (0u64, 0u64); // files, bytes
    let mut stack: Vec<PathBuf> = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let abs_dir = src_root.join(&rel_dir);
        let mut entries: Vec<fs::DirEntry> = fs::read_dir(&abs_dir)?.collect::<io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs = Vec::new();
        for entry in entries {
            let rel = rel_dir.join(entry.file_name());
            let rel_str = rel_string(&rel);
            if rel_str.is_empty() || opts.excludes.is_excluded(&rel_str) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.chars().any(char::is_control) || name.contains('\\') {
                return Err(TransferError::Pack {
                    path: rel_str,
                    reason: "name contains control characters or backslash".into(),
                });
            }
            let meta = fs::symlink_metadata(entry.path())?;
            let ft = meta.file_type();
            let mut header = tar::Header::new_gnu();
            header.set_mtime(0);
            header.set_uid(0);
            header.set_gid(0);
            if ft.is_dir() {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(0o755);
                header.set_size(0);
                builder.append_data(&mut header, format!("{rel_str}/"), io::empty())?;
                subdirs.push(rel);
            } else if ft.is_file() {
                stats.0 += 1;
                stats.1 += meta.len();
                if stats.0 > opts.max_files {
                    return Err(TransferError::Limit("too many files"));
                }
                if stats.1 > opts.max_bytes {
                    return Err(TransferError::Limit("source tree is too large"));
                }
                header.set_entry_type(tar::EntryType::Regular);
                let mut exec = wants_exec(&entry.path(), &name, &meta);
                let mut normalised: Option<Vec<u8>> = None;
                if let Some(report) = export.as_deref_mut() {
                    let (head, n) = read_head(&entry.path());
                    if n == head.len() && is_native_binary(&head) {
                        exec = true;
                    }
                    if is_script(&name, &head[..n]) {
                        exec = true;
                        if meta.len() <= MAX_NORMALISED_SCRIPT {
                            let data = fs::read(entry.path())?;
                            if data.windows(2).any(|w| w == b"\r\n") {
                                normalised = Some(crlf_to_lf(&data));
                                report.crlf_normalised.push(rel_str.clone());
                            }
                        }
                    }
                    if exec {
                        report.executables.push(rel_str.clone());
                    }
                }
                header.set_mode(if exec { 0o755 } else { 0o644 });
                if let Some(data) = normalised {
                    header.set_size(data.len() as u64);
                    builder.append_data(&mut header, &rel_str, data.as_slice())?;
                } else {
                    header.set_size(meta.len());
                    let f = fs::File::open(entry.path())?;
                    // `take` guards against the file growing while we read it.
                    builder.append_data(&mut header, &rel_str, f.take(meta.len()))?;
                }
            } else if ft.is_symlink() {
                let target = fs::read_link(entry.path())?;
                if !safe_link_target(&rel_str, &target) {
                    return Err(TransferError::Pack {
                        path: rel_str,
                        reason: "symlink points outside the project".into(),
                    });
                }
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_mode(0o777);
                header.set_size(0);
                builder.append_link(&mut header, &rel_str, &target)?;
            } else {
                return Err(TransferError::Pack {
                    path: rel_str,
                    reason: "unsupported file type".into(),
                });
            }
        }
        // Depth-first in sorted order: push in reverse so the smallest pops first.
        subdirs.reverse();
        stack.extend(subdirs);
    }

    let encoder = builder.into_inner()?;
    let mut hashing = encoder.finish()?;
    hashing.flush()?;
    let result = PackResult {
        sha256: hex::encode(hashing.hasher.finalize()),
        compressed_bytes: hashing.bytes,
        files: stats.0,
        uncompressed_bytes: stats.1,
    };
    Ok(result)
}

#[cfg(test)]
pub(crate) fn is_native_binary_for_tests(head: &[u8; 8]) -> bool {
    is_native_binary(head)
}
