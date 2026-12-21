//! Shared domain models for Jumbox Build Bridge.
//!
//! This crate is dependency-light and platform independent so that the CLI,
//! the desktop client and the headless agent can all share it.

pub mod disk;
pub mod error;
pub mod ids;
pub mod model;
pub mod paths;
pub mod state;
pub mod time_util;

pub use error::{ErrorCode, ErrorInfo};
pub use ids::{ClientId, JobId};
pub use model::{BuildNumberSpec, EXPORT_IOS_TIMEOUT, Framework, LogLevel, Platform, Target};
pub use state::JobState;
