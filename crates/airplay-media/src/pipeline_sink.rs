//! Non-blocking threaded decode pipelines implementing [`MediaSink`] for video and audio.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use airplay_core::{
    AudioPacket, CoreError, DecodedVideoFrame, MediaSink, QualityMode, SessionEvent, VideoCodec,
    VideoPacket,
};
use tracing::{debug, warn};

use crate::{AudioDecoder, AudioOutput, AudioOutputHandle, MediaError, VideoDecoder};

const VIDEO_QUEUE_CAPACITY: usize = 32;
const AUDIO_QUEUE_CAPACITY: usize = 64;

enum VideoQueueItem {
    Packet(VideoPacket),
    Reset,
}

struct VideoQueueState {
    items: VecDeque<VideoQueueItem>,
    closed: bool,
    waiting_for_idr: bool,
}

enum AudioQueueItem {
    Packet(AudioPacket),
    Reset,
}

struct AudioQueueState {
    items: VecDeque<AudioQueueItem>,
    closed: bool,
}

/// Builder for [`VideoPipelineSink`] coordinating video decoding, optional audio playback, and lifecycle.
pub struct MediaPipelineBuilder {
    video_decoder: Box<dyn VideoDecoder>,
    on_frame: Box<dyn Fn(DecodedVideoFrame) + Send>,
    on_event: Arc<dyn Fn(SessionEvent) + Send + Sync>,
    audio_decoder: Option<Box<dyn AudioDecoder>>,
    audio_output: Option<AudioOutput>,
    audio_handle: Option<AudioOutputHandle>,
}

impl MediaPipelineBuilder {
    /// Creates a new builder with a video decoder and UI callbacks.
    pub fn new(
        video_decoder: Box<dyn VideoDecoder>,
        on_frame: Box<dyn Fn(DecodedVideoFrame) + Send>,
        on_event: Arc<dyn Fn(SessionEvent) + Send + Sync>,
    ) -> Self {
        Self {
            video_decoder,
            on_frame,
            on_event,
            audio_decoder: None,
            audio_output: None,
            audio_handle: None,
        }
    }

    /// Attaches an audio decoder and owns the [`AudioOutput`] stream for the pipeline lifetime.
    #[must_use]
    pub fn with_audio(mut self, decoder: Box<dyn AudioDecoder>, output: AudioOutput) -> Self {
        let handle = output.handle();
        self.audio_decoder = Some(decoder);
        self.audio_output = Some(output);
        self.audio_handle = Some(handle);
        self
    }

    /// Attaches an audio decoder with an existing [`AudioOutputHandle`] (useful for tests).
    #[must_use]
    pub fn with_audio_handle(
        mut self,
        decoder: Box<dyn AudioDecoder>,
        handle: AudioOutputHandle,
    ) -> Self {
        self.audio_decoder = Some(decoder);
        self.audio_handle = Some(handle);
        self
    }

    /// Spawns the configured worker threads and returns the [`VideoPipelineSink`].
    pub fn build(self) -> Result<VideoPipelineSink, MediaError> {
        let video_queue = Arc::new((
            Mutex::new(VideoQueueState {
                items: VecDeque::with_capacity(VIDEO_QUEUE_CAPACITY),
                closed: false,
                waiting_for_idr: false,
            }),
            Condvar::new(),
        ));

        let video_worker_queue = Arc::clone(&video_queue);
        let mut video_decoder = self.video_decoder;
        let on_frame = self.on_frame;
        let video_handle = thread::Builder::new()
            .name(String::from("airplay-video-decoder"))
            .spawn(move || {
                run_video_worker(
                    &video_worker_queue,
                    video_decoder.as_mut(),
                    on_frame.as_ref(),
                );
            })?;

        let (audio_queue, audio_worker, audio_handle) =
            if let (Some(mut audio_decoder), Some(audio_out_handle)) =
                (self.audio_decoder, self.audio_handle)
            {
                let queue = Arc::new((
                    Mutex::new(AudioQueueState {
                        items: VecDeque::with_capacity(AUDIO_QUEUE_CAPACITY),
                        closed: false,
                    }),
                    Condvar::new(),
                ));
                let worker_queue = Arc::clone(&queue);
                let out_handle_worker = audio_out_handle.clone();
                let handle = match thread::Builder::new()
                    .name(String::from("airplay-audio-decoder"))
                    .spawn(move || {
                        run_audio_worker(&worker_queue, audio_decoder.as_mut(), &out_handle_worker);
                    }) {
                    Ok(handle) => handle,
                    Err(err) => {
                        if let Ok(mut state) = video_queue.0.lock() {
                            state.closed = true;
                            video_queue.1.notify_all();
                        }
                        let _ = video_handle.join();
                        return Err(err.into());
                    }
                };
                (Some(queue), Some(handle), Some(audio_out_handle))
            } else {
                (None, None, None)
            };

        Ok(VideoPipelineSink {
            video_queue,
            video_worker: Mutex::new(Some(video_handle)),
            audio_queue,
            audio_worker: Mutex::new(audio_worker),
            audio_handle,
            _audio_output: self.audio_output,
            on_event_cb: self.on_event,
        })
    }
}

/// Receives video and audio packets on non-blocking bounded queues, decodes them on worker threads,
/// and forwards decoded video frames to the UI and decoded PCM samples to [`AudioOutputHandle`].
pub struct VideoPipelineSink {
    video_queue: Arc<(Mutex<VideoQueueState>, Condvar)>,
    video_worker: Mutex<Option<JoinHandle<()>>>,
    audio_queue: Option<Arc<(Mutex<AudioQueueState>, Condvar)>>,
    audio_worker: Mutex<Option<JoinHandle<()>>>,
    audio_handle: Option<AudioOutputHandle>,
    _audio_output: Option<AudioOutput>,
    on_event_cb: Arc<dyn Fn(SessionEvent) + Send + Sync>,
}

fn run_video_worker(
    queue: &(Mutex<VideoQueueState>, Condvar),
    decoder: &mut dyn VideoDecoder,
    on_frame: &(dyn Fn(DecodedVideoFrame) + Send),
) {
    let (lock, cv) = queue;
    loop {
        let item = {
            let Ok(mut state) = lock.lock() else {
                break;
            };
            while state.items.is_empty() && !state.closed {
                state = match cv.wait(state) {
                    Ok(s) => s,
                    Err(_) => return,
                };
            }
            if let Some(next) = state.items.pop_front() {
                next
            } else if state.closed {
                break;
            } else {
                continue;
            }
        };

        match item {
            VideoQueueItem::Packet(packet) => match decoder.decode(&packet) {
                Ok(frames) => {
                    for frame in frames {
                        on_frame(frame);
                    }
                }
                Err(err) => {
                    warn!(error = %err, "video decoder failed on packet");
                }
            },
            VideoQueueItem::Reset => {
                if let Err(err) = decoder.reset() {
                    warn!(error = %err, "video decoder reset failed");
                }
            }
        }
    }

    if let Ok(remaining) = decoder.flush() {
        for frame in remaining {
            on_frame(frame);
        }
    }
    debug!("video decoder worker thread exited");
}

fn run_audio_worker(
    queue: &(Mutex<AudioQueueState>, Condvar),
    decoder: &mut dyn AudioDecoder,
    audio_output: &AudioOutputHandle,
) {
    let (lock, cv) = queue;
    loop {
        let item = {
            let Ok(mut state) = lock.lock() else {
                break;
            };
            while state.items.is_empty() && !state.closed {
                state = match cv.wait(state) {
                    Ok(s) => s,
                    Err(_) => return,
                };
            }
            if let Some(next) = state.items.pop_front() {
                next
            } else if state.closed {
                break;
            } else {
                continue;
            }
        };

        match item {
            AudioQueueItem::Packet(packet) => match decoder.decode(&packet) {
                Ok(samples) => audio_output.push_samples(&samples),
                Err(err) => {
                    warn!(error = %err, "audio decoder failed on packet");
                }
            },
            AudioQueueItem::Reset => {
                audio_output.clear();
                if let Err(err) = decoder.reset() {
                    warn!(error = %err, "audio decoder reset failed");
                }
            }
        }
    }
    debug!("audio decoder worker thread exited");
}

impl MediaSink for VideoPipelineSink {
    fn on_video(&self, packet: VideoPacket) -> Result<(), CoreError> {
        let (lock, cv) = &*self.video_queue;
        let mut state = lock
            .lock()
            .map_err(|_| CoreError::Sink(String::from("VideoPipelineSink video mutex poisoned")))?;
        if state.closed {
            return Ok(());
        }

        if packet.is_config {
            state.waiting_for_idr = false;
            if state.items.len() >= VIDEO_QUEUE_CAPACITY {
                if let Some(evict_idx) = state
                    .items
                    .iter()
                    .position(|item| matches!(item, VideoQueueItem::Packet(p) if !p.is_config))
                {
                    state.items.remove(evict_idx);
                } else {
                    state.items.pop_front();
                }
            }
            state.items.push_back(VideoQueueItem::Packet(packet));
            cv.notify_one();
            return Ok(());
        }

        if state.waiting_for_idr {
            if is_idr_packet(&packet) {
                state.waiting_for_idr = false;
            } else {
                debug!("dropping predicted frame while waiting for next IDR keyframe");
                return Ok(());
            }
        }

        if state.items.len() >= VIDEO_QUEUE_CAPACITY {
            if is_non_reference_packet(&packet) {
                debug!("video queue full; dropping non-reference frame");
                return Ok(());
            }
            if is_idr_packet(&packet) {
                // Evict stale predicted frames so the fresh IDR gets decoded cleanly,
                // while preserving pending resets and codec config headers.
                state.items.retain(|item| {
                    matches!(item, VideoQueueItem::Reset)
                        || matches!(item, VideoQueueItem::Packet(p) if p.is_config)
                });
                state.items.push_back(VideoQueueItem::Packet(packet));
                cv.notify_one();
                return Ok(());
            }
            debug!("video queue full; dropping frame and waiting for next IDR");
            state.waiting_for_idr = true;
            return Ok(());
        }

        state.items.push_back(VideoQueueItem::Packet(packet));
        cv.notify_one();
        Ok(())
    }

    fn on_audio(&self, packet: AudioPacket) -> Result<(), CoreError> {
        let Some(audio_queue) = &self.audio_queue else {
            return Ok(());
        };
        let (lock, cv) = &**audio_queue;
        let mut state = lock
            .lock()
            .map_err(|_| CoreError::Sink(String::from("VideoPipelineSink audio mutex poisoned")))?;
        if state.closed {
            return Ok(());
        }

        if state.items.len() >= AUDIO_QUEUE_CAPACITY {
            debug!("audio decoder queue full; dropping packet");
            return Ok(());
        }
        state.items.push_back(AudioQueueItem::Packet(packet));
        cv.notify_one();
        Ok(())
    }

    fn on_event(&self, event: SessionEvent) -> Result<(), CoreError> {
        match &event {
            SessionEvent::LinkQuality { mode, .. } => {
                if let Some(handle) = &self.audio_handle {
                    handle.set_prebuffer_ms(match mode {
                        QualityMode::High => 50,
                        QualityMode::Balanced => 100,
                        QualityMode::Resilient => 160,
                    });
                }
            }
            SessionEvent::Disconnected => {
                if let Ok(mut state) = self.video_queue.0.lock()
                    && !state.closed
                {
                    state.items.clear();
                    state.waiting_for_idr = false;
                    state.items.push_back(VideoQueueItem::Reset);
                    self.video_queue.1.notify_one();
                }
                if let Some(audio_queue) = &self.audio_queue
                    && let Ok(mut state) = audio_queue.0.lock()
                    && !state.closed
                {
                    state.items.clear();
                    state.items.push_back(AudioQueueItem::Reset);
                    audio_queue.1.notify_one();
                }
                if let Some(handle) = &self.audio_handle {
                    handle.clear();
                }
            }
            SessionEvent::Connected { .. }
            | SessionEvent::StreamConfigured { .. }
            | SessionEvent::VolumeChanged { .. } => {}
        }
        (self.on_event_cb)(event);
        Ok(())
    }
}

impl Drop for VideoPipelineSink {
    fn drop(&mut self) {
        if let Ok(mut state) = self.video_queue.0.lock() {
            state.closed = true;
            self.video_queue.1.notify_all();
        }
        if let Some(audio_queue) = &self.audio_queue
            && let Ok(mut state) = audio_queue.0.lock()
        {
            state.closed = true;
            audio_queue.1.notify_all();
        }
        if let Ok(mut worker_guard) = self.video_worker.lock()
            && let Some(handle) = worker_guard.take()
        {
            let _ = handle.join();
        }
        if let Ok(mut worker_guard) = self.audio_worker.lock()
            && let Some(handle) = worker_guard.take()
        {
            let _ = handle.join();
        }
    }
}

fn scan_annex_b_nal_headers(data: &[u8], mut f: impl FnMut(u8) -> bool) -> bool {
    let mut i = 0usize;
    while i + 3 < data.len() {
        let start_code_len = if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            Some(4)
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            Some(3)
        } else {
            None
        };

        if let Some(sc_len) = start_code_len {
            let nal_idx = i + sc_len;
            if nal_idx < data.len() && f(data[nal_idx]) {
                return true;
            }
            i = nal_idx;
        } else {
            i += 1;
        }
    }
    false
}

fn is_idr_packet(packet: &VideoPacket) -> bool {
    match packet.codec {
        VideoCodec::H264 => scan_annex_b_nal_headers(&packet.data, |hdr| (hdr & 0x1F) == 5),
        VideoCodec::Hevc => scan_annex_b_nal_headers(&packet.data, |hdr| {
            let nal_type = (hdr >> 1) & 0x3F;
            (16..=21).contains(&nal_type)
        }),
    }
}

fn is_non_reference_packet(packet: &VideoPacket) -> bool {
    match packet.codec {
        VideoCodec::H264 => {
            let mut saw_nal = false;
            let mut any_ref = false;
            scan_annex_b_nal_headers(&packet.data, |hdr| {
                saw_nal = true;
                if (hdr & 0x60) != 0 {
                    any_ref = true;
                    return true;
                }
                false
            });
            saw_nal && !any_ref
        }
        VideoCodec::Hevc => false,
    }
}
