//! `wgpu` surface, NV12/YUV420P texture uploader, and aspect-preserving render pipeline.

use std::borrow::Cow;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

use airplay_core::{
    ColorRange, ColorSpace, DecodedVideoFrame, FramePlanes, PixelFormat, QualityMode,
};
use tracing::warn;
use wgpu::{
    AddressMode, BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayout,
    BindGroupLayoutDescriptor, BindGroupLayoutEntry, BindingResource, BindingType, Buffer,
    BufferBindingType, BufferDescriptor, BufferUsages, Color, CommandEncoderDescriptor, Device,
    DeviceDescriptor, Extent3d, FilterMode, FragmentState, Instance, InstanceDescriptor, LoadOp,
    MultisampleState, Operations, Origin3d, PipelineLayoutDescriptor, PresentMode, PrimitiveState,
    Queue, RenderPassColorAttachment, RenderPassDescriptor, RenderPipeline,
    RenderPipelineDescriptor, RequestAdapterOptions, Sampler, SamplerBindingType,
    SamplerDescriptor, ShaderModuleDescriptor, ShaderSource, ShaderStages, StoreOp, Surface,
    SurfaceConfiguration, SurfaceError, TexelCopyBufferLayout, TexelCopyTextureInfo, Texture,
    TextureAspect, TextureDescriptor, TextureDimension, TextureFormat, TextureSampleType,
    TextureUsages, TextureViewDescriptor, TextureViewDimension, VertexState,
};
use winit::window::Window;

use crate::UiError;
use crate::overlay::{OverlayRenderer, OverlayState};

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(fut: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut fut = pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => thread::park(),
        }
    }
}

pub(crate) enum RenderStatus {
    Presented,
    Reconfigured,
}

struct VideoTextures {
    width: u32,
    height: u32,
    format: PixelFormat,
    color_range: ColorRange,
    color_space: ColorSpace,
    y_tex: Texture,
    u_tex: Texture,
    v_tex: Texture,
    bind_group: BindGroup,
}

/// GPU renderer converting decoded NV12/YUV420P frames to RGB on the swapchain surface.
pub(crate) struct GpuRenderer {
    surface: Surface<'static>,
    device: Device,
    queue: Queue,
    config: SurfaceConfiguration,
    is_srgb_surface: bool,
    pipeline: RenderPipeline,
    bind_group_layout: BindGroupLayout,
    sampler: Sampler,
    aspect_buffer: Buffer,
    video_textures: Option<VideoTextures>,
    has_frame: bool,
    quality_mode: QualityMode,
    sharpening_enabled: bool,
    last_aspect_fields: Option<[f32; 12]>,
    overlay: OverlayRenderer,
}

impl GpuRenderer {
    pub(crate) fn new(window: Arc<Window>) -> Result<Self, UiError> {
        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);

        let instance = Instance::new(&InstanceDescriptor::default());
        let surface = instance
            .create_surface(window)
            .map_err(|err| UiError::Gpu(format!("failed to create wgpu surface: {err}")))?;

        let (adapter, device, queue) = block_on(async {
            let adapter = instance
                .request_adapter(&RequestAdapterOptions {
                    compatible_surface: Some(&surface),
                    ..Default::default()
                })
                .await
                .ok_or_else(|| UiError::Gpu(String::from("no compatible GPU adapter found")))?;

            let (device, queue) = adapter
                .request_device(&DeviceDescriptor::default(), None)
                .await
                .map_err(|err| UiError::Gpu(format!("failed to open GPU device: {err}")))?;

            Ok::<_, UiError>((adapter, device, queue))
        })?;

        let caps = surface.get_capabilities(&adapter);
        // Prefer non-sRGB swapchain so gamma-encoded BT.709 RGB output is not double-encoded.
        let surface_format = caps
            .formats
            .iter()
            .copied()
            .find(|fmt| !fmt.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| UiError::Gpu(String::from("surface reported zero formats")))?;
        let is_srgb_surface = surface_format.is_srgb();

        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Auto);

        let present_mode = if caps.present_modes.contains(&PresentMode::Mailbox) {
            PresentMode::Mailbox
        } else {
            PresentMode::Fifo
        };

        let config = SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width,
            height,
            present_mode,
            alpha_mode,
            view_formats: Vec::new(),
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("airplay_yuv_shader"),
            source: ShaderSource::Wgsl(Cow::Borrowed(include_str!("shader.wgsl"))),
        });

        let bind_group_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("airplay_yuv_bind_group_layout"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Sampler(SamplerBindingType::Filtering),
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 4,
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::Buffer {
                        ty: BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("airplay_yuv_pipeline_layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("airplay_yuv_pipeline"),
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
                targets: &[Some(surface_format.into())],
                compilation_options: Default::default(),
            }),
            primitive: PrimitiveState::default(),
            depth_stencil: None,
            multisample: MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let sampler = device.create_sampler(&SamplerDescriptor {
            label: Some("airplay_yuv_sampler"),
            address_mode_u: AddressMode::ClampToEdge,
            address_mode_v: AddressMode::ClampToEdge,
            mag_filter: FilterMode::Linear,
            min_filter: FilterMode::Linear,
            ..Default::default()
        });

        let aspect_buffer = device.create_buffer(&BufferDescriptor {
            label: Some("airplay_aspect_uniform"),
            size: 48,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let overlay = OverlayRenderer::new(&device, surface_format);

        Ok(Self {
            surface,
            device,
            queue,
            config,
            is_srgb_surface,
            pipeline,
            bind_group_layout,
            sampler,
            aspect_buffer,
            video_textures: None,
            has_frame: false,
            quality_mode: QualityMode::High,
            sharpening_enabled: true,
            last_aspect_fields: None,
            overlay,
        })
    }

    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        self.update_aspect_uniform();
    }

    pub(crate) fn clear_frame(&mut self) {
        self.has_frame = false;
    }

    pub(crate) fn set_quality_mode(&mut self, mode: QualityMode) {
        self.quality_mode = mode;
        self.update_aspect_uniform();
    }

    pub(crate) fn toggle_sharpening(&mut self) -> bool {
        self.sharpening_enabled = !self.sharpening_enabled;
        self.update_aspect_uniform();
        self.sharpening_enabled
    }

    pub(crate) fn surface_size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    pub(crate) fn video_dimensions(&self) -> Option<(u32, u32)> {
        if !self.has_frame {
            return None;
        }
        self.video_textures
            .as_ref()
            .map(|tex| (tex.width, tex.height))
    }

    pub(crate) fn upload_frame(&mut self, frame: &DecodedVideoFrame) {
        let width = frame.width;
        let height = frame.height;
        let max_dim = self.device.limits().max_texture_dimension_2d;
        if width < 2 || height < 2 || width > max_dim || height > max_dim {
            warn!(
                width,
                height, max_dim, "skipping frame with out-of-range dimensions"
            );
            return;
        }

        let format = frame.format();
        let recreate = self
            .video_textures
            .as_ref()
            .is_none_or(|tex| tex.width != width || tex.height != height || tex.format != format);
        if recreate {
            self.video_textures = Some(self.create_video_textures(
                width,
                height,
                format,
                frame.color_range,
                frame.color_space,
            ));
        }

        let Some(textures) = self.video_textures.as_mut() else {
            return;
        };
        textures.color_range = frame.color_range;
        textures.color_space = frame.color_space;

        let chroma_w = width.div_ceil(2);
        let chroma_h = height.div_ceil(2);

        match &frame.planes {
            FramePlanes::Nv12 { y, uv } => {
                write_plane(&self.queue, &textures.y_tex, y, width, height, 1);
                write_plane(&self.queue, &textures.u_tex, uv, chroma_w, chroma_h, 2);
            }
            FramePlanes::Yuv420p { y, u, v } => {
                write_plane(&self.queue, &textures.y_tex, y, width, height, 1);
                write_plane(&self.queue, &textures.u_tex, u, chroma_w, chroma_h, 1);
                write_plane(&self.queue, &textures.v_tex, v, chroma_w, chroma_h, 1);
            }
        }

        self.has_frame = true;
        self.update_aspect_uniform();
    }

    pub(crate) fn render(
        &mut self,
        overlay: Option<OverlayState>,
    ) -> Result<RenderStatus, UiError> {
        let output = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(SurfaceError::Lost | SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return Ok(RenderStatus::Reconfigured);
            }
            Err(SurfaceError::Timeout) => {
                warn!("wgpu surface acquisition timed out");
                return Ok(RenderStatus::Presented);
            }
            Err(err) => {
                return Err(UiError::Gpu(format!("surface error: {err}")));
            }
        };

        let view = output
            .texture
            .create_view(&TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor {
                label: Some("airplay_render_encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("airplay_render_pass"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Clear(Color {
                            r: 0.03,
                            g: 0.03,
                            b: 0.05,
                            a: 1.0,
                        }),
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });

            if self.has_frame
                && let Some(textures) = &self.video_textures
            {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &textures.bind_group, &[]);
                pass.draw(0..6, 0..1);
            }
        }

        if let Some(ov) = overlay
            && ov.opacity > 0.001
        {
            self.overlay.update_uniform(
                &self.queue,
                self.config.width,
                self.config.height,
                ov,
                self.is_srgb_surface,
            );
            self.overlay.render(&mut encoder, &view);
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        output.present();
        Ok(RenderStatus::Presented)
    }

    fn update_aspect_uniform(&mut self) {
        let video = self.video_textures.as_ref().map(|tex| VideoUniformMeta {
            width: tex.width,
            height: tex.height,
            format: tex.format,
            color_range: tex.color_range,
            color_space: tex.color_space,
        });
        let fields = pack_aspect_uniform(
            self.config.width,
            self.config.height,
            video,
            self.is_srgb_surface,
            self.quality_mode,
            self.sharpening_enabled,
        );
        if self.last_aspect_fields == Some(fields) {
            return;
        }
        self.last_aspect_fields = Some(fields);
        let bytes = encode_aspect_uniform_bytes(fields);
        self.queue.write_buffer(&self.aspect_buffer, 0, &bytes);
    }

    fn create_video_textures(
        &self,
        width: u32,
        height: u32,
        format: PixelFormat,
        color_range: ColorRange,
        color_space: ColorSpace,
    ) -> VideoTextures {
        let chroma_w = width.div_ceil(2).max(1);
        let chroma_h = height.div_ceil(2).max(1);

        let y_tex = create_plane_texture(
            &self.device,
            "y_plane",
            TextureFormat::R8Unorm,
            width,
            height,
        );
        let (u_tex, v_tex) = match format {
            PixelFormat::Nv12 => (
                create_plane_texture(
                    &self.device,
                    "uv_plane",
                    TextureFormat::Rg8Unorm,
                    chroma_w,
                    chroma_h,
                ),
                create_plane_texture(&self.device, "dummy_v", TextureFormat::R8Unorm, 1, 1),
            ),
            PixelFormat::Yuv420p => (
                create_plane_texture(
                    &self.device,
                    "u_plane",
                    TextureFormat::R8Unorm,
                    chroma_w,
                    chroma_h,
                ),
                create_plane_texture(
                    &self.device,
                    "v_plane",
                    TextureFormat::R8Unorm,
                    chroma_w,
                    chroma_h,
                ),
            ),
        };

        let y_view = y_tex.create_view(&TextureViewDescriptor::default());
        let u_view = u_tex.create_view(&TextureViewDescriptor::default());
        let v_view = v_tex.create_view(&TextureViewDescriptor::default());

        let bind_group = self.device.create_bind_group(&BindGroupDescriptor {
            label: Some("airplay_yuv_bind_group"),
            layout: &self.bind_group_layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&y_view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::TextureView(&u_view),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::TextureView(&v_view),
                },
                BindGroupEntry {
                    binding: 3,
                    resource: BindingResource::Sampler(&self.sampler),
                },
                BindGroupEntry {
                    binding: 4,
                    resource: self.aspect_buffer.as_entire_binding(),
                },
            ],
        });

        VideoTextures {
            width,
            height,
            format,
            color_range,
            color_space,
            y_tex,
            u_tex,
            v_tex,
            bind_group,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct VideoUniformMeta {
    width: u32,
    height: u32,
    format: PixelFormat,
    color_range: ColorRange,
    color_space: ColorSpace,
}

fn pack_aspect_uniform(
    window_width: u32,
    window_height: u32,
    video: Option<VideoUniformMeta>,
    is_srgb_surface: bool,
    quality_mode: QualityMode,
    sharpening_enabled: bool,
) -> [f32; 12] {
    let ((sx, sy), tex_w, tex_h, is_nv12, is_limited_range, color_space) = match video {
        Some(meta) => (
            compute_aspect_scale(window_width, window_height, meta.width, meta.height),
            meta.width as f32,
            meta.height as f32,
            match meta.format {
                PixelFormat::Nv12 => 1.0f32,
                PixelFormat::Yuv420p => 0.0f32,
            },
            match meta.color_range {
                ColorRange::Full => 0.0f32,
                ColorRange::Limited => 1.0f32,
            },
            match meta.color_space {
                ColorSpace::Bt709 => 0.0f32,
                ColorSpace::Bt601 => 1.0f32,
                ColorSpace::Bt2020 => 2.0f32,
            },
        ),
        None => ((1.0, 1.0), 1.0, 1.0, 0.0, 0.0, 0.0),
    };

    let is_srgb = if is_srgb_surface { 1.0f32 } else { 0.0f32 };
    let use_bicubic = match quality_mode {
        QualityMode::High | QualityMode::Balanced => 1.0f32,
        QualityMode::Resilient => 0.0f32,
    };
    let sharpness = if quality_mode == QualityMode::High && sharpening_enabled {
        0.25f32
    } else {
        0.0f32
    };

    [
        sx,
        sy,
        tex_w,
        tex_h,
        is_nv12,
        is_limited_range,
        color_space,
        is_srgb,
        use_bicubic,
        sharpness,
        0.0,
        0.0,
    ]
}

fn encode_aspect_uniform_bytes(fields: [f32; 12]) -> [u8; 48] {
    let mut bytes = [0u8; 48];
    for (dst, val) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
        *dst = val.to_le_bytes();
    }
    bytes
}

fn tex_entry(binding: u32) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility: ShaderStages::FRAGMENT,
        ty: BindingType::Texture {
            sample_type: TextureSampleType::Float { filterable: true },
            view_dimension: TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn create_plane_texture(
    device: &Device,
    label: &str,
    format: TextureFormat,
    width: u32,
    height: u32,
) -> Texture {
    device.create_texture(&TextureDescriptor {
        label: Some(label),
        size: Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn write_plane(
    queue: &Queue,
    texture: &Texture,
    data: &[u8],
    width: u32,
    height: u32,
    bytes_per_pixel: u32,
) {
    let row_bytes = width.saturating_mul(bytes_per_pixel);
    let expected = (row_bytes as usize).saturating_mul(height as usize);
    if data.len() < expected {
        return;
    }
    queue.write_texture(
        TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: Origin3d::ZERO,
            aspect: TextureAspect::All,
        },
        &data[..expected],
        TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(row_bytes),
            rows_per_image: Some(height),
        },
        Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

/// Computes normalized `(scale_x, scale_y)` multipliers to fit video inside a window with aspect ratio preserved.
#[must_use]
pub fn compute_aspect_scale(
    window_width: u32,
    window_height: u32,
    video_width: u32,
    video_height: u32,
) -> (f32, f32) {
    if window_width == 0 || window_height == 0 || video_width == 0 || video_height == 0 {
        return (1.0, 1.0);
    }

    let win_aspect = window_width as f32 / window_height as f32;
    let vid_aspect = video_width as f32 / video_height as f32;

    if vid_aspect > win_aspect {
        (1.0, win_aspect / vid_aspect)
    } else {
        (vid_aspect / win_aspect, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aspect_scale_pillarboxes_portrait_video_in_landscape_window() {
        let (sx, sy) = compute_aspect_scale(1600, 900, 900, 1600);
        assert!((sy - 1.0).abs() < 1e-5);
        assert!(sx < 0.4);
    }

    #[test]
    fn aspect_scale_letterboxes_landscape_video_in_portrait_window() {
        let (sx, sy) = compute_aspect_scale(900, 1600, 1600, 900);
        assert!((sx - 1.0).abs() < 1e-5);
        assert!(sy < 0.4);
    }

    #[test]
    fn aspect_scale_fills_window_when_ratios_match() {
        let (sx, sy) = compute_aspect_scale(1920, 1080, 1280, 720);
        assert!((sx - 1.0).abs() < 1e-5);
        assert!((sy - 1.0).abs() < 1e-5);
    }

    #[test]
    fn aspect_uniform_packs_48_bytes_for_quality_modes_and_color_spaces() {
        let meta = VideoUniformMeta {
            width: 1170,
            height: 2532,
            format: PixelFormat::Nv12,
            color_range: ColorRange::Limited,
            color_space: ColorSpace::Bt2020,
        };

        let high = pack_aspect_uniform(1080, 1920, Some(meta), true, QualityMode::High, true);
        assert!((high[2] - 1170.0).abs() < 1e-6);
        assert!((high[3] - 2532.0).abs() < 1e-6);
        assert!((high[4] - 1.0).abs() < 1e-6);
        assert!((high[5] - 1.0).abs() < 1e-6);
        assert!((high[6] - 2.0).abs() < 1e-6);
        assert!((high[7] - 1.0).abs() < 1e-6);
        assert!((high[8] - 1.0).abs() < 1e-6);
        assert!((high[9] - 0.25).abs() < 1e-6);
        assert!(high[10].abs() < 1e-6);
        assert!(high[11].abs() < 1e-6);

        let high_unsharpened =
            pack_aspect_uniform(1080, 1920, Some(meta), false, QualityMode::High, false);
        assert!((high_unsharpened[8] - 1.0).abs() < 1e-6);
        assert!(high_unsharpened[9].abs() < 1e-6);

        let balanced = pack_aspect_uniform(
            1080,
            1920,
            Some(VideoUniformMeta {
                color_space: ColorSpace::Bt601,
                ..meta
            }),
            false,
            QualityMode::Balanced,
            true,
        );
        assert!((balanced[6] - 1.0).abs() < 1e-6);
        assert!((balanced[8] - 1.0).abs() < 1e-6);
        assert!(balanced[9].abs() < 1e-6);

        let resilient = pack_aspect_uniform(
            1080,
            1920,
            Some(VideoUniformMeta {
                color_space: ColorSpace::Bt709,
                ..meta
            }),
            false,
            QualityMode::Resilient,
            true,
        );
        assert!(resilient[6].abs() < 1e-6);
        assert!(resilient[8].abs() < 1e-6);
        assert!(resilient[9].abs() < 1e-6);

        let bytes = encode_aspect_uniform_bytes(high);
        assert_eq!(bytes.len(), 48);
        assert_eq!(&bytes[36..40], &0.25f32.to_le_bytes());
    }

    #[test]
    fn aspect_uniform_defaults_when_no_video_present() {
        let fields = pack_aspect_uniform(1920, 1080, None, false, QualityMode::High, true);
        assert!((fields[0] - 1.0).abs() < 1e-6);
        assert!((fields[1] - 1.0).abs() < 1e-6);
        assert!((fields[2] - 1.0).abs() < 1e-6);
        assert!((fields[3] - 1.0).abs() < 1e-6);
        assert!(fields[4].abs() < 1e-6);
        assert!(fields[5].abs() < 1e-6);
        assert!(fields[6].abs() < 1e-6);
        assert!(fields[7].abs() < 1e-6);
        assert!((fields[8] - 1.0).abs() < 1e-6);
        assert!((fields[9] - 0.25).abs() < 1e-6);
    }
}
