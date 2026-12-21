#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The real `jbb-agent` as an Android worker: `run --adapter kmp-android` against fake tool directories reports
//! `platforms=[android]` and the host OS, its doctor has no iOS checks and names each missing Android
//! prerequisite, and the OS-specific launch commands refuse or work per OS. No toolchain is executed.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Agent(Child);
impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn exe(n: &str) -> String {
    if cfg!(windows) {
        format!("{n}.exe")
    } else {
        n.to_string()
    }
}

fn agent(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jbb-agent"))
        .arg("--root")
        .arg(root)
        .args(args)
        .env_remove("JBB_ROOT")
        .output()
        .expect("run jbb-agent")
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// A complete fake Android toolchain under `dir`: nothing in it is ever executed.
fn fake_tools(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let jdk = dir.join("jdk");
    std::fs::create_dir_all(jdk.join("bin")).unwrap();
    for t in ["java", "keytool"] {
        std::fs::write(jdk.join("bin").join(exe(t)), "").unwrap();
    }
    let sdk = dir.join("sdk");
    std::fs::create_dir_all(sdk.join("platforms/android-35")).unwrap();
    std::fs::create_dir_all(sdk.join("build-tools/35.0.0")).unwrap();
    std::fs::create_dir_all(sdk.join("licenses")).unwrap();
    std::fs::write(
        sdk.join("licenses/android-sdk-license"),
        "24333f8a63b6825ea9c5514f83c2829b004d1fee\n",
    )
    .unwrap();
    std::fs::write(sdk.join("build-tools/35.0.0").join(exe("aapt2")), "").unwrap();
    let jar = dir.join("bundletool.jar");
    std::fs::write(&jar, "PK").unwrap();
    (jdk, sdk, jar)
}

fn http(addr: SocketAddr, method: &str, path: &str, token: &str) -> serde_json::Value {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    write!(
        s,
        "{method} /api/v1{path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = raw.split_once("\r\n\r\n").expect("an HTTP response");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}\n{body}");
    // The body may be chunked; the JSON object is the part between the first `{` and the last `}`.
    let (a, b) = (body.find('{').unwrap(), body.rfind('}').unwrap());
    serde_json::from_str(&body[a..=b]).unwrap()
}

fn start(root: &Path, tools: &(PathBuf, PathBuf, PathBuf)) -> (Agent, SocketAddr, String) {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let token = agent(root, &["token", "create", "--name", "t"]);
    assert!(token.status.success(), "{}", text(&token));
    let token = String::from_utf8_lossy(&token.stdout).trim().to_string();
    let child = Command::new(env!("CARGO_BIN_EXE_jbb-agent"))
        .arg("--root")
        .arg(root)
        .args([
            "run",
            "--adapter",
            "kmp-android",
            "--no-tls",
            "--min-free-gib",
            "0",
            "--listen",
        ])
        .arg(addr.to_string())
        .arg("--jdk")
        .arg(&tools.0)
        .arg("--android-sdk")
        .arg(&tools.1)
        .arg("--bundletool-jar")
        .arg(&tools.2)
        .env_remove("JBB_ROOT")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let agent = Agent(child);
    let start = Instant::now();
    while TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_err() {
        assert!(start.elapsed() < Duration::from_secs(60), "the agent did not start");
        std::thread::sleep(Duration::from_millis(250));
    }
    (agent, addr, token)
}

fn check<'a>(doctor: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no check {name}: {doctor}"))
}

#[test]
fn an_android_worker_reports_its_platform_and_os_and_its_doctor_has_no_ios_checks() {
    let work = tempfile::tempdir().unwrap();
    let root = work.path().join("root");
    let tools = fake_tools(work.path());
    let (_agent, addr, token) = start(&root, &tools);

    let info = http(addr, "GET", "/worker", &token);
    assert_eq!(info["platforms"], serde_json::json!(["android"]), "{info}");
    assert_eq!(info["os"], std::env::consts::OS);
    assert_eq!(info["adapters"], serde_json::json!(["kmp-android"]));
    assert_eq!(info["frameworks"], serde_json::json!(["kmp"]));
    if !cfg!(target_os = "macos") {
        // No network detection: reported as `none`, serving on the explicit --listen address.
        assert_eq!(info["network_mode"], "none", "{info}");
    }

    // No keystore yet: the only failure, named, and no Apple tooling anywhere.
    let doctor = http(addr, "POST", "/doctor", &token);
    assert_eq!(doctor["ok"], false, "{doctor}");
    assert_eq!(check(&doctor, "android keystore")["status"], "fail");
    for ok in ["android jdk", "android sdk", "android licenses", "bundletool"] {
        assert_eq!(check(&doctor, ok)["status"], "pass", "{ok}: {doctor}");
    }
    for ios in ["os", "xcodebuild", "xcode-select", "pod"] {
        assert!(
            doctor["checks"].as_array().unwrap().iter().all(|c| c["name"] != ios),
            "{ios}"
        );
    }

    // An owner-only keystore record satisfies it (the doctor reads no password).
    let ks = root.join("secrets/android");
    std::fs::create_dir_all(&ks).unwrap();
    jbb_signing::restrict_dir(&ks).unwrap();
    let record = br#"{"version":1,"store_type":"jks","protection":"file","cert_sha256":"ab","secret":"x"}"#;
    jbb_signing::write_private(&ks.join("upload.json"), record).unwrap();
    jbb_signing::write_private(&ks.join("upload.jks"), b"\xfe\xed\xfe\xed").unwrap();
    let doctor = http(addr, "POST", "/doctor", &token);
    assert_eq!(check(&doctor, "android keystore")["status"], "pass", "{doctor}");
    assert_eq!(doctor["ok"], true, "{doctor}");

    // A keystore other users can read flips it back, naming the reference only.
    std::fs::remove_file(ks.join("upload.jks")).unwrap();
    std::fs::write(ks.join("upload.jks"), b"\xfe\xed\xfe\xed").unwrap();
    let doctor = http(addr, "POST", "/doctor", &token);
    assert_eq!(doctor["ok"], false, "{doctor}");
    let msg = check(&doctor, "android keystore")["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(msg.contains("`upload`") && msg.contains("other users"), "{msg}");
}

#[test]
fn launch_commands_are_per_os() {
    let work = tempfile::tempdir().unwrap();
    let launch = agent(work.path(), &["launch-agent"]);
    let task = agent(
        work.path(),
        &[
            "install-task",
            "--print",
            "--listen",
            "192.168.1.20:7878",
            "--user",
            r"PC\me",
        ],
    );
    if cfg!(target_os = "macos") {
        assert!(launch.status.success(), "{}", text(&launch));
        assert!(!task.status.success());
    } else {
        assert!(!launch.status.success());
        assert!(text(&launch).contains("launch-agent"), "{}", text(&launch));
        if cfg!(windows) {
            assert!(text(&launch).contains("install-task"), "{}", text(&launch));
        }
    }
    if cfg!(windows) {
        assert!(task.status.success(), "{}", text(&task));
        let xml = String::from_utf8_lossy(&task.stdout);
        assert!(
            xml.contains("<LogonTrigger>") && xml.contains("InteractiveToken"),
            "{xml}"
        );
        assert!(xml.contains("--listen 192.168.1.20:7878"), "{xml}");
        assert!(text(&task).contains("schtasks /create"), "{}", text(&task));

        // A wildcard address is refused: nothing could close it on a public network.
        let wild = agent(
            work.path(),
            &[
                "install-task",
                "--print",
                "--listen",
                "0.0.0.0:7878",
                "--user",
                r"PC\me",
            ],
        );
        assert!(!wild.status.success());
        assert!(text(&wild).contains("specific"), "{}", text(&wild));

        // The file schtasks reads is UTF-16 with a BOM, and nothing is installed by writing it.
        let out = work.path().join("task.xml");
        let o = agent(
            work.path(),
            &[
                "install-task",
                "--output",
                out.to_str().unwrap(),
                "--listen",
                "192.168.1.20:7878",
                "--user",
                r"PC\me",
            ],
        );
        assert!(o.status.success(), "{}", text(&o));
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
    } else {
        assert!(!task.status.success());
        assert!(text(&task).contains("Windows"), "{}", text(&task));
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn mode_status_explains_the_mode_less_worker() {
    let work = tempfile::tempdir().unwrap();
    let st = agent(work.path(), &["mode", "status", "--listen", "192.168.1.20"]);
    assert!(st.status.success(), "{}", text(&st));
    let t = text(&st);
    assert!(
        t.contains("effective:  home") && t.contains("never closes by itself"),
        "{t}"
    );
    assert!(t.contains("network_mode `none`"), "{t}");
    // Without an address the worst case is shown: a wildcard stays on loopback.
    let t = text(&agent(work.path(), &["mode", "status"]));
    assert!(t.contains("effective:  travel") && t.contains("wildcard"), "{t}");
    let trust = agent(work.path(), &["mode", "trust", "add", "--name", "x"]);
    assert!(!trust.status.success());
    assert!(!text(&trust).contains("macOS only"), "{}", text(&trust));
    // A forced mode is reported as itself.
    assert!(agent(work.path(), &["mode", "set", "travel"]).status.success());
    assert!(text(&agent(work.path(), &["mode", "status"])).contains("effective:  travel"));
}

/// Without network detection a specific `--listen` address is served as is (`auto` has nothing to
/// recognise), reported as `none`, and a wildcard address would not be.
#[cfg(not(target_os = "macos"))]
#[test]
fn an_explicit_listen_address_is_served_on_a_worker_without_network_detection() {
    let Some(lan) = jbb_discovery::local_ipv4s().into_iter().find(|ip| !ip.is_loopback()) else {
        eprintln!("skipped: this machine has no non-loopback IPv4 address");
        return;
    };
    let work = tempfile::tempdir().unwrap();
    let root = work.path().join("root");
    let port = {
        // Loopback only: a free port number is free on every interface, and binding a wildcard here
        // would make Windows Firewall ask about this test executable on every rebuild.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let addr = SocketAddr::new(lan.into(), port);
    let token = agent(&root, &["token", "create", "--name", "t"]);
    let token = String::from_utf8_lossy(&token.stdout).trim().to_string();
    let child = Command::new(env!("CARGO_BIN_EXE_jbb-agent"))
        .arg("--root")
        .arg(&root)
        .args([
            "run",
            "--adapter",
            "mock",
            "--mock-platforms",
            "android",
            "--no-tls",
            "--insecure-allow-remote",
        ])
        .args(["--min-free-gib", "0", "--listen"])
        .arg(addr.to_string())
        .env_remove("JBB_ROOT")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _agent = Agent(child);
    let start = Instant::now();
    while TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_err() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "{addr} never opened: the agent stayed on loopback"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let info = http(addr, "GET", "/worker", &token);
    assert_eq!(info["network_mode"], "none", "{info}");
    assert_eq!(info["platforms"], serde_json::json!(["android"]));
}

#[test]
fn a_worker_that_cannot_verify_any_output_or_has_no_flutter_does_not_claim_android() {
    let d = tempfile::tempdir().unwrap();
    let (jdk, sdk, jar) = fake_tools(d.path());
    let run = |extra: &[&str]| {
        let mut a = vec![
            "run".to_string(),
            "--no-tls".into(),
            "--listen".into(),
            "127.0.0.1:0".into(),
            "--jdk".into(),
            jdk.display().to_string(),
            "--android-sdk".into(),
            sdk.display().to_string(),
        ];
        a.extend(extra.iter().map(ToString::to_string));
        let refs: Vec<&str> = a.iter().map(String::as_str).collect();
        agent(&d.path().join("root"), &refs)
    };
    // aapt2 exists but there is no apksigner.jar and no bundletool: nothing could be verified.
    let o = run(&["--adapter", "kmp-android"]);
    assert!(!o.status.success());
    let t = text(&o);
    assert!(t.contains("--bundletool-jar") && t.contains("apksigner.jar"), "{t}");
    // flutter-android without any Flutter SDK is refused at start, not at the first job.
    let o = run(&[
        "--adapter",
        "flutter-android",
        "--bundletool-jar",
        &jar.display().to_string(),
    ]);
    assert!(!o.status.success());
    assert!(text(&o).contains("--flutter"), "{}", text(&o));
    // ... and so is one whose Flutter path does not exist (it would advertise Android and fail every job).
    let missing = d.path().join("no-flutter/bin/flutter.bat");
    let o = run(&[
        "--adapter",
        "flutter-android",
        "--bundletool-jar",
        &jar.display().to_string(),
        "--flutter",
        &missing.display().to_string(),
    ]);
    assert!(!o.status.success());
    assert!(text(&o).contains("not an existing file"), "{}", text(&o));
}
