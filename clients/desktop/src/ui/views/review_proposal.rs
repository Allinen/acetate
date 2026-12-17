//! A proposal on the Review page: changes a tool suggests for the track (a script, a
//! language model), with what it found them in. Shown under the track's flags: each field
//! it would change, as it is and as proposed; a whole new version; the track's status;
//! sources it would add; the evidence. Adopt makes the edit (`POST /api/review/{id}/adopt`), as you; if the
//! version changed since it was proposed, the server refuses it and the form below is
//! where to merge it by hand. Reject settles it with a reason, which the tool reads back
//! so it doesn't propose the same again.

use eframe::egui::{self, RichText};
use uuid::Uuid;

use crate::api::ApiError;
use crate::details::TrackDetail;
use crate::review::Flag;
use crate::ui::task::Task;
use crate::ui::theme::{font, medium, semibold, PALETTE as P};
use crate::ui::{Action, Shell};

#[derive(Default)]
pub struct Proposals {
    /// The proposal whose reason for rejecting it is being typed, and the reason.
    rejecting: Option<(Uuid, String)>,
    /// An adopt sent: (the flag, the track, the server's answer).
    adopting: Task<(Uuid, Uuid, Result<serde_json::Value, ApiError>)>,
    /// The last adopt's outcome, per flag (an error stays shown under it).
    outcome: Option<(Uuid, String)>,
}

impl Proposals {
    /// Shows `flag` (a proposal of `detail`'s track, if loaded). Returns a line for the page's
    /// notice when one was adopted or rejected.
    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, flag: &Flag, detail: Option<&TrackDetail>) -> Option<String> {
        let mut notice = None;
        if let Some((id, track, answer)) = self.adopting.poll() {
            match answer {
                Ok(_) => {
                    shell.flags.take_out(&[id]);
                    shell.track_details.refresh(track);
                    shell.act(Action::RefreshLibrary);
                    notice = Some("Adopted.".to_string());
                }
                Err(err) if err.status == Some(409) => {
                    self.outcome = Some((id, "The track changed since this was proposed: change it by hand in the form below, then reject this.".into()));
                }
                Err(err) => self.outcome = Some((id, format!("Not adopted: {}", err.message))),
            }
        }

        let related = &flag.related;
        let agent = related.get("agent").and_then(|a| a.as_str()).unwrap_or("?");
        ui.label(RichText::new(format!("Proposed by {agent}")).font(font(13.0, semibold())).color(P.text));

        // Each field, as the version has it now and as proposed.
        let variant = related.get("variant_id").and_then(|v| v.as_str()).and_then(|v| v.parse::<Uuid>().ok());
        let base = related.get("base_revision_id").and_then(|v| v.as_str()).and_then(|v| v.parse::<Uuid>().ok());
        let current = detail.and_then(|d| d.variants.iter().find(|v| Some(v.id) == variant));
        if let Some(patch) = related.get("patch").and_then(|p| p.as_object()) {
            if current.is_some_and(|v| Some(v.revision_id) != base) {
                ui.label(RichText::new("This version changed since it was proposed.").color(P.danger).small());
            }
            egui::Grid::new(("proposal-fields", flag.id)).num_columns(3).spacing([12.0, 2.0]).show(ui, |ui| {
                for (field, proposed) in patch {
                    ui.label(RichText::new(field_name(field)).color(P.muted));
                    let now = current.and_then(|v| v.data.get(field)).cloned().unwrap_or(serde_json::Value::Null);
                    ui.label(RichText::new(shown(shell, &now)).color(P.faint).strikethrough());
                    ui.label(RichText::new(shown(shell, proposed)).color(P.text));
                    ui.end_row();
                }
            });
        }
        if let Some(status) = related.get("status").and_then(|s| s.as_str()) {
            // The track's now, if it's loaded; else what it was when proposed.
            let now = detail.map(|d| d.status.as_str()).or_else(|| related.get("status_was").and_then(|s| s.as_str())).unwrap_or("?");
            egui::Grid::new(("proposal-status", flag.id)).num_columns(3).spacing([12.0, 2.0]).show(ui, |ui| {
                ui.label(RichText::new("Status").color(P.muted));
                ui.label(RichText::new(now).color(P.faint).strikethrough());
                ui.label(RichText::new(status).color(P.text));
                ui.end_row();
            });
        }
        if let Some(version) = related.get("new_variant") {
            let label = version.get("label").and_then(|l| l.as_str()).unwrap_or("?");
            ui.label(RichText::new(format!("A new version, “{label}”:")).color(P.muted));
            if let Some(data) = version.get("data").and_then(|d| d.as_object()) {
                egui::Grid::new(("proposal-version", flag.id)).num_columns(2).spacing([12.0, 2.0]).show(ui, |ui| {
                    for (field, value) in data {
                        ui.label(RichText::new(field_name(field)).color(P.muted));
                        ui.label(RichText::new(shown(shell, value)).color(P.text));
                        ui.end_row();
                    }
                });
            }
        }
        for source in related.get("sources").and_then(|s| s.as_array()).into_iter().flatten() {
            let platform = source.get("platform").and_then(|p| p.as_str()).unwrap_or("?");
            let data = source.get("data").map(|d| d.to_string()).unwrap_or_default();
            let secondary = match source.get("secondary_source").and_then(|s| s.as_bool()) {
                Some(true) => " (secondary: a copy someone else posted)",
                Some(false) => " (the maker's own)",
                None => "",
            };
            ui.label(RichText::new(format!("Source: {platform} {data}{secondary}")).color(P.muted).small());
        }
        let remove_info = related.get("remove_sources_info").and_then(|s| s.as_array());
        for source_id in related.get("remove_sources").and_then(|s| s.as_array()).into_iter().flatten().filter_map(|v| v.as_str()) {
            let label = if let Some(info) = remove_info.and_then(|arr| arr.iter().find(|i| i.get("id").and_then(|v| v.as_str()) == Some(source_id))) {
                let platform = info.get("platform").and_then(|p| p.as_str()).unwrap_or("?");
                match info.get("external_id").and_then(|e| e.as_str()) {
                    Some(ext) => format!("{platform} {ext}"),
                    None => format!("{platform} ({source_id})"),
                }
            } else if let Some(src) = detail.and_then(|d| d.sources.iter().find(|s| s.id.to_string() == source_id)) {
                match &src.external_id {
                    Some(ext) => format!("{} {ext}", src.platform),
                    None => format!("{} ({source_id})", src.platform),
                }
            } else {
                source_id.to_string()
            };
            ui.label(RichText::new(format!("Remove source: {label}")).color(P.danger).small());
        }
        for cover in related.get("covers").and_then(|c| c.as_array()).into_iter().flatten() {
            let main = if cover.get("main").and_then(|m| m.as_bool()) == Some(true) { " (main)" } else { "" };
            let desc = cover
                .get("description")
                .and_then(|d| d.as_str())
                .map(str::trim)
                .filter(|d| !d.is_empty());
            let note = desc.map(|d| format!(" — {d}")).unwrap_or_default();
            if let Some(sha) = cover.get("staged").and_then(|s| s.as_str()) {
                ui.horizontal(|ui| {
                    if let Some(key) = crate::catalog::model::CoverKey::from_hex(sha) {
                        let (rect, response) = ui.allocate_exact_size(egui::vec2(56.0, 56.0), egui::Sense::click());
                        let c = crate::catalog::model::Cover { id: Uuid::nil(), key };
                        shell.cover(ui, Some(c), Uuid::from_u128(key.0 as u128), rect, 4, 0.0);
                        if response.on_hover_cursor(egui::CursorIcon::ZoomIn).on_hover_text("The original").clicked() {
                            let ctx = ui.ctx().clone();
                            shell.open_original(&ctx, c);
                        }
                    }
                    ui.label(RichText::new(format!("Cover{main}{note}")).color(P.muted).small());
                });
            } else if let Some(copy_of) = cover.get("copy_of").and_then(|c| c.as_str()) {
                let found = copy_of.parse::<Uuid>().ok().and_then(|cid| {
                    let cat = shell.catalog.value.as_ref()?;
                    (0..cat.track_count() as u32)
                        .filter_map(|i| cat.track_at(i).cover())
                        .chain((0..cat.album_count() as u32).filter_map(|i| cat.album_at(i).cover()))
                        .find(|c| c.id == cid)
                });
                ui.horizontal(|ui| {
                    if let Some(c) = found {
                        let (rect, response) = ui.allocate_exact_size(egui::vec2(56.0, 56.0), egui::Sense::click());
                        shell.cover(ui, Some(c), c.id, rect, 4, 0.0);
                        if response.on_hover_cursor(egui::CursorIcon::ZoomIn).on_hover_text("The original").clicked() {
                            let ctx = ui.ctx().clone();
                            shell.open_original(&ctx, c);
                        }
                        ui.label(RichText::new(format!("Copy cover{main}{note}")).color(P.muted).small());
                    } else {
                        ui.label(RichText::new(format!("Copy cover {copy_of}{main}{note}")).color(P.muted).small());
                    }
                });
            }
        }
        for album in related.get("albums").and_then(|a| a.as_array()).into_iter().flatten() {
            let disc = album.get("disc_number").and_then(|d| d.as_i64());
            let track_no = album.get("track_number").and_then(|t| t.as_i64());
            let place = match (disc, track_no) {
                (Some(d), Some(t)) => format!(" (disc {d}, #{t})"),
                (None, Some(t)) => format!(" (#{t})"),
                (Some(d), None) => format!(" (disc {d})"),
                (None, None) => String::new(),
            };
            if let Some(id_str) = album.get("album_id").and_then(|a| a.as_str()) {
                let title = id_str
                    .parse::<Uuid>()
                    .ok()
                    .and_then(|aid| shell.catalog.value.as_ref().and_then(|c| c.album(aid)).map(|a| a.title().to_string()))
                    .unwrap_or_else(|| id_str.to_string());
                ui.label(RichText::new(format!("Album: “{title}”{place}")).color(P.muted).small());
            } else if let Some(new) = album.get("new_album") {
                let kind = new.get("kind").and_then(|k| k.as_str()).unwrap_or("album");
                let title = new.get("title").and_then(|t| t.as_str()).unwrap_or("?");
                let date = new.get("release_date").and_then(|d| d.as_str()).map(|d| format!(" ({d})")).unwrap_or_default();
                ui.label(RichText::new(format!("New {kind}: “{title}”{date}{place}")).color(P.muted).small());
                if let Some(credits) = new.get("credits")
                    && credits.as_array().is_some_and(|a| !a.is_empty())
                {
                    ui.label(RichText::new(format!("  Album credits: {}", shown(shell, credits))).color(P.faint).small());
                }
                for s in new.get("sources").and_then(|s| s.as_array()).into_iter().flatten() {
                    let platform = s.get("platform").and_then(|p| p.as_str()).unwrap_or("?");
                    let data = s.get("data").map(|d| d.to_string()).unwrap_or_default();
                    ui.label(RichText::new(format!("  Album source: {platform} {data}")).color(P.faint).small());
                }
            }
        }
        if related.get("single").and_then(|s| s.as_bool()) == Some(true) {
            ui.label(RichText::new("Make a single of its own").color(P.muted).small());
        }
        for rel in related.get("relations").and_then(|r| r.as_array()).into_iter().flatten() {
            let kind = rel.get("kind").and_then(|k| k.as_str()).unwrap_or("?");
            let target = rel.get("track_id").and_then(|t| t.as_str()).unwrap_or("?");
            let target_title = target
                .parse::<Uuid>()
                .ok()
                .and_then(|tid| shell.catalog.value.as_ref().and_then(|c| c.track(tid)).map(|t| t.title().to_string()))
                .unwrap_or_else(|| target.to_string());
            let text = shell
                .account
                .vocab
                .as_ref()
                .and_then(|v| v.relation_kinds.iter().find(|rk| rk.kind == kind))
                .map(|rk| rk.template.replace("%A", "This track").replace("%B", &format!("“{target_title}”")))
                .unwrap_or_else(|| format!("{kind} “{target_title}”"));
            ui.label(RichText::new(format!("Relation: {text}")).color(P.text).small());
        }
        let evidence = related.get("evidence").and_then(|e| e.as_array()).cloned().unwrap_or_default();
        if !evidence.is_empty() {
            ui.label(RichText::new("Found in").font(font(12.0, medium())).color(P.muted));
            for e in &evidence {
                let label = e.get("label").and_then(|l| l.as_str()).unwrap_or("?");
                ui.horizontal_wrapped(|ui| {
                    match e.get("url").and_then(|u| u.as_str()) {
                        Some(url) => {
                            ui.hyperlink_to(label, url).on_hover_text(url);
                        }
                        None => {
                            ui.label(label);
                        }
                    }
                    if let Some(quote) = e.get("quote").and_then(|q| q.as_str()) {
                        ui.label(RichText::new(format!("“{quote}”")).color(P.faint).italics());
                    }
                });
            }
        }

        // Adopt, or reject with a reason.
        let new_version = related.get("new_variant").is_some();
        let busy = self.adopting.is_running();
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Adopt")).clicked() {
                self.adopt(shell, flag, false);
            }
            if new_version && ui.add_enabled(!busy, egui::Button::new("Adopt and show it")).on_hover_text("The new version becomes the one shown").clicked() {
                self.adopt(shell, flag, true);
            }
            if self.rejecting.as_ref().is_none_or(|(id, _)| *id != flag.id) && ui.button("Reject…").clicked() {
                self.rejecting = Some((flag.id, String::new()));
            }
        });
        if let Some((id, reason)) = &mut self.rejecting
            && *id == flag.id
        {
            let mut done = false;
            ui.horizontal(|ui| {
                let field = ui.add(egui::TextEdit::singleline(reason).hint_text("why (the tool reads it)").desired_width(260.0));
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let has_reason = !reason.trim().is_empty();
                let reject_btn = ui
                    .add_enabled(has_reason, egui::Button::new("Reject"))
                    .on_disabled_hover_text("Give a reason first");
                if (reject_btn.clicked() || (enter && has_reason)) && has_reason {
                    let resolution = format!("rejected: {}", reason.trim());
                    shell.flags.resolve(&shell.api, shell.runtime.handle(), &[flag.id], &resolution);
                    shell.act(Action::RefreshLibrary);
                    notice = Some("Rejected.".to_string());
                    done = true;
                }
                if ui.button("Cancel").clicked() {
                    done = true;
                }
            });
            if done {
                self.rejecting = None;
            }
        }
        if let Some((id, text)) = &self.outcome
            && *id == flag.id
        {
            ui.label(RichText::new(text).color(P.danger).small());
        }
        notice
    }

    fn adopt(&mut self, shell: &Shell, flag: &Flag, make_shown: bool) {
        let (id, track) = (flag.id, flag.track_id);
        self.outcome = None;
        let path = format!("/api/review/{id}/adopt");
        self.adopting.send_with(shell, move |api| async move {
            let body = serde_json::json!({ "make_shown": make_shown });
            (id, track, api.send_json::<serde_json::Value>(reqwest::Method::POST, &path, Some(body)).await)
        });
    }
}

fn field_name(field: &str) -> &str {
    match field {
        "title" => "Title",
        "release_date" => "Release date",
        "genres" => "Genres",
        "comment" => "Comment",
        "credits" => "Credits",
        other => other,
    }
}

/// A metadata value for people: credits by the artists' names (a credit by name, which
/// adopting matches to an artist, says whether it would be a new one).
fn shown(shell: &Shell, value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "(none)".into(),
        serde_json::Value::String(s) if s.is_empty() => "(empty)".into(),
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .map(|item| {
                    let role = item.get("role").and_then(|r| r.as_str()).filter(|r| !r.is_empty() && *r != "primary");
                    let with_role = |name: String, note: Option<&str>| match (note, role) {
                        (None, None) => name,
                        (None, Some(role)) => format!("{name} ({role})"),
                        (Some(note), None) => format!("{name} ({note})"),
                        (Some(note), Some(role)) => format!("{name} ({note}, {role})"),
                    };
                    match (item.get("artist_id").and_then(|a| a.as_str()).and_then(|a| a.parse::<Uuid>().ok()), item.get("name").and_then(|n| n.as_str())) {
                        (Some(artist), _) => with_role(shell.catalog.value.as_ref().and_then(|c| c.artist_label(artist)).unwrap_or_else(|| artist.to_string()), None),
                        // A credit by name: adopting it matches the name to an artist, or makes one.
                        (None, Some(name)) => {
                            let lower = name.trim().to_lowercase();
                            let artists = shell.catalog.value.as_ref().map_or(0, |c| {
                                c.artists.iter().filter(|a| a.name.to_lowercase() == lower || a.aliases.iter().any(|x| x.to_lowercase() == lower)).count()
                            });
                            let note = match artists {
                                0 => Some("new artist"),
                                1 => None,
                                _ => Some("more than one artist: credit it by hand"),
                            };
                            with_role(name.to_string(), note)
                        }
                        (None, None) => shown(shell, item),
                    }
                })
                .collect();
            if parts.is_empty() { "(none)".into() } else { parts.join(", ") }
        }
        other => other.to_string(),
    }
}
