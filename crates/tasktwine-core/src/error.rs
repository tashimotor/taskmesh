//! Error types shared across TaskTwine crates.

use thiserror::Error;

/// Convenience result alias using [`TaskTwineError`].
pub type Result<T> = std::result::Result<T, TaskTwineError>;

/// Errors returned by TaskTwine core operations and provider implementations.
#[derive(Debug, Error)]
pub enum TaskTwineError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("TOML parse error: {0}")]
    TomlDe(#[from] toml::de::Error),

    #[error("TOML serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("authentication error: {0}")]
    Auth(String),

    #[error("HTTP error (status {status:?}): {message}")]
    Http {
        status: Option<u16>,
        message: String,
    },

    #[error("provider '{provider}' error: {message}")]
    Provider { provider: String, message: String },

    #[error("validation error: {0}")]
    Validation(String),

    #[error("elicitation required: {0}")]
    ElicitationRequired(String),

    #[error(
        "mass delete blocked in group '{group_id}': planned {planned} deletions out of {group_size} tasks"
    )]
    MassDeleteBlocked {
        group_id: String,
        planned: usize,
        group_size: usize,
    },

    #[error("not found: {0}")]
    NotFound(String),

    #[error("internal error: {0}")]
    Internal(String),
}
