//! Full-library audio duplicate & relation sweep and open-flag annotation for Settings → Health.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use acetate_audioprint::constellation::{self, MAX_HASH_REPEATS};
use acetate_audioprint::{AudioSummary, Print, RelationMatch};
use uuid::Uuid;

use crate::db;
use crate::db::prints::{PDH_MIN_SCORE, PREPASS_MAX_CANDIDATES, PREPASS_MIN_RATIO, PREPASS_MIN_SCORE};

use super::{Context, Finding};

fn sweep_workers() -> usize {
    std::thread::available_parallelism().map(|p| p.get()).unwrap_or(2).clamp(2, 4)
}

fn canonical_pair(a: Uuid, b: Uuid) -> (Uuid, Uuid) {
    if a < b { (a, b) } else { (b, a) }
}

fn tracks_share_primary_artist(
    artists: &HashMap<Uuid, HashSet<Uuid>>,
    tracks_a: &[Uuid],
    tracks_b: &[Uuid],
) -> bool {
    for ta in tracks_a {
        let Some(aa) = artists.get(ta) else { continue };
        for tb in tracks_b {
            if let Some(ab) = artists.get(tb)
                && aa.iter().any(|id| ab.contains(id))
            {
                return true;
            }
        }
    }
    false
}

enum PairMatch {
    Duplicate(u32, u32, AudioSummary),
    Relation(u32, u32, RelationMatch),
}

pub(super) async fn check(ctx: &Context) -> anyhow::Result<Vec<Finding>> {
    let mut findings = Vec::new();

    // 1. Report print coverage so the admin knows if background printing is still catching up.
    let stats = {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        let s = db::prints::stats(&mut tx).await?;
        system.end(&mut tx).await?;
        s
    };
    if stats.printed < stats.total {
        findings.push(Finding::note(format!(
            "{} of {} audio files have prints so far (the rest are printed in the background).",
            stats.printed, stats.total
        )));
    }

    // 2. Annotate existing open `possible_duplicate` flags that don't yet have `related.audio`.
    let open_flags: Vec<(Uuid, String, serde_json::Value)> = {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        let rows = sqlx::query_as(
            r#"
            SELECT rf.id, f.sha256, rf.related
            FROM review_flags rf
            JOIN tracks t ON t.id = rf.track_id
            JOIN files f ON f.id = t.file_id
            WHERE rf.kind = 'possible_duplicate'
              AND rf.resolved_at IS NULL
              AND t.merged_into IS NULL
              AND f.purged_at IS NULL
            ORDER BY rf.id
            "#,
        )
        .fetch_all(&mut *tx)
        .await?;
        system.end(&mut tx).await?;
        rows
    };

    ctx.progress.step("annotating open duplicate flags", open_flags.len() as u64);
    let mut annotated = 0usize;
    for (idx, (flag_id, sha256, related)) in open_flags.into_iter().enumerate() {
        let targets = {
            let mut tx = db::begin(&ctx.pool, None).await?;
            let system = db::as_system(&mut tx).await?;
            let rows = db::review::load_unannotated_duplicate_targets(&mut tx, &related).await?;
            system.end(&mut tx).await?;
            rows
        };
        // Run disk reads and `compare()` outside any DB transaction.
        if let Some(new_related) = db::review::compute_duplicate_flag_annotations(&ctx.store, &sha256, &related, targets).await? {
            let mut tx = db::begin(&ctx.pool, None).await?;
            let system = db::as_system(&mut tx).await?;
            db::review::save_duplicate_flag_related(&mut tx, flag_id, &new_related).await?;
            system.end(&mut tx).await?;
            tx.commit().await?;
            annotated += 1;
        }
        ctx.progress.set_done((idx + 1) as u64);
    }
    if annotated > 0 {
        findings.push(Finding::note(format!("Added audio verdicts to {annotated} open duplicate flag(s).")));
    }

    // 3. Single-pass sweep across all printed active tracks for both identical duplicates
    //    (`possible_duplicate`) and non-identical audio relations (`proposal`).
    ctx.progress.step("loading audio hash index", 1);
    let (shas, tracks_by_idx, flagged_pairs, relation_pairs, primary_artists, by_idx, postings) = {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        let rows = db::prints::printed_active_prints(&mut tx).await?;
        let mut pid_to_idx: HashMap<i64, u32> = HashMap::new();
        let mut shas: Vec<String> = Vec::new();
        let mut tracks_by_idx: Vec<Vec<Uuid>> = Vec::new();
        for (track_id, print_id, sha256) in rows {
            let idx = *pid_to_idx.entry(print_id).or_insert_with(|| {
                let next = shas.len() as u32;
                shas.push(sha256);
                tracks_by_idx.push(Vec::new());
                next
            });
            tracks_by_idx[idx as usize].push(track_id);
        }
        let flagged_pairs = db::review::existing_duplicate_pairs(&mut tx).await?;
        let relation_pairs = db::review::existing_relation_pairs(&mut tx).await?;
        let primary_artists = db::review::all_primary_artists(&mut tx).await?;
        let (by_idx, postings) = db::prints::load_coarse_index(&mut tx, &pid_to_idx, shas.len()).await?;
        system.end(&mut tx).await?;
        (shas, tracks_by_idx, flagged_pairs, relation_pairs, primary_artists, by_idx, postings)
    };
    ctx.progress.set_done(1);

    let n = shas.len();
    if n < 2 {
        return Ok(findings);
    }

    let workers = sweep_workers();

    // Phase A: parallel in-memory Stage 1 coarse constellation prepass.
    ctx.progress.step("matching coarse audio hashes", n as u64);
    let progress_a = ctx.progress.clone();
    let tracks_ref = Arc::new(tracks_by_idx);
    let flagged_ref = Arc::new(flagged_pairs);
    let relation_ref = Arc::new(relation_pairs);
    let artists_ref = Arc::new(primary_artists);

    let tracks_for_a = tracks_ref.clone();
    let flagged_for_a = flagged_ref.clone();
    let relation_for_a = relation_ref.clone();

    let candidate_pairs: Vec<(u32, u32)> = tokio::task::spawn_blocking(move || {
        let next_idx = AtomicUsize::new(0);
        let worker_results: Vec<Vec<(u32, u32)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let next_idx = &next_idx;
                let by_idx = &by_idx;
                let postings = &postings;
                let tracks = &tracks_for_a;
                let flagged = &flagged_for_a;
                let rels = &relation_for_a;
                let progress = &progress_a;
                handles.push(scope.spawn(move || {
                    let mut out: Vec<(u32, u32)> = Vec::new();
                    let mut counts: HashMap<(u32, i32), usize> = HashMap::new();
                    let mut best_per_idx: HashMap<u32, usize> = HashMap::new();
                    let mut ranked: Vec<(u32, usize)> = Vec::new();
                    loop {
                        let start = next_idx.fetch_add(64, Relaxed);
                        if start >= n {
                            break;
                        }
                        let end = (start + 64).min(n);
                        for idx_a in start..end {
                            let hashes = &by_idx[idx_a];
                            if !hashes.is_empty() {
                                let capped = constellation::cap_repeats(hashes, MAX_HASH_REPEATS);
                                counts.clear();
                                for &(h, q_offset) in &capped {
                                    if let Some(list) = postings.get(&h) {
                                        for &(idx_b, t_offset) in list {
                                            if idx_b as usize != idx_a {
                                                *counts.entry((idx_b, t_offset - q_offset)).or_insert(0) += 1;
                                            }
                                        }
                                    }
                                }
                                best_per_idx.clear();
                                for (&(idx_b, _), &cnt) in &counts {
                                    let entry = best_per_idx.entry(idx_b).or_insert(0);
                                    if cnt > *entry {
                                        *entry = cnt;
                                    }
                                }
                                ranked.clear();
                                for (&idx_b, &score) in &best_per_idx {
                                    if score >= PREPASS_MIN_SCORE {
                                        ranked.push((idx_b, score));
                                    }
                                }
                                ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                                if let Some(&(_, top)) = ranked.first() {
                                    let cutoff = ((top as f64) * PREPASS_MIN_RATIO).ceil() as usize;
                                    let min_keep = cutoff.max(PREPASS_MIN_SCORE);
                                    ranked.retain(|&(_, score)| score >= min_keep);
                                }
                                ranked.truncate(PREPASS_MAX_CANDIDATES);

                                let a_u32 = idx_a as u32;
                                for &(idx_b, _) in &ranked {
                                    let needs_check = tracks[idx_a].iter().any(|&ta| {
                                        tracks[idx_b as usize].iter().any(|&tb| {
                                            if ta == tb {
                                                return false;
                                            }
                                            let key = canonical_pair(ta, tb);
                                            !flagged.contains(&key) || !rels.contains(&key)
                                        })
                                    });
                                    if needs_check {
                                        out.push(if a_u32 < idx_b { (a_u32, idx_b) } else { (idx_b, a_u32) });
                                    }
                                }
                            }
                            progress.inc();
                        }
                    }
                    out
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        let total: usize = worker_results.iter().map(Vec::len).sum();
        let mut all = Vec::with_capacity(total);
        for mut part in worker_results {
            all.append(&mut part);
        }
        all.sort_unstable();
        all.dedup();
        all
    })
    .await?;

    // Group deduplicated candidate pairs by `idx_a` so each `idx_a`'s .pdh (and lazily APRT) is read once.
    let total_pairs = candidate_pairs.len();
    let mut groups: Vec<(u32, Vec<u32>)> = Vec::new();
    for (a, b) in candidate_pairs {
        if let Some(last) = groups.last_mut()
            && last.0 == a
        {
            last.1.push(b);
        } else {
            groups.push((a, vec![b]));
        }
    }

    // Phase B: parallel Stage 2 (.pdh) + Stage 3 (identity-only APRT + relation classification).
    ctx.progress.step("verifying audio duplicates and relations", total_pairs as u64);
    let shas = Arc::new(shas);
    let groups = Arc::new(groups);
    let cursor = Arc::new(AtomicUsize::new(0));
    let mut join_set = tokio::task::JoinSet::new();

    for _ in 0..workers {
        let store = ctx.store.clone();
        let progress = ctx.progress.clone();
        let shas = shas.clone();
        let groups = groups.clone();
        let tracks = tracks_ref.clone();
        let artists = artists_ref.clone();
        let cursor = cursor.clone();
        join_set.spawn(async move {
            let mut verified: Vec<PairMatch> = Vec::new();
            loop {
                let g_idx = cursor.fetch_add(1, Relaxed);
                if g_idx >= groups.len() {
                    break;
                }
                let (idx_a, ref candidates_b) = groups[g_idx];
                let sha_a = &shas[idx_a as usize];

                let capped_pdh_a = store
                    .read_pdh(sha_a)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|b| constellation::deserialize_hashes(&b).ok())
                    .map(|h| constellation::cap_repeats(&h, MAX_HASH_REPEATS));

                let mut print_a: Option<Option<Print>> = None;

                for &idx_b in candidates_b {
                    let sha_b = &shas[idx_b as usize];

                    // Stage 2: .pdh full constellation check (falls back to Stage 3 if missing).
                    if let Some(ref qa) = capped_pdh_a
                        && let Ok(Some(pdh_b_bytes)) = store.read_pdh(sha_b).await
                        && let Ok(pdh_b) = constellation::deserialize_hashes(&pdh_b_bytes)
                    {
                        let (score, _) = constellation::score_pair(qa, &pdh_b);
                        if score < PDH_MIN_SCORE {
                            progress.inc();
                            continue;
                        }
                    }

                    // Stage 3: identity-only APRT verification + relation classification.
                    if print_a.is_none() {
                        let loaded = store
                            .read_print(sha_a)
                            .await
                            .ok()
                            .flatten()
                            .and_then(|b| Print::from_bytes(&b).ok());
                        print_a = Some(loaded);
                    }
                    let Some(Some(ref pa)) = print_a else {
                        progress.inc();
                        continue;
                    };
                    let Some(pb) = store
                        .read_print(sha_b)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|b| Print::from_bytes(&b).ok())
                    else {
                        progress.inc();
                        continue;
                    };
                    let pa_clone = pa.clone();
                    let share_artist = tracks_share_primary_artist(
                        &artists,
                        &tracks[idx_a as usize],
                        &tracks[idx_b as usize],
                    );
                    if let Ok(outcome) = tokio::task::spawn_blocking(move || {
                        let report = acetate_audioprint::compare_unchanged(&pa_clone, &pb);
                        let summary = acetate_audioprint::summarize(&report);
                        if summary.is_duplicate_candidate() {
                            Some(PairMatch::Duplicate(idx_a, idx_b, summary))
                        } else {
                            acetate_audioprint::classify_relation(&pa_clone, &pb, &report, &summary, share_artist)
                                .map(|rel| PairMatch::Relation(idx_a, idx_b, rel))
                        }
                    })
                    .await
                        && let Some(m) = outcome
                    {
                        verified.push(m);
                    }
                    progress.inc();
                }
            }
            verified
        });
    }

    let mut verified_all: Vec<PairMatch> = Vec::new();
    while let Some(res) = join_set.join_next().await {
        verified_all.extend(res?);
    }

    // Phase C: insert duplicate flags and relation proposals.
    let mut dups_by_track: HashMap<Uuid, (Vec<Uuid>, serde_json::Map<String, serde_json::Value>)> = HashMap::new();
    let mut rel_proposals: Vec<(Uuid, Uuid, RelationMatch)> = Vec::new();

    for m in verified_all {
        match m {
            PairMatch::Duplicate(idx_a, idx_b, summary) => {
                let summary_val = serde_json::to_value(&summary)?;
                for &ta in &tracks_ref[idx_a as usize] {
                    for &tb in &tracks_ref[idx_b as usize] {
                        if ta == tb || flagged_ref.contains(&canonical_pair(ta, tb)) {
                            continue;
                        }
                        let entry = dups_by_track.entry(ta).or_default();
                        if !entry.0.contains(&tb) {
                            entry.0.push(tb);
                            entry.1.insert(tb.to_string(), summary_val.clone());
                        }
                    }
                }
            }
            PairMatch::Relation(idx_a, idx_b, rel) => {
                for &ta in &tracks_ref[idx_a as usize] {
                    for &tb in &tracks_ref[idx_b as usize] {
                        if ta == tb || relation_ref.contains(&canonical_pair(ta, tb)) {
                            continue;
                        }
                        rel_proposals.push((ta, tb, rel.clone()));
                    }
                }
            }
        }
    }

    let mut flagged = 0usize;
    for (track_id, (matched, audio_map)) in dups_by_track {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        if db::review::insert_audio_duplicate_flag(&mut tx, track_id, matched, audio_map).await? {
            system.end(&mut tx).await?;
            tx.commit().await?;
            flagged += 1;
            findings.push(Finding::note(format!("Flagged track {track_id} as a possible audio duplicate.")));
        } else {
            system.end(&mut tx).await?;
        }
    }

    let mut proposed = 0usize;
    for (ta, tb, rel) in rel_proposals {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        match db::review::propose_audio_relation(&mut tx, ta, tb, &rel).await {
            Ok(true) => {
                system.end(&mut tx).await?;
                tx.commit().await?;
                proposed += 1;
            }
            Ok(false) => {
                system.end(&mut tx).await?;
            }
            Err(err) => {
                tracing::warn!("skipping audio relation proposal ({ta} <-> {tb}): {err:#}");
                system.end(&mut tx).await?;
            }
        }
    }

    if flagged > 0 {
        findings.push(Finding::note(format!("Raised {flagged} new possible duplicate flag(s) (see Review).")));
    }
    if proposed > 0 {
        findings.push(Finding::note(format!("Raised {proposed} new audio relation proposal(s) (see Review).")));
    }
    Ok(findings)
}
