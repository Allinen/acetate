//! Merging artists when credits use aliases ("credited as"): the aliases go along, and
//! every credit ends up on the kept artist under the right name, whatever the two had.
//!
//! The library: see `rls_tests::setup` (artists Both and X, track O credited to Both).

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use super::rls_tests::{Library, make_track, setup};
use crate::db;
use crate::db::revisions::Source;
use crate::model::{Alias, ArtistData, Credit, TrackMetadata};

/// An artist with these aliases; returns (artist, alias ids in the same order).
async fn artist(lib: &Library, name: &str, aliases: &[&str]) -> anyhow::Result<(Uuid, Vec<Uuid>)> {
    let mut tx = db::begin(&lib.owner, None).await?;
    let id = db::ingest::find_or_create_artist(&mut tx, name).await?.id;
    let data = ArtistData {
        name: name.into(),
        aliases: aliases.iter().map(|a| Alias { id: None, name: a.to_string() }).collect(),
        ..Default::default()
    };
    db::revisions::write_artist(&mut tx, id, None, &data, Source::Edit, "").await?;
    let mut ids = Vec::new();
    for alias in aliases {
        let alias_id: Uuid = sqlx::query_scalar("SELECT id FROM artist_aliases WHERE artist_id = $1 AND alias = $2 AND listed")
            .bind(id)
            .bind(alias)
            .fetch_one(&mut *tx)
            .await?;
        ids.push(alias_id);
    }
    tx.commit().await?;
    Ok((id, ids))
}

/// A track credited to `artist` as `alias` (None: its name). Returns the track.
async fn credited(lib: &Library, title: &str, artist: Uuid, alias: Option<Uuid>) -> anyhow::Result<Uuid> {
    let mut tx = db::begin(&lib.owner, None).await?;
    let (track, _) = make_track(&mut tx, title, &[artist], None).await?;
    let variant: Uuid = sqlx::query_scalar("SELECT primary_variant_id FROM tracks WHERE id = $1").bind(track).fetch_one(&mut *tx).await?;
    let meta = TrackMetadata {
        title: title.into(),
        credits: vec![Credit { artist_id: artist, role: "primary".into(), alias_id: alias }],
        ..Default::default()
    };
    db::revisions::write_internal(&mut tx, track, variant, None, &meta, Source::Edit, "", false).await?;
    tx.commit().await?;
    Ok(track)
}

/// The track's credit now: (artist, the alias's name if any), and its artist text.
async fn credit_of(lib: &Library, track: Uuid) -> anyhow::Result<((Uuid, Option<String>), String)> {
    let credit: (Uuid, Option<String>) = sqlx::query_as(
        "SELECT c.artist_id, al.alias FROM track_credits c LEFT JOIN artist_aliases al ON al.id = c.alias_id WHERE c.track_id = $1",
    )
    .bind(track)
    .fetch_one(&lib.owner)
    .await?;
    let text: String = sqlx::query_scalar("SELECT artist_display FROM tracks WHERE id = $1").bind(track).fetch_one(&lib.owner).await?;
    Ok((credit, text))
}

async fn merge(lib: &Library, from: Uuid, into: Uuid, keep_name: bool) -> anyhow::Result<()> {
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    db::revisions::merge_artist(&mut tx, from, into, keep_name, false, "").await?;
    tx.commit().await?;
    Ok(())
}

#[sqlx::test]
async fn an_alias_named_like_the_kept_artist(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    // "Zed" has an alias "X" (the kept artist's own name), credited on T.
    let (zed, aliases) = artist(&lib, "Zed", &["X"]).await?;
    let t = credited(&lib, "Song T", zed, Some(aliases[0])).await?;
    merge(&lib, zed, lib.x, false).await?;
    // T is X's now, under X's own name (no alias needed: it's the same name).
    assert_eq!(credit_of(&lib, t).await?, ((lib.x, None), "X".to_string()));
    Ok(())
}

#[sqlx::test]
async fn an_alias_both_have(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let (zed, zed_aliases) = artist(&lib, "Zed", &["Zee"]).await?;
    let (ex, _) = artist(&lib, "Ex", &["Zee"]).await?;
    let t = credited(&lib, "Song T", zed, Some(zed_aliases[0])).await?;
    merge(&lib, zed, ex, false).await?;
    // Credited as Ex's own "Zee".
    assert_eq!(credit_of(&lib, t).await?, ((ex, Some("Zee".into())), "Zee".to_string()));
    Ok(())
}

#[sqlx::test]
async fn an_alias_only_the_merged_one_has(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let (zed, zed_aliases) = artist(&lib, "Zed", &["Zee"]).await?;
    let t = credited(&lib, "Song T", zed, Some(zed_aliases[0])).await?;
    merge(&lib, zed, lib.x, false).await?;
    // The alias moved to X: T still shows "Zee".
    assert_eq!(credit_of(&lib, t).await?, ((lib.x, Some("Zee".into())), "Zee".to_string()));
    Ok(())
}

#[sqlx::test]
async fn keeping_the_old_name(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let (zed, _) = artist(&lib, "Zed", &[]).await?;
    let t = credited(&lib, "Song T", zed, None).await?;
    merge(&lib, zed, lib.x, true).await?;
    // Credited to X as "Zed", an alias of X now.
    assert_eq!(credit_of(&lib, t).await?, ((lib.x, Some("Zed".into())), "Zed".to_string()));
    Ok(())
}

#[sqlx::test]
async fn artist_merge_records_audit_log_and_batches_variants_and_albums(
    _: PgPoolOptions,
    connect: PgConnectOptions,
) -> anyhow::Result<()> {
    use crate::model::{AlbumData, AlbumMembership, TrackFacts};

    let lib = setup(connect).await?;
    let (zed, _) = artist(&lib, "Zed", &["Zeddy"]).await?;
    let t1 = credited(&lib, "Track One", zed, None).await?;
    let t2 = credited(&lib, "Track Two", zed, None).await?;

    // Give t1 a second (non-primary) variant crediting Zed as well, and an album crediting Zed.
    let mut tx = db::begin(&lib.owner, None).await?;
    let (alt_var, _) = db::revisions::create_variant(&mut tx, t1, "Alt", None).await?;
    let album_id = db::revisions::create_album(
        &mut tx,
        &AlbumData {
            title: "Zed LP".into(),
            kind: "album".into(),
            release_date: None,
            credits: vec![Credit { artist_id: zed, role: "primary".into(), alias_id: None }],
        },
        Source::Edit,
        "",
    )
    .await?;
    tx.commit().await?;

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let merged = db::revisions::merge_artist(&mut tx, zed, lib.x, true, true, "same artist").await?;
    tx.commit().await?;

    assert_eq!(merged.variants, 3, "t1 primary, t1 alt, t2 primary");
    assert_eq!(merged.albums, 1);
    assert_eq!(merged.flagged, 2, "one merged_artist flag per track");

    // Non-primary variant was rewritten too.
    let mut tx = db::begin(&lib.owner, None).await?;
    let (_, alt_meta) = db::revisions::latest_internal(&mut tx, t1, alt_var).await?.unwrap();
    assert_eq!(alt_meta.credits[0].artist_id, lib.x);
    assert!(alt_meta.credits[0].alias_id.is_some());

    // Audit record is stored in `artist_merges` and surfaced on `get_artist`.
    let (keep_name, reason, moved): (bool, String, serde_json::Value) = sqlx::query_as(
        "SELECT keep_name, reason, moved FROM artist_merges WHERE id = $1 AND into_artist_id = $2 AND from_artist_id = $3",
    )
    .bind(merged.merge_id)
    .bind(lib.x)
    .bind(zed)
    .fetch_one(&mut *tx)
    .await?;
    assert!(keep_name);
    assert_eq!(reason, "same artist");
    assert_eq!(moved["variants"].as_array().unwrap().len(), 3);
    assert_eq!(moved["albums"].as_array().unwrap().len(), 1);
    assert_eq!(moved["flagged_tracks"].as_array().unwrap().len(), 2);
    drop(tx);

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let detail = db::catalog::get_artist(&mut tx, lib.x, false).await?.unwrap();
    assert_eq!(detail.merges.len(), 1);
    assert_eq!(detail.merges[0].id, merged.merge_id);
    assert_eq!(detail.merges[0].from_artist_id, zed);
    assert_eq!(detail.merges[0].from_name.as_deref(), Some("Zed"));
    assert_eq!(detail.merges[0].merged_by.as_deref(), Some("alice"));
    assert!(detail.merges[0].keep_name);
    assert_eq!(detail.merges[0].reason, "same artist");
    drop(tx);

    // Chained resolve_credits and resolve_albums: A -> B -> C (with explicit chain in DB)
    // resolve in a single recursive CTE and deduplicate collisions cleanly.
    let (a1, _) = artist(&lib, "Chain A", &[]).await?;
    let (a2, _) = artist(&lib, "Chain B", &[]).await?;
    merge(&lib, a1, a2, true).await?;
    merge(&lib, a2, lib.x, true).await?;
    // Writing a revision referencing the old first artist `a1` resolves all the way to `lib.x`
    // and keeps `a1`'s kept alias name ("Chain A").
    let mut tx = db::begin(&lib.owner, None).await?;
    let v1: Uuid = sqlx::query_scalar("SELECT primary_variant_id FROM tracks WHERE id = $1").bind(t2).fetch_one(&mut *tx).await?;
    let meta = TrackMetadata {
        title: "Track Two".into(),
        credits: vec![
            Credit { artist_id: a1, role: "primary".into(), alias_id: None },
            // Duplicate after resolution: dropped.
            Credit { artist_id: lib.x, role: "primary".into(), alias_id: None },
        ],
        ..Default::default()
    };
    db::revisions::write_internal(&mut tx, t2, v1, None, &meta, Source::Edit, "resolve chain", false).await?;
    tx.commit().await?;
    assert_eq!(credit_of(&lib, t2).await?, ((lib.x, Some("Chain A".into())), "Chain A".to_string()));

    // Chained resolve_albums: album_1 -> album_2 -> album_id.
    let mut tx = db::begin(&lib.owner, None).await?;
    let album_1 = db::revisions::create_album(&mut tx, &AlbumData { title: "A1".into(), ..Default::default() }, Source::Edit, "").await?;
    let album_2 = db::revisions::create_album(&mut tx, &AlbumData { title: "A2".into(), ..Default::default() }, Source::Edit, "").await?;
    db::album_merges::merge_album(&mut tx, album_1, album_2, "").await?;
    db::album_merges::merge_album(&mut tx, album_2, album_id, "").await?;
    let facts = TrackFacts {
        status: "released".into(),
        albums: vec![
            AlbumMembership { album_id: album_1, disc_number: Some(1), track_number: Some(9) },
            AlbumMembership { album_id, disc_number: Some(1), track_number: Some(2) },
        ],
        relations: Vec::new(),
    };
    db::revisions::write_external(&mut tx, t2, None, &facts, Source::Edit, "resolve album chain").await?;
    tx.commit().await?;
    let on: Vec<(Uuid, Option<i16>)> = sqlx::query_as("SELECT album_id, track_number FROM album_tracks WHERE track_id = $1")
        .bind(t2)
        .fetch_all(&lib.owner)
        .await?;
    assert_eq!(on, vec![(album_id, Some(2))], "direct membership wins over redirected duplicate");
    Ok(())
}
