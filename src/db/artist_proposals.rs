//! Artist proposals (migration 0077): a tool's suggestion for an edit to an artist, for a
//! person to adopt or reject on the Review page. Nothing changes until it's adopted;
//! adopting it is the artist edit and merge a person could make by hand, in one transaction,
//! as the user adopting it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::review::Evidence;
use super::revisions::{EditRejected, Merged, Source};
use crate::model::Alias;

/// What a tool proposes for one artist (`artist_proposals.proposal`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    /// Picked by the proposer: an artist has at most one open proposal per key.
    pub key: String,
    /// Who proposed it: the tool, and the model if any ("research.aliases/claude").
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub patch: Patch,
    /// The artist revision the proposal was made from. If given, adopting is refused once the
    /// artist has a newer one (a name or disambiguation someone has edited since).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<Uuid>,
    /// Why, in a sentence or two.
    #[serde(default)]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
}

/// The edit: any of these.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Patch {
    pub name: Option<String>,
    pub disambiguation: Option<String>,
    /// Names the artist also appears under.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases_add: Vec<String>,
    /// Another artist that is this one: merged into it, its name kept as an alias.
    pub merge_from: Option<Uuid>,
}

fn invalid(msg: impl Into<String>) -> anyhow::Error {
    EditRejected::Invalid(format!("artist proposal: {}", msg.into())).into()
}

/// Checks the proposal against the library as it is now (what `propose` stores, and `adopt`
/// checks again).
async fn check(conn: &mut PgConnection, artist: Uuid, proposal: &Proposal) -> anyhow::Result<()> {
    if proposal.key.trim().is_empty() || proposal.key.len() > 200 {
        return Err(invalid("`key` is 1–200 characters"));
    }
    if proposal.agent.trim().is_empty() {
        return Err(invalid("`agent` names who proposed it"));
    }
    let patch = &proposal.patch;
    if patch.name.is_none() && patch.disambiguation.is_none() && patch.aliases_add.is_empty() && patch.merge_from.is_none() {
        return Err(invalid("the patch changes nothing"));
    }
    let Some(row) = sqlx::query!("SELECT merged_into FROM artists WHERE id = $1", artist).fetch_optional(&mut *conn).await? else {
        return Err(EditRejected::NotFound("artist").into());
    };
    if row.merged_into.is_some() {
        return Err(invalid("the artist was merged into another"));
    }
    if patch.name.as_ref().is_some_and(|n| n.trim().is_empty()) {
        return Err(invalid("`name` is empty"));
    }
    let data = super::revisions::latest_artist_data(conn, artist).await?;
    for name in &patch.aliases_add {
        if name.trim().is_empty() || *name != name.trim() {
            return Err(invalid(format!("alias {name:?} is empty or has spaces around it")));
        }
        if *name == data.name || data.aliases.iter().any(|a| a.name == *name) {
            return Err(invalid(format!("{name:?} is the artist's name or alias already")));
        }
    }
    if let Some(from) = patch.merge_from {
        if from == artist {
            return Err(invalid("`merge_from` is the artist itself"));
        }
        let merged = sqlx::query_scalar!("SELECT merged_into FROM artists WHERE id = $1", from).fetch_optional(&mut *conn).await?;
        match merged {
            None => return Err(EditRejected::NotFound("artist to merge").into()),
            Some(Some(_)) => return Err(invalid("`merge_from` was merged into another already")),
            Some(None) => {}
        }
    }
    Ok(())
}

/// Stores a proposal on `artist`, unless one with the same key is open there. Checked first.
/// Returns whether it was added.
pub async fn propose(conn: &mut PgConnection, artist: Uuid, proposal: &Proposal) -> anyhow::Result<bool> {
    check(conn, artist, proposal).await?;
    let added = sqlx::query!(
        "INSERT INTO artist_proposals (artist_id, proposal) VALUES ($1, $2)
         ON CONFLICT (artist_id, (proposal ->> 'key')) WHERE resolved_at IS NULL DO NOTHING",
        artist,
        serde_json::to_value(proposal)?
    )
    .execute(conn)
    .await?;
    Ok(added.rows_affected() > 0)
}

/// A proposal as the Review page lists it.
#[derive(Debug, Serialize)]
pub struct Listed {
    pub id: Uuid,
    pub artist_id: Uuid,
    pub artist_name: String,
    pub proposal: serde_json::Value,
    /// The name of the artist `merge_from` names, if there is one.
    pub merge_from_name: Option<String>,
    /// Other artists that have a proposed alias as their name or alias, as `[alias, artist]`:
    /// the same name for someone else, which a person would want to know.
    pub also_named: Vec<(String, String)>,
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub resolved_by: Option<String>,
    pub resolution: String,
}

/// Which proposals `list` gives.
#[derive(Debug, Default)]
pub struct Filter {
    pub resolved: bool,
    pub artist: Option<Uuid>,
}

/// Proposals, newest first.
pub async fn list(conn: &mut PgConnection, filter: &Filter, limit: i64) -> sqlx::Result<Vec<Listed>> {
    let rows = sqlx::query!(
        r#"
        SELECT p.id, p.artist_id, a.name AS artist_name, p.proposal, m.name AS "merge_from_name?",
               p.created_at, p.resolved_at, u.username AS "resolved_by?", p.resolution
        FROM artist_proposals p
        JOIN artists a ON a.id = p.artist_id
        LEFT JOIN artists m ON m.id = (p.proposal #>> '{patch,merge_from}')::uuid
        LEFT JOIN users u ON u.id = p.resolved_by
        WHERE (p.resolved_at IS NOT NULL) = $1
          AND ($2::uuid IS NULL OR p.artist_id = $2)
        ORDER BY p.id DESC
        LIMIT $3
        "#,
        filter.resolved,
        filter.artist,
        limit,
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut listed = Vec::with_capacity(rows.len());
    for row in rows {
        let aliases: Vec<String> = row.proposal["patch"]["aliases_add"]
            .as_array()
            .map(|names| names.iter().filter_map(|n| n.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let mut also_named = Vec::new();
        if !aliases.is_empty() && !filter.resolved {
            let others = sqlx::query!(
                r#"
                SELECT n.name AS "name!", a.name AS artist
                FROM (SELECT name, id FROM artists WHERE merged_into IS NULL
                      UNION ALL SELECT alias, artist_id FROM artist_aliases WHERE listed) n
                JOIN artists a ON a.id = n.id
                WHERE n.name = ANY($1) AND n.id <> $2
                "#,
                &aliases,
                row.artist_id,
            )
            .fetch_all(&mut *conn)
            .await?;
            also_named = others.into_iter().map(|o| (o.name, o.artist)).collect();
        }
        listed.push(Listed {
            id: row.id,
            artist_id: row.artist_id,
            artist_name: row.artist_name,
            proposal: row.proposal,
            merge_from_name: row.merge_from_name,
            also_named,
            created_at: row.created_at,
            resolved_at: row.resolved_at,
            resolved_by: row.resolved_by,
            resolution: row.resolution,
        });
    }
    Ok(listed)
}

/// What adopting a proposal did.
#[derive(Debug, Serialize)]
pub struct Adopted {
    pub id: Uuid,
    /// What the merge changed, for a `merge_from`.
    pub merged: Option<Merged>,
}

/// Applies an open proposal as the transaction's user, and settles it ("adopted"). Refused
/// when the library has changed so that it no longer fits (the alias is there already, the
/// artist was edited since `base`): then it stays open, to reject.
pub async fn adopt(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Adopted> {
    let row = sqlx::query!("SELECT artist_id, proposal FROM artist_proposals WHERE id = $1 AND resolved_at IS NULL FOR UPDATE", id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(EditRejected::NotFound("open artist proposal"))?;
    let proposal: Proposal = serde_json::from_value(row.proposal)?;
    let artist = row.artist_id;
    check(conn, artist, &proposal).await?;
    let reason = format!("adopted {}'s artist proposal: {}", proposal.agent, proposal.reason);
    let patch = &proposal.patch;

    let mut data = super::revisions::latest_artist_data(conn, artist).await?;
    if let Some(name) = &patch.name {
        data.name = name.trim().to_string();
    }
    if let Some(disambiguation) = &patch.disambiguation {
        data.disambiguation = disambiguation.trim().to_string();
    }
    data.aliases.extend(patch.aliases_add.iter().map(|name| Alias { id: None, name: name.clone() }));
    super::revisions::write_artist(conn, artist, proposal.base, &data, Source::Edit, &reason).await?;

    let merged = match patch.merge_from {
        Some(from) => Some(super::revisions::merge_artist(conn, from, artist, true, false, &reason).await?),
        None => None,
    };
    resolve(conn, id, "adopted").await?;
    Ok(Adopted { id, merged })
}

/// What `adopt_many` did.
#[derive(Debug, Default, Serialize)]
pub struct AdoptedMany {
    pub adopted: Vec<Adopted>,
    /// Those that no longer fit the library, or were refused otherwise: still open.
    pub refused: Vec<Refused>,
}

#[derive(Debug, Serialize)]
pub struct Refused {
    pub id: Uuid,
    pub message: String,
}

/// Adopts each proposal as `adopt` would, each in a savepoint: one that's refused is left
/// open and the rest go on.
pub async fn adopt_many(conn: &mut PgConnection, ids: &[Uuid]) -> anyhow::Result<AdoptedMany> {
    let mut done = AdoptedMany::default();
    for &id in ids {
        let mut savepoint = sqlx::Connection::begin(&mut *conn).await?;
        match adopt(&mut savepoint, id).await {
            Ok(adopted) => {
                savepoint.commit().await?;
                done.adopted.push(adopted);
            }
            Err(err) => {
                savepoint.rollback().await?;
                done.refused.push(Refused { id, message: format!("{err:#}") });
            }
        }
    }
    Ok(done)
}

/// Settles an open proposal without applying it (a rejection, with why). False if there's
/// no such open proposal.
pub async fn resolve(conn: &mut PgConnection, id: Uuid, resolution: &str) -> sqlx::Result<bool> {
    let done = sqlx::query!(
        "UPDATE artist_proposals SET resolved_at = now(), resolved_by = current_app_user(), resolution = $2
         WHERE id = $1 AND resolved_at IS NULL",
        id,
        resolution.trim()
    )
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}
