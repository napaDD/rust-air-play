//! Lock-free, zero-allocation real-time audio playback output using `cpal` (WASAPI on Windows).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use airplay_core::VolumeControl;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use tracing::{info, warn};

use crate::MediaError;

const PREBUFFER_MS: usize = 50;
const MAX_BUFFER_MS: usize = 320;
const PEAK_DECAY_TAU_SECS: f32 = 0.20;
const PEAK_FLOOR: f32 = 1e-4;

struct SpscAudioRing {
    slots: Box<[AtomicU32]>,
    mask: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    // Single-writer owned by the audio callback (`fill_slice`) to prevent races with `clear()`.
    primed: AtomicBool,
    clear_requested: AtomicBool,
    needs_fade_in: AtomicBool,
    prebuffer_samples: AtomicUsize,
    min_hw_samples: AtomicUsize,
    max_samples: usize,
    channels: usize,
    sample_rate: u32,
    volume: Arc<VolumeControl>,
    smoothed_gain_bits: AtomicU32,
    gain_step_per_frame: f32,
}

impl SpscAudioRing {
    fn new(sample_rate: u32, channels: u16, volume: Arc<VolumeControl>) -> Self {
        let ch = usize::from(channels.max(1));
        let sr = sample_rate.max(1);
        let prebuffer_frames = ((sr as usize).saturating_mul(PREBUFFER_MS) / 1000).max(1);
        let max_frames =
            ((sr as usize).saturating_mul(MAX_BUFFER_MS) / 1000).max(prebuffer_frames + 1);
        let prebuffer_samples = prebuffer_frames.saturating_mul(ch);
        let max_samples = max_frames.saturating_mul(ch);
        let ring_cap = max_samples.next_power_of_two().max(2);
        let slots = (0..ring_cap)
            .map(|_| AtomicU32::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let initial_gain = volume.effective_gain();
        let gain_step_per_frame = 1.0 / (sr as f32 * 0.01).max(1.0);

        Self {
            slots,
            mask: ring_cap - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            primed: AtomicBool::new(false),
            clear_requested: AtomicBool::new(false),
            needs_fade_in: AtomicBool::new(true),
            prebuffer_samples: AtomicUsize::new(prebuffer_samples),
            min_hw_samples: AtomicUsize::new(0),
            max_samples,
            channels: ch,
            sample_rate: sr,
            volume,
            smoothed_gain_bits: AtomicU32::new(initial_gain.to_bits()),
            gain_step_per_frame,
        }
    }

    fn push(&self, incoming: &[f32]) {
        let aligned_len = (incoming.len() / self.channels) * self.channels;
        if aligned_len == 0 {
            return;
        }

        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let used = tail.wrapping_sub(head);
        let free = self.max_samples.saturating_sub(used);
        let free_aligned = (free / self.channels) * self.channels;
        let to_write = aligned_len.min(free_aligned);
        if to_write == 0 {
            return;
        }

        for (i, &sample) in incoming[..to_write].iter().enumerate() {
            let idx = tail.wrapping_add(i) & self.mask;
            self.slots[idx].store(sample.to_bits(), Ordering::Relaxed);
        }

        let new_tail = tail.wrapping_add(to_write);
        self.tail.store(new_tail, Ordering::Release);
    }

    fn clear(&self) {
        self.clear_requested.store(true, Ordering::Release);
    }

    fn update_peak_level(&self, frames: usize, batch_peak: f32) {
        let prev = self.volume.peak_level();
        let dt = frames as f32 / (self.sample_rate as f32);
        let decay = (-dt / PEAK_DECAY_TAU_SECS).exp();
        let next = (prev * decay).max(batch_peak);
        let clamped = if next < PEAK_FLOOR {
            0.0
        } else {
            next.min(1.0)
        };
        self.volume.set_peak_level(clamped);
    }

    fn fill_slice<T: SizedSample + FromSample<f32>>(&self, output: &mut [T]) {
        let callback_frames = output.len() / self.channels;

        if self.clear_requested.swap(false, Ordering::AcqRel) {
            let tail = self.tail.load(Ordering::Acquire);
            self.head.store(tail, Ordering::Release);
            self.primed.store(false, Ordering::Relaxed);
            self.needs_fade_in.store(true, Ordering::Relaxed);
            self.smoothed_gain_bits
                .store(self.volume.effective_gain().to_bits(), Ordering::Relaxed);
            self.update_peak_level(callback_frames.max(1), 0.0);
            output.fill(T::EQUILIBRIUM);
            return;
        }

        let min_prebuf = output.len().min(self.max_samples);
        self.min_hw_samples.fetch_max(min_prebuf, Ordering::Relaxed);
        self.prebuffer_samples
            .fetch_max(min_prebuf, Ordering::Relaxed);

        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let available = tail.wrapping_sub(head);

        if !self.primed.load(Ordering::Relaxed) {
            if available >= self.prebuffer_samples.load(Ordering::Relaxed) {
                self.primed.store(true, Ordering::Relaxed);
            } else {
                self.smoothed_gain_bits
                    .store(self.volume.effective_gain().to_bits(), Ordering::Relaxed);
                self.update_peak_level(callback_frames.max(1), 0.0);
                output.fill(T::EQUILIBRIUM);
                return;
            }
        }

        let to_read = available.min(output.len());
        let is_underrun = to_read < output.len();
        let mut batch_peak = 0.0f32;

        if to_read > 0 {
            let do_fade_in = self.needs_fade_in.swap(false, Ordering::Relaxed);
            let total_frames = to_read / self.channels;
            let fade_in_frames = if do_fade_in { total_frames.min(64) } else { 0 };
            let fade_out_frames = if is_underrun { total_frames.min(64) } else { 0 };
            let fade_out_start = total_frames.saturating_sub(fade_out_frames);

            let target_gain = self.volume.effective_gain();
            let mut current_gain = f32::from_bits(self.smoothed_gain_bits.load(Ordering::Relaxed));

            for frame_idx in 0..total_frames {
                let diff = target_gain - current_gain;
                if diff.abs() <= self.gain_step_per_frame {
                    current_gain = target_gain;
                } else {
                    current_gain += diff.signum() * self.gain_step_per_frame;
                }

                let mut env = 1.0f32;
                if frame_idx < fade_in_frames {
                    env *= frame_idx as f32 / fade_in_frames as f32;
                }
                if fade_out_frames > 0 && frame_idx >= fade_out_start {
                    let remaining = total_frames.saturating_sub(1 + frame_idx);
                    env *= remaining as f32 / fade_out_frames as f32;
                }
                let frame_gain = current_gain * env;

                let base = frame_idx * self.channels;
                for ch in 0..self.channels {
                    let i = base + ch;
                    let idx = head.wrapping_add(i) & self.mask;
                    let raw = f32::from_bits(self.slots[idx].load(Ordering::Relaxed));
                    let scaled = raw * frame_gain;
                    batch_peak = batch_peak.max(scaled.abs());
                    output[i] = T::from_sample(scaled);
                }
            }

            let aligned_samples = total_frames * self.channels;
            for (offset, slot) in output[aligned_samples..to_read].iter_mut().enumerate() {
                let i = aligned_samples + offset;
                let idx = head.wrapping_add(i) & self.mask;
                let raw = f32::from_bits(self.slots[idx].load(Ordering::Relaxed));
                let scaled = raw * current_gain;
                batch_peak = batch_peak.max(scaled.abs());
                *slot = T::from_sample(scaled);
            }

            self.smoothed_gain_bits
                .store(current_gain.to_bits(), Ordering::Relaxed);
            self.head
                .store(head.wrapping_add(to_read), Ordering::Release);
        }

        self.update_peak_level(callback_frames.max(1), batch_peak);

        if is_underrun {
            output[to_read..].fill(T::EQUILIBRIUM);
            self.primed.store(false, Ordering::Relaxed);
            self.needs_fade_in.store(true, Ordering::Relaxed);
        }
    }
}

/// Thread-safe, lock-free handle used by audio decoder workers to enqueue interleaved `f32` PCM samples.
#[derive(Clone)]
pub struct AudioOutputHandle {
    ring: Arc<SpscAudioRing>,
    sample_rate: u32,
    channels: u16,
}

impl AudioOutputHandle {
    /// Returns the output device sample rate in Hz.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the output device channel count.
    #[must_use]
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Pushes interleaved `f32` PCM samples, keeping buffering frame-aligned and bounded.
    pub fn push_samples(&self, samples: &[f32]) {
        self.ring.push(samples);
    }

    /// Requests immediate clearing of any buffered audio samples (e.g., on disconnect).
    pub fn clear(&self) {
        self.ring.clear();
    }

    /// Adjusts the target prebuffer latency in milliseconds (`30..=200`),
    /// clamped above the observed hardware callback floor.
    pub fn set_prebuffer_ms(&self, ms: usize) {
        let clamped = ms.clamp(30, 200);
        let target_frames = ((self.sample_rate as usize).saturating_mul(clamped) / 1000).max(1);
        let target_samples = target_frames
            .saturating_mul(self.ring.channels)
            .min(self.ring.max_samples);
        let effective = target_samples.max(self.ring.min_hw_samples.load(Ordering::Relaxed));
        self.ring
            .prebuffer_samples
            .store(effective, Ordering::Relaxed);
    }

    /// Returns the active prebuffer threshold in samples (for tests).
    #[doc(hidden)]
    #[must_use]
    pub fn prebuffer_samples(&self) -> usize {
        self.ring.prebuffer_samples.load(Ordering::Relaxed)
    }
}

/// Active `cpal` output stream. Keep this value alive for audio playback to continue.
pub struct AudioOutput {
    _stream: Stream,
    handle: AudioOutputHandle,
}

impl AudioOutput {
    /// Opens the system default audio output device and starts playback immediately with unity volume.
    pub fn open_default() -> Result<Self, MediaError> {
        Self::open_default_with_volume(Arc::new(VolumeControl::default()))
    }

    /// Opens the system default audio output device bound to a shared [`VolumeControl`].
    pub fn open_default_with_volume(volume: Arc<VolumeControl>) -> Result<Self, MediaError> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or_else(|| {
            MediaError::AudioOutput(String::from("no default audio output device found"))
        })?;

        let supported = device.default_output_config().map_err(|err| {
            MediaError::AudioOutput(format!("failed to query default audio config: {err}"))
        })?;

        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();
        let sample_rate = config.sample_rate;
        let channels = config.channels;

        let ring = Arc::new(SpscAudioRing::new(sample_rate, channels, volume));
        let handle = AudioOutputHandle {
            ring: Arc::clone(&ring),
            sample_rate,
            channels,
        };

        let stream = match sample_format {
            SampleFormat::F32 => build_stream::<f32>(&device, config, ring)?,
            SampleFormat::I16 => build_stream::<i16>(&device, config, ring)?,
            SampleFormat::U16 => build_stream::<u16>(&device, config, ring)?,
            SampleFormat::I32 => build_stream::<i32>(&device, config, ring)?,
            SampleFormat::F64 => build_stream::<f64>(&device, config, ring)?,
            other => {
                return Err(MediaError::UnsupportedFormat(format!(
                    "unsupported audio output sample format: {other:?}"
                )));
            }
        };

        stream.play().map_err(|err| {
            MediaError::AudioOutput(format!("failed to start audio playback: {err}"))
        })?;

        info!(
            sample_rate,
            channels,
            ?sample_format,
            "opened default audio output device"
        );

        Ok(Self {
            _stream: stream,
            handle,
        })
    }

    /// Returns a `Send + Sync` handle for pushing decoded PCM frames into the playback buffer.
    #[must_use]
    pub fn handle(&self) -> AudioOutputHandle {
        self.handle.clone()
    }

    /// Returns the output device sample rate in Hz.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.handle.sample_rate
    }

    /// Returns the output device channel count.
    #[must_use]
    pub fn channels(&self) -> u16 {
        self.handle.channels
    }
}

/// Creates a standalone [`AudioOutputHandle`] without opening an OS audio device (for tests).
#[doc(hidden)]
#[must_use]
pub fn test_audio_handle(sample_rate: u32, channels: u16) -> AudioOutputHandle {
    test_audio_handle_with_volume(sample_rate, channels, Arc::new(VolumeControl::default()))
}

/// Creates a standalone [`AudioOutputHandle`] bound to a shared [`VolumeControl`] (for tests).
#[doc(hidden)]
#[must_use]
pub fn test_audio_handle_with_volume(
    sample_rate: u32,
    channels: u16,
    volume: Arc<VolumeControl>,
) -> AudioOutputHandle {
    AudioOutputHandle {
        ring: Arc::new(SpscAudioRing::new(sample_rate, channels, volume)),
        sample_rate,
        channels,
    }
}

fn build_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    ring: Arc<SpscAudioRing>,
) -> Result<Stream, MediaError>
where
    T: SizedSample + FromSample<f32>,
{
    device
        .build_output_stream(
            config,
            move |output: &mut [T], _| {
                ring.fill_slice(output);
            },
            |err| {
                warn!(error = %err, "audio output stream error");
            },
            None,
        )
        .map_err(|err| {
            MediaError::AudioOutput(format!("failed to build cpal output stream: {err}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_ring(sample_rate: u32, channels: u16) -> SpscAudioRing {
        SpscAudioRing::new(sample_rate, channels, Arc::new(VolumeControl::default()))
    }

    #[test]
    fn ring_buffer_stays_silent_until_primed_and_resets_on_underrun() {
        let ring = new_ring(1000, 2);
        // 50 ms at 1000 Hz stereo = 50 frames = 100 samples
        assert_eq!(ring.prebuffer_samples.load(Ordering::Relaxed), 100);

        ring.push(&[0.5f32; 60]);
        let mut out = vec![1.0f32; 20];
        ring.fill_slice(&mut out);
        assert!(!ring.primed.load(Ordering::Relaxed));
        assert!(out.iter().all(|&s| s == 0.0));

        ring.push(&[0.5f32; 40]);
        ring.fill_slice(&mut out);
        assert!(ring.primed.load(Ordering::Relaxed));
        assert!(!ring.needs_fade_in.load(Ordering::Relaxed));
        assert!(out[0].abs() < 1e-6 && out[1].abs() < 1e-6);
        assert!((out[18] - 0.45).abs() < 1e-6 && (out[19] - 0.45).abs() < 1e-6);

        // Drain remaining 80 and request 100 -> underrun resets primed = false & schedules fade-in
        let mut big = vec![0.0f32; 100];
        ring.fill_slice(&mut big);
        assert!(!ring.primed.load(Ordering::Relaxed));
        assert!(ring.needs_fade_in.load(Ordering::Relaxed));
        assert!((big[0] - 0.5 * 39.0 / 40.0).abs() < 1e-6);
        assert!(big[78].abs() < 1e-6 && big[79].abs() < 1e-6);
        assert!(big[80..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn ring_buffer_keeps_channel_alignment_and_bounds_capacity() {
        let ring = new_ring(1000, 2);
        assert_eq!(ring.max_samples, 640);

        // Odd sample count (643) must align down to 642 and cap at 640.
        let mut data = Vec::with_capacity(643);
        for _ in 0..321 {
            data.push(1.0);
            data.push(-1.0);
        }
        data.push(9.0);
        ring.push(&data);

        let used = ring.tail.load(Ordering::Relaxed) - ring.head.load(Ordering::Relaxed);
        assert_eq!(used, 640);

        // First 64 frames fade in symmetrically across L/R, then steady full amplitude.
        let mut warmup = vec![0.0f32; 128];
        ring.fill_slice(&mut warmup);
        assert_eq!(warmup[0], 0.0);
        assert_eq!(warmup[1], 0.0);
        assert!((warmup[2] + warmup[3]).abs() < 1e-6);

        let mut out = vec![0.0f32; 2];
        ring.fill_slice(&mut out);
        assert_eq!(out, vec![1.0, -1.0]);
    }

    #[test]
    fn ring_buffer_adapts_prebuffer_to_large_hardware_slice() {
        let ring = new_ring(1000, 2); // initial prebuffer = 100, max = 640
        let mut large_out = vec![1.0f32; 200];

        // First callback observes large hardware buffer (200 > 100) and adapts prebuffer.
        ring.fill_slice(&mut large_out);
        assert_eq!(ring.min_hw_samples.load(Ordering::Relaxed), 200);
        assert_eq!(ring.prebuffer_samples.load(Ordering::Relaxed), 200);

        ring.push(&[0.25f32; 200]);
        ring.fill_slice(&mut large_out);
        assert!(ring.primed.load(Ordering::Relaxed));
        assert!(large_out[0].abs() < 1e-6);
        assert!(large_out[128..].iter().all(|&s| (s - 0.25).abs() < 1e-6));
    }

    #[test]
    fn ring_buffer_clear_silences_buffered_samples() {
        let ring = new_ring(1000, 2);
        ring.push(&[0.75f32; 120]);
        let mut warmup = vec![0.0f32; 10];
        ring.fill_slice(&mut warmup);
        assert!(ring.primed.load(Ordering::Relaxed));

        ring.clear();
        let mut out = vec![1.0f32; 20];
        ring.fill_slice(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        assert!(!ring.primed.load(Ordering::Relaxed));
        assert!(ring.needs_fade_in.load(Ordering::Relaxed));
    }

    #[test]
    fn set_prebuffer_ms_updates_threshold_and_respects_hw_floor() {
        let handle = test_audio_handle(1000, 2); // max_samples = 640 (320 ms)
        assert_eq!(handle.prebuffer_samples(), 100);

        handle.set_prebuffer_ms(100);
        assert_eq!(handle.prebuffer_samples(), 200);

        handle.set_prebuffer_ms(160);
        assert_eq!(handle.prebuffer_samples(), 320);

        // Clamps below 30 ms and above 200 ms.
        handle.set_prebuffer_ms(10);
        assert_eq!(handle.prebuffer_samples(), 60);

        handle.set_prebuffer_ms(500);
        assert_eq!(handle.prebuffer_samples(), 400);

        // Hardware callback of 240 samples (120 ms) establishes floor at 240.
        let mut hw_buf = vec![0.0f32; 240];
        handle.ring.fill_slice(&mut hw_buf);
        assert_eq!(handle.prebuffer_samples(), 400);

        handle.set_prebuffer_ms(50);
        assert_eq!(handle.prebuffer_samples(), 240);

        handle.set_prebuffer_ms(160);
        assert_eq!(handle.prebuffer_samples(), 320);

        handle.set_prebuffer_ms(50);
        assert_eq!(handle.prebuffer_samples(), 240);
    }

    #[test]
    fn underrun_fades_trailing_samples_smoothly_to_zero() {
        let ring = new_ring(1000, 2);
        // Push 180 frames (360 samples) of constant 0.8 stereo audio.
        ring.push(&[0.8f32; 360]);

        // Drain 100 frames (200 samples) so fade-in finishes; 80 frames (160 samples) remain.
        let mut first = vec![0.0f32; 200];
        ring.fill_slice(&mut first);
        assert!(ring.primed.load(Ordering::Relaxed));
        assert!(!ring.needs_fade_in.load(Ordering::Relaxed));
        assert!((first[198] - 0.8).abs() < 1e-6);

        // Request 100 frames (200 samples) while only 80 frames remain -> underrun.
        let mut out = vec![1.0f32; 200];
        ring.fill_slice(&mut out);

        // First 16 frames stay at full amplitude before the 64-frame fade-out.
        for f in 0..16 {
            assert!((out[f * 2] - 0.8).abs() < 1e-6);
            assert!((out[f * 2 + 1] - 0.8).abs() < 1e-6);
        }

        // Last 64 active frames (16..80) fade monotonically and symmetrically to 0.0.
        let mut prev = 0.8f32;
        for f in 16..80 {
            let l = out[f * 2];
            let r = out[f * 2 + 1];
            assert!(
                (l - r).abs() < 1e-6,
                "L/R must fade identically at frame {f}"
            );
            assert!(l <= prev + 1e-6 && l >= 0.0);
            prev = l;
        }
        assert!(out[158].abs() < 1e-6 && out[159].abs() < 1e-6);
        assert!(out[160..].iter().all(|&s| s == 0.0));
        assert!(!ring.primed.load(Ordering::Relaxed));
        assert!(ring.needs_fade_in.load(Ordering::Relaxed));
    }

    #[test]
    fn volume_gain_ramps_smoothly_without_clicks_and_scales_lr_symmetrically() {
        // 1000 Hz stereo -> 10ms ramp = 10 frames (0.1 gain step per frame).
        let volume = Arc::new(VolumeControl::new(1.0, false));
        let handle = test_audio_handle_with_volume(1000, 2, Arc::clone(&volume));

        // Prime and complete initial 64-frame fade-in with stereo +1.0 / -1.0.
        let mut stereo_ones = Vec::with_capacity(400);
        for _ in 0..200 {
            stereo_ones.push(1.0);
            stereo_ones.push(-1.0);
        }
        handle.push_samples(&stereo_ones);
        let mut warmup = vec![0.0f32; 160]; // 80 frames
        handle.ring.fill_slice(&mut warmup);
        assert!((warmup[158] - 1.0).abs() < 1e-6);
        assert!((warmup[159] + 1.0).abs() < 1e-6);

        // Change volume to 0.5 -> target effective_gain = 0.25 (delta = -0.75 -> 8 frames to settle).
        volume.set_volume(0.5);
        let mut out = vec![0.0f32; 40]; // 20 frames
        handle.ring.fill_slice(&mut out);

        // Frame 0 steps from 1.0 to 0.9 (not an abrupt jump to 0.25).
        assert!((out[0] - 0.9).abs() < 1e-5);
        assert!((out[1] + 0.9).abs() < 1e-5);

        let mut prev_mag = 1.0f32;
        for f in 0..20 {
            let l = out[f * 2];
            let r = out[f * 2 + 1];
            assert!(
                (l + r).abs() < 1e-5,
                "L and R must be scaled identically at frame {f}: l={l}, r={r}"
            );
            assert!(l <= prev_mag + 1e-5);
            assert!(
                prev_mag - l <= 0.1 + 1e-5,
                "step must not exceed gain_step_per_frame"
            );
            prev_mag = l;
        }
        // By frame 19, gain has smoothly converged to 0.25.
        assert!((out[38] - 0.25).abs() < 1e-5);
        assert!((out[39] + 0.25).abs() < 1e-5);
    }

    #[test]
    fn mute_ramps_to_zero_and_peak_level_rises_and_decays_to_zero() {
        let volume = Arc::new(VolumeControl::new(1.0, false));
        let ring = SpscAudioRing::new(1000, 2, Arc::clone(&volume));

        ring.push(&[0.8f32; 400]);
        let mut out = vec![0.0f32; 200]; // 100 frames
        ring.fill_slice(&mut out);
        assert!((volume.peak_level() - 0.8).abs() < 1e-5);

        // Mute -> ramps down to 0.0 within 10 frames.
        volume.set_muted(true);
        let mut muted_out = vec![0.0f32; 60]; // 30 frames
        ring.fill_slice(&mut muted_out);
        assert!(muted_out[58].abs() < 1e-6 && muted_out[59].abs() < 1e-6);

        // Clear and run silent callbacks -> peak_level decays smoothly all the way to 0.0.
        ring.clear();
        let mut silence = vec![0.0f32; 200]; // 100ms per callback at 1000 Hz stereo
        for _ in 0..30 {
            ring.fill_slice(&mut silence);
        }
        assert_eq!(volume.peak_level(), 0.0);
    }
}
