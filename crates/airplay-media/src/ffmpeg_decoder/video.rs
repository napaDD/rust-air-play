//! FFmpeg video decoder with Windows D3D11VA hardware acceleration and software fallback.

#[cfg(target_os = "windows")]
use std::ptr;

use airplay_core::{
    ColorRange, ColorSpace, DecodedVideoFrame, FramePlanes, VideoCodec, VideoPacket,
};
use ffmpeg_next::codec::{self, Id};
use ffmpeg_next::color::{Range, Space};
use ffmpeg_next::ffi;
use ffmpeg_next::format::Pixel;
use ffmpeg_next::software::scaling;
use ffmpeg_next::{Packet, frame};
use tracing::{debug, info, warn};

use super::ensure_ffmpeg_init;
use crate::yuv::{chroma_dimensions, pack_plane};
use crate::{MediaError, VideoDecoder};

#[cfg(target_os = "windows")]
struct HwDeviceCtx {
    ptr: *mut ffi::AVBufferRef,
}

// SAFETY: FFmpeg AVBufferRef uses atomic reference counting and can be sent across threads.
#[cfg(target_os = "windows")]
#[expect(unsafe_code)]
unsafe impl Send for HwDeviceCtx {}

#[cfg(target_os = "windows")]
impl HwDeviceCtx {
    #[expect(unsafe_code)]
    fn create_d3d11va() -> Option<Self> {
        let mut ptr: *mut ffi::AVBufferRef = ptr::null_mut();
        // SAFETY: Passing null device name / options asks FFmpeg to select the default D3D11 adapter.
        let rc = unsafe {
            ffi::av_hwdevice_ctx_create(
                &mut ptr,
                ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
                ptr::null(),
                ptr::null_mut(),
                0,
            )
        };
        if rc < 0 || ptr.is_null() {
            None
        } else {
            Some(Self { ptr })
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for HwDeviceCtx {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated by `av_hwdevice_ctx_create` and is non-null.
        #[expect(unsafe_code)]
        unsafe {
            ffi::av_buffer_unref(&mut self.ptr);
        }
    }
}

struct SendScaler(scaling::Context);

// SAFETY: `scaling::Context` (`*mut SwsContext`) is owned exclusively by `FfmpegVideoDecoder`
// and never shared concurrently across threads.
#[expect(unsafe_code)]
unsafe impl Send for SendScaler {}

#[cfg(target_os = "windows")]
#[expect(unsafe_code)]
unsafe extern "C" fn select_d3d11_format(
    _ctx: *mut ffi::AVCodecContext,
    pix_fmts: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    let mut current = pix_fmts;
    // SAFETY: FFmpeg guarantees `pix_fmts` is terminated by `AV_PIX_FMT_NONE`.
    unsafe {
        while !current.is_null() && *current != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *current == ffi::AVPixelFormat::AV_PIX_FMT_D3D11 {
                return ffi::AVPixelFormat::AV_PIX_FMT_D3D11;
            }
            current = current.add(1);
        }
        if pix_fmts.is_null() {
            ffi::AVPixelFormat::AV_PIX_FMT_NONE
        } else {
            *pix_fmts
        }
    }
}

struct ActiveVideoDecoder {
    codec: VideoCodec,
    // IMPORTANT: `decoder` MUST be declared before `_hw_ctx` so FFmpeg releases
    // the codec's AVBufferRef before `_hw_ctx` drops.
    decoder: codec::decoder::Video,
    #[cfg(target_os = "windows")]
    _hw_ctx: Option<HwDeviceCtx>,
    scaler: Option<SendScaler>,
}

/// FFmpeg video decoder supporting H.264 and HEVC with D3D11VA hardware acceleration and software fallback.
pub struct FfmpegVideoDecoder {
    prefer_hw: bool,
    active: Option<ActiveVideoDecoder>,
}

impl FfmpegVideoDecoder {
    /// Creates a new [`FfmpegVideoDecoder`]. When `prefer_hw` is true, attempts D3D11VA on Windows first.
    pub fn new(prefer_hw: bool) -> Result<Self, MediaError> {
        ensure_ffmpeg_init()?;
        Ok(Self {
            prefer_hw,
            active: None,
        })
    }

    fn init_decoder(&mut self, video_codec: VideoCodec) -> Result<(), MediaError> {
        let codec_id = match video_codec {
            VideoCodec::H264 => Id::H264,
            VideoCodec::Hevc => Id::HEVC,
        };
        let av_codec = codec::decoder::find(codec_id).ok_or_else(|| {
            MediaError::Decoder(format!("FFmpeg decoder not found for {video_codec:?}"))
        })?;

        let mut ctx = codec::context::Context::new_with_codec(av_codec);
        // SAFETY: `ctx.as_mut_ptr()` is a valid newly allocated AVCodecContext.
        #[expect(unsafe_code)]
        unsafe {
            let raw = ctx.as_mut_ptr();
            (*raw).flags |= i32::try_from(ffi::AV_CODEC_FLAG_LOW_DELAY).unwrap_or(0);
        }

        #[cfg(target_os = "windows")]
        let hw_ctx = if self.prefer_hw {
            if let Some(hw) = HwDeviceCtx::create_d3d11va() {
                // SAFETY: `hw.ptr` is a valid AVHWDeviceContext buffer ref; `av_buffer_ref` increments refcount.
                #[expect(unsafe_code)]
                let hw_ref = unsafe { ffi::av_buffer_ref(hw.ptr) };
                if hw_ref.is_null() {
                    warn!(
                        codec = ?video_codec,
                        "av_buffer_ref returned null for D3D11VA; falling back to FFmpeg software decoding"
                    );
                    None
                } else {
                    // SAFETY: `ctx.as_mut_ptr()` is a valid newly allocated AVCodecContext and `hw_ref` is non-null.
                    #[expect(unsafe_code)]
                    unsafe {
                        let raw = ctx.as_mut_ptr();
                        (*raw).hw_device_ctx = hw_ref;
                        (*raw).get_format = Some(select_d3d11_format);
                    }
                    info!(
                        codec = ?video_codec,
                        "FFmpeg video decoder initialized with D3D11VA hardware acceleration"
                    );
                    Some(hw)
                }
            } else {
                warn!(
                    codec = ?video_codec,
                    "D3D11VA unavailable; falling back to FFmpeg software decoding"
                );
                None
            }
        } else {
            info!(codec = ?video_codec, "FFmpeg software video decoder initialized");
            None
        };

        #[cfg(not(target_os = "windows"))]
        if self.prefer_hw {
            warn!(
                codec = ?video_codec,
                "D3D11VA hardware decoding is only available on Windows; using software decoding"
            );
        } else {
            info!(codec = ?video_codec, "FFmpeg software video decoder initialized");
        }

        let opened = ctx.decoder().open_as(av_codec).map_err(|err| {
            MediaError::Decoder(format!("failed to open FFmpeg video decoder: {err}"))
        })?;
        let decoder = opened.video().map_err(|err| {
            MediaError::Decoder(format!("unexpected non-video FFmpeg context: {err}"))
        })?;

        self.active = Some(ActiveVideoDecoder {
            codec: video_codec,
            decoder,
            #[cfg(target_os = "windows")]
            _hw_ctx: hw_ctx,
            scaler: None,
        });
        Ok(())
    }

    fn drain_frames(&mut self, fallback_pts_us: u64) -> Result<Vec<DecodedVideoFrame>, MediaError> {
        let mut out = Vec::new();
        let mut raw_frame = frame::Video::empty();

        let Some(active) = self.active.as_mut() else {
            return Ok(out);
        };

        loop {
            match active.decoder.receive_frame(&mut raw_frame) {
                Ok(()) => {
                    let pts_us = raw_frame
                        .pts()
                        .and_then(|p| u64::try_from(p).ok())
                        .unwrap_or(fallback_pts_us);
                    let hw_cpu;
                    let cpu_frame = if raw_frame.format() == Pixel::D3D11 {
                        hw_cpu = transfer_hw_frame(&raw_frame)?;
                        &hw_cpu
                    } else {
                        &raw_frame
                    };
                    if let Some(packed) =
                        convert_to_decoded_frame(cpu_frame, pts_us, &mut active.scaler)?
                    {
                        out.push(packed);
                    }
                }
                Err(ffmpeg_next::Error::Other { errno })
                    if errno == ffmpeg_next::util::error::EAGAIN =>
                {
                    break;
                }
                Err(ffmpeg_next::Error::Eof) => break,
                Err(err) => {
                    debug!(error = %err, "FFmpeg video receive_frame stopped");
                    break;
                }
            }
        }

        Ok(out)
    }
}

impl VideoDecoder for FfmpegVideoDecoder {
    fn decode(&mut self, packet: &VideoPacket) -> Result<Vec<DecodedVideoFrame>, MediaError> {
        if self
            .active
            .as_ref()
            .is_none_or(|active| active.codec != packet.codec)
        {
            self.init_decoder(packet.codec)?;
        }

        let mut av_pkt = Packet::copy(&packet.data);
        av_pkt.set_pts(Some(i64::try_from(packet.pts_us).unwrap_or(i64::MAX)));

        let send_res = {
            let Some(active) = self.active.as_mut() else {
                return Ok(Vec::new());
            };
            active.decoder.send_packet(&av_pkt)
        };

        let mut frames = Vec::new();
        match send_res {
            Ok(()) => {}
            Err(ffmpeg_next::Error::Other { errno })
                if errno == ffmpeg_next::util::error::EAGAIN =>
            {
                frames.extend(self.drain_frames(packet.pts_us)?);
                if let Some(active) = self.active.as_mut()
                    && let Err(err) = active.decoder.send_packet(&av_pkt)
                {
                    debug!(
                        error = %err,
                        packet_len = packet.data.len(),
                        "FFmpeg video retry send_packet skipped frame"
                    );
                }
            }
            Err(err) => {
                debug!(
                    error = %err,
                    packet_len = packet.data.len(),
                    "FFmpeg video send_packet skipped frame"
                );
            }
        }

        frames.extend(self.drain_frames(packet.pts_us)?);
        Ok(frames)
    }

    fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, MediaError> {
        let Some(active) = self.active.as_mut() else {
            return Ok(Vec::new());
        };
        let _ = active.decoder.send_eof();
        let frames = self.drain_frames(0)?;
        if let Some(active) = self.active.as_mut() {
            active.decoder.flush();
        }
        Ok(frames)
    }

    fn reset(&mut self) -> Result<(), MediaError> {
        self.active = None;
        Ok(())
    }
}

#[expect(unsafe_code)]
fn transfer_hw_frame(hw_frame: &frame::Video) -> Result<frame::Video, MediaError> {
    let mut sw_frame = frame::Video::empty();
    sw_frame.set_format(Pixel::NV12);
    // SAFETY: Both `sw_frame` and `hw_frame` are valid AVFrame pointers allocated by ffmpeg-next.
    let rc = unsafe { ffi::av_hwframe_transfer_data(sw_frame.as_mut_ptr(), hw_frame.as_ptr(), 0) };
    if rc >= 0 {
        return Ok(sw_frame);
    }

    let mut fallback = frame::Video::empty();
    // SAFETY: Retry letting FFmpeg pick the native software format for the D3D11 surface.
    let rc2 = unsafe { ffi::av_hwframe_transfer_data(fallback.as_mut_ptr(), hw_frame.as_ptr(), 0) };
    if rc2 < 0 {
        return Err(MediaError::Decoder(format!(
            "av_hwframe_transfer_data failed: {}",
            ffmpeg_next::Error::from(rc2)
        )));
    }
    Ok(fallback)
}

fn color_range_from_ffmpeg(range: Range) -> ColorRange {
    match range {
        Range::JPEG => ColorRange::Full,
        Range::MPEG | Range::Unspecified => ColorRange::Limited,
    }
}

fn color_space_from_ffmpeg(space: Space) -> ColorSpace {
    match space {
        Space::BT470BG | Space::SMPTE170M | Space::SMPTE240M | Space::FCC => ColorSpace::Bt601,
        Space::BT2020NCL | Space::BT2020CL => ColorSpace::Bt2020,
        _ => ColorSpace::Bt709,
    }
}

fn convert_to_decoded_frame(
    frame: &frame::Video,
    pts_us: u64,
    scaler_slot: &mut Option<SendScaler>,
) -> Result<Option<DecodedVideoFrame>, MediaError> {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    if width < 2 || height < 2 {
        return Ok(None);
    }
    let color_range = color_range_from_ffmpeg(frame.color_range());
    let color_space = color_space_from_ffmpeg(frame.color_space());

    match frame.format() {
        Pixel::NV12 => {
            if frame.planes() < 2 {
                return Ok(None);
            }
            let (chroma_w, chroma_h) = chroma_dimensions(width, height);
            let Some(uv_row_bytes) = chroma_w.checked_mul(2) else {
                return Ok(None);
            };
            let Some(y) = pack_plane(frame.data(0), width, height, frame.stride(0)) else {
                return Ok(None);
            };
            let Some(uv) = pack_plane(frame.data(1), uv_row_bytes, chroma_h, frame.stride(1))
            else {
                return Ok(None);
            };
            Ok(Some(DecodedVideoFrame {
                width: frame.width(),
                height: frame.height(),
                pts_us,
                color_range,
                color_space,
                planes: FramePlanes::Nv12 { y, uv },
            }))
        }
        Pixel::YUV420P => Ok(pack_yuv420p(frame, pts_us, color_range, color_space)),
        other => {
            let w_u32 = frame.width();
            let h_u32 = frame.height();
            let recreate = scaler_slot.as_ref().is_none_or(|ctx| {
                ctx.0.input().format != other
                    || ctx.0.input().width != w_u32
                    || ctx.0.input().height != h_u32
            });
            if recreate {
                let ctx = scaling::Context::get(
                    other,
                    w_u32,
                    h_u32,
                    Pixel::YUV420P,
                    w_u32,
                    h_u32,
                    scaling::Flags::BILINEAR,
                )
                .map_err(|err| MediaError::Decoder(format!("swscale init failed: {err}")))?;
                *scaler_slot = Some(SendScaler(ctx));
            }
            let Some(scaler) = scaler_slot.as_mut() else {
                return Ok(None);
            };
            let mut yuv = frame::Video::empty();
            scaler
                .0
                .run(frame, &mut yuv)
                .map_err(|err| MediaError::Decoder(format!("swscale run failed: {err}")))?;
            Ok(pack_yuv420p(&yuv, pts_us, color_range, color_space))
        }
    }
}

fn pack_yuv420p(
    frame: &frame::Video,
    pts_us: u64,
    color_range: ColorRange,
    color_space: ColorSpace,
) -> Option<DecodedVideoFrame> {
    if frame.planes() < 3 {
        return None;
    }
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let (chroma_w, chroma_h) = chroma_dimensions(width, height);
    let y = pack_plane(frame.data(0), width, height, frame.stride(0))?;
    let u = pack_plane(frame.data(1), chroma_w, chroma_h, frame.stride(1))?;
    let v = pack_plane(frame.data(2), chroma_w, chroma_h, frame.stride(2))?;
    Some(DecodedVideoFrame {
        width: frame.width(),
        height: frame.height(),
        pts_us,
        color_range,
        color_space,
        planes: FramePlanes::Yuv420p { y, u, v },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_space_from_ffmpeg_maps_standard_spaces() {
        assert_eq!(color_space_from_ffmpeg(Space::BT470BG), ColorSpace::Bt601);
        assert_eq!(color_space_from_ffmpeg(Space::SMPTE170M), ColorSpace::Bt601);
        assert_eq!(color_space_from_ffmpeg(Space::SMPTE240M), ColorSpace::Bt601);
        assert_eq!(color_space_from_ffmpeg(Space::FCC), ColorSpace::Bt601);
        assert_eq!(
            color_space_from_ffmpeg(Space::BT2020NCL),
            ColorSpace::Bt2020
        );
        assert_eq!(color_space_from_ffmpeg(Space::BT2020CL), ColorSpace::Bt2020);
        assert_eq!(color_space_from_ffmpeg(Space::BT709), ColorSpace::Bt709);
        assert_eq!(
            color_space_from_ffmpeg(Space::Unspecified),
            ColorSpace::Bt709
        );
    }

    #[cfg(feature = "openh264")]
    #[test]
    fn ffmpeg_video_decoder_decodes_synthetic_64x64_h264_frame() {
        use openh264::encoder::Encoder;
        use openh264::formats::YUVBuffer;

        let width = 64usize;
        let height = 64usize;
        let yuv_data = vec![128u8; (width * height * 3) / 2];
        let yuv_buf = YUVBuffer::from_vec(yuv_data, width, height);

        let mut encoder = Encoder::new().expect("create encoder");
        let bitstream = encoder.encode(&yuv_buf).expect("encode synthetic frame");

        let mut decoder = FfmpegVideoDecoder::new(true).expect("create FFmpeg video decoder");
        let packet = VideoPacket {
            pts_us: 1000,
            is_config: false,
            codec: VideoCodec::H264,
            data: bitstream.to_vec(),
        };

        let mut frames = decoder.decode(&packet).expect("decode");
        if frames.is_empty() {
            frames = decoder.flush().expect("flush");
        }

        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].width, 64);
        assert_eq!(frames[0].height, 64);
        match &frames[0].planes {
            FramePlanes::Nv12 { y, uv } => {
                assert!(!y.is_empty());
                assert!(!uv.is_empty());
            }
            FramePlanes::Yuv420p { y, u, v } => {
                assert!(!y.is_empty());
                assert!(!u.is_empty());
                assert!(!v.is_empty());
            }
        }
    }
}
