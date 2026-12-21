#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Snapshot upload, extraction and cleanup through the real HTTP API.

use jbb_client::ApiClient;
use jbb_core::{JobId, JobState, Target};
use jbb_integration_tests::{
    ApiFixture, Harness, MANIFEST_YAML, default_cfg, registry_with_mock, registry_with_snapshot_mock,
};
use jbb_protocol::CreateJobRequest;
use jbb_transfer::{PackOptions, pack_dir};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn request(opts: serde_json::Value) -> CreateJobRequest {
    CreateJobRequest {
        project_id: "native-fixture".into(),
        target: Target::Build,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(opts),
    }
}

async fn setup() -> (Harness, ApiFixture) {
    let h = Harness::start_with(default_cfg(), registry_with_snapshot_mock()).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();
    (h, api)
}

struct Packed {
    _dir: tempfile::TempDir,
    archive: PathBuf,
    sha: String,
    size: u64,
}

fn pack_fixture() -> Packed {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(src.join("Fixture.xcodeproj")).unwrap();
    std::fs::create_dir_all(src.join("Sources")).unwrap();
    std::fs::write(src.join("Fixture.xcodeproj/project.pbxproj"), b"// pbx").unwrap();
    std::fs::write(src.join("Sources/main.swift"), b"print(1)").unwrap();
    let archive = dir.path().join("s.tar.zst");
    let r = pack_dir(&src, &archive, &PackOptions::default()).unwrap();
    Packed {
        _dir: dir,
        archive,
        sha: r.sha256,
        size: r.compressed_bytes,
    }
}

fn evil_archive(dir: &Path) -> (PathBuf, String, u64) {
    let path = dir.join("evil.tar.zst");
    let enc = zstd::stream::write::Encoder::new(std::fs::File::create(&path).unwrap(), 1).unwrap();
    let mut b = tar::Builder::new(enc);
    let mut h = tar::Header::new_gnu();
    let name = b"../escape.txt";
    h.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name);
    h.set_size(1);
    h.set_mode(0o644);
    h.set_entry_type(tar::EntryType::Regular);
    h.set_cksum();
    b.append(&h, &b"x"[..]).unwrap();
    b.into_inner().unwrap().finish().unwrap();
    let (sha, size) = jbb_transfer::sha256_file(&path).unwrap();
    (path, sha, size)
}

async fn new_job(c: &ApiClient, key: &str, opts: serde_json::Value) -> JobId {
    c.create_job(key, &request(opts)).await.unwrap().0.id
}

#[tokio::test]
async fn upload_commit_extract_build_and_cleanup() {
    let (h, api) = setup().await;
    let c = &api.client;
    let p = pack_fixture();
    let id = new_job(c, "snap-1", json!({"lines": 3})).await;

    let view = c.upload_snapshot(id, &p.archive, &p.sha, p.size).await.unwrap();
    assert_eq!((view.sha256.as_str(), view.size), (p.sha.as_str(), p.size));
    assert!(h.root.snapshot_path(id).exists());
    assert!(!h.root.snapshot_part_path(id).exists());

    c.commit_job(id, Some(&p.sha)).await.unwrap();
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Completed, "{:?}", job.error_message);
    assert_eq!(job.snapshot_hash.as_deref(), Some(p.sha.as_str()));

    let messages: Vec<String> = h.events(id).await.into_iter().map(|e| e.message).collect();
    assert!(
        messages.iter().any(|m| m == "snapshot-file: Sources/main.swift"),
        "{messages:?}"
    );
    assert!(messages.iter().any(|m| m == "snapshot-files: 2"));
    // The archive is removed once the job is terminal.
    assert!(!h.root.snapshot_path(id).exists());
    assert!(h.db.get_snapshot(id).await.unwrap().is_none());
}

#[tokio::test]
async fn commit_requires_the_snapshot_and_checks_its_hash() {
    let (_h, api) = setup().await;
    let c = &api.client;
    let p = pack_fixture();
    let id = new_job(c, "snap-2", json!({})).await;
    let err = c.commit_job(id, None).await.unwrap_err();
    assert_eq!(err.api_code(), Some("conflict"), "{err:?}");

    c.upload_snapshot(id, &p.archive, &p.sha, p.size).await.unwrap();
    let wrong = "0".repeat(64);
    let err = c.commit_job(id, Some(&wrong)).await.unwrap_err();
    assert_eq!(err.api_code(), Some("conflict"));
    assert_eq!(c.commit_job(id, None).await.unwrap().state, JobState::Queued);
}

#[tokio::test]
async fn bad_checksum_is_rejected_and_leaves_no_files() {
    let (h, api) = setup().await;
    let c = &api.client;
    let p = pack_fixture();
    let id = new_job(c, "snap-3", json!({})).await;
    let err = c
        .upload_snapshot(id, &p.archive, &"a".repeat(64), p.size)
        .await
        .unwrap_err();
    assert_eq!(err.api_code(), Some("invalid_input"), "{err:?}");
    assert!(!h.root.snapshot_path(id).exists());
    assert!(!h.root.snapshot_part_path(id).exists());
    // The slot is free again and a correct upload works.
    c.upload_snapshot(id, &p.archive, &p.sha, p.size).await.unwrap();
}

#[tokio::test]
async fn size_limit_auth_and_state_are_enforced() {
    let h = Harness::start_with(default_cfg(), registry_with_snapshot_mock()).await;
    let api = ApiFixture::start_with(&h, |s| s.with_max_snapshot_bytes(64)).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();
    let p = pack_fixture();
    assert!(p.size > 64);
    let id = new_job(&api.client, "snap-4", json!({})).await;
    let err = api
        .client
        .upload_snapshot(id, &p.archive, &p.sha, p.size)
        .await
        .unwrap_err();
    assert_eq!(err.api_code(), Some("payload_too_large"), "{err:?}");

    // No token: 401 before anything is read.
    let url = format!("{}/api/v1/jobs/{id}/snapshot", api.url);
    let r = api.raw().put(&url).body("x").send().await.unwrap();
    assert_eq!(r.status(), 401);

    // Not allowed once cancelled.
    let (h2, api2) = setup().await;
    let p2 = pack_fixture();
    let id2 = new_job(&api2.client, "snap-5", json!({})).await;
    api2.client.cancel(id2).await.unwrap();
    let err = api2
        .client
        .upload_snapshot(id2, &p2.archive, &p2.sha, p2.size)
        .await
        .unwrap_err();
    assert_eq!(err.api_code(), Some("invalid_transition"), "{err:?}");
    assert!(!h2.root.snapshot_path(id2).exists());
}

#[tokio::test]
async fn cancelling_before_commit_removes_the_uploaded_snapshot() {
    let (h, api) = setup().await;
    let c = &api.client;
    let p = pack_fixture();
    let id = new_job(c, "snap-6", json!({})).await;
    c.upload_snapshot(id, &p.archive, &p.sha, p.size).await.unwrap();
    assert!(h.root.snapshot_path(id).exists());
    c.cancel(id).await.unwrap();
    assert!(!h.root.snapshot_path(id).exists());
    assert!(h.db.get_snapshot(id).await.unwrap().is_none());
}

#[tokio::test]
async fn interrupted_upload_cleans_up_and_can_be_retried() {
    use tokio::io::AsyncWriteExt;
    let (h, api) = setup().await;
    let c = &api.client;
    let p = pack_fixture();
    let id = new_job(c, "snap-7", json!({})).await;

    // Send headers promising 100000 bytes, deliver 10, then drop the connection.
    let addr = api.url.trim_start_matches("http://").to_string();
    let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let head = format!(
        "PUT /api/v1/jobs/{id}/snapshot HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\nContent-Length: 100000\r\nX-Content-SHA256: {}\r\n\r\n0123456789",
        api.token,
        "b".repeat(64)
    );
    s.write_all(head.as_bytes()).await.unwrap();
    s.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(s);

    let part = h.root.snapshot_part_path(id);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while part.exists() {
        assert!(tokio::time::Instant::now() < deadline, "partial upload was not removed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!h.root.snapshot_path(id).exists());
    assert_eq!(c.job(id).await.unwrap().state, JobState::Created);
    c.upload_snapshot(id, &p.archive, &p.sha, p.size).await.unwrap();
}

#[tokio::test]
async fn hostile_snapshot_fails_the_job_and_writes_nothing_outside() {
    let (h, api) = setup().await;
    let c = &api.client;
    let tmp = tempfile::tempdir().unwrap();
    let (path, sha, size) = evil_archive(tmp.path());
    let id = new_job(c, "snap-8", json!({})).await;
    c.upload_snapshot(id, &path, &sha, size).await.unwrap();
    c.commit_job(id, None).await.unwrap();
    let job = h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert!(job.error_message.unwrap().contains("unsafe archive entry"));
    let ws = h.root.workspaces_dir().join(id.to_string());
    assert!(!ws.join("escape.txt").exists() && !ws.join("src/../escape.txt").exists());
}

#[tokio::test]
async fn snapshot_survives_restart_and_is_reextracted_on_retry() {
    let mut h = Harness::start_with(default_cfg(), registry_with_snapshot_mock()).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();
    let p = pack_fixture();
    let id = new_job(&api.client, "snap-9", json!({"hold_ms": 120_000})).await;
    api.client
        .upload_snapshot(id, &p.archive, &p.sha, p.size)
        .await
        .unwrap();
    api.client.commit_job(id, None).await.unwrap();
    h.wait_state(id, JobState::Building).await;

    h.stop().await;
    let dir = h.dir.clone();
    drop(api);
    drop(h);

    let h2 = Harness::start_in(dir, default_cfg(), registry_with_snapshot_mock()).await;
    h2.wait_state(id, JobState::Interrupted).await;
    assert!(
        h2.root.snapshot_path(id).exists(),
        "interrupted jobs keep their snapshot"
    );
    h2.orch.retry(id).await.unwrap();
    h2.wait_state(id, JobState::Building).await;
    let extracted = h2
        .events(id)
        .await
        .iter()
        .filter(|e| e.message.starts_with("snapshot-files: "))
        .count();
    assert_eq!(extracted, 2, "snapshot extracted for both runs");
    h2.orch.cancel(id).await.unwrap();
    assert_eq!(h2.wait_terminal(id).await.state, JobState::Cancelled);
    assert!(h2.root.snapshot_path(id).exists(), "kept for retry");
}

#[tokio::test]
async fn sweep_removes_partial_and_orphaned_files() {
    let h = Harness::start_with(default_cfg(), registry_with_mock()).await;
    let incoming = h.root.incoming_dir();
    let orphan = incoming.join(format!("{}.tar.zst", JobId::new()));
    let part = incoming.join(format!("{}.tar.zst.part", JobId::new()));
    let keep = incoming.join("notes.txt");
    for f in [&orphan, &part, &keep] {
        std::fs::write(f, b"x").unwrap();
    }
    assert_eq!(h.orch.sweep_incoming().await, 2);
    assert!(!orphan.exists() && !part.exists() && keep.exists());
}

#[tokio::test]
async fn abandoned_uploads_expire_after_the_ttl() {
    let mut cfg = default_cfg();
    cfg.created_ttl = Duration::from_secs(1);
    let h = Harness::start_with(cfg, registry_with_snapshot_mock()).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();
    let c = &api.client;
    let p = pack_fixture();

    let old = new_job(c, "ttl-old", json!({})).await;
    c.upload_snapshot(old, &p.archive, &p.sha, p.size).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let fresh = new_job(c, "ttl-fresh", json!({})).await;
    c.upload_snapshot(fresh, &p.archive, &p.sha, p.size).await.unwrap();

    assert_eq!(h.orch.expire_stale_uploads().await, 1);
    assert_eq!(c.job(old).await.unwrap().state, JobState::Cancelled);
    assert!(!h.root.snapshot_path(old).exists());
    assert!(h.db.get_snapshot(old).await.unwrap().is_none());
    // The recent job and its upload are untouched and can still be committed.
    assert_eq!(c.job(fresh).await.unwrap().state, JobState::Created);
    assert!(h.root.snapshot_path(fresh).exists());
    assert_eq!(c.commit_job(fresh, None).await.unwrap().state, JobState::Queued);
}
