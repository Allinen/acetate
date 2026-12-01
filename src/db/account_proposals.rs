//! Account proposals (migrations 0074, 0075): a tool's suggestion about whose a platform
//! account is, for a person to adopt or reject on the Review page. Nothing changes until it's adopted;
//! adopting it is the same source and grouping changes a person could make by hand, in one
//! transaction, as the user adopting it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::review::Evidence;
use super::revisions::EditRejected;
use crate::model::sources::{self, Kind, NewSource, SourceOwner, ValidSource};

/// What a tool proposes about one account, on one artist or (`group`) on none
/// (`account_proposals.proposal`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    /// Picked by the proposer: an artist has at most one open proposal per key.
    pub key: String,
    /// Who proposed it: the tool, and the model if any ("research.accounts/qwen3.8").
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// The account as an artist's source is added (`POST /api/artists/{id}/sources`).
    pub platform: String,
    pub data: serde_json::Value,
    pub change: Change,
    /// For `move` and `group`: where the account goes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Target>,
    /// For a `move` to a grouping, or a `group`: the tracks that came from the account, to go
    /// in it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<Uuid>,
    /// Why, in a sentence or two.
    #[serde(default)]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// The account is the artist's own: it becomes one of its sources.
    Add,
    /// The artist holds the account but it isn't its own: it goes to the trash there, and
    /// to `to`.
    Move,
    /// Nobody holds the account, and it's a reposter's, a label's or a collective's: it
    /// goes to the grouping `to` (a new one, or one there already), so that ingest puts its
    /// songs there. Proposed on no artist.
    Group,
}

/// Where a moved (or grouped) account goes: exactly one of these (a grouping, for `group`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Another artist, whose own it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<Uuid>,
    /// A grouping that has it already, or should.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grouping_id: Option<Uuid>,
    /// A grouping made for it on adopting: a reposter's, a label's, a collective's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_grouping: Option<NewGrouping>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewGrouping {
    pub kind: String,
    pub name: String,
}

fn invalid(msg: impl Into<String>) -> anyhow::Error {
    EditRejected::Invalid(format!("account proposal: {}", msg.into())).into()
}

fn account(proposal: &Proposal) -> anyhow::Result<ValidSource> {
    let source = NewSource { platform: proposal.platform.clone(), source_id: None, captured_at: None, secondary_source: None, data: proposal.data.clone() };
    let valid = sources::validate(Kind::Artist, source).map_err(|e| invalid(e.0))?;
    if valid.external_id.is_none() {
        return Err(invalid(format!("{} accounts have no id to tell them by", proposal.platform)));
    }
    Ok(valid)
}

/// The artist's source for the account, unless it's in the trash.
async fn held(conn: &mut PgConnection, artist: Uuid, source: &ValidSource) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar!(
        "SELECT id FROM sources WHERE artist_id = $1 AND platform = $2 AND external_id = $3 AND trashed_at IS NULL",
        artist,
        source.platform,
        source.external_id
    )
    .fetch_optional(conn)
    .await
}

/// Whether an artist or a grouping holds the account (not in the trash).
async fn held_by_anyone(conn: &mut PgConnection, source: &ValidSource) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM sources WHERE (artist_id IS NOT NULL OR grouping_id IS NOT NULL)
                          AND platform = $1 AND external_id = $2 AND trashed_at IS NULL) AS "held!""#,
        source.platform,
        source.external_id
    )
    .fetch_one(conn)
    .await
}

/// Checks the proposal against the library as it is now (what `propose` stores, and
/// `adopt` checks again). `artist`: the one it's on (none for `group`).
async fn check(conn: &mut PgConnection, artist: Option<Uuid>, proposal: &Proposal) -> anyhow::Result<(ValidSource, Option<Uuid>)> {
    if proposal.key.trim().is_empty() || proposal.key.len() > 200 {
        return Err(invalid("`key` is 1–200 characters"));
    }
    if proposal.agent.trim().is_empty() {
        return Err(invalid("`agent` names who proposed it"));
    }
    let source = account(proposal)?;
    let artist = match (proposal.change, artist) {
        (Change::Group, None) => None,
        (Change::Group, Some(_)) => return Err(invalid("`group` is about an account no artist holds: it's proposed on no artist")),
        (_, None) => return Err(invalid("`add` and `move` are about an artist's account: proposed on that artist")),
        (_, Some(artist)) => Some(artist),
    };
    if let Some(artist) = artist
        && !super::sources::owner_exists(conn, SourceOwner::Artist(artist)).await?
    {
        return Err(EditRejected::NotFound("artist").into());
    }
    let holding = match artist {
        Some(artist) => held(conn, artist, &source).await?,
        None => None,
    };
    match proposal.change {
        Change::Add => {
            if holding.is_some() {
                return Err(invalid("the artist has the account already"));
            }
            if proposal.to.is_some() || !proposal.tracks.is_empty() {
                return Err(invalid("`add` takes no `to` or `tracks`"));
            }
        }
        Change::Move => {
            if holding.is_none() {
                return Err(invalid("the artist doesn't have the account (anymore)"));
            }
            let to = proposal.to.as_ref().ok_or_else(|| invalid("`move` needs `to`"))?;
            match (to.artist_id, to.grouping_id, &to.new_grouping) {
                (Some(other), None, None) => {
                    if Some(other) == artist {
                        return Err(invalid("`to` is the same artist"));
                    }
                    if !super::sources::owner_exists(conn, SourceOwner::Artist(other)).await? {
                        return Err(EditRejected::NotFound("artist to move it to").into());
                    }
                    if !proposal.tracks.is_empty() {
                        return Err(invalid("`tracks` go with a move to a grouping"));
                    }
                }
                (None, Some(grouping), None) => {
                    if !super::sources::owner_exists(conn, SourceOwner::Grouping(grouping)).await? {
                        return Err(EditRejected::NotFound("grouping").into());
                    }
                }
                (None, None, Some(new)) => super::groupings::check(&new.kind, &new.name)?,
                _ => return Err(invalid("`to` is one of `artist_id`, `grouping_id`, `new_grouping`")),
            }
        }
        Change::Group => {
            if held_by_anyone(conn, &source).await? {
                return Err(invalid("an artist or a grouping holds the account now"));
            }
            let to = proposal.to.as_ref().ok_or_else(|| invalid("`group` needs `to`"))?;
            match (to.artist_id, to.grouping_id, &to.new_grouping) {
                (None, Some(grouping), None) => {
                    if !super::sources::owner_exists(conn, SourceOwner::Grouping(grouping)).await? {
                        return Err(EditRejected::NotFound("grouping").into());
                    }
                }
                (None, None, Some(new)) => super::groupings::check(&new.kind, &new.name)?,
                _ => return Err(invalid("`group`'s `to` is one of `grouping_id`, `new_grouping`")),
            }
        }
    }
    let tracks: i64 = sqlx::query_scalar!(r#"SELECT count(*) AS "n!" FROM tracks WHERE id = ANY($1)"#, &proposal.tracks).fetch_one(&mut *conn).await?;
    if tracks != proposal.tracks.len() as i64 {
        return Err(invalid("some of `tracks` aren't tracks (or listed twice)"));
    }
    Ok((source, holding))
}

/// Stores a proposal on `artist` (none: a `group`), unless one with the same key is open
/// there. Checked first. Returns whether it was added.
pub async fn propose(conn: &mut PgConnection, artist: Option<Uuid>, proposal: &Proposal) -> anyhow::Result<bool> {
    let (source, _) = check(conn, artist, proposal).await?;
    let added = sqlx::query!(
        "INSERT INTO account_proposals (artist_id, platform, account, proposal) VALUES ($1, $2, $3, $4)
         ON CONFLICT ((COALESCE(artist_id, '00000000-0000-0000-0000-000000000000'::uuid)), (proposal ->> 'key')) WHERE resolved_at IS NULL DO NOTHING",
        artist,
        source.platform,
        source.external_id,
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
    /// None for a `group`: about an account no artist holds.
    pub artist_id: Option<Uuid>,
    pub artist_name: Option<String>,
    pub platform: String,
    pub account: String,
    pub proposal: serde_json::Value,
    /// The name of the artist or grouping `to` names, if it names one that exists.
    pub to_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub resolved_by: Option<String>,
    pub resolution: String,
}

/// Which proposals `list` gives.
#[derive(Debug, Default)]
pub struct Filter<'a> {
    pub resolved: bool,
    pub artist: Option<Uuid>,
    /// (platform, account)
    pub account: Option<(&'a str, &'a str)>,
}

/// Proposals, newest first.
pub async fn list(conn: &mut PgConnection, filter: &Filter<'_>, limit: i64) -> sqlx::Result<Vec<Listed>> {
    let (platform, account) = filter.account.unzip();
    sqlx::query_as!(
        Listed,
        r#"
        SELECT p.id, p.artist_id AS "artist_id?", a.name AS "artist_name?", p.platform, p.account, p.proposal,
               COALESCE(ta.name, tg.name) AS to_name,
               p.created_at, p.resolved_at, u.username AS "resolved_by?", p.resolution
        FROM account_proposals p
        LEFT JOIN artists a ON a.id = p.artist_id
        LEFT JOIN artists ta ON ta.id = (p.proposal #>> '{to,artist_id}')::uuid
        LEFT JOIN groupings tg ON tg.id = (p.proposal #>> '{to,grouping_id}')::uuid
        LEFT JOIN users u ON u.id = p.resolved_by
        WHERE (p.resolved_at IS NOT NULL) = $1
          AND ($2::uuid IS NULL OR p.artist_id = $2)
          AND ($3::text IS NULL OR (p.platform = $3 AND p.account = $4))
        ORDER BY p.id DESC
        LIMIT $5
        "#,
        filter.resolved,
        filter.artist,
        platform,
        account,
        limit,
    )
    .fetch_all(conn)
    .await
}

/// What adopting a proposal did.
#[derive(Debug, Serialize, PartialEq)]
pub struct Adopted {
    pub id: Uuid,
    /// The grouping the account went to (made now, for a `new_grouping`).
    pub grouping_id: Option<Uuid>,
    /// Tracks put in that grouping (those already in it aren't counted).
    pub tracks_added: usize,
}

/// Applies an open proposal as the transaction's user, and settles it ("adopted"). Refused
/// when the library has changed so that it no longer fits (the account already moved,
/// say): then it stays open, to reject.
pub async fn adopt(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Adopted> {
    let row = sqlx::query!(r#"SELECT artist_id AS "artist_id?", proposal FROM account_proposals WHERE id = $1 AND resolved_at IS NULL FOR UPDATE"#, id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(EditRejected::NotFound("open account proposal"))?;
    let proposal: Proposal = serde_json::from_value(row.proposal)?;
    let (source, holding) = check(conn, row.artist_id, &proposal).await?;
    let artist = || row.artist_id.ok_or_else(|| anyhow::anyhow!("account proposal {id} has no artist"));
    let reason = format!("adopted {}'s account proposal: {}", proposal.agent, proposal.reason);
    let mut adopted = Adopted { id, grouping_id: None, tracks_added: 0 };
    match proposal.change {
        Change::Add => {
            super::sources::add_snapshot(conn, SourceOwner::Artist(artist()?), &source).await?;
        }
        Change::Move | Change::Group => {
            if proposal.change == Change::Move {
                let from = holding.expect("checked: a move's artist holds the account");
                super::sources::trash(conn, from).await?;
            }
            let to = proposal.to.clone().unwrap_or_default();
            if let Some(artist) = to.artist_id {
                super::sources::add_snapshot(conn, SourceOwner::Artist(artist), &source).await?;
            } else {
                let grouping = match (to.grouping_id, to.new_grouping) {
                    (Some(grouping), _) => grouping,
                    // One account, one grouping: another artist's proposal may have moved the
                    // same reposter's account into one since this was proposed.
                    (None, Some(new)) => match super::groupings::with_platform_id(conn, &source.platform, source.external_id.as_deref().unwrap_or_default()).await?.first() {
                        Some(&existing) => existing,
                        None => super::groupings::create(conn, &new.kind, &new.name, "", &reason).await?,
                    },
                    (None, None) => unreachable!("checked: a move or a group has a target"),
                };
                super::sources::add_snapshot(conn, SourceOwner::Grouping(grouping), &source).await?;
                let changed = super::groupings::add(conn, grouping, &proposal.tracks, &[], &reason).await?;
                adopted.grouping_id = Some(grouping);
                adopted.tracks_added = changed.tracks;
            }
        }
    }
    resolve(conn, id, "adopted").await?;
    Ok(adopted)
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
        "UPDATE account_proposals SET resolved_at = now(), resolved_by = current_app_user(), resolution = $2
         WHERE id = $1 AND resolved_at IS NULL",
        id,
        resolution.trim()
    )
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}
