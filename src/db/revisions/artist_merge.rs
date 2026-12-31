//! Merging duplicate artists.

use std::collections::{BTreeSet, HashMap};

use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::albums::write_album;
use super::artists::{latest_artist_data, write_artist};
use super::tracks::write_internal;
use super::{EditRejected, Source, invalid};
use crate::model::sources::SourceOwner;
use crate::model::{AlbumData, Alias, TrackMetadata};

/// What a merge changed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Merged {
    /// Variants (of tracks) and albums that got a revision with the credits moved over.
    pub variants: usize,
    pub albums: usize,
    /// Tracks flagged for review (with `flag_for_review`).
    pub flagged: usize,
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
            }
            Some(same) if alias.listed => {
                sqlx::query!(
                    "UPDATE artist_aliases SET listed = false, merged_into = $2 WHERE id = $1",
                    alias.id,
                    same
                )
                .execute(&mut *conn)
                .await?;
            }
            _ => {
                sqlx::query!(
                    "UPDATE artist_aliases SET artist_id = $2 WHERE id = $1",
                    alias.id,
                    into
                )
                .execute(&mut *conn)
                .await?;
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
    sqlx::query!(
        "UPDATE artists SET merged_into = $2 WHERE merged_into = $1",
        from,
        into
    )
    .execute(&mut *conn)
    .await?;

    // The extras linked to `from` show on `into` now.
    crate::db::extras::touch_linked(conn, None, Some(into)).await?;

    // 4. Every variant/album currently crediting `from`: rewrite its latest data. The
    //    redirect set above makes `resolve_credits` move the credits to `into`.
    let pattern = serde_json::json!({ "credits": [{ "artist_id": from }] });
    let variants = sqlx::query!(
        r#"
        SELECT r.track_id, r.variant_id AS "variant_id!", r.data
        FROM track_revisions r
        WHERE r.data @> $1
          AND r.id = (SELECT r2.id FROM track_revisions r2
                      WHERE r2.variant_id = r.variant_id ORDER BY r2.id DESC LIMIT 1)
        "#,
        pattern
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut flagged: BTreeSet<Uuid> = BTreeSet::new();
    for variant in &variants {
        let data: TrackMetadata = serde_json::from_value(variant.data.clone())?;
        write_internal(conn, variant.track_id, variant.variant_id, None, &data, Source::Edit, &reason, false)
            .await?;
        // One flag per track, even if several of its variants changed.
        if flag_for_review && flagged.insert(variant.track_id) {
            crate::db::review::flag_merged_artist(conn, variant.track_id, from, &from_name, into).await?;
        }
    }
    let albums = sqlx::query!(
        r#"
        SELECT r.album_id, r.data
        FROM album_revisions r
        WHERE r.data @> $1
          AND r.id = (SELECT r2.id FROM album_revisions r2
                      WHERE r2.album_id = r.album_id ORDER BY r2.id DESC LIMIT 1)
        "#,
        pattern
    )
    .fetch_all(&mut *conn)
    .await?;
    for album in &albums {
        let data: AlbumData = serde_json::from_value(album.data.clone())?;
        write_album(conn, album.album_id, None, &data, Source::Edit, &reason).await?;
    }

    // 5. Sources. One with the same platform id as one of `into`'s joins it.
    crate::db::sources::move_all(conn, SourceOwner::Artist(from), SourceOwner::Artist(into)).await?;
    // Tools' open proposals on `from` are about `into` now.
    crate::db::proposals::follow_artist_merge(conn, from, into).await?;
    // 6. Users' plays, stars and ratings of the artist: combined into `into`'s.
    crate::db::annotations::combine_into(
        conn,
        crate::db::annotations::Item::Artist(from),
        crate::db::annotations::Item::Artist(into),
    )
    .await?;

    system.end(conn).await?;

    let variant_ids: Vec<Uuid> = variants.iter().map(|v| v.variant_id).collect();
    let album_ids: Vec<Uuid> = albums.iter().map(|a| a.album_id).collect();
    let flagged_ids: Vec<Uuid> = flagged.into_iter().collect();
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
        variants: visible.variants as usize,
        albums: visible.albums as usize,
        flagged,
    })
}
