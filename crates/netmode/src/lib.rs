//! Network mode of the worker (M7 / H1): is this machine on a network it trusts?
//!
//! * `home`   - the agent serves on its configured address and announces itself (mDNS).
//! * `travel` - the agent serves on loopback only and announces nothing, so a MacBook on a
//!   hotel or cafe network does not expose its build server.
//!
//! `auto` (the default) picks `home` only when the current network matches a network the
//! operator registered while at home. It fails closed: no network, an unknown network, or a probe
//! that fails all mean `travel`. A network is identified by its subnet **and** the MAC address of
//! its default gateway. That is harder to imitate than a Wi-Fi name, but it is not proof: someone
//! on the same network could spoof ARP. TLS and tokens stay the real protection; this only
//! decides whether the port is open at all.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "network-mode.json";
/// Registered networks are few; the cap keeps the file small and reviewable.
pub const MAX_TRUSTED: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("cannot read or write {0}: {1}")]
    Io(PathBuf, std::io::Error),
    #[error("{0} is not valid: {1}")]
    Corrupt(PathBuf, String),
    #[error("{0}")]
    Invalid(String),
}

/// What the operator asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Setting {
    #[default]
    Auto,
    Home,
    Travel,
}

impl Setting {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "home" => Some(Self::Home),
            "travel" => Some(Self::Travel),
            _ => None,
        }
    }
}

impl fmt::Display for Setting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Home => "home",
            Self::Travel => "travel",
        })
    }
}

/// What the agent actually does right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effective {
    Home,
    Travel,
}

impl fmt::Display for Effective {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Home => "home",
            Self::Travel => "travel",
        })
    }
}

/// The network this machine is on right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Network {
    pub interface: String,
    pub gateway: Ipv4Addr,
    /// Lower-case `aa:bb:cc:dd:ee:ff`.
    pub gateway_mac: String,
    /// `192.168.1.0/24`.
    pub subnet: String,
}

/// A network registered as "home".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trusted {
    pub name: String,
    pub gateway_mac: String,
    pub subnet: String,
    pub added_at: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub setting: Setting,
    #[serde(default)]
    pub trusted: Vec<Trusted>,
}

/// Why `decide` chose what it chose (shown in `mode status` and logged on changes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    Forced(Setting),
    TrustedNetwork(String),
    UnknownNetwork,
    NoNetwork,
    /// This OS has no network detection (anything but macOS) and the operator bound the agent to a specific address.
    ModelessExplicitAddress(IpAddr),
    /// This OS has no network detection and the agent is bound to every interface: stay on loopback.
    ModelessWildcard,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forced(s) => write!(f, "forced by setting `{s}`"),
            Self::TrustedNetwork(n) => write!(f, "on the trusted network `{n}`"),
            Self::UnknownNetwork => f.write_str("the current network is not registered (fail-closed)"),
            Self::NoNetwork => f.write_str("no network detected (fail-closed)"),
            Self::ModelessExplicitAddress(ip) => write!(
                f,
                "this OS has no network detection; serving on the configured address {ip} (never closes by itself)"
            ),
            Self::ModelessWildcard => f.write_str(
                "this OS has no network detection and --listen is a wildcard address; staying on loopback \
                 (bind to one LAN or VPN address with --listen <ip>:<port> to serve it)",
            ),
        }
    }
}

/// Whether this OS can tell which network it is on (macOS only). Elsewhere the agent is mode-less.
pub const fn detection_supported() -> bool {
    cfg!(target_os = "macos")
}

/// The decision on an OS without network detection, for the `auto` setting: there is no network to
/// recognise, so the operator's `--listen` address is the policy. A specific address is served as `home`
/// (and is never closed by the agent: use `mode set travel` or stop the agent to close it); a wildcard
/// address would expose every interface including a public one, so it stays on loopback. Forced
/// settings are honoured as they are.
pub fn decide_modeless(setting: Setting, listen: IpAddr) -> (Effective, Reason) {
    match setting {
        Setting::Home => (Effective::Home, Reason::Forced(setting)),
        Setting::Travel => (Effective::Travel, Reason::Forced(setting)),
        Setting::Auto if listen.is_unspecified() => (Effective::Travel, Reason::ModelessWildcard),
        Setting::Auto => (Effective::Home, Reason::ModelessExplicitAddress(listen)),
    }
}

pub fn decide(setting: Setting, current: Option<&Network>, trusted: &[Trusted]) -> (Effective, Reason) {
    match setting {
        Setting::Home => (Effective::Home, Reason::Forced(setting)),
        Setting::Travel => (Effective::Travel, Reason::Forced(setting)),
        Setting::Auto => match current {
            None => (Effective::Travel, Reason::NoNetwork),
            Some(n) => match trusted
                .iter()
                .find(|t| t.gateway_mac == n.gateway_mac && t.subnet == n.subnet)
            {
                Some(t) => (Effective::Home, Reason::TrustedNetwork(t.name.clone())),
                None => (Effective::Travel, Reason::UnknownNetwork),
            },
        },
    }
}

impl Config {
    pub fn path(dir: &Path) -> PathBuf {
        dir.join(FILE_NAME)
    }

    /// A missing file is the default configuration (`auto`, nothing registered, so `travel`).
    pub fn load(dir: &Path) -> Result<Self, NetError> {
        let path = Self::path(dir);
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| NetError::Corrupt(path, e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(NetError::Io(path, e)),
        }
    }

    /// Writes through a temporary file and a rename, so a crash never leaves half a file.
    pub fn save(&self, dir: &Path) -> Result<(), NetError> {
        let path = Self::path(dir);
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(self).map_err(|e| NetError::Invalid(e.to_string()))?;
        std::fs::write(&tmp, text).map_err(|e| NetError::Io(tmp.clone(), e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &path).map_err(|e| NetError::Io(path, e))
    }

    /// Registers `net` as a home network. Re-adding the same network renames it.
    pub fn trust(&mut self, name: &str, net: &Network, now: &str) -> Result<(), NetError> {
        let name = name.trim();
        if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
            return Err(NetError::Invalid("the name must be 1-64 printable characters".into()));
        }
        self.trusted
            .retain(|t| !(t.gateway_mac == net.gateway_mac && t.subnet == net.subnet) && t.name != name);
        if self.trusted.len() >= MAX_TRUSTED {
            return Err(NetError::Invalid(format!(
                "at most {MAX_TRUSTED} networks can be registered; remove one first"
            )));
        }
        self.trusted.push(Trusted {
            name: name.to_string(),
            gateway_mac: net.gateway_mac.clone(),
            subnet: net.subnet.clone(),
            added_at: now.to_string(),
        });
        Ok(())
    }

    pub fn untrust(&mut self, name: &str) -> bool {
        let before = self.trusted.len();
        self.trusted.retain(|t| t.name != name);
        self.trusted.len() != before
    }
}

// ---- Probing the current network (macOS) ----

/// Parses `route -n get default`: gateway address and interface.
pub fn parse_route_default(out: &str) -> Option<(Ipv4Addr, String)> {
    let field = |key: &str| {
        out.lines()
            .find_map(|l| l.trim().strip_prefix(key).map(|v| v.trim().to_string()))
    };
    let gateway: Ipv4Addr = field("gateway:")?.parse().ok()?;
    let interface = field("interface:")?;
    (!interface.is_empty()).then_some((gateway, interface))
}

/// Parses `arp -n <gateway>`: `? (192.168.1.1) at a:b:c:d:e:f on en0 ...`. `(incomplete)` yields `None`.
pub fn parse_arp(out: &str, gateway: Ipv4Addr) -> Option<String> {
    let needle = format!("({gateway})");
    let line = out.lines().find(|l| l.contains(&needle))?;
    let mac = line.split(" at ").nth(1)?.split_whitespace().next()?;
    normalize_mac(mac)
}

/// Parses `ipconfig getsummary <interface>`: the router's IPv6 advertisement carries its link-layer
/// address (`source link-address option (1), length 8 (1): bc:07:1d:ee:7c:6b`). The system's
/// configuration service reports it, so it does not depend on reading the neighbour table.
pub fn parse_router_advertisement(out: &str) -> Option<String> {
    out.lines()
        .filter(|l| l.contains("source link-address option"))
        .find_map(|l| normalize_mac(l.split_whitespace().last()?))
}

/// Parses `netstat -rn -f inet`, where the neighbour cache shows up as host routes:
/// `192.168.1.1        bc:7:1d:ee:7c:6b   UHLWIir   en0   1193`.
pub fn parse_netstat(out: &str, gateway: Ipv4Addr) -> Option<String> {
    let gw = gateway.to_string();
    out.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        (f.next()? == gw).then_some(())?;
        normalize_mac(f.next()?)
    })
}

/// `0:1a:2B:3:4:5` becomes `00:1a:2b:03:04:05`; anything that is not a MAC (or is all zeros) is `None`.
pub fn normalize_mac(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut out = Vec::with_capacity(6);
    for p in parts {
        if p.is_empty() || p.len() > 2 || !p.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        out.push(format!("{:0>2}", p.to_ascii_lowercase()));
    }
    let mac = out.join(":");
    (mac != "00:00:00:00:00:00" && mac != "ff:ff:ff:ff:ff:ff").then_some(mac)
}

/// `192.168.1.57` with netmask `255.255.255.0` is `192.168.1.0/24`.
pub fn subnet_of(ip: Ipv4Addr, mask: Ipv4Addr) -> Option<String> {
    let m = u32::from(mask);
    // Contiguous masks only (leading ones, then zeros).
    if m.leading_ones() + m.trailing_zeros() != 32 {
        return None;
    }
    let net = Ipv4Addr::from(u32::from(ip) & m);
    Some(format!("{net}/{}", m.leading_ones()))
}

/// Detects the current network by running the system's `route` and `arp` (absolute paths, no shell).
/// `None` on any failure and on systems where probing is not implemented (they stay in `travel`
/// unless the operator forces `home`).
pub fn probe() -> Option<Network> {
    probe_detailed().ok()
}

/// What the system tools return when run from this process: a troubleshooting report (macOS only).
pub fn diagnose() -> String {
    #[cfg(target_os = "macos")]
    {
        use std::fmt::Write as _;
        use std::process::Command;
        let cases: [(&str, &[&str]); 9] = [
            ("/usr/bin/id", &[]),
            ("/sbin/route", &["-n", "get", "default"]),
            ("/usr/sbin/arp", &["-an"]),
            ("/bin/sh", &["-c", "/usr/sbin/arp -an"]),
            ("/usr/sbin/netstat", &["-rn", "-f", "inet"]),
            ("/sbin/ping", &["-c", "1", "-t", "2", "192.168.1.1"]),
            ("/usr/sbin/arp", &["-an"]),
            ("/usr/sbin/ipconfig", &["getsummary", "en0"]),
            ("/usr/bin/env", &[]),
        ];
        let mut report = String::new();
        for (bin, args) in cases {
            let _ = writeln!(report, "$ {bin} {}", args.join(" "));
            match Command::new(bin).args(args).output() {
                Err(e) => {
                    let _ = writeln!(report, "  could not run: {e}");
                }
                Ok(o) => {
                    let out = String::from_utf8_lossy(&o.stdout);
                    let _ = writeln!(report, "  {}, {} lines", o.status, out.lines().count());
                    let keep = if bin.ends_with("env") { 0 } else { 6 };
                    let shown: Vec<&str> = if bin.ends_with("ipconfig") {
                        out.lines().filter(|l| l.contains("link-address")).collect()
                    } else {
                        out.lines().take(keep).collect()
                    };
                    for l in shown {
                        let _ = writeln!(report, "  | {l}");
                    }
                    let err = String::from_utf8_lossy(&o.stderr);
                    if !err.trim().is_empty() {
                        let _ = writeln!(report, "  stderr: {}", err.trim());
                    }
                }
            }
        }
        report
    }
    #[cfg(not(target_os = "macos"))]
    {
        "diagnose is implemented for macOS only\n".to_string()
    }
}

/// Like [`probe`], but says which step failed.
pub fn probe_detailed() -> Result<Network, String> {
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        let run = |bin: &str, args: &[&str]| -> Result<String, String> {
            let o = Command::new(bin)
                .args(args)
                .output()
                .map_err(|e| format!("{bin} could not run: {e}"))?;
            if o.status.success() {
                Ok(String::from_utf8_lossy(&o.stdout).into_owned())
            } else {
                Err(format!("{bin} exited with {}", o.status))
            }
        };
        let route = run("/sbin/route", &["-n", "get", "default"])?;
        let (gateway, interface) = parse_route_default(&route)
            .ok_or_else(|| "could not read the gateway from `route -n get default`".to_string())?;
        // The ARP cache may have forgotten an idle gateway; a ping fills it again. `arp -an` lists every
        // entry and exits 0 even when there is none (`arp -n <host>` exits 1 then), so read it that way
        // and ignore the exit status: only the text matters.
        let gw = gateway.to_string();
        // Several sources, each tried with stdin inherited and with stdin closed; the first that yields
        // the gateway's MAC wins. When none does, the error lists what each one returned.
        let arp = || -> Result<String, String> {
            use std::process::Stdio;
            type Parse = fn(&str, Ipv4Addr) -> Option<String>;
            // The neighbour table (arp, netstat) can read as empty for children of this program on
            // macOS 15; the router advertisement in the configuration service does not depend on it.
            let sources: [(&str, &[&str], Parse); 4] = [
                ("/usr/sbin/arp", &["-an"], parse_arp),
                ("/usr/sbin/arp", &["-n", &gw], parse_arp),
                ("/usr/sbin/netstat", &["-rn", "-f", "inet"], parse_netstat),
                ("/usr/sbin/ipconfig", &["getsummary", &interface], |o, _| {
                    parse_router_advertisement(o)
                }),
            ];
            let mut notes = Vec::new();
            for (bin, args, parse) in sources {
                for inherit in [true, false] {
                    let o = Command::new(bin)
                        .args(args)
                        .stdin(if inherit { Stdio::inherit() } else { Stdio::null() })
                        .output();
                    let o = match o {
                        Ok(o) => o,
                        Err(e) => {
                            notes.push(format!("{bin} could not run: {e}"));
                            continue;
                        }
                    };
                    let out = String::from_utf8_lossy(&o.stdout);
                    if let Some(mac) = parse(&out, gateway) {
                        return Ok(mac);
                    }
                    notes.push(format!(
                        "{} {} stdin={}: {}, {} lines, stderr {:?}",
                        bin.rsplit('/').next().unwrap_or(bin),
                        args.join(" "),
                        if inherit { "inherit" } else { "null" },
                        o.status,
                        out.lines().count(),
                        String::from_utf8_lossy(&o.stderr).trim()
                    ));
                }
            }
            Err(format!("no usable ARP entry for {gw}: {}", notes.join(" | ")))
        };
        let mac = match arp() {
            Ok(mac) => mac,
            Err(_) => {
                let _ = run("/sbin/ping", &["-c", "2", "-t", "3", &gw]);
                arp()?
            }
        };
        let addrs = if_addrs::get_if_addrs().map_err(|e| format!("could not list interfaces: {e}"))?;
        let subnet = addrs
            .into_iter()
            .find_map(|i| {
                if i.name != interface {
                    return None;
                }
                match i.addr {
                    if_addrs::IfAddr::V4(v4) => subnet_of(v4.ip, v4.netmask),
                    _ => None,
                }
            })
            .ok_or_else(|| format!("no IPv4 address with a usable netmask on {interface}"))?;
        Ok(Network {
            interface,
            gateway,
            gateway_mac: mac,
            subnet,
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("network detection is implemented for macOS only".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> Network {
        Network {
            interface: "en0".into(),
            gateway: Ipv4Addr::new(192, 168, 1, 1),
            gateway_mac: "aa:bb:cc:dd:ee:ff".into(),
            subnet: "192.168.1.0/24".into(),
        }
    }

    fn trusted_home() -> Vec<Trusted> {
        vec![Trusted {
            name: "rumah".into(),
            gateway_mac: "aa:bb:cc:dd:ee:ff".into(),
            subnet: "192.168.1.0/24".into(),
            added_at: "2026-12-15T00:00:00Z".into(),
        }]
    }

    #[test]
    fn without_detection_an_explicit_address_is_home_and_a_wildcard_stays_closed() {
        let lan: IpAddr = "192.168.1.7".parse().unwrap();
        let (e, r) = decide_modeless(Setting::Auto, lan);
        assert_eq!(e, Effective::Home);
        assert_eq!(r, Reason::ModelessExplicitAddress(lan));
        assert!(r.to_string().contains("never closes by itself"));
        for wild in ["0.0.0.0", "::"] {
            let (e, r) = decide_modeless(Setting::Auto, wild.parse().unwrap());
            assert_eq!(e, Effective::Travel, "{wild}");
            assert_eq!(r, Reason::ModelessWildcard);
        }
        // Loopback is explicit and harmless.
        assert_eq!(
            decide_modeless(Setting::Auto, "127.0.0.1".parse().unwrap()).0,
            Effective::Home
        );
        // Forced settings win over the address.
        assert_eq!(decide_modeless(Setting::Travel, lan).0, Effective::Travel);
        assert_eq!(
            decide_modeless(Setting::Home, "0.0.0.0".parse().unwrap()).0,
            Effective::Home
        );
    }

    #[test]
    fn output_captured_from_a_real_mac_parses() {
        let route = "   route to: default\ndestination: default\n       mask: default\n    gateway: 192.168.1.1\n  interface: en0\n      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>\n recvpipe  sendpipe  ssthresh  rtt,msec    rttvar  hopcount      mtu     expire\n       0         0         0         0         0         0      1500         0 \n";
        let (gw, ifc) = parse_route_default(route).unwrap();
        assert_eq!((gw, ifc.as_str()), (Ipv4Addr::new(192, 168, 1, 1), "en0"));
        let arp = "? (192.168.1.1) at bc:7:1d:ee:7c:6b on en0 ifscope [ethernet]\n";
        assert_eq!(parse_arp(arp, gw).as_deref(), Some("bc:07:1d:ee:7c:6b"));
        let netstat = "default            192.168.1.1        UGScg                 en0       \n192.168.1.1/32     link#11            UCS                   en0      !\n192.168.1.1        bc:7:1d:ee:7c:6b   UHLWIir               en0   1193\n192.168.1.100      70:a6:cc:17:f4:12  UHLWIi                en0   1179\n";
        assert_eq!(parse_netstat(netstat, gw).as_deref(), Some("bc:07:1d:ee:7c:6b"));
        let ra = "      RTADV : <dictionary> {\n        RouterAdvertisement : from fe80::be07:1dff:feee:7c6b, length 64, hop limit 64\n\tmtu option (5), length 8 (1): 00:00:00:00:05:dc\n\tsource link-address option (1), length 8 (1): bc:07:1d:ee:7c:6b\n\n        State : Acquired\n";
        assert_eq!(parse_router_advertisement(ra).as_deref(), Some("bc:07:1d:ee:7c:6b"));
        assert_eq!(parse_router_advertisement("no advertisement"), None);
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        assert_eq!(
            subnet_of(Ipv4Addr::new(192, 168, 1, 101), mask).as_deref(),
            Some("192.168.1.0/24")
        );
    }

    #[test]
    fn auto_is_home_only_on_a_registered_network() {
        let (e, r) = decide(Setting::Auto, Some(&home()), &trusted_home());
        assert_eq!(e, Effective::Home);
        assert_eq!(r, Reason::TrustedNetwork("rumah".into()));
    }

    #[test]
    fn auto_fails_closed() {
        // Nothing registered, unknown network, no network: all travel.
        assert_eq!(decide(Setting::Auto, Some(&home()), &[]).0, Effective::Travel);
        assert_eq!(decide(Setting::Auto, None, &trusted_home()).0, Effective::Travel);
        // Same subnet (very common: 192.168.1.0/24) but another gateway is NOT home.
        let mut cafe = home();
        cafe.gateway_mac = "11:22:33:44:55:66".into();
        let (e, r) = decide(Setting::Auto, Some(&cafe), &trusted_home());
        assert_eq!((e, r), (Effective::Travel, Reason::UnknownNetwork));
        // Same gateway MAC on another subnet is not home either.
        let mut other = home();
        other.subnet = "10.0.0.0/24".into();
        assert_eq!(
            decide(Setting::Auto, Some(&other), &trusted_home()).0,
            Effective::Travel
        );
    }

    #[test]
    fn forced_settings_ignore_the_network() {
        assert_eq!(decide(Setting::Home, None, &[]).0, Effective::Home);
        assert_eq!(
            decide(Setting::Travel, Some(&home()), &trusted_home()).0,
            Effective::Travel
        );
    }

    #[test]
    fn route_and_arp_output_are_parsed() {
        let route = "   route to: default\ndestination: default\n       mask: default\n    gateway: 192.168.1.1\n  interface: en0\n      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>\n";
        assert_eq!(
            parse_route_default(route),
            Some((Ipv4Addr::new(192, 168, 1, 1), "en0".to_string()))
        );
        assert_eq!(
            parse_route_default("route: writing to routing socket: not in table"),
            None
        );
        let arp = "? (192.168.1.1) at a:b:c:d:e:f on en0 ifscope [ethernet]\n";
        assert_eq!(
            parse_arp(arp, Ipv4Addr::new(192, 168, 1, 1)).as_deref(),
            Some("0a:0b:0c:0d:0e:0f")
        );
        let incomplete = "? (192.168.1.1) at (incomplete) on en0 ifscope [ethernet]\n";
        assert_eq!(parse_arp(incomplete, Ipv4Addr::new(192, 168, 1, 1)), None);
        // An answer about another host is not the gateway.
        assert_eq!(parse_arp(arp, Ipv4Addr::new(192, 168, 1, 2)), None);
    }

    #[test]
    fn macs_are_normalised_and_junk_is_refused() {
        assert_eq!(normalize_mac("0:1A:2b:3:4:5").as_deref(), Some("00:1a:2b:03:04:05"));
        for bad in [
            "",
            "aa:bb",
            "zz:bb:cc:dd:ee:ff",
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "aaa:bb:cc:dd:ee:ff",
        ] {
            assert_eq!(normalize_mac(bad), None, "{bad}");
        }
    }

    #[test]
    fn subnets_are_computed_from_the_netmask() {
        let ip = Ipv4Addr::new(192, 168, 1, 57);
        assert_eq!(
            subnet_of(ip, Ipv4Addr::new(255, 255, 255, 0)).as_deref(),
            Some("192.168.1.0/24")
        );
        assert_eq!(
            subnet_of(ip, Ipv4Addr::new(255, 255, 0, 0)).as_deref(),
            Some("192.168.0.0/16")
        );
        assert_eq!(
            subnet_of(ip, Ipv4Addr::new(255, 0, 255, 0)),
            None,
            "non-contiguous mask"
        );
    }

    #[test]
    fn config_round_trips_and_a_missing_file_means_auto_with_nothing_registered() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Config::load(dir.path()).unwrap(), Config::default());
        let mut c = Config {
            setting: Setting::Travel,
            ..Config::default()
        };
        c.trust("rumah", &home(), "2026-12-15T00:00:00Z").unwrap();
        c.save(dir.path()).unwrap();
        assert_eq!(Config::load(dir.path()).unwrap(), c);
        std::fs::write(Config::path(dir.path()), "{ nope").unwrap();
        assert!(matches!(Config::load(dir.path()), Err(NetError::Corrupt(..))));
    }

    #[test]
    fn trusting_the_same_network_again_renames_it_and_the_list_is_capped() {
        let mut c = Config::default();
        c.trust("a", &home(), "t").unwrap();
        c.trust("b", &home(), "t").unwrap();
        assert_eq!(c.trusted.len(), 1);
        assert_eq!(c.trusted[0].name, "b");
        assert!(c.trust("", &home(), "t").is_err());
        assert!(c.untrust("b") && !c.untrust("b"));
        for i in 0..MAX_TRUSTED {
            let mut n = home();
            n.subnet = format!("10.{i}.0.0/24");
            c.trust(&format!("n{i}"), &n, "t").unwrap();
        }
        let mut extra = home();
        extra.subnet = "172.16.0.0/24".into();
        assert!(c.trust("extra", &extra, "t").is_err());
    }
}
