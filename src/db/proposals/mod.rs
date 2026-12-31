//! Proposals (migration 0080): a tool's (a script's, a language model's) suggested change,
//! for a person to adopt or reject on the Review page. Nothing changes until it's adopted;
//! adopting it is the same changes a person could make by hand, in one transaction, as the
//! user adopting it. A proposal that no longer fits the library is refused and stays open,
//! to reject.
//!
//! Four kinds are stored here, one module each: `artist` (an edit to an artist, or another
//! artist merged into it), `album` (sources to add to or remove from an album), `account`
//! (whose a platform account is) and `lost_song` (what a lost song lacks). Each has its own
//! proposal shape, its own check against the library and its own way of being adopted;
//! proposing once per key, listing, adopting many and settling are written once, below.
//! Track proposals are review flags (`db::review`).
//!
//! The JSON a tool sends for each kind is documented in `docs/tools.md`.

pub mod account;
pub mod album;
pub mod artist;
pub mod lost_song;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{Acquire, PgConnection};
use uuid::Uuid;

use super::lost_songs::Known;
use super::revisions::EditRejected;

/// What a proposal is about, and how it's adopted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Artist,
    Album,
    Account,
    LostSong,
}

impl Kind {
    /// As stored (`proposals.kind`).
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Artist => "artist",
            Kind::Album => "album",
            Kind::Account => "account",
            Kind::LostSong => "lost_song",
        }
    }

    fn from_db(kind: &str) -> anyhow::Result<Kind> {
        match kind {
            "artist" => Ok(Kind::Artist),
            "album" => Ok(Kind::Album),
            "account" => Ok(Kind::Account),
            "lost_song" => Ok(Kind::LostSong),
            other => anyhow::bail!("unknown proposal kind {other:?}"),
        }
    }

    /// How refusals say what was proposed.
    fn noun(self) -> &'static str {
        match self {
            Kind::Artist => "artist proposal",
            Kind::Album => "album proposal",
            Kind::Account => "account proposal",
            Kind::LostSong => "lost song proposal",
        }
    }

    /// Whether proposing and adopting also need `edit_sources`: they add, remove, or move sources.
    pub fn needs_sources(self) -> bool {
        matches!(self, Kind::Album | Kind::Account | Kind::LostSong)
    }
}

/// What the user may do besides editing metadata.
#[derive(Debug, Clone, Copy)]
pub struct May {
    /// `edit_sources`: needed for the kinds that add or move sources.
    pub sources: bool,
}

/// Refused: the user lacks a permission this kind of proposal needs. Answers 403.
#[derive(Debug)]
pub struct NotAllowed(pub String);

impl std::fmt::Display for NotAllowed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for NotAllowed {}

impl May {
    fn check(self, kind: Kind) -> Result<(), NotAllowed> {
        if kind.needs_sources() && !self.sources {
            return Err(NotAllowed(format!("{}s change sources: that needs edit_sources", kind.noun())));
        }
        Ok(())
    }
}

pub(crate) fn invalid(kind: Kind, msg: impl Into<String>) -> anyhow::Error {
    EditRejected::Invalid(format!("{}: {}", kind.noun(), msg.into())).into()
}

/// What a tool proposes: one of the kinds' shapes.
#[derive(Debug, Clone)]
pub enum Proposal {
    Artist(artist::Proposal),
    Album(album::Proposal),
    Account(account::Proposal),
    LostSong(lost_song::Proposal),
}

impl Proposal {
    /// Reads what a tool sent as a proposal of `kind`. Its fields are those of the kind's
    /// proposal, and nothing else.
    pub fn parse(kind: Kind, value: serde_json::Value) -> Result<Proposal, serde_json::Error> {
        Ok(match kind {
            Kind::Artist => Proposal::Artist(serde_json::from_value(value)?),
            Kind::Album => Proposal::Album(serde_json::from_value(value)?),
            Kind::Account => Proposal::Account(serde_json::from_value(value)?),
            Kind::LostSong => Proposal::LostSong(serde_json::from_value(value)?),
        })
    }

    pub fn kind(&self) -> Kind {
        match self {
            Proposal::Artist(_) => Kind::Artist,
            Proposal::Album(_) => Kind::Album,
            Proposal::Account(_) => Kind::Account,
            Proposal::LostSong(_) => Kind::LostSong,
        }
    }

    fn key_and_agent(&self) -> (&str, &str) {
        match self {
            Proposal::Artist(p) => (&p.key, &p.agent),
            Proposal::Album(p) => (&p.key, &p.agent),
            Proposal::Account(p) => (&p.key, &p.agent),
            Proposal::LostSong(p) => (&p.key, &p.agent),
        }
    }
}

/// Maximum length (in Unicode scalar values) of a proposal's deduplication key.
pub(crate) const MAX_KEY_CHARS: usize = 200;

/// Checks the header fields (`key` and `agent`) shared by track proposals (`db::review`)
/// and entity proposals (`db::proposals`). `noun` prefixes refusal messages (e.g.
/// `"proposal"` or `"artist proposal"`).
pub(crate) fn check_proposal_header(noun: &str, key: &str, agent: &str) -> anyhow::Result<()> {
    if key.trim().is_empty() || key.chars().count() > MAX_KEY_CHARS {
        return Err(EditRejected::Invalid(format!("{noun}: `key` is 1–{MAX_KEY_CHARS} characters")).into());
    }
    if agent.trim().is_empty() {
        return Err(EditRejected::Invalid(format!("{noun}: `agent` names who proposed it")).into());
    }
    Ok(())
}

/// The part of every proposal that isn't about its kind.
fn check_header(kind: Kind, key: &str, agent: &str) -> anyhow::Result<()> {
    check_proposal_header(kind.noun(), key, agent)
}

/// What a kind's check made of a proposal, as stored.
pub(crate) struct Prepared {
    pub artist_id: Option<Uuid>,
    pub album_id: Option<Uuid>,
    pub extra_id: Option<Uuid>,
    pub platform: Option<String>,
    pub account: Option<String>,
    /// What's kept of what the tool sent.
    pub proposal: serde_json::Value,
    pub was: serde_json::Value,
}

/// An open proposal, as `adopt` reads it.
pub(crate) struct Open {
    pub id: Uuid,
    pub artist_id: Option<Uuid>,
    pub album_id: Option<Uuid>,
    pub extra_id: Option<Uuid>,
    pub was: serde_json::Value,
}

/// Stores a proposal, unless one with the same key is open on the same artist, album or
/// lost song (or, for an account proposal on no artist, among those). `on` is the artist
/// (an `account` proposal of change `group` is on none), album or lost song it's about.
/// Checked against the library first. `Ok(Ok(false))`: the same key is open already.
/// `Ok(Err(Known))`: a track or another lost song has one of a lost song proposal's sources,
/// so it's a duplicate for a person to merge, not more of this one.
pub async fn propose(conn: &mut PgConnection, may: May, on: Option<Uuid>, proposal: &Proposal) -> anyhow::Result<Result<bool, Known>> {
    let kind = proposal.kind();
    may.check(kind)?;
    let (key, agent) = proposal.key_and_agent();
    check_header(kind, key, agent)?;
    let prepared = match proposal {
        Proposal::Artist(p) => artist::prepare(conn, on, p).await?,
        Proposal::Album(p) => album::prepare(conn, on, p).await?,
        Proposal::Account(p) => account::prepare(conn, on, p).await?,
        Proposal::LostSong(p) => match lost_song::prepare(conn, on, p).await? {
            Ok(prepared) => prepared,
            Err(known) => return Ok(Err(known)),
        },
    };
    let added = sqlx::query!(
        "INSERT INTO proposals (kind, artist_id, album_id, extra_id, platform, account, proposal, was) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (kind, (COALESCE(artist_id, album_id, extra_id, '00000000-0000-0000-0000-000000000000'::uuid)), (proposal ->> 'key'))
         WHERE resolved_at IS NULL DO NOTHING",
        kind.as_str(),
        prepared.artist_id,
        prepared.album_id,
        prepared.extra_id,
        prepared.platform,
        prepared.account,
        prepared.proposal,
        prepared.was,
    )
    .execute(conn)
    .await?;
    Ok(Ok(added.rows_affected() > 0))
}

/// A proposal as the Review page lists it. What doesn't apply to its kind is null, or empty
/// for a list.
#[derive(Debug, Serialize)]
pub struct Listed {
    pub id: Uuid,
    pub kind: Kind,
    /// The artist it's on: an artist's or an account's. None for an account proposal of
    /// change `group`, about an account no artist holds.
    pub artist_id: Option<Uuid>,
    pub artist_name: Option<String>,
    /// The album an album proposal is on (`name` is its title, `artists` its credited artists).
    pub album_id: Option<Uuid>,
    /// The lost song a lost song proposal is on, and its title and the names of the artists
    /// it's on, as they are now.
    pub extra_id: Option<Uuid>,
    pub name: Option<String>,
    pub artists: Vec<String>,
    /// The account an account proposal is about.
    pub platform: Option<String>,
    pub account: Option<String>,
    /// What the tool sent (a lost song's less what it had already).
    pub proposal: serde_json::Value,
    /// What the subject was when it was proposed, for those things adopting is refused as
    /// stale over: a lost song's date and length, an artist's name and disambiguation (those
    /// the proposal changes).
    pub was: serde_json::Value,
    /// The name of the artist or grouping an account proposal's `to` names, if it names one
    /// that exists.
    pub to_name: Option<String>,
    /// The name of the artist an artist proposal's `merge_from` names, if there is one.
    pub merge_from_name: Option<String>,
    /// Other artists that have a name an artist proposal adds as an alias, as their name or a
    /// listed alias (in any case), as `[alias, artist]`: the same name for someone else,
    /// which a person would want to know. Only for open ones.
    pub also_named: Vec<(String, String)>,
    /// An account proposal's account on its platform's own site, if the platform says where.
    pub account_url: Option<String>,
    /// For each source of an album or lost song proposal, in order: where it is on its
    /// platform's own site, if the platform says.
    pub source_urls: Vec<Option<String>>,
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub resolved_by: Option<String>,
    pub resolution: String,
}

/// Which proposals `list` gives.
#[derive(Debug, Default)]
pub struct Filter<'a> {
    pub kind: Option<Kind>,
    pub resolved: bool,
    /// An artist or account proposal on this artist; an album proposal on an album by this
    /// artist; a lost song proposal on a lost song by this artist (or by one merged into it).
    pub artist: Option<Uuid>,
    /// On this album.
    pub album: Option<Uuid>,
    /// On this lost song.
    pub extra: Option<Uuid>,
    /// (platform, account)
    pub account: Option<(&'a str, &'a str)>,
    /// Only those older than this one (the page after it).
    pub before: Option<Uuid>,
}

/// Proposals, newest first (ids are time-ordered, so `before` pages through them).
pub async fn list(conn: &mut PgConnection, filter: &Filter<'_>, limit: i64) -> sqlx::Result<Vec<Listed>> {
    let (platform, account) = filter.account.unzip();
    let rows = sqlx::query!(
        r#"
        SELECT p.id, p.kind, p.artist_id, a.name AS "artist_name?", p.album_id, p.extra_id,
               COALESCE(e.name, al.title) AS "name?",
               CASE WHEN p.kind = 'album'
                    THEN ARRAY(SELECT x.name FROM album_credits ac JOIN artists x ON x.id = ac.artist_id
                               WHERE ac.album_id = p.album_id ORDER BY ac.position)
                    ELSE ARRAY(SELECT x.name FROM extra_links l JOIN artists x ON x.id = l.artist_id
                               WHERE l.extra_id = p.extra_id ORDER BY lower(x.name))
               END AS "artists!",
               p.platform, p.account, p.proposal, p.was,
               COALESCE(ta.name, tg.name) AS "to_name?", m.name AS "merge_from_name?",
               p.created_at, p.resolved_at, u.username AS "resolved_by?", p.resolution
        FROM proposals p
        LEFT JOIN artists a ON a.id = p.artist_id
        LEFT JOIN albums al ON al.id = p.album_id
        LEFT JOIN extras e ON e.id = p.extra_id
        LEFT JOIN artists ta ON ta.id = (p.proposal #>> '{to,artist_id}')::uuid
        LEFT JOIN groupings tg ON tg.id = (p.proposal #>> '{to,grouping_id}')::uuid
        LEFT JOIN artists m ON m.id = (p.proposal #>> '{patch,merge_from}')::uuid
        LEFT JOIN users u ON u.id = p.resolved_by
        WHERE (p.resolved_at IS NOT NULL) = $1
          AND ($2::text IS NULL OR p.kind = $2)
          AND ($3::uuid IS NULL OR CASE
                   WHEN p.kind = 'lost_song' THEN p.extra_id IN (SELECT l.extra_id FROM merged_artists($3) mm(id) JOIN extra_links l ON l.artist_id = mm.id)
                   WHEN p.kind = 'album' THEN p.album_id IN (SELECT ac.album_id FROM merged_artists($3) mm(id) JOIN album_credits ac ON ac.artist_id = mm.id)
                   ELSE p.artist_id = $3 END)
          AND ($4::uuid IS NULL OR p.album_id = $4)
          AND ($5::uuid IS NULL OR p.extra_id = $5)
          AND ($6::text IS NULL OR (p.platform = $6 AND p.account = $7))
          AND ($8::uuid IS NULL OR p.id < $8)
        ORDER BY p.id DESC
        LIMIT $9
        "#,
        filter.resolved,
        filter.kind.map(Kind::as_str),
        filter.artist,
        filter.album,
        filter.extra,
        platform,
        account,
        filter.before,
        limit,
    )
    .fetch_all(&mut *conn)
    .await?;

    // One query for every open artist proposal's aliases.
    let mut asked: Vec<(Uuid, Uuid, String)> = Vec::new();
    if !filter.resolved {
        for row in &rows {
            let Some(artist) = row.artist_id.filter(|_| row.kind == "artist") else { continue };
            for name in row.proposal["patch"]["aliases_add"].as_array().into_iter().flatten().filter_map(|n| n.as_str()) {
                asked.push((row.id, artist, name.to_string()));
            }
        }
    }
    let also_named = also_named(conn, &asked).await?;

    let registry = crate::extensions::registry();
    let mut listed = Vec::with_capacity(rows.len());
    for row in rows {
        let kind = Kind::from_db(&row.kind).map_err(|e| sqlx::Error::Decode(e.into()))?;
        let account_url = match (kind, row.platform.as_deref()) {
            (Kind::Account, Some(platform)) => registry.open_url(platform, "artist", &row.proposal["data"]),
            _ => None,
        };
        let source_urls = match kind {
            Kind::LostSong => row.proposal["sources"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| registry.open_url(s["platform"].as_str().unwrap_or_default(), "track", &s["data"]))
                .collect(),
            Kind::Album => row.proposal["sources"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| registry.open_url(s["platform"].as_str().unwrap_or_default(), "album", &s["data"]))
                .collect(),
            _ => Vec::new(),
        };
        listed.push(Listed {
            id: row.id,
            kind,
            artist_id: row.artist_id,
            artist_name: row.artist_name,
            album_id: row.album_id,
            extra_id: row.extra_id,
            name: row.name,
            artists: row.artists,
            platform: row.platform,
            account: row.account,
            proposal: row.proposal,
            was: row.was,
            to_name: row.to_name,
            merge_from_name: row.merge_from_name,
            also_named: also_named.iter().filter(|(id, _, _)| *id == row.id).map(|(_, alias, other)| (alias.clone(), other.clone())).collect(),
            account_url,
            source_urls,
            created_at: row.created_at,
            resolved_at: row.resolved_at,
            resolved_by: row.resolved_by,
            resolution: row.resolution,
        });
    }
    Ok(listed)
}

/// For each `(proposal, artist, alias)`: the other artists (not `artist`) that have `alias`
/// as their name or a listed alias, ignoring case (as ingest matches names), as
/// `(proposal, alias, other artist's name)`.
async fn also_named(conn: &mut PgConnection, asked: &[(Uuid, Uuid, String)]) -> sqlx::Result<Vec<(Uuid, String, String)>> {
    if asked.is_empty() {
        return Ok(Vec::new());
    }
    let proposals: Vec<Uuid> = asked.iter().map(|a| a.0).collect();
    let artists: Vec<Uuid> = asked.iter().map(|a| a.1).collect();
    let aliases: Vec<String> = asked.iter().map(|a| a.2.clone()).collect();
    let rows = sqlx::query!(
        r#"
        SELECT q.proposal_id AS "proposal_id!", q.alias AS "alias!", a.name AS "artist!"
        FROM UNNEST($1::uuid[], $2::uuid[], $3::text[]) WITH ORDINALITY AS q(proposal_id, artist_id, alias, ord)
        JOIN (SELECT name, id FROM artists WHERE merged_into IS NULL
              UNION ALL SELECT alias, artist_id FROM artist_aliases WHERE listed) n ON lower(n.name) = lower(q.alias) AND n.id <> q.artist_id
        JOIN artists a ON a.id = n.id
        ORDER BY q.ord, lower(a.name)
        "#,
        &proposals,
        &artists,
        &aliases,
    )
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(|r| (r.proposal_id, r.alias, r.artist)).collect())
}

/// What adopting a proposal did, by kind.
#[derive(Debug, Serialize, PartialEq)]
#[serde(untagged)]
pub enum Details {
    Artist(artist::Adopted),
    Album(album::Adopted),
    Account(account::Adopted),
    LostSong(lost_song::Adopted),
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Adopted {
    pub id: Uuid,
    pub kind: Kind,
    #[serde(flatten)]
    pub details: Details,
}

/// Applies an open proposal as the transaction's user, and settles it ("adopted"). None:
/// there's no such open proposal the user can see. Refused when the library has changed so
/// that it no longer fits (the account already moved, say), and as stale when what it was
/// made over was changed since: then it stays open, to reject.
pub async fn adopt(conn: &mut PgConnection, id: Uuid, may: May) -> anyhow::Result<Option<Adopted>> {
    let Some(row) = sqlx::query!(
        "SELECT kind, artist_id, album_id, extra_id, was, proposal FROM proposals WHERE id = $1 AND resolved_at IS NULL FOR UPDATE",
        id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };
    let kind = Kind::from_db(&row.kind)?;
    may.check(kind)?;
    let open = Open { id, artist_id: row.artist_id, album_id: row.album_id, extra_id: row.extra_id, was: row.was };
    let proposal = Proposal::parse(kind, row.proposal)?;
    let (key, agent) = proposal.key_and_agent();
    check_header(kind, key, agent)?;
    let details = match &proposal {
        Proposal::Artist(p) => Details::Artist(artist::adopt(conn, &open, p).await?),
        Proposal::Album(p) => Details::Album(album::adopt(conn, &open, p).await?),
        Proposal::Account(p) => Details::Account(account::adopt(conn, &open, p).await?),
        Proposal::LostSong(p) => Details::LostSong(lost_song::adopt(conn, &open, p).await?),
    };
    resolve(conn, id, "adopted").await?;
    Ok(Some(Adopted { id, kind, details }))
}

/// Outcome of attempting to adopt a single proposal inside its own savepoint.
pub(crate) enum AdoptOutcome<T, R> {
    Adopted(T),
    Missing,
    Stale,
    Refused(R),
}

/// Partitioned outcomes of adopting a batch of proposals (`proposals::adopt_many` and
/// `review_bulk::adopt_proposals`).
#[derive(Debug, Serialize, PartialEq)]
pub struct BatchAdoption<T, R> {
    /// Applied and settled.
    pub adopted: Vec<T>,
    /// Left open: what it was made over was changed since (a person changes it by hand, then
    /// rejects the proposal).
    pub stale: Vec<Uuid>,
    /// Left open: refused for another reason.
    pub refused: Vec<R>,
    /// Not an open proposal the user can see (settled since, or never one).
    pub missing: Vec<Uuid>,
}

impl<T, R> Default for BatchAdoption<T, R> {
    fn default() -> Self {
        Self { adopted: Vec::new(), stale: Vec::new(), refused: Vec::new(), missing: Vec::new() }
    }
}

/// Deduplicates `ids` in order, keeping the first occurrence of each.
pub(crate) fn unique_ids(ids: &[Uuid]) -> Vec<Uuid> {
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    ids.iter().copied().filter(|id| seen.insert(*id)).collect()
}

impl<T, R> BatchAdoption<T, R> {
    /// Finishes one item's savepoint and records its partitioned outcome: commits on
    /// `Adopted`, rolls back on `Missing`/`Stale`/`Refused`, and rolls back + propagates
    /// on `Err`.
    pub(crate) async fn record(
        &mut self,
        id: Uuid,
        savepoint: sqlx::Transaction<'_, sqlx::Postgres>,
        outcome: anyhow::Result<AdoptOutcome<T, R>>,
    ) -> anyhow::Result<()> {
        match outcome {
            Ok(AdoptOutcome::Adopted(item)) => {
                savepoint.commit().await?;
                self.adopted.push(item);
            }
            Ok(AdoptOutcome::Missing) => {
                savepoint.rollback().await?;
                self.missing.push(id);
            }
            Ok(AdoptOutcome::Stale) => {
                savepoint.rollback().await?;
                self.stale.push(id);
            }
            Ok(AdoptOutcome::Refused(refused)) => {
                savepoint.rollback().await?;
                self.refused.push(refused);
            }
            Err(err) => {
                savepoint.rollback().await?;
                return Err(err);
            }
        }
        Ok(())
    }
}

pub(crate) fn is_stale(err: &anyhow::Error) -> bool {
    matches!(err.downcast_ref::<EditRejected>(), Some(EditRejected::Stale { .. }))
}

/// A proposal `adopt_many` left open because it was refused.
#[derive(Debug, Serialize, PartialEq)]
pub struct Refused {
    pub id: Uuid,
    pub code: String,
    pub message: String,
}

/// What `adopt_many` did, by proposal.
pub type AdoptedMany = BatchAdoption<Adopted, Refused>;

/// Adopts each proposal as `adopt` would, in the order given, each in a savepoint of its own:
/// one that is stale or refused is rolled back whole and left open, and the rest go on.
/// `describe` says why a proposal was refused (the API's `failure`, which keeps internal
/// errors out of what the user sees).
pub async fn adopt_many(
    conn: &mut PgConnection,
    ids: &[Uuid],
    may: May,
    describe: impl Fn(anyhow::Error) -> super::track_edits::Failure,
) -> anyhow::Result<AdoptedMany> {
    let mut done = AdoptedMany::default();
    for id in unique_ids(ids) {
        let mut savepoint = conn.begin().await?;
        let outcome = Ok(match adopt(&mut savepoint, id, may).await {
            Ok(Some(adopted)) => AdoptOutcome::Adopted(adopted),
            Ok(None) => AdoptOutcome::Missing,
            Err(err) if is_stale(&err) => AdoptOutcome::Stale,
            Err(err) => {
                let failure = describe(err);
                AdoptOutcome::Refused(Refused { id, code: failure.code, message: failure.message })
            }
        });
        done.record(id, savepoint, outcome).await?;
    }
    Ok(done)
}

/// Settles an open proposal without applying it (a rejection, with why). False if there's
/// no such open proposal.
pub async fn resolve(conn: &mut PgConnection, id: Uuid, resolution: &str) -> sqlx::Result<bool> {
    let done = sqlx::query!(
        "UPDATE proposals SET resolved_at = now(), resolved_by = current_app_user(), resolution = $2
         WHERE id = $1 AND resolved_at IS NULL",
        id,
        resolution.trim()
    )
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Settles each of the open proposals among `ids` as `resolve` does. The ids it settled.
pub async fn resolve_many(conn: &mut PgConnection, ids: &[Uuid], resolution: &str) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar!(
        "UPDATE proposals SET resolved_at = now(), resolved_by = current_app_user(), resolution = $2
         WHERE id = ANY($1) AND resolved_at IS NULL RETURNING id",
        ids,
        resolution.trim()
    )
    .fetch_all(conn)
    .await
}

/// Called when artist `from` is merged into `into` (`revisions::merge_artist`, once its
/// sources have moved): the open artist and account proposals on `from` follow it, as it's
/// the same artist now. One that `into` has already (the same kind and key) is settled, as is
/// an artist proposal to merge `into` into `from`, which has just happened the other way
/// round. The others move to `into`. A moved artist proposal loses its `base` (a revision of
/// `from`) and keeps `was`: a rename proposed over `from`'s name is stale on `into` unless
/// it has the same name, for a person to look at.
pub async fn follow_artist_merge(conn: &mut PgConnection, from: Uuid, into: Uuid) -> anyhow::Result<()> {
    let from_str = from.to_string();
    let into_str = into.to_string();

    // 1. Settle open proposals on `from` whose (kind, key) is already open on `into`.
    sqlx::query!(
        "UPDATE proposals p
         SET resolved_at = now(), resolved_by = current_app_user(),
             resolution = 'the same proposal is open on the artist it was merged into'
         WHERE p.artist_id = $1 AND p.resolved_at IS NULL
           AND EXISTS (
               SELECT 1 FROM proposals dup
               WHERE dup.kind = p.kind AND dup.artist_id = $2
                 AND dup.proposal ->> 'key' = p.proposal ->> 'key'
                 AND dup.resolved_at IS NULL
           )",
        from,
        into
    )
    .execute(&mut *conn)
    .await?;

    // 2. Settle remaining open artist proposals on `from` that wanted to merge `into` into `from`.
    sqlx::query!(
        "UPDATE proposals
         SET resolved_at = now(), resolved_by = current_app_user(),
             resolution = 'the artists were merged'
         WHERE artist_id = $1 AND kind = 'artist' AND resolved_at IS NULL
           AND proposal #>> '{patch,merge_from}' = $2",
        from,
        into_str
    )
    .execute(&mut *conn)
    .await?;

    // 3. Move all remaining open proposals on `from` to `into` (dropping `base` on artist
    //    proposals, since it named a revision of the artist merged away).
    sqlx::query!(
        "UPDATE proposals
         SET artist_id = $2,
             proposal = CASE WHEN kind = 'artist' THEN proposal - 'base' ELSE proposal END
         WHERE artist_id = $1 AND resolved_at IS NULL",
        from,
        into
    )
    .execute(&mut *conn)
    .await?;

    // 4. Account proposals targeting `from` (`to.artist_id = from`): settle those already on
    //    `into`, and retarget the rest to `into`.
    sqlx::query!(
        "UPDATE proposals
         SET resolved_at = now(), resolved_by = current_app_user(),
             resolution = 'the artists were merged'
         WHERE kind = 'account' AND resolved_at IS NULL
           AND artist_id = $2
           AND proposal #>> '{to,artist_id}' = $1",
        from_str,
        into
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "UPDATE proposals
         SET proposal = jsonb_set(proposal, '{to,artist_id}', to_jsonb($2::text))
         WHERE kind = 'account' AND resolved_at IS NULL
           AND proposal #>> '{to,artist_id}' = $1",
        from_str,
        into_str
    )
    .execute(&mut *conn)
    .await?;

    // 5. Artist proposals on other artists that wanted to merge `from` into them: `from` is
    //    already merged now.
    sqlx::query!(
        "UPDATE proposals
         SET resolved_at = now(), resolved_by = current_app_user(),
             resolution = 'the artist was merged'
         WHERE kind = 'artist' AND resolved_at IS NULL
           AND proposal #>> '{patch,merge_from}' = $1",
        from_str
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Moves open album proposals from `from` to `into` when albums are merged, settling
/// duplicates that share the same key on `into`.
pub async fn follow_album_merge(conn: &mut PgConnection, from: Uuid, into: Uuid) -> anyhow::Result<()> {
    sqlx::query!(
        "UPDATE proposals p
         SET resolved_at = now(), resolved_by = current_app_user(),
             resolution = 'the same proposal is open on the album it was merged into'
         WHERE p.kind = 'album' AND p.album_id = $1 AND p.resolved_at IS NULL
           AND EXISTS (
               SELECT 1 FROM proposals dup
               WHERE dup.kind = 'album' AND dup.album_id = $2
                 AND dup.proposal ->> 'key' = p.proposal ->> 'key'
                 AND dup.resolved_at IS NULL
           )",
        from,
        into
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "UPDATE proposals
         SET album_id = $2
         WHERE kind = 'album' AND album_id = $1 AND resolved_at IS NULL",
        from,
        into
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Settles open proposals on an extra (e.g. a lost song that was taken off or merged).
pub async fn resolve_for_extra(conn: &mut PgConnection, extra: Uuid, resolution: &str) -> anyhow::Result<()> {
    sqlx::query!(
        "UPDATE proposals
         SET resolved_at = now(), resolved_by = current_app_user(), resolution = $2
         WHERE extra_id = $1 AND resolved_at IS NULL",
        extra,
        resolution.trim()
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
