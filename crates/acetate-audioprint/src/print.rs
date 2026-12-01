use std::sync::Arc;

use rustfft::num_complex::Complex32;
use rustfft::{Fft, FftPlanner};
use serde::{Deserialize, Serialize};

use crate::decode::SAMPLE_RATE;

/// Bumped whenever a print's contents or their meaning change: prints of different formats
/// can't be compared, so anything storing prints recomputes them on a new format.
pub const FORMAT: u32 = 1;

const SR: f64 = SAMPLE_RATE as f64;

// The envelope: band energies every 1024 samples (23 ms) over a 4096-sample window.
pub const ENV_WINDOW: usize = 4096;
pub const ENV_HOP: usize = 1024;
pub const BANDS: usize = 32;
const BAND_LOW_HZ: f64 = 40.0;
const BAND_HIGH_HZ: f64 = 20_000.0;

// Chroma: a long window, because a third of a semitone at 100 Hz is under 2 Hz wide.
pub const CHROMA_WINDOW: usize = 16_384;
pub const CHROMA_HOP: usize = 4_410;
pub const CHROMA_BINS: usize = 36;
const CHROMA_LOW_HZ: f64 = 80.0;
const CHROMA_HIGH_HZ: f64 = 5_000.0;

/// Levels are stored as u8 in half decibels from this floor, so -100 dB to +27.5 dB.
const DB_FLOOR: f64 = -100.0;
/// Stereo width (side over mid) in half decibels from this floor.
const WIDTH_FLOOR: f64 = -60.0;
/// A frame quieter than this (mid channel, dBFS) is silence.
pub const SILENCE_DBFS: f64 = -60.0;

pub fn band_edges() -> [f64; BANDS + 1] {
    let mut edges = [0.0; BANDS + 1];
    for (i, edge) in edges.iter_mut().enumerate() {
        *edge = BAND_LOW_HZ * (BAND_HIGH_HZ / BAND_LOW_HZ).powf(i as f64 / BANDS as f64);
    }
    edges
}

pub fn env_frame_seconds(frame: f64) -> f64 {
    frame * ENV_HOP as f64 / SR
}

pub fn chroma_frame_seconds(frame: f64) -> f64 {
    frame * CHROMA_HOP as f64 / SR
}

pub fn quantize_db(db: f64) -> u8 {
    ((db - DB_FLOOR) * 2.0).round().clamp(0.0, 255.0) as u8
}

pub fn dequantize_db(q: u8) -> f64 {
    q as f64 / 2.0 + DB_FLOOR
}

pub fn dequantize_width(q: u8) -> f64 {
    q as f64 / 2.0 + WIDTH_FLOOR
}

/// What a print says about its file, also its header on disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Info {
    pub format: u32,
    pub duration_s: f64,
    pub env_frames: usize,
    pub chroma_frames: usize,
    /// Silence before the first and after the last sound, and the length between them.
    pub leading_silence_s: f64,
    pub trailing_silence_s: f64,
    pub sound_s: f64,
    pub peak_dbfs: f64,
    /// ITU-R BS.1770 integrated loudness; None for silence.
    pub loudness_lufs: Option<f64>,
    /// Where the long-term spectrum ends. A lossy encode cuts at a fixed frequency
    /// (about 16 kHz for 128 kbps mp3, 19-20 kHz at 320), so a file claiming a high bitrate
    /// that cuts at 16 kHz was made from a smaller one.
    pub cutoff_hz: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Print {
    pub info: Info,
    /// env_frames × BANDS band levels (quantized dB).
    pub env: Vec<u8>,
    /// Per envelope frame: the mid channel's level (quantized dB).
    pub level: Vec<u8>,
    /// Per envelope frame: side over mid (quantized width dB).
    pub width: Vec<u8>,
    /// chroma_frames × CHROMA_BINS, each frame scaled to its loudest bin (255); all zero for silence.
    pub chroma: Vec<u8>,
}

const MAGIC: &[u8; 4] = b"APRT";

impl Print {
    pub fn band(&self, frame: usize) -> &[u8] {
        &self.env[frame * BANDS..(frame + 1) * BANDS]
    }

    pub fn chroma_frame(&self, frame: usize) -> &[u8] {
        &self.chroma[frame * CHROMA_BINS..(frame + 1) * CHROMA_BINS]
    }

    /// MAGIC, the header's length (u32 LE), the header as JSON, then the arrays.
    pub fn to_bytes(&self) -> Vec<u8> {
        let header = serde_json::to_vec(&self.info).expect("serializable");
        let mut out = Vec::with_capacity(8 + header.len() + self.env.len() + self.level.len() * 2 + self.chroma.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(&self.env);
        out.extend_from_slice(&self.level);
        out.extend_from_slice(&self.width);
        out.extend_from_slice(&self.chroma);
        out
    }

    pub fn is_print(bytes: &[u8]) -> bool {
        bytes.starts_with(MAGIC)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Print, String> {
        if !Self::is_print(bytes) || bytes.len() < 8 {
            return Err("not a print".into());
        }
        let header_len = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        let header = bytes.get(8..8 + header_len).ok_or("print cut short")?;
        let info: Info = serde_json::from_slice(header).map_err(|e| format!("print header: {e}"))?;
        if info.format != FORMAT {
            return Err(format!("print format {} (this build reads {FORMAT}): print the file again", info.format));
        }
        let mut rest = &bytes[8 + header_len..];
        let mut take = |n: usize| -> Result<Vec<u8>, String> {
            if rest.len() < n {
                return Err("print cut short".into());
            }
            let (head, tail) = rest.split_at(n);
            rest = tail;
            Ok(head.to_vec())
        };
        let env = take(info.env_frames * BANDS)?;
        let level = take(info.env_frames)?;
        let width = take(info.env_frames)?;
        let chroma = take(info.chroma_frames * CHROMA_BINS)?;
        Ok(Print { info, env, level, width, chroma })
    }
}

/// Feeds fixed windows every `hop` samples from a stream, keeping only what the next window needs.
struct Framer {
    window: usize,
    hop: usize,
    buf: Vec<f32>,
}

impl Framer {
    fn new(window: usize, hop: usize) -> Self {
        Framer { window, hop, buf: Vec::with_capacity(window * 2) }
    }

    fn push(&mut self, samples: &[f32], mut each: impl FnMut(&[f32])) {
        self.buf.extend_from_slice(samples);
        let mut start = 0;
        while start + self.window <= self.buf.len() {
            each(&self.buf[start..start + self.window]);
            start += self.hop;
        }
        self.buf.drain(..start);
    }
}

fn hann(n: usize) -> Vec<f32> {
    (0..n).map(|i| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos()) as f32).collect()
}

/// A biquad in direct form I, in f64: the K-weighting's shelf sits near 0 dB gain where f32
/// rounding would show.
#[derive(Clone, Copy)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    x: [f64; 2],
    y: [f64; 2],
}

impl Biquad {
    fn new(b: [f64; 3], a0: f64, a1: f64, a2: f64) -> Self {
        Biquad { b: [b[0] / a0, b[1] / a0, b[2] / a0], a: [a1 / a0, a2 / a0], x: [0.0; 2], y: [0.0; 2] }
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1] - self.a[0] * self.y[0] - self.a[1] * self.y[1];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

/// BS.1770's K-weighting (a high shelf, then a high pass), its coefficients derived for any
/// sample rate the way pyloudnorm does, since the standard only tabulates them for 48 kHz.
fn k_weighting() -> [Biquad; 2] {
    let (g, f0, q) = (3.999_843_853_973_347, 1_681.974_450_955_533, 0.707_175_236_955_419_6);
    let a = 10f64.powf(g / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * f0 / SR;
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
    let w0 = 2.0 * std::f64::consts::PI * f0 / SR;
    let alpha = w0.sin() / (2.0 * q);
    let cos = w0.cos();
    let high_pass = Biquad::new([(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0], 1.0 + alpha, -2.0 * cos, 1.0 - alpha);
    [shelf, high_pass]
}

/// Builds a print from interleaved stereo samples at [`SAMPLE_RATE`], pushed in any chunks.
pub struct Printer {
    samples: u64,
    peak: f32,
    mid_env: Framer,
    side_env: Framer,
    mid_chroma: Framer,
    env_fft: Arc<dyn Fft<f32>>,
    chroma_fft: Arc<dyn Fft<f32>>,
    env_window: Vec<f32>,
    chroma_window: Vec<f32>,
    band_bins: Vec<(usize, usize)>,
    // For each chroma FFT bin in range: the two chroma bins it splits between, and how.
    chroma_map: Vec<(usize, usize, f32, usize, f32)>,
    scratch: Vec<Complex32>,
    env: Vec<u8>,
    level: Vec<u8>,
    width: Vec<u8>,
    sounding: Vec<bool>,
    chroma: Vec<u8>,
    // Mid energies of the envelope frames waiting for their side half (both framers run in step).
    pending_mid: std::collections::VecDeque<f64>,
    spectrum: Vec<f64>,
    spectrum_frames: u64,
    k_weight: [[Biquad; 2]; 2],
    // Sum of squared K-weighted samples (both channels) per 100 ms.
    k_blocks: Vec<f64>,
    k_current: f64,
    k_count: usize,
}

impl Default for Printer {
    fn default() -> Self {
        Self::new()
    }
}

impl Printer {
    pub fn new() -> Self {
        let mut planner = FftPlanner::new();
        let edges = band_edges();
        let bin_hz = SR / ENV_WINDOW as f64;
        let band_bins = (0..BANDS)
            .map(|b| {
                let lo = (edges[b] / bin_hz).round() as usize;
                let hi = ((edges[b + 1] / bin_hz).round() as usize).max(lo + 1);
                (lo, hi)
            })
            .collect();
        let chroma_bin_hz = SR / CHROMA_WINDOW as f64;
        let chroma_map = (1..CHROMA_WINDOW / 2)
            .filter_map(|k| {
                let f = k as f64 * chroma_bin_hz;
                if !(CHROMA_LOW_HZ..=CHROMA_HIGH_HZ).contains(&f) {
                    return None;
                }
                let pitch = (CHROMA_BINS as f64 * (f / 440.0).log2()).rem_euclid(CHROMA_BINS as f64);
                let low = pitch.floor() as usize % CHROMA_BINS;
                let frac = (pitch - pitch.floor()) as f32;
                Some((k, low, 1.0 - frac, (low + 1) % CHROMA_BINS, frac))
            })
            .collect();
        Printer {
            samples: 0,
            peak: 0.0,
            mid_env: Framer::new(ENV_WINDOW, ENV_HOP),
            side_env: Framer::new(ENV_WINDOW, ENV_HOP),
            mid_chroma: Framer::new(CHROMA_WINDOW, CHROMA_HOP),
            env_fft: planner.plan_fft_forward(ENV_WINDOW),
            chroma_fft: planner.plan_fft_forward(CHROMA_WINDOW),
            env_window: hann(ENV_WINDOW),
            chroma_window: hann(CHROMA_WINDOW),
            band_bins,
            chroma_map,
            scratch: Vec::new(),
            env: Vec::new(),
            level: Vec::new(),
            width: Vec::new(),
            sounding: Vec::new(),
            chroma: Vec::new(),
            pending_mid: Default::default(),
            spectrum: vec![0.0; ENV_WINDOW / 2 + 1],
            spectrum_frames: 0,
            k_weight: [k_weighting(), k_weighting()],
            k_blocks: Vec::new(),
            k_current: 0.0,
            k_count: 0,
        }
    }

    pub fn push(&mut self, interleaved: &[f32]) {
        let frames = interleaved.len() / 2;
        let mut mid = Vec::with_capacity(frames);
        let mut side = Vec::with_capacity(frames);
        for &[l, r] in interleaved.as_chunks::<2>().0 {
            self.peak = self.peak.max(l.abs()).max(r.abs());
            mid.push((l + r) * 0.5);
            side.push((l - r) * 0.5);
            let kl = self.k_weight[0].iter_mut().fold(l as f64, |x, f| f.run(x));
            let kr = self.k_weight[1].iter_mut().fold(r as f64, |x, f| f.run(x));
            self.k_current += kl * kl + kr * kr;
            self.k_count += 1;
            if self.k_count == SAMPLE_RATE as usize / 10 {
                self.k_blocks.push(self.k_current);
                self.k_current = 0.0;
                self.k_count = 0;
            }
        }
        self.samples += frames as u64;
        self.frames(&mid, &side);
    }

    fn frames(&mut self, mid: &[f32], side: &[f32]) {
        let mut mid_frames = Vec::new();
        self.mid_env.push(mid, |w| mid_frames.push(w.to_vec()));
        for w in mid_frames {
            self.env_frame(&w);
        }
        let mut side_energies = Vec::new();
        self.side_env.push(side, |w| side_energies.push(w.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>()));
        for side_energy in side_energies {
            let mid_energy = self.pending_mid.pop_front().expect("framers run in step");
            let db = if mid_energy <= 1e-12 { WIDTH_FLOOR } else { 10.0 * ((side_energy + 1e-12) / mid_energy).log10() };
            self.width.push(((db - WIDTH_FLOOR) * 2.0).round().clamp(0.0, 255.0) as u8);
        }
        let mut chroma_frames = Vec::new();
        self.mid_chroma.push(mid, |w| chroma_frames.push(w.to_vec()));
        for w in chroma_frames {
            self.chroma_frame(&w);
        }
    }

    fn env_frame(&mut self, samples: &[f32]) {
        let energy: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
        self.pending_mid.push_back(energy);
        let rms_db = 10.0 * (energy / samples.len() as f64 + 1e-12).log10();
        self.level.push(quantize_db(rms_db));
        let sounding = rms_db > SILENCE_DBFS;
        self.sounding.push(sounding);
        self.scratch.clear();
        self.scratch.extend(samples.iter().zip(&self.env_window).map(|(&s, &w)| Complex32::new(s * w, 0.0)));
        self.env_fft.process(&mut self.scratch);
        // Scaled so a full-scale sine reads 0 dB in its band.
        let norm = 4.0 / (self.env_window.iter().map(|&w| w as f64).sum::<f64>().powi(2));
        let power: Vec<f64> = self.scratch[..ENV_WINDOW / 2 + 1].iter().map(|c| c.norm_sqr() as f64 * norm).collect();
        for &(lo, hi) in &self.band_bins {
            let e: f64 = power[lo..hi.min(power.len())].iter().sum();
            self.env.push(quantize_db(10.0 * (e + 1e-12).log10()));
        }
        if sounding {
            for (acc, p) in self.spectrum.iter_mut().zip(&power) {
                *acc += p;
            }
            self.spectrum_frames += 1;
        }
    }

    fn chroma_frame(&mut self, samples: &[f32]) {
        let energy: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>() / samples.len() as f64;
        if 10.0 * (energy + 1e-12).log10() <= SILENCE_DBFS {
            self.chroma.extend([0u8; CHROMA_BINS]);
            return;
        }
        self.scratch.clear();
        self.scratch.extend(samples.iter().zip(&self.chroma_window).map(|(&s, &w)| Complex32::new(s * w, 0.0)));
        self.chroma_fft.process(&mut self.scratch);
        let mut bins = [0f32; CHROMA_BINS];
        for &(k, lo, wlo, hi, whi) in &self.chroma_map {
            let mag = self.scratch[k].norm();
            bins[lo] += mag * wlo;
            bins[hi] += mag * whi;
        }
        let max = bins.iter().cloned().fold(0f32, f32::max);
        if max <= 0.0 {
            self.chroma.extend([0u8; CHROMA_BINS]);
            return;
        }
        self.chroma.extend(bins.iter().map(|&b| (b / max * 255.0).round() as u8));
    }

    pub fn finish(mut self) -> Print {
        // Zeros so the last samples get frames of their own; trimmed back to the real length below.
        let tail = vec![0f32; CHROMA_WINDOW];
        self.frames(&tail, &tail);
        let duration_s = self.samples as f64 / SR;
        let env_frames = ((self.samples as usize).saturating_sub(1) / ENV_HOP + 1).min(self.level.len());
        let chroma_frames = ((self.samples as usize).saturating_sub(1) / CHROMA_HOP + 1).min(self.chroma.len() / CHROMA_BINS);
        self.env.truncate(env_frames * BANDS);
        self.level.truncate(env_frames);
        self.width.truncate(env_frames);
        self.sounding.truncate(env_frames);
        self.chroma.truncate(chroma_frames * CHROMA_BINS);

        let first = self.sounding.iter().position(|&s| s);
        let last = self.sounding.iter().rposition(|&s| s);
        let (leading, trailing) = match (first, last) {
            (Some(f), Some(l)) => {
                // A frame sounds if anything in its window does, so the sound starts at most a
                // window after a sounding frame's start: the first frame's end and the last
                // frame's start bound it.
                let start = ((f * ENV_HOP + ENV_WINDOW - ENV_HOP) as f64 / SR).min(duration_s);
                let end = ((l * ENV_HOP + ENV_HOP) as f64 / SR).min(duration_s);
                (if f == 0 { 0.0 } else { start }, (duration_s - end).max(0.0))
            }
            _ => (duration_s, 0.0),
        };
        let info = Info {
            format: FORMAT,
            duration_s: round(duration_s, 3),
            env_frames,
            chroma_frames,
            leading_silence_s: round(leading, 2),
            trailing_silence_s: round(trailing, 2),
            sound_s: round((duration_s - leading - trailing).max(0.0), 2),
            peak_dbfs: round(20.0 * (self.peak as f64 + 1e-12).log10(), 2),
            loudness_lufs: integrated_loudness(&self.k_blocks).map(|l| round(l, 1)),
            cutoff_hz: cutoff(&self.spectrum, self.spectrum_frames),
        };
        Print { info, env: self.env, level: self.level, width: self.width, chroma: self.chroma }
    }
}

pub fn round(x: f64, places: i32) -> f64 {
    let m = 10f64.powi(places);
    // + 0.0 turns -0.0 into 0.0, which reads oddly in a report.
    (x * m).round() / m + 0.0
}

/// BS.1770-4: 400 ms blocks every 100 ms, an absolute gate at -70 LUFS, then a relative one
/// 10 LU under the absolute-gated mean.
fn integrated_loudness(blocks_100ms: &[f64]) -> Option<f64> {
    let block_len = 4.0 * SR / 10.0;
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

/// The highest frequency whose long-term level is within 60 dB of the 200 Hz-5 kHz median,
/// smoothed over a few bins so single tones don't count.
fn cutoff(spectrum: &[f64], frames: u64) -> f64 {
    if frames == 0 {
        return 0.0;
    }
    let bin_hz = SR / ENV_WINDOW as f64;
    let db: Vec<f64> = spectrum.iter().map(|&p| 10.0 * (p / frames as f64 + 1e-20).log10()).collect();
    let mut mid: Vec<f64> = db[(200.0 / bin_hz) as usize..(5000.0 / bin_hz) as usize].to_vec();
    mid.sort_by(f64::total_cmp);
    let reference = mid[mid.len() / 2];
    let smooth = 4;
    for k in (smooth..db.len() - smooth).rev() {
        let avg = db[k - smooth..=k + smooth].iter().sum::<f64>() / (2 * smooth + 1) as f64;
        if avg > reference - 60.0 {
            return (k as f64 * bin_hz / 100.0).round() * 100.0;
        }
    }
    0.0
}

pub fn print_samples(interleaved: &[f32]) -> Print {
    let mut printer = Printer::new();
    printer.push(interleaved);
    printer.finish()
}
