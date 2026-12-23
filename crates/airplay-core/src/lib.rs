//! Core configuration, error types, and media sink abstractions for the AirPlay receiver.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod config;
pub mod error;
pub mod frame;
pub mod media;
pub mod volume;

pub use config::DeviceConfig;
pub use error::CoreError;
pub use frame::{ColorRange, ColorSpace, DecodedVideoFrame, FramePlanes, PixelFormat};
pub use media::{
    AudioCodec, AudioPacket, AudioStreamParams, MediaSink, QualityMode, SessionEvent, VideoCodec,
    VideoPacket,
};
pub use volume::VolumeControl;
