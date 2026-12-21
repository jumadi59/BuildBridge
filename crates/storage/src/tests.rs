#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use jbb_core::Target;
use jbb_database::{NewArtifact, NewJob, NewProject, Transition};

struct Fx {
    _dir: tempfile::TempDir,
    root: PathBuf,
    backup: PathBuf,
    db: Db,
    client: jbb_core::ClientId,
    n: u32,
}

async fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    for d in ["workspaces", "artifacts", "incoming"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    let db = Db::open(&root.join("db/jbb.sqlite3")).await.unwrap();
    let (client, _) = db.create_client("t").await.unwrap();
    db.upsert_project(&NewProject {
        id: "app".into(),
        name: "App".into(),
        framework: "native-ios".into(),
        bundle_id: "com.example.app".into(),
        manifest_json: "{}".into(),
        profile_ref: "local".into(),
    })
    .await
    .unwrap();
    let backup = dir.path().join("backup");
    Fx {
        backup,
        root,
        db,
        client: client.id,
        _dir: dir,
        n: 0,
    }
}

impl Fx {
    fn storage(&self, with_backup: bool, tweak: impl FnOnce(&mut StorageConfig)) -> Storage {
        let mut cfg = StorageConfig {
            backup_dir: with_backup.then(|| self.backup.clone()),
            ..StorageConfig::default()
        };
        tweak(&mut cfg);
        Storage::new(self.db.clone(), &self.root, cfg)
    }

    /// A finished job (`ok` = Completed, else Failed) with its artifacts on disk and in the database.
    async fn job(&mut self, ok: bool, files: &[(&str, &str, &[u8])]) -> JobId {
        self.n += 1;
        let (job, _) = self
            .db
            .create_job(&NewJob {
                build_floor: 0,
                project_id: "app".into(),
                client_id: self.client,
                target: Target::Build,
                platform: jbb_core::Platform::Ios,
                version: "1.0.0".into(),
                build_number: None,
                config_json: "{}".into(),
                snapshot_hash: None,
                idempotency_key: format!("k{}", self.n),
                request_hash: format!("h{}", self.n),
            })
            .await
            .unwrap();
        self.db.commit_job(job.id, None).await.unwrap();
        let path: &[JobState] = if ok {
            &[
                JobState::Preflight,
                JobState::Preparing,
                JobState::Building,
                JobState::Packaging,
                JobState::ArtifactsReady,
                JobState::Completed,
            ]
        } else {
            &[JobState::Preflight, JobState::Failed]
        };
        let mut cur = JobState::Queued;
        for next in path {
            self.db
                .transition(&Transition::new(job.id, cur, *next, "step"))
                .await
                .unwrap();
            cur = *next;
        }
        let dir = self.root.join("artifacts").join(job.id.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        for (kind, name, data) in files {
            std::fs::write(dir.join(name), data).unwrap();
            self.db
                .add_artifact(&NewArtifact {
                    job_id: job.id,
                    kind: (*kind).into(),
                    name: (*name).into(),
                    rel_path: format!("{}/{name}", job.id),
                    sha256: hex::encode(Sha256::digest(data)),
                    size: data.len() as u64,
                })
                .await
                .unwrap();
        }
        job.id
    }

    fn workspace(&self, id: JobId, bytes: usize) -> PathBuf {
        let w = self.root.join("workspaces").join(id.to_string());
        std::fs::create_dir_all(w.join("src")).unwrap();
        std::fs::write(w.join("src/x"), vec![0u8; bytes]).unwrap();
        w
    }
}

#[tokio::test]
async fn backup_copies_verifies_and_is_repeatable() {
    let mut fx = fx().await;
    let id = fx
        .job(true, &[("ipa", "app.ipa", b"ipa-bytes"), ("dsym", "app.dsym", b"sym")])
        .await;
    let s = fx.storage(true, |_| {});
    let r = s.backup().await;
    assert_eq!((r.copied, r.already_backed_up), (2, 0), "{r:?}");
    assert!(r.failed.is_empty() && r.unavailable.is_none());
    assert_eq!(
        std::fs::read(fx.backup.join(format!("artifacts/{id}/app.ipa"))).unwrap(),
        b"ipa-bytes"
    );
    assert!(r.database.is_some() && fx.backup.join("db").join(r.database.unwrap()).is_file());
    let again = s.backup().await;
    assert_eq!((again.copied, again.already_backed_up), (0, 2));
    let st = s.status(Some(1)).await.unwrap();
    assert_eq!((st.artifacts.backed_up, st.artifacts.pending), (2, 0));
    assert_eq!(st.backup_available, Some(true));
    assert_eq!(fx.db.audit_count("storage.backup").await.unwrap(), 2);
}

#[tokio::test]
async fn backup_refuses_a_tampered_source_and_reports_an_unusable_destination() {
    let mut fx = fx().await;
    let id = fx.job(true, &[("ipa", "app.ipa", b"original")]).await;
    std::fs::write(fx.root.join(format!("artifacts/{id}/app.ipa")), b"tampered!").unwrap();
    let s = fx.storage(true, |_| {});
    let r = s.backup().await;
    assert_eq!(r.copied, 0);
    assert!(r.failed.iter().any(|f| f.contains("no longer matches")), "{r:?}");
    assert!(!fx.backup.join(format!("artifacts/{id}/app.ipa")).exists());
    assert_eq!(s.status(None).await.unwrap().artifacts.failed, 1);

    // The destination is a file, not a directory: nothing is attempted.
    let blocked = fx.root.join("blocked");
    std::fs::write(&blocked, b"x").unwrap();
    let s = fx.storage(true, |c| c.backup_dir = Some(blocked.clone()));
    let r = s.backup().await;
    assert!(r.unavailable.is_some(), "{r:?}");
    assert_eq!(s.status(None).await.unwrap().backup_available, Some(false));
    let none = fx.storage(false, |_| {}).backup().await;
    assert!(none.unavailable.unwrap().contains("--backup-dir"));
}

#[tokio::test]
async fn database_snapshots_are_rotated() {
    let fx = fx().await;
    let s = fx.storage(true, |c| c.database_snapshots_kept = 2);
    for _ in 0..4 {
        s.backup().await;
        tokio::time::sleep(Duration::from_millis(1100)).await; // names carry second resolution
    }
    let n = std::fs::read_dir(fx.backup.join("db")).unwrap().count();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn workspaces_are_planned_by_job_state_and_only_removed_when_approved() {
    let mut fx = fx().await;
    let done = fx.job(true, &[]).await;
    let failed = fx.job(false, &[]).await;
    let w_done = fx.workspace(done, 100);
    let w_failed = fx.workspace(failed, 50);
    let orphan = fx.root.join("workspaces/not-a-job");
    std::fs::create_dir_all(&orphan).unwrap();
    let unknown = fx.root.join(format!("workspaces/{}", JobId::new()));
    std::fs::create_dir_all(&unknown).unwrap();

    // Default policy: the fresh failure is kept for inspection, the finished job's leftover goes.
    let s = fx.storage(false, |_| {});
    let plan = s.prune(true).await;
    assert!(plan.dry_run);
    assert_eq!(plan.items.len(), 1, "{plan:?}");
    assert_eq!(plan.items[0].job_id, Some(done));
    assert_eq!(plan.total_bytes, 100);
    assert!(plan.kept.iter().any(|k| k.contains("failed recently")));
    assert!(plan.kept.iter().any(|k| k.contains("not a job workspace")));
    assert!(plan.kept.iter().any(|k| k.contains("no such job")));
    assert!(w_done.exists(), "a dry run deletes nothing");

    let run = s.prune(false).await;
    assert_eq!((run.removed, run.freed_bytes), (1, 100), "{run:?}");
    assert!(!w_done.exists() && w_failed.exists() && orphan.exists() && unknown.exists());
    assert_eq!(fx.db.audit_count("storage.prune").await.unwrap(), 1);

    // With a zero TTL the failed workspace is due, too.
    let eager = fx.storage(false, |c| c.failed_workspace_ttl = Duration::ZERO);
    let run = eager.prune(false).await;
    assert_eq!(run.removed, 1);
    assert!(!w_failed.exists());
}

#[tokio::test]
async fn active_jobs_workspaces_are_never_planned() {
    let mut fx = fx().await;
    let id = fx.job(true, &[]).await;
    // A queued job with a workspace.
    fx.n += 1;
    let (job, _) = fx
        .db
        .create_job(&NewJob {
            build_floor: 0,
            project_id: "app".into(),
            client_id: fx.client,
            target: Target::Build,
            platform: jbb_core::Platform::Ios,
            version: "1.0.0".into(),
            build_number: None,
            config_json: "{}".into(),
            snapshot_hash: None,
            idempotency_key: "live".into(),
            request_hash: "live".into(),
        })
        .await
        .unwrap();
    fx.db.commit_job(job.id, None).await.unwrap();
    let live = fx.workspace(job.id, 10);
    let _ = fx.workspace(id, 1);
    let plan = fx.storage(false, |_| {}).prune(true).await;
    assert_eq!(plan.items.len(), 1);
    assert!(live.exists() && plan.items[0].job_id == Some(id));
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_are_never_followed_or_removed() {
    let mut fx = fx().await;
    let done = fx.job(true, &[]).await;
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("precious"), b"keep").unwrap();
    std::os::unix::fs::symlink(outside.path(), fx.root.join(format!("workspaces/{done}"))).unwrap();
    let plan = fx.storage(false, |_| {}).prune(false).await;
    assert!(plan.items.is_empty() && plan.removed == 0, "{plan:?}");
    assert!(outside.path().join("precious").exists());
    assert!(plan.kept.iter().any(|k| k.contains("not a plain directory")));
}

#[tokio::test]
async fn archives_are_only_pruned_when_backed_up_and_verified() {
    let mut fx = fx().await;
    let mut jobs = Vec::new();
    for i in 0..4 {
        let data = format!("archive-{i}").into_bytes();
        let id = fx
            .job(
                true,
                &[
                    ("archive", "a.xcarchive.tar.zst", &data),
                    ("ipa", "a.ipa", b"ipa"),
                    ("dsym", "a.dsym", b"sym"),
                ],
            )
            .await;
        jobs.push((id, data));
    }
    // Without a backup destination nothing is pruned, ever.
    let no_backup = fx.storage(false, |_| {});
    let plan = no_backup.prune(true).await;
    assert!(plan.items.is_empty());
    assert!(
        plan.kept
            .iter()
            .any(|k| k.contains("never pruned without a configured backup"))
    );

    // With a backup configured but not yet run: kept, reason given.
    let s = fx.storage(true, |_| {});
    let plan = s.prune(true).await;
    assert!(plan.items.is_empty());
    assert_eq!(plan.kept.iter().filter(|k| k.contains("not backed up yet")).count(), 2);

    s.backup().await;
    let plan = s.prune(true).await;
    assert_eq!(plan.items.len(), 2, "keeps the newest 2: {plan:?}");
    assert!(
        plan.items.iter().all(|i| i.kind == "archive"),
        "IPAs and dSYMs are never pruned"
    );
    assert_eq!(plan.items[0].job_id, Some(jobs[0].0));

    // A damaged backup copy blocks the deletion at execution time.
    std::fs::write(
        fx.backup.join(format!("artifacts/{}/a.xcarchive.tar.zst", jobs[0].0)),
        b"archive-?",
    )
    .unwrap();
    let run = s.prune(false).await;
    assert_eq!(run.removed, 1, "{run:?}");
    assert!(
        run.failed.iter().any(|f| f.contains("does not match the checksum")),
        "{run:?}"
    );
    let first = fx.root.join(format!("artifacts/{}/a.xcarchive.tar.zst", jobs[0].0));
    let second = fx.root.join(format!("artifacts/{}/a.xcarchive.tar.zst", jobs[1].0));
    assert!(first.exists(), "the local copy survives a bad backup");
    assert!(!second.exists());
    assert!(fx.root.join(format!("artifacts/{}/a.ipa", jobs[1].0)).exists());
    let st = s.status(None).await.unwrap();
    assert_eq!(st.artifacts.pruned, 1);
    // The pruned archive is not planned again.
    assert!(s.prune(true).await.items.iter().all(|i| i.job_id != Some(jobs[1].0)));
}

#[test]
fn unsafe_paths_are_rejected() {
    assert!(safe_join(Path::new("/a"), "x/y").is_ok());
    for bad in ["../x", "/abs", "x/../../y"] {
        assert!(safe_join(Path::new("/a"), bad).is_err(), "{bad}");
    }
    assert!(backup_path(Path::new("/b"), "job", "..").is_err());
    assert!(backup_path(Path::new("/b"), "job", "a/b").is_err());
    assert!(backup_path(Path::new("/b"), "job", "ok.ipa").is_ok());
}

#[test]
fn only_archives_are_prunable() {
    assert!(is_prunable_kind("archive"));
    for kept in ["ipa", "dsym", "aab", "apk", "mapping", "symbols", "log", "other"] {
        assert!(!is_prunable_kind(kept), "{kept}");
    }
}

#[tokio::test]
async fn android_artifacts_and_their_mapping_are_never_pruned_even_when_backed_up() {
    let mut fx = fx().await;
    let mut ids = Vec::new();
    for i in 0..5 {
        let aab = format!("aab-{i}").into_bytes();
        let id = fx
            .job(
                true,
                &[
                    ("aab", "app.aab", &aab),
                    ("mapping", "app.mapping.txt", b"a -> b:"),
                    ("symbols", "app.symbols.zip", b"sym"),
                    ("apk", "app.apk", b"apk"),
                ],
            )
            .await;
        ids.push(id);
    }
    // keep_archives = 0 would prune every archive; none of these is one.
    let s = fx.storage(true, |c| c.keep_archives = 0);
    s.backup().await;
    let plan = s.prune(true).await;
    assert!(plan.items.is_empty(), "{plan:?}");
    let run = s.prune(false).await;
    assert_eq!(run.removed, 0, "{run:?}");
    for id in ids {
        for name in ["app.aab", "app.mapping.txt", "app.symbols.zip", "app.apk"] {
            assert!(fx.root.join(format!("artifacts/{id}/{name}")).exists(), "{name}");
        }
    }
    assert_eq!(s.status(None).await.unwrap().artifacts.pruned, 0);
}

#[tokio::test]
async fn xcode_projects_are_pruned_without_a_backup_by_count_and_by_age() {
    let mut fx = fx().await;
    let mut ids = Vec::new();
    for i in 0..4 {
        let data = format!("xcode-{i}").into_bytes();
        ids.push(fx.job(true, &[("xcode-project", "x.tar.zst", &data)]).await);
    }
    // A build output of the same project is never touched.
    let ipa = fx.job(true, &[("ipa", "a.ipa", b"ipa")]).await;
    let day = Duration::from_secs(24 * 3600);
    // No backup destination, a 7 day limit, "now" is just after creation: only the count rule applies.
    let s = fx.storage(false, |c| {
        c.keep_xcode_projects = 2;
        c.xcode_project_ttl = 7 * day;
    });
    let now = OffsetDateTime::now_utc();
    let plan = s.prune_at(true, now).await;
    let planned: Vec<_> = plan.items.iter().map(|i| i.job_id.unwrap()).collect();
    assert_eq!(planned, vec![ids[0], ids[1]], "newest 2 stay: {plan:?}");
    assert!(plan.items.iter().all(|i| i.kind == "xcode-project"));
    assert!(
        plan.kept.iter().all(|k| !k.contains("backup")),
        "no backup is asked for: {plan:?}"
    );

    // A dry run removes nothing; a real run removes the files and marks the rows.
    assert!(fx.root.join(format!("artifacts/{}/x.tar.zst", ids[0])).exists());
    let run = s.prune_at(false, now).await;
    assert_eq!((run.removed, run.failed.len()), (2, 0), "{run:?}");
    for gone in &ids[..2] {
        assert!(!fx.root.join(format!("artifacts/{gone}/x.tar.zst")).exists());
    }
    for kept in &ids[2..] {
        assert!(fx.root.join(format!("artifacts/{kept}/x.tar.zst")).exists());
    }
    assert!(fx.root.join(format!("artifacts/{ipa}/a.ipa")).exists());
    let st = s.status(None).await.unwrap();
    assert_eq!(
        (st.artifacts.pruned, st.artifacts.pending),
        (2, 1),
        "only the ipa awaits a backup: {st:?}"
    );
    assert!(
        s.prune_at(true, now).await.items.is_empty(),
        "a pruned one is not planned again"
    );

    // Eight days later the age rule takes the newest ones too (injected clock, no sleeping)...
    let later = now + time::Duration::days(8);
    let plan = s.prune_at(true, later).await;
    assert_eq!(plan.items.len(), 2, "{plan:?}");
    assert!(plan.items.iter().all(|i| i.reason.contains("time limit")), "{plan:?}");
    // ...unless the age rule is off (zero).
    let no_age = fx.storage(false, |c| c.xcode_project_ttl = Duration::ZERO);
    assert!(no_age.prune_at(true, later).await.items.is_empty());
}

#[tokio::test]
async fn backup_never_copies_an_xcode_project() {
    let mut fx = fx().await;
    let id = fx
        .job(true, &[("xcode-project", "x.tar.zst", b"x"), ("ipa", "a.ipa", b"i")])
        .await;
    let s = fx.storage(true, |_| {});
    let r = s.backup().await;
    assert_eq!(r.copied, 1, "{r:?}");
    assert!(!fx.backup.join(format!("artifacts/{id}/x.tar.zst")).exists());
    assert!(fx.backup.join(format!("artifacts/{id}/a.ipa")).exists());
}

#[test]
fn regenerable_kinds_are_prunable_and_only_xcode_projects_are() {
    assert!(is_regenerable_kind("xcode-project") && is_prunable_kind("xcode-project"));
    assert!(!is_regenerable_kind("archive") && !is_regenerable_kind("ipa"));
}
