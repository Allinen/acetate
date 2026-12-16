//! Account proposals: a tool's suggestion about whose a platform account is. Either the
//! account is the artist's own and belongs on it (`add`), or the artist holds an account that
//! isn't its own (a label's, a collective's, or another artist's) and it moves
//! (`move`): off the artist, onto the right artist or onto a grouping, which then holds the
//! tracks that came from it, or it just isn't the artist's and comes off (`remove`).
//! Adopting it is the same source and grouping changes a person could make by hand.

use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Kind, Open, Prepared, invalid as kind_invalid};
use crate::db::review::Evidence;
use crate::db::revisions::EditRejected;
use crate::model::sources::{self, Kind as SourceKind, NewSource, SourceOwner, ValidSource};

/// What a tool proposes about one account, on one artist or (`group`) on none
/// (`proposals.proposal` of kind `account`).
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
    /// Nobody holds the account, and it's a label's, a collective's or another artist's: it
    /// goes to the grouping `to` (a new one, or one there already), so that ingest puts its
    /// songs there. Proposed on no artist.
    Group,
    /// The artist holds the account but it isn't its own, and nothing else is to hold it:
    /// it goes to the trash there.
    Remove,
}

/// Where a moved (or grouped, or unheld `add`) account goes: one of these.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Another artist, whose own it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<Uuid>,
    /// A new artist made for it on adopting (when no library artist is its owner).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_artist: Option<NewArtist>,
    /// A grouping that has it already, or should.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grouping_id: Option<Uuid>,
    /// A grouping made for it on adopting: a label's, a collective's, another artist's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_grouping: Option<NewGrouping>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewArtist {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub disambiguation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewGrouping {
    pub kind: String,
    pub name: String,
}

fn invalid(msg: impl Into<String>) -> anyhow::Error {
    kind_invalid(Kind::Account, msg)
}

fn account(proposal: &Proposal) -> anyhow::Result<ValidSource> {
    let source = NewSource { platform: proposal.platform.clone(), source_id: None, captured_at: None, secondary_source: None, data: proposal.data.clone() };
    let valid = sources::validate(SourceKind::Artist, source).map_err(|e| invalid(e.0))?;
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
    let source = account(proposal)?;
    let artist = match (proposal.change, artist) {
        (Change::Group, None) => None,
        (Change::Group, Some(_)) => return Err(invalid("`group` is about an account no artist holds: it's proposed on no artist")),
        (Change::Add, None) => {
            let valid_target = matches!(
                proposal.to.as_ref(),
                Some(Target { artist_id: None, new_artist: Some(_), grouping_id: None, new_grouping: None })
            );
            if !valid_target {
                return Err(invalid("`add` with no `to.new_artist` is about an artist's account: proposed on that artist"));
            }
            None
        }
        (_, None) => return Err(invalid("`move` and `remove` are about an artist's account: proposed on that artist")),
        (_, Some(artist)) => Some(artist),
    };
    if let Some(artist) = artist
        && !crate::db::sources::owner_exists(conn, SourceOwner::Artist(artist)).await?
    {
        return Err(EditRejected::NotFound("artist").into());
    }
    let holding = match artist {
        Some(artist) => held(conn, artist, &source).await?,
        None => None,
    };
    match proposal.change {
        Change::Add => {
            if artist.is_some() {
                if holding.is_some() {
                    return Err(invalid("the artist has the account already"));
                }
                if proposal.to.is_some() || !proposal.tracks.is_empty() {
                    return Err(invalid("`add` on an artist takes no `to` or `tracks`"));
                }
            } else {
                if held_by_anyone(conn, &source).await? {
                    return Err(invalid("an artist or a grouping holds the account now"));
                }
                let new = proposal.to.as_ref().and_then(|t| t.new_artist.as_ref()).expect("checked above");
                if new.name.trim().is_empty() {
                    return Err(invalid("`to.new_artist.name` can't be empty"));
                }
                if !proposal.tracks.is_empty() {
                    return Err(invalid("`add` takes no `tracks`"));
                }
            }
        }
        Change::Remove => {
            if holding.is_none() {
                return Err(invalid("the artist doesn't have the account (anymore)"));
            }
            if proposal.to.is_some() || !proposal.tracks.is_empty() {
                return Err(invalid("`remove` takes no `to` or `tracks`"));
            }
        }
        Change::Move => {
            if holding.is_none() {
                return Err(invalid("the artist doesn't have the account (anymore)"));
            }
            let to = proposal.to.as_ref().ok_or_else(|| invalid("`move` needs `to`"))?;
            match (to.artist_id, &to.new_artist, to.grouping_id, &to.new_grouping) {
                (Some(other), None, None, None) => {
                    if Some(other) == artist {
                        return Err(invalid("`to` is the same artist"));
                    }
                    if !crate::db::sources::owner_exists(conn, SourceOwner::Artist(other)).await? {
                        return Err(EditRejected::NotFound("artist to move it to").into());
                    }
                    if !proposal.tracks.is_empty() {
                        return Err(invalid("`tracks` go with a move to a grouping"));
                    }
                }
                (None, Some(new), None, None) => {
                    if new.name.trim().is_empty() {
                        return Err(invalid("`to.new_artist.name` can't be empty"));
                    }
                    if !proposal.tracks.is_empty() {
                        return Err(invalid("`tracks` go with a move to a grouping"));
                    }
                }
                (None, None, Some(grouping), None) => {
                    if !crate::db::sources::owner_exists(conn, SourceOwner::Grouping(grouping)).await? {
                        return Err(EditRejected::NotFound("grouping").into());
                    }
                }
                (None, None, None, Some(new)) => crate::db::groupings::check(&new.kind, &new.name)?,
                _ => return Err(invalid("`to` is one of `artist_id`, `new_artist`, `grouping_id`, `new_grouping`")),
            }
        }
        Change::Group => {
            if held_by_anyone(conn, &source).await? {
                return Err(invalid("an artist or a grouping holds the account now"));
            }
            let to = proposal.to.as_ref().ok_or_else(|| invalid("`group` needs `to`"))?;
            match (to.artist_id, &to.new_artist, to.grouping_id, &to.new_grouping) {
                (None, None, Some(grouping), None) => {
                    if !crate::db::sources::owner_exists(conn, SourceOwner::Grouping(grouping)).await? {
                        return Err(EditRejected::NotFound("grouping").into());
                    }
                }
                (None, None, None, Some(new)) => crate::db::groupings::check(&new.kind, &new.name)?,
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

pub(super) async fn prepare(conn: &mut PgConnection, artist: Option<Uuid>, proposal: &Proposal) -> anyhow::Result<Prepared> {
    let (source, _) = check(conn, artist, proposal).await?;
    Ok(Prepared {
        artist_id: artist,
        album_id: None,
        extra_id: None,
        platform: Some(source.platform),
        account: source.external_id,
        proposal: serde_json::to_value(proposal)?,
        was: serde_json::json!({}),
    })
}

/// What adopting an account proposal did.
#[derive(Debug, Serialize, PartialEq)]
pub struct Adopted {
    /// The artist made for a `new_artist` target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<Uuid>,
    /// The grouping the account went to (made now, for a `new_grouping`).
    pub grouping_id: Option<Uuid>,
    /// Tracks put in that grouping (those already in it aren't counted).
    pub tracks_added: usize,
}

async fn create_target_artist(conn: &mut PgConnection, new: &NewArtist, reason: &str) -> anyhow::Result<Uuid> {
    let name = new.name.trim();
    let disambiguation = new.disambiguation.trim();
    // Reuse a unique existing artist with the same name and disambiguation so bulk-adopting
    // multiple account proposals for the same newcomer doesn't create duplicate artists.
    let existing: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM artists WHERE merged_into IS NULL AND lower(name) = lower($1) AND lower(disambiguation) = lower($2) LIMIT 2",
    )
    .bind(name)
    .bind(disambiguation)
    .fetch_all(&mut *conn)
    .await?;
    if existing.len() == 1 {
        return Ok(existing[0]);
    }
    let data = crate::model::ArtistData {
        name: name.to_string(),
        disambiguation: disambiguation.to_string(),
        ..Default::default()
    };
    crate::db::revisions::create_artist(conn, &data, crate::db::revisions::Source::Edit, reason).await
}

pub(super) async fn adopt(conn: &mut PgConnection, row: &Open, proposal: &Proposal) -> anyhow::Result<Adopted> {
    let (source, holding) = check(conn, row.artist_id, proposal).await?;
    let reason = if proposal.reason.trim().is_empty() {
        format!("adopted {}'s account proposal", proposal.agent)
    } else {
        format!("adopted {}'s account proposal: {}", proposal.agent, proposal.reason)
    };
    let mut adopted = Adopted { artist_id: None, grouping_id: None, tracks_added: 0 };
    match proposal.change {
        Change::Add => {
            if let Some(artist) = row.artist_id {
                crate::db::sources::add_snapshot(conn, SourceOwner::Artist(artist), &source).await?;
            } else if let Some(new) = proposal.to.as_ref().and_then(|t| t.new_artist.as_ref()) {
                let new_id = create_target_artist(conn, new, &reason).await?;
                crate::db::sources::add_snapshot(conn, SourceOwner::Artist(new_id), &source).await?;
                adopted.artist_id = Some(new_id);
            } else {
                anyhow::bail!("account proposal {} has no artist or new_artist", row.id);
            }
        }
        Change::Remove => {
            crate::db::sources::trash(conn, holding.expect("checked: a remove's artist holds the account")).await?;
        }
        Change::Move | Change::Group => {
            if proposal.change == Change::Move {
                let from = holding.expect("checked: a move's artist holds the account");
                crate::db::sources::trash(conn, from).await?;
            }
            let to = proposal.to.clone().unwrap_or_default();
            if let Some(artist) = to.artist_id {
                crate::db::sources::add_snapshot(conn, SourceOwner::Artist(artist), &source).await?;
            } else if let Some(new) = to.new_artist {
                let new_id = create_target_artist(conn, &new, &reason).await?;
                crate::db::sources::add_snapshot(conn, SourceOwner::Artist(new_id), &source).await?;
                adopted.artist_id = Some(new_id);
            } else {
                let grouping = match (to.grouping_id, to.new_grouping) {
                    (Some(grouping), _) => grouping,
                    // One account, one grouping: another artist's proposal may have moved the
                    // same account into one since this was proposed.
                    (None, Some(new)) => match crate::db::groupings::with_platform_id(conn, &source.platform, source.external_id.as_deref().unwrap_or_default()).await?.first() {
                        Some(&existing) => existing,
                        None => crate::db::groupings::create(conn, &new.kind, &new.name, "", &reason).await?,
                    },
                    (None, None) => unreachable!("checked: a move or a group has a target"),
                };
                crate::db::sources::add_snapshot(conn, SourceOwner::Grouping(grouping), &source).await?;
                let changed = crate::db::groupings::add(conn, grouping, &proposal.tracks, &[], &reason).await?;
                adopted.grouping_id = Some(grouping);
                adopted.tracks_added = changed.tracks;
            }
        }
    }
    Ok(adopted)
}
