//! Error types for `airplay-core`.

use thiserror::Error;

/// Core errors returned by configuration validation and media sink operations.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CoreError {
    /// Underlying I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Invalid receiver configuration.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    /// Failure while delivering packets or events to a [`crate::MediaSink`].
    #[error("media sink error: {0}")]
    Sink(String),
}
