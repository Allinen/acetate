//! Lost song proposals (migration 0076): a tool's suggestion of what a lost song lacks (more
//! places it was, and the date and length one of them shows), for a person to adopt or
//! reject on the Review page. Nothing changes until it's adopted; adopting it adds the
//! sources and edits the lost song's facts as a person could by hand, in one transaction, as
//! the user adopting it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use super::extras::{About, Lost};
use super::lost_songs::Known;
use super::review::{Evidence, ProposedSource};
use super::revisions::EditRejected;
use crate::model::sources::{self, Kind, NewSource, SourceOwner, ValidSource};

/// What a tool proposes about one lost song (`lost_song_proposals.proposal`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    /// Picked by the proposer: a lost song has at most one open proposal per key.
    pub key: String,
    /// Who proposed it: the tool, and the model if any ("research.hunt/code").
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// Sources to add (track-shaped, as the lost song's are), e.g. the artist's own deleted
    /// upload, or a copy of it still up somewhere.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<ProposedSource>,
    /// The lost song's release date as it's to be: "2019", "2019-05" or "2019-05-12".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    /// Why, in a sentence or two.
    #[serde(default)]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
}

fn invalid(msg: impl Into<String>) -> anyhow::Error {
    EditRejected::Invalid(format!("lost song proposal: {}", msg.into())).into()
}

/// The lost song as it is now.
struct Current {
    name: String,
    kind: String,
    about: About,
    lost: Lost,
}

/// What adopting the proposal would change now.
struct Checked {
    current: Current,
    /// The sources the lost song lacks.
    sources: Vec<ValidSource>,
    /// Its facts as they're to be, when the proposal changes them.
    lost: Option<Lost>,
    /// The proposal less what the lost song has already: what's stored and shown.
    proposal: Proposal,
}

impl Checked {
    /// The date and length as they are, for those the proposal changes (`facts_was`).
    fn was(&self) -> serde_json::Value {
        let mut was = serde_json::Map::new();
        if self.proposal.release_date.is_some() {
            was.insert("release_date".into(), json!(self.current.lost.release_date));
        }
        if self.proposal.duration_ms.is_some() {
            was.insert("duration_ms".into(), json!(self.current.lost.duration_ms));
        }
        was.into()
    }
}

/// Checks the proposal against the lost song as it is now (what `propose` stores, and
/// `adopt` checks again). `Ok(Err(Known))`: a track or another lost song has one of its
/// sources, so it's a duplicate for a person to merge, not more of this one.
async fn check(conn: &mut PgConnection, extra: Uuid, proposal: &Proposal) -> anyhow::Result<Result<Checked, Known>> {
    if proposal.key.trim().is_empty() || proposal.key.len() > 200 {
        return Err(invalid("`key` is 1–200 characters"));
    }
    if proposal.agent.trim().is_empty() {
        return Err(invalid("`agent` names who proposed it"));
    }
    let row = sqlx::query!(
        "SELECT name, kind, description, source, lost FROM extras
         WHERE id = $1 AND kind = 'lost_song' AND hidden_at IS NULL AND merged_into IS NULL AND trashed_at IS NULL",
        extra
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(EditRejected::NotFound("lost song"))?;
    let lost: Lost = serde_json::from_value(row.lost.ok_or_else(|| anyhow::anyhow!("lost song {extra} has no facts"))?)?;
    let current = Current { name: row.name, kind: row.kind, about: About { description: row.description, source: row.source }, lost };

    let had: Vec<(String, Option<String>)> =
        sqlx::query!("SELECT platform, external_id FROM sources WHERE extra_id = $1 AND trashed_at IS NULL", extra)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(|r| (r.platform, r.external_id))
            .collect();
    let mut lacking: Vec<(ValidSource, ProposedSource)> = Vec::new();
    for given in &proposal.sources {
        let new = NewSource { platform: given.platform.clone(), source_id: None, captured_at: None, secondary_source: None, data: given.data.clone() };
        let valid = sources::validate(Kind::Track, new).map_err(|e| invalid(e.0))?;
        let Some(external_id) = valid.external_id.clone() else {
            return Err(invalid(format!("a {} source with no id can't be told apart from the lost song's", valid.platform)));
        };
        let key = (valid.platform.clone(), Some(external_id.clone()));
        if had.contains(&key) || lacking.iter().any(|(v, _)| (v.platform.clone(), v.external_id.clone()) == key) {
            continue;
        }
        if let Some(known) = super::lost_songs::known(conn, &valid.platform, &external_id).await? {
            return Ok(Err(known));
        }
        lacking.push((valid, given.clone()));
    }

    let asked = Lost { release_date: proposal.release_date.clone(), duration_ms: proposal.duration_ms, ..current.lost.clone() }.checked()?;
    let release_date = asked.release_date.filter(|d| proposal.release_date.is_some() && current.lost.release_date.as_ref() != Some(d));
    let duration_ms = asked.duration_ms.filter(|d| proposal.duration_ms.is_some() && current.lost.duration_ms != Some(*d));
    let lost = (release_date.is_some() || duration_ms.is_some()).then(|| Lost {
        release_date: release_date.clone().or_else(|| current.lost.release_date.clone()),
        duration_ms: duration_ms.or(current.lost.duration_ms),
        ..current.lost.clone()
    });
    if lacking.is_empty() && lost.is_none() {
        return Err(invalid("nothing new: the lost song has all of it already"));
    }
    let (sources, given): (Vec<ValidSource>, Vec<ProposedSource>) = lacking.into_iter().unzip();
    let proposal = Proposal { sources: given, release_date, duration_ms, ..proposal.clone() };
    Ok(Ok(Checked { current, sources, lost, proposal }))
}

/// Stores a proposal on lost song `extra`, less what it has already, unless one with the same
/// key is open there. Checked first. Returns whether it was added.
pub async fn propose(conn: &mut PgConnection, extra: Uuid, proposal: &Proposal) -> anyhow::Result<Result<bool, Known>> {
    let checked = match check(conn, extra, proposal).await? {
        Ok(checked) => checked,
        Err(known) => return Ok(Err(known)),
    };
    let added = sqlx::query!(
        "INSERT INTO lost_song_proposals (extra_id, proposal, facts_was) VALUES ($1, $2, $3)
         ON CONFLICT (extra_id, (proposal ->> 'key')) WHERE resolved_at IS NULL DO NOTHING",
        extra,
        serde_json::to_value(&checked.proposal)?,
        checked.was()
    )
    .execute(conn)
    .await?;
    Ok(Ok(added.rows_affected() > 0))
}

/// A proposal as the Review page lists it.
#[derive(Debug, Serialize)]
pub struct Listed {
    pub id: Uuid,
    pub extra_id: Uuid,
    /// The lost song's title, and the names of the artists it's on, as they are now.
    pub name: String,
    pub artists: Vec<String>,
    pub proposal: serde_json::Value,
    pub facts_was: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub resolved_by: Option<String>,
    pub resolution: String,
}

/// Which proposals `list` gives.
#[derive(Debug, Default)]
pub struct Filter {
    pub resolved: bool,
    /// On lost songs by this artist (or those merged into it).
    pub artist: Option<Uuid>,
    pub extra: Option<Uuid>,
}

/// Proposals, newest first.
pub async fn list(conn: &mut PgConnection, filter: &Filter, limit: i64) -> sqlx::Result<Vec<Listed>> {
    sqlx::query_as!(
        Listed,
        r#"
        SELECT p.id, p.extra_id, e.name,
               ARRAY(SELECT a.name FROM extra_links l JOIN artists a ON a.id = l.artist_id
                     WHERE l.extra_id = p.extra_id ORDER BY lower(a.name)) AS "artists!",
               p.proposal, p.facts_was, p.created_at, p.resolved_at, u.username AS "resolved_by?", p.resolution
        FROM lost_song_proposals p
        JOIN extras e ON e.id = p.extra_id
        LEFT JOIN users u ON u.id = p.resolved_by
        WHERE (p.resolved_at IS NOT NULL) = $1
          AND ($2::uuid IS NULL OR p.extra_id IN (SELECT l.extra_id FROM merged_artists($2) m(id)
                                                  JOIN extra_links l ON l.artist_id = m.id))
          AND ($3::uuid IS NULL OR p.extra_id = $3)
        ORDER BY p.id DESC
        LIMIT $4
        "#,
        filter.resolved,
        filter.artist,
        filter.extra,
        limit,
    )
    .fetch_all(conn)
    .await
}

/// What adopting a proposal did.
#[derive(Debug, Serialize, PartialEq)]
pub struct Adopted {
    pub id: Uuid,
    pub extra_id: Uuid,
    pub sources_added: usize,
    /// Whether its date or length changed.
    pub facts_changed: bool,
}

/// Applies an open proposal as the transaction's user, and settles it ("adopted"). Refused
/// when it no longer fits (the lost song has all of it by now, was taken off or merged, a
/// track has one of its sources) and, as stale, when the date or length it would change was
/// changed since: then it stays open, to reject.
pub async fn adopt(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Adopted> {
    let row = sqlx::query!("SELECT extra_id, proposal, facts_was FROM lost_song_proposals WHERE id = $1 AND resolved_at IS NULL FOR UPDATE", id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(EditRejected::NotFound("open lost song proposal"))?;
    let proposal: Proposal = serde_json::from_value(row.proposal)?;
    let checked = match check(conn, row.extra_id, &proposal).await? {
        Ok(checked) => checked,
        Err(known) => return Err(invalid(known.message())),
    };
    let now = serde_json::to_value(&checked.current.lost)?;
    for (field, was) in row.facts_was.as_object().into_iter().flatten() {
        let changing = match field.as_str() {
            "release_date" => checked.proposal.release_date.is_some(),
            "duration_ms" => checked.proposal.duration_ms.is_some(),
            _ => false,
        };
        if changing && now.get(field).unwrap_or(&serde_json::Value::Null) != was {
            return Err(EditRejected::Stale { latest: None }.into());
        }
    }
    let mut reason = format!("adopted {}'s lost song proposal", proposal.agent);
    if !proposal.reason.trim().is_empty() {
        reason = format!("{reason}: {}", proposal.reason.trim());
    }
    for source in &checked.sources {
        super::sources::add_snapshot(conn, SourceOwner::Extra(row.extra_id), source).await?;
    }
    if let Some(lost) = &checked.lost {
        let current = &checked.current;
        super::extras::edit(conn, row.extra_id, &current.name, &current.kind, &current.about, Some(lost), &reason).await?;
    }
    resolve(conn, id, "adopted").await?;
    Ok(Adopted { id, extra_id: row.extra_id, sources_added: checked.sources.len(), facts_changed: checked.lost.is_some() })
}

/// What `adopt_many` did.
#[derive(Debug, Default, Serialize)]
pub struct AdoptedMany {
    pub adopted: Vec<Adopted>,
    /// Those that no longer fit, are stale, or were refused otherwise: still open.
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
        "UPDATE lost_song_proposals SET resolved_at = now(), resolved_by = current_app_user(), resolution = $2
         WHERE id = $1 AND resolved_at IS NULL",
        id,
        resolution.trim()
    )
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}
