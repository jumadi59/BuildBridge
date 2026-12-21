#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Offline queue and chains: a queued `export-ios` entry (stage 1 of `jbb build --chain --queue`) is delivered
//! to a worker that advertises `export-ios`, a worker without it refuses it clearly, and the delivery never
//! creates a second job (stage 2 is never started from the queue).

use jbb_adapter_mock::MockAdapter;
use jbb_client::outbox::{ChainRef, Limits, Outbox, Outcome, SnapshotMeta, Status};
use jbb_core::{Framework, Platform, Target};
use jbb_integration_tests::{ApiFixture, Harness, UNITY_MANIFEST_YAML, default_cfg, registry_with_mock_platforms};
use jbb_orchestrator::AdapterRegistry;
use jbb_protocol::CreateJobRequest;
use jbb_transfer::{PackOptions, pack_dir};
use std::sync::Arc;

fn registry(with_exporter: bool) -> AdapterRegistry {
    let mut r = registry_with_mock_platforms(&[Platform::Android]);
    if with_exporter {
        r.register_exporter(Framework::Unity, Platform::Ios, Arc::new(MockAdapter));
    }
    r
}

fn limits() -> Limits {
    Limits {
        disk_headroom_bytes: 0,
        ..Limits::default()
    }
}

struct Queued {
    // Kept alive: the queued snapshot lives under it.
    _config: tempfile::TempDir,
    outbox: Outbox,
    entry: jbb_client::outbox::Entry,
}

fn queue_export(chain_id: &str) -> Queued {
    let config = tempfile::tempdir().unwrap();
    let tree = config.path().join("tree");
    std::fs::create_dir_all(tree.join("Fixture.xcodeproj")).unwrap();
    std::fs::write(tree.join("Fixture.xcodeproj/project.pbxproj"), b"// pbx").unwrap();
    let archive = config.path().join("s.tar.zst");
    let packed = pack_dir(&tree, &archive, &PackOptions::default()).unwrap();
    let meta = SnapshotMeta {
        sha256: packed.sha256.clone(),
        size: packed.compressed_bytes,
        files: packed.files,
    };
    let request = CreateJobRequest {
        project_id: "unity-fixture".into(),
        target: Target::ExportIos,
        version: None,
        build_number: None,
        snapshot_sha256: Some(packed.sha256),
        adapter_options: Some(serde_json::json!({})),
    };
    let outbox = Outbox::new(config.path(), limits());
    let entry = outbox
        .enqueue_for_chain(
            "windows",
            UNITY_MANIFEST_YAML,
            request,
            &format!("chain-{chain_id}-export-1"),
            Some((&archive, meta)),
            Some(ChainRef {
                id: chain_id.into(),
                stage: "export".into(),
            }),
        )
        .unwrap();
    Queued {
        _config: config,
        outbox,
        entry,
    }
}

const CHAIN: &str = "11111111-2222-3333-4444-555555555555";

#[tokio::test]
async fn a_queued_export_is_delivered_to_a_worker_that_exports_and_creates_exactly_one_job() {
    let h = Harness::start_with(default_cfg(), registry(true)).await;
    let api = ApiFixture::start(&h).await;
    let q = queue_export(CHAIN);

    let outcome = q.outbox.deliver(&api.client, &q.entry, false, &mut |_| {}).await;
    let Outcome::Sent { job, replayed } = outcome else {
        panic!("{outcome:?}")
    };
    assert!(!replayed);
    assert_eq!(job.target, Target::ExportIos);
    assert_eq!(job.build_number, None);
    h.wait_terminal(job.id).await;
    // Delivery created the export only: no second (build) job exists on this worker.
    assert_eq!(api.client.jobs(None, None, 100, None).await.unwrap().jobs.len(), 1);
    assert!(q.outbox.list().entries.is_empty());
    // A repeated delivery (watch and flush racing) is a replay of the same job.
    let again = q.outbox.enqueue_for_chain(
        "windows",
        &q.entry.manifest_yaml,
        q.entry.request.clone(),
        &q.entry.idempotency_key,
        None,
        q.entry.chain.clone(),
    );
    let again = again.unwrap();
    let Outcome::Sent { job: replay, replayed } = q.outbox.deliver(&api.client, &again, false, &mut |_| {}).await
    else {
        panic!("second delivery")
    };
    assert!(replayed);
    assert_eq!(replay.id, job.id);
}

#[tokio::test]
async fn a_worker_without_the_exporter_refuses_a_queued_export_clearly_and_creates_nothing() {
    let h = Harness::start_with(default_cfg(), registry(false)).await;
    let api = ApiFixture::start(&h).await;
    let q = queue_export(CHAIN);

    let outcome = q.outbox.deliver(&api.client, &q.entry, false, &mut |_| {}).await;
    let Outcome::Rejected(message) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(message.contains("export-ios"), "{message}");
    assert_eq!(api.client.jobs(None, None, 100, None).await.unwrap().jobs.len(), 0);
    // Kept as Rejected with its chain, so the person can fix the profile and `queue retry`.
    let kept = &q.outbox.list().entries[0];
    assert_eq!(kept.status, Status::Rejected);
    assert_eq!(kept.chain.as_ref().map(|c| c.id.as_str()), Some(CHAIN));
}
