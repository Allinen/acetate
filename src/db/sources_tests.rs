//! An account pasted as a url has no id (`{"artist_permalinks": [...]}`): it's listed by
//! `accounts_without_id`, and gets its id later through `add_snapshot` with the source's id.
//! Same setup as `rls_tests`.

use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use super::rls_tests::{setup, Library};
use crate::db;
use crate::model::sources::{self, Kind, NewSource, SourceOwner};

async fn add(lib: &Library, artist: Uuid, source_id: Option<Uuid>, data: serde_json::Value) -> anyhow::Result<db::sources::AddedSnapshot> {
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let source = NewSource { platform: "soundcloud".into(), source_id, captured_at: None, secondary_source: None, data };
    let added = db::sources::add_snapshot(&mut tx, SourceOwner::Artist(artist), &sources::validate(Kind::Artist, source)?).await?;
    tx.commit().await?;
    Ok(added)
}

#[sqlx::test]
async fn a_pasted_account_is_listed_until_it_gets_its_id(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let pasted = add(&lib, lib.both, None, json!({ "artist_permalinks": ["grimazraelarchive"] })).await?;
    add(&lib, lib.both, None, json!({ "artist_id": 1, "artist_permalinks": ["deathncreed"] })).await?;

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let without = db::sources::accounts_without_id(&mut tx, "soundcloud").await?;
    assert_eq!(without.len(), 1);
    assert_eq!((without[0].kind, without[0].id, without[0].source_id), ("artist", lib.both, pasted.source_id));
    assert_eq!(without[0].data, json!({ "artist_permalinks": ["grimazraelarchive"] }));
    assert_eq!(db::sources::accounts(&mut tx, "soundcloud", None).await?.len(), 1, "the listing by id doesn't have it");
    tx.commit().await?;

    // Its id found: the same source, now with the id, and listed by it
    let given = add(&lib, lib.both, Some(pasted.source_id), json!({ "artist_id": 1033726462, "artist_permalinks": ["grimazraelarchive"] })).await?;
    assert_eq!(given.source_id, pasted.source_id);
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::sources::accounts_without_id(&mut tx, "soundcloud").await?.is_empty());
    let owners = db::sources::accounts(&mut tx, "soundcloud", Some(&["1033726462".to_string()])).await?;
    assert_eq!((owners.len(), owners[0].id), (1, lib.both));
    Ok(())
}

#[sqlx::test]
async fn an_id_is_given_once_and_never_twice_to_one_artist(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let pasted = add(&lib, lib.both, None, json!({ "artist_permalinks": ["kynlary"] })).await?;
    let other = add(&lib, lib.both, None, json!({ "artist_permalinks": ["amourakyn"] })).await?;
    add(&lib, lib.both, Some(pasted.source_id), json!({ "artist_id": 7 })).await?;

    // The artist has a source with that id: another can't be given it
    let err = add(&lib, lib.both, Some(other.source_id), json!({ "artist_id": 7 })).await.unwrap_err();
    assert!(err.to_string().contains("has the id 7 already"), "{err}");
    // A source with an id keeps it
    let err = add(&lib, lib.both, Some(pasted.source_id), json!({ "artist_id": 8 })).await.unwrap_err();
    assert!(err.to_string().contains("doesn't exist for this owner, platform and id"), "{err}");
    // Another artist's source can't be given one through this artist
    let err = add(&lib, lib.x, Some(other.source_id), json!({ "artist_id": 9 })).await.unwrap_err();
    assert!(err.to_string().contains("doesn't exist for this owner"), "{err}");
    Ok(())
}

#[sqlx::test]
async fn a_source_is_secondary_once_said_and_stays_so_when_not_said_again(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let flag = |secondary_source| {
        let source = NewSource { platform: "soundcloud".into(), source_id: None, captured_at: None, secondary_source, data: json!({ "song_id": 77, "song_permalink": "a/b" }) };
        sources::validate(Kind::Track, source)
    };
    async fn read(lib: &Library) -> sqlx::Result<Option<bool>> {
        sqlx::query_scalar("SELECT secondary_source FROM sources WHERE track_id = $1 AND external_id = '77'").bind(lib.o).fetch_one(&lib.owner).await
    }

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    db::sources::add_snapshot(&mut tx, SourceOwner::Track(lib.o), &flag(None)?).await?;
    tx.commit().await?;
    assert_eq!(read(&lib).await?, None, "nobody has said");

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let added = db::sources::add_snapshot(&mut tx, SourceOwner::Track(lib.o), &flag(Some(true))?).await?;
    tx.commit().await?;
    assert!(!added.created, "the same data: only the flag is set");
    assert_eq!(read(&lib).await?, Some(true));

    for (given, now) in [(None, Some(true)), (Some(false), Some(false))] {
        let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
        db::sources::add_snapshot(&mut tx, SourceOwner::Track(lib.o), &flag(given)?).await?;
        tx.commit().await?;
        assert_eq!(read(&lib).await?, now);
    }
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let listed = db::sources::list_for(&mut tx, lib.o).await?;
    assert_eq!(listed.iter().find(|s| s.external_id.as_deref() == Some("77")).map(|s| s.secondary_source), Some(Some(false)));
    Ok(())
}
