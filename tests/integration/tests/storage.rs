#![allow(clippy::unwrap_used, clippy::expect_used)]
use jbb_client::ClientError;
use jbb_core::Target;
use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML};
use jbb_protocol::CreateJobRequest;
use jbb_storage::{Storage, StorageConfig};
use serde_json::json;

fn request() -> CreateJobRequest {
    CreateJobRequest {
        project_id: "native-fixture".into(),
        target: Target::Build,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(json!({"lines": 5, "artifact_bytes": 50_000})),
    }
}

#[tokio::test]
async fn storage_is_unavailable_when_not_enabled() {
    let h = Harness::start().await;
    let api = ApiFixture::start(&h).await;
    let err = api.client.storage_status().await.unwrap_err();
    assert!(matches!(err, ClientError::Api { .. }), "{err:?}");
}

#[tokio::test]
async fn backup_then_pruned_artifact_is_gone() {
    let h = Harness::start().await;
    let backup = tempfile::tempdir().unwrap();
    let storage = Storage::new(
        h.db.clone(),
        h.root.path().to_path_buf(),
        StorageConfig {
            backup_dir: Some(backup.path().to_path_buf()),
            ..StorageConfig::default()
        },
    );
    let api = ApiFixture::start_with(&h, |s| s.with_storage(storage)).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();

    let (job, _) = api.client.create_job("st-1", &request()).await.unwrap();
    api.client.commit_job(job.id, None).await.unwrap();
    h.wait_terminal(job.id).await;

    let status = api.client.storage_status().await.unwrap();
    assert!(status.backup_configured);
    assert_eq!(status.backup_available, Some(true));

    let report = api.client.storage_backup().await.unwrap();
    assert!(report.unavailable.is_none(), "{report:?}");
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(report.copied, 1);
    assert!(report.database.is_some());
    assert!(backup.path().join("artifacts").join(job.id.to_string()).is_dir());

    let again = api.client.storage_backup().await.unwrap();
    assert_eq!(again.copied, 0);
    assert_eq!(again.already_backed_up, 1);

    // A dry run never deletes anything.
    let plan = api.client.storage_prune(true).await.unwrap();
    assert!(plan.dry_run);
    assert_eq!(plan.removed, 0);

    let art = api.client.artifacts(job.id).await.unwrap().artifacts.remove(0);
    assert_eq!(art.backup_state, "backed_up");
    assert!(!art.pruned);

    // Pruned artifacts answer 410 Gone instead of a corrupt/empty stream.
    h.db.mark_artifact_pruned(job.id, &art.id).await.unwrap();
    let dest = tempfile::tempdir().unwrap();
    let err = api
        .client
        .download_artifact(&art, &dest.path().join(&art.name))
        .await
        .unwrap_err();
    match err {
        ClientError::Api { status, .. } => assert_eq!(status, 410),
        other => panic!("unexpected {other:?}"),
    }
    let listed = api.client.artifacts(job.id).await.unwrap().artifacts.remove(0);
    assert!(listed.pruned);
}
