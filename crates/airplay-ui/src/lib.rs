//! Native Windows GPU video window built on `winit` and `wgpu`.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub(crate) mod app;
pub(crate) mod gpu;
pub mod overlay;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use airplay_core::{DecodedVideoFrame, SessionEvent, VolumeControl};
use thiserror::Error;
use winit::event_loop::{EventLoop, EventLoopProxy};

use crate::app::MirrorApp;

pub use gpu::compute_aspect_scale;

/// Errors returned by the windowing and GPU rendering layer.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum UiError {
    /// Window event loop creation or execution failure.
    #[error("window error: {0}")]
    Window(String),

    /// GPU initialization or rendering failure.
    #[error("GPU renderer error: {0}")]
    Gpu(String),
}

#[derive(Debug)]
pub(crate) enum UiEvent {
    FrameAvailable,
    Session(SessionEvent),
    Shutdown,
}

/// Thread-safe handle for delivering frames, session updates, and shutdown signals to the UI loop.
///
/// Uses a single-slot mailbox for video frames so dragging or minimizing the window on Windows
/// never accumulates decoded frames in an unbounded event queue.
#[derive(Clone)]
pub struct UiHandle {
    proxy: EventLoopProxy<UiEvent>,
    latest_frame: Arc<Mutex<Option<DecodedVideoFrame>>>,
    frame_pending: Arc<AtomicBool>,
}

impl UiHandle {
    /// Delivers the latest decoded video frame, overwriting any unconsumed older frame.
    pub fn push_frame(&self, frame: DecodedVideoFrame) {
        if let Ok(mut guard) = self.latest_frame.lock() {
            *guard = Some(frame);
        }
        if !self.frame_pending.swap(true, Ordering::AcqRel) {
            let _ = self.proxy.send_event(UiEvent::FrameAvailable);
        }
    }

    /// Delivers a protocol/session lifecycle event to the UI thread.
    pub fn push_session_event(&self, event: SessionEvent) {
        let _ = self.proxy.send_event(UiEvent::Session(event));
    }

    /// Requests the UI window and event loop to close.
    pub fn request_shutdown(&self) {
        let _ = self.proxy.send_event(UiEvent::Shutdown);
    }
}

/// Configuration for the native mirroring window.
#[derive(Debug, Clone)]
pub struct RendererConfig {
    /// Base window title (status, FPS, bitrate, and volume are appended dynamically).
    pub title: String,
    /// Initial logical window width.
    pub initial_width: u32,
    /// Initial logical window height.
    pub initial_height: u32,
    /// Shared lock-free volume control driving the GPU mixer OSD and window title.
    pub volume: Arc<VolumeControl>,
}

impl Default for RendererConfig {
    fn default() -> Self {
        Self {
            title: String::from("RustPlay PC"),
            initial_width: 540,
            initial_height: 960,
            volume: Arc::new(VolumeControl::default()),
        }
    }
}

/// Runs the native `winit` event loop on the current (main) thread until the window closes.
///
/// `on_ready` is invoked once with the [`UiHandle`] before entering the loop so a
/// background AirPlay runtime can push frames and session events into the window.
/// `on_close` is invoked when the window is closed or destroyed.
pub fn run_window(
    config: RendererConfig,
    on_ready: impl FnOnce(UiHandle),
    on_close: impl FnOnce() + Send + 'static,
) -> Result<(), UiError> {
    let event_loop = EventLoop::<UiEvent>::with_user_event()
        .build()
        .map_err(|err| UiError::Window(format!("failed to create event loop: {err}")))?;

    let latest_frame = Arc::new(Mutex::new(None));
    let frame_pending = Arc::new(AtomicBool::new(false));
    let handle = UiHandle {
        proxy: event_loop.create_proxy(),
        latest_frame: Arc::clone(&latest_frame),
        frame_pending: Arc::clone(&frame_pending),
    };
    on_ready(handle);

    let mut app = MirrorApp::new(config, latest_frame, frame_pending, Box::new(on_close));

    event_loop
        .run_app(&mut app)
        .map_err(|err| UiError::Window(format!("event loop exited with error: {err}")))
}
