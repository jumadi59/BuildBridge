use jbb_core::JobId;
use jbb_core::paths::{PathError, validate_relative_path};
use std::io;
use std::path::{Path, PathBuf};

/// The managed storage root (spec §11). Everything the agent writes lives here;
/// cleanup is restricted to this tree.
#[derive(Clone, Debug)]
pub struct ManagedRoot {
    root: PathBuf,
}

const SUBDIRS: [&str; 7] = [
    "incoming",
    "workspaces",
    "artifacts",
    "logs",
    "db",
    "cache",
    "toolchains",
];

impl ManagedRoot {
    /// Creates the directory layout and returns the canonical root.
    pub async fn init(root: &Path) -> io::Result<Self> {
        tokio::fs::create_dir_all(root).await?;
        for d in SUBDIRS {
            tokio::fs::create_dir_all(root.join(d)).await?;
        }
        // The root holds the database and artifacts: keep it owner-only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).await?;
        }
        #[cfg(windows)]
        restrict_blocking(root.to_path_buf()).await?;
        let root = tokio::fs::canonicalize(root).await?;
        Ok(Self { root })
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join("db").join("jbb.sqlite3")
    }

    pub fn incoming_dir(&self) -> PathBuf {
        self.root.join("incoming")
    }

    /// Where a job's verified source snapshot lives.
    pub fn snapshot_path(&self, job: JobId) -> PathBuf {
        self.incoming_dir().join(format!("{job}.tar.zst"))
    }

    /// In-progress upload file for a job.
    pub fn snapshot_part_path(&self, job: JobId) -> PathBuf {
        self.incoming_dir().join(format!("{job}.tar.zst.part"))
    }

    pub fn workspaces_dir(&self) -> PathBuf {
        self.root.join("workspaces")
    }

    pub fn artifacts_dir(&self) -> PathBuf {
        self.root.join("artifacts")
    }

    /// Removes `*.stale-<nanos>` directories (workspaces that were locked when their job ended) older than
    /// `min_age` from `workspaces/`. Bounded (at most [`SWEEP_LIMIT`] per call), best effort: a directory that
    /// stays locked is skipped and a failure never reaches the caller. Symlinks and junctions are never entered.
    /// Returns how many were removed.
    pub async fn sweep_stale_workspaces(&self, min_age: std::time::Duration) -> usize {
        let Ok(mut entries) = tokio::fs::read_dir(self.workspaces_dir()).await else {
            return 0;
        };
        let now = nanos_suffix();
        let mut removed = 0;
        let mut examined = 0;
        while let Ok(Some(entry)) = entries.next_entry().await {
            if examined >= SWEEP_LIMIT {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_stale_old_enough(&name, now, min_age) {
                continue;
            }
            examined += 1;
            let path = entry.path();
            match tokio::fs::symlink_metadata(&path).await {
                Ok(meta) if meta.is_dir() && !is_link(&meta) => {}
                _ => continue,
            }
            if remove_dir_with_retry(&path, SWEEP_ATTEMPTS, REMOVE_FIRST_DELAY)
                .await
                .is_ok()
                && tokio::fs::symlink_metadata(&path).await.is_err()
            {
                removed += 1;
            }
        }
        removed
    }

    /// Creates a fresh workspace for a job (replacing a leftover one).
    pub async fn create_workspace(&self, job: JobId) -> io::Result<Workspace> {
        self.sweep_stale_workspaces(STALE_MIN_AGE).await;
        let dir = self.workspaces_dir().join(job.to_string());
        if tokio::fs::symlink_metadata(&dir).await.is_ok() {
            self.remove_workspace(job).await?;
            // On Windows a directory that stays locked is left for the pruner; move it out of the way (fails if the OS refuses the rename too).
            if tokio::fs::symlink_metadata(&dir).await.is_ok() {
                let stale = self.workspaces_dir().join(format!("{job}.stale-{}", nanos_suffix()));
                tokio::fs::rename(&dir, &stale).await?;
            }
        }
        for sub in ["src", "out", "tmp"] {
            tokio::fs::create_dir_all(dir.join(sub)).await?;
        }
        let dir = strip_verbatim(&tokio::fs::canonicalize(&dir).await?);
        let scratch = strip_verbatim(&scratch_path(job));
        make_scratch(&scratch).await?;
        Ok(Workspace { dir, scratch })
    }

    /// Removes a job workspace. Refuses anything that is not a real directory
    /// directly under `workspaces/` (never follows a symlink).
    pub async fn remove_workspace(&self, job: JobId) -> io::Result<()> {
        // Best effort: the short scratch directory lives outside the root and must not outlive the job.
        let _ = tokio::fs::remove_dir_all(scratch_path(job)).await;
        let dir = self.workspaces_dir().join(job.to_string());
        match tokio::fs::symlink_metadata(&dir).await {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                remove_dir_with_retry(&dir, REMOVE_ATTEMPTS, REMOVE_FIRST_DELAY).await
            }
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "workspace is not a plain directory",
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Directories examined per sweep.
const SWEEP_LIMIT: usize = 64;
const SWEEP_ATTEMPTS: u32 = 3;
/// Leftovers younger than this may still be in use by a lingering process of a just-finished job.
pub const STALE_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(300);

/// Whether `name` is `<something>.stale-<nanos>` with the timestamp at least `min_age` before `now_nanos`.
fn is_stale_old_enough(name: &str, now_nanos: u128, min_age: std::time::Duration) -> bool {
    let Some((_, stamp)) = name.rsplit_once(".stale-") else {
        return false;
    };
    let Ok(then) = stamp.parse::<u128>() else {
        return false;
    };
    now_nanos.saturating_sub(then) >= min_age.as_nanos()
}

/// A symlink, or on Windows any reparse point (junction, mount point): never entered or removed through.
fn is_link(meta: &std::fs::Metadata) -> bool {
    let symlink = meta.file_type().is_symlink();
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        symlink || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        symlink
    }
}

const REMOVE_ATTEMPTS: u32 = 6;
const REMOVE_FIRST_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

fn nanos_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Windows reports a directory held open by a scanner, indexer or a lingering child as a sharing/lock
/// violation (32, 33), access denied (5) or directory-not-empty (145) while its files are being unlinked.
fn is_transient_remove_error(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32 | 33 | 145))
}

/// `remove_dir_all` with exponential backoff on transient errors. On Windows a directory that stays locked
/// is left on disk (logged) for the pruner and the job is not failed; elsewhere the error is returned.
async fn remove_dir_with_retry(dir: &Path, attempts: u32, first_delay: std::time::Duration) -> io::Result<()> {
    let mut delay = first_delay;
    let mut attempt = 1;
    loop {
        match tokio::fs::remove_dir_all(dir).await {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) if is_transient_remove_error(&e) && attempt < attempts => {
                tokio::time::sleep(delay).await;
                delay *= 2;
                attempt += 1;
            }
            Err(e) if cfg!(windows) && is_transient_remove_error(&e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "workspace is still in use; leaving it for the pruner");
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
}

/// Longest path (in characters) `CreateProcess` accepts as a working directory is MAX_PATH (260) minus room for
/// the 8.3 filename it appends; stay clear of it.
#[cfg(any(windows, test))]
const MAX_PLAIN_CWD: usize = 248;

/// The drive-path remainder of a verbatim path (`\\?\C:\x` gives `C:\x`), but only when it is short enough to
/// serve as a working directory. `None` for anything else (UNC, non-verbatim, too long).
#[cfg(any(windows, test))]
fn plain_form(s: &str) -> Option<&str> {
    let rest = s.strip_prefix(r"\\?\")?;
    let b = rest.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' && rest.len() < MAX_PLAIN_CWD)
        .then_some(rest)
}

/// Whether `path` is a verbatim drive path (`\\?\C:\...`). After [`strip_verbatim`] that means it was too long to
/// be shortened.
pub fn is_verbatim_drive_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.strip_prefix(r"\\?\").is_some_and(|rest| {
        let b = rest.as_bytes();
        b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
    })
}

/// Removes the Windows verbatim prefix (`\\?\C:\...`) that `canonicalize` adds. `cmd.exe` refuses a verbatim
/// working directory ("UNC paths are not supported") and falls back to `C:\Windows`, and many tools mishandle
/// the form. Verbatim UNC paths, non-drive forms and paths too long for a plain working directory are left alone
/// (the runner then reports the length). A no-op elsewhere.
pub fn strip_verbatim(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = plain_form(&s) {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// A job's private working directory: `src/`, `out/` and `tmp/`.
#[derive(Clone, Debug)]
pub struct Workspace {
    dir: PathBuf,
    scratch: PathBuf,
}

/// Name prefix of the per-job copy of a signing keystore inside a job's scratch directory. The copy is deleted when
/// the build ends; [`sweep_orphan_keystore_copies`] removes the ones a crash left behind.
pub const KEYSTORE_COPY_PREFIX: &str = "jbb-keystore.";

/// Deletes keystore copies left in `jbb-<12 hex>` scratch directories under `base` (a crashed or killed worker
/// never ran the job's cleanup). Only files named `jbb-keystore.*` inside such directories are removed; symlinks
/// are never followed. Returns how many were removed. Run once at start-up, before any job runs.
pub fn sweep_orphan_keystore_copies_in(base: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(base) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_scratch = name
            .strip_prefix("jbb-")
            .is_some_and(|id| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        let is_real_dir = std::fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_dir() && !is_link(&m));
        if !is_scratch || !is_real_dir {
            continue;
        }
        let Ok(files) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for f in files.flatten() {
            let fname = f.file_name().to_string_lossy().into_owned();
            let is_file = std::fs::symlink_metadata(f.path()).is_ok_and(|m| !m.is_dir());
            if fname.starts_with(KEYSTORE_COPY_PREFIX) && is_file && std::fs::remove_file(f.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// [`sweep_orphan_keystore_copies_in`] for the scratch location of this platform.
pub fn sweep_orphan_keystore_copies() -> usize {
    sweep_orphan_keystore_copies_in(&scratch_base())
}

fn scratch_base() -> PathBuf {
    if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    }
}

/// Unix domain socket paths are limited to ~104 bytes on macOS. Build tools (e.g. Unity's IL2CPP) create
/// sockets under `TMPDIR`, and the managed root (`~/Library/Application Support/...`) is far too long for that,
/// so `TMPDIR` points at a short per-job directory instead.
fn scratch_path(job: JobId) -> PathBuf {
    let base = scratch_base();
    let id = job.to_string().replace('-', "");
    base.join(format!("jbb-{}", &id[..12]))
}

/// Creates the scratch directory fresh with owner-only permissions (never following a symlink).
async fn make_scratch(path: &Path) -> io::Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(m) if m.is_dir() && !m.file_type().is_symlink() => tokio::fs::remove_dir_all(path).await?,
        Ok(_) => tokio::fs::remove_file(path).await?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    tokio::fs::create_dir(path).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).await?;
    }
    #[cfg(windows)]
    restrict_blocking(path.to_path_buf()).await?;
    Ok(())
}

/// Windows: a protected ACL (user, SYSTEM, Administrators) with inheritable entries, so
/// everything created below stays private. Runs the helper off the async threads.
#[cfg(windows)]
async fn restrict_blocking(dir: PathBuf) -> io::Result<()> {
    tokio::task::spawn_blocking(move || jbb_signing::restrict_dir(&dir).map_err(|e| io::Error::other(e.to_string())))
        .await
        .map_err(io::Error::other)?
}

impl Workspace {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn src_dir(&self) -> PathBuf {
        self.dir.join("src")
    }

    pub fn out_dir(&self) -> PathBuf {
        self.dir.join("out")
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.dir.join("tmp")
    }

    /// Short per-job directory for `TMPDIR` (keeps socket paths under the 104-byte macOS limit).
    pub fn scratch_dir(&self) -> &Path {
        &self.scratch
    }

    /// Resolves a workspace-relative path lexically; callers writing through
    /// the result must still guard against symlinks (see `ensure_inside`).
    pub fn resolve(&self, rel: &str) -> Result<PathBuf, PathError> {
        validate_relative_path(rel)?;
        Ok(self.dir.join(rel))
    }

    /// Canonicalizes `path` and verifies it stays inside the workspace.
    pub async fn ensure_inside(&self, path: &Path) -> io::Result<PathBuf> {
        // `dir` is stored without the verbatim prefix; compare in canonical (verbatim) form on both sides.
        let canonical = tokio::fs::canonicalize(path).await?;
        let dir = tokio::fs::canonicalize(&self.dir).await?;
        if canonical.starts_with(&dir) {
            Ok(strip_verbatim(&canonical))
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "path escapes the job workspace",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn layout_and_workspace_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedRoot::init(&tmp.path().join("jbb")).await.unwrap();
        for d in SUBDIRS {
            assert!(root.path().join(d).is_dir(), "{d}");
        }
        let job = JobId::new();
        let ws = root.create_workspace(job).await.unwrap();
        assert!(ws.src_dir().is_dir() && ws.out_dir().is_dir() && ws.tmp_dir().is_dir());
        // TMPDIR target: short enough for unix socket paths (macOS limit 104 bytes incl. the socket name).
        let scratch = ws.scratch_dir().to_path_buf();
        assert!(scratch.is_dir());
        if cfg!(unix) {
            assert!(scratch.to_string_lossy().len() <= 40, "{scratch:?}");
        }
        tokio::fs::write(ws.out_dir().join("x"), b"1").await.unwrap();

        // Re-creating wipes the old content.
        let ws2 = root.create_workspace(job).await.unwrap();
        assert!(!ws2.out_dir().join("x").exists());

        root.remove_workspace(job).await.unwrap();
        assert!(!ws2.dir().exists());
        assert!(!scratch.exists(), "scratch dir is removed with the workspace");
        root.remove_workspace(job).await.unwrap(); // idempotent
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_root_and_scratch_are_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedRoot::init(&tmp.path().join("jbb")).await.unwrap();
        assert!(jbb_signing::is_owner_only(root.path()).unwrap(), "managed root");
        let job = JobId::new();
        let ws = root.create_workspace(job).await.unwrap();
        assert!(jbb_signing::is_owner_only(ws.scratch_dir()).unwrap(), "scratch dir");
        root.remove_workspace(job).await.unwrap();
    }

    #[cfg(windows)]
    fn hold_exclusive(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn remove_workspace_waits_for_a_transient_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedRoot::init(&tmp.path().join("jbb")).await.unwrap();
        let job = JobId::new();
        let ws = root.create_workspace(job).await.unwrap();
        let held = hold_exclusive(&ws.out_dir().join("locked.bin"));
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            drop(held);
        });
        root.remove_workspace(job).await.unwrap();
        releaser.await.unwrap();
        assert!(!ws.dir().exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn remove_workspace_does_not_fail_when_a_handle_stays_open() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedRoot::init(&tmp.path().join("jbb")).await.unwrap();
        let job = JobId::new();
        let ws = root.create_workspace(job).await.unwrap();
        let held = hold_exclusive(&ws.out_dir().join("locked.bin"));
        root.remove_workspace(job).await.unwrap();
        assert!(ws.dir().exists(), "left for the pruner");
        drop(held);
    }

    #[tokio::test]
    async fn resolve_rejects_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedRoot::init(tmp.path()).await.unwrap();
        let ws = root.create_workspace(JobId::new()).await.unwrap();
        assert!(ws.resolve("src/App.xcodeproj").is_ok());
        assert!(ws.resolve("../../etc").is_err());
        assert!(ws.resolve("/etc/passwd").is_err());
    }

    #[tokio::test]
    async fn ensure_inside_blocks_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedRoot::init(&tmp.path().join("r")).await.unwrap();
        let ws = root.create_workspace(JobId::new()).await.unwrap();
        let inside = ws.out_dir().join("a.txt");
        tokio::fs::write(&inside, b"a").await.unwrap();
        assert!(ws.ensure_inside(&inside).await.is_ok());
        let outside = tmp.path().join("outside.txt");
        tokio::fs::write(&outside, b"o").await.unwrap();
        assert!(ws.ensure_inside(&outside).await.is_err());
    }

    #[test]
    fn stale_names_are_recognised_by_age() {
        let min = std::time::Duration::from_secs(300);
        let now: u128 = 1_000_000_000_000_000;
        let old = now - min.as_nanos();
        assert!(is_stale_old_enough(&format!("job.stale-{old}"), now, min));
        assert!(!is_stale_old_enough(&format!("job.stale-{}", old + 1), now, min));
        assert!(!is_stale_old_enough("job.stale-notanumber", now, min));
        assert!(!is_stale_old_enough("2f0c0e2e-job", now, min));
        assert!(!is_stale_old_enough(&format!("job-stale-{old}"), now, min));
    }

    #[tokio::test]
    async fn sweep_removes_old_stale_dirs_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedRoot::init(&tmp.path().join("jbb")).await.unwrap();
        let ws = root.workspaces_dir();
        let old = ws.join("a.stale-1");
        let fresh = ws.join(format!("b.stale-{}", nanos_suffix()));
        let live = ws.join("c-live");
        for d in [&old, &fresh, &live] {
            tokio::fs::create_dir_all(d.join("sub")).await.unwrap();
            tokio::fs::write(d.join("sub").join("f"), b"x").await.unwrap();
        }
        // A symlink named like a stale dir is never followed or removed.
        let outside = tmp.path().join("outside");
        tokio::fs::create_dir_all(&outside).await.unwrap();
        tokio::fs::write(outside.join("keep"), b"k").await.unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, ws.join("d.stale-1")).unwrap();
        #[cfg(windows)]
        let _ = std::os::windows::fs::symlink_dir(&outside, ws.join("d.stale-1"));

        let removed = root.sweep_stale_workspaces(STALE_MIN_AGE).await;
        assert_eq!(removed, 1);
        assert!(!old.exists());
        assert!(fresh.exists() && live.exists(), "young and regular dirs stay");
        assert!(outside.join("keep").exists(), "nothing outside the root is touched");
    }

    #[tokio::test]
    async fn create_workspace_sweeps_leftovers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedRoot::init(&tmp.path().join("jbb")).await.unwrap();
        let old = root.workspaces_dir().join("x.stale-5");
        tokio::fs::create_dir_all(&old).await.unwrap();
        root.create_workspace(JobId::new()).await.unwrap();
        assert!(!old.exists());
    }

    #[test]
    fn verbatim_prefix_is_stripped_only_when_the_result_fits_a_cwd() {
        let short = r"\\?\C:\jbb\workspaces\job";
        assert_eq!(plain_form(short), Some(r"C:\jbb\workspaces\job"));
        let long = format!(r"\\?\C:\{}", "a".repeat(MAX_PLAIN_CWD));
        assert_eq!(plain_form(&long), None);
        let edge = format!(r"\\?\C:\{}", "a".repeat(MAX_PLAIN_CWD - 3 - 1));
        assert_eq!(plain_form(&edge).map(str::len), Some(MAX_PLAIN_CWD - 1));
        assert_eq!(plain_form(r"\\?\UNC\server\share"), None);
        assert_eq!(plain_form(r"C:\plain"), None);
        assert!(is_verbatim_drive_path(Path::new(&long)));
        assert!(!is_verbatim_drive_path(Path::new(r"C:\plain")));
        assert!(!is_verbatim_drive_path(Path::new(r"\\?\UNC\server\share")));
    }
}

#[cfg(test)]
mod keystore_copy_tests {
    use super::*;

    #[test]
    fn the_janitor_removes_orphaned_keystore_copies_and_nothing_else() {
        let base = tempfile::tempdir().unwrap();
        let scratch = base.path().join("jbb-0123456789ab");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("jbb-keystore.jks"), b"k").unwrap();
        std::fs::write(scratch.join("jbb-keystore.p12"), b"k").unwrap();
        std::fs::write(scratch.join("other.txt"), b"keep").unwrap();
        // Not a job scratch directory: left alone even though it holds a file of that name.
        let foreign = base.path().join("jbb-notascratchdir");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join("jbb-keystore.jks"), b"k").unwrap();
        std::fs::write(base.path().join("jbb-keystore.jks"), b"k").unwrap();

        assert_eq!(sweep_orphan_keystore_copies_in(base.path()), 2);
        assert!(!scratch.join("jbb-keystore.jks").exists() && !scratch.join("jbb-keystore.p12").exists());
        assert!(scratch.join("other.txt").exists());
        assert!(foreign.join("jbb-keystore.jks").exists() && base.path().join("jbb-keystore.jks").exists());
        assert_eq!(sweep_orphan_keystore_copies_in(base.path()), 0);
        assert_eq!(sweep_orphan_keystore_copies_in(&base.path().join("missing")), 0);
    }
}
