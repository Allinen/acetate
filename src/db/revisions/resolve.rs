//! Reference resolution (following merged artists, aliases, and albums) and vocabulary/FK
//! checks run before writing a revision.
//!
//! (The unnested values are named `u.v` on purpose: a bare name like `id` inside the
//! subquery would mean the table's own column, making the check always pass.)
//!
//! Run before writing a revision, so a revision never refers to things that don't exist
//! (for a non-primary variant, nothing else would catch it: its data isn't applied).

use sqlx::PgConnection;
use uuid::Uuid;

use super::invalid;
use crate::model::{AlbumMembership, Credit, TrackFacts};

/// Album memberships with merged albums replaced by the album they were merged into (an
/// old revision being restored, or an ingest with an old album id). If the track is on
/// that album already, that membership (and its disc/track number) wins over the merged
/// album's.
pub(super) async fn resolve_albums(conn: &mut PgConnection, albums: &[AlbumMembership]) -> sqlx::Result<Vec<AlbumMembership>> {
    let mut kept: Vec<AlbumMembership> = Vec::with_capacity(albums.len());
    let mut redirected: Vec<AlbumMembership> = Vec::new();
    for album in albums {
        let mut target = album.album_id;
        // Merges can chain; the loop limit is just a safety net.
        for _ in 0..16 {
            let into = sqlx::query_scalar!("SELECT merged_into FROM albums WHERE id = $1", target)
                .fetch_optional(&mut *conn)
                .await?
                .flatten();
            match into {
                Some(into) => target = into,
                None => break, // not merged (or unknown: reported by check_facts)
            }
        }
        if target == album.album_id {
            kept.push(album.clone());
        } else {
            redirected.push(AlbumMembership { album_id: target, ..album.clone() });
        }
    }
    for album in redirected {
        if !kept.iter().any(|a| a.album_id == album.album_id) {
            kept.push(album);
        }
    }
    Ok(kept)
}

/// Credits with merged artists and aliases replaced by what they were merged into. A
/// credit of a merged artist under its own name gets the alias that name became (if it
/// was kept). Duplicates this creates (the same artist and role twice) are dropped.
pub(super) async fn resolve_credits(conn: &mut PgConnection, credits: &[Credit]) -> anyhow::Result<Vec<Credit>> {
    let mut resolved: Vec<Credit> = Vec::with_capacity(credits.len());
    for credit in credits {
        let mut credit = credit.clone();
        // Merges can chain (A into B, B into C); the loop limit is just a safety net.
        for _ in 0..16 {
            let Some(row) = sqlx::query!(
                "SELECT merged_into, merged_alias_id FROM artists WHERE id = $1",
                credit.artist_id
            )
            .fetch_optional(&mut *conn)
            .await?
            else {
                break; // unknown artist: reported by check_credits
            };
            let Some(into) = row.merged_into else { break };
            credit.artist_id = into;
            if credit.alias_id.is_none() {
                credit.alias_id = row.merged_alias_id;
            }
        }
        if let Some(alias_id) = credit.alias_id {
            let merged = sqlx::query_scalar!(
                "SELECT merged_into FROM artist_aliases WHERE id = $1",
                alias_id
            )
            .fetch_optional(&mut *conn)
            .await?
            .flatten();
            if let Some(into) = merged {
                credit.alias_id = Some(into);
            }
        }
        // An alias spelled like the credited artist's own name (a merge brought it over,
        // hidden): credited under the name itself.
        if let Some(alias_id) = credit.alias_id {
            let own_name = sqlx::query_scalar!(
                r#"
                SELECT al.alias = a.name AS "same!"
                FROM artist_aliases al JOIN artists a ON a.id = al.artist_id
                WHERE al.id = $1 AND al.artist_id = $2 AND NOT al.listed
                "#,
                alias_id,
                credit.artist_id
            )
            .fetch_optional(&mut *conn)
            .await?;
            if own_name == Some(true) {
                credit.alias_id = None;
            }
        }
        if !resolved.iter().any(|c| c.artist_id == credit.artist_id && c.role == credit.role) {
            resolved.push(credit);
        }
    }
    Ok(resolved)
}

pub(super) async fn check_credits(conn: &mut PgConnection, credits: &[Credit]) -> anyhow::Result<()> {
    let artist_ids: Vec<Uuid> = credits.iter().map(|c| c.artist_id).collect();
    let unknown = sqlx::query_scalar!(
        r#"
        SELECT u.v AS "id!" FROM unnest($1::uuid[]) AS u(v)
        WHERE NOT EXISTS (SELECT 1 FROM artists a WHERE a.id = u.v)
        "#,
        &artist_ids
    )
    .fetch_all(&mut *conn)
    .await?;
    if !unknown.is_empty() {
        let list: Vec<String> = unknown.iter().map(Uuid::to_string).collect();
        return Err(invalid(format!("unknown artists: {}", list.join(", "))));
    }

    let roles: Vec<String> = credits.iter().map(|c| c.role.clone()).collect();
    let unknown = sqlx::query_scalar!(
        r#"
        SELECT u.v AS "role!" FROM unnest($1::text[]) AS u(v)
        WHERE NOT EXISTS (SELECT 1 FROM vocabulary r WHERE r.list = 'credit_role' AND r.word = u.v)
        "#,
        &roles
    )
    .fetch_all(&mut *conn)
    .await?;
    if !unknown.is_empty() {
        return Err(invalid(format!("unknown credit roles: {}", unknown.join(", "))));
    }

    // An alias must be one of the credited artist's, and listed.
    let (alias_artists, alias_ids): (Vec<Uuid>, Vec<Uuid>) = credits
        .iter()
        .filter_map(|c| c.alias_id.map(|alias| (c.artist_id, alias)))
        .unzip();
    let bad = sqlx::query_scalar!(
        r#"
        SELECT u.alias AS "alias!" FROM unnest($1::uuid[], $2::uuid[]) AS u(artist, alias)
        WHERE NOT EXISTS (SELECT 1 FROM artist_aliases al
                          WHERE al.id = u.alias AND al.artist_id = u.artist AND al.listed)
        "#,
        &alias_artists,
        &alias_ids
    )
    .fetch_all(&mut *conn)
    .await?;
    if !bad.is_empty() {
        let list: Vec<String> = bad.iter().map(Uuid::to_string).collect();
        return Err(invalid(format!(
            "these aliases aren't (listed) aliases of the credited artist: {}",
            list.join(", ")
        )));
    }
    Ok(())
}

pub(super) async fn check_facts(conn: &mut PgConnection, facts: &TrackFacts) -> anyhow::Result<()> {
    let status_ok = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM vocabulary WHERE list = 'status' AND word = $1) AS "ok!""#,
        facts.status
    )
    .fetch_one(&mut *conn)
    .await?;
    if !status_ok {
        return Err(invalid(format!("unknown status `{}`", facts.status)));
    }

    let album_ids: Vec<Uuid> = facts.albums.iter().map(|a| a.album_id).collect();
    let unknown = sqlx::query_scalar!(
        r#"
        SELECT u.v AS "id!" FROM unnest($1::uuid[]) AS u(v)
        WHERE NOT EXISTS (SELECT 1 FROM albums a WHERE a.id = u.v)
        "#,
        &album_ids
    )
    .fetch_all(&mut *conn)
    .await?;
    if !unknown.is_empty() {
        let list: Vec<String> = unknown.iter().map(Uuid::to_string).collect();
        return Err(invalid(format!("unknown albums: {}", list.join(", "))));
    }

    let kinds: Vec<String> = facts.relations.iter().map(|r| r.kind.clone()).collect();
    let unknown = sqlx::query_scalar!(
        r#"
        SELECT u.v AS "kind!" FROM unnest($1::text[]) AS u(v)
        WHERE NOT EXISTS (SELECT 1 FROM vocabulary k WHERE k.list = 'relation_kind' AND k.word = u.v)
        "#,
        &kinds
    )
    .fetch_all(&mut *conn)
    .await?;
    if !unknown.is_empty() {
        return Err(invalid(format!("unknown relation kinds: {}", unknown.join(", "))));
    }
    Ok(())
}

pub(super) async fn check_album_kind(conn: &mut PgConnection, kind: &str) -> anyhow::Result<()> {
    let ok = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM vocabulary WHERE list = 'album_kind' AND word = $1) AS "ok!""#,
        kind
    )
    .fetch_one(&mut *conn)
    .await?;
    if !ok {
        return Err(invalid(format!("unknown album kind `{kind}`")));
    }
    Ok(())
}
