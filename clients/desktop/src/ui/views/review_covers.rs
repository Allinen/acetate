//! Duplicate cover review workbench: side-by-side in-place A/B flicker comparison with
//! image quality telemetry (upscale detection, JPEG quality/blockiness, bpp, sources,
//! comments), artist filtering/grouping, keyboard triage, and bulk merge/dismiss tools.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Key, RichText, Sense, Vec2};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::marking::{self, paint_box};
use crate::catalog::model::{Cover, CoverKey};
use crate::catalog::query::{Key as QueryKey, Query};
use crate::details::Source;
use crate::ui::covers::Original;
use crate::ui::selection::Selection;
use crate::ui::theme::{font, medium, semibold, PALETTE as P};
use crate::ui::{modal, widgets, Action, Page, Shell};

#[derive(Debug, Clone, Deserialize)]
pub struct CoverOwnerSummary {
    pub kind: String,
    pub id: Uuid,
    pub title: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CoverArtistSummary {
    pub id: Uuid,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CoverBlobInfo {
    pub blob_sha256: String,
    pub width: i32,
    pub height: i32,
    pub size_bytes: i64,
    pub mime: String,
    pub bpp: f32,
    pub jpeg_quality: Option<i16>,
    pub chroma_subsampling: Option<String>,
    pub hf_ratio: f32,
    #[serde(default)]
    pub effective_side: Option<i32>,
    pub blockiness: f32,
    pub likely_upscaled: bool,
    pub has_jpeg_artifacts: bool,
    pub track_count: i64,
    pub album_count: i64,
    #[serde(default)]
    pub sample_owners: Vec<CoverOwnerSummary>,
    #[serde(default)]
    pub artists: Vec<CoverArtistSummary>,
    #[serde(default)]
    pub descriptions: Vec<String>,
    #[serde(default)]
    pub sources: Vec<Source>,
}

impl CoverBlobInfo {
    fn cover(&self) -> Option<Cover> {
        let key = CoverKey::from_hex(&self.blob_sha256)?;
        Some(Cover { id: Uuid::nil(), key })
    }

    fn short_mime(&self) -> &str {
        match self.mime.as_str() {
            "image/jpeg" => "JPEG",
            "image/png" => "PNG",
            "image/webp" => "WebP",
            "image/gif" => "GIF",
            other => other,
        }
    }

    fn format_size(&self) -> String {
        let b = self.size_bytes as f64;
        if b >= 1024.0 * 1024.0 {
            format!("{:.2} MB", b / (1024.0 * 1024.0))
        } else if b >= 1024.0 {
            format!("{:.1} KB", b / 1024.0)
        } else {
            format!("{} B", self.size_bytes)
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DuplicateCoverItem {
    pub id: Uuid,
    pub phash_dist: i16,
    pub dhash_dist: i16,
    pub color_dist: f32,
    pub same_owner: bool,
    pub recommended: String,
    #[serde(default)]
    pub identical: bool,
    #[serde(default)]
    pub identical_winner: Option<String>,
    #[serde(default)]
    pub artists: Vec<CoverArtistSummary>,
    pub a: CoverBlobInfo,
    pub b: CoverBlobInfo,
}

impl DuplicateCoverItem {
    fn primary_artist(&self) -> &str {
        self.artists.first().map(|a| a.name.as_str()).unwrap_or("(no artist)")
    }

    fn artist_summary(&self) -> String {
        match self.artists.as_slice() {
            [] => "(no artist)".to_string(),
            [a] => a.name.clone(),
            [a, b] => format!("{}, {}", a.name, b.name),
            [a, b, rest @ ..] => format!("{}, {} +{}", a.name, b.name, rest.len()),
        }
    }

    fn recommended_winner_sha(&self) -> Option<&str> {
        match self.recommended.as_str() {
            "a" => Some(&self.a.blob_sha256),
            "b" => Some(&self.b.blob_sha256),
            _ => None,
        }
    }

    fn identical_winner_sha(&self) -> Option<&str> {
        if !self.identical {
            return None;
        }
        match self.identical_winner.as_deref() {
            Some("a") => Some(&self.a.blob_sha256),
            Some("b") => Some(&self.b.blob_sha256),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct DuplicateCoversPage {
    total: i64,
    #[serde(default)]
    identical_total: i64,
    #[serde(default)]
    recommended_total: i64,
    items: Vec<DuplicateCoverItem>,
}

#[derive(Debug, Clone, Deserialize)]
struct MergeCoverOutcome {
    loser_sha256: String,
    #[serde(default)]
    auto_resolved: usize,
}

#[derive(Debug, Clone, Deserialize)]
struct BulkMergeFailure {
    #[allow(dead_code)]
    id: Uuid,
    error: String,
}

#[derive(Debug, Clone, Deserialize)]
struct BulkMergeCoverOutcome {
    merged: Vec<MergeCoverOutcome>,
    #[serde(default)]
    skipped: usize,
    #[serde(default)]
    failed: Vec<BulkMergeFailure>,
}

#[derive(Debug, Clone, Deserialize)]
struct BulkMergeAllOutcome {
    merged: usize,
    #[serde(default)]
    auto_resolved: usize,
    #[serde(default)]
    skipped: usize,
    #[serde(default)]
    updated_covers: usize,
    #[serde(default)]
    trashed_covers: usize,
}

#[derive(Debug, Clone, Deserialize)]
struct BulkDismissOutcome {
    dismissed: usize,
}

enum ActionDone {
    Merged { id: Uuid, loser_sha256: String, auto_resolved: usize, msg: String },
    Dismissed { id: Uuid, msg: String },
    BulkMerged { ids: Vec<Uuid>, losers: HashSet<String>, auto_resolved: usize, msg: String },
    BulkMergedAll { msg: String },
    BulkDismissed { ids: Vec<Uuid>, count: usize, msg: String },
}

struct PageLoad {
    append: bool,
    result: Result<DuplicateCoversPage, String>,
}

const PAGE_SIZE: usize = 200;
const MAX_PAGE_SIZE: usize = 500;
const ROW: f32 = 56.0;
const FILTER_DEBOUNCE: Duration = Duration::from_millis(250);

enum ListRow {
    Header { artist: String, start: usize, count: usize },
    Pair(usize),
    LoadMore(usize),
}

fn encode_query_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push_str("%20"),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn parse_filter_params(filter: &str) -> (Option<String>, Option<String>) {
    let trimmed = filter.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    let query = Query::parse(trimmed);
    let artist = query
        .fields
        .iter()
        .find(|t| !t.minus && matches!(t.key, QueryKey::Artist | QueryKey::Featured) && !t.value.trim().is_empty())
        .map(|t| t.value.trim().to_string());
    let q = if query.words.is_empty() {
        None
    } else {
        Some(query.words.join(" "))
    };
    (artist, q)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmMerge {
    Recommended,
    Identical,
    Dismiss,
}

#[derive(Default)]
pub struct DuplicateCovers {
    items: Vec<DuplicateCoverItem>,
    total: i64,
    identical_total: i64,
    recommended_total: i64,
    applied_filter: String,
    applied_sort_artist: bool,
    pending_filter: Option<(String, Instant)>,
    refetch_needed: Option<usize>,
    selected: Option<Uuid>,
    scroll_to_selected: bool,
    marked: Selection<Uuid>,
    last_bar_summary: String,
    last_bar_rec: usize,
    last_bar_identical: usize,
    last_bar_all: usize,
    confirm_bulk_merge: Option<ConfirmMerge>,
    confirm_merge_all: Option<ConfirmMerge>,
    loading: bool,
    loaded: Arc<Mutex<Option<PageLoad>>>,
    busy: bool,
    action_result: Arc<Mutex<Option<Result<ActionDone, String>>>>,
    status: Option<Result<String, String>>,
    /// Whether the left and right cover slots are swapped (in-place A/B flicker).
    swapped: bool,
    /// Optional comment override applied on merge.
    comment: String,
    /// Full-resolution original textures for the currently selected pair (left, right).
    orig_a: Option<Original>,
    orig_b: Option<Original>,
}

fn fit_rect(bounds: egui::Rect, tex_size: Vec2) -> egui::Rect {
    if tex_size.x <= 0.0 || tex_size.y <= 0.0 {
        return bounds;
    }
    let scale = (bounds.width() / tex_size.x).min(bounds.height() / tex_size.y);
    egui::Rect::from_center_size(bounds.center(), tex_size * scale)
}

fn paint_original(ui: &egui::Ui, orig: Option<&Original>, rect: egui::Rect, radius: u8) -> bool {
    if let Some(Ok((tex, _, _))) = orig.and_then(|o| o.loaded.as_ref()) {
        let fitted = fit_rect(rect, tex.size_vec2());
        egui::Image::from_texture(tex).corner_radius(radius).paint_at(ui, fitted);
        true
    } else {
        false
    }
}

impl DuplicateCovers {
    #[cfg(debug_assertions)]
    pub fn is_busy(&self) -> bool {
        self.loading
            || self.busy
            || self.pending_filter.is_some()
            || self.orig_a.as_ref().is_some_and(|o| o.loaded.is_none())
            || self.orig_b.as_ref().is_some_and(|o| o.loaded.is_none())
    }

    #[cfg(debug_assertions)]
    pub fn select_by(&mut self, selector: &str) -> Result<Uuid, String> {
        if let Ok(id) = Uuid::parse_str(selector) {
            if self.items.iter().any(|i| i.id == id) {
                self.selected = Some(id);
                self.scroll_to_selected = true;
                return Ok(id);
            }
            return Err(format!("no duplicate cover pair with id '{id}'"));
        }
        let idx = selector.parse::<usize>().map_err(|_| format!("invalid selector '{selector}' (expected index or UUID)"))?;
        let Some(item) = self.items.get(idx) else {
            return Err(format!("duplicate cover index {idx} out of range ({} loaded)", self.items.len()));
        };
        self.selected = Some(item.id);
        self.scroll_to_selected = true;
        Ok(item.id)
    }

    #[cfg(debug_assertions)]
    pub fn marked_count(&self) -> usize {
        self.marked.len()
    }

    #[cfg(debug_assertions)]
    pub fn mark_clear(&mut self) {
        self.marked.clear();
    }

    #[cfg(debug_assertions)]
    pub fn mark_all(&mut self) -> usize {
        let ids: Vec<Uuid> = self.items.iter().map(|i| i.id).collect();
        let n = ids.len();
        self.marked.set(ids);
        n
    }

    #[cfg(debug_assertions)]
    pub fn mark_indices(&mut self, indices: &[usize]) -> Result<usize, String> {
        let mut ids = Vec::with_capacity(indices.len());
        for &i in indices {
            let Some(item) = self.items.get(i) else {
                return Err(format!("duplicate cover index {i} out of range ({} loaded)", self.items.len()));
            };
            ids.push(item.id);
        }
        let n = ids.len();
        self.marked.set(ids);
        Ok(n)
    }

    #[cfg(debug_assertions)]
    pub fn mark_ids(&mut self, ids: &[Uuid]) -> usize {
        let n = ids.len();
        self.marked.set(ids.iter().copied());
        n
    }

    pub fn count(&self) -> usize {
        self.total.max(0) as usize
    }

    pub fn refresh(&mut self, shell: &Shell) {
        self.fetch_page(shell, 0, PAGE_SIZE, false);
    }

    fn load_more(&mut self, shell: &Shell) {
        let offset = self.items.len();
        self.fetch_page(shell, offset, PAGE_SIZE, true);
    }

    fn fetch_page(&mut self, shell: &Shell, offset: usize, limit: usize, append: bool) {
        if self.loading {
            if !append {
                self.refetch_needed = Some(limit);
            }
            return;
        }
        self.loading = true;
        self.refetch_needed = None;
        let limit = limit.clamp(1, MAX_PAGE_SIZE);
        let mut path = format!("/api/covers/duplicates?limit={limit}&offset={offset}");
        let (artist, q) = parse_filter_params(&self.applied_filter);
        if let Some(artist) = artist {
            path.push_str(&format!("&artist={}", encode_query_value(&artist)));
        }
        if let Some(q) = q {
            path.push_str(&format!("&q={}", encode_query_value(&q)));
        }
        if self.applied_sort_artist {
            path.push_str("&sort=artist");
        }
        let (api, out, ctx) = (shell.api.clone(), self.loaded.clone(), shell.ctx.clone());
        shell.runtime.spawn(async move {
            let result = api
                .send_json::<DuplicateCoversPage>(reqwest::Method::GET, &path, None)
                .await
                .map_err(|e| e.message);
            *out.lock().unwrap() = Some(PageLoad { append, result });
            ctx.request_repaint();
        });
    }

    pub fn poll(&mut self, shell: &mut Shell) {
        if let Some(o) = &mut self.orig_a {
            o.poll(&shell.ctx);
        }
        if let Some(o) = &mut self.orig_b {
            o.poll(&shell.ctx);
        }
        let load = self.loaded.lock().unwrap().take();
        if let Some(load) = load {
            self.loading = false;
            match load.result {
                Ok(page) => {
                    self.total = page.total;
                    self.identical_total = page.identical_total;
                    self.recommended_total = page.recommended_total;
                    if load.append {
                        for item in page.items {
                            if !self.items.iter().any(|existing| existing.id == item.id) {
                                self.items.push(item);
                            }
                        }
                    } else {
                        self.items = page.items;
                        self.marked.retain(|id| self.items.iter().any(|i| i.id == *id));
                    }
                    if !self.selected.is_some_and(|id| self.items.iter().any(|i| i.id == id)) {
                        self.selected = self.items.first().map(|i| i.id);
                    }
                }
                Err(err) => {
                    self.status = Some(Err(err));
                }
            }
            if let Some(limit) = self.refetch_needed.take() {
                self.fetch_page(shell, 0, limit, false);
            }
        }
        let action = self.action_result.lock().unwrap().take();
        if let Some(res) = action {
            self.busy = false;
            self.confirm_bulk_merge = None;
            self.confirm_merge_all = None;
            match res {
                Ok(ActionDone::Merged { id, loser_sha256, auto_resolved, msg }) => {
                    let pos = self.items.iter().position(|i| i.id == id).unwrap_or(0);
                    self.items.retain(|i| i.id != id && i.a.blob_sha256 != loser_sha256 && i.b.blob_sha256 != loser_sha256);
                    let remaining: HashSet<Uuid> = self.items.iter().map(|i| i.id).collect();
                    self.marked.retain(|id| remaining.contains(id));
                    self.total = (self.total - 1 - auto_resolved as i64).max(self.items.len() as i64);
                    self.selected = self.items.get(pos).or_else(|| self.items.last()).map(|i| i.id);
                    self.comment.clear();
                    self.swapped = false;
                    self.status = Some(Ok(msg));
                    shell.act(Action::RefreshLibrary);
                    if self.items.len() < 20 && (self.items.len() as i64) < self.total {
                        self.load_more(shell);
                    }
                }
                Ok(ActionDone::Dismissed { id, msg }) => {
                    let pos = self.items.iter().position(|i| i.id == id).unwrap_or(0);
                    self.items.retain(|i| i.id != id);
                    self.marked.retain(|m| *m != id);
                    self.total = (self.total - 1).max(self.items.len() as i64);
                    self.selected = self.items.get(pos).or_else(|| self.items.last()).map(|i| i.id);
                    self.comment.clear();
                    self.swapped = false;
                    self.status = Some(Ok(msg));
                    if self.items.len() < 20 && (self.items.len() as i64) < self.total {
                        self.load_more(shell);
                    }
                }
                Ok(ActionDone::BulkMerged { ids, losers, auto_resolved, msg }) => {
                    let prev_len = self.items.len();
                    let removed: HashSet<Uuid> = ids.into_iter().collect();
                    let removed_count = removed.len();
                    self.items.retain(|i| {
                        !removed.contains(&i.id) && !losers.contains(&i.a.blob_sha256) && !losers.contains(&i.b.blob_sha256)
                    });
                    let remaining: HashSet<Uuid> = self.items.iter().map(|i| i.id).collect();
                    self.marked.retain(|id| remaining.contains(id));
                    self.total = (self.total - removed_count as i64 - auto_resolved as i64).max(self.items.len() as i64);
                    if !self.selected.is_some_and(|id| remaining.contains(&id)) {
                        self.selected = self.items.first().map(|i| i.id);
                    }
                    self.comment.clear();
                    self.swapped = false;
                    self.status = Some(Ok(msg));
                    shell.act(Action::RefreshLibrary);
                    // Refill from offset 0 so newly surfaced recommended pairs are immediately
                    // available for bulk merging and `total` reflects the exact server count.
                    self.fetch_page(shell, 0, prev_len.clamp(PAGE_SIZE, MAX_PAGE_SIZE), false);
                }
                Ok(ActionDone::BulkMergedAll { msg }) => {
                    self.items.clear();
                    self.marked.clear();
                    self.selected = None;
                    self.comment.clear();
                    self.swapped = false;
                    self.status = Some(Ok(msg));
                    shell.act(Action::RefreshLibrary);
                    self.fetch_page(shell, 0, PAGE_SIZE, false);
                }
                Ok(ActionDone::BulkDismissed { ids, count, msg }) => {
                    let prev_len = self.items.len();
                    let removed: HashSet<Uuid> = ids.into_iter().collect();
                    self.items.retain(|i| !removed.contains(&i.id));
                    self.marked.retain(|id| !removed.contains(id));
                    self.total = (self.total - count as i64).max(self.items.len() as i64);
                    if !self.selected.is_some_and(|id| self.items.iter().any(|i| i.id == id)) {
                        self.selected = self.items.first().map(|i| i.id);
                    }
                    self.comment.clear();
                    self.swapped = false;
                    self.status = Some(Ok(msg));
                    self.fetch_page(shell, 0, prev_len.clamp(PAGE_SIZE, MAX_PAGE_SIZE), false);
                }
                Err(err) => {
                    self.status = Some(Err(err));
                }
            }
        }
    }

    fn sync_query(&mut self, ctx: &egui::Context, shell: &Shell, filter: &str, group_by_artist: bool) {
        let mut need_fetch = false;

        if group_by_artist != self.applied_sort_artist {
            self.applied_sort_artist = group_by_artist;
            need_fetch = true;
        }

        if filter != self.applied_filter {
            let trimmed = filter.trim();
            if trimmed.is_empty() {
                self.applied_filter.clear();
                self.pending_filter = None;
                need_fetch = true;
            } else {
                let now = Instant::now();
                let changed = self.pending_filter.as_ref().is_none_or(|(s, _)| s != filter);
                if changed {
                    self.pending_filter = Some((filter.to_string(), now));
                    ctx.request_repaint_after(FILTER_DEBOUNCE + Duration::from_millis(20));
                } else if let Some((_, since)) = &self.pending_filter {
                    if now.duration_since(*since) >= FILTER_DEBOUNCE {
                        self.applied_filter = filter.to_string();
                        self.pending_filter = None;
                        need_fetch = true;
                    } else {
                        ctx.request_repaint_after(FILTER_DEBOUNCE - now.duration_since(*since) + Duration::from_millis(10));
                    }
                }
            }
        } else {
            self.pending_filter = None;
        }

        if need_fetch {
            self.items.clear();
            self.selected = None;
            self.marked.clear();
            self.confirm_bulk_merge = None;
            self.confirm_merge_all = None;
            self.fetch_page(shell, 0, PAGE_SIZE, false);
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, filter: &str, group_by_artist: &mut bool) {
        self.sync_query(ui.ctx(), shell, filter, *group_by_artist);

        ui.horizontal_wrapped(|ui| {
            let label = if self.loading { "Refreshing…" } else { "Refresh" };
            if ui.add_enabled(!self.loading, egui::Button::new(label).small()).clicked() {
                self.refresh(shell);
            }
            ui.separator();
            if ui.selectable_label(*group_by_artist, "Group by artist").clicked() {
                *group_by_artist = !*group_by_artist;
                self.applied_sort_artist = *group_by_artist;
                self.items.clear();
                self.selected = None;
                self.confirm_bulk_merge = None;
                self.confirm_merge_all = None;
                self.refresh(shell);
            }
            ui.separator();
            let rec_ids: Vec<Uuid> = self
                .items
                .iter()
                .filter(|i| i.recommended_winner_sha().is_some())
                .map(|i| i.id)
                .collect();
            if ui
                .add_enabled(!self.busy && !rec_ids.is_empty(), egui::Button::new(format!("Select recommended ({})", rec_ids.len())).small())
                .on_hover_text("Mark all loaded duplicate pairs with a recommended winner")
                .clicked()
            {
                self.marked.set(rec_ids);
                self.confirm_bulk_merge = None;
            }
            let id_ids: Vec<Uuid> = self
                .items
                .iter()
                .filter(|i| i.identical_winner_sha().is_some())
                .map(|i| i.id)
                .collect();
            if ui
                .add_enabled(!self.busy && !id_ids.is_empty(), egui::Button::new(format!("Select identical ({})", id_ids.len())).small())
                .on_hover_text("Mark all loaded pairs with the same visual detail (matching dims, or upscaled with same effective res)")
                .clicked()
            {
                self.marked.set(id_ids);
                self.confirm_bulk_merge = None;
            }
            if shell.account.can("edit_metadata") {
                ui.separator();
                let id_total = self.identical_total.max(0) as usize;
                let rec_total = self.recommended_total.max(0) as usize;
                if ui
                    .add_enabled(
                        !self.busy && id_total > 0,
                        egui::Button::new(format!("Merge all identical ({})", crate::ui::thousands(id_total))).small(),
                    )
                    .on_hover_text("Merge all practically identical duplicate pairs across the current view / whole library")
                    .clicked()
                {
                    self.confirm_merge_all = Some(ConfirmMerge::Identical);
                }
                if ui
                    .add_enabled(
                        !self.busy && rec_total > 0,
                        egui::Button::new(format!("Merge all recommended ({})", crate::ui::thousands(rec_total))).small(),
                    )
                    .on_hover_text("Merge all duplicate pairs with a recommended winner (ties skipped) across the current view / whole library")
                    .clicked()
                {
                    self.confirm_merge_all = Some(ConfirmMerge::Recommended);
                }
            }
            if self.total > 0 {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "Showing {} of {}",
                        crate::ui::thousands(self.items.len()),
                        crate::ui::thousands(self.total as usize)
                    ))
                    .color(P.muted)
                    .small(),
                );
            }
            if let Some(status) = &self.status {
                ui.add_space(8.0);
                match status {
                    Ok(msg) => {
                        ui.label(RichText::new(msg).color(P.accent).small());
                    }
                    Err(err) => {
                        ui.label(RichText::new(err).color(P.danger).small());
                    }
                }
            }
        });
        ui.add_space(6.0);

        if self.items.is_empty() {
            let msg = if self.loading || self.pending_filter.is_some() {
                "Loading duplicate covers…"
            } else if !self.applied_filter.trim().is_empty() {
                "No duplicate covers match that filter."
            } else {
                "No duplicate covers waiting for review. Run “Duplicate covers” in Settings → Health to scan."
            };
            ui.label(RichText::new(msg).color(P.muted));
            return;
        }

        // Keyboard navigation, marking, A/B swap, and merge/dismiss when no text field or popup has focus.
        let ids: Vec<Uuid> = self.items.iter().map(|i| i.id).collect();
        let id_at = |n: usize| ids.get(n).copied();
        let mut cursor = self
            .selected
            .and_then(|sel| ids.iter().position(|id| *id == sel))
            .unwrap_or(0);
        if !ui.ctx().egui_wants_keyboard_input() && !shell.palette_open && !shell.modal_open {
            let key = |k: Key| ui.ctx().input(|i| i.key_pressed(k) && i.modifiers.is_none());
            if key(Key::Space) {
                self.swapped = !self.swapped;
            }
            let before_marked = self.marked.len();
            let keys = self.marked.keys(ui.ctx(), cursor, ids.len(), id_at, !self.marked.is_empty());
            if keys.cleared || self.marked.len() != before_marked {
                self.confirm_bulk_merge = None;
            }
            let moved = self.marked.move_cursor(ui.ctx(), &mut cursor, ids.len(), 10, id_at);
            if moved.moved {
                self.selected = ids.get(cursor).copied();
                self.scroll_to_selected = true;
                self.comment.clear();
                self.swapped = false;
            } else if let Some(current) = self.selected.and_then(|id| self.items.iter().find(|i| i.id == id)).cloned() {
                let can = !self.busy && shell.account.can("edit_metadata");
                if can && (key(Key::ArrowLeft) || key(Key::H)) {
                    let winner = if self.swapped { &current.b.blob_sha256 } else { &current.a.blob_sha256 };
                    self.send_merge(shell, current.id, winner);
                } else if can && (key(Key::ArrowRight) || key(Key::L)) {
                    let winner = if self.swapped { &current.a.blob_sha256 } else { &current.b.blob_sha256 };
                    self.send_merge(shell, current.id, winner);
                } else if can && key(Key::N) {
                    self.send_dismiss(shell, current.id);
                } else if !self.busy && self.items.len() > 1 && key(Key::U) {
                    let next = (cursor + 1) % self.items.len();
                    self.selected = Some(self.items[next].id);
                    self.scroll_to_selected = true;
                    self.comment.clear();
                    self.swapped = false;
                }
            }
        }

        // Bulk action bar (glides down/up like Review's marking bar).
        self.show_bulk_bar(ui, shell);
        self.show_merge_all_modal(ui.ctx(), shell);

        let rest = ui.available_rect_before_wrap();
        let list_w = 320.0f32.min(rest.width() * 0.28);
        let list_rect = egui::Rect::from_min_size(rest.min, Vec2::new(list_w, rest.height()));
        let detail_rect = egui::Rect::from_min_max(egui::pos2(list_rect.right() + 16.0, rest.top()), rest.max);

        let mut rows: Vec<ListRow> = Vec::with_capacity(self.items.len() + 1);
        if *group_by_artist {
            let mut idx = 0;
            while idx < self.items.len() {
                let artist = self.items[idx].primary_artist().to_string();
                let start = idx;
                while idx < self.items.len() && self.items[idx].primary_artist() == artist {
                    idx += 1;
                }
                rows.push(ListRow::Header { artist, start, count: idx - start });
                for n in start..idx {
                    rows.push(ListRow::Pair(n));
                }
            }
        } else {
            for idx in 0..self.items.len() {
                rows.push(ListRow::Pair(idx));
            }
        }
        if (self.items.len() as i64) < self.total {
            let remaining = (self.total - self.items.len() as i64).max(0) as usize;
            rows.push(ListRow::LoadMore(remaining));
        }

        let selected_row = self.selected.and_then(|sel| {
            rows.iter()
                .position(|r| matches!(r, ListRow::Pair(idx) if self.items[*idx].id == sel))
        });
        let mut area = egui::ScrollArea::vertical().id_salt("dup-covers-list").auto_shrink([false, false]);
        if self.scroll_to_selected {
            self.scroll_to_selected = false;
            if let Some(row) = selected_row {
                area = area.vertical_scroll_offset((row as f32 * ROW - list_rect.height() / 2.0).max(0.0));
            }
        }

        let mut list_ui = ui.new_child(egui::UiBuilder::new().max_rect(list_rect));
        let (mut boxed, mut clicked, mut toggle_group, mut want_load_more) = (None, None, None, false);
        list_ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            area.show_rows(ui, ROW, rows.len(), |ui, range| {
                for r in range {
                    match &rows[r] {
                        ListRow::Header { artist, start, count } => {
                            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW), Sense::hover());
                            let painter = ui.painter();
                            let text = format!("{artist}  ·  {count}");
                            let btn_w = 66.0;
                            widgets::text_in(
                                painter,
                                egui::Rect::from_min_size(
                                    rect.min + Vec2::new(6.0, 28.0),
                                    Vec2::new((rect.width() - btn_w - 16.0).max(40.0), 16.0),
                                ),
                                &text,
                                font(11.5, semibold()),
                                P.faint,
                            );
                            let all_marked = self.items[*start..*start + *count]
                                .iter()
                                .all(|x| self.marked.contains(&x.id));
                            let btn_rect = egui::Rect::from_min_size(
                                egui::pos2(rect.right() - btn_w - 6.0, rect.top() + 24.0),
                                Vec2::new(btn_w, 22.0),
                            );
                            let mut btn_ui = ui.new_child(egui::UiBuilder::new().max_rect(btn_rect));
                            let btn_label = if all_marked { "Unselect" } else { "Select" };
                            if btn_ui.small_button(btn_label).clicked() {
                                toggle_group = Some((*start, *count, all_marked));
                            }
                        }
                        ListRow::Pair(idx) => {
                            let idx = *idx;
                            let item = &self.items[idx];
                            let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW), Sense::click());
                            let painter = ui.painter();
                            if Some(r) == selected_row {
                                painter.rect_filled(rect, 8, P.surface_hi);
                            } else if response.hovered() {
                                painter.rect_filled(rect, 8, P.surface);
                            }
                            let mark = egui::Rect::from_min_size(rect.min + Vec2::new(8.0, (ROW - 18.0) / 2.0), Vec2::splat(18.0));
                            let on_box = |pos: Option<egui::Pos2>| pos.is_some_and(|p| mark.expand(4.0).contains(p));
                            paint_box(painter, item.id, mark, self.marked.contains(&item.id), on_box(response.hover_pos()));

                            let thumb_y = rect.top() + (ROW - 38.0) / 2.0;
                            let ra = egui::Rect::from_min_size(egui::pos2(mark.right() + 8.0, thumb_y), Vec2::splat(38.0));
                            shell.cover(ui, item.a.cover(), item.id, ra, 4, 0.0);
                            let rb = egui::Rect::from_min_size(egui::pos2(ra.right() + 4.0, thumb_y), Vec2::splat(38.0));
                            shell.cover(ui, item.b.cover(), Uuid::from_u128(item.id.as_u128().wrapping_add(1)), rb, 4, 0.0);

                            let text_left = rb.right() + 8.0;
                            let text_w = (rect.right() - text_left - 8.0).max(20.0);
                            let title = format!("{}×{} vs {}×{}", item.a.width, item.a.height, item.b.width, item.b.height);
                            widgets::text_in(
                                ui.painter(),
                                egui::Rect::from_min_size(egui::pos2(text_left, rect.top() + 6.0), Vec2::new(text_w, 16.0)),
                                &title,
                                font(12.5, semibold()),
                                P.text,
                            );
                            let mut tags = vec![if item.identical { "Identical" } else { "Duplicate" }];
                            if item.same_owner {
                                tags.push("Same owner");
                            }
                            if item.recommended == "tie" {
                                tags.push("Tie");
                            }
                            let tags_str = tags.join(" · ");
                            if !*group_by_artist && !item.artists.is_empty() {
                                widgets::text_in(
                                    ui.painter(),
                                    egui::Rect::from_min_size(egui::pos2(text_left, rect.top() + 23.0), Vec2::new(text_w, 15.0)),
                                    &item.artist_summary(),
                                    font(11.5, medium()),
                                    P.muted,
                                );
                                widgets::text_in(
                                    ui.painter(),
                                    egui::Rect::from_min_size(egui::pos2(text_left, rect.top() + 38.0), Vec2::new(text_w, 14.0)),
                                    &tags_str,
                                    font(11.0, medium()),
                                    P.faint,
                                );
                            } else {
                                widgets::text_in(
                                    ui.painter(),
                                    egui::Rect::from_min_size(egui::pos2(text_left, rect.top() + 26.0), Vec2::new(text_w, 15.0)),
                                    &tags_str,
                                    font(11.5, medium()),
                                    P.faint,
                                );
                            }

                            if response.clicked() {
                                if on_box(response.interact_pointer_pos()) {
                                    boxed = Some(idx);
                                } else {
                                    clicked = Some(idx);
                                }
                            }
                        }
                        ListRow::LoadMore(remaining) => {
                            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW), Sense::hover());
                            let btn = if self.loading {
                                "Loading more…".to_string()
                            } else {
                                format!("Load more ({} remaining)", crate::ui::thousands(*remaining))
                            };
                            let mut btn_ui = ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink2(Vec2::new(8.0, 14.0))));
                            if btn_ui.add_enabled(!self.loading, egui::Button::new(btn).small()).clicked() {
                                want_load_more = true;
                            }
                        }
                    }
                }
            });
        });

        let mods = ui.input(|i| i.modifiers);
        if let Some((start, count, all_marked)) = toggle_group {
            let group_ids: Vec<Uuid> = self.items[start..start + count].iter().map(|x| x.id).collect();
            if all_marked {
                let set: HashSet<Uuid> = group_ids.into_iter().collect();
                self.marked.retain(|id| !set.contains(id));
            } else {
                let mut merged: HashSet<Uuid> = self.marked.iter().copied().collect();
                merged.extend(group_ids);
                self.marked.set(merged);
            }
            self.confirm_bulk_merge = None;
        } else if let Some(idx) = boxed {
            if mods.shift {
                self.marked.range_to(cursor, idx, id_at);
            } else {
                self.marked.toggle(idx, id_at);
            }
            self.confirm_bulk_merge = None;
        } else if let Some(idx) = clicked {
            self.marked.click(idx, cursor, mods, id_at);
            if !mods.command && !mods.shift {
                self.selected = self.items.get(idx).map(|i| i.id);
                self.scroll_to_selected = false;
                self.comment.clear();
                self.swapped = false;
            } else {
                self.confirm_bulk_merge = None;
            }
        }
        if want_load_more {
            self.load_more(shell);
        }

        let Some(current) = self.selected.and_then(|id| self.items.iter().find(|i| i.id == id)).cloned() else {
            return;
        };

        // Keep full-resolution originals loaded for the selected pair so differences in
        // sharpness, upscaling, and JPEG artifacts are visible without 640px downscaling.
        if let Some(ka) = CoverKey::from_hex(&current.a.blob_sha256)
            && self.orig_a.as_ref().map(|o| o.key) != Some(ka)
        {
            self.orig_a = Some(Original::open(&shell.api, shell.runtime.handle(), ui.ctx(), ka, shell.covers.here()));
        }
        if let Some(kb) = CoverKey::from_hex(&current.b.blob_sha256)
            && self.orig_b.as_ref().map(|o| o.key) != Some(kb)
        {
            self.orig_b = Some(Original::open(&shell.api, shell.runtime.handle(), ui.ctx(), kb, shell.covers.here()));
        }

        let detail_w = detail_rect.width();
        let detail_h = detail_rect.height();

        let mut detail_ui = ui.new_child(egui::UiBuilder::new().max_rect(detail_rect));
        egui::ScrollArea::vertical().id_salt("dup-covers-detail").show(&mut detail_ui, |ui| {
            let match_note = format!(
                "Visual duplicate (pHash {}, dHash {}, color Δ {:.1})",
                current.phash_dist, current.dhash_dist, current.color_dist
            );
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(match_note).color(P.muted).small());
                ui.separator();
                let swap_label = if self.swapped { "Swap B ↔ A (Space)" } else { "Swap A ↔ B (Space)" };
                if ui.small_button(swap_label).clicked() {
                    self.swapped = !self.swapped;
                }
                ui.label(RichText::new("←/→ or h/l: keep · n: dismiss · u: skip").color(P.faint).small());
            });
            ui.add_space(6.0);

            let (left_tag, left_info, left_orig, left_rec, left_slot, right_tag, right_info, right_orig, right_rec, right_slot) =
                if self.swapped {
                    (
                        "B",
                        &current.b,
                        self.orig_b.as_ref(),
                        current.recommended == "b",
                        Uuid::from_u128(current.id.as_u128().wrapping_add(1)),
                        "A",
                        &current.a,
                        self.orig_a.as_ref(),
                        current.recommended == "a",
                        current.id,
                    )
                } else {
                    (
                        "A",
                        &current.a,
                        self.orig_a.as_ref(),
                        current.recommended == "a",
                        current.id,
                        "B",
                        &current.b,
                        self.orig_b.as_ref(),
                        current.recommended == "b",
                        Uuid::from_u128(current.id.as_u128().wrapping_add(1)),
                    )
                };

            let max_w = (detail_w - 36.0) * 0.5;
            let max_h = (detail_h - 210.0).max(300.0);
            let img_side = max_w.min(max_h).max(240.0);
            ui.columns(2, |cols| {
                self.show_card(
                    &mut cols[0],
                    shell,
                    &format!("Left ({left_tag})"),
                    left_info,
                    left_orig,
                    left_rec,
                    img_side,
                    left_slot,
                );
                self.show_card(
                    &mut cols[1],
                    shell,
                    &format!("Right ({right_tag})"),
                    right_info,
                    right_orig,
                    right_rec,
                    img_side,
                    right_slot,
                );
            });

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Merged comment (optional):").color(P.muted).small());
                ui.add(
                    egui::TextEdit::singleline(&mut self.comment)
                        .hint_text("Leave blank to keep existing comments")
                        .desired_width(280.0),
                );
            });
            ui.add_space(8.0);
            let can = !self.busy && shell.account.can("edit_metadata");
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(can, egui::Button::new(format!("Keep Left ({left_tag}) [←]")))
                    .on_hover_text(format!("Merge right → left, keeping cover {left_tag} (← or h)"))
                    .clicked()
                {
                    self.send_merge(shell, current.id, &left_info.blob_sha256);
                }
                if ui
                    .add_enabled(can, egui::Button::new(format!("Keep Right ({right_tag}) [→]")))
                    .on_hover_text(format!("Merge left → right, keeping cover {right_tag} (→ or l)"))
                    .clicked()
                {
                    self.send_merge(shell, current.id, &right_info.blob_sha256);
                }
                if ui
                    .add_enabled(can, egui::Button::new("Not duplicates [n]"))
                    .on_hover_text("Dismiss this pair as not duplicates (n)")
                    .clicked()
                {
                    self.send_dismiss(shell, current.id);
                }
                if ui
                    .add_enabled(!self.busy && self.items.len() > 1, egui::Button::new("Skip [u]"))
                    .on_hover_text("Move to the next pair without merging (u)")
                    .clicked()
                {
                    let pos = self.items.iter().position(|i| i.id == current.id).unwrap_or(0);
                    let next = (pos + 1) % self.items.len();
                    self.selected = Some(self.items[next].id);
                    self.comment.clear();
                    self.swapped = false;
                }
            });
        });
    }

    fn show_bulk_bar(&mut self, ui: &mut egui::Ui, shell: &mut Shell) {
        let active = !self.marked.is_empty();
        let marked_items: Vec<&DuplicateCoverItem> = if active {
            self.items.iter().filter(|i| self.marked.contains(&i.id)).collect()
        } else {
            Vec::new()
        };
        let recommended: Vec<(Uuid, String)> = marked_items
            .iter()
            .filter_map(|i| i.recommended_winner_sha().map(|sha| (i.id, sha.to_string())))
            .collect();
        let identical_pairs: Vec<(Uuid, String)> = marked_items
            .iter()
            .filter_map(|i| i.identical_winner_sha().map(|sha| (i.id, sha.to_string())))
            .collect();
        let all_ids: Vec<Uuid> = marked_items.iter().map(|i| i.id).collect();
        if active {
            let total_marked = marked_items.len();
            let ties = total_marked - recommended.len();
            let mut summary = format!("{} marked · {} recommended", crate::ui::thousands(total_marked), recommended.len());
            if !identical_pairs.is_empty() {
                summary.push_str(&format!(" · {} identical", identical_pairs.len()));
            }
            if ties > 0 {
                summary.push_str(&format!(" · {ties} tie(s)"));
            }
            self.last_bar_summary = summary;
            self.last_bar_rec = recommended.len();
            self.last_bar_identical = identical_pairs.len();
            self.last_bar_all = all_ids.len();
        }
        let can = !self.busy && shell.account.can("edit_metadata");
        let summary = self.last_bar_summary.clone();
        let rec_count = self.last_bar_rec;
        let id_count = self.last_bar_identical;
        let all_count = self.last_bar_all;

        marking::sliding_bar(ui, shell, "dup-covers", active, |ui, shell| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(&summary).font(font(13.0, semibold())).color(P.accent));
                if let Some(kind) = self.confirm_bulk_merge {
                    match kind {
                        ConfirmMerge::Recommended => {
                            ui.label(RichText::new(format!("Merge {rec_count} pair(s) keeping recommended cover?")).color(P.text).small());
                            if ui.add_enabled(can && !recommended.is_empty(), egui::Button::new("Confirm merge")).clicked() {
                                self.send_bulk_merge(shell, recommended);
                            }
                        }
                        ConfirmMerge::Identical => {
                            ui.label(RichText::new(format!("Merge {id_count} identical pair(s) (native, lossless, smaller file)?")).color(P.text).small());
                            if ui.add_enabled(can && !identical_pairs.is_empty(), egui::Button::new("Confirm merge")).clicked() {
                                self.send_bulk_merge(shell, identical_pairs);
                            }
                        }
                        ConfirmMerge::Dismiss => {
                            ui.label(RichText::new(format!("Dismiss {all_count} pair(s) as not duplicates?")).color(P.text).small());
                            if ui.add_enabled(can && !all_ids.is_empty(), egui::Button::new("Confirm dismiss")).clicked() {
                                self.confirm_bulk_merge = None;
                                self.send_bulk_dismiss(shell, all_ids);
                            }
                        }
                    }
                    if ui.add_enabled(!self.busy, egui::Button::new("Cancel")).clicked() {
                        self.confirm_bulk_merge = None;
                    }
                } else {
                    if ui
                        .add_enabled(
                            can && !recommended.is_empty(),
                            egui::Button::new(format!("Merge recommended ({rec_count})")),
                        )
                        .clicked()
                    {
                        self.confirm_bulk_merge = Some(ConfirmMerge::Recommended);
                    }
                    if ui
                        .add_enabled(
                            can && !identical_pairs.is_empty(),
                            egui::Button::new(format!("Merge identical ({id_count})")),
                        )
                        .on_hover_text("Keep native over upscaled, then lossless format, then smaller file size")
                        .clicked()
                    {
                        self.confirm_bulk_merge = Some(ConfirmMerge::Identical);
                    }
                    if ui
                        .add_enabled(can && !all_ids.is_empty(), egui::Button::new(format!("Dismiss ({all_count})")))
                        .clicked()
                    {
                        self.confirm_bulk_merge = Some(ConfirmMerge::Dismiss);
                    }
                    if ui.add_enabled(!self.busy, egui::Button::new("Clear")).clicked() {
                        self.marked.clear();
                        self.confirm_bulk_merge = None;
                    }
                    ui.label(RichText::new(marking::HINT).color(P.faint).small());
                }
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn show_card(
        &self,
        ui: &mut egui::Ui,
        shell: &mut Shell,
        title: &str,
        info: &CoverBlobInfo,
        orig: Option<&Original>,
        recommended: bool,
        img_side: f32,
        slot_id: Uuid,
    ) {
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(img_side), Sense::click());
        if !paint_original(ui, orig, rect, 8) {
            shell.cover(ui, info.cover(), slot_id, rect, 8, 0.2);
        }
        if resp
            .on_hover_cursor(egui::CursorIcon::ZoomIn)
            .on_hover_text("Click to open full-resolution original")
            .clicked()
            && let Some(c) = info.cover()
        {
            shell.open_original(ui.ctx(), c);
        }
        ui.add_space(6.0);
        self.show_meta(ui, shell, title, info, recommended);
    }

    fn show_meta(&self, ui: &mut egui::Ui, shell: &mut Shell, title: &str, info: &CoverBlobInfo, recommended: bool) {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(title).font(font(13.5, semibold())));
            if recommended {
                ui.label(RichText::new("★ Recommended").color(P.accent).small());
            }
        });
        let mut specs = format!("{}×{} · {} · {}", info.width, info.height, info.short_mime(), info.format_size());
        if let Some(q) = info.jpeg_quality {
            specs.push_str(&format!(" · Q{q}"));
        }
        if let Some(cs) = info.chroma_subsampling.as_deref() {
            specs.push_str(&format!(" {cs}"));
        }
        specs.push_str(&format!(" · {:.2} bpp", info.bpp));
        ui.label(RichText::new(specs).color(P.text).small());

        if info.likely_upscaled {
            let msg = if let Some(eff) = info.effective_side {
                format!("⚠ Likely upscaled (~{eff}px effective)")
            } else {
                format!("⚠ Likely upscaled (HF ratio {:.2})", info.hf_ratio)
            };
            ui.label(RichText::new(msg).color(P.danger).small());
        }
        if info.has_jpeg_artifacts {
            let msg = if info.mime == "image/png" {
                format!("⚠ JPEG artifacts detected in PNG (blockiness {:.2})", info.blockiness)
            } else {
                format!("⚠ Heavy JPEG compression (blockiness {:.2})", info.blockiness)
            };
            ui.label(RichText::new(msg).color(P.danger).small());
        }

        if !info.artists.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Artists:").color(P.muted).small());
                for (i, artist) in info.artists.iter().take(5).enumerate() {
                    if i > 0 {
                        ui.label(RichText::new(",").color(P.muted).small());
                    }
                    if ui.link(RichText::new(&artist.name).small()).clicked() {
                        shell.act(Action::Go(Page::Artist(artist.id)));
                    }
                }
                if info.artists.len() > 5 {
                    ui.label(RichText::new(format!("+{}", info.artists.len() - 5)).color(P.muted).small());
                }
            });
        }

        ui.label(
            RichText::new(format!("Used on {} track(s), {} album(s)", info.track_count, info.album_count))
                .color(P.muted)
                .small(),
        );
        if !info.descriptions.is_empty() {
            ui.label(RichText::new(format!("Comments: {}", info.descriptions.join(" | "))).color(P.muted).small());
        }
        if !info.sources.is_empty() {
            let names: Vec<&str> = info.sources.iter().map(|s| s.platform.as_str()).collect();
            ui.label(RichText::new(format!("Sources: {}", names.join(", "))).color(P.muted).small());
        }
        for owner in &info.sample_owners {
            let label = format!("{} · {}", owner.kind, if owner.title.is_empty() { "(untitled)" } else { &owner.title });
            if ui.link(RichText::new(label).small()).clicked() {
                if owner.kind == "track" {
                    shell.act(Action::Go(Page::Track(owner.id)));
                } else {
                    shell.act(Action::Go(Page::Album(owner.id)));
                }
            }
        }
    }

    fn send_merge(&mut self, shell: &Shell, id: Uuid, winner_sha256: &str) {
        self.busy = true;
        self.status = None;
        let (api, out, ctx) = (shell.api.clone(), self.action_result.clone(), shell.ctx.clone());
        let winner = winner_sha256.to_string();
        let desc = self.comment.trim().to_string();
        shell.runtime.spawn(async move {
            let body = if desc.is_empty() {
                json!({ "winner_sha256": winner })
            } else {
                json!({ "winner_sha256": winner, "description": desc })
            };
            let res = api
                .send_json::<MergeCoverOutcome>(reqwest::Method::POST, &format!("/api/covers/duplicates/{id}/merge"), Some(body))
                .await
                .map(|outcome| ActionDone::Merged {
                    id,
                    loser_sha256: outcome.loser_sha256,
                    auto_resolved: outcome.auto_resolved,
                    msg: if outcome.auto_resolved > 0 {
                        format!("Merged duplicate covers (auto-resolved {} other pair(s)).", outcome.auto_resolved)
                    } else {
                        "Merged duplicate covers.".to_string()
                    },
                })
                .map_err(|e| e.message);
            *out.lock().unwrap() = Some(res);
            ctx.request_repaint();
        });
    }

    fn send_dismiss(&mut self, shell: &Shell, id: Uuid) {
        self.busy = true;
        self.status = None;
        let (api, out, ctx) = (shell.api.clone(), self.action_result.clone(), shell.ctx.clone());
        shell.runtime.spawn(async move {
            let res = api
                .send(reqwest::Method::POST, &format!("/api/covers/duplicates/{id}/dismiss"), None)
                .await
                .map(|_| ActionDone::Dismissed { id, msg: "Dismissed pair.".to_string() })
                .map_err(|e| e.message);
            *out.lock().unwrap() = Some(res);
            ctx.request_repaint();
        });
    }

    fn send_bulk_merge(&mut self, shell: &Shell, pairs: Vec<(Uuid, String)>) {
        self.busy = true;
        self.confirm_bulk_merge = None;
        self.status = None;
        let (api, out, ctx) = (shell.api.clone(), self.action_result.clone(), shell.ctx.clone());
        shell.runtime.spawn(async move {
            let mut merged_ids = Vec::new();
            let mut losers = HashSet::new();
            let mut total_merged = 0usize;
            let mut total_auto = 0usize;
            let mut total_skipped = 0usize;
            let mut first_err: Option<String> = None;

            for chunk in pairs.chunks(200) {
                let items: Vec<serde_json::Value> = chunk
                    .iter()
                    .map(|(id, winner)| json!({ "id": id, "winner_sha256": winner }))
                    .collect();
                match api
                    .send_json::<BulkMergeCoverOutcome>(
                        reqwest::Method::POST,
                        "/api/covers/duplicates/bulk-merge",
                        Some(json!({ "items": items })),
                    )
                    .await
                {
                    Ok(outcome) => {
                        total_merged += outcome.merged.len();
                        total_skipped += outcome.skipped;
                        for m in outcome.merged {
                            total_auto += m.auto_resolved;
                            losers.insert(m.loser_sha256);
                        }
                        for (id, _) in chunk {
                            merged_ids.push(*id);
                        }
                        if first_err.is_none()
                            && let Some(f) = outcome.failed.first()
                        {
                            first_err = Some(f.error.clone());
                        }
                    }
                    Err(e) => {
                        first_err = Some(e.message);
                        break;
                    }
                }
            }

            let res = if total_merged == 0 && let Some(err) = first_err {
                Err(err)
            } else {
                let mut parts = vec![format!("Merged {total_merged} pair(s)")];
                if total_auto > 0 {
                    parts.push(format!("auto-resolved {total_auto}"));
                }
                if total_skipped > 0 {
                    parts.push(format!("skipped {total_skipped}"));
                }
                if let Some(err) = first_err {
                    parts.push(format!("error: {err}"));
                }
                Ok(ActionDone::BulkMerged {
                    ids: merged_ids,
                    losers,
                    auto_resolved: total_auto,
                    msg: format!("{}.", parts.join(", ")),
                })
            };
            *out.lock().unwrap() = Some(res);
            ctx.request_repaint();
        });
    }

    fn show_merge_all_modal(&mut self, ctx: &egui::Context, shell: &mut Shell) {
        let Some(kind) = self.confirm_merge_all else {
            return;
        };
        shell.modal_open = true;
        let filtered = !self.applied_filter.trim().is_empty();
        let (title, count, rule) = match kind {
            ConfirmMerge::Identical => (
                "Merge all identical covers",
                self.identical_total.max(0) as usize,
                "Keeps the native image over upscaled copies, then lossless over lossy formats, then the smaller file (most-used on ties).",
            ),
            ConfirmMerge::Recommended => (
                "Merge all recommended covers",
                self.recommended_total.max(0) as usize,
                "Keeps the higher-scoring cover based on quality, resolution, artifacts, and sources. Ties are left open for manual review.",
            ),
            ConfirmMerge::Dismiss => return,
        };
        let scope = if filtered {
            format!("Matching filter “{}”", self.applied_filter.trim())
        } else {
            "Across the entire library".to_string()
        };
        let mut start_merge = false;
        let mut cancel = false;
        let closed = modal::show(ctx, "dup-covers-merge-all", title, Vec2::new(460.0, 210.0), |ui| {
            ui.label(
                RichText::new(format!("{scope}: up to {} duplicate pair(s) will be merged in one transaction.", crate::ui::thousands(count)))
                    .color(P.text),
            );
            ui.add_space(6.0);
            ui.label(RichText::new(rule).color(P.muted).small());
            ui.add_space(6.0);
            ui.label(
                RichText::new("Pairs auto-resolved by an earlier merge in the same batch are skipped. When an owner has both covers, the losing cover is moved to Trash.")
                    .color(P.faint)
                    .small(),
            );
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let btn = if self.busy {
                    "Merging…".to_string()
                } else {
                    format!("Merge {} pair(s)", crate::ui::thousands(count))
                };
                if ui
                    .add_enabled(!self.busy && count > 0 && shell.account.can("edit_metadata"), egui::Button::new(btn))
                    .clicked()
                {
                    start_merge = true;
                }
                if ui.add_enabled(!self.busy, egui::Button::new("Cancel")).clicked() {
                    cancel = true;
                }
            });
        });
        if start_merge {
            self.send_bulk_merge_all(shell, kind);
        } else if (closed || cancel) && !self.busy {
            self.confirm_merge_all = None;
        }
    }

    fn send_bulk_merge_all(&mut self, shell: &Shell, kind: ConfirmMerge) {
        self.busy = true;
        self.status = None;
        let mode = match kind {
            ConfirmMerge::Identical => "identical",
            ConfirmMerge::Recommended => "recommended",
            ConfirmMerge::Dismiss => return,
        };
        let (artist, q) = parse_filter_params(&self.applied_filter);
        let mut body = json!({ "mode": mode });
        if let Some(artist) = artist {
            body["artist"] = json!(artist);
        }
        if let Some(q) = q {
            body["q"] = json!(q);
        }
        let (api, out, ctx) = (shell.api.clone(), self.action_result.clone(), shell.ctx.clone());
        shell.runtime.spawn(async move {
            let res = api
                .send_json::<BulkMergeAllOutcome>(reqwest::Method::POST, "/api/covers/duplicates/bulk-merge-all", Some(body))
                .await
                .map(|o| {
                    let mut parts = vec![format!("Merged {} pair(s)", crate::ui::thousands(o.merged))];
                    if o.auto_resolved > 0 {
                        parts.push(format!("auto-resolved {}", crate::ui::thousands(o.auto_resolved)));
                    }
                    if o.skipped > 0 {
                        parts.push(format!("skipped {}", crate::ui::thousands(o.skipped)));
                    }
                    if o.updated_covers > 0 || o.trashed_covers > 0 {
                        parts.push(format!(
                            "updated {} / trashed {} cover(s)",
                            crate::ui::thousands(o.updated_covers),
                            crate::ui::thousands(o.trashed_covers)
                        ));
                    }
                    ActionDone::BulkMergedAll { msg: format!("{}.", parts.join(", ")) }
                })
                .map_err(|e| e.message);
            *out.lock().unwrap() = Some(res);
            ctx.request_repaint();
        });
    }

    fn send_bulk_dismiss(&mut self, shell: &Shell, ids: Vec<Uuid>) {
        self.busy = true;
        self.confirm_bulk_merge = None;
        self.status = None;
        let (api, out, ctx) = (shell.api.clone(), self.action_result.clone(), shell.ctx.clone());
        shell.runtime.spawn(async move {
            let mut dismissed_ids = Vec::new();
            let mut total_dismissed = 0usize;
            let mut err_msg: Option<String> = None;

            for chunk in ids.chunks(200) {
                match api
                    .send_json::<BulkDismissOutcome>(
                        reqwest::Method::POST,
                        "/api/covers/duplicates/bulk-dismiss",
                        Some(json!({ "ids": chunk })),
                    )
                    .await
                {
                    Ok(outcome) => {
                        total_dismissed += outcome.dismissed;
                        dismissed_ids.extend_from_slice(chunk);
                    }
                    Err(e) => {
                        err_msg = Some(e.message);
                        break;
                    }
                }
            }

            let res = if total_dismissed == 0 && let Some(err) = err_msg {
                Err(err)
            } else {
                Ok(ActionDone::BulkDismissed {
                    ids: dismissed_ids,
                    count: total_dismissed,
                    msg: format!("Dismissed {total_dismissed} pair(s)."),
                })
            };
            *out.lock().unwrap() = Some(res);
            ctx.request_repaint();
        });
    }
}
