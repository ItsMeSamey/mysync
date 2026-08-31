use compact_encoding::EncodingError;
use thiserror::Error;

use crate::Store;

/// Common error type for the hypercore interface
#[derive(Error, Debug)]
pub enum HypercoreError {
    /// Bad argument
    #[error("Bad argument. {context}")]
    BadArgument {
        /// Context for the error
        context: String,
    },
    /// Not writable
    #[error("Hypercore not writable")]
    NotWritable,
    /// Invalid signature
    #[error("Given signature was invalid. {context}")]
    InvalidSignature {
        /// Context for the error
        context: String,
    },
    /// Invalid checksum
    #[error("Invalid checksum. {context}")]
    InvalidChecksum {
        /// Context for the error
        context: String,
    },
    /// Empty storage
    #[error("Empty storage: {store}.")]
    EmptyStorage {
        /// Store that was found empty
        store: Store,
    },
    /// Corrupt storage
    #[error("Corrupt storage: {store}.{}",
          .context.as_ref().map_or_else(String::new, |ctx| format!(" Context: {ctx}.")))]
    CorruptStorage {
        /// Store that was corrupt
        store: Store,
        /// Context for the error
        context: Option<String>,
    },
    /// Invalid operation
    #[error("Invalid operation. {context}")]
    InvalidOperation {
        /// Context for the error
        context: String,
    },
    /// Operation attempted on a closed session/core.
    #[error("Session closed. {context}")]
    SessionClosed {
        /// Context for the error.
        context: String,
    },
    /// Operation cannot continue because the session state was transferred.
    #[error("Session moved")]
    SessionMoved,
    /// Replication request exceeded its timeout.
    #[error("Request timeout")]
    RequestTimeout,
    /// Replication request was cancelled.
    #[error("Request cancelled")]
    RequestCancelled,
    /// A snapshot cannot safely read a block beyond its compatibility boundary.
    #[error("Snapshot not available. {context}")]
    SnapshotNotAvailable {
        /// Context for the unavailable snapshot read.
        context: String,
    },
    /// Compact/value decoding failed.
    #[error("Decoding error. {context}")]
    DecodingError {
        /// Context for the decoding failure.
        context: String,
    },
    /// Unexpected IO error occured
    #[error("Unrecoverable input/output error occured.{}",
          .context.as_ref().map_or_else(String::new, |ctx| format!(" {ctx}.")))]
    IO {
        /// Context for the error
        context: Option<String>,
        /// Original source error
        #[source]
        source: std::io::Error,
    },
}

impl HypercoreError {
    /// Stable Hypercore-JS-compatible error category.
    ///
    /// Rust callers normally match the enum directly, but exposing a code makes
    /// differential tests and FFI bindings able to compare the same observable
    /// error category used by Hypercore 11.
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadArgument { .. } => "BAD_ARGUMENT",
            Self::NotWritable => "SESSION_NOT_WRITABLE",
            Self::InvalidSignature { .. } => "INVALID_SIGNATURE",
            Self::InvalidChecksum { .. } => "INVALID_CHECKSUM",
            Self::EmptyStorage { .. } | Self::CorruptStorage { .. } | Self::IO { .. } => {
                "STORAGE_CONFLICT"
            }
            Self::InvalidOperation { .. } => "ASSERTION",
            Self::SessionClosed { .. } => "SESSION_CLOSED",
            Self::SessionMoved => "SESSION_MOVED",
            Self::RequestTimeout => "REQUEST_TIMEOUT",
            Self::RequestCancelled => "REQUEST_CANCELLED",
            Self::SnapshotNotAvailable { .. } => "SNAPSHOT_NOT_AVAILABLE",
            Self::DecodingError { .. } => "DECODING_ERROR",
        }
    }
}

impl From<std::io::Error> for HypercoreError {
    fn from(err: std::io::Error) -> Self {
        Self::IO {
            context: None,
            source: err,
        }
    }
}

impl From<EncodingError> for HypercoreError {
    fn from(err: EncodingError) -> Self {
        Self::DecodingError {
            context: err.to_string(),
        }
    }
}
