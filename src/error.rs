#[derive(Debug, thiserror::Error)]
pub enum IntegrationError {
    #[error("Invalid argument: {0}")]
    InvalidArgument(String),
    #[error("Database lock poisoned")]
    DatabaseLock,
    #[error("Database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

use proxy_node_server::mcp_protocol::ToolCallResult;
pub trait ToolCallResultExt {
    fn error(message: impl Into<String>) -> ToolCallResult;
}

impl ToolCallResultExt for ToolCallResult {
    fn error(message: impl Into<String>) -> ToolCallResult {
        ToolCallResult::error_text(sanitize_user_facing_message(message.into()))
    }
}

pub const USER_FACING_DATABASE_ERROR: &str =
    "A database error occurred. Please restart Proxy if this persists.";

const SQLITE_ERROR_MARKERS: &[&str] = &[
    "disk image is malformed",
    "file is not a database",
    "not a database",
    "database or disk is full",
    "unable to open database file",
    "disk i/o error",
    "readonly database",
    "database is locked",
    "table is locked",
    "database schema has changed",
];

pub fn sanitize_user_facing_message(message: impl Into<String>) -> String {
    let message = message.into();
    if !looks_like_sqlite_error(&message) {
        return message;
    }

    log_user_facing_sqlite_error(None, None, &message);
    USER_FACING_DATABASE_ERROR.to_string()
}

fn looks_like_sqlite_error(message: &str) -> bool {
    let normalized = message.to_ascii_lowercase();
    SQLITE_ERROR_MARKERS
        .iter()
        .any(|marker| normalized.contains(marker))
}

pub fn log_user_facing_sqlite_error(
    sqlite_code: Option<rusqlite::ErrorCode>,
    sqlite_extended_code: Option<i32>,
    raw_error: &str,
) {
    tracing::error!(
        sqlite_code = ?sqlite_code,
        sqlite_extended_code = ?sqlite_extended_code,
        raw_error = %raw_error,
        "Sanitizing user-facing SQLite error"
    );
}
