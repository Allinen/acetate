use std::collections::HashMap;
use std::f32::consts::PI;

use rustfft::FftPlanner;
use rustfft::num_complex::Complex32;

use crate::decode::SAMPLE_RATE;

/// Bumped whenever the constellation hash algorithm or parameters change.
pub const PROFILE: i32 = 1;

/// Downsampled rate for constellation hashing (0–750 Hz: captures bass/low-mid structure
/// reliably across lossy re-encodes and even under vocals).
pub const TARGET_SR: u32 = 1_500;
pub const N_FFT: usize = 768;
pub const HOP: usize = 700;
/// 16×16 time-frequency neighborhood for 2D local maxima.
pub const PEAK_NEIGHBORHOOD: usize = 16;
pub const AMP_MIN_DB: f32 = -55.0;
pub const FAN_OUT: usize = 5;
pub const MIN_DT_FRAMES: usize = 1;
pub const MAX_DT_FRAMES: usize = 20;
/// Clips or individual frames quieter than this (~-80 dBFS) produce no peaks.
pub const SILENCE_ABS_THRESHOLD: f32 = 1e-4;
/// Symmetric coarse-index thinning factor: keep hashes where `(hash as u32) % K == 0`.
pub const COARSE_THIN_K: u32 = 16;
/// Query-time cap on occurrences of any single hash value, preventing repetitive loops from
/// drowning out real matches.
pub const MAX_HASH_REPEATS: usize = 15;

const PDH_MAGIC: &[u8; 4] = b"PDH1";
const DECIMATION_STEP: f64 = SAMPLE_RATE as f64 / TARGET_SR as f64;
const DECIMATION_WIN: usize = 29;

/// Streams 44.1 kHz interleaved stereo f32 samples, downsamples mono to [`TARGET_SR`], and
/// extracts sorted `(hash, offset_frame)` constellation pairs.
pub struct ConstellationHasher {
    mono_buf: Vec<f32>,
    read_pos: f64,
    downsampled: Vec<f32>,
}

impl ConstellationHasher {
    pub fn new() -> Self {
        Self { mono_buf: Vec::new(), read_pos: 0.0, downsampled: Vec::new() }
    }

    pub fn push(&mut self, stereo: &[f32]) {
        self.mono_buf.reserve(stereo.len() / 2);
        for frame in stereo.as_chunks::<2>().0 {
            self.mono_buf.push(0.5 * (frame[0] + frame[1]));
        }
        // Boxcar low-pass + decimate at 29.4 samples/step (44,100 / 1,500).
        while (self.read_pos as usize) + DECIMATION_WIN <= self.mono_buf.len() {
            let start = self.read_pos as usize;
            let sum: f32 = self.mono_buf[start..start + DECIMATION_WIN].iter().sum();
            self.downsampled.push(sum / DECIMATION_WIN as f32);
            self.read_pos += DECIMATION_STEP;
        }
        let drop = (self.read_pos as usize).min(self.mono_buf.len());
        if drop > 0 {
            self.mono_buf.drain(..drop);
            self.read_pos -= drop as f64;
        }
    }

    pub fn finish(self) -> Vec<(i32, i32)> {
        extract_from_downsampled(&self.downsampled)
    }
}

impl Default for ConstellationHasher {
    fn default() -> Self {
        Self::new()
    }
}

fn extract_from_downsampled(audio: &[f32]) -> Vec<(i32, i32)> {
    if audio.len() < N_FFT {
        return Vec::new();
    }
    let max_abs = audio.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
    if max_abs < SILENCE_ABS_THRESHOLD {
        return Vec::new();
    }

    let n_bins = N_FFT / 2 + 1;
    let n_frames = (audio.len() - N_FFT) / HOP + 1;
    let window: Vec<f32> = (0..N_FFT)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / N_FFT as f32).cos()))
        .collect();

    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(N_FFT);
    let mut scratch = vec![Complex32::ZERO; N_FFT];
    // Flat [t * n_bins + f] dB spectrogram.
    let mut db = vec![f32::NEG_INFINITY; n_frames * n_bins];
    let mut mags = vec![0.0f32; n_bins];

    for t in 0..n_frames {
        let start = t * HOP;
        for i in 0..N_FFT {
            scratch[i] = Complex32::new(audio[start + i] * window[i], 0.0);
        }
        fft.process(&mut scratch);

        let mut frame_max = 0.0f32;
        let mut frame_min = f32::INFINITY;
        for b in 0..n_bins {
            // Normalize FFT magnitude by window sum (~N_FFT/2) so SILENCE_ABS_THRESHOLD is in linear amplitude units.
            let m = scratch[b].norm() / (N_FFT as f32 * 0.5);
            mags[b] = m;
            if m > frame_max {
                frame_max = m;
            }
            if m < frame_min {
                frame_min = m;
            }
        }
        // Per-frame absolute noise floor and flat-frame suppression.
        if frame_max < SILENCE_ABS_THRESHOLD || frame_max <= frame_min * (1.0 + 1e-6) {
            continue;
        }
        let row = &mut db[t * n_bins..(t + 1) * n_bins];
        for b in 0..n_bins {
            row[b] = 20.0 * (mags[b].max(1e-10) / frame_max).log10();
        }
    }

    let peaks = find_peaks(&db, n_frames, n_bins);
    pair_peaks(&peaks)
}

/// 2D local maxima in a `PEAK_NEIGHBORHOOD × PEAK_NEIGHBORHOOD` window with deterministic
/// tie-breaking (strictly greater than earlier cells, `>=` later cells).
fn find_peaks(db: &[f32], n_frames: usize, n_bins: usize) -> Vec<(usize, usize, f32)> {
    let rad_lo = PEAK_NEIGHBORHOOD / 2;
    let rad_hi = PEAK_NEIGHBORHOOD - 1 - rad_lo;
    let mut peaks = Vec::new();
    for t in 0..n_frames {
        let t0 = t.saturating_sub(rad_lo);
        let t1 = (t + rad_hi).min(n_frames - 1);
        let row = &db[t * n_bins..(t + 1) * n_bins];
        for f in 0..n_bins {
            let val = row[f];
            if val <= AMP_MIN_DB {
                continue;
            }
            let f0 = f.saturating_sub(rad_lo);
            let f1 = (f + rad_hi).min(n_bins - 1);
            let mut is_max = true;
            'outer: for nt in t0..=t1 {
                let nrow = &db[nt * n_bins..(nt + 1) * n_bins];
                for nf in f0..=f1 {
                    if nt == t && nf == f {
                        continue;
                    }
                    let nv = nrow[nf];
                    if (nt, nf) < (t, f) {
                        if nv >= val {
                            is_max = false;
                            break 'outer;
                        }
                    } else if nv > val {
                        is_max = false;
                        break 'outer;
                    }
                }
            }
            if is_max {
                peaks.push((f, t, val));
            }
        }
    }
    // Order by time ascending, then strongest peak first within each frame so `FAN_OUT` pairs
    // with the most prominent peaks rather than the lowest-frequency ones.
    peaks.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.2.total_cmp(&a.2)).then_with(|| a.0.cmp(&b.0)));
    peaks
}

fn pair_peaks(peaks: &[(usize, usize, f32)]) -> Vec<(i32, i32)> {
    let mut hashes = Vec::with_capacity(peaks.len() * FAN_OUT);
    for i in 0..peaks.len() {
        let (f1, t1, _) = peaks[i];
        let mut pairs_made = 0;
        for &(f2, t2, _) in &peaks[i + 1..] {
            let dt = t2 - t1;
            if dt < MIN_DT_FRAMES {
                continue;
            }
            if dt > MAX_DT_FRAMES {
                break;
            }
            hashes.push((hash_triplet(f1, f2, dt), t1 as i32));
            pairs_made += 1;
            if pairs_made >= FAN_OUT {
                break;
            }
        }
    }
    hashes.sort_unstable();
    hashes
}

/// Fast deterministic 32-bit mixer (Murmur3 finalizer) over `(f1: 12b, f2: 12b, dt: 8b)`.
fn hash_triplet(f1: usize, f2: usize, dt: usize) -> i32 {
    let mut x = (((f1 & 0xFFF) as u32) << 20) | (((f2 & 0xFFF) as u32) << 8) | ((dt & 0xFF) as u32);
    x ^= x >> 16;
    x = x.wrapping_mul(0x85eb_ca6b);
    x ^= x >> 13;
    x = x.wrapping_mul(0xc2b2_ae35);
    x ^= x >> 16;
    x as i32
}

/// Symmetric coarse-index thinning: keeps only hashes divisible by [`COARSE_THIN_K`].
pub fn thin_coarse(hashes: &[(i32, i32)]) -> Vec<(i32, i32)> {
    hashes.iter().copied().filter(|(h, _)| (*h as u32).is_multiple_of(COARSE_THIN_K)).collect()
}

/// Drops occurrences of any single hash beyond `max_repeats` (query-time anti-loop guard).
pub fn cap_repeats(hashes: &[(i32, i32)], max_repeats: usize) -> Vec<(i32, i32)> {
    if max_repeats == 0 {
        return hashes.to_vec();
    }
    let mut counts: HashMap<i32, usize> = HashMap::new();
    let mut out = Vec::with_capacity(hashes.len());
    for &(h, t) in hashes {
        let c = counts.entry(h).or_insert(0);
        if *c < max_repeats {
            *c += 1;
            out.push((h, t));
        }
    }
    out
}

/// Binary `.pdh` format: `PDH1` + `profile (i32 LE)` + `count (u32 LE)` + sorted `(hash i32 LE, offset i32 LE)`.
pub fn serialize_hashes(hashes: &[(i32, i32)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + hashes.len() * 8);
    out.extend_from_slice(PDH_MAGIC);
    out.extend_from_slice(&PROFILE.to_le_bytes());
    out.extend_from_slice(&(hashes.len() as u32).to_le_bytes());
    for &(h, t) in hashes {
        out.extend_from_slice(&h.to_le_bytes());
        out.extend_from_slice(&t.to_le_bytes());
    }
    out
}

pub fn deserialize_hashes(bytes: &[u8]) -> Result<Vec<(i32, i32)>, String> {
    if bytes.len() < 12 || &bytes[0..4] != PDH_MAGIC {
        return Err("not a constellation hash file".into());
    }
    let profile = i32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if profile != PROFILE {
        return Err(format!("constellation profile {profile} (this build reads {PROFILE})"));
    }
    let count = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let body = &bytes[12..];
    if body.len() != count * 8 {
        return Err("constellation hash file truncated".into());
    }
    let mut out = Vec::with_capacity(count);
    for chunk in body.as_chunks::<8>().0 {
        let h = i32::from_le_bytes(chunk[0..4].try_into().unwrap());
        let t = i32::from_le_bytes(chunk[4..8].try_into().unwrap());
        out.push((h, t));
    }
    Ok(out)
}

/// Scores two sorted `(hash, offset)` lists by finding the strongest consistent time-offset delta.
/// Returns `(best_score, best_delta_frames)`.
pub fn score_pair(query: &[(i32, i32)], target: &[(i32, i32)]) -> (usize, i32) {
    if query.is_empty() || target.is_empty() {
        return (0, 0);
    }
    let mut deltas: HashMap<i32, usize> = HashMap::new();
    for &(qh, qt) in query {
        let lo = target.partition_point(|&(th, _)| th < qh);
        for &(th, tt) in &target[lo..] {
            if th != qh {
                break;
            }
            *deltas.entry(tt - qt).or_insert(0) += 1;
        }
    }
    deltas.into_iter().max_by_key(|&(_, count)| count).map(|(d, c)| (c, d)).unwrap_or((0, 0))
}
