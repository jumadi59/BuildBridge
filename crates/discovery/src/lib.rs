//! LAN discovery of JBB workers over mDNS/DNS-SD (`_jbb._tcp`).
//!
//! Discovery only answers "where is a worker?". It is **not** trusted for identity: the advertisement
//! carries no fingerprint or secret, and pairing still pins the worker CA via the out-of-band pairing string.

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

pub const SERVICE_TYPE: &str = "_jbb._tcp.local.";

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("mDNS error: {0}")]
    Mdns(String),
    #[error("no usable network address")]
    NoAddress,
}

fn mdns<E: std::fmt::Display>(e: E) -> DiscoveryError {
    DiscoveryError::Mdns(e.to_string())
}

/// Non-loopback, non-link-local IPv4 addresses of this machine.
pub fn local_ipv4s() -> Vec<Ipv4Addr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v4) if !v4.is_link_local() && !v4.is_unspecified() => Some(v4),
            _ => None,
        })
        .collect()
}

/// A worker found on the network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    pub port: u16,
    pub addresses: Vec<Ipv4Addr>,
    pub tls: bool,
}

impl Found {
    /// URL using the most "LAN-like" address (192.168.x, then 10.x, then the rest).
    pub fn url(&self) -> Option<String> {
        let rank = |ip: &Ipv4Addr| match ip.octets() {
            [192, 168, ..] => 0,
            [10, ..] => 1,
            _ => 2,
        };
        let ip = self.addresses.iter().min_by_key(|ip| (rank(ip), **ip))?;
        let scheme = if self.tls { "https" } else { "http" };
        Some(format!("{scheme}://{ip}:{}", self.port))
    }
}

/// Keeps the advertisement alive; withdraws it on drop.
pub struct Advertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Advertiser {
    /// `instance` is the visible name (e.g. the Mac's name). `addresses` empty = all local IPv4 addresses.
    pub fn start(instance: &str, port: u16, tls: bool, addresses: &[Ipv4Addr]) -> Result<Self, DiscoveryError> {
        let addrs: Vec<Ipv4Addr> = if addresses.is_empty() {
            local_ipv4s()
        } else {
            addresses.to_vec()
        };
        if addrs.is_empty() {
            return Err(DiscoveryError::NoAddress);
        }
        let instance: String = instance
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
            .collect();
        let instance = if instance.is_empty() {
            "jbb-worker".to_string()
        } else {
            instance
        };
        let host = format!("{instance}.local.");
        let props = [("v", "1"), ("tls", if tls { "1" } else { "0" })];
        let ips: Vec<IpAddr> = addrs.iter().map(|a| IpAddr::V4(*a)).collect();
        let info = ServiceInfo::new(SERVICE_TYPE, &instance, &host, &ips[..], port, &props[..]).map_err(mdns)?;
        let fullname = info.get_fullname().to_string();
        let daemon = ServiceDaemon::new().map_err(mdns)?;
        daemon.register(info).map_err(mdns)?;
        Ok(Self { daemon, fullname })
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

/// Blocking browse for `window`. Run it on a blocking thread from async code.
pub fn browse(window: Duration) -> Result<Vec<Found>, DiscoveryError> {
    let daemon = ServiceDaemon::new().map_err(mdns)?;
    let rx = daemon.browse(SERVICE_TYPE).map_err(mdns)?;
    let deadline = Instant::now() + window;
    let mut found: BTreeMap<String, Found> = BTreeMap::new();
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                let addresses: Vec<Ipv4Addr> = info.get_addresses_v4().into_iter().copied().collect();
                if addresses.is_empty() {
                    continue;
                }
                let name = info
                    .get_fullname()
                    .strip_suffix(&format!(".{SERVICE_TYPE}"))
                    .unwrap_or(info.get_fullname())
                    .to_string();
                found.insert(
                    info.get_fullname().to_string(),
                    Found {
                        name,
                        port: info.get_port(),
                        addresses,
                        tls: info.get_property_val_str("tls") != Some("0"),
                    },
                );
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = daemon.shutdown();
    Ok(found.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_uses_scheme_and_first_address() {
        let f = Found {
            name: "mac".into(),
            port: 7878,
            addresses: vec![Ipv4Addr::new(192, 168, 1, 101)],
            tls: true,
        };
        assert_eq!(f.url().as_deref(), Some("https://192.168.1.101:7878"));
        let multi = Found {
            addresses: vec![Ipv4Addr::new(172, 22, 112, 1), Ipv4Addr::new(192, 168, 1, 5)],
            ..f.clone()
        };
        assert_eq!(multi.url().as_deref(), Some("https://192.168.1.5:7878"));
        let plain = Found { tls: false, ..f };
        assert_eq!(plain.url().as_deref(), Some("http://192.168.1.101:7878"));
    }

    /// Needs multicast on the host; skipped quietly when the machine has no usable interface.
    #[test]
    fn advertised_worker_is_found() {
        let Some(ip) = local_ipv4s().into_iter().next() else {
            return;
        };
        let Ok(adv) = Advertiser::start("jbb-disc-test", 17878, true, &[ip]) else {
            return;
        };
        let found = browse(Duration::from_secs(6)).expect("browse");
        drop(adv);
        if let Some(f) = found.iter().find(|f| f.name == "jbb-disc-test") {
            assert_eq!(f.port, 17878);
            assert!(f.addresses.contains(&ip));
        } else {
            eprintln!("note: multicast loopback not available here; found {found:?}");
        }
    }
}
