#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Offline queue (M7 / H5) against a real worker over HTTP: delivery happens exactly once, whatever
//! happened before (worker unreachable, restart, a crash after the job was created, two senders).

use jbb_client::ApiClient;
use jbb_client::outbox::{Entry, Limits, Outbox, Outcome, SnapshotMeta, Status, send};
use jbb_core::{BuildNumberSpec, JobState, Target};
use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML, default_cfg, registry_with_snapshot_mock};
use jbb_protocol::CreateJobRequest;
use jbb_transfer::{PackOptions, pack_dir};
use std::path::PathBuf;

struct World {
    h: Harness,
    api: ApiFixture,
    config: tempfile::TempDir,
    _src: tempfile::TempDir,
    archive: PathBuf,
    meta: SnapshotMeta,
}

async fn world() -> World {
    let h = Harness::start_with(default_cfg(), registry_with_snapshot_mock()).await;
    let api = ApiFixture::start(&h).await;
    let src = tempfile::tempdir().unwrap();
    let tree = src.path().join("tree");
    std::fs::create_dir_all(tree.join("Fixture.xcodeproj")).unwrap();
    std::fs::create_dir_all(tree.join("Sources")).unwrap();
    std::fs::write(tree.join("Fixture.xcodeproj/project.pbxproj"), b"// pbx").unwrap();
    std::fs::write(tree.join("Sources/main.swift"), b"print(1)").unwrap();
    let archive = src.path().join("s.tar.zst");
    let packed = pack_dir(&tree, &archive, &PackOptions::default()).unwrap();
    let meta = SnapshotMeta {
        sha256: packed.sha256,
        size: packed.compressed_bytes,
        files: packed.files,
    };
    World {
        h,
        api,
        config: tempfile::tempdir().unwrap(),
        _src: src,
        archive,
        meta,
    }
}

fn limits() -> Limits {
    Limits {
        disk_headroom_bytes: 0,
        ..Limits::default()
    }
}

impl World {
    fn outbox(&self, limits: Limits) -> Outbox {
        Outbox::new(self.config.path(), limits)
    }

    fn request(&self, build_number: Option<u32>) -> CreateJobRequest {
        CreateJobRequest {
            project_id: "native-fixture".into(),
            target: Target::Build,
            version: None,
            build_number: build_number.map(BuildNumberSpec::Fixed),
            snapshot_sha256: Some(self.meta.sha256.clone()),
            adapter_options: Some(serde_json::json!({"lines": 2})),
        }
    }

    /// Queues the fixture build; the packed archive is copied so it can be queued repeatedly.
    fn queue(&self, outbox: &Outbox, key: &str, build_number: Option<u32>) -> Entry {
        let copy = self.config.path().join(format!("{key}.zst"));
        std::fs::copy(&self.archive, &copy).unwrap();
        outbox
            .enqueue(
                "mac-mini",
                MANIFEST_YAML,
                self.request(build_number),
                key,
                Some((&copy, self.meta.clone())),
            )
            .unwrap()
    }

    async fn job_count(&self) -> usize {
        self.api.client.jobs(None, None, 100, None).await.unwrap().jobs.len()
    }
}

fn no_progress() -> impl FnMut(&str) {
    |_| {}
}

#[tokio::test]
async fn a_queued_build_is_delivered_once_and_leaves_the_queue() {
    let w = world().await;
    let outbox = w.outbox(limits());
    let entry = w.queue(&outbox, "q-1", None);
    assert!(outbox.snapshot_path(&entry.id).exists());

    let outcome = outbox.deliver(&w.api.client, &entry, false, &mut no_progress()).await;
    let Outcome::Sent { job, replayed } = outcome else {
        panic!("{outcome:?}")
    };
    assert!(!replayed);
    let done = w.h.wait_terminal(job.id).await;
    assert_eq!(done.state, JobState::Completed, "{:?}", done.error_message);
    // Gone from the queue, snapshot included, and recorded in the log of what was sent.
    assert!(outbox.list().entries.is_empty());
    assert!(!outbox.snapshot_path(&entry.id).exists());
    let log = std::fs::read_to_string(w.config.path().join("outbox/sent.jsonl")).unwrap();
    assert!(log.contains(&job.id.to_string()) && log.contains(&entry.id), "{log}");
    assert_eq!(w.job_count().await, 1);
}

#[tokio::test]
async fn an_unreachable_worker_keeps_the_entry_and_it_survives_a_client_restart() {
    let w = world().await;
    let outbox = w.outbox(limits());
    let entry = w.queue(&outbox, "q-2", None);

    // Nothing listens on port 1: the network is "down".
    let dead = ApiClient::new("http://127.0.0.1:1", &w.api.token).unwrap();
    let outcome = outbox.deliver(&dead, &entry, false, &mut no_progress()).await;
    assert!(matches!(outcome, Outcome::Retry(_)), "{outcome:?}");

    // "Restart": a new Outbox over the same folder sees the same entry, marked as tried once.
    let restarted = w.outbox(limits());
    let listing = restarted.list();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].status, Status::Queued);
    assert_eq!(listing.entries[0].attempts, 1);
    assert!(listing.entries[0].last_error.is_some());
    assert_eq!(w.job_count().await, 0, "nothing reached the worker");

    // The network returns: delivered, exactly one job.
    let outcome = restarted
        .deliver(&w.api.client, &listing.entries[0], false, &mut no_progress())
        .await;
    assert!(matches!(outcome, Outcome::Sent { .. }), "{outcome:?}");
    assert!(restarted.list().entries.is_empty());
    assert_eq!(w.job_count().await, 1);
}

#[tokio::test]
async fn a_crash_after_the_job_was_created_or_committed_never_makes_a_second_job() {
    let w = world().await;
    let outbox = w.outbox(limits());
    let entry = w.queue(&outbox, "q-3", None);
    let snapshot = outbox.snapshot_path(&entry.id);

    // Crash right after `create_job`: the worker has a CREATED job, the client never uploaded.
    w.api.client.register_project(&entry.manifest_yaml).await.unwrap();
    let (created, was_new) = w
        .api
        .client
        .create_job(&entry.idempotency_key, &entry.request)
        .await
        .unwrap();
    assert!(was_new);
    assert_eq!(created.state, JobState::Created);

    // Retrying sends the snapshot to that same job and commits it.
    let (job, replayed) = send(&w.api.client, &entry, Some(&snapshot), &mut no_progress())
        .await
        .unwrap();
    assert_eq!(job.id, created.id);
    assert!(replayed);
    w.h.wait_terminal(job.id).await;

    // Crash right after the commit (the entry was never deleted): sending again changes nothing.
    let (again, replayed) = send(&w.api.client, &entry, Some(&snapshot), &mut no_progress())
        .await
        .unwrap();
    assert_eq!(again.id, created.id);
    assert!(replayed);
    assert_eq!(w.job_count().await, 1);
}

#[tokio::test]
async fn two_senders_at_once_still_make_one_job() {
    let w = world().await;
    let outbox = w.outbox(limits());
    let entry = w.queue(&outbox, "q-4", None);
    let snapshot = outbox.snapshot_path(&entry.id);

    let (mut p1, mut p2) = (no_progress(), no_progress());
    let (a, b) = tokio::join!(
        send(&w.api.client, &entry, Some(&snapshot), &mut p1),
        send(&w.api.client, &entry, Some(&snapshot), &mut p2),
    );
    // One of them may be told the worker is busy with the other's upload; neither may create a second job.
    for r in [&a, &b] {
        if let Err(e) = r {
            assert!(
                e.error.api_code() == Some("conflict")
                    || e.error.is_transport()
                    || e.error.api_code() == Some("invalid_transition"),
                "{e:?}"
            );
        }
    }
    // Whatever happened, a follow-up delivery converges on the single job.
    let (job, _) = send(&w.api.client, &entry, Some(&snapshot), &mut no_progress())
        .await
        .unwrap();
    w.h.wait_terminal(job.id).await;
    assert_eq!(w.job_count().await, 1);
}

#[tokio::test]
async fn a_revoked_token_is_reported_as_such_and_nothing_is_lost() {
    let w = world().await;
    let outbox = w.outbox(limits());
    let entry = w.queue(&outbox, "q-5", None);
    let revoked = ApiClient::new(&w.api.url, "jbb_not_a_valid_token").unwrap();
    let outcome = outbox.deliver(&revoked, &entry, false, &mut no_progress()).await;
    let Outcome::AuthRevoked(message) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(!message.is_empty());
    let listing = outbox.list();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(
        listing.entries[0].status,
        Status::Queued,
        "waiting for a re-pair, not discarded"
    );
    assert!(outbox.snapshot_path(&entry.id).exists());
    assert_eq!(w.job_count().await, 0);
}

#[tokio::test]
async fn a_refused_request_is_marked_rejected_and_can_be_put_back() {
    let w = world().await;
    let outbox = w.outbox(limits());
    // Same fixed build number twice: the second is a clear 409 that a retry will not fix.
    let first = w.queue(&outbox, "q-6a", Some(9));
    let second = w.queue(&outbox, "q-6b", Some(9));
    let sent = outbox.deliver(&w.api.client, &first, false, &mut no_progress()).await;
    assert!(matches!(sent, Outcome::Sent { .. }), "{sent:?}");
    let outcome = outbox.deliver(&w.api.client, &second, false, &mut no_progress()).await;
    assert!(matches!(outcome, Outcome::Rejected(_)), "{outcome:?}");

    let listing = outbox.list();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].status, Status::Rejected);
    assert!(listing.entries[0].last_error.as_deref().unwrap().contains("9"));
    assert_eq!(w.job_count().await, 1);

    assert!(outbox.requeue(&second.id).unwrap());
    assert_eq!(outbox.list().entries[0].status, Status::Queued);
    assert!(outbox.list().entries[0].last_error.is_none());
}

#[tokio::test]
async fn an_expired_entry_is_kept_and_only_sent_when_the_user_says_so() {
    let w = world().await;
    let outbox = w.outbox(Limits {
        ttl_secs: 0,
        ..limits()
    });
    let entry = w.queue(&outbox, "q-7", None);
    assert!(entry.is_expired(jbb_client::outbox::now_secs()));

    let outcome = outbox.deliver(&w.api.client, &entry, false, &mut no_progress()).await;
    assert!(matches!(outcome, Outcome::Expired), "{outcome:?}");
    assert_eq!(outbox.list().entries.len(), 1, "never deleted behind the user's back");
    assert_eq!(w.job_count().await, 0);

    let outcome = outbox.deliver(&w.api.client, &entry, true, &mut no_progress()).await;
    assert!(matches!(outcome, Outcome::Sent { .. }), "{outcome:?}");
    assert!(outbox.list().entries.is_empty());
    assert_eq!(w.job_count().await, 1);
}

#[tokio::test]
async fn an_entry_queued_for_ios_is_not_sent_to_a_worker_that_only_builds_android() {
    use jbb_core::Platform;
    let h = Harness::start_with(
        default_cfg(),
        jbb_integration_tests::registry_with_mock_platforms(&[Platform::Android]),
    )
    .await;
    let api = ApiFixture::start(&h).await;
    let config = tempfile::tempdir().unwrap();
    let outbox = Outbox::new(config.path(), limits());
    let request = CreateJobRequest {
        project_id: "native-fixture".into(),
        target: Target::Build,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(serde_json::json!({})),
    };
    let entry = outbox
        .enqueue("mac-mini", MANIFEST_YAML, request, "plat-1", None)
        .unwrap();
    assert_eq!(entry.platform, Platform::Ios);

    let outcome = outbox.deliver(&api.client, &entry, false, &mut no_progress()).await;
    let Outcome::Rejected(msg) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(msg.contains("[android]"), "{msg}");
    // Nothing was registered or created, and the entry stays queued as rejected.
    assert!(api.client.projects().await.unwrap().is_empty());
    assert!(api.client.jobs(None, None, 10, None).await.unwrap().jobs.is_empty());
    let listed = outbox.list().entries;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].status, Status::Rejected);
}
