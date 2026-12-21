use crate::AppState;
use crate::error::ApiError;
use axum::Extension;
use axum::extract::{Path, Request, State};
use axum::http::header::AUTHORIZATION;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use jbb_core::JobId;
use jbb_database::ClientRecord;
use std::collections::HashMap;

/// The authenticated client, available to handlers via request extensions.
#[derive(Clone, Debug)]
pub struct AuthedClient(pub ClientRecord);

fn bearer(req: &Request) -> Option<&str> {
    let value = req.headers().get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(token.trim())
}

pub async fn require_auth(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let Some(token) = bearer(&req) else {
        return ApiError::unauthorized().into_response();
    };
    match state.orchestrator.db().authenticate(token).await {
        Ok(Some(client)) => {
            req.extensions_mut().insert(AuthedClient(client));
            next.run(req).await
        }
        Ok(None) => {
            tracing::warn!("rejected request with an unknown or revoked token");
            ApiError::unauthorized().into_response()
        }
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// Guards every `/jobs/{id}...` route. A job of a project the client has no access to is
/// answered exactly like a job that does not exist.
pub async fn require_job_access(
    State(state): State<AppState>,
    Extension(AuthedClient(client)): Extension<AuthedClient>,
    Path(params): Path<HashMap<String, String>>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let id: JobId = params
        .get("id")
        .and_then(|raw| raw.parse().ok())
        .ok_or_else(|| ApiError::invalid("invalid job id"))?;
    let db = state.orchestrator.db();
    let job = db.get_job(id).await?;
    if !db.has_access(client.id, &job.project_id).await? {
        return Err(ApiError::not_found("job"));
    }
    Ok(next.run(req).await)
}
