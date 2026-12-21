//! Perceptual cover prints, duplicate cover detection, and quality-aware merging.

use std::collections::{HashMap, HashSet};

use acetate_imageprint::{
    ImageMatch, ImagePrint, PixelMetrics, is_practically_identical, pick_identical_winner, quality_score,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::model::sources::SourceOwner;

use super::revisions::EditRejected;
use super::sources::Source;

/// Inserts or updates a cached perceptual print for `blob_sha256`. Caller must be in
/// `as_system` (or have write access to `cover_prints`).
pub async fn upsert_print(conn: &mut PgConnection, blob_sha256: &str, p: &ImagePrint) -> sqlx::Result<()> {
    sqlx::query!(
        r#"
        INSERT INTO cover_prints (
            blob_sha256, width, height, size_bytes, mime, phash, dhash, crop_phash,
            color_sig, bpp, jpeg_quality, chroma_subsampling, hf_ratio, effective_side,
            blockiness, likely_upscaled, has_jpeg_artifacts
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
        ON CONFLICT (blob_sha256) DO UPDATE SET
            width = EXCLUDED.width,
            height = EXCLUDED.height,
            size_bytes = EXCLUDED.size_bytes,
            mime = EXCLUDED.mime,
            phash = EXCLUDED.phash,
            dhash = EXCLUDED.dhash,
            crop_phash = EXCLUDED.crop_phash,
            color_sig = EXCLUDED.color_sig,
            bpp = EXCLUDED.bpp,
            jpeg_quality = EXCLUDED.jpeg_quality,
            chroma_subsampling = EXCLUDED.chroma_subsampling,
            hf_ratio = EXCLUDED.hf_ratio,
            effective_side = EXCLUDED.effective_side,
            blockiness = EXCLUDED.blockiness,
            likely_upscaled = EXCLUDED.likely_upscaled,
            has_jpeg_artifacts = EXCLUDED.has_jpeg_artifacts,
            computed_at = now()
        "#,
        blob_sha256,
        p.width as i32,
        p.height as i32,
        p.size_bytes as i64,
        p.mime,
        p.phash as i64,
        p.dhash as i64,
        p.crop_phash.map(|v| v as i64),
        p.color_sig,
        p.bpp,
        p.jpeg_quality.map(|q| q as i16),
        p.chroma_subsampling,
        p.hf_ratio,
        p.effective_side.map(|s| s as i32),
        p.blockiness,
        p.likely_upscaled,
        p.has_jpeg_artifacts,
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Distinct canonical `(blob_a, blob_b)` pairs (`blob_a < blob_b`) where two live covers
/// belong to the same track or the same album. Used to scope duplicate cover detection to
/// cleanup on a single track or album rather than cross-artist library-wide comparisons.
pub async fn same_owner_pairs(conn: &mut PgConnection) -> sqlx::Result<Vec<(String, String)>> {
    let rows = sqlx::query!(
        r#"
        SELECT DISTINCT
            LEAST(c1.blob_sha256, c2.blob_sha256) AS "blob_a!",
            GREATEST(c1.blob_sha256, c2.blob_sha256) AS "blob_b!"
        FROM covers c1
        JOIN covers c2
          ON c1.blob_sha256 < c2.blob_sha256
         AND c1.trashed_at IS NULL
         AND c2.trashed_at IS NULL
         AND (
             (c1.track_id IS NOT NULL AND c1.track_id = c2.track_id)
             OR (c1.album_id IS NOT NULL AND c1.album_id = c2.album_id)
         )
        ORDER BY 1, 2
        "#
    )
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(|r| (r.blob_a, r.blob_b)).collect())
}

/// Distinct live cover blobs that do not yet have a current row in `cover_prints`
/// (either missing or predating multi-scale `effective_side` analysis), with their
/// blob store volume (if registered).
pub async fn unprinted_live_blobs(conn: &mut PgConnection) -> sqlx::Result<Vec<(String, Option<String>)>> {
    let rows = sqlx::query!(
        r#"
        SELECT DISTINCT c.blob_sha256, b.volume AS "volume?"
        FROM covers c
        LEFT JOIN blobs b ON b.sha256 = c.blob_sha256
        LEFT JOIN cover_prints cp ON cp.blob_sha256 = c.blob_sha256
        WHERE c.trashed_at IS NULL AND (cp.blob_sha256 IS NULL OR cp.effective_side IS NULL)
        ORDER BY c.blob_sha256
        "#
    )
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(|r| (r.blob_sha256, r.volume)).collect())
}

/// All `(blob_a, blob_b)` pairs already recorded in `cover_duplicates` (open or resolved).
pub async fn existing_pairs(conn: &mut PgConnection) -> sqlx::Result<HashSet<(String, String)>> {
    let rows = sqlx::query!("SELECT blob_a, blob_b FROM cover_duplicates")
        .fetch_all(conn)
        .await?;
    Ok(rows.into_iter().map(|r| (r.blob_a, r.blob_b)).collect())
}

/// Open `(blob_a, blob_b)` pairs recorded before 128×128 pixel metrics were persisted.
pub async fn open_pairs_missing_metrics(conn: &mut PgConnection) -> sqlx::Result<Vec<(String, String)>> {
    let rows = sqlx::query!("SELECT blob_a, blob_b FROM cover_duplicates WHERE resolved_at IS NULL AND ssim IS NULL")
        .fetch_all(conn)
        .await?;
    Ok(rows.into_iter().map(|r| (r.blob_a, r.blob_b)).collect())
}

/// Records a newly detected duplicate cover pair. Returns true if a new row was inserted.
pub async fn record_duplicate(
    conn: &mut PgConnection,
    sha_a: &str,
    sha_b: &str,
    m: &ImageMatch,
) -> sqlx::Result<bool> {
    let (blob_a, blob_b) = if sha_a < sha_b { (sha_a, sha_b) } else { (sha_b, sha_a) };
    let pm = m.pixel_metrics;
    let res = sqlx::query!(
        r#"
        INSERT INTO cover_duplicates (
            blob_a, blob_b, match_kind, phash_dist, dhash_dist, color_dist,
            ssim, p02_ssim, mae, mean_chroma, p98_chroma
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
        ON CONFLICT (blob_a, blob_b) DO NOTHING
        "#,
        blob_a,
        blob_b,
        m.kind.as_str(),
        m.phash_dist as i16,
        m.dhash_dist as i16,
        m.color_dist,
        pm.map(|p| p.ssim),
        pm.map(|p| p.p02_ssim),
        pm.map(|p| p.mae),
        pm.map(|p| p.mean_chroma),
        pm.map(|p| p.p98_chroma),
    )
    .execute(conn)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Backfills 128×128 pixel metrics on an existing duplicate cover pair.
pub async fn update_pixel_metrics(
    conn: &mut PgConnection,
    sha_a: &str,
    sha_b: &str,
    m: &ImageMatch,
) -> sqlx::Result<bool> {
    let Some(pm) = m.pixel_metrics else {
        return Ok(false);
    };
    let (blob_a, blob_b) = if sha_a < sha_b { (sha_a, sha_b) } else { (sha_b, sha_a) };
    let res = sqlx::query!(
        r#"
        UPDATE cover_duplicates
        SET ssim = $3, p02_ssim = $4, mae = $5, mean_chroma = $6, p98_chroma = $7
        WHERE blob_a = $1 AND blob_b = $2 AND ssim IS NULL
        "#,
        blob_a,
        blob_b,
        pm.ssim,
        pm.p02_ssim,
        pm.mae,
        pm.mean_chroma,
        pm.p98_chroma,
    )
    .execute(conn)
    .await?;
    Ok(res.rows_affected() > 0)
}

#[derive(Debug, Clone, Serialize)]
pub struct CoverOwnerSummary {
    pub kind: String,
    pub id: Uuid,
    pub title: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoverArtistSummary {
    pub id: Uuid,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct CoverBlobInfo {
    pub blob_sha256: String,
    pub width: i32,
    pub height: i32,
    pub size_bytes: i64,
    pub mime: String,
    pub bpp: f32,
    pub jpeg_quality: Option<i16>,
    pub chroma_subsampling: Option<String>,
    pub hf_ratio: f32,
    pub effective_side: Option<i32>,
    pub blockiness: f32,
    pub likely_upscaled: bool,
    pub has_jpeg_artifacts: bool,
    pub track_count: i64,
    pub album_count: i64,
    pub sample_owners: Vec<CoverOwnerSummary>,
    pub artists: Vec<CoverArtistSummary>,
    pub descriptions: Vec<String>,
    pub sources: Vec<Source>,
}

#[derive(Debug, Serialize)]
pub struct DuplicateCoverItem {
    pub id: Uuid,
    pub match_kind: String,
    pub phash_dist: i16,
    pub dhash_dist: i16,
    pub color_dist: f32,
    pub ssim: Option<f32>,
    pub p02_ssim: Option<f32>,
    pub mae: Option<f32>,
    pub mean_chroma: Option<f32>,
    pub p98_chroma: Option<f32>,
    pub same_owner: bool,
    /// `"a"`, `"b"`, or `"tie"`.
    pub recommended: String,
    /// True when persisted 128×128 pixel metrics satisfy [`is_practically_identical`].
    pub identical: bool,
    /// `"a"` or `"b"` when `identical` is true, chosen by [`pick_identical_winner`].
    pub identical_winner: Option<String>,
    pub created_at: DateTime<Utc>,
    pub artists: Vec<CoverArtistSummary>,
    pub a: CoverBlobInfo,
    pub b: CoverBlobInfo,
}

#[derive(Debug, Serialize)]
pub struct DuplicateCoversPage {
    pub total: i64,
    pub identical_total: i64,
    pub recommended_total: i64,
    pub items: Vec<DuplicateCoverItem>,
}

#[derive(Debug, Default, Clone)]
pub struct ListOpenFilter<'a> {
    pub match_kind: Option<&'a str>,
    pub artist_id: Option<Uuid>,
    pub artist: Option<&'a str>,
    pub q: Option<&'a str>,
    pub sort_by_artist: bool,
}

fn recommend_side(pa: &ImagePrint, a_has_sources: bool, pb: &ImagePrint, b_has_sources: bool) -> &'static str {
    let score_a = quality_score(pa, a_has_sources);
    let score_b = quality_score(pb, b_has_sources);
    if (score_a - score_b).abs() < 2.0 {
        "tie"
    } else if score_a > score_b {
        "a"
    } else {
        "b"
    }
}

struct OpenPairRow {
    id: Uuid,
    blob_a: String,
    blob_b: String,
    match_kind: String,
    phash_dist: i16,
    dhash_dist: i16,
    color_dist: f32,
    ssim: Option<f32>,
    p02_ssim: Option<f32>,
    mae: Option<f32>,
    mean_chroma: Option<f32>,
    p98_chroma: Option<f32>,
    created_at: DateTime<Utc>,
    total: i64,
}

async fn blobs_for_artist_id(conn: &mut PgConnection, artist_id: Uuid) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar!(
        r#"
        SELECT c.blob_sha256 AS "blob_sha256!"
        FROM track_credits tc
        JOIN covers c ON c.track_id = tc.track_id AND c.trashed_at IS NULL
        WHERE tc.artist_id = $1
        UNION
        SELECT c.blob_sha256 AS "blob_sha256!"
        FROM album_credits ac
        JOIN covers c ON c.album_id = ac.album_id AND c.trashed_at IS NULL
        WHERE ac.artist_id = $1
        "#,
        artist_id,
    )
    .fetch_all(conn)
    .await
}

async fn blobs_for_artist_query(conn: &mut PgConnection, artist_q: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar!(
        r#"
        WITH matching_artists AS (
            SELECT ar.id
            FROM artists ar
            WHERE strpos(lower(ar.name), $1) > 0
            UNION
            SELECT aa.artist_id
            FROM artist_aliases aa
            JOIN artists ar ON ar.id = aa.artist_id
            WHERE strpos(lower(aa.alias), $1) > 0
        )
        SELECT c.blob_sha256 AS "blob_sha256!"
        FROM matching_artists ma
        JOIN track_credits tc ON tc.artist_id = ma.id
        JOIN covers c ON c.track_id = tc.track_id AND c.trashed_at IS NULL
        UNION
        SELECT c.blob_sha256 AS "blob_sha256!"
        FROM matching_artists ma
        JOIN album_credits ac ON ac.artist_id = ma.id
        JOIN covers c ON c.album_id = ac.album_id AND c.trashed_at IS NULL
        "#,
        artist_q,
    )
    .fetch_all(conn)
    .await
}

async fn blobs_for_text_query(conn: &mut PgConnection, text_q: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar!(
        r#"
        WITH matching_artists AS (
            SELECT ar.id
            FROM artists ar
            WHERE strpos(lower(ar.name), $1) > 0
            UNION
            SELECT aa.artist_id
            FROM artist_aliases aa
            JOIN artists ar ON ar.id = aa.artist_id
            WHERE strpos(lower(aa.alias), $1) > 0
        )
        SELECT c.blob_sha256 AS "blob_sha256!"
        FROM tracks t
        JOIN covers c ON c.track_id = t.id AND c.trashed_at IS NULL
        WHERE strpos(lower(t.title), $1) > 0
        UNION
        SELECT c.blob_sha256 AS "blob_sha256!"
        FROM albums al
        JOIN covers c ON c.album_id = al.id AND c.trashed_at IS NULL
        WHERE strpos(lower(al.title), $1) > 0
        UNION
        SELECT c.blob_sha256 AS "blob_sha256!"
        FROM matching_artists ma
        JOIN track_credits tc ON tc.artist_id = ma.id
        JOIN covers c ON c.track_id = tc.track_id AND c.trashed_at IS NULL
        UNION
        SELECT c.blob_sha256 AS "blob_sha256!"
        FROM matching_artists ma
        JOIN album_credits ac ON ac.artist_id = ma.id
        JOIN covers c ON c.album_id = ac.album_id AND c.trashed_at IS NULL
        "#,
        text_q,
    )
    .fetch_all(conn)
    .await
}

struct ResolvedFilterBlobs {
    artist_id_blobs: Option<Vec<String>>,
    artist_q_blobs: Option<Vec<String>>,
    text_q_blobs: Option<Vec<String>>,
}

/// Precomputes matching blob sets for any active artist/text filters once up front.
/// Returns `Ok(None)` when an active filter matches zero blobs.
async fn resolve_filter_blobs(
    conn: &mut PgConnection,
    filter: &ListOpenFilter<'_>,
) -> sqlx::Result<Option<ResolvedFilterBlobs>> {
    let artist_q = filter.artist.map(str::trim).filter(|s| !s.is_empty()).map(str::to_lowercase);
    let text_q = filter.q.map(str::trim).filter(|s| !s.is_empty()).map(str::to_lowercase);

    let artist_id_blobs = match filter.artist_id {
        Some(aid) => {
            let blobs = blobs_for_artist_id(&mut *conn, aid).await?;
            if blobs.is_empty() {
                return Ok(None);
            }
            Some(blobs)
        }
        None => None,
    };
    let artist_q_blobs = match artist_q.as_deref() {
        Some(q) => {
            let blobs = blobs_for_artist_query(&mut *conn, q).await?;
            if blobs.is_empty() {
                return Ok(None);
            }
            Some(blobs)
        }
        None => None,
    };
    let text_q_blobs = match text_q.as_deref() {
        Some(q) => {
            let blobs = blobs_for_text_query(&mut *conn, q).await?;
            if blobs.is_empty() {
                return Ok(None);
            }
            Some(blobs)
        }
        None => None,
    };

    Ok(Some(ResolvedFilterBlobs { artist_id_blobs, artist_q_blobs, text_q_blobs }))
}

async fn load_prints(conn: &mut PgConnection, shas: &[String]) -> sqlx::Result<HashMap<String, ImagePrint>> {
    if shas.is_empty() {
        return Ok(HashMap::new());
    }
    let prints = sqlx::query!(
        r#"
        SELECT blob_sha256, width, height, size_bytes, mime, phash, dhash, crop_phash,
               color_sig, bpp, jpeg_quality, chroma_subsampling, hf_ratio, effective_side,
               blockiness, likely_upscaled, has_jpeg_artifacts
        FROM cover_prints
        WHERE blob_sha256 = ANY($1)
        "#,
        shas
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut print_by_sha: HashMap<String, ImagePrint> = HashMap::with_capacity(prints.len());
    for r in prints {
        print_by_sha.insert(
            r.blob_sha256,
            ImagePrint {
                width: r.width as u32,
                height: r.height as u32,
                size_bytes: r.size_bytes as u64,
                mime: r.mime,
                phash: r.phash as u64,
                dhash: r.dhash as u64,
                crop_phash: r.crop_phash.map(|v| v as u64),
                color_sig: r.color_sig,
                bpp: r.bpp,
                jpeg_quality: r.jpeg_quality.map(|q| q as u8),
                chroma_subsampling: r.chroma_subsampling,
                hf_ratio: r.hf_ratio,
                effective_side: r.effective_side.map(|s| s as u32),
                blockiness: r.blockiness,
                likely_upscaled: r.likely_upscaled,
                has_jpeg_artifacts: r.has_jpeg_artifacts,
            },
        );
    }
    Ok(print_by_sha)
}

async fn load_sourced_blobs(conn: &mut PgConnection, shas: &[String]) -> sqlx::Result<HashSet<String>> {
    if shas.is_empty() {
        return Ok(HashSet::new());
    }
    let sourced: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT c.blob_sha256 FROM covers c JOIN sources s ON s.cover_id = c.id WHERE c.trashed_at IS NULL AND c.blob_sha256 = ANY($1)",
    )
    .bind(shas)
    .fetch_all(&mut *conn)
    .await?;
    Ok(sourced.into_iter().collect())
}

async fn load_blob_usage_counts(conn: &mut PgConnection, shas: &[String]) -> sqlx::Result<HashMap<String, u64>> {
    if shas.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT blob_sha256, COUNT(*) FROM covers WHERE trashed_at IS NULL AND blob_sha256 = ANY($1) GROUP BY blob_sha256",
    )
    .bind(shas)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(|(sha, n)| (sha, n.max(0) as u64)).collect())
}

async fn load_open_pairs_page(
    conn: &mut PgConnection,
    filter: &ListOpenFilter<'_>,
    blobs: &ResolvedFilterBlobs,
    limit: i64,
    offset: i64,
) -> sqlx::Result<Vec<OpenPairRow>> {
    sqlx::query_as!(
        OpenPairRow,
        r#"
            SELECT cd.id, cd.blob_a, cd.blob_b, cd.match_kind, cd.phash_dist, cd.dhash_dist, cd.color_dist,
                   cd.ssim, cd.p02_ssim, cd.mae, cd.mean_chroma, cd.p98_chroma, cd.created_at,
                   COUNT(*) OVER () AS "total!"
            FROM cover_duplicates cd
            WHERE cd.resolved_at IS NULL
              AND ($1::text IS NULL OR cd.match_kind = $1)
              AND ($2::text[] IS NULL OR cd.blob_a = ANY($2) OR cd.blob_b = ANY($2))
              AND ($3::text[] IS NULL OR cd.blob_a = ANY($3) OR cd.blob_b = ANY($3))
              AND ($4::text[] IS NULL OR cd.blob_a = ANY($4) OR cd.blob_b = ANY($4))
            ORDER BY
                cd.match_kind = 'visual_duplicate' DESC,
                cd.phash_dist ASC,
                cd.created_at DESC,
                cd.id ASC
            LIMIT $5 OFFSET $6
            "#,
        filter.match_kind,
        blobs.artist_id_blobs.as_deref(),
        blobs.artist_q_blobs.as_deref(),
        blobs.text_q_blobs.as_deref(),
        limit,
        offset,
    )
    .fetch_all(&mut *conn)
    .await
}

async fn load_matching_open_pairs(
    conn: &mut PgConnection,
    filter: &ListOpenFilter<'_>,
    blobs: &ResolvedFilterBlobs,
) -> sqlx::Result<Vec<OpenPairRow>> {
    load_open_pairs_page(&mut *conn, filter, blobs, i64::MAX, 0).await
}

async fn count_actionable(
    conn: &mut PgConnection,
    filter: &ListOpenFilter<'_>,
    blobs: &ResolvedFilterBlobs,
) -> sqlx::Result<(i64, i64)> {
    let all_pairs = load_matching_open_pairs(&mut *conn, filter, blobs).await?;
    if all_pairs.is_empty() {
        return Ok((0, 0));
    }
    let mut shas: Vec<String> = all_pairs.iter().flat_map(|p| [p.blob_a.clone(), p.blob_b.clone()]).collect();
    shas.sort();
    shas.dedup();
    let print_by_sha = load_prints(&mut *conn, &shas).await?;
    let sourced = load_sourced_blobs(&mut *conn, &shas).await?;

    let mut identical_total = 0i64;
    let mut recommended_total = 0i64;
    for pair in &all_pairs {
        let (Some(pa), Some(pb)) = (print_by_sha.get(&pair.blob_a), print_by_sha.get(&pair.blob_b)) else {
            continue;
        };
        if let (Some(ssim), Some(p02_ssim), Some(mae), Some(mean_chroma), Some(p98_chroma)) =
            (pair.ssim, pair.p02_ssim, pair.mae, pair.mean_chroma, pair.p98_chroma)
            && is_practically_identical(pa, pb, &PixelMetrics { ssim, p02_ssim, mae, mean_chroma, p98_chroma })
        {
            identical_total += 1;
        }
        let rec = recommend_side(pa, sourced.contains(&pair.blob_a), pb, sourced.contains(&pair.blob_b));
        if rec == "a" || rec == "b" {
            recommended_total += 1;
        }
    }
    Ok((identical_total, recommended_total))
}

/// Lists open duplicate cover pairs visible to the current user, with full quality
/// telemetry, usage counts, artists, comments, and sources for both sides, plus the total open count.
pub async fn list_open(
    conn: &mut PgConnection,
    limit: i64,
    offset: i64,
    filter: &ListOpenFilter<'_>,
) -> sqlx::Result<DuplicateCoversPage> {
    let Some(blobs) = resolve_filter_blobs(&mut *conn, filter).await? else {
        return Ok(DuplicateCoversPage { total: 0, identical_total: 0, recommended_total: 0, items: Vec::new() });
    };
    let artist_id_blobs = blobs.artist_id_blobs.as_deref();
    let artist_q_blobs = blobs.artist_q_blobs.as_deref();
    let text_q_blobs = blobs.text_q_blobs.as_deref();

    let pairs = if filter.sort_by_artist {
        // Compute the primary artist once per distinct involved blob rather than via a
        // per-pair LATERAL join, and split track/album credits so Postgres can use
        // indexed/hash joins against `artists` instead of a nested-loop Seq Scan.
        sqlx::query_as!(
            OpenPairRow,
            r#"
            WITH open_pairs AS (
                SELECT cd.id, cd.blob_a, cd.blob_b, cd.match_kind, cd.phash_dist, cd.dhash_dist, cd.color_dist,
                       cd.ssim, cd.p02_ssim, cd.mae, cd.mean_chroma, cd.p98_chroma, cd.created_at
                FROM cover_duplicates cd
                WHERE cd.resolved_at IS NULL
                  AND ($1::text IS NULL OR cd.match_kind = $1)
                  AND ($2::text[] IS NULL OR cd.blob_a = ANY($2) OR cd.blob_b = ANY($2))
                  AND ($3::text[] IS NULL OR cd.blob_a = ANY($3) OR cd.blob_b = ANY($3))
                  AND ($4::text[] IS NULL OR cd.blob_a = ANY($4) OR cd.blob_b = ANY($4))
            ),
            involved_blobs AS (
                SELECT blob_a AS blob_sha256 FROM open_pairs
                UNION
                SELECT blob_b AS blob_sha256 FROM open_pairs
            ),
            blob_credits AS (
                SELECT c.blob_sha256,
                       (tc.role <> 'primary') AS non_primary,
                       tc.position,
                       lower(ar.name) AS lower_name
                FROM involved_blobs ib
                JOIN covers c ON c.blob_sha256 = ib.blob_sha256 AND c.trashed_at IS NULL AND c.track_id IS NOT NULL
                JOIN track_credits tc ON tc.track_id = c.track_id
                JOIN artists ar ON ar.id = tc.artist_id
                UNION ALL
                SELECT c.blob_sha256,
                       (ac.role <> 'primary') AS non_primary,
                       ac.position,
                       lower(ar.name) AS lower_name
                FROM involved_blobs ib
                JOIN covers c ON c.blob_sha256 = ib.blob_sha256 AND c.trashed_at IS NULL AND c.album_id IS NOT NULL
                JOIN album_credits ac ON ac.album_id = c.album_id
                JOIN artists ar ON ar.id = ac.artist_id
            ),
            blob_primary_artist AS (
                SELECT DISTINCT ON (blob_sha256)
                       blob_sha256,
                       non_primary,
                       position,
                       lower_name
                FROM blob_credits
                ORDER BY blob_sha256, non_primary ASC, position ASC, lower_name ASC
            )
            SELECT op.id, op.blob_a, op.blob_b, op.match_kind, op.phash_dist, op.dhash_dist, op.color_dist,
                   op.ssim, op.p02_ssim, op.mae, op.mean_chroma, op.p98_chroma, op.created_at,
                   COUNT(*) OVER () AS "total!"
            FROM open_pairs op
            LEFT JOIN blob_primary_artist ba ON ba.blob_sha256 = op.blob_a
            LEFT JOIN blob_primary_artist bb ON bb.blob_sha256 = op.blob_b
            ORDER BY
                (ba.lower_name IS NULL AND bb.lower_name IS NULL) ASC,
                CASE
                    WHEN ba.lower_name IS NULL THEN COALESCE(bb.lower_name, '')
                    WHEN bb.lower_name IS NULL THEN ba.lower_name
                    WHEN (ba.non_primary, ba.position, ba.lower_name) <= (bb.non_primary, bb.position, bb.lower_name) THEN ba.lower_name
                    ELSE bb.lower_name
                END ASC,
                op.match_kind = 'visual_duplicate' DESC,
                op.phash_dist ASC,
                op.created_at DESC,
                op.id ASC
            LIMIT $5 OFFSET $6
            "#,
            filter.match_kind,
            artist_id_blobs,
            artist_q_blobs,
            text_q_blobs,
            limit,
            offset,
        )
        .fetch_all(&mut *conn)
        .await?
    } else {
        load_open_pairs_page(&mut *conn, filter, &blobs, limit, offset).await?
    };

    if pairs.is_empty() {
        let (total, identical_total, recommended_total) = if offset == 0 {
            (0, 0, 0)
        } else {
            let total = sqlx::query_scalar!(
                r#"
                SELECT COUNT(*) AS "count!"
                FROM cover_duplicates cd
                WHERE cd.resolved_at IS NULL
                  AND ($1::text IS NULL OR cd.match_kind = $1)
                  AND ($2::text[] IS NULL OR cd.blob_a = ANY($2) OR cd.blob_b = ANY($2))
                  AND ($3::text[] IS NULL OR cd.blob_a = ANY($3) OR cd.blob_b = ANY($3))
                  AND ($4::text[] IS NULL OR cd.blob_a = ANY($4) OR cd.blob_b = ANY($4))
                "#,
                filter.match_kind,
                artist_id_blobs,
                artist_q_blobs,
                text_q_blobs,
            )
            .fetch_one(&mut *conn)
            .await?;
            let (id_t, rec_t) = count_actionable(&mut *conn, filter, &blobs).await?;
            (total, id_t, rec_t)
        };
        return Ok(DuplicateCoversPage { total, identical_total, recommended_total, items: Vec::new() });
    }

    let total = pairs[0].total;
    let (identical_total, recommended_total) = count_actionable(&mut *conn, filter, &blobs).await?;

    let mut shas: Vec<String> = pairs.iter().flat_map(|p| [p.blob_a.clone(), p.blob_b.clone()]).collect();
    shas.sort();
    shas.dedup();

    // Load prints for all involved blobs.
    let print_by_sha = load_prints(&mut *conn, &shas).await?;

    // Load all live cover rows for these blobs (respecting RLS).
    let covers = sqlx::query!(
        r#"
        SELECT c.id, c.blob_sha256, c.track_id, c.album_id, c.description,
               t.title AS "track_title?", al.title AS "album_title?"
        FROM covers c
        LEFT JOIN tracks t ON t.id = c.track_id
        LEFT JOIN albums al ON al.id = c.album_id
        WHERE c.blob_sha256 = ANY($1) AND c.trashed_at IS NULL
        ORDER BY c.id
        "#,
        &shas
    )
    .fetch_all(&mut *conn)
    .await?;

    let cover_ids: Vec<Uuid> = covers.iter().map(|c| c.id).collect();
    let mut sources_by_cover = super::sources::list_for_covers(conn, &cover_ids).await?;

    // Load artists credited on all involved tracks and albums (primary artists first).
    let mut track_ids: Vec<Uuid> = covers.iter().filter_map(|c| c.track_id).collect();
    track_ids.sort();
    track_ids.dedup();
    let mut album_ids: Vec<Uuid> = covers.iter().filter_map(|c| c.album_id).collect();
    album_ids.sort();
    album_ids.dedup();

    let credit_rows = sqlx::query!(
        r#"
        SELECT tc.track_id AS "owner_id!", ar.id AS "artist_id!", ar.name AS "name!",
               (tc.role = 'primary') AS "is_primary!", tc.position AS "position!"
        FROM track_credits tc
        JOIN artists ar ON ar.id = tc.artist_id
        WHERE tc.track_id = ANY($1)
        UNION ALL
        SELECT ac.album_id AS "owner_id!", ar.id AS "artist_id!", ar.name AS "name!",
               (ac.role = 'primary') AS "is_primary!", ac.position AS "position!"
        FROM album_credits ac
        JOIN artists ar ON ar.id = ac.artist_id
        WHERE ac.album_id = ANY($2)
        ORDER BY 4 DESC, 5 ASC, 3 ASC
        "#,
        &track_ids,
        &album_ids,
    )
    .fetch_all(&mut *conn)
    .await?;

    let mut artists_by_owner: HashMap<Uuid, Vec<CoverArtistSummary>> = HashMap::new();
    for r in credit_rows {
        let entry = artists_by_owner.entry(r.owner_id).or_default();
        if !entry.iter().any(|a| a.id == r.artist_id) {
            entry.push(CoverArtistSummary { id: r.artist_id, name: r.name });
        }
    }

    struct BlobAgg {
        track_count: i64,
        album_count: i64,
        owners: HashSet<Uuid>,
        sample_owners: Vec<CoverOwnerSummary>,
        artists: Vec<CoverArtistSummary>,
        descriptions: Vec<String>,
        sources: Vec<Source>,
    }
    let mut agg_by_sha: HashMap<String, BlobAgg> = HashMap::new();
    for c in covers {
        let agg = agg_by_sha.entry(c.blob_sha256).or_insert_with(|| BlobAgg {
            track_count: 0,
            album_count: 0,
            owners: HashSet::new(),
            sample_owners: Vec::new(),
            artists: Vec::new(),
            descriptions: Vec::new(),
            sources: Vec::new(),
        });
        let owner_id = if let Some(tid) = c.track_id {
            agg.track_count += 1;
            agg.owners.insert(tid);
            if agg.sample_owners.len() < 5 {
                agg.sample_owners.push(CoverOwnerSummary {
                    kind: "track".to_string(),
                    id: tid,
                    title: c.track_title.unwrap_or_default(),
                });
            }
            Some(tid)
        } else if let Some(aid) = c.album_id {
            agg.album_count += 1;
            agg.owners.insert(aid);
            if agg.sample_owners.len() < 5 {
                agg.sample_owners.push(CoverOwnerSummary {
                    kind: "album".to_string(),
                    id: aid,
                    title: c.album_title.unwrap_or_default(),
                });
            }
            Some(aid)
        } else {
            None
        };
        if let Some(oid) = owner_id
            && let Some(owner_artists) = artists_by_owner.get(&oid)
        {
            for ar in owner_artists {
                if !agg.artists.iter().any(|e| e.id == ar.id) {
                    agg.artists.push(ar.clone());
                }
            }
        }
        if let Some(desc) = c.description
            && !agg.descriptions.contains(&desc)
        {
            agg.descriptions.push(desc);
        }
        if let Some(srcs) = sources_by_cover.remove(&c.id) {
            for s in srcs {
                let dup = agg.sources.iter().any(|e| {
                    e.platform == s.platform && e.external_id == s.external_id && e.external_id.is_some()
                });
                if !dup {
                    agg.sources.push(s);
                }
            }
        }
    }

    let build_info = |sha: &str, p: &ImagePrint, agg: Option<&BlobAgg>| CoverBlobInfo {
        blob_sha256: sha.to_string(),
        width: p.width as i32,
        height: p.height as i32,
        size_bytes: p.size_bytes as i64,
        mime: p.mime.clone(),
        bpp: p.bpp,
        jpeg_quality: p.jpeg_quality.map(|q| q as i16),
        chroma_subsampling: p.chroma_subsampling.clone(),
        hf_ratio: p.hf_ratio,
        effective_side: p.effective_side.map(|s| s as i32),
        blockiness: p.blockiness,
        likely_upscaled: p.likely_upscaled,
        has_jpeg_artifacts: p.has_jpeg_artifacts,
        track_count: agg.map_or(0, |a| a.track_count),
        album_count: agg.map_or(0, |a| a.album_count),
        sample_owners: agg.map_or_else(Vec::new, |a| a.sample_owners.clone()),
        artists: agg.map_or_else(Vec::new, |a| a.artists.clone()),
        descriptions: agg.map_or_else(Vec::new, |a| a.descriptions.clone()),
        sources: agg.map_or_else(Vec::new, |a| a.sources.clone()),
    };

    let mut out = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let (Some(pa), Some(pb)) = (print_by_sha.get(&pair.blob_a), print_by_sha.get(&pair.blob_b)) else {
            continue;
        };
        let agg_a = agg_by_sha.get(&pair.blob_a);
        let agg_b = agg_by_sha.get(&pair.blob_b);
        let same_owner = match (agg_a, agg_b) {
            (Some(aa), Some(ab)) => aa.owners.iter().any(|id| ab.owners.contains(id)),
            _ => false,
        };
        let recommended = recommend_side(
            pa,
            agg_a.is_some_and(|a| !a.sources.is_empty()),
            pb,
            agg_b.is_some_and(|b| !b.sources.is_empty()),
        )
        .to_string();

        let identical = match (pair.ssim, pair.p02_ssim, pair.mae, pair.mean_chroma, pair.p98_chroma) {
            (Some(ssim), Some(p02_ssim), Some(mae), Some(mean_chroma), Some(p98_chroma)) => {
                is_practically_identical(pa, pb, &PixelMetrics { ssim, p02_ssim, mae, mean_chroma, p98_chroma })
            }
            _ => false,
        };
        let identical_winner = if identical {
            let a_uses = agg_a.map_or(0, |a| (a.track_count + a.album_count) as u64);
            let b_uses = agg_b.map_or(0, |b| (b.track_count + b.album_count) as u64);
            let side = match pick_identical_winner(pa, a_uses, pb, b_uses) {
                std::cmp::Ordering::Less => "b",
                std::cmp::Ordering::Greater | std::cmp::Ordering::Equal => "a",
            };
            Some(side.to_string())
        } else {
            None
        };

        let mut pair_artists = Vec::new();
        for agg in [agg_a, agg_b].into_iter().flatten() {
            for ar in &agg.artists {
                if !pair_artists.iter().any(|e: &CoverArtistSummary| e.id == ar.id) {
                    pair_artists.push(ar.clone());
                }
            }
        }

        out.push(DuplicateCoverItem {
            id: pair.id,
            match_kind: pair.match_kind,
            phash_dist: pair.phash_dist,
            dhash_dist: pair.dhash_dist,
            color_dist: pair.color_dist,
            ssim: pair.ssim,
            p02_ssim: pair.p02_ssim,
            mae: pair.mae,
            mean_chroma: pair.mean_chroma,
            p98_chroma: pair.p98_chroma,
            same_owner,
            recommended,
            identical,
            identical_winner,
            created_at: pair.created_at,
            artists: pair_artists,
            a: build_info(&pair.blob_a, pa, agg_a),
            b: build_info(&pair.blob_b, pb, agg_b),
        });
    }
    Ok(DuplicateCoversPage { total, identical_total, recommended_total, items: out })
}

/// Marks a duplicate cover pair as not duplicates so future sweeps skip it.
pub async fn dismiss(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<bool> {
    let res = sqlx::query!(
        r#"
        UPDATE cover_duplicates
        SET resolved_at = now(), resolved_by = current_app_user(), resolution = 'dismissed'
        WHERE id = $1 AND resolved_at IS NULL
        "#,
        id
    )
    .execute(conn)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Marks multiple open duplicate cover pairs as not duplicates in one query.
pub async fn bulk_dismiss(conn: &mut PgConnection, ids: &[Uuid]) -> sqlx::Result<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    let res = sqlx::query!(
        r#"
        UPDATE cover_duplicates
        SET resolved_at = now(), resolved_by = current_app_user(), resolution = 'dismissed'
        WHERE id = ANY($1) AND resolved_at IS NULL
        "#,
        ids
    )
    .execute(conn)
    .await?;
    Ok(res.rows_affected() as usize)
}

#[derive(Debug)]
pub struct BulkMergeSpec {
    pub id: Uuid,
    /// Explicit winner blob SHA-256. When `None`, the server computes the recommended side
    /// and skips ties.
    pub winner_sha256: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct BulkMergeFailure {
    pub id: Uuid,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct BulkMergeCoverOutcome {
    pub merged: Vec<MergeCoverOutcome>,
    pub skipped: usize,
    pub failed: Vec<BulkMergeFailure>,
}

/// Merges a batch of open duplicate cover pairs in order.
///
/// Pairs that are already resolved (including those auto-resolved by an earlier merge in
/// the same batch) or have a tie recommendation when no explicit winner was provided are
/// counted as `skipped` rather than failing the batch.
pub async fn bulk_merge(
    conn: &mut PgConnection,
    items: &[BulkMergeSpec],
) -> anyhow::Result<BulkMergeCoverOutcome> {
    let mut merged = Vec::new();
    let mut skipped = 0usize;
    let mut failed = Vec::new();

    for item in items {
        let Some(pair) = sqlx::query!(
            "SELECT id, blob_a, blob_b FROM cover_duplicates WHERE id = $1 AND resolved_at IS NULL FOR UPDATE",
            item.id
        )
        .fetch_optional(&mut *conn)
        .await?
        else {
            skipped += 1;
            continue;
        };

        let winner_sha256 = match item.winner_sha256.as_deref() {
            Some(sha) => {
                if sha != pair.blob_a && sha != pair.blob_b {
                    failed.push(BulkMergeFailure {
                        id: item.id,
                        error: "winner_sha256 must be one of the pair's two blobs".to_string(),
                    });
                    continue;
                }
                sha.to_string()
            }
            None => {
                let prints = sqlx::query!(
                    r#"
                    SELECT blob_sha256, width, height, size_bytes, mime, phash, dhash, crop_phash,
                           color_sig, bpp, jpeg_quality, chroma_subsampling, hf_ratio, effective_side,
                           blockiness, likely_upscaled, has_jpeg_artifacts
                    FROM cover_prints
                    WHERE blob_sha256 IN ($1, $2)
                    "#,
                    pair.blob_a,
                    pair.blob_b,
                )
                .fetch_all(&mut *conn)
                .await?;
                let mut by_sha: HashMap<String, ImagePrint> = HashMap::new();
                for r in prints {
                    by_sha.insert(
                        r.blob_sha256,
                        ImagePrint {
                            width: r.width as u32,
                            height: r.height as u32,
                            size_bytes: r.size_bytes as u64,
                            mime: r.mime,
                            phash: r.phash as u64,
                            dhash: r.dhash as u64,
                            crop_phash: r.crop_phash.map(|v| v as u64),
                            color_sig: r.color_sig,
                            bpp: r.bpp,
                            jpeg_quality: r.jpeg_quality.map(|q| q as u8),
                            chroma_subsampling: r.chroma_subsampling,
                            hf_ratio: r.hf_ratio,
                            effective_side: r.effective_side.map(|s| s as u32),
                            blockiness: r.blockiness,
                            likely_upscaled: r.likely_upscaled,
                            has_jpeg_artifacts: r.has_jpeg_artifacts,
                        },
                    );
                }
                let (Some(pa), Some(pb)) = (by_sha.get(&pair.blob_a), by_sha.get(&pair.blob_b)) else {
                    skipped += 1;
                    continue;
                };
                let sourced = sqlx::query_scalar!(
                    r#"
                    SELECT DISTINCT c.blob_sha256
                    FROM covers c
                    JOIN sources s ON s.cover_id = c.id
                    WHERE c.trashed_at IS NULL AND c.blob_sha256 IN ($1, $2)
                    "#,
                    pair.blob_a,
                    pair.blob_b,
                )
                .fetch_all(&mut *conn)
                .await?;
                let a_has_sources = sourced.iter().any(|s| s == &pair.blob_a);
                let b_has_sources = sourced.iter().any(|s| s == &pair.blob_b);
                match recommend_side(pa, a_has_sources, pb, b_has_sources) {
                    "a" => pair.blob_a.clone(),
                    "b" => pair.blob_b.clone(),
                    _ => {
                        skipped += 1;
                        continue;
                    }
                }
            }
        };

        let outcome = merge(&mut *conn, item.id, &winner_sha256, item.description.as_deref()).await?;
        merged.push(outcome);
    }

    Ok(BulkMergeCoverOutcome { merged, skipped, failed })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkMergeMode {
    /// Merge every matching open pair where [`is_practically_identical`] is true,
    /// choosing the winner with [`pick_identical_winner`].
    Identical,
    /// Merge every matching open pair where [`recommend_side`] picks `"a"` or `"b"`,
    /// skipping ties.
    Recommended,
}

#[derive(Debug, Serialize)]
pub struct BulkMergeAllOutcome {
    pub merged: usize,
    pub auto_resolved: usize,
    pub skipped: usize,
    pub updated_covers: usize,
    pub trashed_covers: usize,
}

/// Merges all open duplicate cover pairs matching `filter` according to `mode` in one pass.
///
/// Tracks loser blobs resolved during this pass so pairs that were auto-resolved by an
/// earlier merge in the same batch are skipped without extra lock queries. Ties (for
/// `Recommended`), non-identical pairs (for `Identical`), and pairs missing prints are
/// counted in `skipped`.
pub async fn bulk_merge_all(
    conn: &mut PgConnection,
    mode: BulkMergeMode,
    filter: &ListOpenFilter<'_>,
) -> anyhow::Result<BulkMergeAllOutcome> {
    let Some(blobs) = resolve_filter_blobs(&mut *conn, filter).await? else {
        return Ok(BulkMergeAllOutcome {
            merged: 0,
            auto_resolved: 0,
            skipped: 0,
            updated_covers: 0,
            trashed_covers: 0,
        });
    };

    let pairs = load_matching_open_pairs(&mut *conn, filter, &blobs).await?;
    if pairs.is_empty() {
        return Ok(BulkMergeAllOutcome {
            merged: 0,
            auto_resolved: 0,
            skipped: 0,
            updated_covers: 0,
            trashed_covers: 0,
        });
    }

    let mut shas: Vec<String> = pairs.iter().flat_map(|p| [p.blob_a.clone(), p.blob_b.clone()]).collect();
    shas.sort();
    shas.dedup();

    let print_by_sha = load_prints(&mut *conn, &shas).await?;
    let usage_by_sha = match mode {
        BulkMergeMode::Identical => load_blob_usage_counts(&mut *conn, &shas).await?,
        BulkMergeMode::Recommended => HashMap::new(),
    };
    let sourced_blobs = match mode {
        BulkMergeMode::Identical => HashSet::new(),
        BulkMergeMode::Recommended => load_sourced_blobs(&mut *conn, &shas).await?,
    };

    let mut resolved_losers: HashSet<String> = HashSet::new();
    let mut merged = 0usize;
    let mut auto_resolved = 0usize;
    let mut skipped = 0usize;
    let mut updated_covers = 0usize;
    let mut trashed_covers = 0usize;

    for pair in pairs {
        if resolved_losers.contains(&pair.blob_a) || resolved_losers.contains(&pair.blob_b) {
            continue;
        }
        let (Some(pa), Some(pb)) = (print_by_sha.get(&pair.blob_a), print_by_sha.get(&pair.blob_b)) else {
            skipped += 1;
            continue;
        };

        let winner_sha256 = match mode {
            BulkMergeMode::Identical => {
                let (Some(ssim), Some(p02_ssim), Some(mae), Some(mean_chroma), Some(p98_chroma)) =
                    (pair.ssim, pair.p02_ssim, pair.mae, pair.mean_chroma, pair.p98_chroma)
                else {
                    skipped += 1;
                    continue;
                };
                if !is_practically_identical(pa, pb, &PixelMetrics { ssim, p02_ssim, mae, mean_chroma, p98_chroma }) {
                    skipped += 1;
                    continue;
                }
                let a_uses = usage_by_sha.get(&pair.blob_a).copied().unwrap_or(0);
                let b_uses = usage_by_sha.get(&pair.blob_b).copied().unwrap_or(0);
                match pick_identical_winner(pa, a_uses, pb, b_uses) {
                    std::cmp::Ordering::Less => &pair.blob_b,
                    std::cmp::Ordering::Greater | std::cmp::Ordering::Equal => &pair.blob_a,
                }
            }
            BulkMergeMode::Recommended => {
                let a_has_sources = sourced_blobs.contains(&pair.blob_a);
                let b_has_sources = sourced_blobs.contains(&pair.blob_b);
                match recommend_side(pa, a_has_sources, pb, b_has_sources) {
                    "a" => &pair.blob_a,
                    "b" => &pair.blob_b,
                    _ => {
                        skipped += 1;
                        continue;
                    }
                }
            }
        };

        match merge(&mut *conn, pair.id, winner_sha256, None).await {
            Ok(outcome) => {
                resolved_losers.insert(outcome.loser_sha256);
                merged += 1;
                auto_resolved += outcome.auto_resolved;
                updated_covers += outcome.updated_covers;
                trashed_covers += outcome.trashed_covers;
            }
            Err(err) => {
                if matches!(err.downcast_ref::<EditRejected>(), Some(EditRejected::NotFound(_))) {
                    skipped += 1;
                } else {
                    return Err(err);
                }
            }
        }
    }

    Ok(BulkMergeAllOutcome { merged, auto_resolved, skipped, updated_covers, trashed_covers })
}

#[derive(Debug, Serialize)]
pub struct MergeCoverOutcome {
    pub merge_id: Uuid,
    pub winner_sha256: String,
    pub loser_sha256: String,
    pub updated_covers: usize,
    pub trashed_covers: usize,
    pub auto_resolved: usize,
}

/// Merges `loser_sha256` into `winner_sha256` for an open duplicate cover pair.
///
/// For owners that already have both blobs, transfers sources/description/position and
/// trashes the loser cover. For owners that only have the loser blob, updates their cover
/// row in place to point at the winner blob while keeping its id, position, comment, and
/// sources. Records an audit row in `cover_merges`.
pub async fn merge(
    conn: &mut PgConnection,
    id: Uuid,
    winner_sha256: &str,
    description_override: Option<&str>,
) -> anyhow::Result<MergeCoverOutcome> {
    let Some(pair) = sqlx::query!(
        "SELECT id, blob_a, blob_b FROM cover_duplicates WHERE id = $1 AND resolved_at IS NULL FOR UPDATE",
        id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Err(EditRejected::NotFound("duplicate cover pair").into());
    };

    let loser_sha256 = if winner_sha256 == pair.blob_a {
        pair.blob_b.clone()
    } else if winner_sha256 == pair.blob_b {
        pair.blob_a.clone()
    } else {
        return Err(EditRejected::Invalid("winner_sha256 must be one of the pair's two blobs".into()).into());
    };

    // Determine winner metadata from `cover_prints` (fallback to any live cover row).
    let winner_meta = sqlx::query!(
        "SELECT mime, width, height FROM cover_prints WHERE blob_sha256 = $1",
        winner_sha256
    )
    .fetch_optional(&mut *conn)
    .await?;
    let (winner_mime, winner_width, winner_height) = match winner_meta {
        Some(m) => (Some(m.mime), Some(m.width), Some(m.height)),
        None => {
            let row = sqlx::query!(
                "SELECT mime, width, height FROM covers WHERE blob_sha256 = $1 AND trashed_at IS NULL LIMIT 1",
                winner_sha256
            )
            .fetch_optional(&mut *conn)
            .await?;
            match row {
                Some(r) => (r.mime, r.width, r.height),
                None => (None, None, None),
            }
        }
    };

    let cleaned_override = description_override.map(str::trim).filter(|s| !s.is_empty());

    let losers = sqlx::query!(
        r#"
        SELECT id, track_id, album_id, mime, width, height, position, description
        FROM covers
        WHERE blob_sha256 = $1 AND trashed_at IS NULL
        ORDER BY id
        FOR UPDATE
        "#,
        loser_sha256
    )
    .fetch_all(&mut *conn)
    .await?;

    let mut updated_ids = Vec::new();
    let mut trashed_ids = Vec::new();

    for loser in losers {
        let owner_id = loser.track_id.or(loser.album_id);
        let existing_winner = if let Some(oid) = owner_id {
            sqlx::query!(
                r#"
                SELECT id, position, description FROM covers
                WHERE (track_id = $1 OR album_id = $1) AND blob_sha256 = $2 AND trashed_at IS NULL
                LIMIT 1
                "#,
                oid,
                winner_sha256
            )
            .fetch_optional(&mut *conn)
            .await?
        } else {
            None
        };

        if let Some(win) = existing_winner {
            // Same owner has both: carry over sources, description, and earlier position, then trash loser.
            super::sources::move_all(conn, SourceOwner::Cover(loser.id), SourceOwner::Cover(win.id)).await?;
            if let Some(desc) = cleaned_override {
                super::covers::set_description(conn, win.id, Some(desc)).await?;
            } else if win.description.is_none()
                && let Some(desc) = loser.description.as_deref()
            {
                super::covers::set_description(conn, win.id, Some(desc)).await?;
            }
            if loser.position < win.position {
                sqlx::query!("UPDATE covers SET position = $2 WHERE id = $1", win.id, loser.position)
                    .execute(&mut *conn)
                    .await?;
            }
            super::covers::trash(conn, loser.id).await?;
            trashed_ids.push(loser.id);
        } else {
            // Owner only had loser: upgrade blob in place, keeping id, position, description, sources.
            sqlx::query!(
                r#"
                UPDATE covers
                SET blob_sha256 = $2, mime = $3, width = $4, height = $5,
                    description = COALESCE($6, description)
                WHERE id = $1
                "#,
                loser.id,
                winner_sha256,
                winner_mime,
                winner_width,
                winner_height,
                cleaned_override,
            )
            .execute(&mut *conn)
            .await?;
            updated_ids.push(loser.id);
        }
    }

    let details = json!({
        "duplicate_id": id,
        "updated_cover_ids": updated_ids,
        "trashed_cover_ids": trashed_ids,
    });

    // Resolve this pair and any other open pairs referencing the loser blob. Run under
    // `as_system` because trashing/updating the loser cover above removes it from the
    // `cover_duplicates` RLS policy's live-cover check.
    let system = super::as_system(conn).await?;
    sqlx::query!(
        r#"
        UPDATE cover_duplicates
        SET resolved_at = now(), resolved_by = current_app_user(), resolution = 'merged', winner_sha256 = $2
        WHERE id = $1
        "#,
        id,
        winner_sha256
    )
    .execute(&mut *conn)
    .await?;

    let auto_res = sqlx::query!(
        r#"
        UPDATE cover_duplicates
        SET resolved_at = now(), resolution = 'auto_resolved', winner_sha256 = $2
        WHERE resolved_at IS NULL AND (blob_a = $1 OR blob_b = $1)
        "#,
        loser_sha256,
        winner_sha256
    )
    .execute(&mut *conn)
    .await?;
    let auto_resolved = auto_res.rows_affected() as usize;

    let merge_id = sqlx::query_scalar!(
        r#"
        INSERT INTO cover_merges (winner_sha256, loser_sha256, details, merged_by)
        VALUES ($1, $2, $3, current_app_user())
        RETURNING id
        "#,
        winner_sha256,
        loser_sha256,
        details
    )
    .fetch_one(&mut *conn)
    .await?;
    system.end(conn).await?;

    Ok(MergeCoverOutcome {
        merge_id,
        winner_sha256: winner_sha256.to_string(),
        loser_sha256,
        updated_covers: updated_ids.len(),
        trashed_covers: trashed_ids.len(),
        auto_resolved,
    })
}

#[cfg(test)]
mod tests {
    use acetate_imageprint::{ImageMatch, ImagePrint, MatchKind};
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    use super::*;
    use crate::db;
    use crate::db::covers::{CoverOwner, NewCover};
    use crate::db::rls_tests::setup;

    fn make_print(width: u32, size_bytes: u64, likely_upscaled: bool) -> ImagePrint {
        ImagePrint {
            width,
            height: width,
            size_bytes,
            mime: "image/jpeg".to_string(),
            phash: 12345,
            dhash: 67890,
            crop_phash: None,
            color_sig: vec![0u8; 24],
            bpp: 1.5,
            jpeg_quality: Some(92),
            chroma_subsampling: Some("4:4:4".to_string()),
            hf_ratio: 0.4,
            effective_side: Some(width),
            blockiness: 0.05,
            likely_upscaled,
            has_jpeg_artifacts: false,
        }
    }

    fn make_sha(tag: u8) -> String {
        format!("{:064x}", tag)
    }

    #[sqlx::test]
    async fn list_open_filters_and_sorts_by_artist(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
        let lib = setup(connect).await?;
        // lib.v has artist `Both`, lib.h has artists `X` and `Both`.
        // Give lib.v a pair (sha 1, 2) and give a new track by `X` only a pair (sha 3, 4).
        let (s1, s2, s3, s4) = (make_sha(1), make_sha(2), make_sha(3), make_sha(4));

        let mut tx = db::begin(&lib.owner, None).await?;
        let x_album = db::revisions::create_album(
            &mut tx,
            &crate::model::AlbumData {
                title: "Solo X Album".into(),
                credits: vec![crate::model::Credit { artist_id: lib.x, role: "primary".into(), alias_id: None }],
                ..Default::default()
            },
            db::revisions::Source::Import,
            "test",
        )
        .await?;

        for (owner, sha) in [
            (CoverOwner::Track(lib.v), &s1),
            (CoverOwner::Track(lib.v), &s2),
            (CoverOwner::Album(x_album), &s3),
            (CoverOwner::Album(x_album), &s4),
        ] {
            db::covers::add(
                &mut tx,
                owner,
                &NewCover {
                    blob_sha256: sha,
                    mime: Some("image/jpeg"),
                    width: Some(1000),
                    height: Some(1000),
                    source: "upload",
                    description: None,
                },
            )
            .await?;
        }
        upsert_print(&mut tx, &s1, &make_print(1500, 400_000, false)).await?;
        upsert_print(&mut tx, &s2, &make_print(600, 80_000, false)).await?;
        upsert_print(&mut tx, &s3, &make_print(1200, 300_000, false)).await?;
        upsert_print(&mut tx, &s4, &make_print(500, 50_000, false)).await?;

        let m = ImageMatch {
            kind: MatchKind::VisualDuplicate,
            phash_dist: 1,
            dhash_dist: 1,
            color_dist: 0.5,
            pixel_metrics: None,
        };
        record_duplicate(&mut tx, &s1, &s2, &m).await?;
        record_duplicate(&mut tx, &s3, &s4, &m).await?;
        tx.commit().await?;

        let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
        // Unfiltered returns both pairs, with artists populated.
        let all = list_open(&mut tx, 50, 0, &ListOpenFilter::default()).await?;
        assert_eq!(all.total, 2);
        assert_eq!(all.items.len(), 2);

        // Filter by artist_id = lib.x returns only the X pair.
        let by_id = list_open(&mut tx, 50, 0, &ListOpenFilter { artist_id: Some(lib.x), ..Default::default() }).await?;
        assert_eq!(by_id.total, 1);
        assert_eq!(by_id.items[0].artists.len(), 1);
        assert_eq!(by_id.items[0].artists[0].id, lib.x);

        // Filter by artist name substring ("both").
        let by_name = list_open(&mut tx, 50, 0, &ListOpenFilter { artist: Some("both"), ..Default::default() }).await?;
        assert_eq!(by_name.total, 1);
        assert_eq!(by_name.items[0].artists[0].id, lib.both);

        // Filter by general q matching track title ("solo x").
        let by_q = list_open(&mut tx, 50, 0, &ListOpenFilter { q: Some("solo x"), ..Default::default() }).await?;
        assert_eq!(by_q.total, 1);
        assert_eq!(by_q.items[0].artists[0].id, lib.x);

        // Sort by artist puts "Both" before "X".
        let sorted = list_open(&mut tx, 50, 0, &ListOpenFilter { sort_by_artist: true, ..Default::default() }).await?;
        assert_eq!(sorted.total, 2);
        assert_eq!(sorted.items.len(), 2);
        assert_eq!(sorted.items[0].artists[0].id, lib.both);
        assert_eq!(sorted.items[1].artists[0].id, lib.x);

        // Pagination preserves `total` both within bounds and past the end.
        let page2 = list_open(&mut tx, 1, 1, &ListOpenFilter { sort_by_artist: true, ..Default::default() }).await?;
        assert_eq!(page2.total, 2);
        assert_eq!(page2.items.len(), 1);
        assert_eq!(page2.items[0].artists[0].id, lib.x);

        let past_end = list_open(&mut tx, 50, 10, &ListOpenFilter { sort_by_artist: true, ..Default::default() }).await?;
        assert_eq!(past_end.total, 2);
        assert!(past_end.items.is_empty());

        // Non-matching filter returns empty page with total 0.
        let none = list_open(&mut tx, 50, 0, &ListOpenFilter { artist: Some("nonexistent"), ..Default::default() }).await?;
        assert_eq!(none.total, 0);
        assert!(none.items.is_empty());
        Ok(())
    }

    #[sqlx::test]
    async fn bulk_merge_and_dismiss_handle_recommendations_ties_and_auto_resolved(
        _: PgPoolOptions,
        connect: PgConnectOptions,
    ) -> anyhow::Result<()> {
        let lib = setup(connect).await?;
        let (s1, s2, s3, s4, s5) = (make_sha(10), make_sha(11), make_sha(12), make_sha(13), make_sha(14));

        let mut tx = db::begin(&lib.owner, None).await?;
        for sha in [&s1, &s2, &s3, &s4, &s5] {
            db::covers::add(
                &mut tx,
                CoverOwner::Track(lib.v),
                &NewCover {
                    blob_sha256: sha,
                    mime: Some("image/jpeg"),
                    width: Some(1000),
                    height: Some(1000),
                    source: "upload",
                    description: None,
                },
            )
            .await?;
        }
        // s1 (high res) clearly beats s2 (low res); s3 and s4 are identical quality (tie); s5 pairs with s2 (will auto-resolve).
        upsert_print(&mut tx, &s1, &make_print(1600, 500_000, false)).await?;
        upsert_print(&mut tx, &s2, &make_print(500, 40_000, false)).await?;
        upsert_print(&mut tx, &s3, &make_print(1000, 200_000, false)).await?;
        upsert_print(&mut tx, &s4, &make_print(1000, 200_000, false)).await?;
        upsert_print(&mut tx, &s5, &make_print(400, 30_000, false)).await?;

        let m = ImageMatch {
            kind: MatchKind::VisualDuplicate,
            phash_dist: 1,
            dhash_dist: 1,
            color_dist: 0.5,
            pixel_metrics: None,
        };
        record_duplicate(&mut tx, &s1, &s2, &m).await?;
        record_duplicate(&mut tx, &s2, &s5, &m).await?;
        record_duplicate(&mut tx, &s3, &s4, &m).await?;
        tx.commit().await?;

        let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
        let page = list_open(&mut tx, 50, 0, &ListOpenFilter::default()).await?;
        assert_eq!(page.total, 3);
        let id_12 = page.items.iter().find(|i| i.a.blob_sha256 == s1 && i.b.blob_sha256 == s2).unwrap().id;
        let id_25 = page.items.iter().find(|i| i.a.blob_sha256 == s2 && i.b.blob_sha256 == s5).unwrap().id;
        let id_34 = page.items.iter().find(|i| i.a.blob_sha256 == s3 && i.b.blob_sha256 == s4).unwrap().id;

        let out = bulk_merge(
            &mut tx,
            &[
                // Recommended winner (s1 beats s2), which also auto-resolves id_25.
                BulkMergeSpec { id: id_12, winner_sha256: None, description: None },
                // Already auto-resolved by id_12 -> skipped.
                BulkMergeSpec { id: id_25, winner_sha256: None, description: None },
                // Tie with no explicit winner -> skipped.
                BulkMergeSpec { id: id_34, winner_sha256: None, description: None },
            ],
        )
        .await?;
        assert_eq!(out.merged.len(), 1);
        assert_eq!(out.merged[0].winner_sha256, s1);
        assert_eq!(out.merged[0].loser_sha256, s2);
        assert_eq!(out.merged[0].auto_resolved, 1);
        assert_eq!(out.skipped, 2);
        assert!(out.failed.is_empty());

        // Bulk dismiss the remaining tie pair (and an already-resolved id).
        let dismissed = bulk_dismiss(&mut tx, &[id_34, id_12]).await?;
        assert_eq!(dismissed, 1);
        tx.commit().await?;

        let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
        let after = list_open(&mut tx, 50, 0, &ListOpenFilter::default()).await?;
        assert_eq!(after.total, 0);
        Ok(())
    }
}
