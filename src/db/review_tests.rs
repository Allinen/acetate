//! Review flags the server raises itself: what a track is missing (migration 0030).
//!
//! The library (see `rls_tests::setup`): V and H on album A, O on no album; none has a
//! cover; the release date isn't checked by default.

use serde_json::Value;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use super::rls_tests::{Library, setup};
use crate::db;
use crate::db::covers::{CoverOwner, NewCover};
use crate::storage::BlobStore;

/// The open flags of a track: (kind, id), sorted by kind.
async fn open(lib: &Library, track: Uuid) -> anyhow::Result<Vec<(String, Uuid)>> {
    Ok(sqlx::query_as("SELECT kind, id FROM review_flags WHERE track_id = $1 AND resolved_at IS NULL ORDER BY kind")
        .bind(track)
        .fetch_all(&lib.owner)
        .await?)
}

async fn kinds(lib: &Library, track: Uuid) -> anyhow::Result<Vec<String>> {
    Ok(open(lib, track).await?.into_iter().map(|(kind, _)| kind).collect())
}

/// A cover on `owner`, added by carol (committed). Returns its id.
async fn add_cover(lib: &Library, owner: CoverOwner) -> anyhow::Result<Uuid> {
    let dir = tempfile::tempdir()?;
    let sha = BlobStore::open(dir.path())?.put_bytes(Uuid::now_v7().as_bytes()).await?;
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let cover = NewCover { blob_sha256: &sha, mime: None, width: None, height: None, source: "upload", description: None };
    let id = db::covers::add(&mut tx, owner, &cover).await?;
    tx.commit().await?;
    Ok(id)
}

#[sqlx::test]
async fn whats_missing_is_flagged(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    assert_eq!(kinds(&lib, lib.v).await?, ["missing_cover"]);
    assert_eq!(kinds(&lib, lib.h).await?, ["missing_cover"]);
    assert_eq!(kinds(&lib, lib.o).await?, ["missing_album", "missing_cover"]);
    // Checked once, at commit: making a track and then its credits and album didn't
    // raise "no artists" or "no album" on the way (flags settled a moment later).
    let settled: i64 = sqlx::query_scalar("SELECT count(*) FROM review_flags WHERE resolved_at IS NOT NULL")
        .fetch_one(&lib.owner)
        .await?;
    assert_eq!(settled, 0);
    Ok(())
}

#[sqlx::test]
async fn a_fix_settles_the_flag(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let before = open(&lib, lib.v).await?;
    // A cover on the album: its tracks show it, so they aren't missing one anymore.
    add_cover(&lib, CoverOwner::Album(lib.album)).await?;
    assert!(kinds(&lib, lib.v).await?.is_empty());
    assert!(kinds(&lib, lib.h).await?.is_empty());
    assert_eq!(kinds(&lib, lib.o).await?, ["missing_album", "missing_cover"]);
    let (resolution, by): (String, Option<Uuid>) = sqlx::query_as("SELECT resolution, resolved_by FROM review_flags WHERE id = $1")
        .bind(before[0].1)
        .fetch_one(&lib.owner)
        .await?;
    assert_eq!((resolution.as_str(), by), ("fixed", Some(lib.carol)), "settled as fixed, by who fixed it");
    Ok(())
}

#[sqlx::test]
async fn marked_fine_stays_fine_until_it_comes_back(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    // O really has no cover: alice says so.
    let flag = open(&lib, lib.o).await?.into_iter().find(|(k, _)| k == "missing_cover").unwrap().1;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::review::resolve(&mut tx, flag, "fine as it is").await?);
    tx.commit().await?;
    // Checked again (an edit to it): still missing a cover, but nobody's asked again.
    sqlx::query("UPDATE tracks SET title = 'Other (edited)' WHERE id = $1").bind(lib.o).execute(&lib.owner).await?;
    assert_eq!(kinds(&lib, lib.o).await?, ["missing_album"]);

    // It gets a cover, which later goes to the trash: missing again, so flagged again.
    let cover = add_cover(&lib, CoverOwner::Track(lib.o)).await?;
    assert_eq!(kinds(&lib, lib.o).await?, ["missing_album"]);
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    assert!(db::covers::trash(&mut tx, cover).await?);
    tx.commit().await?;
    assert_eq!(kinds(&lib, lib.o).await?, ["missing_album", "missing_cover"]);
    Ok(())
}

#[sqlx::test]
async fn flags_are_in_the_catalog_and_its_deltas(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let issues = |rows: &str| -> Vec<(String, Vec<String>)> {
        let rows: Vec<Vec<Value>> = serde_json::from_str(rows).unwrap();
        rows.iter()
            .map(|r| {
                let kinds = r[1].as_array().unwrap().iter().map(|f| f[1].as_str().unwrap().to_string()).collect();
                (r[0].as_str().unwrap().to_string(), kinds)
            })
            .collect()
    };
    // carol's catalog: V and O (H is hidden from her), each with its flags.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let version = db::library::version(&mut tx).await?;
    let all = issues(&db::library::issues_json(&mut tx, None).await?);
    drop(tx);
    let o = all.iter().find(|(id, _)| *id == lib.o.to_string()).unwrap();
    assert_eq!(o.1, ["missing_album", "missing_cover"], "in review_kinds order");
    assert!(all.iter().any(|(id, _)| *id == lib.v.to_string()));
    assert!(!all.iter().any(|(id, _)| *id == lib.h.to_string()), "hidden from carol");

    // V gets a cover of its own: the flag is settled, and the delta has V, with no flags.
    add_cover(&lib, CoverOwner::Track(lib.v)).await?;
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let changes = db::library::changes_since(&mut tx, &version).await?;
    assert!(changes.tracks.contains(&lib.v));
    let delta = issues(&db::library::issues_json(&mut tx, Some(&changes.tracks)).await?);
    assert_eq!(delta.iter().find(|(id, _)| *id == lib.v.to_string()).unwrap().1, Vec::<String>::new());
    Ok(())
}

#[sqlx::test]
async fn checks_turn_on_and_off(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.owner, None).await?;
    // No track has a release date.
    assert_eq!(db::review::set_checked(&mut tx, "missing_date", true).await?, 3);
    tx.commit().await?;
    assert_eq!(kinds(&lib, lib.v).await?, ["missing_cover", "missing_date"]);

    let mut tx = db::begin(&lib.owner, None).await?;
    assert_eq!(db::review::set_checked(&mut tx, "missing_date", false).await?, 0);
    tx.commit().await?;
    assert_eq!(kinds(&lib, lib.v).await?, ["missing_cover"]);
    let resolution: String = sqlx::query_scalar("SELECT resolution FROM review_flags WHERE kind = 'missing_date' LIMIT 1")
        .fetch_one(&lib.owner)
        .await?;
    assert_eq!(resolution, "not checked anymore");

    // Only automatic ones can be turned off.
    let mut tx = db::begin(&lib.owner, None).await?;
    assert!(db::review::set_checked(&mut tx, "fix_later", false).await.is_err());
    Ok(())
}

#[sqlx::test]
async fn the_list_filters_automatic_kinds_and_tracks(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.owner, None).await?;
    db::review::flag_fix_later(&mut tx, lib.o, "check it").await?;
    tx.commit().await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let list = |filter: db::review::Filter<'static>| {
        let lib = &lib;
        async move {
            let mut tx = db::begin(&lib.app, Some(lib.alice)).await.unwrap();
            let mut kinds: Vec<String> = db::review::list(&mut tx, &filter, None, 100).await.unwrap().into_iter().map(|f| f.kind).collect();
            kinds.sort();
            kinds
        }
    };
    assert_eq!(list(db::review::Filter { automatic: Some(false), ..Default::default() }).await, ["fix_later"]);
    assert_eq!(list(db::review::Filter { track: Some(lib.o), ..Default::default() }).await, ["fix_later", "missing_album", "missing_cover"]);
    // The kinds, with names, for clients.
    let kinds = db::review::kinds(&mut tx).await?;
    let cover = kinds.iter().find(|k| k.kind == "missing_cover").unwrap();
    assert!(cover.automatic && cover.checked && cover.name == "No cover");
    Ok(())
}

#[sqlx::test]
async fn credits_in_the_title_are_flagged(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    for (title, flagged) in [("Song V (feat. X)", true), ("Song V w/ X", true), ("Song V [prod. X]", true), ("Defeat w/o you", false)] {
        sqlx::query("UPDATE tracks SET title = $2 WHERE id = $1").bind(lib.v).bind(title).execute(&lib.owner).await?;
        assert_eq!(kinds(&lib, lib.v).await?.contains(&"credits_in_title".to_string()), flagged, "{title}");
    }
    // Fixed (the title without them): settled.
    let settled: i64 = sqlx::query_scalar("SELECT count(*) FROM review_flags WHERE kind = 'credits_in_title' AND resolution = 'fixed'")
        .fetch_one(&lib.owner)
        .await?;
    assert_eq!(settled, 1, "raised once while the title had credits, settled once");
    Ok(())
}

#[sqlx::test]
async fn a_source_that_says_too_little_is_flagged(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let weak = |lib: &Library| {
        let lib = lib.owner.clone();
        async move {
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM review_flags WHERE track_id = $1 AND kind = 'weak_source' AND resolved_at IS NULL")
                .bind(lib_track(&lib).await?)
                .fetch_one(&lib)
                .await?;
            anyhow::Ok(n)
        }
    };
    async fn lib_track(pool: &sqlx::PgPool) -> anyhow::Result<Uuid> {
        Ok(sqlx::query_scalar("SELECT id FROM tracks WHERE title = 'Song V'").fetch_one(pool).await?)
    }
    assert_eq!(weak(&lib).await?, 0, "a label and a description say enough");

    // Its origin loses the description: a label alone.
    let source: Uuid = sqlx::query_scalar("SELECT id FROM sources WHERE track_id = $1").bind(lib.v).fetch_one(&lib.owner).await?;
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let label_only = crate::model::sources::validate(
        crate::model::sources::Kind::Track,
        crate::model::sources::NewSource { platform: "custom".into(), source_id: Some(source), captured_at: None, secondary_source: None, data: serde_json::json!({ "label": "test" }) },
    )?;
    db::sources::add_snapshot(&mut tx, crate::model::sources::SourceOwner::Track(lib.v), &label_only).await?;
    tx.commit().await?;
    assert_eq!(weak(&lib).await?, 1);

    // A real source: settled.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let netease = crate::model::sources::validate(
        crate::model::sources::Kind::Track,
        crate::model::sources::NewSource { platform: "netease".into(), source_id: None, captured_at: None, secondary_source: None, data: serde_json::json!({ "song_id": 12345 }) },
    )?;
    db::sources::add_snapshot(&mut tx, crate::model::sources::SourceOwner::Track(lib.v), &netease).await?;
    tx.commit().await?;
    assert_eq!(weak(&lib).await?, 0);
    let fixed: i64 = sqlx::query_scalar("SELECT count(*) FROM review_flags WHERE kind = 'weak_source' AND resolution = 'fixed'").fetch_one(&lib.owner).await?;
    assert_eq!(fixed, 1);
    Ok(())
}

#[sqlx::test]
async fn a_duplicate_merged_since_shows_where_it_went(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    // O looks like V and H; V looks like H.
    let mut tx = db::begin(&lib.owner, None).await?;
    db::review::flag_same_song(&mut tx, lib.o, &[lib.v, lib.h], "test").await?;
    db::review::flag_same_song(&mut tx, lib.v, &[lib.h], "test").await?;
    tx.commit().await?;
    // H was merged into V since (by hand here: only the redirect matters).
    sqlx::query("UPDATE tracks SET merged_into = $2 WHERE id = $1").bind(lib.h).bind(lib.v).execute(&lib.owner).await?;

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let flags = db::review::list(&mut tx, &db::review::Filter { kind: Some("possible_duplicate"), ..Default::default() }, None, 100).await?;
    let named = |track: Uuid| -> Vec<String> {
        let flag = flags.iter().find(|f| f.track_id == track).unwrap();
        flag.related_tracks.as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap().to_string()).collect()
    };
    // O's names V once (H is V now); V's names nothing (H is V itself).
    assert_eq!(named(lib.o), [lib.v.to_string()]);
    assert!(named(lib.v).is_empty());
    Ok(())
}

#[sqlx::test]
async fn every_automatic_review_kind_is_covered_and_indexed(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let auto_kinds: Vec<String> = sqlx::query_scalar(
        "SELECT word FROM vocabulary
         WHERE list = 'review_kind' AND (data ->> 'automatic')::boolean
         ORDER BY word",
    )
    .fetch_all(&lib.owner)
    .await?;
    assert_eq!(
        auto_kinds,
        [
            "credits_in_title",
            "missing_album",
            "missing_artists",
            "missing_cover",
            "missing_date",
            "missing_title",
            "weak_source",
        ],
        "automatic review_kind vocabulary drifted from the rules covered by review_tests"
    );

    let indexdef: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE schemaname = 'public' AND indexname = 'review_flags_one_open_automatic'",
    )
    .fetch_one(&lib.owner)
    .await?;
    for kind in &auto_kinds {
        assert!(indexdef.contains(&format!("'{kind}'")), "unique index is missing automatic kind `{kind}`: {indexdef}");
    }

    // Repeated check_track calls are idempotent and never duplicate open flags.
    sqlx::query("SELECT check_track($1)").bind(lib.o).execute(&lib.owner).await?;
    sqlx::query("SELECT check_track($1)").bind(lib.o).execute(&lib.owner).await?;
    assert_eq!(kinds(&lib, lib.o).await?, ["missing_album", "missing_cover"]);
    Ok(())
}

#[sqlx::test]
async fn missing_title_artists_and_date_rules_raise_and_settle(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    add_cover(&lib, CoverOwner::Album(lib.album)).await?;
    assert!(kinds(&lib, lib.v).await?.is_empty());

    // missing_title: empty and space-only titles raise; restoring settles.
    for blank in ["", "   "] {
        sqlx::query("UPDATE tracks SET title = $2 WHERE id = $1").bind(lib.v).bind(blank).execute(&lib.owner).await?;
        assert_eq!(kinds(&lib, lib.v).await?, ["missing_title"], "blank title {blank:?}");
    }
    sqlx::query("UPDATE tracks SET title = 'Song V' WHERE id = $1").bind(lib.v).execute(&lib.owner).await?;
    assert!(kinds(&lib, lib.v).await?.is_empty());

    // missing_artists: removing all credits raises; adding one back settles.
    sqlx::query("DELETE FROM track_credits WHERE track_id = $1").bind(lib.v).execute(&lib.owner).await?;
    assert_eq!(kinds(&lib, lib.v).await?, ["missing_artists"]);
    sqlx::query("INSERT INTO track_credits (track_id, artist_id, role, position) VALUES ($1, $2, 'primary', 0)")
        .bind(lib.v)
        .bind(lib.both)
        .execute(&lib.owner)
        .await?;
    assert!(kinds(&lib, lib.v).await?.is_empty());

    // missing_date: off by default, then catches NULL/empty/whitespace once enabled.
    let mut tx = db::begin(&lib.owner, None).await?;
    db::review::set_checked(&mut tx, "missing_date", true).await?;
    tx.commit().await?;
    assert_eq!(kinds(&lib, lib.v).await?, ["missing_date"]);
    sqlx::query("UPDATE tracks SET release_date = '2025-01-02' WHERE id = $1").bind(lib.v).execute(&lib.owner).await?;
    assert!(kinds(&lib, lib.v).await?.is_empty());
    sqlx::query("UPDATE tracks SET release_date = '   ' WHERE id = $1").bind(lib.v).execute(&lib.owner).await?;
    assert_eq!(kinds(&lib, lib.v).await?, ["missing_date"]);
    sqlx::query("UPDATE tracks SET release_date = '2025' WHERE id = $1").bind(lib.v).execute(&lib.owner).await?;
    assert!(kinds(&lib, lib.v).await?.is_empty());
    Ok(())
}

#[sqlx::test]
async fn credits_in_title_matches_every_pattern_and_respects_boundaries(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let cases = [
        ("Song (feat. Ann)", true),
        ("Song (FEAT Ann)", true),
        ("Song [ft. Ann]", true),
        ("Song {ft Ann}", true),
        ("Song - featuring Ann", true),
        ("feat. Ann", true),
        ("Song w/ Ann", true),
        ("Song W/ Ann", true),
        ("Song [prod. Bo]", true),
        ("Song (prod Bo)", true),
        ("Song - produced by Bo", true),
        ("Song prod.", true),
        ("Defeat", false),
        ("Defeat w/o you", false),
        ("Song W/O You", false),
        ("Featured Track", false),
        ("Production Notes", false),
        ("Soft Landing", false),
        ("Reproduced by Hand", false),
        ("Plain Title", false),
    ];
    for (title, expected) in cases {
        sqlx::query("UPDATE tracks SET title = $2 WHERE id = $1").bind(lib.v).bind(title).execute(&lib.owner).await?;
        assert_eq!(
            kinds(&lib, lib.v).await?.contains(&"credits_in_title".to_string()),
            expected,
            "title {title:?}"
        );
    }
    Ok(())
}

#[sqlx::test]
async fn main_album_precedence_and_album_updates_recheck_tracks(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    // Create a covered single and an uncovered real album.
    let mut tx = db::begin(&lib.owner, None).await?;
    let single = db::revisions::create_album(
        &mut tx,
        &crate::model::AlbumData { title: "Single S".into(), kind: "single".into(), ..Default::default() },
        crate::db::revisions::Source::Import,
        "",
    )
    .await?;
    let real_album = db::revisions::create_album(
        &mut tx,
        &crate::model::AlbumData { title: "Real Album".into(), kind: "album".into(), ..Default::default() },
        crate::db::revisions::Source::Import,
        "",
    )
    .await?;
    tx.commit().await?;
    add_cover(&lib, CoverOwner::Album(single)).await?;

    // Putting O on the covered single satisfies both missing_album and missing_cover.
    sqlx::query("INSERT INTO album_tracks (album_id, track_id) VALUES ($1, $2)")
        .bind(single)
        .bind(lib.o)
        .execute(&lib.owner)
        .await?;
    assert!(kinds(&lib, lib.o).await?.is_empty());

    // Adding O to an uncovered real album makes the real album its main_album -> missing_cover returns.
    sqlx::query("INSERT INTO album_tracks (album_id, track_id) VALUES ($1, $2)")
        .bind(real_album)
        .bind(lib.o)
        .execute(&lib.owner)
        .await?;
    assert_eq!(kinds(&lib, lib.o).await?, ["missing_cover"]);

    // Changing the real album to a single (albums_check_missing trigger) makes the older covered single win again.
    sqlx::query("UPDATE albums SET kind = 'single' WHERE id = $1")
        .bind(real_album)
        .execute(&lib.owner)
        .await?;
    assert!(kinds(&lib, lib.o).await?.is_empty());

    // Removing O from real_album and merging `single` away leaves O with no unmerged album -> missing_album + missing_cover.
    sqlx::query("DELETE FROM album_tracks WHERE album_id = $1 AND track_id = $2")
        .bind(real_album)
        .bind(lib.o)
        .execute(&lib.owner)
        .await?;
    sqlx::query("UPDATE albums SET merged_into = $2 WHERE id = $1")
        .bind(single)
        .bind(real_album)
        .execute(&lib.owner)
        .await?;
    assert_eq!(kinds(&lib, lib.o).await?, ["missing_album", "missing_cover"]);
    Ok(())
}

#[sqlx::test]
async fn weak_source_treats_unknown_trashed_and_bare_custom_as_weak(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    add_cover(&lib, CoverOwner::Album(lib.album)).await?;
    assert!(kinds(&lib, lib.v).await?.is_empty());

    // Trash V's initial source -> no sources left -> weak_source.
    let initial: Uuid = sqlx::query_scalar("SELECT id FROM sources WHERE track_id = $1").bind(lib.v).fetch_one(&lib.owner).await?;
    sqlx::query("UPDATE sources SET trashed_at = now() WHERE id = $1").bind(initial).execute(&lib.owner).await?;
    assert_eq!(kinds(&lib, lib.v).await?, ["weak_source"]);

    // An `unknown` platform source is still weak even with a description (migration 0089 rule).
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let unknown = crate::model::sources::validate(
        crate::model::sources::Kind::Track,
        crate::model::sources::NewSource {
            platform: "unknown".into(),
            source_id: None,
            captured_at: None,
            secondary_source: None,
            data: serde_json::json!({ "description": "found on an old hard drive" }),
        },
    )?;
    db::sources::add_snapshot(&mut tx, crate::model::sources::SourceOwner::Track(lib.v), &unknown).await?;
    tx.commit().await?;
    assert_eq!(kinds(&lib, lib.v).await?, ["weak_source"]);

    // A custom source with whitespace-only description and url is still weak.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let blank_custom = crate::model::sources::validate(
        crate::model::sources::Kind::Track,
        crate::model::sources::NewSource {
            platform: "custom".into(),
            source_id: None,
            captured_at: None,
            secondary_source: None,
            data: serde_json::json!({ "label": "archive", "description": "   ", "url": "  " }),
        },
    )?;
    let custom_id = db::sources::add_snapshot(&mut tx, crate::model::sources::SourceOwner::Track(lib.v), &blank_custom).await?.source_id;
    tx.commit().await?;
    assert_eq!(kinds(&lib, lib.v).await?, ["weak_source"]);

    // Adding a snapshot with a url (no description) makes the custom source strong.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let url_custom = crate::model::sources::validate(
        crate::model::sources::Kind::Track,
        crate::model::sources::NewSource {
            platform: "custom".into(),
            source_id: Some(custom_id),
            captured_at: None,
            secondary_source: None,
            data: serde_json::json!({ "label": "archive", "url": "https://example.com/track" }),
        },
    )?;
    db::sources::add_snapshot(&mut tx, crate::model::sources::SourceOwner::Track(lib.v), &url_custom).await?;
    tx.commit().await?;
    assert!(kinds(&lib, lib.v).await?.is_empty());

    // A newer bare snapshot makes it weak again; a structured platform source (qobuz) settles it.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let bare_again = crate::model::sources::validate(
        crate::model::sources::Kind::Track,
        crate::model::sources::NewSource {
            platform: "custom".into(),
            source_id: Some(custom_id),
            captured_at: None,
            secondary_source: None,
            data: serde_json::json!({ "label": "archive" }),
        },
    )?;
    db::sources::add_snapshot(&mut tx, crate::model::sources::SourceOwner::Track(lib.v), &bare_again).await?;
    tx.commit().await?;
    assert_eq!(kinds(&lib, lib.v).await?, ["weak_source"]);

    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let qobuz = crate::model::sources::validate(
        crate::model::sources::Kind::Track,
        crate::model::sources::NewSource {
            platform: "qobuz".into(),
            source_id: None,
            captured_at: None,
            secondary_source: None,
            data: serde_json::json!({ "song_id": 123456 }),
        },
    )?;
    let qobuz_id = db::sources::add_snapshot(&mut tx, crate::model::sources::SourceOwner::Track(lib.v), &qobuz).await?.source_id;
    tx.commit().await?;
    assert!(kinds(&lib, lib.v).await?.is_empty());

    // Trashing the strong source raises weak_source again.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    db::sources::trash(&mut tx, qobuz_id).await?;
    tx.commit().await?;
    assert_eq!(kinds(&lib, lib.v).await?, ["weak_source"]);
    Ok(())
}

#[sqlx::test]
async fn merging_a_track_settles_all_its_automatic_flags(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    // Make O lack title, artists, album, cover, and strong source all at once.
    sqlx::query("UPDATE tracks SET title = '' WHERE id = $1").bind(lib.o).execute(&lib.owner).await?;
    sqlx::query("DELETE FROM track_credits WHERE track_id = $1").bind(lib.o).execute(&lib.owner).await?;
    sqlx::query("UPDATE sources SET trashed_at = now() WHERE track_id = $1").bind(lib.o).execute(&lib.owner).await?;
    assert_eq!(
        kinds(&lib, lib.o).await?,
        ["missing_album", "missing_artists", "missing_cover", "missing_title", "weak_source"]
    );

    // Merging O into V settles every open automatic flag as `fixed` and empties track_missing.
    sqlx::query("UPDATE tracks SET merged_into = $2 WHERE id = $1").bind(lib.o).bind(lib.v).execute(&lib.owner).await?;
    assert!(kinds(&lib, lib.o).await?.is_empty());
    let unresolved_or_wrong: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM review_flags WHERE track_id = $1 AND (resolved_at IS NULL OR resolution <> 'fixed')",
    )
    .bind(lib.o)
    .fetch_one(&lib.owner)
    .await?;
    assert_eq!(unresolved_or_wrong, 0);
    let recorded: Vec<String> = sqlx::query_scalar("SELECT missing FROM track_missing WHERE track_id = $1")
        .bind(lib.o)
        .fetch_one(&lib.owner)
        .await?;
    assert!(recorded.is_empty());
    Ok(())
}

