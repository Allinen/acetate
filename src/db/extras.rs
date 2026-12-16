//! Extras (migration 0040): audio and other files that aren't tracks (vocals, stems,
//! samples, clips, project files), with a name, a kind, their files, and links to the
//! tracks, albums, artists and groupings (0055) they belong to. Restricted like tracks.
//! Nothing is deleted: an extra or a file is taken off (hidden) and brought back; links
//! are made and undone; everything is logged (`extra_log`). Extras that are one thing are
//! merged (`merge`): the old one goes to the trash, and coming out undoes it (`unmerge`).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use super::revisions::EditRejected;
use crate::model::sources::SourceOwner;

/// What an extra is linked to.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "id")]
pub enum Link {
    Track(Uuid),
    Album(Uuid),
    Artist(Uuid),
    /// A collective, an era, a project…
    Grouping(Uuid),
}

impl Link {
    fn ids(self) -> (Option<Uuid>, Option<Uuid>, Option<Uuid>, Option<Uuid>) {
        match self {
            Link::Track(id) => (Some(id), None, None, None),
            Link::Album(id) => (None, Some(id), None, None),
            Link::Artist(id) => (None, None, Some(id), None),
            Link::Grouping(id) => (None, None, None, Some(id)),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Link::Track(_) => "track",
            Link::Album(_) => "album",
            Link::Artist(_) => "artist",
            Link::Grouping(_) => "grouping",
        }
    }
}

/// What's said about an extra besides its name and kind: a description, and where it came
/// from (a link, or in words).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct About {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub source: String,
}

impl About {
    fn checked(&self) -> anyhow::Result<About> {
        let description = self.description.trim().to_string();
        let source = self.source.trim().to_string();
        if description.len() > 100_000 || source.len() > 2_000 {
            return Err(EditRejected::Invalid("that description or source is too long".into()).into());
        }
        Ok(About { description, source })
    }
}

/// Who sees an extra: everyone, or (restricted) admins and these groups.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Access {
    pub restricted: bool,
    #[serde(default)]
    pub groups: Vec<Uuid>,
}

/// What is known about a lost song (an extra of kind `lost_song`, migration 0072): a song
/// whose audio the library doesn't have. Its name is the title; its links, the artists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lost {
    pub status: LostStatus,
    /// The artists as the song was credited where it was seen ("A ft. B"), which its links
    /// to artists can't say.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub artists_shown: String,
    /// As for tracks: "2019", "2019-05" or "2019-05-12".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LostStatus {
    /// Suggested by a tool; a person accepts it (it becomes `Lost`) or takes it off.
    Proposed,
    /// Known to exist, and nothing of its audio is here.
    Lost,
    /// Only a snippet or preview of it is here (among its files).
    Snippet,
}

impl Lost {
    pub fn checked(&self) -> anyhow::Result<Lost> {
        let artists_shown = self.artists_shown.trim().to_string();
        if artists_shown.chars().count() > 500 {
            return Err(EditRejected::Invalid("the artists shown are too long".into()).into());
        }
        let release_date = self.release_date.as_deref().map(str::trim).filter(|d| !d.is_empty()).map(str::to_string);
        if let Some(date) = &release_date
            && !is_partial_date(date)
        {
            return Err(EditRejected::Invalid(format!("“{date}” isn't a date like 2019, 2019-05 or 2019-05-12")).into());
        }
        if self.duration_ms.is_some_and(|d| !(0..=86_400_000).contains(&d)) {
            return Err(EditRejected::Invalid("that length isn't one".into()).into());
        }
        Ok(Lost { status: self.status, artists_shown, release_date, duration_ms: self.duration_ms })
    }
}

/// "2019", "2019-05" or "2019-05-12" (a real month and day).
fn is_partial_date(date: &str) -> bool {
    let parts: Vec<&str> = date.split('-').collect();
    let digits = |p: &str, n: usize| p.len() == n && p.bytes().all(|b| b.is_ascii_digit());
    match parts[..] {
        [y] => digits(y, 4),
        [y, m] => digits(y, 4) && digits(m, 2) && (1..=12).contains(&m.parse::<u32>().unwrap_or(0)),
        [y, m, d] => digits(y, 4) && digits(m, 2) && digits(d, 2) && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok(),
        _ => false,
    }
}

pub const LOST_SONG: &str = "lost_song";

/// One of an extra's files.
#[derive(Debug, Serialize)]
pub struct ExtraFile {
    pub id: Uuid,
    pub name: String,
    /// The file's hash: a client that keeps the file (a mirror) plays it from there.
    pub sha256: String,
    pub size_bytes: i64,
    pub container: Option<String>,
    pub codec: Option<String>,
    pub sample_rate: Option<i32>,
    pub channels: Option<i16>,
    pub bit_depth: Option<i16>,
    pub duration_ms: Option<i64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub frame_rate: Option<f32>,
    pub video_codec: Option<String>,
    /// A video's thumbnail, or an image itself: the start of its image's hash (`GET
    /// /api/images/{hash}`). An image is a file with a `width` but no `video_codec`.
    pub thumb: Option<String>,
    pub hidden: bool,
    pub added_at: DateTime<Utc>,
}

/// Something it's linked to, named.
#[derive(Debug, Serialize, PartialEq)]
pub struct Linked {
    pub kind: String,
    pub id: Uuid,
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub id: Uuid,
    pub name: String,
}

/// An extra, as its page (or a page it's linked to) shows it.
#[derive(Debug, Serialize)]
pub struct Extra {
    pub id: Uuid,
    pub name: String,
    pub kind: String,
    pub description: String,
    pub source: String,
    /// Made from this track (hidden while it's an extra; `back_to_track` undoes it).
    pub from_track: Option<Uuid>,
    /// Its file was made a track (`made_track`), which is still one: `undo_made_track`.
    pub made_track: Option<Uuid>,
    pub is_restricted: bool,
    /// Who sees it when restricted (besides admins).
    pub groups: Vec<Group>,
    pub hidden: bool,
    /// Merged into this extra (`merge`): go there. It's in the trash.
    pub merged_into: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub created_by: Option<String>,
    pub files: Vec<ExtraFile>,
    pub links: Vec<Linked>,
    /// A lost song's facts (kind `lost_song`), else none.
    pub lost: Option<Lost>,
    /// A lost song's sources (other extras have none).
    pub sources: Vec<super::sources::Source>,
}

#[derive(Debug, Serialize)]
pub struct LogEntry {
    pub what: String,
    pub details: serde_json::Value,
    pub reason: String,
    pub at: DateTime<Utc>,
    pub by: Option<String>,
}

/// A file's technical facts (audio, video), as probed, and a video's thumbnail (stored
/// already: its hash and volume).
#[derive(Debug, Default)]
pub struct FileFacts {
    pub container: Option<String>,
    /// The sound's codec.
    pub codec: Option<String>,
    pub sample_rate: Option<i32>,
    pub channels: Option<i16>,
    pub bit_depth: Option<i16>,
    pub duration_ms: Option<i64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub frame_rate: Option<f32>,
    pub video_codec: Option<String>,
    pub thumb: Option<(String, String)>,
    /// Where it was imported from (the server's disk).
    pub imported_from: Option<String>,
}

fn checked_name(name: &str) -> anyhow::Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(EditRejected::Invalid("an extra needs a name".into()).into());
    }
    Ok(name.chars().take(500).collect())
}

/// `kind` is a kind of extra the library has (`vocabulary`).
async fn known_kind(conn: &mut PgConnection, kind: &str) -> anyhow::Result<()> {
    let known = sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM vocabulary WHERE list = 'extra_kind' AND word = $1) AS "known!""#, kind)
        .fetch_one(conn)
        .await?;
    if !known {
        return Err(EditRejected::Invalid(format!("“{kind}” isn't a kind of extra here (an admin can add it: Settings → Vocabulary)")).into());
    }
    Ok(())
}

fn checked_kind(kind: &str) -> String {
    let kind = kind.trim().to_lowercase();
    if kind.is_empty() { "other".into() } else { kind.chars().take(60).collect() }
}

/// A lost song has its facts; nothing else has any.
fn checked_lost(kind: &str, lost: Option<&Lost>) -> anyhow::Result<Option<Lost>> {
    match (kind == LOST_SONG, lost) {
        (true, Some(lost)) => Ok(Some(lost.checked()?)),
        (true, None) => Err(EditRejected::Invalid("a lost song needs `lost` (its status, at least)".into()).into()),
        (false, Some(_)) => Err(EditRejected::Invalid("only a lost song has `lost`".into()).into()),
        (false, None) => Ok(None),
    }
}

async fn log(conn: &mut PgConnection, extra: Uuid, what: &str, details: serde_json::Value, reason: &str) -> sqlx::Result<()> {
    sqlx::query!("INSERT INTO extra_log (extra_id, what, details, reason) VALUES ($1, $2, $3, $4)", extra, what, details, reason.trim())
        .execute(conn)
        .await?;
    Ok(())
}

/// Who sees a track: the access a new extra linked to it starts with.
pub async fn access_of_track(conn: &mut PgConnection, track: Uuid) -> anyhow::Result<Access> {
    let restricted = sqlx::query_scalar!("SELECT is_restricted FROM tracks WHERE id = $1 AND merged_into IS NULL", track)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(EditRejected::NotFound("track"))?;
    let groups = if restricted {
        sqlx::query_scalar!("SELECT group_id FROM track_access WHERE track_id = $1 ORDER BY group_id", track).fetch_all(&mut *conn).await?
    } else {
        Vec::new()
    };
    Ok(Access { restricted, groups })
}

/// A new extra, linked to `links` (each must be there and not merged away). `access`: who
/// sees it; None: like the first linked track (everyone, without one). Returns its id and
/// the access it got.
/// `lost`: what is known about it, for a lost song (and only then).
#[allow(clippy::too_many_arguments)]
pub async fn create(conn: &mut PgConnection, name: &str, kind: &str, about: &About, links: &[Link], access: Option<Access>, lost: Option<&Lost>, reason: &str) -> anyhow::Result<(Uuid, Access)> {
    let name = checked_name(name)?;
    let kind = checked_kind(kind);
    known_kind(conn, &kind).await?;
    let about = about.checked()?;
    let lost = checked_lost(&kind, lost)?;
    let lost_json = lost.as_ref().map(serde_json::to_value).transpose()?;
    let access = match access {
        Some(access) => access,
        None => match links.iter().find_map(|l| if let Link::Track(t) = l { Some(*t) } else { None }) {
            Some(track) => access_of_track(conn, track).await?,
            None => Access::default(),
        },
    };
    // Made open, its groups added, then restricted (in this transaction: nobody sees it in
    // between). Restricted from the start, the visibility check would refuse the new row
    // (no group sees it yet).
    let id = sqlx::query_scalar!(
        "INSERT INTO extras (name, kind, description, source, lost) VALUES ($1, $2, $3, $4, $5) RETURNING id",
        name,
        kind,
        about.description,
        about.source,
        lost_json
    )
    .fetch_one(&mut *conn)
    .await?;
    let mut made = json!({ "name": name, "kind": kind, "about": about, "access": access });
    if let Some(lost) = &lost_json {
        made["lost"] = lost.clone();
    }
    log(conn, id, "made", made, reason).await?;
    for link in links {
        self::link(conn, id, *link, reason).await?;
    }
    write_access(conn, id, &access).await?;
    if access.restricted {
        set_restricted(conn, id, true).await?;
    }
    Ok((id, access))
}

async fn write_access(conn: &mut PgConnection, extra: Uuid, access: &Access) -> anyhow::Result<()> {
    if access.restricted {
        let known = sqlx::query_scalar!("SELECT count(*) AS \"n!\" FROM groups WHERE id = ANY($1)", &access.groups).fetch_one(&mut *conn).await?;
        if known as usize != access.groups.len() {
            return Err(EditRejected::Invalid("one of those groups isn't there".into()).into());
        }
    }
    sqlx::query!("DELETE FROM extra_access WHERE extra_id = $1", extra).execute(&mut *conn).await?;
    if access.restricted {
        for group in &access.groups {
            sqlx::query!("INSERT INTO extra_access (extra_id, group_id) VALUES ($1, $2) ON CONFLICT DO NOTHING", extra, group).execute(&mut *conn).await?;
        }
    }
    Ok(())
}

/// Who sees it, changed. (Before the change: restricting it to groups the user isn't in
/// would hide it from them, which is allowed; the change is logged.)
pub async fn set_access(conn: &mut PgConnection, extra: Uuid, access: &Access, reason: &str) -> anyhow::Result<bool> {
    let now = sqlx::query_scalar!("SELECT is_restricted FROM extras WHERE id = $1 FOR UPDATE", extra)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(EditRejected::NotFound("extra"))?;
    let groups = sqlx::query_scalar!("SELECT group_id FROM extra_access WHERE extra_id = $1 ORDER BY group_id", extra).fetch_all(&mut *conn).await?;
    let mut wanted = access.groups.clone();
    wanted.sort();
    wanted.dedup();
    let wanted = Access { restricted: access.restricted, groups: if access.restricted { wanted } else { Vec::new() } };
    if now == wanted.restricted && groups == wanted.groups {
        return Ok(false);
    }
    // The log first: once it's restricted away from the user, they can't write it.
    log(conn, extra, "access", json!({ "from": Access { restricted: now, groups }, "to": wanted }), reason).await?;
    // In the order that keeps it visible to the user until the last step: opening it up,
    // unrestricted first; restricting it, its groups first. (The other way round, the
    // user loses sight of it halfway, and the rest silently changes nothing.)
    if wanted.restricted {
        write_access(conn, extra, &wanted).await?;
        set_restricted(conn, extra, true).await?;
    } else {
        set_restricted(conn, extra, false).await?;
        write_access(conn, extra, &wanted).await?;
    }
    Ok(true)
}

async fn set_restricted(conn: &mut PgConnection, extra: Uuid, restricted: bool) -> anyhow::Result<()> {
    let hidden_from_you = || EditRejected::Invalid("that would hide it from you: restrict it to a group you're in".into());
    let done = match sqlx::query!("UPDATE extras SET is_restricted = $2 WHERE id = $1", extra, restricted).execute(&mut *conn).await {
        Ok(done) => done.rows_affected(),
        // The row it would become isn't one the user may see.
        Err(sqlx::Error::Database(err)) if err.code().as_deref() == Some("42501") => return Err(hidden_from_you().into()),
        Err(err) => return Err(err.into()),
    };
    if done == 0 {
        return Err(hidden_from_you().into());
    }
    Ok(())
}

/// Its name, kind, description and source, and a lost song's facts. `lost`: None keeps a
/// lost song's as they are (a lost song made one needs them). A lost song with sources
/// can't become another kind (they'd be on something that can't have them).
#[allow(clippy::too_many_arguments)]
pub async fn edit(conn: &mut PgConnection, extra: Uuid, name: &str, kind: &str, about: &About, lost: Option<&Lost>, reason: &str) -> anyhow::Result<bool> {
    let (name, kind, about) = (checked_name(name)?, checked_kind(kind), about.checked()?);
    known_kind(conn, &kind).await?;
    let now = sqlx::query!("SELECT name, kind, description, source, lost FROM extras WHERE id = $1 FOR UPDATE", extra)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(EditRejected::NotFound("extra"))?;
    let lost = match lost {
        Some(lost) => checked_lost(&kind, Some(lost))?,
        None if kind == LOST_SONG => match &now.lost {
            Some(json) => Some(serde_json::from_value::<Lost>(json.clone())?),
            None => checked_lost(&kind, None)?,
        },
        None => None,
    };
    if now.kind == LOST_SONG && kind != LOST_SONG {
        let sources = sqlx::query_scalar!(r#"SELECT count(*) AS "n!" FROM sources WHERE extra_id = $1 AND trashed_at IS NULL"#, extra)
            .fetch_one(&mut *conn)
            .await?;
        if sources > 0 {
            return Err(EditRejected::Invalid("a lost song with sources stays a lost song (move its sources to the trash first)".into()).into());
        }
    }
    let lost_json = lost.as_ref().map(serde_json::to_value).transpose()?;
    if now.name == name && now.kind == kind && now.description == about.description && now.source == about.source && now.lost == lost_json {
        return Ok(false);
    }
    sqlx::query!(
        "UPDATE extras SET name = $2, kind = $3, description = $4, source = $5, lost = $6 WHERE id = $1",
        extra,
        name,
        kind,
        about.description,
        about.source,
        lost_json
    )
    .execute(&mut *conn)
    .await?;
    let mut from = json!({ "name": now.name, "kind": now.kind, "description": now.description, "source": now.source });
    let mut to = json!({ "name": name, "kind": kind, "description": about.description, "source": about.source });
    if now.lost.is_some() || lost_json.is_some() {
        from["lost"] = now.lost.unwrap_or(serde_json::Value::Null);
        to["lost"] = lost_json.unwrap_or(serde_json::Value::Null);
    }
    log(conn, extra, "edited", json!({ "from": from, "to": to }), reason).await?;
    Ok(true)
}

/// Taken off (kept) or brought back.
pub async fn set_hidden(conn: &mut PgConnection, extra: Uuid, hidden: bool, reason: &str) -> anyhow::Result<bool> {
    let now = sqlx::query_scalar!("SELECT hidden_at IS NOT NULL AS \"h!\" FROM extras WHERE id = $1 FOR UPDATE", extra)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(EditRejected::NotFound("extra"))?;
    if now == hidden {
        return Ok(false);
    }
    sqlx::query!("UPDATE extras SET hidden_at = CASE WHEN $2 THEN now() END WHERE id = $1", extra, hidden).execute(&mut *conn).await?;
    if hidden {
        super::proposals::resolve_for_extra(conn, extra, "the lost song was taken off").await?;
    }
    log(conn, extra, if hidden { "taken off" } else { "brought back" }, json!({}), reason).await?;
    Ok(true)
}

/// What goes along with a link: a track alone on a single and that single are one release
/// (as for groupings, credits, covers…): linking (or unlinking) one does the other too.
async fn along(conn: &mut PgConnection, with: Link) -> sqlx::Result<Vec<Link>> {
    Ok(match with {
        Link::Track(track) => super::groupings::singles_of(conn, track).await?.into_iter().map(Link::Album).collect(),
        Link::Album(album) => super::groupings::only_track_of(conn, album).await?.map(Link::Track).into_iter().collect(),
        Link::Artist(_) | Link::Grouping(_) => Vec::new(),
    })
}

/// Links it to a track, album, artist or grouping (there, and not merged away), and what goes along
/// (a track's single it's alone on, a single's only track). False: linked already.
pub async fn link(conn: &mut PgConnection, extra: Uuid, to: Link, reason: &str) -> anyhow::Result<bool> {
    let made = link_one(conn, extra, to, reason).await?;
    for other in along(conn, to).await? {
        link_one(conn, extra, other, reason).await?;
    }
    Ok(made)
}

async fn link_one(conn: &mut PgConnection, extra: Uuid, to: Link, reason: &str) -> anyhow::Result<bool> {
    let merged = match to {
        Link::Track(id) => sqlx::query_scalar!("SELECT merged_into IS NOT NULL AS \"m!\" FROM tracks WHERE id = $1", id).fetch_optional(&mut *conn).await?,
        Link::Album(id) => sqlx::query_scalar!("SELECT merged_into IS NOT NULL AS \"m!\" FROM albums WHERE id = $1", id).fetch_optional(&mut *conn).await?,
        Link::Artist(id) => sqlx::query_scalar!("SELECT merged_into IS NOT NULL AS \"m!\" FROM artists WHERE id = $1", id).fetch_optional(&mut *conn).await?,
        // (Never merged.)
        Link::Grouping(id) => sqlx::query_scalar!("SELECT false AS \"m!\" FROM groupings WHERE id = $1", id).fetch_optional(&mut *conn).await?,
    };
    match merged {
        None => return Err(EditRejected::NotFound(to.name()).into()),
        Some(true) => return Err(EditRejected::Invalid(format!("that {} was merged into another: link that one", to.name())).into()),
        Some(false) => {}
    }
    let (track, album, artist, grouping) = to.ids();
    let made = sqlx::query!(
        "INSERT INTO extra_links (extra_id, track_id, album_id, artist_id, grouping_id) VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        extra,
        track,
        album,
        artist,
        grouping
    )
    .execute(&mut *conn)
    .await?
    .rows_affected()
        > 0;
    if made {
        log(conn, extra, "linked", json!({ "to": to }), reason).await?;
    }
    Ok(made)
}

/// An album or artist was merged (or a merge undone): the extras linked to it now show
/// elsewhere, though no link changed, so clients are told they changed (small deltas).
pub async fn touch_linked(conn: &mut PgConnection, album: Option<Uuid>, artist: Option<Uuid>) -> sqlx::Result<()> {
    sqlx::query!(
        r#"SELECT log_change('extra', x.id) AS "_!: ()" FROM (
               SELECT DISTINCT extra_id AS id FROM extra_links
               WHERE ($1::uuid IS NOT NULL AND album_id IS NOT NULL AND (album_id = $1 OR final_album(album_id) = $1))
                  OR ($2::uuid IS NOT NULL AND artist_id IS NOT NULL AND (artist_id = $2 OR final_artist(artist_id) = $2))
           ) x"#,
        album,
        artist
    )
    .fetch_all(conn)
    .await?;
    Ok(())
}

/// Undoes a link, and those that went along (a track's single it's alone on, a single's
/// only track). False: it wasn't linked (or the other side isn't seen).
pub async fn unlink(conn: &mut PgConnection, extra: Uuid, from: Link, reason: &str) -> anyhow::Result<bool> {
    let gone = unlink_one(conn, extra, from, reason).await?;
    for other in along(conn, from).await? {
        unlink_one(conn, extra, other, reason).await?;
    }
    Ok(gone)
}

async fn unlink_one(conn: &mut PgConnection, extra: Uuid, from: Link, reason: &str) -> anyhow::Result<bool> {
    let (track, album, artist, grouping) = from.ids();
    // A link made to something merged into it since goes too.
    let gone = sqlx::query!(
        r#"DELETE FROM extra_links WHERE extra_id = $1
           AND (($2::uuid IS NOT NULL AND track_id IS NOT NULL AND (track_id = $2 OR final_track(track_id) = $2))
                OR ($3::uuid IS NOT NULL AND album_id IS NOT NULL AND (album_id = $3 OR final_album(album_id) = $3))
                OR ($4::uuid IS NOT NULL AND artist_id IS NOT NULL AND (artist_id = $4 OR final_artist(artist_id) = $4))
                OR ($5::uuid IS NOT NULL AND grouping_id = $5))"#,
        extra,
        track,
        album,
        artist,
        grouping
    )
    .execute(&mut *conn)
    .await?
    .rows_affected()
        > 0;
    if gone {
        log(conn, extra, "unlinked", json!({ "from": from }), reason).await?;
    }
    Ok(gone)
}

/// An artist turned into a collective (`db::groupings::turn_into_collective`): the extras
/// linked to it are linked to the grouping instead (the link changes sides; one linked to
/// both already loses the artist's), each logged. Only those the user sees, unless run as
/// the system. Returns the extras, in order.
pub async fn move_to_grouping(conn: &mut PgConnection, artist: Uuid, grouping: Uuid, name: &str, reason: &str) -> anyhow::Result<Vec<Uuid>> {
    let mut moved = sqlx::query_scalar!(
        r#"DELETE FROM extra_links l WHERE l.artist_id = $1
           AND EXISTS (SELECT 1 FROM extra_links o WHERE o.extra_id = l.extra_id AND o.grouping_id = $2)
           RETURNING l.extra_id"#,
        artist,
        grouping
    )
    .fetch_all(&mut *conn)
    .await?;
    moved.extend(
        sqlx::query_scalar!("UPDATE extra_links SET artist_id = NULL, grouping_id = $2 WHERE artist_id = $1 RETURNING extra_id", artist, grouping)
            .fetch_all(&mut *conn)
            .await?,
    );
    moved.sort();
    for &extra in &moved {
        let details = json!({ "from": Link::Artist(artist), "to": Link::Grouping(grouping), "artist": name });
        log(conn, extra, "moved to the collective", details, reason).await?;
    }
    Ok(moved)
}

// ---- Merging ----

/// A file that moved, or stayed.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct FileMoved {
    pub id: Uuid,
    pub name: String,
}

/// What merging one extra into another did (or, previewed, would).
#[derive(Debug, Serialize)]
pub struct MergedExtra {
    pub id: Uuid,
    pub name: String,
    /// Its files that went to the extra kept.
    pub files_moved: Vec<FileMoved>,
    /// Its files the extra kept has already (the same bytes): they stay on this one, in the trash.
    pub files_duplicate: Vec<FileMoved>,
    /// Its links that went over.
    pub links_moved: Vec<Linked>,
    /// Its links the other had already.
    pub links_duplicate: Vec<Linked>,
}

#[derive(Debug, Serialize)]
pub struct MergeReport {
    pub into: Uuid,
    pub into_name: String,
    pub merged: Vec<MergedExtra>,
}

/// What the log of a merge holds, to undo it with.
#[derive(Debug, Serialize, Deserialize)]
struct MergeDetails {
    into: Uuid,
    files: Vec<Uuid>,
    link_ids: Vec<Uuid>,
    dropped_links: Vec<Link>,
    /// A lost song's sources (merges from before 0072 have none).
    #[serde(default)]
    sources: super::sources::MovedSources,
}

fn link_of(track: Option<Uuid>, album: Option<Uuid>, artist: Option<Uuid>, grouping: Option<Uuid>) -> Option<Link> {
    track.map(Link::Track).or(album.map(Link::Album)).or(artist.map(Link::Artist)).or(grouping.map(Link::Grouping))
}

struct Candidate {
    name: String,
    lost_song: bool,
    restricted: bool,
    groups: Vec<Uuid>,
    from_track: Option<Uuid>,
    merged_into: Option<Uuid>,
    hidden: bool,
}

async fn candidate(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Candidate> {
    let row = sqlx::query!(
        r#"SELECT name, kind, is_restricted, from_track_id, merged_into, hidden_at IS NOT NULL AS "hidden!" FROM extras WHERE id = $1 FOR UPDATE"#,
        id
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(EditRejected::NotFound("extra"))?;
    let groups = sqlx::query_scalar!("SELECT group_id FROM extra_access WHERE extra_id = $1 ORDER BY group_id", id).fetch_all(&mut *conn).await?;
    Ok(Candidate { name: row.name, lost_song: row.kind == LOST_SONG, restricted: row.is_restricted, groups, from_track: row.from_track_id, merged_into: row.merged_into, hidden: row.hidden })
}

/// Merges extras into `target`: their files and links move to it (a file whose bytes it has
/// already, and a link it has already, stay behind), and each is taken off and put in the
/// trash, which anyone may take it out of (undoing the merge) until an admin purges it after
/// the grace period. The target keeps its name, kind, description and source. They must be
/// seen by the same people (else make them so first, so a merge never opens a file to more
/// people), none made from a track (`back_to_track` first), none already merged, and the
/// target not taken off. Everything is logged on both.
pub async fn merge(conn: &mut PgConnection, target: Uuid, sources: &[Uuid], reason: &str) -> anyhow::Result<MergeReport> {
    let mut sources = sources.to_vec();
    sources.sort();
    sources.dedup();
    if sources.is_empty() {
        return Err(EditRejected::Invalid("choose the extras to merge into it".into()).into());
    }
    if sources.contains(&target) {
        return Err(EditRejected::Invalid("an extra can't be merged into itself".into()).into());
    }
    let kept = candidate(conn, target).await?;
    if kept.merged_into.is_some() || kept.hidden {
        return Err(EditRejected::Invalid(format!("“{}” is taken off or merged into another: merge into that one, or bring it back first", kept.name)).into());
    }
    if kept.from_track.is_some() {
        return Err(EditRejected::Invalid(format!("“{}” was made from a track: make it a track again first", kept.name)).into());
    }
    let mut candidates = Vec::new();
    for &id in &sources {
        let c = candidate(conn, id).await?;
        if c.merged_into.is_some() {
            return Err(EditRejected::Invalid(format!("“{}” was merged into another already", c.name)).into());
        }
        if c.from_track.is_some() {
            return Err(EditRejected::Invalid(format!("“{}” was made from a track: make it a track again first", c.name)).into());
        }
        if c.lost_song != kept.lost_song {
            return Err(EditRejected::Invalid(format!("“{}” and “{}” aren't both lost songs: a lost song is merged only with another", c.name, kept.name)).into());
        }
        if c.restricted != kept.restricted || c.groups != kept.groups {
            return Err(EditRejected::Invalid(format!("“{}” and “{}” aren't seen by the same people: change that first (their files would be opened to others)", c.name, kept.name)).into());
        }
        candidates.push((id, c));
    }

    let mut shas: std::collections::HashSet<String> =
        sqlx::query_scalar!("SELECT sha256 FROM extra_files WHERE extra_id = $1", target).fetch_all(&mut *conn).await?.into_iter().collect();
    let mut merged = Vec::new();
    for (id, c) in candidates {
        let mut report = MergedExtra { id, name: c.name, files_moved: Vec::new(), files_duplicate: Vec::new(), links_moved: Vec::new(), links_duplicate: Vec::new() };
        let files = sqlx::query!("SELECT id, name, sha256 FROM extra_files WHERE extra_id = $1 ORDER BY added_at, id", id).fetch_all(&mut *conn).await?;
        for f in files {
            let file = FileMoved { id: f.id, name: f.name };
            if shas.insert(f.sha256) {
                sqlx::query!("UPDATE extra_files SET extra_id = $2 WHERE id = $1", f.id, target).execute(&mut *conn).await?;
                report.files_moved.push(file);
            } else {
                report.files_duplicate.push(file);
            }
        }
        // Named before the move (the same way for both, so a track merged since counts once).
        let theirs = links(conn, id).await?;
        let ours: Vec<(String, Uuid)> = links(conn, target).await?.into_iter().map(|l| (l.kind, l.id)).collect();
        for l in theirs {
            if ours.contains(&(l.kind.clone(), l.id)) { report.links_duplicate.push(l) } else { report.links_moved.push(l) }
        }
        let link_ids = sqlx::query_scalar!(
            r#"UPDATE extra_links l SET extra_id = $2 WHERE l.extra_id = $1
               AND NOT EXISTS (SELECT 1 FROM extra_links o WHERE o.extra_id = $2
                               AND COALESCE(o.track_id, o.album_id, o.artist_id, o.grouping_id) = COALESCE(l.track_id, l.album_id, l.artist_id, l.grouping_id))
               RETURNING l.id"#,
            id,
            target
        )
        .fetch_all(&mut *conn)
        .await?;
        // What is left was on the other already: it comes off, so the old extra is on no page.
        let dropped = sqlx::query!("DELETE FROM extra_links WHERE extra_id = $1 RETURNING track_id, album_id, artist_id, grouping_id", id)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .filter_map(|r| link_of(r.track_id, r.album_id, r.artist_id, r.grouping_id))
            .collect::<Vec<_>>();
        sqlx::query!(
            "UPDATE extras SET merged_into = $2, hidden_at = COALESCE(hidden_at, now()), trashed_at = now(), trashed_by = current_app_user() WHERE id = $1",
            id,
            target
        )
        .execute(&mut *conn)
        .await?;
        let sources = super::sources::move_all(conn, SourceOwner::Extra(id), SourceOwner::Extra(target)).await?;
        super::proposals::resolve_for_extra(conn, id, "the lost song was merged").await?;
        let details = MergeDetails { into: target, files: report.files_moved.iter().map(|f| f.id).collect(), link_ids, dropped_links: dropped, sources };
        log(conn, id, "merged into", serde_json::to_value(&details)?, reason).await?;
        let files: Vec<_> = report.files_moved.iter().map(|f| json!({ "id": f.id, "name": f.name })).collect();
        log(conn, target, "merged in", json!({ "from": id, "name": report.name, "files": files, "links": report.links_moved }), reason).await?;
        merged.push(report);
    }
    Ok(MergeReport { into: target, into_name: kept.name, merged })
}

/// Undoes a merge (an extra taken out of the trash): the files and links it gave go back,
/// and it's seen again. False: it isn't in the trash as a merged one (or it was purged).
pub async fn unmerge(conn: &mut PgConnection, extra: Uuid, reason: &str) -> anyhow::Result<bool> {
    let row = sqlx::query!(
        "SELECT merged_into, trashed_at, purged_at FROM extras WHERE id = $1 FOR UPDATE",
        extra
    )
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(false) };
    if row.merged_into.is_none() || row.trashed_at.is_none() || row.purged_at.is_some() {
        return Ok(false);
    }
    let entry = sqlx::query_scalar!(r#"SELECT details FROM extra_log WHERE extra_id = $1 AND what = 'merged into' ORDER BY id DESC LIMIT 1"#, extra)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| EditRejected::Invalid("its merge isn't in its log".into()))?;
    let details: MergeDetails = serde_json::from_value(entry)?;
    sqlx::query!("UPDATE extra_files SET extra_id = $1 WHERE id = ANY($2)", extra, &details.files).execute(&mut *conn).await?;
    sqlx::query!("UPDATE extra_links SET extra_id = $1 WHERE id = ANY($2)", extra, &details.link_ids).execute(&mut *conn).await?;
    for l in &details.dropped_links {
        let (track, album, artist, grouping) = l.ids();
        sqlx::query!(
            "INSERT INTO extra_links (extra_id, track_id, album_id, artist_id, grouping_id) VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
            extra,
            track,
            album,
            artist,
            grouping
        )
        .execute(&mut *conn)
        .await?;
    }
    super::sources::unmove_all(conn, &details.sources, SourceOwner::Extra(extra), SourceOwner::Extra(details.into)).await?;
    sqlx::query!("UPDATE extras SET merged_into = NULL, hidden_at = NULL, trashed_at = NULL, trashed_by = NULL WHERE id = $1", extra).execute(&mut *conn).await?;
    log(conn, extra, "merge undone", json!({ "from": details.into }), reason).await?;
    log(conn, details.into, "merge undone", json!({ "extra": extra }), reason).await?;
    Ok(true)
}

/// An extra holding a file with these bytes already.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct StoredAs {
    pub extra_id: Uuid,
    pub name: String,
    /// The extra or the file is taken off.
    pub hidden: bool,
}

impl StoredAs {
    /// "the extra “Clip”" / "the extra “Clip” (taken off)", for messages.
    pub fn described(&self) -> String {
        format!("the extra “{}”{}", self.name, if self.hidden { " (taken off)" } else { "" })
    }
}

/// The extra that has a file with these bytes (one the user sees; one not taken off first),
/// so the same file isn't brought in twice.
pub async fn stored_as(conn: &mut PgConnection, sha256: &str) -> sqlx::Result<Option<StoredAs>> {
    sqlx::query_as!(
        StoredAs,
        r#"SELECT e.id AS extra_id, e.name, (e.hidden_at IS NOT NULL OR f.hidden_at IS NOT NULL) AS "hidden!"
           FROM extra_files f JOIN extras e ON e.id = f.extra_id
           WHERE f.sha256 = $1
           ORDER BY 3, f.added_at
           LIMIT 1"#,
        sha256
    )
    .fetch_optional(conn)
    .await
}

/// Refuses bytes some extra has already (the extras the user can't see count too), so a
/// file is kept once. Takes a lock on the bytes until the transaction ends, so two uploads of
/// the same file at once can't both pass. `allowed`: extras that may hold them (a track
/// made an extra again keeps its file).
async fn check_new_bytes(conn: &mut PgConnection, sha256: &str, allowed: &[Uuid]) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))").bind(sha256).execute(&mut *conn).await?;
    let seen = stored_as(conn, sha256).await?;
    let system = super::as_system(conn).await?;
    let holder = sqlx::query_scalar!("SELECT f.extra_id FROM extra_files f WHERE f.sha256 = $1 AND f.extra_id <> ALL($2) LIMIT 1", sha256, allowed)
        .fetch_optional(&mut *conn)
        .await?;
    system.end(conn).await?;
    if holder.is_none() {
        return Ok(());
    }
    Err(EditRejected::Invalid(match seen {
        Some(stored) => format!("{} has this file already: add it there, or merge the extras", stored.described()),
        None => "an extra you can't see has this file already".into(),
    })
    .into())
}

/// A file (its bytes stored already, and registered) added to an extra. Refused if another
/// extra has the same bytes already (see `stored_as`, which callers use to say so first).
pub async fn add_file(conn: &mut PgConnection, extra: Uuid, sha256: &str, name: &str, size_bytes: i64, facts: &FileFacts, reason: &str) -> anyhow::Result<Uuid> {
    check_new_bytes(conn, sha256, &[]).await?;
    insert_file(conn, extra, sha256, name, size_bytes, facts, reason).await
}

async fn insert_file(conn: &mut PgConnection, extra: Uuid, sha256: &str, name: &str, size_bytes: i64, facts: &FileFacts, reason: &str) -> anyhow::Result<Uuid> {
    sqlx::query_scalar!("SELECT id FROM extras WHERE id = $1", extra).fetch_optional(&mut *conn).await?.ok_or(EditRejected::NotFound("extra"))?;
    if let Some((thumb, volume)) = &facts.thumb {
        super::blobs::register(conn, thumb, volume, None).await?;
    }
    let id = sqlx::query_scalar!(
        r#"INSERT INTO extra_files (extra_id, sha256, name, size_bytes, container, codec, sample_rate, channels, bit_depth, duration_ms,
                                    width, height, frame_rate, video_codec, thumb_sha256, imported_from)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16) RETURNING id"#,
        extra,
        sha256,
        name,
        size_bytes,
        facts.container,
        facts.codec,
        facts.sample_rate,
        facts.channels,
        facts.bit_depth,
        facts.duration_ms,
        facts.width,
        facts.height,
        facts.frame_rate,
        facts.video_codec,
        facts.thumb.as_ref().map(|t| t.0.clone()),
        facts.imported_from
    )
    .fetch_one(&mut *conn)
    .await?;
    log(conn, extra, "file added", json!({ "file": id, "name": name, "sha256": sha256 }), reason).await?;
    Ok(id)
}

/// A file's facts (a video's, read after it was added), and its thumbnail.
pub async fn set_file_facts(conn: &mut PgConnection, file: Uuid, facts: &FileFacts) -> anyhow::Result<()> {
    if let Some((thumb, volume)) = &facts.thumb {
        super::blobs::register(conn, thumb, volume, None).await?;
    }
    sqlx::query!(
        r#"UPDATE extra_files SET container = COALESCE($2, container), codec = COALESCE($3, codec), sample_rate = COALESCE($4, sample_rate),
                  channels = COALESCE($5, channels), duration_ms = COALESCE($6, duration_ms), width = $7, height = $8, frame_rate = $9,
                  video_codec = $10, thumb_sha256 = $11
           WHERE id = $1"#,
        file,
        facts.container,
        facts.codec,
        facts.sample_rate,
        facts.channels,
        facts.duration_ms,
        facts.width,
        facts.height,
        facts.frame_rate,
        facts.video_codec,
        facts.thumb.as_ref().map(|t| t.0.clone())
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// A file taken off (kept) or brought back.
pub async fn set_file_hidden(conn: &mut PgConnection, file: Uuid, hidden: bool, reason: &str) -> anyhow::Result<bool> {
    let row = sqlx::query!("SELECT extra_id, name, hidden_at IS NOT NULL AS \"h!\" FROM extra_files WHERE id = $1 FOR UPDATE", file)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(EditRejected::NotFound("file"))?;
    if row.h == hidden {
        return Ok(false);
    }
    sqlx::query!("UPDATE extra_files SET hidden_at = CASE WHEN $2 THEN now() END WHERE id = $1", file, hidden).execute(&mut *conn).await?;
    log(conn, row.extra_id, if hidden { "file taken off" } else { "file brought back" }, json!({ "file": file, "name": row.name }), reason).await?;
    Ok(true)
}

/// Where a file's bytes are, and its name (to stream it), if the user sees it.
pub async fn file_blob(conn: &mut PgConnection, file: Uuid) -> sqlx::Result<Option<(String, String)>> {
    Ok(sqlx::query!("SELECT sha256, name FROM extra_files WHERE id = $1", file).fetch_optional(conn).await?.map(|r| (r.sha256, r.name)))
}

/// One extra.
pub async fn get(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<Option<Extra>> {
    Ok(get_many(conn, &[id]).await?.pop())
}

/// Extras by id, each as `get` gives it, in the order asked; those that aren't there (or the
/// user can't see) are left out. One query per part for all of them, not per extra: an
/// artist's page can have hundreds.
pub async fn get_many(conn: &mut PgConnection, ids: &[Uuid]) -> sqlx::Result<Vec<Extra>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query!(
        r#"SELECT e.id AS "id!", e.name AS "name!", e.kind AS "kind!", e.description AS "description!",
                  e.source AS "source!", e.from_track_id, e.is_restricted AS "is_restricted!",
                  e.hidden_at IS NOT NULL AS "hidden!", e.merged_into, e.created_at AS "created_at!",
                  u.username AS "created_by?", e.lost
           FROM extras e LEFT JOIN users u ON u.id = e.created_by WHERE e.id = ANY($1)"#,
        ids
    )
    .fetch_all(&mut *conn)
    .await?;
    let made: HashMap<Uuid, Uuid> = sqlx::query!(
        r#"SELECT DISTINCT ON (l.extra_id) l.extra_id AS "extra_id!", t.id AS "track!"
           FROM extra_log l JOIN tracks t ON t.id = (l.details->>'track')::uuid
           WHERE l.extra_id = ANY($1) AND l.what = 'made a track' AND t.became_extra_id IS NULL AND t.merged_into IS NULL
           ORDER BY l.extra_id, l.id DESC"#,
        ids
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|r| (r.extra_id, r.track))
    .collect();
    let mut groups = groups_of(conn, ids).await?;
    let mut files = files_of(conn, ids).await?;
    let mut links = links_of(conn, ids).await?;
    let lost: Vec<Uuid> = rows.iter().filter(|r| r.lost.is_some()).map(|r| r.id).collect();
    let mut sources = super::sources::list_for_extras(conn, &lost).await?;
    let mut by_id: HashMap<Uuid, Extra> = rows
        .into_iter()
        .map(|row| {
            let extra = Extra {
                id: row.id,
                name: row.name,
                kind: row.kind,
                description: row.description,
                source: row.source,
                from_track: row.from_track_id,
                made_track: made.get(&row.id).copied(),
                is_restricted: row.is_restricted,
                groups: groups.remove(&row.id).unwrap_or_default(),
                hidden: row.hidden,
                merged_into: row.merged_into,
                created_at: row.created_at,
                created_by: row.created_by,
                files: files.remove(&row.id).unwrap_or_default(),
                links: links.remove(&row.id).unwrap_or_default(),
                sources: sources.remove(&row.id).unwrap_or_default(),
                // Written by `create`/`edit` only, from a `Lost`.
                lost: row.lost.and_then(|l| serde_json::from_value(l).ok()),
            };
            (row.id, extra)
        })
        .collect();
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

/// The extras linked to a track, album, artist or grouping (taken-off ones too, flagged), by name.
/// Those linked to a track, album or artist include those linked to ones merged into it (links stay where they were
/// made: undoing the merge needs nothing). Found through the links' indexes from what was merged into it
/// (`merged_tracks` and the others), not by resolving every link there is.
pub async fn linked_to(conn: &mut PgConnection, to: Link) -> sqlx::Result<Vec<Extra>> {
    let (track, album, artist, grouping) = to.ids();
    let ids = sqlx::query_scalar!(
        r#"SELECT e.id FROM extras e
           WHERE e.merged_into IS NULL
             AND e.id IN (SELECT l.extra_id FROM merged_tracks($1) m(id) JOIN extra_links l ON l.track_id = m.id AND l.track_id IS NOT NULL
                          UNION ALL
                          SELECT l.extra_id FROM merged_albums($2) m(id) JOIN extra_links l ON l.album_id = m.id AND l.album_id IS NOT NULL
                          UNION ALL
                          SELECT l.extra_id FROM merged_artists($3) m(id) JOIN extra_links l ON l.artist_id = m.id AND l.artist_id IS NOT NULL
                          UNION ALL
                          SELECT l.extra_id FROM extra_links l WHERE l.grouping_id = $4)
           ORDER BY lower(e.name), e.id"#,
        track,
        album,
        artist,
        grouping
    )
    .fetch_all(&mut *conn)
    .await?;
    get_many(conn, &ids).await
}

/// An extra's log, newest first.
pub async fn history(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<Vec<LogEntry>> {
    sqlx::query_as!(
        LogEntry,
        r#"SELECT l.what, l.details, l.reason, l.at, u.username AS "by?"
           FROM extra_log l LEFT JOIN users u ON u.id = l.by_user WHERE l.extra_id = $1 ORDER BY l.id DESC"#,
        id
    )
    .fetch_all(conn)
    .await
}

async fn groups_of(conn: &mut PgConnection, extras: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Vec<Group>>> {
    let rows = sqlx::query!(
        r#"SELECT a.extra_id AS "extra_id!", g.id, g.name FROM extra_access a JOIN groups g ON g.id = a.group_id
           WHERE a.extra_id = ANY($1) ORDER BY g.name"#,
        extras
    )
    .fetch_all(conn)
    .await?;
    let mut out: HashMap<Uuid, Vec<Group>> = HashMap::new();
    for r in rows {
        out.entry(r.extra_id).or_default().push(Group { id: r.id, name: r.name });
    }
    Ok(out)
}

async fn files_of(conn: &mut PgConnection, extras: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Vec<ExtraFile>>> {
    let rows = sqlx::query!(
        r#"SELECT extra_id, id, name, sha256, size_bytes, container, codec, sample_rate, channels, bit_depth, duration_ms,
                  width, height, frame_rate, video_codec,
                  left(CASE WHEN width IS NOT NULL AND video_codec IS NULL THEN sha256 ELSE thumb_sha256 END, 16) AS thumb,
                  hidden_at IS NOT NULL AS "hidden!", added_at
           FROM extra_files WHERE extra_id = ANY($1) ORDER BY lower(name), id"#,
        extras
    )
    .fetch_all(conn)
    .await?;
    let mut out: HashMap<Uuid, Vec<ExtraFile>> = HashMap::new();
    for r in rows {
        out.entry(r.extra_id).or_default().push(ExtraFile {
            id: r.id,
            name: r.name,
            sha256: r.sha256,
            size_bytes: r.size_bytes,
            container: r.container,
            codec: r.codec,
            sample_rate: r.sample_rate,
            channels: r.channels,
            bit_depth: r.bit_depth,
            duration_ms: r.duration_ms,
            width: r.width,
            height: r.height,
            frame_rate: r.frame_rate,
            video_codec: r.video_codec,
            thumb: r.thumb,
            hidden: r.hidden,
            added_at: r.added_at,
        });
    }
    Ok(out)
}

async fn links(conn: &mut PgConnection, extra: Uuid) -> sqlx::Result<Vec<Linked>> {
    Ok(links_of(conn, &[extra]).await?.remove(&extra).unwrap_or_default())
}

async fn links_of(conn: &mut PgConnection, extras: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Vec<Linked>>> {
    let rows = sqlx::query!(
        r#"SELECT s.extra_id AS "extra_id!", s.kind AS "kind!", s.id AS "id!", s.title AS "title!" FROM (
               SELECT DISTINCT ON (l.extra_id, COALESCE(t.id, al.id, a.id, l.grouping_id))
                      l.extra_id,
                      CASE WHEN l.track_id IS NOT NULL THEN 'track' WHEN l.album_id IS NOT NULL THEN 'album'
                           WHEN l.artist_id IS NOT NULL THEN 'artist' ELSE 'grouping' END AS kind,
                      COALESCE(t.id, al.id, a.id, l.grouping_id) AS id,
                      COALESCE(t.title, al.title, a.name, g.name) AS title, l.id AS link
               FROM extra_links l
               -- Merged since: the one it went into.
               LEFT JOIN tracks t ON t.id = final_track(l.track_id)
               LEFT JOIN albums al ON al.id = final_album(l.album_id)
               LEFT JOIN artists a ON a.id = final_artist(l.artist_id)
               LEFT JOIN groupings g ON g.id = l.grouping_id
               WHERE l.extra_id = ANY($1) AND COALESCE(t.id, al.id, a.id, g.id) IS NOT NULL
               ORDER BY l.extra_id, COALESCE(t.id, al.id, a.id, l.grouping_id), l.id
           ) s ORDER BY s.link"#,
        extras
    )
    .fetch_all(conn)
    .await?;
    let mut out: HashMap<Uuid, Vec<Linked>> = HashMap::new();
    for r in rows {
        out.entry(r.extra_id).or_default().push(Linked { kind: r.kind, id: r.id, title: r.title });
    }
    Ok(out)
}

// ---- A track becoming an extra, and back ----

/// An album a track was on, and whether it had no other track (then it's hidden with it).
#[derive(Debug, Serialize, PartialEq)]
pub struct AlbumLeft {
    pub id: Uuid,
    pub title: String,
    pub alone: bool,
}

/// What turning a track into an extra does (or, previewed, would).
#[derive(Debug, Serialize)]
pub struct FromTrack {
    pub extra_id: Uuid,
    pub name: String,
    pub kind: String,
    pub source: String,
    /// The file it takes (the track's, the same bytes).
    pub file: String,
    pub file_id: Uuid,
    /// Its bytes (to examine it: a video gets its facts and thumbnail after).
    #[serde(skip)]
    pub sha256: String,
    pub links: Vec<Linked>,
    pub access: Access,
    pub albums: Vec<AlbumLeft>,
}

/// Turns a track into an extra: an extra named after it (or `name`), of `kind`, with its
/// file (the same bytes), seen by those who see the track, linked to `belongs_to` (the song
/// it's part of, if said) and to the track's primary artists, its source said in words
/// (unless `about` says one). The track stays, with everything on it, but nobody sees it
/// anymore (see migration 0042); `back_to_track` undoes it.
pub async fn track_to_extra(conn: &mut PgConnection, track: Uuid, kind: &str, name: Option<&str>, about: &About, belongs_to: Option<Uuid>, reason: &str) -> anyhow::Result<FromTrack> {
    let row = sqlx::query!(
        r#"SELECT t.title, f.sha256, COALESCE(f.original_filename, f.uploaded_filename) AS "file_name!", f.size_bytes,
                  f.container, f.codec, f.sample_rate, f.channels, f.bit_depth, f.duration_ms,
                  src.platform AS "platform?", src.external_id AS "external_id?"
           FROM tracks t
           JOIN files f ON f.id = t.file_id
           LEFT JOIN source_snapshots ss ON ss.id = f.origin_snapshot_id
           LEFT JOIN sources src ON src.id = ss.source_id
           WHERE t.id = $1 AND t.merged_into IS NULL"#,
        track
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(EditRejected::NotFound("track"))?;
    if belongs_to == Some(track) {
        return Err(EditRejected::Invalid("it can't belong to itself: choose the song it's part of".into()).into());
    }
    let artists = sqlx::query_scalar!("SELECT artist_id FROM track_credits WHERE track_id = $1 AND role = 'primary' ORDER BY position", track)
        .fetch_all(&mut *conn)
        .await?;
    let albums = sqlx::query_as!(
        AlbumLeft,
        r#"SELECT a.id, a.title,
                  NOT EXISTS (SELECT 1 FROM album_tracks x JOIN tracks o ON o.id = x.track_id
                              WHERE x.album_id = a.id AND x.track_id <> $1) AS "alone!"
           FROM album_tracks at JOIN albums a ON a.id = at.album_id AND a.merged_into IS NULL
           WHERE at.track_id = $1 ORDER BY a.title"#,
        track
    )
    .fetch_all(&mut *conn)
    .await?;

    let mut about = about.clone();
    if about.source.trim().is_empty()
        && let Some(platform) = &row.platform
    {
        about.source = match &row.external_id {
            Some(id) => format!("{platform} {id} (the track's source)"),
            None => format!("{platform} (the track's source)"),
        };
    }
    let mut links: Vec<Link> = belongs_to.map(Link::Track).into_iter().collect();
    links.extend(artists.into_iter().map(Link::Artist));
    let access = access_of_track(conn, track).await?;
    let name = name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(&row.title).to_string();
    let (extra, access) = create(conn, &name, kind, &about, &links, Some(access), None, reason).await?;
    let facts = FileFacts {
        container: row.container,
        codec: row.codec,
        sample_rate: row.sample_rate,
        channels: row.channels,
        bit_depth: row.bit_depth,
        duration_ms: row.duration_ms,
        ..Default::default()
    };
    // Its file again (the track was an extra before, and came back): fine; the same bytes in
    // some other extra: it would be there twice.
    let before = sqlx::query_scalar!("SELECT id FROM extras WHERE from_track_id = $1", track).fetch_all(&mut *conn).await?;
    check_new_bytes(conn, &row.sha256, &before).await?;
    let file_id = insert_file(conn, extra, &row.sha256, &row.file_name, row.size_bytes, &facts, reason).await?;
    log(conn, extra, "made from a track", json!({ "track": track, "title": row.title }), reason).await?;
    sqlx::query!("SELECT track_became_extra($1, $2)", track, extra).execute(&mut *conn).await?;
    let made = get(conn, extra).await?.ok_or(EditRejected::NotFound("extra"))?;
    Ok(FromTrack {
        extra_id: extra,
        name: made.name,
        kind: made.kind,
        source: made.source,
        file: row.file_name,
        file_id,
        sha256: row.sha256,
        links: made.links,
        access,
        albums,
    })
}

/// Undoes `track_to_extra`: the track is seen again (and its albums), the extra taken off
/// (kept). Returns the track.
pub async fn back_to_track(conn: &mut PgConnection, extra: Uuid, reason: &str) -> anyhow::Result<Uuid> {
    // Logged first: it's there to write to either way.
    log(conn, extra, "made a track again", json!({}), reason).await?;
    match sqlx::query_scalar!(r#"SELECT extra_back_to_track($1) AS "track!""#, extra).fetch_one(&mut *conn).await {
        Ok(track) => Ok(track),
        Err(sqlx::Error::Database(err)) if err.code().as_deref() == Some("P0002") => Err(EditRejected::NotFound("extra made from a track").into()),
        Err(err) => Err(err.into()),
    }
}

/// Whether the extra has a video that the track doesn't play: the track plays the sound
/// taken out of it.
async fn video_stays(conn: &mut PgConnection, extra: Uuid, track: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM extra_files x
                          WHERE x.extra_id = $1 AND x.video_codec IS NOT NULL AND x.hidden_at IS NULL
                            AND NOT EXISTS (SELECT 1 FROM tracks t JOIN files f ON f.id = t.file_id
                                            WHERE t.id = $2 AND f.sha256 = x.sha256)) AS "stays!""#,
        extra,
        track
    )
    .fetch_one(conn)
    .await
}

/// An extra whose file became a track (`api::extras::to_track`), with the track in its
/// history. A track plays the extra's file, so the extra is taken off (kept, and brought
/// back like any); a video's track plays the sound taken out of it, and the video stays,
/// linked to the track.
pub async fn made_track(conn: &mut PgConnection, extra: Uuid, track: Uuid, reason: &str) -> anyhow::Result<()> {
    if video_stays(conn, extra, track).await? {
        link_one(conn, extra, Link::Track(track), reason).await?;
    } else {
        sqlx::query!("UPDATE extras SET hidden_at = COALESCE(hidden_at, now()) WHERE id = $1", extra).execute(&mut *conn).await?;
    }
    log(conn, extra, "made a track", json!({ "track": track }), reason).await?;
    Ok(())
}

/// The extra a track was made from (`made_track`), if the user can see it.
pub async fn made_from(conn: &mut PgConnection, track: Uuid) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar!(
        r#"SELECT e.id AS "id!" FROM extra_log l JOIN extras e ON e.id = l.extra_id
           WHERE l.what = 'made a track' AND l.details->>'track' = $1::text
           ORDER BY l.id DESC LIMIT 1"#,
        track.to_string()
    )
    .fetch_optional(conn)
    .await
}

/// Undoes `made_track`: the track it made is hidden as a track made into an extra is, and
/// the extra is brought back (it is then "made from" that track, which `back_to_track`
/// reverses). Returns the track.
pub async fn undo_made_track(conn: &mut PgConnection, extra: Uuid, reason: &str) -> anyhow::Result<Uuid> {
    let track = get(conn, extra).await?.ok_or(EditRejected::NotFound("extra"))?.made_track.ok_or(EditRejected::NotFound("track made from this extra"))?;
    // Before the track is hidden: it can't be read after.
    let stays = video_stays(conn, extra, track).await?;
    if stays {
        // A video stays, and no longer belongs to the track.
        unlink_one(conn, extra, Link::Track(track), reason).await?;
    }
    match sqlx::query!("SELECT track_became_extra($1, $2)", track, extra).execute(&mut *conn).await {
        Ok(_) => {}
        Err(sqlx::Error::Database(err)) if err.code().as_deref() == Some("P0002") => return Err(EditRejected::NotFound("track").into()),
        Err(err) => return Err(err.into()),
    }
    if !stays {
        sqlx::query!("UPDATE extras SET hidden_at = NULL WHERE id = $1", extra).execute(&mut *conn).await?;
    }
    log(conn, extra, "track undone", json!({ "track": track }), reason).await?;
    Ok(track)
}

/// The extra a track became (made into an extra, so hidden), if the user can see it.
pub async fn became(conn: &mut PgConnection, track: Uuid) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar!(r#"SELECT id AS "id!" FROM extras WHERE id = track_became_extra($1)"#, track)
        .fetch_optional(conn)
        .await
}
