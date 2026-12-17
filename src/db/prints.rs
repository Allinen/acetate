//! Audio prints and coarse constellation hash index (`audio_prints`, `audio_print_hashes`).
//!
//! All queries run as `acetate_system` (the tables hold hashes for every file in the library,
//! including restricted ones). Callers enforce track visibility before exposing prints or
//! raising flags.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use acetate_audioprint::constellation::{self, MAX_HASH_REPEATS, PROFILE as CONSTELLATION_PROFILE};
use acetate_audioprint::{FORMAT as PRINT_FORMAT, Print};
use futures_util::TryStreamExt;
use sqlx::{PgConnection, PgPool};
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

use crate::storage::BlobStore;

/// Bounds concurrent on-demand `ffmpeg` decodes in `ensure_printed` so rapid skipping or
/// parallel requests cannot spawn unbounded ffmpeg processes.
fn print_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| {
        let n = std::thread::available_parallelism().map(|p| p.get()).unwrap_or(2).clamp(2, 4);
        Semaphore::new(n)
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

/// Streams `audio_print_hashes` once to build an in-memory forward list and inverted index
/// for the active prints mapped in `pid_to_idx` (`0..count`).
/// Caller must be inside `db::as_system`.
pub async fn load_coarse_index(
    conn: &mut PgConnection,
    pid_to_idx: &HashMap<i64, u32>,
    count: usize,
) -> sqlx::Result<(Vec<Vec<(i32, i32)>>, HashMap<i32, Vec<(u32, i32)>>)> {
    let mut by_idx: Vec<Vec<(i32, i32)>> = vec![Vec::new(); count];
    let mut postings: HashMap<i32, Vec<(u32, i32)>> = HashMap::new();
    let mut stream = sqlx::query_as::<_, (i32, i64, i32)>(
        "SELECT hash, print_id, offset_frame FROM audio_print_hashes",
    )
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

async fn read_current_print(pool: &PgPool, store: &BlobStore, sha256: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(bytes) = store.read_print(sha256).await? else {
        return Ok(None);
    };
    let mut tx = super::begin(pool, None).await?;
    let system = super::as_system(&mut tx).await?;
    let has_row = has_current_print(&mut tx, sha256).await?;
    system.end(&mut tx).await?;
    if has_row && Print::from_bytes(&bytes).is_ok() {
        return Ok(Some(bytes));
    }
    Ok(None)
}

/// Computes, writes to disk, and indexes the audio print for `sha256` if not already current.
/// Returns the raw `APRT` print bytes (or `None` if the blob is missing on disk).
pub async fn ensure_printed(pool: &PgPool, store: &BlobStore, sha256: &str) -> anyhow::Result<Option<Vec<u8>>> {
    if let Some(bytes) = read_current_print(pool, store, sha256).await? {
        return Ok(Some(bytes));
    }

    // Deduplicate concurrent prints of the same sha256.
    let _guard = loop {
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
            Ok(guard) => break guard,
            Err(mut rx) => {
                let _ = rx.wait_for(|&done| done).await;
                if let Some(bytes) = read_current_print(pool, store, sha256).await? {
                    return Ok(Some(bytes));
                }
            }
        }
    };

    // Re-check after acquiring singleflight leadership in case a previous leader just finished.
    if let Some(bytes) = read_current_print(pool, store, sha256).await? {
        return Ok(Some(bytes));
    }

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
