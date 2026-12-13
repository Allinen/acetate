//! ReplayGain / loudness normalization for playback.
//!
//! Each playing track is wrapped in `Normalized`, which scales its samples to match the
//! target loudness (LUFS) without exceeding the peak ceiling. Both the global settings
//! (`LoudnessConfig`) and the track's measured loudness (`TrackLoudnessSlot`) are shared
//! atomically with the audio thread, so toggling normalization or receiving measurements
//! mid-track ramps smoothly without clicking.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

use acetate_core::playback::loudness::{compute_gain, GainPlan, TrackLoudness, DEFAULT_TARGET_LUFS};
use rodio::source::SeekError;
use rodio::{ChannelCount, Sample, SampleRate, Source};

/// Global loudness normalization settings, shared between the audio thread and tracks.
pub struct LoudnessConfig {
    version: AtomicU64,
    enabled: AtomicBool,
    target_lufs: AtomicU32,
}

impl Default for LoudnessConfig {
    fn default() -> Self {
        LoudnessConfig {
            version: AtomicU64::new(0),
            enabled: AtomicBool::new(false),
            target_lufs: AtomicU32::new(DEFAULT_TARGET_LUFS.to_bits()),
        }
    }
}

impl LoudnessConfig {
    pub fn set(&self, enabled: bool, target_lufs: f32) {
        self.enabled.store(enabled, Relaxed);
        self.target_lufs.store(target_lufs.to_bits(), Relaxed);
        self.version.fetch_add(1, Relaxed);
    }

    pub fn read(&self) -> (bool, f32) {
        (self.enabled.load(Relaxed), f32::from_bits(self.target_lufs.load(Relaxed)))
    }
}

/// Measured loudness for a single track, populated ahead of playback or as soon as fetched.
pub struct TrackLoudnessSlot {
    version: AtomicU64,
    has_info: AtomicBool,
    loudness_lufs: AtomicU32,
    peak_dbfs: AtomicU32,
}

impl Default for TrackLoudnessSlot {
    fn default() -> Self {
        TrackLoudnessSlot {
            version: AtomicU64::new(0),
            has_info: AtomicBool::new(false),
            loudness_lufs: AtomicU32::new(f32::NAN.to_bits()),
            peak_dbfs: AtomicU32::new(0.0f32.to_bits()),
        }
    }
}

impl TrackLoudnessSlot {
    pub fn new(info: Option<TrackLoudness>) -> Arc<Self> {
        let slot = Arc::new(Self::default());
        if let Some(info) = info {
            slot.set(info);
        }
        slot
    }

    pub fn set(&self, info: TrackLoudness) {
        let lufs = info.loudness_lufs.map(|v| v as f32).unwrap_or(f32::NAN);
        self.loudness_lufs.store(lufs.to_bits(), Relaxed);
        self.peak_dbfs.store((info.peak_dbfs as f32).to_bits(), Relaxed);
        self.has_info.store(true, Relaxed);
        self.version.fetch_add(1, Relaxed);
    }

    pub fn read(&self) -> Option<TrackLoudness> {
        if !self.has_info.load(Relaxed) {
            return None;
        }
        let lufs = f32::from_bits(self.loudness_lufs.load(Relaxed));
        let peak = f32::from_bits(self.peak_dbfs.load(Relaxed));
        Some(TrackLoudness {
            loudness_lufs: if lufs.is_finite() { Some(lufs as f64) } else { None },
            peak_dbfs: peak as f64,
        })
    }
}

/// What normalization is doing for the currently playing track (for the UI).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LoudnessState {
    /// Measurement is still being fetched from the server.
    Pending,
    /// No measurement is available (offline uncached, non-track source, or silent file).
    Unavailable,
    /// Active gain plan applied to the track.
    Applied(GainPlan),
}

/// Passes a source through per-track loudness normalization.
pub struct Normalized<S> {
    inner: S,
    config: Arc<LoudnessConfig>,
    slot: Arc<TrackLoudnessSlot>,
    config_version: u64,
    slot_version: u64,
    current_gain: f32,
    target_gain: f32,
    ramp_remaining: usize,
    ramp_step: f32,
}

impl<S: Source> Normalized<S> {
    pub fn new(inner: S, config: Arc<LoudnessConfig>, slot: Arc<TrackLoudnessSlot>) -> Self {
        let config_version = config.version.load(Relaxed);
        let slot_version = slot.version.load(Relaxed);
        let gain = Self::desired_gain(&config, &slot);
        Normalized {
            inner,
            config,
            slot,
            config_version,
            slot_version,
            current_gain: gain,
            target_gain: gain,
            ramp_remaining: 0,
            ramp_step: 0.0,
        }
    }

    fn desired_gain(config: &LoudnessConfig, slot: &TrackLoudnessSlot) -> f32 {
        let (enabled, target_lufs) = config.read();
        if !enabled {
            return 1.0;
        }
        slot.read().and_then(|info| compute_gain(info, target_lufs)).map(|p| p.amplitude).unwrap_or(1.0)
    }

    fn refresh(&mut self) {
        let cv = self.config.version.load(Relaxed);
        let sv = self.slot.version.load(Relaxed);
        if cv == self.config_version && sv == self.slot_version {
            return;
        }
        self.config_version = cv;
        self.slot_version = sv;
        let next_gain = Self::desired_gain(&self.config, &self.slot);
        if (next_gain - self.target_gain).abs() > 1e-6 {
            self.target_gain = next_gain;
            // ~20 ms ramp across all channels so mid-track changes never click.
            let samples = (self.inner.sample_rate().get() as usize * self.inner.channels().get() as usize / 50).max(1);
            self.ramp_remaining = samples;
            self.ramp_step = (self.target_gain - self.current_gain) / samples as f32;
        }
    }
}

impl<S: Source> Iterator for Normalized<S> {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        let sample = self.inner.next()?;
        self.refresh();
        if self.ramp_remaining > 0 {
            self.current_gain += self.ramp_step;
            self.ramp_remaining -= 1;
            if self.ramp_remaining == 0 {
                self.current_gain = self.target_gain;
            }
        }
        Some(sample * self.current_gain)
    }
}

impl<S: Source> Source for Normalized<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }

    fn channels(&self) -> ChannelCount {
        self.inner.channels()
    }

    fn sample_rate(&self) -> SampleRate {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZero;

    use rodio::buffer::SamplesBuffer;

    use super::*;

    fn test_source(samples: Vec<f32>) -> SamplesBuffer {
        SamplesBuffer::new(NonZero::new(2).unwrap(), NonZero::new(48000).unwrap(), samples)
    }

    #[test]
    fn disabled_passes_samples_unchanged() {
        let config = Arc::new(LoudnessConfig::default());
        let slot = TrackLoudnessSlot::new(Some(TrackLoudness { loudness_lufs: Some(-10.0), peak_dbfs: -0.5 }));
        let mut src = Normalized::new(test_source(vec![0.5, -0.5, 0.25]), config, slot);
        assert_eq!(src.next(), Some(0.5));
        assert_eq!(src.next(), Some(-0.5));
        assert_eq!(src.next(), Some(0.25));
    }

    #[test]
    fn enabled_scales_samples_by_computed_gain() {
        let config = Arc::new(LoudnessConfig::default());
        config.set(true, -18.0);
        let slot = TrackLoudnessSlot::new(Some(TrackLoudness { loudness_lufs: Some(-12.0), peak_dbfs: -0.5 }));
        let expected = 10f32.powf(-6.0 / 20.0);
        let mut src = Normalized::new(test_source(vec![0.8, -0.4]), config, slot);
        assert!((src.next().unwrap() - 0.8 * expected).abs() < 1e-5);
        assert!((src.next().unwrap() - (-0.4 * expected)).abs() < 1e-5);
    }

    #[test]
    fn toggling_mid_track_ramps_smoothly_to_new_gain() {
        let config = Arc::new(LoudnessConfig::default());
        let slot = TrackLoudnessSlot::new(Some(TrackLoudness { loudness_lufs: Some(-12.0), peak_dbfs: -0.5 }));
        let samples = vec![1.0; 4000];
        let mut src = Normalized::new(test_source(samples), config.clone(), slot);
        assert_eq!(src.next(), Some(1.0));
        config.set(true, -18.0);
        let second = src.next().unwrap();
        let target = 10f32.powf(-6.0 / 20.0);
        assert!(second < 1.0 && second > target, "expected intermediate ramp sample, got {second}");
        let mut last = second;
        for s in src {
            last = s;
        }
        assert!((last - target).abs() < 1e-5);
    }
}
