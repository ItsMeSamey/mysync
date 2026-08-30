use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid Hyperdrive path: {0}")]
    InvalidPath(String),
    #[error("entry is a symbolic link: {0}")]
    IsSymlink(String),
    #[error("symbolic link recursion limit exceeded")]
    SymlinkLoop,
    #[error("blob blocks are not available")]
    BlockNotAvailable,
    #[error("invalid Hyperblobs block map: {0}")]
    InvalidBlockMap(String),
    #[error("invalid Hyperdrive version: {0}")]
    InvalidVersion(String),
    #[error("Hyperdrive batch is closed")]
    BatchClosed,
    #[error("operation requires the main Hyperdrive session")]
    MainSessionRequired,
    #[error("mirror destination must be writable")]
    MirrorDestinationReadOnly,
    #[error("Hyperdrive monitor is closed")]
    MonitorClosed,
    #[error("drive storage already contains incompatible data: {0}")]
    Incompatible(PathBuf),
    #[error("replication error: {0}")]
    Replication(String),
    #[error("resource limit exceeded: {0}")]
    ResourceLimit(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Hypercore error: {0}")]
    Hypercore(#[from] hypercore::HypercoreError),
    #[error("Hyperbee error: {0}")]
    Hyperbee(#[from] hyperbee::HyperbeeError),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
