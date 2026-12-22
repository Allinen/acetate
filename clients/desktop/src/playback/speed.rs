//! Playback speed (slowed down / sped up) with optional pitch correction.
//!
//! When `speed` is 1.0, samples pass straight through with zero buffering.
//! When `preserve_pitch` is off (varispeed / tape style), 4-point Catmull-Rom cubic
//! interpolation resamples the input so pitch shifts proportionally with speed.
//! When `preserve_pitch` is on, a WSOLA (Waveform Similarity Overlap-Add) time-stretcher
//! changes tempo while keeping pitch intact.
//!
//! The settings live in one `SpeedConfig` packed into a single `AtomicU64` (bit 32 =
//! `preserve_pitch`, low 32 bits = `speed.to_bits()`) so updates from the UI thread are
//! atomic and picked up immediately on frame boundaries by the audio thread.

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::num::NonZero;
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

/// Frame-aligned fallback span length reported to rodio when a source does not declare a
/// finite span (or while time-stretching / resampling). Must always be `Some(> 0)` so
/// rodio's `UniformSourceIterator` keeps re-checking sample rate and channel count across
/// track switches and queue replacements.
const SPAN_SAMPLES: usize = 1024;

/// Clamps a playback speed to the supported range.
pub fn clamp_speed(speed: f32) -> f32 {
    if speed.is_finite() { speed.clamp(MIN_SPEED, MAX_SPEED) } else { DEFAULT_SPEED }
}

fn aligned_span(channels: usize) -> usize {
    let ch = channels.max(1);
    SPAN_SAMPLES.div_ceil(ch) * ch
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
    /// Channel index of the next sample to emit (`0..channels`), ensuring mode/speed
    /// transitions and seeks never split a frame or swap channels.
    out_ch: usize,
    /// Ready-to-emit output samples (interleaved, complete frames except for mid-frame seek padding).
    out_buf: VecDeque<f32>,

    // --- Varispeed (preserve_pitch == false), 4-point Catmull-Rom ---
    /// Sliding window of 4 consecutive input frames: `[f0, f1, f2, f3]`.
    /// Interpolation runs over `[f1, f2]` with `frac ∈ [0, 1)`.
    vari_frames: [Vec<f32>; 4],
    has_frames: bool,
    /// How many valid input frames remain at/after `f1` once `input_ended` is reached.
    vari_tail_left: usize,
    /// Fractional position in `[0.0, 1.0)` between `vari_frames[1]` and `vari_frames[2]`.
    frac: f64,

    // --- WSOLA time-stretcher (preserve_pitch == true) ---
    window: Vec<f32>,
    win_frames: usize,
    syn_hop: usize,
    search_radius: usize,
    /// Buffered input frames (interleaved, length = `frames * channels`).
    in_buf: VecDeque<f32>,
    /// Output overlap-add tail (`syn_hop * channels`) from the previous grain.
    ola_buf: Vec<f32>,
    /// Fractional read cursor inside `in_buf` (in frames).
    in_pos: f64,
    /// True after the first WSOLA grain has been produced and `ola_buf` holds a live tail.
    wsola_primed: bool,
    /// Reference tail (mono, length = `syn_hop`) from the previous grain for correlation.
    prev_tail: Vec<f32>,
}

impl<S: Source> Speed<S> {
    pub fn new(inner: S, config: Arc<SpeedConfig>) -> Speed<S> {
        let rate = inner.sample_rate().get();
        let channels = (inner.channels().get() as usize).max(1);
        let (speed, preserve_pitch) = config.read();
        Speed {
            inner,
            config,
            rate,
            channels,
            speed,
            preserve_pitch,
            input_ended: false,
            out_ch: 0,
            out_buf: VecDeque::new(),
            vari_frames: std::array::from_fn(|_| Vec::new()),
            has_frames: false,
            vari_tail_left: 0,
            frac: 0.0,
            window: Vec::new(),
            win_frames: 0,
            syn_hop: 0,
            search_radius: 0,
            in_buf: VecDeque::new(),
            ola_buf: Vec::new(),
            in_pos: 0.0,
            wsola_primed: false,
            prev_tail: Vec::new(),
        }
    }

    pub fn inner(&self) -> &S {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    /// Estimated number of input samples already pulled from `inner` that have not yet been
    /// emitted by `Speed`. Used by `Chain` so reported track position stays sample-accurate
    /// without jumping ahead by the WSOLA lookahead buffer.
    pub fn buffered_input_samples(&self) -> usize {
        if self.is_unity() {
            return self.out_buf.len();
        }
        if self.preserve_pitch {
            if self.wsola_primed {
                let unread_in = (self.in_buf.len() as f64 - self.in_pos * self.channels as f64).max(0.0);
                let pending_out = self.out_buf.len() as f64 * self.speed as f64;
                (unread_in + pending_out).round() as usize
            } else {
                let pending_out = self.out_buf.len() as f64 * self.speed as f64;
                self.in_buf.len() + pending_out.round() as usize
            }
        } else if self.has_frames {
            // `vari_frames[2]` and `vari_frames[3]` sit ahead of the interpolation cursor.
            let ahead_frames = (2.0 - self.frac).max(0.0);
            (ahead_frames * self.channels as f64).round() as usize
        } else {
            0
        }
    }

    fn ensure_wsola_window(&mut self) {
        if !self.window.is_empty() && self.ola_buf.len() == self.syn_hop * self.channels {
            return;
        }
        let rate = self.rate.max(8_000) as f32;
        // ~32 ms periodic Hann window (even length so syn_hop = win_frames / 2 gives exact COLA = 1.0).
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
        self.ola_buf = vec![0.0; syn_hop * self.channels];
        self.prev_tail = vec![0.0; syn_hop];
    }

    fn clear_wsola_state(&mut self) {
        self.in_buf.clear();
        self.ola_buf.fill(0.0);
        self.prev_tail.fill(0.0);
        self.in_pos = 0.0;
        self.wsola_primed = false;
    }

    fn clear_varispeed_state(&mut self) {
        for f in &mut self.vari_frames {
            f.fill(0.0);
        }
        self.has_frames = false;
        self.vari_tail_left = 0;
        self.frac = 0.0;
    }

    fn reset_state(&mut self) {
        self.clear_varispeed_state();
        self.clear_wsola_state();
        self.out_buf.clear();
        self.input_ended = false;
    }

    /// Smoothly crossfades the active WSOLA tail into the remaining buffered input frames
    /// (at 1× speed) and resets WSOLA state so switching back to 1.0× neither clicks nor
    /// leaves stale audio buffered for a later speed change.
    fn drain_wsola_to_unity(&mut self) {
        if !self.wsola_primed {
            self.clear_wsola_state();
            return;
        }
        let ch = self.channels;
        let hop = self.syn_hop;
        let avail_frames = self.in_buf.len() / ch;
        if avail_frames == 0 {
            for i in 0..hop * ch {
                self.out_buf.push_back(self.ola_buf[i]);
            }
            self.clear_wsola_state();
            return;
        }
        let max_start = avail_frames.saturating_sub(hop);
        let nominal = (self.in_pos.round() as usize).min(max_start);
        let start = if avail_frames >= hop {
            self.best_wsola_offset(nominal, max_start)
        } else {
            nominal.min(avail_frames.saturating_sub(1))
        };
        let rem = avail_frames.saturating_sub(start);
        let overlap = rem.min(hop);
        for f in 0..overlap {
            let w = self.window[f];
            let src_base = (start + f) * ch;
            let ola_base = f * ch;
            for c in 0..ch {
                self.out_buf.push_back(self.ola_buf[ola_base + c] + self.in_buf[src_base + c] * w);
            }
        }
        for f in overlap..hop {
            let ola_base = f * ch;
            for c in 0..ch {
                self.out_buf.push_back(self.ola_buf[ola_base + c]);
            }
        }
        for f in hop..rem {
            let src_base = (start + f) * ch;
            for c in 0..ch {
                self.out_buf.push_back(self.in_buf[src_base + c]);
            }
        }
        self.clear_wsola_state();
    }

    /// Called only on frame boundaries (`out_ch == 0`, `out_buf` empty).
    fn sync_params(&mut self) {
        let (rate, channels) = (self.inner.sample_rate().get(), (self.inner.channels().get() as usize).max(1));
        if rate != self.rate || channels != self.channels {
            self.rate = rate;
            self.channels = channels;
            self.window.clear();
            self.clear_varispeed_state();
            self.clear_wsola_state();
            for f in &mut self.vari_frames {
                f.clear();
            }
        }
        let (speed, preserve_pitch) = self.config.read();
        let was_unity = self.is_unity();
        let now_unity = (speed - 1.0).abs() <= 1e-4;
        let mode_changed = preserve_pitch != self.preserve_pitch;
        let speed_changed = (speed - self.speed).abs() > 1e-4;

        if !was_unity && now_unity {
            if self.preserve_pitch {
                self.drain_wsola_to_unity();
            } else {
                self.clear_varispeed_state();
            }
        } else if (was_unity && !now_unity) || mode_changed {
            self.clear_varispeed_state();
            self.clear_wsola_state();
        }

        if speed_changed || mode_changed {
            self.speed = speed;
            self.preserve_pitch = preserve_pitch;
        }
    }

    fn is_unity(&self) -> bool {
        (self.speed - 1.0).abs() <= 1e-4
    }

    fn is_finished(&self) -> bool {
        self.input_ended && self.out_buf.is_empty() && !self.wsola_primed && self.vari_tail_left == 0
    }

    fn produce_varispeed_frame(&mut self) -> bool {
        let ch = self.channels;
        if !self.has_frames {
            for f in &mut self.vari_frames {
                if f.len() != ch {
                    f.resize(ch, 0.0);
                }
            }
            if !read_frame(&mut self.inner, &mut self.input_ended, &mut self.vari_frames[1]) {
                return false;
            }
            let (f0, rest) = self.vari_frames.split_at_mut(1);
            f0[0].copy_from_slice(&rest[0]);
            if !read_frame(&mut self.inner, &mut self.input_ended, &mut self.vari_frames[2]) {
                let (first, tail) = self.vari_frames.split_at_mut(2);
                tail[0].copy_from_slice(&first[1]);
                tail[1].copy_from_slice(&first[1]);
                self.vari_tail_left = 1;
            } else if !read_frame(&mut self.inner, &mut self.input_ended, &mut self.vari_frames[3]) {
                let (first, tail) = self.vari_frames.split_at_mut(3);
                tail[0].copy_from_slice(&first[2]);
                self.vari_tail_left = 2;
            } else {
                self.vari_tail_left = 3;
            }
            self.frac = 0.0;
            self.has_frames = true;
        }

        // Advance input frames when frac >= 1.0.
        while self.frac >= 1.0 {
            self.frac -= 1.0;
            self.vari_frames.rotate_left(1);
            if !self.input_ended {
                if !read_frame(&mut self.inner, &mut self.input_ended, &mut self.vari_frames[3]) {
                    let (first, tail) = self.vari_frames.split_at_mut(3);
                    tail[0].copy_from_slice(&first[2]);
                    self.vari_tail_left = self.vari_tail_left.saturating_sub(1);
                }
            } else {
                let (first, tail) = self.vari_frames.split_at_mut(3);
                tail[0].copy_from_slice(&first[2]);
                self.vari_tail_left = self.vari_tail_left.saturating_sub(1);
                if self.vari_tail_left == 0 {
                    return false;
                }
            }
        }

        let t = self.frac as f32;
        for c in 0..ch {
            let y0 = self.vari_frames[0][c];
            let y1 = self.vari_frames[1][c];
            let y2 = self.vari_frames[2][c];
            let y3 = self.vari_frames[3][c];
            let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
            let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
            let a2 = -0.5 * y0 + 0.5 * y2;
            let s = ((a0 * t + a1) * t + a2) * t + y1;
            self.out_buf.push_back(s);
        }
        self.frac += self.speed as f64;
        true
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

    fn correlate_at(&self, cand: usize, ref_energy: f32, step: usize) -> Option<f32> {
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
        if energy < 1e-8 {
            return None;
        }
        Some(dot / ((ref_energy * energy).sqrt() + 1e-8))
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

        // Coarse pass (stride 4) followed by fine 1-sample refinement around the best match
        // for accurate high-frequency phase alignment at low CPU cost.
        const COARSE_STEP: usize = 4;
        let ref_energy_coarse: f32 = self.prev_tail.iter().step_by(COARSE_STEP).map(|v| v * v).sum();
        if ref_energy_coarse < 1e-8 {
            return nominal.clamp(lo, hi);
        }

        let mut best_coarse = nominal.clamp(lo, hi);
        let mut best_score = f32::NEG_INFINITY;
        for cand in (lo..=hi).step_by(COARSE_STEP) {
            if let Some(score) = self.correlate_at(cand, ref_energy_coarse, COARSE_STEP)
                && score > best_score
            {
                best_score = score;
                best_coarse = cand;
            }
        }
        if !best_score.is_finite() {
            return nominal.clamp(lo, hi);
        }

        let fine_lo = best_coarse.saturating_sub(COARSE_STEP - 1).max(lo);
        let fine_hi = (best_coarse + COARSE_STEP - 1).min(hi);
        let ref_energy_fine: f32 = self.prev_tail.iter().step_by(2).map(|v| v * v).sum();
        let mut best_pos = best_coarse;
        let mut best_fine = f32::NEG_INFINITY;
        for cand in fine_lo..=fine_hi {
            if let Some(score) = self.correlate_at(cand, ref_energy_fine, 2)
                && score > best_fine
            {
                best_fine = score;
                best_pos = cand;
            }
        }
        if best_fine > 0.0 { best_pos } else { nominal.clamp(lo, hi) }
    }

    fn produce_wsola_grain(&mut self) -> bool {
        self.ensure_wsola_window();
        let ch = self.channels;
        let win = self.win_frames;
        let hop = self.syn_hop;
        let ana_hop = hop as f64 * self.speed as f64;
        let min_frames = (self.in_pos.ceil() as usize) + self.search_radius + win;
        self.fill_in_buf(min_frames);

        let avail_frames = self.in_buf.len() / ch;
        let nominal_raw = self.in_pos.round() as usize;
        if avail_frames < win || (self.input_ended && nominal_raw > avail_frames - win) {
            if !self.wsola_primed {
                // Short track (shorter than one window): emit complete frames verbatim.
                for f in 0..avail_frames {
                    let base = f * ch;
                    for c in 0..ch {
                        self.out_buf.push_back(self.in_buf[base + c]);
                    }
                }
                self.in_buf.clear();
                return !self.out_buf.is_empty();
            }
            // Flush the remaining tail smoothly without repeating backwards.
            let start = nominal_raw.min(avail_frames);
            let rem = avail_frames.saturating_sub(start);
            let overlap = rem.min(hop);
            for f in 0..overlap {
                let w = self.window[f];
                let src_base = (start + f) * ch;
                let ola_base = f * ch;
                for c in 0..ch {
                    self.out_buf.push_back(self.ola_buf[ola_base + c] + self.in_buf[src_base + c] * w);
                }
            }
            for f in overlap..hop {
                let ola_base = f * ch;
                for c in 0..ch {
                    self.out_buf.push_back(self.ola_buf[ola_base + c]);
                }
            }
            for f in hop..rem {
                let src_base = (start + f) * ch;
                for c in 0..ch {
                    self.out_buf.push_back(self.in_buf[src_base + c]);
                }
            }
            self.clear_wsola_state();
            return !self.out_buf.is_empty();
        }

        let max_start = avail_frames - win;
        let nominal = nominal_raw.min(max_start);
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
            let drop_frames = keep_from.min(self.in_buf.len() / ch);
            self.in_buf.drain(..drop_frames * ch);
            self.in_pos -= drop_frames as f64;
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
        // 1. Drain any already-produced samples first so frames never tear mid-sample.
        if let Some(s) = self.out_buf.pop_front() {
            self.out_ch = (self.out_ch + 1) % self.channels;
            return Some(s);
        }

        // 2. Finish any partial frame started in unity bypass before syncing parameters,
        //    so a mid-frame speed change cannot swap channels.
        if self.out_ch != 0 {
            let sample = match self.inner.next() {
                Some(s) => s,
                None => {
                    self.input_ended = true;
                    0.0
                }
            };
            self.out_ch = (self.out_ch + 1) % self.channels;
            return Some(sample);
        }

        // 3. On a frame boundary (`out_ch == 0`, `out_buf` empty): pick up parameter changes.
        self.sync_params();
        if let Some(s) = self.out_buf.pop_front() {
            self.out_ch = (self.out_ch + 1) % self.channels;
            return Some(s);
        }

        // 4. Unity bypass (1.0×): zero buffering.
        if self.is_unity() {
            if let Some(sample) = self.inner.next() {
                self.out_ch = (self.out_ch + 1) % self.channels;
                return Some(sample);
            }
            self.input_ended = true;
            return None;
        }

        // 5. Non-unity: WSOLA or varispeed.
        let produced = if self.preserve_pitch {
            self.produce_wsola_grain()
        } else {
            self.produce_varispeed_frame()
        };
        if !produced {
            return None;
        }
        let s = self.out_buf.pop_front()?;
        self.out_ch = (self.out_ch + 1) % self.channels;
        Some(s)
    }
}

impl<S: Source> Source for Speed<S> {
    fn current_span_len(&self) -> Option<usize> {
        if self.is_finished() {
            return Some(0);
        }
        if self.is_unity() && self.out_buf.is_empty() {
            return Some(self.inner.current_span_len().unwrap_or_else(|| aligned_span(self.channels)));
        }
        Some(aligned_span(self.channels))
    }

    fn channels(&self) -> ChannelCount {
        NonZero::new(self.channels as u16).unwrap_or_else(|| self.inner.channels())
    }

    fn sample_rate(&self) -> SampleRate {
        NonZero::new(self.rate).unwrap_or_else(|| self.inner.sample_rate())
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration().map(|d| d.div_f32(self.speed))
    }

    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(position)?;
        // Rodio's PeriodicAccess can invoke try_seek mid-frame (e.g. 5 ms at 44.1 kHz
        // stereo is 441 samples, which is odd). Pad the interrupted frame with silence so
        // downstream channels stay aligned after the seek.
        let pad = (self.channels - self.out_ch) % self.channels;
        self.reset_state();
        for _ in 0..pad {
            self.out_buf.push_back(0.0);
        }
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

    #[test]
    fn mid_frame_speed_change_and_seek_keep_stereo_channels_aligned() {
        let frames = (RATE as f32 * 0.5) as usize;
        let mut samples = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            samples.push((2.0 * PI * 440.0 * i as f32 / RATE as f32).sin() * 0.5);
            samples.push(0.0);
        }
        let src = SamplesBuffer::new(NonZero::new(2).unwrap(), NonZero::new(RATE).unwrap(), samples);
        let cfg = Arc::new(SpeedConfig::default());
        let mut speed = Speed::new(src, cfg.clone());
        let mut out = Vec::new();

        // Pull an ODD number of samples at 1.0x (leaving us mid-frame after Left).
        for _ in 0..101 {
            out.push(speed.next().unwrap());
        }
        cfg.set(0.75, true);
        for _ in 0..4000 {
            out.push(speed.next().unwrap());
        }
        // Pull 1 more sample (odd total) and seek mid-frame.
        out.push(speed.next().unwrap());
        speed.try_seek(Duration::from_millis(50)).unwrap();
        for _ in 0..4000 {
            out.push(speed.next().unwrap());
        }
        // Switch to varispeed mid-stream and back to 1.0x.
        cfg.set(0.75, false);
        for _ in 0..2000 {
            out.push(speed.next().unwrap());
        }
        cfg.set(1.0, true);
        for _ in 0..2000 {
            out.push(speed.next().unwrap());
        }

        // Right channel (odd indices) must remain silent throughout every transition.
        assert!(out.iter().skip(1).step_by(2).all(|s| s.abs() < 1e-5), "right channel bled across transition");
    }

    #[test]
    fn returning_to_unity_then_slowing_again_does_not_replay_stale_audio() {
        // First 0.2 s: +0.5 DC, next 0.5 s: -0.5 DC.
        let mut samples = Vec::new();
        samples.extend(std::iter::repeat_n(0.5f32, RATE as usize / 5));
        samples.extend(std::iter::repeat_n(-0.5f32, RATE as usize / 2));
        let src = SamplesBuffer::new(NonZero::new(1).unwrap(), NonZero::new(RATE).unwrap(), samples);
        let cfg = Arc::new(SpeedConfig::default());
        cfg.set(0.5, true);
        let mut speed = Speed::new(src, cfg.clone());

        // Play briefly while in the +0.5 region.
        for _ in 0..2000 {
            assert!(speed.next().unwrap() > 0.1);
        }
        // Switch to 1.0x and advance well into the -0.5 region.
        cfg.set(1.0, true);
        for _ in 0..(RATE as usize / 4) {
            speed.next().unwrap();
        }
        // Switch back to 0.5x: must emit -0.5, NEVER stale +0.5 from earlier!
        cfg.set(0.5, true);
        for i in 0..4000 {
            let s = speed.next().unwrap();
            assert!(s < -0.1, "sample {i} replayed stale audio: {s}");
        }
    }

    #[test]
    fn current_span_len_is_always_some_and_frame_aligned() {
        let cfg = Arc::new(SpeedConfig::default());
        cfg.set(0.5, true);
        let mut speed = Speed::new(sine(2, 440.0, 0.2), cfg.clone());
        for _ in 0..100 {
            let span = speed.current_span_len().expect("span must never be None");
            assert!(span > 0 && span.is_multiple_of(2), "span = {span}");
            speed.next().unwrap();
        }
        cfg.set(1.5, false);
        for _ in 0..100 {
            let span = speed.current_span_len().expect("span must never be None");
            assert!(span > 0 && span.is_multiple_of(2), "span = {span}");
            speed.next().unwrap();
        }
    }
}
