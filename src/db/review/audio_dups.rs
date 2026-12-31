//! Audio-fingerprint duplicate detection, relation classification, and duplicate flag
//! audio-comparison annotation.

use std::collections::{HashMap, HashSet};

use acetate_audioprint::constellation::{self, MAX_HASH_REPEATS};
use acetate_audioprint::{AudioSummary, Print, RelationKind, RelationMatch};
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use super::proposals::{Evidence, Proposal, propose};
use crate::db::revisions::EditRejected;
use crate::storage::BlobStore;

/// Returns all canonical `(min(a, b), max(a, b))` track pairs already linked by any
/// `possible_duplicate` flag (open or resolved). Caller must be inside `db::as_system`.
pub async fn existing_duplicate_pairs(conn: &mut PgConnection) -> sqlx::Result<HashSet<(Uuid, Uuid)>> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        r#"
        SELECT rf.track_id, elem
        FROM review_flags rf,
             jsonb_array_elements_text(rf.related -> 'tracks') AS elem
        WHERE rf.kind = 'possible_duplicate'
          AND jsonb_typeof(rf.related -> 'tracks') = 'array'
        "#,
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut pairs = HashSet::with_capacity(rows.len());
    for (a, b_str) in rows {
        if let Ok(b) = Uuid::parse_str(&b_str) {
            pairs.insert(if a < b { (a, b) } else { (b, a) });
        }
    }
    Ok(pairs)
}

/// Returns all canonical `(min(a, b), max(a, b))` track pairs already linked by a
/// `track_relations` row or an `audioprint` relation proposal (open or resolved).
/// Caller must be inside `db::as_system`.
pub async fn existing_relation_pairs(conn: &mut PgConnection) -> sqlx::Result<HashSet<(Uuid, Uuid)>> {
    let mut pairs = HashSet::new();
    let rel_rows: Vec<(Uuid, Uuid)> = sqlx::query_as("SELECT from_track_id, to_track_id FROM track_relations")
        .fetch_all(&mut *conn)
        .await?;
    for (a, b) in rel_rows {
        pairs.insert(if a < b { (a, b) } else { (b, a) });
    }
    let prop_rows: Vec<(Uuid, String)> = sqlx::query_as(
        r#"
        SELECT rf.track_id, rel ->> 'track_id'
        FROM review_flags rf,
             jsonb_array_elements(rf.related -> 'relations') AS rel
        WHERE rf.kind = 'proposal'
          AND rf.related ->> 'agent' = 'audioprint'
          AND jsonb_typeof(rf.related -> 'relations') = 'array'
        "#,
    )
    .fetch_all(&mut *conn)
    .await?;
    for (a, b_str) in prop_rows {
        if let Ok(b) = Uuid::parse_str(&b_str) {
            pairs.insert(if a < b { (a, b) } else { (b, a) });
        }
    }
    Ok(pairs)
}

/// Primary artist IDs for every active unmerged track. Caller must be inside `db::as_system`.
pub async fn all_primary_artists(conn: &mut PgConnection) -> sqlx::Result<HashMap<Uuid, HashSet<Uuid>>> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        r#"
        SELECT tc.track_id, tc.artist_id
        FROM track_credits tc
        JOIN tracks t ON t.id = tc.track_id
        WHERE tc.role = 'primary' AND t.merged_into IS NULL
        "#,
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut map: HashMap<Uuid, HashSet<Uuid>> = HashMap::new();
    for (track_id, artist_id) in rows {
        map.entry(track_id).or_default().insert(artist_id);
    }
    Ok(map)
}

/// Proposes an audio-detected track relation between `track_a` and `track_b` via the standard
/// track proposal mechanism (`agent = "audioprint"`). Caller must be inside `db::as_system`.
pub async fn propose_audio_relation(
    conn: &mut PgConnection,
    track_a: Uuid,
    track_b: Uuid,
    rel: &RelationMatch,
) -> anyhow::Result<bool> {
    if track_a == track_b {
        return Ok(false);
    }
    let (from, to, kind) = match rel.kind {
        RelationKind::AInstrumentalOfB => (track_a, track_b, "instrumental_of"),
        RelationKind::BInstrumentalOfA => (track_b, track_a, "instrumental_of"),
        RelationKind::AContainsB => (track_a, track_b, "contains"),
        RelationKind::BContainsA => (track_b, track_a, "contains"),
        RelationKind::SameBeat => (track_a, track_b, "same_beat"),
        RelationKind::Alternate => (track_a, track_b, "alternate"),
    };
    let proposal = Proposal {
        key: format!("audio_rel:{kind}:{to}"),
        agent: "audioprint".into(),
        job_id: None,
        base_revision_id: None,
        patch: None,
        new_variant: None,
        status: None,
        sources: Vec::new(),
        remove_sources: Vec::new(),
        covers: Vec::new(),
        albums: Vec::new(),
        single: false,
        relations: vec![crate::model::Relation { kind: kind.into(), track_id: to }],
        reason: None,
        evidence: vec![Evidence { label: rel.reason.clone(), url: None, quote: None, finding_id: None }],
    };
    propose(conn, from, &proposal).await
}

/// Whether `(a, b)` is already covered by any `possible_duplicate` flag (open or resolved)
/// in either direction. Resolved flags suppress re-flagging pairs a person already judged.
async fn pair_already_flagged(conn: &mut PgConnection, a: Uuid, b: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1 FROM review_flags rf
            WHERE rf.kind = 'possible_duplicate'
              AND (
                  (rf.track_id = $1 AND (rf.related -> 'tracks') ? $2)
                  OR (rf.track_id = $3 AND (rf.related -> 'tracks') ? $4)
              )
        )
        "#,
    )
    .bind(a)
    .bind(b.to_string())
    .bind(b)
    .bind(a.to_string())
    .fetch_one(&mut *conn)
    .await
}

/// Stage 1 DB query for `flag_audio_duplicates`: returns `(other_track_id, other_sha256)`
/// pairs that pass coarse constellation matching and are not in `except` or already flagged.
/// Caller must already be inside `db::as_system`.
pub async fn find_audio_duplicate_candidates(
    conn: &mut PgConnection,
    track_id: Uuid,
    sha256: &str,
    coarse_hashes: &[(i32, i32)],
    except: &[Uuid],
) -> anyhow::Result<Vec<(Uuid, String)>> {
    let candidates = crate::db::prints::query_candidates(conn, sha256, coarse_hashes).await?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let shas: Vec<String> = candidates.into_iter().map(|c| c.sha256).collect();
    let tracks = crate::db::prints::active_tracks_for_hashes(conn, &shas, track_id).await?;
    if tracks.is_empty() {
        return Ok(Vec::new());
    }

    let mut to_check: Vec<(Uuid, String)> = Vec::new();
    for (other_id, other_sha) in tracks {
        if except.contains(&other_id) {
            continue;
        }
        if pair_already_flagged(conn, track_id, other_id).await? {
            continue;
        }
        to_check.push((other_id, other_sha));
    }
    Ok(to_check)
}

/// Result of Stage 2 (`.pdh`) + Stage 3 (`APRT`) comparison for a single track's candidates.
pub struct AudioCandidateMatches {
    pub dup_tracks: Vec<Uuid>,
    pub audio_map: serde_json::Map<String, serde_json::Value>,
    pub relations: Vec<(Uuid, RelationMatch)>,
}

/// Primary artist IDs for a set of tracks. Caller must be inside `db::as_system`.
pub async fn primary_artists_for_tracks(
    conn: &mut PgConnection,
    track_ids: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, HashSet<Uuid>>> {
    if track_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT track_id, artist_id FROM track_credits WHERE track_id = ANY($1) AND role = 'primary'",
    )
    .bind(track_ids)
    .fetch_all(&mut *conn)
    .await?;
    let mut map: HashMap<Uuid, HashSet<Uuid>> = HashMap::new();
    for (tid, aid) in rows {
        map.entry(tid).or_default().insert(aid);
    }
    Ok(map)
}

/// Whether `(a, b)` already have a `track_relations` row in either direction.
/// Caller must be inside `db::as_system`.
pub async fn pair_already_related(conn: &mut PgConnection, a: Uuid, b: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM track_relations WHERE (from_track_id = $1 AND to_track_id = $2) OR (from_track_id = $2 AND to_track_id = $1))",
    )
    .bind(a)
    .bind(b)
    .fetch_one(&mut *conn)
    .await
}

/// Stages 2 & 3 for `flag_audio_duplicates`: filters candidates with full unthinned `.pdh`
/// constellation scoring (`PDH_MIN_SCORE`), then verifies survivors with identity-only
/// `acetate_audioprint::compare_unchanged` (classifying identical matches as duplicates and
/// non-identical matches as relation proposals) without holding a DB connection.
pub async fn compare_audio_duplicate_candidates(
    store: &BlobStore,
    print: &Print,
    query_pdh: Option<&[(i32, i32)]>,
    track_id: Uuid,
    primary_artists: &HashMap<Uuid, HashSet<Uuid>>,
    to_check: Vec<(Uuid, String)>,
) -> anyhow::Result<AudioCandidateMatches> {
    struct VerifiedCandidate {
        summary: AudioSummary,
        rel_same: Option<RelationMatch>,
        rel_diff: Option<RelationMatch>,
    }

    let capped_query_pdh = query_pdh.map(|h| constellation::cap_repeats(h, MAX_HASH_REPEATS));
    let mut results_by_sha: HashMap<String, Option<VerifiedCandidate>> = HashMap::new();
    for (_, other_sha) in &to_check {
        if results_by_sha.contains_key(other_sha) {
            continue;
        }
        // Stage 2: fast full-density .pdh constellation check (falls back to Stage 3 if missing).
        if let Some(ref q_pdh) = capped_query_pdh
            && let Some(pdh_bytes) = store.read_pdh(other_sha).await?
            && let Ok(other_pdh) = constellation::deserialize_hashes(&pdh_bytes)
        {
            let (score, _) = constellation::score_pair(q_pdh, &other_pdh);
            if score < crate::db::prints::PDH_MIN_SCORE {
                results_by_sha.insert(other_sha.clone(), None);
                continue;
            }
        }
        // Stage 3: identity-only APRT verification + relation classification.
        let Some(bytes) = store.read_print(other_sha).await? else {
            results_by_sha.insert(other_sha.clone(), None);
            continue;
        };
        let Ok(other_print) = Print::from_bytes(&bytes) else {
            results_by_sha.insert(other_sha.clone(), None);
            continue;
        };
        let a = print.clone();
        let entry = tokio::task::spawn_blocking(move || {
            let report = acetate_audioprint::compare_unchanged(&a, &other_print);
            let summary = acetate_audioprint::summarize(&report);
            let rel_same = acetate_audioprint::classify_relation(&a, &other_print, &report, &summary, true);
            let rel_diff = acetate_audioprint::classify_relation(&a, &other_print, &report, &summary, false);
            VerifiedCandidate { summary, rel_same, rel_diff }
        })
        .await?;
        results_by_sha.insert(other_sha.clone(), Some(entry));
    }

    let query_artists = primary_artists.get(&track_id);
    let mut dup_tracks: Vec<Uuid> = Vec::new();
    let mut audio_map = serde_json::Map::new();
    let mut relations: Vec<(Uuid, RelationMatch)> = Vec::new();
    for (other_id, other_sha) in to_check {
        let Some(Some(VerifiedCandidate { summary, rel_same, rel_diff })) = results_by_sha.get(&other_sha) else {
            continue;
        };
        if summary.is_duplicate_candidate() {
            dup_tracks.push(other_id);
            audio_map.insert(other_id.to_string(), serde_json::to_value(summary)?);
        } else {
            let share_artist = query_artists
                .zip(primary_artists.get(&other_id))
                .is_some_and(|(qa, oa)| qa.iter().any(|id| oa.contains(id)));
            if let Some(rel) = if share_artist { rel_same } else { rel_diff } {
                relations.push((other_id, rel.clone()));
            }
        }
    }
    Ok(AudioCandidateMatches { dup_tracks, audio_map, relations })
}

/// Inserts a `possible_duplicate` flag for verified matches. Caller must be inside `db::as_system`.
pub async fn insert_audio_duplicate_flag(
    conn: &mut PgConnection,
    track_id: Uuid,
    matched_tracks: Vec<Uuid>,
    audio_map: serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<bool> {
    if matched_tracks.is_empty() {
        return Ok(false);
    }
    let related = json!({
        "tracks": matched_tracks,
        "audio": audio_map,
    });
    sqlx::query!(
        "INSERT INTO review_flags (kind, track_id, related) VALUES ('possible_duplicate', $1, $2)",
        track_id,
        related
    )
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

/// Proposes audio-detected relations for `track_id` that are not already in `track_relations`.
/// Logs and skips expected validation refusals (`EditRejected`, e.g. a concurrently merged
/// track or removed vocabulary kind), while propagating DB errors so a failed query never
/// leaves the caller's transaction silently aborted. Caller must be inside `db::as_system`.
pub async fn propose_audio_relations(
    conn: &mut PgConnection,
    track_id: Uuid,
    relations: &[(Uuid, RelationMatch)],
) -> anyhow::Result<()> {
    for (other_id, rel) in relations {
        if !pair_already_related(conn, track_id, *other_id).await?
            && let Err(err) = propose_audio_relation(conn, track_id, *other_id, rel).await
        {
            if err.is::<EditRejected>() {
                tracing::warn!("skipping audio relation proposal ({track_id} <-> {other_id}): {err:#}");
            } else {
                return Err(err);
            }
        }
    }
    Ok(())
}

/// Runs Stage 1 + Stage 2 (`.pdh`) + Stage 3 (`APRT`) audio duplicate & relation detection on `conn`.
/// Caller must already be inside `db::as_system`.
#[allow(clippy::too_many_arguments)]
pub async fn flag_audio_duplicates(
    conn: &mut PgConnection,
    store: &BlobStore,
    track_id: Uuid,
    sha256: &str,
    print: &Print,
    query_pdh: Option<&[(i32, i32)]>,
    coarse_hashes: &[(i32, i32)],
    except: &[Uuid],
) -> anyhow::Result<bool> {
    let to_check = find_audio_duplicate_candidates(conn, track_id, sha256, coarse_hashes, except).await?;
    if to_check.is_empty() {
        return Ok(false);
    }
    let mut ids: Vec<Uuid> = to_check.iter().map(|&(id, _)| id).collect();
    ids.push(track_id);
    let primary_artists = primary_artists_for_tracks(conn, &ids).await?;
    let matches = compare_audio_duplicate_candidates(store, print, query_pdh, track_id, &primary_artists, to_check).await?;
    let flagged = insert_audio_duplicate_flag(conn, track_id, matches.dup_tracks, matches.audio_map).await?;
    propose_audio_relations(conn, track_id, &matches.relations).await?;
    Ok(flagged)
}

/// Loads `(other_track_id, other_sha256)` targets for an open `possible_duplicate` flag
/// that lack `related.audio` entries. Caller must be inside `db::as_system`.
pub async fn load_unannotated_duplicate_targets(
    conn: &mut PgConnection,
    related: &serde_json::Value,
) -> anyhow::Result<Vec<(Uuid, String)>> {
    let Some(track_ids) = related.get("tracks").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    let existing_audio = related.get("audio").and_then(|v| v.as_object());
    let mut missing: Vec<Uuid> = Vec::new();
    for v in track_ids {
        let Some(s) = v.as_str() else { continue };
        if existing_audio.is_some_and(|m| m.contains_key(s)) {
            continue;
        }
        if let Ok(id) = Uuid::parse_str(s) {
            missing.push(id);
        }
    }
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        r#"
        SELECT t.id, f.sha256
        FROM tracks t
        JOIN files f ON f.id = t.file_id
        WHERE t.id = ANY($1) AND f.purged_at IS NULL
        "#,
    )
    .bind(&missing)
    .fetch_all(&mut *conn)
    .await?)
}

/// Compares prints for `rows` without holding a DB connection, returning the updated
/// `related` JSON if any audio verdict was added.
pub async fn compute_duplicate_flag_annotations(
    store: &BlobStore,
    track_sha256: &str,
    related: &serde_json::Value,
    rows: Vec<(Uuid, String)>,
) -> anyhow::Result<Option<serde_json::Value>> {
    if rows.is_empty() {
        return Ok(None);
    }
    let Some(a_bytes) = store.read_print(track_sha256).await? else {
        return Ok(None);
    };
    let Ok(a_print) = Print::from_bytes(&a_bytes) else {
        return Ok(None);
    };
    let mut audio_map = related.get("audio").and_then(|v| v.as_object()).cloned().unwrap_or_default();
    let mut updated = false;
    for (other_id, other_sha) in rows {
        let Some(b_bytes) = store.read_print(&other_sha).await? else {
            continue;
        };
        let Ok(b_print) = Print::from_bytes(&b_bytes) else {
            continue;
        };
        let a = a_print.clone();
        let summary = tokio::task::spawn_blocking(move || {
            let report = acetate_audioprint::compare(&a, &b_print);
            acetate_audioprint::summarize(&report)
        })
        .await?;
        audio_map.insert(other_id.to_string(), serde_json::to_value(&summary)?);
        updated = true;
    }
    if !updated {
        return Ok(None);
    }
    let mut new_related = related.clone();
    if let Some(obj) = new_related.as_object_mut() {
        obj.insert("audio".into(), serde_json::Value::Object(audio_map));
    }
    Ok(Some(new_related))
}

/// Writes updated `related` JSON for an open `possible_duplicate` flag. Caller must be inside `db::as_system`.
pub async fn save_duplicate_flag_related(conn: &mut PgConnection, flag_id: Uuid, related: &serde_json::Value) -> anyhow::Result<()> {
    sqlx::query("UPDATE review_flags SET related = $2 WHERE id = $1")
        .bind(flag_id)
        .bind(related)
        .execute(&mut *conn)
        .await?;
    Ok(())
}
