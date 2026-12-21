#![allow(clippy::unwrap_used, clippy::expect_used)]
use jbb_core::JobId;
use jbb_database::EventRecord;
use jbb_integration_tests::{Harness, parse_pid, process_alive, testproc_path};
use jbb_orchestrator::{EventSink, RunSpec, Runner, RunnerError, SinkLimits};
use jbb_security::Redactor;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

struct Rig {
    h: Harness,
    runner: Runner,
    sink: Option<EventSink>,
    writer: Option<jbb_orchestrator::EventWriter>,
    job: JobId,
    _ws: jbb_orchestrator::Workspace,
}

async fn rig(limits: SinkLimits) -> Rig {
    let h = Harness::start().await;
    let job = h.create(serde_json::json!({})).await;
    let ws = h.root.create_workspace(job).await.unwrap();
    let tools = HashMap::from([("testproc".to_string(), testproc_path())]);
    let runner = Runner::new(Arc::new(tools), ws.dir().to_path_buf(), Duration::from_millis(500));
    let (sink, writer) = EventSink::spawn(h.db.clone(), job, Arc::new(Redactor::default()), limits);
    Rig {
        h,
        runner,
        sink: Some(sink),
        writer: Some(writer),
        job,
        _ws: ws,
    }
}

impl Rig {
    fn sink(&self) -> &EventSink {
        self.sink.as_ref().unwrap()
    }

    async fn events(&mut self) -> Vec<EventRecord> {
        self.sink().flush().await;
        self.h.db.list_events(self.job, 0, 100_000).await.unwrap()
    }

    async fn finish(mut self) {
        self.sink.take();
        self.writer.take().unwrap().finish().await;
    }
}

fn spec(args: &[&str]) -> RunSpec {
    RunSpec::new("testproc").args(args.iter().copied())
}

#[tokio::test]
async fn captures_stdout_and_stderr_and_reports_exit_status() {
    let mut r = rig(SinkLimits::default()).await;
    let token = CancellationToken::new();
    let err = r.runner.run(spec(&["exit", "3"]), r.sink(), &token).await.unwrap_err();
    assert!(matches!(err, RunnerError::NonZeroExit { code: Some(3), .. }), "{err:?}");
    let events = r.events().await;
    let out = events
        .iter()
        .find(|e| e.message == "exiting with 3")
        .expect("stdout line");
    assert_eq!(out.level, "info");
    let err = events.iter().find(|e| e.message == "stderr line").expect("stderr line");
    assert_eq!(err.level, "warn");

    let ok = r.runner.run(spec(&["exit", "0"]), r.sink(), &token).await.unwrap();
    assert_eq!(ok.exit_code, 0);
    r.finish().await;
}

#[tokio::test]
async fn only_allowlisted_tools_can_run() {
    let r = rig(SinkLimits::default()).await;
    let token = CancellationToken::new();
    for tool in ["sh", "cmd", "powershell", "/bin/sh", "testproc ", "..\\testproc"] {
        let err = r.runner.run(RunSpec::new(tool), r.sink(), &token).await.unwrap_err();
        assert!(matches!(err, RunnerError::ToolNotAllowed(_)), "{tool}: {err:?}");
    }
    r.finish().await;
}

#[tokio::test]
async fn working_directory_is_confined_to_the_workspace() {
    let mut r = rig(SinkLimits::default()).await;
    let token = CancellationToken::new();
    for cwd in ["..", "../..", "/", "C:/Windows", "a\\b", "missing-dir"] {
        let err = r
            .runner
            .run(spec(&["cwd"]).cwd(cwd), r.sink(), &token)
            .await
            .unwrap_err();
        assert!(matches!(err, RunnerError::BadWorkingDirectory(_)), "{cwd}: {err:?}");
    }
    std::fs::create_dir_all(r.runner.scope().join("src")).unwrap();
    r.runner.run(spec(&["cwd"]).cwd("src"), r.sink(), &token).await.unwrap();
    let events = r.events().await;
    assert!(
        events.iter().any(|e| e.message.replace('\\', "/").ends_with("/src")),
        "{events:#?}"
    );
    r.finish().await;
}

#[tokio::test]
async fn environment_is_not_inherited() {
    let mut r = rig(SinkLimits::default()).await;
    let token = CancellationToken::new();
    r.runner
        .run(spec(&["env"]).env("JBB_EXPLICIT", "1"), r.sink(), &token)
        .await
        .unwrap();
    let names: Vec<String> = r
        .events()
        .await
        .into_iter()
        .filter_map(|e| e.message.strip_prefix("ENV ").map(str::to_owned))
        .map(|n| n.to_uppercase())
        .collect();
    assert!(names.contains(&"JBB_EXPLICIT".to_string()));
    assert!(
        !names.contains(&"USERPROFILE".to_string()) && !names.contains(&"HOME".to_string()),
        "{names:?}"
    );
    assert!(
        !names.iter().any(|n| n.contains("TOKEN") || n.contains("SECRET")),
        "{names:?}"
    );
    // Windows needs a small system baseline to start processes at all; nothing else may leak in.
    let allowed = [
        "JBB_EXPLICIT",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "SYSTEMDRIVE",
        "OS",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
        "PROCESSOR_IDENTIFIER",
        "PROCESSOR_LEVEL",
        "PROCESSOR_REVISION",
        "USERNAME",
        "HOMEDRIVE",
        "HOMEPATH",
        "PROGRAMDATA",
        "PROGRAMFILES",
        "PROGRAMFILES(X86)",
        "PROGRAMW6432",
        "COMMONPROGRAMFILES",
    ];
    assert!(
        names.iter().all(|n| allowed.contains(&n.as_str())),
        "unexpected inherited environment: {names:?}"
    );
    r.finish().await;
}

#[tokio::test]
async fn very_long_lines_are_truncated_not_buffered() {
    let limits = SinkLimits {
        max_line_bytes: 1024,
        ..SinkLimits::default()
    };
    let mut r = rig(limits).await;
    let token = CancellationToken::new();
    r.runner
        .run(spec(&["long-line", "5000000"]), r.sink(), &token)
        .await
        .unwrap();
    let events = r.events().await;
    let long = events
        .iter()
        .find(|e| e.message.starts_with("yyyy"))
        .expect("long line");
    assert!(long.message.len() <= 1024 + 8, "stored {} bytes", long.message.len());
    assert!(
        events.iter().any(|e| e.message == "after-long-line"),
        "output after the long line is preserved"
    );
    r.finish().await;
}

#[tokio::test]
async fn high_volume_output_is_delivered_completely_with_bounded_channel() {
    let limits = SinkLimits {
        channel_capacity: 8,
        ..SinkLimits::default()
    };
    let mut r = rig(limits).await;
    let token = CancellationToken::new();
    r.runner
        .run(spec(&["emit", "20000", "100"]), r.sink(), &token)
        .await
        .unwrap();
    let events = r.events().await;
    let n = events.iter().filter(|e| e.message.starts_with("line ")).count();
    assert_eq!(n, 20_000);
    r.finish().await;
}

#[tokio::test]
async fn timeout_terminates_the_process() {
    let mut r = rig(SinkLimits::default()).await;
    let token = CancellationToken::new();
    let started = Instant::now();
    let err = r
        .runner
        .run(
            spec(&["sleep", "120"]).timeout(Duration::from_millis(400)),
            r.sink(),
            &token,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, RunnerError::Timeout(_)), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    let pid = parse_pid(&r.events().await, "pid").expect("pid logged");
    assert!(!process_alive(pid));
    r.finish().await;
}

#[tokio::test]
async fn cancellation_kills_child_and_grandchild_within_ten_seconds() {
    let mut r = rig(SinkLimits::default()).await;
    let token = CancellationToken::new();
    let t2 = token.clone();
    let runner = r.runner.clone();
    let sink = r.sink().clone();
    let task = tokio::spawn(async move { runner.run(spec(&["spawn-child", "300"]), &sink, &t2).await });

    let (parent, child) = loop {
        let events = r.events().await;
        if let (Some(c), Some(p)) = (parse_pid(&events, "child_pid"), parse_pid(&events, "parent_pid")) {
            break (p, c);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    assert!(process_alive(parent) && process_alive(child));

    let started = Instant::now();
    token.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("runner returned")
        .unwrap();
    assert!(matches!(result, Err(RunnerError::Cancelled)), "{result:?}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while (process_alive(parent) || process_alive(child)) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(!process_alive(parent), "parent survived");
    assert!(!process_alive(child), "grandchild survived");
    assert!(started.elapsed() < Duration::from_secs(10));
    r.finish().await;
}

#[tokio::test]
async fn pre_cancelled_token_does_not_spawn() {
    let mut r = rig(SinkLimits::default()).await;
    let token = CancellationToken::new();
    token.cancel();
    let err = r.runner.run(spec(&["sleep", "5"]), r.sink(), &token).await.unwrap_err();
    assert!(matches!(err, RunnerError::Cancelled));
    assert!(r.events().await.iter().all(|e| !e.message.contains("sleeping")));
    r.finish().await;
}

#[tokio::test]
async fn carriage_return_progress_is_split_on_windows_and_left_alone_elsewhere() {
    let mut r = rig(SinkLimits::default()).await;
    let token = CancellationToken::new();
    r.runner.run(spec(&["progress"]), r.sink(), &token).await.unwrap();
    let msgs: Vec<String> = r.events().await.into_iter().map(|e| e.message).collect();
    if cfg!(windows) {
        // Redraws arriving back to back are coalesced: the first and the last state before the newline remain.
        for want in ["progress 1%", "progress 100%", "done"] {
            assert!(msgs.iter().any(|m| m == want), "missing {want:?} in {msgs:?}");
        }
        assert!(!msgs.iter().any(|m| m == "progress 50%"), "{msgs:?}");
    } else {
        // Unix: unchanged, one line per newline. The event layer drops the control character, so the
        // three redraws stay together in ONE message (never split into separate events).
        assert!(
            msgs.iter()
                .any(|m| m.contains("progress 1%") && m.contains("progress 50%") && m.contains("progress 100%")),
            "{msgs:?}"
        );
        assert!(!msgs.iter().any(|m| m == "progress 50%"), "{msgs:?}");
        assert!(msgs.iter().any(|m| m == "done"), "{msgs:?}");
    }
    r.finish().await;
}

#[tokio::test]
async fn a_lingering_grandchild_does_not_turn_success_into_a_timeout() {
    let mut r = rig(SinkLimits::default()).await;
    let token = CancellationToken::new();
    let started = Instant::now();
    let out = r
        .runner
        .run(
            spec(&["spawn-detached", "300"]).timeout(Duration::from_secs(60)),
            r.sink(),
            &token,
        )
        .await
        .expect("leader exited 0, so the run succeeds");
    assert_eq!(out.exit_code, 0);
    assert!(started.elapsed() < Duration::from_secs(20), "waited for the daemon");
    let pid = parse_pid(&r.events().await, "child_pid").expect("grandchild pid logged");
    let deadline = Instant::now() + Duration::from_secs(10);
    while process_alive(pid) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(!process_alive(pid), "the leftover grandchild was swept");
    r.finish().await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_child_gets_a_plain_cwd_and_a_private_temp_and_profile() {
    let mut r = rig(SinkLimits::default()).await;
    let token = CancellationToken::new();
    let src = r._ws.src_dir();
    let script = src.join("pwd.cmd");
    std::fs::write(&script, "@echo CWD=%CD%\r\n").unwrap();
    let tools = HashMap::from([
        ("testproc".to_string(), testproc_path()),
        ("pwdcmd".to_string(), script),
    ]);
    let profile = r.h.root.path().join("profile");
    let runner = Runner::new(Arc::new(tools), r._ws.dir().to_path_buf(), Duration::from_millis(500))
        .with_scratch(r._ws.scratch_dir().to_path_buf())
        .with_profile_dir(profile.clone());

    runner
        .run(RunSpec::new("pwdcmd").cwd("src"), r.sink(), &token)
        .await
        .unwrap();
    runner.run(spec(&["getenv", "TEMP"]), r.sink(), &token).await.unwrap();
    runner
        .run(spec(&["getenv", "USERPROFILE"]), r.sink(), &token)
        .await
        .unwrap();
    runner
        .run(spec(&["getenv", "ComSpec"]), r.sink(), &token)
        .await
        .unwrap();
    let msgs: Vec<String> = r.events().await.into_iter().map(|e| e.message).collect();
    let find = |prefix: &str| {
        msgs.iter()
            .find_map(|m| m.strip_prefix(prefix).map(str::to_owned))
            .unwrap_or_else(|| panic!("no {prefix} in {msgs:?}"))
    };
    let cwd = find("CWD=");
    assert!(!cwd.starts_with(r"\\?\"), "{cwd}");
    assert!(
        cwd.eq_ignore_ascii_case(&src.to_string_lossy()),
        "cmd ran in {cwd}, wanted {}",
        src.display()
    );
    let temp = find("TEMP=");
    assert!(
        temp.eq_ignore_ascii_case(&r._ws.scratch_dir().to_string_lossy()),
        "{temp}"
    );
    let up = find("USERPROFILE=");
    assert!(
        up.eq_ignore_ascii_case(&profile.to_string_lossy().replace(r"\\?\", "")),
        "{up}"
    );
    assert_ne!(find("ComSpec="), "<unset>");
    r.finish().await;
}

#[tokio::test]
async fn run_capture_returns_bounded_stdout_and_keeps_it_out_of_the_events() {
    let mut r = rig(SinkLimits::default()).await;
    let token = CancellationToken::new();
    let out = r
        .runner
        .run_capture(spec(&["print", "captured-text-1"]), r.sink(), &token, 1024)
        .await
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out).trim(), "captured-text-1");
    // The cap keeps the head and drops the rest.
    let out = r
        .runner
        .run_capture(spec(&["emit", "200", "100"]), r.sink(), &token, 64)
        .await
        .unwrap();
    assert_eq!(out.len(), 64);
    assert!(String::from_utf8_lossy(&out).starts_with("line 0 "));
    // A failing tool is still an error, and what it printed is not lost to the caller.
    let err = r
        .runner
        .run_capture(spec(&["exit", "3"]), r.sink(), &token, 1024)
        .await
        .unwrap_err();
    assert!(matches!(err, RunnerError::NonZeroExit { code: Some(3), .. }), "{err:?}");
    let events = r.events().await;
    assert!(
        !events
            .iter()
            .any(|e| e.message.contains("captured-text-1") || e.message.starts_with("line 0 ")),
        "captured stdout must not be forwarded: {events:?}"
    );
    r.finish().await;
}

/// A secret that straddles the per-line limit used to leave its first characters in the log, because the
/// line was cut before it was redacted.
#[tokio::test]
async fn a_secret_at_the_line_limit_is_masked_before_the_line_is_cut() {
    const PW: &str = "TopSecretPw123";
    let h = Harness::start().await;
    let job = h.create(serde_json::json!({})).await;
    let ws = h.root.create_workspace(job).await.unwrap();
    let tools = HashMap::from([("testproc".to_string(), testproc_path())]);
    let runner = Runner::new(Arc::new(tools), ws.dir().to_path_buf(), Duration::from_millis(500));
    let limits = SinkLimits {
        max_line_bytes: 64,
        ..SinkLimits::default()
    };
    let redactor = Redactor::default().with_passwords([PW]);
    let (sink, writer) = EventSink::spawn(h.db.clone(), job, Arc::new(redactor), limits);
    let token = CancellationToken::new();
    for offset in [55usize, 60, 62, 64, 70] {
        let line = format!("{}{PW}{}", "a".repeat(offset), "b".repeat(80));
        runner.run(spec(&["print", &line]), &sink, &token).await.unwrap();
    }
    // The base64 form of the password straddling the limit too.
    let b64 = "VG9wU2VjcmV0UHcxMjM=";
    let line = format!("{}{b64}{}", "c".repeat(58), "d".repeat(80));
    runner.run(spec(&["print", &line]), &sink, &token).await.unwrap();
    sink.flush().await;
    let events = h.db.list_events(job, 0, 1000).await.unwrap();
    let lines: Vec<_> = events
        .iter()
        .filter(|e| e.message.starts_with('a') || e.message.starts_with('c'))
        .collect();
    assert_eq!(lines.len(), 6);
    for e in lines {
        for frag in ["Top", "Sec", "Pw1", "VG9", "wU2"] {
            assert!(!e.message.contains(frag), "{frag} leaked in {:?}", e.message);
        }
    }
    drop(sink);
    writer.finish().await;
}
