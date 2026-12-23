//! Software H.264 video decoder backed by OpenH264.

use airplay_core::{
    ColorRange, ColorSpace, DecodedVideoFrame, FramePlanes, VideoCodec, VideoPacket,
};
use openh264::decoder::{DecodedYUV, Decoder};
use openh264::formats::YUVSource;
use openh264::nal_units;
use tracing::{debug, warn};

use crate::yuv::{chroma_dimensions, pack_plane};
use crate::{MediaError, VideoDecoder};

/// Real-time H.264 Annex-B decoder using `openh264`.
pub struct OpenH264Decoder {
    decoder: Decoder,
}

impl OpenH264Decoder {
    /// Creates a new OpenH264 decoder instance.
    pub fn new() -> Result<Self, MediaError> {
        let decoder = Decoder::new().map_err(|err| {
            MediaError::Decoder(format!("failed to create OpenH264 decoder: {err}"))
        })?;
        Ok(Self { decoder })
    }
}

impl VideoDecoder for OpenH264Decoder {
    fn decode(&mut self, packet: &VideoPacket) -> Result<Vec<DecodedVideoFrame>, MediaError> {
        if packet.codec != VideoCodec::H264 {
            return Err(MediaError::UnsupportedFormat(format!(
                "OpenH264Decoder only supports H.264, got {:?}",
                packet.codec
            )));
        }

        let mut frames = Vec::new();
        for nal in nal_units(&packet.data) {
            match self.decoder.decode(nal) {
                Ok(Some(yuv)) => {
                    if let Some(frame) = pack_yuv_frame(&yuv, packet.pts_us) {
                        frames.push(frame);
                    } else {
                        warn!("OpenH264 produced a frame with invalid dimensions or plane strides");
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    debug!(error = %err, nal_len = nal.len(), "OpenH264 skipped or errored on NAL unit");
                }
            }
        }
        Ok(frames)
    }

    fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, MediaError> {
        let remaining = self
            .decoder
            .flush_remaining()
            .map_err(|err| MediaError::Decoder(format!("OpenH264 flush failed: {err}")))?;

        let mut frames = Vec::with_capacity(remaining.len());
        for yuv in remaining {
            if let Some(frame) = pack_yuv_frame(&yuv, 0) {
                frames.push(frame);
            }
        }
        Ok(frames)
    }

    fn reset(&mut self) -> Result<(), MediaError> {
        self.decoder = Decoder::new().map_err(|err| {
            MediaError::Decoder(format!("failed to reset OpenH264 decoder: {err}"))
        })?;
        Ok(())
    }
}

fn pack_yuv_frame(yuv: &DecodedYUV<'_>, pts_us: u64) -> Option<DecodedVideoFrame> {
    let (width, height) = yuv.dimensions();
    if width == 0 || height == 0 {
        return None;
    }

    let (y_stride, u_stride, v_stride) = yuv.strides();
    let (chroma_w, chroma_h) = chroma_dimensions(width, height);

    let y = pack_plane(yuv.y(), width, height, y_stride)?;
    let u = pack_plane(yuv.u(), chroma_w, chroma_h, u_stride)?;
    let v = pack_plane(yuv.v(), chroma_w, chroma_h, v_stride)?;

    let w_u32 = u32::try_from(width).ok()?;
    let h_u32 = u32::try_from(height).ok()?;

    Some(DecodedVideoFrame {
        width: w_u32,
        height: h_u32,
        pts_us,
        color_range: ColorRange::Limited,
        color_space: ColorSpace::Bt709,
        planes: FramePlanes::Yuv420p { y, u, v },
    })
}

#[cfg(test)]
mod tests {
    use airplay_core::PixelFormat;
    use openh264::encoder::Encoder;
    use openh264::formats::YUVBuffer;

    use super::*;

    #[test]
    fn openh264_round_trip_decodes_synthetic_64x64_frame() {
        let width = 64usize;
        let height = 64usize;
        let yuv_len = (width * height * 3) / 2;
        let yuv_data = vec![128u8; yuv_len];
        let yuv_buf = YUVBuffer::from_vec(yuv_data, width, height);

        let mut encoder = Encoder::new().expect("create encoder");
        let bitstream = encoder.encode(&yuv_buf).expect("encode synthetic frame");
        let h264_bytes = bitstream.to_vec();
        assert!(!h264_bytes.is_empty());

        let mut decoder = OpenH264Decoder::new().expect("create decoder");
        let packet = VideoPacket {
            pts_us: 1000,
            is_config: false,
            codec: VideoCodec::H264,
            data: h264_bytes,
        };

        let mut frames = decoder.decode(&packet).expect("decode packet");
        if frames.is_empty() {
            frames = decoder.flush().expect("flush remaining frames");
        }

        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert_eq!(frame.width, 64);
        assert_eq!(frame.height, 64);
        assert_eq!(frame.color_space, ColorSpace::Bt709);
        assert_eq!(frame.format(), PixelFormat::Yuv420p);
        match &frame.planes {
            FramePlanes::Yuv420p { y, u, v } => {
                assert_eq!(y.len(), 64 * 64);
                assert_eq!(u.len(), 32 * 32);
                assert_eq!(v.len(), 32 * 32);
            }
            other => panic!("expected Yuv420p planes, got {other:?}"),
        }
    }
}
