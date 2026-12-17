use crate::compare::{Report, compare};
use crate::print::{Print, print_samples};

const SR: f64 = 44_100.0;

/// Deterministic noise, so the tests need no rand dependency and never flake.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
    }
}

/// Stereo "music": a chord every half second (harmonics, a bass note an octave down), a noise
/// hit every quarter second, a little stereo spread.
fn music(seed: u64, seconds: f64) -> Vec<f32> {
    let mut rng = Lcg(seed);
    let n = (seconds * SR) as usize;
    let chord_len = (0.5 * SR) as usize;
    let hit_len = (0.25 * SR) as usize;
    let mut out = Vec::with_capacity(n * 2);
    let mut roots = Vec::new();
    for _ in 0..n / chord_len + 1 {
        let semis = ((rng.next() + 1.0) * 6.0).floor();
        roots.push(220.0 * 2f64.powf(semis / 12.0));
    }
    let mut hit_noise = 0.0;
    for i in 0..n {
        let t = i as f64 / SR;
        let root = roots[i / chord_len];
        let since_chord = (i % chord_len) as f64 / SR;
        let decay = (-since_chord * 3.0).exp();
        let mut mid = 0.0;
        for (interval, amp) in [(0.0, 1.0), (4.0, 0.7), (7.0, 0.6)] {
            let f = root * 2f64.powf(interval / 12.0);
            for h in 1..=4 {
                mid += amp / h as f64 * (2.0 * std::f64::consts::PI * f * h as f64 * t).sin();
            }
        }
        mid += 0.8 * (2.0 * std::f64::consts::PI * root / 2.0 * t).sin();
        mid *= 0.05 * decay;
        let since_hit = (i % hit_len) as f64 / SR;
        let noise = rng.next();
        hit_noise = 0.6 * hit_noise + 0.4 * noise;
        mid += 0.15 * noise * (-since_hit * 40.0).exp();
        let side = 0.02 * hit_noise * (-since_hit * 20.0).exp();
        out.push((mid + side) as f32);
        out.push((mid - side) as f32);
    }
    out
}

fn silence(seconds: f64) -> Vec<f32> {
    vec![0.0; (seconds * SR) as usize * 2]
}

fn slice(x: &[f32], from_s: f64, to_s: f64) -> Vec<f32> {
    let a = (from_s * SR) as usize * 2;
    let b = ((to_s * SR) as usize * 2).min(x.len());
    x[a..b].to_vec()
}

fn cat(parts: &[&[f32]]) -> Vec<f32> {
    parts.iter().flat_map(|p| p.iter().copied()).collect()
}

/// A low shelf (RBJ cookbook), the shape of a bass boost.
fn low_shelf(x: &[f32], gain_db: f64, f0: f64) -> Vec<f32> {
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * f0 / SR;
    let alpha = w0.sin() / 2.0 * 2f64.sqrt();
    let cos = w0.cos();
    let sa = 2.0 * a.sqrt() * alpha;
    let b0 = a * ((a + 1.0) - (a - 1.0) * cos + sa);
    let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos);
    let b2 = a * ((a + 1.0) - (a - 1.0) * cos - sa);
    let a0 = (a + 1.0) + (a - 1.0) * cos + sa;
    let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos);
    let a2 = (a + 1.0) + (a - 1.0) * cos - sa;
    let mut out = Vec::with_capacity(x.len());
    for ch in 0..2 {
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        for (i, &s) in x.iter().enumerate().skip(ch).step_by(2) {
            let s = s as f64;
            let y = (b0 * s + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2) / a0;
            (x2, x1, y2, y1) = (x1, s, y1, y);
            if ch == 0 {
                out.push(y as f32);
                out.push(0.0);
            } else {
                out[i] = y as f32;
            }
        }
    }
    out
}

/// Faster playback with the pitch following, like nightcore: plain resampling.
fn speed_up(x: &[f32], speed: f64) -> Vec<f32> {
    let frames = x.len() / 2;
    let out_frames = (frames as f64 / speed) as usize;
    let mut out = Vec::with_capacity(out_frames * 2);
    for i in 0..out_frames {
        let src = i as f64 * speed;
        let j = src.floor() as usize;
        let f = (src - j as f64) as f32;
        for ch in 0..2 {
            let a = x[j * 2 + ch];
            let b = x.get((j + 1) * 2 + ch).copied().unwrap_or(a);
            out.push(a * (1.0 - f) + b * f);
        }
    }
    out
}

fn run(a: &[f32], b: &[f32]) -> Report {
    let report = compare(&print_samples(a), &print_samples(b));
    eprintln!("{}", serde_json::to_string_pretty(&report).unwrap());
    report
}

fn only_segment(r: &Report) -> &crate::compare::Segment {
    assert_eq!(r.segments.len(), 1, "one segment: {:?}", r.segments);
    &r.segments[0]
}

fn verdict(s: &crate::compare::Segment) -> &str {
    s.precise.as_ref().expect("lined up unchanged").verdict
}

#[test]
fn a_print_survives_bytes() {
    let p = print_samples(&music(1, 6.0));
    assert_eq!(Print::from_bytes(&p.to_bytes()).unwrap(), p);
}

#[test]
fn the_same_audio_is_identical() {
    let a = music(1, 40.0);
    let r = run(&a, &a);
    let s = only_segment(&r);
    assert_eq!(verdict(s), "identical");
    assert_eq!(s.transform.kind, "none");
    assert!(s.a[0] < 0.5 && s.a[1] > 39.0, "{:?}", s.a);
    assert!(r.unmatched_a.is_empty() && r.unmatched_b.is_empty());
}

#[test]
fn silence_around_it_is_not_a_difference() {
    let a = music(1, 40.0);
    let b = cat(&[&silence(1.3), &a, &silence(9.0)]);
    let r = run(&a, &b);
    let s = only_segment(&r);
    assert_eq!(verdict(s), "identical");
    let p = s.precise.as_ref().unwrap();
    assert!((p.offset_s - 1.3).abs() < 0.02, "offset {}", p.offset_s);
    assert!((r.b.leading_silence_s - 1.3).abs() < 0.1, "{}", r.b.leading_silence_s);
    assert!((r.b.trailing_silence_s - 9.0).abs() < 0.1, "{}", r.b.trailing_silence_s);
    assert!(r.unmatched_b.is_empty(), "{:?}", r.unmatched_b);
}

#[test]
fn a_level_change_is_reported_apart() {
    let a = music(1, 40.0);
    let b: Vec<f32> = a.iter().map(|s| s * 0.5).collect();
    let r = run(&a, &b);
    assert_eq!(verdict(only_segment(&r)), "identical");
    assert!((r.level_b_vs_a_db.unwrap() + 6.0).abs() < 0.6, "{:?}", r.level_b_vs_a_db);
}

#[test]
fn a_bass_boost_differs_in_the_low_bands() {
    let a = music(1, 40.0);
    let b = low_shelf(&a, 8.0, 150.0);
    let r = run(&a, &b);
    let s = only_segment(&r);
    let p = s.precise.as_ref().unwrap();
    assert_eq!(p.verdict, "differs");
    assert!(p.eq.iter().any(|e| e.to_hz <= 400.0 && e.b_vs_a_db > 3.0), "{:?}", p.eq);
    assert!(p.eq.iter().all(|e| e.from_hz < 1000.0), "only low bands: {:?}", p.eq);
}

#[test]
fn an_inserted_section_splits_the_match() {
    let a = music(1, 40.0);
    let other = music(2, 6.0);
    let b = cat(&[&slice(&a, 0.0, 15.0), &other, &slice(&a, 15.0, 40.0)]);
    let r = run(&a, &b);
    assert_eq!(r.segments.len(), 2, "{:?}", r.segments);
    assert!(r.segments.iter().all(|s| verdict(s) == "identical"));
    assert!(r.unmatched_a.is_empty(), "{:?}", r.unmatched_a);
    assert_eq!(r.unmatched_b.len(), 1);
    let u = r.unmatched_b[0];
    assert!((u[0] - 15.0).abs() < 1.0 && (u[1] - 21.0).abs() < 1.0, "{u:?}");
}

#[test]
fn a_cut_section_shows_in_a() {
    let a = music(1, 40.0);
    let b = cat(&[&slice(&a, 0.0, 20.0), &slice(&a, 25.0, 40.0)]);
    let r = run(&a, &b);
    assert_eq!(r.segments.len(), 2, "{:?}", r.segments);
    assert_eq!(r.unmatched_a.len(), 1, "{:?}", r.unmatched_a);
    let u = r.unmatched_a[0];
    assert!((u[0] - 20.0).abs() < 1.0 && (u[1] - 25.0).abs() < 1.0, "{u:?}");
    assert!(r.unmatched_b.is_empty());
}

#[test]
fn a_snippet_is_placed() {
    let a = music(1, 40.0);
    let b = slice(&a, 12.0, 30.0);
    let r = run(&a, &b);
    let s = only_segment(&r);
    assert_eq!(verdict(s), "identical");
    let p = s.precise.as_ref().unwrap();
    assert!((p.offset_s + 12.0).abs() < 0.02, "offset {}", p.offset_s);
    assert!((s.a[0] - 12.0).abs() < 1.0 && (s.a[1] - 30.0).abs() < 1.0, "{:?}", s.a);
}

#[test]
fn something_added_is_a_differing_stretch() {
    let a = music(1, 40.0);
    let mut b = a.clone();
    let extra = music(3, 1.5);
    let at = (10.0 * SR) as usize * 2;
    for (k, s) in extra.iter().enumerate() {
        b[at + k] += s * 1.5;
    }
    let r = run(&a, &b);
    let s = only_segment(&r);
    let p = s.precise.as_ref().unwrap();
    assert_eq!(p.verdict, "differs");
    assert!(p.differs.iter().any(|d| d.a[0] < 10.5 && d.a[1] > 10.8), "{:?}", p.differs);
    assert!(p.differs_s < 3.0, "{}", p.differs_s);
}

#[test]
fn nightcore_is_named() {
    let a = music(1, 40.0);
    let b = speed_up(&a, 1.25);
    let r = run(&a, &b);
    let s = &r.segments[0];
    assert_eq!(s.transform.kind, "speed_and_pitch", "{:?}", r.segments);
    assert!((s.transform.speed - 1.25).abs() < 0.015, "{:?}", s.transform);
    assert!(s.precise.is_none());
}

#[test]
fn different_music_does_not_match() {
    let r = run(&music(1, 40.0), &music(4, 40.0));
    assert!(r.segments.is_empty(), "{:?}", r.segments);
    assert_eq!(crate::summarize(&r).verdict, "different");
}

#[test]
fn constellation_matches_padded_and_eq_and_rejects_unrelated() {
    use crate::constellation::{
        MAX_HASH_REPEATS, cap_repeats, deserialize_hashes, score_pair, serialize_hashes, thin_coarse,
    };

    let a = music(1, 40.0);
    let (_, ha) = crate::print_and_hash_samples(&a);
    assert!(!ha.is_empty(), "expected constellation hashes");

    // Round-trip .pdh binary serialization.
    let bytes = serialize_hashes(&ha);
    assert_eq!(deserialize_hashes(&bytes).unwrap(), ha);

    // Silence produces zero hashes (guards against the silence collision bug).
    let (_, h_silent) = crate::print_and_hash_samples(&silence(15.0));
    assert!(h_silent.is_empty(), "silent audio must produce no hashes");

    // Leading silence shifts offsets but preserves aligned delta score.
    let padded = cat(&[&silence(4.0), &a]);
    let (_, h_padded) = crate::print_and_hash_samples(&padded);
    let (score_pad, _) = score_pair(&cap_repeats(&thin_coarse(&ha), MAX_HASH_REPEATS), &thin_coarse(&h_padded));
    assert!(score_pad >= 3, "padded coarse score too low: {score_pad}");

    // Bass boost still matches strongly in constellation space.
    let boosted = low_shelf(&a, 6.0, 150.0);
    let (_, h_boost) = crate::print_and_hash_samples(&boosted);
    let (score_eq, _) = score_pair(&cap_repeats(&thin_coarse(&ha), MAX_HASH_REPEATS), &thin_coarse(&h_boost));
    assert!(score_eq >= 3, "bass-boosted coarse score too low: {score_eq}");

    // Partial match (second half replaced with another song) still matches.
    let half_replaced = cat(&[&slice(&a, 0.0, 22.0), &music(9, 18.0)]);
    let (_, h_part) = crate::print_and_hash_samples(&half_replaced);
    let (score_part, _) = score_pair(&cap_repeats(&thin_coarse(&ha), MAX_HASH_REPEATS), &thin_coarse(&h_part));
    assert!(score_part >= 3, "partial-match coarse score too low: {score_part}");

    // Unrelated song scores near zero.
    let (_, h_other) = crate::print_and_hash_samples(&music(4, 40.0));
    let (score_other, _) = score_pair(&cap_repeats(&thin_coarse(&ha), MAX_HASH_REPEATS), &thin_coarse(&h_other));
    assert!(score_other < score_pad && score_other <= 2, "unrelated score too high: {score_other}");
}

#[test]
fn summarize_distinguishes_verdicts() {
    let a = music(1, 40.0);

    // Identical with silence padding.
    let padded = cat(&[&a, &silence(5.0)]);
    assert_eq!(crate::summarize(&run(&a, &padded)).verdict, "identical");

    // Same master, partial (cut).
    let cut = slice(&a, 0.0, 25.0);
    assert_eq!(crate::summarize(&run(&a, &cut)).verdict, "same_master_partial");

    // Different master (full coverage, bass boost): not an identical duplicate, classifies as Alternate.
    let boosted = low_shelf(&a, 6.0, 150.0);
    let rep_dm = run(&a, &boosted);
    let dm = crate::summarize(&rep_dm);
    assert_eq!(dm.verdict, "different_master");
    assert!(!dm.is_duplicate_candidate());
    let rel = crate::classify_relation(&print_samples(&a), &print_samples(&boosted), &rep_dm, &dm, true);
    assert_eq!(rel.map(|r| r.kind), Some(crate::RelationKind::Alternate));

    // Different version (partial coverage + bass boost): not a duplicate candidate.
    let partial_boosted = cat(&[&slice(&boosted, 0.0, 22.0), &music(9, 18.0)]);
    let dv = crate::summarize(&run(&a, &partial_boosted));
    assert_eq!(dv.verdict, "different_version");
    assert!(!dv.is_duplicate_candidate());

    // Contains: a 65 s track inside a 150 s mix classifies as BContainsA.
    let track = music(2, 65.0);
    let mix = cat(&[&music(3, 45.0), &track, &music(4, 45.0)]);
    let p_track = print_samples(&track);
    let p_mix = print_samples(&mix);
    let rep_mix = crate::compare_unchanged(&p_track, &p_mix);
    let sum_mix = crate::summarize(&rep_mix);
    let rel_mix = crate::classify_relation(&p_track, &p_mix, &rep_mix, &sum_mix, false);
    assert_eq!(rel_mix.map(|r| r.kind), Some(crate::RelationKind::BContainsA));

    // Transformed (nightcore).
    let nc = speed_up(&a, 1.25);
    assert_eq!(crate::summarize(&run(&a, &nc)).verdict, "transformed");
}

#[test]
fn compare_unchanged_matches_identity_and_skips_transforms() {
    let a = music(1, 40.0);
    let pa = print_samples(&a);

    let padded = print_samples(&cat(&[&silence(3.0), &a]));
    let s_full = crate::summarize(&compare(&pa, &padded));
    let s_unch = crate::summarize(&crate::compare_unchanged(&pa, &padded));
    assert_eq!(s_full, s_unch);
    assert_eq!(s_unch.verdict, "identical");

    let nc = print_samples(&speed_up(&a, 1.25));
    assert_eq!(crate::summarize(&crate::compare_unchanged(&pa, &nc)).verdict, "different");
}

