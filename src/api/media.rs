//! Serving stored blobs: audio files (with range requests, for seeking) and cover images.
//!
//! Audio goes out as the original file only to those allowed it (`download_original`), and
//! as a transcoded copy (Opus, see `storage::transcode`, with none of the original's tags)
//! to everyone else (`serve_audio`). Downloads are the
//! original with the track's current tags written in (`download`). Cover images may also be
//! asked for smaller (`?size=small|standard`: copies, see `storage::images`). Stored files
//! are never changed: tags and copies are made on the side.

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::response::{IntoResponse, Response};
use tower::ServiceExt;
use tower_http::services::ServeFile;
use uuid::Uuid;

use super::{AppError, AppState};
use crate::auth::{CurrentUser, Permission};

// Files and covers are found through the tracks they belong to, never on their own. So
// when row-level security hides a track, its files and covers are hidden too,
// and asking for them is a plain 404, the same as for an id that doesn't exist.

#[derive(Debug, serde::Deserialize)]
pub struct StreamQuery {
    /// `true`: a transcoded copy even if you're allowed the original (for a client that
    /// can't play the file, or wants less to download).
    transcode: Option<bool>,
    /// The quality of the copy, in kbps: one of the server's (`GET /api/qualities`). Asking
    /// for one means a copy even if you're allowed the original. Without it: the default.
    kbps: Option<u32>,
}

/// `GET /api/files/{id}/stream`: the file as stored if you have `download_original`
/// (unless `?transcode=true`), otherwise a transcoded copy. Supports `Range` requests, so
/// browsers can seek. Previous (replaced) files of a track need `view_history`.
pub async fn stream_file(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(file_id): Path<Uuid>,
    Query(query): Query<StreamQuery>,
    request: Request,
) -> Result<Response, AppError> {
    let mut tx = state.db(&user).await?;
    let file = sqlx::query!(
        r#"
        SELECT f.sha256, f.container, f.codec, f.purged_at,
               EXISTS (SELECT 1 FROM tracks t WHERE t.file_id = f.id) AS "is_current!",
               EXISTS (
                   SELECT 1 FROM track_file_history h
                   JOIN tracks t ON t.id = h.track_id
                   WHERE h.old_file_id = f.id
               ) AS "is_previous!"
        FROM files f
        WHERE f.id = $1
        "#,
        file_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    // Done with the database; don't hold a connection while the file is sent.
    drop(tx);

    let Some(file) = file else {
        return Err(AppError::NotFound);
    };
    let visible = file.is_current || (file.is_previous && user.has(Permission::ViewHistory));
    if !visible {
        return Err(AppError::NotFound);
    }

    if let Some(purged_at) = file.purged_at {
        return Err(AppError::Gone(format!(
            "this file was purged on {}: its record is kept, but the audio is gone",
            purged_at.format("%Y-%m-%d")
        )));
    }

    let blob = AudioBlob { sha256: file.sha256, container: file.container, codec: file.codec };
    let kbps = state.transcodes.pick(query.kbps).map_err(AppError::BadRequest)?;
    let original_allowed = user.has(Permission::DownloadOriginal) && !query.transcode.unwrap_or(false) && query.kbps.is_none();
    serve_audio(&state, &blob, original_allowed, kbps, request).await
}

async fn visible_file_sha256(state: &AppState, user: &CurrentUser, file_id: Uuid) -> Result<String, AppError> {
    let mut tx = state.db(user).await?;
    let file = sqlx::query!(
        r#"
        SELECT f.sha256, f.purged_at,
               EXISTS (SELECT 1 FROM tracks t WHERE t.file_id = f.id) AS "is_current!",
               EXISTS (
                   SELECT 1 FROM track_file_history h
                   JOIN tracks t ON t.id = h.track_id
                   WHERE h.old_file_id = f.id
               ) AS "is_previous!"
        FROM files f
        WHERE f.id = $1
        "#,
        file_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    drop(tx);

    let Some(file) = file else {
        return Err(AppError::NotFound);
    };
    let visible = file.is_current || (file.is_previous && user.has(Permission::ViewHistory));
    if !visible {
        return Err(AppError::NotFound);
    }
    if let Some(purged_at) = file.purged_at {
        return Err(AppError::Gone(format!(
            "this file was purged on {}: its record is kept, but the audio is gone",
            purged_at.format("%Y-%m-%d")
        )));
    }
    Ok(file.sha256)
}

/// `GET /api/files/{id}/print`: the file's `acetate-audioprint` binary (`APRT` format).
/// Computes and caches the print on demand if the background worker hasn't reached it yet.
/// Previous (replaced) files of a track need `view_history`.
pub async fn file_print(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(file_id): Path<Uuid>,
) -> Result<Response, AppError> {
    let sha256 = visible_file_sha256(&state, &user, file_id).await?;

    let bytes = crate::db::prints::ensure_printed(&state.pool, &state.store, &sha256)
        .await?
        .ok_or(AppError::NotFound)?;

    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/octet-stream"));
    headers.insert(
        axum::http::HeaderName::from_static("x-print-format"),
        axum::http::HeaderValue::from_str(&acetate_audioprint::FORMAT.to_string()).unwrap(),
    );
    if let Ok(etag) = axum::http::HeaderValue::from_str(&format!("\"{sha256}\"")) {
        headers.insert(axum::http::header::ETAG, etag);
    }
    Ok(response)
}

#[derive(serde::Serialize)]
pub struct LoudnessResponse {
    pub loudness_lufs: Option<f64>,
    pub peak_dbfs: f64,
}

/// `GET /api/files/{id}/loudness`: ITU-R BS.1770 integrated loudness (LUFS) and peak (dBFS)
/// for ReplayGain / loudness normalization. Computes and caches the audio print on demand
/// if not yet printed.
pub async fn file_loudness(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(file_id): Path<Uuid>,
) -> Result<axum::Json<LoudnessResponse>, AppError> {
    let sha256 = visible_file_sha256(&state, &user, file_id).await?;

    let mut tx = crate::db::begin(&state.pool, None).await?;
    let system = crate::db::as_system(&mut tx).await?;
    let stored = crate::db::prints::stored_info(&mut tx, &sha256).await?;
    system.end(&mut tx).await?;
    tx.commit().await?;

    let info = match stored {
        Some(info) => info,
        None => {
            let bytes = crate::db::prints::ensure_printed(&state.pool, &state.store, &sha256)
                .await?
                .ok_or(AppError::NotFound)?;
            acetate_audioprint::Print::from_bytes(&bytes)
                .map_err(|e| anyhow::anyhow!("invalid audio print: {e}"))?
                .info
        }
    };

    Ok(axum::Json(LoudnessResponse { loudness_lufs: info.loudness_lufs, peak_dbfs: info.peak_dbfs }))
}

#[derive(Debug, serde::Deserialize)]
pub struct DownloadQuery {
    /// `false`: the stored file exactly as it is, without the library's tags written in.
    tags: Option<bool>,
}

/// `GET /api/tracks/{id}/download`: the track's current file as a download, with the
/// track's current title, artists, album, number, date, genres, lyrics and main cover
/// written into its tags (`?tags=false`: the stored bytes untouched). Needs
/// `download_original`. The stored file isn't changed: the tags go into a copy.
pub async fn download(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(track_id): Path<Uuid>,
    Query(query): Query<DownloadQuery>,
    request: Request,
) -> Result<Response, AppError> {
    use crate::db::tracks;
    use crate::storage::tagged::TrackTags;

    let mut tx = state.db(&user).await?;
    let track = tracks::get_track(&mut tx, track_id, false).await?.ok_or(AppError::NotFound)?;
    let album = track.albums.first();
    let album_artist = match album {
        Some(a) => tracks::album_artist(&mut tx, a.album_id).await?,
        None => None,
    };
    let album_covers = match album {
        Some(a) if track.covers.is_empty() => tracks::covers_of(&mut tx, a.album_id).await?,
        _ => Vec::new(),
    };
    drop(tx);

    let original = state.store.path_for(&track.file.sha256).await;
    if !tokio::fs::try_exists(&original).await.unwrap_or(false) {
        return Err(AppError::Gone("this file's audio is gone (purged)".to_string()));
    }
    let own_name = track.file.original_filename.as_deref().unwrap_or(&track.file.uploaded_filename);
    let name = download_name(
        &track.artist_display,
        &track.title,
        file_extension(track.file.container.as_deref(), track.file.codec.as_deref(), own_name).as_deref(),
    );
    let mime = audio_mime(track.file.container.as_deref(), track.file.codec.as_deref());
    if query.tags == Some(false) {
        return Ok(attach(serve_blob(original, &mime, request).await?, &name));
    }

    let cover = match track.covers.first().or(album_covers.first()) {
        Some(c) => Some((tokio::fs::read(state.store.path_for(&c.blob_sha256).await).await.map_err(|e| AppError::Internal(e.into()))?, c.mime.clone())),
        None => None,
    };
    let tags = TrackTags {
        title: track.title.clone(),
        artist: track.artist_display.clone(),
        album: album.map(|a| a.title.clone()),
        album_artist,
        track_number: album.and_then(|a| a.track_number).map(|n| n as u32),
        disc_number: album.and_then(|a| a.disc_number).map(|n| n as u32),
        date: track.release_date.clone().or(track.release_year.map(|y| y.to_string())),
        genres: track.genres.clone(),
        lyrics: track.lyrics.iter().filter(|l| !l.is_synced).max_by_key(|l| l.is_official).map(|l| l.body.clone()),
        cover,
    };
    let copy = tokio::task::spawn_blocking({
        let store = state.store.clone();
        let name = name.clone();
        move || tagged_copy(&store, &original, &name, &tags)
    })
    .await
    .map_err(|e| AppError::Internal(e.into()))?
    .map_err(|err| AppError::Conflict(format!("couldn't write tags into this file ({err:#}): download it untouched with ?tags=false")))?;
    let response = serve_temp_blob(copy, &mime, request).await?;
    Ok(attach(response, &name))
}

/// A copy of `source` with `tags` written in, in the store's temporary folder: deleted
/// when it's dropped. Its extension is `name`'s (some formats are told apart by it).
/// Blocking.
pub(super) fn tagged_copy(
    store: &crate::storage::BlobStore,
    source: &std::path::Path,
    name: &str,
    tags: &crate::storage::tagged::TrackTags,
) -> anyhow::Result<tempfile::NamedTempFile> {
    let extension = std::path::Path::new(name).extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let copy = store.temp_file(&extension)?;
    // Contents only: `fs::copy` would copy the blob's read-only permissions too.
    std::io::copy(&mut std::fs::File::open(source)?, &mut std::fs::OpenOptions::new().write(true).truncate(true).open(copy.path())?)?;
    crate::storage::tagged::write(copy.path(), tags)?;
    Ok(copy)
}

/// "Artist - Title.ext", safe as a file name.
pub(super) fn download_name(artist: &str, title: &str, ext: Option<&str>) -> String {
    with_extension(&safe_file_name(&format!("{artist} - {title}")), ext)
}

/// `stem.ext`, or just `stem` without a (plain) extension.
pub(super) fn with_extension(stem: &str, ext: Option<&str>) -> String {
    match ext {
        Some(ext) if !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric()) => format!("{stem}.{ext}"),
        _ => stem.to_string(),
    }
}

/// `name` with what isn't allowed in a file name (on any system) turned into `_`.
pub(super) fn safe_file_name(name: &str) -> String {
    name.chars().map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { '_' } else { c }).collect()
}

/// The extension a file's download gets: the one for what's inside, else its own name's.
pub(super) fn file_extension(container: Option<&str>, codec: Option<&str>, own_name: &str) -> Option<String> {
    extension_for(container, codec).or_else(|| std::path::Path::new(own_name).extension().map(|e| e.to_string_lossy().to_string()))
}

/// The file extension for what's inside (a file's own name may say otherwise).
fn extension_for(container: Option<&str>, codec: Option<&str>) -> Option<String> {
    let ext = match (container, codec) {
        (Some("flac"), _) => "flac",
        (Some("mp3"), _) => "mp3",
        (Some("ogg"), Some("opus")) => "opus",
        (Some("ogg"), _) => "ogg",
        (Some("isomp4"), _) => "m4a",
        (Some("wav" | "riff"), _) => "wav",
        (Some("aiff"), _) => "aiff",
        (Some("mkv"), _) => "mka",
        (Some("webm"), _) => "webm",
        _ => return None,
    };
    Some(ext.to_string())
}

/// Marks a response as a download under `name` (RFC 6266: UTF-8 file name, percent-encoded).
pub(super) fn attach(mut response: Response, name: &str) -> Response {
    let mut encoded = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    if let Ok(value) = axum::http::HeaderValue::from_str(&format!("attachment; filename*=UTF-8''{encoded}")) {
        response.headers_mut().insert(axum::http::header::CONTENT_DISPOSITION, value);
    }
    response
}

/// A stored audio file, as far as serving it goes.
pub(super) struct AudioBlob {
    pub sha256: String,
    pub container: Option<String>,
    pub codec: Option<String>,
}

/// Sends audio: the original if `original_allowed`, otherwise a transcoded copy, made now if it's the first
/// time. Without ffmpeg on the server, the copy can't be made: that's said, and the
/// original is *not* sent instead (it would hand it to those who aren't allowed it).
pub(super) async fn serve_audio(
    state: &AppState,
    blob: &AudioBlob,
    original_allowed: bool,
    kbps: u32,
    request: Request,
) -> Result<Response, AppError> {
    let original = state.store.path_for(&blob.sha256).await;
    if original_allowed {
        let mime = audio_mime(blob.container.as_deref(), blob.codec.as_deref());
        return serve_blob(original, &mime, request).await;
    }
    let copy = transcoded(state, &original, &blob.sha256, kbps).await?;
    serve_blob(copy, &state.transcodes.mime(), request).await
}

/// The transcoded copy of a stored audio file (`original`, its blob's path), made now if
/// it's the first time.
pub(super) async fn transcoded(state: &AppState, original: &std::path::Path, sha256: &str, kbps: u32) -> Result<std::path::PathBuf, AppError> {
    use crate::storage::transcode::TranscodeError;

    match state.transcodes.get(original, sha256, kbps).await {
        Ok(copy) => Ok(copy),
        Err(TranscodeError::NoFfmpeg) => Err(AppError::Unavailable(
            "this server can't make the lower-quality copy you'd get (ffmpeg isn't installed on it): ask its admin to install it, or for the download_original permission".to_string(),
        )),
        Err(TranscodeError::Failed(err)) => Err(AppError::Internal(err.context(format!("transcoding file {sha256}")))),
    }
}

/// `GET /api/qualities`: the qualities copies are made at (kbps), the default first.
pub async fn qualities(State(state): State<AppState>) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({ "kbps": state.transcodes.allowed() }))
}

/// `GET /api/covers/{id}`: a cover image of a track or album.
pub async fn cover(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(cover_id): Path<Uuid>,
    request: Request,
) -> Result<Response, AppError> {
    let mut tx = state.db(&user).await?;
    // An album cover is visible if any of the album's tracks is.
    let cover = sqlx::query!(
        r#"
        SELECT c.blob_sha256, c.mime
        FROM covers c
        WHERE c.id = $1 AND c.trashed_at IS NULL
          AND (EXISTS (SELECT 1 FROM tracks t WHERE t.id = c.track_id)
               OR EXISTS (
                   SELECT 1 FROM album_tracks at
                   JOIN tracks t ON t.id = at.track_id
                   WHERE at.album_id = c.album_id
               ))
        "#,
        cover_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    drop(tx);

    let Some(cover) = cover else {
        return Err(AppError::NotFound);
    };
    let mime = image_mime(cover.mime.as_deref());
    serve_blob(state.store.path_for(&cover.blob_sha256).await, &mime, request).await
}

/// The content type a stored image goes out with: its recorded one if that's an image
/// format covers are kept in, otherwise plain bytes. The recorded type of a picture taken
/// out of a file's tags was once whatever the tags said, and a browser must never be told
/// that an uploaded file is a page (`text/html`) or a drawing with scripts
/// (`image/svg+xml`): it would run on this server's address.
pub(super) fn image_mime(recorded: Option<&str>) -> mime::Mime {
    match recorded.map(str::to_ascii_lowercase).as_deref() {
        Some("image/jpeg" | "image/jpg") => mime::IMAGE_JPEG,
        Some("image/png") => mime::IMAGE_PNG,
        Some("image/gif") => mime::IMAGE_GIF,
        Some("image/webp") => "image/webp".parse().unwrap_or(mime::APPLICATION_OCTET_STREAM),
        _ => mime::APPLICATION_OCTET_STREAM,
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct ImageQuery {
    /// `small` (200 px on the longest side) or `standard` (640 px). Without it: the
    /// original.
    size: Option<String>,
}

/// `GET /api/images/{hash}`: a cover image by its content: its SHA-256, or the start of
/// it (16+ hex digits, as the catalog's `cover_key`). Visible if a cover the user can see
/// uses it. The same image under many covers is one URL, and it never changes: clients
/// may keep it forever. `?size=small|standard`: a smaller copy (a JPEG), or the original
/// if it's that small already.
pub async fn image(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(hash): Path<String>,
    Query(query): Query<ImageQuery>,
    request: Request,
) -> Result<Response, AppError> {
    use crate::storage::images::{Scaled, Size};

    let size = match query.size.as_deref() {
        None => None,
        Some(text) => Some(Size::parse(text).ok_or_else(|| AppError::BadRequest("size is `small` or `standard` (or left out, for the original)".into()))?),
    };
    let mut tx = state.db(&user).await?;
    let image = crate::db::covers::image_by_hash(&mut tx, &hash).await?;
    drop(tx);
    let Some(image) = image else {
        return Err(AppError::NotFound);
    };
    let original = state.store.path_for(&image.blob_sha256).await;
    let scaled = match size {
        Some(size) => state.images.sized(&original, &image.blob_sha256, size).await?,
        None => Scaled::Original,
    };
    let mut response = match scaled {
        Scaled::Resized(path) => serve_blob(path, &mime::IMAGE_JPEG, request).await?,
        Scaled::Original => {
            serve_blob(original, &image_mime(image.mime.as_deref()), request).await?
        }
    };
    // `private`: one user's view (shared caches mustn't keep it); `immutable`: the same
    // hash is always the same bytes.
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    Ok(response)
}

/// Serves a file from disk using tower-http's `ServeFile`, which handles `Range`,
/// `If-Modified-Since` etc. for us.
pub(super) async fn serve_blob(
    path: std::path::PathBuf,
    mime: &mime::Mime,
    request: Request,
) -> Result<Response, AppError> {
    // `oneshot` runs a tower service (here ServeFile) for a single request.
    let response = ServeFile::new_with_mime(path, mime).oneshot(request).await?;
    Ok(response.map(Body::new).into_response())
}

/// Serves a temporary file and keeps `file` alive until the response body finishes
/// streaming or is dropped, closing the file reader before unlinking the temp file.
pub(super) async fn serve_temp_blob(
    file: tempfile::NamedTempFile,
    mime: &mime::Mime,
    request: Request,
) -> Result<Response, AppError> {
    let response = serve_blob(file.path().to_path_buf(), mime, request).await?;
    Ok(keep_alive(response, file))
}

/// Keeps `guard` alive until `response`'s body is fully streamed or dropped.
/// Tuple field order drops the body stream (closing file handles) before `guard`.
fn keep_alive<T: Send + 'static>(response: Response, guard: T) -> Response {
    use futures_util::StreamExt;

    response.map(|body| {
        let stream = futures_util::stream::unfold(
            (body.into_data_stream(), guard),
            |(mut stream, guard)| async move {
                stream.next().await.map(|item| (item, (stream, guard)))
            },
        );
        Body::from_stream(stream)
    })
}

/// The content type browsers need to play the file, from what symphonia detected.
pub(super) fn audio_mime(container: Option<&str>, codec: Option<&str>) -> mime::Mime {
    let name = match (container, codec) {
        (Some("flac"), _) => "audio/flac",
        (Some("mp3"), _) | (_, Some("mp3")) => "audio/mpeg",
        (Some("ogg"), _) => "audio/ogg",
        (Some("isomp4"), _) => "audio/mp4",
        (Some("wav" | "riff"), _) => "audio/wav",
        (Some("aiff"), _) => "audio/aiff",
        (Some("mkv" | "webm"), _) => "audio/webm",
        (_, Some("flac")) => "audio/flac",
        (_, Some("aac")) => "audio/aac",
        _ => "application/octet-stream",
    };
    name.parse().unwrap_or(mime::APPLICATION_OCTET_STREAM)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};

    use super::{image_mime, serve_temp_blob};

    #[test]
    fn a_stored_image_goes_out_as_an_image_or_as_bytes() {
        assert_eq!(image_mime(Some("image/jpeg")), mime::IMAGE_JPEG);
        assert_eq!(image_mime(Some("image/JPG")), mime::IMAGE_JPEG);
        assert_eq!(image_mime(Some("image/webp")).as_ref(), "image/webp");
        for claimed in [Some("text/html"), Some("image/svg+xml"), Some("application/xhtml+xml"), Some(""), None] {
            assert_eq!(image_mime(claimed), mime::APPLICATION_OCTET_STREAM, "{claimed:?}");
        }
    }

    #[tokio::test]
    async fn serve_temp_blob_keeps_file_until_body_is_consumed_or_dropped() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        temp.write_all(b"tagged audio bytes").unwrap();
        temp.flush().unwrap();
        let path = temp.path().to_path_buf();

        let req = Request::builder().uri("/download").body(Body::empty()).unwrap();
        let response = serve_temp_blob(temp, &mime::APPLICATION_OCTET_STREAM, req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // The temp file must stay on disk while the response body has not been consumed yet.
        assert!(path.exists());

        let bytes = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(&bytes[..], b"tagged audio bytes");
        // Once the body finishes streaming and drops, the temp file is cleaned up.
        assert!(!path.exists());

        // Dropping the response early (e.g. client disconnect) also cleans up the temp file.
        let mut temp2 = tempfile::NamedTempFile::new().unwrap();
        temp2.write_all(b"aborted download").unwrap();
        temp2.flush().unwrap();
        let path2 = temp2.path().to_path_buf();

        let req2 = Request::builder().uri("/download").body(Body::empty()).unwrap();
        let response2 = serve_temp_blob(temp2, &mime::APPLICATION_OCTET_STREAM, req2).await.unwrap();
        assert!(path2.exists());
        drop(response2);
        assert!(!path2.exists());
    }
}
