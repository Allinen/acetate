//! Background worker that computes audio prints and constellation hashes for unprinted files
//! while the server is running. Resumable across restarts and automatically re-prints files
//! if the print format or constellation profile is bumped.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlx::PgPool;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::db;
use crate::storage::BlobStore;

const IDLE_POLL_SECS: u64 = 60;
const LOG_EVERY: u64 = 250;
const LOG_INTERVAL: Duration = Duration::from_secs(30);

pub fn spawn(pool: PgPool, store: BlobStore, workers: usize) {
    if workers == 0 {
        tracing::info!("background audio print worker disabled (ACETATE_PRINT_WORKERS=0)");
        return;
    }
    tracing::info!("starting background audio print worker ({workers} worker{})", if workers == 1 { "" } else { "s" });
    tokio::spawn(run(pool, store, workers));
}

const RETRY_COOLDOWN: Duration = Duration::from_secs(3600);

async fn run(pool: PgPool, store: BlobStore, workers: usize) {
    let mut failed: HashMap<String, Instant> = HashMap::new();
    let sem = Arc::new(Semaphore::new(workers));
    let mut processed_since_idle: u64 = 0;
    let mut batch_started = Instant::now();
    let mut last_log = Instant::now();
    let mut after: Option<String> = None;

    match fetch_stats(&pool).await {
        Ok(stats) => {
            tracing::info!("audio print worker status: {}/{} files printed", stats.printed, stats.total);
        }
        Err(err) => {
            tracing::warn!("audio print worker couldn't query initial print stats: {err:#}");
        }
    }

    loop {
        let batch_size = (workers as i64 * 16).max(16);
        let candidates = match fetch_unprinted(&pool, after.as_deref(), batch_size).await {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!("audio print worker couldn't query unprinted files: {err:#}");
                tokio::time::sleep(Duration::from_secs(IDLE_POLL_SECS)).await;
                continue;
            }
        };

        if candidates.is_empty() {
            after = None;
            if processed_since_idle > 0 {
                if let Ok(stats) = fetch_stats(&pool).await {
                    tracing::info!(
                        "audio print worker caught up: {}/{} files printed ({} failed this run)",
                        stats.printed,
                        stats.total,
                        failed.len()
                    );
                }
                processed_since_idle = 0;
            }
            tokio::time::sleep(Duration::from_secs(IDLE_POLL_SECS)).await;
            continue;
        }

        // Advance the keyset cursor past this page before filtering `failed` so a full
        // batch of unprintable/missing files cannot stall the worker on the first page.
        after = candidates.last().cloned();
        let now = Instant::now();
        failed.retain(|_, at| now.duration_since(*at) < RETRY_COOLDOWN);
        let todo: Vec<String> = candidates.into_iter().filter(|sha| !failed.contains_key(sha)).collect();
        if todo.is_empty() {
            continue;
        }

        if processed_since_idle == 0 {
            batch_started = Instant::now();
            last_log = Instant::now();
        }

        let mut tasks = JoinSet::new();
        for sha in todo {
            let permit = sem.clone().acquire_owned().await.expect("semaphore open");
            let pool = pool.clone();
            let store = store.clone();
            tasks.spawn(async move {
                let _permit = permit;
                let res = db::prints::ensure_print_exists(&pool, &store, &sha).await;
                (sha, res)
            });
        }

        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((sha, Ok(true))) => {
                    failed.remove(&sha);
                    processed_since_idle += 1;
                    if (processed_since_idle.is_multiple_of(LOG_EVERY) || last_log.elapsed() >= LOG_INTERVAL)
                        && let Ok(stats) = fetch_stats(&pool).await
                    {
                        let elapsed = batch_started.elapsed().as_secs_f64().max(0.1);
                        let rate = processed_since_idle as f64 / elapsed;
                        tracing::info!(
                            "audio prints: {}/{} ({rate:.1} files/s)",
                            stats.printed,
                            stats.total
                        );
                        last_log = Instant::now();
                    }
                }
                Ok((sha, Ok(false))) => {
                    // Blob missing on disk; don't spin on it.
                    tracing::warn!("audio print skipped for {sha}: blob missing on disk");
                    failed.insert(sha, Instant::now());
                }
                Ok((sha, Err(err))) => {
                    tracing::warn!("audio print failed for {sha}: {err:#}");
                    failed.insert(sha, Instant::now());
                }
                Err(err) => {
                    tracing::warn!("audio print task panicked: {err:#}");
                }
            }
        }
    }
}

async fn fetch_unprinted(pool: &PgPool, after: Option<&str>, limit: i64) -> anyhow::Result<Vec<String>> {
    let mut tx = db::begin(pool, None).await?;
    let system = db::as_system(&mut tx).await?;
    let list = db::prints::unprinted_files(&mut tx, after, limit).await?;
    system.end(&mut tx).await?;
    Ok(list)
}

async fn fetch_stats(pool: &PgPool) -> anyhow::Result<db::prints::PrintStats> {
    let mut tx = db::begin(pool, None).await?;
    let system = db::as_system(&mut tx).await?;
    let stats = db::prints::stats(&mut tx).await?;
    system.end(&mut tx).await?;
    Ok(stats)
}
