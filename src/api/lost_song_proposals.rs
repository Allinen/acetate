//! Lost song proposals (see `db::lost_song_proposals`): a tool proposes, a person adopts or
//! rejects on the Review page. Proposing and adopting need `edit_metadata` and
//! `edit_sources`: adopting adds sources to a lost song and edits its facts.

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use uuid::Uuid;

use super::{AppError, AppState};
use crate::auth::CurrentUser;
use crate::db;
use crate::db::lost_song_proposals::{Adopted, AdoptedMany, Filter, Listed, Proposal};
use crate::db::lost_songs::Known;

const ADOPT_LIMIT: usize = 500;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Propose {
    proposal: Proposal,
    /// Check it, keep nothing.
    #[serde(default)]
    preview: bool,
}

/// `POST /api/lost-songs/{id}/proposals`, JSON `{"proposal": {...}, "preview": false}`:
/// answers `{"added": bool}` (false: an open proposal with the same key is there already).
/// 400 when there's nothing new in it, or the lost song isn't one anymore; 409 with `code`
/// `already_held` or `already_lost` (and that track's or lost song's `id`) when one of its
/// sources is another's: then it's a duplicate, to merge.
pub async fn propose(State(state): State<AppState>, user: CurrentUser, Path(extra): Path<Uuid>, Json(body): Json<Propose>) -> Result<Json<serde_json::Value>, AppError> {
    let mut tx = state.db(&user).await?;
    let added = match db::lost_song_proposals::propose(&mut tx, extra, &body.proposal).await? {
        Ok(added) => added,
        Err(known) => {
            let code = match known {
                Known::AlreadyHeld { .. } => "already_held",
                Known::AlreadyLost { .. } => "already_lost",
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
    #[serde(default)]
    resolved: bool,
    artist: Option<Uuid>,
    lost_song: Option<Uuid>,
    limit: Option<i64>,
}

/// `GET /api/lost-song-proposals?resolved=false&artist=...&lost_song=...`: newest first.
/// Settled ones (`resolved`) carry their `resolution`: a rejection's says why.
pub async fn list(State(state): State<AppState>, user: CurrentUser, Query(params): Query<ListParams>) -> Result<Json<Vec<Listed>>, AppError> {
    let limit = params.limit.unwrap_or(200).clamp(1, 1000);
    let mut tx = state.db(&user).await?;
    let filter = Filter { resolved: params.resolved, artist: params.artist, extra: params.lost_song };
    Ok(Json(db::lost_song_proposals::list(&mut tx, &filter, limit).await?))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Adopt {
    preview: bool,
}

/// `POST /api/lost-song-proposals/{id}/adopt`, JSON `{"preview": false}` (optional). 409
/// (stale) when the date or length it changes was changed since it was proposed.
pub async fn adopt(State(state): State<AppState>, user: CurrentUser, Path(id): Path<Uuid>, body: Option<Json<Adopt>>) -> Result<Json<Adopted>, AppError> {
    let options = body.map(|Json(b)| b).unwrap_or_default();
    let mut tx = state.db(&user).await?;
    let adopted = db::lost_song_proposals::adopt(&mut tx, id).await?;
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

/// `POST /api/lost-song-proposals/adopt`, JSON `{"ids": [...], "preview": false}`: each as
/// adopting it alone would; the refused ones stay open, with why.
pub async fn adopt_many(State(state): State<AppState>, user: CurrentUser, Json(body): Json<AdoptMany>) -> Result<Json<AdoptedMany>, AppError> {
    if body.ids.len() > ADOPT_LIMIT {
        return Err(AppError::BadRequest(format!("at most {ADOPT_LIMIT} at once")));
    }
    let mut tx = state.db(&user).await?;
    let done = db::lost_song_proposals::adopt_many(&mut tx, &body.ids).await?;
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
    /// Why it's rejected: the tool reads it before proposing about the lost song again.
    resolution: String,
}

/// `POST /api/lost-song-proposals/{id}/resolve`, JSON `{"resolution": "..."}`: rejects it.
pub async fn resolve(State(state): State<AppState>, user: CurrentUser, Path(id): Path<Uuid>, body: Option<Json<Resolve>>) -> Result<Json<serde_json::Value>, AppError> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let resolution = if body.resolution.trim().is_empty() { "rejected" } else { body.resolution.trim() };
    let mut tx = state.db(&user).await?;
    if !db::lost_song_proposals::resolve(&mut tx, id, resolution).await? {
        return Err(AppError::NotFound);
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({ "id": id, "resolution": resolution })))
}
