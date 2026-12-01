//! Artist proposals (see `db::artist_proposals`): a tool proposes, a person adopts or
//! rejects on the Review page. Proposing and adopting need `edit_metadata`, as editing and
//! merging an artist do.

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use uuid::Uuid;

use super::{AppError, AppState};
use crate::auth::CurrentUser;
use crate::db;
use crate::db::artist_proposals::{Adopted, AdoptedMany, Filter, Listed, Proposal};

const ADOPT_LIMIT: usize = 500;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Propose {
    proposal: Proposal,
    /// Check it, keep nothing.
    #[serde(default)]
    preview: bool,
}

/// `POST /api/artists/{id}/proposals`, JSON `{"proposal": {...}, "preview": false}`: answers
/// `{"added": bool}` (false: an open proposal with the same key is there already). 400 when
/// it doesn't fit the library (an alias the artist has already…).
pub async fn propose(State(state): State<AppState>, user: CurrentUser, Path(artist): Path<Uuid>, Json(body): Json<Propose>) -> Result<Json<serde_json::Value>, AppError> {
    let mut tx = state.db(&user).await?;
    let added = db::artist_proposals::propose(&mut tx, artist, &body.proposal).await?;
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
    limit: Option<i64>,
}

/// `GET /api/artist-proposals?resolved=false&artist=...`:
/// newest first. Settled ones (`resolved`) carry their `resolution`: a rejection's says why.
pub async fn list(State(state): State<AppState>, user: CurrentUser, Query(params): Query<ListParams>) -> Result<Json<Vec<Listed>>, AppError> {
    let limit = params.limit.unwrap_or(200).clamp(1, 1000);
    let mut tx = state.db(&user).await?;
    let filter = Filter { resolved: params.resolved, artist: params.artist };
    Ok(Json(db::artist_proposals::list(&mut tx, &filter, limit).await?))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Adopt {
    preview: bool,
}

/// `POST /api/artist-proposals/{id}/adopt`, JSON `{"preview": false}` (optional).
pub async fn adopt(State(state): State<AppState>, user: CurrentUser, Path(id): Path<Uuid>, body: Option<Json<Adopt>>) -> Result<Json<Adopted>, AppError> {
    let options = body.map(|Json(b)| b).unwrap_or_default();
    let mut tx = state.db(&user).await?;
    let adopted = db::artist_proposals::adopt(&mut tx, id).await?;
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

/// `POST /api/artist-proposals/adopt`, JSON `{"ids": [...], "preview": false}`: each as
/// adopting it alone would; the refused ones stay open, with why.
pub async fn adopt_many(State(state): State<AppState>, user: CurrentUser, Json(body): Json<AdoptMany>) -> Result<Json<AdoptedMany>, AppError> {
    if body.ids.len() > ADOPT_LIMIT {
        return Err(AppError::BadRequest(format!("at most {ADOPT_LIMIT} at once")));
    }
    let mut tx = state.db(&user).await?;
    let done = db::artist_proposals::adopt_many(&mut tx, &body.ids).await?;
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
    /// Why it's rejected: the tool reads it before proposing about the artist again.
    resolution: String,
}

/// `POST /api/artist-proposals/{id}/resolve`, JSON `{"resolution": "..."}`: rejects it.
pub async fn resolve(State(state): State<AppState>, user: CurrentUser, Path(id): Path<Uuid>, body: Option<Json<Resolve>>) -> Result<Json<serde_json::Value>, AppError> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let resolution = if body.resolution.trim().is_empty() { "rejected" } else { body.resolution.trim() };
    let mut tx = state.db(&user).await?;
    if !db::artist_proposals::resolve(&mut tx, id, resolution).await? {
        return Err(AppError::NotFound);
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({ "id": id, "resolution": resolution })))
}
