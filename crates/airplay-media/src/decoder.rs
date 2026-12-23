//! Abstract video and audio decoder traits for `airplay-media`.

use airplay_core::{AudioPacket, DecodedVideoFrame, VideoPacket};

use crate::MediaError;

/// Decodes incoming Annex-B video packets into displayable frames.
pub trait VideoDecoder: Send {
    /// Feeds an elementary stream packet and returns zero or more decoded frames.
    fn decode(&mut self, packet: &VideoPacket) -> Result<Vec<DecodedVideoFrame>, MediaError>;

    /// Flushes any buffered frames at end-of-stream and leaves the decoder ready for reuse.
    fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, MediaError>;

    /// Resets internal decoder state between sessions.
    fn reset(&mut self) -> Result<(), MediaError>;
}

/// Decodes incoming compressed audio packets (e.g., AAC-ELD) into interleaved PCM f32 samples.
pub trait AudioDecoder: Send {
    /// Feeds an audio packet and returns interleaved PCM samples at the configured sample rate.
    fn decode(&mut self, packet: &AudioPacket) -> Result<Vec<f32>, MediaError>;

    /// Resets internal decoder state between sessions.
    fn reset(&mut self) -> Result<(), MediaError>;
}
