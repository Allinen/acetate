//! The Review page's bulk tools (`db::review_bulk`, `review::resolve_many`) and the
//! catalog's `platforms` column (migration 0036) that `source:` filters on.
//!
//! The library (see `rls_tests::setup`): V (Both) and H (X, Both; restricted to friends)
//! on album A, O (Both) on no album.

use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use super::rls_tests::{Library, setup};
use crate::db;
use crate::db::review_bulk::Settled;
use crate::model::sources::{self, Kind, NewSource, SourceOwner};

async fn credited(lib: &Library, track: Uuid) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar("SELECT artist_id FROM track_credits WHERE track_id = $1 ORDER BY position")
        .bind(track)
        .fetch_all(&lib.owner)
        .await?)
}

async fn open_kinds(lib: &Library, track: Uuid) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT kind FROM review_flags WHERE track_id = $1 AND resolved_at IS NULL ORDER BY kind")
        .bind(track)
        .fetch_all(&lib.owner)
        .await?)
}

/// "Both" matched Both and X on each track; ingest chose Both. Returns the flags' ids.
async fn flag_ambiguous(lib: &Library, tracks: &[Uuid]) -> anyhow::Result<Vec<Uuid>> {
    let mut tx = db::begin(&lib.owner, None).await?;
    for &track in tracks {
        db::review::flag_ambiguous_artist(&mut tx, track, "Both", lib.both, &[lib.both, lib.x]).await?;
    }
    tx.commit().await?;
    let mut ids = Vec::new();
    for &track in tracks {
        ids.push(sqlx::query_scalar("SELECT id FROM review_flags WHERE track_id = $1 AND kind = 'ambiguous_artist'").bind(track).fetch_one(&lib.owner).await?);
    }
    Ok(ids)
}

#[sqlx::test]
async fn ambiguous_names_settle_on_one_artist(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let flags = flag_ambiguous(&lib, &[lib.v, lib.h, lib.o]).await?;

    // Carol can't see H: its flag is left alone.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let done = db::review_bulk::settle_ambiguous(&mut tx, &flags, lib.x, "").await?;
    tx.commit().await?;
    assert_eq!(done, Settled { settled: 2, changed: 2, skipped: 1 });
    assert_eq!(credited(&lib, lib.v).await?, [lib.x]);
    assert_eq!(credited(&lib, lib.o).await?, [lib.x]);
    assert_eq!(credited(&lib, lib.h).await?, [lib.x, lib.both], "not seen, not changed");
    let (resolution, reason): (String, String) = sqlx::query_as(
        "SELECT f.resolution, r.reason FROM review_flags f JOIN track_revisions r ON r.track_id = f.track_id
         WHERE f.id = $1 ORDER BY r.created_at DESC LIMIT 1",
    )
    .bind(flags[0])
    .fetch_one(&lib.owner)
    .await?;
    assert!(resolution.contains("credited \"X\""), "{resolution}");
    assert_eq!(reason, "ambiguous artist name: \"X\"");

    // Bob sees H: X is credited already, so the chosen Both's credit just goes (once is enough).
    let mut tx = db::begin(&lib.app, Some(lib.bob)).await?;
    let done = db::review_bulk::settle_ambiguous(&mut tx, &flags, lib.x, "it was X").await?;
    tx.commit().await?;
    assert_eq!(done, Settled { settled: 1, changed: 1, skipped: 2 }, "V's and O's are settled already");
    assert_eq!(credited(&lib, lib.h).await?, [lib.x]);
    Ok(())
}

#[sqlx::test]
async fn the_right_one_already_credited_just_settles(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let flags = flag_ambiguous(&lib, &[lib.v]).await?;
    let revisions = || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM track_revisions WHERE track_id = $1").bind(lib.v).fetch_one(&lib.owner);
    let before = revisions().await?;
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let done = db::review_bulk::settle_ambiguous(&mut tx, &flags, lib.both, "").await?;
    tx.commit().await?;
    assert_eq!(done, Settled { settled: 1, changed: 0, skipped: 0 });
    assert_eq!(revisions().await?, before, "no revision for nothing");
    assert!(!open_kinds(&lib, lib.v).await?.contains(&"ambiguous_artist".to_string()));
    // An artist that isn't there: nothing happens.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    assert!(db::review_bulk::settle_ambiguous(&mut tx, &flags, Uuid::now_v7(), "").await.is_err());
    Ok(())
}

#[sqlx::test]
async fn many_flags_resolve_at_once(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM review_flags WHERE kind = 'missing_cover' AND resolved_at IS NULL")
        .fetch_all(&lib.owner)
        .await?;
    assert_eq!(ids.len(), 3);
    // Carol resolves those she sees (not H's), once.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    assert_eq!(db::review::resolve_many(&mut tx, &ids, "covers later").await?, 2);
    assert_eq!(db::review::resolve_many(&mut tx, &ids, "again").await?, 0);
    tx.commit().await?;
    assert_eq!(open_kinds(&lib, lib.v).await?, Vec::<String>::new());
    assert_eq!(open_kinds(&lib, lib.o).await?, ["missing_album"]);
    assert_eq!(open_kinds(&lib, lib.h).await?, ["missing_cover"]);
    Ok(())
}

#[sqlx::test]
async fn tracks_on_no_album_become_singles(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let made = db::review_bulk::make_singles(&mut tx, &[lib.o, lib.v], "").await?;
    tx.commit().await?;
    assert_eq!(made.skipped, [lib.v], "V is on an album");
    assert_eq!(made.made.len(), 1);
    let single = made.made[0].album_id;
    let (title, kind): (String, String) = sqlx::query_as("SELECT title, kind FROM albums WHERE id = $1").bind(single).fetch_one(&lib.owner).await?;
    assert_eq!((title.as_str(), kind.as_str()), ("Other", "single"));
    let artists: Vec<Uuid> = sqlx::query_scalar("SELECT artist_id FROM album_credits WHERE album_id = $1").bind(single).fetch_all(&lib.owner).await?;
    assert_eq!(artists, [lib.both]);
    let on: (Uuid, Option<i16>, Option<i16>) = sqlx::query_as("SELECT album_id, disc_number, track_number FROM album_tracks WHERE track_id = $1")
        .bind(lib.o)
        .fetch_one(&lib.owner)
        .await?;
    assert_eq!(on, (single, Some(1), Some(1)));
    assert_eq!(open_kinds(&lib, lib.o).await?, ["missing_cover"], "no album settled itself");
    // Again: it's on one now.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    assert_eq!(db::review_bulk::make_singles(&mut tx, &[lib.o], "").await?.skipped, [lib.o]);
    Ok(())
}

#[sqlx::test]
async fn the_catalog_says_where_tracks_come_from(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let platforms = |rows: &str, track: Uuid| -> Value {
        let rows: Vec<Vec<Value>> = serde_json::from_str(rows).unwrap();
        let at = db::library::TRACK_COLUMNS.iter().position(|c| *c == "platforms").unwrap();
        rows.into_iter().find(|r| r[0] == json!(track)).unwrap()[at].clone()
    };
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let version = db::library::version(&mut tx).await?;
    tx.commit().await?;

    let mut tx = db::begin(&lib.owner, None).await?;
    let youtube = sources::validate(Kind::Track, NewSource { platform: "youtube".into(), source_id: None, captured_at: None, secondary_source: None, data: json!({ "song_id": "dQw4w9WgXcQ" }) })?;
    db::sources::add_snapshot(&mut tx, SourceOwner::Track(lib.v), &youtube).await?;
    tx.commit().await?;

    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    // The source changed the track: it's in the next delta.
    let changes = db::library::changes_since(&mut tx, &version).await?;
    assert_eq!(changes.tracks, [lib.v]);
    let rows = db::library::tracks_json(&mut tx, None).await?;
    assert_eq!(platforms(&rows, lib.v), json!(["custom", "youtube"]));
    assert_eq!(platforms(&rows, lib.o), json!(["custom"]));
    Ok(())
}

#[sqlx::test]
async fn proposals_adopt_in_bulk_each_on_its_own(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    use crate::db::review::Proposal;
    use crate::db::review_bulk::{Adopted, RefusedProposal};
    use crate::db::revisions::EditRejected;
    use crate::db::track_edits::{Failure, May};
    let lib = setup(connect).await?;
    let describe = |err: anyhow::Error| {
        let code = if matches!(err.downcast_ref::<EditRejected>(), Some(EditRejected::Stale { .. })) { "stale" } else { "error" };
        Failure { code: code.into(), message: err.to_string() }
    };
    let may = May { relations: true, sources: true };
    // O alone on a single of its own; V shares album A with H.
    let mut tx = db::begin(&lib.owner, None).await?;
    db::review_bulk::make_singles(&mut tx, &[lib.o], "").await?;
    tx.commit().await?;
    let base = |track: Uuid| {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT r.id FROM track_revisions r JOIN tracks t ON t.primary_variant_id = r.variant_id WHERE t.id = $1 ORDER BY r.id DESC LIMIT 1",
        )
        .bind(track)
        .fetch_one(&lib.owner)
    };
    let album_date = |track: Uuid| {
        sqlx::query_scalar::<_, Option<String>>("SELECT a.release_date FROM albums a JOIN album_tracks at ON at.album_id = a.id WHERE at.track_id = $1")
            .bind(track)
            .fetch_one(&lib.owner)
    };
    let a_before = album_date(lib.v).await?;
    let mut ids = Vec::new();
    let mut tx = db::begin(&lib.app, Some(lib.bob)).await?;
    for (track, related) in [
        (lib.o, json!({ "key": "date", "agent": "dates", "base_revision_id": base(lib.o).await?, "patch": { "release_date": "2021-03-04" } })),
        (lib.v, json!({ "key": "date", "agent": "dates", "base_revision_id": base(lib.v).await?, "patch": { "release_date": "2019-05-06" } })),
        // From the same revision as V's date: stale once that's adopted.
        (lib.v, json!({ "key": "title", "agent": "dates", "base_revision_id": base(lib.v).await?, "patch": { "title": "V!" } })),
        (lib.o, json!({ "key": "source", "agent": "other", "sources": [{ "platform": "custom", "data": { "label": "seen", "description": "a post" } }] })),
    ] {
        let proposal: Proposal = serde_json::from_value(related)?;
        db::review::propose(&mut tx, track, &proposal).await?;
        ids.push(sqlx::query_scalar::<_, Uuid>("SELECT id FROM review_flags WHERE track_id = $1 AND kind = 'proposal' AND related ->> 'key' = $2 AND resolved_at IS NULL")
            .bind(track)
            .bind(&proposal.key)
            .fetch_one(&mut *tx)
            .await?);
    }
    tx.commit().await?;
    let named: Vec<Uuid> = [ids.as_slice(), &[ids[0], Uuid::max()]].concat();
    let expected = Adopted { adopted: vec![ids[0], ids[1], ids[3]], stale: vec![ids[2]], refused: Vec::<RefusedProposal>::new(), missing: vec![Uuid::max()] };

    // A preview says the same and keeps nothing.
    let mut tx = db::begin(&lib.app, Some(lib.bob)).await?;
    assert_eq!(db::review_bulk::adopt_proposals(&mut tx, &named, may, describe).await?, expected);
    tx.rollback().await?;
    assert_eq!(open_kinds(&lib, lib.o).await?.iter().filter(|k| *k == "proposal").count(), 2);

    let mut tx = db::begin(&lib.app, Some(lib.bob)).await?;
    assert_eq!(db::review_bulk::adopt_proposals(&mut tx, &named, may, describe).await?, expected, "the same id twice counts once");
    tx.commit().await?;
    let date = |track: Uuid| sqlx::query_scalar::<_, Option<String>>("SELECT release_date FROM tracks WHERE id = $1").bind(track).fetch_one(&lib.owner);
    assert_eq!(date(lib.o).await?.as_deref(), Some("2021-03-04"));
    assert_eq!(date(lib.v).await?.as_deref(), Some("2019-05-06"));
    assert_eq!(album_date(lib.o).await?.as_deref(), Some("2021-03-04"), "its single follows");
    assert_eq!(album_date(lib.v).await?, a_before, "an album with other tracks doesn't");
    let sources: i64 = sqlx::query_scalar("SELECT count(*) FROM sources WHERE track_id = $1 AND platform = 'custom' AND trashed_at IS NULL").bind(lib.o).fetch_one(&lib.owner).await?;
    assert!(sources >= 1);
    let open: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM review_flags WHERE kind = 'proposal' AND resolved_at IS NULL").fetch_all(&lib.owner).await?;
    assert_eq!(open, [ids[2]], "only the stale one is left open");
    Ok(())
}

#[sqlx::test]
async fn bulk_merge_uses_audio_verdict_regardless_of_title(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    // V ("Visible") and O ("Orphan") have completely different titles, but an audio-identical
    // verdict allows bulk merge, whereas a non-identical verdict blocks it.
    let identical_related = json!({
        "tracks": [lib.o],
        "audio": { lib.o.to_string(): { "verdict": "identical", "summary": "identical" } }
    });
    let flag_id: Uuid = sqlx::query_scalar(
        "INSERT INTO review_flags (kind, track_id, related) VALUES ('possible_duplicate', $1, $2) RETURNING id",
    )
    .bind(lib.v)
    .bind(&identical_related)
    .fetch_one(&lib.owner)
    .await?;

    let mut tx = db::begin(&lib.app, Some(lib.bob)).await?;
    let merged = db::review_bulk::merge_duplicates(&mut tx, Some(&[flag_id]), "audio identical").await?;
    tx.commit().await?;
    assert_eq!(merged.merged.len(), 1);
    assert_eq!(merged.different, 0);

    // A non-identical audio verdict (e.g. different ending) is never bulk-merged, even if titles match.
    sqlx::query("UPDATE tracks SET title = (SELECT title FROM tracks WHERE id = $1) WHERE id = $2")
        .bind(lib.v)
        .bind(lib.h)
        .execute(&lib.owner)
        .await?;
    let partial_related = json!({
        "tracks": [lib.h],
        "audio": { lib.h.to_string(): { "verdict": "same_master_partial", "summary": "same master, partial match (70% / 100%)" } }
    });
    let flag2: Uuid = sqlx::query_scalar(
        "INSERT INTO review_flags (kind, track_id, related) VALUES ('possible_duplicate', $1, $2) RETURNING id",
    )
    .bind(lib.v)
    .bind(&partial_related)
    .fetch_one(&lib.owner)
    .await?;

    let mut tx = db::begin(&lib.app, Some(lib.bob)).await?;
    let skipped = db::review_bulk::merge_duplicates(&mut tx, Some(&[flag2]), "partial").await?;
    tx.commit().await?;
    assert_eq!(skipped.merged.len(), 0);
    assert_eq!(skipped.different, 1);
    Ok(())
}

#[sqlx::test]
async fn bulk_merge_picks_smarter_metadata_fields(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    // The smaller UUID is kept; give the merged track richer metadata on every field
    // (except keeping an older date on kept to test mixed-side picks).
    let (kept_id, merged_id) = if lib.v < lib.o { (lib.v, lib.o) } else { (lib.o, lib.v) };
    let mut tx = db::begin(&lib.app, Some(lib.bob)).await?;
    let kept_var: Uuid = sqlx::query_scalar("SELECT primary_variant_id FROM tracks WHERE id = $1").bind(kept_id).fetch_one(&mut *tx).await?;
    let merged_var: Uuid = sqlx::query_scalar("SELECT primary_variant_id FROM tracks WHERE id = $1").bind(merged_id).fetch_one(&mut *tx).await?;
    db::revisions::write_internal(
        &mut tx,
        kept_id,
        kept_var,
        None,
        &crate::model::TrackMetadata {
            title: "Short".into(),
            release_date: Some("2021".into()),
            genres: vec!["Pop".into()],
            comment: Some("ok".into()),
            credits: vec![crate::model::Credit { artist_id: lib.both, role: "primary".into(), alias_id: None }],
        },
        db::revisions::Source::Edit,
        "setup",
        false,
    )
    .await?;
    db::revisions::write_internal(
        &mut tx,
        merged_id,
        merged_var,
        None,
        &crate::model::TrackMetadata {
            title: "Short (Extended Mix)".into(),
            release_date: Some("2021-05-12".into()),
            genres: vec!["Alternative Rock".into()],
            comment: Some("much longer comment".into()),
            credits: vec![
                crate::model::Credit { artist_id: lib.both, role: "primary".into(), alias_id: None },
                crate::model::Credit { artist_id: lib.x, role: "featured".into(), alias_id: None },
            ],
        },
        db::revisions::Source::Edit,
        "setup",
        false,
    )
    .await?;
    db::revisions::write_external(
        &mut tx,
        merged_id,
        None,
        &crate::model::TrackFacts { status: "unreleased".into(), albums: vec![], relations: vec![] },
        db::revisions::Source::Edit,
        "setup",
    )
    .await?;
    tx.commit().await?;

    // Give kept a non-OG WAV and merged an OG MP3: the OG file should still win.
    sqlx::query("UPDATE files SET codec = 'wav', size_bytes = 50000000, original_filename = NULL WHERE id = (SELECT file_id FROM tracks WHERE id = $1)")
        .bind(kept_id)
        .execute(&lib.owner)
        .await?;
    sqlx::query("UPDATE files SET codec = 'mp3', size_bytes = 3000000, original_filename = 'song_og.mp3' WHERE id = (SELECT file_id FROM tracks WHERE id = $1)")
        .bind(merged_id)
        .execute(&lib.owner)
        .await?;
    let og_file_id: Uuid = sqlx::query_scalar("SELECT file_id FROM tracks WHERE id = $1").bind(merged_id).fetch_one(&lib.owner).await?;

    let related = json!({
        "tracks": [merged_id],
        "audio": { merged_id.to_string(): { "verdict": "identical", "summary": "identical" } }
    });
    let flag_id: Uuid = sqlx::query_scalar(
        "INSERT INTO review_flags (kind, track_id, related) VALUES ('possible_duplicate', $1, $2) RETURNING id",
    )
    .bind(kept_id)
    .bind(&related)
    .fetch_one(&lib.owner)
    .await?;

    let mut tx = db::begin(&lib.app, Some(lib.bob)).await?;
    let done = db::review_bulk::merge_duplicates(&mut tx, Some(&[flag_id]), "smart bulk").await?;
    tx.commit().await?;
    assert_eq!(done.merged.len(), 1);
    assert!(done.merged[0].merged_file_kept, "OG file wins even over higher-format non-OG file");

    let mut tx = db::begin(&lib.owner, None).await?;
    let (_, meta) = db::revisions::latest_internal(&mut tx, kept_id, kept_var).await?.unwrap();
    let (status, file_id): (String, Uuid) = sqlx::query_as("SELECT status, file_id FROM tracks WHERE id = $1").bind(kept_id).fetch_one(&mut *tx).await?;
    assert_eq!(meta.title, "Short (Extended Mix)");
    assert_eq!(meta.release_date.as_deref(), Some("2021-05-12"));
    assert_eq!(meta.genres, ["Alternative Rock"]);
    assert_eq!(meta.comment.as_deref(), Some("much longer comment"));
    assert_eq!(meta.credits.len(), 2);
    assert_eq!(status, "unreleased");
    assert_eq!(file_id, og_file_id);
    Ok(())
}

#[sqlx::test]
async fn bulk_merge_follows_multi_hop_redirect_chains_like_final_track(
    _: PgPoolOptions,
    connect: PgConnectOptions,
) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    // Create an extra unmerged track `d` and a two-hop merge chain: `o -> h` then `h -> v`
    // (simulating an unflattened multi-hop chain in the database so `final_track(o) == v`).
    let mut tx = db::begin(&lib.owner, None).await?;
    let (d, _) = super::rls_tests::make_track(&mut tx, "Fourth", &[lib.both], None).await?;
    // First merge `o` into `h`, then manually point `h.merged_into = v` (without flattening
    // `o.merged_into`) to exercise multi-hop traversal in `review_bulk::current()`.
    db::revisions::merge_tracks(&mut tx, lib.h, lib.o, &db::revisions::MergePicks::default(), None, None, "hop 1").await?;
    db::revisions::merge_tracks(&mut tx, lib.v, lib.h, &db::revisions::MergePicks::default(), None, None, "hop 2").await?;
    sqlx::query("UPDATE tracks SET merged_into = $2 WHERE id = $1").bind(lib.o).bind(lib.h).execute(&mut *tx).await?;
    tx.commit().await?;

    // Flag `d` as identical to the stale two-hop-merged track `o`: `current(o)` must resolve
    // through `final_track(o)` to `v` and merge `d` with `v`.
    let related = json!({
        "tracks": [lib.o],
        "audio": { lib.o.to_string(): { "verdict": "identical", "summary": "identical" } }
    });
    let flag_id: Uuid = sqlx::query_scalar(
        "INSERT INTO review_flags (kind, track_id, related) VALUES ('possible_duplicate', $1, $2) RETURNING id",
    )
    .bind(d)
    .bind(&related)
    .fetch_one(&lib.owner)
    .await?;

    let mut tx = db::begin(&lib.app, Some(lib.bob)).await?;
    let done = db::review_bulk::merge_duplicates(&mut tx, Some(&[flag_id]), "multi-hop").await?;
    tx.commit().await?;
    assert_eq!(done.merged.len(), 1);
    let pair = &done.merged[0];
    let mut ids = [pair.kept.id, pair.merged.id];
    ids.sort();
    let mut expected = [lib.v, d];
    expected.sort();
    assert_eq!(ids, expected, "resolved two-hop redirect to final track");
    Ok(())
}

#[sqlx::test]
async fn proposal_header_validation_counts_unicode_characters_consistently(
    _: PgPoolOptions,
    connect: PgConnectOptions,
) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let key_200 = "é".repeat(200); // 200 chars, 400 UTF-8 bytes
    let key_201 = "é".repeat(201);

    let mut tx = db::begin(&lib.app, Some(lib.bob)).await?;
    let ok_prop: db::review::Proposal = serde_json::from_value(json!({
        "key": key_200,
        "agent": "test",
        "status": "unreleased"
    }))?;
    assert!(db::review::propose(&mut tx, lib.v, &ok_prop).await?);

    let too_long: db::review::Proposal = serde_json::from_value(json!({
        "key": key_201,
        "agent": "test",
        "status": "unreleased"
    }))?;
    assert!(db::review::propose(&mut tx, lib.v, &too_long).await.is_err());
    Ok(())
}
