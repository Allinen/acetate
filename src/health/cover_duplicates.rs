//! Same-owner duplicate cover sweep for Settings → Health.
//!
//! Finds distinct cover blob pairs that share a track or an album (typically created
//! when tracks are merged), computes quality telemetry (`acetate-imageprint`) only for
//! blobs participating in those pairs, and compares each pair directly at 128×128 using
//! SSIM + 2nd-percentile block SSIM + RGB MAE rather than library-wide hash screening.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use acetate_imageprint::{ImageMatch, ImagePrint, PreparedImage, analyze_bytes, compare_prepared};

use crate::db;

use super::{Context, Finding, Progress};

/// Cap on pre-downsampled 128×128 cover frames held in RAM per comparison batch (~24 MiB).
const COMPARE_BATCH_MAX_IMAGES: usize = 512;

type MatchedPair = (String, String, ImageMatch);

struct ComponentBatch {
    /// Indices into the sweep's unique SHA/path tables.
    nodes: Vec<usize>,
    /// Pairs as `(local_a, local_b)` indexing into `nodes`.
    pairs: Vec<(usize, usize)>,
}

fn uf_find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

/// Groups same-owner pairs by connected component and packs components into batches of up to
/// `max_nodes_per_batch` unique covers (a single larger component stays together in its own
/// batch). Every cover participates in at most one batch, so each blob is read and decoded
/// at most once across the entire sweep while keeping memory bounded.
fn batch_connected_components(
    node_count: usize,
    pairs: &[(usize, usize)],
    max_nodes_per_batch: usize,
) -> Vec<ComponentBatch> {
    if node_count == 0 || pairs.is_empty() {
        return Vec::new();
    }
    let max_nodes = max_nodes_per_batch.max(1);
    let mut parent: Vec<usize> = (0..node_count).collect();
    for &(a, b) in pairs {
        let ra = uf_find(&mut parent, a);
        let rb = uf_find(&mut parent, b);
        if ra != rb {
            parent[rb] = ra;
        }
    }

    let mut comp_nodes: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for node in 0..node_count {
        let root = uf_find(&mut parent, node);
        comp_nodes.entry(root).or_default().push(node);
    }
    let mut comp_pairs: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
    for &(a, b) in pairs {
        let root = uf_find(&mut parent, a);
        comp_pairs.entry(root).or_default().push((a, b));
    }

    let mut batches = Vec::new();
    let mut cur_nodes: Vec<usize> = Vec::new();
    let mut cur_pairs: Vec<(usize, usize)> = Vec::new();
    let mut global_to_local: HashMap<usize, usize> = HashMap::new();

    for (root, group_pairs) in comp_pairs {
        let Some(nodes) = comp_nodes.remove(&root) else {
            continue;
        };
        if !cur_nodes.is_empty() && cur_nodes.len() + nodes.len() > max_nodes {
            batches.push(ComponentBatch {
                nodes: std::mem::take(&mut cur_nodes),
                pairs: std::mem::take(&mut cur_pairs),
            });
            global_to_local.clear();
        }
        for node in nodes {
            let local_idx = cur_nodes.len();
            cur_nodes.push(node);
            global_to_local.insert(node, local_idx);
        }
        for (a, b) in group_pairs {
            cur_pairs.push((global_to_local[&a], global_to_local[&b]));
        }
    }
    if !cur_pairs.is_empty() {
        batches.push(ComponentBatch {
            nodes: cur_nodes,
            pairs: cur_pairs,
        });
    }
    batches
}

fn compare_pairs_with_loader<F>(
    shas: &[String],
    paths: &[Option<PathBuf>],
    pairs: &[(usize, usize)],
    workers: usize,
    max_batch_images: usize,
    progress: &Progress,
    load_prepared: F,
) -> (Vec<MatchedPair>, usize)
where
    F: Fn(&Path) -> Result<PreparedImage, String> + Sync,
{
    let batches = batch_connected_components(shas.len(), pairs, max_batch_images);
    let worker_count = workers.max(1);
    let mut all_matches = Vec::new();
    let mut total_errs = 0usize;

    for batch in batches {
        let next_node = AtomicUsize::new(0);
        let decode_workers = worker_count.min(batch.nodes.len()).max(1);
        let decoded_parts: Vec<Vec<(usize, Result<PreparedImage, String>)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(decode_workers);
            for _ in 0..decode_workers {
                let next_node = &next_node;
                let nodes = &batch.nodes;
                let load_prepared = &load_prepared;
                handles.push(scope.spawn(move || {
                    let mut out = Vec::new();
                    loop {
                        let local_idx = next_node.fetch_add(1, Relaxed);
                        if local_idx >= nodes.len() {
                            break;
                        }
                        let global_idx = nodes[local_idx];
                        let res = match &paths[global_idx] {
                            Some(path) => load_prepared(path),
                            None => Err("blob missing on disk".to_string()),
                        };
                        out.push((local_idx, res));
                    }
                    out
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });

        let mut prepared: Vec<Option<Result<PreparedImage, String>>> =
            (0..batch.nodes.len()).map(|_| None).collect();
        for part in decoded_parts {
            for (local_idx, res) in part {
                prepared[local_idx] = Some(res);
            }
        }

        let next_pair = AtomicUsize::new(0);
        let cmp_workers = worker_count.min(batch.pairs.len()).max(1);
        let parts: Vec<(Vec<MatchedPair>, usize)> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(cmp_workers);
            for _ in 0..cmp_workers {
                let next_pair = &next_pair;
                let batch_pairs = &batch.pairs;
                let nodes = &batch.nodes;
                let prepared = &prepared;
                handles.push(scope.spawn(move || {
                    let mut out = Vec::new();
                    let mut errs = 0usize;
                    loop {
                        let i = next_pair.fetch_add(1, Relaxed);
                        if i >= batch_pairs.len() {
                            break;
                        }
                        let (local_a, local_b) = batch_pairs[i];
                        let sha_a = &shas[nodes[local_a]];
                        let sha_b = &shas[nodes[local_b]];
                        match (&prepared[local_a], &prepared[local_b]) {
                            (Some(Ok(img_a)), Some(Ok(img_b))) => {
                                if let Some(m) = compare_prepared(img_a, img_b) {
                                    out.push((sha_a.clone(), sha_b.clone(), m));
                                }
                            }
                            (Some(Err(err)), _) | (_, Some(Err(err))) => {
                                tracing::warn!("cover comparison skipped for ({sha_a}, {sha_b}): {err}");
                                errs += 1;
                            }
                            _ => {
                                tracing::warn!("cover comparison skipped for ({sha_a}, {sha_b}): image failed to load");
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

        for (m, e) in parts {
            all_matches.extend(m);
            total_errs += e;
        }
    }

    (all_matches, total_errs)
}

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
                let path = ctx.store.find(sha).await.map(|(_, path)| path);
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
                                let res = match path {
                                    Some(path) => std::fs::read(path)
                                        .map_err(|e| format!("read failed: {e}"))
                                        .and_then(|bytes| analyze_bytes(&bytes).map_err(|e| format!("{e:#}"))),
                                    None => Err("blob missing on disk".to_string()),
                                };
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

    // 3. Compare each same-owner pair directly at 128×128 (SSIM + p02 block SSIM + MAE),
    //    reading and decoding each unique cover blob at most once across all pairs.
    let unique_shas: Vec<String> = candidate_pairs
        .iter()
        .flat_map(|(a, b)| [a.as_str(), b.as_str()])
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let sha_to_idx: HashMap<&str, usize> = unique_shas
        .iter()
        .enumerate()
        .map(|(idx, sha)| (sha.as_str(), idx))
        .collect();
    let indexed_pairs: Vec<(usize, usize)> = candidate_pairs
        .iter()
        .map(|(a, b)| (sha_to_idx[a.as_str()], sha_to_idx[b.as_str()]))
        .collect();

    let mut sha_paths: Vec<Option<PathBuf>> = Vec::with_capacity(unique_shas.len());
    for sha in &unique_shas {
        sha_paths.push(ctx.store.find(sha).await.map(|(_, path)| path));
    }

    ctx.progress.step("comparing same-owner covers", indexed_pairs.len() as u64);
    let workers = sweep_workers();
    let progress = ctx.progress.clone();

    let (matches, cmp_errs): (Vec<MatchedPair>, usize) = tokio::task::spawn_blocking(move || {
        compare_pairs_with_loader(
            &unique_shas,
            &sha_paths,
            &indexed_pairs,
            workers,
            COMPARE_BATCH_MAX_IMAGES,
            &progress,
            |path| {
                std::fs::read(path)
                    .map_err(|e| format!("read failed: {e}"))
                    .and_then(|bytes| PreparedImage::from_bytes(&bytes).map_err(|e| format!("{e:#}")))
            },
        )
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

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Mutex;

    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb};
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    use super::*;
    use crate::db::covers::{CoverOwner, NewCover};
    use crate::storage::BlobStore;

    fn make_pattern_cover(width: u32, height: u32, variant: u8) -> DynamicImage {
        let img = ImageBuffer::from_fn(width, height, |x, y| {
            let fx = x as f32 / width.max(1) as f32;
            let fy = y as f32 / height.max(1) as f32;
            if variant == 0 {
                let r = ((fx * 220.0 + (fy * 12.0).sin() * 25.0).clamp(0.0, 255.0)) as u8;
                let g = ((fy * 210.0 + (fx * 10.0).cos() * 30.0).clamp(0.0, 255.0)) as u8;
                let b = (((1.0 - fx) * 180.0 + ((fx + fy) * 8.0).sin() * 35.0).clamp(0.0, 255.0)) as u8;
                Rgb([r, g, b])
            } else {
                let checker = (((x / 32) + (y / 32)) % 2 == 0) as u8;
                let r = if checker == 1 { 230 } else { 20 };
                let g = ((1.0 - fy) * 200.0) as u8;
                let b = if checker == 1 { 30 } else { 220 };
                Rgb([r, g, b])
            }
        });
        DynamicImage::ImageRgb8(img)
    }

    fn encode_png(img: &DynamicImage) -> Vec<u8> {
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png).unwrap();
        buf
    }

    fn encode_jpeg(img: &DynamicImage, quality: u8) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
        enc.encode_image(&img.to_rgb8()).unwrap();
        buf
    }

    #[test]
    fn batch_connected_components_keeps_components_intact_and_unique() {
        // Component 1: {0, 1, 2} (3 nodes, 3 pairs)
        // Component 2: {3, 4} (2 nodes, 1 pair)
        // Component 3: {5, 6, 7, 8} (4 nodes, 3 pairs — exceeds max_nodes=3, stays together)
        let pairs = vec![(0, 1), (1, 2), (0, 2), (3, 4), (5, 6), (6, 7), (7, 8)];
        let batches = batch_connected_components(9, &pairs, 3);
        assert_eq!(batches.len(), 3);

        let mut seen_nodes = BTreeSet::new();
        let mut seen_pairs = BTreeSet::new();
        for batch in &batches {
            for &n in &batch.nodes {
                assert!(seen_nodes.insert(n), "node {n} appeared in more than one batch");
            }
            for &(la, lb) in &batch.pairs {
                let ga = batch.nodes[la];
                let gb = batch.nodes[lb];
                assert!(seen_pairs.insert((ga, gb)));
            }
        }
        assert_eq!(seen_nodes.len(), 9);
        assert_eq!(seen_pairs, pairs.into_iter().collect());
    }

    #[test]
    fn compare_pairs_decodes_each_unique_cover_once_across_many_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let base = make_pattern_cover(256, 256, 0);
        let distinct = make_pattern_cover(256, 256, 1);

        // 4 variants of `base` (should all match each other -> 6 matching pairs) + 1 distinct + 1 missing.
        let blobs = [
            encode_png(&base),
            encode_jpeg(&base, 95),
            encode_jpeg(&base, 85),
            encode_png(&base.resize_exact(192, 192, image::imageops::FilterType::Lanczos3)),
            encode_png(&distinct),
        ];
        let mut shas = Vec::new();
        let mut paths: Vec<Option<PathBuf>> = Vec::new();
        for (i, bytes) in blobs.iter().enumerate() {
            let path = dir.path().join(format!("cover-{i}.bin"));
            std::fs::write(&path, bytes).unwrap();
            shas.push(format!("{:064x}", i + 1));
            paths.push(Some(path));
        }
        // 6th cover is missing on disk (`store.find` returned `None`).
        shas.push(format!("{:064x}", 99));
        paths.push(None);

        // Complete graph K_6 = 15 pairs (without caching, this would read/decode 30 blobs).
        let mut pairs = Vec::new();
        for i in 0..shas.len() {
            for j in (i + 1)..shas.len() {
                pairs.push((i, j));
            }
        }
        assert_eq!(pairs.len(), 15);

        let load_counts: Mutex<HashMap<PathBuf, usize>> = Mutex::new(HashMap::new());
        let progress = Progress::default();
        progress.step("test", pairs.len() as u64);

        let (matches, errs) = compare_pairs_with_loader(
            &shas,
            &paths,
            &pairs,
            4,
            COMPARE_BATCH_MAX_IMAGES,
            &progress,
            |path| {
                *load_counts.lock().unwrap().entry(path.to_path_buf()).or_insert(0) += 1;
                let bytes = std::fs::read(path).map_err(|e| format!("read failed: {e}"))?;
                PreparedImage::from_bytes(&bytes).map_err(|e| format!("{e:#}"))
            },
        );

        let counts = load_counts.lock().unwrap();
        assert_eq!(counts.len(), 5, "only the 5 present covers should be read/decoded");
        for (path, &count) in counts.iter() {
            assert_eq!(count, 1, "cover {} was read/decoded {count} times instead of once", path.display());
        }
        assert_eq!(matches.len(), 6, "all 6 pairs among the 4 matching covers must be detected");
        assert_eq!(errs, 5, "all 5 pairs involving the missing cover must be counted as skipped");
    }

    #[sqlx::test]
    async fn check_with_summary_finds_covers_across_volumes_and_deduplicates_pairs(
        _: PgPoolOptions,
        connect: PgConnectOptions,
    ) -> anyhow::Result<()> {
        let owner = PgPoolOptions::new().connect_with(connect.clone()).await?;
        let pool = db::test_app_pool(connect).await?;
        let ssd = tempfile::tempdir()?;
        let hdd = tempfile::tempdir()?;
        let store = BlobStore::open_volumes(&[
            ("main".to_string(), ssd.path().to_path_buf()),
            ("archive".to_string(), hdd.path().to_path_buf()),
        ])?;

        let base = make_pattern_cover(256, 256, 0);
        let c1_bytes = encode_png(&base);
        let c2_bytes = encode_jpeg(&base, 92);
        let c3_bytes = encode_png(&base.resize_exact(192, 192, image::imageops::FilterType::Lanczos3));

        // Store c1 on default volume ("main") and c2, c3 on secondary volume ("archive").
        let sha1 = store.put_bytes(&c1_bytes).await?;
        let commit_on = |bytes: Vec<u8>, vol: &'static str| {
            let store = store.clone();
            async move {
                let mut w = store.writer().await?;
                w.write(&bytes).await?;
                let pending = w.finish().await?;
                let sha = pending.sha256.clone();
                store.commit(pending, vol).await?;
                anyhow::Ok(sha)
            }
        };
        let sha2 = commit_on(c2_bytes, "archive").await?;
        let sha3 = commit_on(c3_bytes, "archive").await?;
        let missing_sha = "f".repeat(64);
        assert!(store.find(&missing_sha).await.is_none());

        // Attach all 4 covers to the same album (3 present duplicates + 1 missing blob).
        let album_id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO albums (title) VALUES ('Multi-Volume Cover Test') RETURNING id",
        )
        .fetch_one(&owner)
        .await?;
        {
            let mut tx = db::begin(&owner, None).await?;
            for (sha, mime) in [
                (&sha1, "image/png"),
                (&sha2, "image/jpeg"),
                (&sha3, "image/png"),
                (&missing_sha, "image/png"),
            ] {
                db::covers::add(
                    &mut tx,
                    CoverOwner::Album(album_id),
                    &NewCover {
                        blob_sha256: sha,
                        mime: Some(mime),
                        width: Some(256),
                        height: Some(256),
                        source: "upload",
                        description: None,
                    },
                )
                .await?;
            }
            tx.commit().await?;
        }

        let ctx = Context::new(pool.clone(), store.clone(), Arc::new(Progress::default()));
        let (findings, summary) = check_with_summary(&ctx).await?;

        let recorded: Vec<(String, String, Option<f32>)> = sqlx::query_as(
            "SELECT blob_a, blob_b, ssim FROM cover_duplicates ORDER BY blob_a, blob_b",
        )
        .fetch_all(&owner)
        .await?;
        assert_eq!(recorded.len(), 3, "all 3 pairs across main and archive volumes should match");
        assert!(recorded.iter().all(|(_, _, ssim)| ssim.is_some()));

        let printed_count: i64 = sqlx::query_scalar("SELECT count(*) FROM cover_prints")
            .fetch_one(&owner)
            .await?;
        assert_eq!(printed_count, 3, "only the 3 present covers should be printed");

        assert!(
            findings.iter().any(|f| f.message.contains("unreadable cover")),
            "missing cover blob should be reported as unreadable: {findings:?}"
        );
        assert!(summary.as_deref().unwrap_or_default().contains("3 new pairs"), "{summary:?}");
        Ok(())
    }
}
