//! What's typed in a search or filter: plain words (matched anywhere, as before) and
//! `key:value` parts, the same everywhere: `artist:qlvarn`, `album:…`, `title:…`,
//! `year:2019`, `genre:…`, `status:demo`, `format:flac`, `flag:cover`, `kind:ep`,
//! `disc:2`, `track:5` (its number), `group:` (a collective, era, project it's in),
//! `source:youtube` (where it came from: a platform it has a source on), `og:` (original
//! files: `og:` or `og:yes`; `og:no` the rest; other words look in the original filename),
//! `bitrate:<192` (kbps: `<`, `<=`, `>`, `>=`, `=`, or a number alone for about that),
//! `rate:44.1k` (the sample rate, compared the same way), `format:lossy` / `lossless`. A value
//! runs until the next key, so `artist:lil quill year:2017` needs no quotes; `"…"` quotes
//! one with a key in it (`title:"one no:two"`). The syntax is the commandline's
//! (`crate::commandline::schema`, declared as `SEARCH`), where a search's keys all go
//! together: no `|` needed. A key can be
//! shortened to any start of it (`art:`, `yr` isn't one: the aliases are listed below),
//! and a word with a colon that isn't a key is a plain word.
//!
//! What a key does depends on where it's typed: a track list filters by it, the palette
//! searches only artists for `artist:`, the track editor sets it (see `edit::editor`).

use std::collections::HashSet;

use uuid::Uuid;

use super::index::TrackSort;
use super::model::PlaylistRule;
use super::Track;
use super::Catalog;
use crate::commandline::schema::{self, Kind, Minus, Next, Schema, Spec};

/// A key, as understood.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Artist,
    /// Credited as featured (the track editor; elsewhere the same as `artist`).
    Featured,
    Album,
    Title,
    Year,
    Genre,
    Status,
    Format,
    Flag,
    /// An album's kind (album, ep, single…).
    Kind,
    Disc,
    /// Track numbers (the track editor: this number, or `N+` in order from it).
    Number,
    /// A grouping it's in (a collective, era, project…), by name.
    Group,
    /// A platform it has a source on (youtube, soundcloud…).
    Source,
    /// Its file is an original file (an og file): yes, no, or words in its name. Alone
    /// (`og:`) it means yes.
    Og,
    /// Its file's bitrate in kbps, compared (`<192`, `>=320`, `128`: about that).
    Bitrate,
    /// Its file's sample rate (`44.1k`, `48000`, `>48k`).
    SampleRate,
    /// Starred / liked tracks (`starred:`, `starred:yes`, `starred:no`, `-starred`).
    Starred,
    /// User rating in stars (`>=4`, `4.5`, `5`, `none`).
    Rating,
    /// User play count (`0`, `>10`, `>=5`).
    Plays,
    /// Track membership in a playlist (by name or pinned ID).
    Playlist,
    /// Sort override (`sort:year desc`, `sort:random`, `sort:plays`…).
    Sort,
}

/// Every key: its own name, its other names, and what it finds. A typed key is any start of
/// one of its names (at least two letters), the first match winning; each goes with every
/// other (`og:yes title:x`, no `|` needed). `key=value` matches exactly; `-key:value` and
/// `-key=value` exclude matches.
pub static KEYS: [Spec; 22] = [
    key("artist", &["artists", "by"], "by an artist"),
    key("featuring", &["feat", "ft"], "with an artist featured"),
    key("album", &["on"], "on an album"),
    key("title", &["name"], "its title"),
    key("year", &["released", "date"], "from a year"),
    key("genre", &["genres"], "a genre"),
    key("status", &[], "released, demo…"),
    key("format", &["codec"], "flac, mp3, lossless…"),
    key("flag", &["missing", "issue"], "a review flag on it"),
    key("kind", &["type"], "album, ep, single…"),
    key("disc", &["disk", "cd"], "its disc"),
    key("track", &["number", "numbers", "no", "renumber"], "its track number"),
    key("group", &["grouping", "collective"], "in a grouping"),
    key("source", &["sources", "platform", "from"], "a platform it has a source on"),
    Spec::new("og", Kind::Maybe(&Kind::Text), "original files (og:no or -og the rest; words: in their names)")
        .aliases(&["original"])
        .minus(Minus::OffOrClear)
        .with_minus()
        .prefix()
        .next(Next::Args(&KEYS)),
    key("bitrate", &["kbps"], "its bitrate in kbps: <192, >=320, 128 (=192 exact)"),
    key("rate", &["samplerate", "hz"], "its sample rate: 44.1k, >48k"),
    Spec::new("starred", Kind::Maybe(&Kind::Text), "starred / liked tracks (starred:no or -starred the rest)")
        .aliases(&["liked", "star"])
        .minus(Minus::OffOrClear)
        .with_minus()
        .prefix()
        .next(Next::Args(&KEYS)),
    key("rating", &["stars", "rated"], "your rating in stars: >=4, 4.5, 5, none"),
    key("plays", &["played", "playcount"], "your play count: 0, >10, >=5"),
    key("playlist", &["pl", "in"], "in a playlist"),
    key("sort", &["order"], "sort order: added, title, artist, year, plays, rating, starred, random (add asc/desc)"),
];

const fn key(name: &'static str, aliases: &'static [&'static str], help: &'static str) -> Spec {
    Spec::new(name, Kind::Text, help).aliases(aliases).minus(Minus::Off).with_minus().prefix().next(Next::Args(&KEYS))
}

/// A search's line: its keys.
pub static SEARCH: Schema = Schema { commands: &KEYS, also: &[] };

impl Key {
    /// The key a typed name means, if any. Exact names first ("no" is `number`, not the
    /// start of something), then starts of names (two letters at least).
    pub fn parse(name: &str) -> Option<Key> {
        SEARCH.command(name).and_then(|s| Key::of(s.key))
    }

    /// The key a spec's own name is.
    pub fn of(name: &str) -> Option<Key> {
        Some(match name {
            "artist" => Key::Artist,
            "featuring" => Key::Featured,
            "album" => Key::Album,
            "title" => Key::Title,
            "year" => Key::Year,
            "genre" => Key::Genre,
            "status" => Key::Status,
            "format" => Key::Format,
            "flag" => Key::Flag,
            "kind" => Key::Kind,
            "disc" => Key::Disc,
            "track" => Key::Number,
            "group" => Key::Group,
            "source" => Key::Source,
            "og" => Key::Og,
            "bitrate" => Key::Bitrate,
            "rate" => Key::SampleRate,
            "starred" => Key::Starred,
            "rating" => Key::Rating,
            "plays" => Key::Plays,
            "playlist" => Key::Playlist,
            "sort" => Key::Sort,
            _ => return None,
        })
    }

    /// Its own name.
    pub fn name(self) -> &'static str {
        KEYS.iter().map(|s| s.key).find(|k| Key::of(k) == Some(self)).unwrap_or("")
    }
}

/// One `key:value` (or `key=value`, `-key:value`, `-key=value`) part of a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    pub key: Key,
    pub value: String,
    /// `key=value`: exact match instead of substring / loose.
    pub exact: bool,
    /// `-key:value` / `-key=value`: exclude matches.
    pub minus: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Query {
    /// Plain words, lowercase.
    pub words: Vec<String>,
    /// `key:value` / `key=value` parts, values as typed (trimmed).
    pub fields: Vec<Term>,
}

/// Whether `text` (and optionally `extra`) contains every word in `words` as
/// non-overlapping occurrences, so `"artist artis"` won't match `"artist - song"` twice on
/// the same word, while `"arti artis"` still matches `"artist - arti"`.
pub fn contains_words(text: &str, extra: &str, words: &[String]) -> bool {
    match words {
        [] => return true,
        [w] => return text.contains(w.as_str()) || (!extra.is_empty() && extra.contains(w.as_str())),
        _ => {}
    }
    if !words.iter().all(|w| text.contains(w.as_str()) || (!extra.is_empty() && extra.contains(w.as_str()))) {
        return false;
    }
    let collect = |s: &str, w: &str, offset: usize, out: &mut Vec<(usize, usize)>| {
        if w.is_empty() {
            return;
        }
        let mut from = 0;
        while let Some(rel) = s[from..].find(w) {
            let start = from + rel;
            out.push((offset + start, offset + start + w.len()));
            from = start + s[start..].chars().next().map_or(1, char::len_utf8);
        }
    };
    let extra_offset = text.len() + 1;
    let mut lists: Vec<Vec<(usize, usize)>> = Vec::with_capacity(words.len());
    for w in words {
        if w.is_empty() {
            continue;
        }
        let mut spans = Vec::new();
        collect(text, w, 0, &mut spans);
        if !extra.is_empty() {
            collect(extra, w, extra_offset, &mut spans);
        }
        if spans.is_empty() {
            return false;
        }
        lists.push(spans);
    }
    // Most constrained word first (fewest matches, then longest span) to prune fast.
    lists.sort_by_key(|spans| (spans.len(), std::cmp::Reverse(spans[0].1 - spans[0].0)));
    fn assign(idx: usize, lists: &[Vec<(usize, usize)>], chosen: &mut Vec<(usize, usize)>, budget: &mut usize) -> bool {
        if idx == lists.len() {
            return true;
        }
        for &(s, e) in &lists[idx] {
            if chosen.iter().any(|&(cs, ce)| s < ce && cs < e) {
                continue;
            }
            if *budget == 0 {
                return true;
            }
            *budget -= 1;
            chosen.push((s, e));
            if assign(idx + 1, lists, chosen, budget) {
                return true;
            }
            chosen.pop();
        }
        false
    }
    let mut chosen = Vec::with_capacity(lists.len());
    let mut budget = 256;
    assign(0, &lists, &mut chosen, &mut budget)
}

impl Query {
    /// The commandline's syntax (`crate::commandline::schema`, `SEARCH`): a value runs until
    /// the next key, `"…"` quotes one. Every key typed counts, in the order typed.
    pub fn parse(text: &str) -> Query {
        let line = schema::parse(&SEARCH, text);
        let mut fields = Vec::new();
        fn add(n: &schema::Node, fields: &mut Vec<Term>) {
            if let Some(k) = Key::of(n.spec.key).filter(|_| n.field.is_none()) {
                fields.push(Term { key: k, value: n.value.clone(), exact: n.equals, minus: n.minus });
            }
            n.args.iter().for_each(|a| add(a, fields));
        }
        line.commands.iter().for_each(|c| add(c, &mut fields));
        Query { words: line.words.iter().map(|w| w.to_lowercase()).collect(), fields }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.fields.iter().all(|t| t.value.is_empty())
    }

    /// The value of the first positive `key:` / `key=` part, if there's one.
    pub fn get(&self, key: Key) -> Option<&str> {
        self.fields.iter().find(|t| t.key == key && !t.minus).map(|t| t.value.as_str())
    }

    /// The sort override (`sort:year desc`, `sort:random`, …), if typed.
    pub fn sort_override(&self) -> Option<(TrackSort, bool)> {
        self.fields.iter().rev().find(|t| t.key == Key::Sort && !t.minus && !t.value.is_empty()).and_then(|t| parse_sort(&t.value))
    }

    /// Whether the track (its place in the catalog) matches: every word somewhere in its
    /// text (title, artists, album) or `extra` (a file's path, say), and every part.
    pub fn matches_track(&self, catalog: &Catalog, i: u32, extra: &str) -> bool {
        self.matches_track_pinned(catalog, i, extra, None)
    }

    /// Like `matches_track`, honoring `pins` (entity IDs chosen from a dropdown, so
    /// `artist=Ann` matches only the pinned Ann even when two artists share the name).
    pub fn matches_track_pinned(&self, catalog: &Catalog, i: u32, extra: &str, pins: Option<&schema::Pins>) -> bool {
        let mut cache = EvalCache::default();
        self.matches_track_cached(catalog, i, extra, pins, &mut cache)
    }

    pub(crate) fn matches_track_cached(&self, catalog: &Catalog, i: u32, extra: &str, pins: Option<&schema::Pins>, cache: &mut EvalCache) -> bool {
        let text = catalog.track_text(i);
        let extra = extra.to_lowercase();
        if !contains_words(text, &extra, &self.words) {
            return false;
        }
        let t = catalog.track_at(i);
        self.fields.iter().filter(|term| !term.value.is_empty() || matches!(term.key, Key::Og | Key::Starred)).all(|term| {
            if term.key == Key::Sort {
                return true;
            }
            match track_has(catalog, t, i, term.key, &term.value.to_lowercase(), term.exact, pins, cache) {
                Some(matched) => if term.minus { !matched } else { matched },
                // Cycle guard (e.g. `-playlist=A` inside playlist A): never matches.
                None => false,
            }
        })
    }

    /// Whether track `i` (with optional `extra` text such as its import path) matches
    /// when also considering `related` tracks (such as merge targets in Review).
    ///
    /// Plain words and positive terms match if `i` or any track in `related` matches.
    /// Negated terms (`-key:…`, `og:no`, `starred:no`, `rating:none`) must match `i` and
    /// every track in `related`, so e.g. `og:no` excludes pairs where a merge target is an
    /// original file. When `related` is empty, behaves identically to `matches_track`.
    pub fn matches_track_with_related(&self, catalog: &Catalog, i: u32, extra: &str, related: &[u32]) -> bool {
        if related.is_empty() {
            return self.matches_track(catalog, i, extra);
        }
        let mut cache = EvalCache::default();
        if !self.words.is_empty() {
            let extra = extra.to_lowercase();
            let hit = contains_words(catalog.track_text(i), &extra, &self.words)
                || related.iter().any(|&r| contains_words(catalog.track_text(r), "", &self.words));
            if !hit {
                return false;
            }
        }
        self.fields.iter().filter(|term| !term.value.is_empty() || matches!(term.key, Key::Og | Key::Starred)).all(|term| {
            if term.key == Key::Sort {
                return true;
            }
            let value = term.value.to_lowercase();
            let eval = |idx: u32, cache: &mut EvalCache| match track_has(catalog, catalog.track_at(idx), idx, term.key, &value, term.exact, None, cache) {
                Some(matched) => if term.minus { !matched } else { matched },
                None => false,
            };
            if term_is_negative(term, &value) {
                eval(i, &mut cache) && related.iter().all(|&r| eval(r, &mut cache))
            } else {
                eval(i, &mut cache) || related.iter().any(|&r| eval(r, &mut cache))
            }
        })
    }
}

/// Whether a query term expresses an absence/exclusion (`-key:…`, `og:no`, `starred:no`,
/// `rating:none`), where group matching requires every track in the group to satisfy it.
fn term_is_negative(term: &Term, value_lower: &str) -> bool {
    let negated_value = match term.key {
        Key::Og | Key::Starred => matches!(value_lower, "no" | "n" | "false" | "0"),
        Key::Rating => matches!(value_lower, "none" | "unrated" | "0"),
        _ => false,
    };
    term.minus ^ negated_value
}

/// Parses a sort expression like `"year desc"`, `"title asc"`, `"random"`, `"starred"`.
/// Returns `(sort, descending)` where `descending` flips `TrackSort`'s natural direction
/// (note: `Added`, `Year`, `Length`, `Plays`, `Starred`, `Rating` already default to
/// newest/highest first when `descending == false`, while `Title`/`Artist`/`Album` default
/// to A→Z; explicit `asc` / `desc` sets the intuitive direction for each).
pub fn parse_sort(value: &str) -> Option<(TrackSort, bool)> {
    let mut parts = value.split_whitespace();
    let kind = parts.next()?.to_lowercase();
    let dir = parts.next().map(str::to_lowercase);
    if parts.next().is_some() {
        return None;
    }
    let (sort, high_first) = match kind.as_str() {
        "natural" | "manual" | "playlist" | "#" => (TrackSort::Natural, false),
        "added" | "new" | "newest" => (TrackSort::Added, true),
        "title" | "name" => (TrackSort::Title, false),
        "artist" | "artists" => (TrackSort::Artist, false),
        "album" => (TrackSort::Album, false),
        "year" | "released" | "date" => (TrackSort::Year, true),
        "length" | "duration" => (TrackSort::Length, true),
        "plays" | "played" => (TrackSort::Plays, true),
        "og" | "original" => (TrackSort::Og, true),
        "starred" | "liked" => (TrackSort::Starred, true),
        "rating" | "rated" | "stars" => (TrackSort::Rating, true),
        "random" | "rand" | "shuffle" => (TrackSort::Random, false),
        _ => return None,
    };
    let reverse = match dir.as_deref() {
        None => false,
        Some("asc" | "up") => high_first,
        Some("desc" | "down" | "rev" | "reverse") => !high_first,
        Some(_) => return None,
    };
    Some((sort, reverse))
}

/// Reusable evaluation context for a batch of tracks: memoizes evaluated playlist
/// membership sets (`None` while on the active call stack to break cycles) so
/// `playlist:` terms and smart playlists don't re-parse rules or rescan the catalog
/// per track.
#[derive(Default)]
pub(crate) struct EvalCache {
    playlists: std::collections::HashMap<Uuid, Option<HashSet<u32>>>,
}

impl EvalCache {
    pub(crate) fn mark_visiting(&mut self, id: Uuid) {
        self.playlists.insert(id, None);
    }

    /// Whether track `i` belongs to catalog playlist `p`, computing and memoizing its
    /// membership set on first access. Returns `None` on a cycle so negated self-references
    /// don't flip to `true`.
    fn playlist_contains(&mut self, catalog: &Catalog, p: &super::model::Playlist, i: u32) -> Option<bool> {
        if let Some(entry) = self.playlists.get(&p.id) {
            return entry.as_ref().map(|set| set.contains(&i));
        }
        if p.rules.is_empty() {
            let set: HashSet<u32> = p.track_ids.iter().filter_map(|&id| catalog.track_index(id)).collect();
            let hit = set.contains(&i);
            self.playlists.insert(p.id, Some(set));
            return Some(hit);
        }
        self.playlists.insert(p.id, None);
        let compiled = CompiledPlaylist::new(&p.track_ids, &p.rules);
        let mut set = HashSet::new();
        for &id in &p.track_ids {
            if let Some(idx) = catalog.track_index(id)
                && compiled.matches(catalog, idx, self)
            {
                set.insert(idx);
            }
        }
        if compiled.has_includes() {
            for idx in 0..catalog.track_count() as u32 {
                if !set.contains(&idx) && compiled.matches(catalog, idx, self) {
                    set.insert(idx);
                }
            }
        }
        let hit = set.contains(&i);
        self.playlists.insert(p.id, Some(set));
        Some(hit)
    }
}

/// Pre-compiled smart/hybrid playlist rules so `Query::parse` and `to_pins` run once per
/// playlist evaluation instead of once per track.
pub(crate) struct CompiledPlaylist {
    manual: HashSet<Uuid>,
    includes: Vec<(Query, schema::Pins)>,
    excludes: Vec<(Query, schema::Pins)>,
}

impl CompiledPlaylist {
    pub(crate) fn new(manual_ids: &[Uuid], rules: &[PlaylistRule]) -> Self {
        let mut includes = Vec::new();
        let mut excludes = Vec::new();
        for r in rules {
            if r.query.trim().is_empty() {
                continue;
            }
            let pair = (Query::parse(&r.query), r.to_pins());
            if r.exclude {
                excludes.push(pair);
            } else {
                includes.push(pair);
            }
        }
        Self { manual: manual_ids.iter().copied().collect(), includes, excludes }
    }

    pub(crate) fn has_includes(&self) -> bool {
        !self.includes.is_empty()
    }

    pub(crate) fn matches(&self, catalog: &Catalog, i: u32, cache: &mut EvalCache) -> bool {
        let track_id = catalog.track_at(i).id();
        let in_includes = self.manual.contains(&track_id)
            || self.includes.iter().any(|(q, pins)| q.matches_track_cached(catalog, i, "", Some(pins), cache));
        in_includes && !self.excludes.iter().any(|(q, pins)| q.matches_track_cached(catalog, i, "", Some(pins), cache))
    }
}

/// Whether the track has `value` (lowercase) for `key`. Returns `None` only when a
/// cyclic `playlist:` reference is hit.
#[allow(clippy::too_many_arguments)]
fn track_has(catalog: &Catalog, t: Track, i: u32, key: Key, value: &str, exact: bool, pins: Option<&schema::Pins>, cache: &mut EvalCache) -> Option<bool> {
    let has = |text: &str| {
        let lower = text.to_lowercase();
        if exact { lower == value } else { lower.contains(value) }
    };
    let pin = |tag: &'static str| if exact { pins.and_then(|p| p.get_tag(tag, value)) } else { None };
    Some(match key {
        Key::Artist | Key::Featured => {
            if let Some(id) = pin("artist") {
                return Some(t.credits().iter().any(|c| c.0 == id));
            }
            has(t.artist_display())
                || t.credits().iter().any(|c| c.2.is_some_and(has) || catalog.artist(c.0).is_some_and(|a| has(&a.name) || a.aliases.iter().any(|x| has(x))))
        }
        Key::Album => {
            if let Some(id) = pin("album") {
                return Some(t.albums().iter().any(|m| m.0 == id));
            }
            t.albums().iter().any(|m| catalog.album(m.0).is_some_and(|a| has(a.title())))
        }
        Key::Title => has(t.title()),
        Key::Year => {
            t.release_date().is_some_and(|d| if exact { d == value } else { d.starts_with(value) })
                || t.year().is_some_and(|y| y.to_string() == value)
        }
        Key::Genre => t.genres().any(has),
        Key::Status => {
            if exact {
                t.status().eq_ignore_ascii_case(value)
            } else {
                t.status().to_lowercase().starts_with(value)
            }
        }
        Key::Format => t.codec().is_some_and(|codec| format_matches(codec, value, exact)),
        // A flag's kind ("missing_cover"): typed with spaces or underscores alike.
        Key::Flag => {
            let value = value.replace(' ', "_");
            catalog.issues.get(&t.id()).is_some_and(|flags| flags.iter().any(|(_, kind)| if exact { kind == &value } else { kind.contains(&value) }))
        }
        Key::Kind => t.albums().iter().any(|m| catalog.album(m.0).is_some_and(|a| if exact { a.kind() == value } else { a.kind().starts_with(value) })),
        Key::Disc => value.parse::<i16>().is_ok_and(|d| t.albums().iter().any(|m| m.1 == Some(d))),
        Key::Number => value.parse::<i16>().is_ok_and(|n| t.albums().iter().any(|m| m.2 == Some(n))),
        // Its own groupings, or its albums'.
        Key::Group => {
            if let Some(id) = pin("group") {
                return Some(t.groupings().contains(&id) || t.albums().iter().any(|m| catalog.album(m.0).is_some_and(|a| a.groupings().contains(&id))));
            }
            let named = |id: &uuid::Uuid| catalog.grouping(*id).is_some_and(|g| has(&g.name));
            t.groupings().iter().any(named) || t.albums().iter().any(|m| catalog.album(m.0).is_some_and(|a| a.groupings().iter().any(named)))
        }
        Key::Source => t.platforms().any(|p| if exact { p == value } else { p.starts_with(value) }),
        Key::Og => og_matches(t.original_filename(), value, exact),
        Key::Bitrate => t.bitrate().is_some_and(|b| compare(b as f64, value, 1.0, false, !exact)),
        Key::SampleRate => t.sample_rate().is_some_and(|r| compare(r as f64, value, 1000.0, true, false)),
        Key::Starred => {
            let is_starred = catalog.annotations.get(&t.id()).is_some_and(|a| a.starred_at.is_some());
            match value {
                "" | "yes" | "y" | "true" | "1" => is_starred,
                "no" | "n" | "false" | "0" => !is_starred,
                _ => false,
            }
        }
        Key::Rating => {
            let rating = catalog.annotations.get(&t.id()).map(|a| a.rating).unwrap_or(0);
            match value {
                "none" | "unrated" | "0" => rating == 0,
                _ => rating > 0 && compare(rating as f64 / 2.0, value, 1.0, false, false),
            }
        }
        Key::Plays => {
            let plays = catalog.annotations.get(&t.id()).map(|a| a.play_count).unwrap_or(0);
            compare(plays as f64, value, 1000.0, false, false)
        }
        Key::Playlist => {
            if let Some(id) = pin("playlist") {
                return match catalog.playlists.iter().find(|p| p.id == id) {
                    Some(p) => cache.playlist_contains(catalog, p, i),
                    None => Some(false),
                };
            }
            let mut saw_cycle = false;
            for p in &catalog.playlists {
                if !has(&p.name) {
                    continue;
                }
                match cache.playlist_contains(catalog, p, i) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => saw_cycle = true,
                }
            }
            return if saw_cycle { None } else { Some(false) };
        }
        Key::Sort => true,
    })
}

/// Whether a number matches a comparison typed for it: `<N`, `<=N`, `>N`, `>=N`, or `N`
/// alone (about N if `loose`: within 3%, so `bitrate:192` finds a VBR file's 193; else
/// exactly, e.g. `bitrate=192`). `N` may end in `k` (multiplied by `k_scale`, so
/// `bitrate:192k` stays 192 kbps while `plays:>1k` is > 1000 and `rate:44.1k` is 44100 Hz).
/// When `implied_thousand` is true, numbers under 1000 also scale by `k_scale` (`rate:44.1`).
fn compare(have: f64, value: &str, k_scale: f64, implied_thousand: bool, loose: bool) -> bool {
    let value = value.replace(' ', "");
    let (op, number) = ["<=", ">=", "<", ">"].iter().find_map(|op| value.strip_prefix(op).map(|n| (*op, n))).unwrap_or(("", value.as_str()));
    let (digits, k) = match number.strip_suffix(['k', 'K']) {
        Some(digits) => (digits, true),
        None => (number, false),
    };
    let Ok(mut want) = digits.parse::<f64>() else { return false };
    if k || (implied_thousand && want < 1000.0) {
        want *= k_scale;
    }
    match op {
        "<" => have < want,
        "<=" => have <= want,
        ">" => have > want,
        ">=" => have >= want,
        _ if loose => (have - want).abs() <= want * 0.03,
        _ => have == want,
    }
}

/// Whether a codec matches `format:value` (lowercase): in its name, and WAV files, which
/// are PCM ("pcm_s16le"…), for `wav`.
fn format_matches(codec: &str, value: &str, exact: bool) -> bool {
    let codec = codec.to_lowercase();
    let lossless = ["flac", "alac", "pcm", "wavpack", "ape", "tta", "mlp", "truehd"].iter().any(|l| codec.starts_with(l));
    match value {
        "lossless" => lossless,
        "lossy" => !lossless,
        _ if exact => codec == value || (matches!(value, "wav" | "wave" | "pcm") && codec.starts_with("pcm")),
        _ => codec.contains(value) || (matches!(value, "wav" | "wave" | "pcm") && codec.starts_with("pcm")),
    }
}

/// Whether an original filename (None: not an og file) matches `og:value` (lowercase):
/// empty or yes-like is "an og file", no-like "not one", anything else is looked for in
/// the name.
pub fn og_matches(original: Option<&str>, value: &str, exact: bool) -> bool {
    match value {
        "" | "yes" | "y" | "true" | "1" => original.is_some(),
        "no" | "n" | "false" | "0" => original.is_none(),
        _ => original.is_some_and(|name| {
            let lower = name.to_lowercase();
            if exact { lower == value } else { lower.contains(value) }
        }),
    }
}

/// Lowercase letters and digits only: "Status: demo" and "statusdemo" alike.
pub fn squashed(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Whether `typed` is in `text` letter by letter, in order (both squashed): "stdemo"
/// finds "Status: demo".
pub fn loosely_in(typed: &str, text: &str) -> bool {
    let mut text = squashed(text).chars().collect::<Vec<_>>().into_iter();
    squashed(typed).chars().all(|c| text.any(|t| t == c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(key: Key, value: &str) -> Term {
        Term { key, value: value.into(), exact: false, minus: false }
    }

    #[test]
    fn keys_values_and_words() {
        let q = Query::parse("dark artist:lil quill year:2017 remix");
        assert_eq!(q.words, ["dark"]);
        assert_eq!(q.fields, [term(Key::Artist, "lil quill"), term(Key::Year, "2017 remix")]);
        // Shortened keys, other names, and a colon that isn't a key.
        assert_eq!(Query::parse("art:x").fields, [term(Key::Artist, "x")]);
        assert_eq!(Query::parse("released:2019").fields, [term(Key::Year, "2019")]);
        assert_eq!(Query::parse("feat:bo").fields, [term(Key::Featured, "bo")]);
        assert_eq!(Query::parse("no:5").fields, [term(Key::Number, "5")]);
        assert_eq!(Query::parse("group:tide crew").fields, [term(Key::Group, "tide crew")]);
        assert_eq!(Query::parse("source:youtube").fields, [term(Key::Source, "youtube")]);
        assert_eq!(Query::parse("og: artist:kai").fields, [term(Key::Og, ""), term(Key::Artist, "kai")]);
        assert_eq!(Query::parse("original:no").fields, [term(Key::Og, "no")]);
        assert_eq!(Query::parse("track:5").fields, [term(Key::Number, "5")], "track: is its number, everywhere");
        let q = Query::parse("re:zero");
        assert_eq!((q.words.len(), q.fields.len()), (0, 1), "re: is the start of released");
        let q = Query::parse("x:y 12:30");
        assert_eq!(q.words, ["x:y", "12:30"]);
        assert!(q.fields.is_empty());
        assert!(Query::parse("  ").is_empty());
        assert_eq!(Query::parse("status:").get(Key::Status), Some(""));
        // Quotes, `=` (exact), and `-` (negation, exact or loose).
        assert_eq!(Query::parse("title:\"one no:two\" og:").fields, [term(Key::Title, "one no:two"), term(Key::Og, "")]);
        assert_eq!(
            Query::parse("artist=Jo -genre:rap -artist=\"Jo Jo\"").fields,
            [
                Term { key: Key::Artist, value: "Jo".into(), exact: true, minus: false },
                Term { key: Key::Genre, value: "rap".into(), exact: false, minus: true },
                Term { key: Key::Artist, value: "Jo Jo".into(), exact: true, minus: true },
            ]
        );
        // Negated terms can start a query and be followed by more keys.
        assert_eq!(
            Query::parse("-genre:rap artist=Jo").fields,
            [
                Term { key: Key::Genre, value: "rap".into(), exact: false, minus: true },
                Term { key: Key::Artist, value: "Jo".into(), exact: true, minus: false },
            ]
        );
        assert_eq!(Query::parse("-artist:Jo").get(Key::Artist), None, "get skips negated terms");
        // A bar changes nothing.
        assert_eq!(Query::parse("og:yes | title:x").fields, Query::parse("og:yes title:x").fields);
    }

    #[test]
    fn repeated_words_require_as_many_occurrences() {
        let words = |s: &str| s.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        assert!(!contains_words("artist", "", &words("artist artist")));
        assert!(contains_words("artist artist", "", &words("artist artist")));
        assert!(contains_words("artist\0artist", "", &words("artist artist")));
        assert!(contains_words("artist", "artist.flac", &words("artist artist")));
        assert!(!contains_words("aaa", "", &words("aa aa")), "non-overlapping");
        assert!(contains_words("aaa", "", &words("aa a")));
        // Overlapping prefixes cannot share the same word, but backtracking finds valid pairings.
        assert!(!contains_words("artist - song", "", &words("artist artis")));
        assert!(contains_words("artist - arti", "", &words("arti artis")));
        assert!(!contains_words("artist - arti", "", &words("arti arti artis")));
        assert!(contains_words("soundcloud", "", &words("sound cloud")));
    }

    #[test]
    fn loose_matching_ignores_spaces_and_punctuation() {
        assert!(loosely_in("statusdemo", "Status: demo"));
        assert!(loosely_in("st demo", "Status: demo"));
        assert!(loosely_in("gnone", "Genres: none"));
        assert!(!loosely_in("demos", "Status: demo"));
    }

    #[test]
    fn og_is_yes_no_or_words_in_the_name() {
        let og = Some("glass_harbor_MASTER_v7.wav");
        assert!(og_matches(og, "", false) && og_matches(og, "yes", false) && !og_matches(og, "no", false));
        assert!(og_matches(None, "no", false) && !og_matches(None, "", false) && !og_matches(None, "master", false));
        assert!(og_matches(og, "master", false) && !og_matches(og, "demo", false));
        assert!(!og_matches(og, "master", true) && og_matches(og, "glass_harbor_master_v7.wav", true));
    }

    #[test]
    fn format_wav_finds_pcm() {
        let q = Query::parse("format:wav");
        let has = |codec: &str| format_matches(codec, &q.fields[0].value, false);
        assert!(has("pcm_s16le") && has("pcm_s24le") && !has("flac"));
        assert!(format_matches("flac", "fla", false) && !format_matches("flac", "fla", true) && format_matches("flac", "flac", true));
        assert!(format_matches("flac", "lossless", false) && format_matches("pcm_s24le", "lossless", false) && !format_matches("mp3", "lossless", false));
        assert!(format_matches("mp3", "lossy", false) && format_matches("aac", "lossy", false) && !format_matches("alac", "lossy", false));
    }

    #[test]
    fn bitrates_and_sample_rates_compare() {
        assert_eq!(Query::parse("bitrate:<192").fields, [term(Key::Bitrate, "<192")]);
        assert_eq!(Query::parse("bitrate=192").fields, [Term { key: Key::Bitrate, value: "192".into(), exact: true, minus: false }]);
        assert_eq!(Query::parse("rate:44.1k").fields, [term(Key::SampleRate, "44.1k")]);
        assert!(compare(128.0, "<192", 1.0, false, true) && !compare(256.0, "<192", 1.0, false, true));
        assert!(compare(193.0, "192", 1.0, false, true), "about: VBR");
        assert!(compare(192.0, "192k", 1.0, false, false), "bitrate:192k is 192 kbps");
        assert!(!compare(193.0, "192", 1.0, false, false), "exact: bitrate=192");
        assert!(!compare(160.0, "192", 1.0, false, true));
        assert!(compare(320.0, ">=320", 1.0, false, true) && compare(320.0, "320", 1.0, false, false));
        assert!(!compare(320.0, "=320", 1.0, false, true), ":= dropped in favor of bitrate=320");
        assert!(compare(44100.0, "44.1k", 1000.0, true, false) && compare(44100.0, "44.1", 1000.0, true, false) && compare(44100.0, "44100", 1000.0, true, false));
        assert!(compare(96000.0, ">48k", 1000.0, true, false) && !compare(48000.0, ">48k", 1000.0, true, false));
        assert!(!compare(128.0, "fast", 1.0, false, true));
    }

    #[test]
    fn sort_expressions_parse_direction_and_kind() {
        assert_eq!(parse_sort("year"), Some((TrackSort::Year, false)));
        assert_eq!(parse_sort("year asc"), Some((TrackSort::Year, true)));
        assert_eq!(parse_sort("year desc"), Some((TrackSort::Year, false)));
        assert_eq!(parse_sort("title"), Some((TrackSort::Title, false)));
        assert_eq!(parse_sort("title desc"), Some((TrackSort::Title, true)));
        assert_eq!(parse_sort("random"), Some((TrackSort::Random, false)));
        assert_eq!(parse_sort("starred"), Some((TrackSort::Starred, false)));
        assert_eq!(parse_sort("rating"), Some((TrackSort::Rating, false)));
        assert_eq!(parse_sort("bogus"), None);
        assert_eq!(Query::parse("artist=Jo sort:random").sort_override(), Some((TrackSort::Random, false)));
        assert_eq!(Query::parse("starred: -plays:0").fields.len(), 2);
        // Valueless negated keys work after other keys too.
        let q = Query::parse("artist:Ann -starred -og");
        assert_eq!(
            q.fields,
            [
                term(Key::Artist, "Ann"),
                Term { key: Key::Starred, value: String::new(), exact: false, minus: true },
                Term { key: Key::Og, value: String::new(), exact: false, minus: true },
            ]
        );
        // Quotes inside quoted values round-trip via `\"`.
        let quoted = SEARCH.quoted(r#"Say "Hi""#);
        assert_eq!(quoted, r#""Say \"Hi\"""#);
        let parsed = Query::parse(&format!("title={quoted}"));
        assert_eq!(parsed.fields, [Term { key: Key::Title, value: r#"Say "Hi""#.into(), exact: true, minus: false }]);
    }

    #[test]
    fn playlist_rules_support_include_exclude_hybrid_and_cycles() {
        let mut cat = crate::catalog::fixture::sample();
        let t0 = cat.track_at(0).id();
        let t1 = cat.track_at(1).id();
        // Pure smart playlist: Include artist=Ann, Exclude title of t0.
        let t0_title = cat.track_at(0).title().to_string();
        let rules = vec![
            PlaylistRule { query: "artist:Ann".into(), exclude: false, pins: Default::default() },
            PlaylistRule { query: format!("title={t0_title}"), exclude: true, pins: Default::default() },
        ];
        let matched = cat.eval_playlist(None, &[], &rules);
        assert!(!matched.contains(&0), "excluded by Exclude rule");
        // Hybrid: manual t1 + Include rule.
        let hybrid = cat.eval_playlist(None, &[t1], &[PlaylistRule { query: format!("title={t0_title}"), exclude: false, pins: Default::default() }]);
        assert_eq!(hybrid, [1, 0], "manual entries first, then rule matches");
        // Cycle guard: playlist A references B, B references A.
        let pa = Uuid::new_v4();
        let pb = Uuid::new_v4();
        cat.playlists.push(crate::catalog::model::Playlist {
            id: pa,
            name: "A".into(),
            description: String::new(),
            public: false,
            owner: "u".into(),
            mine: true,
            entries: 0,
            duration_ms: 0,
            updated_at: None,
            track_ids: vec![],
            rules: vec![PlaylistRule { query: "playlist=B".into(), exclude: false, pins: Default::default() }],
            sort: None,
        });
        cat.playlists.push(crate::catalog::model::Playlist {
            id: pb,
            name: "B".into(),
            description: String::new(),
            public: false,
            owner: "u".into(),
            mine: true,
            entries: 0,
            duration_ms: 0,
            updated_at: None,
            track_ids: vec![t0],
            rules: vec![PlaylistRule { query: "playlist=A".into(), exclude: false, pins: Default::default() }],
            sort: None,
        });
        // Evaluating A finds t0 via B without looping forever.
        let a_rules = cat.playlists.iter().find(|p| p.id == pa).unwrap().rules.clone();
        let found = cat.eval_playlist(Some(pa), &[], &a_rules);
        assert_eq!(found, [0]);
    }

    #[test]
    fn related_tracks_match_positive_terms_and_require_all_for_negations() {
        let cat = crate::catalog::fixture::sample();
        // Track 0: "Second", Ann, og ("second_master.wav"), not starred.
        // Track 1: "First", Ann feat. Bo, not og, starred, rated 4.
        // Track 2: "The Third ÄÖ", Bo (prod Cy), not og, not starred, unrated.

        // Positive terms match if either the track or a related target matches.
        assert!(!Query::parse("og:yes").matches_track_with_related(&cat, 1, "", &[]));
        assert!(Query::parse("og:yes").matches_track_with_related(&cat, 1, "", &[0]));
        assert!(Query::parse("og:master").matches_track_with_related(&cat, 1, "", &[0]));
        assert!(Query::parse("artist:cy").matches_track_with_related(&cat, 0, "", &[2]));
        assert!(!Query::parse("artist:cy").matches_track_with_related(&cat, 0, "", &[1]));
        assert!(Query::parse("second").matches_track_with_related(&cat, 1, "", &[0]));
        // Multi-term positive queries can satisfy different terms across the pair.
        assert!(Query::parse("artist:bo og:yes").matches_track_with_related(&cat, 2, "", &[0]));

        // Negated terms require every track in the group to satisfy them.
        assert!(!Query::parse("og:no").matches_track_with_related(&cat, 1, "", &[0]), "target 0 is og");
        assert!(!Query::parse("-og").matches_track_with_related(&cat, 1, "", &[0]), "target 0 is og");
        assert!(Query::parse("og:no").matches_track_with_related(&cat, 1, "", &[2]), "neither 1 nor 2 is og");
        assert!(Query::parse("-og").matches_track_with_related(&cat, 1, "", &[2]));
        assert!(!Query::parse("-artist:cy").matches_track_with_related(&cat, 0, "", &[2]), "target 2 has Cy");
        assert!(Query::parse("-artist:cy").matches_track_with_related(&cat, 0, "", &[1]));
        assert!(!Query::parse("starred:no").matches_track_with_related(&cat, 0, "", &[1]), "target 1 is starred");
        assert!(Query::parse("starred:no").matches_track_with_related(&cat, 0, "", &[2]));
        assert!(!Query::parse("rating:none").matches_track_with_related(&cat, 0, "", &[1]), "target 1 is rated");
        assert!(Query::parse("rating:none").matches_track_with_related(&cat, 0, "", &[2]));

        // Double negation (`-og:no`) is positive (matches if any track is og).
        assert!(Query::parse("-og:no").matches_track_with_related(&cat, 1, "", &[0]));
        assert!(!Query::parse("-og:no").matches_track_with_related(&cat, 1, "", &[2]));
    }
}
