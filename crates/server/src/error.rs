use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jbb_core::{ClientId, ErrorCode};
use jbb_database::DbError;
use jbb_protocol::ErrorEnvelope;
use serde_json::Value;

/// An API error rendered as the standard `{code,message,stage,retryable,details}` envelope.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub envelope: ErrorEnvelope,
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn new(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            status,
            envelope: ErrorEnvelope {
                code: code.as_str().to_string(),
                message: message.into(),
                stage: None,
                retryable: code.retryable(),
                details: None,
            },
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.envelope.details = Some(details);
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, ErrorCode::InvalidInput, message)
    }

    pub fn unprocessable(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
    }

    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "missing or invalid credentials",
        )
    }

    /// `client` lacks access; the message carries the command that gives it access to `grant_project`.
    pub fn forbidden(reason: impl std::fmt::Display, client: ClientId, grant_project: &str) -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            ErrorCode::Forbidden,
            format!("{reason}. On the Mac run: jbb-agent access grant {client} {grant_project}"),
        )
    }

    /// Something `client` asked for is used by other clients' projects. They are not named: the
    /// client cannot see them, so only the operator looks them up and decides.
    pub fn held_by_others(reason: impl std::fmt::Display, client: ClientId) -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            ErrorCode::Forbidden,
            format!(
                "{reason}. On the Mac `jbb-agent access list` shows those projects; if client {client} should \
                 have access to one (including its artifacts and releases), run: jbb-agent access grant"
            ),
        )
    }

    pub fn no_project_access(client: ClientId, project_id: &str) -> Self {
        Self::forbidden(
            format!("client {client} has no access to project `{project_id}`"),
            client,
            project_id,
        )
    }

    pub fn not_found(what: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, ErrorCode::NotFound, format!("{what} not found"))
    }
}

impl From<DbError> for ApiError {
    fn from(err: DbError) -> Self {
        match err {
            DbError::NotFound(what) => Self::not_found(what),
            DbError::Conflict { code, message } => Self::new(StatusCode::CONFLICT, code, message),
            DbError::InvalidTransition { .. } | DbError::StateConflict { .. } => {
                Self::new(StatusCode::CONFLICT, ErrorCode::InvalidTransition, err.to_string())
            }
            other => {
                // Never leak internals (paths, SQL) to clients.
                tracing::error!(error = %other, "internal database error");
                Self::new(StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal, "internal error")
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(self.envelope)).into_response();
        if self.status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert("www-authenticate", axum::http::HeaderValue::from_static("Bearer"));
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_platform_is_422() {
        let e = ApiError::unprocessable(ErrorCode::UnsupportedPlatform, "no android worker");
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(e.envelope.code, "unsupported_platform");
    }
}
