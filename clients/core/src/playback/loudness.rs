//! Loudness normalization (ReplayGain) math and types.
//!
//! Uses ITU-R BS.1770 integrated loudness (LUFS) and sample/true peak (dBFS) to compute
//! a per-track gain that brings tracks toward a target loudness without clipping.

use serde::{Deserialize, Serialize};

/// ReplayGain 2.0 / EBU R128-derived target loudness (LUFS).
pub const DEFAULT_TARGET_LUFS: f32 = -18.0;
/// Range for the target loudness setting (LUFS).
pub const MIN_TARGET_LUFS: f32 = -23.0;
pub const MAX_TARGET_LUFS: f32 = -11.0;
/// Peak ceiling (dBFS) so normalization + lossy decoding / EQ headroom doesn't clip.
pub const PEAK_CEILING_DBFS: f32 = -1.0;
/// Maximum gain adjustment in either direction (dB), to guard against extreme outliers.
const MAX_GAIN_DB: f32 = 24.0;

/// Loudness measurements for one audio file (from `acetate-audioprint`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TrackLoudness {
    /// ITU-R BS.1770 integrated loudness; `None` for silence.
    pub loudness_lufs: Option<f64>,
    pub peak_dbfs: f64,
}

/// What normalization decided for a track at a given target loudness.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GainPlan {
    /// Applied gain in dB (clamped by peak ceiling and `MAX_GAIN_DB`).
    pub gain_db: f32,
    /// Linear amplitude multiplier (`10^(gain_db / 20)`).
    pub amplitude: f32,
    pub loudness_lufs: f32,
    pub peak_dbfs: f32,
    pub target_lufs: f32,
    /// True if the boost was reduced to keep the peak at or below `PEAK_CEILING_DBFS`.
    pub peak_limited: bool,
}

/// Computes the gain plan for `info` at `target_lufs`, or `None` for silence / invalid data.
pub fn compute_gain(info: TrackLoudness, target_lufs: f32) -> Option<GainPlan> {
    let lufs = info.loudness_lufs? as f32;
    let peak = info.peak_dbfs as f32;
    if !lufs.is_finite() || !peak.is_finite() || !target_lufs.is_finite() {
        return None;
    }
    let target = target_lufs.clamp(MIN_TARGET_LUFS, MAX_TARGET_LUFS);
    let raw_gain_db = target - lufs;
    let clamped_raw = raw_gain_db.clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
    // Only cap boosts so normalization never pushes a track into clipping. Tracks whose
    // decoded samples already exceed the ceiling (float WAVs, lossy overs, glitch spikes)
    // should still be attenuated by loudness rather than dragged far below target.
    let max_boost_db = (PEAK_CEILING_DBFS - peak).max(0.0);
    let peak_limited = clamped_raw > max_boost_db;
    let gain_db = clamped_raw.min(max_boost_db).clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
    let amplitude = 10f32.powf(gain_db / 20.0);
    Some(GainPlan {
        gain_db,
        amplitude,
        loudness_lufs: lufs,
        peak_dbfs: peak,
        target_lufs: target,
        peak_limited,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loud_track_is_attenuated() {
        let plan = compute_gain(TrackLoudness { loudness_lufs: Some(-10.0), peak_dbfs: -0.2 }, -18.0).unwrap();
        assert!((plan.gain_db - (-8.0)).abs() < 0.001);
        assert!(!plan.peak_limited);
        assert!((plan.amplitude - 10f32.powf(-8.0 / 20.0)).abs() < 1e-5);
    }

    #[test]
    fn quiet_track_is_boosted_up_to_peak_ceiling() {
        // Wants +6 dB (-18 - (-24)), but peak is -3 dBFS so max gain is +2 dB (-1 - (-3)).
        let plan = compute_gain(TrackLoudness { loudness_lufs: Some(-24.0), peak_dbfs: -3.0 }, -18.0).unwrap();
        assert!((plan.gain_db - 2.0).abs() < 0.001);
        assert!(plan.peak_limited);
    }

    #[test]
    fn quiet_track_with_headroom_gets_full_boost() {
        let plan = compute_gain(TrackLoudness { loudness_lufs: Some(-22.0), peak_dbfs: -8.0 }, -18.0).unwrap();
        assert!((plan.gain_db - 4.0).abs() < 0.001);
        assert!(!plan.peak_limited);
    }

    #[test]
    fn hot_float_track_is_attenuated_by_loudness_not_peak() {
        // Peak is +13.99 dBFS (e.g. pcm_f32le), but loudness at -11 target only calls for -8.1 dB.
        let plan = compute_gain(TrackLoudness { loudness_lufs: Some(-2.9), peak_dbfs: 13.99 }, -11.0).unwrap();
        assert!((plan.gain_db - (-8.1)).abs() < 0.001);
        assert!(!plan.peak_limited);

        let plan_default = compute_gain(TrackLoudness { loudness_lufs: Some(-2.9), peak_dbfs: 13.99 }, -18.0).unwrap();
        assert!((plan_default.gain_db - (-15.1)).abs() < 0.001);
        assert!(!plan_default.peak_limited);
    }

    #[test]
    fn quiet_track_already_above_ceiling_is_not_attenuated() {
        let plan = compute_gain(TrackLoudness { loudness_lufs: Some(-20.0), peak_dbfs: 1.5 }, -18.0).unwrap();
        assert!((plan.gain_db - 0.0).abs() < 0.001);
        assert!(plan.peak_limited);
    }

    #[test]
    fn silence_returns_none() {
        assert!(compute_gain(TrackLoudness { loudness_lufs: None, peak_dbfs: -120.0 }, -18.0).is_none());
    }
}
