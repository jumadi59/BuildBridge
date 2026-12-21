#![allow(clippy::unwrap_used, clippy::expect_used)]
//! M2 distribution end to end: real orchestrator, real `HttpAsc` + JWT signing,
//! real Transporter runner and the real database, against a deterministic mock
//! of App Store Connect (`jbb-fake-asc`) and a fake Transporter.
//!
//! NOTE: nothing here talks to Apple. These tests prove the workflow logic
//! (reconciliation, NEEDS_ACTION, pending vs failed, key handling, slot
//! independence); they cannot prove that real App Store Connect / Transporter
//! accept the requests.

use jbb_adapter_native_ios::{NativeIosAdapter, SigningAuth};
use jbb_core::{Framework, JobId, JobState, Target};
use jbb_database::{Db, SigningProfile};
use jbb_fake_asc::FakeAsc;
use jbb_integration_tests::{
    ApiFixture, Harness, MANIFEST_YAML, default_cfg, fake_transporter_path, fake_xcodebuild_path,
};
use jbb_orchestrator::{AdapterRegistry, ManagedRoot, Orchestrator};
use jbb_protocol::{CreateJobRequest, RetryStage};
use jbb_signing::SecretStore;
use jbb_testflight::{BackoffPolicy, DeployConfig, HttpAscFactory, TestflightDistributor, TransporterUploader};
use jbb_transfer::{PackOptions, pack_dir};
use jbb_xcode::AuthSpec;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const BUNDLE: &str = "com.example.fixture";
const KEY_ID: &str = "KEYID12345";
const ISSUER: &str = "69a6de80-1234-47e3-e053-5b8c7c11a4d1";
const GROUP_NAME: &str = "Internal Testers";

struct Packed {
    _dir: tempfile::TempDir,
    archive: PathBuf,
    sha: String,
    size: u64,
}

fn fixture(project_team: Option<&str>) -> Packed {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(src.join("Fixture.xcodeproj")).unwrap();
    std::fs::write(
        src.join("Fixture.xcodeproj/project.pbxproj"),
        format!(
            "// fixture\n\t\tPRODUCT_BUNDLE_IDENTIFIER = {BUNDLE};\n\t\tDEVELOPMENT_TEAM = {};\n",
            project_team.map_or("\"\"".to_string(), |t| t.to_string())
        ),
    )
    .unwrap();
    let archive = dir.path().join("s.tar.zst");
    let r = pack_dir(&src, &archive, &PackOptions::default()).unwrap();
    Packed {
        _dir: dir,
        archive,
        sha: r.sha256,
        size: r.compressed_bytes,
    }
}

#[derive(Clone)]
struct Opts {
    transporter_mode: &'static str,
    wait_for_processing: bool,
    group_ref: &'static str,
    processing_timeout: Duration,
    state_file: Option<PathBuf>,
    use_api_key_for_xcode: bool,
    /// Team id the (test) signing auth reports; `None` means the profile has no team.
    auth_team: Option<&'static str>,
    /// `DEVELOPMENT_TEAM` already set in the fixture project file.
    project_team: Option<&'static str>,
    manual_signing: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            transporter_mode: "ok",
            wait_for_processing: true,
            group_ref: "internal",
            processing_timeout: Duration::from_secs(30),
            state_file: None,
            use_api_key_for_xcode: false,
            auth_team: None,
            project_team: None,
            manual_signing: false,
        }
    }
}

/// Test stand-in for the agent's `ProfileSigningAuth`.
struct TestAuth {
    store: SecretStore,
    team: Option<&'static str>,
}

#[async_trait::async_trait]
impl SigningAuth for TestAuth {
    async fn api_key(&self, profile_ref: &str) -> Result<Option<AuthSpec>, String> {
        let path = self.store.key_path(profile_ref).map_err(|e| e.to_string())?;
        Ok(Some(AuthSpec {
            key_path: std::fs::canonicalize(path)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .into_owned(),
            key_id: KEY_ID.into(),
            issuer_id: ISSUER.into(),
        }))
    }

    async fn team_id(&self, _profile_ref: &str) -> Result<Option<String>, String> {
        Ok(self.team.map(str::to_string))
    }
}

struct Tf {
    h: Harness,
    api: ApiFixture,
    fake: FakeAsc,
    dir: Arc<tempfile::TempDir>,
    key_pem: String,
    opts: Opts,
    project: String,
    packed: Packed,
}

fn manifest_yaml(opts: &Opts) -> String {
    let yaml = if opts.manual_signing {
        MANIFEST_YAML.replace("mode: automatic", "mode: manual")
    } else {
        MANIFEST_YAML.to_string()
    };
    yaml.replace(
        "  target: build",
        &format!(
            "  target: testflight\n  betaGroupRef: {}\n  waitForProcessing: {}",
            opts.group_ref, opts.wait_for_processing
        ),
    )
}

async fn boot(dir: Arc<tempfile::TempDir>, fake_url: &str, key_pem: &str, opts: &Opts) -> Harness {
    let mut cfg = default_cfg();
    cfg.tools.insert("xcodebuild".into(), fake_xcodebuild_path());
    cfg.tools.insert("transporter".into(), fake_transporter_path());
    let tools = Arc::new(cfg.tools.clone());
    let mut registry = AdapterRegistry::new();
    let (url, pem, opts) = (fake_url.to_string(), key_pem.to_string(), opts.clone());
    let root_for_auth = dir.path().join("jbb");
    let adapter = if opts.use_api_key_for_xcode {
        NativeIosAdapter::without_os_check().with_signing_auth(Arc::new(TestAuth {
            store: SecretStore::new(&root_for_auth),
            team: opts.auth_team,
        }))
    } else {
        NativeIosAdapter::without_os_check()
    };
    registry.register(Framework::NativeIos, jbb_core::Platform::Ios, Arc::new(adapter));
    Harness::start_in_hooked(
        dir,
        cfg,
        registry,
        async move |orch: &Orchestrator, db: &Db, root: &ManagedRoot| {
            let store = SecretStore::new(root.path());
            store.put_key("local", &pem).unwrap();
            db.upsert_signing_profile(&SigningProfile {
                id: "local".into(),
                team_id: "TEAM123456".into(),
                signing_mode: "automatic".into(),
                keychain_ref: None,
                api_key_id: KEY_ID.into(),
                issuer_id: ISSUER.into(),
                api_key_ref: "local".into(),
                beta_groups: BTreeMap::from([("internal".to_string(), GROUP_NAME.to_string())]),
                created_at: "2026-01-01T00:00:00.000Z".into(),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
            })
            .await
            .unwrap();
            let mut prefix = vec![
                "--asc".to_string(),
                url.clone(),
                "--mode".to_string(),
                opts.transporter_mode.to_string(),
            ];
            if let Some(f) = &opts.state_file {
                prefix.extend(["--state-file".to_string(), f.to_string_lossy().into_owned()]);
            }
            let uploader = TransporterUploader::new(
                tools,
                prefix,
                root.path().join("deploy"),
                Duration::from_secs(30),
                Duration::from_millis(500),
            );
            let cfg = DeployConfig {
                poll: BackoffPolicy {
                    initial: Duration::from_millis(10),
                    max: Duration::from_millis(40),
                    factor: 2,
                    jitter: 0.25,
                },
                processing_timeout: opts.processing_timeout,
                reconcile_attempts: 2,
                max_consecutive_errors: 3,
            };
            orch.set_distributor(Arc::new(TestflightDistributor::new(
                db.clone(),
                store,
                Arc::new(HttpAscFactory { base_url: url }),
                Arc::new(uploader),
                cfg,
            )));
        },
    )
    .await
}

impl Tf {
    async fn start(opts: Opts) -> Self {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let key_pem = key.serialize_pem();
        let fake = FakeAsc::start(key.public_key_raw().to_vec(), KEY_ID, ISSUER)
            .await
            .unwrap();
        fake.with(|s| {
            let app = s.add_app(BUNDLE);
            s.add_group(&app, GROUP_NAME, true, false);
            s.processing_polls = 2;
        });
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let h = boot(Arc::clone(&dir), &fake.url, &key_pem, &opts).await;
        let api = ApiFixture::start(&h).await;
        let project = "native-fixture".to_string();
        let packed = fixture(opts.project_team);
        api.client.register_project(&manifest_yaml(&opts)).await.unwrap();
        Self {
            h,
            api,
            fake,
            dir,
            key_pem,
            opts,
            project,
            packed,
        }
    }

    /// Stops the agent core (graceful) and starts a new one on the same data.
    async fn restart(&mut self) {
        self.h.stop().await;
        self.api.stop_server();
        self.h = boot(Arc::clone(&self.dir), &self.fake.url, &self.key_pem, &self.opts).await;
        self.api = ApiFixture::start(&self.h).await;
    }

    async fn try_create(
        &self,
        key: &str,
        build_number: Option<jbb_core::BuildNumberSpec>,
    ) -> Result<JobId, jbb_client::ClientError> {
        let (job, _) = self
            .api
            .client
            .create_job(
                key,
                &CreateJobRequest {
                    project_id: self.project.clone(),
                    target: Target::Testflight,
                    version: None,
                    build_number,
                    snapshot_sha256: None,
                    adapter_options: None,
                },
            )
            .await?;
        Ok(job.id)
    }

    async fn submit(&self, key: &str) -> JobId {
        let id = self.try_create(key, None).await.unwrap();
        let p = &self.packed;
        self.api
            .client
            .upload_snapshot(id, &p.archive, &p.sha, p.size)
            .await
            .unwrap();
        self.api.client.commit_job(id, None).await.unwrap();
        id
    }

    async fn dump(&self, id: JobId) -> String {
        // Log lines are flushed when the deployment task ends, after the final state change.
        self.settled(id).await;
        self.h
            .events(id)
            .await
            .iter()
            .map(|e| e.message.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Waits for `state`; fails fast with the log if the job ended elsewhere.
    async fn reach(&self, id: JobId, state: JobState) -> jbb_database::JobRecord {
        let job = self
            .h
            .wait_for(id, &format!("state {state}"), |j| {
                j.state == state || j.state.is_terminal()
            })
            .await;
        assert_eq!(
            job.state,
            state,
            "{:?} {:?}\n{}",
            job.error_code,
            job.error_message,
            self.dump(id).await
        );
        job
    }

    /// Waits until the job has no running deployment task (settled).
    async fn settled(&self, id: JobId) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while self.h.orch.is_deploying(id) {
            assert!(tokio::time::Instant::now() < deadline, "deployment task never finished");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn pilot_build_is_uploaded_processed_and_attached_to_the_internal_group() {
    let tf = Tf::start(Opts::default()).await;
    let id = tf.submit("t-1").await;
    let job = tf.reach(id, JobState::TestflightReady).await;
    tf.settled(id).await; // the deployment row is written after the job state
    assert_eq!(job.build_number, Some(1));
    assert!(job.finished_at.is_some());

    let d = tf.api.client.deployment(id).await.unwrap();
    assert_eq!(d.state, "testflight_ready");
    assert_eq!(d.group_ref.as_deref(), Some("internal"));
    assert!(d.apple_app_id.is_some() && d.apple_build_id.is_some(), "{d:?}");

    tf.fake.with(|s| {
        assert_eq!(
            s.uploads,
            vec![(BUNDLE.to_string(), "1.0.0".to_string(), "1".to_string())]
        );
        assert_eq!(s.bad_tokens, 0, "every request carried a valid ES256 token");
        assert_eq!(s.builds.len(), 1);
        assert!(!s.builds[0].group_ids.is_empty(), "build attached to the group");
        let posts: Vec<_> = s.requests.iter().filter(|r| r.starts_with("POST")).collect();
        assert_eq!(posts.len(), 1, "only the group attach writes to Apple: {posts:?}");
        assert!(posts[0].contains("/relationships/builds"));
    });

    // Secrets hygiene: no key or token in the log, scratch key directory gone.
    let log = tf.dump(id).await;
    assert!(!log.contains("PRIVATE KEY") && !log.contains("eyJ"), "{log}");
    assert!(!tf.h.root.path().join("deploy").join(id.to_string()).exists());
}

#[tokio::test]
async fn deployment_runs_outside_the_compile_slot() {
    let tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| s.processing_polls = 1_000_000); // Apple "never" finishes
    let first = tf.submit("t-slot-1").await;
    tf.reach(first, JobState::AppleProcessing).await;

    // A plain build job must run to completion while the first waits on Apple.
    let (job, _) = tf
        .api
        .client
        .create_job(
            "t-slot-2",
            &CreateJobRequest {
                project_id: tf.project.clone(),
                target: Target::Build,
                version: None,
                build_number: None,
                snapshot_sha256: None,
                adapter_options: None,
            },
        )
        .await
        .unwrap();
    let p = &tf.packed;
    tf.api
        .client
        .upload_snapshot(job.id, &p.archive, &p.sha, p.size)
        .await
        .unwrap();
    tf.api.client.commit_job(job.id, None).await.unwrap();
    let second = tf.h.wait_terminal(job.id).await;
    assert_eq!(second.state, JobState::Completed, "{:?}", second.error_message);
    assert_eq!(tf.h.db.get_job(first).await.unwrap().state, JobState::AppleProcessing);

    // Let Apple finish; the first job completes too.
    tf.fake.with(|s| s.builds.iter_mut().for_each(|b| b.polls_left = 1));
    tf.reach(first, JobState::TestflightReady).await;
}

#[tokio::test]
async fn build_numbers_continue_after_what_apple_already_has() {
    let tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| {
        let app = s.apps[0].0.clone();
        s.add_build(&app, "0.9.0", "7", Some(false));
    });
    let a = tf.try_create("t-n-1", None).await.unwrap();
    let b = tf.try_create("t-n-2", None).await.unwrap();
    assert_eq!(
        tf.h.db.get_job(a).await.unwrap().build_number,
        Some(8),
        "Apple's max (7) + 1"
    );
    assert_eq!(
        tf.h.db.get_job(b).await.unwrap().build_number,
        Some(9),
        "local reservation wins over a stale Apple view"
    );

    // A fixed number Apple already has is refused up front; a free one is accepted.
    tf.fake.with(|s| {
        let app = s.apps[0].0.clone();
        s.add_build(&app, "1.0.0", "20", Some(false));
    });
    let err = tf
        .try_create("t-n-3", Some(jbb_core::BuildNumberSpec::Fixed(20)))
        .await
        .unwrap_err();
    assert_eq!(err.api_code(), Some("build_number_taken"), "{err}");
    assert!(
        tf.try_create("t-n-4", Some(jbb_core::BuildNumberSpec::Fixed(21)))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn no_build_number_is_guessed_when_apple_cannot_be_asked() {
    let tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| s.fail_next = 1);
    let err = tf.try_create("t-u-1", None).await.unwrap_err();
    assert_eq!(err.api_code(), Some("apple_unavailable"), "{err}");
    assert!(
        tf.h.db
            .list_jobs(&jbb_database::JobFilter {
                state: None,
                project_id: None,
                visible_to: None,
                before_rowid: None,
                limit: 10
            })
            .await
            .unwrap()
            .is_empty(),
        "no job or reservation was created"
    );

    // A revoked key is a configuration problem, not a transient outage.
    tf.fake.with(|s| s.revoked = true);
    let err = tf.try_create("t-u-2", None).await.unwrap_err();
    assert_eq!(err.api_code(), Some("apple_rejected"), "{err}");
}

#[tokio::test]
async fn unknown_profile_or_group_is_refused_before_a_job_exists() {
    let tf = Tf::start(Opts {
        group_ref: "everyone",
        ..Opts::default()
    })
    .await;
    let err = tf.try_create("t-g-1", None).await.unwrap_err();
    assert_eq!(err.api_code(), Some("preflight_failed"), "{err}");
    assert!(err.to_string().contains("everyone"), "{err}");
}

#[tokio::test]
async fn missing_export_compliance_parks_in_needs_action_and_is_never_answered() {
    let tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| s.new_build_compliance = None);
    let id = tf.submit("t-c-1").await;
    let job = tf.reach(id, JobState::NeedsAction).await;
    assert_eq!(job.error_code.as_deref(), Some("needs_action"));
    tf.settled(id).await;
    tf.fake.with(|s| {
        assert!(
            s.requests.iter().all(|r| r.starts_with("GET")),
            "agent wrote nothing to Apple: {:?}",
            s.requests
        );
        assert!(s.builds[0].group_ids.is_empty());
    });

    // The operator answers the question in App Store Connect, then resumes.
    tf.fake.with(|s| s.builds[0].uses_non_exempt_encryption = Some(false));
    tf.api.client.resume(id, false).await.unwrap();
    let job = tf.reach(id, JobState::TestflightReady).await;
    assert_eq!(job.error_code, None, "the stale error was cleared");
    tf.fake.with(|s| assert_eq!(s.uploads.len(), 1, "no second upload"));
}

#[tokio::test]
async fn needs_action_jobs_can_be_cancelled() {
    let tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| s.new_build_compliance = None);
    let id = tf.submit("t-c-2").await;
    tf.reach(id, JobState::NeedsAction).await;
    tf.settled(id).await;
    let job = tf.api.client.cancel(id).await.unwrap();
    assert_eq!(job.state, JobState::Cancelled);
}

#[tokio::test]
async fn apple_rejecting_the_build_fails_the_job_with_apple_rejected() {
    let tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| s.final_state = "INVALID".into());
    let id = tf.submit("t-r-1").await;
    let job = tf.h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("apple_rejected"));
    tf.fake.with(|s| assert!(s.builds[0].group_ids.is_empty()));
}

#[tokio::test]
async fn processing_timeout_keeps_the_job_pending_and_it_can_be_resumed() {
    let tf = Tf::start(Opts {
        processing_timeout: Duration::from_millis(300),
        ..Opts::default()
    })
    .await;
    tf.fake.with(|s| s.processing_polls = 1_000_000);
    let id = tf.submit("t-p-1").await;
    tf.settled_after_start(id).await;
    let job = tf.h.db.get_job(id).await.unwrap();
    assert_eq!(
        job.state,
        JobState::AppleProcessing,
        "pending, not failed: {:?}",
        job.error_message
    );
    assert!(!job.state.is_terminal());
    let d = tf.api.client.deployment(id).await.unwrap();
    assert!(d.last_checked_at.is_some());

    tf.fake.with(|s| s.builds.iter_mut().for_each(|b| b.polls_left = 1));
    tf.api.client.resume(id, false).await.unwrap();
    tf.reach(id, JobState::TestflightReady).await;
    tf.fake.with(|s| assert_eq!(s.uploads.len(), 1));
}

impl Tf {
    /// Waits for the job to enter AppleProcessing and for its task to finish.
    async fn settled_after_start(&self, id: JobId) {
        self.h
            .wait_for(id, "APPLE_PROCESSING", |j| {
                j.state == JobState::AppleProcessing || j.state.is_terminal()
            })
            .await;
        // The task needs a moment to register; then wait until it parks.
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.settled(id).await;
    }
}

#[tokio::test]
async fn transient_apple_errors_are_retried_without_failing_the_job() {
    let tf = Tf::start(Opts::default()).await;
    let id = tf.try_create("t-e-1", None).await.unwrap();
    tf.fake.with(|s| s.fail_next = 2); // after create: hits the upload pre-checks
    let p = &tf.packed;
    tf.api
        .client
        .upload_snapshot(id, &p.archive, &p.sha, p.size)
        .await
        .unwrap();
    tf.api.client.commit_job(id, None).await.unwrap();
    tf.reach(id, JobState::TestflightReady).await;
    tf.fake.with(|s| assert_eq!(s.uploads.len(), 1));
}

#[tokio::test]
async fn upload_that_reached_apple_but_reported_failure_is_reconciled_not_repeated() {
    let tf = Tf::start(Opts {
        transporter_mode: "drop",
        ..Opts::default()
    })
    .await;
    let id = tf.submit("t-d-1").await;
    tf.reach(id, JobState::TestflightReady).await;
    tf.fake.with(|s| assert_eq!(s.uploads.len(), 1, "exactly one upload"));
    let log = tf.dump(id).await;
    assert!(log.contains("unclear"), "{log}");
}

#[tokio::test]
async fn lost_upload_waits_for_an_explicit_reupload() {
    let state = tempfile::tempdir().unwrap();
    let marker = state.path().join("seen");
    let tf = Tf::start(Opts {
        transporter_mode: "lost-once",
        state_file: Some(marker),
        ..Opts::default()
    })
    .await;
    let id = tf.submit("t-l-1").await;
    let job = tf.reach(id, JobState::UploadUncertain).await;
    assert_eq!(job.error_code.as_deref(), Some("upload_failed"));
    tf.settled(id).await;

    // A plain resume reconciles, finds nothing and does NOT upload again.
    tf.api.client.resume(id, false).await.unwrap();
    tf.settled_uncertain(id).await;
    assert_eq!(tf.h.db.get_job(id).await.unwrap().state, JobState::UploadUncertain);
    tf.fake
        .with(|s| assert!(s.uploads.is_empty(), "nothing was uploaded: {:?}", s.uploads));

    // The operator confirms: send it again.
    tf.api.client.resume(id, true).await.unwrap();
    tf.reach(id, JobState::TestflightReady).await;
    tf.fake.with(|s| assert_eq!(s.uploads.len(), 1));
    assert_eq!(tf.api.client.deployment(id).await.unwrap().attempt, 2);
}

impl Tf {
    async fn settled_uncertain(&self, id: JobId) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.settled(id).await;
    }
}

#[tokio::test]
async fn a_build_apple_already_has_is_not_uploaded_again() {
    let tf = Tf::start(Opts::default()).await;
    let id = tf.try_create("t-x-1", None).await.unwrap();
    assert_eq!(tf.h.db.get_job(id).await.unwrap().build_number, Some(1));
    // Meanwhile (e.g. an earlier uploaded attempt) Apple received build 1.
    tf.fake.with(|s| {
        let app = s.apps[0].0.clone();
        s.add_build(&app, "1.0.0", "1", Some(false));
    });
    let p = &tf.packed;
    tf.api
        .client
        .upload_snapshot(id, &p.archive, &p.sha, p.size)
        .await
        .unwrap();
    tf.api.client.commit_job(id, None).await.unwrap();
    tf.reach(id, JobState::TestflightReady).await;
    tf.fake.with(|s| assert!(s.uploads.is_empty(), "no upload happened"));
    assert!(tf.dump(id).await.contains("skipping the upload"));
}

#[tokio::test]
async fn external_groups_are_refused() {
    let tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| s.groups[0].internal = false);
    let id = tf.submit("t-ext-1").await;
    let job = tf.h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("apple_rejected"));
    assert!(job.error_message.unwrap().contains("external"));
}

#[tokio::test]
async fn a_missing_group_parks_the_job_and_resume_distributes_without_uploading_again() {
    let tf = Tf::start(Opts::default()).await;
    let removed = tf.fake.with(|s| s.groups.remove(0));
    let id = tf.submit("t-nogrp-1").await;
    let job = tf.reach(id, JobState::NeedsAction).await;
    assert_eq!(job.error_code.as_deref(), Some("needs_action"));
    assert!(job.error_message.unwrap().contains("does not exist"));
    tf.settled(id).await;
    tf.fake.with(|s| {
        assert_eq!(s.uploads.len(), 1);
        assert!(s.builds[0].group_ids.is_empty());
    });

    // The operator creates the group in App Store Connect, then resumes.
    tf.fake.with(|s| s.groups.push(removed));
    tf.api.client.resume(id, false).await.unwrap();
    let job = tf.reach(id, JobState::TestflightReady).await;
    assert_eq!(job.error_code, None);
    tf.fake.with(|s| {
        assert_eq!(s.uploads.len(), 1, "no second upload");
        assert!(!s.builds[0].group_ids.is_empty(), "build attached after resume");
    });
}

#[tokio::test]
async fn groups_with_access_to_all_builds_need_no_attach() {
    let tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| s.groups[0].all_builds = true);
    let id = tf.submit("t-all-1").await;
    tf.reach(id, JobState::TestflightReady).await;
    tf.fake
        .with(|s| assert!(s.requests.iter().all(|r| r.starts_with("GET")), "{:?}", s.requests));
}

#[tokio::test]
async fn wait_for_processing_false_completes_right_after_the_upload() {
    let tf = Tf::start(Opts {
        wait_for_processing: false,
        ..Opts::default()
    })
    .await;
    tf.fake.with(|s| s.processing_polls = 1_000_000);
    let id = tf.submit("t-w-1").await;
    let job = tf.h.wait_terminal(id).await;
    assert_eq!(job.state, JobState::Completed, "{:?}", job.error_message);
    tf.fake.with(|s| assert_eq!(s.uploads.len(), 1));
}

#[tokio::test]
async fn deployment_resumes_by_itself_after_an_agent_restart() {
    let mut tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| s.processing_polls = 1_000_000);
    let id = tf.submit("t-rs-1").await;
    tf.reach(id, JobState::AppleProcessing).await;

    tf.restart().await; // graceful stop; the job stays APPLE_PROCESSING
    assert_eq!(tf.h.db.get_job(id).await.unwrap().state, JobState::AppleProcessing);
    tf.fake.with(|s| s.builds.iter_mut().for_each(|b| b.polls_left = 1));
    tf.reach(id, JobState::TestflightReady).await;
    tf.fake.with(|s| assert_eq!(s.uploads.len(), 1, "never uploaded twice"));
}

#[tokio::test]
async fn upload_interrupted_by_a_restart_is_reconciled_never_blindly_repeated() {
    let mut tf = Tf::start(Opts {
        transporter_mode: "hang",
        ..Opts::default()
    })
    .await;
    let id = tf.submit("t-hang-1").await;
    tf.reach(id, JobState::Uploading).await;
    tokio::time::sleep(Duration::from_millis(300)).await; // transporter is running

    tf.restart().await; // kills the hung Transporter; recovery marks the job uncertain
    let job = tf.reach(id, JobState::UploadUncertain).await;
    assert!(job.error_code.is_some() || job.state == JobState::UploadUncertain);
    tf.settled_uncertain(id).await;
    tf.fake
        .with(|s| assert!(s.uploads.is_empty(), "no upload reached Apple, none was repeated"));
}

#[tokio::test]
async fn resume_is_rejected_for_jobs_that_are_not_waiting() {
    let tf = Tf::start(Opts::default()).await;
    let id = tf.submit("t-ok-1").await;
    tf.reach(id, JobState::TestflightReady).await;
    let err = tf.api.client.resume(id, false).await.unwrap_err();
    assert_eq!(err.api_code(), Some("invalid_transition"), "{err}");
}

#[tokio::test]
async fn automatic_signing_passes_the_api_key_to_xcodebuild_without_logging_it() {
    let tf = Tf::start(Opts {
        use_api_key_for_xcode: true,
        ..Opts::default()
    })
    .await;
    let id = tf.submit("t-auth-1").await;
    tf.reach(id, JobState::TestflightReady).await;
    let log = tf.dump(id).await;
    assert!(log.contains(&format!("authenticating with API key {KEY_ID}")), "{log}");
    assert!(!log.contains("PRIVATE KEY"), "{log}");
}

#[tokio::test]
async fn worker_reports_distribution_and_doctor_checks_the_profile() {
    let tf = Tf::start(Opts::default()).await;
    assert!(tf.api.client.worker().await.unwrap().distribution);
    let report = tf.api.client.doctor().await.unwrap();
    let names: Vec<&str> = report.checks.iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"signing profile local"), "{names:?}");
    assert!(names.contains(&"App Store Connect (local)"), "{names:?}");
    let asc = report
        .checks
        .iter()
        .find(|c| c.name == "App Store Connect (local)")
        .unwrap();
    assert_eq!(asc.status, jbb_protocol::CheckStatus::Pass, "{asc:?}");
}

// ---- Release: send a processed build to App Store review (M6+ addition) ----

fn write_requests(fake: &FakeAsc) -> Vec<String> {
    fake.with(|s| s.requests.iter().filter(|r| !r.starts_with("GET")).cloned().collect())
}

#[tokio::test]
async fn release_without_confirm_checks_everything_and_changes_nothing_at_apple() {
    let tf = Tf::start(Opts::default()).await;
    let id = tf.submit("t-rel-1").await;
    tf.reach(id, JobState::TestflightReady).await;
    let writes_before = write_requests(&tf.fake).len();
    tf.fake.with(|s| {
        let app = s.apps[0].0.clone();
        s.add_version(&app, "1.0.0");
    });

    let r = tf.api.client.release(id, Some("Fixes".into()), false).await.unwrap();
    assert!(!r.submitted && r.submission_id.is_none());
    assert_eq!(r.version_state, "PREPARE_FOR_SUBMISSION");
    assert!(r.steps.iter().any(|s| s.contains("submit")), "{:?}", r.steps);
    assert!(r.steps.iter().any(|s| s.contains("MANUAL")), "{:?}", r.steps);

    assert_eq!(write_requests(&tf.fake).len(), writes_before, "dry run wrote nothing");
    tf.fake.with(|s| {
        assert!(s.submissions.is_empty());
        assert_eq!(s.versions[0].state, "PREPARE_FOR_SUBMISSION");
        assert_eq!(s.versions[0].release_type, "AFTER_APPROVAL");
    });
    assert_eq!(tf.h.db.audit_count("job.release").await.unwrap(), 0);
}

#[tokio::test]
async fn confirmed_release_selects_the_build_forces_manual_release_and_submits_once() {
    let tf = Tf::start(Opts::default()).await;
    let id = tf.submit("t-rel-2").await;
    tf.reach(id, JobState::TestflightReady).await;
    let build_id = tf.fake.with(|s| s.builds[0].id.clone());
    tf.fake.with(|s| {
        let app = s.apps[0].0.clone();
        s.add_version(&app, "1.0.0");
    });

    let r = tf.api.client.release(id, Some("Bug fixes".into()), true).await.unwrap();
    assert!(r.submitted, "{r:?}");
    assert!(r.submission_id.is_some());
    tf.fake.with(|s| {
        let v = &s.versions[0];
        assert_eq!(v.state, "WAITING_FOR_REVIEW");
        assert_eq!(v.release_type, "MANUAL", "an approved version waits for the operator");
        assert_eq!(v.build_id.as_deref(), Some(build_id.as_str()));
        assert_eq!(v.localizations[0].1, "Bug fixes");
        assert_eq!(s.submissions.len(), 1);
        assert_eq!(s.bad_tokens, 0);
    });
    assert_eq!(tf.h.db.audit_count("job.release").await.unwrap(), 1);

    // A repeat is refused by the pre-checks; nothing is submitted twice.
    let err = tf.api.client.release(id, None, true).await.unwrap_err();
    assert_eq!(err.api_code(), Some("apple_rejected"), "{err}");
    tf.fake.with(|s| assert_eq!(s.submissions.len(), 1));
}

#[tokio::test]
async fn release_is_refused_before_any_write_when_the_app_store_version_is_missing() {
    let tf = Tf::start(Opts::default()).await;
    let id = tf.submit("t-rel-3").await;
    tf.reach(id, JobState::TestflightReady).await;
    let writes_before = write_requests(&tf.fake).len();

    let err = tf.api.client.release(id, None, true).await.unwrap_err();
    assert_eq!(err.api_code(), Some("apple_rejected"), "{err}");
    assert!(err.to_string().contains("no iOS version"), "{err}");
    assert_eq!(write_requests(&tf.fake).len(), writes_before);
    tf.fake.with(|s| assert!(s.submissions.is_empty()));
}

#[tokio::test]
async fn release_is_refused_while_another_submission_is_open() {
    let tf = Tf::start(Opts::default()).await;
    let id = tf.submit("t-rel-4").await;
    tf.reach(id, JobState::TestflightReady).await;
    tf.fake.with(|s| {
        let app = s.apps[0].0.clone();
        s.add_version(&app, "1.0.0");
        s.submissions.push(jbb_fake_asc::FakeSubmission {
            id: "sub-other".into(),
            app_id: app,
            state: "WAITING_FOR_REVIEW".into(),
            version_ids: vec![],
        });
    });
    let err = tf.api.client.release(id, None, true).await.unwrap_err();
    assert_eq!(err.api_code(), Some("apple_rejected"), "{err}");
    assert!(err.to_string().contains("open review submission"), "{err}");
    tf.fake
        .with(|s| assert_eq!(s.versions[0].state, "PREPARE_FOR_SUBMISSION"));
}

#[tokio::test]
async fn release_needs_a_finished_testflight_job() {
    let tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| s.new_build_compliance = None);
    let id = tf.submit("t-rel-5").await;
    tf.reach(id, JobState::NeedsAction).await;
    tf.settled(id).await;
    let err = tf.api.client.release(id, None, true).await.unwrap_err();
    assert_eq!(err.api_code(), Some("invalid_transition"), "{err}");
    tf.fake.with(|s| assert!(s.submissions.is_empty()));
}

#[tokio::test]
async fn release_refuses_a_build_without_an_export_compliance_answer() {
    let tf = Tf::start(Opts::default()).await;
    let id = tf.submit("t-rel-6").await;
    tf.reach(id, JobState::TestflightReady).await;
    tf.fake.with(|s| {
        let app = s.apps[0].0.clone();
        s.add_version(&app, "1.0.0");
        s.builds[0].uses_non_exempt_encryption = None;
    });
    let err = tf.api.client.release(id, None, true).await.unwrap_err();
    assert_eq!(err.api_code(), Some("apple_rejected"), "{err}");
    assert!(err.to_string().contains("export-compliance"), "{err}");
    tf.fake.with(|s| assert!(s.submissions.is_empty()));
}

/// A TestFlight job that failed before anything reached Apple, with its IPA stored.
async fn failed_before_upload(tf: &Tf, key: &str) -> JobId {
    let id = tf.try_create(key, None).await.unwrap();
    tf.fake.with(|s| s.revoked = true);
    let p = &tf.packed;
    tf.api
        .client
        .upload_snapshot(id, &p.archive, &p.sha, p.size)
        .await
        .unwrap();
    tf.api.client.commit_job(id, None).await.unwrap();
    tf.reach(id, JobState::Failed).await;
    tf.settled(id).await;
    tf.fake.with(|s| {
        s.revoked = false;
        assert!(s.uploads.is_empty());
    });
    id
}

#[tokio::test]
async fn retrying_a_failed_upload_sends_the_same_ipa_once_without_rebuilding() {
    let tf = Tf::start(Opts::default()).await;
    let id = failed_before_upload(&tf, "t-re-1").await;
    let before = tf.h.db.get_job(id).await.unwrap();

    // Two concurrent retries: one deployment.
    let (a, b) = tokio::join!(tf.api.client.retry(id, None), tf.api.client.retry(id, None));
    assert!(a.is_ok() != b.is_ok(), "{a:?} {b:?}");
    let job = a.or(b).unwrap();
    assert_eq!((job.id, job.build_number), (id, before.build_number));
    assert_eq!(job.error_code, None, "the old error was cleared");

    let job = tf.reach(id, JobState::TestflightReady).await;
    assert_eq!(job.error_code, None);
    tf.fake.with(|s| assert_eq!(s.uploads.len(), 1));
    let log = tf.dump(id).await;
    assert_eq!(
        log.matches("Starting preflight checks").count(),
        1,
        "no recompile: {log}"
    );
    assert!(!tf.h.root.snapshot_path(id).exists(), "no longer needed after success");
}

#[tokio::test]
async fn upload_retry_never_resends_a_build_apple_already_has() {
    let tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| s.new_build_compliance = None);
    let id = tf.submit("t-re-2").await;
    tf.reach(id, JobState::NeedsAction).await;
    tf.settled(id).await;
    tf.api.client.cancel(id).await.unwrap();
    tf.fake.with(|s| s.builds[0].uses_non_exempt_encryption = Some(false));

    tf.api.client.retry(id, Some(RetryStage::Upload)).await.unwrap();
    tf.reach(id, JobState::TestflightReady).await;
    tf.fake.with(|s| assert_eq!(s.uploads.len(), 1, "no second upload"));
}

#[tokio::test]
async fn an_upload_retry_apple_denies_never_assumes_the_build_was_uploaded() {
    let tf = Tf::start(Opts::default()).await;
    let id = failed_before_upload(&tf, "t-re-4").await;
    tf.fake.with(|s| s.revoked = true);
    tf.api.client.retry(id, None).await.unwrap();
    tf.settled_uncertain(id).await;
    assert_eq!(tf.h.db.get_job(id).await.unwrap().state, JobState::UploadUncertain);

    tf.fake.with(|s| s.revoked = false);
    tf.api.client.resume(id, false).await.unwrap();
    tf.settled_uncertain(id).await;
    assert_eq!(tf.h.db.get_job(id).await.unwrap().state, JobState::UploadUncertain);
    tf.api.client.resume(id, true).await.unwrap();
    tf.reach(id, JobState::TestflightReady).await;
    tf.fake.with(|s| assert_eq!(s.uploads.len(), 1));
}

#[tokio::test]
async fn retrying_a_build_apple_rejected_rebuilds_it() {
    let tf = Tf::start(Opts::default()).await;
    tf.fake.with(|s| s.final_state = "INVALID".into());
    let id = tf.submit("t-re-5").await;
    let job = tf.reach(id, JobState::Failed).await;
    assert_eq!(job.error_code.as_deref(), Some("apple_rejected"));
    tf.settled(id).await;

    tf.fake.with(|s| s.final_state = "VALID".into());
    let new = tf.api.client.retry(id, None).await.unwrap();
    assert_ne!(new.id, id);
    assert!(new.build_number > job.build_number);
    tf.reach(new.id, JobState::TestflightReady).await;
}

#[tokio::test]
async fn rebuilding_a_testflight_job_reserves_a_new_number_from_apple() {
    let tf = Tf::start(Opts::default()).await;
    let id = failed_before_upload(&tf, "t-re-3").await;
    tf.fake.with(|s| {
        let app = s.apps[0].0.clone();
        s.add_build(&app, "0.9.0", "7", Some(false));
    });
    assert!(tf.h.root.snapshot_path(id).exists(), "kept after a failed deployment");

    // Apple cannot be asked: no job, no number.
    tf.fake.with(|s| s.fail_next = 1);
    let err = tf.api.client.retry(id, Some(RetryStage::Build)).await.unwrap_err();
    assert_eq!(err.api_code(), Some("apple_unavailable"), "{err}");

    let new = tf.api.client.retry(id, Some(RetryStage::Build)).await.unwrap();
    assert_ne!(new.id, id);
    assert_eq!(new.build_number, Some(8));
    tf.reach(new.id, JobState::TestflightReady).await;
    // Repeating after a lost response needs neither Apple nor a new job.
    tf.fake.with(|s| s.revoked = true);
    let again = tf.api.client.retry(id, Some(RetryStage::Build)).await.unwrap();
    assert_eq!(again.id, new.id);
}

const TEAM: &str = "TEAM123456";

async fn signing_log(opts: Opts) -> String {
    let tf = Tf::start(opts).await;
    let id = tf.submit("t-team-1").await;
    tf.reach(id, JobState::TestflightReady).await;
    tf.dump(id).await
}

#[tokio::test]
async fn automatic_signing_uses_the_profile_team_when_the_project_has_none() {
    let log = signing_log(Opts {
        use_api_key_for_xcode: true,
        auth_team: Some(TEAM),
        ..Opts::default()
    })
    .await;
    assert!(log.contains(&format!("setting DEVELOPMENT_TEAM={TEAM}")), "{log}");
    assert!(log.contains("setting CODE_SIGN_STYLE=Automatic"), "{log}");
    assert!(log.contains(&format!("export teamID={TEAM}")), "{log}");
}

#[tokio::test]
async fn a_team_already_set_by_the_project_is_not_overridden() {
    let log = signing_log(Opts {
        use_api_key_for_xcode: true,
        auth_team: Some(TEAM),
        project_team: Some("PROJECT123"),
        ..Opts::default()
    })
    .await;
    assert!(!log.contains("setting DEVELOPMENT_TEAM"), "{log}");
    assert!(!log.contains("setting CODE_SIGN_STYLE"), "{log}");
    assert!(!log.contains("export teamID"), "{log}");
    assert!(log.contains("project sets team PROJECT123"), "{log}");
}

#[tokio::test]
async fn a_profile_without_a_team_id_changes_nothing() {
    let log = signing_log(Opts {
        use_api_key_for_xcode: true,
        auth_team: None,
        ..Opts::default()
    })
    .await;
    assert!(!log.contains("setting DEVELOPMENT_TEAM"), "{log}");
    assert!(!log.contains("export teamID"), "{log}");
}

#[tokio::test]
async fn manual_signing_never_gets_a_team() {
    let log = signing_log(Opts {
        use_api_key_for_xcode: true,
        auth_team: Some(TEAM),
        manual_signing: true,
        ..Opts::default()
    })
    .await;
    assert!(!log.contains("setting DEVELOPMENT_TEAM"), "{log}");
    assert!(!log.contains("setting CODE_SIGN_STYLE"), "{log}");
    assert!(!log.contains("export teamID"), "{log}");
}

#[tokio::test]
async fn a_malformed_profile_team_fails_the_job_with_a_clear_preflight_error() {
    let tf = Tf::start(Opts {
        use_api_key_for_xcode: true,
        auth_team: Some("bad-team"),
        ..Opts::default()
    })
    .await;
    let id = tf.submit("t-team-bad").await;
    let job = tf.h.wait_for(id, "terminal", |j| j.state.is_terminal()).await;
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error_message);
    assert!(
        job.error_message.unwrap_or_default().contains("team id"),
        "{}",
        tf.dump(id).await
    );
}
