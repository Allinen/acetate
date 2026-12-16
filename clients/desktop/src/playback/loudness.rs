//! ReplayGain / loudness normalization for playback.
//!
//! Each playing track is wrapped in `Normalized`, which scales its samples to match the
//! target loudness (LUFS) without exceeding the peak ceiling. Both the global settings
//! (`LoudnessConfig`) and the track's measured loudness (`TrackLoudnessSlot`) are shared
//! atomically with the audio thread, so toggling normalization or receiving measurements
//! mid-track ramps smoothly without clicking.

use std::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use std::sync::Arc;
use std::time::Duration;

use acetate_core::playback::loudness::{compute_gain, GainPlan, TrackLoudness, DEFAULT_TARGET_LUFS};
use rodio::source::SeekError;
use rodio::{ChannelCount, Sample, SampleRate, Source};

/// Global loudness normalization settings, shared between the audio thread and tracks.
/// Packed into a single `AtomicU64` (bit 32 = enabled, low 32 bits = `target_lufs` bits)
/// so updates are atomic and cannot tear across threads.
pub struct LoudnessConfig {
    packed: AtomicU64,
}

impl LoudnessConfig {
    fn pack(enabled: bool, target_lufs: f32) -> u64 {
        ((enabled as u64) << 32) | (target_lufs.to_bits() as u64)
    }

    fn unpack(packed: u64) -> (bool, f32) {
        ((packed >> 32) != 0, f32::from_bits(packed as u32))
    }
}

impl Default for LoudnessConfig {
    fn default() -> Self {
        LoudnessConfig {
            packed: AtomicU64::new(Self::pack(false, DEFAULT_TARGET_LUFS)),
        }
    }
}

impl LoudnessConfig {
    pub fn set(&self, enabled: bool, target_lufs: f32) {
        self.packed.store(Self::pack(enabled, target_lufs), Release);
    }

    pub fn read(&self) -> (bool, f32) {
        Self::unpack(self.packed.load(Acquire))
    }
}

/// Measured loudness for a single track, populated ahead of playback or as soon as fetched.
/// Both floats are packed into one `AtomicU64` published via `version` (`Release`/`Acquire`).
pub struct TrackLoudnessSlot {
    version: AtomicU64,
    payload: AtomicU64,
}

impl Default for TrackLoudnessSlot {
    fn default() -> Self {
        TrackLoudnessSlot {
            version: AtomicU64::new(0),
            payload: AtomicU64::new(0),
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
        let peak = info.peak_dbfs as f32;
        let packed = (lufs.to_bits() as u64) | ((peak.to_bits() as u64) << 32);
        self.payload.store(packed, Relaxed);
        self.version.fetch_add(1, Release);
    }

    pub fn read(&self) -> Option<TrackLoudness> {
        if self.version.load(Acquire) == 0 {
            return None;
        }
        let packed = self.payload.load(Relaxed);
        let lufs = f32::from_bits(packed as u32);
        let peak = f32::from_bits((packed >> 32) as u32);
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
    config_packed: u64,
    slot_version: u64,
    current_gain: f32,
    target_gain: f32,
    ramp_remaining: usize,
    ramp_step: f32,
}

impl<S: Source> Normalized<S> {
    pub fn new(inner: S, config: Arc<LoudnessConfig>, slot: Arc<TrackLoudnessSlot>) -> Self {
        let config_packed = config.packed.load(Acquire);
        let slot_version = slot.version.load(Acquire);
        let gain = Self::desired_gain(&config, &slot);
        Normalized {
            inner,
            config,
            slot,
            config_packed,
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
        let cp = self.config.packed.load(Acquire);
        let sv = self.slot.version.load(Acquire);
        if cp == self.config_packed && sv == self.slot_version {
            return;
        }
        self.config_packed = cp;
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

const MEASURE_SR: u32 = 48_000;

struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    x: [f64; 2],
    y: [f64; 2],
}

impl Biquad {
    fn new(b: [f64; 3], a0: f64, a1: f64, a2: f64) -> Self {
        Self { b: [b[0] / a0, b[1] / a0, b[2] / a0], a: [a1 / a0, a2 / a0], x: [0.0; 2], y: [0.0; 2] }
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1] - self.a[0] * self.y[0] - self.a[1] * self.y[1];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

/// BS.1770 K-weighting filters (high shelf + high pass) at `MEASURE_SR`.
fn k_weighting() -> [Biquad; 2] {
    let sr = MEASURE_SR as f64;
    let (g, f0, q) = (3.999_843_853_973_347, 1_681.974_450_955_533, 0.707_175_236_955_419_6);
    let a = 10f64.powf(g / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * f0 / sr;
    let alpha = w0.sin() / (2.0 * q);
    let cos = w0.cos();
    let shelf = Biquad::new(
        [
            a * ((a + 1.0) + (a - 1.0) * cos + 2.0 * a.sqrt() * alpha),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
            a * ((a + 1.0) + (a - 1.0) * cos - 2.0 * a.sqrt() * alpha),
        ],
        (a + 1.0) - (a - 1.0) * cos + 2.0 * a.sqrt() * alpha,
        2.0 * ((a - 1.0) - (a + 1.0) * cos),
        (a + 1.0) - (a - 1.0) * cos - 2.0 * a.sqrt() * alpha,
    );
    let (f0, q) = (38.135_470_876_024_44, 0.500_327_037_323_877_3);
    let w0 = 2.0 * std::f64::consts::PI * f0 / sr;
    let alpha = w0.sin() / (2.0 * q);
    let cos = w0.cos();
    let high_pass = Biquad::new([(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0], 1.0 + alpha, -2.0 * cos, 1.0 - alpha);
    [shelf, high_pass]
}

fn integrated_loudness(blocks_100ms: &[f64]) -> Option<f64> {
    let block_len = 4.0 * MEASURE_SR as f64 / 10.0;
    let z: Vec<f64> = blocks_100ms.windows(4).map(|w| w.iter().sum::<f64>() / block_len).collect();
    let lufs = |z: f64| -0.691 + 10.0 * z.log10();
    let above_abs: Vec<f64> = z.into_iter().filter(|&z| z > 0.0 && lufs(z) > -70.0).collect();
    if above_abs.is_empty() {
        return None;
    }
    let relative = lufs(above_abs.iter().sum::<f64>() / above_abs.len() as f64) - 10.0;
    let gated: Vec<f64> = above_abs.into_iter().filter(|&z| lufs(z) > relative).collect();
    if gated.is_empty() {
        return None;
    }
    Some(lufs(gated.iter().sum::<f64>() / gated.len() as f64))
}

fn round_to(x: f64, places: i32) -> f64 {
    let m = 10f64.powi(places);
    (x * m).round() / m + 0.0
}

/// Computes ITU-R BS.1770 integrated loudness and sample peak from any `rodio::Source`.
pub fn measure_source<S: Source>(source: S) -> TrackLoudness {
    use std::num::NonZero;
    let channels = NonZero::new(2).unwrap();
    let rate = NonZero::new(MEASURE_SR).unwrap();
    let resampled: Box<dyn Source<Item = Sample>> = if source.channels() == channels && source.sample_rate() == rate {
        Box::new(source)
    } else {
        Box::new(rodio::source::UniformSourceIterator::new(source, channels, rate))
    };

    let mut k_weight = [k_weighting(), k_weighting()];
    let mut k_blocks = Vec::new();
    let mut k_current = 0.0f64;
    let mut k_count = 0usize;
    let mut peak = 0.0f32;
    let block_samples = MEASURE_SR as usize / 10;

    let mut iter = resampled;
    while let (Some(l), Some(r)) = (iter.next(), iter.next()) {
        peak = peak.max(l.abs()).max(r.abs());
        let kl = k_weight[0].iter_mut().fold(l as f64, |x, f| f.run(x));
        let kr = k_weight[1].iter_mut().fold(r as f64, |x, f| f.run(x));
        k_current += kl * kl + kr * kr;
        k_count += 1;
        if k_count == block_samples {
            k_blocks.push(k_current);
            k_current = 0.0;
            k_count = 0;
        }
    }

    TrackLoudness {
        loudness_lufs: integrated_loudness(&k_blocks).map(|l| round_to(l, 1)),
        peak_dbfs: round_to(20.0 * (peak as f64 + 1e-12).log10(), 2),
    }
}

/// Measures BS.1770 loudness and peak from a local audio file on disk (for offline playback).
pub fn measure_file(path: &std::path::Path) -> Result<TrackLoudness, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let len = file.metadata().map(|m| m.len()).ok();
    let mut builder = rodio::Decoder::builder().with_data(std::io::BufReader::new(file)).with_seekable(false).with_gapless(true);
    if let Some(len) = len {
        builder = builder.with_byte_len(len);
    }
    match builder.build() {
        Ok(decoder) => Ok(measure_source(decoder)),
        Err(err) => {
            let file = std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
            match super::opus::OpusSource::new(Box::new(file)) {
                Ok(opus) => Ok(measure_source(opus)),
                Err(_) => Err(format!("decode {}: {err}", path.display())),
            }
        }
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

    #[test]
    fn measure_source_computes_lufs_and_peak() {
        // 1 second of 1 kHz stereo sine at 0.5 amplitude (-6.02 dBFS peak).
        let frames = 48_000;
        let mut samples = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = 0.5 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin();
            samples.push(s);
            samples.push(s);
        }
        let info = measure_source(test_source(samples));
        assert!((info.peak_dbfs - (-6.02)).abs() < 0.05, "unexpected peak {}", info.peak_dbfs);
        let lufs = info.loudness_lufs.expect("sine wave should have finite loudness");
        assert!(lufs > -12.0 && lufs < -3.0, "unexpected loudness {lufs}");
    }

    #[test]
    fn measure_source_silence_returns_none_lufs() {
        let info = measure_source(test_source(vec![0.0; 48_000 * 2]));
        assert!(info.loudness_lufs.is_none());
    }
}
