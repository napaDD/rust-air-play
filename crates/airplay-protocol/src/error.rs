//! Error types for `airplay-protocol`.

use thiserror::Error;

/// Errors produced by the AirPlay discovery, control, cryptography, or media stream layers.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ProtocolError {
    /// Underlying socket or I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Binary property list serialization or deserialization error.
    #[error("plist error: {0}")]
    Plist(#[from] plist::Error),

    /// Propagated error from `airplay-core`.
    #[error("core error: {0}")]
    Core(#[from] airplay_core::CoreError),

    /// Propagated error from `airplay-fairplay`.
    #[cfg(feature = "fairplay")]
    #[error("FairPlay error: {0}")]
    FairPlay(#[from] airplay_fairplay::FairPlayError),

    /// Malformed or unsupported RTSP request/response.
    #[error("invalid RTSP message: {0}")]
    InvalidRtsp(String),

    /// Malformed mirror packet header or AVCC NAL unit framing.
    #[error("invalid stream packet: {0}")]
    InvalidPacket(String),

    /// Pairing, signature verification, or stream cipher error.
    #[error("cryptography error: {0}")]
    Crypto(String),

    /// mDNS service registration or shutdown error.
    #[error("mDNS error: {0}")]
    Mdns(String),

    /// FairPlay handshake or key decryption is unavailable in the configured handler.
    #[error("FairPlay handler unavailable: {0}")]
    FairPlayUnavailable(String),
}
