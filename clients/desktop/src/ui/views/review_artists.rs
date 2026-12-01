//! Artist proposals on the Review page: a tool's suggestions for an edit to an artist
//! (`GET /api/artist-proposals`): another name it appears under, a new name or disambiguation,
//! or another artist that is the same one and should be merged into it. Folded under a heading
//! above the tracks; each says why, with what the tool found. Adopt makes the edit as you
//! (`POST /api/artist-proposals/{id}/adopt`); Reject settles it with a reason, which the tool
//! reads back before proposing about the artist again.

use std::collections::HashMap;

use eframe::egui::{self, RichText, Sense};
use serde_json::Value;
use uuid::Uuid;

use crate::ui::task::Task;
use crate::ui::theme::{font, semibold, PALETTE as P};
use super::review_accounts::why;
use crate::ui::{Action, Page, Shell};

type Answer = Result<Value, String>;

#[derive(Default)]
pub struct ArtistProposals {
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

/// What adopting it does, in words.
fn change(item: &Value) -> Vec<String> {
    let patch = item.pointer("/proposal/patch").cloned().unwrap_or_default();
    let mut lines = Vec::new();
    if let Some(name) = text(&patch, &["name"]) {
        lines.push(format!("rename it to “{name}”"));
    }
    if let Some(text) = text(&patch, &["disambiguation"]) {
        lines.push(format!("set its disambiguation to “{text}”"));
    }
    for alias in patch.get("aliases_add").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        let also = item.get("also_named").and_then(Value::as_array).into_iter().flatten().find(|pair| pair.get(0).and_then(Value::as_str) == Some(alias));
        match also.and_then(|pair| pair.get(1)).and_then(Value::as_str) {
            Some(other) => lines.push(format!("add the alias “{alias}” (also the name of “{other}” in the library)")),
            None => lines.push(format!("add the alias “{alias}”")),
        }
    }
    if patch.get("merge_from").is_some() {
        lines.push(format!("merge “{}” into it, keeping that name as an alias", text(item, &["merge_from_name"]).unwrap_or("an artist you can't see")));
    }
    lines
}

impl ArtistProposals {
    /// Asks the server again the next time the page is shown.
    pub fn opened(&mut self) {
        self.asked = false;
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell) {
        if !self.asked {
            self.asked = true;
            self.loaded.start_with(shell, |api| async move {
                api.send_json::<Vec<Value>>(reqwest::Method::GET, "/api/artist-proposals", None).await.map_err(|e| e.message)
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
        let title = format!("Proposed artist edits ({})", self.items.len());
        egui::CollapsingHeader::new(RichText::new(title).font(font(14.0, semibold()))).id_salt("review-proposed-artists").show(ui, |ui| {
            ui.label(RichText::new("Changes to an artist a tool suggests (another name, a duplicate to merge): adopt to make the edit, or reject with why.").color(P.faint).small());
            let busy = self.sent.is_running();
            let all: Vec<Uuid> = self.items.iter().filter_map(id_of).collect();
            if ui.add_enabled(!busy, egui::Button::new(format!("Adopt all {}", all.len()))).clicked() {
                self.error = None;
                let body = serde_json::json!({ "ids": all });
                self.sent.send_with(shell, |api| async move {
                    let answer = api.send_json::<Value>(reqwest::Method::POST, "/api/artist-proposals/adopt", Some(body)).await.map_err(|e| e.message);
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
            egui::ScrollArea::vertical().id_salt("review-proposed-artists-list").max_height(super::review_lost::folded_list_height(ui)).auto_shrink([false, true]).show(ui, |ui| {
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
        let artist = text(item, &["artist_name"]).unwrap_or("?").to_string();
        let artist_id = text(item, &["artist_id"]).and_then(|s| s.parse::<Uuid>().ok());
        ui.horizontal_wrapped(|ui| {
            let name = ui.add(egui::Label::new(RichText::new(artist).font(font(13.5, semibold())).color(P.accent)).sense(Sense::click()));
            if let Some(artist_id) = artist_id
                && name.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Its page").clicked()
            {
                shell.act(Action::Go(Page::Artist(artist_id)));
            }
            ui.label(RichText::new(change(item).join("; ")).color(P.text));
        });
        let proposal = item.get("proposal").cloned().unwrap_or_default();
        why(ui, &proposal);
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Adopt")).clicked() {
                self.error = None;
                self.sent.send_with(shell, |api| async move {
                    let answer = api.send_json::<Value>(reqwest::Method::POST, &format!("/api/artist-proposals/{id}/adopt"), Some(serde_json::json!({}))).await.map_err(|e| e.message);
                    (vec![id], "Adopted.", answer)
                });
            }
            let reason = self.reasons.entry(id).or_default();
            ui.add(egui::TextEdit::singleline(reason).hint_text("why it's wrong (the tool reads this)").desired_width(260.0));
            if ui.add_enabled(!busy, egui::Button::new("Reject")).clicked() {
                self.error = None;
                let body = serde_json::json!({ "resolution": reason.trim() });
                self.sent.send_with(shell, |api| async move {
                    let answer = api.send_json::<Value>(reqwest::Method::POST, &format!("/api/artist-proposals/{id}/resolve"), Some(body)).await.map_err(|e| e.message);
                    (vec![id], "Rejected.", answer)
                });
            }
        });
    }
}
