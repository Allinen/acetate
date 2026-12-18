//! Perceptual cover prints, duplicate cover detection, and quality-aware merging.

use std::collections::{HashMap, HashSet};

use acetate_imageprint::{ImageMatch, ImagePrint, quality_score};
use chrono::{DateTime, Utc};
use serde::Serialize;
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

/// Loads all prints for currently live cover blobs.
pub async fn load_live_prints(conn: &mut PgConnection) -> sqlx::Result<Vec<(String, ImagePrint)>> {
    let rows = sqlx::query!(
        r#"
        SELECT DISTINCT cp.blob_sha256, cp.width, cp.height, cp.size_bytes, cp.mime,
               cp.phash, cp.dhash, cp.crop_phash, cp.color_sig, cp.bpp,
               cp.jpeg_quality, cp.chroma_subsampling, cp.hf_ratio, cp.effective_side,
               cp.blockiness, cp.likely_upscaled, cp.has_jpeg_artifacts
        FROM cover_prints cp
        JOIN covers c ON c.blob_sha256 = cp.blob_sha256 AND c.trashed_at IS NULL
        ORDER BY cp.blob_sha256
        "#
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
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
            )
        })
        .collect())
}

/// All `(blob_a, blob_b)` pairs already recorded in `cover_duplicates` (open or resolved).
pub async fn existing_pairs(conn: &mut PgConnection) -> sqlx::Result<HashSet<(String, String)>> {
    let rows = sqlx::query!("SELECT blob_a, blob_b FROM cover_duplicates")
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
    let res = sqlx::query!(
        r#"
        INSERT INTO cover_duplicates (blob_a, blob_b, match_kind, phash_dist, dhash_dist, color_dist)
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (blob_a, blob_b) DO NOTHING
        "#,
        blob_a,
        blob_b,
        m.kind.as_str(),
        m.phash_dist as i16,
        m.dhash_dist as i16,
        m.color_dist,
    )
    .execute(conn)
    .await?;
    Ok(res.rows_affected() > 0)
}

#[derive(Debug, Serialize)]
pub struct CoverOwnerSummary {
    pub kind: String,
    pub id: Uuid,
    pub title: String,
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
    pub same_owner: bool,
    /// `"a"`, `"b"`, or `"tie"`.
    pub recommended: String,
    pub created_at: DateTime<Utc>,
    pub a: CoverBlobInfo,
    pub b: CoverBlobInfo,
}

#[derive(Debug, Serialize)]
pub struct DuplicateCoversPage {
    pub total: i64,
    pub items: Vec<DuplicateCoverItem>,
}

/// Lists open duplicate cover pairs visible to the current user, with full quality
/// telemetry, usage counts, comments, and sources for both sides, plus the total open count.
pub async fn list_open(
    conn: &mut PgConnection,
    limit: i64,
    offset: i64,
    match_kind: Option<&str>,
) -> sqlx::Result<DuplicateCoversPage> {
    let total = sqlx::query_scalar!(
        r#"
        SELECT COUNT(*) AS "count!"
        FROM cover_duplicates
        WHERE resolved_at IS NULL
          AND ($1::text IS NULL OR match_kind = $1)
        "#,
        match_kind
    )
    .fetch_one(&mut *conn)
    .await?;

    if total == 0 {
        return Ok(DuplicateCoversPage { total: 0, items: Vec::new() });
    }

    let pairs = sqlx::query!(
        r#"
        SELECT id, blob_a, blob_b, match_kind, phash_dist, dhash_dist, color_dist, created_at
        FROM cover_duplicates
        WHERE resolved_at IS NULL
          AND ($1::text IS NULL OR match_kind = $1)
        ORDER BY match_kind = 'visual_duplicate' DESC, phash_dist ASC, created_at DESC, id ASC
        LIMIT $2 OFFSET $3
        "#,
        match_kind,
        limit,
        offset
    )
    .fetch_all(&mut *conn)
    .await?;

    if pairs.is_empty() {
        return Ok(DuplicateCoversPage { total, items: Vec::new() });
    }

    let mut shas: Vec<String> = pairs.iter().flat_map(|p| [p.blob_a.clone(), p.blob_b.clone()]).collect();
    shas.sort();
    shas.dedup();

    // Load prints for all involved blobs.
    let prints = sqlx::query!(
        r#"
        SELECT blob_sha256, width, height, size_bytes, mime, phash, dhash, crop_phash,
               color_sig, bpp, jpeg_quality, chroma_subsampling, hf_ratio, effective_side,
               blockiness, likely_upscaled, has_jpeg_artifacts
        FROM cover_prints
        WHERE blob_sha256 = ANY($1)
        "#,
        &shas
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut print_by_sha: HashMap<String, ImagePrint> = HashMap::new();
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

    struct BlobAgg {
        track_count: i64,
        album_count: i64,
        owners: HashSet<Uuid>,
        sample_owners: Vec<CoverOwnerSummary>,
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
            descriptions: Vec::new(),
            sources: Vec::new(),
        });
        if let Some(tid) = c.track_id {
            agg.track_count += 1;
            agg.owners.insert(tid);
            if agg.sample_owners.len() < 5 {
                agg.sample_owners.push(CoverOwnerSummary {
                    kind: "track".to_string(),
                    id: tid,
                    title: c.track_title.unwrap_or_default(),
                });
            }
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
        sample_owners: agg.map_or_else(Vec::new, |a| {
            a.sample_owners
                .iter()
                .map(|o| CoverOwnerSummary {
                    kind: o.kind.clone(),
                    id: o.id,
                    title: o.title.clone(),
                })
                .collect()
        }),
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
        let score_a = quality_score(pa, agg_a.is_some_and(|a| !a.sources.is_empty()));
        let score_b = quality_score(pb, agg_b.is_some_and(|b| !b.sources.is_empty()));
        let recommended = if (score_a - score_b).abs() < 2.0 {
            "tie"
        } else if score_a > score_b {
            "a"
        } else {
            "b"
        }
        .to_string();

        out.push(DuplicateCoverItem {
            id: pair.id,
            match_kind: pair.match_kind,
            phash_dist: pair.phash_dist,
            dhash_dist: pair.dhash_dist,
            color_dist: pair.color_dist,
            same_owner,
            recommended,
            created_at: pair.created_at,
            a: build_info(&pair.blob_a, pa, agg_a),
            b: build_info(&pair.blob_b, pb, agg_b),
        });
    }
    Ok(DuplicateCoversPage { total, items: out })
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

    // Resolve this pair and any other open pairs referencing the loser blob.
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

    let details = json!({
        "duplicate_id": id,
        "updated_cover_ids": updated_ids,
        "trashed_cover_ids": trashed_ids,
    });

    let system = super::as_system(conn).await?;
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
