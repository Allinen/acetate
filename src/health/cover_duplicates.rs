//! Same-owner duplicate cover sweep for Settings → Health.
//!
//! Finds distinct cover blob pairs that share a track or an album (typically created
//! when tracks are merged), computes quality telemetry (`acetate-imageprint`) only for
//! blobs participating in those pairs, and compares each pair directly at 128×128 using
//! SSIM + 2nd-percentile block SSIM + RGB MAE rather than library-wide hash screening.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use acetate_imageprint::{ImageMatch, ImagePrint, analyze_bytes, compare_images, decode_bytes};

use crate::db;

use super::{Context, Finding};

fn sweep_workers() -> usize {
    std::thread::available_parallelism().map(|p| p.get()).unwrap_or(2).clamp(2, 8)
}

pub(super) async fn check_with_summary(ctx: &Context) -> anyhow::Result<(Vec<Finding>, Option<String>)> {
    let mut findings = Vec::new();
    let mut err_count = 0usize;

    // 1. Load candidate pairs sharing the same track or album, minus pairs already recorded,
    //    plus existing open pairs that are missing persisted 128×128 pixel metrics.
    ctx.progress.step("finding shared-owner covers", 1);
    let (candidate_pairs, unprinted_set) = {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        let shared = db::cover_duplicates::same_owner_pairs(&mut tx).await?;
        let existing = db::cover_duplicates::existing_pairs(&mut tx).await?;
        let missing_metrics = db::cover_duplicates::open_pairs_missing_metrics(&mut tx).await?;
        let unprinted = db::cover_duplicates::unprinted_live_blobs(&mut tx).await?;
        system.end(&mut tx).await?;

        let mut candidates: Vec<(String, String)> = shared.into_iter().filter(|p| !existing.contains(p)).collect();
        let mut seen: BTreeSet<(String, String)> = candidates.iter().cloned().collect();
        for pair in missing_metrics {
            if seen.insert(pair.clone()) {
                candidates.push(pair);
            }
        }
        let needed: BTreeSet<String> = candidates
            .iter()
            .flat_map(|(a, b)| [a.clone(), b.clone()])
            .collect();
        let unprinted_needed: Vec<(String, Option<String>)> =
            unprinted.into_iter().filter(|(sha, _)| needed.contains(sha)).collect();
        (candidates, unprinted_needed)
    };
    ctx.progress.set_done(1);

    if candidate_pairs.is_empty() {
        return Ok((findings, None));
    }

    // 2. Print any candidate blobs missing from `cover_prints` (only those in shared-owner pairs).
    if !unprinted_set.is_empty() {
        ctx.progress.step("analyzing cover images", unprinted_set.len() as u64);
        let workers = sweep_workers();

        for chunk in unprinted_set.chunks(250) {
            let mut resolved = Vec::with_capacity(chunk.len());
            for (sha, _volume) in chunk {
                let path = ctx.store.path_for(sha).await;
                resolved.push((sha.clone(), path));
            }
            let progress = ctx.progress.clone();
            let items = Arc::new(resolved);

            let computed: Vec<(String, Result<ImagePrint, String>)> = tokio::task::spawn_blocking(move || {
                let next_idx = AtomicUsize::new(0);
                let parts: Vec<Vec<(String, Result<ImagePrint, String>)>> = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for _ in 0..workers {
                        let next_idx = &next_idx;
                        let items = &items;
                        let progress = &progress;
                        handles.push(scope.spawn(move || {
                            let mut out = Vec::new();
                            loop {
                                let i = next_idx.fetch_add(1, Relaxed);
                                if i >= items.len() {
                                    break;
                                }
                                let (sha, path) = &items[i];
                                let res = std::fs::read(path)
                                    .map_err(|e| format!("read failed: {e}"))
                                    .and_then(|bytes| analyze_bytes(&bytes).map_err(|e| format!("{e:#}")));
                                out.push((sha.clone(), res));
                                progress.inc();
                            }
                            out
                        }));
                    }
                    handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
                });
                parts.into_iter().flatten().collect()
            })
            .await?;

            let mut tx = db::begin(&ctx.pool, None).await?;
            let system = db::as_system(&mut tx).await?;
            for (sha, res) in computed {
                match res {
                    Ok(print) => {
                        db::cover_duplicates::upsert_print(&mut tx, &sha, &print).await?;
                    }
                    Err(err) => {
                        tracing::warn!("cover print skipped for {sha}: {err}");
                        err_count += 1;
                    }
                }
            }
            system.end(&mut tx).await?;
            tx.commit().await?;
        }
    }

    // 3. Compare each same-owner pair directly at 128×128 (SSIM + p02 block SSIM + MAE).
    let unique_shas: BTreeSet<String> = candidate_pairs
        .iter()
        .flat_map(|(a, b)| [a.clone(), b.clone()])
        .collect();
    let mut sha_paths = std::collections::HashMap::with_capacity(unique_shas.len());
    for sha in unique_shas {
        let path = ctx.store.path_for(&sha).await;
        sha_paths.insert(sha, path);
    }

    ctx.progress.step("comparing same-owner covers", candidate_pairs.len() as u64);
    let workers = sweep_workers();
    let progress = ctx.progress.clone();
    let pairs_arc = Arc::new(candidate_pairs);
    let paths_arc = Arc::new(sha_paths);

    type MatchedPair = (String, String, ImageMatch);
    let (matches, cmp_errs): (Vec<MatchedPair>, usize) = tokio::task::spawn_blocking(move || {
        let next_idx = AtomicUsize::new(0);
        let parts: Vec<(Vec<MatchedPair>, usize)> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let next_idx = &next_idx;
                let pairs = &pairs_arc;
                let paths = &paths_arc;
                let progress = &progress;
                handles.push(scope.spawn(move || {
                    let mut out = Vec::new();
                    let mut errs = 0usize;
                    loop {
                        let i = next_idx.fetch_add(1, Relaxed);
                        if i >= pairs.len() {
                            break;
                        }
                        let (sha_a, sha_b) = &pairs[i];
                        let res = (|| -> anyhow::Result<Option<ImageMatch>> {
                            let bytes_a = std::fs::read(&paths[sha_a])?;
                            let bytes_b = std::fs::read(&paths[sha_b])?;
                            let img_a = decode_bytes(&bytes_a)?;
                            let img_b = decode_bytes(&bytes_b)?;
                            Ok(compare_images(&img_a, &img_b))
                        })();
                        match res {
                            Ok(Some(m)) => out.push((sha_a.clone(), sha_b.clone(), m)),
                            Ok(None) => {}
                            Err(err) => {
                                tracing::warn!("cover comparison skipped for ({sha_a}, {sha_b}): {err:#}");
                                errs += 1;
                            }
                        }
                        progress.inc();
                    }
                    (out, errs)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        let mut all_matches = Vec::new();
        let mut total_errs = 0usize;
        for (m, e) in parts {
            all_matches.extend(m);
            total_errs += e;
        }
        (all_matches, total_errs)
    })
    .await?;
    err_count += cmp_errs;

    if err_count > 0 {
        findings.push(Finding::note(format!("Skipped {err_count} unreadable cover image(s) or pair(s).")));
    }

    let mut inserted = 0usize;
    let mut backfilled = 0usize;
    if !matches.is_empty() {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        for (sha_a, sha_b, m) in &matches {
            if db::cover_duplicates::record_duplicate(&mut tx, sha_a, sha_b, m).await? {
                inserted += 1;
            } else if db::cover_duplicates::update_pixel_metrics(&mut tx, sha_a, sha_b, m).await? {
                backfilled += 1;
            }
        }
        system.end(&mut tx).await?;
        tx.commit().await?;
    }

    if inserted > 0 {
        findings.push(Finding::note(format!(
            "Found {inserted} new duplicate cover pair(s) on tracks/albums for review."
        )));
    }

    let summary = match (inserted, backfilled, err_count) {
        (0, 0, 0) => None,
        (0, 0, e) => Some(format!("no new pairs ({e} unreadable)")),
        (0, b, 0) => Some(format!("backfilled {b} pair(s)")),
        (0, b, e) => Some(format!("backfilled {b} pair(s) ({e} unreadable)")),
        (1, 0, 0) => Some("1 new pair".to_string()),
        (n, 0, 0) => Some(format!("{n} new pairs")),
        (n, b, 0) => Some(format!("{n} new pairs, backfilled {b}")),
        (1, 0, e) => Some(format!("1 new pair ({e} unreadable)")),
        (n, 0, e) => Some(format!("{n} new pairs ({e} unreadable)")),
        (n, b, e) => Some(format!("{n} new pairs, backfilled {b} ({e} unreadable)")),
    };

    Ok((findings, summary))
}
