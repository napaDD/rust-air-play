//! Lock-free link telemetry and adaptive quality state machine.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use airplay_core::QualityMode;

/// Lock-free atomic telemetry counters updated by video and audio stream receivers.
#[derive(Debug)]
pub(crate) struct LinkMetrics {
    pub(crate) started_at: Instant,
    pub(crate) video_bytes: AtomicU64,
    pub(crate) video_frames: AtomicU64,
    pub(crate) last_video_rx_ms: AtomicU64,
    pub(crate) video_packet_errors: AtomicU64,
    pub(crate) audio_received: AtomicU64,
    pub(crate) audio_lost: AtomicU64,
    pub(crate) audio_recovered: AtomicU64,
    pub(crate) quality_mode: AtomicU8,
}

impl Default for LinkMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl LinkMetrics {
    /// Creates a new zeroed [`LinkMetrics`] anchored to `Instant::now()`.
    pub(crate) fn new() -> Self {
        Self {
            started_at: Instant::now(),
            video_bytes: AtomicU64::new(0),
            video_frames: AtomicU64::new(0),
            last_video_rx_ms: AtomicU64::new(0),
            video_packet_errors: AtomicU64::new(0),
            audio_received: AtomicU64::new(0),
            audio_lost: AtomicU64::new(0),
            audio_recovered: AtomicU64::new(0),
            quality_mode: AtomicU8::new(0),
        }
    }

    /// Resets all atomic telemetry counters and restores [`QualityMode::High`].
    #[cfg(test)]
    pub(crate) fn reset(&self) {
        self.video_bytes.store(0, Ordering::Relaxed);
        self.video_frames.store(0, Ordering::Relaxed);
        self.last_video_rx_ms.store(0, Ordering::Relaxed);
        self.video_packet_errors.store(0, Ordering::Relaxed);
        self.audio_received.store(0, Ordering::Relaxed);
        self.audio_lost.store(0, Ordering::Relaxed);
        self.audio_recovered.store(0, Ordering::Relaxed);
        self.quality_mode.store(0, Ordering::Relaxed);
    }

    /// Records a valid received video configuration or frame payload.
    pub(crate) fn record_video_packet(&self, bytes: usize) {
        self.video_bytes
            .fetch_add(u64::try_from(bytes).unwrap_or(u64::MAX), Ordering::Relaxed);
        self.video_frames.fetch_add(1, Ordering::Relaxed);
        self.last_video_rx_ms
            .store(self.elapsed_ms(), Ordering::Relaxed);
    }

    /// Records a mirror keepalive packet (`Heartbeat` / `StreamingReport`) indicating a live static screen.
    pub(crate) fn record_video_heartbeat(&self) {
        self.last_video_rx_ms
            .store(self.elapsed_ms(), Ordering::Relaxed);
    }

    /// Records a corrupted or unparseable video packet.
    pub(crate) fn record_video_error(&self) {
        self.video_packet_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Records an accepted audio RTP packet (including retransmitted recoveries).
    pub(crate) fn record_audio_received(&self) {
        self.audio_received.fetch_add(1, Ordering::Relaxed);
    }

    /// Records `count` skipped/lost audio sequence numbers.
    pub(crate) fn record_audio_lost(&self, count: u64) {
        if count > 0 {
            self.audio_lost.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Records an audio packet successfully recovered via RTCP retransmission.
    pub(crate) fn record_audio_recovered(&self) {
        self.audio_recovered.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns the cumulative count of audio packets recovered via RTCP retransmission.
    pub(crate) fn audio_recovered_count(&self) -> u64 {
        self.audio_recovered.load(Ordering::Relaxed)
    }

    /// Returns the current adaptive [`QualityMode`].
    pub(crate) fn quality_mode(&self) -> QualityMode {
        match self.quality_mode.load(Ordering::Relaxed) {
            1 => QualityMode::Balanced,
            2 => QualityMode::Resilient,
            _ => QualityMode::High,
        }
    }

    /// Stores the current adaptive [`QualityMode`].
    pub(crate) fn set_quality_mode(&self, mode: QualityMode) {
        let raw = match mode {
            QualityMode::High => 0,
            QualityMode::Balanced => 1,
            QualityMode::Resilient => 2,
        };
        self.quality_mode.store(raw, Ordering::Relaxed);
    }

    /// Returns milliseconds elapsed since `started_at`.
    pub(crate) fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// Adaptive quality state machine with immediate downgrade and 5-second clean upgrade hysteresis.
#[derive(Debug, Default)]
pub(crate) struct LinkQualityTracker {
    mode: QualityMode,
    clean_streak_secs: u8,
    prev_bytes: u64,
    prev_frames: u64,
    prev_errors: u64,
    prev_audio_rx: u64,
    prev_audio_lost: u64,
    had_video: bool,
}

impl LinkQualityTracker {
    /// Creates a new [`LinkQualityTracker`] starting in [`QualityMode::High`].
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Evaluates metrics over `elapsed` using the current wall-clock offset from `metrics.started_at`.
    pub(crate) fn evaluate(
        &mut self,
        metrics: &LinkMetrics,
        elapsed: Duration,
    ) -> (QualityMode, u32, u8) {
        self.evaluate_with_now_ms(metrics, elapsed, metrics.elapsed_ms())
    }

    /// Evaluates metrics over `elapsed` using an explicit `now_ms` timestamp for deterministic testing.
    pub(crate) fn evaluate_with_now_ms(
        &mut self,
        metrics: &LinkMetrics,
        elapsed: Duration,
        now_ms: u64,
    ) -> (QualityMode, u32, u8) {
        let bytes = metrics.video_bytes.load(Ordering::Relaxed);
        let frames = metrics.video_frames.load(Ordering::Relaxed);
        let errors = metrics.video_packet_errors.load(Ordering::Relaxed);
        let audio_rx = metrics.audio_received.load(Ordering::Relaxed);
        let audio_lost = metrics.audio_lost.load(Ordering::Relaxed);
        let last_rx_ms = metrics.last_video_rx_ms.load(Ordering::Relaxed);

        let delta_bytes = bytes.saturating_sub(self.prev_bytes);
        let delta_frames = frames.saturating_sub(self.prev_frames);
        let delta_errors = errors.saturating_sub(self.prev_errors);
        let delta_rx = audio_rx.saturating_sub(self.prev_audio_rx);
        let delta_lost = audio_lost.saturating_sub(self.prev_audio_lost);

        self.prev_bytes = bytes;
        self.prev_frames = frames;
        self.prev_errors = errors;
        self.prev_audio_rx = audio_rx;
        self.prev_audio_lost = audio_lost;

        if delta_frames > 0 {
            self.had_video = true;
        }

        let elapsed_ms = u64::try_from(elapsed.as_millis().max(1)).unwrap_or(1);
        let video_kbps =
            u32::try_from(delta_bytes.saturating_mul(8) / elapsed_ms).unwrap_or(u32::MAX);

        let total_audio = delta_rx.saturating_add(delta_lost);
        let audio_loss_pct = delta_lost
            .saturating_mul(100)
            .checked_div(total_audio)
            .and_then(|pct| u8::try_from(pct.min(100)).ok())
            .unwrap_or(0);

        const VIDEO_STALL_BALANCED_MS: u64 = 2_500;
        const VIDEO_STALL_RESILIENT_MS: u64 = 4_000;

        let stall_ms = if self.had_video && delta_frames == 0 {
            now_ms.saturating_sub(last_rx_ms)
        } else {
            0
        };

        if audio_loss_pct > 5 || delta_errors > 0 || stall_ms >= VIDEO_STALL_RESILIENT_MS {
            self.mode = QualityMode::Resilient;
            self.clean_streak_secs = 0;
        } else if audio_loss_pct >= 1 || stall_ms >= VIDEO_STALL_BALANCED_MS {
            if self.mode == QualityMode::High {
                self.mode = QualityMode::Balanced;
            }
            self.clean_streak_secs = 0;
        } else {
            self.clean_streak_secs = self.clean_streak_secs.saturating_add(1);
            if self.clean_streak_secs >= 5 {
                self.mode = match self.mode {
                    QualityMode::Resilient => QualityMode::Balanced,
                    QualityMode::Balanced | QualityMode::High => QualityMode::High,
                };
                self.clean_streak_secs = 0;
            }
        }

        metrics.set_quality_mode(self.mode);
        (self.mode, video_kbps, audio_loss_pct)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_downgrade_on_loss_and_stall() {
        let metrics = LinkMetrics::new();
        let mut tracker = LinkQualityTracker::new();
        let one_sec = Duration::from_secs(1);

        // Before any video frames arrive, elapsed time does not trigger a video stall.
        let (mode, kbps, loss) = tracker.evaluate_with_now_ms(&metrics, one_sec, 5_000);
        assert_eq!(mode, QualityMode::High);
        assert_eq!(kbps, 0);
        assert_eq!(loss, 0);
        assert_eq!(metrics.quality_mode(), QualityMode::High);

        // 2% audio loss immediately downgrades High -> Balanced.
        for _ in 0..98 {
            metrics.record_audio_received();
        }
        metrics.record_audio_lost(2);
        let (mode, _, loss) = tracker.evaluate_with_now_ms(&metrics, one_sec, 6_000);
        assert_eq!(loss, 2);
        assert_eq!(mode, QualityMode::Balanced);
        assert_eq!(metrics.quality_mode(), QualityMode::Balanced);

        // >5% audio loss immediately downgrades to Resilient.
        for _ in 0..90 {
            metrics.record_audio_received();
        }
        metrics.record_audio_lost(10);
        let (mode, _, loss) = tracker.evaluate_with_now_ms(&metrics, one_sec, 7_000);
        assert_eq!(loss, 10);
        assert_eq!(mode, QualityMode::Resilient);
        assert_eq!(metrics.quality_mode(), QualityMode::Resilient);

        // Reset to High and verify video stall thresholds (2500ms -> Balanced, 4000ms -> Resilient).
        metrics.reset();
        let mut tracker = LinkQualityTracker::new();
        metrics.record_video_packet(125_000);
        let base_rx_ms = metrics.last_video_rx_ms.load(Ordering::Relaxed);
        let (mode, kbps, _) = tracker.evaluate_with_now_ms(&metrics, one_sec, base_rx_ms + 1_000);
        assert_eq!(mode, QualityMode::High);
        assert_eq!(kbps, 1_000);

        let (mode, kbps, _) = tracker.evaluate_with_now_ms(&metrics, one_sec, base_rx_ms + 2_500);
        assert_eq!(kbps, 0);
        assert_eq!(mode, QualityMode::Balanced);

        let (mode, _, _) = tracker.evaluate_with_now_ms(&metrics, one_sec, base_rx_ms + 4_000);
        assert_eq!(mode, QualityMode::Resilient);

        // Video packet error immediately downgrades High -> Resilient.
        metrics.reset();
        let mut tracker = LinkQualityTracker::new();
        metrics.record_video_error();
        let (mode, _, _) = tracker.evaluate_with_now_ms(&metrics, one_sec, 1_000);
        assert_eq!(mode, QualityMode::Resilient);
    }

    #[test]
    fn static_screen_heartbeats_keep_high_quality_mode() {
        let metrics = LinkMetrics::new();
        let mut tracker = LinkQualityTracker::new();
        let one_sec = Duration::from_secs(1);

        // Initial video frame arrives at t=0.
        metrics.record_video_packet(64_000);
        let base_ms = metrics.last_video_rx_ms.load(Ordering::Relaxed);
        let (mode, _, _) = tracker.evaluate_with_now_ms(&metrics, one_sec, base_ms + 500);
        assert_eq!(mode, QualityMode::High);

        // Static screen for 5 seconds with ~1s keepalive heartbeats must stay High.
        for sec in 1..=5u64 {
            let now_ms = base_ms + sec * 1_000;
            metrics
                .last_video_rx_ms
                .store(now_ms - 900, Ordering::Relaxed);
            let (mode, kbps, _) = tracker.evaluate_with_now_ms(&metrics, one_sec, now_ms);
            assert_eq!(kbps, 0);
            assert_eq!(
                mode,
                QualityMode::High,
                "static screen with active heartbeats must not downgrade at sec {sec}"
            );
        }
    }

    #[test]
    fn hysteresis_recovers_only_after_five_clean_seconds() {
        let metrics = LinkMetrics::new();
        let mut tracker = LinkQualityTracker::new();
        let one_sec = Duration::from_secs(1);

        // Force Resilient via video packet error.
        metrics.record_video_error();
        let (mode, _, _) = tracker.evaluate_with_now_ms(&metrics, one_sec, 1_000);
        assert_eq!(mode, QualityMode::Resilient);

        // 4 clean seconds must remain Resilient.
        for tick in 1..=4 {
            metrics.record_video_packet(50_000);
            for _ in 0..50 {
                metrics.record_audio_received();
            }
            let now_ms = 1_000 + tick * 1_000;
            let (mode, kbps, loss) = tracker.evaluate_with_now_ms(&metrics, one_sec, now_ms);
            assert_eq!(kbps, 400);
            assert_eq!(loss, 0);
            assert_eq!(
                mode,
                QualityMode::Resilient,
                "tick {tick} must stay Resilient"
            );
        }

        // 5th clean second upgrades Resilient -> Balanced.
        metrics.record_video_packet(50_000);
        for _ in 0..50 {
            metrics.record_audio_received();
        }
        let (mode, _, _) = tracker.evaluate_with_now_ms(&metrics, one_sec, 6_000);
        assert_eq!(mode, QualityMode::Balanced);
        assert_eq!(metrics.quality_mode(), QualityMode::Balanced);

        // 4 clean seconds in Balanced, then 1% loss resets the streak without upgrading.
        for tick in 1..=4 {
            metrics.record_video_packet(50_000);
            let (mode, _, _) =
                tracker.evaluate_with_now_ms(&metrics, one_sec, 6_000 + tick * 1_000);
            assert_eq!(
                mode,
                QualityMode::Balanced,
                "tick {tick} must stay Balanced"
            );
        }
        metrics.record_video_packet(50_000);
        for _ in 0..99 {
            metrics.record_audio_received();
        }
        metrics.record_audio_lost(1);
        let (mode, _, loss) = tracker.evaluate_with_now_ms(&metrics, one_sec, 11_000);
        assert_eq!(loss, 1);
        assert_eq!(mode, QualityMode::Balanced);

        // Now 4 clean seconds stay Balanced, and the 5th upgrades Balanced -> High.
        for tick in 1..=4 {
            metrics.record_video_packet(50_000);
            let (mode, _, _) =
                tracker.evaluate_with_now_ms(&metrics, one_sec, 11_000 + tick * 1_000);
            assert_eq!(mode, QualityMode::Balanced);
        }
        metrics.record_video_packet(50_000);
        let (mode, _, _) = tracker.evaluate_with_now_ms(&metrics, one_sec, 16_000);
        assert_eq!(mode, QualityMode::High);
        assert_eq!(metrics.quality_mode(), QualityMode::High);
    }
}
