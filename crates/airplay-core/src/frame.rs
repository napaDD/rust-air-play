//! Decoded video frame types shared across media decoders and the GPU renderer.

/// Pixel layout of a decoded video frame ready for GPU texture upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Semi-planar 4:2:0 (Y plane + interleaved UV plane).
    Nv12,
    /// Planar 4:2:0 (Y, U, and V planes).
    Yuv420p,
}

/// YUV signal quantization range reported by the decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorRange {
    /// Full-range `0..=255` YUV values.
    #[default]
    Full,
    /// Limited/TV-range (`16..=235` luma, `16..=240` chroma) YUV values.
    Limited,
}

/// YUV color matrix / primaries reported by the decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorSpace {
    /// ITU-R BT.709 (HD / default for AirPlay).
    #[default]
    Bt709,
    /// ITU-R BT.601 (SD / SMPTE 170M).
    Bt601,
    /// ITU-R BT.2020 (UHD / wide gamut).
    Bt2020,
}

/// Typed pixel plane buffers matching the frame's [`PixelFormat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FramePlanes {
    /// Semi-planar 4:2:0 planes (`y`: `w * h`, `uv`: `ceil(w/2) * 2 * ceil(h/2)`).
    Nv12 {
        /// Packed luma plane.
        y: Vec<u8>,
        /// Packed interleaved chroma (U/V) plane.
        uv: Vec<u8>,
    },
    /// Planar 4:2:0 planes (`y`: `w * h`, `u`/`v`: `ceil(w/2) * ceil(h/2)`).
    Yuv420p {
        /// Packed luma plane.
        y: Vec<u8>,
        /// Packed Cb chroma plane.
        u: Vec<u8>,
        /// Packed Cr chroma plane.
        v: Vec<u8>,
    },
}

impl FramePlanes {
    /// Returns the [`PixelFormat`] corresponding to this plane layout.
    #[must_use]
    pub fn format(&self) -> PixelFormat {
        match self {
            Self::Nv12 { .. } => PixelFormat::Nv12,
            Self::Yuv420p { .. } => PixelFormat::Yuv420p,
        }
    }
}

/// CPU-accessible decoded video frame ready for GPU upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedVideoFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Presentation timestamp in microseconds.
    pub pts_us: u64,
    /// Color quantization range of the YUV samples.
    pub color_range: ColorRange,
    /// YUV color matrix / primaries.
    pub color_space: ColorSpace,
    /// Packed YUV pixel planes.
    pub planes: FramePlanes,
}

impl DecodedVideoFrame {
    /// Returns the [`PixelFormat`] of this frame's plane buffers.
    #[must_use]
    pub fn format(&self) -> PixelFormat {
        self.planes.format()
    }
}
