//! Review flags: things a person should look at, noticed by ingest (possible duplicates,
//! ambiguous artist names) or left by a merge (tracks whose credits it moved). Nothing is
//! changed automatically; resolving a flag just records that someone looked (and what
//! they did).

use std::collections::{HashMap, HashSet};

use acetate_audioprint::constellation::{self, MAX_HASH_REPEATS};
use acetate_audioprint::{AudioSummary, Print, RelationKind, RelationMatch};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::revisions::EditRejected;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::model::Credit;
use crate::storage::BlobStore;

/// Flags a track whose artist name from the tags matched several artists; `chosen` (the
/// oldest) was credited.
pub async fn flag_ambiguous_artist(
    conn: &mut PgConnection,
    track_id: Uuid,
    name: &str,
    chosen: Uuid,
    artists: &[Uuid],
) -> sqlx::Result<()> {
    let related = json!({ "name": name, "chosen": chosen, "artists": artists });
    sqlx::query!(
        "INSERT INTO review_flags (kind, track_id, related) VALUES ('ambiguous_artist', $1, $2)",
        track_id,
        related
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// A hand edit changed how a track credits the candidates of its open ambiguous-artist
/// flags (`before` → `after`: its shown version's credits): someone decided who the name
/// is, so each such flag is settled, saying who's credited now. Edits that leave the
/// candidates' credits as they were (a producer added) leave the flags open.
pub async fn settle_ambiguous_by_edit(conn: &mut PgConnection, track_id: Uuid, before: &[Credit], after: &[Credit]) -> sqlx::Result<()> {
    let flags = sqlx::query!(
        "SELECT id, related FROM review_flags WHERE track_id = $1 AND kind = 'ambiguous_artist' AND resolved_at IS NULL",
        track_id
    )
    .fetch_all(&mut *conn)
    .await?;
    for flag in flags {
        let candidates: Vec<Uuid> = flag.related["artists"].as_array().into_iter().flatten().filter_map(|a| a.as_str()?.parse().ok()).collect();
        let of = |credits: &[Credit]| -> Vec<Credit> { credits.iter().filter(|c| candidates.contains(&c.artist_id)).cloned().collect() };
        let now = of(after);
        if of(before) == now {
            continue;
        }
        let ids: Vec<Uuid> = now.iter().map(|c| c.artist_id).collect();
        let names = sqlx::query_scalar!("SELECT name FROM artists WHERE id = ANY($1) ORDER BY array_position($1, id)", &ids)
            .fetch_all(&mut *conn)
            .await?;
        let resolution = if names.is_empty() {
            "credits edited: none of its artists credited".to_string()
        } else {
            format!("credits edited: \"{}\" credited", names.join("\", \""))
        };
        resolve(conn, flag.id, &resolution).await?;
    }
    Ok(())
}

/// Puts a track on the Review page to be fixed later, with the importer's note (e.g.
/// "imported quickly: check title and credits").
pub async fn flag_fix_later(conn: &mut PgConnection, track_id: Uuid, note: &str) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO review_flags (kind, track_id, related) VALUES ('fix_later', $1, $2)",
        track_id,
        json!({ "note": note })
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Flags a track whose credits a merge moved from `from` to `into`, so someone can check
/// the result (e.g. "A feat. B" merged into A: B may need crediting again).
pub async fn flag_merged_artist(
    conn: &mut PgConnection,
    track_id: Uuid,
    from: Uuid,
    from_name: &str,
    into: Uuid,
) -> sqlx::Result<()> {
    let related = json!({ "from": from, "from_name": from_name, "into": into, "artists": [from, into] });
    sqlx::query!(
        "INSERT INTO review_flags (kind, track_id, related) VALUES ('merged_artist', $1, $2)",
        track_id,
        related
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Flags a new track that has the same platform song id as other tracks (e.g. the same
/// song of a platform downloaded twice, as different files). A possible duplicate, with the reason.
pub async fn flag_same_song(
    conn: &mut PgConnection,
    track_id: Uuid,
    tracks: &[Uuid],
    reason: &str,
) -> sqlx::Result<()> {
    let related = json!({ "tracks": tracks, "reason": reason });
    sqlx::query!(
        "INSERT INTO review_flags (kind, track_id, related) VALUES ('possible_duplicate', $1, $2)",
        track_id,
        related
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Whether `(a, b)` is already covered by any `possible_duplicate` flag (open or resolved)
/// in either direction. Resolved flags suppress re-flagging pairs a person already judged.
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

/// Two-stage audio duplicate check for `track_id` (whose file has `sha256`, `print`, and
/// `K = 16` `coarse_hashes`): Stage 1 queries `audio_print_hashes` across the entire library,
/// Stage 2 verifies candidates with `acetate_audioprint::compare`. Raises a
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
    let candidates = super::prints::query_candidates(conn, sha256, coarse_hashes).await?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let shas: Vec<String> = candidates.into_iter().map(|c| c.sha256).collect();
    let tracks = super::prints::active_tracks_for_hashes(conn, &shas, track_id).await?;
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
            if score < super::prints::PDH_MIN_SCORE {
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
        if !pair_already_related(conn, track_id, *other_id).await? {
            if let Err(err) = propose_audio_relation(conn, track_id, *other_id, rel).await {
                if err.is::<EditRejected>() {
                    tracing::warn!("skipping audio relation proposal ({track_id} <-> {other_id}): {err:#}");
                } else {
                    return Err(err);
                }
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

#[derive(Debug, Serialize)]
pub struct Flag {
    pub id: Uuid,
    pub kind: String,
    pub track_id: Uuid,
    pub track_title: String,
    pub track_artist: String,
    /// As stored (see the migration), minus the `tracks` / `artists` id lists: those are
    /// expanded below instead, which leaves out the ones the user can't see.
    pub related: serde_json::Value,
    /// For possible duplicates: the matching tracks, `[{id, title, artist_display}]`. One
    /// merged since shows as the track it was merged into (not twice, and not if that's
    /// the flagged track itself).
    pub related_tracks: serde_json::Value,
    /// For ambiguous artists: the candidates; for merges: both artists.
    /// `[{id, name, disambiguation}]`.
    pub related_artists: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub resolved_by: Option<String>,
    pub resolution: String,
    /// Where the track's file was imported from, if known (`files.imported_from`): for
    /// going through flags by folder.
    pub imported_from: Option<String>,
}

/// Which flags `list` gives.
#[derive(Debug, Default)]
pub struct Filter<'a> {
    /// Resolved flags instead of open ones.
    pub resolved: bool,
    /// Only this kind.
    pub kind: Option<&'a str>,
    /// All but this kind.
    pub exclude: Option<&'a str>,
    /// Only automatic kinds (true: what tracks are missing), or none of them (false).
    pub automatic: Option<bool>,
    /// Only this track's.
    pub track: Option<Uuid>,
}

/// Flags, newest first, a page at a time (`before` = last id seen).
pub async fn list(conn: &mut PgConnection, filter: &Filter<'_>, before: Option<Uuid>, limit: i64) -> sqlx::Result<Vec<Flag>> {
    sqlx::query_as!(
        Flag,
        r#"
        SELECT f.id, f.kind, f.track_id, t.title AS track_title, t.artist_display AS track_artist,
               f.related - 'tracks' - 'artists' AS "related!",
               -- A named track merged since is the one it went into (each once; not the
               -- flagged track itself: that pair is settled).
               COALESCE((
                   SELECT jsonb_agg(jsonb_build_object(
                       'id', rt.id, 'title', rt.title, 'artist_display', rt.artist_display) ORDER BY rt.id)
                   FROM tracks rt
                   WHERE rt.id IN (SELECT final_track((jsonb_array_elements_text(f.related -> 'tracks'))::uuid))
                     AND rt.id <> f.track_id
               ), '[]') AS "related_tracks!",
               COALESCE((
                   SELECT jsonb_agg(jsonb_build_object(
                       'id', a.id, 'name', a.name, 'disambiguation', a.disambiguation))
                   FROM artists a
                   WHERE a.id IN (SELECT (jsonb_array_elements_text(f.related -> 'artists'))::uuid)
               ), '[]') AS "related_artists!",
               f.created_at, f.resolved_at, u.username AS "resolved_by?", f.resolution,
               fi.imported_from
        FROM review_flags f
        JOIN vocabulary k ON k.list = 'review_kind' AND k.word = f.kind
        JOIN tracks t ON t.id = f.track_id
        LEFT JOIN files fi ON fi.id = t.file_id
        LEFT JOIN users u ON u.id = f.resolved_by
        WHERE (f.resolved_at IS NOT NULL) = $1
          AND f.id < COALESCE($2, 'ffffffff-ffff-ffff-ffff-ffffffffffff'::uuid)
          AND ($4::text IS NULL OR f.kind = $4)
          AND ($5::text IS NULL OR f.kind <> $5)
          AND ($6::bool IS NULL OR (k.data ->> 'automatic')::boolean = $6)
          AND ($7::uuid IS NULL OR f.track_id = $7)
        ORDER BY f.id DESC
        LIMIT $3
        "#,
        filter.resolved,
        before,
        limit,
        filter.kind,
        filter.exclude,
        filter.automatic,
        filter.track,
    )
    .fetch_all(conn)
    .await
}

/// Marks a flag as resolved by the transaction's user. False if there's no such open flag.
pub async fn resolve(conn: &mut PgConnection, id: Uuid, resolution: &str) -> sqlx::Result<bool> {
    let result = sqlx::query!(
        r#"
        UPDATE review_flags
        SET resolved_at = now(), resolved_by = current_app_user(), resolution = $2
        WHERE id = $1 AND resolved_at IS NULL
        "#,
        id,
        resolution
    )
    .execute(conn)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Marks many flags resolved, with one `resolution` (the Review page's bulk tools). Only
/// open ones the user can see. Returns how many were.
pub async fn resolve_many(conn: &mut PgConnection, ids: &[Uuid], resolution: &str) -> sqlx::Result<u64> {
    let result = sqlx::query!(
        "UPDATE review_flags SET resolved_at = now(), resolved_by = current_app_user(), resolution = $2
         WHERE id = ANY($1) AND resolved_at IS NULL",
        ids,
        resolution
    )
    .execute(conn)
    .await?;
    Ok(result.rows_affected())
}

/// Settles the "possible duplicate" question between two tracks only, e.g. after they
/// were made to share a file: they're not the same track, and that's decided. Flags about
/// other tracks stay as they are.
///
/// A flag on one of them naming only the other is resolved with `resolution`. A flag that
/// names more tracks stays open for those: the other one is taken off its list and noted
/// under `related.settled` (with the resolution and when). Returns the flags changed.
pub async fn settle_duplicate_pair(
    conn: &mut PgConnection,
    a: Uuid,
    b: Uuid,
    resolution: &str,
) -> sqlx::Result<Vec<Uuid>> {
    settle_pair(conn, a, b, resolution, true).await
}

/// `settle_duplicate_pair`, with or without the flags raised for the same platform song
/// (`flag_same_song`: the ones with a `reason`).
async fn settle_pair(
    conn: &mut PgConnection,
    a: Uuid,
    b: Uuid,
    resolution: &str,
    same_song_too: bool,
) -> sqlx::Result<Vec<Uuid>> {
    let mut changed = Vec::new();
    // Both directions: a flag on `a` naming `b`, and one on `b` naming `a`.
    for (flagged, other) in [(a, b), (b, a)] {
        let ids = sqlx::query_scalar!(
            r#"
            UPDATE review_flags SET
                -- The last track on the list: the whole flag is settled (the list stays, as
                -- a record of what it was about).
                resolved_at = CASE WHEN jsonb_array_length(related -> 'tracks') = 1 THEN now() END,
                resolved_by = CASE WHEN jsonb_array_length(related -> 'tracks') = 1 THEN current_app_user() END,
                resolution = CASE WHEN jsonb_array_length(related -> 'tracks') = 1 THEN $3 ELSE resolution END,
                -- Otherwise: off the list, onto `settled`.
                related = CASE WHEN jsonb_array_length(related -> 'tracks') = 1 THEN related ELSE
                    jsonb_set(related, '{tracks}', (related -> 'tracks') - $2::text)
                    || jsonb_build_object('settled', COALESCE(related -> 'settled', '[]'::jsonb)
                        || jsonb_build_array(jsonb_build_object('track', $2::uuid, 'resolution', $3::text, 'at', now())))
                END
            WHERE track_id = $1 AND kind = 'possible_duplicate' AND resolved_at IS NULL
              AND (related -> 'tracks') ? $2::text
              AND ($4 OR NOT related ? 'reason')
            RETURNING id
            "#,
            flagged,
            other.to_string(),
            resolution,
            same_song_too
        )
        .fetch_all(&mut *conn)
        .await?;
        changed.extend(ids);
    }
    Ok(changed)
}

/// Settles open relation-only proposals on `into` whose relations all target `from`, e.g.
/// after `from` is merged into `into` (so an "alternate version" proposal for `from`
/// doesn't remain open after the user chose to merge them instead).
pub async fn settle_relation_proposals(
    conn: &mut PgConnection,
    into: Uuid,
    from: Uuid,
    resolution: &str,
) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        r#"
        UPDATE review_flags
        SET resolved_at = now(), resolved_by = current_app_user(), resolution = $3
        WHERE track_id = $1
          AND kind = 'proposal'
          AND resolved_at IS NULL
          AND related -> 'fields' = '["relations"]'::jsonb
          AND jsonb_array_length(related -> 'relations') > 0
          AND NOT EXISTS (
              SELECT 1 FROM jsonb_array_elements(related -> 'relations') AS elem
              WHERE elem ->> 'track_id' <> $2::text
          )
        RETURNING id
        "#,
    )
    .bind(into)
    .bind(from.to_string())
    .bind(resolution)
    .fetch_all(&mut *conn)
    .await
}

/// A kind of flag, as `GET /api/vocab` lists them.
#[derive(Debug, Serialize)]
pub struct Kind {
    pub kind: String,
    /// For people ("No cover").
    pub name: String,
    /// Raised and settled by the server itself, from what the track has (see migration
    /// 0030): "no title", "no cover"… The others are raised by ingest and merges.
    pub automatic: bool,
    /// For automatic kinds: whether the server checks for it.
    pub checked: bool,
    /// Made by people, from the app (see `make_kind`).
    pub custom: bool,
}

/// Every kind of flag, in the order to show them.
pub async fn kinds(conn: &mut PgConnection) -> sqlx::Result<Vec<Kind>> {
    sqlx::query_as!(
        Kind,
        r#"SELECT word AS "kind!", label AS "name!", (data ->> 'automatic')::boolean AS "automatic!", (data ->> 'checked')::boolean AS "checked!", NOT locked AS "custom!"
           FROM vocabulary WHERE list = 'review_kind' ORDER BY position, word"#
    )
    .fetch_all(conn)
    .await
}

/// A kind of flag made by a person (see migration 0056), named `name`: returns its key.
/// Refused if a kind has that name, or the key it makes, already.
pub async fn make_kind(conn: &mut PgConnection, name: &str) -> anyhow::Result<String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let key: String = name.to_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join("_");
    if key.is_empty() {
        return Err(EditRejected::Invalid("a kind of flag needs a name with letters or digits".into()).into());
    }
    let taken = sqlx::query_scalar!(r#"SELECT label AS "name!" FROM vocabulary WHERE list = 'review_kind' AND (word = $1 OR lower(label) = lower($2))"#, key, name)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(taken) = taken {
        return Err(EditRejected::Invalid(format!("there's a kind of flag named “{taken}” already")).into());
    }
    Ok(sqlx::query_scalar!(r#"SELECT make_review_kind($1) AS "kind!""#, name).fetch_one(conn).await?)
}

/// Flags a track by hand with `kind` ("Fix later" or one made by people), unless it has
/// an open flag of that kind already. Returns whether it was flagged.
pub async fn flag_by_hand(conn: &mut PgConnection, track_id: Uuid, kind: &str) -> anyhow::Result<bool> {
    let found = sqlx::query!(r#"SELECT label AS "name!", NOT locked AS "custom!" FROM vocabulary WHERE list = 'review_kind' AND word = $1"#, kind).fetch_optional(&mut *conn).await?;
    match found {
        None => return Err(EditRejected::NotFound("kind of flag").into()),
        Some(k) if !k.custom && kind != "fix_later" => {
            return Err(EditRejected::Invalid(format!("“{}” flags are raised by the server, not by hand", k.name)).into());
        }
        Some(_) => {}
    }
    let made = sqlx::query!(
        r#"INSERT INTO review_flags (kind, track_id)
           SELECT $1, $2 WHERE NOT EXISTS (SELECT 1 FROM review_flags WHERE track_id = $2 AND kind = $1 AND resolved_at IS NULL)"#,
        kind,
        track_id
    )
    .execute(conn)
    .await?;
    Ok(made.rows_affected() > 0)
}

/// What a tool proposes for a track (a `proposal` flag's `related`, as sent): at least one
/// of `patch`, `new_variant`, `status` and `sources`. Adopting it is an ordinary track edit made by
/// a person on the Review page; nothing here changes the track.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    /// Picked by the proposer: a track has at most one open proposal per key, so proposing
    /// the same thing again is a no-op (e.g. "release_date:soundcloud:123").
    pub key: String,
    /// Who proposed it: the tool, and the model if any ("enrich/qwen3.8-27b").
    pub agent: String,
    /// The proposer's own id for the run, to find its proposals again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// The revision `patch` was made against. If the version has a newer one by the time
    /// it's adopted, the edit is refused as stale and a person merges it by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision_id: Option<Uuid>,
    /// Metadata fields to change in that version (`TrackMetadata`'s: title, release_date,
    /// genres, comment, credits), as they're to be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<serde_json::Map<String, serde_json::Value>>,
    /// A whole new version instead, e.g. everything one platform says about the track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_variant: Option<ProposedVariant>,
    /// The track's status as it's to be (a word of the `status` vocabulary, e.g. "deleted").
    /// It's the track's, not a version's: the same whatever version is shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Sources to add to the track, as `POST /api/tracks/edit` takes them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<ProposedSource>,
    /// Sources of the track to move to the trash (refused for a file's origin).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_sources: Vec<Uuid>,
    /// Covers to add to the track (staged uploads or copies of existing covers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub covers: Vec<ProposedCover>,
    /// Albums to put the track on (existing ones or new ones made on adopting).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub albums: Vec<ProposedAlbum>,
    /// Make a single of its own on adopting (only when the track is on no album).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub single: bool,
    /// Track relations to add on adopting (e.g. `instrumental_of`, `same_beat`, `contains`, `alternate`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<crate::model::Relation>,
    /// Why the tool proposed this change (shown to reviewers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Why: where each thing was found.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedCover {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_of: Option<Uuid>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub main: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedAlbum {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_album: Option<ProposedNewAlbum>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_number: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_number: Option<i16>,
}

fn default_album_kind() -> String {
    "album".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedNewAlbum {
    pub title: String,
    #[serde(default = "default_album_kind")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credits: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<ProposedSource>,
}

/// A `possible_duplicate` flag raised by a tool via `POST /api/tracks/edit`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedDuplicate {
    pub tracks: Vec<Uuid>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedVariant {
    pub label: String,
    pub data: crate::model::TrackMetadata,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedSource {
    pub platform: String,
    /// Whether it's a copy someone other than the maker posted. For a source the track has
    /// already, adopting sets it there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_source: Option<bool>,
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The proposer's record of the check this came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding_id: Option<String>,
    /// The words on the page that say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

/// The metadata fields a proposal's `patch` may change.
const PATCHABLE: &[&str] = &["title", "release_date", "genres", "comment", "credits"];

/// A credit in a `patch` by the artist's name instead of its id (`{"name", "role"}`): for a
/// tool that found who made a track without them being in the library, or without knowing
/// which artist the name is. Adopting it matches the name as ingest matches a tag's
/// (`ingest::artists_named`): nobody has it, a new artist; one artist has it (its name or a
/// listed alias, any case), that artist; several do, adopting is refused (a person picks).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct NamedCredit {
    name: String,
    role: String,
}

/// `entry` of a patch's credits, if it's by name (it has no `artist_id`).
fn named(entry: &serde_json::Value) -> Option<Result<NamedCredit, serde_json::Error>> {
    (entry.is_object() && entry.get("artist_id").is_none()).then(|| serde_json::from_value(entry.clone()))
}

/// The ids new artists made for credits by name stand in under in the adopting edit, by
/// name (any case): a name credited twice in one proposal (as primary and as producer, say)
/// is one new artist.
type StandIns = std::collections::HashMap<String, Uuid>;

/// The stand-in for the name, a fresh id the first time it's asked for.
fn stand_in(stand_ins: &mut StandIns, name: &str) -> Uuid {
    *stand_ins.entry(name.trim().to_lowercase()).or_insert_with(Uuid::now_v7)
}

/// Checks credits by name (a name, a known role, none twice) and puts a stand-in in
/// place of each (nothing is made), so the rest is checked as metadata.
async fn check_credit_values(conn: &mut PgConnection, credits: &mut [serde_json::Value]) -> anyhow::Result<()> {
    let invalid = |msg: String| -> anyhow::Error { EditRejected::Invalid(format!("proposal: {msg}")).into() };
    let mut seen = Vec::new();
    let mut stand_ins = StandIns::new();
    for entry in credits.iter_mut() {
        let Some(credit) = named(entry) else { continue };
        let credit = credit.map_err(|e| invalid(format!("a credit by name is {{\"name\", \"role\"}}: {e}")))?;
        let name = credit.name.trim();
        if name.is_empty() {
            return Err(invalid("a credit by name needs a `name`".into()));
        }
        let known = sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM vocabulary WHERE list = 'credit_role' AND word = $1) AS "known!""#, credit.role)
            .fetch_one(&mut *conn)
            .await?;
        if !known {
            return Err(invalid(format!("“{}” isn't a credit role", credit.role)));
        }
        let key = (name.to_lowercase(), credit.role.clone());
        if seen.contains(&key) {
            return Err(invalid(format!("“{name}” is credited as {} twice", credit.role)));
        }
        seen.push(key);
        *entry = json!({ "artist_id": stand_in(&mut stand_ins, name), "role": credit.role });
    }
    Ok(())
}

/// Checks a patch's credits by name.
async fn check_named(conn: &mut PgConnection, patch: &mut serde_json::Map<String, serde_json::Value>) -> anyhow::Result<()> {
    let Some(credits) = patch.get_mut("credits").and_then(|c| c.as_array_mut()) else {
        return Ok(());
    };
    check_credit_values(conn, credits).await
}

/// Credits by name made into credits by id (see `NamedCredit`), the new artists they need
/// added to `new_artists`. A name that differs from the artist's only in case is added to
/// it as an alias, as ingest does, so the spelling proposed is kept.
async fn resolve_credit_values(
    conn: &mut PgConnection,
    credits: &mut [serde_json::Value],
    new_artists: &mut Vec<super::track_edits::NewArtist>,
    stand_ins: &mut StandIns,
) -> anyhow::Result<()> {
    for entry in credits.iter_mut() {
        let Some(credit) = named(entry) else { continue };
        let credit = credit?;
        let name = credit.name.trim();
        let matches = super::ingest::artists_named(conn, name).await?;
        let mut ids: Vec<Uuid> = matches.iter().map(|m| m.artist_id).collect();
        ids.sort();
        ids.dedup();
        let credited = match (ids.len(), matches.first()) {
            (0, _) | (_, None) => {
                let id = stand_in(stand_ins, name);
                if !new_artists.iter().any(|a| a.id == id) {
                    new_artists.push(super::track_edits::NewArtist { id, name: name.to_string() });
                }
                Credit { artist_id: id, role: credit.role, alias_id: None }
            }
            (1, Some(best)) => {
                let alias_id = if best.exact { best.alias_id } else { Some(super::revisions::ensure_alias(conn, best.artist_id, name, super::revisions::Source::Edit, "spelling from a proposal").await?) };
                Credit { artist_id: best.artist_id, role: credit.role, alias_id }
            }
            _ => return Err(EditRejected::Invalid(format!("“{name}” is more than one artist: credit it by hand")).into()),
        };
        *entry = serde_json::to_value(credited)?;
    }
    Ok(())
}

/// A patch's credits by name made into credits by id.
async fn credit_named(
    conn: &mut PgConnection,
    patch: &mut serde_json::Map<String, serde_json::Value>,
    new_artists: &mut Vec<super::track_edits::NewArtist>,
    stand_ins: &mut StandIns,
) -> anyhow::Result<()> {
    let Some(credits) = patch.get_mut("credits").and_then(|c| c.as_array_mut()) else {
        return Ok(());
    };
    resolve_credit_values(conn, credits, new_artists, stand_ins).await
}

/// Flags `track_id` with a proposal, unless it has an open one with the same key. Checked
/// first: the patch applies to its base revision (which is the track's), the new version
/// and the sources are well formed. Stored with `variant_id` (the base revision's) and
/// `fields` (what it changes) filled in, for the Review page. Returns whether it was added.
pub async fn propose(conn: &mut PgConnection, track_id: Uuid, proposal: &Proposal) -> anyhow::Result<bool> {
    let invalid = |msg: String| -> anyhow::Error { EditRejected::Invalid(format!("proposal: {msg}")).into() };
    if proposal.key.trim().is_empty() || proposal.key.len() > 200 {
        return Err(invalid("`key` is 1–200 characters".into()));
    }
    if proposal.agent.trim().is_empty() {
        return Err(invalid("`agent` names who proposed it".into()));
    }
    if proposal.patch.is_none()
        && proposal.new_variant.is_none()
        && proposal.status.is_none()
        && proposal.sources.is_empty()
        && proposal.remove_sources.is_empty()
        && proposal.covers.is_empty()
        && proposal.albums.is_empty()
        && !proposal.single
        && proposal.relations.is_empty()
    {
        return Err(invalid("it proposes nothing: give a `patch`, a `new_variant`, a `status`, `sources`, `remove_sources`, `covers`, `albums`, `single`, or `relations`".into()));
    }
    if proposal.patch.is_some() && proposal.new_variant.is_some() {
        return Err(invalid("a `patch` of one version or a `new_variant`, not both (they'd be one edit of the metadata)".into()));
    }
    if proposal.single && !proposal.albums.is_empty() {
        return Err(invalid("`single` and `albums` can't both be set".into()));
    }
    let mut fields: Vec<String> = Vec::new();
    let mut variant_id = None;
    if let Some(patch) = &proposal.patch {
        if let Some(bad) = patch.keys().find(|k| !PATCHABLE.contains(&k.as_str())) {
            return Err(invalid(format!("`patch` can't change `{bad}` (only {PATCHABLE:?})")));
        }
        if patch.is_empty() {
            return Err(invalid("`patch` is empty".into()));
        }
        let base = proposal.base_revision_id.ok_or_else(|| invalid("a `patch` needs the `base_revision_id` it was made against".into()))?;
        let row = sqlx::query!("SELECT variant_id, data FROM track_revisions WHERE id = $1 AND track_id = $2 AND kind = 'internal'", base, track_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| invalid("`base_revision_id` isn't one of this track's revisions".into()))?;
        let mut data = row.data;
        let object = data.as_object_mut().ok_or_else(|| anyhow::anyhow!("revision {base} isn't a JSON object"))?;
        let mut patch = patch.clone();
        check_named(conn, &mut patch).await?;
        for (key, value) in patch.iter() {
            object.insert(key.clone(), value.clone());
        }
        serde_json::from_value::<crate::model::TrackMetadata>(data).map_err(|e| invalid(format!("`patch` doesn't make valid metadata: {e}")))?;
        variant_id = Some(row.variant_id);
        fields.extend(patch.keys().cloned());
    }
    if let Some(variant) = &proposal.new_variant {
        if variant.label.trim().is_empty() {
            return Err(invalid("`new_variant` needs a `label`".into()));
        }
        fields.push("new_variant".into());
    }
    // The status it was proposed over: adopting it checks only that this is still the
    // status, so the track's albums or relations changing in between don't make it stale.
    let mut status_was = None;
    if let Some(status) = &proposal.status {
        let known = sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM vocabulary WHERE list = 'status' AND word = $1) AS "known!""#, status)
            .fetch_one(&mut *conn)
            .await?;
        if !known {
            return Err(invalid(format!("“{status}” isn't a status")));
        }
        let (_, current) = current_status(conn, track_id).await?.ok_or_else(|| invalid("the track has no facts to change".into()))?;
        if current == *status {
            return Err(invalid(format!("the track is “{status}” already")));
        }
        status_was = Some(current);
        fields.push("status".into());
    }
    for source in &proposal.sources {
        let new = crate::model::sources::NewSource { platform: source.platform.clone(), source_id: None, captured_at: None, secondary_source: source.secondary_source, data: source.data.clone() };
        crate::model::sources::validate(crate::model::sources::Kind::Track, new).map_err(|e| invalid(e.to_string()))?;
    }
    let mut remove_sources_info: Vec<serde_json::Value> = Vec::new();
    if !proposal.remove_sources.is_empty() {
        let mut seen: Vec<Uuid> = Vec::new();
        for &source_id in &proposal.remove_sources {
            if seen.contains(&source_id) {
                return Err(invalid("the same source is listed twice".into()));
            }
            seen.push(source_id);
            let found = sqlx::query!(
                "SELECT platform, external_id FROM sources WHERE id = $1 AND track_id = $2 AND trashed_at IS NULL",
                source_id,
                track_id
            )
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| invalid(format!("source {source_id} isn't on this track")))?;
            if let Some(filename) = super::sources::origin_of(conn, source_id).await? {
                return Err(invalid(format!("source {source_id} is where the file \"{filename}\" came from, and a file's origin can't be removed")));
            }
            remove_sources_info.push(json!({ "id": source_id, "platform": found.platform, "external_id": found.external_id }));
        }
    }
    if !proposal.sources.is_empty() || !proposal.remove_sources.is_empty() {
        fields.push("sources".into());
    }
    if !proposal.covers.is_empty() {
        let existing_hashes = sqlx::query_scalar!(
            "SELECT blob_sha256 FROM covers WHERE track_id = $1 AND trashed_at IS NULL",
            track_id
        )
        .fetch_all(&mut *conn)
        .await?;
        let mut seen_hashes: Vec<String> = Vec::new();
        for cover in &proposal.covers {
            let sha = match (&cover.staged, cover.copy_of) {
                (Some(sha), None) => sqlx::query_scalar!(
                    "SELECT blob_sha256 FROM staged_covers WHERE blob_sha256 = $1 LIMIT 1",
                    sha
                )
                .fetch_optional(&mut *conn)
                .await?
                .ok_or_else(|| invalid(format!("staged image {sha} not found")))?,
                (None, Some(cover_id)) => sqlx::query_scalar!(
                    "SELECT blob_sha256 FROM covers WHERE id = $1 AND trashed_at IS NULL",
                    cover_id
                )
                .fetch_optional(&mut *conn)
                .await?
                .ok_or_else(|| invalid(format!("cover {cover_id} not found")))?,
                _ => return Err(invalid("each cover needs either `staged` or `copy_of`".into())),
            };
            if existing_hashes.contains(&sha) {
                return Err(invalid("the track has that cover already".into()));
            }
            if seen_hashes.contains(&sha) {
                return Err(invalid("the same cover is listed twice".into()));
            }
            seen_hashes.push(sha);
        }
        fields.push("covers".into());
    }
    if proposal.single {
        let on_album = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM album_tracks at JOIN albums a ON a.id = at.album_id AND a.merged_into IS NULL WHERE at.track_id = $1) AS "on_album!""#,
            track_id
        )
        .fetch_one(&mut *conn)
        .await?;
        if on_album {
            return Err(invalid("the track is on an album already".into()));
        }
        fields.push("single".into());
    }
    if !proposal.albums.is_empty() {
        let (_, facts_data) = super::revisions::latest_external(conn, track_id)
            .await?
            .ok_or_else(|| invalid("the track has no facts to change".into()))?;
        let facts: crate::model::TrackFacts = serde_json::from_value(facts_data)?;
        for album in &proposal.albums {
            match (album.album_id, &album.new_album) {
                (Some(album_id), None) => {
                    let exists = sqlx::query_scalar!(
                        r#"SELECT EXISTS (SELECT 1 FROM albums WHERE id = $1 AND merged_into IS NULL) AS "e!""#,
                        album_id
                    )
                    .fetch_one(&mut *conn)
                    .await?;
                    if !exists {
                        return Err(EditRejected::NotFound("album").into());
                    }
                    if let Some(existing) = facts.albums.iter().find(|m| m.album_id == album_id)
                        && existing.disc_number == album.disc_number
                        && existing.track_number == album.track_number
                    {
                        return Err(invalid("the track is on that album already".into()));
                    }
                }
                (None, Some(new)) => {
                    if new.title.trim().is_empty() {
                        return Err(invalid("`new_album.title` can't be empty".into()));
                    }
                    let known = sqlx::query_scalar!(
                        r#"SELECT EXISTS (SELECT 1 FROM vocabulary WHERE list = 'album_kind' AND word = $1) AS "known!""#,
                        new.kind
                    )
                    .fetch_one(&mut *conn)
                    .await?;
                    if !known {
                        return Err(invalid(format!("“{}” isn't an album kind", new.kind)));
                    }
                    let mut credits = new.credits.clone();
                    check_credit_values(conn, &mut credits).await?;
                    serde_json::from_value::<Vec<Credit>>(serde_json::Value::Array(credits))
                        .map_err(|e| invalid(format!("`new_album.credits` isn't valid: {e}")))?;
                    for source in &new.sources {
                        let new_src = crate::model::sources::NewSource {
                            platform: source.platform.clone(),
                            source_id: None,
                            captured_at: None,
                            secondary_source: source.secondary_source,
                            data: source.data.clone(),
                        };
                        crate::model::sources::validate(crate::model::sources::Kind::Album, new_src)
                            .map_err(|e| invalid(e.to_string()))?;
                    }
                }
                _ => return Err(invalid("each album needs either `album_id` or `new_album`".into())),
            }
        }
        fields.push("albums".into());
    }
    if !proposal.relations.is_empty() {
        for rel in &proposal.relations {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM vocabulary WHERE list = 'relation_kind' AND word = $1)",
            )
            .bind(&rel.kind)
            .fetch_one(&mut *conn)
            .await?;
            if !exists {
                return Err(invalid(format!("unknown relation kind `{}`", rel.kind)));
            }
            let target: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM tracks WHERE id = final_track($1) AND merged_into IS NULL",
            )
            .bind(rel.track_id)
            .fetch_optional(&mut *conn)
            .await?;
            let target = target.ok_or_else(|| invalid(format!("related track {} not found", rel.track_id)))?;
            if target == track_id {
                return Err(invalid("a track can't be related to itself".into()));
            }
        }
        fields.push("relations".into());
    }
    let mut related = serde_json::to_value(proposal)?;
    related["fields"] = json!(fields);
    if let Some(variant_id) = variant_id {
        related["variant_id"] = json!(variant_id);
    }
    if let Some(was) = status_was {
        related["status_was"] = json!(was);
    }
    if !remove_sources_info.is_empty() {
        related["remove_sources_info"] = json!(remove_sources_info);
    }
    let made = sqlx::query!(
        "INSERT INTO review_flags (kind, track_id, related) VALUES ('proposal', $1, $2)
         ON CONFLICT (track_id, (related ->> 'key')) WHERE kind = 'proposal' AND resolved_at IS NULL DO NOTHING",
        track_id,
        related
    )
    .execute(conn)
    .await?;
    Ok(made.rows_affected() > 0)
}

/// The edit that adopts the open proposal `flag_id` (None: there's no such open proposal
/// the user can see): its patch applied to the revision it was made against (so a version
/// changed since is refused as stale, as is a status changed since), or its new version, and its sources; the flag
/// settled with it. Also whether it makes a new version.
pub async fn adoption(conn: &mut PgConnection, flag_id: Uuid) -> anyhow::Result<Option<(super::track_edits::Edit, bool)>> {
    use super::track_edits::{AddSource, AlbumSource, CoverItem, CoversEdit, Edit, FactsEdit, FlagsEdit, MetaEdit, NewAlbum, SourcesEdit, TrackEdit};
    let Some(row) = sqlx::query!("SELECT track_id, related FROM review_flags WHERE id = $1 AND kind = 'proposal' AND resolved_at IS NULL", flag_id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    let mut related = row.related;
    let mut status_was = None;
    if let Some(object) = related.as_object_mut() {
        // Filled in by `propose`, not part of what was sent.
        object.remove("fields");
        object.remove("variant_id");
        status_was = object.remove("status_was").and_then(|v| v.as_str().map(String::from));
        // Stored by an earlier version of `propose`; not part of what was sent either.
        object.remove("facts_revision_id");
        object.remove("remove_sources_info");
    }
    let proposal: Proposal = serde_json::from_value(related)?;
    let mut new_artists = Vec::new();
    let mut new_albums = Vec::new();
    let mut album_sources = Vec::new();
    let mut stand_ins = StandIns::new();
    let meta = if let Some(patch) = &proposal.patch {
        let base = proposal.base_revision_id.ok_or_else(|| anyhow::anyhow!("proposal {flag_id} has a patch without a base"))?;
        let base_row = sqlx::query!(r#"SELECT variant_id AS "variant_id!", data FROM track_revisions WHERE id = $1"#, base).fetch_one(&mut *conn).await?;
        let mut patch = patch.clone();
        credit_named(conn, &mut patch, &mut new_artists, &mut stand_ins).await?;
        let mut data = base_row.data;
        if let Some(object) = data.as_object_mut() {
            object.extend(patch);
        }
        Some(MetaEdit { variant_id: Some(base_row.variant_id), base_revision_id: Some(base), new_variant: None, label: None, data: serde_json::from_value(data)? })
    } else {
        proposal.new_variant.as_ref().map(|v| MetaEdit { variant_id: None, base_revision_id: None, new_variant: Some(v.label.clone()), label: None, data: v.data.clone() })
    };
    let facts = if proposal.status.is_some() || !proposal.albums.is_empty() || !proposal.relations.is_empty() {
        let (latest, data) = super::revisions::latest_external(conn, row.track_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("track {} has no facts revision", row.track_id))?;
        let mut data: crate::model::TrackFacts = serde_json::from_value(data)?;
        if let Some(status) = &proposal.status {
            // Its status changed since: stale, like a patch of a version changed since.
            if status_was.as_deref().is_some_and(|was| was != data.status) {
                return Err(EditRejected::Stale { latest: Some(latest) }.into());
            }
            data.status = status.clone();
        }
        for album in &proposal.albums {
            if let Some(album_id) = album.album_id {
                let real_id = sqlx::query_scalar!(
                    "SELECT id FROM albums WHERE id = final_album($1) AND merged_into IS NULL",
                    album_id
                )
                .fetch_optional(&mut *conn)
                .await?
                .ok_or(EditRejected::NotFound("album"))?;
                if let Some(existing) = data.albums.iter_mut().find(|m| m.album_id == real_id) {
                    if existing.disc_number == album.disc_number && existing.track_number == album.track_number {
                        return Err(EditRejected::Invalid("the track is on that album already".into()).into());
                    }
                    existing.disc_number = album.disc_number;
                    existing.track_number = album.track_number;
                } else {
                    data.albums.push(crate::model::AlbumMembership {
                        album_id: real_id,
                        disc_number: album.disc_number,
                        track_number: album.track_number,
                    });
                }
            } else if let Some(new) = &album.new_album {
                let mut target_album = None;
                for source in &new.sources {
                    let valid = crate::model::sources::validate(
                        crate::model::sources::Kind::Album,
                        crate::model::sources::NewSource {
                            platform: source.platform.clone(),
                            source_id: None,
                            captured_at: None,
                            secondary_source: source.secondary_source,
                            data: source.data.clone(),
                        },
                    )?;
                    if let Some(ext_id) = &valid.external_id {
                        target_album = sqlx::query_scalar!(
                            "SELECT a.id FROM sources s JOIN albums a ON a.id = s.album_id AND a.merged_into IS NULL
                             WHERE s.platform = $1 AND s.external_id = $2 AND s.trashed_at IS NULL LIMIT 1",
                            valid.platform,
                            ext_id
                        )
                        .fetch_optional(&mut *conn)
                        .await?;
                        if target_album.is_some() {
                            break;
                        }
                    }
                }
                let credits: Vec<Credit> = if !new.credits.is_empty() {
                    let mut raw = new.credits.clone();
                    resolve_credit_values(conn, &mut raw, &mut new_artists, &mut stand_ins).await?;
                    serde_json::from_value(serde_json::Value::Array(raw))?
                } else if let Some(meta) = &meta {
                    meta.data.credits.iter().filter(|c| c.role == "primary" || c.role == "featured").cloned().collect()
                } else {
                    let shown = sqlx::query_scalar!("SELECT primary_variant_id FROM tracks WHERE id = $1", row.track_id)
                        .fetch_one(&mut *conn)
                        .await?;
                    match shown {
                        Some(v) => super::revisions::latest_internal(conn, row.track_id, v)
                            .await?
                            .map(|(_, m)| m.credits.into_iter().filter(|c| c.role == "primary" || c.role == "featured").collect())
                            .unwrap_or_default(),
                        None => Vec::new(),
                    }
                };
                if target_album.is_none() {
                    let wanted_primary: Vec<Uuid> = credits.iter().filter(|c| c.role == "primary").map(|c| c.artist_id).collect();
                    let candidates = sqlx::query_scalar!(
                        "SELECT id FROM albums WHERE merged_into IS NULL AND lower(title) = lower($1) AND kind = $2 ORDER BY id",
                        new.title.trim(),
                        new.kind
                    )
                    .fetch_all(&mut *conn)
                    .await?;
                    for cid in candidates {
                        let existing_primary = sqlx::query_scalar!(
                            "SELECT artist_id FROM album_credits WHERE album_id = $1 AND role = 'primary' ORDER BY position",
                            cid
                        )
                        .fetch_all(&mut *conn)
                        .await?;
                        if existing_primary == wanted_primary {
                            target_album = Some(cid);
                            break;
                        }
                    }
                }
                let album_id = match target_album {
                    Some(existing) => existing,
                    None => {
                        let stand_in = Uuid::now_v7();
                        new_albums.push(NewAlbum {
                            id: stand_in,
                            data: crate::model::AlbumData {
                                title: new.title.trim().to_string(),
                                kind: new.kind.clone(),
                                release_date: new.release_date.clone(),
                                credits,
                            },
                        });
                        stand_in
                    }
                };
                for source in &new.sources {
                    album_sources.push(AlbumSource {
                        album_id,
                        platform: source.platform.clone(),
                        secondary_source: source.secondary_source,
                        data: source.data.clone(),
                    });
                }
                if let Some(existing) = data.albums.iter_mut().find(|m| m.album_id == album_id) {
                    if album.disc_number.is_some() || album.track_number.is_some() {
                        existing.disc_number = album.disc_number;
                        existing.track_number = album.track_number;
                    }
                } else {
                    data.albums.push(crate::model::AlbumMembership {
                        album_id,
                        disc_number: album.disc_number,
                        track_number: album.track_number,
                    });
                }
            }
        }
        for rel in &proposal.relations {
            let real_id: Uuid = sqlx::query_scalar(
                "SELECT id FROM tracks WHERE id = final_track($1) AND merged_into IS NULL",
            )
            .bind(rel.track_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(EditRejected::NotFound("track"))?;
            if real_id == row.track_id {
                return Err(EditRejected::Invalid("a track can't be related to itself".into()).into());
            }
            if !data.relations.iter().any(|r| r.kind == rel.kind && r.track_id == real_id) {
                data.relations.push(crate::model::Relation { kind: rel.kind.clone(), track_id: real_id });
            }
        }
        Some(FactsEdit { base_revision_id: latest, data })
    } else {
        None
    };
    let covers = if !proposal.covers.is_empty() {
        let current = sqlx::query!(
            "SELECT id, blob_sha256 FROM covers WHERE track_id = $1 AND trashed_at IS NULL ORDER BY position, id",
            row.track_id
        )
        .fetch_all(&mut *conn)
        .await?;
        let base: Vec<Uuid> = current.iter().map(|c| c.id).collect();
        let existing_hashes: Vec<&str> = current.iter().map(|c| c.blob_sha256.as_str()).collect();
        let mut front = Vec::new();
        let mut back = Vec::new();
        for cover in &proposal.covers {
            let (sha, item) = match (&cover.staged, cover.copy_of) {
                (Some(sha), None) => {
                    let found = sqlx::query_scalar!(
                        "SELECT blob_sha256 FROM staged_covers WHERE blob_sha256 = $1 LIMIT 1",
                        sha
                    )
                    .fetch_optional(&mut *conn)
                    .await?
                    .ok_or(EditRejected::NotFound("staged image"))?;
                    (found, CoverItem::Staged { staged: sha.clone(), description: cover.description.clone() })
                }
                (None, Some(cover_id)) => {
                    let found = sqlx::query_scalar!(
                        "SELECT blob_sha256 FROM covers WHERE id = $1 AND trashed_at IS NULL",
                        cover_id
                    )
                    .fetch_optional(&mut *conn)
                    .await?
                    .ok_or(EditRejected::NotFound("cover"))?;
                    (found, CoverItem::Copy { copy_of: cover_id, description: cover.description.clone() })
                }
                _ => return Err(EditRejected::Invalid("each cover needs either `staged` or `copy_of`".into()).into()),
            };
            if existing_hashes.contains(&sha.as_str()) {
                return Err(EditRejected::Invalid("it has that image as a cover already".into()).into());
            }
            if cover.main {
                front.push(item);
            } else {
                back.push(item);
            }
        }
        let kept: Vec<CoverItem> = base.iter().copied().map(|id| CoverItem::Kept { id, description: None }).collect();
        Some(CoversEdit { base, covers: front.into_iter().chain(kept).chain(back).collect() })
    } else {
        None
    };
    if proposal.single {
        let on_album = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM album_tracks at JOIN albums a ON a.id = at.album_id AND a.merged_into IS NULL WHERE at.track_id = $1) AS "on_album!""#,
            row.track_id
        )
        .fetch_one(&mut *conn)
        .await?;
        if on_album {
            return Err(EditRejected::Stale { latest: None }.into());
        }
    }
    for &source_id in &proposal.remove_sources {
        let still_there = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM sources WHERE id = $1 AND track_id = $2 AND trashed_at IS NULL) AS "e!""#,
            source_id,
            row.track_id
        )
        .fetch_one(&mut *conn)
        .await?;
        if !still_there {
            return Err(EditRejected::Stale { latest: None }.into());
        }
    }
    let made_variant = proposal.new_variant.is_some();
    let sources = (!proposal.sources.is_empty() || !proposal.remove_sources.is_empty()).then(|| SourcesEdit {
        add: proposal.sources.iter().map(|s| AddSource { id: None, platform: s.platform.clone(), secondary_source: s.secondary_source, data: s.data.clone() }).collect(),
        trash: proposal.remove_sources.clone(),
        ..Default::default()
    });
    let track = TrackEdit {
        track_id: row.track_id,
        meta,
        facts,
        along: true,
        sync: false,
        covers,
        sources,
        single: proposal.single,
        groups: None,
        flags: Some(FlagsEdit { add: Vec::new(), settle: Vec::new(), settle_ids: vec![flag_id] }),
    };
    let edit = Edit {
        reason: format!("adopted a proposal from {}", proposal.agent),
        new_artists,
        new_albums,
        new_groupings: Vec::new(),
        artist_sources: Vec::new(),
        album_sources,
        new_review_kinds: Vec::new(),
        tracks: vec![track],
    };
    Ok(Some((edit, made_variant)))
}

/// Flags `track_id` as a possible duplicate of `dup.tracks`, unless every pair is already
/// covered by an open `possible_duplicate` flag in either direction. Returns whether a flag
/// was added.
pub async fn flag_possible_duplicate_by_tool(
    conn: &mut PgConnection,
    track_id: Uuid,
    dup: &ProposedDuplicate,
) -> anyhow::Result<bool> {
    let invalid = |msg: String| -> anyhow::Error { EditRejected::Invalid(format!("possible_duplicate: {msg}")).into() };
    let reason = dup.reason.trim();
    if reason.is_empty() || reason.chars().count() > 600 {
        return Err(invalid("`reason` is 1–600 characters".into()));
    }
    let mut tracks = Vec::new();
    for &id in &dup.tracks {
        if id == track_id {
            return Err(invalid("a track can't be a duplicate of itself".into()));
        }
        if !tracks.contains(&id) {
            tracks.push(id);
        }
    }
    if tracks.is_empty() {
        return Err(invalid("`tracks` needs at least one other track".into()));
    }
    let found = sqlx::query_scalar!(
        r#"SELECT count(*) AS "n!" FROM tracks WHERE id = ANY($1) AND merged_into IS NULL"#,
        &tracks
    )
    .fetch_one(&mut *conn)
    .await?;
    if found != tracks.len() as i64 {
        return Err(EditRejected::NotFound("track").into());
    }
    let mut remaining = Vec::new();
    for other in tracks {
        let already = sqlx::query_scalar!(
            r#"SELECT EXISTS (
                SELECT 1 FROM review_flags rf
                WHERE rf.kind = 'possible_duplicate' AND rf.resolved_at IS NULL
                  AND (
                      (rf.track_id = $1 AND (rf.related -> 'tracks') ? $2)
                      OR (rf.track_id = $3 AND (rf.related -> 'tracks') ? $4)
                  )
            ) AS "e!""#,
            track_id,
            other.to_string(),
            other,
            track_id.to_string(),
        )
        .fetch_one(&mut *conn)
        .await?;
        if !already {
            remaining.push(other);
        }
    }
    if remaining.is_empty() {
        return Ok(false);
    }
    let mut related = json!({ "tracks": remaining, "reason": reason });
    if let Some(agent) = &dup.agent {
        related["agent"] = json!(agent);
    }
    if let Some(job_id) = &dup.job_id {
        related["job_id"] = json!(job_id);
    }
    if !dup.evidence.is_empty() {
        related["evidence"] = json!(dup.evidence);
    }
    sqlx::query!(
        "INSERT INTO review_flags (kind, track_id, related) VALUES ('possible_duplicate', $1, $2)",
        track_id,
        related
    )
    .execute(conn)
    .await?;
    Ok(true)
}

/// A track's latest facts revision and the status it has.
async fn current_status(conn: &mut PgConnection, track_id: Uuid) -> anyhow::Result<Option<(Uuid, String)>> {
    Ok(match super::revisions::latest_external(conn, track_id).await? {
        Some((revision, data)) => Some((revision, serde_json::from_value::<crate::model::TrackFacts>(data)?.status)),
        None => None,
    })
}

/// Settles open flags by their ids, if they're the track's (a track editor settling one
/// proposal of several). Returns how many.
pub async fn settle_ids(conn: &mut PgConnection, track_id: Uuid, ids: &[Uuid], resolution: &str) -> sqlx::Result<u64> {
    let result = sqlx::query!(
        "UPDATE review_flags SET resolved_at = now(), resolved_by = current_app_user(), resolution = $3
         WHERE track_id = $1 AND id = ANY($2) AND resolved_at IS NULL",
        track_id,
        ids,
        resolution
    )
    .execute(conn)
    .await?;
    Ok(result.rows_affected())
}

/// Settles a track's open flags of `kind` (any kind), with `resolution`. Returns how many.
pub async fn settle_kind(conn: &mut PgConnection, track_id: Uuid, kind: &str, resolution: &str) -> sqlx::Result<u64> {
    let result = sqlx::query!(
        "UPDATE review_flags SET resolved_at = now(), resolved_by = current_app_user(), resolution = $3
         WHERE track_id = $1 AND kind = $2 AND resolved_at IS NULL",
        track_id,
        kind,
        resolution
    )
    .execute(conn)
    .await?;
    Ok(result.rows_affected())
}

/// Turns an automatic check on or off (the owner only: `acetate review-checks`), then
/// checks every track again. Off: its open flags are settled as "not checked anymore"
/// first (not "fixed"). On: every track missing it is flagged, even ones someone had
/// marked fine before (turning a check on means "look at all of them again").
/// Returns how many flags are open of that kind afterwards.
pub async fn set_checked(conn: &mut PgConnection, kind: &str, checked: bool) -> anyhow::Result<i64> {
    let automatic = sqlx::query_scalar!(r#"SELECT (data ->> 'automatic')::boolean AS "automatic!" FROM vocabulary WHERE list = 'review_kind' AND word = $1"#, kind)
        .fetch_optional(&mut *conn)
        .await?;
    match automatic {
        None => anyhow::bail!("there's no kind of flag named {kind:?}"),
        Some(false) => anyhow::bail!("{kind:?} isn't an automatic check (ingest and merges raise it)"),
        Some(true) => {}
    }
    sqlx::query!("UPDATE vocabulary SET data = jsonb_set(data, '{checked}', to_jsonb($2::boolean)) WHERE list = 'review_kind' AND word = $1", kind, checked)
        .execute(&mut *conn)
        .await?;
    if !checked {
        sqlx::query!(
            r#"
            UPDATE review_flags SET resolved_at = now(), resolved_by = current_app_user(),
                   resolution = 'not checked anymore'
            WHERE kind = $1 AND resolved_at IS NULL
            "#,
            kind
        )
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query_scalar!(r#"SELECT count(check_track(id)) AS "checked!" FROM tracks"#).fetch_one(&mut *conn).await?;
    let open = sqlx::query_scalar!(r#"SELECT count(*) AS "n!" FROM review_flags WHERE kind = $1 AND resolved_at IS NULL"#, kind)
        .fetch_one(&mut *conn)
        .await?;
    Ok(open)
}


