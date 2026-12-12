//! Lost song proposals: a tool's suggestion of what a lost song lacks (more places it was, and
//! the date and length one of them shows). Adopting it adds the sources and edits the lost
//! song's facts as a person could by hand.

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Kind, Open, Prepared, invalid as kind_invalid};
use crate::db::extras::{About, Lost};
use crate::db::lost_songs::Known;
use crate::db::review::{Evidence, ProposedSource};
use crate::db::revisions::EditRejected;
use crate::model::sources::{self, Kind as SourceKind, NewSource, SourceOwner, ValidSource};

/// What a tool proposes about one lost song (`proposals.proposal` of kind `lost_song`).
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
    /// upload, or a copy of it still up somewhere. Naming a source the lost song has already
    /// with a `secondary_source` it doesn't have sets the flag there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<ProposedSource>,
    /// Sources of the lost song to move to the trash.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_sources: Vec<Uuid>,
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
    kind_invalid(Kind::LostSong, msg)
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
    /// Sources to add or to set the flag of: those the lost song lacks, and those it has
    /// with another `secondary_source`.
    sources: Vec<ValidSource>,
    /// How many of those it lacks.
    added: usize,
    /// Sources of the lost song to trash: `(id, platform, external_id)`.
    remove_sources: Vec<(Uuid, String, Option<String>)>,
    /// Its facts as they're to be, when the proposal changes them.
    lost: Option<Lost>,
    /// The proposal less what the lost song has already: what's stored and shown.
    proposal: Proposal,
}

impl Checked {
    /// The date and length as they are, for those the proposal changes (`was`), plus metadata
    /// of any sources being removed so the Review UI can label them.
    fn was(&self) -> serde_json::Value {
        let mut was = serde_json::Map::new();
        if self.proposal.release_date.is_some() {
            was.insert("release_date".into(), json!(self.current.lost.release_date));
        }
        if self.proposal.duration_ms.is_some() {
            was.insert("duration_ms".into(), json!(self.current.lost.duration_ms));
        }
        if !self.remove_sources.is_empty() {
            was.insert(
                "remove_sources".into(),
                json!(self.remove_sources.iter().map(|(id, platform, external_id)| json!({
                    "id": id,
                    "platform": platform,
                    "external_id": external_id,
                })).collect::<Vec<_>>()),
            );
        }
        was.into()
    }
}

/// Checks the proposal against the lost song as it is now (what `propose` stores, and
/// `adopt` checks again). `Ok(Err(Known))`: a track or another lost song has one of its
/// sources, so it's a duplicate for a person to merge, not more of this one.
async fn check(conn: &mut PgConnection, extra: Uuid, proposal: &Proposal) -> anyhow::Result<Result<Checked, Known>> {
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

    // (id, platform, platform id, secondary_source) of what it has.
    let had: Vec<(Uuid, String, Option<String>, Option<bool>)> =
        sqlx::query!("SELECT id, platform, external_id, secondary_source FROM sources WHERE extra_id = $1 AND trashed_at IS NULL", extra)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(|r| (r.id, r.platform, r.external_id, r.secondary_source))
            .collect();
    // With whether the lost song lacks it.
    let mut lacking: Vec<(ValidSource, ProposedSource, bool)> = Vec::new();
    for given in &proposal.sources {
        let new = NewSource { platform: given.platform.clone(), source_id: None, captured_at: None, secondary_source: given.secondary_source, data: given.data.clone() };
        let valid = sources::validate(SourceKind::Track, new).map_err(|e| invalid(e.0))?;
        let Some(external_id) = valid.external_id.clone() else {
            return Err(invalid(format!("a {} source with no id can't be told apart from the lost song's", valid.platform)));
        };
        let key = (valid.platform.clone(), Some(external_id.clone()));
        if lacking.iter().any(|(v, _, _)| (v.platform.clone(), v.external_id.clone()) == key) {
            continue;
        }
        if let Some((_, _, _, flag)) = had.iter().find(|(_, platform, id, _)| (platform.clone(), id.clone()) == key) {
            // Has it: naming it again matters only to say it's a secondary source (or not).
            if valid.secondary_source.is_some_and(|said| *flag != Some(said)) {
                lacking.push((valid, given.clone(), false));
            }
            continue;
        }
        if let Some(known) = crate::db::lost_songs::known(conn, &valid.platform, &external_id).await? {
            return Ok(Err(known));
        }
        lacking.push((valid, given.clone(), true));
    }

    let mut remove_sources: Vec<(Uuid, String, Option<String>)> = Vec::new();
    for &source_id in &proposal.remove_sources {
        if remove_sources.iter().any(|(id, _, _)| *id == source_id) {
            return Err(invalid("the same source is listed twice"));
        }
        let Some((_, platform, external_id, _)) = had.iter().find(|(id, _, _, _)| *id == source_id) else {
            return Err(invalid(format!("source {source_id} isn't on this lost song")));
        };
        remove_sources.push((source_id, platform.clone(), external_id.clone()));
    }

    let asked = Lost { release_date: proposal.release_date.clone(), duration_ms: proposal.duration_ms, ..current.lost.clone() }.checked()?;
    let release_date = asked.release_date.filter(|d| proposal.release_date.is_some() && current.lost.release_date.as_ref() != Some(d));
    let duration_ms = asked.duration_ms.filter(|d| proposal.duration_ms.is_some() && current.lost.duration_ms != Some(*d));
    let lost = (release_date.is_some() || duration_ms.is_some()).then(|| Lost {
        release_date: release_date.clone().or_else(|| current.lost.release_date.clone()),
        duration_ms: duration_ms.or(current.lost.duration_ms),
        ..current.lost.clone()
    });
    if lacking.is_empty() && remove_sources.is_empty() && lost.is_none() {
        return Err(invalid("nothing new: the lost song has all of it already"));
    }
    let added = lacking.iter().filter(|(_, _, new)| *new).count();
    let (sources, given): (Vec<ValidSource>, Vec<ProposedSource>) = lacking.into_iter().map(|(valid, given, _)| (valid, given)).unzip();
    let remove_ids: Vec<Uuid> = remove_sources.iter().map(|(id, _, _)| *id).collect();
    let proposal = Proposal { sources: given, remove_sources: remove_ids, release_date, duration_ms, ..proposal.clone() };
    Ok(Ok(Checked { current, sources, added, remove_sources, lost, proposal }))
}

pub(super) async fn prepare(conn: &mut PgConnection, extra: Option<Uuid>, proposal: &Proposal) -> anyhow::Result<Result<Prepared, Known>> {
    let extra = extra.ok_or_else(|| invalid("it's proposed on a lost song"))?;
    let checked = match check(conn, extra, proposal).await? {
        Ok(checked) => checked,
        Err(known) => return Ok(Err(known)),
    };
    Ok(Ok(Prepared {
        artist_id: None,
        album_id: None,
        extra_id: Some(extra),
        platform: None,
        account: None,
        proposal: serde_json::to_value(&checked.proposal)?,
        was: checked.was(),
    }))
}

/// What adopting a lost song proposal did.
#[derive(Debug, Serialize, PartialEq)]
pub struct Adopted {
    pub extra_id: Uuid,
    /// Sources the lost song lacked (not those that only got their `secondary_source` set).
    pub sources_added: usize,
    /// Sources moved to the trash.
    pub sources_removed: usize,
    /// Whether its date or length changed.
    pub facts_changed: bool,
}

/// Refused when it no longer fits (the lost song has all of it by now, was taken off or
/// merged, a track has one of its sources) and, as stale, when the date or length it would
/// change was changed since.
pub(super) async fn adopt(conn: &mut PgConnection, row: &Open, proposal: &Proposal) -> anyhow::Result<Adopted> {
    let extra = row.extra_id.ok_or_else(|| anyhow::anyhow!("lost song proposal {} has no lost song", row.id))?;
    let checked = match check(conn, extra, proposal).await? {
        Ok(checked) => checked,
        Err(known) => return Err(invalid(known.message())),
    };
    let now = serde_json::to_value(&checked.current.lost)?;
    for (field, was) in row.was.as_object().into_iter().flatten() {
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
        crate::db::sources::add_snapshot(conn, SourceOwner::Extra(extra), source).await?;
    }
    for &(source_id, _, _) in &checked.remove_sources {
        crate::db::sources::trash(conn, source_id).await?;
    }
    if let Some(lost) = &checked.lost {
        let current = &checked.current;
        crate::db::extras::edit(conn, extra, &current.name, &current.kind, &current.about, Some(lost), &reason).await?;
    }
    Ok(Adopted {
        extra_id: extra,
        sources_added: checked.added,
        sources_removed: checked.remove_sources.len(),
        facts_changed: checked.lost.is_some(),
    })
}
