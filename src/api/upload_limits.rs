//! Limits on what comes in through the API's uploads (music, covers, ingest from another
//! machine): a size per request, and an amount per day for the whole server (every
//! account together), so a stolen account can't fill the disks with junk. Imports on the
//! server itself (`acetate ingest`, `import`) don't come through here, and aren't limited.
//!
//! One middleware (`limit`) on every upload route: a request that says (Content-Length)
//! it's over either limit is refused before any of it is read; otherwise its bytes are
//! counted as they arrive, and the stream stops where a limit is crossed (the handler then
//! drops what it had half written, as for any broken upload). The answer is then 413 (too
//! large) or 429 (the day's amount is used up, with when it starts again).
//!
//! The day's count starts over at midnight UTC. It's counted in memory, and kept in the
//! database (`db::state`, under `uploads`, written at most every 2 seconds and flushed on
//! shutdown), so a restart carries on from it. Streaming uploads that fail, are aborted,
//! or are rejected refund the bytes tentatively counted against today's quota.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::{NaiveDate, Utc};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{AppError, AppState};

pub struct UploadLimits {
    /// Bytes per request (0: no limit).
    per_request: u64,
    /// Bytes per day, all together (0: no limit).
    per_day: u64,
    /// The day counted, and what came in on it.
    today: Mutex<(NaiveDate, u64)>,
    /// Where today's count is kept between runs (none: not kept, e.g. in unit tests).
    pool: Option<PgPool>,
    /// Today's count has changed since the last completed write.
    dirty: AtomicBool,
    /// A debounced write task is currently scheduled.
    keeping: AtomicBool,
    /// Serializes database writes so a shutdown flush waits for any in-flight write and
    /// newer totals cannot be overwritten by older ones.
    persist_lock: tokio::sync::Mutex<()>,
}

/// What stopped a request (kept per request, read after the handler is done).
const FINE: u8 = 0;
const TOO_LARGE: u8 = 1;
const DAY_USED_UP: u8 = 2;

/// What's kept in the database: the day, and what came in on it.
#[derive(Debug, Serialize, Deserialize)]
struct Kept {
    day: NaiveDate,
    bytes: u64,
}

/// The name it's kept under (`db::state`).
const KEPT_AS: &str = "uploads";
/// Upload totals are written at most this often: a burst of chunks or files is one write.
const KEEP_EVERY: Duration = Duration::from_secs(2);

impl UploadLimits {
    pub fn new(per_request: u64, per_day: u64) -> UploadLimits {
        UploadLimits {
            per_request,
            per_day,
            today: Mutex::new((Utc::now().date_naive(), 0)),
            pool: None,
            dirty: AtomicBool::new(false),
            keeping: AtomicBool::new(false),
            persist_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Like `new`, carrying on from today's count as the database has it.
    pub async fn load(pool: &PgPool, per_request: u64, per_day: u64) -> anyhow::Result<UploadLimits> {
        let mut limits = UploadLimits::new(per_request, per_day);
        let mut tx = crate::db::begin(pool, None).await?;
        if let Some(kept) = crate::db::state::get::<Kept>(&mut tx, KEPT_AS).await?
            && kept.day == Utc::now().date_naive()
        {
            limits.today.lock().unwrap().1 = kept.bytes;
        }
        limits.pool = Some(pool.clone());
        Ok(limits)
    }

    /// Schedules a debounced write of today's count to the database (in the background:
    /// the answer doesn't wait), unless a write is already on its way.
    fn keep(self: &Arc<Self>) {
        self.dirty.store(true, Ordering::Release);
        if self.pool.is_none() || self.keeping.swap(true, Ordering::AcqRel) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.keeping.store(false, Ordering::Release);
            return;
        };
        let limits = Arc::clone(self);
        handle.spawn(async move {
            tokio::time::sleep(KEEP_EVERY).await;
            // Before flushing: a change arriving from now on schedules another write.
            limits.keeping.store(false, Ordering::Release);
            if let Err(err) = limits.flush().await {
                tracing::warn!("couldn't keep today's upload count: {err:#}");
            }
        });
    }

    /// Persists any pending debounced upload count to the database immediately.
    /// Waits for any in-flight write to finish before returning.
    pub async fn flush(&self) -> anyhow::Result<()> {
        let Some(pool) = &self.pool else { return Ok(()) };
        let _guard = self.persist_lock.lock().await;
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let (day, bytes) = *self.today.lock().unwrap();
        let result = async {
            let mut tx = crate::db::begin(pool, None).await?;
            crate::db::state::set(&mut tx, KEPT_AS, &Kept { day, bytes }).await?;
            tx.commit().await
        }
        .await;
        if result.is_err() {
            self.dirty.store(true, Ordering::Release);
        }
        Ok(result?)
    }

    /// Bytes left today (None: no daily limit).
    fn left_today(&self) -> Option<u64> {
        if self.per_day == 0 {
            return None;
        }
        let mut today = self.today.lock().unwrap();
        let now = Utc::now().date_naive();
        if today.0 != now {
            *today = (now, 0);
        }
        Some(self.per_day.saturating_sub(today.1))
    }

    /// Counts `bytes` against today, returning the day they were counted on. None if
    /// they're over what's left (then they aren't counted: they're not kept).
    fn take(&self, bytes: u64) -> Option<NaiveDate> {
        let now = Utc::now().date_naive();
        if self.per_day == 0 {
            return Some(now);
        }
        let mut today = self.today.lock().unwrap();
        if today.0 != now {
            *today = (now, 0);
        }
        if today.1.checked_add(bytes).is_none_or(|sum| sum > self.per_day) {
            return None;
        }
        today.1 += bytes;
        Some(now)
    }

    /// Refunds `bytes` previously counted on `day` (e.g. for an aborted or rejected upload).
    fn refund(&self, day: NaiveDate, bytes: u64) {
        if self.per_day == 0 || bytes == 0 {
            return;
        }
        let mut today = self.today.lock().unwrap();
        if today.0 == day {
            today.1 = today.1.saturating_sub(bytes);
        }
    }

    fn too_large(&self, got: Option<u64>) -> AppError {
        let got = got.map(|b| format!(" (this one is {})", size(b))).unwrap_or_default();
        AppError::TooLarge(format!(
            "A request can carry at most {} at a time{got}. Send the files one by one, and a bigger file in chunks (POST /api/uploads).",
            size(self.per_request)
        ))
    }

    fn day_used_up(&self) -> AppError {
        let now = Utc::now();
        let midnight = (now.date_naive() + chrono::Days::new(1)).and_hms_opt(0, 0, 0).unwrap().and_utc();
        let wait = (midnight - now).to_std().unwrap_or_default();
        let (hours, minutes) = (wait.as_secs() / 3600, wait.as_secs() / 60 % 60);
        AppError::UploadQuota {
            message: format!(
                "Today's uploads are used up ({} a day, all accounts together, so a stolen account can't fill the disks). It starts again at midnight UTC, in {hours} h {minutes} min.",
                size(self.per_day)
            ),
            wait,
        }
    }
}

/// Refunds tentatively counted streaming bytes if the request fails, is rejected, or is
/// dropped (client disconnect) before succeeding.
struct QuotaGuard {
    limits: Arc<UploadLimits>,
    charged: Arc<Mutex<(NaiveDate, u64)>>,
    armed: bool,
}

impl QuotaGuard {
    fn new(limits: Arc<UploadLimits>) -> (Self, Arc<Mutex<(NaiveDate, u64)>>) {
        let charged = Arc::new(Mutex::new((Utc::now().date_naive(), 0)));
        let guard = QuotaGuard { limits, charged: charged.clone(), armed: true };
        (guard, charged)
    }

    fn commit(mut self) -> u64 {
        self.armed = false;
        self.charged.lock().unwrap().1
    }

    fn refund_now(mut self) {
        self.refund_inner();
    }

    fn refund_inner(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let (day, bytes) = *self.charged.lock().unwrap();
        if bytes > 0 {
            self.limits.refund(day, bytes);
            self.limits.keep();
        }
    }
}

impl Drop for QuotaGuard {
    fn drop(&mut self) {
        self.refund_inner();
    }
}

/// `12.3 MB`, `20 GB`.
fn size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{} GB", (bytes as f64 / 1e9 * 10.0).round() / 10.0)
    } else {
        format!("{} MB", (bytes as f64 / 1e6 * 10.0).round() / 10.0)
    }
}

/// The middleware on upload routes (see the module's comment).
pub async fn limit(State(state): State<AppState>, request: Request, next: Next) -> Result<Response, AppError> {
    limit_with(state.upload_limits.clone(), request, next).await
}

async fn limit_with(limits: Arc<UploadLimits>, request: Request, next: Next) -> Result<Response, AppError> {
    // Said up front: refused before reading any of it.
    let declared = request
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if let Some(length) = declared {
        if limits.per_request > 0 && length > limits.per_request {
            return Err(limits.too_large(Some(length)));
        }
        if limits.left_today().is_some_and(|left| length > left) {
            return Err(limits.day_used_up());
        }
    }
    // Counted as it comes in; the stream stops where a limit is crossed.
    let stopped = Arc::new(AtomicU8::new(FINE));
    let stream_failed = Arc::new(AtomicBool::new(false));
    let (guard, charged) = QuotaGuard::new(limits.clone());
    let (parts, body) = request.into_parts();
    let mut seen: u64 = 0;
    let (counting, flag, failed_flag) = (limits.clone(), stopped.clone(), stream_failed.clone());
    let stream = body.into_data_stream().map(move |chunk| {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => {
                failed_flag.store(true, Ordering::Relaxed);
                return Err(err);
            }
        };
        let len = chunk.len() as u64;
        seen = seen.saturating_add(len);
        if counting.per_request > 0 && seen > counting.per_request {
            flag.store(TOO_LARGE, Ordering::Relaxed);
            return Err(axum::Error::new(std::io::Error::other("upload limit reached")));
        }
        if counting.per_day > 0 {
            let Some(day) = counting.take(len) else {
                flag.store(DAY_USED_UP, Ordering::Relaxed);
                return Err(axum::Error::new(std::io::Error::other("upload limit reached")));
            };
            let mut rec = charged.lock().unwrap();
            if rec.0 == day {
                rec.1 += len;
            } else {
                *rec = (day, len);
            }
        }
        Ok(chunk)
    });
    let response = next.run(Request::from_parts(parts, Body::from_stream(stream))).await;
    let stop = stopped.load(Ordering::Relaxed);
    let failed = stream_failed.load(Ordering::Relaxed);
    if stop == FINE && !failed && response.status().is_success() {
        let bytes = guard.commit();
        if bytes > 0 && limits.per_day > 0 {
            limits.keep();
        }
        Ok(response)
    } else {
        guard.refund_now();
        // The handler saw a broken upload; say why it broke instead.
        Ok(match stop {
            TOO_LARGE => limits.too_large(None).into_response(),
            DAY_USED_UP => limits.day_used_up().into_response(),
            _ => response,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Router, middleware};
    use tower::ServiceExt;

    #[test]
    fn a_day_holds_what_it_holds_then_refuses() {
        let limits = UploadLimits::new(100, 250);
        assert!(limits.take(100).is_some() && limits.take(100).is_some());
        assert_eq!(limits.left_today(), Some(50));
        assert!(limits.take(100).is_none(), "over what's left");
        let day = limits.take(50).expect("a refused one isn't counted");
        assert_eq!(limits.left_today(), Some(0));
        limits.refund(day, 50);
        assert_eq!(limits.left_today(), Some(50));

        // Yesterday's count doesn't carry over.
        limits.today.lock().unwrap().0 = Utc::now().date_naive() - chrono::Days::new(1);
        assert_eq!(limits.left_today(), Some(250));

        let unlimited = UploadLimits::new(0, 0);
        assert!(unlimited.take(u64::MAX / 2).is_some() && unlimited.left_today().is_none());
    }

    fn test_router(limits: Arc<UploadLimits>, fail_status: Option<StatusCode>) -> Router {
        Router::new()
            .route(
                "/upload",
                post(move |body: Body| async move {
                    let mut stream = body.into_data_stream();
                    while let Some(chunk) = stream.next().await {
                        if chunk.is_err() {
                            return StatusCode::BAD_REQUEST;
                        }
                    }
                    fail_status.unwrap_or(StatusCode::OK)
                }),
            )
            .layer(middleware::from_fn(move |req: Request, next: Next| {
                let limits = limits.clone();
                async move { limit_with(limits, req, next).await }
            }))
    }

    #[tokio::test]
    async fn streaming_upload_refunds_on_failure_and_abort() {
        let limits = Arc::new(UploadLimits::new(100, 250));

        // Exceeds per_request while streaming (no Content-Length): chunks already read are refunded.
        let app = test_router(limits.clone(), None);
        let chunks = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![b'a'; 60])),
            Ok(axum::body::Bytes::from(vec![b'b'; 60])),
        ]);
        let req = Request::builder().method("POST").uri("/upload").body(Body::from_stream(chunks)).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(limits.left_today(), Some(250), "413 streaming upload refunded");

        // Handler returns 400: bytes counted during streaming are refunded.
        let app_err = test_router(limits.clone(), Some(StatusCode::BAD_REQUEST));
        let chunks = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![b'a'; 80]))]);
        let req = Request::builder().method("POST").uri("/upload").body(Body::from_stream(chunks)).unwrap();
        let resp = app_err.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(limits.left_today(), Some(250), "rejected upload refunded");

        // Stream errors mid-upload: bytes read before the error are refunded.
        let chunks = futures_util::stream::iter(vec![
            Ok(axum::body::Bytes::from(vec![b'a'; 70])),
            Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset")),
        ]);
        let req = Request::builder().method("POST").uri("/upload").body(Body::from_stream(chunks)).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(limits.left_today(), Some(250), "errored stream refunded");

        // Exceeds daily quota mid-stream: chunks read before the limit are refunded.
        let chunks = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![b'a'; 80])),
        ]);
        let req = Request::builder().method("POST").uri("/upload").body(Body::from_stream(chunks)).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(limits.left_today(), Some(170), "successful upload kept");

        // Now only 170 bytes remain today; try to stream 100 + 80 (with higher per_request).
        let limits2 = Arc::new(UploadLimits::new(500, 150));
        let app2 = test_router(limits2.clone(), None);
        let chunks = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![b'a'; 100])),
            Ok(axum::body::Bytes::from(vec![b'b'; 80])),
        ]);
        let req = Request::builder().method("POST").uri("/upload").body(Body::from_stream(chunks)).unwrap();
        let resp = app2.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limits2.left_today(), Some(150), "429 streaming upload refunded");

        // Cancelled/dropped request future mid-stream refunds via Drop.
        let limits3 = Arc::new(UploadLimits::new(500, 250));
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(2);
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        let (got_first_tx, got_first_rx) = tokio::sync::oneshot::channel();
        let got_first_tx = Arc::new(Mutex::new(Some(got_first_tx)));
        let app3 = Router::new()
            .route(
                "/upload",
                post(move |body: Body| {
                    let got_first_tx = got_first_tx.clone();
                    async move {
                        let mut s = body.into_data_stream();
                        while let Some(chunk) = s.next().await {
                            if chunk.is_ok()
                                && let Some(done) = got_first_tx.lock().unwrap().take()
                            {
                                let _ = done.send(());
                            }
                        }
                        StatusCode::OK
                    }
                }),
            )
            .layer(middleware::from_fn({
                let limits = limits3.clone();
                move |req: Request, next: Next| {
                    let limits = limits.clone();
                    async move { limit_with(limits, req, next).await }
                }
            }));
        tx.send(Ok(axum::body::Bytes::from(vec![b'x'; 90]))).await.unwrap();
        let req = Request::builder().method("POST").uri("/upload").body(Body::from_stream(stream)).unwrap();
        let handle = tokio::spawn(async move { app3.oneshot(req).await });
        got_first_rx.await.unwrap();
        assert_eq!(limits3.left_today(), Some(160), "reserved while in flight");
        handle.abort();
        let _ = handle.await;
        assert_eq!(limits3.left_today(), Some(250), "aborted future refunded on drop");
    }

    #[sqlx::test]
    async fn debounced_upload_count_flushes_to_db(pool: PgPool) -> anyhow::Result<()> {
        let limits = Arc::new(UploadLimits::load(&pool, 0, 1000).await?);
        assert!(limits.take(321).is_some());
        limits.keep();
        limits.flush().await?;
        let reloaded = UploadLimits::load(&pool, 0, 1000).await?;
        assert_eq!(reloaded.left_today(), Some(679));
        Ok(())
    }
}
