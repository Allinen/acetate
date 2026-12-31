//! An album's page: its cover and facts, a Play button, its commandline (`/`, see
//! `album_commands`), and its tracks. Keys: arrows or jk move, Enter plays from there; in
//! edit mode, Alt+↑/↓ or Alt+K/J moves the selected track in the tracklist, saved together
//! with Ctrl+Enter (see `edit::track_order`).

use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, Align2, Rect, RichText, Sense, Vec2};
use uuid::Uuid;

use crate::catalog::marks::Kind;
use super::album_commands::{Act, AlbumCommands, Filters, Here, Reveal};
use super::track_table::{Column, Options, TrackTable};
use crate::catalog::index::TrackRows;
use crate::catalog::Catalog;
use crate::playback::PlayerView;
use crate::ui::theme::{bold, font, medium, semibold, PALETTE as P};
use crate::ui::{widgets, Action, Shell};

/// An album's columns (and which show to start with).
const ALBUM_COLUMNS: &[(Column, bool)] = &[
    (Column::Number, true),
    (Column::Cover, false),
    (Column::Title, true),
    (Column::Artist, true),
    (Column::Released, false),
    (Column::Plays, true),
    (Column::Format, false),
    (Column::Og, false),
    (Column::Length, true),
];

#[derive(Default)]
pub struct AlbumPage {
    list: TrackTable,
    /// Its notes (folded under their titles), and writing them in edit mode.
    notes: crate::ui::edit::notes::NotesView,
    /// Its extras, and attaching them in edit mode.
    extras: crate::ui::edit::extras::ExtrasView,
    /// This album and another side by side, to merge (edit mode), in place of the list.
    merge: Option<super::album_merge::AlbumMergeView>,
    /// "Merge into another album…" asked the palette for the other one.
    picking_merge: bool,
    /// Undoing merges into this album (edit mode).
    undo: super::album_merge::UndoPanel,
    /// Its sources (edit mode).
    sources: crate::ui::edit::sources::SourcesEditor,
    /// Its covers: order, trash, copies, pasted ones (edit mode).
    covers: crate::ui::edit::cover_list::CoverList,
    /// The groupings it's in.
    part_of: crate::ui::edit::part_of::PartOf,
    /// Tracks moved in its tracklist (edit mode): drafts, saved together.
    order: crate::ui::edit::track_order::TrackOrder,
    /// Its tracks filtered by words, only original files (the chip): what's chosen.
    filters: Filters,
    /// The filter last given to the track list.
    applied: Option<String>,
    /// The album the filters are for (another one: its words start empty).
    filtered: Option<Uuid>,
    /// The commandline under the header.
    commands: AlbumCommands,
    /// A part of the page the commandline asked for: opened and scrolled to (true), or a
    /// folded one closed (false).
    reveal: Option<(Reveal, bool)>,
    /// The folded parts drawn last time, and whether each was open.
    folds: Vec<(Reveal, bool)>,
    /// Its history (restoring asks first).
    history: super::history::History,
}

impl AlbumPage {
    #[cfg(debug_assertions)]
    pub fn table(&self) -> &TrackTable {
        &self.list
    }

    #[cfg(debug_assertions)]
    pub fn table_mut(&mut self) -> &mut TrackTable {
        &mut self.list
    }

    #[cfg(debug_assertions)]
    pub fn commands_mut(&mut self) -> &mut AlbumCommands {
        &mut self.commands
    }

    #[cfg(debug_assertions)]
    pub fn open_merge(&mut self, from: Uuid, into: Uuid) {
        self.picking_merge = false;
        self.merge = Some(super::album_merge::AlbumMergeView::new(from, into));
    }

    #[cfg(debug_assertions)]
    pub fn open_attach_extra(&mut self, id: Uuid) {
        self.extras.open_attach(crate::ui::edit::extras::Owner::Album(id));
        self.reveal = Some((Reveal::Extras, true));
    }

    #[cfg(debug_assertions)]
    pub fn open_note(&mut self, id: Uuid, title: &str) {
        self.notes.open(crate::ui::edit::notes::Owner::Album(id), None, title);
        self.reveal = Some((Reveal::Notes, true));
    }

    #[cfg(debug_assertions)]
    pub fn close_modals(&mut self) {
        self.merge = None;
        self.picking_merge = false;
        self.notes.close();
        self.extras.close_attach();
        self.list.marking_mut().close_all_popups();
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Arc<Catalog>, id: Uuid, player: &PlayerView) {
        // Ctrl+M: merge into another album (again: close it). In a text field too. With
        // tracks marked, it merges those instead (the list takes it).
        if !shell.palette_open && !self.list.takes_ctrl_m(shell) && ui.ctx().input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::M)) {
            if !shell.edit_mode {
                shell.playlists.notice = Some(("Merging is in edit mode: e, then Ctrl+M.".into(), std::time::Instant::now()));
            } else if self.merge.is_some() {
                self.merge = None;
            } else {
                self.picking_merge = true;
                shell.act(Action::Pick { kind: crate::ui::edit::PickKind::Album, except: Some(id) });
            }
        }
        if !shell.edit_mode {
            self.undo.close();
        }
        let Some(album) = catalog.album(id) else {
            ui.label(RichText::new("This album isn't in the library (anymore).").color(P.muted));
            return;
        };
        self.order.update(shell, catalog, id);
        let moved = self.order.tracks(shell, catalog, id, catalog.album_tracks(id));
        let tracks: &[u32] = moved.as_deref().unwrap_or(catalog.album_tracks(id));
        if self.filtered != Some(id) {
            self.filtered = Some(id);
            self.filters.words.clear();
        }
        let og_count = tracks.iter().filter(|&&t| catalog.track_at(t).original_filename().is_some()).count();
        if og_count == 0 {
            self.filters.og_only = false;
        }

        // What the commandline knows.
        let details = shell.album_details.get(id).value.clone();
        let vocab = shell.account.vocab.clone().unwrap_or_default();
        let credits = details.as_ref().map_or(&[][..], |d| &d.credits[..]);
        // The other names of artists typed with `as:` (looked up as they're typed).
        let aliases: Vec<(Uuid, Vec<crate::details::AliasInfo>)> =
            self.commands.artists_named(catalog, credits).into_iter().filter_map(|a| shell.artist_details.get(a).value.as_ref().map(|d| (a, d.aliases.clone()))).collect();
        let mut sections = Vec::new();
        if let Some(d) = &details {
            let edit = shell.edit_mode;
            for (section, there) in [
                (Reveal::Credits, edit || !d.credits.is_empty()),
                (Reveal::Covers, if edit { true } else { d.covers.len() > 1 || d.covers.iter().any(|c| c.description.is_some() || !c.sources.is_empty()) }),
                (Reveal::Sources, edit || !d.sources.is_empty()),
                (Reveal::Notes, crate::ui::edit::notes::NotesView::worth_showing(shell, &d.notes)),
                (Reveal::Extras, crate::ui::edit::extras::ExtrasView::worth_showing(shell, &d.extras)),
                (Reveal::Merges, edit && !d.merges.is_empty()),
                (Reveal::History, d.revisions.is_some()),
            ] {
                if there {
                    sections.push(section);
                }
            }
        }
        let mark = shell.mark(id);
        let folds_shown = self.folds.clone();
        let may_edit = shell.edit_mode && shell.account.can("edit_metadata");
        let here = Here {
            id,
            catalog,
            vocab: &vocab,
            tracks,
            og_count,
            sections: &sections,
            folds: &folds_shown,
            starred: mark.starred,
            rating: mark.rating,
            edit_mode: shell.edit_mode,
            may_edit,
            may_metadata: shell.account.can("edit_metadata"),
            loaded: details.is_some(),
            title: album.title(),
            kind: album.kind(),
            release_date: album.release_date().unwrap_or(""),
            credits,
            aliases: &aliases,
            groupings: album.groupings(),
            covers: details.as_ref().map_or(&[][..], |d| &d.covers[..]),
            sources: details.as_ref().map_or(&[][..], |d| &d.sources[..]),
            may_source: shell.edit_mode && shell.account.can("edit_sources"),
            extras: details.as_ref().map_or(&[][..], |d| &d.extras[..]),
            may_access: shell.edit_mode && shell.account.can("manage_access"),
            notes: details.as_ref().map_or(&[][..], |d| &d.notes[..]),
        };
        // As the chips are, with what's being typed in the commandline on top.
        let filters = self.commands.preview(&here, &self.filters);
        let filter = filters.text();
        if self.applied.as_ref() != Some(&filter) {
            self.list.set_filter(&filter);
            self.applied = Some(filter);
        }
        // One scroll for the whole page (header, edit panels, notes, the tracks as tall
        // as they are): nothing in it scrolls on its own.
        egui::ScrollArea::vertical().id_salt(("album-page", id)).auto_shrink([false, false]).show(ui, |ui| {
            // Header: a big cover, and what the album is.
            let all_og = og_count > 0 && og_count == tracks.len();
            let kind = match (all_og, tracks.len()) {
                (false, _) => album.kind().to_uppercase(),
                (true, 1) => format!("{}  ·  ORIGINAL FILE", album.kind().to_uppercase()),
                (true, _) => format!("{}  ·  ORIGINAL FILES", album.kind().to_uppercase()),
            };
            let mut facts = Vec::new();
            if let Some(date) = album.release_date() {
                facts.push(date.to_string());
            }
            let count = tracks.len();
            facts.push(format!("{count} track{}", if count == 1 { "" } else { "s" }));
            let total: i64 = tracks.iter().filter_map(|&t| catalog.track_at(t).duration_ms()).sum();
            facts.push(widgets::clock(Duration::from_millis(total.max(0) as u64)));
            ui.horizontal_top(|ui| {
                let (cover_rect, _) = ui.allocate_exact_size(Vec2::splat(220.0), Sense::hover());
                shell.cover_with_original(ui, album.cover(), album.id(), cover_rect, 12, 0.6);
                if all_og {
                    widgets::og_edge(ui.painter(), cover_rect, 12, 2.0);
                }
                ui.add_space(24.0);
                ui.vertical(|ui| {
                    ui.add_space(16.0);
                    ui.label(RichText::new(kind).font(font(11.0, semibold())).color(P.accent));
                    ui.add(egui::Label::new(RichText::new(album.title()).font(font(36.0, bold())).color(P.text)).wrap());
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        super::artist_links(ui, shell, catalog, album.credits(), album.artist_display(), font(15.0, medium()), P.text);
                    });
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(RichText::new(facts.join("  ·  ")).font(font(14.0, medium())).color(P.muted)).wrap());
                    ui.add_space(12.0);
                    ui.horizontal_wrapped(|ui| {
                        let (play_rect, _) = ui.allocate_exact_size(Vec2::new(116.0, 42.0), Sense::hover());
                        if play_button_enabled(ui, "album-play", play_rect, !tracks.is_empty()) {
                            shell.act(Action::PlayAll { tracks: tracks.to_vec() });
                        }
                        ui.add_space(6.0);
                        marks(ui, shell, Kind::Album, id);
                        ui.add_space(6.0);
                        widgets::share_chip(ui, shell, crate::links::Target::Album(id));
                        widgets::download_chip(ui, shell, "album", &id.to_string(), album.title());
                        // Its original files (og files): a chip that shows only those (`og:` in the filter).
                        if og_count > 0
                            && widgets::chip(ui, &format!("Original files  {og_count}"), filters.og_only)
                        {
                            self.filters.og_only = !self.filters.og_only;
                        }
                        if shell.edit_mode && self.merge.is_none() {
                            let tip = "The same album twice: choose the other one, then see both before merging";
                            if ui.button("Merge into another album…  (Ctrl+M)").on_hover_text(tip).clicked() {
                                self.picking_merge = true;
                                shell.act(Action::Pick { kind: crate::ui::edit::PickKind::Album, except: Some(id) });
                            }
                        }
                    });
                });
            });
            ui.add_space(14.0);
            // The commandline (`/`): playing, filters, the parts of the page, and the rest by name.
            let act = ui
                .scope(|ui| {
                    ui.set_max_width(ui.available_width().min(1200.0));
                    self.commands.show(ui, shell, id, &here, &mut self.filters)
                })
                .inner;
            if let Some(act) = act {
                self.act(shell, catalog, id, tracks, act);
            }
            ui.add_space(10.0);
            let groupings = album.groupings().to_vec();
            self.part_of.show(ui, shell, catalog, crate::ui::edit::part_of::Member::Album(id), &groupings);
            ui.add_space(12.0);

            // The other album, picked in the palette (not a new one, not this one).
            if self.picking_merge
                && let Some(picked) = shell.picker.take()
            {
                self.picking_merge = false;
                if let (crate::ui::edit::PickKind::Album, Some(other)) = (picked.kind, picked.id)
                    && other != id
                {
                    self.merge = Some(super::album_merge::AlbumMergeView::new(id, other));
                }
            }
            if let Some(view) = self.merge.as_mut() {
                use super::album_merge::Outcome;
                shell.form_dirty = true;
                match view.show(ui, shell, catalog) {
                    Some(Outcome::Merged { kept, gone }) => {
                        self.merge = None;
                        shell.album_details.refresh(kept);
                        shell.album_details.refresh(gone);
                        shell.act(Action::RefreshLibrary);
                        if kept != id {
                            shell.act(Action::Go(crate::ui::Page::Album(kept)));
                        }
                    }
                    Some(Outcome::Closed) => self.merge = None,
                    None => {}
                }
                return;
            }
            // Listen mode: the rest of what's known about it, folded (opt-in, as on a
            // track's page). Edit mode has all of it in its panels below.
            let mut folds = Vec::new();
            if !shell.edit_mode
                && let Some(d) = shell.album_details.get(id).value.clone()
            {
                // An id of their own (not this album's): what's opened stays open on
                // the next album.
                let reveal = self.reveal.take_if(|r| matches!(r.0, Reveal::Credits | Reveal::Covers | Reveal::Sources));
                folds = ui.scope_builder(egui::UiBuilder::new().scope_id(egui::Id::unique("album-sections")), |ui| view_sections(ui, shell, &d, reveal)).inner;
            }

            // Edit mode: the album's own data (title, kind, date, artists), with Covers
            // and Sources collapsed by default so the tracklist stays reachable above the fold.
            if shell.edit_mode {
                // A track or album picked to copy a cover from (before the form takes it).
                self.covers.take_pick(shell);
                edit_panel(ui, shell, id);
                if let Some(d) = shell.album_details.get(id).value.clone() {
                    let covers_set = self.reveal.take_if(|r| r.0 == Reveal::Covers).map(|r| r.1);
                    let covers_open = ui
                        .scope_builder(egui::UiBuilder::new().scope_id(egui::Id::unique("album-edit-covers")), |ui| {
                            super::track::section_set(ui, &format!("Covers ({})", d.covers.len()), false, covers_set, |ui| {
                                panel(ui, "album-covers", |ui| {
                                    self.covers.show(ui, shell, crate::ui::edit::cover_list::Owner::Album(id), &d.covers, true);
                                });
                            })
                        })
                        .inner;
                    folds.push((Reveal::Covers, covers_open));

                    let sources_set = self.reveal.take_if(|r| r.0 == Reveal::Sources).map(|r| r.1);
                    let sources_open = ui
                        .scope_builder(egui::UiBuilder::new().scope_id(egui::Id::unique("album-edit-sources")), |ui| {
                            super::track::section_set(ui, &format!("Sources ({})", d.sources.len()), false, sources_set, |ui| {
                                panel(ui, "album-sources", |ui| {
                                    self.sources.show(ui, shell, crate::ui::edit::sources::Owner::Album(id), &d.sources);
                                });
                            })
                        })
                        .inner;
                    folds.push((Reveal::Sources, sources_open));

                    if !d.merges.is_empty() {
                        let merges_set = self.reveal.take_if(|r| r.0 == Reveal::Merges).map(|r| r.1);
                        let merges_open = ui
                            .scope_builder(egui::UiBuilder::new().scope_id(egui::Id::unique("album-edit-merges")), |ui| {
                                super::track::section_set(ui, &format!("Merged into this album ({})", d.merges.len()), false, merges_set, |ui| {
                                    panel(ui, "album-merges", |ui| {
                                        let can = shell.account.can("edit_metadata");
                                        self.undo.show(ui, shell, id, &d.merges, can);
                                    });
                                })
                            })
                            .inner;
                        folds.push((Reveal::Merges, merges_open));
                    }
                }
            }

            // (Edit mode's panels are drawn: what they were scrolled to is done.)
            if shell.edit_mode {
                self.reveal.take_if(|r| !matches!(r.0, Reveal::Notes | Reveal::Extras | Reveal::History));
            }
            // Its history, folded (both modes): every revision, what it changed, and why.
            if let Some(d) = shell.album_details.get(id).value.clone()
                && let Some(revisions) = &d.revisions
            {
                let set = self.reveal.take_if(|r| r.0 == Reveal::History).map(|r| r.1);
                let names: std::collections::HashMap<Uuid, String> = d.credits.iter().filter_map(|c| Some((c.alias_id?, c.alias.clone()?))).collect();
                let open = ui
                    .scope_builder(egui::UiBuilder::new().scope_id(egui::Id::unique("album-history")), |ui| {
                        super::track::section_set(ui, &format!("History ({})", revisions.len()), false, set, |ui| {
                            self.history.show_revisions(ui, shell, catalog, super::history::Of::Album(id), revisions, &names, |_| String::new());
                        })
                    })
                    .inner;
                folds.push((Reveal::History, open));
            }
            self.folds = folds;
            // Its notes and extras render even if the album currently has no visible tracks.
            if let Some(d) = shell.album_details.get(id).value.clone()
                && crate::ui::edit::notes::NotesView::worth_showing(shell, &d.notes)
            {
                let heading = ui.label(RichText::new("Notes").font(font(16.0, semibold())));
                if self.reveal.take_if(|r| r.0 == Reveal::Notes).is_some() {
                    heading.scroll_to_me(Some(egui::Align::Min));
                }
                self.notes.show(ui, shell, crate::ui::edit::notes::Owner::Album(id), &d.notes, true, true);
                ui.add_space(10.0);
            }
            if let Some(d) = shell.album_details.get(id).value.clone()
                && crate::ui::edit::extras::ExtrasView::worth_showing(shell, &d.extras)
            {
                let heading = ui.label(RichText::new("Extras").font(font(16.0, semibold())));
                if self.reveal.take_if(|r| r.0 == Reveal::Extras).is_some() {
                    heading.scroll_to_me(Some(egui::Align::Min));
                }
                self.extras.show(ui, shell, crate::ui::edit::extras::Owner::Album(id), &d.extras, false, true);
                ui.add_space(10.0);
            }
            if tracks.is_empty() {
                ui.label(RichText::new("No tracks you can see").color(P.muted));
                return;
            }
            let rows = TrackRows { tracks: Some(tracks), added: None, faded: None };
            self.order.bar(ui, shell, id, self.list.has_marks());
            let options = Options { key: "album", columns: ALBUM_COLUMNS, added: None, filter_hint: None, album: Some((id, album.artist_display())), places: self.order.places(shell, id), keys: !self.commands.on_rows(), scroll: false };
            let shown = self.list.show(ui, shell, catalog, &rows, version(shell.generation, tracks), player, &options);

            // Alt+↑/↓ or Alt+K/J: the selected track a place earlier or later (edit mode).
            if !self.list.popup_open() && !shell.palette_open && !ui.ctx().egui_wants_keyboard_input() {
                use egui::{Key, Modifiers};
                let (up, down) = ui.ctx().input_mut(|i| {
                    let up = i.consume_key(Modifiers::ALT, Key::ArrowUp) || i.consume_key(Modifiers::ALT, Key::K);
                    let down = i.consume_key(Modifiers::ALT, Key::ArrowDown) || i.consume_key(Modifiers::ALT, Key::J);
                    (up, down)
                });
                let by: isize = if up { -1 } else if down { 1 } else { 0 };
                if by != 0
                    && let Some(row) = shown.selected
                {
                    let notice = if !shell.edit_mode {
                        Some("Moving tracks is in edit mode: e, then Alt+↑/↓.")
                    } else if !shell.account.can("edit_metadata") {
                        Some("Moving tracks needs the edit_metadata permission.")
                    } else if !shown.in_own_order {
                        Some("To move tracks, sort by # and clear the filter")
                    } else {
                        None
                    };
                    match notice {
                        Some(text) => shell.playlists.notice = Some((text.into(), std::time::Instant::now())),
                        None => {
                            if let Some(to) = self.order.move_track(shell, catalog, id, tracks, row, by) {
                                self.list.select(to);
                            }
                        }
                    }
                }
            }
        });
    }
}

impl AlbumPage {
    /// What the commandline asked for.
    fn act(&mut self, shell: &mut Shell, catalog: &Arc<Catalog>, id: Uuid, tracks: &[u32], act: Act) {
        use crate::links::Target;
        match act {
            Act::Play(start) => shell.act(Action::Play { tracks: tracks.to_vec(), start }),
            Act::Queue(next) => shell.act(Action::Enqueue { tracks: tracks.to_vec(), next }),
            Act::Star(on) => {
                if shell.mark(id).starred != on {
                    shell.act(Action::ToggleStar(Kind::Album, id));
                }
            }
            Act::Rate(rating) => shell.act(Action::Rate(Kind::Album, id, rating)),
            Act::CopyLink => shell.act(Action::CopyLink(Target::Album(id))),
            Act::CopyCover => {
                if let Some(cover) = catalog.album(id).and_then(|a| a.cover()) {
                    shell.copy_cover(&shell.ctx.clone(), cover);
                }
            }
            Act::ShareLink => shell.act(Action::CopyShareLink(Target::Album(id))),
            Act::Go(page) => shell.act(Action::Go(page)),
            // A folded part that's open is closed; anything else opened and scrolled to.
            Act::Reveal(section) => self.reveal = Some((section, !self.folds.contains(&(section, true)))),
            Act::EditTracks(places) => {
                let ids: Vec<Uuid> = places.iter().filter_map(|&n| tracks.get(n)).map(|&t| catalog.track_at(t).id()).collect();
                self.list.edit_tracks(ids);
            }
            Act::Move(from, to) => {
                // One place at a time, as Alt+↑/↓ (each move is on the tracklist's draft).
                let mut row = from;
                for _ in 0..tracks.len() {
                    if row == to {
                        break;
                    }
                    let order = self.order.tracks(shell, catalog, id, catalog.album_tracks(id)).unwrap_or_else(|| catalog.album_tracks(id).to_vec());
                    match self.order.move_track(shell, catalog, id, &order, row, if to < row { -1 } else { 1 }) {
                        Some(at) if at != row => row = at,
                        _ => break,
                    }
                }
                // Selected where it's shown (once the list has the new order).
                let order = self.order.tracks(shell, catalog, id, catalog.album_tracks(id)).unwrap_or_else(|| catalog.album_tracks(id).to_vec());
                if let Some(&t) = order.get(row) {
                    self.list.select_track(catalog.track_at(t).id());
                }
            }
            Act::Merge => {
                self.picking_merge = true;
                shell.act(Action::Pick { kind: crate::ui::edit::PickKind::Album, except: Some(id) });
            }
            Act::ToggleEdit => shell.act(Action::ToggleEditMode),
            Act::Note(note, title) => {
                let d = shell.album_details.get(id).value.clone();
                let found = d.as_ref().and_then(|d| d.notes.iter().find(|n| Some(n.id) == note));
                self.notes.open(crate::ui::edit::notes::Owner::Album(id), found, &title);
            }
            Act::PasteNotes => {
                let made = self.notes.add_files(crate::ui::edit::notes::Owner::Album(id), crate::ui::files::clipboard_files());
                if made == 0 {
                    shell.playlists.notice = Some(("No text files in the clipboard (copy .txt, .md or .nfo files in a file manager first).".into(), std::time::Instant::now()));
                }
            }
        }
    }
}

/// The list's version: the library's, and the order shown (moved tracks change it).
fn version(generation: u64, tracks: &[u32]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    generation.hash(&mut hasher);
    tracks.hash(&mut hasher);
    hasher.finish()
}

/// Listen mode: its credits, covers (more than the one shown) and sources, each folded
/// until opened (`set`: that one opened and scrolled to, or closed). Returns those shown,
/// and whether each is open.
fn view_sections(ui: &mut egui::Ui, shell: &mut Shell, d: &crate::details::AlbumDetail, set: Option<(Reveal, bool)>) -> Vec<(Reveal, bool)> {
    let folds = std::cell::RefCell::new(Vec::new());
    let section = |ui: &mut egui::Ui, title: &str, which: Reveal, add: &mut dyn FnMut(&mut egui::Ui)| {
        let open = super::track::section_set(ui, title, false, set.filter(|s| s.0 == which).map(|s| s.1), |ui| add(ui));
        folds.borrow_mut().push((which, open));
    };
    if !d.credits.is_empty() {
        section(ui, "Credits", Reveal::Credits, &mut |ui| {
            for c in &d.credits {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&c.role).color(P.faint));
                    let name = c.alias.clone().unwrap_or_else(|| c.artist_name.clone());
                    if widgets::link(ui, &name, font(14.0, medium()), P.text) {
                        shell.act(Action::Go(crate::ui::Page::Artist(c.artist_id)));
                    }
                });
            }
        });
    }
    if d.covers.len() > 1 || d.covers.iter().any(|c| c.description.is_some() || !c.sources.is_empty()) {
        section(ui, &format!("Covers ({})", d.covers.len()), Reveal::Covers, &mut |ui| {
            ui.horizontal_wrapped(|ui| {
                for c in &d.covers {
                    ui.vertical(|ui| {
                        let (rect, response) = ui.allocate_exact_size(Vec2::splat(140.0), Sense::click());
                        shell.cover(ui, c.cover(), c.id, rect, 8, 0.2);
                        let mut parts: Vec<String> = Vec::new();
                        if let Some(desc) = c.description.as_deref() {
                            parts.push(desc.to_string());
                        }
                        if let (Some(w), Some(h)) = (c.width, c.height) {
                            parts.push(format!("{w}×{h}"));
                        }
                        if !c.sources.is_empty() {
                            let names: Vec<&str> = c.sources.iter().map(|s| s.platform.as_str()).collect();
                            parts.push(names.join(", "));
                        }
                        parts.push("click: the original · right-click: copy it".to_string());
                        let tip = parts.join(" · ");
                        if let Some(cover) = c.cover() {
                            shell.cover_menu(&response, cover);
                        }
                        let response = response.on_hover_cursor(egui::CursorIcon::ZoomIn).on_hover_text(tip);
                        if response.clicked()
                            && let Some(cover) = c.cover()
                        {
                            shell.open_original(ui.ctx(), cover);
                        }
                        if let Some(desc) = c.description.as_deref() {
                            ui.add_sized([140.0, 0.0], egui::Label::new(RichText::new(desc).color(P.muted).small()).wrap());
                        }
                        if !c.sources.is_empty() {
                            let label = c.sources.iter().map(|s| s.platform.as_str()).collect::<Vec<_>>().join(", ");
                            ui.add_sized([140.0, 0.0], egui::Label::new(RichText::new(label).color(P.faint).small()).wrap());
                        }
                    });
                }
            });
        });
    }
    if !d.sources.is_empty() {
        section(ui, &format!("Sources ({})", d.sources.len()), Reveal::Sources, &mut |ui| super::track::sources(ui, &d.sources));
    }
    folds.into_inner()
}

/// How the album's last save went (edit mode): shown when there's something to say. The
/// form is kept in the shell per album, so changes not saved yet are still there after
/// looking elsewhere.
fn edit_panel(ui: &mut egui::Ui, shell: &mut Shell, id: Uuid) {
    use crate::ui::edit::album_form::AlbumForm;
    let Some(d) = shell.album_details.get(id).value.clone() else { return };
    // Taken out of the shell while it's shown (showing it needs the shell too).
    let Some(mut form) = shell.album_forms.remove(&id).or_else(|| AlbumForm::from_detail(&d)) else {
        ui.label(RichText::new("This album has no revision to build on, so it can't be edited here.").color(P.muted));
        return;
    };
    form.update(ui, shell, &d);
    if form.visible() {
        panel(ui, "album-edit", |ui| form.bar(ui, shell, &d));
        ui.add_space(12.0);
    }
    shell.album_forms.insert(id, form);
}

/// A star button and a rating for a track, album or artist (the header's).
pub fn marks(ui: &mut egui::Ui, shell: &mut Shell, kind: Kind, id: Uuid) {
    let mark = shell.mark(id);
    ui.spacing_mut().item_spacing.x = 12.0;
    if widgets::star_button(ui, mark.starred, 26.0) {
        shell.act(Action::ToggleStar(kind, id));
    }
    if let Some(rating) = widgets::rating(ui, mark.rating, 20.0) {
        shell.act(Action::Rate(kind, id, rating));
    }
    if mark.play_count > 0 {
        let plays = if mark.play_count == 1 { "1 play".to_string() } else { format!("{} plays", crate::ui::thousands(mark.play_count as usize)) };
        ui.label(RichText::new(plays).font(font(12.5, medium())).color(P.faint));
    }
}

/// A panel on a page that scrolls as a whole (album, artist): framed, as tall as what's in
/// it (no scrolling of its own, which would catch the page's), capped in width on wide displays.
pub fn panel(ui: &mut egui::Ui, id: &str, add: impl FnOnce(&mut egui::Ui)) {
    let max_w = ui.available_width().min(1200.0);
    egui::Frame::NONE.fill(P.surface).corner_radius(10).inner_margin(egui::Margin::same(14)).show(ui, |ui| {
        crate::ui::theme::on_surface(ui);
        ui.set_width((max_w - 28.0).max(200.0));
        ui.set_max_width((max_w - 28.0).max(200.0));
        ui.push_id(id, add);
    });
}

/// The big round-cornered Play button.
pub fn play_button(ui: &mut egui::Ui, id: &str, rect: Rect) -> bool {
    play_button_enabled(ui, id, rect, true)
}

/// The big round-cornered Play button, visually dimmed and inert when `!enabled`.
pub fn play_button_enabled(ui: &mut egui::Ui, id: &str, rect: Rect, enabled: bool) -> bool {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let response = ui.interact(rect, egui::Id::unique(id), sense);
    let hover = if enabled {
        ui.ctx().animate_bool_with_time(response.id, response.hovered(), 0.12)
    } else {
        0.0
    };
    let (fill, fg) = if enabled { (P.accent, P.bg) } else { (P.surface_hi, P.faint) };
    ui.painter().rect_filled(rect.expand(hover * 2.0), 21, fill);
    widgets::draw_icon(ui.painter(), widgets::Icon::Play, rect.left_center() + Vec2::new(28.0, 0.0), 7.0, fg);
    ui.painter().text(rect.left_center() + Vec2::new(44.0, 0.0), Align2::LEFT_CENTER, "Play", font(14.0, semibold()), fg);
    enabled && response.clicked()
}

