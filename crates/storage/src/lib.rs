//! Artifact backup, retention and cleanup of the managed root (spec §11).
//!
//! Rules, in order of importance:
//! * Nothing is deleted without an explicit, non-dry-run request, and the plan is always produced first.
//! * Only plain files/directories directly inside `workspaces/` or `artifacts/<job>/` are ever removed
//!   (symlinks are never followed or removed, unknown entries are reported and kept).
//! * A local artifact is only removed when its backup copy exists and its SHA-256 was re-verified
//!   immediately before deletion. Without a backup destination artifacts are never pruned.
//! * Only `.xcarchive` archives beyond the newest N per project are ever pruned ([`is_prunable_kind`]). The one
//!   exception to the backup rule is an exported Xcode project (`xcode-project`, [`is_regenerable_kind`]): it
//!   is regenerable from the Unity project, so it is neither backed up nor required to be, and is pruned when it
//!   is not among the newest `keep_xcode_projects` of its project or is older than `xcode_project_ttl`. IPAs, dSYMs,
//!   Android aab/apk files, and the `mapping.txt` and native symbols of an aab/apk are kept for good: the mapping is
//!   what de-obfuscates the crashes of that very aab, so it is never pruned on its own and never outlives it.

use jbb_core::{JobId, JobState};
use jbb_database::{Db, StoredArtifact};
use jbb_protocol::{ArtifactBackupCounts, BackupReport, PruneItem, PruneReport, StorageStatus};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The artifact kinds retention may remove (once backed up and verified). Everything else is kept for ever: the
/// Android build outputs follow the IPA policy, and a mapping or symbols file lives exactly as long as its aab/apk.
pub fn is_prunable_kind(kind: &str) -> bool {
    kind == "archive" || is_regenerable_kind(kind)
}

/// Artifacts that can be produced again from the sources: never backed up, pruned without a backup copy.
pub fn is_regenerable_kind(kind: &str) -> bool {
    kind == "xcode-project"
}

const COPY_BUFFER: usize = 256 * 1024;

#[derive(Clone, Debug)]
pub struct StorageConfig {
    /// Durable backup destination (e.g. an external volume). `None` disables backup and artifact pruning.
    pub backup_dir: Option<PathBuf>,
    /// Failed job workspaces are kept this long for inspection.
    pub failed_workspace_ttl: Duration,
    /// Newest archives kept locally per project.
    pub keep_archives: usize,
    /// Database snapshots kept in the backup destination.
    pub database_snapshots_kept: usize,
    /// Newest exported Xcode projects (`export-ios`) kept locally per project; older ones are pruned without a backup.
    pub keep_xcode_projects: usize,
    /// An exported Xcode project older than this is pruned even among the newest ones. Zero disables the age rule.
    pub xcode_project_ttl: Duration,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            backup_dir: None,
            failed_workspace_ttl: Duration::from_secs(48 * 3600),
            keep_archives: 2,
            database_snapshots_kept: 7,
            keep_xcode_projects: 2,
            xcode_project_ttl: Duration::from_secs(7 * 24 * 3600),
        }
    }
}

#[derive(Clone)]
pub struct Storage {
    db: Db,
    root: PathBuf,
    cfg: StorageConfig,
}

impl Storage {
    /// `root` is the managed root (the directory holding `workspaces/`, `artifacts/`, `incoming/`).
    pub fn new(db: Db, root: impl Into<PathBuf>, cfg: StorageConfig) -> Self {
        Self {
            db,
            root: root.into(),
            cfg,
        }
    }

    pub fn config(&self) -> &StorageConfig {
        &self.cfg
    }

    fn workspaces(&self) -> PathBuf {
        self.root.join("workspaces")
    }

    fn artifacts(&self) -> PathBuf {
        self.root.join("artifacts")
    }

    // ---- status -----------------------------------------------------------------------------

    pub async fn status(&self, disk_free_bytes: Option<u64>) -> Result<StorageStatus, String> {
        let (ws, ar, inc) = (self.workspaces(), self.artifacts(), self.root.join("incoming"));
        let sizes = tokio::task::spawn_blocking(move || (dir_size(&ws), dir_size(&ar), dir_size(&inc)))
            .await
            .map_err(|e| e.to_string())?;
        let rows = self.db.storage_artifacts().await.map_err(|e| e.to_string())?;
        let mut counts = ArtifactBackupCounts::default();
        for r in &rows {
            if r.artifact.pruned_at.is_some() {
                counts.pruned += 1;
            }
            if is_regenerable_kind(&r.artifact.kind) {
                continue; // never backed up, so neither pending nor failed
            }
            match r.artifact.backup_state.as_str() {
                "backed_up" => counts.backed_up += 1,
                "failed" => counts.failed += 1,
                _ => counts.pending += 1,
            }
        }
        let backup_available = match &self.cfg.backup_dir {
            None => None,
            Some(dir) => Some(probe_writable(dir).await.is_ok()),
        };
        Ok(StorageStatus {
            disk_free_bytes,
            workspaces_bytes: sizes.0,
            artifacts_bytes: sizes.1,
            incoming_bytes: sizes.2,
            backup_configured: self.cfg.backup_dir.is_some(),
            backup_available,
            artifacts: counts,
        })
    }

    // ---- backup -----------------------------------------------------------------------------

    /// Copies every not-yet-backed-up artifact (and a database snapshot) to the backup destination.
    /// Never deletes anything. Safe to call repeatedly.
    pub async fn backup(&self) -> BackupReport {
        let mut report = BackupReport {
            copied: 0,
            already_backed_up: 0,
            failed: Vec::new(),
            unavailable: None,
            database: None,
        };
        let Some(dir) = self.cfg.backup_dir.clone() else {
            report.unavailable = Some("no backup destination is configured (--backup-dir)".into());
            return report;
        };
        if let Err(e) = probe_writable(&dir).await {
            report.unavailable = Some(format!("backup destination {} is not usable: {e}", dir.display()));
            return report;
        }
        let rows = match self.db.storage_artifacts().await {
            Ok(r) => r,
            Err(e) => {
                report.failed.push(format!("cannot list artifacts: {e}"));
                return report;
            }
        };
        for row in rows {
            let a = &row.artifact;
            if a.pruned_at.is_some() || is_regenerable_kind(&a.kind) {
                continue;
            }
            if a.backup_state == "backed_up" {
                report.already_backed_up += 1;
                continue;
            }
            let label = format!("{}/{}", a.job_id, a.name);
            match self.copy_one(&dir, &row).await {
                Ok(()) => {
                    if let Err(e) = self.db.set_artifact_backup(a.job_id, &a.id, "backed_up").await {
                        report.failed.push(format!("{label}: copied but not recorded: {e}"));
                    } else {
                        report.copied += 1;
                    }
                }
                Err(e) => {
                    let _ = self.db.set_artifact_backup(a.job_id, &a.id, "failed").await;
                    report.failed.push(format!("{label}: {e}"));
                }
            }
        }
        match self.backup_database(&dir).await {
            Ok(name) => report.database = Some(name),
            Err(e) => report.failed.push(format!("database snapshot: {e}")),
        }
        let outcome = if report.failed.is_empty() { "ok" } else { "partial" };
        let _ = self
            .db
            .audit(
                "agent",
                "storage.backup",
                None,
                &format!("{outcome}: {} copied", report.copied),
            )
            .await;
        report
    }

    async fn copy_one(&self, dir: &Path, row: &StoredArtifact) -> Result<(), String> {
        let a = &row.artifact;
        let source = safe_join(&self.artifacts(), &a.rel_path)?;
        let dest = backup_path(dir, &a.job_id.to_string(), &a.name)?;
        let (src_sha, _) = hash_file(&source)
            .await
            .map_err(|e| format!("source unreadable: {e}"))?;
        if src_sha != a.sha256 {
            return Err("local file no longer matches its recorded checksum; not backing up".into());
        }
        if let Ok((existing, _)) = hash_file(&dest).await
            && existing == a.sha256
        {
            return Ok(());
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| e.to_string())?;
        }
        let tmp = dest.with_extension("partial");
        let copied = copy_hashing(&source, &tmp)
            .await
            .map_err(|e| format!("copy failed: {e}"));
        match copied {
            Ok(sha) if sha == a.sha256 => tokio::fs::rename(&tmp, &dest).await.map_err(|e| e.to_string()),
            Ok(_) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                Err("the copy does not match the checksum".into())
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                Err(e)
            }
        }
    }

    async fn backup_database(&self, dir: &Path) -> Result<String, String> {
        let db_dir = dir.join("db");
        tokio::fs::create_dir_all(&db_dir).await.map_err(|e| e.to_string())?;
        let stamp = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(|e| e.to_string())?
            .replace(':', "-");
        let name = format!("jbb-{stamp}.sqlite3");
        let tmp = db_dir.join(format!("{name}.partial"));
        let _ = tokio::fs::remove_file(&tmp).await;
        self.db.vacuum_into(&tmp).await.map_err(|e| e.to_string())?;
        tokio::fs::rename(&tmp, db_dir.join(&name))
            .await
            .map_err(|e| e.to_string())?;
        // Retention of snapshots: names sort chronologically.
        let mut names = Vec::new();
        if let Ok(mut rd) = tokio::fs::read_dir(&db_dir).await {
            while let Ok(Some(e)) = rd.next_entry().await {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with("jbb-") && n.ends_with(".sqlite3") {
                    names.push(n);
                }
            }
        }
        names.sort();
        let excess = names.len().saturating_sub(self.cfg.database_snapshots_kept.max(1));
        for old in names.into_iter().take(excess) {
            let _ = tokio::fs::remove_file(db_dir.join(old)).await;
        }
        Ok(name)
    }

    // ---- prune ------------------------------------------------------------------------------

    /// Builds the cleanup plan; with `dry_run == false` also carries it out.
    pub async fn prune(&self, dry_run: bool) -> PruneReport {
        self.prune_at(dry_run, OffsetDateTime::now_utc()).await
    }

    /// [`Self::prune`] with the clock injected (every age rule is judged against `now`).
    pub async fn prune_at(&self, dry_run: bool, now: OffsetDateTime) -> PruneReport {
        let mut report = PruneReport {
            dry_run,
            items: Vec::new(),
            total_bytes: 0,
            kept: Vec::new(),
            removed: 0,
            freed_bytes: 0,
            failed: Vec::new(),
        };
        let mut targets: Vec<Target> = Vec::new();
        self.plan_workspaces(&mut report, &mut targets, now).await;
        self.plan_archives(&mut report, &mut targets).await;
        self.plan_xcode_projects(&mut report, &mut targets, now).await;
        report.total_bytes = report.items.iter().map(|i| i.bytes).sum();
        if dry_run {
            return report;
        }
        for (item, target) in report.items.clone().into_iter().zip(targets) {
            match self.remove(&target).await {
                Ok(()) => {
                    report.removed += 1;
                    report.freed_bytes += item.bytes;
                }
                Err(e) => report.failed.push(format!("{}: {e}", item.name)),
            }
        }
        let outcome = if report.failed.is_empty() { "ok" } else { "partial" };
        let _ = self
            .db
            .audit(
                "agent",
                "storage.prune",
                None,
                &format!(
                    "{outcome}: removed {} freed {} bytes",
                    report.removed, report.freed_bytes
                ),
            )
            .await;
        report
    }

    async fn plan_workspaces(&self, report: &mut PruneReport, targets: &mut Vec<Target>, now: OffsetDateTime) {
        let dir = self.workspaces();
        let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
            return;
        };
        let ttl = time::Duration::try_from(self.cfg.failed_workspace_ttl).unwrap_or(time::Duration::days(2));
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(meta) = tokio::fs::symlink_metadata(entry.path()).await else {
                continue;
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                report
                    .kept
                    .push(format!("workspaces/{name}: not a plain directory, left alone"));
                continue;
            }
            let Ok(job_id) = name.parse::<JobId>() else {
                report
                    .kept
                    .push(format!("workspaces/{name}: not a job workspace, left alone"));
                continue;
            };
            let Ok(job) = self.db.get_job(job_id).await else {
                report.kept.push(format!("workspaces/{name}: no such job, left alone"));
                continue;
            };
            if !job.state.is_terminal() {
                continue; // in use or resumable
            }
            let reason = if job.state == JobState::Failed {
                let finished = job
                    .finished_at
                    .as_deref()
                    .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok());
                match finished {
                    Some(f) if now - f >= ttl => format!(
                        "failed job workspace older than {} h",
                        self.cfg.failed_workspace_ttl.as_secs() / 3600
                    ),
                    _ => {
                        report
                            .kept
                            .push(format!("workspaces/{name}: failed recently, kept for inspection"));
                        continue;
                    }
                }
            } else {
                "leftover workspace of a finished job".to_string()
            };
            let path = entry.path();
            let bytes = {
                let p = path.clone();
                tokio::task::spawn_blocking(move || dir_size(&p)).await.unwrap_or(0)
            };
            report.items.push(PruneItem {
                kind: "workspace".into(),
                job_id: Some(job_id),
                name: format!("workspaces/{name}"),
                bytes,
                reason,
            });
            targets.push(Target::Workspace(path));
        }
    }

    async fn plan_archives(&self, report: &mut PruneReport, targets: &mut Vec<Target>) {
        let Ok(rows) = self.db.storage_artifacts().await else {
            return;
        };
        let mut per_project: BTreeMap<String, Vec<StoredArtifact>> = BTreeMap::new();
        for r in rows {
            if r.artifact.kind == "archive" && r.artifact.pruned_at.is_none() && r.job_state.is_terminal() {
                per_project.entry(r.project_id.clone()).or_default().push(r);
            }
        }
        let mut told_no_backup = false;
        for (project, list) in per_project {
            let older = list.len().saturating_sub(self.cfg.keep_archives);
            for r in list.into_iter().take(older) {
                let a = &r.artifact;
                let label = format!("artifacts/{}/{}", a.job_id, a.name);
                let Some(dir) = &self.cfg.backup_dir else {
                    if !told_no_backup {
                        report
                            .kept
                            .push("archives are never pruned without a configured backup (--backup-dir)".into());
                        told_no_backup = true;
                    }
                    continue;
                };
                if a.backup_state != "backed_up" {
                    report.kept.push(format!("{label}: not backed up yet, kept"));
                    continue;
                }
                let Ok(copy) = backup_path(dir, &a.job_id.to_string(), &a.name) else {
                    continue;
                };
                match tokio::fs::metadata(&copy).await {
                    Ok(m) if m.len() == a.size => {}
                    _ => {
                        report
                            .kept
                            .push(format!("{label}: backup copy is missing or has the wrong size, kept"));
                        continue;
                    }
                }
                report.items.push(PruneItem {
                    kind: "archive".into(),
                    job_id: Some(a.job_id),
                    name: label,
                    bytes: a.size,
                    reason: format!(
                        "older than the newest {} archives of `{project}`; backed up",
                        self.cfg.keep_archives
                    ),
                });
                targets.push(Target::Archive(Box::new(r)));
            }
        }
    }

    /// Exported Xcode projects: regenerable, so no backup is needed. Per project the newest
    /// `keep_xcode_projects` stay; the rest go, and so does any older than `xcode_project_ttl`.
    async fn plan_xcode_projects(&self, report: &mut PruneReport, targets: &mut Vec<Target>, now: OffsetDateTime) {
        let Ok(rows) = self.db.storage_artifacts().await else {
            return;
        };
        let mut per_project: BTreeMap<String, Vec<StoredArtifact>> = BTreeMap::new();
        for r in rows {
            if is_regenerable_kind(&r.artifact.kind) && r.artifact.pruned_at.is_none() && r.job_state.is_terminal() {
                per_project.entry(r.project_id.clone()).or_default().push(r);
            }
        }
        let ttl = (!self.cfg.xcode_project_ttl.is_zero())
            .then(|| time::Duration::try_from(self.cfg.xcode_project_ttl).ok())
            .flatten();
        for (project, list) in per_project {
            // `list` is oldest first: the newest N are the tail.
            let older = list.len().saturating_sub(self.cfg.keep_xcode_projects);
            for (i, r) in list.into_iter().enumerate() {
                let a = &r.artifact;
                let expired = ttl.is_some_and(|ttl| {
                    OffsetDateTime::parse(&a.created_at, &Rfc3339)
                        .ok()
                        .is_some_and(|t| now - t > ttl)
                });
                let reason = if i < older {
                    format!(
                        "older than the newest {} exported Xcode projects of `{project}`; regenerable",
                        self.cfg.keep_xcode_projects
                    )
                } else if expired {
                    format!("exported Xcode project past its time limit of `{project}`; regenerable")
                } else {
                    continue;
                };
                report.items.push(PruneItem {
                    kind: "xcode-project".into(),
                    job_id: Some(a.job_id),
                    name: format!("artifacts/{}/{}", a.job_id, a.name),
                    bytes: a.size,
                    reason,
                });
                targets.push(Target::XcodeProject(Box::new(r)));
            }
        }
    }

    async fn remove(&self, target: &Target) -> Result<(), String> {
        match target {
            Target::Workspace(path) => {
                let canonical_parent = tokio::fs::canonicalize(self.workspaces())
                    .await
                    .map_err(|e| e.to_string())?;
                let meta = tokio::fs::symlink_metadata(path).await.map_err(|e| e.to_string())?;
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err("no longer a plain directory".into());
                }
                let canonical = tokio::fs::canonicalize(path).await.map_err(|e| e.to_string())?;
                if canonical.parent() != Some(canonical_parent.as_path()) {
                    return Err("outside the managed workspaces directory".into());
                }
                tokio::fs::remove_dir_all(path).await.map_err(|e| e.to_string())
            }
            Target::XcodeProject(row) => {
                let a = &row.artifact;
                self.remove_local_file(&a.rel_path).await?;
                self.db
                    .mark_artifact_pruned(a.job_id, &a.id)
                    .await
                    .map_err(|e| e.to_string())
            }
            Target::Archive(row) => {
                let a = &row.artifact;
                let dir = self.cfg.backup_dir.as_ref().ok_or("no backup destination")?;
                // Re-verify the backup copy right before the only other copy goes away.
                let copy = backup_path(dir, &a.job_id.to_string(), &a.name)?;
                let (sha, _) = hash_file(&copy)
                    .await
                    .map_err(|e| format!("backup copy unreadable: {e}"))?;
                if sha != a.sha256 {
                    return Err("backup copy does not match the checksum; local copy kept".into());
                }
                self.remove_local_file(&a.rel_path).await?;
                self.db
                    .mark_artifact_pruned(a.job_id, &a.id)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }
}

impl Storage {
    /// Removes the plain file at `rel` under the artifacts root (already gone is fine; a link or directory is not).
    async fn remove_local_file(&self, rel: &str) -> Result<(), String> {
        let local = safe_join(&self.artifacts(), rel)?;
        match tokio::fs::symlink_metadata(&local).await {
            Ok(m) if m.is_file() && !m.file_type().is_symlink() => {
                tokio::fs::remove_file(&local).await.map_err(|e| e.to_string())
            }
            Ok(_) => Err("local copy is not a plain file".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

enum Target {
    XcodeProject(Box<StoredArtifact>),
    Workspace(PathBuf),
    Archive(Box<StoredArtifact>),
}

// ---- helpers ----------------------------------------------------------------------------------

/// `base/rel` for a relative path made only of normal components (no `..`, no absolute parts).
fn safe_join(base: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = Path::new(rel);
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(format!("unsafe path `{}`", rel.display()));
    }
    Ok(base.join(rel))
}

fn backup_path(dir: &Path, job: &str, name: &str) -> Result<PathBuf, String> {
    if name.is_empty() || name.contains(['/', '\\']) || name == ".." || name == "." {
        return Err(format!("unsafe artifact name `{name}`"));
    }
    safe_join(&dir.join("artifacts"), &format!("{job}/{name}"))
}

async fn probe_writable(dir: &Path) -> Result<(), String> {
    tokio::fs::create_dir_all(dir).await.map_err(|e| e.to_string())?;
    let probe = dir.join(".jbb-write-test");
    tokio::fs::write(&probe, b"ok").await.map_err(|e| e.to_string())?;
    tokio::fs::remove_file(&probe).await.map_err(|e| e.to_string())
}

async fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
    use tokio::io::AsyncReadExt;
    let mut f = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; COPY_BUFFER];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

async fn copy_hashing(from: &Path, to: &Path) -> std::io::Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut src = tokio::fs::File::open(from).await?;
    let mut dst = tokio::fs::File::create(to).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; COPY_BUFFER];
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        dst.write_all(&buf[..n]).await?;
    }
    dst.flush().await?;
    dst.sync_all().await?;
    Ok(hex::encode(hasher.finalize()))
}

/// Total size of regular files below `path`; never follows symlinks.
fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(e.path());
            } else if let Ok(m) = e.metadata() {
                total += m.len();
            }
        }
    }
    total
}

#[cfg(test)]
mod tests;
