//! Lost songs (extras of kind "lost_song": songs whose audio the library doesn't have):
//! shared visual helpers (artwork/placeholder, status badges, snippet lookup), the rows an
//! artist's page previews them in, the filterable/sortable list for an artist's expanded
//! "Lost songs" section, and the form that creates one in edit mode. A lost song's own page
//! is rendered by `extra.rs`.

use std::collections::BTreeSet;
use std::hash::Hash;

use eframe::egui::{self, Align2, Color32, Key, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use uuid::Uuid;

use crate::catalog::model::Cover;
use crate::details::{Extra, ExtraFile, Source};
use crate::ui::task::Task;
use crate::ui::theme::{font, medium, semibold, PALETTE as P};
use crate::ui::{thousands, widgets, Action, Page, Shell};

/// Height of one lost song row in the list and preview.
const ROW_HEIGHT: f32 = 58.0;
/// Width of the right-aligned date column.
const DATE_COL: f32 = 96.0;
/// Width of the right-aligned duration column.
const LEN_COL: f32 = 52.0;

/// Best cover/thumbnail for a lost song: its first image, else its first video's thumbnail.
pub fn cover_of(e: &Extra) -> Option<Cover> {
    e.files
        .iter()
        .find(|f| !f.hidden && f.is_image())
        .and_then(ExtraFile::thumb)
        .or_else(|| e.files.iter().find(|f| !f.hidden && f.is_video()).and_then(ExtraFile::thumb))
}

/// First playable audio file on a lost song (e.g. a snippet or preview).
pub fn first_audio(e: &Extra) -> Option<&ExtraFile> {
    e.files.iter().find(|f| !f.hidden && !f.is_image() && !f.is_video() && (f.duration_ms.is_some() || f.codec.is_some()))
}

/// First video file on a lost song.
pub fn first_video(e: &Extra) -> Option<&ExtraFile> {
    e.files.iter().find(|f| !f.hidden && f.is_video())
}

/// Human-readable status label (used in headers and forms).
pub fn status_label(status: &str) -> &str {
    match status {
        "proposed" => "Proposed",
        "snippet" => "Only a snippet",
        "lost" => "Lost",
        other => other,
    }
}

/// Compact status label for pills and list badges.
pub fn status_short(status: &str) -> &str {
    match status {
        "proposed" => "Proposed",
        "snippet" => "Snippet",
        "lost" => "Lost",
        other => other,
    }
}

/// Visual colors for a status badge: `(fill, stroke, text)`.
pub fn status_style(status: &str) -> (Color32, Stroke, Color32) {
    match status {
        "snippet" => (P.accent_soft, Stroke::new(1.0, P.accent.gamma_multiply(0.45)), P.accent),
        "proposed" => (Color32::TRANSPARENT, Stroke::new(1.0, P.accent.gamma_multiply(0.8)), P.accent),
        _ => (P.surface_hi, Stroke::new(1.0, P.line), P.muted),
    }
}

/// Draws a status pill badge inline inside a horizontal UI.
pub fn status_badge(ui: &mut egui::Ui, status: &str) {
    let (fill, stroke, color) = status_style(status);
    let label = status_label(status);
    egui::Frame::NONE
        .fill(fill)
        .stroke(stroke)
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(label).font(font(11.0, semibold())).color(color));
        });
}

/// Paints a compact pill badge at `left_center` and returns its total width.
pub fn paint_badge(painter: &egui::Painter, left_center: Pos2, text: &str, fill: Color32, stroke: Stroke, color: Color32) -> f32 {
    let galley = painter.layout_no_wrap(text.to_string(), font(10.5, semibold()), color);
    let pad_x = 7.0;
    let height = 18.0;
    let width = galley.size().x + pad_x * 2.0;
    let rect = Rect::from_min_size(Pos2::new(left_center.x, left_center.y - height / 2.0), Vec2::new(width, height));
    if fill != Color32::TRANSPARENT {
        painter.rect_filled(rect, 9, fill);
    }
    if stroke.width > 0.0 {
        painter.rect_stroke(rect, 9, stroke, egui::StrokeKind::Inside);
    }
    painter.galley(Pos2::new(rect.left() + pad_x, rect.center().y - galley.size().y / 2.0), galley, color);
    width
}

/// Understated artwork placeholder for a lost song with no images or video thumbnails:
/// a dark surface card with a muted disc silhouette and a subtle diagonal strike-through.
pub fn lost_placeholder(painter: &egui::Painter, rect: Rect, radius: u8) {
    painter.rect_filled(rect, radius, P.surface);
    painter.rect_stroke(rect, radius, Stroke::new(1.0, P.line), egui::StrokeKind::Inside);
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.27;
    let stroke_w = (r * 0.12).clamp(1.0, 2.2);
    painter.circle_stroke(c, r, Stroke::new(stroke_w, P.faint.gamma_multiply(0.55)));
    painter.circle_stroke(c, r * 0.34, Stroke::new(stroke_w * 0.85, P.faint.gamma_multiply(0.5)));
    // Subtle diagonal line across the disc to convey missing audio.
    let d = r * 0.85;
    painter.line_segment([Pos2::new(c.x - d, c.y + d), Pos2::new(c.x + d, c.y - d)], Stroke::new(stroke_w, P.faint.gamma_multiply(0.45)));
}

/// First clickable `http(s)` URL from each source's latest snapshot, paired with its platform.
pub fn source_urls(sources: &[Source]) -> Vec<(&str, String)> {
    let mut out = Vec::new();
    for s in sources {
        let Some(snapshot) = s.snapshots.first() else { continue };
        let Some(obj) = snapshot.data.as_object() else { continue };
        // Prefer an explicit "url" / "permalink_url" key before falling back to any http value.
        let url = obj
            .get("url")
            .or_else(|| obj.get("permalink_url"))
            .and_then(|v| v.as_str())
            .filter(|v| v.starts_with("http"))
            .or_else(|| obj.values().find_map(|v| v.as_str().filter(|s| s.starts_with("http"))));
        if let Some(url) = url {
            out.push((s.platform.as_str(), url.to_string()));
        }
    }
    out
}

/// Unique platform names across `sources`, preserving first-seen order.
fn platforms(sources: &[Source]) -> Vec<&str> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for s in sources {
        if seen.insert(s.platform.as_str()) {
            out.push(s.platform.as_str());
        }
    }
    out
}

/// Subtitle line under a lost song's title in a row: credited artists, platforms, file count.
fn row_subtitle(e: &Extra) -> String {
    let mut parts = Vec::new();
    if let Some(lost) = &e.lost
        && !lost.artists_shown.is_empty()
    {
        parts.push(lost.artists_shown.clone());
    }
    let plats = platforms(&e.sources);
    if !plats.is_empty() {
        parts.push(plats.join(", "));
    }
    let files = e.files.iter().filter(|f| !f.hidden).count();
    if files > 0 {
        parts.push(crate::ui::edit::extras::files_text(files));
    }
    parts.join("  ·  ")
}

/// Parses `"3:05"` (or `"185"`, seconds) into milliseconds.
pub fn parse_length(typed: &str) -> Option<i64> {
    let (m, s) = typed.split_once(':').unwrap_or(("0", typed));
    let (m, s): (i64, i64) = (m.trim().parse().ok()?, s.trim().parse().ok()?);
    (m >= 0 && (0..60).contains(&s) || (m == 0 && s >= 0)).then_some((m * 60 + s) * 1000)
}

/// Draws a single lost song row. Returns the row's response for keyboard scroll tracking.
fn draw_row(ui: &mut egui::Ui, shell: &mut Shell, e: &Extra, selected: bool, always_show_status: bool) -> egui::Response {
    let width = ui.available_width().max(260.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, ROW_HEIGHT), Sense::click());

    let hover = ui.ctx().animate_bool_with_time(response.id, response.hovered(), 0.1);
    let fill = if selected {
        P.surface_hi
    } else if hover > 0.0 {
        P.surface.gamma_multiply(hover)
    } else {
        Color32::TRANSPARENT
    };
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 8, fill);
    }
    if selected {
        ui.painter().rect_stroke(rect, 8, Stroke::new(1.2, P.accent.gamma_multiply(0.7)), egui::StrokeKind::Inside);
    }

    // Thumbnail (42×42) on the left.
    let thumb_size = 42.0;
    let thumb_rect = Rect::from_min_size(Pos2::new(rect.left() + 8.0, rect.center().y - thumb_size / 2.0), Vec2::splat(thumb_size));
    if let Some(cover) = cover_of(e) {
        shell.cover(ui, Some(cover), cover.id, thumb_rect, 6, 0.0);
    } else {
        lost_placeholder(ui.painter(), thumb_rect, 6);
    }

    // Inline play button overlay on the thumbnail when the lost song has an audio snippet.
    let audio = first_audio(e);
    let mut played_snippet = false;
    if let Some(f) = audio {
        let play_resp = ui.interact(thumb_rect, response.id.with("play-snippet"), Sense::click());
        let show_overlay = response.hovered() || play_resp.hovered();
        if show_overlay {
            ui.painter().rect_filled(thumb_rect, 6, Color32::from_black_alpha(150));
            let icon_color = if play_resp.hovered() { P.accent } else { Color32::WHITE };
            widgets::draw_icon(ui.painter(), widgets::Icon::Play, thumb_rect.center(), 7.5, icon_color);
        } else {
            // Quiet accent dot in the bottom-right corner indicating a playable snippet.
            let dot = Pos2::new(thumb_rect.right() - 6.0, thumb_rect.bottom() - 6.0);
            ui.painter().circle_filled(dot, 4.0, P.accent);
        }
        if play_resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(format!("Play snippet: {}", f.name)).clicked() {
            crate::ui::edit::extras::play_file(shell, &e.name, f.id, f.sha256.clone(), &f.name, f.duration_ms);
            played_snippet = true;
        }
    }

    // Right columns: duration, then release date.
    let show_right = width >= 460.0;
    let right_pad = 12.0;
    let text_right = if show_right { rect.right() - right_pad - LEN_COL - DATE_COL - 12.0 } else { rect.right() - right_pad };
    let text_left = thumb_rect.right() + 14.0;
    let text_w = (text_right - text_left).max(80.0);

    let painter = ui.painter();
    let status = e.lost.as_ref().map(|l| l.status.as_str()).unwrap_or("lost");
    let show_badge = always_show_status || status != "lost";

    // Measure title and badge on the top line.
    let top_y = rect.top() + 18.0;
    let title_font = font(14.5, semibold());
    let badge_text = status_short(status);
    let badge_reserve = if show_badge {
        let g = painter.layout_no_wrap(badge_text.to_string(), font(10.5, semibold()), P.text);
        g.size().x + 24.0
    } else {
        0.0
    };
    let title_w = (text_w - badge_reserve).max(40.0);
    let title_rect = Rect::from_min_size(Pos2::new(text_left, top_y - 10.0), Vec2::new(title_w, 20.0));
    // Measure actual title width so the badge sits right after it (not floating far right).
    let actual_title_w = {
        use egui::text::{LayoutJob, TextFormat, TextWrapping};
        let mut job = LayoutJob::single_section(e.name.clone(), TextFormat::simple(title_font.clone(), P.text));
        job.wrap = TextWrapping { max_width: title_w, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
        let galley = painter.layout_job(job);
        let w = galley.size().x;
        let y = title_rect.center().y - galley.size().y / 2.0;
        painter.galley(Pos2::new(title_rect.left(), y), galley, P.text);
        w
    };
    if show_badge {
        let (b_fill, b_stroke, b_color) = status_style(status);
        paint_badge(painter, Pos2::new(text_left + actual_title_w + 8.0, top_y), badge_text, b_fill, b_stroke, b_color);
    }

    // Bottom line: credited artists · platforms · file count.
    let sub = row_subtitle(e);
    if !sub.is_empty() {
        let sub_rect = Rect::from_min_size(Pos2::new(text_left, rect.bottom() - 22.0), Vec2::new(text_w, 16.0));
        widgets::text_in(painter, sub_rect, &sub, font(12.5, medium()), P.muted);
    }

    if show_right {
        if let Some(date) = e.lost.as_ref().and_then(|l| l.release_date.as_deref()) {
            let date_x = rect.right() - right_pad - LEN_COL - 10.0;
            painter.text(Pos2::new(date_x, rect.center().y), Align2::RIGHT_CENTER, date, font(12.5, medium()), P.muted);
        }
        let duration = e.lost.as_ref().and_then(|l| l.duration_ms).or_else(|| audio.and_then(|f| f.duration_ms));
        if duration.is_some() {
            let len_x = rect.right() - right_pad;
            painter.text(Pos2::new(len_x, rect.center().y), Align2::RIGHT_CENTER, widgets::length(duration), font(12.5, medium()), P.faint);
        }
    }

    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if response.clicked() && !played_snippet {
        shell.act(Action::Go(Page::Extra(e.id)));
    }
    response
}

/// Lost songs preview rows (used on the artist overview page).
pub fn rows(ui: &mut egui::Ui, shell: &mut Shell, songs: &[&Extra]) {
    ui.spacing_mut().item_spacing.y = 2.0;
    for e in songs {
        draw_row(ui, shell, e, false, false);
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum StatusFilter {
    #[default]
    All,
    Lost,
    Snippet,
    Proposed,
}

impl StatusFilter {
    fn matches(self, status: &str) -> bool {
        match self {
            StatusFilter::All => true,
            StatusFilter::Lost => status == "lost",
            StatusFilter::Snippet => status == "snippet",
            StatusFilter::Proposed => status == "proposed",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum SortBy {
    #[default]
    Title,
    Date,
    Files,
}

/// Filterable, sortable, keyboard-navigable list of lost songs for an artist's expanded
/// "Lost songs" section.
pub struct LostSongsList {
    filter: String,
    status: StatusFilter,
    sort: SortBy,
    ascending: bool,
    selected: usize,
    focus_filter: bool,
}

impl Default for LostSongsList {
    fn default() -> Self {
        Self { filter: String::new(), status: StatusFilter::All, sort: SortBy::Title, ascending: true, selected: 0, focus_filter: false }
    }
}

impl LostSongsList {
    pub fn set_filter(&mut self, query: &str) {
        self.filter = query.to_string();
        self.selected = 0;
    }

    pub fn clear_filter(&mut self) {
        self.filter.clear();
        self.status = StatusFilter::All;
        self.selected = 0;
    }

    fn toggle_sort(&mut self, by: SortBy) {
        if self.sort == by {
            self.ascending = !self.ascending;
        } else {
            self.sort = by;
            // Newest date and most files first feel most natural on first click.
            self.ascending = matches!(by, SortBy::Title);
        }
        self.selected = 0;
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, songs: &[&Extra], id_salt: impl Hash + std::fmt::Debug) {
        let ctx = ui.ctx().clone();

        // `/` focuses the filter bar when nothing else has keyboard focus.
        let free = !ctx.egui_wants_keyboard_input() && !shell.palette_open && !shell.modal_was_open;
        if free && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Slash)) {
            self.focus_filter = true;
        }

        // Count statuses for the filter chips.
        let mut n_lost = 0usize;
        let mut n_snippet = 0usize;
        let mut n_proposed = 0usize;
        for e in songs {
            match e.lost.as_ref().map(|l| l.status.as_str()).unwrap_or("lost") {
                "snippet" => n_snippet += 1,
                "proposed" => n_proposed += 1,
                _ => n_lost += 1,
            }
        }
        let distinct_statuses = [n_lost > 0, n_snippet > 0, n_proposed > 0].into_iter().filter(|&b| b).count();

        // ---- Toolbar: filter box, status chips, sort chips ----
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            let filter_id = ui.make_persistent_id("lost-songs-filter");
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .id(filter_id)
                    .hint_text("Filter by title, artist, date, platform…  (/)")
                    .desired_width(260.0),
            );
            if self.focus_filter {
                edit.request_focus();
                self.focus_filter = false;
            }
            if edit.changed() {
                self.selected = 0;
            }
            if edit.has_focus() && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.selected = 0;
                }
                edit.surrender_focus();
            }
            if !self.filter.is_empty() && ui.small_button("×").on_hover_text("Clear filter").clicked() {
                self.filter.clear();
                self.selected = 0;
            }

            if distinct_statuses > 1 {
                ui.add_space(6.0);
                if widgets::chip(ui, &format!("All ({})", thousands(songs.len())), self.status == StatusFilter::All) {
                    self.status = StatusFilter::All;
                    self.selected = 0;
                }
                if n_lost > 0 && widgets::chip(ui, &format!("Lost ({})", thousands(n_lost)), self.status == StatusFilter::Lost) {
                    self.status = StatusFilter::Lost;
                    self.selected = 0;
                }
                if n_snippet > 0 && widgets::chip(ui, &format!("Snippet ({})", thousands(n_snippet)), self.status == StatusFilter::Snippet) {
                    self.status = StatusFilter::Snippet;
                    self.selected = 0;
                }
                if n_proposed > 0 && widgets::chip(ui, &format!("Proposed ({})", thousands(n_proposed)), self.status == StatusFilter::Proposed) {
                    self.status = StatusFilter::Proposed;
                    self.selected = 0;
                }
            }

            ui.add_space(6.0);
            ui.label(RichText::new("Sort").font(font(12.0, medium())).color(P.faint));
            let arrow = if self.ascending { " ↑" } else { " ↓" };
            for (by, label) in [(SortBy::Title, "Title"), (SortBy::Date, "Date"), (SortBy::Files, "Files")] {
                let text = if self.sort == by { format!("{label}{arrow}") } else { label.to_string() };
                if widgets::chip(ui, &text, self.sort == by) {
                    self.toggle_sort(by);
                }
            }
        });
        ui.add_space(8.0);

        // ---- Filter & sort ----
        let words: Vec<String> = self.filter.to_lowercase().split_whitespace().map(str::to_string).collect();
        let mut shown: Vec<&Extra> = songs
            .iter()
            .copied()
            .filter(|e| {
                let status = e.lost.as_ref().map(|l| l.status.as_str()).unwrap_or("lost");
                if !self.status.matches(status) {
                    return false;
                }
                if words.is_empty() {
                    return true;
                }
                let haystack = searchable_text(e);
                words.iter().all(|w| haystack.contains(w.as_str()))
            })
            .collect();

        shown.sort_by(|a, b| {
            let ord = match self.sort {
                SortBy::Title => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                SortBy::Date => {
                    let da = a.lost.as_ref().and_then(|l| l.release_date.as_deref());
                    let db = b.lost.as_ref().and_then(|l| l.release_date.as_deref());
                    // Always keep undated entries at the bottom regardless of direction.
                    match (da, db) {
                        (Some(x), Some(y)) => {
                            let c = x.cmp(y);
                            return if self.ascending { c } else { c.reverse() }.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
                        }
                        (Some(_), None) => return std::cmp::Ordering::Less,
                        (None, Some(_)) => return std::cmp::Ordering::Greater,
                        (None, None) => return a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    }
                }
                SortBy::Files => {
                    let fa = a.files.iter().filter(|f| !f.hidden).count();
                    let fb = b.files.iter().filter(|f| !f.hidden).count();
                    fa.cmp(&fb)
                }
            };
            let directed = if self.ascending { ord } else { ord.reverse() };
            directed.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        // ---- Keyboard navigation ----
        let moved = if shell.modal_was_open || shell.palette_open {
            widgets::Moved::default()
        } else {
            widgets::move_selection(&ctx, &mut self.selected, shown.len(), 1, 10)
        };
        self.selected = self.selected.min(shown.len().saturating_sub(1));
        if moved.enter
            && let Some(e) = shown.get(self.selected)
        {
            shell.act(Action::Go(Page::Extra(e.id)));
        }
        if moved.play
            && let Some(e) = shown.get(self.selected)
            && let Some(f) = first_audio(e)
        {
            crate::ui::edit::extras::play_file(shell, &e.name, f.id, f.sha256.clone(), &f.name, f.duration_ms);
        }

        // ---- Empty states ----
        if songs.is_empty() {
            ui.add_space(16.0);
            ui.label(RichText::new("No lost songs recorded for this artist yet.").color(P.muted));
            return;
        }
        if shown.is_empty() {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("No lost songs match the filter.").color(P.muted));
                if ui.small_button("Clear filter").clicked() {
                    self.clear_filter();
                }
            });
            return;
        }

        // ---- Column header ----
        let width = ui.available_width().max(260.0);
        let (hdr, _) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::hover());
        let painter = ui.painter();
        painter.text(Pos2::new(hdr.left() + 64.0, hdr.center().y), Align2::LEFT_CENTER, "TITLE", font(10.5, semibold()), P.faint);
        if width >= 460.0 {
            let right_pad = 12.0;
            painter.text(Pos2::new(hdr.right() - right_pad - LEN_COL - 10.0, hdr.center().y), Align2::RIGHT_CENTER, "DATE", font(10.5, semibold()), P.faint);
            painter.text(Pos2::new(hdr.right() - right_pad, hdr.center().y), Align2::RIGHT_CENTER, "LENGTH", font(10.5, semibold()), P.faint);
        }
        painter.hline(hdr.x_range(), hdr.bottom(), Stroke::new(1.0, P.line));
        ui.add_space(4.0);

        // ---- Scrollable rows ----
        let selected = self.selected;
        egui::ScrollArea::vertical().id_salt(id_salt).auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for (n, e) in shown.iter().enumerate() {
                let resp = draw_row(ui, shell, e, n == selected, distinct_statuses > 1);
                if resp.clicked() {
                    self.selected = n;
                }
                if n == selected && moved.moved {
                    resp.scroll_to_me(None);
                }
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!(
                    "{} shown  ·  ↑/↓ choose  ·  Enter opens  ·  Ctrl+Enter plays snippet  ·  / filters",
                    thousands(shown.len())
                ))
                .color(P.faint)
                .small(),
            );
        });
    }
}

/// Lowercased text searched by the lost songs filter.
fn searchable_text(e: &Extra) -> String {
    let mut s = e.name.to_lowercase();
    if let Some(lost) = &e.lost {
        s.push(' ');
        s.push_str(&lost.status.to_lowercase());
        if !lost.artists_shown.is_empty() {
            s.push(' ');
            s.push_str(&lost.artists_shown.to_lowercase());
        }
        if let Some(date) = &lost.release_date {
            s.push(' ');
            s.push_str(&date.to_lowercase());
        }
    }
    for src in &e.sources {
        s.push(' ');
        s.push_str(&src.platform.to_lowercase());
    }
    if !e.description.is_empty() {
        s.push(' ');
        s.push_str(&e.description.to_lowercase());
    }
    s
}

/// "New lost song…" on an artist's page: a title (and what else is known), made with the
/// artist, then its page (to add images, a snippet, where it was).
pub struct NewLostSong {
    open: bool,
    title: String,
    status: String,
    artists_shown: String,
    date: String,
    length: String,
    answer: Task<Result<Uuid, String>>,
    error: Option<String>,
}

impl Default for NewLostSong {
    fn default() -> Self {
        Self {
            open: false,
            title: String::new(),
            status: "lost".into(),
            artists_shown: String::new(),
            date: String::new(),
            length: String::new(),
            answer: Task::default(),
            error: None,
        }
    }
}

impl NewLostSong {
    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, artist: Uuid) {
        if let Some(answer) = self.answer.poll() {
            match answer {
                Ok(id) => {
                    *self = NewLostSong::default();
                    shell.artist_details.refresh(artist);
                    shell.act(Action::RefreshLibrary);
                    shell.act(Action::Go(Page::Extra(id)));
                    return;
                }
                Err(err) => self.error = Some(err),
            }
        }
        if !self.open {
            if ui
                .small_button("+ New lost song…")
                .on_hover_text("A song of theirs whose audio isn't here (deleted, unreleased, only a snippet…)")
                .clicked()
            {
                self.open = true;
            }
            return;
        }
        let busy = self.answer.is_running();
        let mut submit = false;
        let mut cancel = false;
        let parsed_len = match self.length.trim() {
            "" => Some(None),
            typed => parse_length(typed).map(Some),
        };

        super::album::panel(ui, "new-lost-song-form", |ui| {
            ui.label(RichText::new("New lost song").font(font(14.0, semibold())));
            ui.add_space(4.0);
            let title_resp = ui.add(egui::TextEdit::singleline(&mut self.title).hint_text("Title").desired_width(380.0));
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Status").color(P.muted).small());
                for (status, text) in [("lost", "Lost"), ("snippet", "Only a snippet")] {
                    if widgets::chip(ui, text, self.status == status) {
                        self.status = status.to_string();
                    }
                }
            });
            ui.add(egui::TextEdit::singleline(&mut self.artists_shown).hint_text("Artists as it was credited (optional, e.g. A ft. B)").desired_width(380.0));
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.date).hint_text("Date (optional): 2019, 2019-05 or 2019-05-12").desired_width(270.0));
                ui.add(egui::TextEdit::singleline(&mut self.length).hint_text("Length (3:05)").desired_width(102.0));
            });
            if parsed_len.is_none() {
                ui.label(RichText::new("Length should be minutes and seconds (e.g. 3:05).").color(P.danger).small());
            }
            let can_submit = !busy && !self.title.trim().is_empty() && parsed_len.is_some();
            if can_submit && title_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                submit = true;
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(can_submit, egui::Button::new("Make it")).clicked() {
                    submit = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
            if let Some(err) = &self.error {
                ui.label(RichText::new(err.as_str()).color(P.danger).small());
            }
        });

        if cancel {
            *self = NewLostSong::default();
        } else if submit {
            self.error = None;
            let body = serde_json::json!({
                "name": self.title.trim(),
                "artist_ids": [artist],
                "lost": {
                    "status": self.status,
                    "artists_shown": self.artists_shown.trim(),
                    "release_date": Some(self.date.trim()).filter(|d| !d.is_empty()),
                    "duration_ms": parsed_len.flatten(),
                },
            });
            self.answer.send_with(shell, |api| async move {
                api.send_json::<serde_json::Value>(reqwest::Method::POST, "/api/lost-songs", Some(body))
                    .await
                    .map_err(|e| e.message)
                    .and_then(|v| v["id"].as_str().and_then(|id| id.parse().ok()).ok_or_else(|| "no id in the answer".to_string()))
            });
        }
    }
}
