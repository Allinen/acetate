//! Share links.
//!
//! Managing shares (`/api/shares`) needs the `share` permission. Opening one
//! (`/api/share/{token}/...`) needs nothing but the token: these routes are public, and
//! only ever show what the share opens up. The web UI's page for a link is `/s/{token}`.
//!
//! What a link plays it also gives as a download: the same file (a transcoded copy, or the
//! original if the link gives it), named and with the library's tags written in, and a
//! shared album as one zip.

use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::media::{self, AudioBlob, serve_audio, serve_blob};
use super::{AppError, AppState};
use crate::auth::{self, CurrentUser, Permission};
use crate::db;
use crate::db::shares::{ActiveShare, ShareInfo, SharedAlbum, SharedTrack};
use crate::model::sources::SourceOwner;
use crate::storage::tagged::TrackTags;

// ---- Managing shares ----

#[derive(Debug, Deserialize)]
pub struct NewShare {
    /// What to share: exactly one of these.
    track_id: Option<Uuid>,
    album_id: Option<Uuid>,
    /// When the link stops working. Never, if left out.
    expires_at: Option<DateTime<Utc>>,
    /// Play the original files, not transcoded copies. Needs `download_original`.
    #[serde(default)]
    original: bool,
    /// The quality of the copies, in kbps: one of the server's (`GET /api/qualities`).
    /// The default if left out.
    kbps: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct CreatedShare {
    id: Uuid,
    /// Only returned now: the database just keeps its hash, so it can't be shown again.
    token: String,
    /// The link's path, e.g. `/s/3fa9...`.
    path: String,
}

/// `POST /api/shares`, JSON `{"track_id": "..."}` or `{"album_id": "..."}`, optionally
/// with `"expires_at": "2026-12-31T00:00:00Z"`, and `"original": true` to play the original
/// files instead of transcoded copies (only with `download_original`).
pub async fn create(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<NewShare>,
) -> Result<Json<CreatedShare>, AppError> {
    let owner = match (body.track_id, body.album_id) {
        (Some(id), None) => SourceOwner::Track(id),
        (None, Some(id)) => SourceOwner::Album(id),
        _ => {
            return Err(AppError::BadRequest(
                "give exactly one of `track_id` and `album_id`".to_string(),
            ));
        }
    };
    if body.expires_at.is_some_and(|at| at <= Utc::now()) {
        return Err(AppError::BadRequest("`expires_at` is in the past".to_string()));
    }

    if body.original && !user.has(Permission::DownloadOriginal) {
        return Err(AppError::Forbidden(
            "sharing the original file needs the download_original permission: a share link without it plays a transcoded copy".to_string(),
        ));
    }

    if let Some(kbps) = body.kbps {
        state.transcodes.pick(Some(kbps)).map_err(AppError::BadRequest)?;
    }

    let mut tx = state.db(&user).await?;
    // You can only share what you can see (the lookup goes through row-level security).
    if !db::sources::owner_exists(&mut tx, owner).await? {
        return Err(AppError::NotFound);
    }
    let token = auth::new_token();
    let id = db::shares::create(
        &mut tx,
        &auth::token_hash(&token),
        body.track_id,
        body.album_id,
        body.expires_at,
        body.original,
        body.kbps.map(|k| k as i32),
    )
    .await?;
    tx.commit().await?;

    Ok(Json(CreatedShare {
        id,
        path: format!("/s/{token}"),
        token,
    }))
}

/// `GET /api/shares`: your shares (admins: everyone's), newest first.
pub async fn list(
    State(state): State<AppState>,
    user: CurrentUser,
) -> Result<Json<Vec<ShareInfo>>, AppError> {
    let mut tx = state.db(&user).await?;
    let only_by = if user.has(Permission::Admin) { None } else { user.id() };
    Ok(Json(db::shares::list(&mut tx, only_by).await?))
}

/// `DELETE /api/shares/{id}`: revokes a share of yours (admins: anyone's). The link stops
/// working immediately.
pub async fn revoke(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    let mut tx = state.db(&user).await?;
    let only_by = if user.has(Permission::Admin) { None } else { user.id() };
    if !db::shares::revoke(&mut tx, id, only_by).await? {
        return Err(AppError::NotFound);
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- Opening a share (public) ----

#[derive(Debug, Serialize)]
pub struct SharedView {
    /// "track" or "album".
    kind: &'static str,
    title: String,
    artist: String,
    cover_id: Option<Uuid>,
    /// The link plays (and downloads) the stored files as they are (the share's `original`),
    /// not Opus copies at `kbps`. Not the same as og files: those are marked per track.
    original: bool,
    /// The copies' bitrate; none with `original`.
    kbps: Option<u32>,
    /// For a track share, just that track.
    tracks: Vec<SharedTrack>,
}

/// `GET /api/share/{token}`: what the link shows. 404 if the link doesn't work (unknown,
/// revoked or expired), without saying which.
pub async fn view(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Json<SharedView>, AppError> {
    let share = find(&state, &token).await?;
    let kbps = (!share.original).then(|| copy_kbps(&state, &share)).transpose()?;
    let mut tx = db::begin_share(&state.pool, share.id).await?;
    let tracks = db::shares::tracks(&mut tx, &share).await?;
    let cover_id = tracks.iter().find_map(|t| t.cover_id);

    let view = match (share.track_id, share.album_id) {
        (Some(_), _) => {
            let Some(track) = tracks.first() else {
                return Err(AppError::NotFound);
            };
            SharedView {
                kind: "track",
                title: track.title.clone(),
                artist: track.artist_display.clone(),
                cover_id,
                original: share.original,
                kbps,
                tracks,
            }
        }
        (None, Some(album_id)) => {
            let album = db::shares::album(&mut tx, album_id)
                .await?
                .ok_or(AppError::NotFound)?;
            SharedView {
                kind: "album",
                title: album.title,
                artist: album.artist,
                // The album's own cover, else the first track's.
                cover_id: album.cover_id.or(cover_id),
                original: share.original,
                kbps,
                tracks,
            }
        }
        // The schema guarantees one of the two.
        (None, None) => return Err(AppError::NotFound),
    };
    Ok(Json(view))
}

/// `GET /api/share/{token}/tracks/{track_id}/stream`: a shared track's current file: a
/// transcoded copy, or the original if the link gives it (`ActiveShare::original`).
pub async fn stream(
    State(state): State<AppState>,
    Path((token, track_id)): Path<(String, Uuid)>,
    request: Request,
) -> Result<Response, AppError> {
    let share = find(&state, &token).await?;
    let mut tx = db::begin_share(&state.pool, share.id).await?;
    let file = db::shares::file(&mut tx, &share, track_id).await?;
    drop(tx);
    let file = file.ok_or(AppError::NotFound)?;
    let blob = AudioBlob { sha256: file.sha256, container: file.container, codec: file.codec };
    let kbps = copy_kbps(&state, &share)?;
    serve_audio(&state, &blob, share.original, kbps, request).await
}

/// The bitrate of a share's copies. A quality the server doesn't make anymore (its admin
/// changed the list): the default.
fn copy_kbps(state: &AppState, share: &ActiveShare) -> Result<u32, AppError> {
    state.transcodes.pick(share.kbps.map(|k| k as u32)).or_else(|_| state.transcodes.pick(None)).map_err(AppError::BadRequest)
}

/// `GET /api/share/{token}/covers/{cover_id}`: a cover of a shared track or album.
pub async fn cover(
    State(state): State<AppState>,
    Path((token, cover_id)): Path<(String, Uuid)>,
    request: Request,
) -> Result<Response, AppError> {
    let share = find(&state, &token).await?;
    let mut tx = db::begin_share(&state.pool, share.id).await?;
    let cover = db::shares::cover(&mut tx, &share, cover_id).await?;
    drop(tx);
    let cover = cover.ok_or(AppError::NotFound)?;
    let mime = super::media::image_mime(cover.mime.as_deref());
    serve_blob(state.store.path_for(&cover.sha256).await, &mime, request).await
}

/// `GET /api/share/{token}/download`: everything the link shares, to keep: a track's file,
/// or a zip of an album's (see `download_track`).
pub async fn download(
    State(state): State<AppState>,
    Path(token): Path<String>,
    request: Request,
) -> Result<Response, AppError> {
    let share = find(&state, &token).await?;
    if share.album_id.is_none() {
        return send_track(&state, &share, share.track_id, request).await;
    }

    // Packing an album reads (and may first transcode) all of it: only a few at once, so
    // links opened by many can't keep the server busy with nothing else.
    static PACKING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let _turn = PACKING.acquire().await.map_err(|e| AppError::Internal(e.into()))?;

    let (parts, covers, album) = gather(&state, &share, None).await?;
    let album = album.ok_or(AppError::NotFound)?;
    let name = format!("{}.zip", media::safe_file_name(&format!("{} - {}", album.artist, album.title)));
    let store = state.store.clone();
    let zip = tokio::task::spawn_blocking(move || pack(&store, &parts, &covers))
        .await
        .map_err(|e| AppError::Internal(e.into()))?
        .map_err(AppError::Internal)?;
    let response = serve_blob(zip.path().to_path_buf(), &"application/zip".parse().expect("a mime type"), request).await?;
    // (On Linux an open file lives on until it's sent.)
    drop(zip);
    Ok(media::attach(response, &name))
}

/// `GET /api/share/{token}/tracks/{track_id}/download`: one of the link's tracks, to keep:
/// the file it plays, named "Artist - Title.ext", with the track's title, artists, cover
/// (and for an album share, the album and its numbers) written into its tags.
pub async fn download_track(
    State(state): State<AppState>,
    Path((token, track_id)): Path<(String, Uuid)>,
    request: Request,
) -> Result<Response, AppError> {
    let share = find(&state, &token).await?;
    send_track(&state, &share, Some(track_id), request).await
}

async fn send_track(state: &AppState, share: &ActiveShare, track_id: Option<Uuid>, request: Request) -> Result<Response, AppError> {
    let track_id = track_id.ok_or(AppError::NotFound)?;
    let (mut parts, covers, _) = gather(state, share, Some(track_id)).await?;
    let part = parts.pop().ok_or(AppError::NotFound)?;
    let name = part.name.clone();
    let mime = part.mime.clone();
    let store = state.store.clone();
    let (path, copy) = tokio::task::spawn_blocking(move || {
        let copy = tag(&store, &part, &covers);
        (part.source, copy)
    })
    .await
    .map_err(|e| AppError::Internal(e.into()))?;
    let response = serve_blob(copy.as_ref().map_or(path, |c| c.path().to_path_buf()), &mime, request).await?;
    drop(copy);
    Ok(media::attach(response, &name))
}

/// One file of a share's download, before its tags are written.
struct Part {
    /// The file the link plays: the stored original, or its transcoded copy.
    source: std::path::PathBuf,
    mime: mime::Mime,
    /// "Artist - Title.ext".
    name: String,
    /// The number it's filed under in an album's zip: "03", or "2-03" on a set of discs.
    number: String,
    tags: TrackTags,
    /// The blob of the cover that goes into its tags (bytes in `Covers`).
    cover: Option<String>,
}

/// Cover bytes and content type, by blob: an album's tracks mostly share one.
type Covers = std::collections::HashMap<String, (Vec<u8>, Option<String>)>;

/// The share's tracks (or just `only`, if it's one of them) as download parts, with their
/// covers, and the album for an album share.
async fn gather(state: &AppState, share: &ActiveShare, only: Option<Uuid>) -> Result<(Vec<Part>, Covers, Option<SharedAlbum>), AppError> {
    let kbps = copy_kbps(state, share)?;
    let mut tx = db::begin_share(&state.pool, share.id).await?;
    let mut tracks = db::shares::tracks(&mut tx, share).await?;
    let album = match share.album_id {
        Some(id) => db::shares::album(&mut tx, id).await?,
        None => None,
    };
    let several_discs = tracks.iter().any(|t| t.disc_number.is_some_and(|d| d > 1));
    let numbers: Vec<String> = tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let number = format!("{:02}", t.track_number.map_or(i + 1, |n| n.max(0) as usize));
            match t.disc_number {
                Some(disc) if several_discs => format!("{disc}-{number}"),
                _ => number,
            }
        })
        .collect();
    let mut tracks: Vec<(SharedTrack, String)> = tracks.drain(..).zip(numbers).collect();
    if let Some(only) = only {
        tracks.retain(|(t, _)| t.id == only);
    }

    let mut files = Vec::new();
    let mut cover_rows = std::collections::HashMap::new();
    for (track, number) in tracks {
        let file = db::shares::file(&mut tx, share, track.id).await?.ok_or(AppError::NotFound)?;
        // The track's own cover, else the album's.
        let cover_id = track.cover_id.or(album.as_ref().and_then(|a| a.cover_id));
        let cover = match cover_id {
            Some(id) if !cover_rows.contains_key(&id) => db::shares::cover(&mut tx, share, id).await?,
            _ => None,
        };
        if let (Some(id), Some(cover)) = (cover_id, cover) {
            cover_rows.insert(id, cover);
        }
        files.push((track, number, file, cover_id));
    }
    // Done with the database: don't hold a connection while files are transcoded.
    drop(tx);

    let mut covers = Covers::new();
    for cover in cover_rows.values() {
        match tokio::fs::read(state.store.path_for(&cover.sha256).await).await {
            Ok(bytes) => {
                covers.insert(cover.sha256.clone(), (bytes, cover.mime.clone()));
            }
            Err(err) => {
                tracing::warn!("share download: skipping unreadable cover {}: {err}", cover.sha256);
            }
        }
    }

    let mut parts = Vec::new();
    for (track, number, file, cover_id) in files {
        let original = state.store.path_for(&file.sha256).await;
        if !tokio::fs::try_exists(&original).await.unwrap_or(false) {
            return Err(AppError::Gone(format!("the audio of \"{}\" is gone from this server", track.title)));
        }
        let (source, mime, extension) = if share.original {
            let extension = media::file_extension(file.container.as_deref(), file.codec.as_deref(), &file.file_name);
            (original, media::audio_mime(file.container.as_deref(), file.codec.as_deref()), extension)
        } else {
            (media::transcoded(state, &original, &file.sha256, kbps).await?, state.transcodes.mime(), Some("opus".to_string()))
        };
        let tags = TrackTags {
            title: track.title.clone(),
            artist: track.artist_display.clone(),
            album: album.as_ref().map(|a| a.title.clone()),
            album_artist: album.as_ref().map(|a| a.artist.clone()).filter(|a| !a.is_empty()),
            track_number: track.track_number.and_then(|n| u32::try_from(n).ok()),
            disc_number: track.disc_number.and_then(|n| u32::try_from(n).ok()),
            ..Default::default()
        };
        parts.push(Part {
            source,
            mime,
            name: media::download_name(&track.artist_display, &track.title, extension.as_deref()),
            number,
            tags,
            cover: cover_id.and_then(|id| cover_rows.get(&id)).map(|c| c.sha256.clone()),
        });
    }
    Ok((parts, covers, album))
}

/// A copy of `part` with its tags written in. None if they can't be written (a file
/// lofty can't handle): then the file goes out as it is. Blocking.
fn tag(store: &crate::storage::BlobStore, part: &Part, covers: &Covers) -> Option<tempfile::NamedTempFile> {
    let tags = TrackTags { cover: part.cover.as_ref().and_then(|sha| covers.get(sha)).cloned(), ..part.tags.clone() };
    media::tagged_copy(store, &part.source, &part.name, &tags)
        .inspect_err(|err| tracing::warn!("share download: couldn't tag {}, sending it untagged: {err:#}", part.name))
        .ok()
}

/// A zip of the parts, each tagged, filed as "03 Artist - Title.ext". Stored, not
/// compressed: audio doesn't get smaller. Blocking.
fn pack(store: &crate::storage::BlobStore, parts: &[Part], covers: &Covers) -> anyhow::Result<tempfile::NamedTempFile> {
    use chrono::{Datelike, Timelike};
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    let zip_file = store.temp_file(".zip")?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(zip_file.reopen()?));
    let now = chrono::Utc::now();
    let modified = zip::DateTime::from_date_and_time(now.year() as u16, now.month() as u8, now.day() as u8, now.hour() as u8, now.minute() as u8, now.second() as u8)
        .unwrap_or_default();
    let mut used = std::collections::HashSet::new();
    for part in parts {
        let copy = tag(store, part, covers);
        let path = copy.as_ref().map_or(part.source.clone(), |c| c.path().to_path_buf());
        let mut file = std::fs::File::open(&path)?;
        let size = file.metadata()?.len();

        let stem = format!("{} {}", part.number, std::path::Path::new(&part.name).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default());
        let extension = std::path::Path::new(&part.name).extension().map(|e| e.to_string_lossy().to_string());
        let mut entry = media::with_extension(&stem, extension.as_deref());
        // Two tracks can have the same name: the zip can't.
        let mut n = 2;
        while !used.insert(entry.to_lowercase()) {
            entry = media::with_extension(&format!("{stem} ({n})"), extension.as_deref());
            n += 1;
        }
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .last_modified_time(modified)
            .large_file(size >= u64::from(u32::MAX));
        zip.start_file(entry, options)?;
        std::io::copy(&mut file, &mut zip)?;
    }
    zip.finish()?.flush()?;
    Ok(zip_file)
}

async fn find(state: &AppState, token: &str) -> Result<ActiveShare, AppError> {
    db::shares::find_active(&state.pool, &auth::token_hash(token))
        .await?
        .ok_or(AppError::NotFound)
}
