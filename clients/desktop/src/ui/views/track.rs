//! A track's page: everything about it, calm by default (listen mode), the rest a click
//! away. The header says what it is (title, artists, the albums it's on, the release),
//! then sections: lyrics (synced ones follow playback), credits, relations, the file (and
//! where it came from, and earlier files), versions, sources, merges, covers and the
//! file's own tags. What's here comes from the catalog at once, and from the track's
//! details (kept on disk, refreshed in the background) as they arrive.
//!
//! Its commandline (`/`) is the track editor's line, with the page's keys in it (see
//! `track_commands`): under the header in listen mode, the editor's own in edit mode.

use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, Align2, Pos2, Rect, RichText, Sense, Vec2};
use uuid::Uuid;

use super::album::{marks, play_button};
use super::page_commands as pc;
use super::track_commands::{self as tc, Act, Reveal};
use crate::catalog::marks::Kind;
use crate::catalog::Catalog;
use crate::details::{Source, TrackDetail};
use crate::lyrics;
use crate::playback::PlayerView;
use crate::ui::theme::{bold, font, medium, semibold, PALETTE as P};
use crate::ui::{playing_track, widgets, Action, Page, Shell};

#[derive(Default)]
pub struct TrackPage {
    /// Its notes, and writing them in edit mode.
    notes: crate::ui::edit::notes::NotesView,
    /// Its extras (vocals, stems…), and attaching them in edit mode.
    extras: crate::ui::edit::extras::ExtrasView,
    /// "Turn into an extra…", open.
    to_extra: Option<super::to_extra::ToExtra>,
    /// The history section's state (restoring asks first).
    history: super::history::History,
    /// The changes of where its file came from (edit mode; which source it is, is the
    /// editor's `origin:`).
    origin: crate::ui::edit::sources::OriginChanges,
    /// The groupings it's in.
    part_of: crate::ui::edit::part_of::PartOf,
    /// The track the editor's line was last given the cursor for (in edit mode: once per
    /// track shown, and again when edit mode comes back on).
    editor_opened: Option<Uuid>,
    /// Which version the editor edits, and making, renaming and showing versions.
    versions: crate::ui::edit::versions::VersionsBar,
    /// Its lyrics entries, one open in a form (edit mode).
    lyrics_editor: crate::ui::edit::lyrics::LyricsEditor,
    /// This track and another side by side, to merge (edit mode).
    merge: Option<super::merge::MergeView>,
    /// "Merge with another track…" asked the palette for the other one.
    picking_merge: bool,
    /// Comparing this track's file against a local file on disk (before uploading).
    compare_local: Option<super::compare_local::CompareLocal>,
    /// Answer from the file dialog opened by "Compare with local file…".
    compare_pick: Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>,
    /// "Duplicate this track…" was clicked: asking to be sure. Then on its way, and the
    /// server's answer (the copy, or why not).
    duplicate_asked: bool,
    duplicating: bool,
    duplicate_answer: std::sync::Arc<std::sync::Mutex<Option<Result<Uuid, String>>>>,
    duplicate_error: Option<String>,
    /// "Undo…" was clicked on this merge: asking to be sure.
    undo_asked: Option<Uuid>,
    /// An undo on its way: the merge.
    undoing: Option<Uuid>,
    /// The server's answer to an undo: the track that came back, or why not.
    undo_answer: std::sync::Arc<std::sync::Mutex<Option<Result<Uuid, String>>>>,
    undo_result: Option<Result<Uuid, String>>,
    /// Which lyrics entry is shown (a track may have several: languages, official).
    lyrics: usize,
    /// The synced line last scrolled to (so it scrolls when the line changes, not always).
    followed_line: Option<usize>,
    /// A section the commandline asked for: opened and scrolled to (true), or closed, next
    /// frame (`revealing` then).
    reveal: Option<(Reveal, bool)>,
    revealing: Option<(Reveal, bool)>,
    /// The sections drawn last time, and whether each was open.
    folds: Vec<(Reveal, bool)>,
    /// The commandline's changes being sent (each with its track), and the tracks they're for.
    sending: pc::Sending<(Uuid, tc::Edit)>,
    sent_to: Vec<Uuid>,
    /// A copy made from the commandline ("Duplicate this track"): its page opens.
    copied: Arc<std::sync::Mutex<Option<Uuid>>>,
    /// Track covers editor (edit mode).
    covers: crate::ui::edit::cover_list::CoverList,
}

impl TrackPage {
    #[cfg(debug_assertions)]
    pub fn open_merge(&mut self, left: Uuid, right: Uuid) {
        self.picking_merge = false;
        self.merge = Some(super::merge::MergeView::new(left, right));
    }

    #[cfg(debug_assertions)]
    pub fn open_to_extra(&mut self, id: Uuid, title: &str) {
        self.to_extra = Some(super::to_extra::ToExtra::open(id, title));
    }

    #[cfg(debug_assertions)]
    pub fn open_lyrics_sync(&mut self) {
        self.reveal = Some((Reveal::EditLyrics, true));
        self.lyrics_editor.start_sync();
    }

    #[cfg(debug_assertions)]
    pub fn open_compare_local(&mut self, shell: &Shell, id: Uuid, path: std::path::PathBuf) {
        self.compare_local = Some(super::compare_local::CompareLocal::open(shell, id, path));
    }

    #[cfg(debug_assertions)]
    pub fn open_attach_extra(&mut self, id: Uuid) {
        self.extras.open_attach(crate::ui::edit::extras::Owner::Track(id));
        self.reveal = Some((Reveal::Extras, true));
    }

    #[cfg(debug_assertions)]
    pub fn open_note(&mut self, id: Uuid, title: &str) {
        self.notes.open(crate::ui::edit::notes::Owner::Track(id), None, title);
        self.reveal = Some((Reveal::Notes, true));
    }

    #[cfg(debug_assertions)]
    pub fn close_modals(&mut self) {
        self.merge = None;
        self.picking_merge = false;
        self.to_extra = None;
        self.compare_local = None;
        self.lyrics_editor.close_sync();
        self.notes.close();
        self.extras.close_attach();
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Arc<Catalog>, id: Uuid, player: &PlayerView) {
        // Ctrl+M: merge with another track (again: close it). In a text field too.
        if !shell.palette_open && ui.ctx().input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::M)) {
            if !shell.edit_mode {
                shell.playlists.notice = Some(("Merging is in edit mode: e, then Ctrl+M.".into(), std::time::Instant::now()));
            } else if self.merge.is_some() {
                self.merge = None;
            } else {
                self.picking_merge = true;
                shell.act(Action::Pick { kind: crate::ui::edit::PickKind::Track, except: Some(id) });
            }
        }
        self.answers(shell);
        self.covers.take_pick(shell);
        let cached = shell.track_details.get(id);
        let (detail, refreshing, error, became_extra) = (cached.value.clone(), cached.refreshing, cached.error.clone(), cached.became_extra);
        if let Some(path) = self.compare_pick.lock().unwrap().pop() {
            self.compare_local = Some(super::compare_local::CompareLocal::open(shell, id, path));
        }
        if let Some(detail) = &detail
            && let Some(compare) = self.compare_local.as_mut()
            && compare.track_id == id
        {
            match compare.show(ui.ctx(), shell, catalog, detail, player) {
                Some(super::compare_local::Outcome::Replaced) => {
                    self.compare_local = None;
                    shell.track_details.refresh(id);
                    shell.act(Action::RefreshLibrary);
                    shell.playlists.notice = Some(("File replaced (the old file is kept).".into(), std::time::Instant::now()));
                }
                Some(super::compare_local::Outcome::Closed) => {
                    self.compare_local = None;
                }
                None => {}
            }
        }
        // A merged track answers with the one it went into: go there instead.
        if let Some(d) = &detail
            && d.id != id
        {
            shell.act(Action::Back);
            shell.act(Action::Go(Page::Track(d.id)));
        }
        // Made into an extra since: its page instead.
        if let Some(extra) = became_extra {
            shell.act(Action::Back);
            shell.act(Action::Go(Page::Extra(extra)));
        }
        let track = catalog.track(id);
        if track.is_none() && detail.is_none() {
            let text = error.unwrap_or_else(|| if refreshing { "Loading…".into() } else { "This track isn't in the library (anymore).".into() });
            ui.label(RichText::new(text).color(P.muted));
            return;
        }
        let is_playing = playing_track(player) == Some(id);

        // What the commandline knows.
        let vocab = shell.account.vocab.clone().unwrap_or_default();
        let sections = detail.as_ref().map(|d| sections(shell, d)).unwrap_or_default();
        let folds_shown = self.folds.clone();
        // Its music video (an extra with one, linked to it): watched from here.
        let mut videos: Vec<(Uuid, String)> = catalog.extras.iter().filter(|e| e.links.iter().any(|l| l.1 == id)).filter_map(|e| Some((e.video?, e.name.clone()))).collect();
        videos.sort_by_key(|v| v.1.to_lowercase());
        let mark = shell.mark(id);
        let editor = shell.track_editors.get(&id);
        let version = detail.as_ref().and_then(|d| {
            let chosen = editor.and_then(|e| e.variant()).filter(|v| d.variants.iter().any(|x| x.id == *v));
            chosen.or(d.primary_variant_id).or_else(|| d.variants.first().map(|v| v.id))
        });
        let can = |permission: &str| shell.account.can(permission);
        let here = tc::Here {
            id,
            catalog,
            vocab: &vocab,
            detail: detail.as_deref(),
            edit_mode: shell.edit_mode,
            may: tc::May {
                metadata: can("edit_metadata"),
                files: can("edit_files"),
                replace: can("replace_file"),
                restore: can("restore_revision"),
                upload: can("upload") && can("edit_metadata"),
                access: can("manage_access"),
                sources: can("edit_sources"),
            },
            starred: mark.starred,
            rating: mark.rating,
            sections: &sections,
            folds: &folds_shown,
            videos: &videos,
            version,
            staged: editor.is_some_and(|e| e.has_metadata_changes()),
        };
        let mut folds = Vec::new();

        egui::ScrollArea::vertical().id_salt("track-page").auto_shrink([false, false]).show(ui, |ui| {
            // ---- Header ----
            let header = ui.allocate_exact_size(Vec2::new(ui.available_width(), 232.0), Sense::hover()).0;
            let cover_rect = Rect::from_min_size(header.min, Vec2::splat(220.0));
            let cover = track.and_then(|t| t.cover()).or_else(|| detail.as_ref().and_then(|d| d.covers.first().and_then(|c| c.cover())));
            shell.cover_with_original(ui, cover, id, cover_rect, 12, 0.6);
            // An original file (an og file): an amber edge, an amber title, and it says so.
            let og = track.is_some_and(|t| t.original_filename().is_some());
            if og {
                widgets::og_edge(ui.painter(), cover_rect, 12, 2.0);
            }
            let left = cover_rect.right() + 28.0;
            let width = header.right() - left;
            let title = track.map(|t| t.title().to_string()).or_else(|| detail.as_ref().map(|d| d.title.clone())).unwrap_or_default();
            let painter = ui.painter().clone();
            let kind = if og { "TRACK  ·  ORIGINAL FILE" } else { "TRACK" };
            painter.text(Pos2::new(left, cover_rect.top() + 40.0), Align2::LEFT_BOTTOM, kind, font(11.0, semibold()), P.accent);
            widgets::text_in(&painter, Rect::from_min_size(Pos2::new(left, cover_rect.top() + 44.0), Vec2::new(width, 44.0)), &title, font(34.0, bold()), if og { P.accent } else { P.text });

            // Artists, then the albums it's on, each a link.
            let layout = egui::Layout::left_to_right(egui::Align::Center);
            let mut line = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_size(Pos2::new(left, cover_rect.top() + 94.0), Vec2::new(width, 22.0))).layout(layout));
            if let Some(t) = track {
                super::artist_links(&mut line, shell, catalog, t.credits(), t.artist_display(), font(15.0, medium()), P.text);
            }
            let mut line = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_size(Pos2::new(left, cover_rect.top() + 120.0), Vec2::new(width, 20.0))).layout(layout));
            line.spacing_mut().item_spacing.x = 0.0;
            if let Some(t) = track {
                for (n, membership) in t.albums().iter().enumerate() {
                    let Some(album) = catalog.album(membership.0) else { continue };
                    line.label(RichText::new(if n == 0 { "on " } else { ", " }).font(font(13.5, medium())).color(P.faint));
                    if widgets::link(&mut line, album.title(), font(13.5, medium()), P.muted) {
                        shell.act(Action::Go(Page::Album(album.id())));
                    }
                    if let Some(number) = membership.2 {
                        let disc = membership.1.filter(|d| *d > 1).map(|d| format!("{d}-")).unwrap_or_default();
                        line.label(RichText::new(format!(" (#{disc}{number})")).font(font(13.5, medium())).color(P.faint));
                    }
                }
            }
            // Facts: the release date as written, length, status, genres.
            let mut facts = Vec::new();
            if let Some(date) = track.and_then(|t| t.release_date().map(str::to_string)).or_else(|| detail.as_ref().and_then(|d| d.release_date.clone())) {
                facts.push(date);
            }
            facts.push(widgets::length(track.and_then(|t| t.duration_ms())));
            if let Some(status) = track.map(|t| t.status()) {
                facts.push(status.to_string());
            }
            if track.is_some_and(|t| t.is_restricted()) {
                facts.push("restricted".into());
            }
            if let Some(genres) = track.map(|t| t.genres().collect::<Vec<_>>().join(", ")).filter(|g| !g.is_empty()) {
                facts.push(genres);
            }
            painter.text(Pos2::new(left, cover_rect.top() + 146.0), Align2::LEFT_TOP, facts.join("  ·  "), font(13.5, medium()), P.muted);

            let play_rect = Rect::from_min_size(Pos2::new(left, cover_rect.bottom() - 44.0), Vec2::new(116.0, 42.0));
            if play_button(ui, "track-play", play_rect) {
                play(shell, catalog, id);
            }
            let marks_rect = Rect::from_min_size(Pos2::new(play_rect.right() + 18.0, play_rect.top()), Vec2::new(380.0, play_rect.height()));
            let mut marks_ui = ui.new_child(egui::UiBuilder::new().max_rect(marks_rect).layout(layout));
            marks(&mut marks_ui, shell, Kind::Track, id);
            marks_ui.add_space(8.0);
            widgets::share_chip(&mut marks_ui, shell, crate::links::Target::Track(id));
            marks_ui.add_space(4.0);
            widgets::download_chip(&mut marks_ui, shell, "track", &id.to_string(), "");
            if let Some((video, name)) = videos.first() {
                marks_ui.add_space(4.0);
                let text = if videos.len() > 1 { format!("▶ Watch the video ({})", videos.len()) } else { "▶ Watch the video".to_string() };
                if widgets::chip(&mut marks_ui, &text, false) {
                    shell.watch(*video, name);
                }
            }
            ui.add_space(10.0);
            // Listen mode: the commandline (`/`) under the header, the line alone. (Edit
            // mode: the editor's, below.)
            if !shell.edit_mode {
                let mut editor = shell.track_editors.remove(&id).unwrap_or_default();
                editor.show_line(ui, shell, &here);
                shell.track_editors.insert(id, editor);
                ui.add_space(10.0);
            }
            if let Some(t) = track {
                let groupings = t.groupings().to_vec();
                self.part_of.show(ui, shell, catalog, crate::ui::edit::part_of::Member::Track(id), &groupings);
            }
            ui.add_space(10.0);

            let Some(d) = detail.clone() else {
                let text = error.map(|e| format!("Couldn't load the details: {e}")).unwrap_or_else(|| "Loading the details…".into());
                ui.label(RichText::new(text).color(P.faint));
                return;
            };
            if let Some(err) = &error {
                ui.label(RichText::new(format!("Showing the copy kept here: couldn't refresh it ({err})")).color(P.faint).small());
            }

            // Images in its extras (photos from a shoot, scans…): a strip, each opens them all.
            let images = crate::ui::edit::extras::images(&d.extras);
            if !images.is_empty() {
                crate::ui::edit::extras::image_grid(ui, shell, &images, 56.0, Some(crate::ui::edit::extras::STRIP_IMAGES));
                ui.add_space(10.0);
            }

            // ---- Sections ----
            if shell.edit_mode && self.merge_with(ui, shell, catalog, &d, player) {
                return;
            }
            if !shell.edit_mode {
                self.editor_opened = None;
                self.undo_asked = None;
            }
            self.revealing = self.reveal.take();
            if shell.edit_mode {
                // The cursor in the editor's line, the first time it's shown for this track.
                let open = self.editor_opened != Some(d.id);
                self.editor_opened = Some(d.id);
                if open {
                    let editor = shell.track_editors.entry(d.id).or_default();
                    editor.opened();
                    editor.gently();
                }
                // Ctrl+Enter in the lyrics saves them, not the track's form (shown first).
                self.lyrics_editor.take_keys(ui.ctx());
                // Two columns on a wide window: editing on the left, what's for looking at
                // (lyrics, the file, sources, history…) on the right.
                let full = ui.available_width();
                if full >= 980.0 {
                    let gap = 28.0;
                    let left_width = ((full - gap) * 0.55).floor();
                    let right_width = full - gap - left_width;
                    ui.horizontal_top(|ui| {
                        ui.allocate_ui_with_layout(Vec2::new(left_width, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.set_width(left_width);
                            section(ui, "Edit", true, |ui| self.edit(ui, shell, catalog, &d, &here));
                            self.edit_lyrics(ui, shell, catalog, &d, player, &mut folds);
                        });
                        ui.add_space(gap);
                        ui.allocate_ui_with_layout(Vec2::new(right_width, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.set_width(right_width);
                            self.view_sections(ui, shell, catalog, &d, is_playing, player, &mut folds);
                        });
                    });
                } else {
                    section(ui, "Edit", true, |ui| self.edit(ui, shell, catalog, &d, &here));
                    self.edit_lyrics(ui, shell, catalog, &d, player, &mut folds);
                    self.view_sections(ui, shell, catalog, &d, is_playing, player, &mut folds);
                }
            } else {
                self.view_sections(ui, shell, catalog, &d, is_playing, player, &mut folds);
            }
            ui.add_space(24.0);
        });
        self.folds = folds;
        // What the commandline asked for.
        let act = shell.track_editors.get_mut(&id).and_then(|e| e.take_page_act());
        if let Some(act) = act {
            // Something to look at (a section, the note editor, another page): the keys go
            // there. Something yours (a star, a link copied) or edit mode: they stay.
            let elsewhere = !matches!(act, Act::Star(_) | Act::Rate(_) | Act::CopyLink | Act::ShareLink | Act::CopyCover | Act::ToggleEdit | Act::Queue(_) | Act::EditVersion(_) | Act::NewVersion(_) | Act::RenameVersion(..) | Act::ShowVersion(_));
            if elsewhere && let Some(editor) = shell.track_editors.get_mut(&id) {
                editor.let_go(ui.ctx());
            }
            self.act(ui.ctx(), shell, catalog, id, detail.as_deref(), version, act);
        }
    }

    /// What the commandline asked for.
    #[allow(clippy::too_many_arguments)]
    fn act(&mut self, ctx: &egui::Context, shell: &mut Shell, catalog: &Catalog, id: Uuid, d: Option<&TrackDetail>, version: Option<Uuid>, act: Act) {
        use crate::links::Target;
        match act {
            Act::Play => play(shell, catalog, id),
            Act::Queue(next) => {
                if let Some(index) = catalog.track_index(id) {
                    shell.act(Action::Enqueue { tracks: vec![index], next });
                }
            }
            Act::Star(on) => {
                if shell.mark(id).starred != on {
                    shell.act(Action::ToggleStar(Kind::Track, id));
                }
            }
            Act::Rate(rating) => shell.act(Action::Rate(Kind::Track, id, rating)),
            Act::CopyLink => shell.act(Action::CopyLink(Target::Track(id))),
            Act::ShareLink => shell.act(Action::CopyShareLink(Target::Track(id))),
            Act::Go(page) => shell.act(Action::Go(page)),
            // One that's open is closed; anything else opened and scrolled to. (The lyrics'
            // form opens, the cursor in it.)
            Act::Reveal(section) => {
                let open = section == Reveal::EditLyrics || !self.folds.contains(&(section, true));
                self.reveal = Some((section, open));
                if section == Reveal::EditLyrics && open {
                    self.lyrics_editor.focus();
                }
            }
            Act::Lyrics(n) => {
                self.lyrics = n;
                self.followed_line = None;
                self.reveal = Some((Reveal::Lyrics, true));
            }
            Act::Watch(video, name) => shell.watch(video, &name),
            Act::Cover => {
                let track = catalog.track(id);
                if let Some(cover) = track.and_then(|t| t.cover()).or_else(|| d.and_then(|d| d.covers.first()?.cover())) {
                    shell.open_original(ctx, cover);
                }
            }
            Act::CopyCover => {
                let track = catalog.track(id);
                if let Some(cover) = track.and_then(|t| t.cover()).or_else(|| d.and_then(|d| d.covers.first()?.cover())) {
                    shell.copy_cover(ctx, cover);
                }
            }
            Act::Sync => {
                self.reveal = Some((Reveal::EditLyrics, true));
                self.lyrics_editor.start_sync();
            }
            Act::Merge => {
                self.picking_merge = true;
                shell.act(Action::Pick { kind: crate::ui::edit::PickKind::Track, except: Some(id) });
            }
            Act::ToExtra => {
                if let Some(d) = d {
                    self.to_extra = Some(super::to_extra::ToExtra::open(d.id, &d.title));
                }
            }
            Act::ToggleEdit => shell.act(Action::ToggleEditMode),
            Act::Note(note, title) => {
                let found = d.and_then(|d| d.notes.iter().find(|n| Some(n.id) == note));
                self.notes.open(crate::ui::edit::notes::Owner::Track(id), found, &title);
                self.reveal = Some((Reveal::Notes, true));
            }
            Act::PasteNotes => {
                let made = self.notes.add_files(crate::ui::edit::notes::Owner::Track(id), crate::ui::files::clipboard_files());
                if made == 0 {
                    shell.playlists.notice = Some(("No text files in the clipboard (copy .txt, .md or .nfo files in a file manager first).".into(), std::time::Instant::now()));
                } else {
                    self.reveal = Some((Reveal::Notes, true));
                }
            }
            Act::EditVersion(variant) => {
                if let Some(editor) = shell.track_editors.get_mut(&id) {
                    editor.set_variant(variant);
                }
            }
            Act::NewVersion(label) => {
                if let Some(from) = version {
                    self.versions.make(shell, id, &label, from);
                }
            }
            Act::RenameVersion(variant, label) => self.versions.rename(shell, id, variant, &label),
            Act::ShowVersion(variant) => self.versions.make_shown(shell, id, variant),
        }
    }

    /// The commandline's changes saved (Ctrl+Enter): sent one after another; and what the
    /// server said about those sent (one that failed is staged again, saying why).
    fn answers(&mut self, shell: &mut Shell) {
        let mut failed = Vec::new();
        if let Some(said) = self.sending.answers(&mut failed) {
            for track in std::mem::take(&mut self.sent_to) {
                shell.track_details.refresh(track);
                if self.sending.count > 0 {
                    self.sent_to.push(track);
                }
            }
            shell.flags.refresh(&shell.api, shell.runtime.handle(), &shell.waker);
            shell.act(Action::RefreshLibrary);
            if !said.is_empty() {
                shell.playlists.notice = Some((said.join(" "), std::time::Instant::now()));
            }
        }
        for s in failed {
            let (track, edit) = s.edit;
            let again = pc::Staged { text: s.text, label: s.label, edit, failed: s.failed };
            shell.track_editors.entry(track).or_default().restage(vec![again]);
        }
        if let Some(copy) = self.copied.lock().unwrap().take() {
            shell.act(Action::Go(Page::Track(copy)));
        }
    }

    /// Sends the changes Ctrl+Enter saved in the commandline (`track`'s).
    fn send(&mut self, shell: &Shell, track: Uuid, out: Vec<pc::Staged<tc::Edit>>) {
        if out.is_empty() {
            return;
        }
        if !self.sent_to.contains(&track) {
            self.sent_to.push(track);
        }
        let copied = self.copied.clone();
        let changes = out.into_iter().map(|s| pc::Staged { text: s.text, label: s.label, edit: (track, s.edit), failed: None }).collect();
        self.sending.spawn_in_order(shell, changes, move |api, ctx, (track, edit)| {
            let copied = copied.clone();
            async move { tc::send(&api, &ctx, track, edit, &copied).await }
        });
    }

    /// The track's editor (edit mode), under the bar choosing which version it edits; its
    /// line is the page's commandline. Kept in the shell per track, so changes not applied
    /// yet are still there after looking elsewhere. The page's changes saved in it are sent.
    fn edit(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Arc<Catalog>, d: &TrackDetail, here: &tc::Here) {
        // Taken out of the shell while it's shown (showing it needs the shell too: Rust
        // allows only one mutable borrow of it at a time), then put back.
        let mut editor = shell.track_editors.remove(&d.id).unwrap_or_default();
        // Enter (outside a field) or Ctrl+E: the cursor to its line.
        let ctx = ui.ctx().clone();
        let free = !shell.palette_open && !shell.modal_was_open && !editor.takes_keys();
        let enter = free && !ctx.egui_wants_keyboard_input() && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        if enter || (free && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::E))) {
            editor.opened();
        }
        // A version just saved as new is chosen for editing, so it isn't lost from view.
        editor.choose_new_version(&d.variants);
        let editing = editor.variant().filter(|v| d.variants.iter().any(|x| x.id == *v)).or(d.primary_variant_id).or_else(|| d.variants.first().map(|v| v.id));
        if let Some(editing) = editing
            && let Some(other) = self.versions.show(ui, shell, d, editing, editor.has_metadata_changes())
        {
            editor.set_variant(other);
        }
        editor.show_on_page(ui, shell, catalog, here);
        let out = editor.take_page_edits();
        shell.track_editors.insert(d.id, editor);
        self.send(shell, d.id, out);
    }

    /// Edit mode: its lyrics entries, one open in a form.
    fn edit_lyrics(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Catalog, d: &TrackDetail, player: &PlayerView, folds: &mut Vec<(Reveal, bool)>) {
        let open = self.lyrics_editor.dirty() || d.lyrics.is_empty();
        let set = self.set(Reveal::EditLyrics);
        let shown = section_set(ui, &format!("Edit lyrics ({})", d.lyrics.len()), open, set, |ui| self.lyrics_editor.show(ui, shell, catalog, d, player));
        folds.push((Reveal::EditLyrics, shown));
    }

    /// Whether the commandline opens (true) or closes this section this frame.
    fn set(&self, section: Reveal) -> Option<bool> {
        self.revealing.filter(|r| r.0 == section).map(|r| r.1)
    }

    /// The sections that are for looking at: lyrics, credits, relations, the file,
    /// versions, sources, merges, covers, the file's tags, history. Each said in `folds`,
    /// open or not.
    #[allow(clippy::too_many_arguments)]
    fn view_sections(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Arc<Catalog>, d: &Arc<TrackDetail>, is_playing: bool, player: &PlayerView, folds: &mut Vec<(Reveal, bool)>) {
        let d: &TrackDetail = d;
        if !d.lyrics.is_empty() {
            let set = self.set(Reveal::Lyrics);
            folds.push((Reveal::Lyrics, section_set(ui, "Lyrics", true, set, |ui| self.lyrics(ui, shell, d, is_playing, player))));
        }
        if crate::ui::edit::notes::NotesView::worth_showing(shell, &d.notes) {
            let count = d.notes.iter().filter(|n| !n.hidden).count();
            let set = self.set(Reveal::Notes);
            let shown = section_set(ui, &format!("Notes ({count})"), true, set, |ui| self.notes.show(ui, shell, crate::ui::edit::notes::Owner::Track(d.id), &d.notes, false, true));
            folds.push((Reveal::Notes, shown));
        }
        if crate::ui::edit::extras::ExtrasView::worth_showing(shell, &d.extras) {
            let count = d.extras.iter().filter(|e| !e.hidden).count();
            let restricted = catalog.track_index(d.id).is_some_and(|i| catalog.track_at(i).is_restricted());
            let set = self.set(Reveal::Extras);
            let shown = section_set(ui, &format!("Extras ({count})"), true, set, |ui| {
                self.extras.show(ui, shell, crate::ui::edit::extras::Owner::Track(d.id), &d.extras, restricted, true)
            });
            folds.push((Reveal::Extras, shown));
        }
        folds.push((Reveal::Credits, section_set(ui, "Credits", true, self.set(Reveal::Credits), |ui| credits(ui, shell, d))));
        if !d.relations.is_empty() {
            folds.push((Reveal::Related, section_set(ui, "Related tracks", true, self.set(Reveal::Related), |ui| relations(ui, shell, d))));
        }
        let set = self.set(Reveal::File);
        let shown = section_set(ui, "File", true, set, |ui| {
            file(ui, shell, d);
            ui.add_space(6.0);
            if ui
                .button("Compare with local file…")
                .on_hover_text("Listen to a file on this computer side by side with this track before uploading or replacing it")
                .clicked()
            {
                crate::ui::files::choose(
                    shell,
                    "Compare with local file",
                    ("Audio files", super::compare_local::AUDIO_EXTENSIONS),
                    false,
                    &self.compare_pick,
                );
            }
            if shell.edit_mode {
                self.origin.show(ui, shell, d);
            }
        });
        folds.push((Reveal::File, shown));
        if d.variants.len() > 1 {
            let shown = section_set(ui, &format!("Versions ({})", d.variants.len()), false, self.set(Reveal::Versions), |ui| {
                for v in &d.variants {
                    let primary = if Some(v.id) == d.primary_variant_id { "  · shown" } else { "" };
                    let title = v.data.get("title").and_then(|t| t.as_str()).unwrap_or("");
                    ui.label(RichText::new(format!("{}{primary}", v.label)).font(font(13.5, semibold())));
                    if !title.is_empty() {
                        ui.label(RichText::new(title).color(P.muted));
                    }
                    ui.add_space(4.0);
                }
            });
            folds.push((Reveal::Versions, shown));
        }
        if !d.sources.is_empty() {
            folds.push((Reveal::Sources, section_set(ui, &format!("Sources ({})", d.sources.len()), false, self.set(Reveal::Sources), |ui| sources(ui, &d.sources))));
        }
        // Undoing one edits both tracks: edit mode only.
        if shell.edit_mode && !d.merges.is_empty() {
            let set = self.set(Reveal::Merges);
            folds.push((Reveal::Merges, section_set(ui, "Merged into this track", true, set, |ui| self.merges(ui, shell, d))));
        }
        if shell.edit_mode {
            let shown = section_set(ui, &format!("Covers ({})", d.covers.len()), false, self.set(Reveal::Covers), |ui| {
                self.covers.show(ui, shell, crate::ui::edit::cover_list::Owner::Track(d.id), &d.covers, false);
            });
            folds.push((Reveal::Covers, shown));
        } else if d.covers.len() > 1 || d.covers.iter().any(|c| c.description.is_some() || !c.sources.is_empty()) {
            let shown = section_set(ui, &format!("Covers ({})", d.covers.len()), false, self.set(Reveal::Covers), |ui| {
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
            folds.push((Reveal::Covers, shown));
        }
        if d.file.embedded_tags.as_object().is_some_and(|t| !t.is_empty()) {
            folds.push((Reveal::Tags, section_set(ui, "Tags in the file", false, self.set(Reveal::Tags), |ui| json_grid(ui, "embedded-tags", &d.file.embedded_tags))));
        }
        if let Some(revisions) = d.revisions.as_ref().filter(|r| !r.is_empty()) {
            let open = shell.edit_mode;
            let set = self.set(Reveal::History);
            let shown = section_set(ui, &format!("History ({})", revisions.len()), open, set, |ui| self.history.show(ui, shell, catalog, d));
            folds.push((Reveal::History, shown));
        }
    }

    /// "Merge with another track…" (edit mode): the other one is picked in the palette,
    /// then both are shown side by side, this one on the left (kept; `s` swaps). True
    /// while the merge view is shown (in place of the rest of the page).
    fn merge_with(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Arc<Catalog>, d: &TrackDetail, player: &PlayerView) -> bool {
        use super::merge::{MergeView, Outcome};
        if self.picking_merge
            && let Some(picked) = shell.picker.take()
        {
            self.picking_merge = false;
            match picked.id {
                Some(other) if picked.kind == crate::ui::edit::PickKind::Track && other != d.id => self.merge = Some(MergeView::new(d.id, other)),
                _ => {}
            }
        }
        if let Some(popup) = &mut self.to_extra
            && popup.show(shell)
        {
            self.to_extra = None;
        }
        let Some(view) = self.merge.as_mut() else {
            if let Some(extra) = d.made_from_extra {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Made from an extra (its file was one).").color(P.muted));
                    if ui.button("Open the extra (to undo it)").clicked() {
                        shell.act(Action::Go(Page::Extra(extra)));
                    }
                });
            }
            ui.horizontal(|ui| {
                if ui.button("Merge with another track…  (Ctrl+M)").on_hover_text("The same song twice: choose the other one, then compare them side by side").clicked() {
                    self.picking_merge = true;
                    shell.act(Action::Pick { kind: crate::ui::edit::PickKind::Track, except: Some(d.id) });
                }
                let tip = "Imported as a track but isn't one (vocals, a stem, a clip): an extra of the song it belongs to. Shows what happens first; can be undone";
                if ui.button("Turn into an extra…").on_hover_text(tip).clicked() {
                    self.to_extra = Some(super::to_extra::ToExtra::open(d.id, &d.title));
                }
                if shell.account.can("upload") && shell.account.can("edit_metadata") {
                    let tip = "A copy of this track, e.g. to make one of its previous files a track of its own";
                    if ui.add_enabled(!self.duplicating, egui::Button::new("Duplicate this track…")).on_hover_text(tip).clicked() {
                        self.duplicate_asked = true;
                        self.duplicate_error = None;
                    }
                }
            });
            self.duplicate(ui, shell, d);
            ui.add_space(6.0);
            return false;
        };
        let pair = (view.left, view.right);
        shell.form_dirty = true;
        shell.page_takes_space = true;
        match view.show(ui, shell, catalog, player) {
            Some(Outcome::Merged { kept, gone }) => {
                self.merge = None;
                shell.track_details.refresh(kept);
                shell.track_editors.remove(&gone);
                shell.flags.refresh(&shell.api, shell.runtime.handle(), &shell.waker);
                shell.act(Action::RefreshLibrary);
                if kept != d.id {
                    shell.act(Action::Go(Page::Track(kept)));
                }
            }
            Some(Outcome::Shared) => {
                self.merge = None;
                shell.track_details.refresh(pair.0);
                shell.track_details.refresh(pair.1);
                shell.flags.refresh(&shell.api, shell.runtime.handle(), &shell.waker);
                shell.act(Action::RefreshLibrary);
            }
            Some(Outcome::NotSame | Outcome::Closed) => self.merge = None,
            None => {}
        }
        true
    }

    /// "Duplicate this track…": what the copy gets, asked first; then its page.
    fn duplicate(&mut self, ui: &mut egui::Ui, shell: &mut Shell, d: &TrackDetail) {
        if let Some(answer) = self.duplicate_answer.lock().unwrap().take() {
            self.duplicating = false;
            match answer {
                Ok(copy) => {
                    shell.act(Action::RefreshLibrary);
                    shell.act(Action::Go(Page::Track(copy)));
                }
                Err(err) => self.duplicate_error = Some(err),
            }
        }
        if self.duplicating {
            ui.label(RichText::new("Duplicating…").color(P.muted));
        }
        if let Some(err) = &self.duplicate_error {
            ui.label(RichText::new(format!("Couldn't duplicate it: {err}")).color(P.danger));
        }
        if !self.duplicate_asked {
            return;
        }
        ui.label(
            RichText::new(format!(
                "A new track: “{}” with this metadata and status, playing the same file, with the same previous files, copies of the covers and the same access. Not its albums, relations, lyrics, sources or plays. To have it play one of the previous files, use that file on the copy's page.",
                d.title
            ))
            .color(P.text),
        );
        ui.horizontal(|ui| {
            if ui.button("Duplicate it").clicked() {
                self.duplicate_asked = false;
                self.duplicating = true;
                let (api, answer, ctx, id) = (shell.api.clone(), self.duplicate_answer.clone(), shell.ctx.clone(), d.id);
                shell.runtime.spawn(async move {
                    #[derive(serde::Deserialize)]
                    struct Copy {
                        track_id: Uuid,
                    }
                    let result = api
                        .send_json::<Copy>(reqwest::Method::POST, &format!("/api/tracks/{id}/duplicate"), Some(serde_json::json!({ "reason": "" })))
                        .await
                        .map(|c| c.track_id)
                        .map_err(|err| err.message);
                    *answer.lock().unwrap() = Some(result);
                    ctx.request_repaint();
                });
            }
            if ui.button("Cancel").clicked() {
                self.duplicate_asked = false;
            }
        });
    }

    /// The merges into this track, newest first, each with Undo when it can be (the
    /// newest first: a later merge may depend on an earlier one). Undo asks first, and
    /// says what it does.
    fn merges(&mut self, ui: &mut egui::Ui, shell: &mut Shell, d: &TrackDetail) {
        if let Some(answer) = self.undo_answer.lock().unwrap().take() {
            self.undoing = None;
            if answer.is_ok() {
                shell.track_details.refresh(d.id);
                shell.flags.refresh(&shell.api, shell.runtime.handle(), &shell.waker);
                shell.act(Action::RefreshLibrary);
            }
            self.undo_result = Some(answer);
        }
        let can = shell.account.can("replace_file");
        let newest_open = d.merges.iter().find(|m| m.undone_at.is_none()).map(|m| m.id);
        for m in &d.merges {
            let by = m.merged_by.as_deref().map(|b| format!(" by {b}")).unwrap_or_default();
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("{} · {}{by}", m.from_title, day(&m.merged_at)));
                if m.undone_at.is_some() {
                    ui.label(RichText::new("· undone").color(P.faint));
                    if widgets::link(ui, "its page", font(13.0, medium()), P.muted) {
                        shell.act(Action::Go(Page::Track(m.from_track_id)));
                    }
                } else if !m.undo_blockers.is_empty() {
                    ui.label(RichText::new(format!("· can't be undone: {}", m.undo_blockers.join("; "))).color(P.faint));
                } else if Some(m.id) != newest_open {
                    ui.label(RichText::new("· undo the newer merges first").color(P.faint));
                } else if self.undoing == Some(m.id) {
                    ui.label(RichText::new("· undoing…").color(P.muted));
                } else if can && self.undo_asked != Some(m.id) && ui.small_button("Undo…").clicked() {
                    self.undo_asked = Some(m.id);
                    self.undo_result = None;
                }
            });
            if self.undo_asked == Some(m.id) {
                ui.label(
                    RichText::new(format!(
                        "Undoing gives “{}” back as its own track, as it was before the merge (its file, metadata, covers and the rest), and takes back what the merge changed on this one.",
                        m.from_title
                    ))
                    .color(P.text),
                );
                ui.horizontal(|ui| {
                    if ui.button("Undo the merge").clicked() {
                        self.undo_asked = None;
                        self.undoing = Some(m.id);
                        let (api, answer, ctx, merge) = (shell.api.clone(), self.undo_answer.clone(), shell.ctx.clone(), m.id);
                        shell.runtime.spawn(async move {
                            #[derive(serde::Deserialize)]
                            struct Undone {
                                restored_track_id: Uuid,
                            }
                            let result = api
                                .send_json::<Undone>(reqwest::Method::POST, &format!("/api/track-merges/{merge}/undo"), Some(serde_json::json!({ "reason": "" })))
                                .await
                                .map(|u| u.restored_track_id)
                                .map_err(|err| err.message);
                            *answer.lock().unwrap() = Some(result);
                            ctx.request_repaint();
                        });
                    }
                    if ui.button("Cancel").clicked() {
                        self.undo_asked = None;
                    }
                });
            }
        }
        if !can {
            ui.label(RichText::new("Undoing a merge changes which file a track plays: it needs the replace_file permission.").color(P.faint).small());
        }
        match &self.undo_result {
            Some(Ok(restored)) => {
                let restored = *restored;
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Undone: the merged track is back.").color(P.accent));
                    if widgets::link(ui, "Go to it", font(13.0, medium()), P.text) {
                        shell.act(Action::Go(Page::Track(restored)));
                    }
                });
            }
            Some(Err(err)) => {
                ui.label(RichText::new(format!("Couldn't undo it: {err}")).color(P.danger));
            }
            None => {}
        }
    }

    /// The lyrics: synced ones as lines, the current one lit (and kept in view) while
    /// this track plays; a click on a line jumps there. Several entries: chips to choose.
    fn lyrics(&mut self, ui: &mut egui::Ui, shell: &mut Shell, d: &TrackDetail, is_playing: bool, player: &PlayerView) {
        let synced = d.lyrics.get(self.lyrics.min(d.lyrics.len() - 1)).is_some_and(|e| e.is_synced);
        if d.lyrics.len() > 1 || synced {
            ui.horizontal(|ui| {
                if d.lyrics.len() > 1 {
                    for (n, l) in d.lyrics.iter().enumerate() {
                        let mut name = l.language.clone().unwrap_or_else(|| format!("Lyrics {}", n + 1));
                        if l.is_official {
                            name.push_str(" · official");
                        }
                        if widgets::chip(ui, &name, self.lyrics == n) {
                            self.lyrics = n;
                            self.followed_line = None;
                        }
                    }
                }
                if d.lyrics.get(self.lyrics.min(d.lyrics.len() - 1)).is_some_and(|e| e.is_synced) {
                    widgets::lyrics_bluetooth_chip(ui, "track-lyrics-bt", shell);
                }
            });
            ui.add_space(8.0);
        }
        let Some(entry) = d.lyrics.get(self.lyrics.min(d.lyrics.len() - 1)) else { return };
        lyrics_lines(ui, shell, entry, is_playing, player, &mut self.followed_line, 15.0);
        if !is_playing && entry.is_synced {
            ui.add_space(4.0);
            ui.label(RichText::new("Play the track to follow along").color(P.faint).small());
        }
    }
}

/// Lyrics: synced ones as lines, the current one lit (and scrolled to the middle when it
/// changes; `followed` remembers the last) while the track plays, a click on a line
/// jumping there; others as text. `size`: the lines' font size.
pub fn lyrics_lines(
    ui: &mut egui::Ui,
    shell: &mut Shell,
    entry: &crate::details::Lyrics,
    is_playing: bool,
    player: &PlayerView,
    followed: &mut Option<usize>,
    size: f32,
) {
    let (lines, sections) = if entry.is_synced { lyrics::parse_with_sections(&entry.body) } else { Default::default() };
    if lines.is_empty() {
        for block in lyrics::blocks(&entry.body) {
            match block {
                lyrics::Block::Heading(section) => lyrics_heading(ui, shell, &section, false, size),
                lyrics::Block::Text(text) => {
                    ui.add(egui::Label::new(RichText::new(text).font(font(size, medium())).color(P.text)).wrap());
                }
            }
        }
        return;
    }
    let current = if is_playing {
        let delay_ms = lyrics::delay_at_speed(shell.settings.lyrics_delay_ms(), shell.settings.playback_speed);
        lyrics::current_with_delay(&lines, player.position_now(), delay_ms)
    } else {
        None
    };
    if is_playing && !player.paused {
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
    let current_section = current.and_then(|c| lines[c].section);
    for (n, line) in lines.iter().enumerate() {
        // A new part of the song: its heading first.
        if let Some(index) = line.section
            && (n == 0 || lines[n - 1].section != line.section)
        {
            lyrics_heading(ui, shell, &sections[index], current_section == Some(index), size);
        }
        let now = current == Some(n);
        let color = if now { P.accent } else if current.is_some_and(|c| n < c) { P.faint } else { P.muted };
        let text = if line.text.is_empty() { "♪" } else { &line.text };
        let label = egui::Label::new(RichText::new(text).font(font(if now { size * 1.2 } else { size }, if now { semibold() } else { medium() })).color(color));
        let response = ui.add(label.wrap().sense(Sense::click()));
        if now && *followed != Some(n) {
            *followed = Some(n);
            response.scroll_to_me(Some(egui::Align::Center));
        }
        if is_playing && response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            shell.act(Action::SeekTo(line.at));
        }
    }
}

/// A part of the song's heading in the lyrics ("VERSE 1 · Wrenfield"), lit while it's sung;
/// who sings it as links, where the name is one artist in the library.
fn lyrics_heading(ui: &mut egui::Ui, shell: &mut Shell, section: &lyrics::Section, lit: bool, size: f32) {
    ui.add_space(size * 0.7);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let small = font(size * 0.75, semibold());
        ui.label(RichText::new(section.label.to_uppercase()).font(small.clone()).color(if lit { P.accent } else { P.faint }));
        for (i, name) in section.artists.iter().enumerate() {
            ui.label(RichText::new(if i == 0 { "  ·  " } else { ", " }).font(small.clone()).color(P.faint));
            match artist_named(ui.ctx(), shell, name) {
                Some(id) => {
                    if widgets::link(ui, name, small.clone(), P.muted) {
                        shell.act(Action::Go(Page::Artist(id)));
                    }
                }
                None => {
                    ui.label(RichText::new(name).font(small.clone()).color(P.muted));
                }
            }
        }
    });
    ui.add_space(2.0);
}

/// The artist in the library with this name (any case), if there's exactly one. Looked
/// up once per name and library (kept in egui's memory).
fn artist_named(ctx: &egui::Context, shell: &Shell, name: &str) -> Option<Uuid> {
    type Found = std::collections::HashMap<String, Option<Uuid>>;
    let key = egui::Id::unique(("lyrics-artist-names", shell.generation));
    let name = name.to_lowercase();
    if let Some(found) = ctx.memory_mut(|m| m.data.get_temp_mut_or_default::<Found>(key).get(&name).copied()) {
        return found;
    }
    let catalog = shell.catalog.value.clone()?;
    let mut matches = catalog.artists.iter().filter(|a| a.name.to_lowercase() == name);
    let found = match (matches.next(), matches.next()) {
        (Some(one), None) => Some(one.id),
        _ => None,
    };
    ctx.memory_mut(|m| m.data.get_temp_mut_or_default::<Found>(key).insert(name, found));
    found
}

/// A section with a heading; closed ones open on a click (the album page's too).
pub fn section(ui: &mut egui::Ui, title: &str, open: bool, add: impl FnOnce(&mut egui::Ui)) {
    section_at(ui, title, open, false, add);
}

/// A section; `reveal`: opened (if it was closed) and scrolled to.
pub(super) fn section_at(ui: &mut egui::Ui, title: &str, open: bool, reveal: bool, add: impl FnOnce(&mut egui::Ui)) {
    section_set(ui, title, open, reveal.then_some(true), add);
}

/// A section; `set`: opened (and scrolled to) or closed this frame, as if clicked. Returns
/// whether it's open (for a commandline that opens and closes it).
pub(super) fn section_set(ui: &mut egui::Ui, title: &str, open: bool, set: Option<bool>, add: impl FnOnce(&mut egui::Ui)) -> bool {
    let salt = title.split(" (").next().unwrap_or(title);
    let shown = egui::CollapsingHeader::new(RichText::new(title).font(font(17.0, bold()))).id_salt(salt).default_open(open).open(set).show(ui, |ui| {
        ui.add_space(4.0);
        add(ui);
        ui.add_space(8.0);
    });
    #[cfg(debug_assertions)]
    crate::ui::shots::register_collapsing_id(ui, shown.header_response.id, salt, title);
    if set == Some(true) {
        shown.header_response.scroll_to_me(Some(egui::Align::Min));
    }
    ui.add_space(6.0);
    shown.openness > 0.5
}

/// The parts of the page there are now (for the commandline), as `view_sections` and
/// edit mode draw them.
fn sections(shell: &Shell, d: &TrackDetail) -> Vec<Reveal> {
    let edit = shell.edit_mode;
    [
        (Reveal::EditLyrics, edit),
        (Reveal::Lyrics, !d.lyrics.is_empty()),
        (Reveal::Notes, crate::ui::edit::notes::NotesView::worth_showing(shell, &d.notes)),
        (Reveal::Extras, crate::ui::edit::extras::ExtrasView::worth_showing(shell, &d.extras)),
        (Reveal::Credits, true),
        (Reveal::Related, !d.relations.is_empty()),
        (Reveal::File, true),
        (Reveal::Versions, d.variants.len() > 1),
        (Reveal::Sources, !d.sources.is_empty()),
        (Reveal::Merges, edit && !d.merges.is_empty()),
        (Reveal::Covers, if shell.edit_mode { true } else { d.covers.len() > 1 || d.covers.iter().any(|c| c.description.is_some() || !c.sources.is_empty()) }),
        (Reveal::Tags, d.file.embedded_tags.as_object().is_some_and(|t| !t.is_empty())),
        (Reveal::History, d.revisions.as_ref().is_some_and(|r| !r.is_empty())),
    ]
    .into_iter()
    .filter_map(|(r, there)| there.then_some(r))
    .collect()
}

/// Plays it, then the rest of its album (or just it).
fn play(shell: &mut Shell, catalog: &Catalog, id: Uuid) {
    let Some(index) = catalog.track_index(id) else { return };
    match catalog.track_at(index).albums().first() {
        Some(album) => {
            let tracks = catalog.album_tracks(album.0).to_vec();
            let start = tracks.iter().position(|&t| t == index).unwrap_or(0);
            shell.act(Action::Play { tracks, start });
        }
        None => shell.act(Action::Play { tracks: vec![index], start: 0 }),
    }
}

/// Every credit, by role: the artist (a link) and the name it's credited under.
fn credits(ui: &mut egui::Ui, shell: &mut Shell, d: &TrackDetail) {
    // A fixed order, each role once; any role not listed follows.
    let roles: Vec<&str> = {
        let mut roles: Vec<&str> = ["primary", "featured", "producer"].into_iter().filter(|r| d.credits.iter().any(|c| c.role == *r)).collect();
        for c in &d.credits {
            if !roles.contains(&c.role.as_str()) {
                roles.push(c.role.as_str());
            }
        }
        roles
    };
    if roles.is_empty() {
        ui.label(RichText::new(format!("No credits (the artist text is “{}”)", d.artist_display)).color(P.muted));
    }
    egui::Grid::new("credits").num_columns(2).spacing([24.0, 6.0]).show(ui, |ui| {
        for role in roles {
            ui.label(RichText::new(capitalized(role)).color(P.faint));
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                for (n, c) in d.credits.iter().filter(|c| c.role == role).enumerate() {
                    if n > 0 {
                        ui.label(RichText::new(", ").color(P.faint));
                    }
                    let name = c.alias.clone().unwrap_or_else(|| c.artist_name.clone());
                    if widgets::link(ui, &name, font(14.0, medium()), P.text) {
                        shell.act(Action::Go(Page::Artist(c.artist_id)));
                    }
                    if c.alias.is_some() {
                        ui.label(RichText::new(format!(" (credited as, for {})", c.artist_name)).color(P.faint).small());
                    }
                }
            });
            ui.end_row();
        }
    });
}

/// Relations as sentences: "%A is a remix of %B", the other track a link.
fn relations(ui: &mut egui::Ui, shell: &mut Shell, d: &TrackDetail) {
    for r in &d.relations {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let sentence = r.template.replace("%A", "This track");
            let (before, after) = sentence.split_once("%B").unwrap_or((&sentence, ""));
            ui.label(RichText::new(before).color(P.muted));
            if widgets::link(ui, &format!("{} — {}", r.title, r.artist_display), font(14.0, medium()), P.text) {
                shell.act(Action::Go(Page::Track(r.track_id)));
            }
            ui.label(RichText::new(after).color(P.muted));
        });
    }
}

/// The file: its format and quality, whether it's an original file (and its name), the
/// name it was uploaded as, where it came from, other tracks playing it, earlier files.
fn file(ui: &mut egui::Ui, shell: &mut Shell, d: &TrackDetail) {
    let f = &d.file;
    if let Some(name) = &f.original_filename {
        egui::Frame::NONE.fill(P.accent_soft).corner_radius(8).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
            ui.label(RichText::new(format!("Original file · {name}")).font(font(13.5, semibold())).color(P.accent));
        });
        ui.add_space(6.0);
    }
    let mut quality = Vec::new();
    if let Some(codec) = &f.codec {
        quality.push(codec.to_uppercase());
    }
    if let Some(rate) = f.sample_rate {
        quality.push(format!("{} kHz", rate as f32 / 1000.0));
    }
    if let Some(depth) = f.bit_depth {
        quality.push(format!("{depth}-bit"));
    }
    if let Some(bitrate) = f.bitrate {
        quality.push(format!("{bitrate} kbps"));
    }
    match f.channels {
        Some(1) => quality.push("mono".into()),
        Some(2) | None => {}
        Some(n) => quality.push(format!("{n} channels")),
    }
    quality.push(format!("{:.1} MB", f.size_bytes as f64 / 1_000_000.0));
    egui::Grid::new("file").num_columns(2).spacing([24.0, 6.0]).show(ui, |ui| {
        ui.label(RichText::new("Format").color(P.faint));
        ui.label(quality.join("  ·  "));
        ui.end_row();
        ui.label(RichText::new("Uploaded as").color(P.faint));
        ui.label(format!("{} · {}", f.uploaded_filename, day(&f.uploaded_at)));
        ui.end_row();
        if let Some(origin) = &f.origin {
            ui.label(RichText::new("From").color(P.faint));
            ui.vertical(|ui| {
                let id = origin.external_id.as_deref().map(|i| format!(" · {i}")).unwrap_or_default();
                ui.label(format!("{}{id}", origin.platform));
                links_in(ui, &origin.data);
            });
            ui.end_row();
        }
        if !d.file_shared_with.is_empty() {
            ui.label(RichText::new("Also played by").color(P.faint));
            ui.vertical(|ui| {
                for s in &d.file_shared_with {
                    if widgets::link(ui, &format!("{} — {}", s.title, s.artist_display), font(14.0, medium()), P.text) {
                        shell.act(Action::Go(Page::Track(s.id)));
                    }
                }
            });
            ui.end_row();
        }
        ui.label(RichText::new("SHA-256").color(P.faint));
        ui.add(egui::Label::new(RichText::new(&f.sha256).monospace().color(P.faint).small()).selectable(true));
        ui.end_row();
        if let Some(path) = shell.local_path(&f.sha256) {
            let text = path.to_string_lossy();
            ui.label(RichText::new("On disk").color(P.faint));
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::Label::new(RichText::new(text.as_ref()).monospace().color(P.faint).small()).selectable(true));
                if widgets::chip(ui, "Copy", false) {
                    ui.ctx().copy_text(text.into_owned());
                    shell.playlists.notice = Some(("Copied local file path".into(), std::time::Instant::now()));
                }
            });
            ui.end_row();
        }
    });
    // Whether it's an original file: corrected by hand (edit mode, `edit_files`), and the
    // changes of it.
    crate::ui::edit::og_file::show(ui, shell, d);
    if let Some(history) = d.file_history.as_ref().filter(|h| !h.is_empty()) {
        ui.add_space(8.0);
        ui.label(RichText::new(format!("Earlier files ({})", history.len())).font(font(14.0, semibold())));
        // Playing one again (edit mode, `replace_file`): the request's state, kept in egui's
        // memory for this track. The current file becomes an earlier one in turn.
        let can_switch = shell.edit_mode && shell.account.can("replace_file");
        let switching: UseFile = ui.ctx().data_mut(|m| m.get_temp_mut_or_default::<UseFile>(egui::Id::unique(("use-file", d.id))).clone());
        let answer = switching.lock().unwrap().1.take();
        match answer {
            Some(Ok(())) => {
                shell.track_details.refresh(d.id);
                shell.act(Action::RefreshLibrary);
            }
            Some(Err(err)) => {
                ui.label(RichText::new(format!("Couldn't switch files: {err}")).color(P.danger));
                switching.lock().unwrap().1 = Some(Err(err));
            }
            None => {}
        }
        let mut offered = std::collections::HashSet::new();
        for h in history {
            let name = h.old_original_filename.clone().map(|n| format!("original file “{n}”")).unwrap_or_else(|| h.old_uploaded_filename.clone());
            let state = if h.old_purged_at.is_some() {
                " · purged"
            } else if h.old_trashed_at.is_some() {
                " · in the trash"
            } else {
                ""
            };
            let codec = h.old_codec.clone().unwrap_or_default().to_uppercase();
            let bitrate = h.old_bitrate.map(|b| format!(" {b} kbps")).unwrap_or_default();
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "{name} · {codec}{bitrate} · {:.1} MB · replaced {}{state}",
                    h.old_size_bytes as f64 / 1_000_000.0,
                    day(&h.replaced_at)
                ));
                // Once per file (it may have been replaced more than once), not the one it plays.
                let usable = h.old_purged_at.is_none() && h.old_file_id != d.file.id && offered.insert(h.old_file_id);
                if can_switch && usable {
                    let sending = switching.lock().unwrap().0;
                    let tip = "The track plays this file from now on; the one it plays now becomes an earlier file";
                    if ui.add_enabled(!sending, egui::Button::new("Play this file again").small()).on_hover_text(tip).clicked() {
                        use_previous_file(shell, &switching, d.id, h.old_file_id);
                    }
                }
            });
            if let Some(origin) = &h.old_origin {
                let id = origin.external_id.as_deref().map(|i| format!(" · {i}")).unwrap_or_default();
                ui.label(RichText::new(format!("from {}{id}", origin.platform)).color(P.muted).small());
                links_in(ui, &origin.data);
            }
            if !h.reason.is_empty() {
                ui.label(RichText::new(&h.reason).color(P.faint).small());
            }
        }
    }
}

/// "Play this file again": on its way, and the server's answer.
type UseFile = Arc<std::sync::Mutex<(bool, Option<Result<(), String>>)>>;

/// The track plays one of its earlier files again (`POST /api/tracks/{id}/use-file`).
fn use_previous_file(shell: &Shell, state: &UseFile, track: Uuid, file: Uuid) {
    state.lock().unwrap().0 = true;
    let (api, ctx, state) = (shell.api.clone(), shell.ctx.clone(), state.clone());
    shell.runtime.spawn(async move {
        let body = serde_json::json!({ "previous_file": file, "reason": "" });
        let result = api.send_json::<serde_json::Value>(reqwest::Method::POST, &format!("/api/tracks/{track}/use-file"), Some(body)).await;
        *state.lock().unwrap() = (false, Some(result.map(|_| ()).map_err(|err| err.message)));
        ctx.request_repaint();
    });
}

/// Sources: the platform and id, and the newest snapshot's data (links clickable).
pub fn sources(ui: &mut egui::Ui, sources: &[Source]) {
    for s in sources {
        let id = s.external_id.as_deref().map(|i| format!(" · {i}")).unwrap_or_default();
        ui.label(RichText::new(format!("{}{id}", s.platform)).font(font(14.0, semibold())));
        if s.secondary_source == Some(true) {
            ui.label(RichText::new("secondary: a copy someone else posted").color(P.faint).small());
        }
        if let Some(snapshot) = s.snapshots.first() {
            ui.label(RichText::new(format!("as of {}", day(&snapshot.captured_at))).color(P.faint).small());
            json_grid(ui, &format!("source-{}-{id}", s.platform), &snapshot.data);
        }
        ui.add_space(6.0);
    }
}

/// The links in some JSON data (a source's `url`, say), clickable.
fn links_in(ui: &mut egui::Ui, data: &serde_json::Value) {
    if let Some(object) = data.as_object() {
        for value in object.values() {
            if let Some(url) = value.as_str().filter(|v| v.starts_with("http")) {
                ui.hyperlink(url);
            }
        }
    }
}

/// A JSON object as a key–value grid: lists joined, links clickable, long values
/// wrapped, nested objects (like a tagged copy's own tags) as grids of their own.
fn json_grid(ui: &mut egui::Ui, id: &str, data: &serde_json::Value) {
    let Some(object) = data.as_object() else {
        ui.add(egui::Label::new(data.to_string()).wrap());
        return;
    };
    // The values' column gets what's left, so long ones wrap instead of running off.
    let values_width = (ui.available_width() - 190.0).max(120.0);
    egui::Grid::new(id).num_columns(2).spacing([24.0, 4.0]).max_col_width(values_width).show(ui, |ui| {
        for (key, value) in object {
            ui.label(RichText::new(key).color(P.faint));
            match value {
                serde_json::Value::String(text) if text.starts_with("http") => {
                    ui.hyperlink(text);
                }
                serde_json::Value::String(text) => {
                    ui.add(egui::Label::new(text).wrap());
                }
                serde_json::Value::Array(items) if items.iter().all(|v| !v.is_object()) => {
                    let joined: Vec<String> = items.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect();
                    ui.add(egui::Label::new(joined.join(" · ")).wrap());
                }
                serde_json::Value::Object(_) => {
                    ui.vertical(|ui| {
                        ui.set_max_width(values_width);
                        json_grid(ui, &format!("{id}/{key}"), value);
                    });
                }
                other => {
                    ui.add(egui::Label::new(other.to_string()).wrap());
                }
            }
            ui.end_row();
        }
    });
}

/// The day of a timestamp ("2026-09-27T12:50:48Z" → "2026-09-27").
fn day(timestamp: &str) -> &str {
    timestamp.get(..10).unwrap_or(timestamp)
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
