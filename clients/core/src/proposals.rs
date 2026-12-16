//! Proposals from tools (`GET /api/proposals`): a script's or a language model's suggested
//! change to an artist (a new name, another name it goes by, a duplicate to merge), to whose a
//! platform account is, or to what a lost song lacks, for a person to adopt or reject on the
//! Review page. This holds what a client needs of them: the list as the server answers it,
//! what each would do in words, matching a typed filter, and the calls that adopt or reject
//! many at once (a request is at most `BATCH`, so more are sent in turn). Proposals about
//! tracks are review flags (`review`).
//!
//! Links come from the server (`account_url`, `source_urls`): a platform's own pages are
//! known to its extension, not to a client.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::api::Api;

/// How many proposals one request asks for or names (the server's limit).
const BATCH: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Artist,
    Album,
    Account,
    LostSong,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Artist, Kind::Album, Kind::Account, Kind::LostSong];

    /// For a chip: "Artists".
    pub fn plural(self) -> &'static str {
        match self {
            Kind::Artist => "Artists",
            Kind::Album => "Albums",
            Kind::Account => "Accounts",
            Kind::LostSong => "Lost songs",
        }
    }
}

/// A proposal as the server lists it. What doesn't apply to its kind is null, or empty.
#[derive(Debug, Clone, Deserialize)]
pub struct Listed {
    pub id: Uuid,
    pub kind: Kind,
    /// The artist it's on. None for an account nobody holds.
    #[serde(default)]
    pub artist_id: Option<Uuid>,
    #[serde(default)]
    pub artist_name: Option<String>,
    /// An album proposal's album (`name` is its title, `artists` its credited artists).
    #[serde(default)]
    pub album_id: Option<Uuid>,
    /// A lost song proposal's lost song, its title and its artists' names.
    #[serde(default)]
    pub extra_id: Option<Uuid>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub artists: Vec<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    /// What the tool sent.
    pub proposal: Value,
    /// What the subject was when proposed (a lost song's date and length).
    #[serde(default)]
    pub was: Value,
    #[serde(default)]
    pub to_name: Option<String>,
    #[serde(default)]
    pub merge_from_name: Option<String>,
    /// `(alias, other artist's name)`.
    #[serde(default)]
    pub also_named: Vec<(String, String)>,
    #[serde(default)]
    pub account_url: Option<String>,
    #[serde(default)]
    pub source_urls: Vec<Option<String>>,
}

/// A piece of what a tool found.
#[derive(Debug, Clone, PartialEq)]
pub struct Evidence {
    pub label: String,
    pub url: Option<String>,
    pub quote: Option<String>,
}

/// A line of `describe`, with where to open what it names, if the platform says.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub text: String,
    pub url: Option<String>,
}

fn text<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter().try_fold(value, |v, key| v.get(*key))?.as_str()
}

/// "3:07".
fn clock(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// A fact's change, "none → 2019-05", if the proposal makes one.
fn fact_change(item: &Listed, field: &str, shown: impl Fn(&Value) -> String) -> Option<String> {
    let to = item.proposal.get(field).filter(|v| !v.is_null())?;
    let was = item.was.get(field).filter(|v| !v.is_null()).map_or_else(|| "none".to_string(), &shown);
    Some(format!("{was} → {}", shown(to)))
}

impl Listed {
    /// Who proposed it: the tool, and the model if any.
    pub fn agent(&self) -> &str {
        text(&self.proposal, &["agent"]).unwrap_or("")
    }

    /// Why, in the tool's words.
    pub fn reason(&self) -> &str {
        text(&self.proposal, &["reason"]).unwrap_or("")
    }

    pub fn evidence(&self) -> Vec<Evidence> {
        self.proposal
            .get("evidence")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|e| Evidence {
                label: text(e, &["label"]).unwrap_or("?").to_string(),
                url: text(e, &["url"]).map(str::to_string),
                quote: text(e, &["quote"]).map(str::to_string),
            })
            .collect()
    }

    /// What the proposal is about, as a person names it: the artist, album, or lost song.
    pub fn subject(&self) -> &str {
        match self.kind {
            Kind::Album | Kind::LostSong => self.name.as_deref().unwrap_or("?"),
            _ => self.artist_name.as_deref().unwrap_or(""),
        }
    }

    /// An account proposal's account: how it's shown, and its page if the platform has one.
    pub fn account_label(&self) -> Line {
        let platform = self.platform.as_deref().unwrap_or("?");
        let account = self.account.as_deref().unwrap_or("?");
        match &self.account_url {
            Some(url) => Line { text: url.trim_start_matches("https://").trim_start_matches("http://").to_string(), url: Some(url.clone()) },
            None => Line { text: format!("{platform} account {account}"), url: None },
        }
    }

    /// What adopting it does, a line for each change, with the page of what a line names.
    pub fn lines(&self) -> Vec<Line> {
        let plain = |text: String| Line { text, url: None };
        match self.kind {
            Kind::Account => {
                let tracks = self.proposal.get("tracks").and_then(Value::as_array).map_or(0, Vec::len);
                let with = if tracks > 0 { format!(", with the {tracks} tracks that came from it") } else { String::new() };
                let to = if let Some(name) = &self.to_name {
                    format!("“{name}”")
                } else if let Some(new) = self.proposal.pointer("/to/new_artist") {
                    let name = text(new, &["name"]).unwrap_or("?");
                    match text(new, &["disambiguation"]).filter(|d| !d.is_empty()) {
                        Some(d) => format!("a new artist “{name}” ({d})"),
                        None => format!("a new artist “{name}”"),
                    }
                } else if let Some(new) = self.proposal.pointer("/to/new_grouping") {
                    format!("a new {} grouping “{}”", text(new, &["kind"]).unwrap_or("?"), text(new, &["name"]).unwrap_or("?"))
                } else {
                    "somewhere you can't see".into()
                };
                vec![plain(match text(&self.proposal, &["change"]) {
                    Some("add") if self.artist_id.is_none() && self.proposal.pointer("/to/new_artist").is_some() => {
                        format!("is nobody's in the library: make {to} for it")
                    }
                    Some("add") => "is its own account: add it".to_string(),
                    Some("move") => format!("isn't its own: move it to {to}{with}"),
                    Some("group") => format!("is nobody's in the library: put it in {to}{with}"),
                    Some("remove") => "isn't its own: remove it".to_string(),
                    _ => "?".to_string(),
                })]
            }
            Kind::Artist => {
                let patch = self.proposal.get("patch").cloned().unwrap_or_default();
                let mut lines = Vec::new();
                if let Some(name) = text(&patch, &["name"]) {
                    lines.push(plain(format!("rename it to “{name}”")));
                }
                if let Some(text) = text(&patch, &["disambiguation"]) {
                    lines.push(plain(format!("set its disambiguation to “{text}”")));
                }
                for alias in patch.get("aliases_add").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                    let others: Vec<String> = self
                        .also_named
                        .iter()
                        .filter(|(named, _)| named == alias)
                        .map(|(_, other)| format!("“{other}”"))
                        .collect();
                    lines.push(plain(if others.is_empty() {
                        format!("add the alias “{alias}”")
                    } else {
                        format!("add the alias “{alias}” (also the name of {} in the library)", others.join(", "))
                    }));
                }
                if patch.get("merge_from").is_some_and(|m| !m.is_null()) {
                    lines.push(plain(format!("merge “{}” into it, keeping that name as an alias", self.merge_from_name.as_deref().unwrap_or("an artist you can't see"))));
                }
                lines
            }
            Kind::Album => {
                let mut lines = Vec::new();
                for (n, source) in self.proposal.get("sources").and_then(Value::as_array).into_iter().flatten().enumerate() {
                    let url = self.source_urls.get(n).cloned().flatten();
                    let shown = match &url {
                        Some(url) => url.trim_start_matches("https://").trim_start_matches("http://").to_string(),
                        None => format!("{} {}", text(source, &["platform"]).unwrap_or("?"), source.get("data").map(Value::to_string).unwrap_or_default()),
                    };
                    let flag = match source.get("secondary_source").and_then(Value::as_bool) {
                        Some(true) => ", a copy someone else posted",
                        Some(false) => ", the maker's own",
                        None => "",
                    };
                    lines.push(Line { text: format!("Add the source {shown}{flag}"), url });
                }
                for removed in removed_source_labels(self) {
                    lines.push(plain(format!("Remove the source {removed}")));
                }
                lines
            }
            Kind::LostSong => {
                let mut lines = Vec::new();
                for (n, source) in self.proposal.get("sources").and_then(Value::as_array).into_iter().flatten().enumerate() {
                    let url = self.source_urls.get(n).cloned().flatten();
                    // Where it is on its platform, else which platform and what id.
                    let shown = match &url {
                        Some(url) => url.trim_start_matches("https://").trim_start_matches("http://").to_string(),
                        None => format!("{} {}", text(source, &["platform"]).unwrap_or("?"), source.get("data").map(Value::to_string).unwrap_or_default()),
                    };
                    let flag = match source.get("secondary_source").and_then(Value::as_bool) {
                        Some(true) => ", a copy someone else posted",
                        Some(false) => ", the maker's own",
                        None => "",
                    };
                    lines.push(Line { text: format!("Add the source {shown}{flag}"), url });
                }
                for removed in removed_source_labels(self) {
                    lines.push(plain(format!("Remove the source {removed}")));
                }
                if let Some(change) = fact_change(self, "release_date", |v| v.as_str().unwrap_or("?").to_string()) {
                    lines.push(plain(format!("release date: {change}")));
                }
                if let Some(change) = fact_change(self, "duration_ms", |v| v.as_i64().map(clock).unwrap_or_else(|| "?".into())) {
                    lines.push(plain(format!("length: {change}")));
                }
                lines
            }
        }
    }

    /// `lines`' words.
    pub fn describe(&self) -> Vec<String> {
        self.lines().into_iter().map(|l| l.text).collect()
    }

    /// Whether a typed filter's words are all in the artist's name, the lost song's title and
    /// artists, the account or who proposed it (any case).
    pub fn matches(&self, words: &[String]) -> bool {
        let haystack = [
            self.subject(),
            &self.artists.join(" "),
            self.platform.as_deref().unwrap_or(""),
            self.account.as_deref().unwrap_or(""),
            self.agent(),
        ]
        .join("\n")
        .to_lowercase();
        words.iter().all(|w| haystack.contains(w.as_str()))
    }
}

/// Human-readable labels for `remove_sources`, using `was.remove_sources` when present.
fn removed_source_labels(item: &Listed) -> Vec<String> {
    let info = item.was.get("remove_sources").and_then(Value::as_array);
    item.proposal
        .get("remove_sources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|id| {
            if let Some(meta) = info.and_then(|arr| arr.iter().find(|v| text(v, &["id"]) == Some(id))) {
                let platform = text(meta, &["platform"]).unwrap_or("?");
                match text(meta, &["external_id"]) {
                    Some(ext) => format!("{platform} {ext}"),
                    None => format!("{platform} ({id})"),
                }
            } else {
                id.to_string()
            }
        })
        .collect()
}

/// A typed filter as the words `Listed::matches` takes.
pub fn words(filter: &str) -> Vec<String> {
    filter.to_lowercase().split_whitespace().map(str::to_string).collect()
}

/// Every open proposal, newest first, a page at a time.
pub async fn fetch_open(api: &Api) -> Result<Vec<Listed>, String> {
    let mut all = Vec::new();
    let mut before: Option<Uuid> = None;
    loop {
        let path = match before {
            Some(before) => format!("/api/proposals?limit={BATCH}&before={before}"),
            None => format!("/api/proposals?limit={BATCH}"),
        };
        let page: Vec<Listed> = api.send_json(reqwest::Method::GET, &path, None).await.map_err(|e| e.message)?;
        let last = page.last().map(|p| p.id);
        let short = page.len() < BATCH;
        all.extend(page);
        match last {
            Some(last) if !short => before = Some(last),
            _ => return Ok(all),
        }
    }
}

/// A proposal that was left open because it was refused.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Refused {
    pub id: Uuid,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Deserialize)]
struct AdoptedOne {
    id: Uuid,
}

/// What adopting or rejecting some did, by proposal.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Answer {
    /// Adopted (or rejected) and settled.
    pub done: Vec<Uuid>,
    /// Left open: changed by someone since it was proposed.
    pub stale: Vec<Uuid>,
    /// Left open: refused, with why.
    pub refused: Vec<Refused>,
    /// Not open proposals anymore (settled elsewhere).
    pub missing: Vec<Uuid>,
    /// Why it stopped short, if it did (the proposals not yet sent were left as they are).
    pub failed: Option<String>,
}

impl Answer {
    /// The ones that are no longer open: settled here or elsewhere.
    pub fn gone(&self) -> HashSet<Uuid> {
        self.done.iter().chain(&self.missing).copied().collect()
    }

    /// A line for the page: "Adopted 3. 1 refused (still here): why." `verb`: "Adopted",
    /// "Rejected".
    pub fn notice(&self, verb: &str) -> String {
        let mut notice = format!("{verb} {}.", crate::format::thousands(self.done.len()));
        if !self.stale.is_empty() {
            notice.push_str(&format!(" {} changed since they were proposed (still here).", crate::format::thousands(self.stale.len())));
        }
        if let Some(first) = self.refused.first() {
            notice.push_str(&format!(" {} refused (still here): {}", crate::format::thousands(self.refused.len()), first.message));
        }
        if !self.missing.is_empty() {
            notice.push_str(&format!(" {} weren't open anymore.", crate::format::thousands(self.missing.len())));
        }
        notice
    }
}

/// Adopts each of `ids` as the server's Adopt does, a batch at a time.
pub async fn adopt(api: &Api, ids: &[Uuid]) -> Answer {
    #[derive(Deserialize)]
    struct Body {
        adopted: Vec<AdoptedOne>,
        stale: Vec<Uuid>,
        refused: Vec<Refused>,
        missing: Vec<Uuid>,
    }
    let mut answer = Answer::default();
    for batch in ids.chunks(BATCH) {
        let body = serde_json::json!({ "ids": batch });
        match api.send_json::<Body>(reqwest::Method::POST, "/api/proposals/adopt", Some(body)).await {
            Ok(got) => {
                answer.done.extend(got.adopted.into_iter().map(|a| a.id));
                answer.stale.extend(got.stale);
                answer.refused.extend(got.refused);
                answer.missing.extend(got.missing);
            }
            // The batches before stay done; the rest stay as they are.
            Err(e) => {
                answer.failed = Some(e.message);
                break;
            }
        }
    }
    answer
}

/// Rejects each of `ids` with `reason` (which the tool reads), a batch at a time. Empty:
/// "rejected".
pub async fn reject(api: &Api, ids: &[Uuid], reason: &str) -> Answer {
    #[derive(Deserialize)]
    struct Body {
        resolved: Vec<Uuid>,
        missing: Vec<Uuid>,
    }
    let mut answer = Answer::default();
    for batch in ids.chunks(BATCH) {
        let body = serde_json::json!({ "ids": batch, "resolution": reason.trim() });
        match api.send_json::<Body>(reqwest::Method::POST, "/api/proposals/resolve", Some(body)).await {
            Ok(got) => {
                answer.done.extend(got.resolved);
                answer.missing.extend(got.missing);
            }
            Err(e) => {
                answer.failed = Some(e.message);
                break;
            }
        }
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listed(value: Value) -> Listed {
        let mut base = json!({ "id": Uuid::nil(), "proposal": {}, "was": {} });
        base.as_object_mut().unwrap().extend(value.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn what_the_server_lists_is_read_with_missing_fields_as_none() {
        let item = listed(json!({ "kind": "lost_song", "name": "Gone", "artists": ["X"], "source_urls": [null, "https://a.example/1"], "extra": "ignored" }));
        assert_eq!((item.kind, item.subject(), item.artist_id, item.source_urls.len()), (Kind::LostSong, "Gone", None, 2));
    }

    #[test]
    fn an_artist_proposal_says_each_change() {
        let item = listed(json!({
            "kind": "artist",
            "artist_name": "Both",
            "proposal": { "agent": "t", "patch": { "name": "Both, Renamed", "disambiguation": "the band", "aliases_add": ["X", "Nobody"], "merge_from": Uuid::nil() } },
            "merge_from_name": "W",
            "also_named": [["X", "Someone Else"]],
        }));
        assert_eq!(
            item.describe(),
            [
                "rename it to “Both, Renamed”",
                "set its disambiguation to “the band”",
                "add the alias “X” (also the name of “Someone Else” in the library)",
                "add the alias “Nobody”",
                "merge “W” into it, keeping that name as an alias",
            ]
        );
        let unseen = listed(json!({ "kind": "artist", "proposal": { "patch": { "merge_from": Uuid::nil() } } }));
        assert_eq!(unseen.describe(), ["merge “an artist you can't see” into it, keeping that name as an alias"]);
    }

    #[test]
    fn an_account_proposal_says_where_it_goes_and_links_to_it_when_the_server_does() {
        let add = listed(json!({ "kind": "account", "platform": "soundcloud", "account": "5", "proposal": { "change": "add" } }));
        assert_eq!(add.describe(), ["is its own account: add it"]);
        assert_eq!(add.account_label(), Line { text: "soundcloud account 5".into(), url: None });
        let linked = listed(json!({ "kind": "account", "platform": "soundcloud", "account": "5", "account_url": "https://soundcloud.com/someone", "proposal": { "change": "add" } }));
        assert_eq!(linked.account_label(), Line { text: "soundcloud.com/someone".into(), url: Some("https://soundcloud.com/someone".into()) });

        let moved = listed(json!({ "kind": "account", "to_name": "Archive", "proposal": { "change": "move", "tracks": [1, 2], "to": {} } }));
        assert_eq!(moved.describe(), ["isn't its own: move it to “Archive”, with the 2 tracks that came from it"]);
        let grouped = listed(json!({ "kind": "account", "proposal": { "change": "group", "to": { "new_grouping": { "kind": "label", "name": "Some Archive" } } } }));
        assert_eq!(grouped.describe(), ["is nobody's in the library: put it in a new label grouping “Some Archive”"]);
        let removed = listed(json!({ "kind": "account", "proposal": { "change": "remove" } }));
        assert_eq!(removed.describe(), ["isn't its own: remove it"]);
        let unseen = listed(json!({ "kind": "account", "proposal": { "change": "move", "to": { "artist_id": Uuid::nil() } } }));
        assert_eq!(unseen.describe(), ["isn't its own: move it to somewhere you can't see"]);
    }

    #[test]
    fn a_lost_song_proposal_says_its_sources_and_facts_with_what_they_were() {
        let item = listed(json!({
            "kind": "lost_song",
            "name": "Gone",
            "proposal": {
                "sources": [
                    { "platform": "soundcloud", "data": { "song_id": 100 } },
                    { "platform": "netease", "secondary_source": true, "data": { "song_id": 7 } },
                    { "platform": "soundcloud", "secondary_source": false, "data": { "song_id": 8 } },
                ],
                "release_date": "2019-05",
                "duration_ms": 187000,
            },
            "was": { "release_date": null, "duration_ms": 150000 },
            "source_urls": ["https://soundcloud.com/a/song-100", null, null],
        }));
        let lines = item.lines();
        assert_eq!(lines[0], Line { text: "Add the source soundcloud.com/a/song-100".into(), url: Some("https://soundcloud.com/a/song-100".into()) });
        assert_eq!(lines[1].text, "Add the source netease {\"song_id\":7}, a copy someone else posted");
        assert_eq!(lines[2].text, "Add the source soundcloud {\"song_id\":8}, the maker's own");
        assert_eq!(lines[3..].iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["release date: none → 2019-05", "length: 2:30 → 3:07"]);
    }

    #[test]
    fn the_reason_the_evidence_and_who_proposed_it() {
        let item = listed(json!({
            "kind": "artist",
            "proposal": { "agent": "research/claude", "reason": "its old account", "evidence": [{ "label": "page", "url": "https://x.example", "quote": "formerly Y" }, { "label": "note" }] },
        }));
        assert_eq!((item.agent(), item.reason()), ("research/claude", "its old account"));
        assert_eq!(
            item.evidence(),
            [
                Evidence { label: "page".into(), url: Some("https://x.example".into()), quote: Some("formerly Y".into()) },
                Evidence { label: "note".into(), url: None, quote: None },
            ]
        );
    }

    #[test]
    fn a_filter_matches_the_name_the_title_the_account_or_the_agent() {
        let artist = listed(json!({ "kind": "artist", "artist_name": "Kynlary", "proposal": { "agent": "research.aliases/claude" } }));
        let lost = listed(json!({ "kind": "lost_song", "name": "Gone Song", "artists": ["Mira Vale"], "proposal": { "agent": "hunt" } }));
        let account = listed(json!({ "kind": "account", "artist_name": "Someone", "platform": "soundcloud", "account": "573", "proposal": { "agent": "accounts" } }));
        let find = |filter: &str| [&artist, &lost, &account].map(|p| p.matches(&words(filter)));
        assert_eq!(find(""), [true, true, true]);
        assert_eq!(find("KYN"), [true, false, false]);
        assert_eq!(find("gone vale"), [false, true, false]);
        assert_eq!(find("573"), [false, false, true]);
        assert_eq!(find("claude"), [true, false, false]);
        assert_eq!(find("soundcloud nobody"), [false, false, false]);
    }

    #[test]
    fn an_answer_says_what_happened_and_what_is_left() {
        let (a, b, c, d) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3), Uuid::from_u128(4));
        let answer = Answer {
            done: vec![a],
            stale: vec![b],
            refused: vec![Refused { id: c, code: "invalid".into(), message: "The artist has it already.".into() }],
            missing: vec![d],
            failed: None,
        };
        assert_eq!(answer.gone(), HashSet::from([a, d]), "stale and refused stay");
        assert_eq!(
            answer.notice("Adopted"),
            "Adopted 1. 1 changed since they were proposed (still here). 1 refused (still here): The artist has it already. 1 weren't open anymore."
        );
        assert_eq!(Answer { done: vec![a, b], ..Default::default() }.notice("Rejected"), "Rejected 2.");
    }

    #[test]
    fn account_proposals_describe_new_artist_targets() {
        let moved = listed(json!({
            "kind": "account",
            "artist_id": Uuid::from_u128(1),
            "artist_name": "Wrong Artist",
            "proposal": { "change": "move", "to": { "new_artist": { "name": "Right Artist", "disambiguation": "US" } } },
        }));
        assert_eq!(moved.describe(), ["isn't its own: move it to a new artist “Right Artist” (US)"]);

        let unheld = listed(json!({
            "kind": "account",
            "proposal": { "change": "add", "to": { "new_artist": { "name": "New Artist" } } },
        }));
        assert_eq!(unheld.describe(), ["is nobody's in the library: make a new artist “New Artist” for it"]);
    }
}
