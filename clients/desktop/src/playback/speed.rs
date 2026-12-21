//! Playback speed (slowed down / sped up) with optional pitch correction.
//!
//! When `speed` is 1.0, samples pass straight through with zero buffering.
//! When `preserve_pitch` is off (varispeed / tape style), linear interpolation resamples
//! the input so pitch shifts proportionally with speed.
//! When `preserve_pitch` is on, a WSOLA (Waveform Similarity Overlap-Add) time-stretcher
//! changes tempo while keeping pitch intact.
//!
//! The settings live in one `SpeedConfig` packed into a single `AtomicU64` (bit 32 =
//! `preserve_pitch`, low 32 bits = `speed.to_bits()`) so updates from the UI thread are
//! atomic and picked up smoothly by the audio thread.

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicU64, Ordering::{Acquire, Release}};
use std::sync::Arc;
use std::time::Duration;

use rodio::source::SeekError;
use rodio::{ChannelCount, Sample, SampleRate, Source};

pub const MIN_SPEED: f32 = 0.5;
pub const MAX_SPEED: f32 = 2.0;
pub const DEFAULT_SPEED: f32 = 1.0;
pub const DEFAULT_PRESERVE_PITCH: bool = true;

/// Preset playback speeds shown in the UI.
pub const PRESETS: [f32; 7] = [0.5, 0.75, 0.85, 1.0, 1.25, 1.5, 2.0];

/// Clamps a playback speed to the supported range.
pub fn clamp_speed(speed: f32) -> f32 {
    if speed.is_finite() { speed.clamp(MIN_SPEED, MAX_SPEED) } else { DEFAULT_SPEED }
}

/// Global playback speed settings shared between the UI and the audio thread.
pub struct SpeedConfig {
    packed: AtomicU64,
}

impl SpeedConfig {
    fn pack(speed: f32, preserve_pitch: bool) -> u64 {
        ((preserve_pitch as u64) << 32) | (clamp_speed(speed).to_bits() as u64)
    }

    fn unpack(packed: u64) -> (f32, bool) {
        (f32::from_bits(packed as u32), (packed >> 32) != 0)
    }

    pub fn set(&self, speed: f32, preserve_pitch: bool) {
        self.packed.store(Self::pack(speed, preserve_pitch), Release);
    }

    pub fn read(&self) -> (f32, bool) {
        Self::unpack(self.packed.load(Acquire))
    }
}

impl Default for SpeedConfig {
    fn default() -> Self {
        SpeedConfig {
            packed: AtomicU64::new(Self::pack(DEFAULT_SPEED, DEFAULT_PRESERVE_PITCH)),
        }
    }
}

/// Passes a `Source` through playback speed / pitch-correction processing.
///
/// The reported `sample_rate()` and `channels()` match the inner source so downstream
/// consumers (mixer, spectrum tap) stay unchanged.
pub struct Speed<S> {
    inner: S,
    config: Arc<SpeedConfig>,
    rate: u32,
    channels: usize,
    speed: f32,
    preserve_pitch: bool,
    input_ended: bool,

    // --- Varispeed (preserve_pitch == false) ---
    /// Current and next frame for linear interpolation.
    prev_frame: Vec<f32>,
    next_frame: Vec<f32>,
    has_frames: bool,
    /// Fractional position in [0.0, 1.0) between `prev_frame` and `next_frame`.
    frac: f64,

    // --- WSOLA time-stretcher (preserve_pitch == true) ---
    window: Vec<f32>,
    win_frames: usize,
    syn_hop: usize,
    search_radius: usize,
    /// Buffered input frames (interleaved, length = `frames * channels`).
    in_buf: VecDeque<f32>,
    /// Output overlap-add tail (`win_frames * channels`) from the previous grain.
    ola_buf: Vec<f32>,
    /// Ready-to-emit output samples (interleaved).
    out_buf: VecDeque<f32>,
    /// Fractional read cursor inside `in_buf` (in frames).
    in_pos: f64,
    /// True before the first WSOLA grain has been produced.
    wsola_primed: bool,
    /// Reference tail (mono, length = `syn_hop`) from the previous grain for correlation.
    prev_tail: Vec<f32>,
}

impl<S: Source> Speed<S> {
    pub fn new(inner: S, config: Arc<SpeedConfig>) -> Speed<S> {
        let rate = inner.sample_rate().get();
        let channels = inner.channels().get() as usize;
        let (speed, preserve_pitch) = config.read();
        let mut s = Speed {
            inner,
            config,
            rate,
            channels,
            speed,
            preserve_pitch,
            input_ended: false,
            prev_frame: vec![0.0; channels],
            next_frame: vec![0.0; channels],
            has_frames: false,
            frac: 0.0,
            window: Vec::new(),
            win_frames: 0,
            syn_hop: 0,
            search_radius: 0,
            in_buf: VecDeque::new(),
            ola_buf: Vec::new(),
            out_buf: VecDeque::new(),
            in_pos: 0.0,
            wsola_primed: false,
            prev_tail: Vec::new(),
        };
        s.rebuild_window();
        s
    }

    fn rebuild_window(&mut self) {
        let rate = self.rate.max(8_000) as f32;
        // ~32 ms Hann window (even length so syn_hop = win_frames / 2 gives exact COLA = 1.0).
        let mut win_frames = ((rate * 0.032).round() as usize).max(64);
        if !win_frames.is_multiple_of(2) {
            win_frames += 1;
        }
        let syn_hop = win_frames / 2;
        let search_radius = ((rate * 0.010).round() as usize).max(16);
        let window: Vec<f32> = (0..win_frames)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / win_frames as f32).cos()))
            .collect();
        self.win_frames = win_frames;
        self.syn_hop = syn_hop;
        self.search_radius = search_radius;
        self.window = window;
        self.ola_buf = vec![0.0; win_frames * self.channels];
        self.prev_tail = vec![0.0; syn_hop];
        self.in_buf.clear();
        self.out_buf.clear();
        self.in_pos = 0.0;
        self.wsola_primed = false;
    }

    fn reset_state(&mut self) {
        self.prev_frame.fill(0.0);
        self.next_frame.fill(0.0);
        self.has_frames = false;
        self.frac = 0.0;
        self.in_buf.clear();
        self.out_buf.clear();
        self.ola_buf.fill(0.0);
        self.prev_tail.fill(0.0);
        self.in_pos = 0.0;
        self.wsola_primed = false;
        self.input_ended = false;
    }

    fn sync_params(&mut self) {
        let (rate, channels) = (self.inner.sample_rate().get(), self.inner.channels().get() as usize);
        if rate != self.rate || channels != self.channels {
            self.rate = rate;
            self.channels = channels.max(1);
            self.prev_frame = vec![0.0; self.channels];
            self.next_frame = vec![0.0; self.channels];
            self.has_frames = false;
            self.frac = 0.0;
            self.rebuild_window();
        }
        let (speed, preserve_pitch) = self.config.read();
        let speed_changed = (speed - self.speed).abs() > 1e-4;
        let mode_changed = preserve_pitch != self.preserve_pitch;
        if mode_changed {
            self.has_frames = false;
            self.frac = 0.0;
            self.in_buf.clear();
            self.out_buf.clear();
            self.ola_buf.fill(0.0);
            self.prev_tail.fill(0.0);
            self.in_pos = 0.0;
            self.wsola_primed = false;
        }
        if speed_changed || mode_changed {
            self.speed = speed;
            self.preserve_pitch = preserve_pitch;
        }
    }

    fn is_unity(&self) -> bool {
        (self.speed - 1.0).abs() <= 1e-4
    }

    fn read_frame_into(&mut self, dst: &mut [f32]) -> bool {
        read_frame(&mut self.inner, &mut self.input_ended, dst)
    }

    fn next_varispeed(&mut self) -> Option<f32> {
        let ch = self.channels;
        if !self.has_frames {
            let mut f0 = vec![0.0; ch];
            if !self.read_frame_into(&mut f0) {
                return None;
            }
            let mut f1 = vec![0.0; ch];
            if !self.read_frame_into(&mut f1) {
                f1.copy_from_slice(&f0);
            }
            self.prev_frame = f0;
            self.next_frame = f1;
            self.frac = 0.0;
            self.has_frames = true;
        }

        // Advance input frames when frac >= 1.0.
        while self.frac >= 1.0 {
            self.frac -= 1.0;
            std::mem::swap(&mut self.prev_frame, &mut self.next_frame);
            if !read_frame(&mut self.inner, &mut self.input_ended, &mut self.next_frame) {
                return None;
            }
        }

        let t = self.frac as f32;
        for c in 0..ch {
            let s = self.prev_frame[c] + (self.next_frame[c] - self.prev_frame[c]) * t;
            self.out_buf.push_back(s);
        }
        self.frac += self.speed as f64;
        self.out_buf.pop_front()
    }

    fn fill_in_buf(&mut self, target_frames: usize) {
        let ch = self.channels;
        let needed = target_frames * ch;
        while self.in_buf.len() < needed && !self.input_ended {
            match self.inner.next() {
                Some(s) => self.in_buf.push_back(s),
                None => self.input_ended = true,
            }
        }
    }

    fn mono_sample(&self, frame: usize) -> f32 {
        let ch = self.channels;
        let base = frame * ch;
        let mut sum = 0.0;
        for c in 0..ch {
            sum += self.in_buf[base + c];
        }
        sum / ch as f32
    }

    fn best_wsola_offset(&self, nominal: usize, max_start: usize) -> usize {
        if !self.wsola_primed || self.prev_tail.len() < self.syn_hop {
            return nominal.min(max_start);
        }
        let lo = nominal.saturating_sub(self.search_radius);
        let hi = (nominal + self.search_radius).min(max_start);
        if lo >= hi {
            return lo;
        }

        // Stride correlation by 2 for low CPU cost with negligible quality loss.
        let step = 2usize;
        let ref_energy: f32 = self.prev_tail.iter().step_by(step).map(|v| v * v).sum();
        if ref_energy < 1e-8 {
            return nominal.min(max_start);
        }

        let mut best_pos = nominal.clamp(lo, hi);
        let mut best_score = f32::NEG_INFINITY;
        for cand in (lo..=hi).step_by(step) {
            let mut dot = 0.0f32;
            let mut energy = 0.0f32;
            let mut i = 0;
            while i < self.syn_hop {
                let r = self.prev_tail[i];
                let x = self.mono_sample(cand + i);
                dot += r * x;
                energy += x * x;
                i += step;
            }
            let denom = (ref_energy * energy).sqrt() + 1e-8;
            let score = dot / denom;
            if score > best_score {
                best_score = score;
                best_pos = cand;
            }
        }
        best_pos
    }

    fn produce_wsola_grain(&mut self) -> bool {
        let ch = self.channels;
        let win = self.win_frames;
        let hop = self.syn_hop;
        let ana_hop = hop as f64 * self.speed as f64;
        let min_frames = (self.in_pos.ceil() as usize) + self.search_radius + win;
        self.fill_in_buf(min_frames);

        let avail_frames = self.in_buf.len() / ch;
        if avail_frames < win {
            if !self.wsola_primed {
                return false;
            }
            // Flush remaining overlap-add tail.
            for i in 0..hop * ch {
                self.out_buf.push_back(self.ola_buf[i]);
            }
            self.ola_buf.fill(0.0);
            self.wsola_primed = false;
            return !self.out_buf.is_empty();
        }

        let max_start = avail_frames - win;
        let nominal = (self.in_pos.round() as usize).min(max_start);
        let start = self.best_wsola_offset(nominal, max_start);

        if !self.wsola_primed {
            // First grain: copy un-windowed first half directly into output, second half into OLA tail.
            for f in 0..hop {
                let src_base = (start + f) * ch;
                for c in 0..ch {
                    self.out_buf.push_back(self.in_buf[src_base + c]);
                }
            }
            for f in 0..hop {
                let w = self.window[hop + f];
                let src_base = (start + hop + f) * ch;
                let dst_base = f * ch;
                for c in 0..ch {
                    self.ola_buf[dst_base + c] = self.in_buf[src_base + c] * w;
                }
            }
            self.wsola_primed = true;
        } else {
            // Overlap-add first half with previous tail -> emit `hop` frames.
            for f in 0..hop {
                let w = self.window[f];
                let src_base = (start + f) * ch;
                let ola_base = f * ch;
                for c in 0..ch {
                    self.out_buf.push_back(self.ola_buf[ola_base + c] + self.in_buf[src_base + c] * w);
                }
            }
            // Save windowed second half as next tail.
            for f in 0..hop {
                let w = self.window[hop + f];
                let src_base = (start + hop + f) * ch;
                let dst_base = f * ch;
                for c in 0..ch {
                    self.ola_buf[dst_base + c] = self.in_buf[src_base + c] * w;
                }
            }
        }

        // Save reference tail from the natural continuation (`start + hop`) for the next grain's correlation.
        let ref_start = (start + hop).min(avail_frames.saturating_sub(hop));
        for i in 0..hop {
            self.prev_tail[i] = if ref_start + i < avail_frames {
                self.mono_sample(ref_start + i)
            } else {
                0.0
            };
        }

        self.in_pos += ana_hop;

        // Drop consumed prefix from `in_buf` so memory stays bounded.
        let keep_from = (self.in_pos.floor() as usize).saturating_sub(self.search_radius);
        if keep_from > 0 {
            let drop_samples = (keep_from * ch).min(self.in_buf.len());
            self.in_buf.drain(..drop_samples);
            self.in_pos -= keep_from as f64;
        }
        true
    }
}

fn read_frame<S: Source>(inner: &mut S, input_ended: &mut bool, dst: &mut [f32]) -> bool {
    if *input_ended {
        return false;
    }
    for slot in dst.iter_mut() {
        match inner.next() {
            Some(s) => *slot = s,
            None => {
                *input_ended = true;
                return false;
            }
        }
    }
    true
}

impl<S: Source> Iterator for Speed<S> {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        // Return any already-produced samples first so frames never tear mid-sample.
        if let Some(s) = self.out_buf.pop_front() {
            return Some(s);
        }
        self.sync_params();

        if self.is_unity() {
            if let Some(sample) = self.inner.next() {
                return Some(sample);
            }
            self.input_ended = true;
            return None;
        }

        if self.preserve_pitch {
            if !self.produce_wsola_grain() {
                return None;
            }
            self.out_buf.pop_front()
        } else {
            self.next_varispeed()
        }
    }
}

impl<S: Source> Source for Speed<S> {
    fn current_span_len(&self) -> Option<usize> {
        if self.is_unity() {
            self.inner.current_span_len()
        } else {
            None
        }
    }

    fn channels(&self) -> ChannelCount {
        self.inner.channels()
    }

    fn sample_rate(&self) -> SampleRate {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration().map(|d| d.div_f32(self.speed))
    }

    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(position)?;
        self.reset_state();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;
    use std::num::NonZero;

    const RATE: u32 = 48_000;

    fn sine(channels: u16, hz: f32, seconds: f32) -> SamplesBuffer {
        let frames = (RATE as f32 * seconds) as usize;
        let mut samples = Vec::with_capacity(frames * channels as usize);
        for i in 0..frames {
            let v = (2.0 * PI * hz * i as f32 / RATE as f32).sin() * 0.5;
            for _ in 0..channels {
                samples.push(v);
            }
        }
        SamplesBuffer::new(NonZero::new(channels).unwrap(), NonZero::new(RATE).unwrap(), samples)
    }

    /// Estimates fundamental frequency by counting upward zero crossings.
    fn estimate_hz(mono: &[f32], rate: u32) -> f32 {
        let crossings = mono.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        crossings as f32 * rate as f32 / mono.len() as f32
    }

    #[test]
    fn unity_speed_is_bit_identical() {
        let src = sine(2, 440.0, 0.1);
        let expected: Vec<f32> = src.clone().collect();
        let cfg = Arc::new(SpeedConfig::default());
        let actual: Vec<f32> = Speed::new(src, cfg).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn varispeed_changes_length_and_pitch_proportionally() {
        let cfg = Arc::new(SpeedConfig::default());

        cfg.set(0.5, false);
        let slow: Vec<f32> = Speed::new(sine(1, 440.0, 0.5), cfg.clone()).collect();
        let slow_ratio = slow.len() as f32 / (RATE as f32 * 0.5);
        assert!((slow_ratio - 2.0).abs() < 0.05, "slow ratio = {slow_ratio}");
        let slow_hz = estimate_hz(&slow[2000..slow.len() - 2000], RATE);
        assert!((slow_hz - 220.0).abs() < 15.0, "slow hz = {slow_hz}");

        cfg.set(2.0, false);
        let fast: Vec<f32> = Speed::new(sine(1, 440.0, 0.5), cfg).collect();
        let fast_ratio = fast.len() as f32 / (RATE as f32 * 0.5);
        assert!((fast_ratio - 0.5).abs() < 0.05, "fast ratio = {fast_ratio}");
        let fast_hz = estimate_hz(&fast[1000..fast.len() - 1000], RATE);
        assert!((fast_hz - 880.0).abs() < 20.0, "fast hz = {fast_hz}");
    }

    #[test]
    fn pitch_corrected_changes_length_and_preserves_pitch() {
        let cfg = Arc::new(SpeedConfig::default());

        cfg.set(0.75, true);
        let slow: Vec<f32> = Speed::new(sine(1, 440.0, 0.8), cfg.clone()).collect();
        let slow_ratio = slow.len() as f32 / (RATE as f32 * 0.8);
        assert!((slow_ratio - (1.0 / 0.75)).abs() < 0.15, "slow ratio = {slow_ratio}");
        let slow_hz = estimate_hz(&slow[4000..slow.len() - 4000], RATE);
        assert!((slow_hz - 440.0).abs() < 20.0, "slow hz = {slow_hz}");

        cfg.set(1.5, true);
        let fast: Vec<f32> = Speed::new(sine(1, 440.0, 0.8), cfg).collect();
        let fast_ratio = fast.len() as f32 / (RATE as f32 * 0.8);
        assert!((fast_ratio - (1.0 / 1.5)).abs() < 0.15, "fast ratio = {fast_ratio}");
        let fast_hz = estimate_hz(&fast[4000..fast.len() - 4000], RATE);
        assert!((fast_hz - 440.0).abs() < 20.0, "fast hz = {fast_hz}");
    }

    #[test]
    fn stereo_channels_stay_separate() {
        let frames = (RATE as f32 * 0.3) as usize;
        let mut samples = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            samples.push((2.0 * PI * 440.0 * i as f32 / RATE as f32).sin() * 0.5);
            samples.push(0.0);
        }
        let src = SamplesBuffer::new(NonZero::new(2).unwrap(), NonZero::new(RATE).unwrap(), samples);
        let cfg = Arc::new(SpeedConfig::default());
        cfg.set(0.8, true);
        let out: Vec<f32> = Speed::new(src, cfg).collect();
        assert!(!out.is_empty());
        assert!(out.iter().skip(1).step_by(2).all(|s| s.abs() < 1e-6));
    }
}
