//! Network mode of the agent (M7 / H1): `home` serves on the configured address and announces
//! itself; `travel` serves on loopback only and announces nothing. See `jbb-netmode` for the rules.

use anyhow::{Result, bail};
use clap::Subcommand;
use jbb_netmode::{Config, Effective, Network, Reason, Setting};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// How often the running agent re-checks the network. A network change is noticed within this time,
/// so it is also the longest a MacBook can keep a home-mode listener after leaving home.
pub const POLL: Duration = Duration::from_secs(5);
/// A probe that hangs counts as "no network" (fail-closed).
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// Consecutive uncertain probes (no network detected) tolerated at home before closing.
const UNCERTAIN_LIMIT: u32 = 3;

#[derive(Subcommand)]
pub enum ModeCommand {
    /// Show the setting, the current network and what the agent does (works while the agent runs).
    Status {
        /// The address the agent serves on (its `--listen` IP). Only used on an OS without network detection,
        /// where that address decides; default `0.0.0.0` (the worst case: loopback only).
        #[arg(long)]
        listen: Option<IpAddr>,
    },
    /// Print what the system tools return when run from this process (for troubleshooting detection).
    Diagnose,
    /// `auto` (default): `home` only on a registered network. `home`/`travel` force a mode.
    Set { mode: String },
    /// Register or remove the networks that count as home.
    Trust {
        #[command(subcommand)]
        action: TrustCommand,
    },
}

#[derive(Subcommand)]
pub enum TrustCommand {
    /// Register the network this machine is on right now (run it at home).
    Add {
        #[arg(long)]
        name: String,
    },
    List,
    Remove {
        name: String,
    },
}

/// The result of one evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Eval {
    pub effective: Effective,
    pub reason: String,
    /// The answer came from a failed or empty probe, not from a network that was recognised as foreign.
    pub uncertain: bool,
    /// This OS has no network detection and the setting is `auto`: the agent is mode-less and reports
    /// its network mode as `none` (see `jbb_netmode::decide_modeless`).
    pub modeless: bool,
}

impl Eval {
    /// The label `GET /worker` reports as `network_mode`.
    pub fn label(&self) -> String {
        if self.modeless {
            "none".to_string()
        } else {
            self.effective.to_string()
        }
    }
}

/// What `GET /worker` reports as `network_mode` while the configured `--listen` address is not assigned
/// to any interface (the DHCP lease or the VPN went away) and nothing can be served on it.
pub const ADDRESS_UNAVAILABLE: &str = "address-unavailable";

/// True when `configured` is a concrete IPv4 address (not a wildcard, not loopback) that none of `local`
/// carries. Only then is a failed bind explained by the address having disappeared. IPv6 and wildcard or
/// loopback addresses never count: there is no list to check them against, or they always exist.
/// `local` is injected so tests do not depend on the machine's interfaces.
pub fn listen_address_unassigned(configured: IpAddr, local: &[std::net::Ipv4Addr]) -> bool {
    match configured {
        IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_loopback() => !local.contains(&ip),
        _ => false,
    }
}

/// Lets a repeating failure speak once per `every`, so a retry loop does not flood the log.
pub struct Throttle {
    every: Duration,
    last: Option<std::time::Instant>,
}

impl Throttle {
    pub fn new(every: Duration) -> Self {
        Self { every, last: None }
    }

    /// True (and remembers `now`) when nothing was reported within the interval.
    pub fn allow(&mut self, now: std::time::Instant) -> bool {
        match self.last {
            Some(t) if now.saturating_duration_since(t) < self.every => false,
            _ => {
                self.last = Some(now);
                true
            }
        }
    }

    /// Forgets the last report (the failure is over; the next one is reported at once).
    pub fn reset(&mut self) {
        self.last = None;
    }
}

/// The actionable text for a listener that cannot bind because its address is gone.
pub fn address_unavailable_message(configured: std::net::SocketAddr) -> String {
    format!(
        "the configured address {configured} is not assigned to any network interface (DHCP lease or VPN \
         changed?), so the worker is unreachable. Reconnect that network, or restart the agent with the new \
         `--listen <ip>:<port>` (and `jbb worker set-url` on the client); it never rebinds to another address by \
         itself, because that could expose it on a network you did not choose"
    )
}

/// Evaluates blockingly: reads the configuration, probes the network and decides. Anything that goes
/// wrong (unreadable configuration) means `travel`. `listen` is the address the agent is configured to
/// serve on; it only matters on an OS without network detection (everything but macOS).
pub fn evaluate(dir: &Path, listen: IpAddr) -> (Eval, Option<Network>, Config) {
    let config = match Config::load(dir) {
        Ok(c) => c,
        Err(err) => {
            let eval = Eval {
                effective: Effective::Travel,
                reason: format!("network-mode file unusable ({err}); fail-closed"),
                uncertain: false,
                modeless: false,
            };
            return (eval, None, Config::default());
        }
    };
    if !jbb_netmode::detection_supported() {
        let (effective, reason) = jbb_netmode::decide_modeless(config.setting, listen);
        let eval = Eval {
            effective,
            reason: reason.to_string(),
            uncertain: false,
            modeless: config.setting == Setting::Auto,
        };
        return (eval, None, config);
    }
    let net = jbb_netmode::probe();
    let (effective, reason) = jbb_netmode::decide(config.setting, net.as_ref(), &config.trusted);
    (
        Eval {
            effective,
            uncertain: reason == Reason::NoNetwork,
            reason: reason.to_string(),
            modeless: false,
        },
        net,
        config,
    )
}

/// Evaluates on a blocking thread with a deadline; a hang or failure is `travel`.
pub async fn evaluate_async(dir: PathBuf, listen: IpAddr) -> Eval {
    let task = tokio::task::spawn_blocking(move || evaluate(&dir, listen).0);
    match tokio::time::timeout(PROBE_TIMEOUT, task).await {
        Ok(Ok(eval)) => eval,
        _ => Eval {
            effective: Effective::Travel,
            reason: "network probe failed or timed out; fail-closed".into(),
            uncertain: true,
            modeless: false,
        },
    }
}

/// Decides what to publish after one evaluation. Leaving `home` because the network is clearly a
/// different one is immediate. Leaving it because the probe found nothing waits for
/// `UNCERTAIN_LIMIT` misses in a row, so a momentary ARP or route hiccup at home does not take the
/// build server away. Every other change applies at once. `None` means keep the current value.
fn settle(cur: &Eval, new: Eval, misses: &mut u32) -> Option<Eval> {
    if cur.effective == Effective::Home && new.effective == Effective::Travel && new.uncertain {
        *misses += 1;
        if *misses < UNCERTAIN_LIMIT {
            return None;
        }
    } else {
        *misses = 0;
    }
    Some(new)
}

/// Re-evaluates every `POLL` and publishes mode changes until `shutdown`.
pub async fn watch_network(dir: PathBuf, listen: IpAddr, tx: watch::Sender<Eval>, shutdown: CancellationToken) {
    let mut misses = 0u32;
    loop {
        tokio::select! {
            () = tokio::time::sleep(POLL) => {}
            () = shutdown.cancelled() => return,
        }
        let eval = evaluate_async(dir.clone(), listen).await;
        tx.send_if_modified(|cur| match settle(cur, eval, &mut misses) {
            Some(next) => {
                // Only a different mode wakes the server; a new reason alone is just recorded.
                let changed = cur.effective != next.effective || cur.modeless != next.modeless;
                *cur = next;
                changed
            }
            None => false,
        });
    }
}

pub fn command(action: ModeCommand, dir: &Path) -> Result<()> {
    match action {
        ModeCommand::Status { listen } => {
            let (eval, net, config) = evaluate(dir, listen.unwrap_or(std::net::Ipv4Addr::UNSPECIFIED.into()));
            println!("setting:    {}", config.setting);
            match &net {
                Some(n) => println!(
                    "network:    {}, gateway {} ({}), subnet {}",
                    n.interface, n.gateway, n.gateway_mac, n.subnet
                ),
                None => match jbb_netmode::probe_detailed() {
                    Err(why) => println!("network:    not detected ({why})"),
                    Ok(_) => println!("network:    not detected"),
                },
            }
            if config.trusted.is_empty() {
                println!("registered: none (run `jbb-agent mode trust add --name <name>` while at home)");
            }
            for t in &config.trusted {
                println!("registered: {}  gateway {}  subnet {}", t.name, t.gateway_mac, t.subnet);
            }
            println!("effective:  {} ({})", eval.effective, eval.reason);
            if eval.modeless {
                println!(
                    "reported:   network_mode `none` (no network detection on this OS; the mode never changes by itself)"
                );
                if listen.is_none() {
                    println!(
                        "note:       assumed --listen 0.0.0.0; pass `--listen <ip>` (the agent's address) to evaluate it"
                    );
                }
            }
            Ok(())
        }
        ModeCommand::Diagnose => {
            print!("{}", jbb_netmode::diagnose());
            Ok(())
        }
        ModeCommand::Set { mode } => {
            let Some(setting) = Setting::parse(&mode) else {
                bail!("mode must be `auto`, `home` or `travel`");
            };
            let mut config = Config::load(dir)?;
            config.setting = setting;
            config.save(dir)?;
            println!(
                "setting is now `{setting}`; a running agent applies it within {} seconds",
                POLL.as_secs()
            );
            if setting == Setting::Home {
                eprintln!("warning: `home` serves on the configured address on EVERY network, including public ones.");
            }
            Ok(())
        }
        ModeCommand::Trust { action } => match action {
            TrustCommand::Add { name } => {
                if !jbb_netmode::detection_supported() {
                    bail!(
                        "this OS ({}) has no network detection, so there is no network to register. Serve on a \
                         specific LAN or VPN address with `jbb-agent run --listen <ip>:<port>`; `mode set \
                         home|travel` forces a mode",
                        std::env::consts::OS
                    );
                }
                let net = match jbb_netmode::probe_detailed() {
                    Ok(net) => net,
                    Err(why) => {
                        bail!("cannot detect the current network: {why} (needs a default gateway that answers ARP)")
                    }
                };
                let mut config = Config::load(dir)?;
                config.trust(&name, &net, &jbb_core::time_util::now_rfc3339())?;
                config.save(dir)?;
                println!(
                    "registered `{}`: gateway {}, subnet {}",
                    name.trim(),
                    net.gateway_mac,
                    net.subnet
                );
                Ok(())
            }
            TrustCommand::List => {
                let config = Config::load(dir)?;
                if config.trusted.is_empty() {
                    println!("no registered networks");
                }
                for t in &config.trusted {
                    println!(
                        "{}  gateway {}  subnet {}  added {}",
                        t.name, t.gateway_mac, t.subnet, t.added_at
                    );
                }
                Ok(())
            }
            TrustCommand::Remove { name } => {
                let mut config = Config::load(dir)?;
                if !config.untrust(&name) {
                    bail!("no registered network named `{name}`");
                }
                config.save(dir)?;
                println!("removed `{name}`");
                Ok(())
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(effective: Effective, uncertain: bool) -> Eval {
        Eval {
            effective,
            reason: "r".into(),
            uncertain,
            modeless: false,
        }
    }

    #[test]
    fn a_modeless_worker_reports_none_and_a_detecting_one_its_mode() {
        let mut e = eval(Effective::Home, false);
        assert_eq!(e.label(), "home");
        e.modeless = true;
        assert_eq!(e.label(), "none");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn without_detection_the_listen_address_decides_and_a_forced_setting_wins() {
        let dir = tempfile::tempdir().unwrap();
        let lan: IpAddr = "192.168.1.7".parse().unwrap();
        let any: IpAddr = "0.0.0.0".parse().unwrap();
        let (e, net, _) = evaluate(dir.path(), lan);
        assert!(net.is_none());
        assert_eq!((e.effective, e.modeless, e.uncertain), (Effective::Home, true, false));
        assert!(e.reason.contains("192.168.1.7"), "{}", e.reason);
        let (e, _, _) = evaluate(dir.path(), any);
        assert_eq!((e.effective, e.modeless), (Effective::Travel, true));
        assert!(e.reason.contains("wildcard"), "{}", e.reason);
        // A forced setting is a mode again, reported as itself.
        command(ModeCommand::Set { mode: "travel".into() }, dir.path()).unwrap();
        let (e, _, _) = evaluate(dir.path(), lan);
        assert_eq!((e.effective, e.modeless), (Effective::Travel, false));
        assert_eq!(e.label(), "travel");
        // There is nothing to register.
        let err = command(
            ModeCommand::Trust {
                action: TrustCommand::Add { name: "x".into() },
            },
            dir.path(),
        )
        .unwrap_err();
        assert!(!err.to_string().contains("macOS only"), "{err}");
        assert!(err.to_string().contains("--listen"), "{err}");
    }

    #[test]
    fn a_vanished_listen_address_is_detected_from_an_injected_interface_list() {
        let local: Vec<std::net::Ipv4Addr> = vec!["192.168.1.7".parse().unwrap(), "10.0.0.2".parse().unwrap()];
        let ip = |s: &str| -> IpAddr { s.parse().unwrap() };
        assert!(!listen_address_unassigned(ip("192.168.1.7"), &local));
        assert!(listen_address_unassigned(ip("192.168.1.20"), &local));
        assert!(listen_address_unassigned(ip("192.168.1.20"), &[]));
        // Wildcard, loopback and IPv6 are never "gone".
        assert!(!listen_address_unassigned(ip("0.0.0.0"), &local));
        assert!(!listen_address_unassigned(ip("127.0.0.1"), &local));
        assert!(!listen_address_unassigned(ip("::1"), &local));
        assert!(!listen_address_unassigned(ip("fe80::1"), &local));
        let msg = address_unavailable_message("192.168.1.20:7878".parse().unwrap());
        assert!(msg.contains("192.168.1.20:7878") && msg.contains("--listen") && msg.contains("never rebinds"));
        assert_eq!(ADDRESS_UNAVAILABLE, "address-unavailable");
    }

    #[test]
    fn the_unavailable_address_is_reported_once_a_minute_not_every_retry() {
        let start = std::time::Instant::now();
        let mut t = Throttle::new(Duration::from_secs(60));
        assert!(t.allow(start));
        for s in [5, 10, 30, 59] {
            assert!(!t.allow(start + Duration::from_secs(s)), "{s}s");
        }
        assert!(t.allow(start + Duration::from_secs(60)));
        assert!(!t.allow(start + Duration::from_secs(65)));
        t.reset();
        assert!(t.allow(start + Duration::from_secs(66)));
    }

    #[test]
    fn a_foreign_network_closes_at_once() {
        let mut misses = 0;
        let out = settle(
            &eval(Effective::Home, false),
            eval(Effective::Travel, false),
            &mut misses,
        );
        assert_eq!(out.map(|e| e.effective), Some(Effective::Travel));
    }

    #[test]
    fn a_failed_probe_at_home_needs_three_misses_in_a_row() {
        let home = eval(Effective::Home, false);
        let mut misses = 0;
        assert_eq!(settle(&home, eval(Effective::Travel, true), &mut misses), None);
        assert_eq!(settle(&home, eval(Effective::Travel, true), &mut misses), None);
        assert!(settle(&home, eval(Effective::Travel, true), &mut misses).is_some());
    }

    #[test]
    fn a_recovered_probe_resets_the_count() {
        let home = eval(Effective::Home, false);
        let mut misses = 0;
        assert_eq!(settle(&home, eval(Effective::Travel, true), &mut misses), None);
        assert!(settle(&home, eval(Effective::Home, false), &mut misses).is_some());
        assert_eq!(misses, 0);
        assert_eq!(settle(&home, eval(Effective::Travel, true), &mut misses), None);
        assert_eq!(settle(&home, eval(Effective::Travel, true), &mut misses), None);
    }

    #[test]
    fn opening_is_never_delayed() {
        let mut misses = 2;
        let out = settle(
            &eval(Effective::Travel, false),
            eval(Effective::Home, false),
            &mut misses,
        );
        assert_eq!(out.map(|e| e.effective), Some(Effective::Home));
    }
}
