//! Private-CA TLS for the agent.
//!
//! On first start the agent creates a CA and a server certificate under
//! `<root>/tls/`. Clients never trust the system store for this worker: they
//! pin the CA, whose SHA-256 fingerprint the operator reads from the worker
//! (`jbb-agent pair-code create`) and types when pairing.

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

const CA_CERT: &str = "ca.pem";
const CA_KEY: &str = "ca.key";
const SERVER_CERT: &str = "server.pem";
const SERVER_KEY: &str = "server.key";
const SERVER_META: &str = "server.meta";
const CA_VALID_DAYS: i64 = 3650;
const LEAF_VALID_DAYS: i64 = 730;
/// Re-issue the server certificate after this many days (the CA, and so every
/// client pin, stays the same).
const LEAF_RENEW_DAYS: i64 = 365;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PENDING_HANDSHAKES: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("tls i/o error: {0}")]
    Io(#[from] io::Error),
    #[error("certificate error: {0}")]
    Cert(String),
}

fn cert_err(e: impl std::fmt::Display) -> TlsError {
    TlsError::Cert(e.to_string())
}

#[derive(Clone)]
pub struct TlsMaterial {
    /// PEM of the private CA that clients must pin.
    pub ca_pem: String,
    /// Lowercase hex SHA-256 of the CA certificate (DER).
    pub ca_fingerprint: String,
    config: Arc<ServerConfig>,
}

impl std::fmt::Debug for TlsMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsMaterial")
            .field("ca_fingerprint", &self.ca_fingerprint)
            .finish_non_exhaustive()
    }
}

/// SHA-256 fingerprint (lowercase hex) of the first certificate in `pem`.
pub fn pem_fingerprint(pem: &str) -> Result<String, TlsError> {
    jbb_security::pem_fingerprint(pem).map_err(cert_err)
}

fn ca_params() -> Result<CertificateParams, TlsError> {
    let mut params = CertificateParams::new(Vec::<String>::new()).map_err(cert_err)?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "Jumbox Build Bridge worker CA");
    dn.push(DnType::OrganizationName, "Jumbox Build Bridge");
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    Ok(params)
}

/// Owner-only file (0600 on Unix, a protected owner-only ACL on Windows).
fn write_private(path: &Path, data: &str) -> io::Result<()> {
    jbb_signing::write_private(path, data.as_bytes()).map_err(|e| match e {
        jbb_signing::SigningError::Io(e) => e,
        other => io::Error::other(other.to_string()),
    })
}

fn normalized_sans(extra: &[String]) -> Vec<String> {
    let mut sans: Vec<String> = ["localhost", "127.0.0.1", "::1"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for e in extra {
        let e = e.trim();
        if !e.is_empty() && !sans.iter().any(|s| s == e) {
            sans.push(e.to_string());
        }
    }
    sans.sort();
    sans
}

fn san_type(s: &str) -> Result<SanType, TlsError> {
    match s.parse::<IpAddr>() {
        Ok(ip) => Ok(SanType::IpAddress(ip)),
        Err(_) if !is_dns_name(s) => Err(cert_err(format!("invalid host name `{s}`"))),
        Err(_) => Ok(SanType::DnsName(
            s.try_into().map_err(|e| cert_err(format!("invalid name `{s}`: {e}")))?,
        )),
    }
}

fn is_dns_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|l| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn now_unix() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// What the current server certificate covers (read from the metadata written when it was issued).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsInfo {
    pub sans: Vec<String>,
    pub issued_unix: i64,
    pub expires_unix: i64,
}

impl TlsMaterial {
    /// Loads (or creates) only the CA. Used for printing the fingerprint without
    /// touching the server certificate of a running agent.
    pub fn ca_fingerprint(dir: &Path) -> Result<String, TlsError> {
        let (pem, _) = Self::ensure_ca(dir)?;
        pem_fingerprint(&pem)
    }

    /// Reads what the server certificate in `dir` covers; `None` when none was issued yet.
    pub fn describe(dir: &Path) -> Option<TlsInfo> {
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(SERVER_META)).ok()?).ok()?;
        let sans = meta["sans"]
            .as_array()?
            .iter()
            .filter_map(|s| s.as_str().map(str::to_string))
            .collect();
        let issued_unix = meta["issued_unix"].as_i64()?;
        Some(TlsInfo {
            sans,
            issued_unix,
            expires_unix: issued_unix + LEAF_VALID_DAYS * 86_400,
        })
    }

    fn ensure_ca(dir: &Path) -> Result<(String, KeyPair), TlsError> {
        std::fs::create_dir_all(dir)?;
        jbb_signing::restrict_dir(dir).map_err(|e| io::Error::other(e.to_string()))?;
        let ca_cert_path = dir.join(CA_CERT);
        let ca_key_path = dir.join(CA_KEY);

        Ok(if ca_cert_path.exists() && ca_key_path.exists() {
            let key = KeyPair::from_pem(&std::fs::read_to_string(&ca_key_path)?).map_err(cert_err)?;
            (std::fs::read_to_string(&ca_cert_path)?, key)
        } else {
            let key = KeyPair::generate().map_err(cert_err)?;
            let mut params = ca_params()?;
            params.not_before = time::OffsetDateTime::now_utc() - time::Duration::days(1);
            params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(CA_VALID_DAYS);
            let cert = params.self_signed(&key).map_err(cert_err)?;
            write_private(&ca_key_path, &key.serialize_pem())?;
            std::fs::write(&ca_cert_path, cert.pem())?;
            // A new CA invalidates any previous server certificate.
            let _ = std::fs::remove_file(dir.join(SERVER_META));
            (cert.pem(), key)
        })
    }

    /// Loads the CA and server certificate from `dir`, creating or renewing them as needed.
    /// `extra_sans` are additional DNS names / IPs the server certificate must cover.
    pub fn load_or_create(dir: &Path, extra_sans: &[String]) -> Result<Self, TlsError> {
        let (ca_pem, ca_key) = Self::ensure_ca(dir)?;

        let sans = normalized_sans(extra_sans);
        let want_meta = |issued: i64| serde_json::json!({ "sans": sans, "issued_unix": issued }).to_string();
        let meta_ok = std::fs::read_to_string(dir.join(SERVER_META))
            .ok()
            .and_then(|m| serde_json::from_str::<serde_json::Value>(&m).ok())
            .is_some_and(|m| {
                m["sans"] == serde_json::json!(sans)
                    && m["issued_unix"]
                        .as_i64()
                        .is_some_and(|t| now_unix() - t < LEAF_RENEW_DAYS * 86_400)
            });
        if !(meta_ok && dir.join(SERVER_CERT).exists() && dir.join(SERVER_KEY).exists()) {
            let issuer = Issuer::new(ca_params()?, &ca_key);
            let leaf_key = KeyPair::generate().map_err(cert_err)?;
            let mut params = CertificateParams::new(Vec::<String>::new()).map_err(cert_err)?;
            params.subject_alt_names = sans.iter().map(|s| san_type(s)).collect::<Result<_, _>>()?;
            let mut dn = DistinguishedName::new();
            dn.push(DnType::CommonName, "Jumbox Build Bridge worker");
            params.distinguished_name = dn;
            params.is_ca = IsCa::NoCa;
            params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            params.not_before = time::OffsetDateTime::now_utc() - time::Duration::days(1);
            params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(LEAF_VALID_DAYS);
            let leaf = params.signed_by(&leaf_key, &issuer).map_err(cert_err)?;
            write_private(&dir.join(SERVER_KEY), &leaf_key.serialize_pem())?;
            std::fs::write(dir.join(SERVER_CERT), leaf.pem())?;
            std::fs::write(dir.join(SERVER_META), want_meta(now_unix()))?;
            tracing::info!(sans = ?sans, "issued server certificate");
        }

        let chain = CertificateDer::pem_file_iter(dir.join(SERVER_CERT))
            .map_err(cert_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(cert_err)?;
        let key = PrivateKeyDer::from_pem_file(dir.join(SERVER_KEY)).map_err(cert_err)?;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(cert_err)?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(cert_err)?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let ca_fingerprint = pem_fingerprint(&ca_pem)?;
        Ok(Self {
            ca_pem,
            ca_fingerprint,
            config: Arc::new(config),
        })
    }

    pub fn acceptor(&self) -> TlsAcceptor {
        TlsAcceptor::from(Arc::clone(&self.config))
    }
}

/// An axum listener that terminates TLS. Handshakes run in their own tasks
/// (bounded, with a timeout) so a stalled client cannot block `accept`.
pub struct TlsListener {
    rx: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl TlsListener {
    pub fn new(tcp: TcpListener, acceptor: TlsAcceptor) -> io::Result<Self> {
        let local = tcp.local_addr()?;
        let (tx, rx) = mpsc::channel(MAX_PENDING_HANDSHAKES);
        let slots = Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES));
        let task = tokio::spawn(async move {
            loop {
                let (stream, peer) = match tcp.accept().await {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(error = %e, "accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
                    continue; // too many half-open handshakes: drop the new connection
                };
                let acceptor = acceptor.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                        Ok(Ok(tls)) => {
                            let _ = tx.send((tls, peer)).await;
                        }
                        Ok(Err(e)) => tracing::debug!(%peer, error = %e, "tls handshake failed"),
                        Err(_) => tracing::debug!(%peer, "tls handshake timed out"),
                    }
                });
            }
        });
        Ok(Self { rx, local, task })
    }
}

impl Drop for TlsListener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(v) => v,
            // The accept task only ends when the listener is dropped.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_reuses_and_renews_material() {
        let dir = tempfile::tempdir().unwrap();
        let a = TlsMaterial::load_or_create(dir.path(), &[]).unwrap();
        assert_eq!(a.ca_fingerprint.len(), 64);
        assert_eq!(pem_fingerprint(&a.ca_pem).unwrap(), a.ca_fingerprint);
        let leaf1 = std::fs::read(dir.path().join(SERVER_CERT)).unwrap();

        // Same inputs: nothing is regenerated.
        let b = TlsMaterial::load_or_create(dir.path(), &[]).unwrap();
        assert_eq!(a.ca_fingerprint, b.ca_fingerprint);
        assert_eq!(leaf1, std::fs::read(dir.path().join(SERVER_CERT)).unwrap());

        // New SAN: new leaf, same CA (so existing client pins stay valid).
        let c = TlsMaterial::load_or_create(dir.path(), &["build-mac.local".into(), "10.0.0.5".into()]).unwrap();
        assert_eq!(a.ca_fingerprint, c.ca_fingerprint);
        assert_ne!(leaf1, std::fs::read(dir.path().join(SERVER_CERT)).unwrap());
    }

    #[test]
    fn ca_only_lookup_does_not_issue_a_server_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let fp = TlsMaterial::ca_fingerprint(dir.path()).unwrap();
        assert!(!dir.path().join(SERVER_CERT).exists());
        assert_eq!(TlsMaterial::load_or_create(dir.path(), &[]).unwrap().ca_fingerprint, fp);
    }

    #[test]
    fn rejects_garbage_names() {
        let dir = tempfile::tempdir().unwrap();
        assert!(TlsMaterial::load_or_create(dir.path(), &["not a host name!".into()]).is_err());
    }
}
