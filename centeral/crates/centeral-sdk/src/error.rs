#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Centeral is not running")]
    NotRunning,
    #[error("Centeral is already running for this endpoint")]
    AlreadyRunning,
    #[error("invalid app id: {0}")]
    InvalidAppId(String),
    #[error("invalid resource id: {0}")]
    InvalidResourceId(String),
    #[error("Centeral rejected the request ({code}): {message}")]
    Rejected { code: String, message: String },
    #[error("IPC protocol error: {0}")]
    Protocol(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
