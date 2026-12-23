//! Composite [`MediaSink`] that fans out packets and session events to multiple downstream sinks.

use std::sync::Arc;

use airplay_core::{AudioPacket, CoreError, MediaSink, SessionEvent, VideoPacket};

/// Fans out [`MediaSink`] callbacks to an ordered list of downstream sinks.
pub struct TeeMediaSink {
    sinks: Vec<Arc<dyn MediaSink>>,
}

impl TeeMediaSink {
    /// Creates a new [`TeeMediaSink`] forwarding to all `sinks`.
    #[must_use]
    pub fn new(sinks: Vec<Arc<dyn MediaSink>>) -> Self {
        Self { sinks }
    }
}

impl MediaSink for TeeMediaSink {
    fn on_video(&self, packet: VideoPacket) -> Result<(), CoreError> {
        let Some((last, rest)) = self.sinks.split_last() else {
            return Ok(());
        };
        for sink in rest {
            sink.on_video(packet.clone())?;
        }
        last.on_video(packet)
    }

    fn on_audio(&self, packet: AudioPacket) -> Result<(), CoreError> {
        let Some((last, rest)) = self.sinks.split_last() else {
            return Ok(());
        };
        for sink in rest {
            sink.on_audio(packet.clone())?;
        }
        last.on_audio(packet)
    }

    fn on_event(&self, event: SessionEvent) -> Result<(), CoreError> {
        let Some((last, rest)) = self.sinks.split_last() else {
            return Ok(());
        };
        for sink in rest {
            sink.on_event(event.clone())?;
        }
        last.on_event(event)
    }
}
