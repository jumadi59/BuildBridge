use jbb_core::{ErrorCode, JobState};

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("{message}")]
    Conflict { code: ErrorCode, message: String },
    #[error("illegal transition {from} -> {to}")]
    InvalidTransition { from: JobState, to: JobState },
    #[error("job is in state {actual}, expected {expected}")]
    StateConflict { expected: JobState, actual: JobState },
    #[error("corrupt database value: {0}")]
    Corrupt(String),
    #[error("{0}")]
    Security(#[from] jbb_security::SecurityError),
}

pub type Result<T, E = DbError> = std::result::Result<T, E>;

impl DbError {
    pub fn conflict(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Conflict {
            code,
            message: message.into(),
        }
    }
}
