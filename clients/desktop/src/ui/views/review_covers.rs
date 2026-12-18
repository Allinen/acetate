//! Duplicate cover review workbench: side-by-side & A/B flicker visual comparison with
//! image quality telemetry (upscale detection, JPEG quality/blockiness, bpp, sources,
//! comments) to safely merge duplicate covers keeping the genuinely better image.

use std::sync::{Arc, Mutex};

use eframe::egui::{self, Key, RichText, Sense, Vec2};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::catalog::model::{Cover, CoverKey};
use crate::details::Source;
use crate::ui::theme::{font, semibold, PALETTE as P};
use crate::ui::{Action, Page, Shell};

#[derive(Debug, Clone, Deserialize)]
pub struct CoverOwnerSummary {
    pub kind: String,
    pub id: Uuid,
    pub title: String,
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
    pub match_kind: String,
    pub phash_dist: i16,
    pub dhash_dist: i16,
    pub color_dist: f32,
    pub same_owner: bool,
    pub recommended: String,
    pub a: CoverBlobInfo,
    pub b: CoverBlobInfo,
}

#[derive(Debug, Clone, Deserialize)]
struct DuplicateCoversPage {
    total: i64,
    items: Vec<DuplicateCoverItem>,
}

#[derive(Debug, Clone, Deserialize)]
struct MergeCoverOutcome {
    loser_sha256: String,
    #[serde(default)]
    auto_resolved: usize,
}

enum ActionDone {
    Merged { id: Uuid, loser_sha256: String, auto_resolved: usize, msg: String },
    Dismissed { id: Uuid, msg: String },
}

struct PageLoad {
    append: bool,
    result: Result<DuplicateCoversPage, String>,
}

const PAGE_SIZE: usize = 200;

#[derive(Default)]
pub struct DuplicateCovers {
    items: Vec<DuplicateCoverItem>,
    total: i64,
    filter_kind: Option<&'static str>,
    selected: Option<Uuid>,
    loading: bool,
    loaded: Arc<Mutex<Option<PageLoad>>>,
    busy: bool,
    action_result: Arc<Mutex<Option<Result<ActionDone, String>>>>,
    status: Option<Result<String, String>>,
    /// True: single-frame A/B flicker compare; false: side-by-side.
    flicker: bool,
    /// Which side is currently shown in flicker mode (false = A, true = B).
    flicker_b: bool,
    /// Optional comment override applied on merge.
    comment: String,
}

impl DuplicateCovers {
    pub fn count(&self) -> usize {
        self.total.max(0) as usize
    }

    pub fn refresh(&mut self, shell: &Shell) {
        self.fetch_page(shell, 0, false);
    }

    fn load_more(&mut self, shell: &Shell) {
        let offset = self.items.len();
        self.fetch_page(shell, offset, true);
    }

    fn fetch_page(&mut self, shell: &Shell, offset: usize, append: bool) {
        if self.loading {
            return;
        }
        self.loading = true;
        let mut path = format!("/api/covers/duplicates?limit={PAGE_SIZE}&offset={offset}");
        if let Some(kind) = self.filter_kind {
            path.push_str(&format!("&match_kind={kind}"));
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
        if let Some(load) = self.loaded.lock().unwrap().take() {
            self.loading = false;
            match load.result {
                Ok(page) => {
                    self.total = page.total;
                    if load.append {
                        for item in page.items {
                            if !self.items.iter().any(|existing| existing.id == item.id) {
                                self.items.push(item);
                            }
                        }
                    } else {
                        self.items = page.items;
                    }
                    if !self.selected.is_some_and(|id| self.items.iter().any(|i| i.id == id)) {
                        self.selected = self.items.first().map(|i| i.id);
                    }
                }
                Err(err) => {
                    self.status = Some(Err(err));
                }
            }
        }
        let action = self.action_result.lock().unwrap().take();
        if let Some(res) = action {
            self.busy = false;
            match res {
                Ok(ActionDone::Merged { id, loser_sha256, auto_resolved, msg }) => {
                    let pos = self.items.iter().position(|i| i.id == id).unwrap_or(0);
                    self.items.retain(|i| i.id != id && i.a.blob_sha256 != loser_sha256 && i.b.blob_sha256 != loser_sha256);
                    self.total = (self.total - 1 - auto_resolved as i64).max(self.items.len() as i64);
                    self.selected = self.items.get(pos).or_else(|| self.items.last()).map(|i| i.id);
                    self.comment.clear();
                    self.status = Some(Ok(msg));
                    shell.act(Action::RefreshLibrary);
                    if self.items.len() < 20 && (self.items.len() as i64) < self.total {
                        self.load_more(shell);
                    }
                }
                Ok(ActionDone::Dismissed { id, msg }) => {
                    let pos = self.items.iter().position(|i| i.id == id).unwrap_or(0);
                    self.items.retain(|i| i.id != id);
                    self.total = (self.total - 1).max(self.items.len() as i64);
                    self.selected = self.items.get(pos).or_else(|| self.items.last()).map(|i| i.id);
                    self.comment.clear();
                    self.status = Some(Ok(msg));
                    if self.items.len() < 20 && (self.items.len() as i64) < self.total {
                        self.load_more(shell);
                    }
                }
                Err(err) => {
                    self.status = Some(Err(err));
                }
            }
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell) {
        ui.horizontal_wrapped(|ui| {
            let label = if self.loading { "Refreshing…" } else { "Refresh" };
            if ui.add_enabled(!self.loading, egui::Button::new(label).small()).clicked() {
                self.refresh(shell);
            }
            ui.separator();
            let mut filter_changed = false;
            if ui.selectable_label(self.filter_kind.is_none(), "All").clicked() && self.filter_kind.is_some() {
                self.filter_kind = None;
                filter_changed = true;
            }
            if ui.selectable_label(self.filter_kind == Some("visual_duplicate"), "Duplicates").clicked()
                && self.filter_kind != Some("visual_duplicate")
            {
                self.filter_kind = Some("visual_duplicate");
                filter_changed = true;
            }
            if ui.selectable_label(self.filter_kind == Some("variant"), "Variants").clicked()
                && self.filter_kind != Some("variant")
            {
                self.filter_kind = Some("variant");
                filter_changed = true;
            }
            if filter_changed {
                self.items.clear();
                self.selected = None;
                self.refresh(shell);
            }
            ui.separator();
            if ui.selectable_label(!self.flicker, "Side-by-side").clicked() {
                self.flicker = false;
            }
            if ui.selectable_label(self.flicker, "A/B Flicker (Space)").clicked() {
                self.flicker = true;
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
            let msg = if self.loading {
                "Loading duplicate covers…"
            } else {
                "No duplicate covers waiting for review. Run “Duplicate covers” in Settings → Health to scan."
            };
            ui.label(RichText::new(msg).color(P.muted));
            return;
        }

        if self.flicker && !ui.ctx().egui_wants_keyboard_input() && ui.input(|i| i.key_pressed(Key::Space)) {
            self.flicker_b = !self.flicker_b;
        }

        let rest = ui.available_rect_before_wrap();
        let list_w = 300.0f32.min(rest.width() * 0.32);
        let list_rect = egui::Rect::from_min_size(rest.min, Vec2::new(list_w, rest.height()));
        let detail_rect = egui::Rect::from_min_max(egui::pos2(list_rect.right() + 16.0, rest.top()), rest.max);

        let mut list_ui = ui.new_child(egui::UiBuilder::new().max_rect(list_rect));
        egui::ScrollArea::vertical().id_salt("dup-covers-list").show(&mut list_ui, |ui| {
            for item in &self.items {
                let is_sel = self.selected == Some(item.id);
                let fill = if is_sel { P.surface } else { egui::Color32::TRANSPARENT };
                let resp = egui::Frame::NONE
                    .fill(fill)
                    .corner_radius(6)
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (ra, _) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
                            shell.cover(ui, item.a.cover(), item.id, ra, 4, 0.0);
                            let (rb, _) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
                            shell.cover(ui, item.b.cover(), Uuid::from_u128(item.id.as_u128().wrapping_add(1)), rb, 4, 0.0);
                            ui.vertical(|ui| {
                                let title = format!("{}×{} vs {}×{}", item.a.width, item.a.height, item.b.width, item.b.height);
                                ui.label(RichText::new(title).font(font(12.5, semibold())));
                                let mut tags = Vec::new();
                                if item.match_kind == "variant" {
                                    tags.push("Variant");
                                } else {
                                    tags.push("Duplicate");
                                }
                                if item.same_owner {
                                    tags.push("Same owner");
                                }
                                ui.label(RichText::new(tags.join(" · ")).color(P.muted).small());
                            });
                        });
                    })
                    .response
                    .interact(Sense::click());
                if resp.clicked() {
                    self.selected = Some(item.id);
                    self.comment.clear();
                }
            }
            if (self.items.len() as i64) < self.total {
                ui.add_space(8.0);
                let remaining = (self.total - self.items.len() as i64).max(0) as usize;
                let btn = if self.loading {
                    "Loading more…".to_string()
                } else {
                    format!("Load more ({} remaining)", crate::ui::thousands(remaining))
                };
                if ui.add_enabled(!self.loading, egui::Button::new(btn).small()).clicked() {
                    self.load_more(shell);
                }
            }
        });

        let Some(current) = self.selected.and_then(|id| self.items.iter().find(|i| i.id == id)).cloned() else {
            return;
        };

        let mut detail_ui = ui.new_child(egui::UiBuilder::new().max_rect(detail_rect));
        egui::ScrollArea::vertical().id_salt("dup-covers-detail").show(&mut detail_ui, |ui| {
            let match_note = if current.match_kind == "variant" {
                format!(
                    "Cropped / altered variant (pHash {}, dHash {}, color Δ {:.1})",
                    current.phash_dist, current.dhash_dist, current.color_dist
                )
            } else {
                format!(
                    "Visual duplicate (pHash {}, dHash {}, color Δ {:.1})",
                    current.phash_dist, current.dhash_dist, current.color_dist
                )
            };
            ui.label(RichText::new(match_note).color(P.muted).small());
            ui.add_space(8.0);

            if self.flicker {
                let side = if self.flicker_b { &current.b } else { &current.a };
                let label = if self.flicker_b { "Showing Right (B) — Space or click to flip" } else { "Showing Left (A) — Space or click to flip" };
                ui.horizontal(|ui| {
                    ui.label(RichText::new(label).font(font(13.0, semibold())).color(P.accent));
                    if ui.small_button("Flip A ↔ B").clicked() {
                        self.flicker_b = !self.flicker_b;
                    }
                });
                ui.add_space(4.0);
                let img_side = 360.0f32.min(ui.available_width() - 16.0);
                let (rect, resp) = ui.allocate_exact_size(Vec2::splat(img_side), Sense::click());
                shell.cover(ui, side.cover(), current.id, rect, 8, 0.2);
                if resp.clicked() {
                    self.flicker_b = !self.flicker_b;
                }
                ui.add_space(8.0);
                ui.columns(2, |cols| {
                    self.show_meta(&mut cols[0], shell, "Left (A)", &current.a, current.recommended == "a");
                    self.show_meta(&mut cols[1], shell, "Right (B)", &current.b, current.recommended == "b");
                });
            } else {
                let img_side = ((ui.available_width() - 32.0) * 0.5).clamp(180.0, 340.0);
                ui.columns(2, |cols| {
                    self.show_card(&mut cols[0], shell, "Left (A)", &current.a, current.recommended == "a", img_side, current.id);
                    self.show_card(
                        &mut cols[1],
                        shell,
                        "Right (B)",
                        &current.b,
                        current.recommended == "b",
                        img_side,
                        Uuid::from_u128(current.id.as_u128().wrapping_add(1)),
                    );
                });
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Merged comment (optional):").color(P.muted).small());
                ui.add(egui::TextEdit::singleline(&mut self.comment).hint_text("Leave blank to keep existing comments").desired_width(280.0));
            });
            ui.add_space(8.0);
            let can = !self.busy && shell.account.can("edit_metadata");
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(can, egui::Button::new("Keep Left (merge right → left)")).clicked() {
                    self.send_merge(shell, current.id, &current.a.blob_sha256);
                }
                if ui.add_enabled(can, egui::Button::new("Keep Right (merge left → right)")).clicked() {
                    self.send_merge(shell, current.id, &current.b.blob_sha256);
                }
                if ui.add_enabled(can, egui::Button::new("Not duplicates (dismiss)")).clicked() {
                    self.send_dismiss(shell, current.id);
                }
                if ui.add_enabled(!self.busy && self.items.len() > 1, egui::Button::new("Skip")).clicked() {
                    let pos = self.items.iter().position(|i| i.id == current.id).unwrap_or(0);
                    let next = (pos + 1) % self.items.len();
                    self.selected = Some(self.items[next].id);
                    self.comment.clear();
                }
            });
        });
    }

    fn show_card(
        &self,
        ui: &mut egui::Ui,
        shell: &mut Shell,
        title: &str,
        info: &CoverBlobInfo,
        recommended: bool,
        img_side: f32,
        slot_id: Uuid,
    ) {
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(img_side), Sense::click());
        shell.cover(ui, info.cover(), slot_id, rect, 8, 0.2);
        if resp.on_hover_cursor(egui::CursorIcon::ZoomIn).on_hover_text("Click to open full-resolution original").clicked()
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
}
