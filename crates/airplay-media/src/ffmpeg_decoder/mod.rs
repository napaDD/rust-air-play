//! FFmpeg hardware-accelerated (D3D11VA) video decoder and AAC-ELD/AAC-LC/ALAC/PCM audio decoder.

mod audio;
mod video;

use std::sync::OnceLock;

use crate::MediaError;

pub use audio::FfmpegAudioDecoder;
pub use video::FfmpegVideoDecoder;

static FFMPEG_INIT: OnceLock<Result<(), String>> = OnceLock::new();

pub(super) fn ensure_ffmpeg_init() -> Result<(), MediaError> {
    let res = FFMPEG_INIT.get_or_init(|| {
        ffmpeg_next::init().map_err(|err| format!("ffmpeg_next::init failed: {err}"))
    });
    match res {
        Ok(()) => Ok(()),
        Err(msg) => Err(MediaError::Decoder(msg.clone())),
    }
}
