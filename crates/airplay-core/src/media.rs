//! Media packet types, session events, and the [`MediaSink`] trait.

use std::net::SocketAddr;

use crate::CoreError;

/// Video elementary stream codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    /// H.264 / AVC Annex-B stream.
    H264,
    /// H.265 / HEVC Annex-B stream.
    Hevc,
}

/// Audio stream codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    /// AAC Enhanced Low Delay (standard for AirPlay screen mirroring).
    AacEld,
    /// Standard AAC Low Complexity (`ct = 4`).
    AacLc,
    /// Apple Lossless Audio Codec.
    Alac,
    /// Uncompressed linear PCM.
    Pcm,
}

/// Negotiated audio stream parameters from RTSP `SETUP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioStreamParams {
    /// Sample rate in Hz (default `44_100`).
    pub sample_rate: u32,
    /// Channel count (default `2`).
    pub channels: u16,
    /// Samples per frame/packet (default `480` for AAC-ELD).
    pub frames_per_packet: u32,
}

impl Default for AudioStreamParams {
    fn default() -> Self {
        Self {
            sample_rate: 44_100,
            channels: 2,
            frames_per_packet: 480,
        }
    }
}

/// A decoded or decrypted elementary video packet ready for downstream decoding/dumping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoPacket {
    /// Presentation timestamp in microseconds.
    pub pts_us: u64,
    /// True when the packet contains codec configuration (e.g., SPS/PPS headers).
    pub is_config: bool,
    /// Video codec of `data`.
    pub codec: VideoCodec,
    /// Elementary stream bytes (Annex-B formatted for H.264/HEVC).
    pub data: Vec<u8>,
}

/// An audio frame packet from RAOP / AirTunes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    /// Presentation timestamp in microseconds.
    pub pts_us: u64,
    /// Audio codec of `data`.
    pub codec: AudioCodec,
    /// Negotiated audio stream parameters.
    pub params: AudioStreamParams,
    /// Raw or encoded audio frame bytes.
    pub data: Vec<u8>,
}

/// Adaptive streaming quality tier driven by live network telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityMode {
    /// Optimal network: maximum GPU sharpness and lowest audio prebuffer.
    #[default]
    High,
    /// Moderate jitter or 1-5% audio loss: disables sharpening, widens audio buffer.
    Balanced,
    /// Poor Wi-Fi (>5% loss or stalls): soft filtering, wide audio buffer, click-free underrun.
    Resilient,
}

/// Lifecycle and stream configuration events emitted by the AirPlay protocol layer.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// An iOS/macOS sender connected over RTSP.
    Connected {
        /// Peer socket address of the sender.
        client_addr: SocketAddr,
    },
    /// The video stream reported or updated its resolution/codec configuration.
    StreamConfigured {
        /// Frame width in pixels.
        width: u32,
        /// Frame height in pixels.
        height: u32,
        /// Video codec in use.
        codec: VideoCodec,
    },
    /// Periodic or transition-triggered network link quality telemetry.
    LinkQuality {
        /// Active adaptive quality mode.
        mode: QualityMode,
        /// Observed video stream bitrate in kbps.
        video_kbps: u32,
        /// Observed audio packet loss percentage (`0..=100`).
        audio_loss_pct: u8,
    },
    /// Volume was updated via AirPlay RTSP `SET_PARAMETER`.
    VolumeChanged {
        /// Reported AirPlay RTSP volume in dB (`-30.0..=0.0`, or `-144.0` for muted).
        volume_db: f32,
    },
    /// The mirroring session ended or disconnected.
    Disconnected,
}

/// Consumer of decrypted video/audio packets and session lifecycle events.
pub trait MediaSink: Send + Sync {
    /// Called when a video configuration or frame packet arrives.
    fn on_video(&self, packet: VideoPacket) -> Result<(), CoreError>;

    /// Called when an audio packet arrives.
    fn on_audio(&self, packet: AudioPacket) -> Result<(), CoreError>;

    /// Called when a session lifecycle or stream configuration event occurs.
    fn on_event(&self, event: SessionEvent) -> Result<(), CoreError>;
}
