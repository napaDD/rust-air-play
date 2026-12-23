//! FFmpeg audio decoder supporting AAC-ELD, AAC-LC, ALAC, and PCM with resampling to device format.

use std::ptr;

use airplay_core::{AudioCodec, AudioPacket, AudioStreamParams};
use ffmpeg_next::codec::{self, Id};
use ffmpeg_next::ffi;
use ffmpeg_next::format;
use ffmpeg_next::software::resampling;
use ffmpeg_next::{ChannelLayout, Packet, frame};
use tracing::{debug, info};

use super::ensure_ffmpeg_init;
use crate::{AudioDecoder, MediaError};

struct ActiveAudioDecoder {
    codec: AudioCodec,
    params: AudioStreamParams,
    decoder: codec::decoder::Audio,
    resampler: Option<resampling::Context>,
}

/// FFmpeg audio decoder supporting AAC-ELD, AAC-LC, ALAC, and PCM with resampling to the playback device format.
pub struct FfmpegAudioDecoder {
    target_sample_rate: u32,
    target_channels: u16,
    active: Option<ActiveAudioDecoder>,
}

impl FfmpegAudioDecoder {
    /// Creates an audio decoder that outputs interleaved `f32` PCM at `(target_sample_rate, target_channels)`.
    pub fn new(target_sample_rate: u32, target_channels: u16) -> Result<Self, MediaError> {
        ensure_ffmpeg_init()?;
        Ok(Self {
            target_sample_rate,
            target_channels,
            active: None,
        })
    }

    fn init_decoder(
        &mut self,
        audio_codec: AudioCodec,
        params: AudioStreamParams,
    ) -> Result<(), MediaError> {
        let codec_id = match audio_codec {
            AudioCodec::AacEld | AudioCodec::AacLc => Id::AAC,
            AudioCodec::Alac => Id::ALAC,
            AudioCodec::Pcm => Id::PCM_S16LE,
        };
        let av_codec = codec::decoder::find(codec_id).ok_or_else(|| {
            MediaError::Decoder(format!(
                "FFmpeg audio decoder not found for {audio_codec:?}"
            ))
        })?;

        let sample_rate = params.sample_rate.max(1);
        let channels = params.channels.max(1);
        let mut ctx = codec::context::Context::new_with_codec(av_codec);
        // SAFETY: `ctx.as_mut_ptr()` is a valid newly allocated AVCodecContext.
        #[expect(unsafe_code)]
        unsafe {
            let raw = ctx.as_mut_ptr();
            (*raw).sample_rate = i32::try_from(sample_rate).unwrap_or(44_100);
            (*raw).ch_layout = ChannelLayout::default(i32::from(channels)).into();

            match audio_codec {
                AudioCodec::AacEld => {
                    let asc = aac_eld_asc(sample_rate);
                    set_ffmpeg_extradata(raw, &asc)?;
                }
                AudioCodec::AacLc => {
                    let asc = aac_lc_asc(sample_rate, channels);
                    set_ffmpeg_extradata(raw, &asc)?;
                }
                AudioCodec::Alac => {
                    let cookie = build_alac_magic_cookie(
                        params.frames_per_packet.max(1),
                        16,
                        u8::try_from(channels).unwrap_or(2),
                        sample_rate,
                    );
                    set_ffmpeg_extradata(raw, &cookie)?;
                }
                AudioCodec::Pcm => {}
            }
        }

        let opened = ctx.decoder().open_as(av_codec).map_err(|err| {
            MediaError::Decoder(format!("failed to open FFmpeg audio decoder: {err}"))
        })?;
        let decoder = opened.audio().map_err(|err| {
            MediaError::Decoder(format!("unexpected non-audio FFmpeg context: {err}"))
        })?;

        info!(
            codec = ?audio_codec,
            src_rate = sample_rate,
            src_channels = channels,
            spf = params.frames_per_packet,
            target_rate = self.target_sample_rate,
            target_channels = self.target_channels,
            "FFmpeg audio decoder initialized"
        );
        self.active = Some(ActiveAudioDecoder {
            codec: audio_codec,
            params,
            decoder,
            resampler: None,
        });
        Ok(())
    }

    fn drain_audio_frames(&mut self, samples_out: &mut Vec<f32>) -> Result<(), MediaError> {
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        let mut in_frame = frame::Audio::empty();
        let dst_layout = ChannelLayout::default(i32::from(self.target_channels.max(1)));
        let dst_format = format::Sample::F32(format::sample::Type::Packed);
        let fallback_rate = active.params.sample_rate.max(1);
        let fallback_layout = ChannelLayout::default(i32::from(active.params.channels.max(1)));

        loop {
            match active.decoder.receive_frame(&mut in_frame) {
                Ok(()) => {
                    let src_format = in_frame.format();
                    let src_layout = if in_frame.channel_layout().channels() > 0 {
                        in_frame.channel_layout()
                    } else {
                        in_frame.set_channel_layout(fallback_layout);
                        fallback_layout
                    };
                    let src_rate = if in_frame.rate() > 0 {
                        in_frame.rate()
                    } else {
                        in_frame.set_rate(fallback_rate);
                        fallback_rate
                    };

                    let recreate = active.resampler.as_ref().is_none_or(|r| {
                        r.input().format != src_format
                            || r.input().channel_layout != src_layout
                            || r.input().rate != src_rate
                    });
                    if recreate {
                        let swr = resampling::Context::get(
                            src_format,
                            src_layout,
                            src_rate,
                            dst_format,
                            dst_layout,
                            self.target_sample_rate,
                        )
                        .map_err(|err| {
                            MediaError::Decoder(format!("swresample init failed: {err}"))
                        })?;
                        active.resampler = Some(swr);
                    }

                    let Some(resampler) = active.resampler.as_mut() else {
                        break;
                    };
                    let delay_samples = resampler
                        .delay()
                        .map_or(0, |d| usize::try_from(d.output.max(0)).unwrap_or(0));
                    let dst_samples = ((in_frame.samples() as u64
                        * u64::from(self.target_sample_rate))
                    .div_ceil(u64::from(src_rate)) as usize)
                        + delay_samples
                        + 64;
                    let mut out_frame = frame::Audio::new(dst_format, dst_samples, dst_layout);
                    resampler.run(&in_frame, &mut out_frame).map_err(|err| {
                        MediaError::Decoder(format!("swresample run failed: {err}"))
                    })?;
                    if out_frame.samples() > 0 {
                        samples_out.extend_from_slice(out_frame.plane::<f32>(0));
                    }
                }
                Err(ffmpeg_next::Error::Other { errno })
                    if errno == ffmpeg_next::util::error::EAGAIN =>
                {
                    break;
                }
                Err(ffmpeg_next::Error::Eof) => break,
                Err(err) => {
                    debug!(error = %err, "FFmpeg audio receive_frame stopped");
                    break;
                }
            }
        }

        Ok(())
    }
}

impl AudioDecoder for FfmpegAudioDecoder {
    fn decode(&mut self, packet: &AudioPacket) -> Result<Vec<f32>, MediaError> {
        if self
            .active
            .as_ref()
            .is_none_or(|a| a.codec != packet.codec || a.params != packet.params)
        {
            self.init_decoder(packet.codec, packet.params)?;
        }

        let av_pkt = Packet::copy(&packet.data);
        let mut samples_out = Vec::new();

        let send_res = {
            let Some(active) = self.active.as_mut() else {
                return Ok(samples_out);
            };
            active.decoder.send_packet(&av_pkt)
        };

        match send_res {
            Ok(()) => {}
            Err(ffmpeg_next::Error::Other { errno })
                if errno == ffmpeg_next::util::error::EAGAIN =>
            {
                self.drain_audio_frames(&mut samples_out)?;
                if let Some(active) = self.active.as_mut()
                    && let Err(err) = active.decoder.send_packet(&av_pkt)
                {
                    debug!(error = %err, "FFmpeg audio retry send_packet skipped packet");
                }
            }
            Err(err) => {
                debug!(error = %err, "FFmpeg audio send_packet skipped packet");
                return Ok(samples_out);
            }
        }

        self.drain_audio_frames(&mut samples_out)?;
        Ok(samples_out)
    }

    fn reset(&mut self) -> Result<(), MediaError> {
        self.active = None;
        Ok(())
    }
}

fn aac_eld_asc(sample_rate: u32) -> [u8; 4] {
    if sample_rate == 48_000 {
        [0xF8, 0xE2, 0x50, 0x00]
    } else {
        // Default AirPlay mirroring AAC-ELD: 44.1 kHz, stereo, 480 samples/frame.
        [0xF8, 0xE8, 0x50, 0x00]
    }
}

fn aac_lc_asc(sample_rate: u32, channels: u16) -> [u8; 2] {
    let sr_idx: u16 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        _ => 4,
    };
    let ch = channels.clamp(1, 2);
    // Audio Object Type 2 (AAC-LC): 5 bits AOT | 4 bits sr_idx | 4 bits ch | 3 bits 0
    let val: u16 = (2 << 11) | (sr_idx << 7) | (ch << 3);
    val.to_be_bytes()
}

#[expect(unsafe_code)]
unsafe fn set_ffmpeg_extradata(
    raw: *mut ffi::AVCodecContext,
    data: &[u8],
) -> Result<(), MediaError> {
    let alloc_len = data.len() + ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize;
    // SAFETY: FFmpeg owns `extradata` and frees it via `av_free` inside `avcodec_free_context`.
    let buf = unsafe { ffi::av_mallocz(alloc_len) as *mut u8 };
    if buf.is_null() {
        return Err(MediaError::Decoder(String::from(
            "failed to allocate FFmpeg extradata buffer",
        )));
    }
    // SAFETY: `buf` has size `data.len() + padding`, so copying `data.len()` bytes is in-bounds.
    unsafe {
        ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len());
        (*raw).extradata = buf;
        (*raw).extradata_size = i32::try_from(data.len()).unwrap_or(0);
    }
    Ok(())
}

fn build_alac_magic_cookie(
    frame_length: u32,
    bit_depth: u8,
    channels: u8,
    sample_rate: u32,
) -> [u8; 36] {
    let mut cookie = [0u8; 36];
    cookie[0..4].copy_from_slice(&36u32.to_be_bytes());
    cookie[4..8].copy_from_slice(b"alac");
    cookie[12..16].copy_from_slice(&frame_length.to_be_bytes());
    cookie[17] = bit_depth;
    cookie[18] = 40;
    cookie[19] = 10;
    cookie[20] = 14;
    cookie[21] = channels;
    cookie[22..24].copy_from_slice(&255u16.to_be_bytes());
    cookie[32..36].copy_from_slice(&sample_rate.to_be_bytes());
    cookie
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_audio_decoder_resamples_pcm_to_f32() {
        let mut decoder = FfmpegAudioDecoder::new(48_000, 2).expect("create FFmpeg audio decoder");
        // 480 stereo s16le samples = 1920 bytes
        let mut pcm = Vec::with_capacity(480 * 4);
        for _ in 0..480 {
            pcm.extend_from_slice(&16_384i16.to_le_bytes());
            pcm.extend_from_slice(&(-16_384i16).to_le_bytes());
        }

        let out = decoder
            .decode(&AudioPacket {
                pts_us: 0,
                codec: AudioCodec::Pcm,
                params: AudioStreamParams::default(),
                data: pcm,
            })
            .expect("decode PCM");
        assert!(!out.is_empty());
        assert_eq!(out.len() % 2, 0);
    }

    #[test]
    fn ffmpeg_audio_decoder_preserves_full_upsampled_sample_count_44100_to_48000() {
        let mut decoder = FfmpegAudioDecoder::new(48_000, 2).expect("create FFmpeg audio decoder");
        let mut pcm = Vec::with_capacity(480 * 4);
        for i in 0..480 {
            let s = ((i as f32 * 0.1).sin() * 10_000.0) as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
        }

        let mut total_floats = 0usize;
        for idx in 0..50u64 {
            let out = decoder
                .decode(&AudioPacket {
                    pts_us: idx * 10_884,
                    codec: AudioCodec::Pcm,
                    params: AudioStreamParams::default(),
                    data: pcm.clone(),
                })
                .expect("decode PCM packet");
            total_floats += out.len();
        }

        // 50 * 480 * 48000 / 44100 * 2 channels ≈ 52,244 floats.
        assert!(
            total_floats > 51_500,
            "expected upsampled float count > 51500, got {total_floats}"
        );
    }
}
