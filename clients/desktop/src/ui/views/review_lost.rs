//! Lost songs on the Review page: a track that may be a song listed as lost (a
//! `lost_song_found` flag: the two share a platform id), shown with the lost song, to say
//! it's that song (`POST /api/review/{id}/found`: the track gets the lost song's sources and
//! the lost song is taken off) or not; and the lost songs a tool proposed, to accept or take
//! off together (`POST /api/lost-songs/proposed`) or one at a time on their pages.

use eframe::egui::{self, RichText, Sense};
use uuid::Uuid;

use crate::catalog::Catalog;
use crate::review::Flag;
use crate::ui::task::Task;
use crate::ui::theme::{font, medium, semibold, PALETTE as P};
use crate::ui::{Action, Page, Shell};

#[derive(Default)]
pub struct LostFound {
    /// Answers sent (one slot per flag, so quick answers don't drop each other).
    sent: Vec<(Uuid, Task<(Uuid, Uuid, &'static str, Result<serde_json::Value, String>)>)>,
    /// The last one's error, per flag.
    error: Option<(Uuid, String)>,
}

impl LostFound {
    #[cfg(debug_assertions)]
    pub fn is_busy(&self) -> bool {
        self.sent.iter().any(|(_, t)| t.is_running())
    }

    /// Shows `flag` (a `lost_song_found` flag). Returns a line for the page's notice when it
    /// was answered.
    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Catalog, flag: &Flag) -> Option<String> {
        let mut notice = None;
        let mut finished = Vec::new();
        for (i, (_, task)) in self.sent.iter_mut().enumerate() {
            if let Some(done) = task.poll() {
                finished.push((i, done));
            }
        }
        for (i, (id, track, done, answer)) in finished.into_iter().rev() {
            self.sent.remove(i);
            match answer {
                Ok(_) => {
                    shell.flags.take_out(&[id]);
                    shell.track_details.refresh(track);
                    shell.act(Action::RefreshLibrary);
                    notice = Some(done.to_string());
                }
                Err(err) => self.error = Some((id, err)),
            }
        }
        let extra = flag.related.get("extra_id").and_then(|v| v.as_str()).and_then(|v| v.parse::<Uuid>().ok());
        let platform = flag.related.get("platform").and_then(|v| v.as_str()).unwrap_or("?");
        let external = flag.related.get("external_id").and_then(|v| v.as_str()).unwrap_or("?");
        let known = extra.and_then(|id| catalog.extras.iter().find(|e| e.id == id));
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("May be the lost song").color(P.text));
            match (extra, known) {
                (Some(id), Some(e)) => {
                    let name = ui.add(egui::Label::new(RichText::new(format!("“{}”", e.name)).font(font(13.5, semibold())).color(P.accent)).sense(Sense::click()));
                    if name.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Its page").clicked() {
                        shell.act(Action::Go(Page::Extra(id)));
                    }
                }
                _ => {
                    ui.label(RichText::new("(one you can't see, or taken off since)").color(P.muted));
                }
            }
            ui.label(RichText::new(format!("(both have {platform} {external})")).font(font(12.5, medium())).color(P.muted));
        });
        if let Some(lost) = known.and_then(|e| e.lost.as_ref()) {
            let mut facts = vec![lost.status.clone()];
            facts.extend([lost.artists_shown.clone()].into_iter().filter(|a| !a.is_empty()));
            facts.extend(lost.release_date.clone());
            ui.label(RichText::new(facts.join("  ·  ")).color(P.faint).small());
        }
        let busy = self.sent.iter().any(|(id, task)| *id == flag.id && task.is_running());
        ui.horizontal(|ui| {
            let (id, track) = (flag.id, flag.track_id);
            if ui.add_enabled(!busy && known.is_some(), egui::Button::new("It's this song")).on_hover_text("The track gets the lost song's sources, and the lost song is taken off (kept)").clicked() {
                self.error = None;
                let mut task = Task::default();
                task.send_with(shell, |api| async move {
                    let answer = api.send_json::<serde_json::Value>(reqwest::Method::POST, &format!("/api/review/{id}/found"), Some(serde_json::json!({}))).await.map_err(|e| e.message);
                    (id, track, "Found: the lost song is taken off.", answer)
                });
                self.sent.push((id, task));
            }
            if ui.add_enabled(!busy, egui::Button::new("Not this song")).clicked() {
                self.error = None;
                let mut task = Task::default();
                task.send_with(shell, |api| async move {
                    let body = serde_json::json!({ "resolution": "not this song" });
                    let answer = api.send_json::<serde_json::Value>(reqwest::Method::POST, &format!("/api/review/{id}/resolve"), Some(body)).await.map_err(|e| e.message);
                    (id, track, "Not that song: settled.", answer)
                });
                self.sent.push((id, task));
            }
        });
        if let Some((id, err)) = &self.error
            && *id == flag.id
        {
            ui.label(RichText::new(err.as_str()).color(P.danger).small());
        }
        notice
    }
}

/// How many lost songs one answer to the server names (its limit).
const ANSWER_BATCH: usize = 1_000;

/// The lost songs a tool proposed (not taken off), folded under a heading: each opens its
/// page, and those marked are accepted or taken off together
/// (`POST /api/lost-songs/proposed`).
#[derive(Default)]
pub struct ProposedLost {
    /// Narrows the list by title or credited artists; marking all marks only those shown.
    filter: String,
    marked: std::collections::HashSet<Uuid>,
    /// Answered here: left out until the library catches up.
    answered: std::collections::HashSet<Uuid>,
    /// An answer sent: (accepted or not, the songs sent, those done, why it stopped short).
    sent: Task<(bool, Vec<Uuid>, Vec<Uuid>, Option<String>)>,
    notice: Option<String>,
    error: Option<String>,
}

impl ProposedLost {
    #[cfg(debug_assertions)]
    pub fn is_busy(&self) -> bool {
        self.sent.is_running()
    }

    /// Nothing when there are none.
    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Catalog) {
        if let Some((accept, ids, done, failed)) = self.sent.poll() {
            if !done.is_empty() {
                self.marked.retain(|id| !done.contains(id));
                let verb = if accept { "Accepted" } else { "Taken off (kept):" };
                let mut notice = format!("{verb} {}.", crate::ui::thousands(done.len()));
                let skipped = ids.len() - done.len();
                if failed.is_none() && skipped > 0 {
                    notice.push_str(&format!(" {} weren't proposed anymore and were left as they are.", crate::ui::thousands(skipped)));
                }
                self.answered.extend(done);
                self.notice = Some(notice);
                shell.act(Action::RefreshLibrary);
            }
            self.error = failed;
        }
        let mut songs: Vec<&crate::catalog::model::Extra> = catalog
            .extras
            .iter()
            .filter(|e| !e.hidden && !self.answered.contains(&e.id) && e.lost.as_ref().is_some_and(|l| l.status == "proposed"))
            .collect();
        // The library caught up: what was answered here is gone from it anyway.
        self.answered.retain(|id| catalog.extras.iter().any(|e| e.id == *id && !e.hidden && e.lost.as_ref().is_some_and(|l| l.status == "proposed")));
        if songs.is_empty() && !self.sent.is_running() {
            return;
        }
        songs.sort_by_key(|e| e.name.to_lowercase());
        let line_of = |e: &crate::catalog::model::Extra| {
            let lost = e.lost.as_ref();
            let mut line = vec![e.name.clone()];
            line.extend(lost.map(|l| l.artists_shown.clone()).filter(|a| !a.is_empty()));
            line.extend(lost.and_then(|l| l.release_date.clone()));
            line.join("  ·  ")
        };
        let words: Vec<String> = self.filter.to_lowercase().split_whitespace().map(str::to_string).collect();
        let shown: Vec<(&crate::catalog::model::Extra, String)> =
            songs.iter().map(|e| (*e, line_of(e))).filter(|(_, line)| words.iter().all(|w| line.to_lowercase().contains(w.as_str()))).collect();
        self.marked.retain(|id| songs.iter().any(|e| e.id == *id));
        let can = shell.account.can("edit_metadata");
        let busy = self.sent.is_running();
        let header_title = format!("Proposed lost songs ({})", songs.len());
        let _header = egui::CollapsingHeader::new(RichText::new(&header_title).font(font(14.0, semibold()))).id_salt("review-proposed-lost").show(ui, |ui| {
            ui.label(RichText::new("Songs a tool found that aren't here: mark them to accept or take off together, or open one to look closer.").color(P.faint).small());
            ui.horizontal_wrapped(|ui| {
                let filter_id = egui::Id::unique("review-proposed-lost-filter");
                let _ = crate::ui::field::keys(ui.ctx(), filter_id, &self.filter, crate::ui::field::Rules::default());
                ui.add(crate::ui::field::keeps_esc(egui::TextEdit::singleline(&mut self.filter).id(filter_id).hint_text("Filter by title or artist").desired_width(220.0)));
                let shown_ids: Vec<Uuid> = shown.iter().map(|(e, _)| e.id).collect();
                let all_marked = !shown_ids.is_empty() && shown_ids.iter().all(|id| self.marked.contains(id));
                let label = if words.is_empty() { format!("Mark all {}", shown_ids.len()) } else { format!("Mark the {} shown", shown_ids.len()) };
                if ui.add_enabled(!shown_ids.is_empty() && !all_marked, egui::Button::new(label)).clicked() {
                    self.marked.extend(shown_ids);
                }
                if ui.add_enabled(!self.marked.is_empty(), egui::Button::new("Unmark all")).clicked() {
                    self.marked.clear();
                }
                if can {
                    let visible_marked: Vec<Uuid> = shown.iter().map(|(e, _)| e.id).filter(|id| self.marked.contains(id)).collect();
                    let n = visible_marked.len();
                    let count = crate::ui::thousands(n);
                    let accept = ui.add_enabled(!busy && n > 0, egui::Button::new(format!("Accept {count} marked"))).on_hover_text("They become lost songs");
                    let take_off = ui.add_enabled(!busy && n > 0, egui::Button::new(format!("Take off {count} marked"))).on_hover_text("Not lost songs (kept, and can be brought back on their pages)");
                    let answer = if accept.clicked() { Some(true) } else if take_off.clicked() { Some(false) } else { None };
                    if let Some(accept) = answer {
                        self.send(shell, accept, visible_marked);
                    }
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
            egui::ScrollArea::vertical().id_salt("review-proposed-lost-list").max_height(folded_list_height(ui)).auto_shrink([false, true]).show(ui, |ui| {
                for (e, line) in &shown {
                    ui.horizontal(|ui| {
                        let mut marked = self.marked.contains(&e.id);
                        if ui.checkbox(&mut marked, "").changed() {
                            if marked {
                                self.marked.insert(e.id);
                            } else {
                                self.marked.remove(&e.id);
                            }
                        }
                        let row = ui.add(egui::Label::new(RichText::new(line.as_str()).color(P.text)).sense(Sense::click()));
                        if row.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Its page").clicked() {
                            shell.act(Action::Go(Page::Extra(e.id)));
                        }
                    });
                }
                if shown.is_empty() && !songs.is_empty() {
                    ui.label(RichText::new("None match the filter.").color(P.muted).small());
                }
            });
        });
        #[cfg(debug_assertions)]
        crate::ui::shots::register_collapsing_id(ui, _header.header_response.id, "review-proposed-lost", &header_title);
        ui.add_space(4.0);
    }

    /// Accepts or takes off `ids`, a batch at a time; answers which were done.
    fn send(&mut self, shell: &Shell, accept: bool, ids: Vec<Uuid>) {
        self.notice = None;
        self.error = None;
        let reason = if accept { "accepted the proposal" } else { "rejected the proposal" };
        self.sent.send_with(shell, |api| async move {
            let mut done = Vec::new();
            for batch in ids.chunks(ANSWER_BATCH) {
                let body = serde_json::json!({ "ids": batch, "accept": accept, "reason": reason });
                match api.send_json::<serde_json::Value>(reqwest::Method::POST, "/api/lost-songs/proposed", Some(body)).await {
                    Ok(answer) => done.extend(answer.get("done").and_then(|d| d.as_array()).into_iter().flatten().filter_map(|v| v.as_str()?.parse::<Uuid>().ok())),
                    // The batches before stay done; the rest stay marked.
                    Err(e) => return (accept, ids, done, Some(e.message)),
                }
            }
            (accept, ids, done, None)
        });
    }
}

/// How tall a list folded out above the Review page's flags may grow before it scrolls:
/// a third of the room left, so the flags below stay on screen.
pub fn folded_list_height(ui: &egui::Ui) -> f32 {
    (ui.available_height() / 3.0).max(120.0)
}
