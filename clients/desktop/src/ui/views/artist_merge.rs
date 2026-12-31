//! Merging two artists that are the same (from the artist page in edit mode): the left
//! one is merged into the right one (`s` swaps). What happens is said first: its credits
//! (tracks and releases, each rewritten as a revision) move over, and so do its other
//! names ("credited as" keeps working: an alias both have is joined, one spelled like the
//! kept artist's name becomes that name). Two choices, both on by default: keep the old
//! name as an alias (its tracks keep showing it), and flag the tracks whose credits
//! change for review. Ctrl+Enter merges (`POST /api/artists/{left}/merge`).


use eframe::egui::{self, Key, Modifiers, RichText};
use uuid::Uuid;

use crate::catalog::Catalog;
use crate::ui::task::Task;
use crate::ui::theme::{bold, font, semibold, PALETTE as P};
use crate::ui::{count, widgets, Shell};

pub enum Outcome {
    /// Merged: `kept` stays.
    Merged { kept: Uuid, gone: Uuid },
    Closed,
}

pub struct ArtistMergeView {
    /// Merged away.
    pub from: Uuid,
    /// Stays.
    pub into: Uuid,
    keep_name: bool,
    flag: bool,
    reason: String,
    merging: bool,
    error: Option<String>,
    answer: Task<Result<(), String>>,
}

impl ArtistMergeView {
    pub fn new(from: Uuid, into: Uuid) -> ArtistMergeView {
        ArtistMergeView { from, into, keep_name: true, flag: true, reason: String::new(), merging: false, error: None, answer: Task::default() }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Catalog) -> Option<Outcome> {
        if let Some(result) = self.answer.poll() {
            self.merging = false;
            match result {
                Ok(()) => return Some(Outcome::Merged { kept: self.into, gone: self.from }),
                Err(err) => self.error = Some(err),
            }
        }
        let (Some(from), Some(into)) = (catalog.artist(self.from), catalog.artist(self.into)) else {
            ui.label(RichText::new("One of the two artists isn't in the library (anymore).").color(P.muted));
            return ui.button("Close").clicked().then_some(Outcome::Closed);
        };

        if !shell.palette_open {
            let ctx = ui.ctx().clone();
            if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter)) {
                self.merge(shell);
            }
            if !ctx.egui_wants_keyboard_input() {
                let key = |k: Key| ctx.input(|i| i.key_pressed(k) && i.modifiers.is_none());
                if key(Key::S) {
                    std::mem::swap(&mut self.from, &mut self.into);
                    ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Text(_))));
                } else if key(Key::Escape) {
                    return Some(Outcome::Closed);
                }
            }
        }

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Merge artists").font(font(20.0, bold())));
            ui.label(RichText::new("left is kept; right is merged into it").color(P.muted));
            if ui.small_button("Swap  (s)").clicked() {
                std::mem::swap(&mut self.from, &mut self.into);
            }
        });
        ui.add_space(8.0);
        let gap = 12.0;
        // Account for 2 frames (each 20px horizontal margin + 2px stroke) and gap.
        let card_inner = ((ui.available_width() - gap - 44.0) / 2.0).max(150.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (artist, label, color, stroke) in [
                (into, "Left · kept", P.accent, P.accent),
                (from, "Right · merged away", P.danger, P.line),
            ] {
                egui::Frame::NONE
                    .fill(P.surface)
                    .stroke(egui::Stroke::new(1.0, stroke))
                    .corner_radius(10)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        crate::ui::theme::on_surface(ui);
                        ui.vertical(|ui| {
                            ui.set_width(card_inner);
                            ui.set_max_width(card_inner);
                            ui.label(RichText::new(label).font(font(12.0, semibold())).color(color));
                            let name = artist.label();
                            ui.add(egui::Label::new(RichText::new(name).font(font(16.0, semibold()))).wrap());
                            if !artist.aliases.is_empty() {
                                ui.add(egui::Label::new(RichText::new(format!("also {}", artist.aliases.join(", "))).color(P.muted)).wrap());
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "{} · {}",
                                        count(artist.track_count as usize, "track"),
                                        count(artist.album_count as usize, "release")
                                    ))
                                    .color(P.faint),
                                )
                                .wrap(),
                            );
                        });
                    });
            }
        });

        // ---- What happens ----
        ui.add_space(8.0);
        ui.label(
            RichText::new(format!(
                "“{}”'s credits (on {} and {}, each rewritten as a revision) and sources move to “{}”; “{}” then only leads to it.",
                from.name,
                count(from.track_count as usize, "track"),
                count(from.album_count as usize, "release"),
                into.name,
                from.name
            ))
            .color(P.text),
        );
        if !from.aliases.is_empty() {
            ui.label(
                RichText::new(format!(
                    "Its other names ({}) become “{}”'s, and credits under them stay under them. A name both have is joined into one; one spelled like “{}” becomes simply its name.",
                    from.aliases.join(", "),
                    into.name,
                    into.name
                ))
                .color(P.text),
            );
        }
        ui.add_space(4.0);
        ui.checkbox(&mut self.keep_name, format!("Keep “{}” as a name of “{}”", from.name, into.name));
        let keep = if self.keep_name {
            format!("Its tracks keep showing “{}”.", from.name)
        } else {
            format!("Its tracks show “{}” instead.", into.name)
        };
        ui.label(RichText::new(keep).color(P.muted).small());
        ui.checkbox(&mut self.flag, "Flag the tracks whose credits change, for review");
        ui.label(
            RichText::new(format!(
                "For checking afterwards: say “{}” was really “{} feat. someone”, that someone may need crediting again.",
                from.name, into.name
            ))
            .color(P.muted)
            .small(),
        );

        ui.add_space(8.0);
        let reason_w = ui.available_width().min(420.0);
        ui.add(egui::TextEdit::singleline(&mut self.reason).hint_text("Why (optional)").desired_width(reason_w));
        let mut outcome = None;
        ui.horizontal_wrapped(|ui| {
            if widgets::primary_button(ui, "Merge  (Ctrl+Enter)", !self.merging).clicked() {
                self.merge(shell);
            }
            if ui.button("Close  (Esc)").clicked() {
                outcome = Some(Outcome::Closed);
            }
            if self.merging {
                ui.label(RichText::new("Merging…").color(P.muted));
            }
        });
        if let Some(err) = &self.error {
            ui.label(RichText::new(err).color(P.danger));
        }
        ui.label(RichText::new("s swap sides · Ctrl+Enter merge · Esc close").color(P.faint).small());
        outcome
    }

    fn body(&self) -> serde_json::Value {
        serde_json::json!({
            "into": self.into,
            "keep_name_as_alias": self.keep_name,
            "flag_for_review": self.flag,
            "reason": self.reason.trim(),
        })
    }

    fn merge(&mut self, shell: &Shell) {
        if self.merging {
            return;
        }
        self.merging = true;
        self.error = None;
        let (from, body) = (self.from, self.body());
        self.answer.send_with(shell, |api| async move {
            api.send_json::<serde_json::Value>(reqwest::Method::POST, &format!("/api/artists/{from}/merge"), Some(body))
                .await
                .map(|_| ())
                .map_err(|err| err.message)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_choices_are_on_to_start_and_sent() {
        let mut view = ArtistMergeView::new(Uuid::from_u128(1), Uuid::from_u128(2));
        assert_eq!(view.body()["keep_name_as_alias"], true);
        assert_eq!(view.body()["flag_for_review"], true);
        view.flag = false;
        std::mem::swap(&mut view.from, &mut view.into);
        assert_eq!(view.body()["into"], Uuid::from_u128(1).to_string());
        assert_eq!(view.body()["flag_for_review"], false);
    }
}
