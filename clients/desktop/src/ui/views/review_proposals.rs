//! Proposals from tools on the Review page: a script's or a language model's suggested
//! changes to an artist (another name, a duplicate to merge), to whose a platform account is,
//! and to what a lost song lacks (`GET /api/proposals`; the words for each are `core`'s
//! `proposals`). One folded section above the tracks, "Proposals from tools", filtered by
//! kind and by text, each row saying what adopting it does and why, with the evidence and who
//! proposed it. Adopt makes the change as you; Reject settles it with a reason, which the tool
//! reads back before proposing the same thing again. Rows can be marked, and the marked ones
//! adopted or rejected together; one that is refused or stale stays, marked, to look at.
//! Proposals about tracks are the page's flags (`review_proposal`); lost songs a tool made
//! with status `proposed` are another list (`review_lost`).

use std::collections::{HashMap, HashSet};

use eframe::egui::{self, RichText, Sense};
use uuid::Uuid;

use crate::proposals::{self, Answer, Kind, Listed};
use crate::ui::task::Task;
use crate::ui::theme::{font, medium, semibold, PALETTE as P};
use crate::ui::{thousands, widgets, Action, Page, Shell};

/// What was asked of the server: (what the notice calls it, the answer).
type Sent = (&'static str, Answer);

#[derive(Default)]
pub struct ProposalsFromTools {
    asked: bool,
    loaded: Task<Result<Vec<Listed>, String>>,
    items: Vec<Listed>,
    load_error: Option<String>,
    /// Only this kind is shown.
    kind: Option<Kind>,
    /// Narrows the list by artist, lost song title, account or proposer; marking all marks
    /// only those shown.
    filter: String,
    marked: HashSet<Uuid>,
    /// An adoption or rejection sent.
    sent: Task<Sent>,
    /// Typed rejection reasons, per proposal, and for the marked ones.
    reasons: HashMap<Uuid, String>,
    marked_reason: String,
    notice: Option<String>,
    error: Option<String>,
}

/// A proposal's reason, the evidence for it (links and the words quoted) and who proposed it.
pub fn why(ui: &mut egui::Ui, item: &Listed) {
    if !item.reason().is_empty() {
        ui.label(RichText::new(item.reason()).color(P.muted));
    }
    for e in item.evidence() {
        ui.horizontal_wrapped(|ui| {
            match &e.url {
                Some(url) => {
                    ui.hyperlink_to(e.label.as_str(), url).on_hover_text(url);
                }
                None => {
                    ui.label(RichText::new(e.label.as_str()).small());
                }
            }
            if let Some(quote) = &e.quote {
                ui.label(RichText::new(format!("“{quote}”")).color(P.faint).italics().small());
            }
        });
    }
    if !item.agent().is_empty() {
        ui.label(RichText::new(format!("by {}", item.agent())).font(font(11.5, medium())).color(P.faint));
    }
}

/// "rename it" → "Rename it".
fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

impl ProposalsFromTools {
    #[cfg(debug_assertions)]
    pub fn is_busy(&self) -> bool {
        self.loaded.is_running() || self.sent.is_running()
    }

    /// Asks the server again the next time the page is shown.
    pub fn opened(&mut self) {
        self.asked = false;
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell) {
        if !self.asked {
            self.asked = true;
            self.loaded.start_with(shell, |api| async move { proposals::fetch_open(&api).await });
        }
        if let Some(loaded) = self.loaded.poll() {
            match loaded {
                Ok(items) => {
                    self.load_error = None;
                    self.items = items;
                    self.marked.retain(|id| self.items.iter().any(|p| p.id == *id));
                }
                Err(err) => self.load_error = Some(err),
            }
        }
        if let Some((verb, answer)) = self.sent.poll() {
            self.answered(shell, verb, answer);
        }
        if let Some(err) = self.load_error.as_deref() {
            let mut retry = false;
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("Couldn't load the proposals from tools: {err}")).color(P.danger).small());
                retry = ui.small_button("Try again").clicked();
            });
            if retry {
                self.load_error = None;
                self.asked = false;
            }
        }
        if self.items.is_empty() {
            if self.loaded.is_running() {
                ui.label(RichText::new("Loading proposals from tools…").color(P.faint).small());
            }
            return;
        }
        let words = proposals::words(&self.filter);
        let shown: Vec<usize> = (0..self.items.len()).filter(|&i| self.kind.is_none_or(|k| self.items[i].kind == k) && self.items[i].matches(&words)).collect();
        let busy = self.sent.is_running();
        let title = format!("Proposals from tools ({})", thousands(self.items.len()));
        let _header = egui::CollapsingHeader::new(RichText::new(&title).font(font(14.0, semibold()))).id_salt("review-proposals-from-tools").show(ui, |ui| {
            ui.label(RichText::new("Changes a tool suggests for artists, albums, accounts and lost songs: adopt to make the change, or reject with why.").color(P.faint).small());
            ui.horizontal_wrapped(|ui| {
                let count_of = |kind: Option<Kind>| self.items.iter().filter(|p| kind.is_none_or(|k| p.kind == k)).count();
                for kind in std::iter::once(None).chain(Kind::ALL.map(Some)) {
                    let count = count_of(kind);
                    if count == 0 && kind.is_some() && self.kind != kind {
                        continue;
                    }
                    let text = format!("{} {}", kind.map_or("All", Kind::plural), thousands(count));
                    if widgets::chip(ui, &text, self.kind == kind) {
                        self.kind = kind;
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                let filter_id = egui::Id::unique("review-proposals-filter");
                let _ = crate::ui::field::keys(ui.ctx(), filter_id, &self.filter, crate::ui::field::Rules::default());
                ui.add(crate::ui::field::keeps_esc(egui::TextEdit::singleline(&mut self.filter).id(filter_id).hint_text("Filter by artist, title, account or tool").desired_width(240.0)));
                let shown_ids: Vec<Uuid> = shown.iter().map(|&i| self.items[i].id).collect();
                let all_marked = !shown_ids.is_empty() && shown_ids.iter().all(|id| self.marked.contains(id));
                let label = if words.is_empty() && self.kind.is_none() { format!("Mark all {}", shown_ids.len()) } else { format!("Mark the {} shown", shown_ids.len()) };
                if ui.add_enabled(!shown_ids.is_empty() && !all_marked, egui::Button::new(label)).clicked() {
                    self.marked.extend(shown_ids);
                }
                if ui.add_enabled(!self.marked.is_empty(), egui::Button::new("Unmark all")).clicked() {
                    self.marked.clear();
                }
            });
            ui.horizontal_wrapped(|ui| {
                let visible_marked: Vec<Uuid> = shown.iter().map(|&i| self.items[i].id).filter(|id| self.marked.contains(id)).collect();
                let n = visible_marked.len();
                let count = thousands(n);
                if ui.add_enabled(!busy && n > 0, egui::Button::new(format!("Adopt {count} marked"))).on_hover_text("Each makes its change, as it would adopted alone").clicked() {
                    self.adopt(shell, visible_marked.clone());
                }
                let reason_id = egui::Id::unique("review-proposals-marked-reason");
                let _ = crate::ui::field::keys(ui.ctx(), reason_id, &self.marked_reason, crate::ui::field::Rules::default());
                ui.add(crate::ui::field::keeps_esc(egui::TextEdit::singleline(&mut self.marked_reason).id(reason_id).hint_text("why they're wrong (the tools read this)").desired_width(260.0)));
                let has_reason = !self.marked_reason.trim().is_empty();
                let wait = if !has_reason { "Give a reason first" } else if n == 0 { "Mark proposals first" } else { "Wait for the current action to finish" };
                if ui.add_enabled(!busy && n > 0 && has_reason, egui::Button::new(format!("Reject {count} marked"))).on_disabled_hover_text(wait).clicked() {
                    let reason = self.marked_reason.clone();
                    self.reject(shell, visible_marked, reason);
                }
                if busy {
                    ui.label(RichText::new("Working…").color(P.muted).small());
                }
            });
            if let Some(notice) = &self.notice {
                ui.label(RichText::new(notice.as_str()).color(P.muted).small());
            }
            if let Some(err) = &self.error {
                ui.label(RichText::new(err.as_str()).color(P.danger).small());
            }
            // Scrolls within a part of the page, so a long list leaves the rest reachable.
            egui::ScrollArea::vertical().id_salt("review-proposals-from-tools-list").max_height(super::review_lost::folded_list_height(ui)).auto_shrink([false, true]).show(ui, |ui| {
                for &i in &shown {
                    ui.separator();
                    let item = self.items[i].clone();
                    self.row(ui, shell, &item, busy);
                }
                if shown.is_empty() {
                    ui.label(RichText::new("None match.").color(P.muted).small());
                }
            });
        });
        #[cfg(debug_assertions)]
        crate::ui::shots::register_collapsing_id(ui, _header.header_response.id, "review-proposals-from-tools", &title);
        ui.add_space(4.0);
    }

    fn adopt(&mut self, shell: &Shell, ids: Vec<Uuid>) {
        self.notice = None;
        self.error = None;
        self.sent.send_with(shell, |api| async move {
            ("Adopted", proposals::adopt(&api, &ids).await)
        });
    }

    fn reject(&mut self, shell: &Shell, ids: Vec<Uuid>, reason: String) {
        self.notice = None;
        self.error = None;
        self.sent.send_with(shell, |api| async move {
            ("Rejected", proposals::reject(&api, &ids, &reason).await)
        });
    }

    /// What came back: the settled ones leave the list and the marks; those refused or stale
    /// stay, marked if they were, to look at.
    fn answered(&mut self, shell: &mut Shell, verb: &'static str, answer: Answer) {
        let gone = answer.gone();
        self.items.retain(|p| !gone.contains(&p.id));
        self.marked.retain(|id| !gone.contains(id));
        self.reasons.retain(|id, _| !gone.contains(id));
        if !gone.is_empty() && self.marked.is_empty() {
            self.marked_reason.clear();
        }
        self.notice = Some(answer.notice(verb));
        self.error = answer.failed;
        if !answer.done.is_empty() {
            shell.act(Action::RefreshLibrary);
        }
    }

    fn row(&mut self, ui: &mut egui::Ui, shell: &mut Shell, item: &Listed, busy: bool) {
        let id = item.id;
        ui.horizontal_wrapped(|ui| {
            let mut marked = self.marked.contains(&id);
            if ui.checkbox(&mut marked, "").changed() {
                if marked {
                    self.marked.insert(id);
                } else {
                    self.marked.remove(&id);
                }
            }
            if !item.subject().is_empty() {
                let page = match item.kind {
                    Kind::Album => item.album_id.map(Page::Album),
                    Kind::LostSong => item.extra_id.map(Page::Extra),
                    _ => item.artist_id.map(Page::Artist),
                };
                let name = ui.add(egui::Label::new(RichText::new(item.subject()).font(font(13.5, semibold())).color(P.accent)).sense(Sense::click()));
                if let Some(page) = page
                    && name.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Its page").clicked()
                {
                    shell.act(Action::Go(page));
                }
            }
            match item.kind {
                Kind::Album | Kind::LostSong if !item.artists.is_empty() => {
                    ui.label(RichText::new(item.artists.join(", ")).color(P.muted));
                }
                Kind::Account => {
                    let account = item.account_label();
                    match &account.url {
                        Some(url) => {
                            ui.hyperlink_to(account.text.as_str(), url).on_hover_text(url);
                        }
                        None => {
                            ui.label(account.text.as_str());
                        }
                    }
                }
                _ => {}
            }
            // An artist's or an account's change reads on after its name; an album's or lost song's, below.
            if !matches!(item.kind, Kind::Album | Kind::LostSong) {
                ui.label(RichText::new(item.describe().join("; ")).color(P.text));
            }
        });
        if matches!(item.kind, Kind::Album | Kind::LostSong) {
            for line in item.lines() {
                let text = capitalized(&line.text);
                match &line.url {
                    Some(url) => {
                        ui.hyperlink_to(text, url).on_hover_text(url);
                    }
                    None => {
                        ui.label(RichText::new(text).color(P.text));
                    }
                }
            }
        }
        why(ui, item);
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Adopt")).clicked() {
                self.adopt(shell, vec![id]);
            }
            let reason = self.reasons.entry(id).or_default();
            let reason_id = egui::Id::unique(("review-proposals-reason", id));
            let _ = crate::ui::field::keys(ui.ctx(), reason_id, reason, crate::ui::field::Rules::default());
            ui.add(crate::ui::field::keeps_esc(egui::TextEdit::singleline(reason).id(reason_id).hint_text("why it's wrong (the tool reads this)").desired_width(260.0)));
            let has_reason = !reason.trim().is_empty();
            let wait = if !has_reason { "Give a reason first" } else { "Wait for the current action to finish" };
            if ui.add_enabled(!busy && has_reason, egui::Button::new("Reject")).on_disabled_hover_text(wait).clicked() {
                let reason = reason.clone();
                self.reject(shell, vec![id], reason);
            }
        });
    }
}
