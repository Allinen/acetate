//! Artist proposals: a tool's suggestion for an edit to an artist (a new name, extra aliases,
//! another artist to merge into it). Adopting it is the artist edit and merge a person could
//! make by hand.

use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Kind, Open, Prepared, invalid as kind_invalid};
use crate::db::review::Evidence;
use crate::db::revisions::{self, EditRejected, Merged, Source};
use crate::model::Alias;

/// What a tool proposes for one artist (`proposals.proposal` of kind `artist`).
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
    /// artist has a newer one. Left out, adopting is refused only when the name or
    /// disambiguation the patch changes was changed since it was proposed (`was`).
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

impl Patch {
    /// Whether it changes the artist's own data (rather than only merging another into it).
    fn edits(&self) -> bool {
        self.name.is_some() || self.disambiguation.is_some() || !self.aliases_add.is_empty()
    }
}

fn invalid(msg: impl Into<String>) -> anyhow::Error {
    kind_invalid(Kind::Artist, msg)
}

/// Checks the proposal against the library as it is now (what `propose` stores, and `adopt`
/// checks again).
async fn check(conn: &mut PgConnection, artist: Uuid, proposal: &Proposal) -> anyhow::Result<()> {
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
    let data = revisions::latest_artist_data(conn, artist).await?;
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

/// What the patch overwrites, as the artist has it now: the name and the disambiguation, for
/// those it changes. Adding aliases or merging overwrites nothing, so it records nothing.
fn overwritten(patch: &Patch, data: &crate::model::ArtistData) -> serde_json::Value {
    let mut was = serde_json::Map::new();
    if patch.name.is_some() {
        was.insert("name".into(), data.name.clone().into());
    }
    if patch.disambiguation.is_some() {
        was.insert("disambiguation".into(), data.disambiguation.clone().into());
    }
    was.into()
}

pub(super) async fn prepare(conn: &mut PgConnection, artist: Option<Uuid>, proposal: &Proposal) -> anyhow::Result<Prepared> {
    let artist = artist.ok_or_else(|| invalid("it's proposed on an artist"))?;
    check(conn, artist, proposal).await?;
    let data = revisions::latest_artist_data(conn, artist).await?;
    Ok(Prepared {
        artist_id: Some(artist),
        album_id: None,
        extra_id: None,
        platform: None,
        account: None,
        proposal: serde_json::to_value(proposal)?,
        was: overwritten(&proposal.patch, &data),
    })
}

/// What adopting an artist proposal did.
#[derive(Debug, Serialize, PartialEq)]
pub struct Adopted {
    /// What the merge changed, for a `merge_from`.
    pub merged: Option<Merged>,
}

/// The edit and the merge, as the user. A name or disambiguation someone has changed since
/// it was proposed (`was`) is refused as stale rather than overwritten, and so is any edit
/// since the revision the tool named (`base`), if it named one. Other edits since (an alias
/// added, another proposal adopted) don't make it stale: adding aliases and merging don't
/// overwrite anything.
pub(super) async fn adopt(conn: &mut PgConnection, row: &Open, proposal: &Proposal) -> anyhow::Result<Adopted> {
    let artist = row.artist_id.ok_or_else(|| anyhow::anyhow!("artist proposal {} has no artist", row.id))?;
    check(conn, artist, proposal).await?;
    let reason = if proposal.reason.trim().is_empty() {
        format!("adopted {}'s artist proposal", proposal.agent)
    } else {
        format!("adopted {}'s artist proposal: {}", proposal.agent, proposal.reason)
    };
    let patch = &proposal.patch;

    if patch.edits() {
        let mut data = revisions::latest_artist_data(conn, artist).await?;
        let now = overwritten(patch, &data);
        if row.was.as_object().is_some_and(|was| was.iter().any(|(field, value)| now.get(field).is_some_and(|n| n != value))) {
            return Err(EditRejected::Stale { latest: None }.into());
        }
        if let Some(name) = &patch.name {
            data.name = name.trim().to_string();
        }
        if let Some(disambiguation) = &patch.disambiguation {
            data.disambiguation = disambiguation.trim().to_string();
        }
        data.aliases.extend(patch.aliases_add.iter().map(|name| Alias { id: None, name: name.clone() }));
        revisions::write_artist(conn, artist, proposal.base, &data, Source::Edit, &reason).await?;
    }
    let merged = match patch.merge_from {
        Some(from) => Some(revisions::merge_artist(conn, from, artist, true, false, &reason).await?),
        None => None,
    };
    Ok(Adopted { merged })
}
