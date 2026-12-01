//! Account proposals on the Review page: a tool's suggestions about whose a platform account
//! is (`GET /api/account-proposals`). Either an account is an artist's own and goes on it, or
//! an account an artist holds isn't its own (a label's, a collective's…) and moves: off the
//! artist, onto the right artist or a grouping, with the tracks that came from it; or an
//! account nobody holds is a label's (a collective's…) and goes to a grouping of its own. Folded
//! under a heading above the tracks; each says why, with what the tool found. Adopt makes the
//! change as you (`POST /api/account-proposals/{id}/adopt`); Reject settles it with a reason,
//! which the tool reads back before proposing about the account again.

use std::collections::HashMap;

use eframe::egui::{self, RichText, Sense};
use serde_json::Value;
use uuid::Uuid;

use crate::ui::task::Task;
use crate::ui::theme::{font, medium, semibold, PALETTE as P};
use crate::ui::{Action, Page, Shell};

type Answer = Result<Value, String>;

#[derive(Default)]
pub struct AccountProposals {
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

/// The account as a person knows it: its SoundCloud page if the data has a permalink.
fn account_link(item: &Value) -> (String, Option<String>) {
    let platform = text(item, &["platform"]).unwrap_or("?");
    let account = text(item, &["account"]).unwrap_or("?");
    let data = item.pointer("/proposal/data");
    let permalink = data.and_then(|d| d.get("artist_permalink")).and_then(Value::as_str);
    match (platform, permalink) {
        ("soundcloud", Some(p)) => (format!("soundcloud.com/{p}"), Some(format!("https://soundcloud.com/{p}"))),
        ("soundcloud", None) => (format!("SoundCloud account {account}"), Some(format!("https://api.soundcloud.com/users/{account}"))),
        _ => (format!("{platform} account {account}"), None),
    }
}

/// What adopting it does, in words.
fn change(item: &Value) -> String {
    let proposal = item.get("proposal").cloned().unwrap_or_default();
    let tracks = proposal.get("tracks").and_then(Value::as_array).map_or(0, Vec::len);
    let with = if tracks > 0 { format!(", with the {tracks} tracks that came from it") } else { String::new() };
    let to = if let Some(name) = text(item, &["to_name"]) {
        format!("“{name}”")
    } else if let Some(new) = proposal.pointer("/to/new_grouping") {
        format!("a new {} grouping “{}”", text(new, &["kind"]).unwrap_or("?"), text(new, &["name"]).unwrap_or("?"))
    } else {
        "somewhere you can't see".into()
    };
    match text(&proposal, &["change"]) {
        Some("add") => "is its own account: add it".into(),
        Some("move") => format!("isn't its own: move it to {to}{with}"),
        Some("group") => format!("is nobody's in the library: put it in {to}{with}"),
        _ => "?".into(),
    }
}

/// A proposal's reason, the evidence for it (links and the words quoted) and who proposed it:
/// shown alike for proposals about accounts and about lost songs.
pub fn why(ui: &mut egui::Ui, proposal: &Value) {
    if let Some(reason) = text(proposal, &["reason"]).filter(|r| !r.is_empty()) {
        ui.label(RichText::new(reason).color(P.muted));
    }
    for e in proposal.get("evidence").and_then(Value::as_array).into_iter().flatten() {
        ui.horizontal_wrapped(|ui| {
            let label = text(e, &["label"]).unwrap_or("?");
            match text(e, &["url"]) {
                Some(url) => {
                    ui.hyperlink_to(label, url).on_hover_text(url);
                }
                None => {
                    ui.label(RichText::new(label).small());
                }
            }
            if let Some(quote) = text(e, &["quote"]) {
                ui.label(RichText::new(format!("“{quote}”")).color(P.faint).italics().small());
            }
        });
    }
    if let Some(agent) = text(proposal, &["agent"]) {
        ui.label(RichText::new(format!("by {agent}")).font(font(11.5, medium())).color(P.faint));
    }
}

impl AccountProposals {
    /// Asks the server again the next time the page is shown.
    pub fn opened(&mut self) {
        self.asked = false;
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell) {
        if !self.asked {
            self.asked = true;
            self.loaded.start_with(shell, |api| async move {
                api.send_json::<Vec<Value>>(reqwest::Method::GET, "/api/account-proposals", None).await.map_err(|e| e.message)
            });
        }
        if let Some(loaded) = self.loaded.poll() {
            // Not an editor of sources, or an older server: there's nothing to show.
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
        let title = format!("Proposed accounts ({})", self.items.len());
        egui::CollapsingHeader::new(RichText::new(title).font(font(14.0, semibold()))).id_salt("review-proposed-accounts").show(ui, |ui| {
            ui.label(RichText::new("Whose a platform account is, as a tool judged it: adopt to make the change, or reject with why.").color(P.faint).small());
            let busy = self.sent.is_running();
            let all: Vec<Uuid> = self.items.iter().filter_map(id_of).collect();
            if ui.add_enabled(!busy, egui::Button::new(format!("Adopt all {}", all.len()))).clicked() {
                self.error = None;
                let body = serde_json::json!({ "ids": all });
                self.sent.send_with(shell, |api| async move {
                    let answer = api.send_json::<Value>(reqwest::Method::POST, "/api/account-proposals/adopt", Some(body)).await.map_err(|e| e.message);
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
            egui::ScrollArea::vertical().id_salt("review-proposed-accounts-list").max_height(super::review_lost::folded_list_height(ui)).auto_shrink([false, true]).show(ui, |ui| {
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
        // None: a proposal about an account no artist holds (`group`).
        let artist = text(item, &["artist_name"]).map(str::to_string);
        let artist_id = text(item, &["artist_id"]).and_then(|s| s.parse::<Uuid>().ok());
        let (account, url) = account_link(item);
        ui.horizontal_wrapped(|ui| {
            if let Some(artist) = artist {
                let name = ui.add(egui::Label::new(RichText::new(artist).font(font(13.5, semibold())).color(P.accent)).sense(Sense::click()));
                if let Some(artist_id) = artist_id
                    && name.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Its page").clicked()
                {
                    shell.act(Action::Go(Page::Artist(artist_id)));
                }
            }
            match &url {
                Some(url) => {
                    ui.hyperlink_to(account.as_str(), url).on_hover_text(url);
                }
                None => {
                    ui.label(account.as_str());
                }
            }
            ui.label(RichText::new(change(item)).color(P.text));
        });
        let proposal = item.get("proposal").cloned().unwrap_or_default();
        why(ui, &proposal);
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Adopt")).clicked() {
                self.error = None;
                self.sent.send_with(shell, |api| async move {
                    let answer = api.send_json::<Value>(reqwest::Method::POST, &format!("/api/account-proposals/{id}/adopt"), Some(serde_json::json!({}))).await.map_err(|e| e.message);
                    (vec![id], "Adopted.", answer)
                });
            }
            let reason = self.reasons.entry(id).or_default();
            ui.add(egui::TextEdit::singleline(reason).hint_text("why it's wrong (the tool reads this)").desired_width(260.0));
            if ui.add_enabled(!busy, egui::Button::new("Reject")).clicked() {
                self.error = None;
                let body = serde_json::json!({ "resolution": reason.trim() });
                self.sent.send_with(shell, |api| async move {
                    let answer = api.send_json::<Value>(reqwest::Method::POST, &format!("/api/account-proposals/{id}/resolve"), Some(body)).await.map_err(|e| e.message);
                    (vec![id], "Rejected.", answer)
                });
            }
        });
    }
}
