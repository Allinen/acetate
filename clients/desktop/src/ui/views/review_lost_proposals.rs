//! Lost song proposals on the Review page: a tool's suggestions of what a lost song lacks
//! (`GET /api/lost-song-proposals`): more places it was (sources), and the release date and
//! length one of them shows. Folded under a heading above the tracks, each with what it adds
//! and why. Adopt adds it as you (`POST /api/lost-song-proposals/{id}/adopt`; refused, and
//! left here, when someone changed the date or length since); Reject settles it with a
//! reason, which the tool reads back before proposing about the lost song again.

use std::collections::HashMap;

use eframe::egui::{self, RichText, Sense};
use serde_json::Value;
use uuid::Uuid;

use crate::ui::task::Task;
use crate::ui::theme::{font, semibold, PALETTE as P};
use crate::ui::widgets::length;
use crate::ui::{Action, Page, Shell};

type Answer = Result<Value, String>;

#[derive(Default)]
pub struct LostSongProposals {
    asked: bool,
    loaded: Task<Result<Vec<Value>, String>>,
    items: Vec<Value>,
    /// An adoption or rejection sent: (the proposals it was for, what it says when done, the answer).
    sent: Task<(Vec<Uuid>, &'static str, Answer)>,
    /// Typed rejection reasons, per proposal.
    reasons: HashMap<Uuid, String>,
    notice: Option<String>,
    error: Option<String>,
}

fn id_of(item: &Value) -> Option<Uuid> {
    item.get("id").and_then(Value::as_str).and_then(|s| s.parse().ok())
}

fn text<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter().try_fold(value, |v, key| v.get(*key))?.as_str()
}

/// A source as a person knows it: its SoundCloud page when the data has a permalink.
fn source_link(source: &Value) -> (String, Option<String>) {
    let platform = text(source, &["platform"]).unwrap_or("?");
    let data = source.get("data").cloned().unwrap_or_default();
    match (platform, text(&data, &["song_permalink"])) {
        ("soundcloud", Some(p)) => (format!("soundcloud.com/{p}"), Some(format!("https://soundcloud.com/{p}"))),
        _ => (format!("{platform} {data}"), None),
    }
}

/// A fact's change, "none → 2019-05", if the proposal makes one.
fn fact_change(item: &Value, field: &str, shown: impl Fn(&Value) -> String) -> Option<String> {
    let to = item.pointer(&format!("/proposal/{field}")).filter(|v| !v.is_null())?;
    let was = item.pointer(&format!("/facts_was/{field}")).filter(|v| !v.is_null()).map_or_else(|| "none".to_string(), &shown);
    Some(format!("{was} → {}", shown(to)))
}

impl LostSongProposals {
    /// Asks the server again the next time the page is shown.
    pub fn opened(&mut self) {
        self.asked = false;
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell) {
        if !self.asked {
            self.asked = true;
            self.loaded.start_with(shell, |api| async move {
                api.send_json::<Vec<Value>>(reqwest::Method::GET, "/api/lost-song-proposals", None).await.map_err(|e| e.message)
            });
        }
        if let Some(loaded) = self.loaded.poll() {
            // Not an editor, or an older server: there's nothing to show.
            self.items = loaded.unwrap_or_default();
        }
        if let Some((ids, done, answer)) = self.sent.poll() {
            match answer {
                Ok(value) => {
                    let refused: Vec<(Uuid, String)> = value
                        .get("refused")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|r| Some((id_of(r)?, text(r, &["message"]).unwrap_or("refused").to_string())))
                        .collect();
                    let settled: Vec<Uuid> = ids.into_iter().filter(|id| !refused.iter().any(|(r, _)| r == id)).collect();
                    self.items.retain(|item| id_of(item).is_none_or(|id| !settled.contains(&id)));
                    self.notice = Some(match refused.first() {
                        None => done.to_string(),
                        Some((_, why)) => format!("{done} {} refused (still here): {why}", refused.len()),
                    });
                    shell.act(Action::RefreshLibrary);
                }
                Err(err) => self.error = Some(err),
            }
        }
        if self.items.is_empty() {
            return;
        }
        let title = format!("Lost song proposals ({})", self.items.len());
        egui::CollapsingHeader::new(RichText::new(title).font(font(14.0, semibold()))).id_salt("review-lost-song-proposals").show(ui, |ui| {
            ui.label(RichText::new("What a tool found a lost song lacks: adopt to add it, or reject with why.").color(P.faint).small());
            let busy = self.sent.is_running();
            let all: Vec<Uuid> = self.items.iter().filter_map(id_of).collect();
            if ui.add_enabled(!busy, egui::Button::new(format!("Adopt all {}", all.len()))).clicked() {
                self.error = None;
                let body = serde_json::json!({ "ids": all });
                self.sent.send_with(shell, |api| async move {
                    let answer = api.send_json::<Value>(reqwest::Method::POST, "/api/lost-song-proposals/adopt", Some(body)).await.map_err(|e| e.message);
                    (all, "Adopted.", answer)
                });
            }
            if let Some(notice) = &self.notice {
                ui.label(RichText::new(notice.as_str()).color(P.muted).small());
            }
            if let Some(err) = &self.error {
                ui.label(RichText::new(err.as_str()).color(P.danger).small());
            }
            // Scrolls within a part of the page, so a long list leaves the rest reachable.
            egui::ScrollArea::vertical().id_salt("review-lost-song-proposals-list").max_height(super::review_lost::folded_list_height(ui)).auto_shrink([false, true]).show(ui, |ui| {
                for item in self.items.clone() {
                    let Some(id) = id_of(&item) else { continue };
                    ui.separator();
                    self.row(ui, shell, &item, id, busy);
                }
            });
        });
        ui.add_space(4.0);
    }

    fn row(&mut self, ui: &mut egui::Ui, shell: &mut Shell, item: &Value, id: Uuid, busy: bool) {
        ui.horizontal_wrapped(|ui| {
            let name = text(item, &["name"]).unwrap_or("?");
            let label = ui.add(egui::Label::new(RichText::new(name).font(font(13.5, semibold())).color(P.accent)).sense(Sense::click()));
            if let Some(extra) = text(item, &["extra_id"]).and_then(|s| s.parse::<Uuid>().ok())
                && label.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Its page").clicked()
            {
                shell.act(Action::Go(Page::Extra(extra)));
            }
            let artists: Vec<&str> = item.get("artists").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            if !artists.is_empty() {
                ui.label(RichText::new(artists.join(", ")).color(P.muted));
            }
        });
        for source in item.pointer("/proposal/sources").and_then(Value::as_array).into_iter().flatten() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Add the source").color(P.text));
                match source_link(source) {
                    (shown, Some(url)) => {
                        ui.hyperlink_to(shown, &url).on_hover_text(url);
                    }
                    (shown, None) => {
                        ui.label(RichText::new(shown).small());
                    }
                }
            });
        }
        if let Some(change) = fact_change(item, "release_date", |v| v.as_str().unwrap_or("?").to_string()) {
            ui.label(RichText::new(format!("Release date: {change}")).color(P.text));
        }
        if let Some(change) = fact_change(item, "duration_ms", |v| length(v.as_i64())) {
            ui.label(RichText::new(format!("Length: {change}")).color(P.text));
        }
        super::review_accounts::why(ui, &item.get("proposal").cloned().unwrap_or_default());
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Adopt")).clicked() {
                self.error = None;
                self.sent.send_with(shell, |api| async move {
                    let answer = api.send_json::<Value>(reqwest::Method::POST, &format!("/api/lost-song-proposals/{id}/adopt"), Some(serde_json::json!({}))).await.map_err(|e| e.message);
                    (vec![id], "Adopted.", answer)
                });
            }
            let reason = self.reasons.entry(id).or_default();
            ui.add(egui::TextEdit::singleline(reason).hint_text("why it's wrong (the tool reads this)").desired_width(260.0));
            if ui.add_enabled(!busy, egui::Button::new("Reject")).clicked() {
                self.error = None;
                let body = serde_json::json!({ "resolution": reason.trim() });
                self.sent.send_with(shell, |api| async move {
                    let answer = api.send_json::<Value>(reqwest::Method::POST, &format!("/api/lost-song-proposals/{id}/resolve"), Some(body)).await.map_err(|e| e.message);
                    (vec![id], "Rejected.", answer)
                });
            }
        });
    }
}
