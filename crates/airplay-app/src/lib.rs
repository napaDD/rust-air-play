//! Application configuration helpers and decoder/pipeline assembly for `airplay-app`.

#![forbid(unsafe_code)]

pub mod updater;

use std::sync::Arc;

use airplay_core::VolumeControl;
#[cfg(feature = "openh264")]
use airplay_media::OpenH264Decoder;
use airplay_media::VideoDecoder;
#[cfg(feature = "ffmpeg")]
use airplay_media::{AudioDecoder, AudioOutput, FfmpegAudioDecoder, FfmpegVideoDecoder};
#[cfg(any(feature = "ffmpeg", feature = "openh264"))]
use anyhow::Context;
use anyhow::Result;
#[cfg(not(all(feature = "ffmpeg", feature = "openh264")))]
use anyhow::bail;
use clap::ValueEnum;
#[cfg(all(not(feature = "ffmpeg"), feature = "openh264"))]
use tracing::info;
#[cfg(feature = "ffmpeg")]
use tracing::{info, warn};

/// Video decoder backend selection from the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DecoderChoice {
    /// Prefer FFmpeg D3D11VA on Windows with OpenH264 fallback when compiled in.
    Auto,
    /// Force FFmpeg video decoder.
    Ffmpeg,
    /// Force OpenH264 software video decoder.
    Openh264,
}

/// Advertised display quality preset shown to the AirPlay sender in `/info`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum QualityPreset {
    /// Balanced 1080p at 60 fps (`1920x1080 @ 60`).
    Balanced,
    /// Opt-in 4K UHD at 60 fps (`3840x2160 @ 60`).
    #[value(name = "4k")]
    Uhd4k,
    /// Low-bandwidth 720p at 30 fps (`1280x720 @ 30`).
    Low,
}

impl QualityPreset {
    /// Returns `(display_width, display_height, refresh_rate)` for this preset.
    #[must_use]
    pub const fn display_settings(self) -> (u32, u32, u32) {
        match self {
            Self::Balanced => (1920, 1080, 60),
            Self::Uhd4k => (3840, 2160, 60),
            Self::Low => (1280, 720, 30),
        }
    }

    /// Resolves the effective display parameters given `--quality`, `--4k`, and optional overrides.
    #[must_use]
    pub fn resolve_display(
        self,
        uhd_4k: bool,
        width_override: Option<u32>,
        height_override: Option<u32>,
        fps_override: Option<u32>,
    ) -> (u32, u32, u32) {
        let effective = if uhd_4k { Self::Uhd4k } else { self };
        let (base_w, base_h, base_fps) = effective.display_settings();
        (
            width_override.unwrap_or(base_w),
            height_override.unwrap_or(base_h),
            fps_override.unwrap_or(base_fps),
        )
    }
}

/// Builds a `tracing_subscriber` filter string from `--log-level`.
#[must_use]
pub fn build_filter_spec(log_level: &str) -> String {
    if log_level.contains('=') || log_level.contains(',') {
        log_level.to_owned()
    } else {
        let lvl = log_level.trim();
        format!(
            "warn,airplay_core={lvl},airplay_fairplay={lvl},airplay_protocol={lvl},airplay_media={lvl},airplay_ui={lvl},airplay_app={lvl}"
        )
    }
}

/// Instantiates the requested [`VideoDecoder`] according to enabled compile-time features.
pub fn create_video_decoder(choice: DecoderChoice) -> Result<Box<dyn VideoDecoder>> {
    match choice {
        DecoderChoice::Auto => create_auto_decoder(),
        DecoderChoice::Ffmpeg => create_ffmpeg_decoder(),
        DecoderChoice::Openh264 => create_openh264_decoder(),
    }
}

fn create_auto_decoder() -> Result<Box<dyn VideoDecoder>> {
    #[cfg(all(feature = "ffmpeg", feature = "openh264"))]
    {
        match FfmpegVideoDecoder::new(true) {
            Ok(dec) => Ok(Box::new(dec)),
            Err(err) => {
                warn!(error = %err, "FFmpeg decoder init failed; falling back to OpenH264");
                Ok(Box::new(OpenH264Decoder::new().context(
                    "failed to initialize fallback OpenH264 decoder",
                )?))
            }
        }
    }
    #[cfg(all(feature = "ffmpeg", not(feature = "openh264")))]
    {
        create_ffmpeg_decoder()
    }
    #[cfg(all(not(feature = "ffmpeg"), feature = "openh264"))]
    {
        create_openh264_decoder()
    }
    #[cfg(all(not(feature = "ffmpeg"), not(feature = "openh264")))]
    {
        bail!("no video decoder backend enabled (enable `ffmpeg` or `openh264` feature)")
    }
}

fn create_ffmpeg_decoder() -> Result<Box<dyn VideoDecoder>> {
    #[cfg(feature = "ffmpeg")]
    {
        Ok(Box::new(
            FfmpegVideoDecoder::new(true).context("failed to initialize FFmpeg video decoder")?,
        ))
    }
    #[cfg(not(feature = "ffmpeg"))]
    {
        bail!("FFmpeg video decoder is disabled at compile time (enable `ffmpeg` feature)")
    }
}

fn create_openh264_decoder() -> Result<Box<dyn VideoDecoder>> {
    #[cfg(feature = "openh264")]
    {
        Ok(Box::new(
            OpenH264Decoder::new().context("failed to initialize OpenH264 decoder")?,
        ))
    }
    #[cfg(not(feature = "openh264"))]
    {
        bail!("OpenH264 decoder is disabled at compile time (enable `openh264` feature)")
    }
}

/// Opens default audio output and creates the matching [`AudioDecoder`] when enabled.
pub fn setup_audio_pipeline(
    no_audio: bool,
    volume: Arc<VolumeControl>,
) -> Option<(Box<dyn AudioDecoder>, AudioOutput)> {
    #[cfg(feature = "ffmpeg")]
    {
        if no_audio {
            info!("audio output disabled via --no-audio");
            return None;
        }
        match AudioOutput::open_default_with_volume(volume) {
            Ok(output) => match FfmpegAudioDecoder::new(output.sample_rate(), output.channels()) {
                Ok(decoder) => Some((Box::new(decoder), output)),
                Err(err) => {
                    warn!(error = %err, "failed to initialize FFmpeg audio decoder; continuing video-only");
                    None
                }
            },
            Err(err) => {
                warn!(error = %err, "failed to open default audio output; continuing video-only");
                None
            }
        }
    }
    #[cfg(not(feature = "ffmpeg"))]
    {
        let _ = volume;
        if no_audio {
            info!("audio output disabled via --no-audio");
        } else {
            tracing::warn!("audio decoding requires the `ffmpeg` feature; continuing video-only");
        }
        None
    }
}

#[cfg(not(feature = "ffmpeg"))]
pub use airplay_media::{AudioDecoder, AudioOutput};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_preset_defaults_to_1080p60_and_supports_opt_in_4k() {
        assert_eq!(QualityPreset::Balanced.display_settings(), (1920, 1080, 60));
        assert_eq!(QualityPreset::Uhd4k.display_settings(), (3840, 2160, 60));
        assert_eq!(QualityPreset::Low.display_settings(), (1280, 720, 30));

        assert_eq!(
            QualityPreset::Balanced.resolve_display(true, None, None, None),
            (3840, 2160, 60)
        );
        assert_eq!(
            QualityPreset::Balanced.resolve_display(false, Some(2560), Some(1440), Some(120)),
            (2560, 1440, 120)
        );
    }
}
