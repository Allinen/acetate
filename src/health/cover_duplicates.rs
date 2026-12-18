//! Whole-library duplicate cover sweep for Settings → Health.
//!
//! Computes perceptual hashes and quality telemetry (`acetate-imageprint`) for any live
//! cover blobs not yet printed, then compares all live cover blobs pairwise to flag
//! visually duplicate covers and cropped variants for review.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use acetate_imageprint::{FastKey, ImageMatch, ImagePrint, analyze_bytes, compare};

use crate::db;

use super::{Context, Finding};

fn sweep_workers() -> usize {
    std::thread::available_parallelism().map(|p| p.get()).unwrap_or(2).clamp(2, 8)
}

pub(super) async fn check_with_summary(ctx: &Context) -> anyhow::Result<(Vec<Finding>, Option<String>)> {
    let mut findings = Vec::new();
    let mut err_count = 0usize;

    // 1. Print any live cover blobs missing from `cover_prints`.
    let unprinted = {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        let list = db::cover_duplicates::unprinted_live_blobs(&mut tx).await?;
        system.end(&mut tx).await?;
        list
    };

    if !unprinted.is_empty() {
        ctx.progress.step("analyzing cover images", unprinted.len() as u64);
        let workers = sweep_workers();

        // Process and persist in chunks of 500 so progress is saved incrementally and memory stays bounded.
        for chunk in unprinted.chunks(500) {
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
        if err_count > 0 {
            findings.push(Finding::note(format!("Skipped {err_count} unreadable cover image(s).")));
        }
    }

    // 2. Pairwise comparison of all live cover prints.
    ctx.progress.step("loading cover prints", 1);
    let (prints, existing) = {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        let p = db::cover_duplicates::load_live_prints(&mut tx).await?;
        let e = db::cover_duplicates::existing_pairs(&mut tx).await?;
        system.end(&mut tx).await?;
        (p, e)
    };
    ctx.progress.set_done(1);

    let n = prints.len();
    if n < 2 {
        let summary = if err_count > 0 {
            Some(format!("no new pairs ({err_count} unreadable)"))
        } else {
            None
        };
        return Ok((findings, summary));
    }

    ctx.progress.step("comparing cover prints", n as u64);
    let workers = sweep_workers();
    let progress = ctx.progress.clone();
    let fast_keys: Arc<Vec<FastKey>> = Arc::new(prints.iter().map(|(_, p)| FastKey::from_print(p)).collect());
    let prints_arc = Arc::new(prints);
    let existing_arc = Arc::new(existing);

    let matches: Vec<(String, String, ImageMatch)> = tokio::task::spawn_blocking(move || {
        let next_idx = AtomicUsize::new(0);
        let parts: Vec<Vec<(String, String, ImageMatch)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let next_idx = &next_idx;
                let keys = &fast_keys;
                let prints = &prints_arc;
                let existing = &existing_arc;
                let progress = &progress;
                handles.push(scope.spawn(move || {
                    let mut out = Vec::new();
                    loop {
                        let start = next_idx.fetch_add(64, Relaxed);
                        if start >= n {
                            break;
                        }
                        let end = (start + 64).min(n);
                        for i in start..end {
                            let ka = keys[i];
                            for j in (i + 1)..n {
                                if ka.is_candidate(keys[j]) {
                                    let (sha_a, pa) = &prints[i];
                                    let (sha_b, pb) = &prints[j];
                                    if let Some(m) = compare(pa, pb)
                                        && !existing.contains(&(sha_a.clone(), sha_b.clone()))
                                    {
                                        out.push((sha_a.clone(), sha_b.clone(), m));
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
        parts.into_iter().flatten().collect()
    })
    .await?;

    let mut inserted = 0usize;
    if !matches.is_empty() {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        for (sha_a, sha_b, m) in &matches {
            if db::cover_duplicates::record_duplicate(&mut tx, sha_a, sha_b, m).await? {
                inserted += 1;
            }
        }
        system.end(&mut tx).await?;
        tx.commit().await?;
    }

    if inserted > 0 {
        findings.push(Finding::note(format!(
            "Found {inserted} new duplicate cover pair(s) for review."
        )));
    }

    let summary = match (inserted, err_count) {
        (0, 0) => None,
        (0, e) => Some(format!("no new pairs ({e} unreadable)")),
        (1, 0) => Some("1 new pair".to_string()),
        (n, 0) => Some(format!("{n} new pairs")),
        (1, e) => Some(format!("1 new pair ({e} unreadable)")),
        (n, e) => Some(format!("{n} new pairs ({e} unreadable)")),
    };

    Ok((findings, summary))
}
