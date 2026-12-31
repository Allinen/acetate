//! Merging duplicate artists.

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::artists::{latest_artist_data, write_artist};
use super::resolve::{CreditResolver, check_album_kind, check_credits};
use super::{EditRejected, Source, invalid};
use crate::model::sources::SourceOwner;
use crate::model::{AlbumData, Alias, Credit, TrackMetadata};

/// What a merge changed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Merged {
    /// The audit record (`artist_merges.id`).
    pub merge_id: Uuid,
    /// Variants (of tracks) and albums that got a revision with the credits moved over.
    pub variants: usize,
    pub albums: usize,
    /// Tracks flagged for review (with `flag_for_review`).
    pub flagged: usize,
}

/// Everything an artist merge did, by id: stored in `artist_merges.moved` as an audit
/// record matching `track_merges` / `album_merges`.
#[derive(Debug, Serialize, Deserialize)]
struct ArtistMergeRecord {
    name_alias_id: Option<Uuid>,
    moved_aliases: Vec<MovedArtistAlias>,
    redirected_artists: Vec<Uuid>,
    variants: Vec<Uuid>,
    albums: Vec<Uuid>,
    flagged_tracks: Vec<Uuid>,
    sources: crate::db::sources::MovedSources,
    annotations: Vec<crate::db::annotations::CombinedAnnotation>,
}

#[derive(Debug, Serialize, Deserialize)]
struct MovedArtistAlias {
    id: Uuid,
    listed_before: bool,
    merged_into: Option<Uuid>,
}

/// Merges artist `from` into `into`: they're the same artist.
///
/// * `from`'s aliases move to `into` (same ids, so old revisions still resolve).
/// * With `keep_name`, `from`'s name becomes an alias of `into`, and credits of `from`
///   under its own name are credited to `into` under that alias: they keep showing the
///   old name. Without it they show `into`'s name.
/// * Every variant and album currently crediting `from` gets a revision crediting `into`.
///   Older revisions are left as they were; `from` stays as a row redirecting to `into`
///   (`merged_into`), so they still resolve (see `resolve_credits`).
/// * `from`'s sources move to `into`, and so do the open proposals on it (see
///   `proposals::follow_artist_merge`).
/// * With `flag_for_review`, every track whose credits changed gets a review flag, so
///   someone can check it (nothing else is changed automatically).
pub async fn merge_artist(
    conn: &mut PgConnection,
    from: Uuid,
    into: Uuid,
    keep_name: bool,
    flag_for_review: bool,
    reason: &str,
) -> anyhow::Result<Merged> {
    if from == into {
        return Err(invalid("can't merge an artist into itself".to_string()));
    }
    // Lock both, in id order.
    let rows = sqlx::query!(
        "SELECT id, name, merged_into FROM artists WHERE id = ANY($1) ORDER BY id FOR UPDATE",
        &[from, into][..]
    )
    .fetch_all(&mut *conn)
    .await?;
    let (Some(from_row), Some(into_row)) = (
        rows.iter().find(|r| r.id == from),
        rows.iter().find(|r| r.id == into),
    ) else {
        return Err(EditRejected::NotFound("artist").into());
    };
    if from_row.merged_into.is_some() || into_row.merged_into.is_some() {
        return Err(invalid("that artist was already merged into another".to_string()));
    }
    let from_name = from_row.name.clone();
    let reason = if reason.trim().is_empty() {
        format!("merged \"{from_name}\" into \"{}\"", into_row.name)
    } else {
        reason.to_string()
    };

    // Both artists are visible (the lock above went through row-level security). What
    // follows must also reach tracks and albums the user can't see, or those would keep
    // crediting an artist that no longer exists as such: it runs as the system. The
    // counts returned at the end only include what the user can see.
    let system = crate::db::as_system(conn).await?;

    // 1. Move `from`'s aliases over. A listed alias whose exact name `into` already lists
    //    stays behind and redirects to that one instead. One spelled like `into`'s own name
    //    moves over hidden: its credits become credits under `into`'s name (the same
    //    text), see `resolve_credits`.
    let into_listed: HashMap<String, Uuid> = sqlx::query!(
        "SELECT id, alias FROM artist_aliases WHERE artist_id = $1 AND listed",
        into
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|r| (r.alias, r.id))
    .collect();
    let from_aliases = sqlx::query!(
        "SELECT id, alias, listed FROM artist_aliases WHERE artist_id = $1 AND merged_into IS NULL",
        from
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut moved_aliases = Vec::with_capacity(from_aliases.len());
    for alias in &from_aliases {
        match into_listed.get(&alias.alias) {
            _ if alias.alias == into_row.name => {
                sqlx::query!(
                    "UPDATE artist_aliases SET artist_id = $2, listed = false WHERE id = $1",
                    alias.id,
                    into
                )
                .execute(&mut *conn)
                .await?;
                moved_aliases.push(MovedArtistAlias { id: alias.id, listed_before: alias.listed, merged_into: None });
            }
            Some(same) if alias.listed => {
                sqlx::query!(
                    "UPDATE artist_aliases SET listed = false, merged_into = $2 WHERE id = $1",
                    alias.id,
                    same
                )
                .execute(&mut *conn)
                .await?;
                moved_aliases.push(MovedArtistAlias { id: alias.id, listed_before: alias.listed, merged_into: Some(*same) });
            }
            _ => {
                sqlx::query!(
                    "UPDATE artist_aliases SET artist_id = $2 WHERE id = $1",
                    alias.id,
                    into
                )
                .execute(&mut *conn)
                .await?;
                moved_aliases.push(MovedArtistAlias { id: alias.id, listed_before: alias.listed, merged_into: None });
            }
        }
    }

    // 2. Revisions for both artists' new alias lists. `from` has none left.
    let mut from_data = latest_artist_data(conn, from).await?;
    from_data.aliases.clear();
    write_artist(conn, from, None, &from_data, Source::Edit, &reason).await?;

    let mut into_data = latest_artist_data(conn, into).await?;
    for alias in &from_aliases {
        let moved = alias.listed && !into_listed.contains_key(&alias.alias);
        if moved && alias.alias != into_data.name {
            into_data.aliases.push(Alias {
                id: Some(alias.id),
                name: alias.alias.clone(),
            });
        }
    }
    let keep_as_alias = keep_name && from_name != into_data.name;
    if keep_as_alias && !into_data.aliases.iter().any(|a| a.name == from_name) {
        into_data.aliases.push(Alias {
            id: None,
            name: from_name.clone(),
        });
    }
    write_artist(conn, into, None, &into_data, Source::Edit, &reason).await?;
    let name_alias = if keep_as_alias {
        sqlx::query_scalar!(
            "SELECT id FROM artist_aliases WHERE artist_id = $1 AND alias = $2 AND listed",
            into,
            from_name
        )
        .fetch_optional(&mut *conn)
        .await?
    } else {
        None
    };

    // 3. `from` now redirects to `into` (and so does anything merged into `from` before).
    sqlx::query!(
        "UPDATE artists SET merged_into = $2, merged_alias_id = $3 WHERE id = $1",
        from,
        into,
        name_alias
    )
    .execute(&mut *conn)
    .await?;
    let redirected_artists = sqlx::query_scalar!(
        "UPDATE artists SET merged_into = $2 WHERE merged_into = $1 RETURNING id",
        from,
        into
    )
    .fetch_all(&mut *conn)
    .await?;

    // The extras linked to `from` show on `into` now.
    crate::db::extras::touch_linked(conn, None, Some(into)).await?;

    // 4. Every variant/album currently crediting `from`: batch-load, resolve credits once
    //    via `CreditResolver`, validate, and bulk-write revisions and current credit rows.
    let pattern = serde_json::json!({ "credits": [{ "artist_id": from }] });
    let candidate_variants = sqlx::query_scalar!(
        r#"
        SELECT DISTINCT r.variant_id AS "variant_id!"
        FROM track_revisions r
        WHERE r.data @> $1
          AND r.id = (SELECT r2.id FROM track_revisions r2
                      WHERE r2.variant_id = r.variant_id ORDER BY r2.id DESC LIMIT 1)
        "#,
        pattern
    )
    .fetch_all(&mut *conn)
    .await?;
    let locked_variants = if candidate_variants.is_empty() {
        Vec::new()
    } else {
        sqlx::query!(
            r#"
            SELECT v.id AS variant_id,
                   v.track_id,
                   (t.primary_variant_id = v.id) AS "is_primary!",
                   (SELECT r.data FROM track_revisions r
                    WHERE r.variant_id = v.id ORDER BY r.id DESC LIMIT 1) AS "data!"
            FROM track_variants v
            JOIN tracks t ON t.id = v.track_id
            WHERE v.id = ANY($1)
            ORDER BY v.id
            FOR UPDATE OF v
            "#,
            &candidate_variants
        )
        .fetch_all(&mut *conn)
        .await?
    };

    let candidate_albums = sqlx::query_scalar!(
        r#"
        SELECT DISTINCT r.album_id
        FROM album_revisions r
        WHERE r.data @> $1
          AND r.id = (SELECT r2.id FROM album_revisions r2
                      WHERE r2.album_id = r.album_id ORDER BY r2.id DESC LIMIT 1)
        "#,
        pattern
    )
    .fetch_all(&mut *conn)
    .await?;
    let locked_albums = if candidate_albums.is_empty() {
        Vec::new()
    } else {
        sqlx::query!(
            r#"
            SELECT a.id AS album_id,
                   (SELECT r.data FROM album_revisions r
                    WHERE r.album_id = a.id ORDER BY r.id DESC LIMIT 1) AS "data!"
            FROM albums a
            WHERE a.id = ANY($1)
            ORDER BY a.id
            FOR UPDATE OF a
            "#,
            &candidate_albums
        )
        .fetch_all(&mut *conn)
        .await?
    };

    let mut parsed_variants: Vec<(Uuid, Uuid, bool, TrackMetadata)> = Vec::with_capacity(locked_variants.len());
    for row in locked_variants {
        let data: TrackMetadata = serde_json::from_value(row.data)?;
        parsed_variants.push((row.track_id, row.variant_id, row.is_primary, data));
    }
    let mut parsed_albums: Vec<(Uuid, AlbumData)> = Vec::with_capacity(locked_albums.len());
    for row in locked_albums {
        let data: AlbumData = serde_json::from_value(row.data)?;
        parsed_albums.push((row.album_id, data));
    }

    let resolver = CreditResolver::load(
        conn,
        parsed_variants
            .iter()
            .flat_map(|(_, _, _, m)| m.credits.iter())
            .chain(parsed_albums.iter().flat_map(|(_, a)| a.credits.iter())),
    )
    .await?;

    let mut changed_variants: Vec<(Uuid, Uuid, bool, Vec<Credit>, TrackMetadata)> = Vec::new();
    let mut changed_albums: Vec<(Uuid, AlbumData)> = Vec::new();
    let mut all_resolved_credits: Vec<Credit> = Vec::new();
    let mut flagged: BTreeSet<Uuid> = BTreeSet::new();

    for (track_id, variant_id, is_primary, old_meta) in parsed_variants {
        let resolved = TrackMetadata {
            credits: resolver.resolve(&old_meta.credits),
            ..old_meta.clone()
        };
        resolved.validate().map_err(invalid)?;
        if resolved != old_meta {
            all_resolved_credits.extend(resolved.credits.iter().cloned());
            if flag_for_review {
                flagged.insert(track_id);
            }
            changed_variants.push((track_id, variant_id, is_primary, old_meta.credits, resolved));
        }
    }
    for (album_id, old_album) in parsed_albums {
        let resolved = AlbumData {
            credits: resolver.resolve(&old_album.credits),
            ..old_album.clone()
        };
        resolved.validate().map_err(invalid)?;
        if resolved != old_album {
            all_resolved_credits.extend(resolved.credits.iter().cloned());
            changed_albums.push((album_id, resolved));
        }
    }

    if !all_resolved_credits.is_empty() {
        check_credits(conn, &all_resolved_credits).await?;
    }
    if !changed_albums.is_empty() {
        let mut kinds: Vec<&str> = changed_albums.iter().map(|(_, a)| a.kind.as_str()).collect();
        kinds.sort_unstable();
        kinds.dedup();
        for kind in kinds {
            check_album_kind(conn, kind).await?;
        }
    }

    if !changed_variants.is_empty() {
        let mut rev_track_ids = Vec::with_capacity(changed_variants.len());
        let mut rev_variant_ids = Vec::with_capacity(changed_variants.len());
        let mut rev_datas = Vec::with_capacity(changed_variants.len());
        let mut primary_track_ids = Vec::new();
        let mut credit_track_ids = Vec::new();
        let mut credit_artist_ids = Vec::new();
        let mut credit_roles = Vec::new();
        let mut credit_alias_ids: Vec<Option<Uuid>> = Vec::new();
        let mut credit_positions = Vec::new();
        let mut primary_diffs: HashMap<Uuid, (Vec<Credit>, Vec<Credit>)> = HashMap::new();

        for (track_id, variant_id, is_primary, before_credits, resolved) in &changed_variants {
            rev_track_ids.push(*track_id);
            rev_variant_ids.push(*variant_id);
            rev_datas.push(serde_json::to_value(resolved)?);
            if *is_primary {
                primary_track_ids.push(*track_id);
                for (position, credit) in resolved.credits.iter().enumerate() {
                    credit_track_ids.push(*track_id);
                    credit_artist_ids.push(credit.artist_id);
                    credit_roles.push(credit.role.clone());
                    credit_alias_ids.push(credit.alias_id);
                    credit_positions.push(position as i16);
                }
                primary_diffs.insert(*track_id, (before_credits.clone(), resolved.credits.clone()));
            }
        }

        sqlx::query!(
            r#"
            INSERT INTO track_revisions (track_id, variant_id, kind, source, reason, is_canon, data)
            SELECT u.track_id, u.variant_id, 'internal', 'edit', $4, false, u.data
            FROM unnest($1::uuid[], $2::uuid[], $3::jsonb[]) AS u(track_id, variant_id, data)
            "#,
            &rev_track_ids,
            &rev_variant_ids,
            &rev_datas,
            reason
        )
        .execute(&mut *conn)
        .await?;

        if !primary_track_ids.is_empty() {
            sqlx::query!("DELETE FROM track_credits WHERE track_id = ANY($1)", &primary_track_ids)
                .execute(&mut *conn)
                .await?;
            if !credit_track_ids.is_empty() {
                sqlx::query!(
                    r#"
                    INSERT INTO track_credits (track_id, artist_id, role, alias_id, position)
                    SELECT * FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::uuid[], $5::smallint[])
                    "#,
                    &credit_track_ids,
                    &credit_artist_ids,
                    &credit_roles,
                    &credit_alias_ids as &[Option<Uuid>],
                    &credit_positions
                )
                .execute(&mut *conn)
                .await?;
            }
            sqlx::query!(
                "UPDATE tracks SET artist_display = artist_display_of(id), updated_at = now() WHERE id = ANY($1)",
                &primary_track_ids
            )
            .execute(&mut *conn)
            .await?;

            // Only query/settle open `ambiguous_artist` flags for tracks that actually have one.
            let tracks_with_ambiguous = sqlx::query_scalar!(
                "SELECT DISTINCT track_id FROM review_flags
                 WHERE track_id = ANY($1) AND kind = 'ambiguous_artist' AND resolved_at IS NULL",
                &primary_track_ids
            )
            .fetch_all(&mut *conn)
            .await?;
            for track_id in tracks_with_ambiguous {
                if let Some((before, after)) = primary_diffs.get(&track_id) {
                    crate::db::review::settle_ambiguous_by_edit(conn, track_id, before, after).await?;
                }
            }
        }

        if flag_for_review && !flagged.is_empty() {
            let flagged_vec: Vec<Uuid> = flagged.iter().copied().collect();
            crate::db::review::flag_merged_artist(conn, &flagged_vec, from, &from_name, into).await?;
        }
    }

    if !changed_albums.is_empty() {
        let mut alb_ids = Vec::with_capacity(changed_albums.len());
        let mut alb_datas = Vec::with_capacity(changed_albums.len());
        let mut credit_album_ids = Vec::new();
        let mut credit_artist_ids = Vec::new();
        let mut credit_roles = Vec::new();
        let mut credit_alias_ids: Vec<Option<Uuid>> = Vec::new();
        let mut credit_positions = Vec::new();

        for (album_id, resolved) in &changed_albums {
            alb_ids.push(*album_id);
            alb_datas.push(serde_json::to_value(resolved)?);
            for (position, credit) in resolved.credits.iter().enumerate() {
                credit_album_ids.push(*album_id);
                credit_artist_ids.push(credit.artist_id);
                credit_roles.push(credit.role.clone());
                credit_alias_ids.push(credit.alias_id);
                credit_positions.push(position as i16);
            }
        }

        sqlx::query!("DELETE FROM album_credits WHERE album_id = ANY($1)", &alb_ids)
            .execute(&mut *conn)
            .await?;
        if !credit_album_ids.is_empty() {
            sqlx::query!(
                r#"
                INSERT INTO album_credits (album_id, artist_id, role, alias_id, position)
                SELECT * FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::uuid[], $5::smallint[])
                "#,
                &credit_album_ids,
                &credit_artist_ids,
                &credit_roles,
                &credit_alias_ids as &[Option<Uuid>],
                &credit_positions
            )
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query!(
            r#"
            INSERT INTO album_revisions (album_id, source, reason, data)
            SELECT u.album_id, 'edit', $3, u.data
            FROM unnest($1::uuid[], $2::jsonb[]) AS u(album_id, data)
            "#,
            &alb_ids,
            &alb_datas,
            reason
        )
        .execute(&mut *conn)
        .await?;
    }

    // 5. Sources. One with the same platform id as one of `into`'s joins it.
    let sources = crate::db::sources::move_all(conn, SourceOwner::Artist(from), SourceOwner::Artist(into)).await?;
    // Tools' open proposals on `from` are about `into` now.
    crate::db::proposals::follow_artist_merge(conn, from, into).await?;
    // 6. Users' plays, stars and ratings of the artist: combined into `into`'s.
    let annotations = crate::db::annotations::combine_into(
        conn,
        crate::db::annotations::Item::Artist(from),
        crate::db::annotations::Item::Artist(into),
    )
    .await?;

    let variant_ids: Vec<Uuid> = changed_variants.iter().map(|(_, v, _, _, _)| *v).collect();
    let album_ids: Vec<Uuid> = changed_albums.iter().map(|(a, _)| *a).collect();
    let flagged_ids: Vec<Uuid> = flagged.into_iter().collect();

    // 7. Audit record, matching `track_merges` and `album_merges`.
    let record = ArtistMergeRecord {
        name_alias_id: name_alias,
        moved_aliases,
        redirected_artists,
        variants: variant_ids.clone(),
        albums: album_ids.clone(),
        flagged_tracks: flagged_ids.clone(),
        sources,
        annotations,
    };
    let merge_id = sqlx::query_scalar!(
        r#"
        INSERT INTO artist_merges (into_artist_id, from_artist_id, keep_name, reason, moved)
        VALUES ($1, $2, $3, $4, $5)
        RETURNING id
        "#,
        into,
        from,
        keep_name,
        reason,
        serde_json::to_value(&record)?
    )
    .fetch_one(&mut *conn)
    .await?;

    system.end(conn).await?;

    let visible = sqlx::query!(
        r#"
        SELECT (SELECT count(*) FROM track_variants WHERE id = ANY($1)) AS "variants!",
               (SELECT count(*) FROM albums WHERE id = ANY($2)) AS "albums!",
               (SELECT count(*) FROM tracks WHERE id = ANY($3)) AS "flagged!"
        "#,
        &variant_ids,
        &album_ids,
        &flagged_ids
    )
    .fetch_one(&mut *conn)
    .await?;
    let flagged = if flag_for_review { visible.flagged as usize } else { 0 };
    Ok(Merged {
        merge_id,
        variants: visible.variants as usize,
        albums: visible.albums as usize,
        flagged,
    })
}
