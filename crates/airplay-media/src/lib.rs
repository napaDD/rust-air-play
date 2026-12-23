//! Media decoders, lock-free audio playback, and capture/pipeline sinks.

#![deny(unsafe_code)]
#![deny(missing_docs)]

pub(crate) mod audio_output;
pub(crate) mod decoder;
pub(crate) mod error;
#[cfg(feature = "ffmpeg")]
pub(crate) mod ffmpeg_decoder;
pub(crate) mod file_sink;
#[cfg(feature = "openh264")]
pub(crate) mod openh264_decoder;
pub(crate) mod pipeline_sink;
pub(crate) mod tee_sink;
pub(crate) mod yuv;

pub use airplay_core::{
    ColorRange, ColorSpace, DecodedVideoFrame, FramePlanes, PixelFormat, QualityMode,
};
pub use audio_output::{
    AudioOutput, AudioOutputHandle, test_audio_handle, test_audio_handle_with_volume,
};
pub use decoder::{AudioDecoder, VideoDecoder};
pub use error::MediaError;
#[cfg(feature = "ffmpeg")]
pub use ffmpeg_decoder::{FfmpegAudioDecoder, FfmpegVideoDecoder};
pub use file_sink::H264FileSink;
#[cfg(feature = "openh264")]
pub use openh264_decoder::OpenH264Decoder;
pub use pipeline_sink::{MediaPipelineBuilder, VideoPipelineSink};
pub use tee_sink::TeeMediaSink;
