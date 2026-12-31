//! Proposals (see `db::proposals`): a tool proposes a change to an artist, an album, an
//! account or a lost song; a person adopts or rejects it on the Review page. Every route
//! needs `edit_metadata`; album, account and lost song proposals change sources too, so
//! proposing and adopting those need `edit_sources` as well. The JSON of each kind is in
//! `docs/tools.md`.

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use uuid::Uuid;

use super::{AppError, AppState};
use crate::auth::{CurrentUser, Permission};
use crate::db;
use crate::db::proposals::{Adopted, AdoptedMany, Filter, Kind, Listed, May, Proposal};

/// How many proposals one bulk adopt or reject may name: adopting each is an edit.
const MANY_LIMIT: usize = 1000;

fn may(user: &CurrentUser) -> May {
    May { sources: user.has(Permission::EditSources) }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Propose {
    kind: Kind,
    /// The artist (an `artist` proposal; an `account` one, except `group`, which is on none),
    /// album (an `album` proposal) or lost song (a `lost_song` one) it's on.
    #[serde(default)]
    on: Option<Uuid>,
    /// The kind's proposal (see `db::proposals`).
    proposal: serde_json::Value,
    /// Check it, keep nothing.
    #[serde(default)]
    preview: bool,
}

/// `POST /api/proposals`, JSON `{"kind", "on", "proposal": {...}, "preview": false}`: answers
/// `{"added": bool, "preview"}` (false: an open proposal with the same key is there
/// already). 400 when it doesn't fit the library (an alias the artist has already, nothing
/// new for a lost song…); 403 without the permissions its kind needs; 409 with `code`
/// `already_held` or `already_lost` (and that track's or lost song's `id`) when one of a
/// lost song proposal's sources is another's: then it's a duplicate, to merge.
pub async fn propose(State(state): State<AppState>, user: CurrentUser, Json(body): Json<Propose>) -> Result<Json<serde_json::Value>, AppError> {
    let proposal = Proposal::parse(body.kind, body.proposal).map_err(|e| AppError::BadRequest(format!("`proposal` isn't a {} proposal: {e}", body.kind.as_str())))?;
    let mut tx = state.db(&user).await?;
    let added = match db::proposals::propose(&mut tx, may(&user), body.on, &proposal).await? {
        Ok(added) => added,
        Err(known) => {
            let code = match known {
                db::lost_songs::Known::AlreadyHeld { .. } => "already_held",
                db::lost_songs::Known::AlreadyLost { .. } => "already_lost",
            };
            return Err(AppError::Known { code, message: known.message(), id: known.id() });
        }
    };
    if body.preview {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(Json(serde_json::json!({ "added": added, "preview": body.preview })))
}

#[derive(Debug, Deserialize)]
pub struct ListParams {
    kind: Option<Kind>,
    #[serde(default)]
    resolved: bool,
    artist: Option<Uuid>,
    album: Option<Uuid>,
    lost_song: Option<Uuid>,
    platform: Option<String>,
    account: Option<String>,
    before: Option<Uuid>,
    limit: Option<i64>,
}

/// `GET /api/proposals?kind=&resolved=false&artist=&album=&lost_song=&platform=&account=&before=&limit=`:
/// newest first, `limit` (200 by default, at most 1000) at a time; `before=<id>` gives the
/// page after that id. Settled ones (`resolved`) carry their `resolution`: a rejection's
/// says why. `artist`: proposals on that artist, album proposals on its albums, and lost
/// song proposals on its lost songs.
pub async fn list(State(state): State<AppState>, user: CurrentUser, Query(params): Query<ListParams>) -> Result<Json<Vec<Listed>>, AppError> {
    let limit = params.limit.unwrap_or(200).clamp(1, 1000);
    let account = match (params.platform.as_deref(), params.account.as_deref()) {
        (Some(platform), Some(account)) => Some((platform, account)),
        (None, None) => None,
        _ => return Err(AppError::BadRequest("`platform` and `account` go together".into())),
    };
    let mut tx = state.db(&user).await?;
    let filter = Filter {
        kind: params.kind,
        resolved: params.resolved,
        artist: params.artist,
        album: params.album,
        extra: params.lost_song,
        account,
        before: params.before,
    };
    Ok(Json(db::proposals::list(&mut tx, &filter, limit).await?))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Adopt {
    preview: bool,
}

/// `POST /api/proposals/{id}/adopt`, JSON `{"preview": false}` (optional): answers what
/// adopting it did (its `id` and `kind`, and what's particular to the kind). 409 (stale)
/// when what it changes was changed since it was proposed; 400 when it no longer fits.
pub async fn adopt(State(state): State<AppState>, user: CurrentUser, Path(id): Path<Uuid>, body: Option<Json<Adopt>>) -> Result<Json<Adopted>, AppError> {
    let options = body.map(|Json(b)| b).unwrap_or_default();
    let mut tx = state.db(&user).await?;
    let adopted = db::proposals::adopt(&mut tx, id, may(&user)).await?.ok_or(AppError::NotFound)?;
    if options.preview {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(Json(adopted))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdoptMany {
    ids: Vec<Uuid>,
    #[serde(default)]
    preview: bool,
}

/// `POST /api/proposals/adopt`, JSON `{"ids": [...], "preview": false}`: each as adopting it
/// alone would, answering `adopted`, `stale` (left open: changed since), `refused` (left
/// open, with `code` and `message`) and `missing` (not an open proposal the user can see).
pub async fn adopt_many(State(state): State<AppState>, user: CurrentUser, Json(body): Json<AdoptMany>) -> Result<Json<AdoptedMany>, AppError> {
    if body.ids.len() > MANY_LIMIT {
        return Err(AppError::BadRequest(format!("at most {MANY_LIMIT} at once")));
    }
    let mut tx = state.db(&user).await?;
    let done = db::proposals::adopt_many(&mut tx, &body.ids, may(&user), super::failure).await?;
    if body.preview {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(Json(done))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Resolve {
    /// Why it's rejected: the tool reads it before proposing about the same thing again.
    resolution: String,
}

fn resolution(given: &str) -> &str {
    if given.trim().is_empty() { "rejected" } else { given.trim() }
}

/// `POST /api/proposals/{id}/resolve`, JSON `{"resolution": "..."}`: rejects it.
pub async fn resolve(State(state): State<AppState>, user: CurrentUser, Path(id): Path<Uuid>, body: Option<Json<Resolve>>) -> Result<Json<serde_json::Value>, AppError> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let resolution = resolution(&body.resolution);
    let mut tx = state.db(&user).await?;
    if !db::proposals::resolve(&mut tx, id, resolution).await? {
        return Err(AppError::NotFound);
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({ "id": id, "resolution": resolution })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveMany {
    ids: Vec<Uuid>,
    #[serde(default)]
    resolution: String,
}

/// `POST /api/proposals/resolve`, JSON `{"ids": [...], "resolution": "..."}`: rejects each
/// that's open, answering `resolved` (those it rejected) and `missing` (not an open proposal
/// the user can see).
pub async fn resolve_many(State(state): State<AppState>, user: CurrentUser, Json(body): Json<ResolveMany>) -> Result<Json<serde_json::Value>, AppError> {
    if body.ids.len() > MANY_LIMIT {
        return Err(AppError::BadRequest(format!("at most {MANY_LIMIT} at once")));
    }
    let resolution = resolution(&body.resolution);
    let mut tx = state.db(&user).await?;
    let resolved = db::proposals::resolve_many(&mut tx, &body.ids, resolution).await?;
    tx.commit().await?;
    let missing: Vec<Uuid> = body.ids.iter().copied().filter(|id| !resolved.contains(id)).collect();
    Ok(Json(serde_json::json!({ "resolved": resolved, "missing": missing, "resolution": resolution })))
}
