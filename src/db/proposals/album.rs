//! Album proposals: a tool's suggestion to add or remove external sources on an album.
//! Adopting it adds the sources and trashes the removed ones as a person could by hand.

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Kind, Open, Prepared, invalid as kind_invalid};
use crate::db::review::{Evidence, ProposedSource};
use crate::db::revisions::EditRejected;
use crate::model::sources::{self, Kind as SourceKind, NewSource, SourceOwner, ValidSource};

/// What a tool proposes about one album (`proposals.proposal` of kind `album`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    /// Picked by the proposer: an album has at most one open proposal per key.
    pub key: String,
    /// Who proposed it: the tool, and the model if any.
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// Sources to add to the album (album-shaped). Naming a source the album has already
    /// with a `secondary_source` it doesn't have sets the flag there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<ProposedSource>,
    /// Sources of the album to move to the trash.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_sources: Vec<Uuid>,
    /// Why, in a sentence or two.
    #[serde(default)]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
}

fn invalid(msg: impl Into<String>) -> anyhow::Error {
    kind_invalid(Kind::Album, msg)
}

/// What adopting the proposal would change now.
struct Checked {
    sources: Vec<ValidSource>,
    added: usize,
    /// Sources of the album to trash: `(id, platform, external_id)`.
    remove_sources: Vec<(Uuid, String, Option<String>)>,
    /// The proposal less any sources the album has already: what's stored and shown.
    proposal: Proposal,
}

impl Checked {
    fn was(&self) -> serde_json::Value {
        let mut was = serde_json::Map::new();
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

async fn check(conn: &mut PgConnection, album: Uuid, proposal: &Proposal) -> anyhow::Result<Checked> {
    let exists = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM albums WHERE id = $1 AND merged_into IS NULL) AS "e!""#,
        album
    )
    .fetch_one(&mut *conn)
    .await?;
    if !exists {
        return Err(EditRejected::NotFound("album").into());
    }

    let had: Vec<(Uuid, String, Option<String>, Option<bool>)> =
        sqlx::query!("SELECT id, platform, external_id, secondary_source FROM sources WHERE album_id = $1 AND trashed_at IS NULL", album)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(|r| (r.id, r.platform, r.external_id, r.secondary_source))
            .collect();

    let mut lacking: Vec<(ValidSource, ProposedSource, bool)> = Vec::new();
    for given in &proposal.sources {
        let new = NewSource {
            platform: given.platform.clone(),
            source_id: None,
            captured_at: None,
            secondary_source: given.secondary_source,
            data: given.data.clone(),
        };
        let valid = sources::validate(SourceKind::Album, new).map_err(|e| invalid(e.0))?;
        let Some(external_id) = valid.external_id.clone() else {
            return Err(invalid(format!("a {} source with no id can't be told apart from the album's", valid.platform)));
        };
        let key = (valid.platform.clone(), Some(external_id));
        if lacking.iter().any(|(v, _, _)| (v.platform.clone(), v.external_id.clone()) == key) {
            continue;
        }
        if let Some((_, _, _, flag)) = had.iter().find(|(_, platform, id, _)| (platform.clone(), id.clone()) == key) {
            if valid.secondary_source.is_some_and(|said| *flag != Some(said)) {
                lacking.push((valid, given.clone(), false));
            }
            continue;
        }
        lacking.push((valid, given.clone(), true));
    }

    let mut remove_sources: Vec<(Uuid, String, Option<String>)> = Vec::new();
    for &source_id in &proposal.remove_sources {
        if remove_sources.iter().any(|(id, _, _)| *id == source_id) {
            return Err(invalid("the same source is listed twice"));
        }
        let Some((_, platform, external_id, _)) = had.iter().find(|(id, _, _, _)| *id == source_id) else {
            return Err(invalid(format!("source {source_id} isn't on this album")));
        };
        remove_sources.push((source_id, platform.clone(), external_id.clone()));
    }

    if lacking.is_empty() && remove_sources.is_empty() {
        return Err(invalid("nothing to change: give `sources` or `remove_sources`"));
    }
    let added = lacking.iter().filter(|(_, _, new)| *new).count();
    let (sources, given): (Vec<ValidSource>, Vec<ProposedSource>) = lacking.into_iter().map(|(valid, given, _)| (valid, given)).unzip();
    let remove_ids: Vec<Uuid> = remove_sources.iter().map(|(id, _, _)| *id).collect();
    let proposal = Proposal { sources: given, remove_sources: remove_ids, ..proposal.clone() };
    Ok(Checked { sources, added, remove_sources, proposal })
}

pub(super) async fn prepare(conn: &mut PgConnection, album: Option<Uuid>, proposal: &Proposal) -> anyhow::Result<Prepared> {
    let album = album.ok_or_else(|| invalid("it's proposed on an album"))?;
    let checked = check(conn, album, proposal).await?;
    Ok(Prepared {
        artist_id: None,
        album_id: Some(album),
        extra_id: None,
        platform: None,
        account: None,
        proposal: serde_json::to_value(&checked.proposal)?,
        was: checked.was(),
    })
}

/// What adopting an album proposal did.
#[derive(Debug, Serialize, PartialEq)]
pub struct Adopted {
    pub album_id: Uuid,
    /// Sources the album lacked (not those that only got their `secondary_source` set).
    pub sources_added: usize,
    /// Sources moved to the trash.
    pub sources_removed: usize,
}

pub(super) async fn adopt(conn: &mut PgConnection, row: &Open, proposal: &Proposal) -> anyhow::Result<Adopted> {
    let album = row.album_id.ok_or_else(|| anyhow::anyhow!("album proposal {} has no album", row.id))?;
    let checked = check(conn, album, proposal).await?;
    for source in &checked.sources {
        crate::db::sources::add_snapshot(conn, SourceOwner::Album(album), source).await?;
    }
    for &(source_id, _, _) in &checked.remove_sources {
        crate::db::sources::trash(conn, source_id).await?;
    }
    Ok(Adopted {
        album_id: album,
        sources_added: checked.added,
        sources_removed: checked.remove_sources.len(),
    })
}
