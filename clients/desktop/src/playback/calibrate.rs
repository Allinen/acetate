//! Audio-delay calibration for synced lyrics: a steady 4-beat phrase (`tick · tick · tick ·
//! ding`, then one beat of rest, at 120 BPM = 2.5 s per cycle) played through the same
//! rodio mixer and sample clock as tracks.
//!
//! Because the target 4th beat (`ding`) happens once every 2500 ms (at 1500 ms into each
//! cycle), tapping on it measures any audio delay from 0 to 2000 ms with no wrap-around
//! ambiguity between beats.

use std::f32::consts::{PI, TAU};
use std::num::NonZero;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rodio::source::SeekError;
use rodio::{ChannelCount, Sample, SampleRate, Source};

pub const SAMPLE_RATE: u32 = 48_000;
pub const BEAT_MS: i64 = 500;
pub const CYCLE_MS: i64 = 2500;
/// When the 4th beat (`ding`) starts within each 2500 ms cycle.
pub const TARGET_MS: i64 = 1500;
pub const MAX_DELAY_MS: u32 = 2000;
/// Taps up to this long before a cycle's 4th beat count as slightly early for that beat
/// (with 0 ms delay), rather than +2100 ms late for the previous cycle's.
const EARLY_MARGIN_MS: i64 = 400;
/// Silent warmup before the first beat so opening the stream never pops or startles.
const LEAD_IN_SAMPLES: u64 = (SAMPLE_RATE as u64 * 2) / 5;

/// Shared between the audio thread's `Metronome` and the UI's `Calibration` handle.
pub struct Shared {
    /// `0` during the silent lead-in; `samples_since_beat_1 + 1` once beat 1 begins.
    played: AtomicU64,
    alive: AtomicBool,
    started: Instant,
    /// Updated each frame the calibration popup is drawn (`started.elapsed().as_millis()`);
    /// if the UI stops polling for > 1 s, the metronome stops on its own.
    heartbeat_ms: AtomicU64,
}

impl Shared {
    fn new() -> Arc<Shared> {
        Arc::new(Shared { played: AtomicU64::new(0), alive: AtomicBool::new(true), started: Instant::now(), heartbeat_ms: AtomicU64::new(0) })
    }

    fn touch(&self) {
        self.heartbeat_ms.store(self.started.elapsed().as_millis() as u64, Relaxed);
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Relaxed) && (self.started.elapsed().as_millis() as u64).saturating_sub(self.heartbeat_ms.load(Relaxed)) <= 1000
    }
}

/// Synthesizes `tick · tick · tick · ding · (rest)` forever until `Shared` stops.
pub struct Metronome {
    shared: Arc<Shared>,
    raw_samples: u64,
}

impl Metronome {
    pub fn new(shared: Arc<Shared>) -> Metronome {
        Metronome { shared, raw_samples: 0 }
    }
}

impl Iterator for Metronome {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        if self.raw_samples.is_multiple_of(4096) && !self.shared.is_alive() {
            return None;
        }
        let raw = self.raw_samples;
        self.raw_samples += 1;
        if raw < LEAD_IN_SAMPLES {
            return Some(0.0);
        }
        let song = raw - LEAD_IN_SAMPLES;
        if song.is_multiple_of(64) {
            self.shared.played.store(song + 1, Relaxed);
        }
        Some(sample_at(song))
    }
}

fn sample_at(song_sample: u64) -> f32 {
    const CYCLE_SAMPLES: u64 = (SAMPLE_RATE as u64 * CYCLE_MS as u64) / 1000;
    const BEAT_SAMPLES: u64 = (SAMPLE_RATE as u64 * BEAT_MS as u64) / 1000;
    let in_cycle = song_sample % CYCLE_SAMPLES;
    let beat = in_cycle / BEAT_SAMPLES;
    let t = (in_cycle % BEAT_SAMPLES) as f32 / SAMPLE_RATE as f32;
    // 2 ms raised-cosine attack so transients never click.
    let attack = if t < 0.002 { 0.5 - 0.5 * (PI * t / 0.002).cos() } else { 1.0 };
    match beat {
        0..=2 if t < 0.06 => {
            let env = attack * (-t * 65.0).exp();
            let wave = (440.0 * TAU * t).sin() + 0.25 * (880.0 * TAU * t).sin();
            0.30 * env * wave
        }
        3 if t < 0.14 => {
            let env = attack * (-t * 32.0).exp();
            let wave = (880.0 * TAU * t).sin() + 0.30 * (1320.0 * TAU * t).sin();
            0.50 * env * wave
        }
        _ => 0.0,
    }
}

impl Source for Metronome {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> ChannelCount {
        NonZero::new(1).unwrap()
    }
    fn sample_rate(&self) -> SampleRate {
        NonZero::new(SAMPLE_RATE).unwrap()
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
    fn try_seek(&mut self, _: Duration) -> Result<(), SeekError> {
        Ok(())
    }
}

/// Running calibration session; dropping it stops the audio thread's metronome immediately.
pub struct Calibration {
    controller: Arc<super::Controller>,
    shared: Arc<Shared>,
    counted: Duration,
    since: Instant,
    started: bool,
}

impl Calibration {
    pub(super) fn start(controller: Arc<super::Controller>) -> Calibration {
        let shared = Shared::new();
        shared.touch();
        controller.start_calibration_shared(shared.clone());
        Calibration { controller, shared, counted: Duration::ZERO, since: Instant::now(), started: false }
    }

    /// How far into the calibration beat stream the audio output has pulled (smoothed
    /// between hardware buffer callbacks just like `PlayerView::position_now`), or `None`
    /// during the initial 400 ms warmup silence.
    pub fn position_now(&mut self) -> Option<Duration> {
        self.shared.touch();
        let played = self.shared.played.load(Relaxed);
        if played == 0 {
            return None;
        }
        let raw = Duration::from_secs_f64((played - 1) as f64 / SAMPLE_RATE as f64);
        let now = Instant::now();
        if !self.started || raw >= self.counted + self.since.elapsed() {
            self.counted = raw;
            self.since = now;
            self.started = true;
            Some(raw)
        } else {
            // Never drift more than one hardware chunk ahead if the stream stalls.
            Some((self.counted + self.since.elapsed()).min(raw + Duration::from_millis(60)))
        }
    }
}

impl Drop for Calibration {
    fn drop(&mut self) {
        self.shared.alive.store(false, Relaxed);
        self.controller.stop_calibration();
    }
}

/// For a tap at `position_ms` into the beat stream, returns `(cycle, signed_delay_ms)`
/// relative to that cycle's 4th beat (`1500 ms + cycle * 2500 ms`), or `None` before the
/// first 4th beat window opens.
pub fn tap_cycle_and_delay_ms(position_ms: i64) -> Option<(i64, i64)> {
    if position_ms < TARGET_MS - EARLY_MARGIN_MS {
        return None;
    }
    let shifted = position_ms - TARGET_MS + EARLY_MARGIN_MS;
    Some((shifted.div_euclid(CYCLE_MS), shifted.rem_euclid(CYCLE_MS) - EARLY_MARGIN_MS))
}

/// Unrounded delay estimate from the recorded signed tap delays, in milliseconds: rejects
/// missed-beat outliers (> 200 ms from the median), trims the single lowest and highest
/// tap once there are at least 4 taps, and averages the rest to 1 ms resolution (clamped
/// to `0..=MAX_DELAY_MS`).
pub fn estimate_delay_ms(taps: &[i64]) -> Option<u32> {
    if taps.is_empty() {
        return None;
    }
    let med = median_i64(taps);
    let mut kept: Vec<i64> = taps.iter().copied().filter(|t| (t - med).abs() <= 200).collect();
    if kept.len() * 2 < taps.len() {
        kept = taps.to_vec();
    }
    kept.sort_unstable();
    let slice = if kept.len() >= 4 { &kept[1..kept.len() - 1] } else { &kept[..] };
    let avg = (slice.iter().sum::<i64>() as f64 / slice.len() as f64).round() as i64;
    Some(avg.clamp(0, MAX_DELAY_MS as i64) as u32)
}

/// Typical tap-to-tap jitter (median absolute deviation from the median, in ms), once
/// there are at least two taps.
pub fn spread_ms(taps: &[i64]) -> Option<u32> {
    if taps.len() < 2 {
        return None;
    }
    let med = median_i64(taps);
    let deviations: Vec<i64> = taps.iter().map(|t| (t - med).abs()).collect();
    Some(median_i64(&deviations).max(0) as u32)
}

fn median_i64(values: &[i64]) -> i64 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid] + 1) / 2
    }
}

/// Which of the 4 beats (`0..=3`) is flashing right now at `heard_ms` (`position - delay`),
/// and its brightness (`1.0` at the beat's attack, fading to `0.0` over 240 ms).
pub fn active_beat(heard_ms: i64) -> Option<(usize, f32)> {
    if heard_ms < 0 {
        return None;
    }
    let in_cycle = heard_ms % CYCLE_MS;
    let beat = (in_cycle / BEAT_MS) as usize;
    let in_beat = in_cycle % BEAT_MS;
    (beat < 4 && in_beat < 240).then_some((beat, 1.0 - in_beat as f32 / 240.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taps_resolve_any_delay_up_to_two_seconds_without_wrap_ambiguity() {
        assert_eq!(tap_cycle_and_delay_ms(900), None, "before the first 4th beat");
        // Slightly early human tap at 0 ms true delay:
        assert_eq!(tap_cycle_and_delay_ms(1460), Some((0, -40)));
        // Exact 0 ms, 300 ms Bluetooth delay, and 1800 ms heavy receiver delay:
        assert_eq!(tap_cycle_and_delay_ms(1500), Some((0, 0)));
        assert_eq!(tap_cycle_and_delay_ms(1800), Some((0, 300)));
        assert_eq!(tap_cycle_and_delay_ms(3300), Some((0, 1800)));
        // Next cycle (4th beat at 4000 ms) with 300 ms delay:
        assert_eq!(tap_cycle_and_delay_ms(4300), Some((1, 300)));
    }

    #[test]
    fn estimate_averages_to_raw_milliseconds_and_ignores_outliers() {
        assert_eq!(estimate_delay_ms(&[-25, 20, -15, 25]), Some(3));
        assert_eq!(estimate_delay_ms(&[-30, -10, -20]), Some(0), "clamped to non-negative");
        assert_eq!(estimate_delay_ms(&[278, 291, 1400, 284, 276, 286]), Some(283), "unrounded 1 ms average, outlier dropped");
        assert_eq!(spread_ms(&[280, 290, 285, 275]), Some(5));
    }

    #[test]
    fn visual_beat_flashes_four_beats_and_rests_on_fifth() {
        assert_eq!(active_beat(-100), None);
        assert_eq!(active_beat(0), Some((0, 1.0)));
        assert_eq!(active_beat(1500), Some((3, 1.0)));
        assert_eq!(active_beat(1800), None, "faded after 240 ms");
        assert_eq!(active_beat(2050), None, "5th beat is a silent rest");
    }
}
