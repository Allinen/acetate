//! Proposals (`db::proposals`, migration 0080), all three kinds: proposed once per key,
//! adopted as the changes they describe (or refused when the library no longer fits them, and
//! then left open), rejected with why, and following an artist merge. Same setup as
//! `rls_tests` (artists Both and X).

use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use super::account::{self, Change, NewGrouping, Target};
use super::artist::{self, Patch};
use super::lost_song;
use super::{Adopted, Details, Filter, Kind, May, Proposal};
use crate::db;
use crate::db::extras::{About, Lost, LostStatus};
use crate::db::lost_songs::{Known, NewLostSong};
use crate::db::review::ProposedSource;
use crate::db::rls_tests::{Library, setup};
use crate::model::sources::{self, Kind as SourceKind, NewSource, SourceOwner};

const MAY: May = May { sources: true };

/// Refusals as the API describes them to a person.
fn describe(err: anyhow::Error) -> db::track_edits::Failure {
    crate::api::failure(err)
}

/// Proposes an account proposal, on `artist` or on none.
async fn propose_account(tx: &mut sqlx::PgConnection, artist: Option<Uuid>, proposal: account::Proposal) -> anyhow::Result<bool> {
    Ok(db::proposals::propose(tx, MAY, artist, &Proposal::Account(proposal)).await?.expect("no lost song"))
}

async fn propose_artist(tx: &mut sqlx::PgConnection, artist: Uuid, proposal: artist::Proposal) -> anyhow::Result<bool> {
    Ok(db::proposals::propose(tx, MAY, Some(artist), &Proposal::Artist(proposal)).await?.expect("no lost song"))
}

async fn propose_lost(tx: &mut sqlx::PgConnection, extra: Uuid, proposal: lost_song::Proposal) -> anyhow::Result<Result<bool, Known>> {
    db::proposals::propose(tx, MAY, Some(extra), &Proposal::LostSong(proposal)).await
}

async fn adopt(tx: &mut sqlx::PgConnection, id: Uuid) -> anyhow::Result<Adopted> {
    db::proposals::adopt(tx, id, MAY).await?.ok_or_else(|| anyhow::anyhow!("no such open proposal"))
}

async fn adopt_account(tx: &mut sqlx::PgConnection, id: Uuid) -> anyhow::Result<account::Adopted> {
    match adopt(tx, id).await?.details {
        Details::Account(adopted) => Ok(adopted),
        other => panic!("{other:?}"),
    }
}

fn of_kind(kind: Kind) -> Filter<'static> {
    Filter { kind: Some(kind), ..Default::default() }
}

async fn open_count(lib: &Library) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM proposals WHERE resolved_at IS NULL").fetch_one(&lib.owner).await?)
}

// ---------------------------------------------------------------------------------------
// Accounts
// ---------------------------------------------------------------------------------------

fn account_proposal(key: &str, account: i64, change: Change, to: Option<Target>, tracks: Vec<Uuid>) -> account::Proposal {
    account::Proposal {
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
    db::sources::add_snapshot(&mut tx, SourceOwner::Artist(artist), &sources::validate(SourceKind::Artist, source)?).await?;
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
    let own = account_proposal("own:555", 555, Change::Add, None, Vec::new());
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_account(&mut tx, Some(lib.both), own.clone()).await?);
    assert!(!propose_account(&mut tx, Some(lib.both), own).await?, "the same key again: nothing new");
    let listed = db::proposals::list(&mut tx, &Filter::default(), 10).await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].kind, Kind::Account);
    assert_eq!((listed[0].artist_name.as_deref().unwrap_or_default(), listed[0].account.as_deref()), ("Both", Some("555")));
    tx.commit().await?;
    assert!(holders(&lib, 555).await?.is_empty(), "nothing changes until it's adopted");

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let adopted = adopt_account(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    assert_eq!((adopted.grouping_id, adopted.tracks_added), (None, 0));
    assert_eq!(holders(&lib, 555).await?, [("artist".to_string(), lib.both)]);
    let (resolution, by): (String, Option<Uuid>) = sqlx::query_as("SELECT resolution, resolved_by FROM proposals WHERE id = $1").bind(listed[0].id).fetch_one(&lib.owner).await?;
    assert_eq!((resolution.as_str(), by), ("adopted", Some(lib.alice)));

    // It's the artist's now: proposing it again doesn't fit.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let again = propose_account(&mut tx, Some(lib.both), account_proposal("own:555:again", 555, Change::Add, None, Vec::new())).await;
    assert!(again.unwrap_err().to_string().contains("has the account already"));
    Ok(())
}

#[sqlx::test]
async fn a_labels_account_moves_to_a_grouping_of_its_own_with_its_tracks(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    hold(&lib, lib.both, 573).await?;
    let to = Target { new_grouping: Some(NewGrouping { kind: "label".into(), name: "7xvn Archive".into() }), ..Default::default() };
    let moved = account_proposal("label:573", 573, Change::Move, Some(to.clone()), vec![lib.v, lib.o]);

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_account(&mut tx, Some(lib.both), moved).await?);
    let id = db::proposals::list(&mut tx, &Filter::default(), 10).await?[0].id;
    let adopted = adopt_account(&mut tx, id).await?;
    tx.commit().await?;

    let grouping = adopted.grouping_id.expect("a grouping was made");
    assert_eq!(adopted.tracks_added, 2);
    assert_eq!(holders(&lib, 573).await?, [("grouping".to_string(), grouping)], "off the artist (in its trash), on the grouping");
    let (kind, name): (String, String) = sqlx::query_as("SELECT kind, name FROM groupings WHERE id = $1").bind(grouping).fetch_one(&lib.owner).await?;
    assert_eq!((kind.as_str(), name.as_str()), ("label", "7xvn Archive"));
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
    assert!(propose_account(&mut tx, Some(lib.x), account_proposal("label:573", 573, Change::Move, Some(to), vec![lib.h])).await?);
    let id = db::proposals::list(&mut tx, &Filter { artist: Some(lib.x), ..Default::default() }, 10).await?[0].id;
    let again = adopt_account(&mut tx, id).await?;
    tx.commit().await?;
    assert_eq!(again.grouping_id, Some(grouping));
    let groupings: i64 = sqlx::query_scalar("SELECT count(*) FROM groupings WHERE kind = 'label'").fetch_one(&lib.owner).await?;
    assert_eq!(groupings, 1);
    Ok(())
}

#[sqlx::test]
async fn an_account_that_moved_since_is_refused_and_stays_open(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    hold(&lib, lib.x, 42).await?;
    let to_both = Target { artist_id: Some(lib.both), ..Default::default() };
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_account(&mut tx, Some(lib.x), account_proposal("own:42:both", 42, Change::Move, Some(to_both.clone()), Vec::new())).await?);
    assert!(propose_account(&mut tx, Some(lib.x), account_proposal("own:42:both:copy", 42, Change::Move, Some(to_both), Vec::new())).await?);
    let ids: Vec<Uuid> = db::proposals::list(&mut tx, &Filter::default(), 10).await?.into_iter().map(|p| p.id).collect();
    let done = db::proposals::adopt_many(&mut tx, &ids, MAY, describe).await?;
    tx.commit().await?;
    assert_eq!((done.adopted.len(), done.refused.len(), done.stale.len()), (1, 1, 0), "the second found the account gone from X");
    assert_eq!(done.refused[0].code, "invalid");
    assert!(done.refused[0].message.contains("doesn't have the account"), "{}", done.refused[0].message);
    assert_eq!(holders(&lib, 42).await?, [("artist".to_string(), lib.both)]);
    assert_eq!(open_count(&lib).await?, 1, "the refused one stays open, to reject");
    Ok(())
}

#[sqlx::test]
async fn an_account_that_isnt_the_artists_comes_off(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    hold(&lib, lib.both, 99).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_account(&mut tx, Some(lib.both), account_proposal("repost:99", 99, Change::Remove, None, Vec::new())).await?);
    let id = db::proposals::list(&mut tx, &Filter::default(), 10).await?[0].id;
    let adopted = adopt_account(&mut tx, id).await?;
    tx.commit().await?;
    assert_eq!((adopted.grouping_id, adopted.tracks_added), (None, 0));
    assert!(holders(&lib, 99).await?.is_empty(), "in the artist's trash, and on nothing else");
    Ok(())
}

#[sqlx::test]
async fn a_rejection_keeps_why_and_proposals_are_checked(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    hold(&lib, lib.both, 7).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    for (bad, why) in [
        (account_proposal("k", 8, Change::Move, Some(Target { artist_id: Some(lib.x), ..Default::default() }), Vec::new()), "doesn't have the account"),
        (account_proposal("k", 7, Change::Move, None, Vec::new()), "needs `to`"),
        (account_proposal("k", 7, Change::Move, Some(Target { artist_id: Some(lib.x), grouping_id: Some(lib.x), ..Default::default() }), Vec::new()), "one of"),
        (account_proposal("k", 7, Change::Move, Some(Target { new_grouping: Some(NewGrouping { kind: "Reposter".into(), name: "x".into() }), ..Default::default() }), Vec::new()), "kind of grouping"),
        (account_proposal("k", 7, Change::Move, Some(Target { artist_id: Some(lib.x), ..Default::default() }), vec![lib.v]), "`tracks` go with"),
        (account_proposal("k", 9, Change::Add, None, vec![lib.v]), "takes no"),
        (account_proposal("k", 8, Change::Remove, None, Vec::new()), "doesn't have the account"),
        (account_proposal("k", 7, Change::Remove, None, vec![lib.v]), "takes no"),
        (account_proposal("k", 7, Change::Remove, Some(Target { artist_id: Some(lib.x), ..Default::default() }), Vec::new()), "takes no"),
        (account_proposal("", 9, Change::Add, None, Vec::new()), "`key` is 1–200 characters"),
    ] {
        let err = propose_account(&mut tx, Some(lib.both), bad).await.unwrap_err();
        assert!(err.to_string().contains(why), "{err} (wanted {why})");
    }
    let to_new = Target { new_grouping: Some(NewGrouping { kind: "label".into(), name: "Half Full Records".into() }), ..Default::default() };
    assert!(propose_account(&mut tx, Some(lib.both), account_proposal("label:7", 7, Change::Move, Some(to_new), Vec::new())).await?);
    let id = db::proposals::list(&mut tx, &Filter::default(), 10).await?[0].id;
    assert!(db::proposals::resolve(&mut tx, id, "it's the artist's own label, run by them").await?);
    assert!(!db::proposals::resolve(&mut tx, id, "again").await?, "settled already");
    let settled = db::proposals::list(&mut tx, &Filter { resolved: true, account: Some(("soundcloud", "7")), ..Default::default() }, 10).await?;
    tx.commit().await?;
    assert_eq!(settled.len(), 1);
    assert_eq!((settled[0].resolution.as_str(), settled[0].resolved_by.as_deref()), ("it's the artist's own label, run by them", Some("alice")));
    assert_eq!(holders(&lib, 7).await?, [("artist".to_string(), lib.both)], "rejected: nothing moved");
    Ok(())
}

/// An account nobody holds (a label's, judged before any of its songs were ingested):
/// proposed on no artist, adopted as a grouping holding it (a new one, or one named), so
/// ingest files its songs there; refused once an artist or a grouping holds it.
#[sqlx::test]
async fn an_account_nobody_holds_goes_to_a_grouping(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let new = Target { new_grouping: Some(NewGrouping { kind: "label".into(), name: "Some Archive".into() }), ..Default::default() };
    let grouped = account_proposal("group:777", 777, Change::Group, Some(new.clone()), Vec::new());

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    for (artist, bad, why) in [
        (Some(lib.both), grouped.clone(), "proposed on no artist"),
        (None, account_proposal("own:777", 777, Change::Add, None, Vec::new()), "proposed on that artist"),
        (None, account_proposal("group:777:x", 777, Change::Group, Some(Target { artist_id: Some(lib.x), ..Default::default() }), Vec::new()), "`grouping_id`, `new_grouping`"),
        (None, account_proposal("group:777:none", 777, Change::Group, None, Vec::new()), "needs `to`"),
    ] {
        let key = bad.key.clone();
        let err = propose_account(&mut tx, artist, bad).await.unwrap_err().to_string();
        assert!(err.contains(why), "{key}: {err}");
    }
    assert!(propose_account(&mut tx, None, grouped.clone()).await?);
    assert!(!propose_account(&mut tx, None, grouped).await?, "the same key again: nothing new");
    // The same key on an artist is another proposal.
    hold(&lib, lib.x, 778).await?;
    let on_x = account_proposal("group:777", 778, Change::Move, Some(new), Vec::new());
    assert!(propose_account(&mut tx, Some(lib.x), on_x).await?);
    tx.commit().await?;

    // Seen by anyone who may list them (it's about no artist); Carol can't see H, but this
    // isn't about H.
    let mut tx = db::begin(&lib.app, Some(lib.carol)).await?;
    let listed = db::proposals::list(&mut tx, &Filter { account: Some(("soundcloud", "777")), ..Default::default() }, 10).await?;
    tx.rollback().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].artist_id, listed[0].artist_name.as_deref()), (None, None));

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let adopted = adopt_account(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    let grouping = adopted.grouping_id.expect("a grouping was made");
    assert_eq!(holders(&lib, 777).await?, [("grouping".to_string(), grouping)]);
    let (kind, name): (String, String) = sqlx::query_as("SELECT kind, name FROM groupings WHERE id = $1").bind(grouping).fetch_one(&lib.owner).await?;
    assert_eq!((kind.as_str(), name.as_str()), ("label", "Some Archive"));

    // Into a grouping named, with the tracks that came from it.
    let to_it = Target { grouping_id: Some(grouping), ..Default::default() };
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_account(&mut tx, None, account_proposal("group:779", 779, Change::Group, Some(to_it.clone()), vec![lib.o])).await?);
    let id = db::proposals::list(&mut tx, &Filter { account: Some(("soundcloud", "779")), ..Default::default() }, 10).await?[0].id;
    let adopted = adopt_account(&mut tx, id).await?;
    tx.commit().await?;
    assert_eq!((adopted.grouping_id, adopted.tracks_added), (Some(grouping), 1));
    assert_eq!(holders(&lib, 779).await?, [("grouping".to_string(), grouping)]);

    // Held since it was proposed (by an artist here): refused, and left open.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_account(&mut tx, None, account_proposal("group:780", 780, Change::Group, Some(to_it.clone()), Vec::new())).await?);
    tx.commit().await?;
    hold(&lib, lib.both, 780).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let id = db::proposals::list(&mut tx, &Filter { account: Some(("soundcloud", "780")), ..Default::default() }, 10).await?[0].id;
    let err = adopt_account(&mut tx, id).await.unwrap_err().to_string();
    assert!(err.contains("holds the account now"), "{err}");
    tx.rollback().await?;
    // And so is a new one, once a grouping holds the account.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let err = propose_account(&mut tx, None, account_proposal("group:777:again", 777, Change::Group, Some(to_it), Vec::new())).await.unwrap_err().to_string();
    assert!(err.contains("holds the account now"), "{err}");
    Ok(())
}

#[sqlx::test]
async fn an_accounts_link_comes_from_its_platform(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let mut linked = account_proposal("own:900", 900, Change::Add, None, Vec::new());
    linked.data = json!({ "artist_id": 900, "artist_permalinks": ["someone"] });
    assert!(propose_account(&mut tx, Some(lib.both), linked).await?);
    assert!(propose_account(&mut tx, Some(lib.both), account_proposal("own:901", 901, Change::Add, None, Vec::new())).await?);
    let listed = db::proposals::list(&mut tx, &Filter::default(), 10).await?;
    let url = |account: &str| listed.iter().find(|p| p.account.as_deref() == Some(account)).unwrap().account_url.clone();
    assert_eq!(url("900").as_deref(), Some("https://soundcloud.com/someone"));
    assert_eq!(url("901"), None, "no permalink to link to");
    Ok(())
}

#[sqlx::test]
async fn a_lost_songs_links_come_from_its_platform(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let id = gone(&mut tx, lib.x).await?;
    let linked = ProposedSource { platform: "soundcloud".into(), secondary_source: None, data: json!({ "song_id": 100, "song_permalinks": ["a/song-100"] }) };
    assert!(propose_lost(&mut tx, id, lost_proposal("links", vec![linked, proposed(101)], None, None)).await?.unwrap());
    let listed = db::proposals::list(&mut tx, &of_kind(Kind::LostSong), 10).await?;
    assert_eq!(listed[0].source_urls, [Some("https://soundcloud.com/a/song-100".to_string()), None], "one for each source, in order");
    Ok(())
}

#[sqlx::test]
async fn proposing_account_or_lost_song_changes_needs_edit_sources(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let cannot = May { sources: false };
    let own = Proposal::Account(account_proposal("own:555", 555, Change::Add, None, Vec::new()));
    let err = db::proposals::propose(&mut tx, cannot, Some(lib.both), &own).await.unwrap_err();
    assert!(err.downcast_ref::<db::proposals::NotAllowed>().is_some(), "{err}");
    // An artist proposal only edits metadata.
    let alias = Proposal::Artist(artist_proposal("alias:old", alias("Old Name")));
    assert!(db::proposals::propose(&mut tx, cannot, Some(lib.both), &alias).await?.unwrap());

    // Adopting in bulk refuses just the account one, as forbidden.
    assert!(propose_account(&mut tx, Some(lib.both), account_proposal("own:555", 555, Change::Add, None, Vec::new())).await?);
    let ids: Vec<Uuid> = db::proposals::list(&mut tx, &Filter::default(), 10).await?.into_iter().map(|p| p.id).collect();
    let done = db::proposals::adopt_many(&mut tx, &ids, cannot, describe).await?;
    assert_eq!((done.adopted.len(), done.stale.len(), done.missing.len()), (1, 0, 0));
    assert_eq!(done.adopted[0].kind, Kind::Artist);
    assert_eq!(done.refused.len(), 1);
    assert_eq!(done.refused[0].code, "forbidden");
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Artists
// ---------------------------------------------------------------------------------------

fn artist_proposal(key: &str, patch: Patch) -> artist::Proposal {
    artist::Proposal {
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

async fn latest_revision(lib: &Library, artist: Uuid) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar("SELECT id FROM artist_revisions WHERE artist_id = $1 ORDER BY id DESC LIMIT 1").bind(artist).fetch_one(&lib.owner).await?)
}

/// Someone changes the artist by hand: a new alias, so a new revision.
async fn edit_by_hand(tx: &mut sqlx::PgConnection, artist: Uuid, name: &str) -> anyhow::Result<()> {
    let mut data = db::revisions::latest_artist_data(tx, artist).await?;
    data.aliases.push(crate::model::Alias { id: None, name: name.into() });
    db::revisions::write_artist(tx, artist, None, &data, db::revisions::Source::Edit, "").await?;
    Ok(())
}

#[sqlx::test]
async fn an_alias_is_added_once_adopted(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_artist(&mut tx, lib.both, artist_proposal("alias:old", alias("Old Name"))).await?);
    assert!(!propose_artist(&mut tx, lib.both, artist_proposal("alias:old", alias("Old Name"))).await?, "the same key again: nothing new");
    let listed = db::proposals::list(&mut tx, &Filter::default(), 10).await?;
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].kind, listed[0].artist_name.as_deref()), (Kind::Artist, Some("Both")));
    assert_eq!((listed[0].platform.as_deref(), listed[0].extra_id, listed[0].artists.len(), listed[0].source_urls.len()), (None, None, 0, 0));
    tx.commit().await?;
    assert!(aliases(&lib, lib.both).await?.is_empty(), "nothing changes until it's adopted");

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let adopted = adopt(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    assert_eq!(adopted.details, Details::Artist(artist::Adopted { merged: None }));
    assert_eq!(aliases(&lib, lib.both).await?, ["Old Name"]);
    let (resolution, by): (String, Option<Uuid>) = sqlx::query_as("SELECT resolution, resolved_by FROM proposals WHERE id = $1").bind(listed[0].id).fetch_one(&lib.owner).await?;
    assert_eq!((resolution.as_str(), by), ("adopted", Some(lib.alice)));

    // It's the artist's alias now, and so is its own name: neither fits again.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let again = propose_artist(&mut tx, lib.both, artist_proposal("alias:old:again", alias("Old Name"))).await;
    assert!(again.unwrap_err().to_string().contains("already"));
    let own_name = propose_artist(&mut tx, lib.both, artist_proposal("alias:name", alias("Both"))).await;
    assert!(own_name.unwrap_err().to_string().contains("already"));
    Ok(())
}

#[sqlx::test]
async fn a_name_that_is_another_artists_is_pointed_out_in_any_case(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_artist(&mut tx, lib.both, artist_proposal("alias:x", alias("X"))).await?);
    // Only the case differs from the other artist's name.
    assert!(propose_artist(&mut tx, lib.both, artist_proposal("alias:lower", alias("x"))).await?);
    assert!(propose_artist(&mut tx, lib.both, artist_proposal("alias:free", alias("Nobody Else"))).await?);
    let listed = db::proposals::list(&mut tx, &Filter::default(), 10).await?;
    let also = |key: &str| listed.iter().find(|p| p.proposal["key"] == key).unwrap().also_named.clone();
    assert_eq!(also("alias:x"), [("X".to_string(), "X".to_string())]);
    assert_eq!(also("alias:lower"), [("x".to_string(), "X".to_string())]);
    assert!(also("alias:free").is_empty());

    // Not asked about settled ones.
    db::proposals::resolve(&mut tx, listed[0].id, "no").await?;
    let settled = db::proposals::list(&mut tx, &Filter { resolved: true, ..Default::default() }, 10).await?;
    assert!(settled[0].also_named.is_empty());
    Ok(())
}

#[sqlx::test]
async fn a_duplicate_artist_is_merged_into_the_proposed_one(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let merge = Patch { merge_from: Some(lib.x), ..Default::default() };
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_artist(&mut tx, lib.both, artist_proposal("merge:x", merge.clone())).await?);
    let listed = db::proposals::list(&mut tx, &Filter::default(), 10).await?;
    assert_eq!(listed[0].merge_from_name.as_deref(), Some("X"));
    let adopted = adopt(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    assert!(matches!(adopted.details, Details::Artist(artist::Adopted { merged: Some(_) })));
    let merged_into: Option<Uuid> = sqlx::query_scalar("SELECT merged_into FROM artists WHERE id = $1").bind(lib.x).fetch_one(&lib.owner).await?;
    assert_eq!(merged_into, Some(lib.both));
    assert_eq!(aliases(&lib, lib.both).await?, ["X"], "the merged artist's name is kept as an alias");

    // Nothing is left to merge, and an artist can't be merged into itself.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let gone = propose_artist(&mut tx, lib.both, artist_proposal("merge:x:again", merge)).await;
    assert!(gone.unwrap_err().to_string().contains("merged"));
    let itself = propose_artist(&mut tx, lib.both, artist_proposal("merge:self", Patch { merge_from: Some(lib.both), ..Default::default() })).await;
    assert!(itself.unwrap_err().to_string().contains("itself"));
    Ok(())
}

#[sqlx::test]
async fn an_artist_edited_since_the_base_leaves_the_proposal_open(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let base = latest_revision(&lib, lib.both).await?;
    let mut rename = artist_proposal("rename", Patch { name: Some("Both, Renamed".into()), ..Default::default() });
    rename.base = Some(base);
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_artist(&mut tx, lib.both, rename).await?);
    // Someone adds an alias by hand meanwhile.
    edit_by_hand(&mut tx, lib.both, "Elsewhere").await?;
    let id = db::proposals::list(&mut tx, &Filter::default(), 10).await?[0].id;
    let done = db::proposals::adopt_many(&mut tx, &[id], MAY, describe).await?;
    assert_eq!((done.adopted.len(), done.stale.clone(), done.refused.len()), (0, vec![id], 0), "stale");
    assert!(db::proposals::resolve(&mut tx, id, "the artist went by this before").await?);
    tx.commit().await?;

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let settled = db::proposals::list(&mut tx, &Filter { resolved: true, ..Default::default() }, 10).await?;
    assert_eq!(settled[0].resolution, "the artist went by this before");
    Ok(())
}

/// Without a `base`, a proposal keeps the name and disambiguation it would overwrite (`was`):
/// another proposal adopted first, or an alias added by hand, doesn't make it stale; a name
/// changed by hand does, and a merge doesn't care.
#[sqlx::test]
async fn only_what_a_proposal_overwrites_makes_it_stale(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_artist(&mut tx, lib.both, artist_proposal("alias", alias("Old Name"))).await?);
    assert!(propose_artist(&mut tx, lib.both, artist_proposal("rename", Patch { name: Some("Both, Renamed".into()), ..Default::default() })).await?);
    let listed = db::proposals::list(&mut tx, &Filter::default(), 10).await?;
    let by_key = |key: &str| listed.iter().find(|p| p.proposal["key"] == key).unwrap();
    assert_eq!(by_key("rename").was, json!({ "name": "Both" }));
    assert_eq!(by_key("alias").was, json!({}), "adding an alias overwrites nothing");
    // An alias added by hand, then both adopted together: the alias proposal's revision comes
    // between, and the rename is still over the name it was proposed over.
    edit_by_hand(&mut tx, lib.both, "Elsewhere").await?;
    let ids = [by_key("alias").id, by_key("rename").id];
    let done = db::proposals::adopt_many(&mut tx, &ids, MAY, describe).await?;
    assert_eq!((done.adopted.len(), done.stale.len(), done.refused.len()), (2, 0, 0), "{done:?}");
    tx.commit().await?;
    assert_eq!(db::revisions::latest_artist_data(&mut *db::begin(&lib.owner, None).await?, lib.both).await?.name, "Both, Renamed");
    assert_eq!(aliases(&lib, lib.both).await?, ["Elsewhere", "Old Name"]);

    // A name changed by hand since: the rename is stale, a merge isn't.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(propose_artist(&mut tx, lib.both, artist_proposal("rename:2", Patch { name: Some("Both, Again".into()), ..Default::default() })).await?);
    assert!(propose_artist(&mut tx, lib.both, artist_proposal("merge", Patch { merge_from: Some(lib.x), ..Default::default() })).await?);
    let mut data = db::revisions::latest_artist_data(&mut tx, lib.both).await?;
    data.name = "Both, By Hand".into();
    db::revisions::write_artist(&mut tx, lib.both, None, &data, db::revisions::Source::Edit, "").await?;
    let listed = db::proposals::list(&mut tx, &Filter::default(), 10).await?;
    let rename = listed.iter().find(|p| p.proposal["key"] == "rename:2").unwrap().id;
    let merge = listed.iter().find(|p| p.proposal["key"] == "merge").unwrap().id;
    let done = db::proposals::adopt_many(&mut tx, &[rename, merge], MAY, describe).await?;
    assert_eq!(done.stale, [rename], "the rename would overwrite the hand edit");
    assert_eq!(done.adopted.iter().map(|a| a.id).collect::<Vec<_>>(), [merge], "a merge doesn't depend on the artist's own data");
    tx.commit().await?;
    assert_eq!(db::revisions::latest_artist_data(&mut *db::begin(&lib.owner, None).await?, lib.both).await?.name, "Both, By Hand");
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Following an artist merge
// ---------------------------------------------------------------------------------------

#[sqlx::test]
async fn proposals_follow_an_artist_merged_into_another(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    hold(&lib, lib.x, 321).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let mut rename = artist_proposal("rename", Patch { name: Some("Xylophone".into()), ..Default::default() });
    rename.base = Some(latest_revision(&lib, lib.x).await?);
    assert!(propose_artist(&mut tx, lib.x, rename).await?);
    let to_label = Target { new_grouping: Some(NewGrouping { kind: "label".into(), name: "Some Archive".into() }), ..Default::default() };
    assert!(propose_account(&mut tx, Some(lib.x), account_proposal("move:321", 321, Change::Move, Some(to_label), Vec::new())).await?);
    // Both has a proposal of the same kind and key already, and one to merge X into it.
    assert!(propose_artist(&mut tx, lib.both, artist_proposal("alias:dup", alias("Dup"))).await?);
    assert!(propose_artist(&mut tx, lib.x, artist_proposal("alias:dup", alias("Dup"))).await?);
    assert!(propose_artist(&mut tx, lib.x, artist_proposal("merge:both", Patch { merge_from: Some(lib.both), ..Default::default() })).await?);
    let by_key = |listed: &[db::proposals::Listed], key: &str| listed.iter().position(|p| p.proposal["key"] == key).unwrap();

    db::revisions::merge_artist(&mut tx, lib.x, lib.both, true, false, "").await?;
    tx.commit().await?;

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let open = db::proposals::list(&mut tx, &Filter::default(), 10).await?;
    let mut keys: Vec<&str> = open.iter().map(|p| p.proposal["key"].as_str().unwrap()).collect();
    keys.sort();
    assert_eq!(keys, ["alias:dup", "move:321", "rename"], "the others were settled");
    assert!(open.iter().all(|p| p.artist_id == Some(lib.both)));

    let rename = &open[by_key(&open, "rename")];
    assert_eq!(rename.was, json!({ "name": "X" }), "still the name it was proposed over");
    assert!(rename.proposal.get("base").is_none(), "a revision of the artist merged away");
    assert_eq!(open[by_key(&open, "move:321")].was, json!({}), "an account proposal has none");

    let settled = db::proposals::list(&mut tx, &Filter { resolved: true, ..Default::default() }, 10).await?;
    let why = |key: &str| settled.iter().find(|p| p.proposal["key"] == key && p.artist_id == Some(lib.x)).map(|p| p.resolution.clone());
    assert_eq!(why("alias:dup").as_deref(), Some("the same proposal is open on the artist it was merged into"));
    assert_eq!(why("merge:both").as_deref(), Some("the artists were merged"));
    assert_eq!(settled.len(), 2);
    assert!(settled.iter().all(|p| p.resolved_by.as_deref() == Some("alice")));

    // The moved account proposal adopts, now about the artist it was merged into: the account
    // came along with the artist's sources, so it's Both's to move. The rename was proposed
    // over X's name, not Both's: stale, for a person to look at.
    let moved = open[by_key(&open, "move:321")].id;
    let renamed = open[by_key(&open, "rename")].id;
    let done = db::proposals::adopt_many(&mut tx, &[renamed, moved], MAY, describe).await?;
    assert!(done.refused.is_empty(), "{done:?}");
    assert_eq!((done.adopted.iter().map(|a| a.id).collect::<Vec<_>>(), done.stale.clone()), (vec![moved], vec![renamed]));
    assert_eq!(db::revisions::latest_artist_data(&mut tx, lib.both).await?.name, "Both");
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Lost songs
// ---------------------------------------------------------------------------------------

fn sc(id: i64) -> NewSource {
    NewSource { platform: "soundcloud".into(), source_id: None, captured_at: None, secondary_source: None, data: json!({ "song_id": id, "song_permalink": format!("a/song-{id}") }) }
}

fn proposed(id: i64) -> ProposedSource {
    ProposedSource { platform: "soundcloud".into(), secondary_source: None, data: json!({ "song_id": id, "song_permalink": format!("a/song-{id}") }) }
}

fn copy(id: i64, secondary: bool) -> ProposedSource {
    ProposedSource { secondary_source: Some(secondary), ..proposed(id) }
}

fn lost_proposal(key: &str, sources: Vec<ProposedSource>, release_date: Option<&str>, duration_ms: Option<i64>) -> lost_song::Proposal {
    lost_song::Proposal {
        key: key.into(),
        agent: "research.hunt/code".into(),
        job_id: Some("hunt-test".into()),
        sources,
        remove_sources: Vec::new(),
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

/// The lost song's sources by platform id, with their secondary flag.
async fn flags(tx: &mut sqlx::PgConnection, extra: Uuid) -> anyhow::Result<Vec<(String, Option<bool>)>> {
    let mut flags: Vec<(String, Option<bool>)> =
        db::extras::get(tx, extra).await?.unwrap().sources.iter().map(|s| (s.external_id.clone().unwrap_or_default(), s.secondary_source)).collect();
    flags.sort();
    Ok(flags)
}

#[sqlx::test]
async fn what_a_lost_song_lacks_is_proposed_once_and_adopted(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let id = gone(&mut tx, lib.x).await?;
    // Song 99 and the length it has already: only song 100 and the date are new.
    let more = lost_proposal("original:100", vec![proposed(99), proposed(100), proposed(100)], Some("2018-03-02"), Some(150_000));
    assert!(propose_lost(&mut tx, id, more.clone()).await?.unwrap());
    assert!(!propose_lost(&mut tx, id, more).await?.unwrap(), "the same key again: nothing new");
    let listed = db::proposals::list(&mut tx, &Filter { artist: Some(lib.x), ..Default::default() }, 10).await?;
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].kind, listed[0].extra_id, listed[0].artist_id), (Kind::LostSong, Some(id), None));
    assert_eq!((listed[0].name.as_deref(), listed[0].artists.clone()), (Some("Gone"), vec!["X".to_string()]));
    let stored = &listed[0].proposal;
    assert_eq!(stored["sources"], json!([{ "platform": "soundcloud", "data": { "song_id": 100, "song_permalink": "a/song-100" } }]));
    assert_eq!((stored["release_date"].clone(), stored.get("duration_ms")), (json!("2018-03-02"), None));
    assert_eq!(listed[0].was, json!({ "release_date": null }));
    assert_eq!(listed[0].source_urls, [None], "no permalinks to link to");
    assert!(db::proposals::list(&mut tx, &Filter { artist: Some(lib.both), ..Default::default() }, 10).await?.is_empty());
    tx.commit().await?;

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let extra = db::extras::get(&mut tx, id).await?.unwrap();
    assert_eq!((extra.sources.len(), extra.lost.unwrap().release_date), (1, None), "nothing changes until it's adopted");
    let adopted = adopt(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    assert_eq!(adopted.details, Details::LostSong(lost_song::Adopted { extra_id: id, sources_added: 1, sources_removed: 0, facts_changed: true }));

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let extra = db::extras::get(&mut tx, id).await?.unwrap();
    let mut ids: Vec<String> = extra.sources.iter().filter_map(|s| s.external_id.clone()).collect();
    ids.sort();
    assert_eq!(ids, ["100", "99"]);
    let lost = extra.lost.unwrap();
    assert_eq!((lost.release_date.as_deref(), lost.duration_ms, lost.status), (Some("2018-03-02"), Some(150_000), LostStatus::Lost));
    let history = db::extras::history(&mut tx, id).await?;
    assert!(history.iter().any(|e| e.reason.starts_with("adopted research.hunt/code's lost song proposal")), "{history:?}");
    let (resolution, by): (String, Option<Uuid>) = sqlx::query_as("SELECT resolution, resolved_by FROM proposals WHERE id = $1").bind(listed[0].id).fetch_one(&lib.owner).await?;
    assert_eq!((resolution.as_str(), by), ("adopted", Some(lib.alice)));

    // It has all of it now.
    let again = propose_lost(&mut tx, id, lost_proposal("original:100:again", vec![proposed(100)], Some("2018-03-02"), None)).await;
    assert!(again.unwrap_err().to_string().contains("nothing new"));
    Ok(())
}

#[sqlx::test]
async fn a_source_another_has_is_a_duplicate_and_a_song_taken_off_isnt_proposed_on(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let id = gone(&mut tx, lib.x).await?;
    db::sources::add_snapshot(&mut tx, SourceOwner::Track(lib.v), &sources::validate(SourceKind::Track, sc(1))?).await?;
    let lost = Lost { status: LostStatus::Lost, artists_shown: String::new(), release_date: None, duration_ms: None };
    let other = NewLostSong { name: "Other".into(), artist_ids: vec![lib.x], lost, description: String::new(), sources: vec![sc(7)] };
    let other = db::lost_songs::create(&mut tx, &other, "").await?.unwrap();

    match propose_lost(&mut tx, id, lost_proposal("held", vec![proposed(1)], None, None)).await? {
        Err(Known::AlreadyHeld { track_id, .. }) => assert_eq!(track_id, lib.v),
        other => panic!("{other:?}"),
    }
    match propose_lost(&mut tx, id, lost_proposal("lost", vec![proposed(7)], None, None)).await? {
        Err(Known::AlreadyLost { extra_id, .. }) => assert_eq!(extra_id, other),
        other => panic!("{other:?}"),
    }
    let bad = propose_lost(&mut tx, id, lost_proposal("bad", vec![], Some("2019-13"), None)).await;
    assert!(bad.is_err(), "not a date");
    assert!(db::proposals::list(&mut tx, &Filter::default(), 10).await?.is_empty());

    db::extras::set_hidden(&mut tx, id, true, "").await?;
    let hidden = propose_lost(&mut tx, id, lost_proposal("hidden", vec![proposed(5)], None, None)).await;
    assert!(hidden.unwrap_err().to_string().contains("lost song not found"));
    Ok(())
}

#[sqlx::test]
async fn a_date_changed_since_is_stale_and_stays_open(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let id = gone(&mut tx, lib.x).await?;
    assert!(propose_lost(&mut tx, id, lost_proposal("date", vec![], Some("2018"), None)).await?.unwrap());
    assert!(propose_lost(&mut tx, id, lost_proposal("copy", vec![proposed(100)], None, None)).await?.unwrap());
    tx.commit().await?;

    // Someone dates it by hand first.
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let lost = Lost { status: LostStatus::Lost, artists_shown: "X".into(), release_date: Some("2017-06".into()), duration_ms: Some(150_000) };
    assert!(db::extras::edit(&mut tx, id, "Gone", "lost_song", &About::default(), Some(&lost), "").await?);
    let listed = db::proposals::list(&mut tx, &Filter { extra: Some(id), ..Default::default() }, 10).await?;
    let ids: Vec<Uuid> = listed.iter().map(|p| p.id).collect();
    let date = listed.iter().find(|p| p.proposal["key"] == "date").unwrap().id;
    let done = db::proposals::adopt_many(&mut tx, &ids, MAY, describe).await?;
    tx.commit().await?;
    assert_eq!((done.adopted.len(), done.refused.len()), (1, 0));
    assert_eq!(done.stale, [date], "the date was changed by someone else");

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let open = db::proposals::list(&mut tx, &Filter::default(), 10).await?;
    assert_eq!(open.iter().map(|p| p.id).collect::<Vec<_>>(), [date], "the stale one stays open, to reject");
    assert_eq!(db::extras::get(&mut tx, id).await?.unwrap().lost.unwrap().release_date.as_deref(), Some("2017-06"));
    assert!(db::proposals::resolve(&mut tx, open[0].id, "dated by hand").await?);
    assert!(!db::proposals::resolve(&mut tx, open[0].id, "again").await?, "once");
    let settled = db::proposals::list(&mut tx, &Filter { resolved: true, ..Default::default() }, 10).await?;
    assert_eq!(settled.iter().map(|p| p.resolution.as_str()).collect::<Vec<_>>(), ["adopted", "dated by hand"], "newest first");
    Ok(())
}

#[sqlx::test]
async fn an_account_can_move_or_add_to_a_new_artist(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    hold(&lib, lib.both, 88).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let to_new = Target {
        new_artist: Some(account::NewArtist { name: "Fresh Owner".into(), disambiguation: "alt".into() }),
        ..Default::default()
    };
    assert!(propose_account(&mut tx, Some(lib.both), account_proposal("move:88", 88, Change::Move, Some(to_new), Vec::new())).await?);
    // Unheld account `add` with `to.new_artist` on `on: None`.
    let to_unheld = Target {
        new_artist: Some(account::NewArtist { name: "Unheld Maker".into(), disambiguation: String::new() }),
        ..Default::default()
    };
    assert!(propose_account(&mut tx, None, account_proposal("add:89", 89, Change::Add, Some(to_unheld), Vec::new())).await?);

    let listed = db::proposals::list(&mut tx, &Filter { kind: Some(Kind::Account), ..Default::default() }, 10).await?;
    assert_eq!(listed.len(), 2);
    let move_id = listed.iter().find(|p| p.proposal["key"] == "move:88").unwrap().id;
    let add_id = listed.iter().find(|p| p.proposal["key"] == "add:89").unwrap().id;

    let moved = adopt_account(&mut tx, move_id).await?;
    let added = adopt_account(&mut tx, add_id).await?;
    tx.commit().await?;

    let fresh_id = moved.artist_id.expect("new artist created for move");
    let unheld_id = added.artist_id.expect("new artist created for unheld add");
    assert_eq!(holders(&lib, 88).await?, [("artist".to_string(), fresh_id)]);
    assert_eq!(holders(&lib, 89).await?, [("artist".to_string(), unheld_id)]);
    Ok(())
}

#[sqlx::test]
async fn a_secondary_source_flag_is_proposed_and_adopted(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let id = gone(&mut tx, lib.x).await?;

    // A new source keeps what was said of it.
    assert!(propose_lost(&mut tx, id, lost_proposal("reupload", vec![copy(100, true)], None, None)).await?.unwrap());
    // One the lost song has, with a flag it doesn't have: kept, though nothing else is new.
    assert!(propose_lost(&mut tx, id, lost_proposal("flag", vec![copy(99, true)], None, None)).await?.unwrap());
    let listed = db::proposals::list(&mut tx, &Filter::default(), 10).await?;
    let stored = |key: &str| listed.iter().find(|p| p.proposal["key"] == key).unwrap().proposal["sources"].clone();
    assert_eq!(stored("reupload"), json!([{ "platform": "soundcloud", "secondary_source": true, "data": { "song_id": 100, "song_permalink": "a/song-100" } }]));
    assert_eq!(stored("flag"), json!([{ "platform": "soundcloud", "secondary_source": true, "data": { "song_id": 99, "song_permalink": "a/song-99" } }]));
    assert_eq!(flags(&mut tx, id).await?, [("99".to_string(), None)]);

    let ids: Vec<Uuid> = listed.iter().map(|p| p.id).collect();
    let done = db::proposals::adopt_many(&mut tx, &ids, MAY, describe).await?;
    assert_eq!((done.adopted.len(), done.refused.len(), done.stale.len()), (2, 0, 0), "{done:?}");
    let added: Vec<usize> = done.adopted.iter().filter_map(|a| match &a.details {
        Details::LostSong(l) => Some(l.sources_added),
        _ => None,
    }).collect();
    assert_eq!(added.iter().sum::<usize>(), 1, "the flag alone adds no source: {added:?}");
    assert_eq!(flags(&mut tx, id).await?, [("100".to_string(), Some(true)), ("99".to_string(), Some(true))]);

    // The same flag again is nothing new; the other way round is.
    let same = propose_lost(&mut tx, id, lost_proposal("same", vec![copy(99, true)], None, None)).await;
    assert!(same.unwrap_err().to_string().contains("nothing new"));
    assert!(propose_lost(&mut tx, id, lost_proposal("own", vec![copy(99, false)], None, None)).await?.unwrap());
    let own = db::proposals::list(&mut tx, &Filter::default(), 10).await?[0].id;
    adopt(&mut tx, own).await?;
    assert_eq!(flags(&mut tx, id).await?, [("100".to_string(), Some(true)), ("99".to_string(), Some(false))]);
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Listing and answering many
// ---------------------------------------------------------------------------------------

#[sqlx::test]
async fn proposals_are_listed_by_kind_in_pages(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let extra = gone(&mut tx, lib.x).await?;
    for i in 0..3 {
        assert!(propose_artist(&mut tx, lib.both, artist_proposal(&format!("alias:{i}"), alias(&format!("Alias {i}")))).await?);
    }
    assert!(propose_account(&mut tx, Some(lib.both), account_proposal("own:5", 5, Change::Add, None, Vec::new())).await?);
    assert!(propose_lost(&mut tx, extra, lost_proposal("date", vec![], Some("2018"), None)).await?.unwrap());

    let all = db::proposals::list(&mut tx, &Filter::default(), 100).await?;
    assert_eq!(all.len(), 5);
    assert_eq!(db::proposals::list(&mut tx, &of_kind(Kind::Artist), 100).await?.len(), 3);
    assert_eq!(db::proposals::list(&mut tx, &of_kind(Kind::Account), 100).await?.len(), 1);
    assert_eq!(db::proposals::list(&mut tx, &of_kind(Kind::LostSong), 100).await?.len(), 1);
    // `artist` is the artist an artist or account proposal is on, or a lost song's artist.
    assert_eq!(db::proposals::list(&mut tx, &Filter { artist: Some(lib.both), ..Default::default() }, 100).await?.len(), 4);
    assert_eq!(db::proposals::list(&mut tx, &Filter { artist: Some(lib.x), ..Default::default() }, 100).await?.len(), 1);

    // Pages of two, newest first, each after the last id of the one before.
    let mut paged = Vec::new();
    let mut before = None;
    loop {
        let page = db::proposals::list(&mut tx, &Filter { before, ..Default::default() }, 2).await?;
        paged.extend(page.iter().map(|p| p.id));
        if page.len() < 2 {
            break;
        }
        before = page.last().map(|p| p.id);
    }
    assert_eq!(paged, all.iter().map(|p| p.id).collect::<Vec<_>>());
    Ok(())
}

#[sqlx::test]
async fn many_are_adopted_or_rejected_at_once_and_what_isnt_there_is_missing(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    for key in ["a", "b", "c"] {
        assert!(propose_artist(&mut tx, lib.both, artist_proposal(key, alias(&format!("Alias {key}")))).await?);
    }
    let open = db::proposals::list(&mut tx, &Filter::default(), 10).await?;
    let (a, b, c) = (open[2].id, open[1].id, open[0].id);
    let nobody = Uuid::now_v7();
    // Each in a savepoint: `b` is rolled back whole when it isn't there, and so is the id
    // named twice (the second time).
    let done = db::proposals::adopt_many(&mut tx, &[a, nobody, a], MAY, describe).await?;
    assert_eq!((done.adopted.iter().map(|x| x.id).collect::<Vec<_>>(), done.missing.clone()), (vec![a], vec![nobody]));

    let rejected = db::proposals::resolve_many(&mut tx, &[b, c, a, nobody], "not these").await?;
    let mut rejected_sorted = rejected.clone();
    rejected_sorted.sort();
    let mut want = vec![b, c];
    want.sort();
    assert_eq!(rejected_sorted, want, "`a` was settled already, `nobody` isn't one");
    let settled = db::proposals::list(&mut tx, &Filter { resolved: true, ..Default::default() }, 10).await?;
    assert_eq!(settled.iter().filter(|p| p.resolution == "not these").count(), 2);
    Ok(())
}

#[sqlx::test]
async fn proposals_are_stored_with_the_columns_their_kind_needs(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.owner, None).await?;
    let lost = gone(&mut tx, lib.x).await?;
    tx.commit().await?;
    for (kind, artist, extra, platform) in [
        ("artist", None, None, None),
        ("artist", Some(lib.both), Some(lost), None),
        ("album", None, None, None),
        ("album", Some(lib.both), None, None),
        ("account", Some(lib.both), None, None),
        ("account", Some(lib.both), Some(lost), Some("soundcloud")),
        ("lost_song", Some(lib.both), Some(lost), None),
        ("lost_song", None, None, None),
        ("poem", Some(lib.both), None, None),
    ] {
        let made = sqlx::query("INSERT INTO proposals (kind, artist_id, extra_id, platform, account, proposal) VALUES ($1, $2, $3, $4, $4, '{}')")
            .bind(kind)
            .bind(artist)
            .bind(extra)
            .bind(platform)
            .execute(&lib.owner)
            .await;
        assert!(made.is_err(), "{kind} {artist:?} {extra:?} {platform:?}");
    }
    Ok(())
}

#[sqlx::test]
async fn lost_song_proposal_can_remove_a_source(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let id = gone(&mut tx, lib.x).await?;
    let source_id = db::extras::get(&mut tx, id).await?.unwrap().sources[0].id;

    // Removing a source not on this lost song is refused.
    let mut bad = lost_proposal("remove:wrong", vec![], None, None);
    bad.remove_sources = vec![Uuid::now_v7()];
    assert!(propose_lost(&mut tx, id, bad).await.is_err());

    let mut remove = lost_proposal("remove:99", vec![], None, None);
    remove.remove_sources = vec![source_id];
    assert!(propose_lost(&mut tx, id, remove).await?.unwrap());
    let listed = db::proposals::list(&mut tx, &Filter { extra: Some(id), ..Default::default() }, 10).await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].was["remove_sources"][0]["platform"], "soundcloud");
    assert_eq!(listed[0].was["remove_sources"][0]["external_id"], "99");

    let adopted = adopt(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    assert_eq!(
        adopted.details,
        Details::LostSong(lost_song::Adopted { extra_id: id, sources_added: 0, sources_removed: 1, facts_changed: false })
    );

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    assert!(db::extras::get(&mut tx, id).await?.unwrap().sources.is_empty());
    Ok(())
}

#[sqlx::test]
async fn album_proposal_adds_and_removes_sources(_: PgPoolOptions, connect: PgConnectOptions) -> anyhow::Result<()> {
    use crate::db::proposals::album;
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let existing_src = crate::model::sources::validate(
        crate::model::sources::Kind::Album,
        crate::model::sources::NewSource { platform: "netease".into(), source_id: None, captured_at: None, secondary_source: None, data: json!({ "album_id": 111 }) },
    )?;
    let existing = db::sources::add_snapshot(&mut tx, crate::model::sources::SourceOwner::Album(lib.album), &existing_src).await?;

    let prop = Proposal::Album(album::Proposal {
        key: "album:fix".into(),
        agent: "research/code".into(),
        job_id: None,
        sources: vec![ProposedSource { platform: "netease".into(), secondary_source: None, data: json!({ "album_id": 222 }) }],
        remove_sources: vec![existing.source_id],
        reason: "wrong release id".into(),
        evidence: Vec::new(),
    });
    // Needs edit_sources.
    assert!(db::proposals::propose(&mut tx, May { sources: false }, Some(lib.album), &prop).await.is_err());
    assert!(db::proposals::propose(&mut tx, May { sources: true }, Some(lib.album), &prop).await?.unwrap());

    let listed = db::proposals::list(&mut tx, &Filter { album: Some(lib.album), ..Default::default() }, 10).await?;
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].kind, listed[0].album_id), (Kind::Album, Some(lib.album)));
    assert_eq!(listed[0].was["remove_sources"][0]["external_id"], "111");

    let adopted = adopt(&mut tx, listed[0].id).await?;
    tx.commit().await?;
    assert_eq!(
        adopted.details,
        Details::Album(album::Adopted { album_id: lib.album, sources_added: 1, sources_removed: 1 })
    );

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let sources = db::sources::list_for(&mut tx, lib.album).await?;
    let ids: Vec<String> = sources.iter().filter_map(|s| s.external_id.clone()).collect();
    assert_eq!(ids, ["222"]);
    Ok(())
}

#[sqlx::test]
async fn proposals_follow_album_merge_settling_duplicates_and_moving_the_rest(
    _: PgPoolOptions,
    connect: PgConnectOptions,
) -> anyhow::Result<()> {
    use crate::db::proposals::album;
    let lib = setup(connect).await?;
    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let from = db::revisions::create_album(
        &mut tx,
        &crate::model::AlbumData { title: "Other Album".into(), ..Default::default() },
        db::revisions::Source::Edit,
        "",
    )
    .await?;
    let prop = |key: &str, ext_id: i64| {
        Proposal::Album(album::Proposal {
            key: key.into(),
            agent: "research/code".into(),
            job_id: None,
            sources: vec![ProposedSource { platform: "netease".into(), secondary_source: None, data: json!({ "album_id": ext_id }) }],
            remove_sources: Vec::new(),
            reason: String::new(),
            evidence: Vec::new(),
        })
    };
    assert!(db::proposals::propose(&mut tx, MAY, Some(lib.album), &prop("shared", 10)).await?.unwrap());
    assert!(db::proposals::propose(&mut tx, MAY, Some(from), &prop("shared", 11)).await?.unwrap());
    assert!(db::proposals::propose(&mut tx, MAY, Some(from), &prop("only_from", 12)).await?.unwrap());

    db::album_merges::merge_album(&mut tx, from, lib.album, "").await?;
    tx.commit().await?;

    let mut tx = db::begin(&lib.app, Some(lib.alice)).await?;
    let open = db::proposals::list(&mut tx, &Filter { kind: Some(Kind::Album), ..Default::default() }, 10).await?;
    let mut open_keys: Vec<&str> = open.iter().map(|p| p.proposal["key"].as_str().unwrap()).collect();
    open_keys.sort();
    assert_eq!(open_keys, ["only_from", "shared"]);
    assert!(open.iter().all(|p| p.album_id == Some(lib.album)));

    let settled = db::proposals::list(&mut tx, &Filter { kind: Some(Kind::Album), resolved: true, ..Default::default() }, 10).await?;
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].album_id, Some(from));
    assert_eq!(settled[0].proposal["key"], "shared");
    assert_eq!(settled[0].resolution, "the same proposal is open on the album it was merged into");
    Ok(())
}
