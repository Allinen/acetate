//! A playlist's page, and "Liked songs": the starred tracks, a playlist that's always
//! there (not one on the server: starring and unstarring is what changes it).
//!
//! Both are a track table (see `track_table`), sortable and filterable. On a playlist of
//! your own: Delete or Shift+P removes the marked tracks (or the selected one), Ctrl+↑/↓ moves it (in the playlist's own
//! order, "#"), F2 renames the playlist; the header has public/private, the history
//! (every change, each one undoable) and the trash.

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{self, Key, Modifiers, RichText, Sense, Vec2};
use uuid::Uuid;

use super::album::play_button;
use super::track_table::{count_and_length, Options, TrackTable, Column};
use crate::catalog::index::{TrackRows, TrackSort};
use crate::catalog::marks::Kind;
use crate::catalog::model::PlaylistRule;
use crate::catalog::Catalog;
use acetate_core::playlists::Entry;
use crate::playback::PlayerView;
use crate::ui::theme::{bold, font, medium, semibold, PALETTE as P};
use crate::ui::{widgets, Action, Shell};

struct RuleDraft {
    uid: u64,
    query: String,
    exclude: bool,
    pins: super::FilterPins,
}

fn next_rule_uid() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl RuleDraft {
    fn from_rule(rule: &PlaylistRule) -> Self {
        let pins = super::FilterPins { pins: rule.to_pins(), ..Default::default() };
        RuleDraft { uid: next_rule_uid(), query: rule.query.clone(), exclude: rule.exclude, pins }
    }

    fn new(exclude: bool) -> Self {
        RuleDraft { uid: next_rule_uid(), query: String::new(), exclude, pins: Default::default() }
    }

    fn to_rule(&self) -> PlaylistRule {
        PlaylistRule { query: self.query.trim().to_string(), exclude: self.exclude, pins: PlaylistRule::from_pins(&self.pins.pins) }
    }
}

pub struct PlaylistPage {
    table: TrackTable,
    history: bool,
    /// The trash button was clicked once: the next click moves it there.
    confirm_trash: bool,
    /// The description being written (for this playlist), if it's open.
    describing: Option<(Uuid, String)>,
    /// Automatic/hybrid rules being edited (for this playlist), if open.
    editing_rules: Option<(Uuid, Vec<RuleDraft>)>,
    /// Saved sort expression being edited (for this playlist), if open.
    editing_sort: Option<(Uuid, String)>,
    /// Which playlist's saved sort was last applied to `self.table`.
    sort_applied_for: Option<(Uuid, Option<String>)>,
    /// Liked songs: every track shown since the page was opened, with when it was starred.
    /// One unstarred meanwhile stays where it was (unstarred), so starring it again is one
    /// key away; it's gone the next time the page opens.
    liked_seen: std::collections::HashMap<Uuid, String>,
    /// Entries taken out since the page opened, each with its place in the list then: still
    /// shown, faded, until the page is opened again (`p` on them puts them back).
    removed: Vec<(usize, Entry)>,
    /// Cached smart/hybrid rule evaluation keyed on `(generation, id, manual_ids, rules)`.
    eval_cache: Option<(u64, Uuid, Vec<Uuid>, Vec<PlaylistRule>, Vec<u32>)>,
}

/// A playlist's columns: its own order first (and which show to start with).
const PLAYLIST_COLUMNS: &[(Column, bool)] = &[
    (Column::Position, true),
    (Column::Cover, true),
    (Column::Title, true),
    (Column::Artist, true),
    (Column::Album, true),
    (Column::Released, true),
    (Column::Plays, true),
    (Column::Format, true),
    (Column::Og, false),
    (Column::Length, true),
    (Column::Added, true),
];

impl Default for PlaylistPage {
    fn default() -> Self {
        PlaylistPage {
            table: TrackTable::new(TrackSort::Natural),
            history: false,
            confirm_trash: false,
            describing: None,
            editing_rules: None,
            editing_sort: None,
            sort_applied_for: None,
            liked_seen: Default::default(),
            removed: Vec::new(),
            eval_cache: None,
        }
    }
}

impl PlaylistPage {
    #[cfg(debug_assertions)]
    pub fn table(&self) -> &TrackTable {
        &self.table
    }

    #[cfg(debug_assertions)]
    pub fn table_mut(&mut self) -> &mut TrackTable {
        &mut self.table
    }

    /// The page is opened again: what it showed of changes since it was left is cleared;
    /// the filter, sorting and scroll stay as they were.
    pub fn opened(&mut self) {
        self.history = false;
        self.confirm_trash = false;
        self.describing = None;
        self.editing_rules = None;
        self.editing_sort = None;
        self.liked_seen.clear();
        self.removed.clear();
    }

    pub fn show_liked(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Arc<Catalog>, player: &PlayerView) {
        let (mut tracks, mut starred) = liked(shell, catalog);
        let facts = format!("{} · star a track to add it here (s)", count_and_length(catalog, tracks.iter().copied()));
        // Unstarred since the page opened: still here, in their place.
        for (&t, at) in tracks.iter().zip(&starred) {
            self.liked_seen.insert(catalog.track_at(t).id(), at.clone());
        }
        let kept: Vec<(u32, String)> = self
            .liked_seen
            .iter()
            .filter_map(|(id, at)| Some((catalog.track_index(*id)?, at.clone())))
            .filter(|(t, _)| !tracks.contains(t))
            .collect();
        if !kept.is_empty() {
            let mut all: Vec<(u32, String)> = tracks.into_iter().zip(starred).chain(kept).collect();
            // (Stable: the order among those starred at the same time stays.)
            all.sort_by(|a, b| b.1.cmp(&a.1));
            (tracks, starred) = all.into_iter().unzip();
        }
        header(ui, "LIKED SONGS", "Liked songs", &facts);
        // Unstarred since the page opened: faded, still in their place.
        let faded: Vec<bool> = tracks.iter().map(|&t| !shell.mark(catalog.track_at(t).id()).starred).collect();
        let rows = TrackRows { tracks: Some(&tracks), added: Some(&starred), faded: Some(&faded) };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            let (play_rect, _) = ui.allocate_exact_size(Vec2::new(116.0, 42.0), Sense::hover());
            if play_button(ui, "liked-play", play_rect) && !tracks.is_empty() {
                shell.act(Action::PlayAll { tracks: self.table.tracks(&rows) });
            }
            widgets::download_chip(ui, shell, "liked", "", "Liked songs");
        });
        ui.add_space(16.0);
        let options = Options { key: "liked", columns: PLAYLIST_COLUMNS, added: Some("Starred"), filter_hint: Some("Filter liked songs…"), album: None, places: None, keys: true, scroll: true };
        let shown = self.table.show(ui, shell, catalog, &rows, version(shell.generation, &tracks), player, &options);
        // Shift+P unstars the marked tracks (or the selected one); `p` on faded ones stars them again.
        let target = |rows: Vec<usize>, starred: bool| -> Vec<Uuid> {
            rows.into_iter().filter(|&r| faded[r] != starred).map(|r| catalog.track_at(tracks[r]).id()).collect()
        };
        let mut change: Vec<Uuid> = Vec::new();
        if shown.remove {
            let rows = if self.table.has_marks() { self.table.marked_rows(catalog, &rows) } else { shown.selected.into_iter().collect() };
            change = target(rows, true);
        } else if !shown.restore.is_empty() {
            change = target(shown.restore.clone(), false);
        }
        if !change.is_empty() {
            for id in change {
                shell.act(Action::ToggleStar(Kind::Track, id));
            }
            self.table.clear_marks();
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Arc<Catalog>, id: Uuid, player: &PlayerView) {
        let cached = shell.playlists.detail(id);
        let (detail, refreshing, error) = (cached.value.clone(), cached.refreshing, cached.error.clone());
        let Some(detail) = detail else {
            let text = error.unwrap_or_else(|| if refreshing { "Loading…".into() } else { "Couldn't load it".into() });
            ui.label(RichText::new(text).color(P.muted));
            return;
        };
        // Apply the playlist's saved sort when opening it or when its saved sort changes.
        let sort_key = (id, detail.sort.clone());
        if self.sort_applied_for.as_ref() != Some(&sort_key) {
            let (sort, desc) = detail.sort.as_deref().and_then(crate::catalog::query::parse_sort).unwrap_or((TrackSort::Natural, false));
            self.table.set_sort(sort, desc);
            self.sort_applied_for = Some(sort_key);
        }
        // Active rules: live draft while editing, else the playlist's saved rules.
        let active_rules: Vec<PlaylistRule> = match self.editing_rules.as_ref().filter(|(d, _)| *d == id) {
            Some((_, drafts)) => drafts.iter().map(RuleDraft::to_rule).filter(|r| !r.query.is_empty()).collect(),
            None => detail.rules.clone(),
        };
        // The entries as catalog tracks (an entry of a track not in the catalog yet, just
        // added elsewhere, shows after the next library refresh), with their entry ids
        // and when they were added.
        // Entries taken out meanwhile stay, in their place, faded (unless they're back).
        let mut list: Vec<(Entry, bool)> = detail.entries.iter().map(|e| (e.clone(), false)).collect();
        self.removed.retain(|(_, e)| !detail.entries.iter().any(|d| d.id == e.id));
        let mut ghosts: Vec<&(usize, Entry)> = self.removed.iter().collect();
        ghosts.sort_by_key(|(at, _)| *at);
        for (at, e) in ghosts {
            list.insert((*at).min(list.len()), (e.clone(), true));
        }
        let mut tracks = Vec::new();
        let mut entries: Vec<Option<Uuid>> = Vec::new();
        let mut added = Vec::new();
        let mut faded = Vec::new();
        // Each manual row's place in `list`.
        let mut places: Vec<Option<usize>> = Vec::new();
        let mut manual_live_ids = Vec::new();
        if active_rules.is_empty() {
            for (n, (e, gone)) in list.iter().enumerate() {
                if let Some(t) = catalog.track_index(e.track_id) {
                    tracks.push(t);
                    entries.push(Some(e.id));
                    added.push(if e.waiting { "waiting".to_string() } else { e.added_at.clone() });
                    faded.push(*gone);
                    places.push(Some(n));
                }
            }
        } else {
            // Hybrid / smart playlist: evaluate rules against manual entries + catalog.
            for (e, gone) in &list {
                if !gone {
                    manual_live_ids.push(e.track_id);
                }
            }
            let cache_hit = self.eval_cache.as_ref().is_some_and(|(cgen, cid, cmanual, crules, _)| {
                *cgen == shell.generation && *cid == id && *cmanual == manual_live_ids && *crules == active_rules
            });
            if !cache_hit {
                let evaluated = catalog.eval_playlist(Some(id), &manual_live_ids, &active_rules);
                self.eval_cache = Some((shell.generation, id, manual_live_ids, active_rules.clone(), evaluated));
            }
            let matched = self.eval_cache.as_ref().map(|(_, _, _, _, m)| m.as_slice()).unwrap_or(&[]);
            let matched_set: std::collections::HashSet<u32> = matched.iter().copied().collect();
            let mut included_tracks: std::collections::HashSet<u32> = std::collections::HashSet::new();
            for (n, (e, gone)) in list.iter().enumerate() {
                if let Some(t) = catalog.track_index(e.track_id)
                    && (*gone || matched_set.contains(&t))
                {
                    tracks.push(t);
                    entries.push(Some(e.id));
                    added.push(if e.waiting { "waiting".to_string() } else { e.added_at.clone() });
                    faded.push(*gone);
                    places.push(Some(n));
                    included_tracks.insert(t);
                }
            }
            for &t in matched {
                if included_tracks.insert(t) {
                    tracks.push(t);
                    entries.push(None);
                    added.push("rule".to_string());
                    faded.push(false);
                    places.push(None);
                }
            }
        }
        let rows = TrackRows { tracks: Some(&tracks), added: Some(&added), faded: Some(&faded) };
        let live: Vec<u32> = tracks.iter().zip(&faded).filter(|(_, f)| !**f).map(|(t, _)| *t).collect();

        let owner = if detail.mine { String::new() } else { format!(" · by {}", detail.owner) };
        let visibility = if detail.public { "public" } else { "private" };
        let kind_label = match (detail.entries.is_empty(), active_rules.is_empty()) {
            (_, true) => "PLAYLIST",
            (true, false) => "SMART PLAYLIST",
            (false, false) => "HYBRID PLAYLIST",
        };
        header(ui, kind_label, &detail.name, &format!("{}{owner} · {visibility}", count_and_length(catalog, live.iter().copied())));
        if !detail.description.is_empty() {
            ui.label(RichText::new(&detail.description).color(P.muted));
        }

        ui.horizontal_wrapped(|ui| {
            let (play_rect, _) = ui.allocate_exact_size(Vec2::new(116.0, 42.0), Sense::hover());
            if super::album::play_button_enabled(ui, "playlist-play", play_rect, !live.is_empty()) {
                // (Not the ones just taken out.)
                let mut tracks = self.table.tracks(&rows);
                if !self.removed.is_empty() {
                    tracks.retain(|t| live.contains(t));
                }
                shell.act(Action::PlayAll { tracks });
            }
            ui.add_space(6.0);
            widgets::download_chip(ui, shell, "playlist", &id.to_string(), &detail.name);
            if detail.mine {
                if widgets::chip(ui, if detail.public { "Public" } else { "Private" }, detail.public) && shell.needs_server("changing a playlist") {
                    shell.playlists.update(id, None, Some(!detail.public), None);
                }
                if widgets::chip(ui, "Rename  F2", false) && shell.needs_server("renaming a playlist") {
                    shell.act(Action::RenamePlaylist(id));
                }
                let open = self.describing.as_ref().is_some_and(|(d, _)| *d == id);
                if widgets::chip(ui, "Describe…", open) && (open || shell.needs_server("changing a playlist")) {
                    self.describing = if open { None } else { Some((id, detail.description.clone())) };
                }
                let rules_open = self.editing_rules.as_ref().is_some_and(|(d, _)| *d == id);
                let rules_label = if detail.rules.is_empty() { "Rules…".to_string() } else { format!("Rules ({})", detail.rules.len()) };
                if widgets::chip(ui, &rules_label, rules_open || !detail.rules.is_empty()) && (rules_open || shell.needs_server("changing a playlist's rules")) {
                    self.editing_rules = if rules_open {
                        None
                    } else {
                        let mut drafts: Vec<RuleDraft> = detail.rules.iter().map(RuleDraft::from_rule).collect();
                        if drafts.is_empty() {
                            drafts.push(RuleDraft::new(false));
                        }
                        Some((id, drafts))
                    };
                }
                let sort_open = self.editing_sort.as_ref().is_some_and(|(d, _)| *d == id);
                let sort_label = match detail.sort.as_deref() {
                    Some(s) if !s.is_empty() => format!("Sort: {s}"),
                    _ => "Sort…".to_string(),
                };
                if widgets::chip(ui, &sort_label, sort_open || detail.sort.is_some()) && (sort_open || shell.needs_server("changing a playlist's sort")) {
                    self.editing_sort = if sort_open { None } else { Some((id, detail.sort.clone().unwrap_or_default())) };
                }
            }
            if widgets::chip(ui, "History", self.history) && (self.history || shell.needs_server("a playlist's history")) {
                self.history = !self.history;
                if self.history {
                    shell.playlists.fetch_log(id);
                }
            }
            if detail.mine {
                let label = if self.confirm_trash { "Click again: move to trash" } else { "Move to trash" };
                if widgets::chip(ui, label, self.confirm_trash) && shell.needs_server("moving a playlist to the trash") {
                    if self.confirm_trash {
                        shell.playlists.trash(id, detail.name.clone());
                        shell.act(Action::Back);
                    }
                    self.confirm_trash = !self.confirm_trash;
                }
            }
        });
        // Guard unsaved playlist inline forms against accidental Esc navigation.
        let editing_inline = self.describing.as_ref().is_some_and(|(d, _)| *d == id)
            || self.editing_sort.as_ref().is_some_and(|(d, _)| *d == id)
            || self.editing_rules.as_ref().is_some_and(|(d, _)| *d == id);
        if editing_inline {
            shell.form_dirty = true;
            if !ui.ctx().egui_wants_keyboard_input()
                && !shell.modal_open
                && !shell.palette_open
                && ui.ctx().input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
            {
                self.describing = None;
                self.editing_sort = None;
                self.editing_rules = None;
            }
        }
        // The description, being written.
        if let Some((_, text)) = self.describing.as_mut().filter(|(d, _)| *d == id) {
            ui.add_space(8.0);
            ui.add(egui::TextEdit::multiline(text).hint_text("What it's for, what's in it (optional)").desired_rows(3).desired_width(520.0));
            let text = text.trim().to_string();
            ui.horizontal(|ui| {
                if ui.button("Save the description").clicked() && shell.needs_server("changing a playlist") {
                    shell.playlists.update(id, None, None, Some(text));
                    self.describing = None;
                }
                if ui.button("Cancel").clicked() {
                    self.describing = None;
                }
            });
        }
        // Saved sort order, being edited.
        if let Some((_, text)) = self.editing_sort.as_mut().filter(|(d, _)| *d == id) {
            ui.add_space(8.0);
            let mut save = None;
            let mut cancel = false;
            let mut clear = false;
            egui::Frame::NONE.fill(P.surface).corner_radius(10).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                crate::ui::theme::on_surface(ui);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Default sort").font(font(13.0, medium())).color(P.muted));
                    let resp = ui.add(
                        egui::TextEdit::singleline(text)
                            .hint_text("year desc · random · plays · starred · rating · title (empty: #)")
                            .desired_width(380.0),
                    );
                    let trimmed = text.trim();
                    let valid = trimmed.is_empty() || crate::catalog::query::parse_sort(trimmed).is_some();
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && valid && shell.needs_server("changing a playlist's sort") {
                        save = Some(trimmed.to_string());
                    }
                    if ui.add_enabled(valid, egui::Button::new("Save")).clicked() && shell.needs_server("changing a playlist's sort") {
                        save = Some(trimmed.to_string());
                    }
                    if detail.sort.is_some() && ui.button("Clear").clicked() && shell.needs_server("changing a playlist's sort") {
                        clear = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
                let trimmed = text.trim();
                let valid = trimmed.is_empty() || crate::catalog::query::parse_sort(trimmed).is_some();
                if !valid {
                    ui.add_space(4.0);
                    ui.label(RichText::new("try: added, title, artist, album, year, plays, rating, starred, length, og, random (+ asc/desc)").color(P.danger).small());
                }
            });
            if let Some(trimmed) = save {
                shell.playlists.set_sort(id, (!trimmed.is_empty()).then_some(trimmed));
                self.editing_sort = None;
            } else if clear {
                shell.playlists.set_sort(id, None);
                self.editing_sort = None;
            } else if cancel {
                self.editing_sort = None;
            }
        }
        // Automatic / hybrid playlist rules, being edited.
        if let Some((_, drafts)) = self.editing_rules.as_mut().filter(|(d, _)| *d == id) {
            ui.add_space(8.0);
            let mut save_rules = None;
            let mut cancel_rules = false;
            egui::Frame::NONE.fill(P.surface).corner_radius(10).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
                crate::ui::theme::on_surface(ui);
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Include (OR) rules add matching tracks; Exclude (EXCEPT) rules remove matching tracks from the whole playlist.")
                            .color(P.muted)
                            .small(),
                    );
                    ui.label(RichText::new("· Unsaved preview").color(P.accent).small());
                });
                ui.add_space(6.0);
                let mut remove_idx = None;
                for (idx, draft) in drafts.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        let mode_label = if draft.exclude { "EXCEPT" } else { "OR" };
                        if widgets::chip(ui, mode_label, !draft.exclude) {
                            draft.exclude = !draft.exclude;
                        }
                        super::filter_field(
                            ui,
                            egui::Id::unique(("playlist-rule", id, draft.uid)),
                            catalog,
                            &mut draft.query,
                            &mut draft.pins,
                            "artist=… album=… genre:… year:… starred:yes",
                            420.0,
                            false,
                        );
                        if ui.small_button("×").on_hover_text("Remove rule").clicked() {
                            remove_idx = Some(idx);
                        }
                    });
                    ui.add_space(4.0);
                }
                if let Some(idx) = remove_idx {
                    drafts.remove(idx);
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.button("+ Include (OR)").clicked() {
                        drafts.push(RuleDraft::new(false));
                    }
                    if ui.button("+ Exclude (EXCEPT)").clicked() {
                        drafts.push(RuleDraft::new(true));
                    }
                    ui.add_space(12.0);
                    if ui.button("Save rules").clicked() && shell.needs_server("changing a playlist's rules") {
                        save_rules = Some(drafts.iter().map(RuleDraft::to_rule).filter(|r| !r.query.is_empty()).collect::<Vec<_>>());
                    }
                    if ui.button("Cancel").clicked() {
                        cancel_rules = true;
                    }
                });
            });
            if let Some(rules) = save_rules {
                shell.playlists.set_rules(id, rules);
                self.editing_rules = None;
            } else if cancel_rules {
                self.editing_rules = None;
            }
        }
        ui.add_space(16.0);

        if self.history {
            self.history_panel(ui, shell, id, detail.mine);
            ui.add_space(12.0);
        }

        let options = Options { key: "playlist", columns: PLAYLIST_COLUMNS, added: Some("Added"), filter_hint: Some("Filter playlist…"), album: None, places: None, keys: true, scroll: true };
        let shown = self.table.show(ui, shell, catalog, &rows, version(shell.generation, &tracks), player, &options);

        // `p` on faded rows: back into the playlist, each where it was, and no longer faded.
        if !shown.restore.is_empty() && detail.mine {
            let mut back: Vec<usize> = shown.restore.iter().filter_map(|&row| places[row]).collect();
            back.sort_unstable();
            let gone: Vec<Uuid> = back.iter().map(|&n| list[n].0.id).collect();
            for &n in &back {
                // Its place among the entries the server has: those before it, with the ones
                // put back before this one.
                let at = list[..n].iter().filter(|(e, faded)| !faded || gone.contains(&e.id)).count();
                shell.playlists.add_at(id, detail.name.clone(), vec![list[n].0.track_id], Some(at));
            }
            self.removed.retain(|(_, e)| !gone.contains(&e.id));
            self.table.clear_marks();
        }
        // Keys for your own playlist (outside text fields).
        if shown.remove && !detail.mine {
            shell.playlists.notice = Some(("Only its owner can take tracks out of a playlist".into(), Instant::now()));
        }
        if detail.mine && !ui.ctx().egui_wants_keyboard_input() {
            let (delete, up, down, rename) = ui.input_mut(|i| {
                (
                    i.consume_key(Modifiers::NONE, Key::Delete),
                    i.consume_key(Modifiers::COMMAND, Key::ArrowUp),
                    i.consume_key(Modifiers::COMMAND, Key::ArrowDown),
                    i.consume_key(Modifiers::NONE, Key::F2),
                )
            });
            let remove = delete || shown.remove;
            // (Taking tracks out and moving them need the server: adding doesn't.)
            let (remove, up, down, rename) = if (remove || up || down || rename) && !shell.needs_server("changing a playlist's tracks") {
                (false, false, false, false)
            } else {
                (remove, up, down, rename)
            };
            if remove {
                // The marked entries (just the copy marked of a track in it twice), or the selected one.
                let marked = self.table.marked_rows(catalog, &rows);
                let chosen: Vec<usize> = if !marked.is_empty() { marked } else { shown.selected.into_iter().collect() };
                let any_rule = chosen.iter().any(|&row| !faded[row] && entries[row].is_none());
                let out: Vec<usize> = chosen.into_iter().filter(|&row| !faded[row] && entries[row].is_some()).collect();
                if !out.is_empty() {
                    shell.playlists.remove(id, out.iter().filter_map(|&row| entries[row]).collect());
                    self.removed.extend(out.iter().filter_map(|&row| places[row].map(|p| (p, list[p].0.clone()))));
                    self.table.clear_marks();
                } else if any_rule {
                    shell.playlists.notice = Some(("That track comes from a rule — exclude it in Rules…".into(), Instant::now()));
                }
            }
            if let Some(row) = shown.selected {
                let by: isize = if up { -1 } else if down { 1 } else { 0 };
                if by != 0 && !self.removed.is_empty() {
                    shell.playlists.notice = Some(("Not while the tracks just taken out are shown: open the playlist again".into(), Instant::now()));
                } else if by != 0 && !shown.in_own_order {
                    shell.playlists.notice = Some(("To move tracks, sort by # and clear the filter".into(), Instant::now()));
                } else if by != 0 && entries[row].is_none() {
                    shell.playlists.notice = Some(("Rule-matched tracks can't be reordered manually".into(), Instant::now()));
                } else if by != 0
                    && (row as isize + by) >= 0
                    && ((row as isize + by) as usize) < entries.len()
                    && entries[(row as isize + by) as usize].is_some()
                    && let Some(entry_id) = entries[row]
                {
                    shell.playlists.move_entry(id, entry_id, by);
                    self.table.select((row as isize + by) as usize);
                }
            }
            if rename {
                shell.act(Action::RenamePlaylist(id));
            }
        }
        if tracks.is_empty() {
            let empty_msg = if active_rules.is_empty() {
                "Select a track anywhere and press p to add it here, or click Rules… to make it automatic"
            } else {
                "No tracks match these rules yet"
            };
            ui.label(RichText::new(empty_msg).color(P.faint));
        }
    }

    fn history_panel(&mut self, ui: &mut egui::Ui, shell: &mut Shell, id: Uuid, mine: bool) {
        let Some(log) = shell.playlists.log(id).map(<[_]>::to_vec) else {
            ui.label(RichText::new("Loading the history…").color(P.muted));
            return;
        };
        egui::Frame::NONE.fill(P.surface).corner_radius(10).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if log.is_empty() {
                ui.label(RichText::new("No changes yet").color(P.muted));
            }
            egui::ScrollArea::vertical().max_height(180.0).id_salt("playlist-history").show(ui, |ui| {
                for entry in &log {
                    ui.horizontal(|ui| {
                        let when = entry.at.get(..16).unwrap_or(&entry.at).replace('T', " ");
                        ui.label(RichText::new(when).font(font(12.0, medium())).color(P.faint));
                        let color = if entry.undone_at.is_some() { P.faint } else { P.text };
                        let mut text = entry.describe();
                        if let Some(by) = &entry.by {
                            text.push_str(&format!(" · {by}"));
                        }
                        if entry.undone_at.is_some() {
                            text.push_str(" · undone");
                        }
                        ui.label(RichText::new(text).color(color));
                        if mine && entry.undoable() && ui.add(egui::Button::new(RichText::new("Undo").color(P.accent)).frame(false)).clicked() && shell.needs_server("undoing") {
                            shell.playlists.undo(id, entry.id);
                        }
                    });
                }
            });
        });
    }
}

/// The starred tracks and when each was starred: starred in this session first
/// (newest first, "today"), then by when they were starred (newest first).
fn liked(shell: &Shell, catalog: &Catalog) -> (Vec<u32>, Vec<String>) {
    let mut tracks = Vec::new();
    let mut starred = Vec::new();
    for (id, now) in shell.marks.changed_stars() {
        let was = catalog.annotations.get(&id).is_some_and(|a| a.starred_at.is_some());
        if let (true, false, Some(t)) = (now, was, catalog.track_index(id)) {
            tracks.push(t);
            // Sorts after any date, so newest first.
            starred.push("today".to_string());
        }
    }
    let mut earlier: Vec<(&str, u32)> = catalog
        .annotations
        .values()
        .filter(|a| a.kind == "track")
        .filter_map(|a| Some((a.starred_at.as_deref()?, catalog.track_index(a.id)?)))
        // Unstarred in this session: gone.
        .filter(|(_, t)| shell.mark(catalog.track_at(*t).id()).starred)
        .collect();
    earlier.sort_by(|a, b| b.0.cmp(a.0));
    for (at, t) in earlier {
        tracks.push(t);
        starred.push(at.to_string());
    }
    (tracks, starred)
}

/// A number that changes when the rows do (for the table to sort and filter again).
fn version<T: Hash>(generation: u64, rows: &[T]) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    generation.hash(&mut hasher);
    rows.hash(&mut hasher);
    hasher.finish()
}

fn header(ui: &mut egui::Ui, kind: &str, title: &str, facts: &str) {
    ui.label(RichText::new(kind).font(font(11.0, semibold())).color(P.accent));
    ui.label(RichText::new(title).font(font(40.0, bold())));
    ui.label(RichText::new(facts).font(font(14.0, medium())).color(P.muted));
    ui.add_space(12.0);
}
