//! Track merging, smart merge pick suggestions, and undoing merges.

use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::tracks::{
    apply_internal, current_facts, latest_external, latest_internal, metadata_is_known,
    write_external, write_internal,
};
use super::{EditRejected, Source, check_base, invalid};
use crate::model::sources::SourceOwner;
use crate::model::{TrackFacts, TrackMetadata};

/// Which of the two tracks wins a field in a merge: left = the track kept (merged into),
/// right = the duplicate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    #[default]
    Left,
    Right,
}

impl Side {
    /// `left` or `right`, whichever this side is.
    fn pick<T>(self, left: T, right: T) -> T {
        match self {
            Side::Left => left,
            Side::Right => right,
        }
    }
}

/// What to take from which side. Everything not listed is left's. (Sources, albums,
/// relations, lyrics and variants aren't picked: they're combined.)
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MergePicks {
    pub title: Side,
    pub release_date: Side,
    pub genres: Side,
    pub comment: Side,
    pub credits: Side,
    pub status: Side,
    /// Which file stays the track's current one; the other becomes a previous file.
    pub file: Side,
    /// Whose covers come first (the first is the main cover); the other side's follow.
    pub covers: Side,
    /// What the duplicate has that the kept track has too (a variant whose metadata the
    /// kept track has or had, see `metadata_is_known`; a cover with the same image) stays
    /// with the duplicate instead of being doubled. For a file imported again (see `ingest`); off for merges by hand.
    pub leave_identical: bool,
    /// None of the duplicate's variants move: its metadata isn't news (e.g. the same file
    /// imported again, whose tags are the same bytes). For `ingest`; off for merges by hand.
    pub leave_variants: bool,
}

/// How good a file's format is, to keep the better of two: uncompressed (WAV, AIFF) over
/// lossless (FLAC, ALAC…) over lossy (MP3, AAC…) over unknown. Within one, the bigger file
/// is the better copy. The desktop client's merge view suggests a file the same way.
pub fn format_rank(codec: Option<&str>) -> u8 {
    let Some(codec) = codec.map(str::to_lowercase) else { return 0 };
    if codec.starts_with("pcm") || matches!(codec.as_str(), "wav" | "aiff") {
        3
    } else if matches!(codec.as_str(), "flac" | "alac" | "ape" | "wavpack") {
        2
    } else {
        1
    }
}

/// One side of a track merge, for choosing smart default picks (`smart_merge_picks`).
pub struct MergeSide<'a> {
    pub title: &'a str,
    pub credits_count: usize,
    pub release_date: Option<&'a str>,
    pub genres: &'a [String],
    pub comment: Option<&'a str>,
    pub status: &'a str,
    pub is_original_file: bool,
    pub codec: Option<&'a str>,
    pub size_bytes: i64,
}

/// Whether `more` is a more specific ISO-style date for the same period as `less`
/// (e.g. `"2021-05-12"` vs `"2021"`, `"2021-05-12"` vs `"2021-05"`,
/// `"2021-05-12T11:11:11Z"` vs `"2021-05-12"`).
fn is_more_specific_date(more: &str, less: &str) -> bool {
    more.strip_prefix(less)
        .and_then(|rest| rest.chars().next())
        .is_some_and(|c| matches!(c, '-' | 'T' | ' '))
}

/// Picks the better release date: present over missing; when one is a more specific date
/// within the same period as the other (e.g. `"2021-05-12"` over `"2021"`), the more
/// specific one; otherwise the strictly older one. Ties stay on the left.
fn pick_release_date(left: Option<&str>, right: Option<&str>) -> Side {
    fn norm(d: Option<&str>) -> Option<&str> {
        d.map(str::trim).filter(|s| !s.is_empty())
    }
    match (norm(left), norm(right)) {
        (None, Some(_)) => Side::Right,
        (Some(l), Some(r)) if l != r => {
            if is_more_specific_date(r, l) {
                Side::Right
            } else if is_more_specific_date(l, r) {
                Side::Left
            } else if r < l {
                Side::Right
            } else {
                Side::Left
            }
        }
        _ => Side::Left,
    }
}

/// Chooses smart default picks when merging `right` into `left`:
/// * title, genres (total text length), comment: longer one
/// * credits: more credited artists
/// * release_date: present over missing, more specific for the same period, else older
/// * status: whichever is not the default `"released"` (if neither or both, left)
/// * file: original (OG) file first, then better format rank, then larger size
/// * covers: left (all covers are merged regardless)
///
/// Ties always stay on the left.
pub fn smart_merge_picks(left: &MergeSide<'_>, right: &MergeSide<'_>) -> MergePicks {
    let len = |s: &str| s.trim().chars().count();
    let genres_len = |g: &[String]| g.join(", ").chars().count();
    let quality = |s: &MergeSide<'_>| (s.is_original_file, format_rank(s.codec), s.size_bytes);
    MergePicks {
        title: if len(right.title) > len(left.title) { Side::Right } else { Side::Left },
        credits: if right.credits_count > left.credits_count { Side::Right } else { Side::Left },
        release_date: pick_release_date(left.release_date, right.release_date),
        genres: if genres_len(right.genres) > genres_len(left.genres) { Side::Right } else { Side::Left },
        comment: if len(right.comment.unwrap_or("")) > len(left.comment.unwrap_or("")) { Side::Right } else { Side::Left },
        status: if left.status == crate::model::DEFAULT_STATUS && right.status != crate::model::DEFAULT_STATUS && !right.status.is_empty() {
            Side::Right
        } else {
            Side::Left
        },
        file: if quality(right) > quality(left) { Side::Right } else { Side::Left },
        covers: Side::Left,
        ..Default::default()
    }
}

/// Loads both tracks' metadata, status, and file info and computes smart default
/// `MergePicks` for merging `from` (right) into `into` (left). Falls back to default picks
/// if either track lacks metadata so `merge_tracks` reports its standard validation error.
pub async fn suggest_merge_picks(conn: &mut PgConnection, into: Uuid, from: Uuid) -> anyhow::Result<MergePicks> {
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        primary_variant_id: Option<Uuid>,
        is_original_file: bool,
        codec: Option<String>,
        size_bytes: i64,
    }
    let rows = sqlx::query_as::<_, Row>(
        "SELECT t.id, t.primary_variant_id, (f.original_filename IS NOT NULL) AS is_original_file, f.codec, f.size_bytes \
         FROM tracks t JOIN files f ON f.id = t.file_id \
         WHERE t.id = ANY($1)",
    )
    .bind(&[into, from][..])
    .fetch_all(&mut *conn)
    .await?;
    let (Some(l_row), Some(r_row)) = (rows.iter().find(|r| r.id == into), rows.iter().find(|r| r.id == from)) else {
        return Ok(MergePicks::default());
    };
    let (Some(l_var), Some(r_var)) = (l_row.primary_variant_id, r_row.primary_variant_id) else {
        return Ok(MergePicks::default());
    };
    let (Some((_, l_meta)), Some((_, r_meta))) = (
        latest_internal(conn, into, l_var).await?,
        latest_internal(conn, from, r_var).await?,
    ) else {
        return Ok(MergePicks::default());
    };
    let (l_facts, r_facts) = (current_facts(conn, into).await?, current_facts(conn, from).await?);
    let left = MergeSide {
        title: &l_meta.title,
        credits_count: l_meta.credits.len(),
        release_date: l_meta.release_date.as_deref(),
        genres: &l_meta.genres,
        comment: l_meta.comment.as_deref(),
        status: &l_facts.status,
        is_original_file: l_row.is_original_file,
        codec: l_row.codec.as_deref(),
        size_bytes: l_row.size_bytes,
    };
    let right = MergeSide {
        title: &r_meta.title,
        credits_count: r_meta.credits.len(),
        release_date: r_meta.release_date.as_deref(),
        genres: &r_meta.genres,
        comment: r_meta.comment.as_deref(),
        status: &r_facts.status,
        is_original_file: r_row.is_original_file,
        codec: r_row.codec.as_deref(),
        size_bytes: r_row.size_bytes,
    };
    Ok(smart_merge_picks(&left, &right))
}

#[derive(Debug, Serialize)]
pub struct MergedTracks {
    /// The track that was kept.
    pub track_id: Uuid,
    /// The merge (`track_merges`), e.g. to undo it.
    pub merge_id: Uuid,
    pub variants_moved: usize,
    pub lyrics_moved: usize,
    /// The singles the two were each alone on, merged along (see
    /// `album_merges::merge_tracks_and_singles`).
    pub singles_merged: Option<crate::db::album_merges::MergedAlbum>,
}

/// Merges track `from` (the duplicate, "right") into `into` (kept, "left"): the same song
/// stored twice.
///
/// * The kept track's primary variant gets a revision with each field from the side
///   `picks` says; `from`'s variants (with their history) become extra variants of it.
/// * The file `picks.file` says stays current; the other becomes a previous file (so it
///   can be trashed and purged). `from`'s previous files move along.
/// * All covers are kept: the picked side's first, then the other side's.
/// * Albums, relations, lyrics and sources are combined; a relation between the two
///   tracks is dropped.
/// * `from` then redirects to `into` (`merged_into`), and its shares point at `into`.
///
/// `into_base` / `from_base`: the primary variants' revisions the choice was made from
/// (409 if either changed since). Both tracks must be visible to the user. What's moved
/// includes things only others can see (e.g. a relation with a restricted track); that
/// part runs as the system, like other cascades.
pub async fn merge_tracks(
    conn: &mut PgConnection,
    into: Uuid,
    from: Uuid,
    picks: &MergePicks,
    into_base: Option<Uuid>,
    from_base: Option<Uuid>,
    reason: &str,
) -> anyhow::Result<MergedTracks> {
    if into == from {
        return Err(invalid("can't merge a track into itself".to_string()));
    }
    // Lock both, in id order (through row-level security: both must be visible).
    let rows = sqlx::query!(
        r#"
        SELECT id, title, file_id, primary_variant_id, merged_into
        FROM tracks WHERE id = ANY($1) ORDER BY id FOR UPDATE
        "#,
        &[into, from][..]
    )
    .fetch_all(&mut *conn)
    .await?;
    let (Some(kept), Some(dupe)) = (
        rows.iter().find(|r| r.id == into),
        rows.iter().find(|r| r.id == from),
    ) else {
        return Err(EditRejected::NotFound("track").into());
    };
    if kept.merged_into.is_some() || dupe.merged_into.is_some() {
        return Err(invalid("one of these tracks was already merged into another".to_string()));
    }
    let (Some(kept_variant), Some(dupe_variant), Some(kept_file), Some(dupe_file)) = (
        kept.primary_variant_id,
        dupe.primary_variant_id,
        kept.file_id,
        dupe.file_id,
    ) else {
        return Err(invalid("both tracks need a primary variant and a file".to_string()));
    };
    let (Some((kept_rev, left)), Some((dupe_rev, right))) = (
        latest_internal(conn, into, kept_variant).await?,
        latest_internal(conn, from, dupe_variant).await?,
    ) else {
        return Err(invalid("both tracks need metadata".to_string()));
    };
    check_base(into_base, Some(kept_rev))?;
    check_base(from_base, Some(dupe_rev))?;
    let dupe_title = dupe.title.clone();
    let reason = if reason.trim().is_empty() {
        format!("merged \"{dupe_title}\" ({from})")
    } else {
        reason.to_string()
    };

    // Everything below may touch rows the user can't see (see above).
    let system = crate::db::as_system(conn).await?;

    // What happens is written down as it goes, so it can be undone (`undo_track_merge`).
    let kept_external_before = latest_external(conn, into).await?.map(|(id, _)| id);
    let dupe_external_before = latest_external(conn, from).await?.map(|(id, _)| id);

    // 1. Metadata, field by field.
    let metadata = TrackMetadata {
        title: picks.title.pick(left.title, right.title),
        release_date: picks.release_date.pick(left.release_date, right.release_date),
        genres: picks.genres.pick(left.genres, right.genres),
        comment: picks.comment.pick(left.comment, right.comment),
        credits: picks.credits.pick(left.credits, right.credits),
    };
    let kept_internal = write_internal(conn, into, kept_variant, None, &metadata, Source::Edit, &reason, false).await?;

    // 2. Albums and relations, combined. The duplicate lets go of its own first, which
    //    also drops a relation between the two (with revisions on the other sides).
    let dupe_facts = current_facts(conn, from).await?;
    let emptied = TrackFacts {
        status: dupe_facts.status.clone(),
        albums: Vec::new(),
        relations: Vec::new(),
    };
    let dupe_external = write_external(conn, from, None, &emptied, Source::Edit, &reason).await?;
    let mut facts = current_facts(conn, into).await?;
    facts.status = picks.status.pick(facts.status, dupe_facts.status);
    for album in dupe_facts.albums {
        // On an album both are on, left's disc/track number wins.
        if !facts.albums.iter().any(|a| a.album_id == album.album_id) {
            facts.albums.push(album);
        }
    }
    for relation in dupe_facts.relations {
        if relation.track_id != into && !facts.relations.contains(&relation) {
            facts.relations.push(relation);
        }
    }
    let kept_external = write_external(conn, into, None, &facts, Source::Edit, &reason).await?;

    // 3. Variants: the duplicate's become the kept track's, with their revisions (the
    //    foreign key moves those along). The duplicate keeps no current metadata. With
    //    `leave_identical`, one whose metadata the kept track has or had stays behind.
    let mut variants = sqlx::query_as!(
        MovedVariant,
        "SELECT id, label FROM track_variants WHERE track_id = $1 ORDER BY id",
        from
    )
    .fetch_all(&mut *conn)
    .await?;
    if picks.leave_variants {
        variants.clear();
    } else if picks.leave_identical {
        let mut differing = Vec::new();
        for variant in variants {
            let known = match latest_internal(conn, from, variant.id).await? {
                Some((_, data)) => metadata_is_known(conn, into, &data).await?,
                None => false,
            };
            if !known {
                differing.push(variant);
            }
        }
        variants = differing;
    }
    let moved_variant_ids: Vec<Uuid> = variants.iter().map(|v| v.id).collect();
    sqlx::query!("UPDATE tracks SET primary_variant_id = NULL WHERE id = $1", from)
        .execute(&mut *conn)
        .await?;
    sqlx::query!("DELETE FROM track_credits WHERE track_id = $1", from)
        .execute(&mut *conn)
        .await?;
    let from_label = format!(" (from \"{dupe_title}\")");
    sqlx::query!(
        "UPDATE track_variants SET track_id = $1, label = label || $3 WHERE id = ANY($2)",
        into,
        &moved_variant_ids,
        from_label
    )
    .execute(&mut *conn)
    .await?;

    // 4. Files. The duplicate gives up its file, becoming a redirect.
    sqlx::query!(
        "UPDATE tracks SET file_id = NULL, merged_into = $2, updated_at = now() WHERE id = $1",
        from,
        into
    )
    .execute(&mut *conn)
    .await?;
    let history_moved = sqlx::query_scalar!(
        "UPDATE track_file_history SET track_id = $2 WHERE track_id = $1 RETURNING id",
        from,
        into
    )
    .fetch_all(&mut *conn)
    .await?;
    let (current, previous) = picks.file.pick((kept_file, dupe_file), (dupe_file, kept_file));
    if current != kept_file {
        sqlx::query!("UPDATE tracks SET file_id = $2 WHERE id = $1", into, current)
            .execute(&mut *conn)
            .await?;
    }
    // Two tracks sharing one file (`track_files::use_file_of`) have no other file to keep.
    let history_added = if previous == current {
        None
    } else {
        let id = sqlx::query_scalar!(
            r#"
            INSERT INTO track_file_history (track_id, old_file_id, new_file_id, reason)
            VALUES ($1, $2, $3, $4)
            RETURNING id
            "#,
            into,
            previous,
            current,
            reason
        )
        .fetch_one(&mut *conn)
        .await?;
        Some(id)
    };

    // 5. Covers: they move over, the picked side's first. An image the kept track has
    //    already stays behind (each image once among a track's covers).
    let kept_covers = cover_positions(conn, into).await?;
    let leave: Vec<Uuid> = sqlx::query_scalar!(
        r#"
        SELECT d.id FROM covers d
        WHERE d.track_id = $1 AND d.trashed_at IS NULL
          AND EXISTS (SELECT 1 FROM covers k WHERE k.track_id = $2 AND k.trashed_at IS NULL
                                                 AND k.blob_sha256 = d.blob_sha256)
        "#,
        from,
        into
    )
    .fetch_all(&mut *conn)
    .await?;
    let dupe_covers: Vec<CoverPosition> =
        cover_positions(conn, from).await?.into_iter().filter(|c| !leave.contains(&c.id)).collect();
    let dupe_all_covers = sqlx::query_scalar!(
        "UPDATE covers SET track_id = $2 WHERE track_id = $1 AND NOT (id = ANY($3)) RETURNING id",
        from,
        into,
        &leave
    )
    .fetch_all(&mut *conn)
    .await?;
    let (first, then) = match picks.covers {
        Side::Left => (&kept_covers, &dupe_covers),
        Side::Right => (&dupe_covers, &kept_covers),
    };
    let order: Vec<Uuid> = first.iter().chain(then.iter()).map(|c| c.id).collect();
    set_cover_positions(conn, &order).await?;

    // 6. Lyrics move with their history, except ones the kept track has word for word.
    let lyrics = sqlx::query_scalar!(
        r#"
        UPDATE lyrics l SET track_id = $2
        WHERE l.track_id = $1
          AND NOT EXISTS (SELECT 1 FROM lyrics k WHERE k.track_id = $2 AND k.body = l.body AND NOT k.removed)
        RETURNING l.id
        "#,
        from,
        into
    )
    .fetch_all(&mut *conn)
    .await?;

    // 7. Sources (same platform id: joined).
    let sources = crate::db::sources::move_all(conn, SourceOwner::Track(from), SourceOwner::Track(into)).await?;
    // Its groupings: the kept track joins them.
    crate::db::groupings::follow_merge(conn, from, into, &reason).await?;

    // Playlists: entries of the duplicate play the kept track now (anyone's playlists,
    // private ones too: this runs as the system).
    let playlist_entries = sqlx::query_scalar!(
        "UPDATE playlist_entries SET track_id = $2 WHERE track_id = $1 RETURNING id",
        from,
        into
    )
    .fetch_all(&mut *conn)
    .await?;

    // 8. Links to the duplicate lead to the kept track.
    let shares = sqlx::query_scalar!(
        "UPDATE shares SET track_id = $2 WHERE track_id = $1 RETURNING id",
        from,
        into
    )
    .fetch_all(&mut *conn)
    .await?;
    let redirected = sqlx::query_scalar!(
        "UPDATE tracks SET merged_into = $2 WHERE merged_into = $1 RETURNING id",
        from,
        into
    )
    .fetch_all(&mut *conn)
    .await?;
    // Users' plays, stars and ratings: the kept track gets both tracks' combined.
    let annotations = crate::db::annotations::combine_into(
        conn,
        crate::db::annotations::Item::Track(from),
        crate::db::annotations::Item::Track(into),
    )
    .await?;
    // Review flags: "are these two duplicates?" is answered, for these two only (a flag on
    // the kept track that also names other tracks stays open for those). The duplicate's
    // own flags are all closed: it's only a redirect now.
    let resolution = format!("merged into {into}");
    let mut flags = crate::db::review::settle_duplicate_pair(conn, into, from, &resolution).await?;
    flags.extend(crate::db::review::settle_relation_proposals(conn, into, from, &resolution).await?);
    flags.extend(
        sqlx::query_scalar!(
            r#"
            UPDATE review_flags
            SET resolved_at = now(), resolved_by = current_app_user(), resolution = $2
            WHERE resolved_at IS NULL AND track_id = $1
            RETURNING id
            "#,
            from,
            resolution
        )
        .fetch_all(&mut *conn)
        .await?,
    );

    let record = MergeRecord {
        kept_variant,
        kept_internal_before: kept_rev,
        kept_internal_after: kept_internal.revision_id,
        kept_external_before,
        kept_external_after: kept_external.revision_id,
        dupe_external_before,
        dupe_external_after: dupe_external.revision_id,
        dupe_primary_variant: dupe_variant,
        variants,
        kept_file,
        dupe_file,
        file_pick: picks.file,
        history_moved,
        history_added,
        kept_covers,
        dupe_covers,
        dupe_all_covers,
        covers_trashed: Vec::new(),
        lyrics: lyrics.clone(),
        sources,
        shares,
        redirected,
        flags,
        annotations,
        playlist_entries,
    };
    let merge_id = sqlx::query_scalar!(
        r#"
        INSERT INTO track_merges (into_track_id, from_track_id, picks, reason, moved)
        VALUES ($1, $2, $3, $4, $5)
        RETURNING id
        "#,
        into,
        from,
        serde_json::to_value(picks)?,
        reason,
        serde_json::to_value(&record)?
    )
    .fetch_one(&mut *conn)
    .await?;

    system.end(conn).await?;
    Ok(MergedTracks {
        track_id: into,
        merge_id,
        variants_moved: record.variants.len(),
        lyrics_moved: lyrics.len(),
        singles_merged: None,
    })
}

/// Everything a merge did, by id: stored with the merge (`track_merges.moved`) so it can
/// be undone exactly.
#[derive(Debug, Serialize, Deserialize)]
struct MergeRecord {
    kept_variant: Uuid,
    kept_internal_before: Uuid,
    kept_internal_after: Uuid,
    kept_external_before: Option<Uuid>,
    kept_external_after: Uuid,
    dupe_external_before: Option<Uuid>,
    dupe_external_after: Uuid,
    dupe_primary_variant: Uuid,
    /// The duplicate's variants, with their labels from before.
    variants: Vec<MovedVariant>,
    kept_file: Uuid,
    dupe_file: Uuid,
    file_pick: Side,
    /// The duplicate's file history rows (now the kept track's).
    history_moved: Vec<Uuid>,
    /// The row saying the file not picked became a previous file. None if both tracks
    /// played the same file.
    history_added: Option<Uuid>,
    /// Both sides' covers (not in the trash) and their order before.
    kept_covers: Vec<CoverPosition>,
    dupe_covers: Vec<CoverPosition>,
    /// All of the duplicate's covers that moved, trashed ones included.
    dupe_all_covers: Vec<Uuid>,
    /// Covers the merge put in the trash: the side not picked, in merges made before every
    /// cover was kept (2026-09-26). Empty now.
    covers_trashed: Vec<Uuid>,
    lyrics: Vec<Uuid>,
    sources: crate::db::sources::MovedSources,
    shares: Vec<Uuid>,
    redirected: Vec<Uuid>,
    /// The review flags the merge settled. Kept for the record only: an undo doesn't open
    /// them again (whoever undid the merge knows about the two tracks).
    flags: Vec<Uuid>,
    /// Users' plays, stars and ratings of the duplicate, combined into the kept track's.
    /// (Missing in merges recorded before annotations existed.)
    #[serde(default)]
    annotations: Vec<crate::db::annotations::CombinedAnnotation>,
    /// Playlist entries of the duplicate, now pointing at the kept track. (Missing in
    /// merges recorded before playlists existed.)
    #[serde(default)]
    playlist_entries: Vec<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
struct MovedVariant {
    id: Uuid,
    label: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct CoverPosition {
    id: Uuid,
    position: i16,
}

/// A merge into a track, for its page.
#[derive(Debug, Serialize)]
pub struct MergeInfo {
    pub id: Uuid,
    pub from_track_id: Uuid,
    pub from_title: String,
    pub merged_at: chrono::DateTime<chrono::Utc>,
    pub merged_by: Option<String>,
    pub undone_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Why it can't be undone (empty: it can).
    pub undo_blockers: Vec<String>,
}

/// The merges into a track, newest first.
pub async fn merges_into(conn: &mut PgConnection, track_id: Uuid) -> anyhow::Result<Vec<MergeInfo>> {
    let rows = sqlx::query!(
        r#"
        SELECT m.id, m.from_track_id, t.title AS from_title, m.merged_at, u.username AS "merged_by?",
               m.undone_at
        FROM track_merges m
        JOIN tracks t ON t.id = m.from_track_id
        LEFT JOIN users u ON u.id = m.merged_by
        WHERE m.into_track_id = $1
        ORDER BY m.id DESC
        "#,
        track_id
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut merges = Vec::new();
    for row in rows {
        let undo_blockers = if row.undone_at.is_some() {
            vec!["it was undone already".to_string()]
        } else {
            merge_undo_blockers(conn, row.id).await?
        };
        merges.push(MergeInfo {
            id: row.id,
            from_track_id: row.from_track_id,
            from_title: row.from_title,
            merged_at: row.merged_at,
            merged_by: row.merged_by,
            undone_at: row.undone_at,
            undo_blockers,
        });
    }
    Ok(merges)
}

/// Why a merge can't be undone, in plain words (empty: it can). A merge can be undone
/// only while nothing depends on it: nothing happened to the kept track since, and
/// nothing it moved or trashed has been purged.
pub async fn merge_undo_blockers(conn: &mut PgConnection, merge_id: Uuid) -> anyhow::Result<Vec<String>> {
    let Some(merge) = sqlx::query!(
        "SELECT into_track_id, from_track_id, moved, undone_at FROM track_merges WHERE id = $1",
        merge_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Err(EditRejected::NotFound("merge").into());
    };
    if merge.undone_at.is_some() {
        return Ok(vec!["it was undone already".to_string()]);
    }
    let Some(moved) = merge.moved else {
        return Ok(vec!["it was made before merges could be undone".to_string()]);
    };
    let record: MergeRecord = serde_json::from_value(moved)?;
    let (kept, dupe) = (merge.into_track_id, merge.from_track_id);

    // Checked as the system: whether something changed, not what, and nothing is returned
    // but these sentences.
    let system = crate::db::as_system(conn).await?;
    let mut blockers = Vec::new();
    let later_merge = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM track_merges WHERE into_track_id = $1 AND id > $2 AND undone_at IS NULL) AS "e!""#,
        kept,
        merge_id
    )
    .fetch_one(&mut *conn)
    .await?;
    if later_merge {
        blockers.push("another track was merged into it later (undo that first)".to_string());
    }
    let tracks = sqlx::query!(
        "SELECT id, file_id, primary_variant_id, merged_into FROM tracks WHERE id = ANY($1)",
        &[kept, dupe][..]
    )
    .fetch_all(&mut *conn)
    .await?;
    let kept_row = tracks.iter().find(|t| t.id == kept);
    let dupe_row = tracks.iter().find(|t| t.id == dupe);
    if dupe_row.and_then(|t| t.merged_into) != Some(kept) {
        blockers.push("the merged track doesn't redirect here anymore".to_string());
    }
    // "Changed" means the data differs from what the merge left, not just that there's a
    // newer revision: undoing a later merge writes revisions with the same data again.
    let latest_internal_data = sqlx::query_scalar!(
        "SELECT data FROM track_revisions WHERE variant_id = $1 ORDER BY id DESC LIMIT 1",
        record.kept_variant
    )
    .fetch_optional(&mut *conn)
    .await?;
    if latest_internal_data != Some(revision_data(conn, record.kept_internal_after).await?)
        || kept_row.and_then(|t| t.primary_variant_id) != Some(record.kept_variant)
    {
        blockers.push("its metadata (or primary variant) was changed after the merge".to_string());
    }
    // An album merge since that moved it (e.g. the singles merged along with this merge).
    let album_merged = sqlx::query_scalar!(
        r#"
        SELECT a.title FROM album_merges m JOIN albums a ON a.id = m.into_album_id
        WHERE m.id > $2 AND m.undone_at IS NULL
          AND m.moved->'tracks' @> jsonb_build_array(jsonb_build_object('track_id', $1::uuid))
        ORDER BY m.id DESC LIMIT 1
        "#,
        kept,
        merge_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(album) = album_merged {
        blockers.push(format!("an album it's on was merged into \"{album}\" since (undo that first, on \"{album}\"'s page)"));
    } else if latest_external(conn, kept).await?.map(|(_, data)| data)
        != Some(revision_data(conn, record.kept_external_after).await?)
    {
        blockers.push("its status, albums or relations changed after the merge".to_string());
    }
    if latest_external(conn, dupe).await?.map(|(_, data)| data)
        != Some(revision_data(conn, record.dupe_external_after).await?)
    {
        blockers.push("the merged track's relations changed after the merge".to_string());
    }
    let expected_file = record.file_pick.pick(record.kept_file, record.dupe_file);
    let later_file = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM track_file_history WHERE track_id = $1 AND id > $2) AS "e!""#,
        kept,
        // Without a row of its own, the merge's id (also a UUIDv7) marks the moment.
        record.history_added.unwrap_or(merge_id)
    )
    .fetch_one(&mut *conn)
    .await?;
    if kept_row.and_then(|t| t.file_id) != Some(expected_file) || later_file {
        blockers.push("its file was replaced after the merge".to_string());
    }
    let not_picked = record.file_pick.pick(record.dupe_file, record.kept_file);
    let purged = sqlx::query_scalar!("SELECT purged_at IS NOT NULL AS \"p!\" FROM files WHERE id = $1", not_picked)
        .fetch_one(&mut *conn)
        .await?;
    if purged {
        blockers.push("the file that wasn't picked has been purged".to_string());
    }
    let variant_ids: Vec<Uuid> = record.variants.iter().map(|v| v.id).collect();
    let variants_here = sqlx::query_scalar!(
        r#"SELECT count(*) AS "n!" FROM track_variants WHERE id = ANY($1) AND track_id = $2"#,
        &variant_ids,
        kept
    )
    .fetch_one(&mut *conn)
    .await?;
    if variants_here as usize != variant_ids.len() {
        blockers.push("the variants that came with the merge changed".to_string());
    }
    let covers_left = sqlx::query_scalar!(
        r#"SELECT count(*) AS "n!" FROM covers WHERE id = ANY($1)"#,
        &record.covers_trashed
    )
    .fetch_one(&mut *conn)
    .await?;
    if covers_left as usize != record.covers_trashed.len() {
        blockers.push("covers it put in the trash have been purged".to_string());
    }
    let mut source_ids = record.sources.moved.clone();
    source_ids.extend(record.sources.joined.iter().map(|j| j.into_source));
    let sources_left = sqlx::query_scalar!(
        r#"SELECT count(DISTINCT id) AS "n!" FROM sources WHERE id = ANY($1)"#,
        &source_ids
    )
    .fetch_one(&mut *conn)
    .await?;
    let distinct: std::collections::BTreeSet<Uuid> = source_ids.iter().copied().collect();
    if sources_left as usize != distinct.len() {
        blockers.push("sources that came with the merge have been purged".to_string());
    }
    system.end(conn).await?;
    Ok(blockers)
}

/// Undoes a merge: gives back both tracks as they were before it (see `merge_tracks`).
/// Refused, listing why, unless nothing depends on it (`merge_undo_blockers`). Both tracks
/// must be visible to the user.
pub async fn undo_track_merge(conn: &mut PgConnection, merge_id: Uuid, reason: &str) -> anyhow::Result<Uuid> {
    let Some(merge) = sqlx::query!(
        "SELECT into_track_id, from_track_id, moved FROM track_merges WHERE id = $1",
        merge_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Err(EditRejected::NotFound("merge").into());
    };
    let (kept, dupe) = (merge.into_track_id, merge.from_track_id);
    // Lock both (through row-level security: both must be visible).
    let locked = sqlx::query_scalar!(
        "SELECT id FROM tracks WHERE id = ANY($1) ORDER BY id FOR UPDATE",
        &[kept, dupe][..]
    )
    .fetch_all(&mut *conn)
    .await?;
    if locked.len() != 2 {
        return Err(EditRejected::NotFound("track").into());
    }
    let blockers = merge_undo_blockers(conn, merge_id).await?;
    if !blockers.is_empty() {
        return Err(invalid(format!("this merge can't be undone: {}", blockers.join("; "))));
    }
    let record: MergeRecord = serde_json::from_value(merge.moved.unwrap_or_default())?;
    let reason = if reason.trim().is_empty() {
        format!("undid merge {merge_id}")
    } else {
        reason.to_string()
    };

    let system = crate::db::as_system(conn).await?;

    // 1. The kept track's metadata as it was.
    let before = sqlx::query_scalar!("SELECT data FROM track_revisions WHERE id = $1", record.kept_internal_before)
        .fetch_one(&mut *conn)
        .await?;
    let before: TrackMetadata = serde_json::from_value(before)?;
    write_internal(conn, kept, record.kept_variant, None, &before, Source::Restore, &reason, false).await?;

    // 2. Variants back (with their labels), so the duplicate has metadata again.
    for variant in &record.variants {
        sqlx::query!(
            "UPDATE track_variants SET track_id = $2, label = $3 WHERE id = $1",
            variant.id,
            dupe,
            variant.label
        )
        .execute(&mut *conn)
        .await?;
    }

    // 3. Files: each track its own again; the duplicate stops redirecting.
    if let Some(history_added) = record.history_added {
        sqlx::query!("DELETE FROM track_file_history WHERE id = $1", history_added)
            .execute(&mut *conn)
            .await?;
    }
    sqlx::query!(
        "UPDATE track_file_history SET track_id = $2 WHERE id = ANY($1)",
        &record.history_moved,
        dupe
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!("UPDATE tracks SET file_id = $2 WHERE id = $1", kept, record.kept_file)
        .execute(&mut *conn)
        .await?;
    sqlx::query!(
        r#"
        UPDATE tracks SET file_id = $2, merged_into = NULL, primary_variant_id = $3, updated_at = now()
        WHERE id = $1
        "#,
        dupe,
        record.dupe_file,
        record.dupe_primary_variant
    )
    .execute(&mut *conn)
    .await?;
    // The file that wasn't picked may have been put in the trash since.
    sqlx::query!(
        "UPDATE files SET trashed_at = NULL, trashed_by = NULL WHERE id = ANY($1) AND purged_at IS NULL",
        &[record.kept_file, record.dupe_file][..]
    )
    .execute(&mut *conn)
    .await?;
    if let Some((_, data)) = latest_internal(conn, dupe, record.dupe_primary_variant).await? {
        apply_internal(conn, dupe, &data).await?;
    }

    // 4. Albums and relations as they were (the relation between the two comes back too).
    for (track, revision) in [(kept, record.kept_external_before), (dupe, record.dupe_external_before)] {
        let facts: TrackFacts = match revision {
            Some(id) => {
                let data = sqlx::query_scalar!("SELECT data FROM track_revisions WHERE id = $1", id)
                    .fetch_one(&mut *conn)
                    .await?;
                serde_json::from_value(data)?
            }
            None => TrackFacts::default(),
        };
        write_external(conn, track, None, &facts, Source::Restore, &reason).await?;
    }

    // 5. Covers back, the ones the merge trashed out of the trash, the old order.
    sqlx::query!(
        "UPDATE covers SET track_id = $2 WHERE id = ANY($1)",
        &record.dupe_all_covers,
        dupe
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "UPDATE covers SET trashed_at = NULL, trashed_by = NULL WHERE id = ANY($1)",
        &record.covers_trashed
    )
    .execute(&mut *conn)
    .await?;
    for side in [&record.kept_covers, &record.dupe_covers] {
        let ids: Vec<Uuid> = side.iter().map(|c| c.id).collect();
        let positions: Vec<i16> = side.iter().map(|c| c.position).collect();
        sqlx::query!(
            r#"
            UPDATE covers c SET position = p.position
            FROM unnest($1::uuid[], $2::smallint[]) AS p(id, position)
            WHERE c.id = p.id
            "#,
            &ids,
            &positions
        )
        .execute(&mut *conn)
        .await?;
    }

    // 6. Lyrics, sources, playlist entries (those still on the kept track).
    sqlx::query!("UPDATE lyrics SET track_id = $2 WHERE id = ANY($1)", &record.lyrics, dupe)
        .execute(&mut *conn)
        .await?;
    sqlx::query!(
        "UPDATE playlist_entries SET track_id = $2 WHERE id = ANY($1) AND track_id = $3",
        &record.playlist_entries,
        dupe,
        kept
    )
    .execute(&mut *conn)
    .await?;
    crate::db::sources::unmove_all(conn, &record.sources, SourceOwner::Track(dupe), SourceOwner::Track(kept)).await?;
    // The groupings the merge put the kept track in (the other one is still in them).
    crate::db::groupings::undo_follow(conn, dupe, kept, &reason).await?;

    // 7. Links and redirects as they were. (Review flags stay settled, see `MergeRecord::flags`.)
    sqlx::query!("UPDATE shares SET track_id = $2 WHERE id = ANY($1)", &record.shares, dupe)
        .execute(&mut *conn)
        .await?;
    // Users' plays, stars and ratings: the kept track's lose the duplicate's again.
    crate::db::annotations::split(conn, crate::db::annotations::Item::Track(kept), &record.annotations).await?;
    sqlx::query!("UPDATE tracks SET merged_into = $2 WHERE id = ANY($1)", &record.redirected, dupe)
        .execute(&mut *conn)
        .await?;
    sqlx::query!(
        "UPDATE track_merges SET undone_at = now(), undone_by = current_app_user() WHERE id = $1",
        merge_id
    )
    .execute(&mut *conn)
    .await?;

    system.end(conn).await?;
    Ok(dupe)
}

async fn revision_data(conn: &mut PgConnection, revision_id: Uuid) -> sqlx::Result<serde_json::Value> {
    sqlx::query_scalar!("SELECT data FROM track_revisions WHERE id = $1", revision_id)
        .fetch_one(conn)
        .await
}

/// A track's covers that aren't in the trash, with their positions.
async fn cover_positions(conn: &mut PgConnection, track_id: Uuid) -> sqlx::Result<Vec<CoverPosition>> {
    sqlx::query_as!(
        CoverPosition,
        "SELECT id, position FROM covers WHERE track_id = $1 AND trashed_at IS NULL ORDER BY position, id",
        track_id
    )
    .fetch_all(conn)
    .await
}

/// Numbers covers 0, 1, 2... in the given order.
async fn set_cover_positions(conn: &mut PgConnection, ids: &[Uuid]) -> sqlx::Result<()> {
    sqlx::query!(
        r#"
        UPDATE covers c SET position = (o.n - 1)::smallint
        FROM unnest($1::uuid[]) WITH ORDINALITY AS o(id, n)
        WHERE c.id = o.id
        "#,
        ids
    )
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn side<'a>(
        title: &'a str,
        credits_count: usize,
        release_date: Option<&'a str>,
        genres: &'a [String],
        comment: Option<&'a str>,
        status: &'a str,
        is_original_file: bool,
        codec: Option<&'a str>,
        size_bytes: i64,
    ) -> MergeSide<'a> {
        MergeSide { title, credits_count, release_date, genres, comment, status, is_original_file, codec, size_bytes }
    }

    #[test]
    fn smart_picks_prefers_richer_metadata_and_better_file() {
        let g_short = vec!["Pop".to_string()];
        let g_long = vec!["Alternative Rock".to_string()];
        let left = side("Song", 1, Some("2021-05-12"), &g_short, Some("short"), "released", false, Some("mp3"), 5_000);
        let right = side("Song (Extended)", 2, Some("2020-01-01"), &g_long, Some("much longer comment"), "unreleased", false, Some("flac"), 4_000);
        let picks = smart_merge_picks(&left, &right);
        assert_eq!(picks.title, Side::Right);
        assert_eq!(picks.credits, Side::Right);
        assert_eq!(picks.release_date, Side::Right);
        assert_eq!(picks.genres, Side::Right);
        assert_eq!(picks.comment, Side::Right);
        assert_eq!(picks.status, Side::Right);
        assert_eq!(picks.file, Side::Right);
        assert_eq!(picks.covers, Side::Left);
    }

    #[test]
    fn smart_picks_always_prefers_og_file() {
        // An OG MP3 beats a non-OG WAV.
        let left = side("Song", 1, None, &[], None, "released", false, Some("wav"), 50_000);
        let right = side("Song", 1, None, &[], None, "released", true, Some("mp3"), 3_000);
        assert_eq!(smart_merge_picks(&left, &right).file, Side::Right);

        // Left OG MP3 beats right non-OG WAV.
        assert_eq!(smart_merge_picks(&right, &left).file, Side::Left);

        // When both are OG files, fall back to format rank and size.
        let og_mp3 = side("Song", 1, None, &[], None, "released", true, Some("mp3"), 5_000);
        let og_flac = side("Song", 1, None, &[], None, "released", true, Some("flac"), 4_000);
        assert_eq!(smart_merge_picks(&og_mp3, &og_flac).file, Side::Right);
    }

    #[test]
    fn smart_picks_ties_and_non_default_status_stay_left() {
        let g_a = vec!["Pop".to_string(), "Rap".to_string()]; // "Pop, Rap" (8 chars)
        let g_b = vec!["Synthpop".to_string()]; // "Synthpop" (8 chars)
        let left = side("Same", 2, Some("2020"), &g_a, Some("abc"), "leaked", false, Some("flac"), 10_000);
        let right = side("Same", 2, Some("2020"), &g_b, Some("xyz"), "unreleased", false, Some("flac"), 10_000);
        let picks = smart_merge_picks(&left, &right);
        assert_eq!(picks, MergePicks::default());
    }

    #[test]
    fn smart_picks_genres_uses_total_character_length() {
        let g_two_short = vec!["Pop".to_string(), "Rap".to_string()]; // "Pop, Rap" = 8
        let g_one_long = vec!["Alternative Rock".to_string()]; // 16
        let left = side("T", 1, None, &g_two_short, None, "released", false, None, 0);
        let right = side("T", 1, None, &g_one_long, None, "released", false, None, 0);
        assert_eq!(smart_merge_picks(&left, &right).genres, Side::Right);
    }

    #[test]
    fn release_date_prefers_present_more_specific_same_period_else_older() {
        assert_eq!(pick_release_date(None, None), Side::Left);
        assert_eq!(pick_release_date(Some("2021"), None), Side::Left);
        assert_eq!(pick_release_date(None, Some("2021")), Side::Right);
        assert_eq!(pick_release_date(Some(""), Some("2021")), Side::Right);
        // Same period, different precision: more specific wins.
        assert_eq!(pick_release_date(Some("2021"), Some("2021-05-12")), Side::Right);
        assert_eq!(pick_release_date(Some("2021-05-12"), Some("2021")), Side::Left);
        assert_eq!(pick_release_date(Some("2021-05"), Some("2021-05-12")), Side::Right);
        assert_eq!(pick_release_date(Some("2021-05-12"), Some("2021-05-12T11:11:11Z")), Side::Right);
        // Different periods: strictly older wins.
        assert_eq!(pick_release_date(Some("2021-05-12"), Some("2020")), Side::Right);
        assert_eq!(pick_release_date(Some("2020"), Some("2021-05-12")), Side::Left);
        assert_eq!(pick_release_date(Some("2021-05-12"), Some("2021-04")), Side::Right);
        assert_eq!(pick_release_date(Some("2021-04-30"), Some("2021-05-01")), Side::Left);
    }
}
