//! Artist revisions, aliases, and restores.

use std::collections::HashMap;

use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{EditRejected, Source, Written, check_base, invalid, restore_reason, same_data};
use crate::model::{Alias, ArtistData};

/// Creates an artist with revision 0.
pub async fn create_artist(
    conn: &mut PgConnection,
    data: &ArtistData,
    source: Source,
    reason: &str,
) -> anyhow::Result<Uuid> {
    data.validate().map_err(invalid)?;
    let artist_id = sqlx::query_scalar!(
        "INSERT INTO artists (name, disambiguation) VALUES ($1, $2) RETURNING id",
        data.name,
        data.disambiguation
    )
    .fetch_one(&mut *conn)
    .await?;
    write_artist(conn, artist_id, None, data, source, reason).await?;
    Ok(artist_id)
}

/// Writes an artist revision: name, disambiguation and the full list of aliases.
///
/// Aliases are matched by id: listed ids keep (and may rename) their alias, entries
/// without an id are new (or re-list a hidden alias with exactly that name). Aliases left
/// out are hidden, never deleted, since revisions refer to them; hiding one that current
/// credits use is refused.
pub async fn write_artist(
    conn: &mut PgConnection,
    artist_id: Uuid,
    base: Option<Uuid>,
    data: &ArtistData,
    source: Source,
    reason: &str,
) -> anyhow::Result<Written> {
    data.validate().map_err(invalid)?;
    let Some(artist) = sqlx::query!(
        "SELECT name, merged_into FROM artists WHERE id = $1 FOR UPDATE",
        artist_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Err(EditRejected::NotFound("artist").into());
    };
    if let Some(into) = artist.merged_into {
        return Err(invalid(format!("this artist was merged into {into}; edit that one")));
    }

    let latest = sqlx::query!(
        "SELECT id, data FROM artist_revisions WHERE artist_id = $1 ORDER BY id DESC LIMIT 1",
        artist_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    check_base(base, latest.as_ref().map(|r| r.id))?;

    // The artist's aliases, listed or hidden: id -> (name, listed).
    let existing: HashMap<Uuid, (String, bool)> = sqlx::query!(
        "SELECT id, alias, listed FROM artist_aliases WHERE artist_id = $1 AND merged_into IS NULL",
        artist_id
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|r| (r.id, (r.alias, r.listed)))
    .collect();

    // Give every alias an id: known ids must be this artist's; new names reuse a hidden
    // alias of the same name, else get a new row.
    let mut stored = data.clone();
    for alias in &mut stored.aliases {
        match alias.id {
            Some(id) if !existing.contains_key(&id) => {
                return Err(invalid(format!("alias {id} isn't one of this artist's")));
            }
            Some(_) => {}
            None => {
                let hidden = existing
                    .iter()
                    .find(|(_, (name, listed))| !listed && *name == alias.name)
                    .map(|(id, _)| *id);
                alias.id = Some(match hidden {
                    Some(id) => id,
                    None => {
                        sqlx::query_scalar!(
                            "INSERT INTO artist_aliases (artist_id, alias, listed) VALUES ($1, $2, false) RETURNING id",
                            artist_id,
                            alias.name
                        )
                        .fetch_one(&mut *conn)
                        .await?
                    }
                });
            }
        }
    }

    if let Some(latest) = &latest
        && same_data(&latest.data, &stored)
    {
        return Ok(Written {
            revision_id: latest.id,
            changed: false,
        });
    }

    // Aliases being hidden must not be in use by current credits.
    let keep: Vec<Uuid> = stored.aliases.iter().filter_map(|a| a.id).collect();
    let hiding: Vec<Uuid> = existing
        .iter()
        .filter(|(id, (_, listed))| *listed && !keep.contains(id))
        .map(|(id, _)| *id)
        .collect();
    for alias_id in &hiding {
        // Counting uses on hidden tracks too (otherwise hiding the alias would break their
        // credits), so the message mustn't say how many there are.
        let system = crate::db::as_system(conn).await?;
        let uses = alias_uses(conn, *alias_id).await?;
        system.end(conn).await?;
        if uses > 0 {
            let name = &existing[alias_id].0;
            let seen = alias_uses_seen(conn, *alias_id).await?;
            return Err(invalid(format!(
                "alias `{name}` is still credited on {}; change those credits first",
                seen.describe()
            )));
        }
    }

    sqlx::query!(
        "UPDATE artists SET name = $2, disambiguation = $3 WHERE id = $1",
        artist_id,
        data.name,
        data.disambiguation
    )
    .execute(&mut *conn)
    .await?;
    // Hide first, then (re)list: a rename to a just-hidden alias's name must not clash.
    sqlx::query!(
        "UPDATE artist_aliases SET listed = false WHERE id = ANY($1)",
        &hiding
    )
    .execute(&mut *conn)
    .await?;
    for alias in &stored.aliases {
        sqlx::query!(
            "UPDATE artist_aliases SET alias = $2, listed = true WHERE id = $1",
            alias.id,
            alias.name
        )
        .execute(&mut *conn)
        .await?;
    }

    // The artist text of tracks crediting this artist is derived from its name/aliases.
    let names_changed = artist.name != data.name
        || stored.aliases.iter().any(|a| {
            a.id.and_then(|id| existing.get(&id))
                .is_some_and(|(old_name, _)| *old_name != a.name)
        });
    if names_changed {
        // Hidden tracks too: their artist text must follow the name like everyone else's.
        let system = crate::db::as_system(conn).await?;
        sqlx::query!(
            r#"
            UPDATE tracks SET artist_display = artist_display_of(id)
            WHERE id IN (SELECT track_id FROM track_credits WHERE artist_id = $1)
            "#,
            artist_id
        )
        .execute(&mut *conn)
        .await?;
        system.end(conn).await?;
    }

    let revision_id = sqlx::query_scalar!(
        r#"
        INSERT INTO artist_revisions (artist_id, source, reason, data)
        VALUES ($1, $2, $3, $4)
        RETURNING id
        "#,
        artist_id,
        source.as_str(),
        reason,
        serde_json::to_value(&stored)?,
    )
    .fetch_one(&mut *conn)
    .await?;
    Ok(Written {
        revision_id,
        changed: true,
    })
}

/// How many tracks/albums currently credit an alias: in current credits, or in the latest
/// revision of any variant (non-primary variants aren't in `track_credits`).
async fn alias_uses(conn: &mut PgConnection, alias_id: Uuid) -> sqlx::Result<i64> {
    let pattern = serde_json::json!({ "credits": [{ "alias_id": alias_id }] });
    let count = sqlx::query_scalar!(
        r#"
        SELECT (SELECT count(DISTINCT album_id) FROM album_credits WHERE alias_id = $1)
             + (SELECT count(DISTINCT r.variant_id) FROM track_revisions r
                WHERE r.data @> $2
                  AND r.id = (SELECT r2.id FROM track_revisions r2
                              WHERE r2.variant_id = r.variant_id ORDER BY r2.id DESC LIMIT 1))
          AS "count!"
        "#,
        alias_id,
        pattern
    )
    .fetch_one(conn)
    .await?;
    Ok(count)
}

/// Where an alias is credited (as `alias_uses` counts), as far as the user can see: so an
/// editor knows which credits to change before removing it.
#[derive(Debug, Serialize)]
pub struct AliasUses {
    pub tracks: Vec<AliasTrackUse>,
    pub albums: Vec<AliasAlbumUse>,
    /// Also credited on tracks or albums the user can't see (which ones isn't said).
    pub not_visible: bool,
}

#[derive(Debug, Serialize)]
pub struct AliasTrackUse {
    pub track_id: Uuid,
    pub title: String,
    /// The variant's label, if the credit is on one that isn't the track's primary.
    pub variant: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AliasAlbumUse {
    pub album_id: Uuid,
    pub title: String,
}

impl AliasUses {
    /// `track "A", track "B" (variant "Live"), album "C"`, and the hidden ones if any.
    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = self
            .tracks
            .iter()
            .map(|t| match &t.variant {
                Some(label) => format!("track \"{}\" (variant \"{label}\")", t.title),
                None => format!("track \"{}\"", t.title),
            })
            .chain(self.albums.iter().map(|a| format!("album \"{}\"", a.title)))
            .collect();
        if self.not_visible {
            parts.push("tracks or albums you can't see".to_string());
        }
        parts.join(", ")
    }
}

/// See `AliasUses`. Reads with the connection's own access; only whether there are more
/// is checked as the system.
pub async fn alias_uses_seen(conn: &mut PgConnection, alias_id: Uuid) -> anyhow::Result<AliasUses> {
    let pattern = serde_json::json!({ "credits": [{ "alias_id": alias_id }] });
    let tracks = sqlx::query_as!(
        AliasTrackUse,
        r#"
        SELECT t.id AS "track_id!", t.title AS "title!",
               CASE WHEN t.primary_variant_id = v.id THEN NULL ELSE v.label END AS variant
        FROM track_revisions r
        JOIN track_variants v ON v.id = r.variant_id
        JOIN tracks t ON t.id = v.track_id
        WHERE r.data @> $1
          AND r.id = (SELECT r2.id FROM track_revisions r2
                      WHERE r2.variant_id = r.variant_id ORDER BY r2.id DESC LIMIT 1)
        ORDER BY lower(t.title), t.id, v.id
        "#,
        pattern
    )
    .fetch_all(&mut *conn)
    .await?;
    let albums = sqlx::query_as!(
        AliasAlbumUse,
        r#"
        SELECT DISTINCT a.id AS "album_id!", a.title AS "title!"
        FROM album_credits c JOIN albums a ON a.id = c.album_id
        WHERE c.alias_id = $1
        ORDER BY 2, 1
        "#,
        alias_id
    )
    .fetch_all(&mut *conn)
    .await?;
    let system = crate::db::as_system(conn).await?;
    let all = alias_uses(conn, alias_id).await?;
    system.end(conn).await?;
    let seen = i64::try_from(tracks.len() + albums.len()).unwrap_or(i64::MAX);
    Ok(AliasUses { tracks, albums, not_visible: all > seen })
}

/// The latest data of an artist.
pub async fn latest_artist_data(conn: &mut PgConnection, artist_id: Uuid) -> anyhow::Result<ArtistData> {
    let data = sqlx::query_scalar!(
        "SELECT data FROM artist_revisions WHERE artist_id = $1 ORDER BY id DESC LIMIT 1",
        artist_id
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(EditRejected::NotFound("artist"))?;
    Ok(serde_json::from_value(data)?)
}

/// Adds an alias to an artist (an artist revision), or finds the listed one with exactly
/// that name. Returns its id. Used by ingest for new spellings.
pub async fn ensure_alias(
    conn: &mut PgConnection,
    artist_id: Uuid,
    name: &str,
    source: Source,
    reason: &str,
) -> anyhow::Result<Uuid> {
    let mut data = latest_artist_data(conn, artist_id).await?;
    if let Some(id) = data.aliases.iter().find(|a| a.name == name).and_then(|a| a.id) {
        return Ok(id);
    }
    data.aliases.push(Alias {
        id: None,
        name: name.to_string(),
    });
    write_artist(conn, artist_id, None, &data, source, reason).await?;
    let id = sqlx::query_scalar!(
        "SELECT id FROM artist_aliases WHERE artist_id = $1 AND alias = $2 AND listed",
        artist_id,
        name
    )
    .fetch_one(&mut *conn)
    .await?;
    Ok(id)
}

pub async fn restore_artist_revision(
    conn: &mut PgConnection,
    revision_id: Uuid,
    reason: &str,
) -> anyhow::Result<Written> {
    let Some(old) = sqlx::query!(
        "SELECT artist_id, data FROM artist_revisions WHERE id = $1",
        revision_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Err(EditRejected::NotFound("revision").into());
    };
    let data: ArtistData = serde_json::from_value(old.data)?;
    let reason = restore_reason(reason, revision_id);
    write_artist(conn, old.artist_id, None, &data, Source::Restore, &reason).await
}
