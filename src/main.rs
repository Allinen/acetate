mod api;
mod auth;
mod config;
mod db;
mod extensions;
mod health;
mod ingest;
mod ingest_client;
mod ingest_command;
mod model;
mod navidrome;
mod prints_worker;
mod reread_dates_command;
mod reprobe_extras_command;
mod storage;
mod user_commands;
mod verify_command;

use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use uuid::Uuid;

use crate::ingest::{IngestOptions, IngestOutcome, ReplaceOptions};
use crate::model::sources::{self, Kind, NewSource, ValidSource};
use crate::storage::BlobStore;

#[derive(Parser)]
#[command(name = "acetate", about = "A self-hosted music server where the database is the library")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the HTTP server.
    Serve,
    /// Apply the migrations that haven't run yet, and stop (every command applies them
    /// first; this one does nothing else). See `scripts/migrate-db.sh`.
    Migrate,
    /// Import audio files from disk. The files themselves are copied, never modified.
    Import {
        /// Files to import.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Where the files came from (required). Just a label (`--origin vk`) for a custom
        /// source, or a source snapshot as JSON (same format as the upload API's `origin`
        /// field), e.g. '{"platform":"soundcloud","data":{"song_id":555}}'. Applies to every
        /// imported file.
        #[arg(long)]
        origin: String,
        /// Initial status for the new tracks.
        #[arg(long, default_value = "released")]
        status: String,
        /// External source snapshots for the track, as a JSON array (same format as the
        /// upload API's `sources` field). Only allowed when importing a single file.
        #[arg(long)]
        sources: Option<String>,
        /// Create the tracks restricted to these groups (comma-separated names), e.g.
        /// `--restrict-to friends,testers`. An empty value = admins only.
        #[arg(long)]
        restrict_to: Option<String>,
        /// Which storage volume the audio goes to (a name from ACETATE_VOLUMES; default:
        /// the first).
        #[arg(long)]
        volume: Option<String>,
    },
    /// Import a whole folder, reading platform ids from the folder layout to match artists
    /// and albums (see the README, "Automated ingestion"). The metadata comes from the tags.
    /// Videos in it become extras of kind "video", linked to nothing yet (link them from their
    /// pages); ones an extra has already are left out. `--videos`: only those.
    Ingest(IngestArgs),
    /// Check, without changing anything, that files are safely stored in Acetate: every
    /// file below <dir> (e.g. an old library, before deleting it by hand), or with
    /// `--blobs`, every stored blob. Never writes, moves or deletes anything in <dir>.
    Verify {
        dir: Option<PathBuf>,
        /// Check the blob store instead: every blob in use is there with the right content,
        /// and which blobs nothing uses anymore.
        #[arg(long)]
        blobs: bool,
        /// Write the paths of the files that are safely stored to this file.
        #[arg(long)]
        list_ok: Option<PathBuf>,
        /// Write the paths of the files that aren't to this file.
        #[arg(long)]
        list_missing: Option<PathBuf>,
    },
    /// Read the release dates of tracks dated only with a year (or not at all) again from
    /// their files' tags, which may have the whole date elsewhere (ID3v2.3's TDAT, a
    /// RELEASETIME field, a WAV file's RIFF INFO). Only dates still as the import took them
    /// are changed, as a new revision; the rest is reported.
    RereadDates {
        /// Work out and print what would change, without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Give images in extras that were added before extras knew images their dimensions
    /// and format, so they're shown and served as images.
    ReprobeExtras {
        /// Say what would change, without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// The checks the server runs on every track (no title, no artists, no album, no cover,
    /// no release date): each raises a review flag when a track starts missing that, and
    /// settles it when it's there again. Lists them (with how many flags are open), or
    /// turns one on or off. Off settles its open flags as "not checked anymore"; on looks at
    /// every track again (even ones marked fine before).
    ReviewChecks {
        /// Turn this check on (e.g. `missing_date`).
        #[arg(long)]
        on: Option<String>,
        /// Turn this check off.
        #[arg(long)]
        off: Option<String>,
    },
    /// Move users and their plays, stars and ratings over from a Navidrome server. Reads
    /// Navidrome's database and music files, never changes them. Matches tracks by their
    /// bytes, so the music files must still be where Navidrome sees them (see --path-map).
    ImportNavidrome {
        /// Navidrome's database file (navidrome.db).
        #[arg(long)]
        db: PathBuf,
        /// Where Navidrome's paths are on this machine, e.g. `--path-map /music=/home/me/Music`
        /// (Docker mounts). Can be given several times; the longest match wins.
        #[arg(long = "path-map")]
        path_maps: Vec<String>,
        /// Only this Navidrome library (its name or id), optionally with where its folder
        /// is here: `--library "Music Library=/home/me/Music"`. Can be given several times;
        /// without it, all libraries. For libraries whose files are on another machine.
        #[arg(long = "library")]
        libraries: Vec<String>,
        /// Navidrome's `PasswordEncryptionKey`, if it was set.
        #[arg(long, default_value = navidrome::DEFAULT_PASSWORD_KEY)]
        password_key: String,
        /// What to bring over, comma separated: users, annotations (counts, stars, ratings),
        /// playlists, scrobbles (the play log with times). Default: all. Everything needing
        /// a user finds it by name, so without `users` only those already in Acetate count.
        #[arg(long, value_delimiter = ',', value_enum)]
        only: Vec<navidrome::Part>,
        /// Work out and print what would happen, without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Replace a track's file, e.g. with a higher quality version. The old file is kept.
    ReplaceFile {
        track_id: Uuid,
        path: PathBuf,
        /// Why the file is being replaced, e.g. "flac upgrade".
        #[arg(long, default_value = "")]
        reason: String,
        /// Where the new file came from (required): a label or a source snapshot as JSON
        /// (see `import --origin`).
        #[arg(long)]
        origin: String,
        /// Which storage volume the audio goes to (a name from ACETATE_VOLUMES; default:
        /// the first).
        #[arg(long)]
        volume: Option<String>,
    },
    /// Manage users (e.g. create the first admin: `acetate user create alice --group admin`).
    User {
        #[command(subcommand)]
        command: user_commands::UserCommand,
    },
}

/// `acetate ingest`'s options (a struct of its own, so `--server` can run it without a
/// database here).
#[derive(clap::Args)]
struct IngestArgs {
    /// The folder to import (all audio and video files below it), or a single file.
    dir: PathBuf,
    /// How the folder is laid out: `ytdlp` (`Title [<id>].ext`, needs `--platform`) or `tags`
    /// (nothing from paths).
    #[arg(long, required_unless_present = "videos")]
    layout: Option<LayoutArg>,
    /// Only the videos (as extras linked to nothing yet), leaving the audio out: no layout
    /// or origin needed, and the options for tracks don't apply.
    #[arg(long, conflicts_with_all = [
        "layout", "platform", "origin", "status", "lax_artist_name",
        "no_composers", "no_merge_duplicates", "no_comment_links", "flag",
    ])]
    videos: bool,
    /// For `--layout ytdlp`: where the files are from.
    #[arg(long)]
    platform: Option<String>,
    /// Where the files came from when the path doesn't say (required for `tags`):
    /// a label (`--origin vk`) or a source snapshot as JSON, as for `import --origin`.
    #[arg(long)]
    origin: Option<String>,
    /// Initial status for the new tracks.
    #[arg(long, default_value = "released")]
    status: String,
    /// Create the tracks restricted to these groups (comma-separated names).
    #[arg(long)]
    restrict_to: Option<String>,
    /// Which storage volume the audio goes to (a name from ACETATE_VOLUMES; default:
    /// the first).
    #[arg(long)]
    volume: Option<String>,
    /// Stop at the first file that can't be reflinked instead of copying it (a
    /// reflink takes no extra space; a copy takes the file's full size).
    #[arg(long)]
    reflink_only: bool,
    /// When the ids from the path are for a name the tags don't have, and
    /// exactly one tag artist has no ids, they go to that artist: matched by the
    /// platform's name, with the tags' spelling as an alias (e.g. a "jaywren" folder
    /// for a file tagged "mothfecal").
    #[arg(long)]
    lax_artist_name: bool,
    /// Don't credit the COMPOSER tag's names as producers (e.g. for store downloads,
    /// where COMPOSER is the songwriter's legal name).
    #[arg(long)]
    no_composers: bool,
    /// A file that's already stored only gets the new origin. Without this, what the
    /// import says that its track doesn't have yet (another album, differing metadata,
    /// covers, ids) is merged into it (an undoable merge). Quicker for libraries where
    /// the same file never comes twice.
    #[arg(long)]
    no_merge_duplicates: bool,
    /// Don't take the origin from a SoundCloud or store link in the COMMENT (see the
    /// README): `--origin` is used for files whose path gives none, e.g. files that
    /// aren't from the page they link to.
    #[arg(long)]
    no_comment_links: bool,
    /// Put every new track on the Review page with this note, to fix later (e.g.
    /// `--flag "imported quickly: check title and credits"`).
    #[arg(long, value_name = "NOTE")]
    flag: Option<String>,
    /// Start at file N, as the progress shows it (`[N/total]`), e.g. to go on after an
    /// interrupted run. The same folder, filters and flags give the same order.
    #[arg(long, value_name = "N")]
    resume_from: Option<usize>,
    /// Work out and print what would happen, without changing anything.
    #[arg(long)]
    dry_run: bool,
    /// Send the files to the Acetate at this URL (e.g. `http://nas:3000`) instead of
    /// importing them here: the same folder reading, sent over HTTP (`POST /api/ingest`).
    /// Needs the environment variable ACETATE_TOKEN (a session token, from
    /// `POST /api/auth/login`). No database is needed here.
    #[arg(long)]
    server: Option<String>,
    /// Only files whose path (relative to <dir>) matches one of these globs, e.g.
    /// `--include '**/FLACs/**'` (repeatable). `*` matches across folders too.
    #[arg(long)]
    include: Vec<String>,
    /// Leave out files whose path (relative to <dir>) matches one of these globs, e.g.
    /// `--exclude '*.aif'` (repeatable). Wins over --include.
    #[arg(long)]
    exclude: Vec<String>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum LayoutArg {
    Ytdlp,
    Tags,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("acetate=info,tower_http=info")),
        )
        .init();

    let cli = Cli::parse();

    // `acetate ingest --server`: a client of another Acetate, so no database or storage
    // (and no configuration) is needed here.
    if let Command::Ingest(args) = &cli.command
        && let Some(server) = &args.server
    {
        let token = std::env::var("ACETATE_TOKEN")
            .context("--server needs ACETATE_TOKEN: a session token (the `token` from POST /api/auth/login)")?;
        let server = ingest_client::Server::connect(server, &token).await?;
        let options = ingest_options(args, Groups::Remote(&server)).await?;
        return ingest_command::run(ingest_command::Target::Server(server), &args.dir, options).await;
    }
    let config = Config::from_env()?;
    extensions::load(config.extensions_dir.as_deref());

    // Say what's happening, and fail fast and clearly if the database isn't there
    // (`connect_owner` has a short timeout).
    let db_host = database_host(&config.database_url);
    tracing::info!("connecting to the database at {db_host}");
    // As the owner: migrations and the CLI act as the system. The server makes its own
    // pool, restricted by row-level security (see `serve`).
    let pool = db::connect_owner(&config.database_url)
        .await
        .with_context(|| {
            format!(
                "can't reach the database at {db_host}. Is Postgres running? \
                 (`docker compose up -d`, check with `docker compose ps`)"
            )
        })?;

    // Applies any migrations in ./migrations that haven't run yet.
    // `migrate!` embeds the SQL files into the binary at compile time.
    sqlx::migrate!()
        .run(&pool)
        .await
        .context("running migrations")?;
    if let Command::Migrate = cli.command {
        tracing::info!("the database is up to date");
        return Ok(());
    }

    let store = BlobStore::open_volumes(&config.volumes)?;
    check_volumes(&pool, &store).await?;

    match cli.command {
        Command::Serve => serve(config, pool, store).await,
        Command::Migrate => Ok(()),
        Command::User { command } => user_commands::run(&pool, command).await,
        Command::Import {
            paths,
            origin,
            status,
            sources,
            restrict_to,
            volume,
        } => {
            let volume = cli_volume(&store, volume)?;
            let origin = parse_source(&origin)?;
            let sources = match sources {
                Some(_) if paths.len() != 1 => {
                    anyhow::bail!("--sources can only be used when importing a single file")
                }
                Some(json) => parse_sources(&json)?,
                None => Vec::new(),
            };
            let restrict_to = match restrict_to {
                Some(names) => Some(group_ids(&pool, &names).await?),
                None => None,
            };
            let options = IngestOptions {
                user: None, // the CLI acts as the system
                uploaded_filename: String::new(), // set per file
                origin,
                status,
                sources,
                restrict_to,
                hints: Default::default(),
                local_path: None, // set per file
                edited_after: false,
                tags_from: None,
                volume,
            };
            import(pool, store, paths, options).await
        }
        Command::Ingest(args) => {
            let options = ingest_options(&args, Groups::Local(&pool, &store)).await?;
            ingest_command::run(ingest_command::Target::Local { pool: &pool, store: &store }, &args.dir, options).await
        }
        Command::Verify { dir, blobs, list_ok, list_missing } => match (dir, blobs) {
            (None, true) => verify_command::verify_blobs(&pool, &store).await,
            (Some(dir), false) => {
                let options = verify_command::Options { list_ok, list_missing };
                verify_command::verify_dir(&pool, &store, &dir, options).await
            }
            _ => anyhow::bail!("give either a folder to check, or --blobs"),
        },
        Command::RereadDates { dry_run } => {
            reread_dates_command::run(&pool, &store, reread_dates_command::Options { dry_run }).await
        }
        Command::ReprobeExtras { dry_run } => {
            reprobe_extras_command::run(&pool, &store, reprobe_extras_command::Options { dry_run }).await
        }
        Command::ReviewChecks { on, off } => {
            let mut tx = db::begin(&pool, None).await?;
            for (kind, checked) in on.iter().map(|k| (k, true)).chain(off.iter().map(|k| (k, false))) {
                let open = db::review::set_checked(&mut tx, kind, checked).await?;
                println!("{kind}: {}, {open} open flags", if checked { "on" } else { "off" });
            }
            for kind in db::review::kinds(&mut tx).await?.into_iter().filter(|k| k.automatic) {
                let open: i64 = sqlx::query_scalar("SELECT count(*) FROM review_flags WHERE kind = $1 AND resolved_at IS NULL")
                    .bind(&kind.kind)
                    .fetch_one(&mut *tx)
                    .await?;
                let state = if kind.checked { "on " } else { "off" };
                println!("{state}  {:<16} {:<16} {open} open", kind.kind, kind.name);
            }
            tx.commit().await?;
            Ok(())
        }
        Command::ImportNavidrome { db, path_maps, libraries, password_key, only, dry_run } => {
            let path_maps = path_maps
                .iter()
                .map(|m| navidrome::parse_path_map(m))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let libraries = libraries.iter().map(|l| navidrome::parse_library(l)).collect();
            let parts = if only.is_empty() { navidrome::Part::ALL.into() } else { only.into_iter().collect() };
            let options = navidrome::Options { db, parts, path_maps, libraries, password_key, dry_run };
            navidrome::run(&pool, options).await
        }
        Command::ReplaceFile {
            track_id,
            path,
            reason,
            origin,
            volume,
        } => {
            let volume = cli_volume(&store, volume)?;
            let origin = parse_source(&origin)?;
            let pending =
                ingest::receive_path(&store, &path, volume.as_deref().unwrap_or(store.default_volume())).await?;
            let options = ReplaceOptions {
                user: None, // the CLI acts as the system
                uploaded_filename: file_name(&path),
                origin,
                reason,
                volume,
                original_filename: None,
            };
            let outcome = ingest::replace_file(&pool, &store, track_id, pending, options).await?;
            println!(
                "track {track_id}: file {} replaced by {}",
                outcome.old_file_id, outcome.new_file_id
            );
            Ok(())
        }
    }
}

/// Change logs (`library_changes`, `library_audience`, `blob_changes`) keep 90 days
/// (clients and mirrors with an older copy get a full snapshot); see migrations 0029,
/// 0047 and 0059.
const CHANGE_LOG_RETENTION_DAYS: i32 = 90;
/// How often the running server trims old change log rows.
const CHANGE_LOG_TRIM_INTERVAL: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Trims old rows from `library_changes`, `library_audience`, and `blob_changes`.
async fn trim_change_logs(pool: &sqlx::PgPool) -> anyhow::Result<(u64, u64)> {
    let mut tx = db::begin(pool, None).await?;
    let trimmed_library = db::library::trim_changes(&mut tx, CHANGE_LOG_RETENTION_DAYS).await?;
    let trimmed_blobs = db::blobs::trim_changes(&mut tx, CHANGE_LOG_RETENTION_DAYS).await?;
    tx.commit().await?;
    if trimmed_library > 0 {
        tracing::info!("trimmed {trimmed_library} old catalog changes");
    }
    if trimmed_blobs > 0 {
        tracing::info!("trimmed {trimmed_blobs} old blob changes");
    }
    Ok((trimmed_library, trimmed_blobs))
}

/// Runs `trim_change_logs` on startup and periodically while the server runs, stopping
/// when `shutdown` fires.
fn spawn_change_log_trimmer(
    pool: sqlx::PgPool,
    every: std::time::Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Err(err) = trim_change_logs(&pool).await {
                        tracing::warn!("couldn't trim old change logs: {err:#}");
                    }
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

/// Waits for Ctrl-C (or SIGTERM on Unix), then notifies background tasks to stop.
async fn shutdown_signal(shutdown_tx: tokio::sync::watch::Sender<bool>) {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::warn!("couldn't install Ctrl-C handler: {err}");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::warn!("couldn't install SIGTERM handler: {err}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("received Ctrl-C; shutting down gracefully"),
        _ = terminate => tracing::info!("received SIGTERM; shutting down gracefully"),
    }
    let _ = shutdown_tx.send(true);
}

/// `owner_pool` is only used for the startup checks. Requests get a pool whose
/// connections run as `db::APP_ROLE`, so row-level security applies to all of them.
async fn serve(config: Config, owner_pool: sqlx::PgPool, store: BlobStore) -> anyhow::Result<()> {
    auth::check_permissions_table(&owner_pool).await?;
    db::check_row_level_security(&owner_pool).await?;
    let pool = db::connect_app(&owner_pool, &config.database_url).await?;
    owner_pool.close().await;
    // Today's upload count, carried on from before a restart.
    let upload_limits = std::sync::Arc::new(
        api::upload_limits::UploadLimits::load(&pool, config.max_upload_bytes, config.daily_upload_bytes).await?,
    );
    // Failed logins and share lookups, likewise.
    let rate_limits = std::sync::Arc::new(api::RateLimits::load(&pool).await?);
    let uploads = std::sync::Arc::new(api::uploads::Uploads::default());
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    // Mirrors waiting for changes hear of them through this.
    let blob_changes = std::sync::Arc::new(api::mirror::BlobChanges::default());
    tokio::spawn(api::mirror::listen(pool.clone(), blob_changes.clone()));
    prints_worker::spawn(pool.clone(), store.clone(), config.print_workers);
    spawn_change_log_trimmer(pool.clone(), CHANGE_LOG_TRIM_INTERVAL, shutdown_rx.clone());
    uploads.spawn_sweeper(shutdown_rx);
    let app = api::router(api::AppState {
        uploads,
        blob_changes,
        health: Default::default(),
        together: Default::default(),
        pool: pool.clone(),
        store,
        web_dir: config.web_dir.clone(),
        docs_dir: config.docs_dir.clone(),
        secure_cookies: config.secure_cookies,
        trust_proxy: config.trust_proxy,
        rate_limits: rate_limits.clone(),
        images: std::sync::Arc::new(storage::images::ImageCache::new(config.cache_dir.clone())),
        transcodes: std::sync::Arc::new(storage::transcode::TranscodeCache::new(
            config.cache_dir.clone(),
            config.transcode_kbps,
            config.transcode_cache_bytes,
        )),
        upload_limits: upload_limits.clone(),
    });
    let listener = tokio::net::TcpListener::bind(&config.bind)
        .await
        .with_context(|| format!("binding {}", config.bind))?;
    tracing::info!("listening on http://{}", config.bind);
    // `with_connect_info`: lets handlers see the client's address (for rate limiting).
    let app = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(shutdown_tx))
        .await?;
    if let Err(err) = rate_limits.flush().await {
        tracing::warn!("couldn't flush rate limits on shutdown: {err:#}");
    }
    if let Err(err) = upload_limits.flush().await {
        tracing::warn!("couldn't flush upload limits on shutdown: {err:#}");
    }
    Ok(())
}

/// `options` applies to every file (`uploaded_filename` is filled in per file).
async fn import(
    pool: sqlx::PgPool,
    store: BlobStore,
    paths: Vec<PathBuf>,
    options: IngestOptions,
) -> anyhow::Result<()> {
    let (mut created, mut duplicates, mut skipped, mut failed) = (0, 0, 0, 0);

    for path in paths {
        let options = IngestOptions {
            uploaded_filename: file_name(&path),
            local_path: Some(path.display().to_string()),
            ..options.clone()
        };

        let volume = options.volume.as_deref().unwrap_or(store.default_volume());
        let result = match ingest::receive_path(&store, &path, volume).await {
            Ok(pending) => ingest::ingest(&pool, &store, pending, options).await,
            Err(err) => Err(err),
        };
        match result {
            Ok(IngestOutcome::Created(id)) => {
                created += 1;
                println!("created    {id}  {}", path.display());
            }
            Ok(IngestOutcome::Duplicate(id)) => {
                duplicates += 1;
                // The CLI is the system and sees every track, so the id is always there.
                let id = id.map(|id| id.to_string()).unwrap_or_default();
                println!("duplicate  {id}  {}", path.display());
            }
            Err(err) if ingest::is_refusal(&err) => {
                skipped += 1;
                eprintln!("skipped    {}: {err}", path.display());
            }
            Err(err) => {
                failed += 1;
                eprintln!("error      {}: {err:#}", path.display());
            }
        }
    }

    println!("\n{created} created, {duplicates} duplicates, {skipped} skipped, {failed} failed");
    if skipped + failed > 0 {
        println!("Files that didn't import are listed on the Review page (with their audio).");
    }
    Ok(())
}

/// Where `acetate ingest` looks up group names (`--restrict-to`) and volumes.
enum Groups<'a> {
    /// This machine's database and storage.
    Local(&'a sqlx::PgPool, &'a BlobStore),
    /// The server `--server` sends to (volumes are checked there).
    Remote(&'a ingest_client::Server),
}

/// `acetate ingest`'s options from its arguments.
async fn ingest_options(args: &IngestArgs, groups: Groups<'_>) -> anyhow::Result<ingest_command::Options> {
    use crate::ingest::layouts::{ytdlp, Layout};
    let volume = match groups {
        Groups::Local(_, store) => cli_volume(store, args.volume.clone())?,
        Groups::Remote(_) => args.volume.clone(),
    };
    // `--videos`: no layout (clap allows none only then); videos don't read one.
    let layout = match (args.layout.unwrap_or(LayoutArg::Tags), args.platform.as_deref()) {
        (LayoutArg::Tags, None) => Layout::Tags,
        (LayoutArg::Ytdlp, Some(name)) => Layout::Ytdlp(ytdlp::Platform::named(name).map_err(anyhow::Error::msg)?),
        (LayoutArg::Ytdlp, None) => anyhow::bail!("--layout ytdlp needs --platform"),
        (_, Some(_)) => anyhow::bail!("--platform is only for --layout ytdlp"),
    };
    let origin = match &args.origin {
        Some(json) => Some(parse_source(json)?),
        None if layout == Layout::Tags && !args.videos => {
            anyhow::bail!("--layout tags needs --origin: where did the files come from?")
        }
        None => None,
    };
    let restrict_to = match (&args.restrict_to, groups) {
        (Some(names), Groups::Local(pool, _)) => Some(group_ids(pool, names).await?),
        (Some(names), Groups::Remote(server)) => Some(server.group_ids(&group_names(names)).await?),
        (None, _) => None,
    };
    Ok(ingest_command::Options {
        layout,
        origin,
        flag: args.flag.clone().filter(|f| !f.trim().is_empty()),
        status: args.status.clone(),
        restrict_to,
        volume,
        reflink_only: args.reflink_only,
        lax_artist_names: args.lax_artist_name,
        no_composers: args.no_composers,
        no_duplicate_merge: args.no_merge_duplicates,
        comment_links: !args.no_comment_links,
        resume_from: args.resume_from,
        filter: ingest_command::PathFilter::new(&args.include, &args.exclude)?,
        videos_only: args.videos,
        dry_run: args.dry_run,
    })
}

/// A `--volume` given on the command line, checked against the configured ones.
fn cli_volume(store: &BlobStore, volume: Option<String>) -> anyhow::Result<Option<String>> {
    if let Some(name) = &volume
        && !store.has_volume(name) {
            let names: Vec<&str> = store.volumes().iter().map(|v| v.name.as_str()).collect();
            anyhow::bail!("no storage volume called \"{name}\" (ACETATE_VOLUMES has: {})", names.join(", "));
        }
    Ok(volume)
}

/// Every volume the database has blobs on must be configured here (ACETATE_VOLUMES), or
/// those blobs couldn't be found: e.g. a database restored on another machine whose
/// configuration doesn't name the HDD volume yet.
async fn check_volumes(pool: &sqlx::PgPool, store: &BlobStore) -> anyhow::Result<()> {
    let mut tx = db::begin(pool, None).await?;
    let in_use = db::blobs::volumes_in_use(&mut tx).await?;
    let missing: Vec<String> = in_use
        .iter()
        .filter(|(name, _, _)| !store.has_volume(name))
        .map(|(name, blobs, _)| format!("{name} ({blobs} blobs)"))
        .collect();
    if !missing.is_empty() {
        anyhow::bail!(
            "the database has blobs on volumes that aren't configured: {}. Add them to \
             ACETATE_VOLUMES (name=/path), e.g. ACETATE_VOLUMES=main=/srv/acetate,archive=/mnt/hdd/acetate",
            missing.join(", ")
        );
    }
    Ok(())
}

/// Comma-separated group names -> their ids. Empty = no groups (admins only).
/// `--restrict-to friends, family` → the names.
fn group_names(names: &str) -> Vec<String> {
    names.split(',').map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect()
}

async fn group_ids(pool: &sqlx::PgPool, names: &str) -> anyhow::Result<Vec<Uuid>> {
    let names = group_names(names);
    let mut tx = db::begin(pool, None).await?;
    match db::groups::ids_by_name(&mut tx, &names).await? {
        Ok(ids) => Ok(ids),
        Err(unknown) => anyhow::bail!("unknown groups: {}", unknown.join(", ")),
    }
}

/// An `--origin`: either a source snapshot as JSON (`{"platform": ..., "data": {...}}`),
/// or just a word or two for where the file came from (`vk`, `a friend's drive`), which is
/// short for a custom source with that label: `{"platform":"custom","data":{"label":"vk"}}`.
fn parse_source(text: &str) -> anyhow::Result<ValidSource> {
    let source: NewSource = if text.trim_start().starts_with('{') {
        serde_json::from_str(text).context("invalid --origin JSON")?
    } else {
        if text.trim().is_empty() {
            anyhow::bail!("--origin is empty: say where the files came from");
        }
        NewSource {
            platform: "custom".to_string(),
            source_id: None,
            captured_at: None,
            secondary_source: None,
            data: serde_json::json!({ "label": text.trim() }),
        }
    };
    Ok(sources::validate(Kind::Track, source)?)
}

fn parse_sources(json: &str) -> anyhow::Result<Vec<ValidSource>> {
    let list: Vec<NewSource> = serde_json::from_str(json).context("invalid --sources JSON")?;
    let mut valid = Vec::new();
    for source in list {
        valid.push(sources::validate(Kind::Track, source)?);
    }
    Ok(valid)
}

/// The host:port/database part of a database URL, without the username and password.
fn database_host(url: &str) -> &str {
    url.rsplit_once('@').map_or(url, |(_, host)| host)
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    #[sqlx::test]
    async fn periodic_change_log_trimmer_trims_as_app_role(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
        let owner = PgPoolOptions::new().connect_with(connect.clone()).await?;
        let app = db::test_app_pool(connect).await?;
        let entity = Uuid::now_v7();
        sqlx::query("INSERT INTO library_changes (kind, entity_id, at) VALUES ('track', $1, now() - interval '100 days')")
            .bind(entity)
            .execute(&owner)
            .await?;
        sqlx::query(
            "INSERT INTO library_audience (kind, entity_id, everyone, admins, groups, xid, at)
             SELECT 'track', $1, true, true, '{}', xid, at FROM library_changes WHERE entity_id = $1",
        )
        .bind(entity)
        .execute(&owner)
        .await?;
        sqlx::query("INSERT INTO blob_changes (sha256, at) VALUES ($1, now() - interval '100 days')")
            .bind(storage::sha256_hex(b"old-blob"))
            .execute(&owner)
            .await?;

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let handle = spawn_change_log_trimmer(app.clone(), std::time::Duration::from_millis(20), shutdown_rx);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let remaining_lib: i64 = sqlx::query_scalar("SELECT count(*) FROM library_changes WHERE entity_id = $1")
                    .bind(entity)
                    .fetch_one(&owner)
                    .await
                    .unwrap();
                let remaining_aud: i64 = sqlx::query_scalar("SELECT count(*) FROM library_audience WHERE entity_id = $1")
                    .bind(entity)
                    .fetch_one(&owner)
                    .await
                    .unwrap();
                let remaining_blob: i64 = sqlx::query_scalar("SELECT count(*) FROM blob_changes WHERE at < now() - interval '90 days'")
                    .fetch_one(&owner)
                    .await
                    .unwrap();
                if remaining_lib == 0 && remaining_aud == 0 && remaining_blob == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await?;
        let _ = shutdown_tx.send(true);
        handle.await?;
        Ok(())
    }
}
