//! Reference resolution (following merged artists, aliases, and albums) and vocabulary/FK
//! checks run before writing a revision.
//!
//! (The unnested values are named `u.v` on purpose: a bare name like `id` inside the
//! subquery would mean the table's own column, making the check always pass.)
//!
//! Run before writing a revision, so a revision never refers to things that don't exist
//! (for a non-primary variant, nothing else would catch it: its data isn't applied).

use std::collections::HashMap;

use sqlx::PgConnection;
use uuid::Uuid;

use super::invalid;
use crate::model::{AlbumMembership, Credit, TrackFacts};

/// Album memberships with merged albums replaced by the album they were merged into (an
/// old revision being restored, or an ingest with an old album id). If the track is on
/// that album already, that membership (and its disc/track number) wins over the merged
/// album's.
pub(super) async fn resolve_albums(conn: &mut PgConnection, albums: &[AlbumMembership]) -> sqlx::Result<Vec<AlbumMembership>> {
    if albums.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = albums.iter().map(|a| a.album_id).collect();
    // Follow merge chains in a single recursive CTE (depth < 15 = at most 16 hops).
    let targets: HashMap<Uuid, Uuid> = sqlx::query!(
        r#"
        WITH RECURSIVE chain(start_id, cur_id, next_id, depth) AS (
            SELECT a.id, a.id, a.merged_into, 0
            FROM albums a
            WHERE a.id = ANY($1)
            UNION ALL
            SELECT c.start_id, a.id, a.merged_into, c.depth + 1
            FROM chain c
            JOIN albums a ON a.id = c.next_id
            WHERE c.depth < 15
        )
        SELECT DISTINCT ON (start_id)
            start_id AS "start_id!",
            COALESCE(next_id, cur_id) AS "target_id!"
        FROM chain
        ORDER BY start_id, depth DESC
        "#,
        &ids
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|r| (r.start_id, r.target_id))
    .collect();

    let mut kept: Vec<AlbumMembership> = Vec::with_capacity(albums.len());
    let mut redirected: Vec<AlbumMembership> = Vec::new();
    for album in albums {
        let target = targets.get(&album.album_id).copied().unwrap_or(album.album_id);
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

/// Preloaded artist/alias merge redirect maps for resolving one or many credit lists in
/// at most two set-based queries.
pub(super) struct CreditResolver {
    artists: HashMap<Uuid, (Uuid, Option<Uuid>)>,
    aliases: HashMap<Uuid, (Uuid, Option<Uuid>, bool)>,
}

impl CreditResolver {
    pub(super) async fn load<'a>(
        conn: &mut PgConnection,
        credits: impl IntoIterator<Item = &'a Credit>,
    ) -> sqlx::Result<Self> {
        let mut artist_ids: Vec<Uuid> = Vec::new();
        let mut input_aliases: Vec<Uuid> = Vec::new();
        for credit in credits {
            artist_ids.push(credit.artist_id);
            if let Some(alias_id) = credit.alias_id {
                input_aliases.push(alias_id);
            }
        }
        if artist_ids.is_empty() {
            return Ok(Self { artists: HashMap::new(), aliases: HashMap::new() });
        }
        artist_ids.sort_unstable();
        artist_ids.dedup();

        // Follow artist merge chains (at most 16 hops) and keep the first `merged_alias_id`
        // encountered along each chain.
        let artists: HashMap<Uuid, (Uuid, Option<Uuid>)> = sqlx::query!(
            r#"
            WITH RECURSIVE chain(start_id, cur_id, next_id, first_alias_id, depth) AS (
                SELECT a.id, a.id, a.merged_into,
                       CASE WHEN a.merged_into IS NOT NULL THEN a.merged_alias_id ELSE NULL END,
                       0
                FROM artists a
                WHERE a.id = ANY($1)
                UNION ALL
                SELECT c.start_id, a.id, a.merged_into,
                       COALESCE(c.first_alias_id, CASE WHEN a.merged_into IS NOT NULL THEN a.merged_alias_id ELSE NULL END),
                       c.depth + 1
                FROM chain c
                JOIN artists a ON a.id = c.next_id
                WHERE c.depth < 15
            )
            SELECT DISTINCT ON (start_id)
                start_id AS "start_id!",
                COALESCE(next_id, cur_id) AS "target_id!",
                first_alias_id
            FROM chain
            ORDER BY start_id, depth DESC
            "#,
            &artist_ids
        )
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|r| (r.start_id, (r.target_id, r.first_alias_id)))
        .collect();

        for (_, alias_id) in artists.values() {
            if let Some(id) = alias_id {
                input_aliases.push(*id);
            }
        }
        input_aliases.sort_unstable();
        input_aliases.dedup();

        // Follow alias merge chains and check whether an unlisted alias matches its artist's
        // own name (a merge brought it over hidden: credit under the artist's name itself).
        let aliases = if input_aliases.is_empty() {
            HashMap::new()
        } else {
            sqlx::query!(
                r#"
                WITH RECURSIVE alias_chain(start_id, cur_id, next_id, depth) AS (
                    SELECT al.id, al.id, al.merged_into, 0
                    FROM artist_aliases al
                    WHERE al.id = ANY($1)
                    UNION ALL
                    SELECT c.start_id, al.id, al.merged_into, c.depth + 1
                    FROM alias_chain c
                    JOIN artist_aliases al ON al.id = c.next_id
                    WHERE c.depth < 15
                ),
                resolved_alias AS (
                    SELECT DISTINCT ON (start_id)
                        start_id,
                        COALESCE(next_id, cur_id) AS target_id
                    FROM alias_chain
                    ORDER BY start_id, depth DESC
                )
                SELECT r.start_id AS "start_id!",
                       r.target_id AS "target_id!",
                       al.artist_id AS "artist_id?",
                       COALESCE(NOT al.listed AND al.alias = a.name, false) AS "is_own_name!"
                FROM resolved_alias r
                LEFT JOIN artist_aliases al ON al.id = r.target_id
                LEFT JOIN artists a ON a.id = al.artist_id
                "#,
                &input_aliases
            )
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(|r| (r.start_id, (r.target_id, r.artist_id, r.is_own_name)))
            .collect()
        };

        Ok(Self { artists, aliases })
    }

    pub(super) fn resolve(&self, credits: &[Credit]) -> Vec<Credit> {
        let mut resolved: Vec<Credit> = Vec::with_capacity(credits.len());
        for credit in credits {
            let mut credit = credit.clone();
            if let Some(&(target_artist, merged_alias)) = self.artists.get(&credit.artist_id) {
                credit.artist_id = target_artist;
                if credit.alias_id.is_none() {
                    credit.alias_id = merged_alias;
                }
            }
            if let Some(alias_id) = credit.alias_id
                && let Some(&(target_alias, alias_artist, is_own_name)) = self.aliases.get(&alias_id)
            {
                credit.alias_id = if alias_artist == Some(credit.artist_id) && is_own_name {
                    None
                } else {
                    Some(target_alias)
                };
            }
            if !resolved.iter().any(|c| c.artist_id == credit.artist_id && c.role == credit.role) {
                resolved.push(credit);
            }
        }
        resolved
    }
}

/// Credits with merged artists and aliases replaced by what they were merged into. A
/// credit of a merged artist under its own name gets the alias that name became (if it
/// was kept). Duplicates this creates (the same artist and role twice) are dropped.
pub(super) async fn resolve_credits(conn: &mut PgConnection, credits: &[Credit]) -> anyhow::Result<Vec<Credit>> {
    if credits.is_empty() {
        return Ok(Vec::new());
    }
    let resolver = CreditResolver::load(conn, credits.iter()).await?;
    Ok(resolver.resolve(credits))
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
