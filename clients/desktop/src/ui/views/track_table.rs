//! The table of tracks every track list uses: all tracks, playlists, Liked songs, an
//! album's tracks, an artist's. Each list says which columns it can have (and which show
//! to start with); right-click a column's name to show or hide the others (kept per kind
//! of list). Click a column's name to sort by it (again: reversed); type to filter
//! (title, artists, album), where the list has a filter. Only the rows on screen are
//! drawn, so 185k tracks scroll like 100.
//!
//! On an album: the track number, as disc-track ("2-5") when any track is on a disc
//! other than the first, with a row naming each disc between them (in the album's own
//! order); the artist only where it isn't the album's.
//!
//! Keys: arrows or jk move, Enter plays from there (in the order shown), `s` stars, `+`/`-`
//! rate, `p` adds to a playlist, `q` queues, `/` filters (with tracks marked, `s`, `+`/`-`,
//! `p`, Shift+P (out of a playlist) and `q` are for the marked ones). A playlist's page adds its own keys, using
//! `Shown::selected`.
//!
//! Marking many, in any mode: `x` or Ctrl+click marks or unmarks one; Shift+click or
//! Shift+↑/↓ a range from the row the cursor is on; Ctrl+A marks everything shown; Esc
//! clears. The box in front of each row shows them (in listen mode only while tracks are
//! marked). Marks are kept by track, so sorting and filtering don't lose them. Ctrl+E (or
//! the button) opens the change for all of them, in a popup (see `edit::editor`). In edit
//! mode, Ctrl+M with two marked compares them side by side, to merge (see `merge`), in a
//! popup too. (All of it is `marking`'s, shared with Review's list.)

use std::collections::HashMap;
use std::time::Duration;

use eframe::egui::{self, Label, RichText, Sense, Vec2};
use egui_extras::{Column as Width, TableBuilder};
use uuid::Uuid;

use crate::catalog::index::{TrackRows, TrackSort};
use crate::catalog::marks::Kind;
use crate::catalog::Catalog;
use crate::playback::PlayerView;
use crate::ui::edit::track_order::Place;
use crate::ui::theme::{font, medium, semibold, PALETTE as P};
use crate::ui::{playing_track, thousands, widgets, Action, Shell};

/// A row's height (rows touch: the space between them is inside it, see `show`).
pub const ROW: f32 = 42.0;

/// A column a list can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    /// The row's place in the list's own order (a playlist's).
    Position,
    /// The track's number on the album (an album's list).
    Number,
    Cover,
    Title,
    Artist,
    Album,
    Released,
    Plays,
    Format,
    /// Whether its file is an original file (an og file): the OG badge.
    Og,
    Length,
    /// When it was added (to the playlist; starred, for Liked songs).
    Added,
}

impl Column {
    /// Its name in the settings (where the columns shown are kept).
    fn key(self) -> &'static str {
        match self {
            Column::Position => "position",
            Column::Number => "number",
            Column::Cover => "cover",
            Column::Title => "title",
            Column::Artist => "artist",
            Column::Album => "album",
            Column::Released => "released",
            Column::Plays => "plays",
            Column::Format => "format",
            Column::Og => "og",
            Column::Length => "length",
            Column::Added => "added",
        }
    }

    fn name(self, options: &Options) -> &'static str {
        match self {
            Column::Position | Column::Number => "#",
            Column::Cover => "",
            Column::Title => "Title",
            Column::Artist => "Artist",
            Column::Album => "Album",
            Column::Released => "Released",
            Column::Plays => "Plays",
            Column::Format => "Format",
            Column::Og => "OG",
            Column::Length => "Length",
            Column::Added => options.added.unwrap_or("Added"),
        }
    }

    /// Its name in the show/hide menu.
    fn menu_name(self, options: &Options) -> &'static str {
        match self {
            Column::Position => "Position",
            Column::Number => "Track number",
            Column::Cover => "Cover",
            Column::Og => "Original file (OG)",
            other => other.name(options),
        }
    }

    fn sort(self) -> Option<TrackSort> {
        match self {
            Column::Position | Column::Number => Some(TrackSort::Natural),
            Column::Cover | Column::Format => None,
            Column::Title => Some(TrackSort::Title),
            Column::Artist => Some(TrackSort::Artist),
            Column::Album => Some(TrackSort::Album),
            Column::Released => Some(TrackSort::Year),
            Column::Plays => Some(TrackSort::Plays),
            Column::Length => Some(TrackSort::Length),
            Column::Og => Some(TrackSort::Og),
            Column::Added => Some(TrackSort::Added),
        }
    }

    /// Fixed width in points for non-flexible columns.
    fn fixed_width(self) -> f32 {
        match self {
            Column::Position => 40.0,
            Column::Number => 48.0,
            Column::Cover => 36.0,
            Column::Released => 104.0,
            Column::Plays => 44.0,
            Column::Format => 52.0,
            Column::Og => 40.0,
            Column::Length => 56.0,
            Column::Added => 96.0,
            Column::Title | Column::Artist | Column::Album => 0.0,
        }
    }

    /// Relative share of remaining horizontal space for flexible text columns.
    fn flex_weight(self) -> f32 {
        match self {
            Column::Title => 0.42,
            Column::Artist => 0.30,
            Column::Album => 0.28,
            _ => 0.0,
        }
    }

    /// Minimum width in points for flexible text columns.
    fn flex_min(self) -> f32 {
        match self {
            Column::Title => 180.0,
            Column::Artist => 140.0,
            Column::Album => 130.0,
            _ => 0.0,
        }
    }
}

/// What a list is.
pub struct Options<'a> {
    /// Which kind of list (the columns shown are kept under it): "tracks", "playlist"…
    pub key: &'static str,
    /// The columns it can have, in order, and whether each shows to start with.
    pub columns: &'static [(Column, bool)],
    /// The Added column's name ("Added", "Starred").
    pub added: Option<&'static str>,
    /// A filter field, with this hint (None: none).
    pub filter_hint: Option<&'static str>,
    /// An album's list: the album and its artists (for numbers, discs, and the artist
    /// column showing only other ones).
    pub album: Option<(Uuid, &'a str)>,
    /// On an album: tracks moved, their places as they're to be (not in the library yet),
    /// shown in place of theirs (in the accent colour).
    pub places: Option<&'a HashMap<Uuid, Place>>,
    /// It takes the keys (arrows, Enter, marking…): on a page with several tables, only
    /// the one in use does.
    pub keys: bool,
    /// It scrolls on its own (in the room it's given). Off: it's as tall as its rows, for
    /// a page that scrolls as a whole (a table scrolling inside a scrolling page catches
    /// the wheel, and the page can't be scrolled past it). Only the rows on screen are
    /// drawn either way.
    pub scroll: bool,
}

/// What the table reports back.
pub struct Shown {
    /// The selected row (a position in the rows given), if any.
    pub selected: Option<usize>,
    /// The rows are shown in their own order, unfiltered (moving one makes sense).
    pub in_own_order: bool,
    /// A row was clicked (on a page with several tables, it becomes the one in use).
    pub clicked: bool,
    /// Shift+P on a playlist's page: the page takes the tracks out (the marked ones, or
    /// the selected one). Elsewhere the table asks which playlist to take them out of.
    pub remove: bool,
    /// `p` on faded rows (taken out, unstarred): the rows (of those given) to bring back.
    pub restore: Vec<usize>,
}

/// A row of the table: a track (its place in `order`), or a disc's name before its
/// tracks (an album's, in its own order).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Line {
    Track(usize),
    Disc(i16),
}

pub struct TrackTable {
    filter: String,
    filter_pins: super::FilterPins,
    sort: TrackSort,
    descending: bool,
    random_seed: u64,
    /// The rows shown, in order (positions in the rows given).
    order: Vec<usize>,
    /// The table's lines: `order`, with disc names between discs where they show.
    lines: Vec<Line>,
    /// For each row (of the rows given): which of its track's rows it is (0: the first).
    copies: Vec<u32>,
    /// What `order` was made from (the caller's version of the rows).
    made_for: Option<u64>,
    selected: usize,
    scroll_to: Option<usize>,
    /// A track to select once the rows are made again (it moved).
    select_id: Option<Uuid>,
    /// Marked tracks and the tools for them (Ctrl+E on the selected track with nothing
    /// marked).
    marking: super::marking::Marking,
    /// Tracks were marked last frame (the boxes show; they animate in when this turns on).
    had_marks: bool,
    /// Ordered row keys as last rendered (debug harness marking).
    #[cfg(debug_assertions)]
    last_keys: Vec<super::marking::Key>,
}

/// In the rows' own order.
impl Default for TrackTable {
    fn default() -> Self {
        TrackTable::new(TrackSort::Natural)
    }
}

impl TrackTable {
    pub fn new(sort: TrackSort) -> TrackTable {
        let random_seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
            .max(1);
        TrackTable {
            filter: String::new(),
            filter_pins: super::FilterPins::default(),
            sort,
            descending: false,
            random_seed,
            order: Vec::new(),
            lines: Vec::new(),
            copies: Vec::new(),
            made_for: None,
            selected: 0,
            scroll_to: None,
            select_id: None,
            marking: Default::default(),
            had_marks: false,
            #[cfg(debug_assertions)]
            last_keys: Vec::new(),
        }
    }

    /// The filter set to `text` (the rows follow at once).
    pub fn set_filter(&mut self, text: &str) {
        self.filter = text.to_string();
        self.made_for = None;
    }

    /// Tracks are marked (Esc clears them).
    pub fn has_marks(&self) -> bool {
        !self.marking.is_empty()
    }

    /// The marked tracks' popup is open (it takes the keys).
    pub fn popup_open(&self) -> bool {
        self.marking.popup_open()
    }

    /// Ctrl+M is the table's (merging the marked tracks) rather than the page's (merging
    /// the album or artist itself): in edit mode, with tracks marked or the popup open.
    pub fn takes_ctrl_m(&self, shell: &Shell) -> bool {
        shell.edit_mode && self.marking.takes_ctrl_m()
    }

    /// How many rows are shown (after the filter).
    pub fn shown(&self) -> usize {
        self.order.len()
    }

    /// The tracks shown, in order (for a Play button).
    pub fn tracks(&self, rows: &TrackRows) -> Vec<u32> {
        self.order.iter().map(|&r| rows.track(r)).collect()
    }

    /// Selects the shown row `n`.
    pub fn select(&mut self, n: usize) {
        self.selected = n;
        self.marking.cursor_at(n);
        self.scroll_to = Some(n);
    }

    /// Selects this track wherever it's shown, once the rows are made again (if it's shown:
    /// a filter can leave it out).
    pub fn select_track(&mut self, id: Uuid) {
        self.select_id = Some(id);
    }

    /// The change popup for these tracks: one alone (a quick fix), or several marked.
    pub fn edit_tracks(&mut self, ids: Vec<Uuid>) {
        self.marking.edit(ids);
    }

    /// The columns shown: the user's choice for this kind of list, else the list's own.
    fn columns(shell: &Shell, options: &Options) -> Vec<Column> {
        match shell.settings.table_columns.get(options.key) {
            Some(keys) => options.columns.iter().map(|(c, _)| *c).filter(|c| *c == Column::Title || keys.iter().any(|k| k == c.key())).collect(),
            None => options.columns.iter().filter(|(_, on)| *on).map(|(c, _)| *c).collect(),
        }
    }

    /// `version`: changes whenever the rows do (a new catalog, a changed playlist).
    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        shell: &mut Shell,
        catalog: &Catalog,
        rows: &TrackRows,
        version: u64,
        player: &PlayerView,
        options: &Options,
    ) -> Shown {
        let ctx = ui.ctx().clone();
        let mut remake = self.made_for != Some(version);
        if let Some(hint) = options.filter_hint {
            ui.horizontal(|ui| {
                if super::filter_with_pins(ui, catalog, &mut self.filter, &mut self.filter_pins, hint) {
                    remake = true;
                    self.selected = 0;
                    self.scroll_to = Some(0);
                }
                let active_sort = crate::catalog::query::Query::parse(&self.filter).sort_override().map(|(s, _)| s).unwrap_or(self.sort);
                if active_sort == TrackSort::Random && widgets::chip(ui, "Reshuffle", false) {
                    self.random_seed = self.random_seed.wrapping_add(1);
                    remake = true;
                    self.selected = 0;
                    self.scroll_to = Some(0);
                }
            });
            ui.add_space(10.0);
        }
        if remake {
            self.remake(catalog, rows, version, options);
        }
        if let Some(id) = self.select_id.take()
            && let Some(n) = self.order.iter().position(|&r| catalog.track_at(rows.track(r)).id() == id)
        {
            self.selected = n;
            self.scroll_to = Some(n);
            self.marking.cursor_at(n);
        }

        // ---- Marking ----
        let order = &self.order;
        let copies = &self.copies;
        let id_at = |n: usize| order.get(n).map(|&row| (catalog.track_at(rows.track(row)).id(), copies[row]));
        if !shell.edit_mode {
            self.marking.close_popups();
        }
        self.marking.popups(&ctx, shell, player, order.len(), id_at, options.album.map(|a| a.0));
        let typing = ctx.egui_wants_keyboard_input();
        // Ctrl+E with nothing marked: the popup for the selected track alone, a quick fix.
        if options.keys && !self.marking.popup_open() && !typing && !shell.palette_open && self.marking.is_empty() && shell.account.can("edit_metadata") {
            let id = id_at(self.selected);
            if let Some(id) = id
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::E))
                && shell.needs_server("editing")
            {
                self.marking.open_quick(id.0);
            }
        }
        if options.keys {
            self.marking.keys(&ctx, shell, self.selected, order.len(), id_at);
        }
        self.marking.bar(ui, shell, catalog, order.len(), id_at, options.key);
        let popup = self.marking.popup_open();
        // The marks' boxes: in edit mode, and in listen mode while tracks are marked.
        // The column slides open and shut (the rows slide with it).
        let boxes_open = widgets::glide(&ctx, egui::Id::unique(("mark-column", options.key)), if shell.edit_mode || !self.marking.is_empty() { 1.0 } else { 0.0 }, 0.18);
        let boxes = boxes_open > 0.0;
        if !self.marking.is_empty() && !self.had_marks {
            self.marking.boxes_appear(&ctx);
        }
        self.had_marks = !self.marking.is_empty();

        // ---- Keys for the row under the cursor ----
        // (At most a window's worth: in a page that scrolls, the room below is endless.)
        let visible = ((ui.available_height().min(ctx.content_rect().height()) / ROW) as usize).max(1);
        let before = self.selected;
        // (The popup takes the keys while it's open.)
        let len = if popup || !options.keys { 0 } else { self.order.len() };
        let moved = widgets::move_selection(&ctx, &mut self.selected, len, 1, visible);
        let order = &self.order;
        let copies = &self.copies;
        let id_at = |n: usize| order.get(n).map(|&row| (catalog.track_at(rows.track(row)).id(), copies[row]));
        if moved.moved {
            self.scroll_to = Some(self.selected);
            // Shift+↑/↓: a range from where it starts; a plain move is where ranges start.
            if ctx.input(|i| i.modifiers.shift) {
                self.marking.range_to(before, self.selected, id_at);
            } else {
                self.marking.cursor_at(self.selected);
            }
        }
        // Shift+P: out of a playlist. A playlist's page does it itself.
        let own_page = matches!(options.key, "playlist" | "liked");
        // `p` on faded rows brings them back instead of adding them to a playlist.
        let mut restore: Vec<usize> = Vec::new();
        if moved.add && rows.faded.is_some() {
            let targets: Vec<usize> = if self.marking.is_empty() { self.order.get(self.selected).copied().into_iter().collect() } else { self.marked_rows(catalog, rows) };
            restore = targets.into_iter().filter(|&r| rows.is_faded(r)).collect();
        }
        let add = moved.add && restore.is_empty();
        if moved.remove && !own_page {
            let tracks = if self.marking.is_empty() {
                self.order.get(self.selected).map(|&row| catalog.track_at(rows.track(row)).id()).into_iter().collect()
            } else {
                self.marking.ordered(order.len(), id_at)
            };
            shell.act(Action::RemoveFromPlaylist(tracks));
        }
        // With tracks marked, the keys for a track are for the marked ones.
        if !self.marking.is_empty() {
            if moved.star {
                self.marking.star(shell);
            }
            if add {
                self.marking.add(shell, order.len(), id_at);
            }
            if let Some(next) = moved.queue {
                self.marking.queue(shell, catalog, next, order.len(), id_at);
            }
        } else if let Some(&row) = self.order.get(self.selected) {
            let id = catalog.track_at(rows.track(row)).id();
            if moved.star {
                shell.act(Action::ToggleStar(Kind::Track, id));
            }
            if add {
                shell.act(Action::AddToPlaylist(vec![id]));
            }
            if let Some(next) = moved.queue {
                shell.act(Action::Enqueue { tracks: vec![rows.track(row)], next });
            }
        }
        if let Some(&row) = self.order.get(self.selected) {
            let id = catalog.track_at(rows.track(row)).id();
            if moved.info {
                shell.act(Action::Go(crate::ui::Page::Track(id)));
            }
            if moved.enter {
                self.play_from(shell, rows, self.selected);
            }
        }

        // ---- Empty state (rendered before TableBuilder consumes the full viewport height) ----
        if self.order.is_empty() {
            ui.add_space(12.0);
            ui.label(RichText::new(if self.filter.is_empty() { "No tracks" } else { "Nothing matches the filter" }).color(P.muted));
            return Shown {
                selected: None,
                in_own_order: self.sort == TrackSort::Natural && !self.descending && self.filter.trim().is_empty(),
                clicked: false,
                remove: false,
                restore: Vec::new(),
            };
        }

        // ---- The table ----
        let columns = TrackTable::columns(shell, options);
        let playing = playing_track(player);
        // On an album: numbers as disc-track when any track is on another disc.
        let numbers = options.album.map(|(album, _)| AlbumNumbers::new(catalog, rows, album, options.places));
        // Its own id (by the kind of list): tables side by side don't share a scroll.
        // No gap between rows (it's in `ROW`): the row's background is painted half a gap
        // past each side, and the first row's top half would be cut off by the table's top.
        let spacing = ui.spacing().item_spacing.y;
        let col_gap = ui.spacing().item_spacing.x;
        let available_width = ui.available_width();
        ui.spacing_mut().item_spacing.y = 0.0;
        // Each cell's contents centred on the row's height.
        let mut builder = TableBuilder::new(ui)
            .id_salt(options.key)
            .sense(Sense::click())
            .animate_scrolling(false)
            .vscroll(options.scroll)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center));
        if !options.scroll {
            // All of it: its height isn't capped (the page around it scrolls).
            builder = builder.max_scroll_height(f32::INFINITY);
        }
        // The marks' boxes are in the first column's cell, which is that much wider (not a
        // column of their own: the gap between columns would jump when it goes).
        let box_room = 30.0 * boxes_open;
        // Scale Title, Artist and Album proportionally with available width so wide screens
        // (e.g. 4K) don't dump all extra room into Title while narrow ones still fit.
        let gaps = col_gap * columns.len().saturating_sub(1) as f32;
        let fixed_sum: f32 = columns
            .iter()
            .enumerate()
            .map(|(n, c)| c.fixed_width() + if n == 0 && c.flex_weight() == 0.0 { box_room } else { 0.0 })
            .sum();
        let flex_total = (available_width - fixed_sum - gaps).max(0.0);
        let flex_weights: f32 = columns.iter().map(|c| c.flex_weight()).sum();
        for (n, c) in columns.iter().enumerate() {
            let extra = if n == 0 { box_room } else { 0.0 };
            let width = match c {
                Column::Title => Width::remainder().at_least(c.flex_min() + extra).clip(true),
                Column::Artist | Column::Album => {
                    let share = if flex_weights > 0.0 { flex_total * (c.flex_weight() / flex_weights) } else { c.flex_min() };
                    Width::exact(share.max(c.flex_min()) + extra).clip(true)
                }
                _ => Width::exact(c.fixed_width() + extra),
            };
            builder = builder.column(width);
        }
        if let Some(row) = self.scroll_to.take() {
            let line = self.lines.iter().position(|l| *l == Line::Track(row)).unwrap_or(row);
            builder = builder.scroll_to_row(line, None);
        }

        let sort_override = crate::catalog::query::Query::parse(&self.filter).sort_override();
        let (display_sort, display_desc) = sort_override.unwrap_or((self.sort, self.descending));
        let mut sort_by = None;
        let mut shown_columns_changed: Option<Vec<Column>> = None;
        let (mut clicked, mut double, mut boxed) = (None, None, None);
        builder
            // 2 px more than the labels need: a little air above the first row.
            .header(28.0, |mut header| {
                for (idx, c) in columns.iter().enumerate() {
                    let (_, response) = header.col(|ui| {
                        if idx == 0 {
                            ui.add_space(box_room);
                        }
                        let name = c.name(options);
                        let Some(sort) = c.sort() else {
                            ui.label(RichText::new(name).font(font(12.0, semibold())).color(P.faint));
                            return;
                        };
                        let active = display_sort == sort;
                        let arrow = if !active { "" } else if display_desc { " ↑" } else { " ↓" };
                        let color = if active { P.accent } else { P.faint };
                        let label = ui.add(Label::new(RichText::new(format!("{name}{arrow}")).font(font(12.0, semibold())).color(color)).sense(Sense::click()));
                        let label = if sort_override.is_some() {
                            label.on_hover_text("Sorted by sort: in filter — click to switch")
                        } else {
                            label
                        };
                        if label.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            sort_by = Some(sort);
                        }
                    });
                    // Right-click: which columns show.
                    response.context_menu(|ui| {
                        ui.label(RichText::new("Columns").color(P.faint));
                        for (candidate, _) in options.columns {
                            if *candidate == Column::Title {
                                continue;
                            }
                            let mut on = columns.contains(candidate);
                            if ui.checkbox(&mut on, candidate.menu_name(options)).changed() {
                                let mut next: Vec<Column> = columns.clone();
                                if on {
                                    next.push(*candidate);
                                } else {
                                    next.retain(|c| c != candidate);
                                }
                                shown_columns_changed = Some(next);
                            }
                        }
                    });
                }
            })
            .body(|body| {
                // Offline: what isn't on this computer can't play, and is dimmed.
                let here = shell.controller.on_disk.get();
                body.rows(ROW, self.lines.len(), |mut row| {
                    let line = self.lines[row.index()];
                    let n = match line {
                        Line::Track(n) => n,
                        Line::Disc(disc) => {
                            // A disc's name, across the row (drawn unclipped from the first cell).
                            row.col(|ui| {
                                let painter = ui.ctx().layer_painter(ui.layer_id());
                                let at = ui.max_rect().left_center() + Vec2::new(2.0, 4.0);
                                painter.text(at, egui::Align2::LEFT_CENTER, format!("Disc {disc}"), font(12.5, semibold()), P.muted);
                            });
                            for _ in columns.iter().skip(1) {
                                row.col(|_| {});
                            }
                            return;
                        }
                    };
                    let at = self.order[n];
                    let t = catalog.track_at(rows.track(at));
                    row.set_selected(n == self.selected);
                    let marked = self.marking.contains(&(t.id(), self.copies[at]));
                    let color = if playing == Some(t.id()) { P.accent } else { P.text };
                    let away = !acetate_core::playback::on_disk::has(here.as_deref(), t.sha256_bytes());
                    for (idx, c) in columns.iter().enumerate() {
                        row.col(|ui| {
                            if away || rows.is_faded(at) {
                                ui.multiply_opacity(0.35);
                            }
                            // The mark's box, in front of the first column: a click (un)marks the row.
                            if idx == 0 && boxes {
                                // (No gap after it, the content's place is the header's: it'd jump at the end.)
                                let gap = std::mem::take(&mut ui.spacing_mut().item_spacing.x);
                                let (room, response) = ui.allocate_exact_size(Vec2::new(box_room, 18.0), Sense::click());
                                ui.spacing_mut().item_spacing.x = gap;
                                let rect = egui::Rect::from_min_size(room.min + Vec2::new(2.0, 0.0), Vec2::splat(18.0));
                                super::marking::paint_box(&ui.painter().with_clip_rect(room), (t.id(), self.copies[at]), rect, marked, response.hovered());
                                if response.on_hover_text("Mark (x)").clicked() {
                                    boxed = Some(n);
                                }
                            }
                            match c {
                            Column::Position => {
                                ui.label(RichText::new((n + 1).to_string()).font(font(12.5, medium())).color(P.faint));
                            }
                            Column::Number => {
                                let text = numbers.as_ref().map(|nb| nb.label(t)).unwrap_or_default();
                                // Moved, not in the library yet: in the accent colour.
                                let moved = numbers.as_ref().is_some_and(|nb| nb.moved(t));
                                ui.label(RichText::new(text).font(font(12.5, medium())).color(if moved { P.accent } else { P.faint }));
                            }
                            Column::Cover => {
                                // Centred in the whole cell (not at its top left, where the
                                // cell's edge and the table's top cut it off).
                                let cell = ui.available_rect_before_wrap();
                                ui.allocate_rect(cell, Sense::hover());
                                let rect = egui::Rect::from_center_size(cell.center(), Vec2::splat(28.0));
                                shell.cover(ui, t.cover(), t.id(), rect, 4, 0.0);
                                shell.cover_preview(ui, t.cover(), t.id(), rect);
                                if playing == Some(t.id()) && player.playing {
                                    ui.painter().rect_filled(rect, 4, egui::Color32::from_black_alpha(150));
                                    widgets::equalizer(ui.painter(), rect.center(), ctx.input(|i| i.time) as f32, !player.paused);
                                    if !player.paused {
                                        ctx.request_repaint();
                                    }
                                }
                                // An original file's track: an amber edge (inside the cover,
                                // so nothing clips it).
                                if t.original_filename().is_some() {
                                    widgets::og_edge(ui.painter(), rect, 4, 1.5);
                                }
                            }
                            Column::Title => {
                                // The star on the title's line, not above it.
                                ui.horizontal(|ui| {
                                    // Pops in when starred and shrinks away when unstarred (a row's first
                                    // sight starts at its state: scrolling doesn't animate).
                                    let starred = shell.mark(t.id()).starred;
                                    let on = ctx.animate_bool_with_time(egui::Id::unique(("row-star", t.id())), starred, 0.18);
                                    if on > 0.0 {
                                        // The gap to the title shrinks with the star (not all at once).
                                        let gap = ui.spacing().item_spacing.x;
                                        ui.spacing_mut().item_spacing.x = 0.0;
                                        let (rect, _) = ui.allocate_exact_size(Vec2::new((14.0 + gap) * on, 14.0), Sense::hover());
                                        ui.spacing_mut().item_spacing.x = gap;
                                        let pop = if starred { 1.0 + (on * std::f32::consts::PI).sin() * 0.45 } else { on };
                                        widgets::draw_star(ui.painter(), egui::pos2(rect.left() + 7.0 * on, rect.center().y), 5.5 * pop, P.accent.gamma_multiply(on));
                                    }
                                    let title = super::track_title(t.title());
                                    let clicked = match &t.original_filename() {
                                        Some(name) => widgets::og_link(ui, title, font(13.5, medium()), name),
                                        None => widgets::link(ui, title, font(13.5, medium()), color),
                                    };
                                    if clicked {
                                        shell.act(Action::Go(crate::ui::Page::Track(t.id())));
                                    }
                                });
                            }
                            Column::Artist => {
                                // On an album: only artists other than the album's.
                                let same = options.album.is_some_and(|(_, artist)| artist == t.artist_display());
                                if !same {
                                    ui.horizontal(|ui| {
                                        super::artist_links(ui, shell, catalog, t.credits(), t.artist_display(), font(13.0, medium()), P.muted);
                                    });
                                }
                            }
                            Column::Album => {
                                if let Some(album) = catalog.main_album(t)
                                    && widgets::link(ui, album.title(), font(13.0, medium()), P.muted)
                                {
                                    shell.act(Action::Go(crate::ui::Page::Album(album.id())));
                                }
                            }
                            Column::Released => {
                                ui.label(RichText::new(t.release_date().unwrap_or("")).color(P.faint));
                            }
                            Column::Plays => {
                                let plays = shell.mark(t.id()).play_count;
                                let text = if plays > 0 { thousands(plays as usize) } else { String::new() };
                                ui.label(RichText::new(text).color(P.faint));
                            }
                            Column::Format => {
                                let (shown, original) = short_format(t.codec().unwrap_or(""));
                                let label = ui.label(RichText::new(shown).color(P.faint).small());
                                if let Some(original) = original {
                                    label.on_hover_text(original);
                                }
                            }
                            Column::Og => {
                                let cell = ui.available_rect_before_wrap();
                                let response = ui.allocate_rect(cell, Sense::hover());
                                if let Some(name) = &t.original_filename() {
                                    widgets::og_badge(ui.painter(), cell.left_center() + Vec2::new(4.0, 0.0), 15.0);
                                    response.on_hover_text(format!("Original file · {name}"));
                                }
                            }
                            Column::Length => {
                                ui.label(RichText::new(widgets::length(t.duration_ms())).color(P.muted));
                            }
                            Column::Added => {
                                let added = rows.added.and_then(|a| a.get(at)).map(|a| a.get(..10).unwrap_or(a)).unwrap_or("");
                                ui.label(RichText::new(added).color(P.faint));
                            }
                            }
                        });
                    }
                    let response = row.response();
                    let track = catalog.track_at(rows.track(self.order[n]));
                    widgets::item_menu(&response, shell, crate::links::Target::Track(track.id()), track.cover());
                    if response.double_clicked() {
                        double = Some(n);
                    } else if response.clicked() {
                        clicked = Some(n);
                    }
                });
            });
        ui.spacing_mut().item_spacing.y = spacing;

        if let Some(next) = shown_columns_changed {
            shell.settings.table_columns.insert(options.key.to_string(), next.iter().map(|c| c.key().to_string()).collect());
            shell.settings.save(&shell.data_dir);
        }
        if let Some(sort) = sort_by {
            if sort_override.is_some() {
                self.filter = strip_sort_terms(&self.filter);
                self.sort = sort;
                self.descending = false;
            } else if self.sort == sort {
                self.descending = !self.descending;
            } else {
                self.sort = sort;
                self.descending = false;
            }
            self.selected = 0;
            self.scroll_to = Some(0);
            self.remake(catalog, rows, version, options);
            ctx.request_repaint();
        }
        let modifiers = ctx.input(|i| i.modifiers);
        let order = &self.order;
        let copies = &self.copies;
        let id_at = |n: usize| order.get(n).map(|&row| (catalog.track_at(rows.track(row)).id(), copies[row]));
        if let Some(n) = boxed {
            self.marking.toggle(n, id_at);
            self.selected = n;
        } else if let Some(n) = clicked {
            self.marking.click(n, self.selected, modifiers, id_at);
            self.selected = n;
        }
        if let Some(n) = double {
            self.selected = n;
            self.play_from(shell, rows, n);
        }
        // Ctrl+L on a list: the selected track's link.
        if options.keys
            && let Some(&row) = self.order.get(self.selected)
        {
            shell.list_target = Some(crate::links::Target::Track(catalog.track_at(rows.track(row)).id()));
        }
        Shown {
            selected: self.order.get(self.selected).copied(),
            in_own_order: self.sort == TrackSort::Natural && !self.descending && self.filter.trim().is_empty(),
            clicked: clicked.is_some() || double.is_some() || boxed.is_some(),
            remove: moved.remove && own_page,
            restore,
        }
    }

    /// The marked rows, as the rows given have them (a track twice in them is marked at one
    /// of its rows, or both), in the order shown.
    pub fn marked_rows(&self, catalog: &Catalog, rows: &TrackRows) -> Vec<usize> {
        let (order, copies) = (&self.order, &self.copies);
        let shown = self.marking.marked_rows(order.len(), |n| order.get(n).map(|&row| (catalog.track_at(rows.track(row)).id(), copies[row])));
        shown.into_iter().map(|n| order[n]).collect()
    }

    /// Unmarks everything.
    pub fn clear_marks(&mut self) {
        self.marking.clear();
    }

    #[cfg(debug_assertions)]
    pub fn marked_count(&self) -> usize {
        self.marking.count()
    }

    #[cfg(debug_assertions)]
    pub fn mark_clear(&mut self) {
        self.marking.clear();
    }

    #[cfg(debug_assertions)]
    pub fn mark_all(&mut self) -> usize {
        let keys = self.last_keys.clone();
        let n = keys.len();
        self.marking.set_keys(keys);
        n
    }

    #[cfg(debug_assertions)]
    pub fn mark_indices(&mut self, indices: &[usize]) -> Result<usize, String> {
        let mut keys = Vec::with_capacity(indices.len());
        for &i in indices {
            let Some(&key) = self.last_keys.get(i) else {
                return Err(format!("row index {i} out of range (table has {} rows)", self.last_keys.len()));
            };
            keys.push(key);
        }
        let n = keys.len();
        self.marking.set_keys(keys);
        Ok(n)
    }

    #[cfg(debug_assertions)]
    pub fn mark_ids(&mut self, ids: &[Uuid]) -> usize {
        let keys: Vec<super::marking::Key> = ids
            .iter()
            .map(|&id| self.last_keys.iter().copied().find(|k| k.0 == id).unwrap_or((id, 0)))
            .collect();
        let n = keys.len();
        self.marking.set_keys(keys);
        n
    }

    #[cfg(debug_assertions)]
    pub fn marked_or_selected_ids(&self) -> Vec<Uuid> {
        let marked = self.marking.ordered(self.last_keys.len(), |n| self.last_keys.get(n).copied());
        if !marked.is_empty() {
            return marked;
        }
        self.last_keys.get(self.selected).or_else(|| self.last_keys.first()).map(|k| k.0).into_iter().collect()
    }

    #[cfg(debug_assertions)]
    pub fn first_two_ids(&self) -> Option<(Uuid, Uuid)> {
        let marked = self.marking.ordered(self.last_keys.len(), |n| self.last_keys.get(n).copied());
        if marked.len() >= 2 {
            return Some((marked[0], marked[1]));
        }
        let mut unique = Vec::new();
        for &(id, _) in &self.last_keys {
            if !unique.contains(&id) {
                unique.push(id);
                if unique.len() == 2 {
                    return Some((unique[0], unique[1]));
                }
            }
        }
        None
    }

    #[cfg(debug_assertions)]
    pub fn marking_mut(&mut self) -> &mut super::marking::Marking {
        &mut self.marking
    }

    #[cfg(debug_assertions)]
    pub fn is_busy(&self) -> bool {
        self.marking.is_busy()
    }

    /// Sets the table's default sort order (e.g. a playlist's saved sort).
    pub fn set_sort(&mut self, sort: TrackSort, descending: bool) {
        if self.sort != sort || self.descending != descending {
            self.sort = sort;
            self.descending = descending;
            self.made_for = None;
        }
    }

    fn remake(&mut self, catalog: &Catalog, rows: &TrackRows, version: u64, options: &Options) {
        self.order = catalog.order_tracks_with(rows, &self.filter, self.sort, self.descending, Some(&self.filter_pins.pins), self.random_seed);
        let mut seen: HashMap<Uuid, u32> = HashMap::new();
        self.copies = (0..rows.len(catalog))
            .map(|r| {
                let seen = seen.entry(catalog.track_at(rows.track(r)).id()).or_insert(0);
                *seen += 1;
                *seen - 1
            })
            .collect();
        self.made_for = Some(version);
        self.selected = self.selected.min(self.order.len().saturating_sub(1));
        // The rows moved: ranges start from the cursor.
        self.marking.cursor_at(self.selected);
        // Disc names between discs: an album's, in its own order, when it has several.
        let own_order = self.sort == TrackSort::Natural && !self.descending;
        let discs = options.album.filter(|_| own_order).map(|(album, _)| AlbumNumbers::new(catalog, rows, album, options.places));
        self.lines = match discs.filter(|d| d.several_discs) {
            Some(numbers) => lines_with_discs(&self.order.iter().map(|&r| numbers.disc(catalog.track_at(rows.track(r)))).collect::<Vec<_>>()),
            None => (0..self.order.len()).map(Line::Track).collect(),
        };
        #[cfg(debug_assertions)]
        {
            self.last_keys = self.order.iter().map(|&row| (catalog.track_at(rows.track(row)).id(), self.copies[row])).collect();
        }
    }

    /// Plays every row shown, starting at `n` (so shuffle mixes all of them, and
    /// Previous goes back up the list).
    fn play_from(&self, shell: &mut Shell, rows: &TrackRows, n: usize) {
        let tracks: Vec<u32> = self.order.iter().map(|&r| rows.track(r)).collect();
        shell.act(Action::Play { tracks, start: n });
    }
}

/// The lines for tracks on these discs (in order): a disc's name before its first track
/// (and before a change of disc).
fn lines_with_discs(discs: &[i16]) -> Vec<Line> {
    let mut lines = Vec::new();
    for (n, disc) in discs.iter().enumerate() {
        if n == 0 || discs[n - 1] != *disc {
            lines.push(Line::Disc(*disc));
        }
        lines.push(Line::Track(n));
    }
    lines
}

/// Tracks' numbers on one album: whether it has several discs, and each track's label.
struct AlbumNumbers<'a> {
    album: Uuid,
    several_discs: bool,
    /// Moved tracks' places as they're to be.
    places: Option<&'a HashMap<Uuid, Place>>,
}

impl<'a> AlbumNumbers<'a> {
    fn new(catalog: &Catalog, rows: &TrackRows, album: Uuid, places: Option<&'a HashMap<Uuid, Place>>) -> AlbumNumbers<'a> {
        let numbers = AlbumNumbers { album, several_discs: false, places };
        let several_discs = (0..rows.len(catalog)).any(|r| numbers.place(catalog.track_at(rows.track(r))).is_some_and(|p| p.0.is_some_and(|d| d != 1)));
        AlbumNumbers { several_discs, ..numbers }
    }

    /// The track's disc and number on the album (None: it isn't on it).
    fn place(&self, t: crate::catalog::Track<'_>) -> Option<Place> {
        self.places.and_then(|p| p.get(&t.id()).copied()).or_else(|| t.albums().iter().find(|m| m.0 == self.album).map(|m| (m.1, m.2)))
    }

    /// The track was moved (its place isn't the library's yet).
    fn moved(&self, t: crate::catalog::Track<'_>) -> bool {
        self.places.is_some_and(|p| p.contains_key(&t.id()))
    }

    /// The track's disc on the album (1 when it has none).
    fn disc(&self, t: crate::catalog::Track<'_>) -> i16 {
        self.place(t).and_then(|p| p.0).unwrap_or(1)
    }

    /// "5", or "2-5" on an album with several discs; "·" without a number.
    fn label(&self, t: crate::catalog::Track<'_>) -> String {
        let Some((disc, number)) = self.place(t) else { return String::new() };
        match (number, self.several_discs) {
            (Some(n), true) => format!("{}-{n}", disc.unwrap_or(1)),
            (Some(n), false) => n.to_string(),
            (None, _) => "·".into(),
        }
    }
}

/// Removes `sort:…` / `sort=…` terms from a filter string when the user clicks a column
/// header to sort manually.
fn strip_sort_terms(text: &str) -> String {
    let line = crate::commandline::schema::parse(&crate::catalog::query::SEARCH, text);
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    fn collect(node: &crate::commandline::schema::Node, out: &mut Vec<(usize, usize)>) {
        if node.spec.key == "sort" {
            out.push((node.start, node.end));
        }
        for arg in &node.args {
            collect(arg, out);
        }
    }
    for cmd in &line.commands {
        collect(cmd, &mut ranges);
    }
    if ranges.is_empty() {
        return text.to_string();
    }
    ranges.sort_by_key(|&(s, _)| s);
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for (s, e) in ranges {
        if s >= pos && e <= text.len() {
            out.push_str(&text[pos..s]);
            pos = e;
        }
    }
    out.push_str(&text[pos..]);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// "12 tracks · 48:10".
pub fn count_and_length(catalog: &Catalog, tracks: impl Iterator<Item = u32>) -> String {
    let (mut n, mut total) = (0usize, 0i64);
    for t in tracks {
        n += 1;
        total += catalog.track_at(t).duration_ms().unwrap_or(0);
    }
    let count = crate::ui::count(n, "track");
    format!("{count} · {}", widgets::clock(Duration::from_millis(total.max(0) as u64)))
}

/// Short display label for a codec; returns the original string when simplified so
/// callers can show it on hover.
fn short_format(codec: &str) -> (&str, Option<&str>) {
    if codec.starts_with("pcm_") {
        ("wav", Some(codec))
    } else {
        (codec, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disc_name_before_each_disc() {
        assert_eq!(
            lines_with_discs(&[1, 1, 2, 2, 3]),
            [Line::Disc(1), Line::Track(0), Line::Track(1), Line::Disc(2), Line::Track(2), Line::Track(3), Line::Disc(3), Line::Track(4)]
        );
        assert!(lines_with_discs(&[]).is_empty());
    }

    #[test]
    fn pcm_codecs_display_as_wav() {
        assert_eq!(short_format("pcm_s16le"), ("wav", Some("pcm_s16le")));
        assert_eq!(short_format("pcm_f32le"), ("wav", Some("pcm_f32le")));
        assert_eq!(short_format("flac"), ("flac", None));
        assert_eq!(short_format("mp3"), ("mp3", None));
        assert_eq!(short_format(""), ("", None));
    }
}
