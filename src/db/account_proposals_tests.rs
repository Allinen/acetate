//! Account proposals (`db::account_proposals`, migration 0074): proposed once per key,
//! adopted as the source and grouping changes they describe (or refused when the library no
//! longer fits them, and then left open), rejected with why. Same setup as `rls_tests`.

use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use super::rls_tests::{setup, Library};
use crate::db;
use crate::db::account_proposals::{Change, Filter, NewGrouping, Proposal, Target};
use crate::model::sources::{self, Kind, NewSource, SourceOwner};

fn proposal(key: &str, account: i64, change: Change, to: Option<Target>, tracks: Vec<Uuid>) -> Proposal {
    Proposal {
        key: key.into(),
        agent: "research.accounts/code".into(),
        job_id: Some("accounts-test".into()),
        platform: "soundcloud".into(),
        data: json!({ "artist_id": account }),
        change,
        to,
        tracks,
        reason: "its uploads came after the artist's own".into(),
        evidence: Vec::new(),
    }
}

/// Puts SoundCloud account `account` on an artist, as the system (ingest does this).
async fn hold(lib: &Library, artist: Uuid, account: i64) -> anyhow::Result<()> {
    let mut tx = db::begin(&lib.owner, None).await?;
    let source = NewSource { platform: "soundcloud".into(), source_id: None, captured_at: None, secondary_source: None, data: json!({ "artist_id": account }) };
    db::sources::add_snapshot(&mut tx, SourceOwner::Artist(artist), &sources::validate(Kind::Artist, source)?).await?;
    tx.commit().await?;
    Ok(())
}

/// Who has the account now (not in the trash): ("artist" | "grouping", id).
async fn holders(lib: &Library, account: i64) -> anyhow::Result<Vec<(String, Uuid)>> {
    let rows: Vec<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "SELECT artist_id, grouping_id FROM sources WHERE platform = 'soundcloud' AND external_id = $1 AND trashed_at IS NULL ORDER BY id",
    )
    .bind(account.to_string())
    .fetch_all(&lib.owner)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| match r {
            (Some(a), _) => ("artist".to_string(), a),
            (None, Some(g)) => ("grouping".to_string(), g),
            _ => unreachable!(),
        })
        .collect())
}

#[sqlx::test]
async fn an_own_account_is_added_once_adopted(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let own = proposal("own:555", 555, Change::Add, None, Vec::new());
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::account_proposals::propose(&mut tx, Some(lib.both), &own).await?);
    assert!(!db::account_proposals::propose(&mut tx, Some(lib.both), &own).await?, "the same key again: nothing new");
    let listed = db::account_proposals::list(&mut tx, &Filter::default(), 10).await?;
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].artist_name.as_deref().unwrap_or_default(), listed[0].account.as_str()), ("Both", "555"));
    tx.commit().await?;
    assert!(holders(&lib, 555).await?.is_empty(), "nothing changes until it's adopted");

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let adopted = db::account_proposals::adopt(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    assert_eq!((adopted.grouping_id, adopted.tracks_added), (None, 0));
    assert_eq!(holders(&lib, 555).await?, [("artist".to_string(), lib.both)]);
    let (resolution, by): (String, Option<Uuid>) = sqlx::query_as("SELECT resolution, resolved_by FROM account_proposals WHERE id = $1")
        .bind(listed[0].id)
        .fetch_one(&lib.owner)
        .await?;
    assert_eq!((resolution.as_str(), by), ("adopted", Some(lib.alice)));

    // It's the artist's now: proposing it again doesn't fit.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let again = db::account_proposals::propose(&mut tx, Some(lib.both), &proposal("own:555:again", 555, Change::Add, None, Vec::new())).await;
    assert!(again.unwrap_err().to_string().contains("has the account already"));
    Ok(())
}

#[sqlx::test]
async fn a_reposters_account_moves_to_a_grouping_of_its_own_with_its_tracks(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    hold(&lib, lib.both, 573).await?;
    let to = Target { new_grouping: Some(NewGrouping { kind: "reposter".into(), name: "7xvn Archive".into() }), ..Default::default() };
    let moved = proposal("reposter:573", 573, Change::Move, Some(to.clone()), vec![lib.v, lib.o]);

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::account_proposals::propose(&mut tx, Some(lib.both), &moved).await?);
    let id = db::account_proposals::list(&mut tx, &Filter::default(), 10).await?[0].id;
    let adopted = db::account_proposals::adopt(&mut tx, id).await?;
    tx.commit().await?;

    let grouping = adopted.grouping_id.expect("a grouping was made");
    assert_eq!(adopted.tracks_added, 2);
    assert_eq!(holders(&lib, 573).await?, [("grouping".to_string(), grouping)], "off the artist (in its trash), on the grouping");
    let (kind, name): (String, String) = sqlx::query_as("SELECT kind, name FROM groupings WHERE id = $1").bind(grouping).fetch_one(&lib.owner).await?;
    assert_eq!((kind.as_str(), name.as_str()), ("reposter", "7xvn Archive"));
    let tracks: Vec<Uuid> = sqlx::query_scalar("SELECT track_id FROM grouping_tracks WHERE grouping_id = $1 ORDER BY track_id").bind(grouping).fetch_all(&lib.owner).await?;
    let mut want = vec![lib.v, lib.o];
    want.sort();
    assert_eq!(tracks, want);
    let trashed: i64 = sqlx::query_scalar("SELECT count(*) FROM sources WHERE artist_id = $1 AND external_id = '573' AND trashed_at IS NOT NULL")
        .bind(lib.both)
        .fetch_one(&lib.owner)
        .await?;
    assert_eq!(trashed, 1, "kept in the artist's trash, so ingest doesn't bring it back there");

    // The same account on another artist, moved after: into the grouping that has it, not a
    // second one.
    hold(&lib, lib.x, 573).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::account_proposals::propose(&mut tx, Some(lib.x), &proposal("reposter:573", 573, Change::Move, Some(to), vec![lib.h])).await?);
    let id = db::account_proposals::list(&mut tx, &Filter { artist: Some(lib.x), ..Default::default() }, 10).await?[0].id;
    let again = db::account_proposals::adopt(&mut tx, id).await?;
    tx.commit().await?;
    assert_eq!(again.grouping_id, Some(grouping));
    let groupings: i64 = sqlx::query_scalar("SELECT count(*) FROM groupings WHERE kind = 'reposter'").fetch_one(&lib.owner).await?;
    assert_eq!(groupings, 1);
    Ok(())
}

#[sqlx::test]
async fn an_account_that_moved_since_is_refused_and_stays_open(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    hold(&lib, lib.x, 42).await?;
    let to_both = Target { artist_id: Some(lib.both), ..Default::default() };
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::account_proposals::propose(&mut tx, Some(lib.x), &proposal("own:42:both", 42, Change::Move, Some(to_both.clone()), Vec::new())).await?);
    assert!(db::account_proposals::propose(&mut tx, Some(lib.x), &proposal("own:42:both:copy", 42, Change::Move, Some(to_both), Vec::new())).await?);
    let ids: Vec<Uuid> = db::account_proposals::list(&mut tx, &Filter::default(), 10).await?.into_iter().map(|p| p.id).collect();
    let done = db::account_proposals::adopt_many(&mut tx, &ids).await?;
    tx.commit().await?;
    assert_eq!((done.adopted.len(), done.refused.len()), (1, 1), "the second found the account gone from X");
    assert!(done.refused[0].message.contains("doesn't have the account"), "{}", done.refused[0].message);
    assert_eq!(holders(&lib, 42).await?, [("artist".to_string(), lib.both)]);
    let open: i64 = sqlx::query_scalar("SELECT count(*) FROM account_proposals WHERE resolved_at IS NULL").fetch_one(&lib.owner).await?;
    assert_eq!(open, 1, "the refused one stays open, to reject");
    Ok(())
}

#[sqlx::test]
async fn a_rejection_keeps_why_and_proposals_are_checked(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    hold(&lib, lib.both, 7).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    for (bad, why) in [
        (proposal("k", 8, Change::Move, Some(Target { artist_id: Some(lib.x), ..Default::default() }), Vec::new()), "doesn't have the account"),
        (proposal("k", 7, Change::Move, None, Vec::new()), "needs `to`"),
        (proposal("k", 7, Change::Move, Some(Target { artist_id: Some(lib.x), grouping_id: Some(lib.x), ..Default::default() }), Vec::new()), "one of"),
        (proposal("k", 7, Change::Move, Some(Target { new_grouping: Some(NewGrouping { kind: "Reposter".into(), name: "x".into() }), ..Default::default() }), Vec::new()), "kind of grouping"),
        (proposal("k", 7, Change::Move, Some(Target { artist_id: Some(lib.x), ..Default::default() }), vec![lib.v]), "`tracks` go with"),
        (proposal("k", 9, Change::Add, None, vec![lib.v]), "takes no"),
    ] {
        let err = db::account_proposals::propose(&mut tx, Some(lib.both), &bad).await.unwrap_err();
        assert!(err.to_string().contains(why), "{err} (wanted {why})");
    }
    assert!(db::account_proposals::propose(&mut tx, Some(lib.both), &proposal("label:7", 7, Change::Move, Some(Target { new_grouping: Some(NewGrouping { kind: "label".into(), name: "Half Full Records".into() }), ..Default::default() }), Vec::new())).await?);
    let id = db::account_proposals::list(&mut tx, &Filter::default(), 10).await?[0].id;
    assert!(db::account_proposals::resolve(&mut tx, id, "it's the artist's own label, run by them").await?);
    assert!(!db::account_proposals::resolve(&mut tx, id, "again").await?, "settled already");
    let settled = db::account_proposals::list(&mut tx, &Filter { resolved: true, account: Some(("soundcloud", "7")), ..Default::default() }, 10).await?;
    tx.commit().await?;
    assert_eq!(settled.len(), 1);
    assert_eq!((settled[0].resolution.as_str(), settled[0].resolved_by.as_deref()), ("it's the artist's own label, run by them", Some("alice")));
    assert_eq!(holders(&lib, 7).await?, [("artist".to_string(), lib.both)], "rejected: nothing moved");
    Ok(())
}

/// An account nobody holds (a reposter's, judged before any of its songs were ingested):
/// proposed on no artist, adopted as a grouping holding it (a new one, or one named), so
/// ingest files its songs there; refused once an artist or a grouping holds it.
#[sqlx::test]
async fn an_account_nobody_holds_goes_to_a_grouping(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let new = Target { new_grouping: Some(NewGrouping { kind: "reposter".into(), name: "Some Archive".into() }), ..Default::default() };
    let grouped = proposal("group:777", 777, Change::Group, Some(new.clone()), Vec::new());

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    for (artist, bad, why) in [
        (Some(lib.both), grouped.clone(), "proposed on no artist"),
        (None, proposal("own:777", 777, Change::Add, None, Vec::new()), "proposed on that artist"),
        (None, proposal("group:777:x", 777, Change::Group, Some(Target { artist_id: Some(lib.x), ..Default::default() }), Vec::new()), "`grouping_id`, `new_grouping`"),
        (None, proposal("group:777:none", 777, Change::Group, None, Vec::new()), "needs `to`"),
    ] {
        let err = db::account_proposals::propose(&mut tx, artist, &bad).await.unwrap_err().to_string();
        assert!(err.contains(why), "{}: {err}", bad.key);
    }
    assert!(db::account_proposals::propose(&mut tx, None, &grouped).await?);
    assert!(!db::account_proposals::propose(&mut tx, None, &grouped).await?, "the same key again: nothing new");
    // The same key on an artist is another proposal.
    hold(&lib, lib.x, 778).await?;
    let on_x = proposal("group:777", 778, Change::Move, Some(new), Vec::new());
    assert!(db::account_proposals::propose(&mut tx, Some(lib.x), &on_x).await?);
    tx.commit().await?;

    // Seen by anyone who may list them (it's about no artist); Carol can't see H, but this
    // isn't about H.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let listed = db::account_proposals::list(&mut tx, &Filter { account: Some(("soundcloud", "777")), ..Default::default() }, 10).await?;
    tx.rollback().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].artist_id, listed[0].artist_name.as_deref()), (None, None));

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let adopted = db::account_proposals::adopt(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    let grouping = adopted.grouping_id.expect("a grouping was made");
    assert_eq!(holders(&lib, 777).await?, [("grouping".to_string(), grouping)]);
    let (kind, name): (String, String) = sqlx::query_as("SELECT kind, name FROM groupings WHERE id = $1").bind(grouping).fetch_one(&lib.owner).await?;
    assert_eq!((kind.as_str(), name.as_str()), ("reposter", "Some Archive"));

    // Into a grouping named, with the tracks that came from it.
    let to_it = Target { grouping_id: Some(grouping), ..Default::default() };
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::account_proposals::propose(&mut tx, None, &proposal("group:779", 779, Change::Group, Some(to_it.clone()), vec![lib.o])).await?);
    let id = db::account_proposals::list(&mut tx, &Filter { account: Some(("soundcloud", "779")), ..Default::default() }, 10).await?[0].id;
    let adopted = db::account_proposals::adopt(&mut tx, id).await?;
    tx.commit().await?;
    assert_eq!((adopted.grouping_id, adopted.tracks_added), (Some(grouping), 1));
    assert_eq!(holders(&lib, 779).await?, [("grouping".to_string(), grouping)]);

    // Held since it was proposed (by an artist here): refused, and left open.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::account_proposals::propose(&mut tx, None, &proposal("group:780", 780, Change::Group, Some(to_it.clone()), Vec::new())).await?);
    tx.commit().await?;
    hold(&lib, lib.both, 780).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let id = db::account_proposals::list(&mut tx, &Filter { account: Some(("soundcloud", "780")), ..Default::default() }, 10).await?[0].id;
    let err = db::account_proposals::adopt(&mut tx, id).await.unwrap_err().to_string();
    assert!(err.contains("holds the account now"), "{err}");
    tx.rollback().await?;
    // And so is a new one, once a grouping holds the account.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let err = db::account_proposals::propose(&mut tx, None, &proposal("group:777:again", 777, Change::Group, Some(to_it), Vec::new())).await.unwrap_err().to_string();
    assert!(err.contains("holds the account now"), "{err}");
    Ok(())
}
