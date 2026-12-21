//! Pairing with a worker over TLS using a pinned private CA.
//!
//! Trust model: the operator reads the CA fingerprint on the worker
//! (`jbb-agent pair-code create`) and gives it, with the one-time code, to this
//! client. The CA is downloaded over an *unverified* connection, but is only
//! accepted if its fingerprint matches; the code and the token travel exclusively
//! over a connection that trusts nothing but that CA.

use crate::{ApiClient, ClientError, Result};
use jbb_protocol::{API_PREFIX, CaResponse, PairProofRequest, PairProofResponse, PairRequest, PairResponse};
use reqwest::Method;
use std::time::Duration;

#[derive(Clone)]
pub struct Paired {
    pub ca_pem: String,
    pub fingerprint: String,
    pub token: String,
    pub client_id: String,
    pub client_name: String,
    pub worker_name: String,
}

impl std::fmt::Debug for Paired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Paired")
            .field("fingerprint", &self.fingerprint)
            .field("client_name", &self.client_name)
            .field("worker_name", &self.worker_name)
            .field("token", &"***")
            .finish()
    }
}

fn transport(e: reqwest::Error) -> ClientError {
    crate::transport_error(e)
}

fn require_https(url: &str) -> Result<String> {
    let base = url.trim_end_matches('/');
    if base.starts_with("https://") {
        Ok(base.to_string())
    } else {
        Err(ClientError::InvalidInput(
            "pairing needs an https:// worker URL (start the agent with TLS enabled)".into(),
        ))
    }
}

/// Downloads the worker's CA certificate **without verifying the connection**.
/// Nothing secret is sent; the result must be checked against a fingerprint
/// obtained out-of-band before it is trusted.
pub async fn fetch_ca(url: &str) -> Result<String> {
    let base = require_https(url)?;
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .tls_danger_accept_invalid_certs(true)
        .build()
        .map_err(transport)?;
    let response = http
        .request(Method::GET, format!("{base}{API_PREFIX}/pair/ca"))
        .send()
        .await
        .map_err(transport)?;
    if !response.status().is_success() {
        return Err(ClientError::Unexpected(format!(
            "worker answered HTTP {} for the CA request",
            response.status()
        )));
    }
    let body = response
        .json::<CaResponse>()
        .await
        .map_err(|e| ClientError::Unexpected(e.to_string()))?;
    Ok(body.ca_pem)
}

/// Pins the worker CA by fingerprint, then redeems the pairing code.
pub async fn pair(url: &str, expected_fingerprint: &str, code: &str) -> Result<Paired> {
    let expected = jbb_security::normalize_fingerprint(expected_fingerprint)
        .ok_or_else(|| ClientError::InvalidInput("fingerprint must be 64 hex characters (colons allowed)".into()))?;
    let ca_pem = fetch_ca(url).await?;
    let actual = jbb_security::pem_fingerprint(&ca_pem)
        .map_err(|e| ClientError::Integrity(format!("worker sent an unusable CA certificate: {e}")))?;
    if actual != expected {
        return Err(ClientError::Integrity(format!(
            "CA fingerprint mismatch: the worker presented {actual}, expected {expected}. \
             Do not continue unless you can explain the difference."
        )));
    }
    // From here on only the pinned CA is trusted.
    let base = require_https(url)?;
    let api = ApiClient::with_ca(&base, "jbb_unused", Some(&ca_pem))?;
    let response: PairResponse = api
        .json_anonymous(
            Method::POST,
            "/pair",
            Some(&PairRequest {
                code: code.trim().to_string(),
            }),
        )
        .await?;
    Ok(Paired {
        ca_pem,
        fingerprint: actual,
        token: response.token,
        client_id: response.client_id.to_string(),
        client_name: response.client_name,
        worker_name: response.worker_name,
    })
}

/// Pairs with just the one-time code the worker printed (`XXXX-XXXX`).
///
/// The CA is fetched over an unverified connection, but trusted only if the worker then proves it knows
/// the code **for that exact CA fingerprint** (HMAC keyed by a scrypt of the code), and the code itself is
/// never sent. A man in the middle presenting another CA cannot produce that proof, so no fingerprint has
/// to be compared or typed.
pub async fn pair_with_code(url: &str, code: &str) -> Result<Paired> {
    let normalized = jbb_security::normalize_pairing_code(code)
        .ok_or_else(|| ClientError::InvalidInput("the pairing code looks like XXXX-XXXX (8 letters/digits)".into()))?;
    let base = require_https(url)?;
    let key = tokio::task::spawn_blocking(move || jbb_security::hash_pairing_code(&normalized))
        .await
        .map_err(|e| ClientError::Unexpected(e.to_string()))?;
    let ca_pem = fetch_ca(url).await?;
    let fingerprint = jbb_security::pem_fingerprint(&ca_pem)
        .map_err(|e| ClientError::Integrity(format!("worker sent an unusable CA certificate: {e}")))?;
    let nonce = jbb_security::pairing_nonce().map_err(|e| ClientError::Unexpected(e.to_string()))?;
    let proof = jbb_security::pairing_proof(&key, "client", &fingerprint, &nonce);
    // Only the fetched CA is trusted from here on; if it is not the worker's, the worker never sees the proof.
    let api = ApiClient::with_ca(&base, "jbb_unused", Some(&ca_pem))?;
    let response: PairProofResponse = api
        .json_anonymous(
            Method::POST,
            "/pair/proof",
            Some(&PairProofRequest {
                nonce: nonce.clone(),
                proof,
            }),
        )
        .await?;
    if !jbb_security::verify_pairing_proof(&key, "server", &fingerprint, &nonce, &response.server_proof) {
        return Err(ClientError::Integrity(
            "the worker could not prove it knows the pairing code; this may not be your worker. Do not continue."
                .into(),
        ));
    }
    Ok(Paired {
        ca_pem,
        fingerprint,
        token: response.token,
        client_id: response.client_id.to_string(),
        client_name: response.client_name,
        worker_name: response.worker_name,
    })
}
