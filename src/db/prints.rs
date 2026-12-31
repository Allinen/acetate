//! Audio prints and coarse constellation hash index (`audio_prints`, `audio_print_hashes`).
//!
//! All queries run as `acetate_system` (the tables hold hashes for every file in the library,
//! including restricted ones). Callers enforce track visibility before exposing prints or
//! raising flags.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use acetate_audioprint::constellation::{self, MAX_HASH_REPEATS, PROFILE as CONSTELLATION_PROFILE};
use acetate_audioprint::{FORMAT as PRINT_FORMAT, Print};
use anyhow::Context;
use futures_util::TryStreamExt;
use sqlx::{PgConnection, PgPool};
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

use crate::storage::BlobStore;

fn resolve_print_semaphore_permits(env_workers: Option<&str>, available_parallelism: usize) -> usize {
    let default = available_parallelism.clamp(2, 4);
    let configured = env_workers
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0);
    default.max(configured).min(Semaphore::MAX_PERMITS)
}

/// Bounds concurrent `ffmpeg` decodes in `ensure_printed` so rapid skipping or parallel
/// requests cannot spawn unbounded ffmpeg processes, while still honoring higher
/// `ACETATE_PRINT_WORKERS` settings.
fn print_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| {
        let parallelism = std::thread::available_parallelism().map(|p| p.get()).unwrap_or(2);
        let env_workers = std::env::var("ACETATE_PRINT_WORKERS").ok();
        Semaphore::new(resolve_print_semaphore_permits(env_workers.as_deref(), parallelism))
    })
}

/// Per-`sha256` singleflight table so concurrent `ensure_printed` callers for the same
/// file share one decode + upsert instead of duplicating work.
fn in_flight() -> &'static Mutex<HashMap<String, watch::Receiver<bool>>> {
    static MAP: OnceLock<Mutex<HashMap<String, watch::Receiver<bool>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

struct InFlightGuard {
    sha256: String,
    done: watch::Sender<bool>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = in_flight().lock() {
            map.remove(&self.sha256);
        }
        let _ = self.done.send(true);
    }
}

/// Minimum aligned coarse-hash hits (`K = 16`) required for a candidate to enter Stage 2
/// (`.pdh` full constellation scoring).
pub const PREPASS_MIN_SCORE: usize = 3;
/// Keep candidates scoring at least this fraction of the top candidate's coarse score.
pub const PREPASS_MIN_RATIO: f64 = 0.35;
/// Hard cap on Stage 2 candidates per query file.
pub const PREPASS_MAX_CANDIDATES: usize = 25;
/// Minimum aligned unthinned `.pdh` constellation hits required for a Stage 2 candidate to
/// enter Stage 3 (`acetate_audioprint::compare_unchanged`).
pub const PDH_MIN_SCORE: usize = 15;

#[derive(Debug, Clone)]
pub struct CandidateMatch {
    pub sha256: String,
    pub score: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct PrintStats {
    pub printed: i64,
    pub total: i64,
}

/// Inserts or updates the `audio_prints` row and replaces its `K = 16` coarse hashes.
/// Caller must already be inside a `db::as_system` span.
pub async fn upsert_print(
    conn: &mut PgConnection,
    sha256: &str,
    volume: &str,
    size_bytes: i64,
    hash_count: i32,
    info: &serde_json::Value,
    coarse_hashes: &[(i32, i32)],
) -> sqlx::Result<i64> {
    let print_id: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO audio_prints (sha256, format, pd_profile, volume, size_bytes, hash_count, info)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        ON CONFLICT (sha256) DO UPDATE SET
            format = EXCLUDED.format,
            pd_profile = EXCLUDED.pd_profile,
            volume = EXCLUDED.volume,
            size_bytes = EXCLUDED.size_bytes,
            hash_count = EXCLUDED.hash_count,
            info = EXCLUDED.info,
            created_at = now()
        RETURNING id
        "#,
    )
    .bind(sha256)
    .bind(PRINT_FORMAT as i32)
    .bind(CONSTELLATION_PROFILE)
    .bind(volume)
    .bind(size_bytes)
    .bind(hash_count)
    .bind(info)
    .fetch_one(&mut *conn)
    .await?;

    sqlx::query("DELETE FROM audio_print_hashes WHERE print_id = $1")
        .bind(print_id)
        .execute(&mut *conn)
        .await?;

    if !coarse_hashes.is_empty() {
        let hashes: Vec<i32> = coarse_hashes.iter().map(|&(h, _)| h).collect();
        let offsets: Vec<i32> = coarse_hashes.iter().map(|&(_, o)| o).collect();
        sqlx::query(
            r#"
            INSERT INTO audio_print_hashes (hash, print_id, offset_frame)
            SELECT h, $1, o FROM UNNEST($2::int4[], $3::int4[]) AS u(h, o)
            "#,
        )
        .bind(print_id)
        .bind(&hashes)
        .bind(&offsets)
        .execute(&mut *conn)
        .await?;
    }

    Ok(print_id)
}

/// Stage 1 coarse prepass: finds candidate `sha256`s in `audio_print_hashes` whose aligned
/// offset-delta histogram clears `PREPASS_MIN_SCORE` and `PREPASS_MIN_RATIO`.
/// Caller must be inside `db::as_system`.
pub async fn query_candidates(
    conn: &mut PgConnection,
    self_sha256: &str,
    coarse_hashes: &[(i32, i32)],
) -> sqlx::Result<Vec<CandidateMatch>> {
    if coarse_hashes.is_empty() {
        return Ok(Vec::new());
    }
    let capped = constellation::cap_repeats(coarse_hashes, MAX_HASH_REPEATS);
    let mut query_by_hash: HashMap<i32, Vec<i32>> = HashMap::new();
    for &(h, t) in &capped {
        query_by_hash.entry(h).or_default().push(t);
    }
    let unique_hashes: Vec<i32> = query_by_hash.keys().copied().collect();

    let rows: Vec<(i32, String, i32)> = sqlx::query_as(
        r#"
        SELECT h.hash, p.sha256, h.offset_frame
        FROM audio_print_hashes h
        JOIN audio_prints p ON p.id = h.print_id
        WHERE h.hash = ANY($1)
          AND p.sha256 <> $2
          AND p.format = $3
          AND p.pd_profile = $4
        "#,
    )
    .bind(&unique_hashes)
    .bind(self_sha256)
    .bind(PRINT_FORMAT as i32)
    .bind(CONSTELLATION_PROFILE)
    .fetch_all(&mut *conn)
    .await?;

    // Histogram (sha256, offset_frame - q_offset) -> count.
    let mut counts: HashMap<(&str, i32), usize> = HashMap::new();
    for (hash, sha, target_offset) in &rows {
        if let Some(q_offsets) = query_by_hash.get(hash) {
            for &q_offset in q_offsets {
                *counts.entry((sha.as_str(), target_offset - q_offset)).or_insert(0) += 1;
            }
        }
    }

    // Best delta count per candidate sha256.
    let mut best_per_sha: HashMap<&str, usize> = HashMap::new();
    for ((sha, _delta), count) in counts {
        let entry = best_per_sha.entry(sha).or_insert(0);
        if count > *entry {
            *entry = count;
        }
    }

    let mut ranked: Vec<CandidateMatch> = best_per_sha
        .into_iter()
        .filter(|&(_, score)| score >= PREPASS_MIN_SCORE)
        .map(|(sha, score)| CandidateMatch { sha256: sha.to_string(), score })
        .collect();
    ranked.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.sha256.cmp(&b.sha256)));

    if let Some(top) = ranked.first().map(|c| c.score) {
        let cutoff = ((top as f64) * PREPASS_MIN_RATIO).ceil() as usize;
        ranked.retain(|c| c.score >= cutoff.max(PREPASS_MIN_SCORE));
    }
    ranked.truncate(PREPASS_MAX_CANDIDATES);
    Ok(ranked)
}

/// Loads the `acetate_audioprint::Info` stored for `sha256`, if printed at the current profile.
/// Caller must be inside `db::as_system`.
pub async fn stored_info(conn: &mut PgConnection, sha256: &str) -> sqlx::Result<Option<acetate_audioprint::print::Info>> {
    let raw: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT info FROM audio_prints WHERE sha256 = $1 AND format = $2 AND pd_profile = $3",
    )
    .bind(sha256)
    .bind(PRINT_FORMAT as i32)
    .bind(CONSTELLATION_PROFILE)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(raw.and_then(|v| serde_json::from_value(v).ok()))
}

/// Loads the `K = 16` coarse hashes stored for `sha256`, if printed at the current profile.
/// Caller must be inside `db::as_system`.
pub async fn stored_coarse_hashes(conn: &mut PgConnection, sha256: &str) -> sqlx::Result<Option<Vec<(i32, i32)>>> {
    let print_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM audio_prints WHERE sha256 = $1 AND format = $2 AND pd_profile = $3",
    )
    .bind(sha256)
    .bind(PRINT_FORMAT as i32)
    .bind(CONSTELLATION_PROFILE)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(print_id) = print_id else {
        return Ok(None);
    };
    let rows: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT hash, offset_frame FROM audio_print_hashes WHERE print_id = $1",
    )
    .bind(print_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Some(rows))
}

/// Unique unpurged audio file `sha256`s that do not yet have a current print row,
/// ordered by `sha256` and optionally starting strictly after `after`.
/// Caller must be inside `db::as_system`.
pub async fn unprinted_files(
    conn: &mut PgConnection,
    after: Option<&str>,
    limit: i64,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        r#"
        SELECT DISTINCT f.sha256
        FROM files f
        LEFT JOIN audio_prints p
          ON p.sha256 = f.sha256 AND p.format = $1 AND p.pd_profile = $2
        WHERE f.purged_at IS NULL
          AND p.id IS NULL
          AND ($3::text IS NULL OR f.sha256 > $3)
        ORDER BY f.sha256
        LIMIT $4
        "#,
    )
    .bind(PRINT_FORMAT as i32)
    .bind(CONSTELLATION_PROFILE)
    .bind(after)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await
}

/// Counts printed vs total unique unpurged audio files. Caller must be inside `db::as_system`.
pub async fn stats(conn: &mut PgConnection) -> sqlx::Result<PrintStats> {
    let total: i64 = sqlx::query_scalar("SELECT count(DISTINCT sha256) FROM files WHERE purged_at IS NULL")
        .fetch_one(&mut *conn)
        .await?;
    let printed: i64 = sqlx::query_scalar(
        r#"
        SELECT count(DISTINCT f.sha256)
        FROM files f
        JOIN audio_prints p ON p.sha256 = f.sha256 AND p.format = $1 AND p.pd_profile = $2
        WHERE f.purged_at IS NULL
        "#,
    )
    .bind(PRINT_FORMAT as i32)
    .bind(CONSTELLATION_PROFILE)
    .fetch_one(&mut *conn)
    .await?;
    Ok(PrintStats { printed, total })
}

/// All current unmerged tracks that have a current audio print: `(track_id, print_id, sha256)`.
/// Caller must be inside `db::as_system`.
pub async fn printed_active_prints(conn: &mut PgConnection) -> sqlx::Result<Vec<(Uuid, i64, String)>> {
    sqlx::query_as(
        r#"
        SELECT t.id, p.id, f.sha256
        FROM tracks t
        JOIN files f ON f.id = t.file_id
        JOIN audio_prints p ON p.sha256 = f.sha256 AND p.format = $1 AND p.pd_profile = $2
        WHERE t.merged_into IS NULL AND f.purged_at IS NULL
        ORDER BY p.id, t.id
        "#,
    )
    .bind(PRINT_FORMAT as i32)
    .bind(CONSTELLATION_PROFILE)
    .fetch_all(&mut *conn)
    .await
}

/// Streams `audio_print_hashes` filtered in SQL to the active prints mapped in `pid_to_idx`
/// (`0..count`) at the current print format and constellation profile, building an in-memory
/// forward list and inverted index.
/// Caller must be inside `db::as_system`.
pub async fn load_coarse_index(
    conn: &mut PgConnection,
    pid_to_idx: &HashMap<i64, u32>,
    count: usize,
) -> sqlx::Result<(Vec<Vec<(i32, i32)>>, HashMap<i32, Vec<(u32, i32)>>)> {
    let mut by_idx: Vec<Vec<(i32, i32)>> = vec![Vec::new(); count];
    let mut postings: HashMap<i32, Vec<(u32, i32)>> = HashMap::new();
    if pid_to_idx.is_empty() {
        return Ok((by_idx, postings));
    }
    let mut active_pids: Vec<i64> = pid_to_idx.keys().copied().collect();
    active_pids.sort_unstable();

    let mut stream = sqlx::query_as::<_, (i32, i64, i32)>(
        r#"
        SELECT h.hash, h.print_id, h.offset_frame
        FROM audio_print_hashes h
        JOIN audio_prints p ON p.id = h.print_id
        WHERE h.print_id = ANY($1)
          AND p.format = $2
          AND p.pd_profile = $3
        "#,
    )
    .bind(&active_pids)
    .bind(PRINT_FORMAT as i32)
    .bind(CONSTELLATION_PROFILE)
    .fetch(&mut *conn);
    while let Some((hash, print_id, offset_frame)) = stream.try_next().await? {
        if let Some(&idx) = pid_to_idx.get(&print_id) {
            by_idx[idx as usize].push((hash, offset_frame));
            postings.entry(hash).or_default().push((idx, offset_frame));
        }
    }
    Ok((by_idx, postings))
}

/// Active unmerged track IDs currently using any of `sha256s` (excluding `exclude_track`).
/// Caller must be inside `db::as_system`.
pub async fn active_tracks_for_hashes(
    conn: &mut PgConnection,
    sha256s: &[String],
    exclude_track: Uuid,
) -> sqlx::Result<Vec<(Uuid, String)>> {
    if sha256s.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        r#"
        SELECT t.id, f.sha256
        FROM tracks t
        JOIN files f ON f.id = t.file_id
        WHERE f.sha256 = ANY($1)
          AND t.id <> $2
          AND t.merged_into IS NULL
          AND f.purged_at IS NULL
        ORDER BY t.id
        "#,
    )
    .bind(sha256s)
    .bind(exclude_track)
    .fetch_all(&mut *conn)
    .await
}

/// Whether `audio_prints` already has a current row for `sha256` (avoids loading all
/// coarse hashes when only existence is needed).
async fn has_current_print(conn: &mut PgConnection, sha256: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM audio_prints WHERE sha256 = $1 AND format = $2 AND pd_profile = $3)",
    )
    .bind(sha256)
    .bind(PRINT_FORMAT as i32)
    .bind(CONSTELLATION_PROFILE)
    .fetch_one(conn)
    .await
}

/// Whether a current audio print exists both on disk and in `audio_prints` for `sha256`,
/// without reading or parsing the `.aprt` file.
async fn is_currently_printed(pool: &PgPool, store: &BlobStore, sha256: &str) -> anyhow::Result<bool> {
    if store.find_print(sha256).await.is_none() {
        return Ok(false);
    }
    let mut tx = super::begin(pool, None).await?;
    let system = super::as_system(&mut tx).await?;
    let has_row = has_current_print(&mut tx, sha256).await?;
    system.end(&mut tx).await?;
    Ok(has_row)
}

async fn read_current_print(pool: &PgPool, store: &BlobStore, sha256: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let Some((_, path)) = store.find_print(sha256).await else {
        return Ok(None);
    };
    let mut tx = super::begin(pool, None).await?;
    let system = super::as_system(&mut tx).await?;
    let has_row = has_current_print(&mut tx, sha256).await?;
    system.end(&mut tx).await?;
    if !has_row {
        return Ok(None);
    }
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("reading print {}", path.display())),
    };
    if Print::from_bytes(&bytes).is_ok() {
        return Ok(Some(bytes));
    }
    Ok(None)
}

/// Deduplicates concurrent print computations for the same `sha256`. Returns `Ok(Err(ready))`
/// when `check_ready` finds an existing current print (immediately or after a concurrent
/// leader completes), or `Ok(Ok(guard))` when the caller should compute and store the print.
async fn acquire_or_wait<T, F, Fut>(sha256: &str, mut check_ready: F) -> anyhow::Result<Result<InFlightGuard, T>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<T>>>,
{
    if let Some(ready) = check_ready().await? {
        return Ok(Err(ready));
    }

    loop {
        let state = {
            let mut map = in_flight().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rx) = map.get(sha256) {
                Err(rx.clone())
            } else {
                let (tx, rx) = watch::channel(false);
                map.insert(sha256.to_string(), rx);
                Ok(InFlightGuard { sha256: sha256.to_string(), done: tx })
            }
        };
        match state {
            Ok(guard) => {
                // Re-check after acquiring singleflight leadership in case a previous leader just finished.
                if let Some(ready) = check_ready().await? {
                    return Ok(Err(ready));
                }
                return Ok(Ok(guard));
            }
            Err(mut rx) => {
                let _ = rx.wait_for(|&done| done).await;
                if let Some(ready) = check_ready().await? {
                    return Ok(Err(ready));
                }
            }
        }
    }
}

async fn compute_and_store_print(pool: &PgPool, store: &BlobStore, sha256: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let Some((volume, blob_path)) = store.find(sha256).await else {
        return Ok(None);
    };
    let _permit = print_semaphore().acquire().await?;
    let path_for_task = blob_path.clone();
    let (print, full_hashes) = tokio::task::spawn_blocking(move || {
        acetate_audioprint::print_and_hash_file(&path_for_task)
    })
    .await?
    .map_err(|e| anyhow::anyhow!("audioprint failed for {}: {e}", blob_path.display()))?;
    drop(_permit);

    let print_bytes = print.to_bytes();
    let pdh_bytes = constellation::serialize_hashes(&full_hashes);
    let coarse = constellation::thin_coarse(&full_hashes);
    let info = serde_json::to_value(&print.info)?;
    let (written_vol, _) = store.write_print(sha256, &volume, &print_bytes, &pdh_bytes).await?;

    let mut tx = super::begin(pool, None).await?;
    let system = super::as_system(&mut tx).await?;
    upsert_print(
        &mut tx,
        sha256,
        &written_vol,
        print_bytes.len() as i64,
        full_hashes.len() as i32,
        &info,
        &coarse,
    )
    .await?;
    system.end(&mut tx).await?;
    tx.commit().await?;

    Ok(Some(print_bytes))
}

/// Computes, writes to disk, and indexes the audio print for `sha256` if not already current.
/// Returns the raw `APRT` print bytes (or `None` if the blob is missing on disk).
pub async fn ensure_printed(pool: &PgPool, store: &BlobStore, sha256: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let _guard = match acquire_or_wait(sha256, || read_current_print(pool, store, sha256)).await? {
        Ok(guard) => guard,
        Err(bytes) => return Ok(Some(bytes)),
    };
    compute_and_store_print(pool, store, sha256).await
}

/// Ensures a current audio print exists on disk and in `audio_prints` for `sha256`, without
/// reading or parsing `.aprt` bytes from disk when checking existence. Returns `false` if
/// the source blob is missing on disk.
pub async fn ensure_print_exists(pool: &PgPool, store: &BlobStore, sha256: &str) -> anyhow::Result<bool> {
    let _guard = match acquire_or_wait(sha256, || async {
        Ok(is_currently_printed(pool, store, sha256).await?.then_some(()))
    })
    .await?
    {
        Ok(guard) => guard,
        Err(()) => return Ok(true),
    };
    Ok(compute_and_store_print(pool, store, sha256).await?.is_some())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    use super::*;

    fn fake_sha(seed: u8) -> String {
        format!("{seed:02x}").repeat(32)
    }

    #[test]
    fn print_semaphore_respects_env_workers() {
        // Without ACETATE_PRINT_WORKERS, defaults to available_parallelism.clamp(2, 4).
        assert_eq!(resolve_print_semaphore_permits(None, 1), 2);
        assert_eq!(resolve_print_semaphore_permits(None, 2), 2);
        assert_eq!(resolve_print_semaphore_permits(None, 3), 3);
        assert_eq!(resolve_print_semaphore_permits(None, 8), 4);
        assert_eq!(resolve_print_semaphore_permits(None, 32), 4);

        // Higher ACETATE_PRINT_WORKERS settings are honored rather than capped at 4.
        assert_eq!(resolve_print_semaphore_permits(Some("6"), 8), 6);
        assert_eq!(resolve_print_semaphore_permits(Some("8"), 16), 8);
        assert_eq!(resolve_print_semaphore_permits(Some(" 16 "), 4), 16);

        // Zero (background disabled), default-level 1, or unparseable values keep the
        // on-demand floor and never yield 0 permits.
        assert_eq!(resolve_print_semaphore_permits(Some("0"), 8), 4);
        assert_eq!(resolve_print_semaphore_permits(Some("1"), 8), 4);
        assert_eq!(resolve_print_semaphore_permits(Some(""), 3), 3);
        assert_eq!(resolve_print_semaphore_permits(Some("not-a-number"), 8), 4);

        // Extremely large values are clamped so Semaphore::new cannot panic.
        let max = resolve_print_semaphore_permits(Some(&usize::MAX.to_string()), 8);
        assert_eq!(max, Semaphore::MAX_PERMITS);
        let _ = Semaphore::new(max);
    }

    #[sqlx::test]
    async fn load_coarse_index_filters_in_sql_to_active_current_prints(
        _: PgPoolOptions,
        connect: PgConnectOptions,
    ) -> anyhow::Result<()> {
        let pool = crate::db::test_app_pool(connect).await?;
        let mut tx = crate::db::begin(&pool, None).await?;
        let system = crate::db::as_system(&mut tx).await?;

        let sha_active = fake_sha(1);
        let sha_inactive = fake_sha(2);
        let sha_old_format = fake_sha(3);
        let sha_old_profile = fake_sha(4);
        let info = json!({});

        let pid_active = upsert_print(
            &mut tx,
            &sha_active,
            "main",
            100,
            2,
            &info,
            &[(101, 10), (202, 20)],
        )
        .await?;

        // An active-format print not in `pid_to_idx` with many hashes (e.g. merged/purged).
        let bulk_hashes: Vec<(i32, i32)> = (0..1000).map(|i| (10_000 + i, i)).collect();
        let _pid_inactive = upsert_print(
            &mut tx,
            &sha_inactive,
            "main",
            100,
            bulk_hashes.len() as i32,
            &info,
            &bulk_hashes,
        )
        .await?;

        // Prints with stale format or stale pd_profile.
        let pid_old_format: i64 = sqlx::query_scalar(
            "INSERT INTO audio_prints (sha256, format, pd_profile, volume, size_bytes, hash_count, info) \
             VALUES ($1, $2, $3, 'main', 100, 1, '{}') RETURNING id",
        )
        .bind(&sha_old_format)
        .bind(PRINT_FORMAT as i32 - 1)
        .bind(CONSTELLATION_PROFILE)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO audio_print_hashes (hash, print_id, offset_frame) VALUES (303, $1, 30)")
            .bind(pid_old_format)
            .execute(&mut *tx)
            .await?;

        let pid_old_profile: i64 = sqlx::query_scalar(
            "INSERT INTO audio_prints (sha256, format, pd_profile, volume, size_bytes, hash_count, info) \
             VALUES ($1, $2, $3, 'main', 100, 1, '{}') RETURNING id",
        )
        .bind(&sha_old_profile)
        .bind(PRINT_FORMAT as i32)
        .bind(CONSTELLATION_PROFILE - 1)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO audio_print_hashes (hash, print_id, offset_frame) VALUES (404, $1, 40)")
            .bind(pid_old_profile)
            .execute(&mut *tx)
            .await?;

        // Even if stale print IDs are present in `pid_to_idx`, SQL filters them out.
        let pid_to_idx = HashMap::from([
            (pid_active, 0u32),
            (pid_old_format, 1u32),
            (pid_old_profile, 2u32),
        ]);
        let (by_idx, postings) = load_coarse_index(&mut tx, &pid_to_idx, 3).await?;
        assert_eq!(by_idx[0], vec![(101, 10), (202, 20)]);
        assert!(by_idx[1].is_empty(), "stale format print must be filtered in SQL");
        assert!(by_idx[2].is_empty(), "stale pd_profile print must be filtered in SQL");
        assert_eq!(postings.len(), 2);
        assert_eq!(postings[&101], vec![(0, 10)]);
        assert_eq!(postings[&202], vec![(0, 20)]);

        // Empty `pid_to_idx` short-circuits without returning any hashes.
        let (empty_by_idx, empty_postings) = load_coarse_index(&mut tx, &HashMap::new(), 0).await?;
        assert!(empty_by_idx.is_empty());
        assert!(empty_postings.is_empty());

        system.end(&mut tx).await?;
        Ok(())
    }

    #[sqlx::test]
    async fn ensure_print_exists_skips_reading_and_parsing_aprt(
        _: PgPoolOptions,
        connect: PgConnectOptions,
    ) -> anyhow::Result<()> {
        let pool = crate::db::test_app_pool(connect).await?;
        let dir = tempfile::tempdir()?;
        let store = BlobStore::open(dir.path())?;

        // 1. Current DB row + print file on disk (with non-APRT placeholder bytes and no
        //    audio blob): `ensure_print_exists` checks existence without reading/parsing
        //    `.aprt`, whereas `ensure_printed` still validates the bytes.
        let existing_sha = fake_sha(0xaa);
        store.write_print(&existing_sha, "main", b"not-parsed-by-worker", b"").await?;
        {
            let mut tx = crate::db::begin(&pool, None).await?;
            let system = crate::db::as_system(&mut tx).await?;
            upsert_print(&mut tx, &existing_sha, "main", 20, 0, &json!({}), &[]).await?;
            system.end(&mut tx).await?;
            tx.commit().await?;
        }
        assert!(ensure_print_exists(&pool, &store, &existing_sha).await?);
        assert_eq!(store.read_print(&existing_sha).await?.as_deref(), Some(&b"not-parsed-by-worker"[..]));
        // `ensure_printed` parses the `.aprt`, rejects the placeholder, and sees no audio blob.
        assert!(ensure_printed(&pool, &store, &existing_sha).await?.is_none());

        // 2. Missing blob with no current print returns `Ok(false)`.
        let missing_sha = fake_sha(0xbb);
        assert!(!ensure_print_exists(&pool, &store, &missing_sha).await?);

        // 3. Stale format/profile print on disk + real audio blob: `ensure_print_exists`
        //    recomputes and stores a valid current print.
        let audio_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("test-audio")
            .join("01 - Glass Harbor.flac");
        let audio_bytes = tokio::fs::read(&audio_path).await?;
        let real_sha = store.put_bytes(&audio_bytes).await?;
        store.write_print(&real_sha, "main", b"stale-aprt", b"").await?;
        {
            let mut tx = crate::db::begin(&pool, None).await?;
            let system = crate::db::as_system(&mut tx).await?;
            sqlx::query(
                "INSERT INTO audio_prints (sha256, format, pd_profile, volume, size_bytes, hash_count, info) \
                 VALUES ($1, $2, $3, 'main', 10, 0, '{}')",
            )
            .bind(&real_sha)
            .bind(PRINT_FORMAT as i32 - 1)
            .bind(CONSTELLATION_PROFILE)
            .execute(&mut *tx)
            .await?;
            system.end(&mut tx).await?;
            tx.commit().await?;
        }

        assert!(ensure_print_exists(&pool, &store, &real_sha).await?);
        let bytes = ensure_printed(&pool, &store, &real_sha).await?.expect("printed bytes");
        assert!(Print::from_bytes(&bytes).is_ok());

        Ok(())
    }
}
