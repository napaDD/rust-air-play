//! Pure-Rust FairPlay v3 (`/fp-setup`) handshake and session key unwrapping.
//!
//! Extracted from `shairplay` (see `PROVENANCE.md`).

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod fairplay;
mod fairplay_blender;
mod fairplay_cipher;
mod fairplay_data;
mod fairplay_digest;

pub use fairplay::FairPlay;

/// Errors returned by the FairPlay v3 handshake and key unwrapping state machine.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum FairPlayError {
    /// Unsupported FairPlay protocol version byte (expected `0x03`).
    #[error("unsupported FairPlay version: 0x{0:02x}")]
    UnsupportedVersion(u8),

    /// Out-of-range FairPlay mode byte (expected `0..4`).
    #[error("invalid FairPlay mode: {0}")]
    InvalidMode(u8),

    /// Attempted to unwrap an `ekey` before M2 handshake completed.
    #[error("FairPlay handshake not complete")]
    HandshakeIncomplete,
}
