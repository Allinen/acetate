//! Fuzzy search over the whole library, for the command palette: letters in order,
//! not necessarily together ("gdspln" finds "God's Plan"), each word of the query
//! matched on its own, anywhere in a track's title, artists and album (or an album's
//! title and artists, an artist's names). Done with `nucleo-matcher`, the matcher of the
//! Helix editor.

use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use super::text::Texts;
use super::Catalog;

/// The best matches of each kind, best first: (position in the catalog, score).
#[derive(Default)]
pub struct Hits {
    pub artists: Vec<(u32, u32)>,
    pub albums: Vec<(u32, u32)>,
    pub tracks: Vec<(u32, u32)>,
    /// Extras (places in `Catalog::extras`).
    pub extras: Vec<(u32, u32)>,
}

/// One kind of thing to search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Artists,
    Albums,
    Tracks,
    Extras,
}

/// The pattern for what was typed, and the words it was made of: words with no letter or
/// digit in them ("Gizmo - 401" has a "-") are left out, as they are not in the titles.
fn parse(query: &str) -> (Pattern, String) {
    let words: Vec<&str> = query.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).collect();
    let query = words.join(" ");
    (Pattern::parse(&query, CaseMatching::Ignore, Normalization::Smart), query)
}

pub struct Search {
    matcher: Matcher,
    buffer: Vec<char>,
}

impl Default for Search {
    fn default() -> Self {
        Search { matcher: Matcher::new(Config::DEFAULT), buffer: Vec::new() }
    }
}

impl Search {
    /// Up to `limit` of each kind.
    pub fn run(&mut self, catalog: &Catalog, query: &str, limit: usize) -> Hits {
        let (pattern, query) = parse(query);
        let query = query.as_str();
        let (tracks, albums, artists) = catalog.texts();
        Hits {
            artists: self.best(&pattern, query, artists, limit),
            albums: self.best(&pattern, query, albums, limit),
            tracks: self.best(&pattern, query, tracks, limit),
            extras: self.best(&pattern, query, catalog.extra_texts(), limit),
        }
    }

    /// What a search line finds: plain words are matched fuzzily against everything; with
    /// `key:value` / `key=value` parts, `artist:` searches artists by that name, `album:`
    /// albums by title (fuzzy unless exact/negated), albums also by the keys that apply to
    /// albums (artist, year, kind), and the tracks matching all of it (best matches first,
    /// then newest). Up to `limit` of each.
    pub fn run_query(&mut self, catalog: &Catalog, text: &str, limit: usize) -> Hits {
        use super::index::{AlbumSort, ArtistSort, TrackRows, TrackSort};
        use super::query::{Key, Query};
        let query = Query::parse(text);
        if query.fields.is_empty() {
            return self.run(catalog, text, limit);
        }
        let artist_terms: Vec<_> = query.fields.iter().filter(|t| t.key == Key::Artist && !t.value.is_empty()).collect();
        let artists = if artist_terms.is_empty() {
            Vec::new()
        } else if artist_terms.len() == 1 && !artist_terms[0].exact && !artist_terms[0].minus && query.words.is_empty() {
            self.run_part(catalog, &artist_terms[0].value, Part::Artists, limit)
        } else {
            catalog.artist_list(text, ArtistSort::Relevance).into_iter().take(limit).map(|i| (i, 0)).collect()
        };
        let album_terms: Vec<_> = query.fields.iter().filter(|t| t.key == Key::Album && !t.value.is_empty()).collect();
        let albums = if album_terms.len() == 1 && !album_terms[0].exact && !album_terms[0].minus && query.fields.len() == 1 && query.words.is_empty() {
            self.run_part(catalog, &album_terms[0].value, Part::Albums, limit)
        } else if query.fields.iter().any(|t| matches!(t.key, Key::Artist | Key::Album | Key::Year | Key::Kind | Key::Title)) {
            let mut list = catalog.album_list(text, AlbumSort::Added);
            let want: Vec<String> = query
                .fields
                .iter()
                .filter(|t| !t.minus && !t.value.is_empty() && matches!(t.key, Key::Album | Key::Title))
                .map(|t| t.value.to_lowercase())
                .collect();
            if !want.is_empty() {
                list.sort_by_cached_key(|&i| {
                    let title = catalog.album_at(i).title().to_lowercase();
                    (best_tier(&title, &want), title.chars().count())
                });
            }
            list.into_iter().take(limit).map(|i| (i, 0)).collect()
        } else {
            Vec::new()
        };
        let rows = TrackRows { tracks: None, added: None, faded: None };
        let mut tracks = catalog.order_tracks(&rows, text, TrackSort::Added, false);
        let want_title: Vec<String> = query.fields.iter().filter(|t| !t.minus && !t.value.is_empty() && t.key == Key::Title).map(|t| t.value.to_lowercase()).collect();
        let want_artist: Vec<String> = query.fields.iter().filter(|t| !t.minus && !t.value.is_empty() && matches!(t.key, Key::Artist | Key::Featured)).map(|t| t.value.to_lowercase()).collect();
        let want_album: Vec<String> = query.fields.iter().filter(|t| !t.minus && !t.value.is_empty() && t.key == Key::Album).map(|t| t.value.to_lowercase()).collect();
        if query.sort_override().is_none() && (!want_title.is_empty() || !want_artist.is_empty() || !want_album.is_empty() || !query.words.is_empty()) {
            tracks.sort_by_cached_key(|&i| {
                let t = catalog.track_at(i as u32);
                let title = t.title().to_lowercase();
                let title_tier = if !want_title.is_empty() {
                    best_tier(&title, &want_title)
                } else if !query.words.is_empty() {
                    best_tier(&title, &query.words)
                } else {
                    0
                };
                let artist_tier = if !want_artist.is_empty() {
                    let disp = t.artist_display().to_lowercase();
                    best_tier(&disp, &want_artist)
                } else {
                    0
                };
                let album_tier = if !want_album.is_empty() {
                    t.albums().iter().filter_map(|m| catalog.album(m.0)).map(|a| best_tier(&a.title().to_lowercase(), &want_album)).min().unwrap_or(2)
                } else {
                    0
                };
                (title_tier + artist_tier + album_tier, title.chars().count())
            });
        }
        let tracks = tracks.into_iter().take(limit).map(|i| (i as u32, 0)).collect();
        // (Keys are about tracks, albums and artists: no extras.)
        Hits { artists, albums, tracks, extras: Vec::new() }
    }

    /// Up to `limit` of one kind only (a form's artist or album field).
    pub fn run_part(&mut self, catalog: &Catalog, query: &str, part: Part, limit: usize) -> Vec<(u32, u32)> {
        let (pattern, query) = parse(query);
        let query = query.as_str();
        let (tracks, albums, artists) = catalog.texts();
        let texts = match part {
            Part::Artists => artists,
            Part::Albums => albums,
            Part::Tracks => tracks,
            Part::Extras => catalog.extra_texts(),
        };
        self.best(&pattern, query, texts, limit)
    }

    /// Whether every fuzzy word matched close together on its own non-overlapping span: its
    /// letters spread over no more than twice its length, and a bit (so "thrd" finds "The
    /// Third", "gdspln" "God's Plan", and "artist artis" doesn't match "artist - song").
    fn fits(&mut self, pattern: &Pattern, text: &str, indices: &mut Vec<u32>) -> bool {
        let mut atoms: Vec<&nucleo_matcher::pattern::Atom> = pattern.atoms.iter().filter(|a| !a.negative && a.kind == AtomKind::Fuzzy).collect();
        if atoms.len() <= 1 {
            let Some(atom) = atoms.first() else { return true };
            return self.fit_span(atom, text, indices).is_some();
        }
        // Longest atom first so `"artis"` claims `"artist"` before `"arti"` does.
        atoms.sort_by_key(|a| std::cmp::Reverse(a.needle_text().len()));
        let mut budget = 64;
        self.fits_disjoint(&atoms, &[text], indices, &mut budget)
    }

    /// The tightest matching byte range of `atom` in `slice`, if it fits within the spread limit.
    fn fit_span(&mut self, atom: &nucleo_matcher::pattern::Atom, slice: &str, indices: &mut Vec<u32>) -> Option<(usize, usize)> {
        if slice.is_empty() {
            return None;
        }
        indices.clear();
        let haystack = Utf32Str::new(slice, &mut self.buffer);
        atom.indices(haystack, &mut self.matcher, indices)?;
        let (&first, &last) = (indices.iter().min()?, indices.iter().max()?);
        if (last - first + 1) as usize > 2 * atom.needle_text().len() + 2 {
            return None;
        }
        let mut start = None;
        let mut end = slice.len();
        for (ci, (bi, ch)) in slice.char_indices().enumerate() {
            let ci = ci as u32;
            if ci == first {
                start = Some(bi);
            }
            if ci == last {
                end = bi + ch.len_utf8();
                break;
            }
        }
        Some((start?, end))
    }

    /// Assigns each atom to a non-overlapping span across `slices`.
    fn fits_disjoint(&mut self, atoms: &[&nucleo_matcher::pattern::Atom], slices: &[&str], indices: &mut Vec<u32>, budget: &mut usize) -> bool {
        let Some((&atom, rest)) = atoms.split_first() else { return true };
        for (i, &slice) in slices.iter().enumerate() {
            let mut cursor = 0;
            while cursor < slice.len() {
                let Some((s, e)) = self.fit_span(atom, &slice[cursor..], indices) else { break };
                let (abs_s, abs_e) = (cursor + s, cursor + e);
                if *budget == 0 {
                    return true;
                }
                *budget -= 1;
                let mut next_slices: Vec<&str> = Vec::with_capacity(slices.len() + 1);
                next_slices.extend_from_slice(&slices[..i]);
                if abs_s > 0 {
                    next_slices.push(&slice[..abs_s]);
                }
                if abs_e < slice.len() {
                    next_slices.push(&slice[abs_e..]);
                }
                next_slices.extend_from_slice(&slices[i + 1..]);
                if self.fits_disjoint(rest, &next_slices, indices, budget) {
                    return true;
                }
                // Try a later occurrence inside this slice if this one blocked another atom.
                cursor = abs_s + slice[abs_s..].chars().next().map_or(1, char::len_utf8);
            }
        }
        false
    }

    /// The best `limit`, best first: a name that is exactly what was typed, then ones that
    /// start with it, then by score (shorter names before longer at the same score, so
    /// "dead" comes before the hundred "deadsomething"s).
    fn best(&mut self, pattern: &Pattern, query: &str, texts: &Texts, limit: usize) -> Vec<(u32, u32)> {
        if pattern.atoms.is_empty() {
            return Vec::new();
        }
        let typed = query.to_lowercase();
        let mut indices = Vec::new();
        // (how well the name itself matches: 0 exact, 1 starts with it, 2 other; score; length)
        let mut hits: Vec<(u8, u32, u32, u32)> = Vec::new();
        for (i, text) in texts.iter().enumerate() {
            let haystack = Utf32Str::new(text, &mut self.buffer);
            if let Some(score) = pattern.score(haystack, &mut self.matcher) {
                if !self.fits(pattern, text, &mut indices) {
                    continue;
                }
                let name = text.split('\0').next().unwrap_or(text);
                let near = if text.split('\0').any(|part| part == typed) {
                    0
                } else if name.starts_with(&typed) {
                    1
                } else {
                    2
                };
                hits.push((near, score, name.len() as u32, i as u32));
            }
        }
        // The best `limit`, without sorting all of them: pick them out first.
        let order = |a: &(u8, u32, u32, u32), b: &(u8, u32, u32, u32)| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)).then(a.3.cmp(&b.3));
        if hits.len() > limit {
            hits.select_nth_unstable_by(limit, order);
            hits.truncate(limit);
        }
        hits.sort_by(order);
        hits.into_iter().map(|(_, score, _, i)| (i, score)).collect()
    }
}

/// How closely `text` (lowercase) matches `needles` (lowercase): 0 exact, 1 starts with
/// it or starts a word in it, 2 substring elsewhere.
fn best_tier(text: &str, needles: &[String]) -> u8 {
    needles
        .iter()
        .map(|n| {
            if text == n {
                0
            } else if text.starts_with(n.as_str()) || text.split(|c: char| !c.is_alphanumeric()).any(|w| w.starts_with(n.as_str())) {
                1
            } else {
                2
            }
        })
        .min()
        .unwrap_or(2)
}

/// A match as listed: its name, and what tells it apart (an artist's disambiguation and
/// size; an album's artists, kind and year).
pub fn describe(catalog: &Catalog, part: Part, i: u32) -> (String, String) {
    match part {
        Part::Artists => {
            let a = &catalog.artists[i as usize];
            let mut sub = Vec::new();
            if !a.disambiguation.is_empty() {
                sub.push(a.disambiguation.clone());
            }
            sub.push(if a.track_count == 1 { "1 track".into() } else { format!("{} tracks", a.track_count) });
            (a.name.clone(), sub.join(" · "))
        }
        Part::Extras => {
            let e = &catalog.extras[i as usize];
            let files = if e.files == 1 { "1 file".to_string() } else { format!("{} files", e.files) };
            (e.name.clone(), format!("{} · {files}", e.kind))
        }
        Part::Tracks => {
            let t = catalog.track_at(i);
            let mut sub = vec![t.artist_display().to_string()];
            if let Some(album) = catalog.main_album(t) {
                sub.push(album.title().to_string());
            }
            if let Some(codec) = t.codec() {
                sub.push(codec.to_string());
            }
            (t.title().to_string(), sub.join(" · "))
        }
        Part::Albums => {
            let a = catalog.album_at(i);
            let mut sub = vec![a.artist_display().to_string(), a.kind().to_string()];
            if let Some(year) = a.year() {
                sub.push(year.to_string());
            }
            (a.title().to_string(), sub.join(" · "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_typed_comes_before_longer_names_that_start_with_it() {
        let mut texts = Texts::with_capacity(5);
        for name in ["deadwhatever", "deadone", "deadtwo", "dead", "a dead end"] {
            texts.push_lowercase(&[name]);
        }
        let texts = texts.finish();
        let mut search = Search::default();
        let pattern = Pattern::parse("dead", CaseMatching::Ignore, Normalization::Smart);
        let found = search.best(&pattern, "dead", &texts, 2);
        assert_eq!(found[0].0, 3, "the exact name first");
        assert_eq!(found.len(), 2);
        // An alias that is exactly it counts as well.
        let mut texts = Texts::with_capacity(2);
        texts.push_lowercase(&["deadwhatever"]);
        texts.push_lowercase(&["Something Else", "dead"]);
        let found = search.best(&pattern, "dead", &texts.finish(), 1);
        assert_eq!(found[0].0, 1);
    }

    #[test]
    fn punctuation_is_ignored_and_scattered_letters_are_not_a_match() {
        let mut texts = Texts::with_capacity(2);
        texts.push_lowercase(&["gizmo 401"]);
        texts.push_lowercase(&["g-eazy / drake type instrumental | soulful sick hip-hop {rap} instrumental beat | *2014* - 401 zoom"]);
        let texts = texts.finish();
        let mut search = Search::default();
        let (pattern, typed) = parse("Gizmo - 401");
        let found = search.best(&pattern, &typed, &texts, 5);
        assert_eq!(found.iter().map(|h| h.0).collect::<Vec<_>>(), [0]);
    }

    #[test]
    fn repeated_words_require_as_many_occurrences() {
        let mut texts = Texts::with_capacity(5);
        texts.push_lowercase(&["Artist"]);
        texts.push_lowercase(&["Artist Artist"]);
        texts.push_lowercase(&["Artist", "Artist"]);
        texts.push_lowercase(&["Artist - Song"]);
        texts.push_lowercase(&["Artist - Arti"]);
        let texts = texts.finish();
        let mut search = Search::default();
        let (pattern, typed) = parse("artist artist");
        let found: Vec<u32> = search.best(&pattern, &typed, &texts, 5).into_iter().map(|h| h.0).collect();
        assert_eq!(found, [1, 2], "single 'Artist' excluded; both double-occurrences match");
        let (pattern, typed) = parse("artist artis");
        let found: Vec<u32> = search.best(&pattern, &typed, &texts, 5).into_iter().map(|h| h.0).collect();
        assert_eq!(found, [1, 2], "'artist artis' does not match 'Artist - Song' or 'Artist - Arti'");
        let (pattern, typed) = parse("arti artis");
        let found: Vec<u32> = search.best(&pattern, &typed, &texts, 5).into_iter().map(|h| h.0).collect();
        assert!(found.contains(&4) && !found.contains(&3), "'arti artis' matches 'Artist - Arti' via backtracking, not 'Artist - Song'");
    }
}
