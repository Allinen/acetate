//! Completion for a search line (the query language of `query`), for a keyboard without
//! Tab: what could come next, as a few chips. The line is completed at its end.
//!
//! It's the search's list (`commandline::schema::rows` over `query::SEARCH`), each row as
//! the line it makes:
//!
//! * Nothing typed, or a finished value: the keys (`artist:`, `year:`…).
//! * A word that starts a key (`ar`): the keys it could be.
//! * After a key (`artist:li`): values from the library that fit (artists, albums, years,
//!   genres…), the more used ones first. A value runs until the next key, so a word of it
//!   that starts a key offers that key too.

use std::collections::HashMap;

use super::Catalog;
use super::query::{Key, SEARCH};
use crate::commandline::schema::{self, Lists, Node, Pins, Row, Spec, Take};

/// One chip: what it says, and the whole line as it is once chosen.
#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub label: String,
    pub line: String,
}

/// The keys worth offering for a search.
const OFFERED: &[Key] = &[
    Key::Artist,
    Key::Album,
    Key::Title,
    Key::Year,
    Key::Genre,
    Key::Kind,
    Key::Format,
    Key::Status,
    Key::Group,
    Key::Source,
    Key::Og,
    Key::Bitrate,
    Key::SampleRate,
    Key::Starred,
    Key::Rating,
    Key::Plays,
    Key::Playlist,
    Key::Sort,
    Key::Flag,
];

const LIMIT: usize = 12;

/// A search's list: the library's values for the key being typed.
struct Values<'a>(&'a Catalog);

impl Lists for Values<'_> {
    fn choices(&self, _kind: schema::Kind, typed: &str, node: &Node, _command: &Node) -> Vec<Row> {
        Key::of(node.spec.key).map(|k| values(self.0, k, typed)).unwrap_or_default().into_iter().map(|v| Row::value(v, "")).collect()
    }

    fn offers(&self, spec: &Spec) -> bool {
        Key::of(spec.key).is_some_and(|k| OFFERED.contains(&k))
    }
}

pub fn suggest(catalog: &Catalog, text: &str) -> Vec<Suggestion> {
    let line = schema::parse(&SEARCH, text);
    let ended = text.ends_with(char::is_whitespace);
    // Inside quotes: the user is writing it out.
    if line.current().is_some_and(|c| c.typed().quoted) && !ended {
        return Vec::new();
    }
    let keys_alone = matches!(schema::at(&line, text), schema::At::Command { word: None });
    let mut pins = schema::Pins::default();
    schema::rows(&SEARCH, &line, text, &Values(catalog))
        .into_iter()
        .take(if keys_alone { 8 } else { LIMIT })
        .map(|row| Suggestion { line: schema::take(&SEARCH, text, &row, true, &mut pins), label: row.label })
        .collect()
}

/// Values for `key` that fit what's typed of one: starts first, then words inside, then
/// letters in order; within each, the ones with most tracks.
fn values(catalog: &Catalog, key: Key, typed: &str) -> Vec<String> {
    let mut found: HashMap<String, i64> = HashMap::new();
    let mut add = |name: &str, weight: i64| {
        if !name.is_empty() {
            *found.entry(name.to_string()).or_default() += weight;
        }
    };
    match key {
        Key::Artist | Key::Featured => catalog.artists.iter().for_each(|a| add(&a.name, a.track_count)),
        Key::Album => catalog.albums().for_each(|a| add(a.title(), a.track_count())),
        Key::Kind => catalog.albums().for_each(|a| add(a.kind(), 1)),
        Key::Genre => catalog.tracks().for_each(|t| t.genres().for_each(|g| add(g, 1))),
        Key::Status => catalog.tracks().for_each(|t| add(t.status(), 1)),
        Key::Format => catalog.tracks().for_each(|t| add(t.codec().unwrap_or(""), 1)),
        Key::Source => catalog.tracks().for_each(|t| t.platforms().for_each(|p| add(p, 1))),
        Key::Group => catalog.groupings.iter().for_each(|g| add(&g.name, g.track_count)),
        // Newest first.
        Key::Year => catalog.tracks().for_each(|t| {
            if let Some(y) = t.year() {
                found.insert(y.to_string(), y as i64);
            }
        }),
        Key::Og | Key::Starred => {
            add("yes", 2);
            add("no", 1);
        }
        Key::Playlist => catalog.playlists.iter().for_each(|p| add(&p.name, p.entries.max(1))),
        Key::Sort => {
            for (i, s) in ["added", "title", "artist", "album", "year", "plays", "rating", "starred", "length", "og", "random", "natural"].iter().enumerate() {
                add(s, 20 - i as i64);
            }
        }
        _ => {}
    }
    let typed = typed.trim().to_lowercase();
    let mut ranked: Vec<(u8, i64, String)> = found
        .into_iter()
        .filter_map(|(name, weight)| {
            let lower = name.to_lowercase();
            let rank = if lower.starts_with(&typed) {
                0
            } else if lower.contains(&typed) {
                1
            } else if typed.chars().count() >= 2 && super::query::loosely_in(&typed, &name) {
                2
            } else {
                return None;
            };
            Some((rank, weight, name))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
    // Exactly what's typed isn't a suggestion.
    ranked.into_iter().map(|(_, _, name)| name).filter(|n| n.to_lowercase() != typed).take(LIMIT).collect()
}

/// Which view a filter input belongs to, so dropdowns don't suggest keys the view ignores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterScope {
    Tracks,
    Albums,
    Artists,
}

impl FilterScope {
    fn allows(self, key: Key) -> bool {
        match self {
            FilterScope::Tracks => true,
            FilterScope::Albums => matches!(key, Key::Artist | Key::Album | Key::Title | Key::Year | Key::Kind | Key::Og),
            FilterScope::Artists => matches!(key, Key::Artist | Key::Title),
        }
    }
}

/// Choices for a desktop list filter dropdown while typing a `key:` / `key=` value.
/// Entities (`artist:`, `album:`, `group:`) return `Take::Pin` rows with disambiguation and
/// track counts so picking one pins its ID and switches to exact `=`.
pub fn filter_rows(catalog: &Catalog, text: &str) -> Vec<Row> {
    filter_rows_scoped(catalog, text, FilterScope::Tracks)
}

pub fn filter_rows_scoped(catalog: &Catalog, text: &str, scope: FilterScope) -> Vec<Row> {
    let line = schema::parse(&SEARCH, text);
    let schema::At::Value { chain, ended } = schema::at(&line, text) else { return Vec::new() };
    let node = *chain.last().unwrap();
    if node.quoted && !ended {
        return Vec::new();
    }
    let Some(key) = Key::of(node.spec.key) else { return Vec::new() };
    if !scope.allows(key) {
        return Vec::new();
    }
    let typed = node.value.trim();
    if ended && !typed.is_empty() {
        return Vec::new();
    }
    const DROPDOWN_LIMIT: usize = 8;
    let rank_of = |name: &str, needle: &str| -> Option<u8> {
        if needle.is_empty() {
            return Some(0);
        }
        let lower = name.to_lowercase();
        if lower == needle {
            Some(0)
        } else if lower.starts_with(needle) {
            Some(1)
        } else if lower.contains(needle) {
            Some(2)
        } else if needle.chars().count() >= 2 && super::query::loosely_in(needle, name) {
            Some(3)
        } else {
            None
        }
    };
    let needle = typed.to_lowercase();
    match key {
        Key::Artist | Key::Featured => {
            let mut found: Vec<(u8, i64, usize, Row)> = Vec::new();
            for a in &catalog.artists {
                let name_rank = rank_of(&a.name, &needle);
                let alias_match = a.aliases.iter().filter_map(|al| rank_of(al, &needle).map(|r| (r, al.as_str()))).min_by_key(|(r, _)| *r);
                let (rank, via_alias) = match (name_rank, alias_match) {
                    (Some(nr), Some((ar, _))) if nr <= ar => (nr, None),
                    (Some(_), Some((ar, al))) => (ar, Some(al)),
                    (Some(nr), None) => (nr, None),
                    (None, Some((ar, al))) => (ar, Some(al)),
                    (None, None) => continue,
                };
                let mut sub = Vec::new();
                if !a.disambiguation.is_empty() {
                    sub.push(a.disambiguation.clone());
                }
                if let Some(al) = via_alias {
                    sub.push(format!("aka {al}"));
                }
                sub.push(if a.track_count == 1 { "1 track".into() } else { format!("{} tracks", a.track_count) });
                found.push((
                    rank,
                    a.track_count,
                    a.name.chars().count(),
                    Row { label: a.name.clone(), sub: sub.join(" · "), take: Take::Pin { tag: "artist", name: a.name.clone(), id: a.id } },
                ));
            }
            found.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)).then_with(|| a.3.label.cmp(&b.3.label)));
            found.into_iter().take(DROPDOWN_LIMIT).map(|(_, _, _, r)| r).collect()
        }
        Key::Album => {
            let mut found: Vec<(u8, i64, usize, Row)> = Vec::new();
            for a in catalog.albums() {
                let Some(rank) = rank_of(a.title(), &needle) else { continue };
                let mut sub = vec![a.artist_display().to_string(), a.kind().to_string()];
                if let Some(y) = a.year() {
                    sub.push(y.to_string());
                }
                found.push((
                    rank,
                    a.track_count(),
                    a.title().chars().count(),
                    Row { label: a.title().to_string(), sub: sub.join(" · "), take: Take::Pin { tag: "album", name: a.title().to_string(), id: a.id() } },
                ));
            }
            found.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)).then_with(|| a.3.label.cmp(&b.3.label)));
            found.into_iter().take(DROPDOWN_LIMIT).map(|(_, _, _, r)| r).collect()
        }
        Key::Group => {
            let mut found: Vec<(u8, i64, usize, Row)> = Vec::new();
            for g in &catalog.groupings {
                let Some(rank) = rank_of(&g.name, &needle) else { continue };
                let tracks = if g.track_count == 1 { "1 track".into() } else { format!("{} tracks", g.track_count) };
                found.push((
                    rank,
                    g.track_count,
                    g.name.chars().count(),
                    Row { label: g.name.clone(), sub: format!("{} · {tracks}", g.kind), take: Take::Pin { tag: "group", name: g.name.clone(), id: g.id } },
                ));
            }
            found.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)).then_with(|| a.3.label.cmp(&b.3.label)));
            found.into_iter().take(DROPDOWN_LIMIT).map(|(_, _, _, r)| r).collect()
        }
        Key::Playlist => {
            let mut found: Vec<(u8, i64, usize, Row)> = Vec::new();
            for p in &catalog.playlists {
                let Some(rank) = rank_of(&p.name, &needle) else { continue };
                let sub = if p.rules.is_empty() {
                    if p.entries == 1 { "1 track".into() } else { format!("{} tracks", p.entries) }
                } else if p.entries == 0 {
                    "smart".into()
                } else {
                    format!("hybrid · {} manual", p.entries)
                };
                let weight = if p.rules.is_empty() { p.entries } else { p.entries.max(1) };
                found.push((
                    rank,
                    weight,
                    p.name.chars().count(),
                    Row { label: p.name.clone(), sub, take: Take::Pin { tag: "playlist", name: p.name.clone(), id: p.id } },
                ));
            }
            found.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)).then_with(|| a.3.label.cmp(&b.3.label)));
            found.into_iter().take(DROPDOWN_LIMIT).map(|(_, _, _, r)| r).collect()
        }
        _ => values(catalog, key, typed).into_iter().take(DROPDOWN_LIMIT).map(|v| Row::value(v, "")).collect(),
    }
}

/// Applies a chosen filter dropdown `row` to `text`, updating `pins`. Pinned entities flip
/// `key:` to `key=` so the query visibly expresses an exact match.
pub fn take_filter(text: &str, row: &Row, pins: &mut Pins) -> String {
    if let Take::Pin { tag, name, id } = &row.take {
        pins.set_tag(tag, name, *id);
        let line = schema::parse(&SEARCH, text);
        let Some(command) = line.current() else { return text.to_string() };
        let node = command.typed();
        let mut prefix = text[..node.value_start].to_string();
        if prefix.ends_with(':') {
            prefix.pop();
            prefix.push('=');
        }
        let written = SEARCH.quoted(name);
        return format!("{prefix}{written} ");
    }
    schema::take(&SEARCH, text, row, true, pins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::fixture;

    fn labels(text: &str) -> Vec<String> {
        suggest(&fixture::sample(), text).into_iter().map(|s| s.label).collect()
    }

    fn lines(text: &str) -> Vec<String> {
        suggest(&fixture::sample(), text).into_iter().map(|s| s.line).collect()
    }

    #[test]
    fn an_empty_line_offers_the_keys() {
        assert_eq!(&labels("")[..3], ["artist:", "album:", "title:"]);
    }

    #[test]
    fn the_start_of_a_key_is_completed() {
        assert_eq!(lines("ye"), ["year:"]);
        assert_eq!(lines("dark ar"), ["dark artist:"]);
        assert!(labels("gen").contains(&"genre:".to_string()));
    }

    #[test]
    fn a_value_is_completed_from_the_library() {
        assert_eq!(lines("artist:a"), ["artist:Ann "]);
        assert_eq!(lines("title:x artist:b")[0], "title:x artist:Bo ");
        // Everything of a key when nothing is typed after it, most used first.
        assert_eq!(&labels("artist:")[..2], ["Ann", "Bo"]);
        assert_eq!(labels("genre:"), ["ambient", "house"]);
        assert_eq!(labels("year:20"), ["2021", "2020"]);
        assert_eq!(labels("og:"), ["yes", "no"]);
    }

    #[test]
    fn what_is_typed_whole_is_not_offered_again() {
        assert!(labels("artist:ann").is_empty());
    }

    #[test]
    fn after_a_finished_value_the_keys_come_next() {
        assert_eq!(&labels("artist:Ann ")[..2], ["artist:", "album:"]);
        // A word of a value that starts a key is offered as that key too.
        assert!(lines("artist:Ann ye").contains(&"artist:Ann year:".to_string()));
    }

    #[test]
    fn inside_quotes_nothing_is_offered() {
        assert!(labels("artist:\"An").is_empty());
    }

    #[test]
    fn filter_dropdown_pins_entities_and_switches_to_equals() {
        let cat = fixture::sample();
        // Empty or plain words: no dropdown over the table.
        assert!(filter_rows(&cat, "").is_empty());
        assert!(filter_rows(&cat, "ann").is_empty());
        // Inside `artist:` value: pinned rows with track counts, exact matches still shown.
        let rows = filter_rows(&cat, "artist:ann");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "Ann");
        assert!(matches!(rows[0].take, Take::Pin { tag: "artist", .. }));
        let mut pins = Pins::default();
        assert_eq!(take_filter("artist:ann", &rows[0], &mut pins), "artist=Ann ");
        assert!(pins.get_tag("artist", "ann").is_some());
        // Negation preserves `-` and flips `:` to `=`.
        assert_eq!(take_filter("-artist:ann", &rows[0], &mut pins), "-artist=Ann ");
        // Trailing space after a value closes the dropdown.
        assert!(filter_rows(&cat, "artist=Ann ").is_empty());
    }
}
