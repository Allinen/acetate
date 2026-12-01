//! Lost song proposals (`db::lost_song_proposals`, migration 0076): stored less what the lost
//! song has already, once per key; adopted as the sources and facts they add; refused when
//! there's nothing new, when a source is a track's or another lost song's (a duplicate), and
//! as stale when the date was changed since. Same setup as `rls_tests`.

use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use super::rls_tests::setup;
use crate::db;
use crate::db::extras::{About, Lost, LostStatus};
use crate::db::lost_song_proposals::{Filter, Proposal};
use crate::db::lost_songs::{Known, NewLostSong};
use crate::db::review::ProposedSource;
use crate::model::sources::{self, Kind, NewSource, SourceOwner};

fn sc(id: i64) -> NewSource {
    NewSource { platform: "soundcloud".into(), source_id: None, captured_at: None, secondary_source: None, data: json!({ "song_id": id, "song_permalink": format!("a/song-{id}") }) }
}

fn proposed(id: i64) -> ProposedSource {
    ProposedSource { platform: "soundcloud".into(), secondary_source: None, data: json!({ "song_id": id, "song_permalink": format!("a/song-{id}") }) }
}

fn proposal(key: &str, sources: Vec<ProposedSource>, release_date: Option<&str>, duration_ms: Option<i64>) -> Proposal {
    Proposal {
        key: key.into(),
        agent: "research.hunt/code".into(),
        job_id: Some("hunt-test".into()),
        sources,
        release_date: release_date.map(str::to_string),
        duration_ms,
        reason: "the artist's own upload, deleted".into(),
        evidence: Vec::new(),
    }
}

/// A lost song by X with SoundCloud song 99, of 2:30 and no date.
async fn gone(tx: &mut sqlx::PgConnection, x: Uuid) -> anyhow::Result<Uuid> {
    let lost = Lost { status: LostStatus::Lost, artists_shown: "X".into(), release_date: None, duration_ms: Some(150_000) };
    let new = NewLostSong { name: "Gone".into(), artist_ids: vec![x], lost, description: String::new(), sources: vec![sc(99)] };
    Ok(db::lost_songs::create(tx, &new, "").await?.expect("made"))
}

#[sqlx::test]
async fn what_a_lost_song_lacks_is_proposed_once_and_adopted(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let id = gone(&mut tx, lib.x).await?;
    // Song 99 and the length it has already: only song 100 and the date are new.
    let more = proposal("original:100", vec![proposed(99), proposed(100), proposed(100)], Some("2018-03-02"), Some(150_000));
    assert!(db::lost_song_proposals::propose(&mut tx, id, &more).await?.unwrap());
    assert!(!db::lost_song_proposals::propose(&mut tx, id, &more).await?.unwrap(), "the same key again: nothing new");
    let listed = db::lost_song_proposals::list(&mut tx, &Filter { artist: Some(lib.x), ..Default::default() }, 10).await?;
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].name.as_str(), listed[0].artists.clone()), ("Gone", vec!["X".to_string()]));
    let stored = &listed[0].proposal;
    assert_eq!(stored["sources"], json!([{ "platform": "soundcloud", "data": { "song_id": 100, "song_permalink": "a/song-100" } }]));
    assert_eq!((stored["release_date"].clone(), stored.get("duration_ms")), (json!("2018-03-02"), None));
    assert_eq!(listed[0].facts_was, json!({ "release_date": null }));
    assert!(db::lost_song_proposals::list(&mut tx, &Filter { artist: Some(lib.both), ..Default::default() }, 10).await?.is_empty());
    tx.commit().await?;

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let extra = db::extras::get(&mut tx, id).await?.unwrap();
    assert_eq!((extra.sources.len(), extra.lost.unwrap().release_date), (1, None), "nothing changes until it's adopted");
    let adopted = db::lost_song_proposals::adopt(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    assert_eq!((adopted.sources_added, adopted.facts_changed), (1, true));

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let extra = db::extras::get(&mut tx, id).await?.unwrap();
    let mut ids: Vec<String> = extra.sources.iter().filter_map(|s| s.external_id.clone()).collect();
    ids.sort();
    assert_eq!(ids, ["100", "99"]);
    let lost = extra.lost.unwrap();
    assert_eq!((lost.release_date.as_deref(), lost.duration_ms, lost.status), (Some("2018-03-02"), Some(150_000), LostStatus::Lost));
    let history = db::extras::history(&mut tx, id).await?;
    assert!(history.iter().any(|e| e.reason.starts_with("adopted research.hunt/code's lost song proposal")), "{history:?}");
    let (resolution, by): (String, Option<Uuid>) = sqlx::query_as("SELECT resolution, resolved_by FROM lost_song_proposals WHERE id = $1")
        .bind(listed[0].id)
        .fetch_one(&lib.owner)
        .await?;
    assert_eq!((resolution.as_str(), by), ("adopted", Some(lib.alice)));

    // It has all of it now.
    let again = db::lost_song_proposals::propose(&mut tx, id, &proposal("original:100:again", vec![proposed(100)], Some("2018-03-02"), None)).await;
    assert!(again.unwrap_err().to_string().contains("nothing new"));
    Ok(())
}

#[sqlx::test]
async fn a_source_another_has_is_a_duplicate_and_a_song_taken_off_isnt_proposed_on(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let id = gone(&mut tx, lib.x).await?;
    db::sources::add_snapshot(&mut tx, SourceOwner::Track(lib.v), &sources::validate(Kind::Track, sc(1))?).await?;
    let lost = Lost { status: LostStatus::Lost, artists_shown: String::new(), release_date: None, duration_ms: None };
    let other = NewLostSong { name: "Other".into(), artist_ids: vec![lib.x], lost, description: String::new(), sources: vec![sc(7)] };
    let other = db::lost_songs::create(&mut tx, &other, "").await?.unwrap();

    match db::lost_song_proposals::propose(&mut tx, id, &proposal("held", vec![proposed(1)], None, None)).await? {
        Err(Known::AlreadyHeld { track_id, .. }) => assert_eq!(track_id, lib.v),
        other => panic!("{other:?}"),
    }
    match db::lost_song_proposals::propose(&mut tx, id, &proposal("lost", vec![proposed(7)], None, None)).await? {
        Err(Known::AlreadyLost { extra_id, .. }) => assert_eq!(extra_id, other),
        other => panic!("{other:?}"),
    }
    let bad = db::lost_song_proposals::propose(&mut tx, id, &proposal("bad", vec![], Some("2019-13"), None)).await;
    assert!(bad.is_err(), "not a date");
    assert!(db::lost_song_proposals::list(&mut tx, &Filter::default(), 10).await?.is_empty());

    db::extras::set_hidden(&mut tx, id, true, "").await?;
    let hidden = db::lost_song_proposals::propose(&mut tx, id, &proposal("hidden", vec![proposed(5)], None, None)).await;
    assert!(hidden.unwrap_err().to_string().contains("lost song not found"));
    Ok(())
}

#[sqlx::test]
async fn a_date_changed_since_is_stale_and_stays_open(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let id = gone(&mut tx, lib.x).await?;
    assert!(db::lost_song_proposals::propose(&mut tx, id, &proposal("date", vec![], Some("2018"), None)).await?.unwrap());
    assert!(db::lost_song_proposals::propose(&mut tx, id, &proposal("copy", vec![proposed(100)], None, None)).await?.unwrap());
    tx.commit().await?;

    // Someone dates it by hand first.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let lost = Lost { status: LostStatus::Lost, artists_shown: "X".into(), release_date: Some("2017-06".into()), duration_ms: Some(150_000) };
    assert!(db::extras::edit(&mut tx, id, "Gone", "lost_song", &About::default(), Some(&lost), "").await?);
    let ids: Vec<Uuid> = db::lost_song_proposals::list(&mut tx, &Filter { extra: Some(id), ..Default::default() }, 10).await?.into_iter().map(|p| p.id).collect();
    let done = db::lost_song_proposals::adopt_many(&mut tx, &ids).await?;
    tx.commit().await?;
    assert_eq!((done.adopted.len(), done.refused.len()), (1, 1));
    assert!(done.refused[0].message.contains("changed by someone else"), "{}", done.refused[0].message);

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let open = db::lost_song_proposals::list(&mut tx, &Filter::default(), 10).await?;
    assert_eq!(open.iter().map(|p| p.id).collect::<Vec<_>>(), [done.refused[0].id], "the stale one stays open, to reject");
    assert_eq!(db::extras::get(&mut tx, id).await?.unwrap().lost.unwrap().release_date.as_deref(), Some("2017-06"));
    assert!(db::lost_song_proposals::resolve(&mut tx, open[0].id, "dated by hand").await?);
    assert!(!db::lost_song_proposals::resolve(&mut tx, open[0].id, "again").await?, "once");
    let settled = db::lost_song_proposals::list(&mut tx, &Filter { resolved: true, ..Default::default() }, 10).await?;
    assert_eq!(settled.iter().map(|p| p.resolution.as_str()).collect::<Vec<_>>(), ["adopted", "dated by hand"], "newest first");
    Ok(())
}
