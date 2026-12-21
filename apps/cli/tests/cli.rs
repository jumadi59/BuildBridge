#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Black-box tests of the `jbb` binary against a live in-process server.

use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML};
use std::path::Path;
use std::process::{Command, Output};

struct Rig {
    h: Harness,
    api: ApiFixture,
    project: tempfile::TempDir,
}

async fn rig() -> Rig {
    let h = Harness::start().await;
    let api = ApiFixture::start(&h).await;
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("buildbridge.yaml"), MANIFEST_YAML).unwrap();
    Rig { h, api, project }
}

async fn jbb_with(url: &str, token: Option<&str>, args: Vec<String>) -> Output {
    let url = url.to_string();
    let token = token.map(str::to_string);
    tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jbb"));
        cmd.env_remove("JBB_TOKEN")
            .env_remove("JBB_TOKEN_FILE")
            .env("JBB_URL", url);
        if let Some(t) = token {
            cmd.env("JBB_TOKEN", t);
        }
        cmd.args(args).output().expect("run jbb")
    })
    .await
    .unwrap()
}

impl Rig {
    async fn jbb(&self, args: &[&str]) -> Output {
        jbb_with(
            &self.api.url,
            Some(&self.api.token),
            args.iter().map(|s| s.to_string()).collect(),
        )
        .await
    }

    fn dir(&self) -> &Path {
        self.project.path()
    }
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

#[tokio::test(flavor = "multi_thread")]
async fn build_wait_succeeds_and_keeps_json_on_stdout() {
    let r = rig().await;
    let dir = r.dir().to_str().unwrap().to_string();
    let out = r
        .jbb(&["--json", "build", &dir, "--wait", "--adapter-options", "{\"lines\":12}"])
        .await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    // stdout is exactly one JSON document; progress is on stderr.
    let job: serde_json::Value = serde_json::from_str(stdout(&out).trim()).expect("stdout is pure JSON");
    assert_eq!(job["state"], "COMPLETED");
    assert_eq!(job["build_number"], 1);
    let err = stderr(&out);
    assert!(err.contains("Queued job"), "{err}");
    assert!(err.contains("mock compile unit 12/12"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn human_output_when_not_json() {
    let r = rig().await;
    let dir = r.dir().to_str().unwrap().to_string();
    let out = r.jbb(&["build", &dir, "--wait"]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stdout(&out).contains("COMPLETED"), "{}", stdout(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn exit_codes_reflect_failure_kinds() {
    let r = rig().await;
    let dir = r.dir().to_str().unwrap().to_string();
    let run = |opts: &'static str| {
        let dir = dir.clone();
        let r = &r;
        async move {
            r.jbb(&["--json", "build", &dir, "--wait", "--adapter-options", opts])
                .await
        }
    };
    assert_eq!(code(&run("{\"fail_at\":\"build\"}").await), 5, "build failure");
    assert_eq!(code(&run("{\"fail_at\":\"validate\"}").await), 4, "preflight failure");
    assert_eq!(code(&run("{\"hold_ms\":0}").await), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_input_exits_with_2() {
    let r = rig().await;
    let dir = r.dir().to_str().unwrap().to_string();
    for args in [
        vec!["build", &dir, "--build-number", "abc"],
        vec!["build", &dir, "--build-number", "0"],
        vec!["build", &dir, "--adapter-options", "{not json"],
        vec!["build", &dir, "--target", "android"],
        vec!["logs", "not-a-uuid"],
        vec!["validate", "/definitely/missing"],
        vec!["--token", "jbb_x", "worker", "status"],
    ] {
        let out = r.jbb(&args).await;
        assert_eq!(code(&out), 2, "{args:?}\nstderr: {}", stderr(&out));
    }
    // A worker without a distribution backend refuses TestFlight jobs (preflight failure).
    let out = r.jbb(&["build", &dir, "--deploy", "testflight", "--wait"]).await;
    assert_eq!(code(&out), 4, "{}", stderr(&out));
    assert!(stderr(&out).contains("distribution backend"), "{}", stderr(&out));
    // A broken manifest never reaches the worker.
    std::fs::write(
        r.dir().join("buildbridge.yaml"),
        MANIFEST_YAML.replace("id: native-fixture", "id: NOPE!"),
    )
    .unwrap();
    let out = r.jbb(&["build", &dir]).await;
    assert_eq!(code(&out), 2);
    assert!(stderr(&out).contains("project.id"), "{}", stderr(&out));
    let out = r.jbb(&["validate", &dir]).await;
    assert_eq!(code(&out), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn validate_accepts_a_good_manifest_offline() {
    let r = rig().await;
    // Points at a dead port: validate must not need the worker.
    let out = jbb_with(
        "http://127.0.0.1:9",
        None,
        vec!["validate".into(), r.dir().to_str().unwrap().into()],
    )
    .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stdout(&out).starts_with("OK: native-fixture"));
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_or_auth_problems_exit_with_3() {
    let r = rig().await;
    let dir = r.dir().to_str().unwrap().to_string();
    // No token.
    let out = jbb_with(&r.api.url, None, vec!["worker".into(), "status".into()]).await;
    assert_eq!(code(&out), 3);
    assert!(stderr(&out).contains("JBB_TOKEN"));
    // Wrong token.
    let wrong = format!("jbb_{}", "0".repeat(64));
    let out = jbb_with(&r.api.url, Some(&wrong), vec!["worker".into(), "status".into()]).await;
    assert_eq!(code(&out), 3);
    // Worker down.
    let out = jbb_with("http://127.0.0.1:9", Some(&r.api.token), vec!["build".into(), dir]).await;
    assert_eq!(code(&out), 3);
    assert!(!stderr(&out).contains(&r.api.token), "token must never be echoed");
}

#[tokio::test(flavor = "multi_thread")]
async fn async_submit_logs_follow_and_artifact_pull() {
    let r = rig().await;
    let dir = r.dir().to_str().unwrap().to_string();
    let out = r
        .jbb(&[
            "--json",
            "build",
            &dir,
            "--adapter-options",
            "{\"lines\":5,\"artifact_bytes\":70000}",
        ])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let id = serde_json::from_str::<serde_json::Value>(stdout(&out).trim()).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Follow replays from the start and returns the job's status code.
    let out = r.jbb(&["logs", &id, "--follow"]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("mock compile unit 5/5") && text.contains("COMPLETED"),
        "{text}"
    );

    // NDJSON events.
    let out = r.jbb(&["--json", "logs", &id]).await;
    let events: Vec<serde_json::Value> = stdout(&out).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert!(events.len() > 5);
    assert_eq!(events[0]["seq"], 1);

    let out = r.jbb(&["jobs", "show", &id]).await;
    assert!(stdout(&out).contains("COMPLETED"));
    let out = r.jbb(&["--json", "jobs", "list"]).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(stdout(&out).trim()).unwrap()["jobs"][0]["id"],
        id.as_str()
    );

    let out = r.jbb(&["artifacts", "list", &id]).await;
    assert!(stdout(&out).contains("70000 bytes"), "{}", stdout(&out));

    let dest = tempfile::tempdir().unwrap();
    let out = r
        .jbb(&["artifacts", "pull", &id, "--out", dest.path().to_str().unwrap()])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let files: Vec<_> = std::fs::read_dir(dest.path()).unwrap().collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].as_ref().unwrap().metadata().unwrap().len(), 70_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_exits_with_8_for_followers() {
    let r = rig().await;
    let dir = r.dir().to_str().unwrap().to_string();
    let out = r
        .jbb(&["--json", "build", &dir, "--adapter-options", "{\"hold_ms\":120000}"])
        .await;
    let id = serde_json::from_str::<serde_json::Value>(stdout(&out).trim()).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let uuid: jbb_core_id::JobId = id.parse().unwrap();
    r.h.wait_state(uuid, jbb_core_id::JobState::Building).await;

    let follower = {
        let id = id.clone();
        let (url, token) = (r.api.url.clone(), r.api.token.clone());
        tokio::spawn(async move { jbb_with(&url, Some(&token), vec!["logs".into(), id, "--follow".into()]).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let out = r.jbb(&["cancel", &id]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let followed = follower.await.unwrap();
    assert_eq!(code(&followed), 8, "{}", stderr(&followed));
    // There is no upload to retry on a build job; a plain retry rebuilds and prints the new id.
    assert_eq!(code(&r.jbb(&["retry", &id, "--stage", "upload"]).await), 2);
    let out = r.jbb(&["--json", "retry", &id]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let new = serde_json::from_str::<serde_json::Value>(stdout(&out).trim()).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(new, id);
    assert!(stderr(&out).contains(&format!("Created job {new}")), "{}", stderr(&out));
    r.jbb(&["cancel", &new]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_status_prints_capabilities() {
    let r = rig().await;
    let out = r.jbb(&["worker", "status"]).await;
    assert_eq!(code(&out), 0);
    let text = stdout(&out);
    assert!(
        text.contains("adapters: mock") && text.contains("queue: 0 queued, 0 active"),
        "{text}"
    );
}

mod jbb_core_id {
    pub use jbb_integration_tests::ids::*;
}

fn jbb_profile(config: &Path, args: Vec<String>) -> std::io::Result<Output> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_jbb"));
    cmd.env_remove("JBB_TOKEN")
        .env_remove("JBB_TOKEN_FILE")
        .env_remove("JBB_URL")
        .env("JBB_CONFIG_DIR", config)
        .args(args)
        .output()
}

#[tokio::test]
async fn pair_then_build_with_snapshot_over_tls() {
    use jbb_integration_tests::{TlsFixture, default_cfg, registry_with_snapshot_mock};
    let h = Harness::start_with(default_cfg(), registry_with_snapshot_mock()).await;
    let tls = TlsFixture::start(&h).await;
    let config = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("buildbridge.yaml"), MANIFEST_YAML).unwrap();
    std::fs::create_dir_all(project.path().join("Sources")).unwrap();
    std::fs::write(project.path().join("Sources/App.swift"), "print(1)").unwrap();

    let run = |args: Vec<String>| {
        let config = config.path().to_path_buf();
        tokio::task::spawn_blocking(move || jbb_profile(&config, args).unwrap())
    };
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

    // Wrong fingerprint: refused, nothing saved, and the code stays usable.
    let code = h.db.create_pairing_code("cli", 600).await.unwrap();
    let bad = run(s(&[
        "--url",
        &tls.url,
        "worker",
        "pair",
        "--name",
        "mac",
        "--fingerprint",
        &"0".repeat(64),
        "--code",
        &code.code,
    ]))
    .await
    .unwrap();
    assert_ne!(code_of(&bad), 0);
    assert!(String::from_utf8_lossy(&bad.stderr).contains("fingerprint mismatch"));
    let profiles = run(s(&["worker", "profiles", "--json"])).await.unwrap();
    assert_eq!(stdout(&profiles).trim(), "[]");

    let ok = run(s(&[
        "--url",
        &tls.url,
        "worker",
        "pair",
        "--name",
        "mac",
        "--fingerprint",
        &tls.material.ca_fingerprint,
        "--code",
        &code.code,
    ]))
    .await
    .unwrap();
    assert_eq!(code_of(&ok), 0, "{}", String::from_utf8_lossy(&ok.stderr));
    // The saved token is not echoed anywhere.
    assert!(!String::from_utf8_lossy(&ok.stderr).contains("jbb_"));

    let status = run(s(&["--profile", "mac", "worker", "status"])).await.unwrap();
    assert_eq!(code_of(&status), 0, "{}", String::from_utf8_lossy(&status.stderr));

    let proj = project.path().to_string_lossy().into_owned();
    let build = run(vec![
        "--profile".into(),
        "mac".into(),
        "--json".into(),
        "build".into(),
        proj,
        "--wait".into(),
        "--adapter-options".into(),
        r#"{"lines":2}"#.into(),
    ])
    .await
    .unwrap();
    let err = String::from_utf8_lossy(&build.stderr).into_owned();
    assert_eq!(code_of(&build), 0, "{err}");
    assert!(err.contains("Uploading source snapshot"), "{err}");
    assert!(err.contains("snapshot-file: Sources/App.swift"), "{err}");
    assert!(err.contains("snapshot-file: buildbridge.yaml"), "{err}");
}

fn code_of(o: &Output) -> i32 {
    code(o)
}

#[tokio::test]
async fn worker_doctor_exits_4_when_a_check_fails() {
    // Healthy worker (mock adapter): exit 0.
    let r = rig().await;
    let ok = r.jbb(&["worker", "doctor"]).await;
    assert_eq!(code(&ok), 0, "{}", stdout(&ok));
    assert!(stdout(&ok).contains("[ok  ] adapters"));

    // A worker with no adapters fails the check and exits 4 (preflight failed).
    use jbb_integration_tests::default_cfg;
    use jbb_orchestrator::AdapterRegistry;
    let h = Harness::start_with(default_cfg(), AdapterRegistry::new()).await;
    let api = ApiFixture::start(&h).await;
    let bad = jbb_with(&api.url, Some(&api.token), vec!["worker".into(), "doctor".into()]).await;
    assert_eq!(code(&bad), 4);
    assert!(stdout(&bad).contains("[FAIL] adapters"));
    assert!(stdout(&bad).contains("hint:"));
}

#[tokio::test]
async fn a_build_queued_offline_is_sent_exactly_once_when_the_worker_returns() {
    use jbb_client::{Profile, ProfileStore};
    use jbb_integration_tests::{default_cfg, registry_with_snapshot_mock};
    let h = Harness::start_with(default_cfg(), registry_with_snapshot_mock()).await;
    let api = ApiFixture::start(&h).await;
    let config = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("buildbridge.yaml"), MANIFEST_YAML).unwrap();
    std::fs::create_dir_all(project.path().join("Sources")).unwrap();
    std::fs::write(project.path().join("Sources/App.swift"), "print(1)").unwrap();
    let proj = project.path().to_string_lossy().into_owned();

    // The profile points at an address where nothing listens: the network is down.
    let store = ProfileStore::new(config.path());
    let profile = |url: &str| Profile {
        name: "mac".into(),
        url: url.into(),
        ca_pem: None,
        fingerprint: None,
    };
    store.save(&profile("http://127.0.0.1:1"), &api.token).unwrap();

    let run = |args: &[&str]| {
        let config = config.path().to_path_buf();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        async move {
            tokio::task::spawn_blocking(move || jbb_profile(&config, args).unwrap())
                .await
                .unwrap()
        }
    };
    let err = |o: &Output| String::from_utf8_lossy(&o.stderr).into_owned();

    // Without a profile there is nobody to send it to later.
    let no_profile = run(&["--url", "http://127.0.0.1:1", "build", &proj, "--queue"]).await;
    assert_eq!(code(&no_profile), 2, "{}", err(&no_profile));
    // Without --queue an unreachable worker is still an error, and nothing is kept.
    let plain = run(&["--profile", "mac", "build", &proj]).await;
    assert_eq!(code(&plain), 3, "{}", err(&plain));
    assert_eq!(stdout(&run(&["queue", "list", "--json"]).await).trim(), "[]");

    // Queued: success for the user, nothing reached the worker.
    let queued = run(&[
        "--profile",
        "mac",
        "--json",
        "build",
        &proj,
        "--queue",
        "--adapter-options",
        r#"{"lines":2}"#,
    ])
    .await;
    assert_eq!(code(&queued), 0, "{}", err(&queued));
    assert!(err(&queued).contains("Queued offline"), "{}", err(&queued));
    assert!(stdout(&queued).contains(r#""queued":true"#), "{}", stdout(&queued));
    assert_eq!(api.client.jobs(None, None, 100, None).await.unwrap().jobs.len(), 0);
    let listed = run(&["queue", "list", "--json"]).await;
    let rows: serde_json::Value = serde_json::from_str(&stdout(&listed)).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows[0]["status"], "queued");
    assert!(
        rows[0]["snapshot_bytes"].as_u64().unwrap() > 0,
        "the snapshot is stored with the entry"
    );

    // Still down: flush reports it, exits 3 and keeps the entry.
    let down = run(&["--profile", "mac", "queue", "flush"]).await;
    assert_eq!(code(&down), 3, "{}", err(&down));
    assert!(err(&down).contains("still queued"), "{}", err(&down));
    assert_eq!(api.client.jobs(None, None, 100, None).await.unwrap().jobs.len(), 0);

    // The worker is back: one job, the queue is empty, and a second flush has nothing to do.
    store.save(&profile(&api.url), &api.token).unwrap();
    let sent = run(&["--profile", "mac", "queue", "flush"]).await;
    assert_eq!(code(&sent), 0, "{}", err(&sent));
    assert!(err(&sent).contains("sent: job"), "{}", err(&sent));
    let jobs = api.client.jobs(None, None, 100, None).await.unwrap().jobs;
    assert_eq!(jobs.len(), 1);
    h.wait_terminal(jobs[0].id).await;
    assert_eq!(stdout(&run(&["queue", "list", "--json"]).await).trim(), "[]");
    let again = run(&["--profile", "mac", "queue", "flush"]).await;
    assert_eq!(code(&again), 0);
    assert!(err(&again).contains("Nothing queued"), "{}", err(&again));
    assert_eq!(api.client.jobs(None, None, 100, None).await.unwrap().jobs.len(), 1);
}

#[tokio::test]
async fn set_url_moves_a_profile_without_new_pairing() {
    use jbb_integration_tests::{TlsFixture, default_cfg, registry_with_snapshot_mock};
    let h = Harness::start_with(default_cfg(), registry_with_snapshot_mock()).await;
    let tls = TlsFixture::start(&h).await;
    let config = tempfile::tempdir().unwrap();
    let run = |args: Vec<String>| {
        let config = config.path().to_path_buf();
        tokio::task::spawn_blocking(move || jbb_profile(&config, args).unwrap())
    };
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

    let pairing = h.db.create_pairing_code("cli", 600).await.unwrap();
    let paired = run(s(&[
        "--url",
        &tls.url,
        "worker",
        "pair",
        "--name",
        "mac",
        "--fingerprint",
        &tls.material.ca_fingerprint,
        "--code",
        &pairing.code,
    ]))
    .await
    .unwrap();
    assert_eq!(code_of(&paired), 0, "{}", String::from_utf8_lossy(&paired.stderr));

    // The same worker under a name the certificate covers: accepted, token and pin kept.
    let by_name = tls.url.replace("127.0.0.1", "localhost");
    assert_ne!(by_name, tls.url);
    let moved = run(s(&["worker", "set-url", "mac", &by_name])).await.unwrap();
    let err = String::from_utf8_lossy(&moved.stderr).into_owned();
    assert_eq!(code_of(&moved), 0, "{err}");
    assert!(err.contains("Reached worker"), "{err}");
    let profiles = run(s(&["worker", "profiles", "--json"])).await.unwrap();
    assert!(stdout(&profiles).contains(&by_name), "{}", stdout(&profiles));
    let status = run(s(&["--profile", "mac", "worker", "status"])).await.unwrap();
    assert_eq!(code_of(&status), 0, "{}", String::from_utf8_lossy(&status.stderr));

    // An address that does not answer is refused and the profile stays where it was.
    let dead = run(s(&["worker", "set-url", "mac", "https://127.0.0.1:1"]))
        .await
        .unwrap();
    assert_ne!(code_of(&dead), 0);
    assert!(
        String::from_utf8_lossy(&dead.stderr).contains("nothing was changed"),
        "{}",
        String::from_utf8_lossy(&dead.stderr)
    );
    let profiles = run(s(&["worker", "profiles", "--json"])).await.unwrap();
    assert!(stdout(&profiles).contains(&by_name));

    // --no-check saves without asking the worker; a plain-http address for a pinned profile never is.
    let unchecked = run(s(&["worker", "set-url", "mac", "https://127.0.0.1:1", "--no-check"]))
        .await
        .unwrap();
    assert_eq!(code_of(&unchecked), 0);
    let plain = run(s(&["worker", "set-url", "mac", "http://10.0.0.5:7878", "--no-check"]))
        .await
        .unwrap();
    assert_eq!(code_of(&plain), 2);
    let unknown = run(s(&["worker", "set-url", "nope", &by_name])).await.unwrap();
    assert_eq!(code_of(&unknown), 2);
}

const ANDROID_YAML: &str = include_str!("../../../configs/examples/flutter-android.yaml");

async fn platform_rig(platforms: &[jbb_core::Platform], yaml: &str) -> (Harness, ApiFixture, tempfile::TempDir) {
    let h = Harness::start_with(
        jbb_integration_tests::default_cfg(),
        jbb_integration_tests::registry_with_mock_platforms(platforms),
    )
    .await;
    let api = ApiFixture::start(&h).await;
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("buildbridge.yaml"), yaml).unwrap();
    (h, api, project)
}

async fn assert_nothing_reached_the_worker(api: &ApiFixture) {
    assert!(
        api.client.projects().await.unwrap().is_empty(),
        "the manifest must not be registered"
    );
    assert!(
        api.client.jobs(None, None, 10, None).await.unwrap().jobs.is_empty(),
        "no job may be created"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ios_manifest_is_refused_locally_by_an_android_only_worker() {
    use jbb_core::Platform;
    let (_h, api, project) = platform_rig(&[Platform::Android], MANIFEST_YAML).await;
    let dir = project.path().to_str().unwrap().to_string();
    let out = jbb_with(&api.url, Some(&api.token), vec!["build".into(), dir]).await;
    assert_eq!(code(&out), 2, "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("builds for ios") && err.contains("[android]"), "{err}");
    assert_nothing_reached_the_worker(&api).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_android_manifest_is_refused_locally_by_an_ios_only_worker() {
    use jbb_core::Platform;
    let (_h, api, project) = platform_rig(&[Platform::Ios], ANDROID_YAML).await;
    let dir = project.path().to_str().unwrap().to_string();
    let out = jbb_with(&api.url, Some(&api.token), vec!["build".into(), dir]).await;
    assert_eq!(code(&out), 2, "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("builds for android") && err.contains("[ios]"), "{err}");
    assert_nothing_reached_the_worker(&api).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn target_must_match_the_manifest_and_testflight_is_not_for_android() {
    use jbb_core::Platform;
    let (_h, api, project) = platform_rig(&Platform::ALL, ANDROID_YAML).await;
    let dir = project.path().to_str().unwrap().to_string();
    let run = |extra: Vec<&str>| {
        let mut args = vec!["build".to_string(), dir.clone()];
        args.extend(extra.into_iter().map(String::from));
        jbb_with(&api.url, Some(&api.token), args)
    };
    let out = run(vec!["--target", "ios"]).await;
    assert_eq!(code(&out), 2);
    assert!(stderr(&out).contains("does not match the manifest"), "{}", stderr(&out));
    let out = run(vec!["--target", "windows"]).await;
    assert_eq!(code(&out), 2);
    let out = run(vec!["--deploy", "testflight"]).await;
    assert_eq!(code(&out), 2);
    assert!(
        stderr(&out).contains("TestFlight") || stderr(&out).contains("testflight"),
        "{}",
        stderr(&out)
    );
    assert_nothing_reached_the_worker(&api).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_android_manifest_builds_on_a_worker_that_supports_it() {
    let h = Harness::start_with(
        jbb_integration_tests::default_cfg(),
        jbb_integration_tests::registry_with_snapshot_mock(),
    )
    .await;
    let api = ApiFixture::start(&h).await;
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("buildbridge.yaml"), ANDROID_YAML).unwrap();
    std::fs::create_dir_all(project.path().join("android")).unwrap();
    std::fs::write(project.path().join("android/key.properties"), "storePassword=secret").unwrap();
    std::fs::write(project.path().join("android/upload.jks"), b"keystore").unwrap();
    std::fs::write(project.path().join("main.dart"), "void main() {}").unwrap();
    let dir = project.path().to_str().unwrap().to_string();
    let out = jbb_with(
        &api.url,
        Some(&api.token),
        vec![
            "--json".into(),
            "build".into(),
            "--target".into(),
            "android".into(),
            dir,
            "--wait".into(),
        ],
    )
    .await;
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let job: serde_json::Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    assert_eq!(job["state"], "COMPLETED");
}
