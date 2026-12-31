//! Revisions: the only way metadata changes.
//!
//! This module is the only code that writes metadata revisions (`track_revisions`,
//! `lyrics_revisions`, `artist_revisions`, `album_revisions`), and the only code that
//! writes the tables holding the current state: the metadata columns of `tracks`,
//! `track_credits`, `album_tracks`, `track_relations`, `lyrics`, `artists`,
//! `artist_aliases`, `albums`, `album_credits`. Everything else (ingest, the API,
//! restores) goes through here, so current state and history can't disagree.
//!
//! Every write is a full snapshot:
//! * internal track revision: a variant's `TrackMetadata`. Applied to `tracks` and
//!   `track_credits` if the variant is the primary one.
//! * external track revision: the track's `TrackFacts` (status, albums, relations).
//! * lyrics revision: a lyrics entry's `LyricsData`.
//! * artist / album revision: `ArtistData` / `AlbumData`.
//!
//! Edits pass the id of the revision they were based on (`base`). If that's no longer the
//! latest one, someone else changed it in the meantime and the edit is rejected
//! (`EditRejected::Stale`) instead of silently undoing their change. Writing the same data
//! as the latest revision writes nothing.

mod albums;
mod artist_merge;
mod artists;
mod lyrics;
mod resolve;
mod track_merge;
mod tracks;

pub use albums::*;
pub use artist_merge::*;
pub use artists::*;
pub use lyrics::*;
pub use track_merge::*;
pub(super) use tracks::current_facts;
pub(crate) use tracks::{latest_external, latest_internal};
pub use tracks::*;

use std::fmt;

use serde::Serialize;
use uuid::Uuid;

/// Where a revision comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Import,
    Edit,
    Restore,
}

impl Source {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Source::Import => "import",
            Source::Edit => "edit",
            Source::Restore => "restore",
        }
    }
}

/// An edit that was refused. The client's problem, not a server error: the API turns
/// these into 409 / 400 / 404.
#[derive(Debug)]
pub enum EditRejected {
    /// Someone else changed it after the client loaded it. `latest` is the current revision.
    Stale { latest: Option<Uuid> },
    Invalid(String),
    NotFound(&'static str),
}

impl fmt::Display for EditRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditRejected::Stale { latest } => {
                write!(f, "changed by someone else in the meantime; reload and apply your edit again")?;
                match latest {
                    Some(id) => write!(f, " (latest revision: {id})"),
                    None => Ok(()),
                }
            }
            EditRejected::Invalid(msg) => write!(f, "{msg}"),
            EditRejected::NotFound(what) => write!(f, "{what} not found"),
        }
    }
}

impl std::error::Error for EditRejected {}

pub(super) fn invalid(msg: String) -> anyhow::Error {
    EditRejected::Invalid(msg).into()
}

/// The result of a write.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Written {
    /// The new revision, or the latest one if nothing changed.
    pub revision_id: Uuid,
    /// False if the data was the same as the latest revision (then nothing was written).
    pub changed: bool,
}

pub(super) fn check_base(base: Option<Uuid>, latest: Option<Uuid>) -> Result<(), EditRejected> {
    match base {
        Some(base) if Some(base) != latest => Err(EditRejected::Stale { latest }),
        _ => Ok(()),
    }
}

/// True if `latest` (a revision's JSON) holds exactly `data`.
pub(super) fn same_data<T>(latest: &serde_json::Value, data: &T) -> bool
where
    T: serde::de::DeserializeOwned + PartialEq,
{
    serde_json::from_value::<T>(latest.clone()).is_ok_and(|old| old == *data)
}

pub(super) fn restore_reason(reason: &str, revision_id: Uuid) -> String {
    if reason.trim().is_empty() {
        format!("restored revision {revision_id}")
    } else {
        reason.to_string()
    }
}
