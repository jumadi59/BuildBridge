#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Per-project authorization with two paired clients.

use jbb_client::outbox::{Limits, Outbox, Outcome, Status};
use jbb_client::{ApiClient, ClientError};
use jbb_core::{ClientId, JobId, JobState, Target};
use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML};
use jbb_protocol::{CreateJobRequest, ErrorEnvelope, JobView};
use serde_json::json;
use std::time::Duration;

const MINE: &str = "native-fixture";

/// Alice has registered `native-fixture`; Bob is a second paired computer without access to it.
struct World {
    h: Harness,
    api: ApiFixture,
    bob: ApiClient,
    bob_id: ClientId,
    bob_token: String,
}

async fn world() -> World {
    let h = Harness::start().await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();
    let code = h.db.create_pairing_code("bob", 120).await.unwrap().code;
    let (record, bob_token) = h.db.redeem_pairing_code(&code).await.unwrap().unwrap();
    let bob = ApiClient::new(&api.url, &bob_token).unwrap();
    World {
        h,
        api,
        bob,
        bob_id: record.id,
        bob_token,
    }
}

fn manifest(project: &str, profile: &str) -> String {
    MANIFEST_YAML
        .replace("id: native-fixture", &format!("id: {project}"))
        .replace("com.example.fixture", &format!("com.example.{project}"))
        .replace("profileRef: local", &format!("profileRef: {profile}"))
}

fn request(project: &str) -> CreateJobRequest {
    CreateJobRequest {
        project_id: project.into(),
        target: Target::Build,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: Some(json!({})),
    }
}

async fn build(client: &ApiClient, key: &str, project: &str) -> JobView {
    let (job, _) = client.create_job(key, &request(project)).await.unwrap();
    client.commit_job(job.id, None).await.unwrap()
}

/// Asserts a 403 whose message names the client, the project and the command that fixes it.
fn assert_forbidden(err: &ClientError, client: ClientId, project: &str, grant: &str) {
    let ClientError::Api { status, envelope } = err else {
        panic!("{err:?}")
    };
    assert_eq!((*status, envelope.code.as_str()), (403, "forbidden"), "{err}");
    let message = &envelope.message;
    assert!(message.contains(&client.to_string()), "{message}");
    assert!(message.contains(&format!("`{project}`")), "{message}");
    assert!(
        message.ends_with(&format!("jbb-agent access grant {client} {grant}")),
        "{message}"
    );
}

/// Asserts a 403 that says what is taken without revealing the other client's project.
fn assert_held(err: &ClientError, client: ClientId, what: &str) {
    assert!(err.is_forbidden(), "{err}");
    let message = err.to_string();
    assert!(message.contains(what), "{message}");
    assert!(message.contains(&client.to_string()), "{message}");
    assert!(message.contains("jbb-agent access list"), "{message}");
    assert!(!message.contains(MINE), "{message}");
}

async fn project_ids(client: &ApiClient) -> Vec<String> {
    client.projects().await.unwrap().into_iter().map(|p| p.id).collect()
}

#[tokio::test]
async fn a_project_belongs_to_whoever_registered_it_first() {
    let w = world().await;
    let hijack = MANIFEST_YAML.replace("com.example.fixture", "com.example.hijacked");
    let err = w.bob.register_project(&hijack).await.unwrap_err();
    assert_forbidden(&err, w.bob_id, MINE, MINE);
    let kept = w.h.db.get_project(MINE).await.unwrap();
    assert_eq!(kept.bundle_id, "com.example.fixture", "the manifest is not overwritten");
    assert!(project_ids(&w.bob).await.is_empty());
    assert_eq!(project_ids(&w.api.client).await, [MINE]);

    let err = w.bob.create_job("b-1", &request(MINE)).await.unwrap_err();
    assert_forbidden(&err, w.bob_id, MINE, MINE);
    // The member can register again.
    w.api.client.register_project(MANIFEST_YAML).await.unwrap();
}

#[tokio::test]
async fn another_clients_signing_profile_cannot_be_borrowed() {
    let w = world().await;
    let err = w.bob.register_project(&manifest("bobs", "local")).await.unwrap_err();
    assert_held(&err, w.bob_id, "signing profile `local`");
    assert!(w.h.db.get_project("bobs").await.is_err(), "nothing was created");

    // With a profile of his own it works, but he cannot switch that project to Alice's afterwards.
    w.bob.register_project(&manifest("bobs", "bob-key")).await.unwrap();
    let err = w.bob.register_project(&manifest("bobs", "local")).await.unwrap_err();
    assert_held(&err, w.bob_id, "signing profile `local`");
    assert_eq!(w.h.db.get_project("bobs").await.unwrap().profile_ref, "bob-key");
    let err = w
        .api
        .client
        .register_project(&manifest("alices", "bob-key"))
        .await
        .unwrap_err();
    assert!(err.is_forbidden(), "{err}");

    // Once he shares a project that uses the profile, he may use it for his own.
    assert!(w.h.db.grant_access(w.bob_id, MINE).await.unwrap());
    w.bob.register_project(&manifest("bobs", "local")).await.unwrap();
}

#[tokio::test]
async fn another_clients_bundle_id_cannot_be_claimed() {
    let w = world().await;
    let taken = "bundle id `com.example.fixture`";
    let mine = |project: &str, profile: &str| {
        manifest(project, profile).replace(&format!("com.example.{project}"), "com.example.fixture")
    };
    let err = w.bob.register_project(&mine("xx", "whatever")).await.unwrap_err();
    assert_held(&err, w.bob_id, taken);
    assert!(w.h.db.get_project("xx").await.is_err(), "nothing was created");
    // Bundle ids are case-insensitive at Apple.
    let upper = mine("xx", "whatever").replace("com.example.fixture", "com.example.FIXTURE");
    assert!(w.bob.register_project(&upper).await.unwrap_err().is_forbidden());

    // Sharing one project (and so its profile) does not unlock another project's app.
    w.api
        .client
        .register_project(&manifest("second", "local"))
        .await
        .unwrap();
    assert!(w.h.db.grant_access(w.bob_id, MINE).await.unwrap());
    let err = w
        .bob
        .register_project(&manifest("third", "local").replace("com.example.third", "com.example.second"))
        .await
        .unwrap_err();
    assert_held(&err, w.bob_id, "bundle id `com.example.second`");

    // Build numbers already reserved for an app keep it, even after its project moved on.
    let job = build(&w.api.client, "a-1", "second").await;
    w.h.wait_terminal(job.id).await;
    let moved = manifest("second", "local").replace("com.example.second", "com.example.renamed");
    w.api.client.register_project(&moved).await.unwrap();
    let reclaim = manifest("third", "local").replace("com.example.third", "com.example.second");
    assert!(w.bob.register_project(&reclaim).await.unwrap_err().is_forbidden());
    assert!(w.h.db.grant_access(w.bob_id, "second").await.unwrap());
    w.bob.register_project(&reclaim).await.unwrap();
}

#[tokio::test]
async fn every_job_endpoint_is_hidden_from_non_members() {
    let w = world().await;
    let done = build(&w.api.client, "a-1", MINE).await;
    w.h.wait_terminal(done.id).await;
    let artifact = w.api.client.artifacts(done.id).await.unwrap().artifacts.remove(0);
    let (open, _) = w.api.client.create_job("a-2", &request(MINE)).await.unwrap();

    let raw = w.api.raw();
    let missing = JobId::new();
    let endpoints = [
        ("GET", String::new()),
        ("POST", "/commit".into()),
        ("PUT", "/snapshot".into()),
        ("GET", "/events".into()),
        ("GET", "/stream".into()),
        ("POST", "/cancel".into()),
        ("POST", "/retry".into()),
        ("POST", "/resume".into()),
        ("POST", "/release".into()),
        ("GET", "/deployment".into()),
        ("GET", "/artifacts".into()),
        ("GET", format!("/artifacts/{}", artifact.id)),
    ];
    for (method, suffix) in &endpoints {
        // Indistinguishable from a job that does not exist.
        for id in [open.id, done.id, missing] {
            let r = raw
                .request(
                    method.parse().unwrap(),
                    format!("{}/api/v1/jobs/{id}{suffix}", w.api.url),
                )
                .bearer_auth(&w.bob_token)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 404, "{method} {suffix}");
            let envelope: ErrorEnvelope = r.json().await.unwrap();
            assert_eq!(envelope.message, "job not found", "{method} {suffix}");
        }
    }
    assert_eq!(w.h.db.get_job(open.id).await.unwrap().state, JobState::Created);
    assert_eq!(w.h.db.audit_count("job.cancel").await.unwrap(), 0);
    // The member is not affected.
    assert_eq!(w.api.client.job(done.id).await.unwrap().id, done.id);
    w.api.client.events(done.id, 0, 10).await.unwrap();
    w.api.client.cancel(open.id).await.unwrap();
    // Worker-wide endpoints stay open to every paired client.
    w.bob.worker().await.unwrap();
    w.bob.doctor().await.unwrap();
}

#[tokio::test]
async fn job_and_project_lists_only_show_accessible_ones_and_still_page() {
    let w = world().await;
    w.bob.register_project(&manifest("bobs", "bob-key")).await.unwrap();
    let mut bobs = Vec::new();
    for i in 0..5 {
        build(&w.api.client, &format!("a-{i}"), MINE).await;
        bobs.push(build(&w.bob, &format!("b-{i}"), "bobs").await.id);
    }
    build(&w.api.client, "a-last", MINE).await;
    bobs.reverse();

    let (mut seen, mut cursor, mut pages) = (Vec::new(), None::<String>, 0);
    loop {
        let page = w.bob.jobs(None, None, 2, cursor.as_deref()).await.unwrap();
        seen.extend(page.jobs.iter().map(|j| j.id));
        pages += 1;
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen, bobs);
    assert_eq!(pages, 3);
    // Filtering by someone else's project gives nothing.
    assert!(w.bob.jobs(None, Some(MINE), 25, None).await.unwrap().jobs.is_empty());
    assert_eq!(w.api.client.jobs(None, None, 25, None).await.unwrap().jobs.len(), 6);
    assert_eq!(project_ids(&w.bob).await, ["bobs"]);
    assert_eq!(project_ids(&w.api.client).await, [MINE]);
}

#[tokio::test]
async fn grant_and_revoke_take_effect_on_the_next_request() {
    let w = world().await;
    let job = build(&w.api.client, "a-1", MINE).await;
    assert!(w.bob.job(job.id).await.is_err());

    assert!(w.h.db.grant_access(w.bob_id, MINE).await.unwrap());
    assert!(!w.h.db.grant_access(w.bob_id, MINE).await.unwrap(), "already granted");
    assert_eq!(w.bob.job(job.id).await.unwrap().id, job.id);
    assert_eq!(project_ids(&w.bob).await, [MINE]);
    w.bob.register_project(MANIFEST_YAML).await.unwrap();
    build(&w.bob, "b-1", MINE).await;

    assert!(w.h.db.revoke_access(w.bob_id, MINE).await.unwrap());
    assert!(!w.h.db.revoke_access(w.bob_id, MINE).await.unwrap());
    assert_eq!(w.bob.job(job.id).await.unwrap_err().api_code(), Some("not_found"));
    let err = w.bob.create_job("b-2", &request(MINE)).await.unwrap_err();
    assert!(err.is_forbidden(), "{err}");

    // `--all` covers every existing project.
    w.api
        .client
        .register_project(&manifest("second", "local"))
        .await
        .unwrap();
    assert_eq!(w.h.db.grant_all_access(w.bob_id).await.unwrap(), 2);
    assert_eq!(project_ids(&w.bob).await, [MINE, "second"]);
    assert_eq!(w.h.db.audit_count("access.grant").await.unwrap(), 3);
    assert_eq!(w.h.db.audit_count("access.revoke").await.unwrap(), 2);

    // Mistakes are refused rather than recorded.
    assert!(w.h.db.grant_access(w.bob_id, "ghost").await.is_err());
    assert!(w.h.db.grant_access(ClientId::new(), MINE).await.is_err());
    w.h.db.revoke_client(w.bob_id).await.unwrap();
    assert!(w.h.db.grant_all_access(w.bob_id).await.is_err());
}

#[tokio::test]
async fn revoking_access_ends_an_open_log_stream() {
    let w = world().await;
    let mut hold = request(MINE);
    hold.adapter_options = Some(json!({"hold_ms": 120_000}));
    let (job, _) = w.api.client.create_job("a-hold", &hold).await.unwrap();
    w.api.client.commit_job(job.id, None).await.unwrap();
    let client = w.api.client.clone();
    let follower = tokio::spawn(async move {
        client
            .follow_stream(job.id, 0, Duration::from_millis(100), |_| {})
            .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let alice = w.api.client_id;
    assert!(w.h.db.revoke_access(alice, MINE).await.unwrap());
    let ended = tokio::time::timeout(Duration::from_secs(20), follower).await;
    let err = ended.expect("the stream ends").unwrap().unwrap_err();
    assert_eq!(err.api_code(), Some("not_found"), "{err}");
}

#[tokio::test]
async fn a_queued_build_without_access_is_kept_and_sent_after_a_grant() {
    let w = world().await;
    let config = tempfile::tempdir().unwrap();
    let outbox = Outbox::new(
        config.path(),
        Limits {
            disk_headroom_bytes: 0,
            ..Limits::default()
        },
    );
    let entry = outbox
        .enqueue("mac", MANIFEST_YAML, request(MINE), "q-1", None)
        .unwrap();

    let outcome = outbox.deliver(&w.bob, &entry, false, &mut |_| {}).await;
    let Outcome::Forbidden(message) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        message.contains(&format!("jbb-agent access grant {} {MINE}", w.bob_id)),
        "{message}"
    );
    let kept = outbox.list().entries;
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].status, Status::Queued);
    assert!(kept[0].last_error.as_deref().unwrap().contains("access grant"));

    w.h.db.grant_access(w.bob_id, MINE).await.unwrap();
    let outcome = outbox.deliver(&w.bob, &kept[0], false, &mut |_| {}).await;
    assert!(matches!(outcome, Outcome::Sent { .. }), "{outcome:?}");
    assert!(outbox.list().entries.is_empty());
}

const ANDROID_YAML: &str = include_str!("../../../configs/examples/flutter-android.yaml");

fn android_manifest(project: &str, profile: &str) -> String {
    ANDROID_YAML
        .replace("id: my-flutter-app-android", &format!("id: {project}"))
        .replace(
            "com.example.myapp",
            &format!("com.example.{}", project.replace('-', "")),
        )
        .replace("profileRef: example-android", &format!("profileRef: {profile}"))
}

/// A project can only be built with the keystore reference of its own owner: client B can neither register a
/// project that names client A's Android keystore, nor run, nor retry A's project.
#[tokio::test]
async fn another_clients_android_keystore_reference_cannot_be_used() {
    let w = world().await;
    w.api
        .client
        .register_project(&android_manifest("alice-android", "alice-upload-key"))
        .await
        .unwrap();

    // Registering a new project with Alice's keystore reference is refused.
    let err = w
        .bob
        .register_project(&android_manifest("bob-android", "alice-upload-key"))
        .await
        .unwrap_err();
    assert_held(&err, w.bob_id, "signing profile `alice-upload-key`");
    assert!(w.h.db.get_project("bob-android").await.is_err(), "nothing was created");

    // Taking over Alice's project (to change its manifest, e.g. the keystore reference) is refused as well.
    let err = w
        .bob
        .register_project(&android_manifest("alice-android", "bob-own-key"))
        .await
        .unwrap_err();
    assert!(err.is_forbidden(), "{err}");
    assert_eq!(
        w.h.db.get_project("alice-android").await.unwrap().profile_ref,
        "alice-upload-key"
    );

    // And building Alice's project is refused.
    let err = w
        .bob
        .create_job("b-android", &request("alice-android"))
        .await
        .unwrap_err();
    assert!(err.is_forbidden(), "{err}");

    // A keystore reference of his own works.
    w.bob
        .register_project(&android_manifest("bob-android", "bob-own-key"))
        .await
        .unwrap();
}
