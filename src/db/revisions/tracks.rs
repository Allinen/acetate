//! Track revisions (internal metadata, external facts, variants, duplication, and restores).

use std::collections::{BTreeSet, HashMap};

use sqlx::PgConnection;
use uuid::Uuid;

use super::resolve::{check_credits, check_facts, resolve_albums, resolve_credits};
use super::{EditRejected, Source, Written, check_base, invalid, restore_reason, same_data};
use crate::model::{AlbumMembership, Credit, Relation, TrackFacts, TrackMetadata, diff_relations};

/// Creates a track with its first variant and revision 0 of both kinds. The only way
/// tracks are created (by ingest, and by `duplicate_track`).
pub async fn create_track(
    conn: &mut PgConnection,
    file_id: Uuid,
    meta: &TrackMetadata,
    facts: &TrackFacts,
    variant_label: &str,
    reason: &str,
) -> anyhow::Result<Uuid> {
    create_track_from(conn, file_id, meta, facts, variant_label, Source::Import, reason).await
}

async fn create_track_from(
    conn: &mut PgConnection,
    file_id: Uuid,
    meta: &TrackMetadata,
    facts: &TrackFacts,
    variant_label: &str,
    source: Source,
    reason: &str,
) -> anyhow::Result<Uuid> {
    // Generate the ids up front: the track points at its variant and the variant points
    // at the track. The FK from tracks to track_variants is DEFERRABLE, so it's only
    // checked at COMMIT, by which point both rows exist. (Same for `file_id`: the file
    // row is inserted later in the transaction.)
    let track_id = Uuid::now_v7();
    let variant_id = Uuid::now_v7();

    // Checked up front: the row below already needs a valid status.
    facts.validate(track_id).map_err(invalid)?;
    check_facts(conn, facts).await?;

    // Placeholder values for the NOT NULL columns; the revisions below set the real ones.
    sqlx::query!(
        r#"
        INSERT INTO tracks (id, file_id, status, primary_variant_id, title)
        VALUES ($1, $2, $3, $4, $5)
        "#,
        track_id,
        file_id,
        facts.status,
        variant_id,
        meta.title,
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "INSERT INTO track_variants (id, track_id, label) VALUES ($1, $2, $3)",
        variant_id,
        track_id,
        variant_label,
    )
    .execute(&mut *conn)
    .await?;

    // Revision 0 may lack a title: what the file's tags said, when an edit in the same
    // transaction gives one (see `ingest::IngestOptions::edited_after`, whose caller checks it does).
    meta.validate_credits().map_err(invalid)?;
    write_internal_unchecked(conn, track_id, variant_id, None, meta, source, reason, false).await?;
    write_external(conn, track_id, None, facts, source, reason).await?;
    Ok(track_id)
}

/// Makes a copy of a track, e.g. to take one of two songs that ended up on one track
/// back out: the copy then plays the other one (one of the previous files it has too).
///
/// The copy has the track's shown metadata and status, plays the same file, has the same
/// previous files (its file history, copied) and copies of its covers, and the same
/// access. Not its albums (it would clash on track numbers), relations, lyrics, sources,
/// other variants, or anyone's plays and ratings. Returns the copy's id.
pub async fn duplicate_track(conn: &mut PgConnection, track_id: Uuid, reason: &str) -> anyhow::Result<Uuid> {
    let Some(track) = sqlx::query!(
        "SELECT title, file_id, primary_variant_id, merged_into, is_restricted FROM tracks WHERE id = $1 FOR UPDATE",
        track_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Err(EditRejected::NotFound("track").into());
    };
    if track.merged_into.is_some() {
        return Err(invalid("this track was merged into another one".to_string()));
    }
    let (Some(file_id), Some(variant)) = (track.file_id, track.primary_variant_id) else {
        return Err(invalid("the track needs a file and metadata".to_string()));
    };
    let Some((_, meta)) = latest_internal(conn, track_id, variant).await? else {
        return Err(invalid("the track needs metadata".to_string()));
    };
    let facts = TrackFacts { status: current_facts(conn, track_id).await?.status, albums: Vec::new(), relations: Vec::new() };
    let reason = if reason.trim().is_empty() { format!("duplicate of \"{}\" ({track_id})", track.title) } else { reason.trim().to_string() };
    let copy = create_track_from(conn, file_id, &meta, &facts, "Duplicate", Source::Edit, &reason).await?;

    // Its previous files: the same history, in the same order.
    sqlx::query!(
        r#"
        INSERT INTO track_file_history (track_id, old_file_id, new_file_id, replaced_at, replaced_by, reason)
        SELECT $2, old_file_id, new_file_id, replaced_at, replaced_by, reason
        FROM track_file_history WHERE track_id = $1 ORDER BY id
        "#,
        track_id,
        copy
    )
    .execute(&mut *conn)
    .await?;
    let covers = sqlx::query_scalar!("SELECT id FROM covers WHERE track_id = $1 AND trashed_at IS NULL ORDER BY position, id", track_id)
        .fetch_all(&mut *conn)
        .await?;
    for cover in covers {
        crate::db::covers::copy(conn, crate::db::covers::CoverOwner::Track(copy), cover).await?;
    }
    if track.is_restricted {
        let groups = sqlx::query_scalar!("SELECT group_id FROM track_access WHERE track_id = $1", track_id)
            .fetch_all(&mut *conn)
            .await?;
        crate::db::access::set(conn, copy, true, &groups, &reason).await?;
    }
    Ok(copy)
}

/// Writes an internal revision: new metadata for one variant of a track. Applied to the
/// track's current state if it's the primary variant.
#[allow(clippy::too_many_arguments)]
pub async fn write_internal(
    conn: &mut PgConnection,
    track_id: Uuid,
    variant_id: Uuid,
    base: Option<Uuid>,
    data: &TrackMetadata,
    source: Source,
    reason: &str,
    is_canon: bool,
) -> anyhow::Result<Written> {
    data.validate().map_err(invalid)?;
    write_internal_unchecked(conn, track_id, variant_id, base, data, source, reason, is_canon).await
}

/// `write_internal` without checking the data first (the caller has).
#[allow(clippy::too_many_arguments)]
async fn write_internal_unchecked(
    conn: &mut PgConnection,
    track_id: Uuid,
    variant_id: Uuid,
    base: Option<Uuid>,
    data: &TrackMetadata,
    source: Source,
    reason: &str,
    is_canon: bool,
) -> anyhow::Result<Written> {
    // Credits to merged artists/aliases point at where they were merged into.
    let resolved = TrackMetadata {
        credits: resolve_credits(conn, &data.credits).await?,
        ..data.clone()
    };
    let data = &resolved;

    // Locking the variant row makes concurrent edits of it wait for each other, so the
    // base check below can't be raced.
    let Some(track) = sqlx::query!(
        r#"
        SELECT t.primary_variant_id
        FROM track_variants v
        JOIN tracks t ON t.id = v.track_id
        WHERE v.id = $1 AND v.track_id = $2
        FOR UPDATE OF v
        "#,
        variant_id,
        track_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Err(EditRejected::NotFound("variant").into());
    };

    let latest = sqlx::query!(
        "SELECT id, data FROM track_revisions WHERE variant_id = $1 ORDER BY id DESC LIMIT 1",
        variant_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    check_base(base, latest.as_ref().map(|r| r.id))?;

    // Credits of artists the user can't see are carried over unchanged, like relations
    // with hidden tracks in `write_external`. (Only possible on a variant that isn't
    // primary: a credit on the primary variant makes the artist visible.)
    let hidden = match &latest {
        Some(latest) => hidden_credits(conn, &latest.data).await?,
        None => Vec::new(),
    };
    let mut stored = data.clone();
    stored.credits.extend(hidden);

    if let Some(latest) = &latest
        && same_data(&latest.data, &stored)
    {
        return Ok(Written {
            revision_id: latest.id,
            changed: false,
        });
    }
    check_credits(conn, &data.credits).await?;

    let revision_id = sqlx::query_scalar!(
        r#"
        INSERT INTO track_revisions (track_id, variant_id, kind, source, reason, is_canon, data)
        VALUES ($1, $2, 'internal', $3, $4, $5, $6)
        RETURNING id
        "#,
        track_id,
        variant_id,
        source.as_str(),
        reason,
        is_canon,
        serde_json::to_value(&stored)?,
    )
    .fetch_one(&mut *conn)
    .await?;

    if track.primary_variant_id == Some(variant_id) {
        apply_internal(conn, track_id, &stored).await?;
        // Someone chose the credits: an ambiguous artist name they settle is settled.
        if source == Source::Edit {
            let before = latest.map(|l| serde_json::from_value::<TrackMetadata>(l.data)).transpose()?.map(|m| m.credits).unwrap_or_default();
            crate::db::review::settle_ambiguous_by_edit(conn, track_id, &before, &stored.credits).await?;
        }
    }
    Ok(Written {
        revision_id,
        changed: true,
    })
}

/// The credits in a variant's revision data whose artist the transaction's user can't see.
async fn hidden_credits(conn: &mut PgConnection, data: &serde_json::Value) -> anyhow::Result<Vec<Credit>> {
    let credits = serde_json::from_value::<TrackMetadata>(data.clone())?.credits;
    let ids: Vec<Uuid> = credits.iter().map(|c| c.artist_id).collect();
    let visible = sqlx::query_scalar!("SELECT id FROM artists WHERE id = ANY($1)", &ids)
        .fetch_all(&mut *conn)
        .await?;
    Ok(credits
        .into_iter()
        .filter(|c| !visible.contains(&c.artist_id))
        .collect())
}

/// Copies a variant's metadata onto the track's current state.
pub(super) async fn apply_internal(
    conn: &mut PgConnection,
    track_id: Uuid,
    data: &TrackMetadata,
) -> anyhow::Result<()> {
    sqlx::query!(
        r#"
        UPDATE tracks SET title = $2, release_date = $3, genres = $4, updated_at = now()
        WHERE id = $1
        "#,
        track_id,
        data.title,
        data.release_date,
        &data.genres,
    )
    .execute(&mut *conn)
    .await?;

    sqlx::query!("DELETE FROM track_credits WHERE track_id = $1", track_id)
        .execute(&mut *conn)
        .await?;
    for (position, credit) in data.credits.iter().enumerate() {
        sqlx::query!(
            r#"
            INSERT INTO track_credits (track_id, artist_id, role, alias_id, position)
            VALUES ($1, $2, $3, $4, $5)
            "#,
            track_id,
            credit.artist_id,
            credit.role,
            credit.alias_id,
            position as i16,
        )
        .execute(&mut *conn)
        .await?;
    }

    // The artist text is derived from the credits just written.
    sqlx::query!(
        "UPDATE tracks SET artist_display = artist_display_of(id) WHERE id = $1",
        track_id
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Writes an external revision: new status, albums and relations for a track.
///
/// Relations are stored from both sides, so changing one also changes the other track.
/// That track then gets an external revision too, recording its new relations.
pub async fn write_external(
    conn: &mut PgConnection,
    track_id: Uuid,
    base: Option<Uuid>,
    facts: &TrackFacts,
    source: Source,
    reason: &str,
) -> anyhow::Result<Written> {
    let resolved = TrackFacts {
        albums: resolve_albums(conn, &facts.albums).await?,
        ..facts.clone()
    };
    let facts = &resolved;
    facts.validate(track_id).map_err(invalid)?;

    // Lock this track and every track whose relations might change (currently related,
    // or about to be), in id order so two edits can't wait on each other forever.
    let mut involved: BTreeSet<Uuid> = current_relations(conn, track_id)
        .await?
        .into_iter()
        .map(|r| r.track_id)
        .collect();
    involved.insert(track_id);
    involved.extend(facts.relations.iter().map(|r| r.track_id));
    let mut locked = lock_tracks(conn, &involved).await?;
    if !locked.contains(&track_id) {
        return Err(EditRejected::NotFound("track").into());
    }
    let unknown: Vec<String> = facts
        .relations
        .iter()
        .filter(|r| !locked.contains(&r.track_id))
        .map(|r| r.track_id.to_string())
        .collect();
    if !unknown.is_empty() {
        return Err(invalid(format!("unknown tracks: {}", unknown.join(", "))));
    }

    // Relations with tracks the user can't see are neither in `facts` (they'd be "unknown
    // tracks" above) nor in what row-level security lets us read or delete below. They're
    // carried over unchanged, so the revision still records the whole picture.
    let hidden = hidden_relations(conn, track_id).await?;
    let mut stored = facts.clone();
    stored.relations.extend(hidden);

    let latest = latest_external(conn, track_id).await?;
    check_base(base, latest.as_ref().map(|(id, _)| *id))?;
    if let Some((latest_id, latest_data)) = &latest
        && same_data(latest_data, &stored)
    {
        return Ok(Written {
            revision_id: *latest_id,
            changed: false,
        });
    }
    check_facts(conn, facts).await?;

    // Status and albums.
    sqlx::query!(
        "UPDATE tracks SET status = $2, updated_at = now() WHERE id = $1",
        track_id,
        facts.status
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!("DELETE FROM album_tracks WHERE track_id = $1", track_id)
        .execute(&mut *conn)
        .await?;
    for album in &facts.albums {
        sqlx::query!(
            r#"
            INSERT INTO album_tracks (album_id, track_id, disc_number, track_number)
            VALUES ($1, $2, $3, $4)
            "#,
            album.album_id,
            track_id,
            album.disc_number,
            album.track_number,
        )
        .execute(&mut *conn)
        .await?;
    }

    // Relations: re-read now that everything is locked, and change only the difference.
    let current = current_relations(conn, track_id).await?;
    let (added, removed) = diff_relations(&current, &facts.relations);
    // A relation removed from a track that wasn't locked above (added by someone else just
    // before we locked): lock it too before touching it.
    let late: BTreeSet<Uuid> = removed
        .iter()
        .map(|r| r.track_id)
        .filter(|id| !locked.contains(id))
        .collect();
    if !late.is_empty() {
        locked.extend(lock_tracks(conn, &late).await?);
    }
    let inverse = inverse_kinds(conn).await?;
    for relation in &removed {
        sqlx::query!(
            r#"
            DELETE FROM track_relations
            WHERE (from_track_id = $1 AND kind = $2 AND to_track_id = $3)
               OR (from_track_id = $3 AND kind = $4 AND to_track_id = $1)
            "#,
            track_id,
            relation.kind,
            relation.track_id,
            inverse[&relation.kind],
        )
        .execute(&mut *conn)
        .await?;
    }
    for relation in &added {
        // Both halves; the deferred trigger checks at COMMIT that they're both there.
        sqlx::query!(
            r#"
            INSERT INTO track_relations (from_track_id, kind, to_track_id)
            VALUES ($1, $2, $3), ($3, $4, $1)
            ON CONFLICT DO NOTHING
            "#,
            track_id,
            relation.kind,
            relation.track_id,
            inverse[&relation.kind],
        )
        .execute(&mut *conn)
        .await?;
    }

    let revision_id = insert_external(conn, track_id, &stored, source, reason).await?;

    // The other side of every changed relation gets a revision with its new relations.
    // Its *whole* current facts, including relations to tracks this user can't see (read
    // as the system; nothing of it is returned).
    let others: BTreeSet<Uuid> = added.iter().chain(&removed).map(|r| r.track_id).collect();
    if !others.is_empty() {
        let title = sqlx::query_scalar!("SELECT title FROM tracks WHERE id = $1", track_id)
            .fetch_one(&mut *conn)
            .await?;
        let other_reason = format!("relation changed on \"{title}\"");
        for other in others {
            let system = crate::db::as_system(conn).await?;
            let facts = current_facts(conn, other).await?;
            system.end(conn).await?;
            insert_external(conn, other, &facts, source, &other_reason).await?;
        }
    }

    Ok(Written {
        revision_id,
        changed: true,
    })
}

async fn insert_external(
    conn: &mut PgConnection,
    track_id: Uuid,
    facts: &TrackFacts,
    source: Source,
    reason: &str,
) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar!(
        r#"
        INSERT INTO track_revisions (track_id, kind, source, reason, data)
        VALUES ($1, 'external', $2, $3, $4)
        RETURNING id
        "#,
        track_id,
        source.as_str(),
        reason,
        serde_json::to_value(facts)?,
    )
    .fetch_one(&mut *conn)
    .await?)
}

pub(crate) async fn latest_external(
    conn: &mut PgConnection,
    track_id: Uuid,
) -> sqlx::Result<Option<(Uuid, serde_json::Value)>> {
    let row = sqlx::query!(
        r#"
        SELECT id, data FROM track_revisions
        WHERE track_id = $1 AND kind = 'external'
        ORDER BY id DESC LIMIT 1
        "#,
        track_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|r| (r.id, r.data)))
}

/// Locks the given tracks (those that exist) and returns their ids.
async fn lock_tracks(
    conn: &mut PgConnection,
    ids: &BTreeSet<Uuid>,
) -> sqlx::Result<BTreeSet<Uuid>> {
    let ids: Vec<Uuid> = ids.iter().copied().collect();
    let locked = sqlx::query_scalar!(
        "SELECT id FROM tracks WHERE id = ANY($1) ORDER BY id FOR UPDATE",
        &ids
    )
    .fetch_all(&mut *conn)
    .await?;
    Ok(locked.into_iter().collect())
}

/// A track's current relations, seen from it.
pub async fn current_relations(conn: &mut PgConnection, track_id: Uuid) -> sqlx::Result<Vec<Relation>> {
    sqlx::query_as!(
        Relation,
        r#"
        SELECT kind, to_track_id AS track_id FROM track_relations
        WHERE from_track_id = $1
        ORDER BY kind, to_track_id
        "#,
        track_id
    )
    .fetch_all(&mut *conn)
    .await
}

/// The track's relations with tracks the transaction's user can't see.
async fn hidden_relations(conn: &mut PgConnection, track_id: Uuid) -> sqlx::Result<Vec<Relation>> {
    let visible = current_relations(conn, track_id).await?;
    let system = crate::db::as_system(conn).await?;
    let all = current_relations(conn, track_id).await?;
    system.end(conn).await?;
    Ok(all.into_iter().filter(|r| !visible.contains(r)).collect())
}

/// `facts` without what the transaction's user can't see: relations with hidden tracks,
/// and hidden albums. For restoring an old revision: only its visible part is restored
/// (`write_external` keeps the current hidden part).
async fn visible_facts(conn: &mut PgConnection, facts: TrackFacts) -> sqlx::Result<TrackFacts> {
    let track_ids: Vec<Uuid> = facts.relations.iter().map(|r| r.track_id).collect();
    let visible_tracks = sqlx::query_scalar!("SELECT id FROM tracks WHERE id = ANY($1)", &track_ids)
        .fetch_all(&mut *conn)
        .await?;
    let album_ids: Vec<Uuid> = facts.albums.iter().map(|a| a.album_id).collect();
    let visible_albums = sqlx::query_scalar!("SELECT id FROM albums WHERE id = ANY($1)", &album_ids)
        .fetch_all(&mut *conn)
        .await?;
    Ok(TrackFacts {
        status: facts.status,
        albums: facts
            .albums
            .into_iter()
            .filter(|a| visible_albums.contains(&a.album_id))
            .collect(),
        relations: facts
            .relations
            .into_iter()
            .filter(|r| visible_tracks.contains(&r.track_id))
            .collect(),
    })
}

/// A track's facts as they currently are in the tables.
pub(in crate::db) async fn current_facts(conn: &mut PgConnection, track_id: Uuid) -> sqlx::Result<TrackFacts> {
    let status = sqlx::query_scalar!("SELECT status FROM tracks WHERE id = $1", track_id)
        .fetch_one(&mut *conn)
        .await?;
    let albums = sqlx::query_as!(
        AlbumMembership,
        r#"
        SELECT album_id, disc_number, track_number FROM album_tracks
        WHERE track_id = $1 ORDER BY album_id
        "#,
        track_id
    )
    .fetch_all(&mut *conn)
    .await?;
    let relations = current_relations(conn, track_id).await?;
    Ok(TrackFacts {
        status,
        albums,
        relations,
    })
}

/// Relation kind -> its inverse (remix_of -> remix_to, alternate -> alternate).
async fn inverse_kinds(conn: &mut PgConnection) -> sqlx::Result<HashMap<String, String>> {
    let rows = sqlx::query!(r#"SELECT word AS "kind!", inverse AS "inverse_kind!" FROM vocabulary WHERE list = 'relation_kind'"#)
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows.into_iter().map(|r| (r.kind, r.inverse_kind)).collect())
}

// ---- Variants ----

/// Creates a new variant of a track, starting as a copy of `copy_from` (default: the
/// primary variant). Returns the variant id and its first revision.
pub async fn create_variant(
    conn: &mut PgConnection,
    track_id: Uuid,
    label: &str,
    copy_from: Option<Uuid>,
) -> anyhow::Result<(Uuid, Written)> {
    if label.trim().is_empty() {
        return Err(invalid("label can't be empty".to_string()));
    }
    let Some(primary) = sqlx::query_scalar!(
        "SELECT primary_variant_id FROM tracks WHERE id = $1 FOR UPDATE",
        track_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Err(EditRejected::NotFound("track").into());
    };
    let from = copy_from.or(primary).ok_or(EditRejected::NotFound("variant"))?;
    let data = latest_internal(conn, track_id, from)
        .await?
        .ok_or(EditRejected::NotFound("variant to copy"))?
        .1;

    let variant_id = sqlx::query_scalar!(
        "INSERT INTO track_variants (track_id, label) VALUES ($1, $2) RETURNING id",
        track_id,
        label
    )
    .fetch_one(&mut *conn)
    .await?;
    let written = write_internal(
        conn,
        track_id,
        variant_id,
        None,
        &data,
        Source::Edit,
        "variant created",
        false,
    )
    .await?;
    Ok((variant_id, written))
}

/// A new variant of a track, named `label`, its first revision `data` (nothing copied).
/// Returns the variant id and that revision.
pub async fn add_variant(
    conn: &mut PgConnection,
    track_id: Uuid,
    label: &str,
    data: &TrackMetadata,
    source: Source,
    reason: &str,
) -> anyhow::Result<(Uuid, Written)> {
    if label.trim().is_empty() {
        return Err(invalid("label can't be empty".to_string()));
    }
    data.validate().map_err(invalid)?;
    let exists = sqlx::query_scalar!("SELECT id FROM tracks WHERE id = $1 AND merged_into IS NULL FOR UPDATE", track_id)
        .fetch_optional(&mut *conn)
        .await?;
    if exists.is_none() {
        return Err(EditRejected::NotFound("track").into());
    }
    let variant_id = sqlx::query_scalar!(
        "INSERT INTO track_variants (track_id, label) VALUES ($1, $2) RETURNING id",
        track_id,
        label.trim()
    )
    .fetch_one(&mut *conn)
    .await?;
    let written = write_internal(conn, track_id, variant_id, None, data, source, reason, false).await?;
    Ok((variant_id, written))
}

pub async fn rename_variant(
    conn: &mut PgConnection,
    track_id: Uuid,
    variant_id: Uuid,
    label: &str,
) -> anyhow::Result<()> {
    if label.trim().is_empty() {
        return Err(invalid("label can't be empty".to_string()));
    }
    let result = sqlx::query!(
        "UPDATE track_variants SET label = $3 WHERE id = $1 AND track_id = $2",
        variant_id,
        track_id,
        label
    )
    .execute(&mut *conn)
    .await?;
    if result.rows_affected() == 0 {
        return Err(EditRejected::NotFound("variant").into());
    }
    Ok(())
}

/// Makes a variant the one that's shown, applying its latest metadata to the track.
pub async fn set_primary_variant(
    conn: &mut PgConnection,
    track_id: Uuid,
    variant_id: Uuid,
) -> anyhow::Result<()> {
    let exists = sqlx::query_scalar!(
        "SELECT id FROM tracks WHERE id = $1 FOR UPDATE",
        track_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    if exists.is_none() {
        return Err(EditRejected::NotFound("track").into());
    }
    let (_, data) = latest_internal(conn, track_id, variant_id)
        .await?
        .ok_or(EditRejected::NotFound("variant"))?;
    sqlx::query!(
        "UPDATE tracks SET primary_variant_id = $2 WHERE id = $1",
        track_id,
        variant_id
    )
    .execute(&mut *conn)
    .await?;
    apply_internal(conn, track_id, &data).await
}

/// Whether `candidate` is metadata the track has, or has had: any revision of any of its
/// variants. Credits are compared by the artist they lead to now (following merges) and
/// role, not by alias: a name that now resolves to the artist a credit's artist was merged
/// into is the same credit. (For `ingest::merge_duplicate`: tags that match the track's
/// history aren't new.)
pub async fn metadata_is_known(
    conn: &mut PgConnection,
    track_id: Uuid,
    candidate: &TrackMetadata,
) -> anyhow::Result<bool> {
    let rows = sqlx::query_scalar!(
        "SELECT r.data FROM track_revisions r JOIN track_variants v ON v.id = r.variant_id WHERE v.track_id = $1",
        track_id
    )
    .fetch_all(&mut *conn)
    .await?;
    let known: Vec<TrackMetadata> = rows
        .into_iter()
        .filter(|data| data.get("title").is_some())
        .filter_map(|data| serde_json::from_value(data).ok())
        .collect();
    let normalized = |m: &TrackMetadata, now: &HashMap<Uuid, Uuid>| {
        let credits: Vec<(Uuid, String)> = m
            .credits
            .iter()
            .map(|c| (*now.get(&c.artist_id).unwrap_or(&c.artist_id), c.role.clone()))
            .collect();
        (m.title.clone(), m.release_date.clone(), m.genres.clone(), m.comment.clone(), credits)
    };
    let ids: Vec<Uuid> = known.iter().chain(std::iter::once(candidate)).flat_map(|m| m.credits.iter().map(|c| c.artist_id)).collect();
    let now: HashMap<Uuid, Uuid> = sqlx::query!(
        r#"SELECT id AS "id!", COALESCE(merged_into, id) AS "now!" FROM artists WHERE id = ANY($1)"#,
        &ids
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|r| (r.id, r.now))
    .collect();
    let wanted = normalized(candidate, &now);
    Ok(known.iter().any(|m| normalized(m, &now) == wanted))
}

/// A track's current metadata: its primary variant's latest revision.
pub async fn primary_metadata(conn: &mut PgConnection, track_id: Uuid) -> anyhow::Result<Option<TrackMetadata>> {
    let variant = sqlx::query_scalar!("SELECT primary_variant_id FROM tracks WHERE id = $1", track_id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
    let Some(variant) = variant else {
        return Ok(None);
    };
    Ok(latest_internal(conn, track_id, variant).await?.map(|(_, data)| data))
}

/// The latest internal revision of a variant of `track_id`: (revision id, data).
pub(crate) async fn latest_internal(
    conn: &mut PgConnection,
    track_id: Uuid,
    variant_id: Uuid,
) -> anyhow::Result<Option<(Uuid, TrackMetadata)>> {
    let row = sqlx::query!(
        r#"
        SELECT id, data FROM track_revisions
        WHERE track_id = $1 AND variant_id = $2
        ORDER BY id DESC LIMIT 1
        "#,
        track_id,
        variant_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        Some(row) => Ok(Some((row.id, serde_json::from_value(row.data)?))),
        None => Ok(None),
    }
}

/// Restores a track revision (either kind): writes a new revision with its data.
pub async fn restore_track_revision(
    conn: &mut PgConnection,
    revision_id: Uuid,
    reason: &str,
) -> anyhow::Result<Written> {
    let Some(old) = sqlx::query!(
        "SELECT track_id, variant_id, kind, is_canon, data FROM track_revisions WHERE id = $1",
        revision_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Err(EditRejected::NotFound("revision").into());
    };
    let reason = restore_reason(reason, revision_id);
    match old.variant_id {
        Some(variant_id) => {
            // Only the visible part is restored; `write_internal` keeps the current
            // credits of hidden artists.
            let hidden = hidden_credits(conn, &old.data).await?;
            let mut data: TrackMetadata = serde_json::from_value(old.data)?;
            data.credits.retain(|c| !hidden.contains(c));
            write_internal(
                conn,
                old.track_id,
                variant_id,
                None,
                &data,
                Source::Restore,
                &reason,
                old.is_canon,
            )
            .await
        }
        None => {
            let facts: TrackFacts = serde_json::from_value(old.data)?;
            let facts = visible_facts(conn, facts).await?;
            write_external(conn, old.track_id, None, &facts, Source::Restore, &reason).await
        }
    }
}
