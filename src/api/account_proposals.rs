//! Account proposals (see `db::account_proposals`): a tool proposes, a person adopts or
//! rejects on the Review page. Proposing and adopting need `edit_metadata` and
//! `edit_sources`: adopting changes an artist's sources and a grouping's tracks.

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use uuid::Uuid;

use super::{AppError, AppState};
use crate::auth::CurrentUser;
use crate::db;
use crate::db::account_proposals::{Adopted, AdoptedMany, Filter, Listed, Proposal};

const ADOPT_LIMIT: usize = 500;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Propose {
    proposal: Proposal,
    /// Check it, keep nothing.
    #[serde(default)]
    preview: bool,
}

/// `POST /api/artists/{id}/account-proposals`, JSON `{"proposal": {...}, "preview": false}`:
/// answers `{"added": bool}` (false: an open proposal with the same key is there already).
/// 400 when it doesn't fit the library (the artist doesn't hold an account it would move…).
pub async fn propose(State(state): State<AppState>, user: CurrentUser, Path(artist): Path<Uuid>, Json(body): Json<Propose>) -> Result<Json<serde_json::Value>, AppError> {
    proposed(state, user, Some(artist), body).await
}

/// `POST /api/account-proposals`, JSON as above: a proposal on no artist, which is a
/// `group` (an account nobody holds goes to a grouping).
pub async fn propose_unheld(State(state): State<AppState>, user: CurrentUser, Json(body): Json<Propose>) -> Result<Json<serde_json::Value>, AppError> {
    proposed(state, user, None, body).await
}

async fn proposed(state: AppState, user: CurrentUser, artist: Option<Uuid>, body: Propose) -> Result<Json<serde_json::Value>, AppError> {
    let mut tx = state.db(&user).await?;
    let added = db::account_proposals::propose(&mut tx, artist, &body.proposal).await?;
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
    platform: Option<String>,
    account: Option<String>,
    limit: Option<i64>,
}

/// `GET /api/account-proposals?resolved=false&artist=...&platform=soundcloud&account=123`:
/// newest first. Settled ones (`resolved`) carry their `resolution`: a rejection's says why.
pub async fn list(State(state): State<AppState>, user: CurrentUser, Query(params): Query<ListParams>) -> Result<Json<Vec<Listed>>, AppError> {
    let limit = params.limit.unwrap_or(200).clamp(1, 1000);
    let account = match (params.platform.as_deref(), params.account.as_deref()) {
        (Some(platform), Some(account)) => Some((platform, account)),
        (None, None) => None,
        _ => return Err(AppError::BadRequest("`platform` and `account` go together".into())),
    };
    let mut tx = state.db(&user).await?;
    let filter = Filter { resolved: params.resolved, artist: params.artist, account };
    Ok(Json(db::account_proposals::list(&mut tx, &filter, limit).await?))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Adopt {
    preview: bool,
}

/// `POST /api/account-proposals/{id}/adopt`, JSON `{"preview": false}` (optional).
pub async fn adopt(State(state): State<AppState>, user: CurrentUser, Path(id): Path<Uuid>, body: Option<Json<Adopt>>) -> Result<Json<Adopted>, AppError> {
    let options = body.map(|Json(b)| b).unwrap_or_default();
    let mut tx = state.db(&user).await?;
    let adopted = db::account_proposals::adopt(&mut tx, id).await?;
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

/// `POST /api/account-proposals/adopt`, JSON `{"ids": [...], "preview": false}`: each as
/// adopting it alone would; the refused ones stay open, with why.
pub async fn adopt_many(State(state): State<AppState>, user: CurrentUser, Json(body): Json<AdoptMany>) -> Result<Json<AdoptedMany>, AppError> {
    if body.ids.len() > ADOPT_LIMIT {
        return Err(AppError::BadRequest(format!("at most {ADOPT_LIMIT} at once")));
    }
    let mut tx = state.db(&user).await?;
    let done = db::account_proposals::adopt_many(&mut tx, &body.ids).await?;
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
    /// Why it's rejected: the tool reads it before proposing about the account again.
    resolution: String,
}

/// `POST /api/account-proposals/{id}/resolve`, JSON `{"resolution": "..."}`: rejects it.
pub async fn resolve(State(state): State<AppState>, user: CurrentUser, Path(id): Path<Uuid>, body: Option<Json<Resolve>>) -> Result<Json<serde_json::Value>, AppError> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let resolution = if body.resolution.trim().is_empty() { "rejected" } else { body.resolution.trim() };
    let mut tx = state.db(&user).await?;
    if !db::account_proposals::resolve(&mut tx, id, resolution).await? {
        return Err(AppError::NotFound);
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({ "id": id, "resolution": resolution })))
}
