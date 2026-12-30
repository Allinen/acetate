//! The pages, one module each, and the pieces around them (sidebar, player bar, login).
//! Each page keeps its own state (filter, sort, selection) here, so going back to a page
//! finds it as it was left.

pub mod album;
pub mod album_commands;
pub mod album_merge;
pub mod album_rows;
pub mod albums;
pub mod artist;
pub mod artist_commands;
pub mod artist_merge;
pub mod artists;
pub mod compare_local;
pub mod grouping;
pub mod incompatible;
pub mod groupings;
pub mod history;
pub mod together;
pub mod login;
pub mod lost_songs;
pub mod now_playing;
pub mod page_commands;
pub mod palette;
pub mod player_bar;
pub mod playlist;
pub mod merge;
pub mod queue;
pub mod review;
pub mod review_bulk;
pub mod review_covers;
pub mod review_proposal;
pub mod review_lost;
pub mod review_proposals;
pub mod unlinked_extras;
pub mod credited_as;
pub mod credited_as_line;
pub mod extra;
pub mod extra_drafts;
pub mod mark_og;
pub mod marking;
pub mod not_imported;
pub mod settings;
pub mod settings_account;
pub mod settings_appearance;
pub mod settings_computer;
pub mod settings_general;
pub mod settings_health;
pub mod settings_mirror;
pub mod settings_server;
pub mod settings_sound;
pub mod settings_users;
pub mod settings_vocabulary;
pub mod sidebar;
pub mod track_table;
pub mod trash;
pub mod changes;
pub mod track;
pub mod track_commands;
pub mod to_collective;
pub mod to_extra;
pub mod tracks;

use eframe::egui::{self, RichText};

use super::theme::{self, PALETTE as P};
use super::{Page, Shell};
use crate::playback::spectrum::Spectrum;
use crate::playback::PlayerView;

/// The id of the current page's filter field (`/` focuses it).
pub const FILTER_ID: &str = "filter";

#[derive(Default)]
pub struct Pages {
    pub login: login::Login,
    pub incompatible: incompatible::Incompatible,
    pub palette: palette::Palette,
    albums: albums::Albums,
    artists: artists::Artists,
    tracks: tracks::Tracks,
    album: album::AlbumPage,
    artist: artist::ArtistPage,
    /// Each playlist page (and Liked songs) visited, with its filter, sorting and scroll:
    /// they're still as left when it's opened again.
    playlists: Vec<(Page, playlist::PlaylistPage)>,
    track: track::TrackPage,
    review: review::Review,
    queue: queue::QueuePage,
    pub settings: settings::SettingsPage,
    pub trash: trash::TrashPage,
    pub changes: changes::ChangesPage,
    pub together: together::TogetherPage,
    grouping: grouping::GroupingPage,
    groupings: groupings::GroupingsPage,
    extra: extra::ExtraPage,
}

impl Pages {
    #[cfg(debug_assertions)]
    pub fn album_mut(&mut self) -> &mut album::AlbumPage {
        &mut self.album
    }

    #[cfg(debug_assertions)]
    pub fn artist(&self) -> &artist::ArtistPage {
        &self.artist
    }

    #[cfg(debug_assertions)]
    pub fn artist_mut(&mut self) -> &mut artist::ArtistPage {
        &mut self.artist
    }

    #[cfg(debug_assertions)]
    pub fn playlist_ref(&self, page: Page) -> Option<&playlist::PlaylistPage> {
        self.playlists.iter().find(|(p, _)| *p == page).map(|(_, pl)| pl)
    }

    #[cfg(debug_assertions)]
    pub fn grouping(&self) -> &grouping::GroupingPage {
        &self.grouping
    }

    #[cfg(debug_assertions)]
    pub fn grouping_mut(&mut self) -> &mut grouping::GroupingPage {
        &mut self.grouping
    }

    #[cfg(debug_assertions)]
    pub fn track_mut(&mut self) -> &mut track::TrackPage {
        &mut self.track
    }

    #[cfg(debug_assertions)]
    pub fn review(&self) -> &review::Review {
        &self.review
    }

    #[cfg(debug_assertions)]
    pub fn review_mut(&mut self) -> &mut review::Review {
        &mut self.review
    }

    #[cfg(debug_assertions)]
    pub fn active_table_mut(&mut self, page: Page) -> Option<&mut track_table::TrackTable> {
        match page {
            Page::Tracks => Some(self.tracks.table_mut()),
            Page::Album(_) => Some(self.album.table_mut()),
            Page::Artist(_) => Some(self.artist.active_table_mut()),
            Page::Playlist(_) | Page::Liked => Some(self.playlist(page).table_mut()),
            Page::Grouping(_) => Some(self.grouping.table_mut()),
            _ => None,
        }
    }

    #[cfg(debug_assertions)]
    pub fn marked_count(&self, page: Page) -> usize {
        match page {
            Page::Tracks => self.tracks.table().marked_count(),
            Page::Album(_) => self.album.table().marked_count(),
            Page::Artist(_) => self.artist.active_table().marked_count(),
            Page::Playlist(_) | Page::Liked => self.playlist_ref(page).map_or(0, |p| p.table().marked_count()),
            Page::Grouping(_) => self.grouping.table().marked_count(),
            Page::Review => self.review.marked_count(),
            _ => 0,
        }
    }

    #[cfg(debug_assertions)]
    pub fn any_table_busy(&self) -> bool {
        self.tracks.table().is_busy()
            || self.album.table().is_busy()
            || self.artist.active_table().is_busy()
            || self.grouping.table().is_busy()
            || self.playlists.iter().any(|(_, p)| p.table().is_busy())
    }

    #[cfg(debug_assertions)]
    pub fn close_modals(&mut self) {
        self.palette.close();
        self.tracks.table_mut().marking_mut().close_all_popups();
        self.album.close_modals();
        self.artist.close_modals();
        for (_, p) in &mut self.playlists {
            p.table_mut().marking_mut().close_all_popups();
        }
        self.grouping.close_modals();
        self.track.close_modals();
        self.review.close_modals();
        self.settings.close_calibrator();
    }

    fn playlist(&mut self, page: Page) -> &mut playlist::PlaylistPage {
        let at = match self.playlists.iter().position(|(p, _)| *p == page) {
            Some(at) => at,
            None => {
                self.playlists.push((page, Default::default()));
                self.playlists.len() - 1
            }
        };
        &mut self.playlists[at].1
    }

    /// A page was opened (not returned to): album and artist pages start at the top.
    pub fn opened(&mut self, page: Page) {
        match page {
            Page::Album(_) => self.album = Default::default(),
            Page::Artist(_) => self.artist = Default::default(),
            Page::Grouping(_) => self.grouping = Default::default(),
            Page::Extra(_) => self.extra = Default::default(),
            Page::Playlist(_) | Page::Liked => self.playlist(page).opened(),
            Page::Track(_) => self.track = Default::default(),
            Page::Queue => self.queue.opened(),
            Page::Review => self.review.opened(),
            _ => {}
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, page: Page, player: &PlayerView, spectrum: &mut Spectrum, dt: f32) {
        if page == Page::NowPlaying {
            now_playing::show(ui, shell, player, spectrum, dt);
            return;
        }
        if page == Page::Queue {
            self.queue.show(ui, shell, player);
            return;
        }
        if page == Page::Settings {
            self.settings.show(ui, shell, player);
            return;
        }
        if page == Page::Trash {
            if shell.connection.is_offline() {
                offline(ui, "The trash");
                return;
            }
            self.trash.show(ui, shell);
            return;
        }
        if page == Page::Together {
            let catalog = shell.catalog.value.clone();
            self.together.show(ui, shell, catalog.as_deref());
            return;
        }
        if page == Page::Changes && shell.connection.is_offline() {
            offline(ui, "Changes");
            return;
        }
        if page == Page::Review && shell.connection.is_offline() {
            offline(ui, "Review");
            return;
        }
        let Some(catalog) = shell.catalog.value.clone() else {
            ui.label(RichText::new(shell.library_status()).color(P.muted));
            return;
        };
        match page {
            Page::Albums => self.albums.show(ui, shell, &catalog),
            Page::Artists => self.artists.show(ui, shell, &catalog),
            Page::Tracks => self.tracks.show(ui, shell, &catalog, player),
            Page::Album(id) => self.album.show(ui, shell, &catalog, id, player),
            Page::Artist(id) => self.artist.show(ui, shell, &catalog, id, player),
            // (Its own id: each keeps its own scroll.)
            Page::Liked => ui.push_id(page_key(page), |ui| self.playlist(page).show_liked(ui, shell, &catalog, player)).inner,
            Page::Playlist(id) => ui.push_id(page_key(page), |ui| self.playlist(page).show(ui, shell, &catalog, id, player)).inner,
            Page::Track(id) => self.track.show(ui, shell, &catalog, id, player),
            Page::Review => self.review.show(ui, shell, &catalog, player),
            Page::Grouping(id) => self.grouping.show(ui, shell, &catalog, id, player),
            Page::Groupings => self.groupings.show(ui, shell, &catalog),
            Page::Extra(id) => self.extra.show(ui, shell, id),
            Page::Changes => self.changes.show(ui, shell, &catalog),
            Page::NowPlaying | Page::Queue | Page::Settings | Page::Trash | Page::Together => {}
        }
    }
}

fn page_key(page: Page) -> String {
    format!("{page:?}")
}

fn track_title(title: &str) -> &str {
    if title.trim().is_empty() { "(no title)" } else { title }
}

/// A page that needs the server, while it's away.
pub fn offline(ui: &mut egui::Ui, what: &str) {
    ui.add_space(24.0);
    ui.label(RichText::new("Offline").font(theme::font(24.0, theme::bold())));
    ui.add_space(6.0);
    ui.label(RichText::new(format!("{what} needs the server, which can't be reached. What's on this computer still plays; the server is asked again now and then (or Try now, in the sidebar).")).color(P.muted));
}

/// Credited artists (producers left out) as links to their pages, each as credited
/// ("credited as" names as written), or `fallback` if there are no credits.
pub fn artist_links(
    ui: &mut egui::Ui,
    shell: &mut Shell,
    catalog: &crate::catalog::Catalog,
    credits: crate::catalog::Credits<'_>,
    fallback: &str,
    font: egui::FontId,
    color: egui::Color32,
) {
    use crate::catalog::model::Role;
    ui.spacing_mut().item_spacing.x = 0.0;
    let shown: Vec<_> = credits.iter().filter(|c| c.1 != Role::Producer).collect();
    if shown.is_empty() {
        ui.add(egui::Label::new(RichText::new(fallback).font(font).color(color)).truncate());
        return;
    }
    for (i, credit) in shown.iter().enumerate() {
        if i > 0 {
            // "feat." before the first featured artist, else a comma.
            let joiner = if credit.1 == Role::Featured && shown[i - 1].1 != Role::Featured { " feat. " } else { ", " };
            ui.label(RichText::new(joiner).font(font.clone()).color(P.faint));
        }
        let name = credit.2.map(str::to_string).or_else(|| catalog.artist(credit.0).map(|a| a.name.clone())).unwrap_or_default();
        if super::widgets::link(ui, &name, font.clone(), color) {
            shell.act(super::Action::Go(Page::Artist(credit.0)));
        }
    }
}

/// The original filename of a track's file, if it's an original file (an og file).
pub fn original_filename(shell: &Shell, track: uuid::Uuid) -> Option<String> {
    let catalog = shell.catalog.value.as_ref()?;
    catalog.track_index(track).and_then(|i| catalog.track_at(i).original_filename().map(str::to_string))
}

/// What plays, as links: the title to its page, the artists to theirs (from the
/// catalog's credits; plain text for a track the catalog doesn't have).
#[allow(clippy::too_many_arguments)]
pub fn playing_links(
    ui: &mut egui::Ui,
    shell: &mut Shell,
    track: uuid::Uuid,
    title: &str,
    artist: &str,
    title_rect: egui::Rect,
    artist_rect: egui::Rect,
    title_font: egui::FontId,
    artist_font: egui::FontId,
) {
    let catalog = shell.catalog.value.clone();
    let t = catalog.as_deref().and_then(|c| c.track(track));
    let layout = egui::Layout::left_to_right(egui::Align::Center);
    let mut title_ui = ui.new_child(egui::UiBuilder::new().max_rect(title_rect).layout(layout));
    match t {
        Some(t) => {
            // An original file's track: its title as in track lists (amber, a wave on hover).
            let clicked = match &t.original_filename() {
                Some(name) => super::widgets::og_link(&mut title_ui, title, title_font, name),
                None => super::widgets::link(&mut title_ui, title, title_font, P.text),
            };
            if clicked {
                shell.act(super::Action::Go(Page::Track(t.id())));
            }
        }
        None => {
            title_ui.add(egui::Label::new(RichText::new(title).font(title_font).color(P.text)).truncate());
        }
    }
    let mut artist_ui = ui.new_child(egui::UiBuilder::new().max_rect(artist_rect).layout(layout));
    match (t, catalog.as_deref()) {
        (Some(t), Some(c)) => artist_links(&mut artist_ui, shell, c, t.credits(), artist, artist_font, P.muted),
        _ => {
            artist_ui.add(egui::Label::new(RichText::new(artist).font(artist_font).color(P.muted)).truncate());
        }
    }
}

/// A page's title with a count next to it.
fn heading(ui: &mut egui::Ui, title: &str, count: usize) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).font(theme::font(30.0, theme::bold())));
        ui.label(RichText::new(super::thousands(count)).color(P.faint).font(theme::font(16.0, theme::medium())));
    });
}

/// Dropdown & pinned-entity state for a list's filter field.
#[derive(Default)]
pub(super) struct FilterPins {
    pub pins: crate::commandline::schema::Pins,
    highlighted: usize,
    dropdown_open: bool,
    dropdown_rect: Option<egui::Rect>,
    dismissed_for: Option<String>,
    cached_rows: Option<(usize, crate::catalog::suggest::FilterScope, String, Vec<crate::commandline::schema::Row>)>,
}

/// The filter field. Esc and Backspace as in any field (`ui::field`); Enter or ↓ leave it
/// too, and the list under it sees them (it moves on to its first row). Arriving on a page
/// puts the cursor here. Returns whether the text changed.
fn filter(ui: &mut egui::Ui, text: &mut String, hint: &str) -> bool {
    let id = egui::Id::unique(FILTER_ID);
    crate::ui::field::keys(ui.ctx(), id, text, crate::ui::field::Rules::default());
    let response = ui.add(
        crate::ui::field::keeps_esc(egui::TextEdit::singleline(text))
            .id(id)
            .hint_text(hint)
            .desired_width(360.0)
            .margin(egui::Margin { left: 12, right: 30, top: 8, bottom: 8 }),
    );
    if text.is_empty() && !response.has_focus() {
        crate::ui::widgets::slash_keycap(ui.painter(), response.rect);
    }
    // Not drawn last pass means the page was just opened. (Keyed by the hint: every page
    // shares the field's id, so going from one page to another has no gap in it.)
    let pass = ui.ctx().cumulative_pass_nr();
    let seen = egui::Id::unique(("filter_seen_pass", hint));
    let last: Option<u64> = ui.ctx().data_mut(|d| d.get_temp(seen));
    ui.ctx().data_mut(|d| d.insert_temp(seen, pass));
    if last.is_none_or(|l| l + 1 < pass) {
        response.request_focus();
    }
    if response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::ArrowDown)) {
        response.surrender_focus();
    }
    response.changed()
}

/// A list's filter field with a floating choice dropdown when typing a `key:` / `key=`
/// value: picking an artist, album, grouping or playlist pins its ID and switches `:` to `=`.
fn filter_with_pins(ui: &mut egui::Ui, catalog: &crate::catalog::Catalog, text: &mut String, state: &mut FilterPins, hint: &str) -> bool {
    filter_with_pins_scoped(ui, catalog, text, state, hint, crate::catalog::suggest::FilterScope::Tracks)
}

fn filter_with_pins_scoped(
    ui: &mut egui::Ui,
    catalog: &crate::catalog::Catalog,
    text: &mut String,
    state: &mut FilterPins,
    hint: &str,
    scope: crate::catalog::suggest::FilterScope,
) -> bool {
    filter_field_scoped(ui, egui::Id::unique(FILTER_ID), catalog, text, state, hint, 360.0, true, scope)
}

/// Reusable query input with the floating `key:` / `key=` dropdown and entity pinning.
#[allow(clippy::too_many_arguments)]
pub(super) fn filter_field(
    ui: &mut egui::Ui,
    id: egui::Id,
    catalog: &crate::catalog::Catalog,
    text: &mut String,
    state: &mut FilterPins,
    hint: &str,
    width: f32,
    auto_focus: bool,
) -> bool {
    filter_field_scoped(ui, id, catalog, text, state, hint, width, auto_focus, crate::catalog::suggest::FilterScope::Tracks)
}

#[allow(clippy::too_many_arguments)]
fn filter_field_scoped(
    ui: &mut egui::Ui,
    id: egui::Id,
    catalog: &crate::catalog::Catalog,
    text: &mut String,
    state: &mut FilterPins,
    hint: &str,
    width: f32,
    auto_focus: bool,
    scope: crate::catalog::suggest::FilterScope,
) -> bool {
    let ctx = ui.ctx().clone();
    let was_focused = ctx.memory(|m| m.has_focus(id));
    let pointer_in_dropdown = state.dropdown_rect.is_some_and(|r| {
        ctx.input(|i| i.pointer.interact_pos().or(i.pointer.latest_pos()).is_some_and(|p| r.contains(p)))
    });
    if state.dismissed_for.as_deref().is_some_and(|d| d != text.as_str()) {
        state.dismissed_for = None;
    }
    let show_dropdown = state.dismissed_for.is_none() && (was_focused || (state.dropdown_open && pointer_in_dropdown));
    let catalog_key = catalog as *const crate::catalog::Catalog as usize;
    let row_count = if show_dropdown {
        let hit = state
            .cached_rows
            .as_ref()
            .is_some_and(|(ck, cs, cached_text, _)| *ck == catalog_key && *cs == scope && cached_text == text);
        if !hit {
            let computed = crate::catalog::suggest::filter_rows_scoped(catalog, text, scope);
            state.cached_rows = Some((catalog_key, scope, text.clone(), computed));
        }
        state.cached_rows.as_ref().map(|(_, _, _, r)| r.len()).unwrap_or(0)
    } else {
        0
    };
    if row_count == 0 {
        state.highlighted = 0;
    } else {
        state.highlighted = state.highlighted.min(row_count - 1);
    }
    let has_rows = row_count > 0;
    let rules = crate::ui::field::Rules { up: has_rows, down: has_rows, tab: has_rows, enter: has_rows, ..Default::default() };
    let keys = crate::ui::field::keys(&ctx, id, text, rules);
    if keys.up {
        state.highlighted = state.highlighted.saturating_sub(1);
    }
    if keys.down && has_rows {
        state.highlighted = (state.highlighted + 1).min(row_count - 1);
    }
    let response = ui.add(
        crate::ui::field::keeps_esc(egui::TextEdit::singleline(text))
            .id(id)
            .hint_text(hint)
            .desired_width(width)
            .margin(if auto_focus {
                egui::Margin { left: 12, right: 30, top: 8, bottom: 8 }
            } else {
                egui::Margin::symmetric(12, 8)
            }),
    );
    if auto_focus && text.is_empty() && !response.has_focus() {
        crate::ui::widgets::slash_keycap(ui.painter(), response.rect);
    }
    if auto_focus {
        let pass = ctx.cumulative_pass_nr();
        let seen = egui::Id::unique(("filter_seen_pass", hint));
        let last: Option<u64> = ctx.data_mut(|d| d.get_temp(seen));
        ctx.data_mut(|d| d.insert_temp(seen, pass));
        if last.is_none_or(|l| l + 1 < pass) {
            response.request_focus();
        }
    }
    let mut changed = response.changed();
    if changed {
        state.highlighted = 0;
        if text.is_empty() {
            state.pins.clear();
        }
    }
    if auto_focus && !has_rows && response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::ArrowDown)) {
        response.surrender_focus();
    }
    if has_rows && keys.escape {
        // First Esc closes the dropdown while keeping focus in the text field.
        state.dismissed_for = Some(text.clone());
        state.dropdown_open = false;
        state.dropdown_rect = None;
        ctx.memory_mut(|m| m.request_focus(id));
    } else if has_rows && !keys.escape {
        let mut clicked = None;
        let list_rows: Vec<(String, String)> = state
            .cached_rows
            .as_ref()
            .map(|(_, _, _, rows)| rows.iter().map(|r| (r.label.clone(), r.sub.clone())).collect())
            .unwrap_or_default();
        let pos = egui::pos2(response.rect.left(), response.rect.bottom() + 4.0);
        let area = egui::Area::new(id.with("dropdown")).order(egui::Order::Foreground).fixed_pos(pos).show(&ctx, |ui| {
            egui::Frame::NONE
                .fill(P.surface)
                .stroke(egui::Stroke::new(1.0, P.line))
                .corner_radius(8)
                .inner_margin(egui::Margin::same(2))
                .show(ui, |ui| {
                    ui.set_min_width(response.rect.width().max(320.0));
                    crate::ui::edit::commandline::list(ui, list_rows, state.highlighted, &mut clicked, "↑/↓ choose · Tab or Enter to pick · Esc to close");
                });
        });
        state.dropdown_open = true;
        state.dropdown_rect = Some(area.response.rect);
        let pick = clicked.or_else(|| (keys.tab || keys.enter).then_some(state.highlighted));
        let picked = pick.and_then(|n| state.cached_rows.as_ref().and_then(|(_, _, _, rows)| rows.get(n)).cloned());
        if let Some(row) = picked {
            *text = crate::catalog::suggest::take_filter(text, &row, &mut state.pins);
            state.highlighted = 0;
            state.dropdown_open = false;
            state.dropdown_rect = None;
            state.cached_rows = None;
            let mut edit_state = egui::text_edit::TextEditState::load(&ctx, id).unwrap_or_default();
            let end = egui::text::CCursor::new(text.chars().count());
            edit_state.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
            edit_state.store(&ctx, id);
            ctx.memory_mut(|m| m.request_focus(id));
            changed = true;
        }
    } else {
        state.dropdown_open = false;
        state.dropdown_rect = None;
    }
    changed
}
