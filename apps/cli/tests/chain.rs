#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `jbb build --chain` end to end: two in-process workers on loopback (the Unity exporter with the fake Editor, and a
//! Mac stand-in that takes the snapshot), the real `jbb` binary, two saved profiles.

use jbb_adapter_unity_export::UnityIosExportAdapter;
use jbb_client::{Profile, ProfileStore};
use jbb_core::{Framework, JobState, Platform, Target};
use jbb_integration_tests::{
    ApiFixture, Harness, default_cfg, fake_unity_path, registry_with_unity_like_snapshot_mock,
};
use jbb_orchestrator::AdapterRegistry;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::Duration;

const UNITY: &str = "6000.0.23f1";
const PROJECT_ID: &str = "unity-export-fixture";

const MANIFEST: &str = r#"schemaVersion: 1
project:
  id: unity-export-fixture
  name: Unity Export Fixture
  framework: unity
  bundleId: com.example.unity
source:
  mode: unity-export
unity:
  projectVersion: 6000.0.23f1
build:
  version: "1.0.0"
  buildNumber: auto
  entry: Unity-iPhone.xcodeproj
  scheme: Unity-iPhone
signing:
  profileRef: jumbox-apple
  mode: automatic
distribution:
  target: build
"#;

struct Rig {
    exporter: Harness,
    exporter_api: ApiFixture,
    mac: Harness,
    mac_api: ApiFixture,
    config: tempfile::TempDir,
    project: tempfile::TempDir,
}

async fn rig() -> Rig {
    // The Windows stand-in: it only exports (exporter slot), nothing is registered as a builder.
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let cache = dir.path().join("jbb").join("cache").join("unity");
    let mut registry = AdapterRegistry::new();
    registry.register_exporter(
        Framework::Unity,
        Platform::Ios,
        Arc::new(UnityIosExportAdapter::new(cache)),
    );
    let mut cfg = default_cfg();
    cfg.tools.insert(format!("unity@{UNITY}"), fake_unity_path());
    let exporter = Harness::start_in(dir, cfg, registry).await;
    let exporter_api = ApiFixture::start(&exporter).await;

    // The Mac stand-in: builds iOS, takes the uploaded snapshot and lists what it unpacked.
    let mac = Harness::start_with(default_cfg(), registry_with_unity_like_snapshot_mock()).await;
    let mac_api = ApiFixture::start(&mac).await;

    let config = tempfile::tempdir().unwrap();
    let store = ProfileStore::new(config.path());
    for (name, api) in [("win", &exporter_api), ("mac", &mac_api)] {
        let profile = Profile {
            name: name.into(),
            url: api.url.clone(),
            ca_pem: None,
            fingerprint: None,
        };
        store.save(&profile, &api.token).unwrap();
    }
    Rig {
        exporter,
        exporter_api,
        mac,
        mac_api,
        config,
        project: unity_project("", MANIFEST),
    }
}

fn unity_project(mode: &str, manifest: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    std::fs::create_dir_all(p.join("ProjectSettings")).unwrap();
    std::fs::create_dir_all(p.join("Assets")).unwrap();
    std::fs::create_dir_all(p.join("Library")).unwrap();
    std::fs::write(p.join("Library/huge-cache"), "never travels").unwrap();
    std::fs::write(
        p.join("ProjectSettings/ProjectVersion.txt"),
        format!("m_EditorVersion: {UNITY}\n"),
    )
    .unwrap();
    std::fs::write(p.join("ProjectSettings/FakeMode.txt"), mode).unwrap();
    std::fs::write(p.join("ProjectSettings/FakeBundleId.txt"), "com.example.unity").unwrap();
    std::fs::write(p.join("buildbridge.yaml"), manifest).unwrap();
    d
}

async fn jbb(config: &Path, args: &[&str]) -> Output {
    let config = config.to_path_buf();
    let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_jbb"))
            .env_remove("JBB_TOKEN")
            .env_remove("JBB_TOKEN_FILE")
            .env_remove("JBB_URL")
            .env_remove("JBB_PROFILE")
            .env_remove("JBB_EXPORT_PROFILE")
            .env("JBB_CONFIG_DIR", config)
            .args(args)
            .output()
            .expect("run jbb")
    })
    .await
    .unwrap()
}

fn code(o: &Output) -> i32 {
    o.status.code().expect("exit code")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn json(o: &Output) -> serde_json::Value {
    serde_json::from_str(stdout(o).trim())
        .unwrap_or_else(|e| panic!("stdout is not one JSON object ({e}): {}", stdout(o)))
}

impl Rig {
    async fn chain(&self, extra: &[&str]) -> Output {
        let dir = self.project.path().to_str().unwrap().to_string();
        let mut args = vec![
            "--profile",
            "mac",
            "--json",
            "build",
            &dir,
            "--chain",
            "--export-profile",
            "win",
        ];
        args.extend_from_slice(extra);
        jbb(self.config.path(), &args).await
    }

    async fn resume(&self, id: &str, extra: &[&str]) -> Output {
        let mut args = vec!["--json", "build", "--chain", "--resume", id];
        args.extend_from_slice(extra);
        jbb(self.config.path(), &args).await
    }

    async fn mac_jobs(&self) -> Vec<jbb_protocol::JobView> {
        self.mac_api.client.jobs(None, None, 50, None).await.unwrap().jobs
    }

    async fn export_jobs(&self) -> Vec<jbb_protocol::JobView> {
        self.exporter_api.client.jobs(None, None, 50, None).await.unwrap().jobs
    }

    /// Waits until the export worker has finished its (only) job.
    async fn wait_export_done(&self) -> jbb_protocol::JobView {
        for _ in 0..600 {
            if let Some(job) = self.export_jobs().await.into_iter().next()
                && matches!(job.state, JobState::Completed | JobState::Failed)
            {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the export never finished");
    }

    fn chain_dirs(&self) -> Vec<PathBuf> {
        let root = self.config.path().join("chains");
        std::fs::read_dir(root)
            .map(|rd| rd.flatten().map(|e| e.path()).collect())
            .unwrap_or_default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_export_runs_on_one_worker_and_its_download_is_built_on_the_other() {
    let r = rig().await;
    let out = r.chain(&[]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let result = json(&out);
    assert_eq!(result["phase"], "done");
    assert_eq!(result["exit"], 0);
    let err = stderr(&out);
    assert!(err.contains("1/2 export]") && err.contains("2/2 build]"), "{err}");

    let exports = r.export_jobs().await;
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].target, Target::ExportIos);
    assert_eq!(exports[0].state, JobState::Completed);
    assert_eq!(exports[0].build_number, None, "an export reserves no build number");
    // The exporter is neither an iOS builder nor a distributor.
    let info = r.exporter_api.client.worker().await.unwrap();
    assert!(info.platforms.is_empty() && !info.distribution);

    let builds = r.mac_jobs().await;
    assert_eq!(builds.len(), 1);
    assert_eq!(builds[0].target, Target::Build);
    assert_eq!(builds[0].state, JobState::Completed);
    assert_eq!(
        builds[0].build_number,
        Some(1),
        "the Mac reserved the number when stage 2 was created"
    );
    assert_eq!(result["build"]["job_id"], builds[0].id.to_string());

    // The Mac unpacked exactly what the Windows worker exported.
    let log = r
        .mac
        .events(builds[0].id)
        .await
        .into_iter()
        .map(|e| e.message)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        log.contains("snapshot-file: Unity-iPhone.xcodeproj/project.pbxproj"),
        "{log}"
    );
    assert!(log.contains("Data/level0"), "{log}");

    // The chain is kept in the config dir; the downloaded export is not (no --keep-export).
    let dirs = r.chain_dirs();
    assert_eq!(dirs.len(), 1);
    assert!(dirs[0].join("chain.json").is_file());
    assert!(!dirs[0].join("xcode-project.tar.zst").exists());
    let list = jbb(r.config.path(), &["--json", "chain", "list"]).await;
    assert_eq!(code(&list), 0, "{}", stderr(&list));
    assert_eq!(json(&list)[0]["phase"], "done");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resume_continues_with_the_stored_request_and_ignores_new_flags() {
    let r = rig().await;
    let out = r.chain(&["--detach", "--version", "1.2.3"]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let started = json(&out);
    assert_eq!(started["phase"], "export_submitted");
    assert_eq!(started["detached"], true);
    let id = started["chain_id"].as_str().unwrap().to_string();
    assert!(r.mac_jobs().await.is_empty(), "stage 2 has not started");

    // Other flags on the resume command line change nothing.
    let out = r
        .resume(
            &id[..8],
            &["--version", "9.9.9", "--build-number", "55", "--deploy", "testflight"],
        )
        .await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("ignored"), "{}", stderr(&out));
    let builds = r.mac_jobs().await;
    assert_eq!(builds.len(), 1);
    assert_eq!(builds[0].version, "1.2.3");
    assert_eq!(builds[0].build_number, Some(1));
    assert_eq!(builds[0].target, Target::Build);
    assert_eq!(r.export_jobs().await[0].version, "1.2.3");

    // A finished chain resumed again is a no-op.
    let again = r.resume(&id, &[]).await;
    assert_eq!(code(&again), 0, "{}", stderr(&again));
    assert_eq!(r.mac_jobs().await.len(), 1);
    assert_eq!(r.export_jobs().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tampered_export_exits_6_reaches_no_mac_and_a_resume_downloads_it_again() {
    let r = rig().await;
    let out = r.chain(&["--detach"]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let id = json(&out)["chain_id"].as_str().unwrap().to_string();
    let job = r.wait_export_done().await;
    assert_eq!(job.state, JobState::Completed);

    // One flipped byte in the stored artifact: the worker announces the size and SHA-256 of the original.
    let record = r.exporter.db.list_artifacts(job.id).await.unwrap().remove(0);
    let path = r.exporter.root.artifacts_dir().join(&record.rel_path);
    let original = std::fs::read(&path).unwrap();
    let mut tampered = original.clone();
    let mid = tampered.len() / 2;
    tampered[mid] ^= 0xff;
    std::fs::write(&path, &tampered).unwrap();

    let out = r.resume(&id, &[]).await;
    assert_eq!(code(&out), 6, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("export stage"), "{}", stderr(&out));
    assert!(r.mac_jobs().await.is_empty(), "nothing tampered reaches the Mac");
    let dir = r.chain_dirs().remove(0);
    assert!(!dir.join("xcode-project.tar.zst").exists());
    assert!(!dir.join("xcode-project.tar.zst.part").exists());
    let shown = jbb(r.config.path(), &["--json", "chain", "show", &id]).await;
    assert_eq!(
        json(&shown)["phase"],
        "export_done",
        "the export is kept, only the download is repeated"
    );

    std::fs::write(&path, original).unwrap();
    let out = r.resume(&id, &[]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(r.export_jobs().await.len(), 1, "Unity did not run again");
    assert_eq!(r.mac_jobs().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_export_exits_5_and_retry_stage_export_runs_it_again() {
    let r = rig().await;
    // The fake Editor fails the export in mode `fail`.
    let broken = unity_project("fail", MANIFEST);
    let dir = broken.path().to_str().unwrap().to_string();
    let args = [
        "--profile",
        "mac",
        "--json",
        "build",
        &dir,
        "--chain",
        "--export-profile",
        "win",
    ];
    let out = jbb(r.config.path(), &args).await;
    assert_eq!(code(&out), 5, "stderr: {}", stderr(&out));
    let result = json(&out);
    assert_eq!(result["failed_stage"], "export");
    assert_eq!(result["phase"], "failed");
    assert!(r.mac_jobs().await.is_empty());
    let id = result["chain_id"].as_str().unwrap().to_string();

    // A failed chain does not continue by itself.
    let again = r.resume(&id, &[]).await;
    assert_eq!(code(&again), 5);
    assert_eq!(r.export_jobs().await.len(), 1);

    // Fix the project, run the export again as a new job: only now does the Mac see a job.
    std::fs::write(broken.path().join("ProjectSettings/FakeMode.txt"), "").unwrap();
    let out = r.resume(&id, &["--retry-stage", "export"]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(r.export_jobs().await.len(), 2);
    assert_eq!(r.mac_jobs().await.len(), 1);
    assert_eq!(
        r.mac_jobs().await[0].build_number,
        Some(1),
        "failed exports burned no number"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_chain_requests_exit_before_anything_is_created() {
    let r = rig().await;
    let dir = r.project.path().to_str().unwrap().to_string();
    let cfg = r.config.path();
    for (args, want) in [
        (vec!["--profile", "mac", "build", &dir, "--chain"], 2),
        (vec!["build", &dir, "--chain", "--export-profile", "win"], 2),
        (
            vec!["--profile", "win", "build", &dir, "--chain", "--export-profile", "win"],
            2,
        ),
        (
            vec![
                "--profile",
                "mac",
                "build",
                &dir,
                "--chain",
                "--export-profile",
                "win",
                "--adapter-options",
                "{}",
            ],
            2,
        ),
        (
            vec![
                "--profile",
                "mac",
                "build",
                &dir,
                "--chain",
                "--export-profile",
                "win",
                "--deploy",
                "x",
            ],
            2,
        ),
        // The "export worker" is the Mac stand-in: it lists no export-ios.
        (
            vec!["--profile", "win", "build", &dir, "--chain", "--export-profile", "mac"],
            4,
        ),
        (vec!["--profile", "mac", "build", "--resume", "x"], 2),
        (
            vec![
                "--profile",
                "mac",
                "build",
                &dir,
                "--chain",
                "--export-profile",
                "win",
                "--resume",
                "nope",
            ],
            2,
        ),
        (
            vec![
                "--profile",
                "mac",
                "build",
                &dir,
                "--chain",
                "--export-profile",
                "ghost",
            ],
            2,
        ),
    ] {
        let out = jbb(cfg, &args).await;
        assert_eq!(code(&out), want, "{args:?}\nstderr: {}", stderr(&out));
    }
    assert!(r.chain_dirs().is_empty());
    assert!(r.export_jobs().await.is_empty() && r.mac_jobs().await.is_empty());

    // Not a Unity iOS project: refused locally.
    let flutter = tempfile::tempdir().unwrap();
    std::fs::write(
        flutter.path().join("buildbridge.yaml"),
        jbb_integration_tests::MANIFEST_YAML,
    )
    .unwrap();
    let f = flutter.path().to_str().unwrap();
    let out = jbb(
        cfg,
        &["--profile", "mac", "build", f, "--chain", "--export-profile", "win"],
    )
    .await;
    assert_eq!(code(&out), 2, "{}", stderr(&out));
    assert!(stderr(&out).contains("Unity iOS"), "{}", stderr(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn chain_list_show_and_remove() {
    let r = rig().await;
    let out = r.chain(&[]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let id = json(&out)["chain_id"].as_str().unwrap().to_string();

    let human = jbb(r.config.path(), &["chain", "list"]).await;
    assert!(stdout(&human).contains(&id), "{}", stdout(&human));
    let shown = jbb(r.config.path(), &["--json", "chain", "show", &id]).await;
    let v = json(&shown);
    assert_eq!(v["project_id"], PROJECT_ID);
    assert!(v.get("manifest_yaml").is_none());
    assert!(!stdout(&shown).contains("token"));

    // A path is not an id.
    let bad = jbb(r.config.path(), &["chain", "show", "../.."]).await;
    assert_eq!(code(&bad), 2);
    let gone = jbb(r.config.path(), &["chain", "remove", &id[..8]]).await;
    assert_eq!(code(&gone), 0, "{}", stderr(&gone));
    assert!(r.chain_dirs().is_empty());
    let empty = jbb(r.config.path(), &["chain", "list"]).await;
    assert!(stdout(&empty).contains("no chains"));
}

/// Saves `win` pointing at `url` (a dead loopback port first, the real exporter later).
fn save_win(config: &Path, url: &str, token: &str) {
    let profile = Profile {
        name: "win".into(),
        url: url.into(),
        ca_pem: None,
        fingerprint: None,
    };
    ProfileStore::new(config).save(&profile, token).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_export_is_flushed_without_starting_stage_two_and_a_resume_finishes_the_chain() {
    let r = rig().await;
    let cfg = r.config.path();
    // The Unity worker is out of reach (nothing listens on loopback port 1).
    save_win(cfg, "http://127.0.0.1:1", &r.exporter_api.token);

    let out = r.chain(&["--queue"]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let queued = json(&out);
    assert_eq!(queued["queued"], true);
    let id = queued["chain_id"].as_str().unwrap().to_string();
    assert_eq!(queued["phase"], "planned_queued");
    assert!(r.export_jobs().await.is_empty() && r.mac_jobs().await.is_empty());
    let entries = std::fs::read_dir(cfg.join("outbox")).unwrap().flatten().count();
    assert_eq!(entries, 1);

    // Resuming while the entry still waits does not send or build anything.
    let waiting = r.resume(&id, &[]).await;
    assert_eq!(code(&waiting), 0, "{}", stderr(&waiting));
    assert_eq!(json(&waiting)["phase"], "planned_queued");
    assert!(r.export_jobs().await.is_empty());

    // The worker comes back: the flush delivers stage 1 only and records the job in the chain.
    save_win(cfg, &r.exporter_api.url, &r.exporter_api.token);
    let flush = jbb(cfg, &["--profile", "win", "queue", "flush"]).await;
    assert_eq!(code(&flush), 0, "{}", stderr(&flush));
    assert!(
        stderr(&flush).contains(&format!("jbb build --chain --resume {id}")),
        "{}",
        stderr(&flush)
    );
    let done = r.wait_export_done().await;
    assert_eq!(done.state, JobState::Completed);
    assert!(r.mac_jobs().await.is_empty(), "a flush never starts stage 2");
    let show = jbb(cfg, &["--json", "chain", "show", &id]).await;
    let shown = json(&show);
    assert_eq!(shown["phase"], "export_submitted");
    assert_eq!(shown["export"]["job_id"], done.id.to_string());

    // The person continues: the same export job is followed (no second one), then built on the Mac.
    let resumed = r.resume(&id, &[]).await;
    assert_eq!(code(&resumed), 0, "{}", stderr(&resumed));
    assert_eq!(json(&resumed)["phase"], "done");
    assert_eq!(r.export_jobs().await.len(), 1);
    assert_eq!(r.mac_jobs().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_with_a_reachable_worker_just_runs_the_chain() {
    let r = rig().await;
    let out = r.chain(&["--queue"]).await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(json(&out)["phase"], "done");
    assert!(!r.config.path().join("outbox").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn without_queue_an_unreachable_unity_worker_is_an_error_and_nothing_is_kept() {
    let r = rig().await;
    save_win(r.config.path(), "http://127.0.0.1:1", &r.exporter_api.token);
    let out = r.chain(&[]).await;
    assert_eq!(code(&out), 3, "stderr: {}", stderr(&out));
    assert!(r.chain_dirs().is_empty());
}
