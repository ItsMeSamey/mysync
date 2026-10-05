use std::path::PathBuf;

/// Errors produced by the provider crate.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("an account already exists at {0}")]
    AccountExists(PathBuf),
    #[error("no account exists at {0}")]
    AccountMissing(PathBuf),
    #[error("invalid account: {0}")]
    InvalidAccount(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Hypercore error: {0}")]
    Hypercore(#[from] hypercore::HypercoreError),
}

pub type Result<T> = std::result::Result<T, Error>;
