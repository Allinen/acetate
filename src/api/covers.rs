//! Managing covers of tracks and albums (`edit_metadata`): upload, copy, reorder, trash.
//! Showing one is `media::cover`.

use axum::Json;
use axum::extract::{Multipart, Path, State};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{AppError, AppState};
use crate::auth::CurrentUser;
use crate::db;
use crate::db::covers::{CoverOwner, NewCover};
use crate::model::sources::SourceOwner;

/// Largest cover image accepted. Was 20 MiB until a 3000×3000 JPEG of mostly noise came
/// in at 25 MB: a full-resolution cover can be that big without being unreasonable. Decoding
/// one for the smaller copies is limited separately, by pixels (`storage::images`).
pub const MAX_COVER_BYTES: usize = 50 * 1024 * 1024;

#[derive(Debug, Serialize)]
pub struct AddedCover {
    id: Uuid,
}

/// `POST /api/tracks/{id}/covers`, multipart with one image file (JPEG, PNG, WebP or GIF).
pub async fn upload_to_track(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    multipart: Multipart,
) -> Result<Json<AddedCover>, AppError> {
    upload(state, user, CoverOwner::Track(id), multipart).await
}

/// `POST /api/albums/{id}/covers`, like for a track.
pub async fn upload_to_album(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    multipart: Multipart,
) -> Result<Json<AddedCover>, AppError> {
    upload(state, user, CoverOwner::Album(id), multipart).await
}

async fn upload(
    state: AppState,
    user: CurrentUser,
    owner: CoverOwner,
    mut multipart: Multipart,
) -> Result<Json<AddedCover>, AppError> {
    let bad_request = |err: axum::extract::multipart::MultipartError| AppError::BadRequest(err.to_string());
    let mut bytes = None;
    let mut description = None;
    while let Some(field) = multipart.next_field().await.map_err(bad_request)? {
        if field.name() == Some("description") {
            let text = field.text().await.map_err(bad_request)?;
            description = Some(text);
        } else if bytes.is_none() {
            bytes = Some(field.bytes().await.map_err(bad_request)?);
        }
    }
    let Some(bytes) = bytes else {
        return Err(AppError::BadRequest("send the image as a file field".to_string()));
    };

    // What it is, from the bytes themselves (not the filename or the content type the
    // client claims).
    let Some(image) = crate::model::image_info(&bytes) else {
        return Err(AppError::BadRequest(
            "not a JPEG, PNG, WebP or GIF image".to_string(),
        ));
    };

    // Check the owner before storing anything.
    let mut tx = state.db(&user).await?;
    let exists = match owner {
        CoverOwner::Track(id) => db::sources::owner_exists(&mut tx, SourceOwner::Track(id)).await?,
        CoverOwner::Album(id) => db::sources::owner_exists(&mut tx, SourceOwner::Album(id)).await?,
    };
    if !exists {
        return Err(AppError::NotFound);
    }

    let sha256 = state.store.put_bytes(&bytes).await?;
    db::blobs::register(&mut tx, &sha256, state.store.default_volume(), Some(bytes.len() as i64)).await?;
    let cover = NewCover {
        blob_sha256: &sha256,
        mime: Some(image.mime),
        width: image.width,
        height: image.height,
        source: "upload",
        description: description.as_deref(),
    };
    let id = db::covers::add(&mut tx, owner, &cover).await?;
    tx.commit().await?;
    Ok(Json(AddedCover { id }))
}

#[derive(Debug, Serialize)]
pub struct StagedCover {
    blob_sha256: String,
    width: Option<i32>,
    height: Option<i32>,
}

/// `POST /api/covers/staged`, multipart with one image file: stores it as an image the
/// user may make covers of with `POST /api/tracks/edit` (by its hash), without making one
/// yet. Shown at `GET /api/images/{hash}` to them alone until then.
pub async fn stage(State(state): State<AppState>, user: CurrentUser, mut multipart: Multipart) -> Result<Json<StagedCover>, AppError> {
    let bad_request = |err: axum::extract::multipart::MultipartError| AppError::BadRequest(err.to_string());
    let Some(field) = multipart.next_field().await.map_err(bad_request)? else {
        return Err(AppError::BadRequest("send the image as a file field".to_string()));
    };
    let bytes = field.bytes().await.map_err(bad_request)?;
    let Some(image) = crate::model::image_info(&bytes) else {
        return Err(AppError::BadRequest("not a JPEG, PNG, WebP or GIF image".to_string()));
    };
    let sha256 = state.store.put_bytes(&bytes).await?;
    let mut tx = state.db(&user).await?;
    db::blobs::register(&mut tx, &sha256, state.store.default_volume(), Some(bytes.len() as i64)).await?;
    db::covers::stage(&mut tx, &sha256, Some(image.mime), image.width, image.height).await?;
    tx.commit().await?;
    Ok(Json(StagedCover { blob_sha256: sha256, width: image.width, height: image.height }))
}

#[derive(Debug, Deserialize)]
pub struct CopyCover {
    cover_id: Uuid,
    #[serde(default)]
    description: Option<String>,
}

/// `POST /api/tracks/{id}/covers/copy`, JSON `{"cover_id": "...", "description": "..."}`:
/// adds a copy of another cover (same image) to this track.
pub async fn copy_to_track(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(body): Json<CopyCover>,
) -> Result<Json<AddedCover>, AppError> {
    copy(state, user, CoverOwner::Track(id), body.cover_id, body.description.as_deref()).await
}

/// `POST /api/albums/{id}/covers/copy`, e.g. to use one of its tracks' covers.
pub async fn copy_to_album(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(body): Json<CopyCover>,
) -> Result<Json<AddedCover>, AppError> {
    copy(state, user, CoverOwner::Album(id), body.cover_id, body.description.as_deref()).await
}

async fn copy(
    state: AppState,
    user: CurrentUser,
    owner: CoverOwner,
    cover_id: Uuid,
    description: Option<&str>,
) -> Result<Json<AddedCover>, AppError> {
    let mut tx = state.db(&user).await?;
    let id = db::covers::copy_with_description(&mut tx, owner, cover_id, description).await?;
    tx.commit().await?;
    Ok(Json(AddedCover { id }))
}

#[derive(Debug, Deserialize)]
pub struct Order {
    cover_ids: Vec<Uuid>,
}

/// `PUT /api/tracks/{id}/covers/order`, JSON `{"cover_ids": [...]}`: all its covers, the
/// main one first.
pub async fn order_track(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(body): Json<Order>,
) -> Result<Json<serde_json::Value>, AppError> {
    order(state, user, CoverOwner::Track(id), &body.cover_ids).await
}

/// `PUT /api/albums/{id}/covers/order`, like for a track.
pub async fn order_album(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(body): Json<Order>,
) -> Result<Json<serde_json::Value>, AppError> {
    order(state, user, CoverOwner::Album(id), &body.cover_ids).await
}

async fn order(state: AppState, user: CurrentUser, owner: CoverOwner, ids: &[Uuid]) -> Result<Json<serde_json::Value>, AppError> {
    let mut tx = state.db(&user).await?;
    db::covers::set_order(&mut tx, owner, ids).await?;
    tx.commit().await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateCover {
    #[serde(default)]
    description: Option<String>,
}

/// `PATCH /api/covers/{id}`, JSON `{"description": "..."}`: sets or clears a cover's
/// optional description (empty string clears it).
pub async fn update(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateCover>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut tx = state.db(&user).await?;
    if !db::covers::set_description(&mut tx, id, body.description.as_deref()).await? {
        return Err(AppError::NotFound);
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// `DELETE /api/covers/{id}`: moves it to the trash (see `api::trash`).
pub async fn trash(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut tx = state.db(&user).await?;
    if !db::covers::trash(&mut tx, id).await? {
        return Err(AppError::NotFound);
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({ "trashed": id })))
}

/// `POST /api/albums/{id}/covers/apply-to-tracks`, JSON `{"cover_id": "..."}`: adds the
/// cover to every track of the album that doesn't have that image yet (see
/// `db::covers::apply_to_album_tracks`).
pub async fn apply_to_album_tracks(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(album_id): Path<Uuid>,
    Json(body): Json<CopyCover>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut tx = state.db(&user).await?;
    if !db::sources::owner_exists(&mut tx, SourceOwner::Album(album_id)).await? {
        return Err(AppError::NotFound);
    }
    let (added, skipped) = db::covers::apply_to_album_tracks(&mut tx, album_id, body.cover_id).await?;
    tx.commit().await?;
    Ok(Json(serde_json::json!({ "added": added, "skipped": skipped })))
}

#[derive(Debug, Deserialize)]
pub struct DuplicatesQuery {
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
    #[serde(default)]
    match_kind: Option<String>,
    #[serde(default)]
    artist_id: Option<Uuid>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    sort: Option<String>,
}

/// `GET /api/covers/duplicates`: paginated open duplicate cover pairs visible to the user,
/// with image quality telemetry, usage counts, artists, comments, sources, and total open count.
pub async fn list_duplicates(
    State(state): State<AppState>,
    user: CurrentUser,
    axum::extract::Query(query): axum::extract::Query<DuplicatesQuery>,
) -> Result<Json<db::cover_duplicates::DuplicateCoversPage>, AppError> {
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let offset = query.offset.unwrap_or(0).max(0);
    let match_kind = match query.match_kind.as_deref() {
        Some("visual_duplicate") => Some("visual_duplicate"),
        Some("variant") => Some("variant"),
        _ => None,
    };
    let filter = db::cover_duplicates::ListOpenFilter {
        match_kind,
        artist_id: query.artist_id,
        artist: query.artist.as_deref(),
        q: query.q.as_deref(),
        sort_by_artist: query.sort.as_deref() == Some("artist"),
    };
    let mut tx = state.db(&user).await?;
    let page = db::cover_duplicates::list_open(&mut tx, limit, offset, &filter).await?;
    Ok(Json(page))
}

#[derive(Debug, Deserialize)]
pub struct MergeDuplicate {
    winner_sha256: String,
    #[serde(default)]
    description: Option<String>,
}

/// `POST /api/covers/duplicates/{id}/merge`, JSON `{"winner_sha256": "...", "description"?: "..."}`:
/// merges the losing cover blob into the winning one across all visible tracks/albums.
pub async fn merge_duplicate(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
    Json(body): Json<MergeDuplicate>,
) -> Result<Json<db::cover_duplicates::MergeCoverOutcome>, AppError> {
    let mut tx = state.db(&user).await?;
    let outcome = db::cover_duplicates::merge(&mut tx, id, &body.winner_sha256, body.description.as_deref()).await?;
    tx.commit().await?;
    Ok(Json(outcome))
}

/// `POST /api/covers/duplicates/{id}/dismiss`: marks a duplicate cover pair as not duplicates.
pub async fn dismiss_duplicate(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut tx = state.db(&user).await?;
    if !db::cover_duplicates::dismiss(&mut tx, id).await? {
        return Err(AppError::NotFound);
    }
    tx.commit().await?;
    Ok(Json(serde_json::json!({ "dismissed": id })))
}

const MAX_BULK_DUPLICATES: usize = 500;

#[derive(Debug, Deserialize)]
pub struct BulkMergeDuplicateItem {
    id: Uuid,
    #[serde(default)]
    winner_sha256: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct BulkMergeDuplicates {
    items: Vec<BulkMergeDuplicateItem>,
}

/// `POST /api/covers/duplicates/bulk-merge`, JSON `{"items": [{"id": "...", "winner_sha256"?: "...", "description"?: "..."}]}`:
/// merges multiple open duplicate cover pairs in a single transaction.
pub async fn bulk_merge_duplicates(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<BulkMergeDuplicates>,
) -> Result<Json<db::cover_duplicates::BulkMergeCoverOutcome>, AppError> {
    if body.items.is_empty() {
        return Err(AppError::BadRequest("items must not be empty".to_string()));
    }
    if body.items.len() > MAX_BULK_DUPLICATES {
        return Err(AppError::BadRequest(format!(
            "at most {MAX_BULK_DUPLICATES} pairs can be merged in one request"
        )));
    }
    let specs: Vec<db::cover_duplicates::BulkMergeSpec> = body
        .items
        .into_iter()
        .map(|i| db::cover_duplicates::BulkMergeSpec {
            id: i.id,
            winner_sha256: i.winner_sha256,
            description: i.description,
        })
        .collect();
    let mut tx = state.db(&user).await?;
    let outcome = db::cover_duplicates::bulk_merge(&mut tx, &specs).await?;
    tx.commit().await?;
    Ok(Json(outcome))
}

#[derive(Debug, Deserialize)]
pub struct BulkMergeAllDuplicates {
    mode: db::cover_duplicates::BulkMergeMode,
    #[serde(default)]
    match_kind: Option<String>,
    #[serde(default)]
    artist_id: Option<Uuid>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

/// `POST /api/covers/duplicates/bulk-merge-all`,
/// JSON `{"mode": "identical" | "recommended", "match_kind"?: ..., "artist_id"?: ..., "artist"?: ..., "q"?: ..., "dry_run"?: bool}`:
/// merges all open duplicate cover pairs matching the filter in a single transaction.
pub async fn bulk_merge_all_duplicates(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<BulkMergeAllDuplicates>,
) -> Result<Json<db::cover_duplicates::BulkMergeAllOutcome>, AppError> {
    let match_kind = match body.match_kind.as_deref() {
        Some("visual_duplicate") => Some("visual_duplicate"),
        Some("variant") => Some("variant"),
        _ => None,
    };
    let filter = db::cover_duplicates::ListOpenFilter {
        match_kind,
        artist_id: body.artist_id,
        artist: body.artist.as_deref(),
        q: body.q.as_deref(),
        sort_by_artist: false,
    };
    let mut tx = state.db(&user).await?;
    let outcome = db::cover_duplicates::bulk_merge_all(&mut tx, body.mode, &filter).await?;
    if body.dry_run {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(Json(outcome))
}

#[derive(Debug, Deserialize)]
pub struct BulkDismissDuplicates {
    ids: Vec<Uuid>,
}

/// `POST /api/covers/duplicates/bulk-dismiss`, JSON `{"ids": ["..."]}`:
/// marks multiple open duplicate cover pairs as not duplicates.
pub async fn bulk_dismiss_duplicates(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<BulkDismissDuplicates>,
) -> Result<Json<serde_json::Value>, AppError> {
    if body.ids.is_empty() {
        return Err(AppError::BadRequest("ids must not be empty".to_string()));
    }
    if body.ids.len() > MAX_BULK_DUPLICATES {
        return Err(AppError::BadRequest(format!(
            "at most {MAX_BULK_DUPLICATES} pairs can be dismissed in one request"
        )));
    }
    let mut tx = state.db(&user).await?;
    let dismissed = db::cover_duplicates::bulk_dismiss(&mut tx, &body.ids).await?;
    tx.commit().await?;
    Ok(Json(serde_json::json!({ "dismissed": dismissed })))
}
