use serde::{Deserialize, Serialize};

use crate::print::{
    BANDS, CHROMA_BINS, ENV_HOP, Info, Print, band_edges, chroma_frame_seconds, dequantize_db, dequantize_width,
    env_frame_seconds, round,
};

// --- Lenient: chroma (pitch content) along diagonals of a cross-similarity matrix ---

/// Chroma frames averaged into one search frame; more for long files, so the search stays
/// around a few million cells per transform.
const BASE_STEP: usize = 2;
const MAX_CELLS: usize = 4_000_000;
/// A stretch counts as similar where chroma similarity, averaged over SMOOTH_S, reaches this.
/// Mean-centred chroma: unrelated music sits around 0-0.3, the same music 0.8-1.
pub const LENIENT_MIN_SIMILARITY: f32 = 0.6;
/// Once a stretch has reached LENIENT_MIN_SIMILARITY for MIN_SEGMENT_S, it carries on along
/// the same diagonal while it stays above this: a vocal over the same beat pulls chroma
/// similarity down to 0.45-0.6 (an instrumental against its song came apart into nine
/// stretches without it), while an unrelated diagonal never gets the start.
pub const LENIENT_CONTINUE_SIMILARITY: f32 = 0.45;
const SMOOTH_S: f64 = 3.0;
/// Shorter similar stretches aren't reported: chord progressions repeat across songs.
const MIN_SEGMENT_S: f64 = 4.0;
/// With about 160 pitch and speed changes tried, unrelated stretches of 4-10 s line up by
/// chance (similarity 0.63-0.79 in calibration, even between two songs of one album), so a
/// changed stretch has to be longer, and one change has to cover a good part of the
/// recordings in all: a real nightcore or pitched copy lines up along one change throughout.
const MIN_TRANSFORMED_SEGMENT_S: f64 = 8.0;
const MIN_TRANSFORMED_TOTAL_S: f64 = 20.0;

// --- Precise: band levels, once the lenient pass has lined the two up unchanged ---

/// A frame differs when its bands, each averaged over DIFF_SMOOTH_FRAMES, differ from the
/// other file's by more than this on average (after the overall level difference is taken
/// out). The averaging is what lets lossy re-encodes through: their error flickers from frame
/// to frame, while anything added or changed holds.
pub const FRAME_TOLERANCE_DB: f64 = 1.5;
const DIFF_SMOOTH_FRAMES: usize = 8;
/// A band whose median difference over a whole segment passes this is an EQ change. Opus and
/// AAC at low bitrates move single bands by up to about 1.4 dB.
pub const BAND_TOLERANCE_DB: f64 = 1.5;
pub const WIDTH_TOLERANCE_DB: f64 = 1.5;
/// Differing frames shorter than this in a row (about 0.23 s) are codec noise, not an edit:
/// Opus at 64 kbps leaves 0.1-0.2 s flickers on transients.
const MIN_DIFFER_FRAMES: usize = 10;
/// Bands quieter than the frame's loudest by more than this are left out: codecs throw away
/// what's masked, so quiet bands differ between encodes of the same master.
const BAND_FLOOR_DB: f64 = 40.0;
const ABSOLUTE_FLOOR_DB: f64 = -85.0;
const LAG_SEARCH_FRAMES: isize = 30;
/// The lenient pass places a segment's ends to within about a second; the precise pass trims
/// differing frames off its ends, up to this much.
const EDGE_TRIM_S: f64 = 2.5;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Family {
    Identity,
    /// Pitch moved, length kept.
    Pitch,
    /// Played faster or slower with the pitch following (nightcore, "slowed", a resample).
    SpeedAndPitch,
    /// Played faster or slower at the same pitch (a time stretch).
    Speed,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Transform {
    family: Family,
    /// B plays this many times faster than A.
    speed: f64,
    /// B is this many thirds of a semitone higher than A (fractional when the pitch follows a speed).
    shift: f64,
}

impl Transform {
    fn identity(&self) -> bool {
        self.family == Family::Identity
    }

    fn tied(speed: f64) -> Transform {
        Transform { family: Family::SpeedAndPitch, speed, shift: CHROMA_BINS as f64 * speed.log2() }
    }

    fn describe(&self) -> TransformReport {
        let kind = match self.family {
            Family::Identity => "none",
            Family::Pitch => "pitch",
            Family::SpeedAndPitch => "speed_and_pitch",
            Family::Speed => "speed",
        };
        TransformReport { kind, speed: round(self.speed, 3), semitones: round(self.shift / 3.0, 2) }
    }
}

fn transforms() -> Vec<Transform> {
    let mut out = vec![Transform { family: Family::Identity, speed: 1.0, shift: 0.0 }];
    // Up to half an octave either way.
    for thirds in -18..=18 {
        if thirds != 0 {
            out.push(Transform { family: Family::Pitch, speed: 1.0, shift: thirds as f64 });
        }
    }
    for pct in 75..=135 {
        if pct != 100 {
            let speed = pct as f64 / 100.0;
            out.push(Transform::tied(speed));
            out.push(Transform { family: Family::Speed, speed, shift: 0.0 });
        }
    }
    out
}

/// Search frames: `step` chroma frames averaged; None where they're all silence.
fn search_frames(print: &Print, step: usize) -> Vec<Option<[f32; CHROMA_BINS]>> {
    (0..print.info.chroma_frames.div_ceil(step))
        .map(|u| {
            let mut acc = [0f32; CHROMA_BINS];
            let mut any = false;
            for f in u * step..((u + 1) * step).min(print.info.chroma_frames) {
                let frame = print.chroma_frame(f);
                if frame.iter().any(|&v| v > 0) {
                    any = true;
                    for (a, &v) in acc.iter_mut().zip(frame) {
                        *a += v as f32;
                    }
                }
            }
            any.then_some(acc)
        })
        .collect()
}

fn normalize(v: &[f32; CHROMA_BINS]) -> Option<[f32; CHROMA_BINS]> {
    let mean = v.iter().sum::<f32>() / CHROMA_BINS as f32;
    let mut out = [0f32; CHROMA_BINS];
    for (o, &x) in out.iter_mut().zip(v) {
        *o = x - mean;
    }
    let norm = out.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm < 1e-3 {
        return None;
    }
    for o in &mut out {
        *o /= norm;
    }
    Some(out)
}

/// Flattened normalized frames (zeros where silent) and which frames have sound.
struct Frames {
    data: Vec<f32>,
    valid: Vec<bool>,
}

impl Frames {
    fn from(frames: impl Iterator<Item = Option<[f32; CHROMA_BINS]>>) -> Frames {
        let mut data = Vec::new();
        let mut valid = Vec::new();
        for f in frames {
            match f.as_ref().and_then(normalize) {
                Some(v) => {
                    data.extend_from_slice(&v);
                    valid.push(true);
                }
                None => {
                    data.extend_from_slice(&[0.0; CHROMA_BINS]);
                    valid.push(false);
                }
            }
        }
        Frames { data, valid }
    }

    fn len(&self) -> usize {
        self.valid.len()
    }

    fn get(&self, i: usize) -> &[f32] {
        &self.data[i * CHROMA_BINS..(i + 1) * CHROMA_BINS]
    }
}

/// B as A would hear it under `t`: resampled to A's time and rotated back to A's pitch.
fn transformed(b: &[Option<[f32; CHROMA_BINS]>], t: Transform) -> Frames {
    let len = (b.len() as f64 * t.speed).floor() as usize;
    let shift = t.shift.rem_euclid(CHROMA_BINS as f64);
    let whole = shift.floor() as usize;
    let part = (shift - whole as f64) as f32;
    Frames::from((0..len).map(|u| {
        let src = u as f64 / t.speed;
        let i = src.floor() as usize;
        let frac = (src - i as f64) as f32;
        let v = match (b.get(i).copied().flatten(), b.get(i + 1).copied().flatten()) {
            (Some(x), Some(y)) => {
                let mut out = [0f32; CHROMA_BINS];
                for c in 0..CHROMA_BINS {
                    out[c] = x[c] * (1.0 - frac) + y[c] * frac;
                }
                out
            }
            (Some(x), None) if frac < 0.5 => x,
            (None, Some(y)) if frac >= 0.5 => y,
            _ => return None,
        };
        // A fractional rotation: a resample moves the pitch by any amount, not whole bins.
        let mut rotated = [0f32; CHROMA_BINS];
        for c in 0..CHROMA_BINS {
            let lo = v[(c + whole) % CHROMA_BINS];
            let hi = v[(c + whole + 1) % CHROMA_BINS];
            rotated[c] = lo * (1.0 - part) + hi * part;
        }
        Some(rotated)
    }))
}

#[derive(Debug, Clone)]
struct Run {
    transform: usize,
    /// A's search frames [a0, a1); B' (transformed B) frame = A frame + d.
    a0: usize,
    a1: usize,
    d: isize,
    similarity: f32,
    /// The longest unbroken part at LENIENT_MIN_SIMILARITY (search frames).
    seed: usize,
}

/// Every stretch along every diagonal where A and B' stay similar.
fn diagonal_runs(a: &Frames, b: &Frames, transform: usize, smooth: usize, min_len: usize, out: &mut Vec<Run>) {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let mut sims: Vec<f32> = Vec::new();
    let mut smoothed: Vec<f32> = Vec::new();
    for d in -(n - 1)..m {
        let start = 0.max(-d) as usize;
        let end = n.min(m - d) as usize;
        if end <= start || end - start < min_len {
            continue;
        }
        sims.clear();
        for i in start..end {
            let j = (i as isize + d) as usize;
            if a.valid[i] && b.valid[j] {
                sims.push(a.get(i).iter().zip(b.get(j)).map(|(x, y)| x * y).sum());
            } else {
                sims.push(f32::NAN);
            }
        }
        smooth_ignoring_nan(&sims, smooth, &mut smoothed);
        let mut k = 0;
        while k < sims.len() {
            if !continues(smoothed[k]) {
                k += 1;
                continue;
            }
            let mut e = k;
            while e < sims.len() && smoothed[e] >= LENIENT_CONTINUE_SIMILARITY {
                e += 1;
            }
            // The start it needs: the longest unbroken stretch at the full threshold.
            let mut seed = 0;
            let mut current = 0;
            for &v in &smoothed[k..e] {
                current = if v >= LENIENT_MIN_SIMILARITY { current + 1 } else { 0 };
                seed = seed.max(current);
            }
            // Smoothing spreads a run past where the music stops agreeing; trim it back.
            let (mut s0, mut s1) = (k, e);
            while s0 < s1 && !continues(sims[s0]) {
                s0 += 1;
            }
            while s1 > s0 && !continues(sims[s1 - 1]) {
                s1 -= 1;
            }
            if seed >= min_len && s1 - s0 >= min_len {
                let valid: Vec<f32> = sims[s0..s1].iter().copied().filter(|x| !x.is_nan()).collect();
                if valid.len() * 2 >= s1 - s0 {
                    out.push(Run {
                        transform,
                        a0: start + s0,
                        a1: start + s1,
                        d,
                        similarity: valid.iter().sum::<f32>() / valid.len() as f32,
                        seed,
                    });
                }
            }
            k = e;
        }
    }
}

/// NaN (a silent frame) doesn't carry a stretch on.
fn continues(similarity: f32) -> bool {
    similarity >= LENIENT_CONTINUE_SIMILARITY
}

fn smooth_ignoring_nan(x: &[f32], window: usize, out: &mut Vec<f32>) {
    out.clear();
    let half = window / 2;
    let mut prefix = vec![(0f32, 0u32); x.len() + 1];
    for (i, &v) in x.iter().enumerate() {
        let (s, c) = prefix[i];
        prefix[i + 1] = if v.is_nan() { (s, c) } else { (s + v, c + 1) };
    }
    for i in 0..x.len() {
        let lo = i.saturating_sub(half);
        let hi = (i + half + 1).min(x.len());
        let (s, c) = (prefix[hi].0 - prefix[lo].0, prefix[hi].1 - prefix[lo].1);
        out.push(if c == 0 { f32::NAN } else { s / c as f32 });
    }
}

fn run_score(r: &Run, t: &Transform) -> f32 {
    let bonus = if t.identity() { 1.05 } else { 1.0 };
    (r.a1 - r.a0) as f32 * (r.similarity - LENIENT_CONTINUE_SIMILARITY + 0.1) * bonus
}

// --- The report ---

#[derive(Debug, Serialize)]
pub struct Report {
    pub format: u32,
    pub a: Info,
    pub b: Info,
    /// B's level against A's over the stretches that line up unchanged (dB, + = B louder).
    /// Left out of `precise`: a level change alone isn't a different master.
    pub level_b_vs_a_db: Option<f64>,
    /// Stretches of A found in B, in A's order.
    pub segments: Vec<Segment>,
    /// Sound in A that isn't in B, and in B that isn't in A (seconds); silence isn't listed.
    pub unmatched_a: Vec<[f64; 2]>,
    pub unmatched_b: Vec<[f64; 2]>,
}

#[derive(Debug, Serialize)]
pub struct Segment {
    pub a: [f64; 2],
    pub b: [f64; 2],
    /// How B differs from A to line up here.
    pub transform: TransformReport,
    /// Chroma similarity, 0-1: 0.9+ is the same music, 0.6-0.8 shared harmony (same beat or
    /// chords, a heavy rework).
    pub similarity: f64,
    /// Only for stretches that line up with no pitch or speed change.
    pub precise: Option<Precise>,
}

#[derive(Debug, Serialize)]
pub struct TransformReport {
    pub kind: &'static str,
    pub speed: f64,
    pub semitones: f64,
}

#[derive(Debug, Serialize)]
pub struct Precise {
    /// "identical": the same audio within what lossy re-encoding changes; "differs" otherwise.
    pub verdict: &'static str,
    /// Median over frames of the mean band difference (dB) after the overall level is taken out.
    pub deviation_db: f64,
    /// Bands whose level differs throughout the segment (an EQ, a bass boost).
    pub eq: Vec<EqRange>,
    /// Stretches where the audio differs beyond re-encoding (something added, removed, changed).
    pub differs: Vec<Stretch>,
    pub differs_s: f64,
    pub stereo_width_b_vs_a_db: Option<f64>,
    /// How B lines up with A, to the millisecond: B time = A time + offset.
    pub offset_s: f64,
}

#[derive(Debug, Serialize)]
pub struct EqRange {
    pub from_hz: f64,
    pub to_hz: f64,
    pub b_vs_a_db: f64,
}

#[derive(Debug, Serialize)]
pub struct Stretch {
    pub a: [f64; 2],
    pub b: [f64; 2],
    /// B against A in each region (dB): what was added (+) or taken away (-).
    pub low_b_vs_a_db: Option<f64>,
    pub low_mid_b_vs_a_db: Option<f64>,
    pub high_mid_b_vs_a_db: Option<f64>,
    pub high_b_vs_a_db: Option<f64>,
}

pub fn compare(a: &Print, b: &Print) -> Report {
    compare_inner(a, b, true)
}

/// Like [`compare`], but only searches the unchanged (identity) alignment, skipping pitch and
/// speed transforms. Used for verifying constellation-hash duplicate candidates where
/// transformed recordings cannot match anyway.
pub fn compare_unchanged(a: &Print, b: &Print) -> Report {
    compare_inner(a, b, false)
}

fn compare_inner(a: &Print, b: &Print, search_transforms: bool) -> Report {
    let n = a.info.chroma_frames.max(1);
    let m = b.info.chroma_frames.max(1);
    let mut step = BASE_STEP;
    while (n / step) * (m / step) > MAX_CELLS {
        step += 1;
    }
    let fps = 1.0 / chroma_frame_seconds(step as f64);
    let smooth = ((SMOOTH_S * fps).round() as usize).max(1);
    let min_len = ((MIN_SEGMENT_S * fps).round() as usize).max(2);

    let a_raw = search_frames(a, step);
    let b_raw = search_frames(b, step);
    let a_frames = Frames::from(a_raw.iter().copied());
    let mut all = if search_transforms {
        transforms()
    } else {
        vec![Transform { family: Family::Identity, speed: 1.0, shift: 0.0 }]
    };
    let mut runs = Vec::new();
    for (ti, &t) in all.iter().enumerate() {
        diagonal_runs(&a_frames, &transformed(&b_raw, t), ti, smooth, min_len, &mut runs);
    }

    let shorter_s = a.info.sound_s.min(b.info.sound_s);
    if search_transforms {
        // The speed grid is 1% apart, which over a few minutes drifts a second or more off the
        // diagonal; the best speed is searched again at 0.1% around it.
        let mut totals = vec![0f32; all.len()];
        for r in &runs {
            totals[r.transform] += run_score(r, &all[r.transform]);
        }
        let best_speed = (0..all.len())
            .filter(|&i| matches!(all[i].family, Family::Speed | Family::SpeedAndPitch))
            .max_by(|&x, &y| totals[x].total_cmp(&totals[y]))
            .filter(|&i| totals[i] > 0.0 && totals[i] >= totals[0] * 0.5);
        if let Some(best) = best_speed {
            let t = all[best];
            for k in -10..=10 {
                let speed = t.speed + k as f64 / 1000.0;
                // A speed that drifts under 1.5 s over the recording is the unchanged match's: a
                // transcode's stream can read 0.1% fast, and a "speed x1.001" would cost it its
                // precise verdict.
                if k == 0 || k % 10 == 0 || (speed - 1.0).abs() * shorter_s < 1.5 {
                    continue;
                }
                let refined = match t.family {
                    Family::SpeedAndPitch => Transform::tied(speed),
                    _ => Transform { family: Family::Speed, speed, shift: 0.0 },
                };
                all.push(refined);
                diagonal_runs(&a_frames, &transformed(&b_raw, refined), all.len() - 1, smooth, min_len, &mut runs);
            }
        }
    }

    let min_transformed_len = ((MIN_TRANSFORMED_SEGMENT_S * fps).round() as usize).max(min_len);
    let mut picked = pick(runs, &all, min_len, min_transformed_len);
    let needed = ((MIN_TRANSFORMED_TOTAL_S.min(shorter_s / 2.0)) * fps) as usize;
    let family_key = |r: &Run| {
        let t = all[r.transform];
        (t.family as u8, (t.speed * 100.0).round() as i64, (t.shift * 2.0).round() as i64)
    };
    let mut totals: std::collections::HashMap<(u8, i64, i64), usize> = Default::default();
    for r in &picked {
        // Only the parts at full similarity count: a carried-on stretch proves nothing new.
        *totals.entry(family_key(r)).or_default() += r.seed.min(r.a1 - r.a0);
    }
    picked.retain(|r| all[r.transform].identity() || totals[&family_key(r)] >= needed);
    let search_s = |frame: f64| chroma_frame_seconds(frame * step as f64);
    let mut segments: Vec<(Run, [f64; 2], [f64; 2])> = picked
        .into_iter()
        .map(|r| {
            let t = all[r.transform];
            let a_span = [search_s(r.a0 as f64), search_s(r.a1 as f64).min(a.info.duration_s)];
            let b_span = [
                (search_s((r.a0 as isize + r.d) as f64) / t.speed).max(0.0),
                (search_s((r.a1 as isize + r.d) as f64) / t.speed).min(b.info.duration_s),
            ];
            (r, a_span, b_span)
        })
        .collect();
    segments.sort_by(|x, y| x.1[0].total_cmp(&y.1[0]));

    // Precise, in two passes: the overall level difference comes from every unchanged segment.
    let mut aligned: Vec<Option<Aligned>> = segments
        .iter()
        .map(|(r, a_span, b_span)| all[r.transform].identity().then(|| align(a, b, *a_span, b_span[0] - a_span[0])))
        .collect();
    let all_diffs: Vec<f64> = aligned.iter().flatten().flat_map(|al| al.diffs.iter().flatten().flatten().copied()).collect();
    let level = (!all_diffs.is_empty()).then(|| median(all_diffs));
    let level_a_minus_b = level.unwrap_or(0.0);
    for ((_, a_span, b_span), al) in segments.iter_mut().zip(aligned.iter_mut()) {
        if let Some(al) = al {
            trim_edges(al, level_a_minus_b);
            let start = env_frame_seconds(al.a_frames.start as f64);
            let end = env_frame_seconds(al.a_frames.end as f64).min(a.info.duration_s);
            *a_span = [start, end];
            let offset = env_frame_seconds(al.lag);
            *b_span = [(start + offset).max(0.0), (end + offset).min(b.info.duration_s)];
        }
    }

    let a_spans: Vec<[f64; 2]> = segments.iter().map(|s| s.1).collect();
    let b_spans: Vec<[f64; 2]> = segments.iter().map(|s| s.2).collect();
    let report_segments = segments
        .iter()
        .zip(aligned)
        .map(|((r, a_span, b_span), al)| Segment {
            a: [round(a_span[0], 2), round(a_span[1], 2)],
            b: [round(b_span[0], 2), round(b_span[1], 2)],
            transform: all[r.transform].describe(),
            similarity: round(r.similarity as f64, 3),
            precise: al.map(|al| precise(&al, level_a_minus_b)),
        })
        .collect();
    Report {
        format: crate::print::FORMAT,
        a: a.info.clone(),
        b: b.info.clone(),
        level_b_vs_a_db: level.map(|l| round(-l, 2)),
        segments: report_segments,
        unmatched_a: unmatched(a, &a_spans),
        unmatched_b: unmatched(b, &b_spans),
    }
}

/// The best runs, none claiming the same part of A or of B twice: longest and most similar
/// first, unchanged audio winning a tie with a near-identical transform. A run overlapping one
/// already taken keeps its longest free part (run ends are only about a second exact, and a
/// whole run lost to a second of overlap would leave a worse transform to fill its place).
fn pick(mut runs: Vec<Run>, all: &[Transform], min_len: usize, min_transformed_len: usize) -> Vec<Run> {
    runs.sort_by(|x, y| run_score(y, &all[y.transform]).total_cmp(&run_score(x, &all[x.transform])));
    let mut picked: Vec<Run> = Vec::new();
    for r in runs {
        let t = all[r.transform];
        // Everything taken, as stretches of this run's A frames.
        let mut taken: Vec<(f64, f64)> = Vec::new();
        for p in &picked {
            taken.push((p.a0 as f64, p.a1 as f64));
            let pt = all[p.transform];
            // p's B stretch in B frames, then where this run would put those B frames in A.
            let b0 = (p.a0 as isize + p.d) as f64 / pt.speed;
            let b1 = (p.a1 as isize + p.d) as f64 / pt.speed;
            taken.push((b0 * t.speed - r.d as f64, b1 * t.speed - r.d as f64));
        }
        taken.sort_by(|x, y| x.0.total_cmp(&y.0));
        let mut best: Option<(usize, usize)> = None;
        let mut cursor = r.a0 as f64;
        for &(s, e) in taken.iter().chain(std::iter::once(&(f64::INFINITY, f64::INFINITY))) {
            let free_end = s.min(r.a1 as f64);
            if free_end > cursor {
                let piece = (cursor.ceil() as usize, free_end.floor() as usize);
                if piece.1 > piece.0 && best.is_none_or(|b| piece.1 - piece.0 > b.1 - b.0) {
                    best = Some(piece);
                }
            }
            cursor = cursor.max(e);
            if cursor >= r.a1 as f64 {
                break;
            }
        }
        let needed = if t.identity() { min_len } else { min_transformed_len };
        if let Some((a0, a1)) = best
            && a1 - a0 >= min_len
            && r.seed >= needed
        {
            picked.push(Run { a0, a1, ..r });
        }
    }
    picked
}

/// Sound outside the matched spans, in stretches of at least a second.
fn unmatched(print: &Print, spans: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let mut out: Vec<[f64; 2]> = Vec::new();
    let mut current: Option<[f64; 2]> = None;
    for f in 0..print.info.env_frames {
        let t = env_frame_seconds(f as f64);
        let covered = spans.iter().any(|s| t >= s[0] && t < s[1]);
        if sounding(print, f) && !covered {
            let end = env_frame_seconds((f + 1) as f64);
            current = Some(match current {
                Some([s, _]) => [s, end],
                None => [t, end],
            });
        } else if let Some(c) = current.take() {
            out.push(c);
        }
    }
    out.extend(current);
    // Merge across short gaps (a beat of silence), then drop the crumbs.
    let mut merged: Vec<[f64; 2]> = Vec::new();
    for s in out {
        match merged.last_mut() {
            Some(last) if s[0] - last[1] < 0.5 => last[1] = s[1],
            _ => merged.push(s),
        }
    }
    merged
        .into_iter()
        .filter(|s| s[1] - s[0] >= 1.0)
        .map(|s| [round(s[0], 2), round(s[1].min(print.info.duration_s), 2)])
        .collect()
}

/// One unchanged segment lined up frame by frame.
struct Aligned {
    a_frames: std::ops::Range<usize>,
    /// B frame (fractional) for A frame i: i + lag.
    lag: f64,
    /// Per A frame: per band, A's level minus B's (dB) where both are loud enough to compare.
    diffs: Vec<Vec<Option<f64>>>,
    widths: Vec<Option<f64>>,
}

fn sounding(p: &Print, f: usize) -> bool {
    dequantize_db(p.level[f]) > crate::print::SILENCE_DBFS
}

fn align(a: &Print, b: &Print, a_span: [f64; 2], offset_s: f64) -> Aligned {
    let per_s = crate::decode::SAMPLE_RATE as f64 / ENV_HOP as f64;
    let a0 = (a_span[0] * per_s).floor() as usize;
    let a1 = ((a_span[1] * per_s).ceil() as usize).min(a.info.env_frames);
    let coarse = (offset_s * per_s).round() as isize;
    // Pearson correlation of band levels at each lag around the coarse one.
    let corr = |lag: isize| -> f64 {
        let (mut n, mut sa, mut sb, mut saa, mut sbb, mut sab) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
        for i in a0..a1 {
            let j = i as isize + lag;
            if j < 0 || j as usize >= b.info.env_frames || !sounding(a, i) || !sounding(b, j as usize) {
                continue;
            }
            for (&x, &y) in a.band(i)[2..28].iter().zip(&b.band(j as usize)[2..28]) {
                let (x, y) = (x as f64, y as f64);
                n += 1.0;
                sa += x;
                sb += y;
                saa += x * x;
                sbb += y * y;
                sab += x * y;
            }
        }
        if n < 2.0 {
            return f64::NEG_INFINITY;
        }
        let cov = sab - sa * sb / n;
        let var = (saa - sa * sa / n) * (sbb - sb * sb / n);
        if var <= 0.0 { f64::NEG_INFINITY } else { cov / var.sqrt() }
    };
    let best = (coarse - LAG_SEARCH_FRAMES..=coarse + LAG_SEARCH_FRAMES)
        .map(|l| (l, corr(l)))
        .max_by(|x, y| x.1.total_cmp(&y.1))
        .map(|x| x.0)
        .unwrap_or(coarse);
    // A parabola through the best lag and its neighbours places it between frames.
    let (cm, c0, cp) = (corr(best - 1), corr(best), corr(best + 1));
    let denom = cm - 2.0 * c0 + cp;
    let frac = if cm.is_finite() && cp.is_finite() && denom < 0.0 { (0.5 * (cm - cp) / denom).clamp(-0.5, 0.5) } else { 0.0 };
    let lag = best as f64 + frac;

    let edges = band_edges();
    // Encoders shape the bands just under their cut-off most (SoundCloud's 160 kbps AAC moved
    // 11-13.5 kHz by 1.8 dB against a 320 kbps mp3 of the same master), so those are left out.
    let top = a.info.cutoff_hz.min(b.info.cutoff_hz) * 0.8;
    let usable: Vec<bool> = (0..BANDS).map(|k| edges[k + 1] <= top || top <= 0.0).collect();
    // Both sides are read between frames, half the fractional lag each way. Interpolating
    // only B would read it consistently low around every transient (a level curve rising
    // into a hit is concave), which looks like an EQ cut; split evenly the error cancels.
    let a_shift = -frac / 2.0;
    let b_shift = best as f64 + frac / 2.0;
    let mut diffs = Vec::new();
    let mut widths = Vec::new();
    for i in a0..a1 {
        let (Some(a_bands), Some(b_bands)) = (bands_at(a, i as f64 + a_shift), bands_at(b, i as f64 + b_shift)) else {
            diffs.push(vec![None; BANDS]);
            widths.push(None);
            continue;
        };
        let loudest = a_bands.iter().chain(&b_bands).cloned().fold(f64::NEG_INFINITY, f64::max);
        let floor = (loudest - BAND_FLOOR_DB).max(ABSOLUTE_FLOOR_DB);
        diffs.push(
            (0..BANDS)
                .map(|k| (usable[k] && a_bands[k] > floor && b_bands[k] > floor).then(|| a_bands[k] - b_bands[k]))
                .collect(),
        );
        widths.push(Some(width_at(a, i as f64 + a_shift) - width_at(b, i as f64 + b_shift)));
    }
    Aligned { a_frames: a0..a1, lag, diffs, widths }
}

/// Band levels (dB) at a fractional frame, None where either neighbour is silent or missing.
fn bands_at(p: &Print, x: f64) -> Option<Vec<f64>> {
    if x < 0.0 {
        return None;
    }
    let j = x.floor() as usize;
    let f = x - j as f64;
    if j + 1 >= p.info.env_frames || !sounding(p, j) || !sounding(p, j + 1) {
        return None;
    }
    Some((0..BANDS).map(|k| dequantize_db(p.band(j)[k]) * (1.0 - f) + dequantize_db(p.band(j + 1)[k]) * f).collect())
}

fn width_at(p: &Print, x: f64) -> f64 {
    let j = x.floor() as usize;
    let f = x - j as f64;
    dequantize_width(p.width[j]) * (1.0 - f) + dequantize_width(p.width[j + 1]) * f
}

/// Each band's median difference over the segment, level taken out: its steady EQ.
fn profile(al: &Aligned, level_a_minus_b: f64) -> Vec<Option<f64>> {
    (0..BANDS)
        .map(|k| {
            let values: Vec<f64> = al.diffs.iter().filter_map(|bands| bands[k]).map(|d| d - level_a_minus_b).collect();
            (!values.is_empty()).then(|| median(values))
        })
        .collect()
}

/// Per frame: the mean over bands of each band's difference averaged over the frames around
/// it, with the level and the segment's steady EQ taken out, so a bass boost is reported once
/// as EQ and not again as every frame differing. None where too few bands could be compared.
fn deviations(al: &Aligned, level_a_minus_b: f64) -> Vec<Option<f64>> {
    let steady = profile(al, level_a_minus_b);
    let n = al.diffs.len();
    let half = DIFF_SMOOTH_FRAMES / 2;
    (0..n)
        .map(|i| {
            let (lo, hi) = (i.saturating_sub(half), (i + half).min(n));
            al.diffs[i].iter().enumerate().filter(|(_, d)| d.is_some()).count().ge(&4).then(|| {
                let mut total = 0.0;
                let mut count = 0;
                for k in 0..BANDS {
                    if al.diffs[i][k].is_none() {
                        continue;
                    }
                    let values: Vec<f64> = al.diffs[lo..hi].iter().filter_map(|f| f[k]).collect();
                    let mean = values.iter().sum::<f64>() / values.len() as f64;
                    total += (mean - level_a_minus_b - steady[k].unwrap_or(0.0)).abs();
                    count += 1;
                }
                total / count as f64
            })
        })
        .collect()
}

/// Drops differing frames from a segment's ends: where the lenient pass let it run on past
/// the point the two recordings part.
fn trim_edges(al: &mut Aligned, level_a_minus_b: f64) {
    let dev = deviations(al, level_a_minus_b);
    let max = (EDGE_TRIM_S / env_frame_seconds(1.0)) as usize;
    let differs = |d: &Option<f64>| d.is_some_and(|d| d > FRAME_TOLERANCE_DB);
    let front = dev.iter().take(max).take_while(|d| differs(d)).count();
    let back = dev.iter().rev().take(max).take_while(|d| differs(d)).count();
    if front + back >= dev.len() {
        return;
    }
    al.diffs.truncate(al.diffs.len() - back);
    al.widths.truncate(al.widths.len() - back);
    al.diffs.drain(..front);
    al.widths.drain(..front);
    al.a_frames = al.a_frames.start + front..al.a_frames.end - back;
}

fn precise(al: &Aligned, level_a_minus_b: f64) -> Precise {
    let edges = band_edges();
    let deviations = deviations(al, level_a_minus_b);
    let compared = deviations.iter().flatten().count();

    // EQ: each band's median difference over the segment; neighbours with the same sign merge.
    let steady = profile(al, level_a_minus_b);
    let mut eq: Vec<EqRange> = Vec::new();
    for k in 0..BANDS {
        let count = al.diffs.iter().filter(|bands| bands[k].is_some()).count();
        let Some(a_vs_b) = steady[k] else { continue };
        if count < compared / 5 {
            continue;
        }
        let b_vs_a = -a_vs_b;
        if b_vs_a.abs() < BAND_TOLERANCE_DB {
            continue;
        }
        match eq.last_mut() {
            Some(last) if (last.to_hz - edges[k]).abs() < 1e-6 && last.b_vs_a_db.signum() == b_vs_a.signum() => {
                last.to_hz = edges[k + 1];
                // The range reports its strongest band.
                if b_vs_a.abs() > last.b_vs_a_db.abs() {
                    last.b_vs_a_db = b_vs_a;
                }
            }
            _ => eq.push(EqRange { from_hz: edges[k], to_hz: edges[k + 1], b_vs_a_db: b_vs_a }),
        }
    }
    for range in &mut eq {
        range.from_hz = range.from_hz.round();
        range.to_hz = range.to_hz.round();
        range.b_vs_a_db = round(range.b_vs_a_db, 1);
    }

    // Differing stretches: frames over the tolerance, gaps under 8 frames closed, runs under
    // MIN_DIFFER_FRAMES dropped.
    let flags: Vec<bool> = deviations.iter().map(|d| d.is_some_and(|d| d > FRAME_TOLERANCE_DB)).collect();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        if !flags[i] {
            i += 1;
            continue;
        }
        let s = i;
        while i < flags.len() && flags[i] {
            i += 1;
        }
        match spans.last_mut() {
            Some(last) if s - last.1 < 8 => last.1 = i,
            _ => spans.push((s, i)),
        }
    }
    spans.retain(|(s, e)| e - s >= MIN_DIFFER_FRAMES);
    let regions = [(0.0, 250.0), (250.0, 2000.0), (2000.0, 6000.0), (6000.0, f64::INFINITY)];
    let differs: Vec<Stretch> = spans
        .iter()
        .map(|&(s, e)| {
            let region = |(lo, hi): (f64, f64)| {
                let values: Vec<f64> = al.diffs[s..e]
                    .iter()
                    .flat_map(|bands| {
                        bands.iter().enumerate().filter_map(move |(k, d)| {
                            let centre = (edges[k] * edges[k + 1]).sqrt();
                            (centre >= lo && centre < hi).then_some(*d).flatten()
                        })
                    })
                    .map(|d| -(d - level_a_minus_b))
                    .collect();
                (!values.is_empty()).then(|| round(values.iter().sum::<f64>() / values.len() as f64, 1))
            };
            let a_from = (al.a_frames.start + s) as f64;
            let a_to = (al.a_frames.start + e) as f64;
            Stretch {
                a: [round(env_frame_seconds(a_from), 2), round(env_frame_seconds(a_to), 2)],
                b: [round(env_frame_seconds(a_from + al.lag), 2), round(env_frame_seconds(a_to + al.lag), 2)],
                low_b_vs_a_db: region(regions[0]),
                low_mid_b_vs_a_db: region(regions[1]),
                high_mid_b_vs_a_db: region(regions[2]),
                high_b_vs_a_db: region(regions[3]),
            }
        })
        .collect();
    let differs_s: f64 = spans.iter().map(|(s, e)| env_frame_seconds((e - s) as f64)).sum();

    let width_values: Vec<f64> = al.widths.iter().flatten().copied().collect();
    let width = (!width_values.is_empty()).then(|| -median(width_values));
    let deviation = {
        let d: Vec<f64> = deviations.iter().flatten().copied().collect();
        if d.is_empty() { 0.0 } else { median(d) }
    };
    let identical =
        compared > 0 && eq.is_empty() && differs_s < 0.3 && width.is_none_or(|w| w.abs() < WIDTH_TOLERANCE_DB);
    Precise {
        verdict: if identical { "identical" } else { "differs" },
        deviation_db: round(deviation, 2),
        eq,
        differs,
        differs_s: round(differs_s, 2),
        stereo_width_b_vs_a_db: width.map(|w| round(w, 1)),
        offset_s: round(env_frame_seconds(al.lag), 3),
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// Concise verdict distilled from a [`Report`] for duplicate review flags and bulk merge.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AudioSummary {
    /// One of: `"identical"`, `"same_master_partial"`, `"different_master"`, `"different_version"`,
    /// `"transformed"`, `"different"`.
    pub verdict: String,
    /// Short human-readable description for the Review UI.
    pub summary: String,
    /// Fraction of A's sounding duration covered by matched segments (0.0..=1.0).
    pub matched_a: f64,
    /// Fraction of B's sounding duration covered by matched segments (0.0..=1.0).
    pub matched_b: f64,
    pub level_b_vs_a_db: Option<f64>,
    pub offset_s: Option<f64>,
}

impl AudioSummary {
    pub fn is_duplicate_candidate(&self) -> bool {
        self.verdict == "identical"
    }
}

pub fn summarize(report: &Report) -> AudioSummary {
    let matched_a_s: f64 = report.segments.iter().map(|s| (s.a[1] - s.a[0]).max(0.0)).sum();
    let matched_b_s: f64 = report.segments.iter().map(|s| (s.b[1] - s.b[0]).max(0.0)).sum();
    let matched_a = if report.a.sound_s > 0.0 { (matched_a_s / report.a.sound_s).min(1.0) } else { 0.0 };
    let matched_b = if report.b.sound_s > 0.0 { (matched_b_s / report.b.sound_s).min(1.0) } else { 0.0 };
    let offset_s = report.segments.first().and_then(|s| s.precise.as_ref()).map(|p| p.offset_s);

    if report.segments.is_empty() || (matched_a < 0.25 && matched_b < 0.25 && matched_a_s < 15.0) {
        return AudioSummary {
            verdict: "different".into(),
            summary: "different audio".into(),
            matched_a: round(matched_a, 2),
            matched_b: round(matched_b, 2),
            level_b_vs_a_db: report.level_b_vs_a_db,
            offset_s,
        };
    }

    let all_unchanged = report.segments.iter().all(|s| s.transform.kind == "none");
    if !all_unchanged {
        let primary = report
            .segments
            .iter()
            .filter(|s| s.transform.kind != "none")
            .max_by(|a, b| (a.a[1] - a.a[0]).total_cmp(&(b.a[1] - b.a[0])))
            .map(|s| &s.transform)
            .unwrap_or(&report.segments[0].transform);
        let detail = match primary.kind {
            "pitch" => format!("pitch {:+.1} st", primary.semitones),
            "speed" => format!("tempo {:.2}×", primary.speed),
            "speed_and_pitch" => format!("speed {:.2}× ({:+.1} st)", primary.speed, primary.semitones),
            _ => "transformed".into(),
        };
        return AudioSummary {
            verdict: "transformed".into(),
            summary: format!("transformed ({detail})"),
            matched_a: round(matched_a, 2),
            matched_b: round(matched_b, 2),
            level_b_vs_a_db: report.level_b_vs_a_db,
            offset_s,
        };
    }

    let all_precise_identical = report.segments.iter().all(|s| s.precise.as_ref().is_some_and(|p| p.verdict == "identical"));
    let any_precise_identical = report.segments.iter().any(|s| s.precise.as_ref().is_some_and(|p| p.verdict == "identical"));
    let full_coverage = report.unmatched_a.is_empty() && report.unmatched_b.is_empty() && matched_a >= 0.90 && matched_b >= 0.90;

    if all_precise_identical && full_coverage {
        let mut parts = Vec::new();
        if let Some(off) = offset_s
            && off.abs() >= 0.05
        {
            parts.push(format!("offset {off:+.1}s"));
        }
        if let Some(lvl) = report.level_b_vs_a_db
            && lvl.abs() >= 0.3
        {
            parts.push(format!("{lvl:+.1} dB"));
        }
        let summary = if parts.is_empty() { "identical".into() } else { format!("identical ({})", parts.join(", ")) };
        return AudioSummary {
            verdict: "identical".into(),
            summary,
            matched_a: round(matched_a, 2),
            matched_b: round(matched_b, 2),
            level_b_vs_a_db: report.level_b_vs_a_db,
            offset_s,
        };
    }

    if any_precise_identical {
        let a_pct = (matched_a * 100.0).round() as u32;
        let b_pct = (matched_b * 100.0).round() as u32;
        return AudioSummary {
            verdict: "same_master_partial".into(),
            summary: format!("same master, partial match ({a_pct}% / {b_pct}%)"),
            matched_a: round(matched_a, 2),
            matched_b: round(matched_b, 2),
            level_b_vs_a_db: report.level_b_vs_a_db,
            offset_s,
        };
    }

    // Same alignment, but precise differs (EQ, stereo width, limiter, overlaid section).
    let note = report
        .segments
        .iter()
        .find_map(|s| s.precise.as_ref())
        .map(|p| {
            if let Some(eq) = p.eq.first() {
                format!("EQ {:+.1} dB {:.0}-{:.0} Hz", eq.b_vs_a_db, eq.from_hz, eq.to_hz)
            } else if let Some(w) = p.stereo_width_b_vs_a_db
                && w.abs() >= WIDTH_TOLERANCE_DB
            {
                format!("stereo width {w:+.1} dB")
            } else {
                format!("deviation {:.1} dB", p.deviation_db)
            }
        })
        .unwrap_or_else(|| "differs".into());

    if full_coverage {
        AudioSummary {
            verdict: "different_master".into(),
            summary: format!("different master ({note})"),
            matched_a: round(matched_a, 2),
            matched_b: round(matched_b, 2),
            level_b_vs_a_db: report.level_b_vs_a_db,
            offset_s,
        }
    } else {
        let a_pct = (matched_a * 100.0).round() as u32;
        let b_pct = (matched_b * 100.0).round() as u32;
        AudioSummary {
            verdict: "different_version".into(),
            summary: format!("different version ({a_pct}% / {b_pct}%, {note})"),
            matched_a: round(matched_a, 2),
            matched_b: round(matched_b, 2),
            level_b_vs_a_db: report.level_b_vs_a_db,
            offset_s,
        }
    }
}

/// Relationship between two non-identical recordings inferred from their aligned audio prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationKind {
    /// `A` is the instrumental of `B` (`A --instrumental_of--> B`).
    AInstrumentalOfB,
    /// `B` is the instrumental of `A` (`B --instrumental_of--> A`).
    BInstrumentalOfA,
    /// `A` contains `B` (`A --contains--> B`).
    AContainsB,
    /// `B` contains `A` (`B --contains--> A`).
    BContainsA,
    /// Two different vocal recordings sharing the same beat (`same_beat`).
    SameBeat,
    /// Alternate mix, master, edit, or version of the same song (`alternate`).
    Alternate,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RelationMatch {
    pub kind: RelationKind,
    /// Short human-readable evidence explaining why this relation was detected.
    pub reason: String,
}

#[derive(Debug, Clone, Copy)]
struct VocalStats {
    a_louder: f64,
    b_louder: f64,
    p10: f64,
    p50: f64,
    p90: f64,
    overlap_s: f64,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Compares vocal-band energy (300–4500 Hz) between `a` and `b` over `[a_start_s, a_end_s]`
/// aligned by `offset_s`, anchoring gain on the low bands (40–220 Hz) where vocals have
/// minimal energy.
fn vocal_asymmetry(a: &Print, b: &Print, a_start_s: f64, a_end_s: f64, offset_s: f64) -> VocalStats {
    let edges = band_edges();
    let low_bands: Vec<usize> = (0..BANDS).filter(|&i| edges[i + 1] <= 220.0).collect();
    let voc_bands: Vec<usize> = (0..BANDS).filter(|&i| edges[i] >= 300.0 && edges[i + 1] <= 4500.0).collect();

    let sr = crate::decode::SAMPLE_RATE as f64;
    let f0 = ((a_start_s * sr / ENV_HOP as f64).round() as isize).max(0) as usize;
    let f1 = ((a_end_s * sr / ENV_HOP as f64).round() as isize).min(a.info.env_frames as isize).max(0) as usize;
    let lag = (offset_s * sr / ENV_HOP as f64).round() as isize;

    let mut bass_diffs: Vec<f64> = Vec::new();
    let mut raw_vdiffs: Vec<f64> = Vec::new();

    for fa in (f0..f1).step_by(4) {
        let fb = fa as isize + lag;
        if fb < 0 || (fb as usize) >= b.info.env_frames {
            continue;
        }
        let fb = fb as usize;
        let ba = a.band(fa);
        let bb = b.band(fb);

        let mut b_sum = 0.0;
        let mut b_cnt = 0;
        for &k in &low_bands {
            let da = dequantize_db(ba[k]);
            let db = dequantize_db(bb[k]);
            if da > -65.0 && db > -65.0 {
                b_sum += da - db;
                b_cnt += 1;
            }
        }
        if b_cnt >= 2 {
            bass_diffs.push(b_sum / b_cnt as f64);
        }

        let mut v_sum = 0.0;
        let mut v_cnt = 0;
        for &k in &voc_bands {
            let da = dequantize_db(ba[k]);
            let db = dequantize_db(bb[k]);
            if da > -65.0 || db > -65.0 {
                v_sum += da - db;
                v_cnt += 1;
            }
        }
        if v_cnt >= 4 {
            raw_vdiffs.push(v_sum / v_cnt as f64);
        }
    }

    if bass_diffs.is_empty() || raw_vdiffs.is_empty() {
        return VocalStats { a_louder: 0.0, b_louder: 0.0, p10: 0.0, p50: 0.0, p90: 0.0, overlap_s: 0.0 };
    }
    bass_diffs.sort_by(f64::total_cmp);
    let bass_med = percentile(&bass_diffs, 0.50);

    let mut vdiffs: Vec<f64> = raw_vdiffs.into_iter().map(|d| d - bass_med).collect();
    let n = vdiffs.len() as f64;
    let a_louder = vdiffs.iter().filter(|&&d| d > 2.5).count() as f64 / n;
    let b_louder = vdiffs.iter().filter(|&&d| d < -2.5).count() as f64 / n;
    vdiffs.sort_by(f64::total_cmp);
    VocalStats {
        a_louder,
        b_louder,
        p10: percentile(&vdiffs, 0.10),
        p50: percentile(&vdiffs, 0.50),
        p90: percentile(&vdiffs, 0.90),
        overlap_s: (a_end_s - a_start_s).max(0.0),
    }
}

/// Classifies a non-identical aligned pair into a suggested track relation, if any.
/// Returns `None` for identical pairs (handled as duplicates) and low-overlap noise/samples.
pub fn classify_relation(
    a: &Print,
    b: &Print,
    report: &Report,
    summary: &AudioSummary,
    share_primary_artist: bool,
) -> Option<RelationMatch> {
    if summary.verdict == "identical" {
        return None;
    }

    // Contains: one track >=90% inside a much longer track (<50% of longer), shorter >= 60 s
    // so short snippets aren't proposed as contained tracks.
    if summary.matched_a >= 0.90 && summary.matched_b < 0.50 && a.info.sound_s >= 60.0 {
        let a_pct = (summary.matched_a * 100.0).round() as u32;
        let b_pct = (summary.matched_b * 100.0).round() as u32;
        return Some(RelationMatch {
            kind: RelationKind::BContainsA,
            reason: format!("Audio: {a_pct}% of track matches {b_pct}% of longer recording"),
        });
    }
    if summary.matched_b >= 0.90 && summary.matched_a < 0.50 && b.info.sound_s >= 60.0 {
        let a_pct = (summary.matched_a * 100.0).round() as u32;
        let b_pct = (summary.matched_b * 100.0).round() as u32;
        return Some(RelationMatch {
            kind: RelationKind::AContainsB,
            reason: format!("Audio: {b_pct}% of track matches {a_pct}% of longer recording"),
        });
    }

    let v = report
        .segments
        .iter()
        .max_by(|x, y| (x.a[1] - x.a[0]).total_cmp(&(y.a[1] - y.a[0])))
        .and_then(|s| {
            s.precise.as_ref().map(|p| {
                let start = (-p.offset_s).max(0.0);
                let end = a.info.duration_s.min(b.info.duration_s - p.offset_s);
                vocal_asymmetry(a, b, start, end, p.offset_s)
            })
        })
        .unwrap_or(VocalStats { a_louder: 0.0, b_louder: 0.0, p10: 0.0, p50: 0.0, p90: 0.0, overlap_s: 0.0 });

    // Instrumental: strongly one-sided AND dynamic vocal-band difference (spread >= 5 dB rules
    // out static bass-boost/EQ shifts).
    let (dom, min_s) = if v.a_louder >= v.b_louder { (v.a_louder, v.b_louder) } else { (v.b_louder, v.a_louder) };
    let ratio = dom / min_s.max(0.001);
    let spread = v.p90 - v.p10;
    let is_instrumental = v.overlap_s >= 30.0
        && spread >= 5.0
        && ((dom >= 0.35 && min_s <= 0.15 && ratio >= 4.5 && v.p50.abs() >= 2.0)
            || (dom >= 0.28 && min_s <= 0.05 && v.p50.abs() >= 1.2));
    if is_instrumental {
        let kind = if v.a_louder > v.b_louder { RelationKind::BInstrumentalOfA } else { RelationKind::AInstrumentalOfB };
        return Some(RelationMatch {
            kind,
            reason: format!(
                "Audio: one-sided vocal-band energy ({:.0}% vs {:.0}%, {:+.1} dB median)",
                dom * 100.0,
                min_s * 100.0,
                v.p50.abs()
            ),
        });
    }

    // Two-sided vocal difference over an aligned beat: `same_beat` when artists differ,
    // `alternate` when they share a primary artist.
    let two_sided = (v.a_louder >= 0.15 && v.b_louder >= 0.15) || (dom >= 0.30 && min_s > 0.12);
    if two_sided && (summary.matched_a >= 0.35 || summary.matched_b >= 0.35) {
        let kind = if share_primary_artist { RelationKind::Alternate } else { RelationKind::SameBeat };
        return Some(RelationMatch {
            kind,
            reason: format!(
                "Audio: shared beat with different vocals ({:.0}% / {:.0}% vocal-band diff)",
                v.a_louder * 100.0,
                v.b_louder * 100.0
            ),
        });
    }

    // Full-coverage different master (remaster, bass-boost, alternate mix) or substantial
    // partial/version overlap (clean, radio edit, extended).
    let ma = summary.matched_a;
    let mb = summary.matched_b;
    if summary.verdict == "different_master"
        || (summary.verdict == "same_master_partial" && (ma.min(mb) >= 0.45 || ma.max(mb) >= 0.70))
        || (summary.verdict == "different_version" && (ma.min(mb) >= 0.50 || ma.max(mb) >= 0.75))
    {
        return Some(RelationMatch {
            kind: RelationKind::Alternate,
            reason: format!("Audio: {}", summary.summary),
        });
    }

    None
}

