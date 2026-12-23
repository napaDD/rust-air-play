//! Error types for `airplay-media`.

use thiserror::Error;

/// Errors returned by media decoding, audio output, and sink implementations.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MediaError {
    /// Underlying I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Decoder initialization or frame decoding failure.
    #[error("decoder error: {0}")]
    Decoder(String),

    /// Audio output device or playback stream failure.
    #[error("audio output error: {0}")]
    AudioOutput(String),

    /// Unsupported codec or pixel format.
    #[error("unsupported media format: {0}")]
    UnsupportedFormat(String),
}
