//! Pure-`wgpu` translucent volume mixer OSD layout, hit-testing, and render pass.

use std::borrow::Cow;

use wgpu::{
    BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayoutDescriptor,
    BindGroupLayoutEntry, BindingType, BlendState, Buffer, BufferBindingType, BufferDescriptor,
    BufferUsages, ColorTargetState, ColorWrites, Device, FragmentState, LoadOp, MultisampleState,
    Operations, PipelineLayoutDescriptor, PrimitiveState, Queue, RenderPassColorAttachment,
    RenderPassDescriptor, RenderPipeline, RenderPipelineDescriptor, ShaderModuleDescriptor,
    ShaderSource, ShaderStages, StoreOp, TextureFormat, TextureView, VertexState,
};

/// Height of the bottom window hover strip (in physical pixels) that keeps the mixer OSD visible.
pub const BOTTOM_HOVER_ZONE_PX: f32 = 88.0;

const OVERLAY_UNIFORM_BYTES: u64 = 96;

/// Axis-aligned rectangle in framebuffer pixel coordinates (origin top-left).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Left edge X coordinate in pixels.
    pub x: f32,
    /// Top edge Y coordinate in pixels.
    pub y: f32,
    /// Width in pixels.
    pub width: f32,
    /// Height in pixels.
    pub height: f32,
}

impl Rect {
    /// Returns the right edge (`x + width`).
    #[must_use]
    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    /// Returns the bottom edge (`y + height`).
    #[must_use]
    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    /// Returns `true` when `(px, py)` lies within the closed rectangle bounds.
    #[must_use]
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }
}

/// Computed geometry for the bottom-center volume mixer pill OSD.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixerLayout {
    /// Outer translucent rounded pill bar.
    pub pill: Rect,
    /// Clickable mute/unmute speaker button.
    pub mute_button: Rect,
    /// Visible volume slider track (`0..=100%`).
    pub slider_track: Rect,
    /// Expanded hit-test rectangle around the slider track for easy clicking/dragging.
    pub slider_hit: Rect,
    /// Live peak-level VU meter strip beneath the slider.
    pub vu_meter: Rect,
    /// Framebuffer width used to compute this layout.
    pub window_width: f32,
    /// Framebuffer height used to compute this layout.
    pub window_height: f32,
}

impl MixerLayout {
    /// Computes the bottom-center pill layout for a window of `(window_width, window_height)` pixels.
    ///
    /// Safely clamps dimensions on very small or zero-sized windows without panicking or underflowing.
    #[must_use]
    pub fn compute(window_width: u32, window_height: u32) -> Self {
        let w = window_width.max(1) as f32;
        let h = window_height.max(1) as f32;

        let desired_w = (w * 0.55).clamp(220.0, 360.0);
        let pill_w = desired_w.min((w - 16.0).max(1.0));
        let pill_h = 48.0f32.min((h - 8.0).max(1.0));
        let bottom_margin = 24.0f32.min((h - pill_h).max(0.0));
        let pill_x = ((w - pill_w) * 0.5).max(0.0);
        let pill_y = (h - pill_h - bottom_margin).max(0.0);

        let pill = Rect {
            x: pill_x,
            y: pill_y,
            width: pill_w,
            height: pill_h,
        };

        let btn_size = 32.0f32.min(pill_h * 0.8).min(pill_w * 0.35).max(1.0);
        let btn_pad_x = 10.0f32.min(pill_w * 0.1);
        let mute_button = Rect {
            x: pill.x + btn_pad_x,
            y: pill.y + (pill.height - btn_size) * 0.5,
            width: btn_size,
            height: btn_size,
        };

        let track_gap = 12.0f32.min(pill_w * 0.08);
        let right_pad = 18.0f32.min(pill_w * 0.1);
        let track_x = mute_button.right() + track_gap;
        let track_w = (pill.right() - right_pad - track_x).max(1.0);
        let track_h = 6.0f32.min(pill_h * 0.25).max(1.0);
        let track_y = pill.y + (pill.height * 0.36) - (track_h * 0.5);
        let slider_track = Rect {
            x: track_x,
            y: track_y,
            width: track_w,
            height: track_h,
        };

        let slider_hit = Rect {
            x: (slider_track.x - 8.0).max(mute_button.right() + 1.0),
            y: pill.y + 3.0,
            width: (slider_track.width + 16.0).min(
                (pill.right() - (slider_track.x - 8.0).max(mute_button.right() + 1.0)).max(1.0),
            ),
            height: (pill.height * 0.58).max(track_h),
        };

        let vu_h = 5.0f32.min(pill_h * 0.2).max(1.0);
        let vu_y = pill.y + (pill.height * 0.70) - (vu_h * 0.5);
        let vu_meter = Rect {
            x: slider_track.x,
            y: vu_y,
            width: slider_track.width,
            height: vu_h,
        };

        Self {
            pill,
            mute_button,
            slider_track,
            slider_hit,
            vu_meter,
            window_width: w,
            window_height: h,
        }
    }

    /// Returns the slider thumb center X coordinate for a normalized volume (`0.0..=1.0`).
    #[must_use]
    pub fn thumb_x(&self, volume: f32) -> f32 {
        self.slider_track.x + self.slider_track.width * volume.clamp(0.0, 1.0)
    }
}

/// Interactive hit-test result for the volume mixer OSD.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MixerHit {
    /// Cursor is outside the mixer pill.
    Outside,
    /// Cursor is inside the pill background (neither mute button nor slider).
    PillBody,
    /// Cursor is over the mute/unmute toggle button.
    MuteButton,
    /// Cursor is over the slider track with the corresponding normalized volume (`0.0..=1.0`).
    Slider {
        /// Normalized slider position (`0.0..=1.0`).
        normalized: f32,
    },
}

/// Converts a horizontal cursor position into a clamped normalized slider value (`0.0..=1.0`).
#[must_use]
pub fn slider_normalized_from_x(layout: &MixerLayout, cursor_x: f32) -> f32 {
    if !cursor_x.is_finite() {
        return 0.0;
    }
    ((cursor_x - layout.slider_track.x) / layout.slider_track.width.max(1.0)).clamp(0.0, 1.0)
}

/// Hit-tests `(cursor_x, cursor_y)` against the computed [`MixerLayout`].
#[must_use]
pub fn hit_test_mixer(layout: &MixerLayout, cursor_x: f32, cursor_y: f32) -> MixerHit {
    if !cursor_x.is_finite() || !cursor_y.is_finite() {
        return MixerHit::Outside;
    }
    if layout.mute_button.contains(cursor_x, cursor_y) {
        return MixerHit::MuteButton;
    }
    if layout.slider_hit.contains(cursor_x, cursor_y) {
        return MixerHit::Slider {
            normalized: slider_normalized_from_x(layout, cursor_x),
        };
    }
    if layout.pill.contains(cursor_x, cursor_y) {
        return MixerHit::PillBody;
    }
    MixerHit::Outside
}

/// Returns `true` when `cursor_y` lies within the bottom [`BOTTOM_HOVER_ZONE_PX`] hover strip.
#[must_use]
pub fn is_in_bottom_hover_zone(window_height: u32, cursor_y: f32) -> bool {
    if window_height == 0 || !cursor_y.is_finite() {
        return false;
    }
    let h = window_height as f32;
    let zone_top = (h - BOTTOM_HOVER_ZONE_PX).max(0.0);
    cursor_y >= zone_top && cursor_y <= h
}

/// Dynamic visual state rendered by [`OverlayRenderer`] on each frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct OverlayState {
    pub(crate) volume: f32,
    pub(crate) muted: bool,
    pub(crate) peak_level: f32,
    pub(crate) opacity: f32,
}

/// Alpha-blended `wgpu` overlay pipeline rendering the volume mixer pill over the video pass.
pub(crate) struct OverlayRenderer {
    pipeline: RenderPipeline,
    uniform_buffer: Buffer,
    bind_group: BindGroup,
}

impl OverlayRenderer {
    pub(crate) fn new(device: &Device, surface_format: TextureFormat) -> Self {
        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("airplay_overlay_shader"),
            source: ShaderSource::Wgsl(Cow::Borrowed(include_str!("overlay.wgsl"))),
        });

        let bind_group_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("airplay_overlay_bind_group_layout"),
            entries: &[BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("airplay_overlay_pipeline_layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("airplay_overlay_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(ColorTargetState {
                    format: surface_format,
                    blend: Some(BlendState::ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: PrimitiveState::default(),
            depth_stencil: None,
            multisample: MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let uniform_buffer = device.create_buffer(&BufferDescriptor {
            label: Some("airplay_overlay_uniform"),
            size: OVERLAY_UNIFORM_BYTES,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_group = device.create_bind_group(&BindGroupDescriptor {
            label: Some("airplay_overlay_bind_group"),
            layout: &bind_group_layout,
            entries: &[BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        Self {
            pipeline,
            uniform_buffer,
            bind_group,
        }
    }

    pub(crate) fn update_uniform(
        &self,
        queue: &Queue,
        window_width: u32,
        window_height: u32,
        state: OverlayState,
        is_srgb_surface: bool,
    ) {
        let layout = MixerLayout::compute(window_width, window_height);
        let bytes = encode_overlay_uniform(&layout, state, is_srgb_surface);
        queue.write_buffer(&self.uniform_buffer, 0, &bytes);
    }

    pub(crate) fn render(&self, encoder: &mut wgpu::CommandEncoder, view: &TextureView) {
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("airplay_overlay_pass"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Load,
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.bind_group, &[]);
        pass.draw(0..6, 0..1);
    }
}

fn encode_overlay_uniform(
    layout: &MixerLayout,
    state: OverlayState,
    is_srgb_surface: bool,
) -> [u8; 96] {
    let fields: [f32; 24] = [
        layout.pill.x,
        layout.pill.y,
        layout.pill.width,
        layout.pill.height,
        layout.mute_button.x,
        layout.mute_button.y,
        layout.mute_button.width,
        layout.mute_button.height,
        layout.slider_track.x,
        layout.slider_track.y,
        layout.slider_track.width,
        layout.slider_track.height,
        layout.vu_meter.x,
        layout.vu_meter.y,
        layout.vu_meter.width,
        layout.vu_meter.height,
        state.volume.clamp(0.0, 1.0),
        if state.muted { 1.0 } else { 0.0 },
        state.peak_level.clamp(0.0, 1.0),
        state.opacity.clamp(0.0, 1.0),
        if is_srgb_surface { 1.0 } else { 0.0 },
        0.0,
        0.0,
        0.0,
    ];
    let mut bytes = [0u8; 96];
    for (dst, val) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
        *dst = val.to_le_bytes();
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixer_layout_positions_pill_within_bounds_and_handles_small_windows() {
        let layout = MixerLayout::compute(1280, 720);
        assert!(layout.pill.width >= 220.0 && layout.pill.width <= 360.0);
        assert!((layout.pill.height - 48.0).abs() < 1e-5);
        assert!((layout.pill.bottom() - (720.0 - 24.0)).abs() < 1e-5);
        let center_x = layout.pill.x + layout.pill.width * 0.5;
        assert!((center_x - 640.0).abs() < 1e-4);
        assert!(layout.mute_button.right() < layout.slider_track.x);
        assert!(layout.slider_track.right() < layout.pill.right());
        assert!((layout.vu_meter.width - layout.slider_track.width).abs() < 1e-5);

        // Very small and zero-sized windows must not panic or produce negative/NaN geometry.
        for (w, h) in [(0, 0), (1, 1), (80, 40), (200, 100)] {
            let small = MixerLayout::compute(w, h);
            assert!(small.pill.x >= 0.0 && small.pill.y >= 0.0);
            assert!(small.pill.width >= 1.0 && small.pill.height >= 1.0);
            assert!(small.slider_track.width >= 1.0);
        }
    }

    #[test]
    fn hit_test_mixer_distinguishes_outside_pill_mute_and_slider() {
        let layout = MixerLayout::compute(1000, 800);

        assert_eq!(hit_test_mixer(&layout, 10.0, 10.0), MixerHit::Outside);
        assert_eq!(hit_test_mixer(&layout, f32::NAN, 750.0), MixerHit::Outside);

        let mute_cx = layout.mute_button.x + layout.mute_button.width * 0.5;
        let mute_cy = layout.mute_button.y + layout.mute_button.height * 0.5;
        assert_eq!(
            hit_test_mixer(&layout, mute_cx, mute_cy),
            MixerHit::MuteButton
        );

        let mid_x = layout.thumb_x(0.5);
        let track_cy = layout.slider_track.y + layout.slider_track.height * 0.5;
        match hit_test_mixer(&layout, mid_x, track_cy) {
            MixerHit::Slider { normalized } => assert!((normalized - 0.5).abs() < 1e-4),
            other => panic!("expected Slider hit, got {other:?}"),
        }

        // Bottom strip inside pill below slider_hit returns PillBody.
        let body_x = layout.pill.x + layout.pill.width - 4.0;
        let body_y = layout.pill.bottom() - 4.0;
        assert_eq!(hit_test_mixer(&layout, body_x, body_y), MixerHit::PillBody);
    }

    #[test]
    fn bottom_hover_zone_matches_bottom_88_pixels() {
        assert!(!is_in_bottom_hover_zone(0, 0.0));
        assert!(!is_in_bottom_hover_zone(900, 800.0));
        assert!(is_in_bottom_hover_zone(900, 812.0));
        assert!(is_in_bottom_hover_zone(900, 900.0));
        assert!(!is_in_bottom_hover_zone(900, 901.0));
    }

    #[test]
    fn overlay_uniform_packs_96_bytes_with_expected_fields() {
        let layout = MixerLayout::compute(1280, 720);
        let bytes = encode_overlay_uniform(
            &layout,
            OverlayState {
                volume: 0.75,
                muted: true,
                peak_level: 0.4,
                opacity: 0.9,
            },
            true,
        );
        assert_eq!(bytes.len(), 96);
        assert_eq!(&bytes[64..68], &0.75f32.to_le_bytes());
        assert_eq!(&bytes[68..72], &1.0f32.to_le_bytes());
        assert_eq!(&bytes[72..76], &0.4f32.to_le_bytes());
        assert_eq!(&bytes[76..80], &0.9f32.to_le_bytes());
        assert_eq!(&bytes[80..84], &1.0f32.to_le_bytes());
    }
}
