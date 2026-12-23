//! Lock-free shared volume, mute, and live peak-level state for the AirPlay receiver.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Lock-free, thread-safe volume controller shared across RTSP, audio DSP, and GPU OSD.
#[derive(Debug)]
pub struct VolumeControl {
    volume_bits: AtomicU32,
    muted: AtomicBool,
    peak_level_bits: AtomicU32,
}

impl Default for VolumeControl {
    fn default() -> Self {
        Self::new(1.0, false)
    }
}

impl VolumeControl {
    /// Creates a new [`VolumeControl`] with an initial normalized volume (`0.0..=1.0`) and mute flag.
    ///
    /// Non-finite (`NaN`) initial values fall back to `1.0`; out-of-range values are clamped to `0.0..=1.0`.
    #[must_use]
    pub fn new(initial_volume: f32, muted: bool) -> Self {
        let sanitized = if initial_volume.is_nan() {
            1.0
        } else {
            initial_volume.clamp(0.0, 1.0)
        };
        Self {
            volume_bits: AtomicU32::new(sanitized.to_bits()),
            muted: AtomicBool::new(muted),
            peak_level_bits: AtomicU32::new(0.0f32.to_bits()),
        }
    }

    /// Returns the normalized volume slider position in `0.0..=1.0`.
    #[must_use]
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    /// Sets the normalized volume in `0.0..=1.0`. `NaN` inputs are ignored.
    pub fn set_volume(&self, v: f32) {
        if v.is_nan() {
            return;
        }
        let clamped = v.clamp(0.0, 1.0);
        self.volume_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// Atomically adjusts the normalized volume by `delta`, clamping to `0.0..=1.0`.
    ///
    /// Non-finite deltas are ignored and return the unchanged volume. Increasing the volume
    /// (`delta > 0.0`) automatically unmutes audio playback.
    pub fn adjust_volume(&self, delta: f32) -> f32 {
        if !delta.is_finite() {
            return self.volume();
        }
        let mut current_bits = self.volume_bits.load(Ordering::Relaxed);
        let updated = loop {
            let current = f32::from_bits(current_bits);
            let next = (current + delta).clamp(0.0, 1.0);
            match self.volume_bits.compare_exchange_weak(
                current_bits,
                next.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break next,
                Err(observed) => current_bits = observed,
            }
        };
        if delta > 0.0 {
            self.set_muted(false);
        }
        updated
    }

    /// Returns `true` when audio playback is muted.
    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Sets the mute state without discarding the stored volume slider position.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Flips the mute state and returns the new `is_muted` value.
    pub fn toggle_mute(&self) -> bool {
        !self.muted.fetch_xor(true, Ordering::Relaxed)
    }

    /// Applies an AirPlay RTSP volume value in decibels (`-30.0..=0.0`, or `<= -140.0` for mute).
    ///
    /// Non-finite values are ignored. Muting preserves the previous normalized volume position
    /// so unmuting locally restores the prior slider level.
    pub fn apply_rtsp_volume_db(&self, db: f32) {
        if !db.is_finite() {
            return;
        }
        if db <= -140.0 {
            self.set_muted(true);
        } else {
            let v = ((db + 30.0) / 30.0).clamp(0.0, 1.0);
            self.set_volume(v);
            self.set_muted(false);
        }
    }

    /// Returns the current volume in AirPlay RTSP decibels (`-144.0` when muted or zero, else `-30.0..=0.0`).
    #[must_use]
    pub fn rtsp_volume_db(&self) -> f32 {
        let v = self.volume();
        if self.is_muted() || v <= 0.0 {
            -144.0
        } else {
            v * 30.0 - 30.0
        }
    }

    /// Returns the perceptual linear DSP gain multiplier (`0.0` when muted, else `volume * volume`).
    #[must_use]
    pub fn effective_gain(&self) -> f32 {
        let v = self.volume();
        if self.is_muted() || v <= 0.0 {
            0.0
        } else {
            v * v
        }
    }

    /// Updates the live post-gain audio peak meter level (`0.0..=1.0`). Non-finite inputs store `0.0`.
    pub fn set_peak_level(&self, level: f32) {
        let sanitized = if level.is_finite() {
            level.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.peak_level_bits
            .store(sanitized.to_bits(), Ordering::Relaxed);
    }

    /// Returns the latest live post-gain audio peak level (`0.0..=1.0`).
    #[must_use]
    pub fn peak_level(&self) -> f32 {
        f32::from_bits(self.peak_level_bits.load(Ordering::Relaxed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_new_sanitize_and_clamp() {
        let def = VolumeControl::default();
        assert!((def.volume() - 1.0).abs() < 1e-6);
        assert!(!def.is_muted());
        assert_eq!(def.peak_level(), 0.0);

        let nan_vc = VolumeControl::new(f32::NAN, true);
        assert!((nan_vc.volume() - 1.0).abs() < 1e-6);
        assert!(nan_vc.is_muted());

        let pos_inf = VolumeControl::new(f32::INFINITY, false);
        assert!((pos_inf.volume() - 1.0).abs() < 1e-6);

        let neg_inf = VolumeControl::new(f32::NEG_INFINITY, false);
        assert_eq!(neg_inf.volume(), 0.0);

        let clamped_hi = VolumeControl::new(2.5, false);
        assert!((clamped_hi.volume() - 1.0).abs() < 1e-6);

        let clamped_lo = VolumeControl::new(-0.5, false);
        assert_eq!(clamped_lo.volume(), 0.0);
    }

    #[test]
    fn set_volume_ignores_nan_and_clamps_bounds() {
        let vc = VolumeControl::new(0.4, false);
        vc.set_volume(f32::NAN);
        assert!((vc.volume() - 0.4).abs() < 1e-6);

        vc.set_volume(1.8);
        assert!((vc.volume() - 1.0).abs() < 1e-6);

        vc.set_volume(-0.2);
        assert_eq!(vc.volume(), 0.0);

        vc.set_volume(f32::INFINITY);
        assert!((vc.volume() - 1.0).abs() < 1e-6);

        vc.set_volume(f32::NEG_INFINITY);
        assert_eq!(vc.volume(), 0.0);
    }

    #[test]
    fn adjust_volume_clamps_unmutes_on_positive_and_ignores_non_finite() {
        let vc = VolumeControl::new(0.5, true);

        assert!((vc.adjust_volume(f32::NAN) - 0.5).abs() < 1e-6);
        assert!(vc.is_muted());

        assert!((vc.adjust_volume(f32::INFINITY) - 0.5).abs() < 1e-6);
        assert!(vc.is_muted());

        // Negative delta keeps muted state.
        let down = vc.adjust_volume(-0.1);
        assert!((down - 0.4).abs() < 1e-6);
        assert!(vc.is_muted());

        // Positive delta unmutes automatically.
        let up = vc.adjust_volume(0.15);
        assert!((up - 0.55).abs() < 1e-6);
        assert!(!vc.is_muted());

        // Clamps to 1.0 and 0.0.
        assert!((vc.adjust_volume(5.0) - 1.0).abs() < 1e-6);
        assert_eq!(vc.adjust_volume(-5.0), 0.0);
    }

    #[test]
    fn toggle_mute_flips_state_and_returns_new_value() {
        let vc = VolumeControl::default();
        assert!(!vc.is_muted());
        assert!(vc.toggle_mute());
        assert!(vc.is_muted());
        assert!(!vc.toggle_mute());
        assert!(!vc.is_muted());
    }

    #[test]
    fn rtsp_volume_db_round_trips_and_preserves_slider_on_mute() {
        let vc = VolumeControl::default();

        vc.apply_rtsp_volume_db(0.0);
        assert!((vc.volume() - 1.0).abs() < 1e-6);
        assert!(!vc.is_muted());
        assert!((vc.rtsp_volume_db() - 0.0).abs() < 1e-5);

        vc.apply_rtsp_volume_db(-15.0);
        assert!((vc.volume() - 0.5).abs() < 1e-6);
        assert!(!vc.is_muted());
        assert!((vc.rtsp_volume_db() - (-15.0)).abs() < 1e-5);

        // Mute via -144.0 dB preserves the 0.5 slider position.
        vc.apply_rtsp_volume_db(-144.0);
        assert!(vc.is_muted());
        assert!((vc.volume() - 0.5).abs() < 1e-6);
        assert!((vc.rtsp_volume_db() - (-144.0)).abs() < 1e-5);

        // Unmuting locally restores 0.5 (-15.0 dB).
        vc.set_muted(false);
        assert!((vc.volume() - 0.5).abs() < 1e-6);
        assert!((vc.rtsp_volume_db() - (-15.0)).abs() < 1e-5);

        // -30.0 dB maps to 0.0 normalized volume (which reports -144.0 dB).
        vc.apply_rtsp_volume_db(-30.0);
        assert_eq!(vc.volume(), 0.0);
        assert!(!vc.is_muted());
        assert!((vc.rtsp_volume_db() - (-144.0)).abs() < 1e-5);

        // Non-finite dB values are ignored.
        vc.set_volume(0.75);
        vc.apply_rtsp_volume_db(f32::NAN);
        vc.apply_rtsp_volume_db(f32::INFINITY);
        vc.apply_rtsp_volume_db(f32::NEG_INFINITY);
        assert!((vc.volume() - 0.75).abs() < 1e-6);
        assert!(!vc.is_muted());
    }

    #[test]
    fn effective_gain_uses_quadratic_curve_and_zero_when_muted() {
        let vc = VolumeControl::new(0.5, false);
        assert!((vc.effective_gain() - 0.25).abs() < 1e-6);

        vc.set_volume(1.0);
        assert!((vc.effective_gain() - 1.0).abs() < 1e-6);

        vc.set_muted(true);
        assert_eq!(vc.effective_gain(), 0.0);

        vc.set_muted(false);
        vc.set_volume(0.0);
        assert_eq!(vc.effective_gain(), 0.0);
    }

    #[test]
    fn peak_level_sanitizes_and_clamps() {
        let vc = VolumeControl::default();
        vc.set_peak_level(0.72);
        assert!((vc.peak_level() - 0.72).abs() < 1e-6);

        vc.set_peak_level(1.5);
        assert!((vc.peak_level() - 1.0).abs() < 1e-6);

        vc.set_peak_level(-0.3);
        assert_eq!(vc.peak_level(), 0.0);

        vc.set_peak_level(f32::NAN);
        assert_eq!(vc.peak_level(), 0.0);

        vc.set_peak_level(f32::INFINITY);
        assert_eq!(vc.peak_level(), 0.0);
    }
}
