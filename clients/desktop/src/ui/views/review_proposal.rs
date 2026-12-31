//! A proposal on the Review page: changes a tool suggests for the track (a script, a
//! language model), with what it found them in. Shown under the track's flags: each field
//! it would change, as it is and as proposed; a whole new version; the track's status;
//! sources it would add; the evidence. Adopt makes the edit (`POST /api/review/{id}/adopt`), as you; if the
//! version changed since it was proposed, the server refuses it and the form below is
//! where to merge it by hand. Reject settles it with a reason, which the tool reads back
//! so it doesn't propose the same again.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use eframe::egui::{self, RichText};
use uuid::Uuid;

use crate::api::ApiError;
use crate::catalog::Catalog;
use crate::details::TrackDetail;
use crate::playback::PlayerView;
use crate::review::Flag;
use crate::ui::task::Task;
use crate::ui::theme::{font, medium, semibold, PALETTE as P};
use crate::ui::{playing_track, Action, Shell};

pub enum ProposalOutcome {
    Notice(String),
    /// Open the merge view with `(left, right)` (this track kept, alternate merged into it).
    Merge(Uuid, Uuid),
}

#[derive(Default)]
pub struct Proposals {
    /// The proposal whose reason for rejecting it is being typed, and the reason.
    rejecting: Option<(Uuid, String)>,
    /// Replacing a proposed relation with a different kind: (flag, target track, chosen kind).
    replacing_relation: Option<(Uuid, Uuid, String)>,
    /// An adopt sent: (the flag, the track, the server's answer).
    adopting: Task<(Uuid, Uuid, Result<serde_json::Value, ApiError>)>,
    /// A "reject & apply different relation" edit sent: (flag, track, target, server's answer).
    applying_relation: Task<(Uuid, Uuid, Uuid, Result<serde_json::Value, ApiError>)>,
    /// The last adopt's outcome, per flag (an error stays shown under it).
    outcome: Option<(Uuid, String)>,
    /// Alternate-version pair currently warmed ahead for seamless switching.
    warmed: Option<(Uuid, Uuid)>,
    /// Controller and runtime holding the warmed files, released when switching tracks or dropping.
    kept_by: Option<(Arc<crate::playback::Controller>, tokio::runtime::Handle)>,
    /// Cached lookup of `copy_of` cover UUIDs per catalog generation to avoid scanning every frame.
    copy_cover_cache: HashMap<(u64, Uuid), Option<crate::catalog::model::Cover>>,
}

impl Drop for Proposals {
    fn drop(&mut self) {
        self.release_warm();
    }
}

impl Proposals {
    /// Releases any files warmed ahead for seamless alternate-version comparison.
    pub fn release_warm(&mut self) {
        self.warmed = None;
        if let Some((controller, runtime)) = self.kept_by.take() {
            runtime.spawn(async move { controller.prepare(Vec::new()).await });
        }
    }

    /// Hands ownership of warmed files off (e.g. to `MergeView`) without clearing the cache.
    pub fn hand_off_warm(&mut self) {
        self.warmed = None;
        self.kept_by = None;
    }

    /// Shows `flag` (a proposal of `detail`'s track, if loaded). Returns a notice when one
    /// was adopted or rejected, or a merge request for an alternate-version proposal.
    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        shell: &mut Shell,
        catalog: &Catalog,
        player: &PlayerView,
        flag: &Flag,
        detail: Option<&TrackDetail>,
        merged_away: &HashSet<Uuid>,
        shortcut_target: Option<Uuid>,
        merge_shortcut_target: Option<Uuid>,
        can_warm: bool,
    ) -> Option<ProposalOutcome> {
        let mut proposal_outcome = None;
        if let Some((id, track, answer)) = self.adopting.poll() {
            match answer {
                Ok(_) => {
                    shell.flags.take_out(&[id]);
                    shell.track_details.refresh(track);
                    shell.act(Action::RefreshLibrary);
                    proposal_outcome = Some(ProposalOutcome::Notice("Adopted.".to_string()));
                }
                Err(err) if err.status == Some(409) => {
                    self.outcome = Some((id, "The track changed since this was proposed: change it by hand in the form below, then reject this.".into()));
                }
                Err(err) => self.outcome = Some((id, format!("Not adopted: {}", err.message))),
            }
        }
        if let Some((id, track, target, answer)) = self.applying_relation.poll() {
            match answer {
                Ok(val) => {
                    let err = val
                        .get("tracks")
                        .and_then(|t| t.as_array())
                        .and_then(|a| a.first())
                        .and_then(|t| t.get("error"))
                        .filter(|e| !e.is_null());
                    if let Some(err) = err {
                        let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("couldn't apply relation");
                        if err.get("code").and_then(|c| c.as_str()) == Some("stale") {
                            shell.track_details.refresh(track);
                        }
                        self.outcome = Some((id, format!("Not applied: {msg}")));
                    } else {
                        shell.flags.take_out(&[id]);
                        shell.track_details.refresh(track);
                        shell.track_details.refresh(target);
                        shell.act(Action::RefreshLibrary);
                        self.replacing_relation = None;
                        proposal_outcome = Some(ProposalOutcome::Notice("Added relation and rejected proposal.".to_string()));
                    }
                }
                Err(err) => self.outcome = Some((id, format!("Not applied: {}", err.message))),
            }
        }

        let related = &flag.related;
        let agent = related.get("agent").and_then(|a| a.as_str()).unwrap_or("?");
        ui.label(RichText::new(format!("Proposed by {agent}")).font(font(13.0, semibold())).color(P.text));
        if let Some(reason) = related.get("reason").and_then(|r| r.as_str()).filter(|r| !r.trim().is_empty()) {
            ui.label(RichText::new(reason).color(P.muted).small());
        }

        // Each field, as the version has it now and as proposed.
        let variant = related.get("variant_id").and_then(|v| v.as_str()).and_then(|v| v.parse::<Uuid>().ok());
        let base = related.get("base_revision_id").and_then(|v| v.as_str()).and_then(|v| v.parse::<Uuid>().ok());
        let current = detail.and_then(|d| d.variants.iter().find(|v| Some(v.id) == variant));
        let is_stale = related.get("patch").and_then(|p| p.as_object()).is_some()
            && current.is_some_and(|v| Some(v.revision_id) != base);
        if let Some(patch) = related.get("patch").and_then(|p| p.as_object()) {
            if is_stale {
                ui.label(RichText::new("This version changed since it was proposed.").color(P.danger).small());
            }
            for (field, proposed) in patch {
                let now_text = if detail.is_none() {
                    None
                } else {
                    let now = current.and_then(|v| v.data.get(field)).cloned().unwrap_or(serde_json::Value::Null);
                    Some(shown(shell, &now))
                };
                diff_row(ui, field_name(field), now_text.as_deref(), &shown(shell, proposed));
            }
        }
        if let Some(status) = related.get("status").and_then(|s| s.as_str()) {
            // The track's now, if it's loaded; else what it was when proposed.
            let now = detail.map(|d| d.status.as_str()).or_else(|| related.get("status_was").and_then(|s| s.as_str())).unwrap_or("?");
            diff_row(ui, "Status", Some(now), status);
        }
        if let Some(version) = related.get("new_variant") {
            let label = version.get("label").and_then(|l| l.as_str()).unwrap_or("?");
            ui.label(RichText::new(format!("A new version, “{label}”:")).color(P.muted));
            if let Some(data) = version.get("data").and_then(|d| d.as_object()) {
                for (field, value) in data {
                    kv_row(ui, field_name(field), &shown(shell, value));
                }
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
                    let key = (shell.generation, cid);
                    if let Some(cached) = self.copy_cover_cache.get(&key) {
                        return *cached;
                    }
                    if self.copy_cover_cache.len() > 256 {
                        self.copy_cover_cache.retain(|(g, _), _| *g == shell.generation);
                    }
                    let looked = shell.catalog.value.as_ref().and_then(|cat| {
                        (0..cat.track_count() as u32)
                            .filter_map(|i| cat.track_at(i).cover())
                            .chain((0..cat.album_count() as u32).filter_map(|i| cat.album_at(i).cover()))
                            .find(|c| c.id == cid)
                    });
                    self.copy_cover_cache.insert(key, looked);
                    looked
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
        let alt_targets = alternate_targets(flag, catalog, merged_away);
        if can_warm
            && self.warmed.is_none()
            && let Some(&other) = alt_targets.first()
            && let (Some(a), Some(b)) = (catalog.track_index(flag.track_id), catalog.track_index(other))
        {
            shell.act(Action::Warm { a, b, at: super::merge::middle(catalog, flag.track_id, other) });
            self.warmed = Some((flag.track_id, other));
            self.kept_by = Some((shell.controller.clone(), shell.runtime.handle().clone()));
        }
        let playing = playing_track(player);
        for rel in related.get("relations").and_then(|r| r.as_array()).into_iter().flatten() {
            let kind = rel.get("kind").and_then(|k| k.as_str()).unwrap_or("?");
            let target = rel.get("track_id").and_then(|t| t.as_str()).unwrap_or("?");
            let target_id = target.parse::<Uuid>().ok();
            let target_title = target_id
                .and_then(|tid| catalog.track(tid).map(|t| t.title().to_string()))
                .unwrap_or_else(|| target.to_string());
            let text = shell
                .account
                .vocab
                .as_ref()
                .and_then(|v| v.relation_kinds.iter().find(|rk| rk.kind == kind))
                .map(|rk| rk.template.replace("%A", "This track").replace("%B", &format!("“{target_title}”")))
                .unwrap_or_else(|| format!("{kind} “{target_title}”"));
            ui.label(RichText::new(format!("Relation: {text}")).color(P.text).small());
            if kind == "alternate"
                && let Some(tid) = target_id
                && alt_targets.contains(&tid)
            {
                let has_play_keys = shortcut_target == Some(tid);
                let playing_this = playing == Some(flag.track_id) && !player.paused;
                let playing_other = playing == Some(tid) && !player.paused;
                let this_label = match (playing_this, has_play_keys) {
                    (true, true) => "‖ Pause this  (Space)".to_string(),
                    (false, true) => "▶ Play this  (Space)".to_string(),
                    (true, false) => "‖ Pause this".to_string(),
                    (false, false) => "▶ Play this".to_string(),
                };
                let other_label = match (playing_other, has_play_keys) {
                    (true, true) => format!("‖ Pause “{target_title}”  (Shift+Space)"),
                    (false, true) => format!("▶ Play “{target_title}”  (Shift+Space)"),
                    (true, false) => format!("‖ Pause “{target_title}”"),
                    (false, false) => format!("▶ Play “{target_title}”"),
                };
                let tip = "Plays from the middle; switches seamlessly at the same moment when the other track is playing";
                ui.horizontal_wrapped(|ui| {
                    if ui.small_button(this_label).on_hover_text(tip).clicked() {
                        super::merge::play(shell, catalog, player, flag.track_id, tid);
                    }
                    if ui.small_button(other_label).on_hover_text(tip).clicked() {
                        super::merge::play(shell, catalog, player, tid, flag.track_id);
                    }
                    if alt_targets.len() > 1 {
                        let key = if merge_shortcut_target == Some(tid) { "  (Ctrl+M)" } else { "" };
                        if ui.small_button(format!("Merge instead…{key}")).clicked() {
                            proposal_outcome = Some(ProposalOutcome::Merge(flag.track_id, tid));
                        }
                    }
                });
            }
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

        // Adopt, merge instead (for alternate-version proposals), pick a different relation, or reject.
        let new_version = related.get("new_variant").is_some();
        let busy = self.adopting.is_running() || self.applying_relation.is_running();
        let proposed_rels = proposed_relations(flag, catalog, merged_away);
        let single_rel = (proposed_rels.len() == 1).then(|| proposed_rels[0].clone());
        let can_replace_rel = single_rel.is_some()
            && shell.account.can("edit_relations")
            && detail.is_some_and(|d| d.external_revision_id.is_some())
            && shell.account.vocab.as_ref().is_some_and(|v| v.relation_kinds.len() > 1);
        let can_adopt = !busy && detail.is_some() && !is_stale;
        let adopt_wait = if is_stale {
            "This version changed since it was proposed: apply changes by hand below and reject this proposal"
        } else if detail.is_none() {
            "Waiting for the track to load"
        } else {
            "Wait for the current action to finish"
        };
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(can_adopt, egui::Button::new("Adopt")).on_disabled_hover_text(adopt_wait).clicked() {
                self.adopt(shell, flag, false);
            }
            if new_version
                && ui
                    .add_enabled(can_adopt, egui::Button::new("Adopt and show it"))
                    .on_hover_text("The new version becomes the one shown")
                    .on_disabled_hover_text(adopt_wait)
                    .clicked()
            {
                self.adopt(shell, flag, true);
            }
            if alt_targets.len() == 1 {
                let tid = alt_targets[0];
                let key = if merge_shortcut_target == Some(tid) { "  (Ctrl+M)" } else { "" };
                if ui.add_enabled(!busy, egui::Button::new(format!("Merge instead…{key}"))).clicked() {
                    proposal_outcome = Some(ProposalOutcome::Merge(flag.track_id, tid));
                }
            }
            if can_replace_rel
                && self.replacing_relation.as_ref().is_none_or(|(id, _, _)| *id != flag.id)
                && let Some((proposed_kind, rel_target)) = &single_rel
                && ui
                    .add_enabled(!busy, egui::Button::new("Other relation…"))
                    .on_hover_text("Reject this proposed relation and add a different one between these two tracks")
                    .clicked()
            {
                let default_kind = shell
                    .account
                    .vocab
                    .as_ref()
                    .and_then(|v| v.relation_kinds.iter().find(|rk| rk.kind != *proposed_kind))
                    .map(|rk| rk.kind.clone())
                    .unwrap_or_default();
                self.rejecting = None;
                self.replacing_relation = Some((flag.id, *rel_target, default_kind));
            }
            if self.rejecting.as_ref().is_none_or(|(id, _)| *id != flag.id) && ui.button("Reject…").clicked() {
                self.replacing_relation = None;
                self.rejecting = Some((flag.id, String::new()));
            }
        });
        if let Some((id, target, chosen)) = &mut self.replacing_relation
            && *id == flag.id
            && let Some((proposed_kind, _)) = &single_rel
            && let Some(d) = detail
        {
            let target = *target;
            let target_title = catalog.track(target).map(|t| t.title().to_string()).unwrap_or_else(|| target.to_string());
            let kinds = shell.account.vocab.as_ref().map(|v| v.relation_kinds.as_slice()).unwrap_or(&[]);
            let label_for = |kind: &str| {
                kinds
                    .iter()
                    .find(|rk| rk.kind == kind)
                    .map(|rk| rk.template.replace("%A", "This track").replace("%B", &format!("“{target_title}”")))
                    .unwrap_or_else(|| format!("{kind} “{target_title}”"))
            };
            let mut apply_kind = None;
            let mut cancel = false;
            ui.horizontal_wrapped(|ui| {
                egui::ComboBox::from_id_salt(("proposal-other-relation", flag.id))
                    .selected_text(label_for(chosen))
                    .show_ui(ui, |ui| {
                        for rk in kinds {
                            if rk.kind == *proposed_kind {
                                continue;
                            }
                            ui.selectable_value(chosen, rk.kind.clone(), label_for(&rk.kind));
                        }
                    });
                if ui.add_enabled(!busy && !chosen.is_empty(), egui::Button::new("Use instead")).clicked() {
                    apply_kind = Some(chosen.clone());
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
            if let Some(kind) = apply_kind {
                self.apply_other_relation(shell, flag.id, d, target, &kind);
            } else if cancel {
                self.replacing_relation = None;
            }
        }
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
                    proposal_outcome = Some(ProposalOutcome::Notice("Rejected.".to_string()));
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
        proposal_outcome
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

    fn apply_other_relation(&mut self, shell: &Shell, flag_id: Uuid, detail: &TrackDetail, target: Uuid, kind: &str) {
        let track = detail.id;
        self.outcome = None;
        let body = replace_relation_body(flag_id, detail, target, kind);
        self.applying_relation.send_with(shell, move |api| async move {
            (flag_id, track, target, api.send_json::<serde_json::Value>(reqwest::Method::POST, "/api/tracks/edit", Some(body)).await)
        });
    }
}

/// Request body for `POST /api/tracks/edit` that adds `(chosen_kind, target)` to `detail`'s
/// relations and settles `flag_id` as rejected with the chosen relation as the reason.
fn replace_relation_body(flag_id: Uuid, detail: &TrackDetail, target: Uuid, chosen_kind: &str) -> serde_json::Value {
    let albums: Vec<serde_json::Value> = detail
        .albums
        .iter()
        .map(|a| {
            serde_json::json!({
                "album_id": a.album_id,
                "disc_number": a.disc_number,
                "track_number": a.track_number,
            })
        })
        .collect();
    let mut relations: Vec<serde_json::Value> = detail
        .relations
        .iter()
        .map(|r| serde_json::json!({ "kind": r.kind, "track_id": r.track_id }))
        .collect();
    if !detail.relations.iter().any(|r| r.kind == chosen_kind && r.track_id == target) {
        relations.push(serde_json::json!({ "kind": chosen_kind, "track_id": target }));
    }
    serde_json::json!({
        "reason": format!("rejected: {chosen_kind} instead"),
        "tracks": [{
            "track_id": detail.id,
            "facts": {
                "base_revision_id": detail.external_revision_id,
                "status": detail.status,
                "albums": albums,
                "relations": relations,
            },
            "flags": {
                "settle_ids": [flag_id],
            },
        }],
    })
}

/// Renders a wrapping key + old/new diff row that stays within the available width.
fn diff_row(ui: &mut egui::Ui, label: &str, now: Option<&str>, proposed: &str) {
    let key_w = 96.0;
    let gap = 12.0;
    let value_w = (ui.available_width() - key_w - gap).max(160.0);
    let body = egui::TextStyle::Body.resolve(ui.style());
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        ui.vertical(|ui| {
            ui.set_width(key_w);
            ui.label(RichText::new(label).color(P.muted));
        });
        ui.vertical(|ui| {
            ui.set_width(value_w);
            ui.set_max_width(value_w);
            let mut job = egui::text::LayoutJob::default();
            match now {
                None => job.append("Loading…  ", 0.0, egui::TextFormat { font_id: body.clone(), color: P.faint, ..Default::default() }),
                Some(old) => {
                    job.append(
                        old,
                        0.0,
                        egui::TextFormat {
                            font_id: body.clone(),
                            color: P.faint,
                            strikethrough: egui::Stroke::new(1.0, P.faint),
                            ..Default::default()
                        },
                    );
                    job.append("  →  ", 0.0, egui::TextFormat { font_id: body.clone(), color: P.faint, ..Default::default() });
                }
            }
            job.append(proposed, 0.0, egui::TextFormat { font_id: body, color: P.text, ..Default::default() });
            ui.add(egui::Label::new(job).wrap());
        });
    });
}

/// Renders a wrapping key + value row that stays within the available width.
fn kv_row(ui: &mut egui::Ui, label: &str, value: &str) {
    let key_w = 96.0;
    let gap = 12.0;
    let value_w = (ui.available_width() - key_w - gap).max(160.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        ui.vertical(|ui| {
            ui.set_width(key_w);
            ui.label(RichText::new(label).color(P.muted));
        });
        ui.vertical(|ui| {
            ui.set_width(value_w);
            ui.set_max_width(value_w);
            ui.add(egui::Label::new(RichText::new(value).color(P.text)).wrap());
        });
    });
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

/// All `(kind, target_id)` relations proposed by `flag` that point to a track still in
/// `catalog` and not merged away in this session.
fn proposed_relations(flag: &Flag, catalog: &Catalog, merged_away: &HashSet<Uuid>) -> Vec<(String, Uuid)> {
    if flag.kind != "proposal" {
        return Vec::new();
    }
    flag.related
        .get("relations")
        .and_then(|r| r.as_array())
        .into_iter()
        .flatten()
        .filter_map(|rel| {
            let kind = rel.get("kind").and_then(|k| k.as_str())?.to_string();
            let id = rel.get("track_id").and_then(|t| t.as_str()).and_then(|s| s.parse::<Uuid>().ok())?;
            Some((kind, id))
        })
        .filter(|(_, id)| *id != flag.track_id && !merged_away.contains(id) && catalog.track_index(*id).is_some())
        .collect()
}

/// Other tracks an `"alternate"` relation in `flag` points to that are still in `catalog`
/// and not already merged away in this session.
pub fn alternate_targets(flag: &Flag, catalog: &Catalog, merged_away: &HashSet<Uuid>) -> Vec<Uuid> {
    proposed_relations(flag, catalog, merged_away)
        .into_iter()
        .filter_map(|(kind, id)| (kind == "alternate").then_some(id))
        .collect()
}

/// Whether `flag` is a relation-only proposal whose proposed relations all target `target`
/// (settled on the server when `target` is merged into `flag.track_id`).
pub fn is_relation_only_for(flag: &Flag, target: Uuid) -> bool {
    if flag.kind != "proposal" {
        return false;
    }
    let fields = flag.related.get("fields").and_then(|f| f.as_array());
    if fields.is_none_or(|f| f.len() != 1 || f[0].as_str() != Some("relations")) {
        return false;
    }
    let Some(rels) = flag.related.get("relations").and_then(|r| r.as_array()) else {
        return false;
    };
    !rels.is_empty()
        && rels
            .iter()
            .all(|r| r.get("track_id").and_then(|t| t.as_str()).and_then(|s| s.parse::<Uuid>().ok()) == Some(target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn flag(kind: &str, track_id: Uuid, related: serde_json::Value) -> Flag {
        Flag {
            id: Uuid::from_u128(99),
            kind: kind.into(),
            track_id,
            track_title: String::new(),
            track_artist: String::new(),
            imported_from: None,
            related,
            related_tracks: json!([]),
            related_artists: json!([]),
        }
    }

    #[test]
    fn relation_only_proposal_matches_target() {
        let (a, b, c) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let alt = flag("proposal", a, json!({
            "fields": ["relations"],
            "relations": [{ "kind": "alternate", "track_id": b }]
        }));
        assert!(is_relation_only_for(&alt, b));
        assert!(!is_relation_only_for(&alt, c));

        let mixed = flag("proposal", a, json!({
            "fields": ["title", "relations"],
            "relations": [{ "kind": "alternate", "track_id": b }]
        }));
        assert!(!is_relation_only_for(&mixed, b));

        let multi = flag("proposal", a, json!({
            "fields": ["relations"],
            "relations": [
                { "kind": "alternate", "track_id": b },
                { "kind": "alternate", "track_id": c }
            ]
        }));
        assert!(!is_relation_only_for(&multi, b));
    }

    #[test]
    fn replace_relation_body_adds_new_relation_and_settles_flag() {
        let (track, other, existing, album, flag_id, rev) = (
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            Uuid::from_u128(3),
            Uuid::from_u128(4),
            Uuid::from_u128(5),
            Uuid::from_u128(6),
        );
        let detail: TrackDetail = serde_json::from_value(json!({
            "id": track,
            "title": "Song",
            "artist_display": "Artist",
            "status": "released",
            "external_revision_id": rev,
            "file": { "id": Uuid::from_u128(7), "sha256": "", "uploaded_filename": "", "size_bytes": 0, "uploaded_at": "" },
            "albums": [{ "album_id": album, "disc_number": 1, "track_number": 2 }],
            "relations": [{ "kind": "remix_of", "track_id": existing, "title": "Orig", "artist_display": "A", "template": "%A is a remix of %B" }],
        }))
        .unwrap();

        let body = replace_relation_body(flag_id, &detail, other, "instrumental_of");
        assert_eq!(body["reason"], "rejected: instrumental_of instead");
        assert_eq!(body["tracks"][0]["track_id"], json!(track));
        assert_eq!(body["tracks"][0]["flags"]["settle_ids"], json!([flag_id]));
        assert_eq!(body["tracks"][0]["facts"]["base_revision_id"], json!(rev));
        assert_eq!(body["tracks"][0]["facts"]["albums"], json!([{ "album_id": album, "disc_number": 1, "track_number": 2 }]));
        assert_eq!(
            body["tracks"][0]["facts"]["relations"],
            json!([
                { "kind": "remix_of", "track_id": existing },
                { "kind": "instrumental_of", "track_id": other },
            ])
        );

        // Does not duplicate an already-present relation.
        let dup = replace_relation_body(flag_id, &detail, existing, "remix_of");
        assert_eq!(dup["tracks"][0]["facts"]["relations"], json!([{ "kind": "remix_of", "track_id": existing }]));
    }
}
