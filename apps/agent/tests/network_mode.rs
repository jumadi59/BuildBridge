#![allow(clippy::unwrap_used, clippy::expect_used)]
//! M7 / H1 exit criterion, proven against the real `jbb-agent` binary: in `travel` mode nothing
//! but this machine can connect to the API port; `home` opens it; `travel` closes it again.
//!
//! The check is made from outside the process by connecting to the machine's own LAN address.
//! A machine without a non-loopback IPv4 address cannot show this and skips the test.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Agent(Child);
impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn can_connect(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
}

fn wait_until(what: &str, limit: Duration, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while start.elapsed() < limit {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!("timed out after {limit:?} waiting for: {what}");
}

fn lan_address() -> Option<Ipv4Addr> {
    jbb_discovery::local_ipv4s()
        .into_iter()
        .find(|ip| ip.is_private() || !ip.is_loopback())
}

fn mode(root: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_jbb-agent"))
        .arg("--root")
        .arg(root)
        .arg("mode")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "mode {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn travel_closes_the_lan_port_and_home_opens_it() {
    let Some(lan) = lan_address() else {
        eprintln!("skipped: this machine has no non-loopback IPv4 address");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let port = {
        // Loopback only: a free port number is free on every interface, and binding a wildcard here
        // would make Windows Firewall ask about this test executable on every rebuild.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let lan_addr = SocketAddr::new(IpAddr::V4(lan), port);

    // Default: `auto` with nothing registered, so the agent must come up closed (fail-closed).
    let child = Command::new(env!("CARGO_BIN_EXE_jbb-agent"))
        .arg("--root")
        .arg(root.path())
        .args(["run", "--adapter", "mock", "--listen"])
        .arg(format!("0.0.0.0:{port}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _agent = Agent(child);
    wait_until("the agent to answer on loopback", Duration::from_secs(60), || {
        can_connect(loopback)
    });
    assert!(
        !can_connect(lan_addr),
        "travel (the default) must not accept connections on {lan_addr}"
    );
    assert!(mode(root.path(), &["status"]).contains("effective:  travel"));

    // Forcing `home` opens the configured address within a few polls.
    mode(root.path(), &["set", "home"]);
    wait_until(
        "home mode to listen on the LAN address",
        Duration::from_secs(40),
        || can_connect(lan_addr),
    );
    assert!(can_connect(loopback), "loopback keeps working at home");

    // And back: the LAN address closes, loopback stays.
    mode(root.path(), &["set", "travel"]);
    wait_until("travel mode to close the LAN address", Duration::from_secs(40), || {
        !can_connect(lan_addr)
    });
    wait_until("loopback to answer again", Duration::from_secs(20), || {
        can_connect(loopback)
    });
}
