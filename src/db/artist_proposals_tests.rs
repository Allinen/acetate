//! Artist proposals (`db::artist_proposals`, migration 0077): proposed once per key, adopted
//! as the edit and merge they describe (or refused when the library no longer fits them, and
//! then left open), rejected with why. Same setup as `rls_tests` (artists Both and X).

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use super::rls_tests::{setup, Library};
use crate::db;
use crate::db::artist_proposals::{Filter, Patch, Proposal};

fn proposal(key: &str, patch: Patch) -> Proposal {
    Proposal {
        key: key.into(),
        agent: "research.aliases/code".into(),
        job_id: Some("aliases-test".into()),
        patch,
        base: None,
        reason: "its old account was named this".into(),
        evidence: Vec::new(),
    }
}

fn alias(name: &str) -> Patch {
    Patch { aliases_add: vec![name.into()], ..Default::default() }
}

async fn aliases(lib: &Library, artist: Uuid) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT alias FROM artist_aliases WHERE artist_id = $1 AND listed ORDER BY alias").bind(artist).fetch_all(&lib.owner).await?)
}

#[sqlx::test]
async fn an_alias_is_added_once_adopted(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::artist_proposals::propose(&mut tx, lib.both, &proposal("alias:old", alias("Old Name"))).await?);
    assert!(!db::artist_proposals::propose(&mut tx, lib.both, &proposal("alias:old", alias("Old Name"))).await?, "the same key again: nothing new");
    let listed = db::artist_proposals::list(&mut tx, &Filter::default(), 10).await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].artist_name, "Both");
    tx.commit().await?;
    assert!(aliases(&lib, lib.both).await?.is_empty(), "nothing changes until it's adopted");

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let adopted = db::artist_proposals::adopt(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    assert!(adopted.merged.is_none());
    assert_eq!(aliases(&lib, lib.both).await?, ["Old Name"]);
    let (resolution, by): (String, Option<Uuid>) = sqlx::query_as("SELECT resolution, resolved_by FROM artist_proposals WHERE id = $1").bind(listed[0].id).fetch_one(&lib.owner).await?;
    assert_eq!((resolution.as_str(), by), ("adopted", Some(lib.alice)));

    // It's the artist's alias now, and so is its own name: neither fits again.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let again = db::artist_proposals::propose(&mut tx, lib.both, &proposal("alias:old:again", alias("Old Name"))).await;
    assert!(again.unwrap_err().to_string().contains("already"));
    let own_name = db::artist_proposals::propose(&mut tx, lib.both, &proposal("alias:name", alias("Both"))).await;
    assert!(own_name.unwrap_err().to_string().contains("already"));
    Ok(())
}

#[sqlx::test]
async fn a_name_that_is_another_artists_is_pointed_out(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::artist_proposals::propose(&mut tx, lib.both, &proposal("alias:x", alias("X"))).await?);
    let listed = db::artist_proposals::list(&mut tx, &Filter::default(), 10).await?;
    assert_eq!(listed[0].also_named, [("X".to_string(), "X".to_string())]);
    Ok(())
}

#[sqlx::test]
async fn a_duplicate_artist_is_merged_into_the_proposed_one(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let merge = Patch { merge_from: Some(lib.x), ..Default::default() };
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::artist_proposals::propose(&mut tx, lib.both, &proposal("merge:x", merge.clone())).await?);
    let listed = db::artist_proposals::list(&mut tx, &Filter::default(), 10).await?;
    assert_eq!(listed[0].merge_from_name.as_deref(), Some("X"));
    let adopted = db::artist_proposals::adopt(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    assert!(adopted.merged.is_some());
    let merged_into: Option<Uuid> = sqlx::query_scalar("SELECT merged_into FROM artists WHERE id = $1").bind(lib.x).fetch_one(&lib.owner).await?;
    assert_eq!(merged_into, Some(lib.both));
    assert_eq!(aliases(&lib, lib.both).await?, ["X"], "the merged artist's name is kept as an alias");

    // Nothing is left to merge, and an artist can't be merged into itself.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let gone = db::artist_proposals::propose(&mut tx, lib.both, &proposal("merge:x:again", merge)).await;
    assert!(gone.unwrap_err().to_string().contains("merged"));
    let itself = db::artist_proposals::propose(&mut tx, lib.both, &proposal("merge:self", Patch { merge_from: Some(lib.both), ..Default::default() })).await;
    assert!(itself.unwrap_err().to_string().contains("itself"));
    Ok(())
}

#[sqlx::test]
async fn an_artist_edited_since_the_base_leaves_the_proposal_open(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let base: Uuid = sqlx::query_scalar("SELECT id FROM artist_revisions WHERE artist_id = $1 ORDER BY id DESC LIMIT 1").bind(lib.both).fetch_one(&lib.owner).await?;
    let mut rename = proposal("rename", Patch { name: Some("Both, Renamed".into()), ..Default::default() });
    rename.base = Some(base);
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::artist_proposals::propose(&mut tx, lib.both, &rename).await?);
    // Someone adds an alias by hand meanwhile.
    let mut data = db::revisions::latest_artist_data(&mut tx, lib.both).await?;
    data.aliases.push(crate::model::Alias { id: None, name: "Elsewhere".into() });
    db::revisions::write_artist(&mut tx, lib.both, None, &data, db::revisions::Source::Edit, "").await?;
    let id = db::artist_proposals::list(&mut tx, &Filter::default(), 10).await?[0].id;
    let done = db::artist_proposals::adopt_many(&mut tx, &[id]).await?;
    assert_eq!((done.adopted.len(), done.refused.len()), (0, 1), "refused as stale");
    assert!(db::artist_proposals::resolve(&mut tx, id, "the artist went by this before").await?);
    tx.commit().await?;

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let settled = db::artist_proposals::list(&mut tx, &Filter { resolved: true, artist: None }, 10).await?;
    assert_eq!(settled[0].resolution, "the artist went by this before");
    Ok(())
}
