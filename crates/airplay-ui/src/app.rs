//! `winit` application handler driving video frames, input shortcuts, and the GPU volume OSD.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use airplay_core::{DecodedVideoFrame, QualityMode, SessionEvent};
use tracing::{error, info, warn};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::keyboard::{Key, ModifiersState, NamedKey};
#[cfg(target_os = "windows")]
use winit::platform::windows::WindowAttributesExtWindows;
use winit::window::{Fullscreen, Icon, Window, WindowAttributes, WindowId};

use crate::gpu::{GpuRenderer, RenderStatus};
use crate::overlay::{
    MixerHit, MixerLayout, OverlayState, hit_test_mixer, is_in_bottom_hover_zone,
    slider_normalized_from_x,
};
use crate::{RendererConfig, UiEvent};

const WINDOW_ICON_32_RGBA: &[u8] = include_bytes!("../assets/icon-32.rgba");
const WINDOW_ICON_32_DIM: u32 = 32;
#[cfg(any(target_os = "windows", test))]
const TASKBAR_ICON_128_RGBA: &[u8] = include_bytes!("../assets/icon-128.rgba");
#[cfg(any(target_os = "windows", test))]
const TASKBAR_ICON_128_DIM: u32 = 128;

const OSD_HOLD_DURATION: Duration = Duration::from_millis(2_500);
const OSD_HOVER_EXIT_FADE: Duration = Duration::from_millis(350);
const OSD_FADE_SECS: f32 = 0.35;
const OSD_FRAME_INTERVAL: Duration = Duration::from_millis(16);

fn load_window_icon() -> Option<Icon> {
    match Icon::from_rgba(
        WINDOW_ICON_32_RGBA.to_vec(),
        WINDOW_ICON_32_DIM,
        WINDOW_ICON_32_DIM,
    ) {
        Ok(icon) => Some(icon),
        Err(err) => {
            warn!(error = %err, "failed to construct embedded window icon");
            None
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn load_taskbar_icon() -> Option<Icon> {
    match Icon::from_rgba(
        TASKBAR_ICON_128_RGBA.to_vec(),
        TASKBAR_ICON_128_DIM,
        TASKBAR_ICON_128_DIM,
    ) {
        Ok(icon) => Some(icon),
        Err(err) => {
            warn!(error = %err, "failed to construct embedded taskbar icon");
            None
        }
    }
}

pub(crate) struct MirrorApp {
    config: RendererConfig,
    window: Option<Arc<Window>>,
    renderer: Option<GpuRenderer>,
    latest_frame: Arc<Mutex<Option<DecodedVideoFrame>>>,
    frame_pending: Arc<AtomicBool>,
    is_minimized: bool,
    on_close: Option<Box<dyn FnOnce() + Send>>,
    status_text: String,
    resolution_text: Option<String>,
    fps_window_start: Instant,
    fps_frames: u32,
    last_fps: Option<f64>,
    quality_mode: QualityMode,
    bitrate_kbps: Option<u32>,
    modifiers: ModifiersState,
    cursor_pos: Option<(f32, f32)>,
    dragging_slider: bool,
    osd_pinned: bool,
    osd_visible_until: Option<Instant>,
    osd_active: bool,
    last_osd_redraw: Instant,
}

impl MirrorApp {
    pub(crate) fn new(
        config: RendererConfig,
        latest_frame: Arc<Mutex<Option<DecodedVideoFrame>>>,
        frame_pending: Arc<AtomicBool>,
        on_close: Box<dyn FnOnce() + Send>,
    ) -> Self {
        let now = Instant::now();
        Self {
            config,
            window: None,
            renderer: None,
            latest_frame,
            frame_pending,
            is_minimized: false,
            on_close: Some(on_close),
            status_text: String::from("Waiting for AirPlay connection..."),
            resolution_text: None,
            fps_window_start: now,
            fps_frames: 0,
            last_fps: None,
            quality_mode: QualityMode::High,
            bitrate_kbps: None,
            modifiers: ModifiersState::empty(),
            cursor_pos: None,
            dragging_slider: false,
            osd_pinned: false,
            osd_visible_until: None,
            osd_active: false,
            last_osd_redraw: now,
        }
    }

    fn notify_closed(&mut self) {
        if let Some(cb) = self.on_close.take() {
            cb();
        }
    }

    fn format_title(&self) -> String {
        let mut title = format!("{} — {}", self.config.title, self.status_text);
        if let Some(res) = &self.resolution_text {
            title.push_str(" | ");
            title.push_str(res);
        }
        if let Some(fps_val) = self.last_fps {
            let _ = write!(title, " | {fps_val:.1} fps");
        }
        if let Some(kbps) = self.bitrate_kbps {
            let mbps = f64::from(kbps) / 1000.0;
            let _ = write!(title, " | {mbps:.1} Mbps");
        }
        match self.quality_mode {
            QualityMode::High => {}
            QualityMode::Balanced => title.push_str(" | [Adaptive]"),
            QualityMode::Resilient => title.push_str(" | [Weak Wi-Fi]"),
        }
        if self.config.volume.is_muted() {
            title.push_str(" | Muted");
        } else {
            let pct = (self.config.volume.volume() * 100.0).round() as u32;
            let _ = write!(title, " | Vol {pct}%");
        }
        title
    }

    fn update_title(&self) {
        let Some(window) = &self.window else {
            return;
        };
        window.set_title(&self.format_title());
    }

    fn request_redraw(&self) {
        if !self.is_minimized
            && let Some(window) = &self.window
        {
            window.request_redraw();
        }
    }

    fn current_surface_size(&self) -> Option<(u32, u32)> {
        if let Some(renderer) = &self.renderer {
            Some(renderer.surface_size())
        } else {
            self.window.as_ref().map(|w| {
                let s = w.inner_size();
                (s.width, s.height)
            })
        }
    }

    fn is_cursor_in_hover_zone(&self) -> bool {
        let (Some((_, cy)), Some((_, h))) = (self.cursor_pos, self.current_surface_size()) else {
            return false;
        };
        is_in_bottom_hover_zone(h, cy)
    }

    fn osd_opacity(&self, now: Instant) -> f32 {
        if self.osd_pinned || self.dragging_slider || self.is_cursor_in_hover_zone() {
            return 1.0;
        }
        let Some(until) = self.osd_visible_until else {
            return 0.0;
        };
        if now >= until {
            return 0.0;
        }
        let remaining = until.saturating_duration_since(now).as_secs_f32();
        (remaining / OSD_FADE_SECS).clamp(0.0, 1.0)
    }

    fn show_osd(&mut self) {
        self.osd_visible_until = Some(Instant::now() + OSD_HOLD_DURATION);
    }

    fn overlay_state(&self, now: Instant) -> Option<OverlayState> {
        let opacity = self.osd_opacity(now);
        if opacity <= 0.001 {
            return None;
        }
        Some(OverlayState {
            volume: self.config.volume.volume(),
            muted: self.config.volume.is_muted(),
            peak_level: self.config.volume.peak_level(),
            opacity,
        })
    }

    fn apply_slider_position(&mut self, normalized: f32) {
        self.config.volume.set_volume(normalized);
        if normalized > 0.0 {
            self.config.volume.set_muted(false);
        }
        self.show_osd();
        self.update_title();
        self.request_redraw();
    }

    fn toggle_fullscreen(&self) {
        let Some(window) = &self.window else {
            return;
        };
        if window.fullscreen().is_some() {
            window.set_fullscreen(None);
        } else {
            window.set_fullscreen(Some(Fullscreen::Borderless(None)));
        }
    }

    fn handle_focus_lost(&mut self) {
        self.modifiers = ModifiersState::empty();
        if self.dragging_slider {
            self.dragging_slider = false;
            self.show_osd();
            self.request_redraw();
        }
    }
}

impl Drop for MirrorApp {
    fn drop(&mut self) {
        self.notify_closed();
    }
}

impl ApplicationHandler<UiEvent> for MirrorApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let mut attrs = WindowAttributes::default()
            .with_title(&self.config.title)
            .with_inner_size(LogicalSize::new(
                self.config.initial_width,
                self.config.initial_height,
            ))
            .with_window_icon(load_window_icon());

        #[cfg(target_os = "windows")]
        {
            attrs = attrs.with_taskbar_icon(load_taskbar_icon());
        }

        let window = match event_loop.create_window(attrs) {
            Ok(win) => Arc::new(win),
            Err(err) => {
                error!(error = %err, "failed to create mirror window");
                self.notify_closed();
                event_loop.exit();
                return;
            }
        };

        match GpuRenderer::new(Arc::clone(&window)) {
            Ok(mut renderer) => {
                info!("GPU mirror window initialized");
                renderer.set_quality_mode(self.quality_mode);
                let size = window.inner_size();
                self.is_minimized = size.width == 0 || size.height == 0;
                self.window = Some(window);
                self.renderer = Some(renderer);
                self.update_title();
            }
            Err(err) => {
                error!(error = %err, "failed to initialize wgpu renderer");
                self.notify_closed();
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UiEvent) {
        match event {
            UiEvent::FrameAvailable => {
                self.frame_pending.store(false, Ordering::Release);
                let maybe_frame = self
                    .latest_frame
                    .lock()
                    .ok()
                    .and_then(|mut guard| guard.take());
                let Some(frame) = maybe_frame else {
                    return;
                };

                self.resolution_text = Some(format!("{}x{}", frame.width, frame.height));
                if let Some(renderer) = &mut self.renderer {
                    renderer.upload_frame(&frame);
                }
                self.fps_frames += 1;
                let elapsed = self.fps_window_start.elapsed().as_secs_f64();
                if elapsed >= 1.0 {
                    self.last_fps = Some(f64::from(self.fps_frames) / elapsed);
                    self.update_title();
                    self.fps_frames = 0;
                    self.fps_window_start = Instant::now();
                }
                self.request_redraw();
            }
            UiEvent::Session(session_event) => {
                match session_event {
                    SessionEvent::Connected { client_addr } => {
                        self.status_text = format!("Connected ({client_addr})");
                    }
                    SessionEvent::StreamConfigured { width, height, .. } => {
                        self.status_text = String::from("Mirroring");
                        self.resolution_text = Some(format!("{width}x{height}"));
                    }
                    SessionEvent::LinkQuality {
                        mode, video_kbps, ..
                    } => {
                        let mode_changed = self.quality_mode != mode;
                        self.quality_mode = mode;
                        self.bitrate_kbps = (video_kbps > 0).then_some(video_kbps);
                        if let Some(renderer) = &mut self.renderer {
                            renderer.set_quality_mode(mode);
                            if mode_changed {
                                self.request_redraw();
                            }
                        }
                    }
                    SessionEvent::VolumeChanged { .. } => {
                        self.show_osd();
                        self.request_redraw();
                    }
                    SessionEvent::Disconnected => {
                        self.status_text = String::from("Waiting for AirPlay connection...");
                        self.resolution_text = None;
                        self.fps_frames = 0;
                        self.last_fps = None;
                        self.quality_mode = QualityMode::High;
                        self.bitrate_kbps = None;
                        if let Ok(mut guard) = self.latest_frame.lock() {
                            guard.take();
                        }
                        if let Some(renderer) = &mut self.renderer {
                            renderer.clear_frame();
                            renderer.set_quality_mode(QualityMode::High);
                        }
                        self.request_redraw();
                    }
                }
                self.update_title();
            }
            UiEvent::Shutdown => {
                self.notify_closed();
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                self.notify_closed();
                event_loop.exit();
            }
            WindowEvent::Resized(new_size) => {
                self.is_minimized = new_size.width == 0 || new_size.height == 0;
                if !self.is_minimized {
                    if let Some(renderer) = &mut self.renderer {
                        renderer.resize(new_size.width, new_size.height);
                    }
                    self.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers = new_mods.state();
            }
            WindowEvent::Focused(false) => {
                self.handle_focus_lost();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let dir = match delta {
                    MouseScrollDelta::LineDelta(_, y) => {
                        if y > 0.0 {
                            1.0
                        } else if y < 0.0 {
                            -1.0
                        } else {
                            0.0
                        }
                    }
                    MouseScrollDelta::PixelDelta(pos) => {
                        if pos.y > 0.0 {
                            1.0
                        } else if pos.y < 0.0 {
                            -1.0
                        } else {
                            0.0
                        }
                    }
                };
                if dir != 0.0 {
                    let step = if self.modifiers.shift_key() {
                        0.02
                    } else {
                        0.05
                    };
                    self.config.volume.adjust_volume(dir * step);
                    self.show_osd();
                    self.update_title();
                    self.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let cx = position.x as f32;
                let cy = position.y as f32;
                let was_hover = self.is_cursor_in_hover_zone();
                self.cursor_pos = Some((cx, cy));
                let now_hover = self.is_cursor_in_hover_zone();

                if self.dragging_slider
                    && let Some((w, h)) = self.current_surface_size()
                {
                    let layout = MixerLayout::compute(w, h);
                    let norm = slider_normalized_from_x(&layout, cx);
                    self.apply_slider_position(norm);
                } else if now_hover != was_hover {
                    if !now_hover && !self.osd_pinned {
                        let fade_until = Instant::now() + OSD_HOVER_EXIT_FADE;
                        if self.osd_visible_until.is_none_or(|t| t < fade_until) {
                            self.osd_visible_until = Some(fade_until);
                        }
                    }
                    self.request_redraw();
                }
            }
            WindowEvent::CursorLeft { .. } => {
                let was_hover = self.is_cursor_in_hover_zone();
                self.cursor_pos = None;
                if was_hover && !self.dragging_slider && !self.osd_pinned {
                    let fade_until = Instant::now() + OSD_HOVER_EXIT_FADE;
                    if self.osd_visible_until.is_none_or(|t| t < fade_until) {
                        self.osd_visible_until = Some(fade_until);
                    }
                    self.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => match state {
                ElementState::Pressed => {
                    let now = Instant::now();
                    if self.osd_opacity(now) > 0.01
                        && let (Some((cx, cy)), Some((w, h))) =
                            (self.cursor_pos, self.current_surface_size())
                    {
                        let layout = MixerLayout::compute(w, h);
                        match hit_test_mixer(&layout, cx, cy) {
                            MixerHit::MuteButton => {
                                self.config.volume.toggle_mute();
                                self.show_osd();
                                self.update_title();
                                self.request_redraw();
                            }
                            MixerHit::Slider { normalized } => {
                                self.dragging_slider = true;
                                self.apply_slider_position(normalized);
                            }
                            MixerHit::PillBody => {
                                self.show_osd();
                                self.request_redraw();
                            }
                            MixerHit::Outside => {}
                        }
                    }
                }
                ElementState::Released => {
                    if self.dragging_slider {
                        self.dragging_slider = false;
                        self.show_osd();
                        self.request_redraw();
                    }
                }
            },
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                match event.logical_key.as_ref() {
                    Key::Named(NamedKey::ArrowUp) | Key::Character("+") | Key::Character("=") => {
                        self.config.volume.adjust_volume(0.05);
                        self.show_osd();
                        self.update_title();
                        self.request_redraw();
                    }
                    Key::Named(NamedKey::ArrowDown) | Key::Character("-") => {
                        self.config.volume.adjust_volume(-0.05);
                        self.show_osd();
                        self.update_title();
                        self.request_redraw();
                    }
                    Key::Character(s) if !event.repeat && s.eq_ignore_ascii_case("m") => {
                        self.config.volume.toggle_mute();
                        self.show_osd();
                        self.update_title();
                        self.request_redraw();
                    }
                    Key::Character(s) if !event.repeat && s.eq_ignore_ascii_case("v") => {
                        self.osd_pinned = !self.osd_pinned;
                        if self.osd_pinned {
                            self.show_osd();
                        } else {
                            self.osd_visible_until = None;
                        }
                        self.request_redraw();
                    }
                    Key::Named(NamedKey::F11) if !event.repeat => self.toggle_fullscreen(),
                    Key::Named(NamedKey::Enter) if !event.repeat && self.modifiers.alt_key() => {
                        self.toggle_fullscreen();
                    }
                    Key::Character(s) if !event.repeat && s.eq_ignore_ascii_case("s") => {
                        if let Some(renderer) = &mut self.renderer {
                            let enabled = renderer.toggle_sharpening();
                            info!(sharpening = enabled, "toggled CAS sharpening");
                            self.request_redraw();
                        }
                    }
                    Key::Character("1") if !event.repeat => {
                        if let (Some(win), Some(renderer)) = (&self.window, &self.renderer)
                            && let Some((vw, vh)) = renderer.video_dimensions()
                        {
                            let (target_w, target_h) = clamp_video_size_to_monitor(
                                vw,
                                vh,
                                win.current_monitor().map(|m| m.size()),
                            );
                            let _ = win.request_inner_size(PhysicalSize::new(target_w, target_h));
                        }
                    }
                    _ => {}
                }
            }
            WindowEvent::RedrawRequested => {
                if self.is_minimized {
                    return;
                }
                let overlay = self.overlay_state(Instant::now());
                if let Some(renderer) = &mut self.renderer {
                    match renderer.render(overlay) {
                        Ok(RenderStatus::Presented) => {}
                        Ok(RenderStatus::Reconfigured) => {
                            self.request_redraw();
                        }
                        Err(err) => {
                            error!(error = %err, "wgpu render error");
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let opacity = self.osd_opacity(now);
        if !self.is_minimized && opacity > 0.001 {
            self.osd_active = true;
            if now.saturating_duration_since(self.last_osd_redraw) >= OSD_FRAME_INTERVAL {
                self.last_osd_redraw = now;
                self.request_redraw();
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                self.last_osd_redraw + OSD_FRAME_INTERVAL,
            ));
        } else {
            if self.osd_active {
                self.osd_active = false;
                self.osd_visible_until = None;
                self.request_redraw();
            }
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.notify_closed();
    }
}

fn clamp_video_size_to_monitor(
    video_w: u32,
    video_h: u32,
    monitor_size: Option<PhysicalSize<u32>>,
) -> (u32, u32) {
    let Some(monitor) = monitor_size else {
        return (video_w, video_h);
    };
    if monitor.width == 0 || monitor.height == 0 || video_w == 0 || video_h == 0 {
        return (video_w, video_h);
    }
    if video_w <= monitor.width && video_h <= monitor.height {
        return (video_w, video_h);
    }
    let scale_x = f64::from(monitor.width) / f64::from(video_w);
    let scale_y = f64::from(monitor.height) / f64::from(video_h);
    let scale = scale_x.min(scale_y);
    let target_w = (f64::from(video_w) * scale)
        .round()
        .clamp(1.0, f64::from(monitor.width)) as u32;
    let target_h = (f64::from(video_h) * scale)
        .round()
        .clamp(1.0, f64::from(monitor.height)) as u32;
    (target_w, target_h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> MirrorApp {
        let mut app = MirrorApp::new(
            RendererConfig::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicBool::new(false)),
            Box::new(|| {}),
        );
        app.status_text = String::from("Mirroring");
        app.resolution_text = Some(String::from("1170x2532"));
        app
    }

    #[test]
    fn title_formats_bitrate_quality_volume_and_preserves_cached_fps() {
        let mut app = test_app();
        app.bitrate_kbps = Some(12_500);
        app.last_fps = Some(60.0);
        assert_eq!(
            app.format_title(),
            "RustPlay PC — Mirroring | 1170x2532 | 60.0 fps | 12.5 Mbps | Vol 100%"
        );

        app.quality_mode = QualityMode::Balanced;
        app.config.volume.set_volume(0.65);
        assert_eq!(
            app.format_title(),
            "RustPlay PC — Mirroring | 1170x2532 | 60.0 fps | 12.5 Mbps | [Adaptive] | Vol 65%"
        );

        app.quality_mode = QualityMode::Resilient;
        app.bitrate_kbps = Some(3_400);
        app.last_fps = Some(59.9);
        app.config.volume.set_muted(true);
        assert_eq!(
            app.format_title(),
            "RustPlay PC — Mirroring | 1170x2532 | 59.9 fps | 3.4 Mbps | [Weak Wi-Fi] | Muted"
        );

        app.last_fps = None;
        app.config.volume.set_muted(false);
        assert_eq!(
            app.format_title(),
            "RustPlay PC — Mirroring | 1170x2532 | 3.4 Mbps | [Weak Wi-Fi] | Vol 65%"
        );
    }

    #[test]
    fn clamp_video_size_keeps_native_when_smaller_than_monitor() {
        assert_eq!(
            clamp_video_size_to_monitor(1170, 2532, Some(PhysicalSize::new(3840, 2600))),
            (1170, 2532)
        );
        assert_eq!(clamp_video_size_to_monitor(1170, 2532, None), (1170, 2532));
    }

    #[test]
    fn clamp_video_size_preserves_aspect_when_larger_than_monitor() {
        let (w, h) = clamp_video_size_to_monitor(1290, 2796, Some(PhysicalSize::new(2560, 1440)));
        assert_eq!(h, 1440);
        assert!(w <= 2560);
        let orig_aspect = 1290.0_f64 / 2796.0_f64;
        let clamped_aspect = f64::from(w) / f64::from(h);
        assert!((orig_aspect - clamped_aspect).abs() < 0.002);

        assert_eq!(
            clamp_video_size_to_monitor(3840, 2160, Some(PhysicalSize::new(1920, 1080))),
            (1920, 1080)
        );
    }

    #[test]
    fn embedded_window_and_taskbar_icons_are_valid() {
        assert!(load_window_icon().is_some());
        assert!(load_taskbar_icon().is_some());
    }

    #[test]
    fn focus_loss_clears_modifiers_and_releases_slider_drag() {
        let mut app = test_app();
        app.modifiers = ModifiersState::ALT | ModifiersState::SHIFT;
        app.dragging_slider = true;
        assert!((app.osd_opacity(Instant::now()) - 1.0).abs() < 1e-6);

        app.handle_focus_lost();
        assert!(app.modifiers.is_empty());
        assert!(!app.dragging_slider);
        assert!(app.osd_visible_until.is_some());
        assert_eq!(
            app.osd_opacity(Instant::now() + OSD_HOLD_DURATION + Duration::from_secs(1)),
            0.0
        );
    }
}
