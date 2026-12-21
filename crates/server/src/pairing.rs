//! Anonymous pairing endpoints (TLS only).
//!
//! `GET /pair/ca` hands out the CA certificate; the client verifies it against
//! the fingerprint the operator read from the worker, so this endpoint needs no
//! trust. `POST /pair` exchanges a single-use code for a client token.

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use jbb_core::ErrorCode;
use jbb_protocol::{CaResponse, PairProofRequest, PairProofResponse, PairRequest, PairResponse};
use std::time::{Duration, Instant};

const MAX_FAILURES: usize = 5;
const WINDOW: Duration = Duration::from_secs(60);

fn pairing_disabled() -> ApiError {
    ApiError::not_found("pairing (this worker is not serving TLS)")
}

pub async fn ca(State(st): State<AppState>) -> ApiResult<Json<CaResponse>> {
    let pem = st.ca_pem.as_ref().ok_or_else(pairing_disabled)?;
    Ok(Json(CaResponse {
        ca_pem: pem.to_string(),
    }))
}

/// Returns true when too many wrong codes were tried recently.
fn locked_out(st: &AppState) -> bool {
    let Ok(mut failures) = st.pair_failures.lock() else {
        return true;
    };
    let now = Instant::now();
    while failures.front().is_some_and(|t| now.duration_since(*t) > WINDOW) {
        failures.pop_front();
    }
    failures.len() >= MAX_FAILURES
}

fn record_failure(st: &AppState) {
    if let Ok(mut failures) = st.pair_failures.lock() {
        failures.push_back(Instant::now());
    }
}

pub async fn pair(State(st): State<AppState>, Json(req): Json<PairRequest>) -> ApiResult<Json<PairResponse>> {
    if st.ca_pem.is_none() {
        return Err(pairing_disabled());
    }
    if locked_out(&st) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::Unauthorized,
            "too many failed pairing attempts; wait a minute and try again",
        ));
    }
    match st.orchestrator.db().redeem_pairing_code(&req.code).await? {
        Some((client, token)) => Ok(Json(PairResponse {
            token,
            client_id: client.id,
            client_name: client.name,
            worker_name: st.worker_name.to_string(),
        })),
        None => {
            record_failure(&st);
            tracing::warn!("rejected pairing attempt with an invalid code");
            Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                ErrorCode::Unauthorized,
                "invalid, expired or already used pairing code",
            ))
        }
    }
}

/// Pairing by proof of the code (the code itself never crosses the network).
pub async fn pair_proof(
    State(st): State<AppState>,
    Json(req): Json<PairProofRequest>,
) -> ApiResult<Json<PairProofResponse>> {
    let ca_pem = st.ca_pem.as_ref().ok_or_else(pairing_disabled)?;
    if locked_out(&st) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::Unauthorized,
            "too many failed pairing attempts; wait a minute and try again",
        ));
    }
    let fingerprint = jbb_security::pem_fingerprint(ca_pem).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            format!("unusable CA certificate: {e}"),
        )
    })?;
    let db = st.orchestrator.db();
    let keys = db.pending_pairing_keys().await?;
    let matched = keys
        .iter()
        .find(|k| jbb_security::verify_pairing_proof(k, "client", &fingerprint, &req.nonce, &req.proof));
    let redeemed = match matched {
        Some(key) => db.redeem_pairing_key(key).await?.map(|r| (r, key.clone())),
        None => None,
    };
    match redeemed {
        Some(((client, token), key)) => Ok(Json(PairProofResponse {
            token,
            client_id: client.id,
            client_name: client.name,
            worker_name: st.worker_name.to_string(),
            server_proof: jbb_security::pairing_proof(&key, "server", &fingerprint, &req.nonce),
        })),
        None => {
            record_failure(&st);
            tracing::warn!("rejected pairing attempt with an invalid proof");
            Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                ErrorCode::Unauthorized,
                "invalid, expired or already used pairing code",
            ))
        }
    }
}
