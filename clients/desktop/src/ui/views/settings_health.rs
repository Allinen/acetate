//! Settings, Health (admins): checks on the library and its files, run on request. They only
//! read: a finding is for a person to act on (nothing is deleted). Quick checks read folder
//! listings and the database; "reads every file" ones take a long time on a big library.
//! The server runs one at a time in the background; this page shows its progress and the
//! last report.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use serde::Deserialize;

use super::settings::{hint, section};
use crate::ui::task::Task;
use crate::ui::theme::PALETTE as P;
use crate::ui::Shell;

#[derive(Debug, Clone, Deserialize)]
struct Check {
    id: String,
    title: String,
    description: String,
    heavy: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct Finding {
    severity: String,
    message: String,
}

#[derive(Debug, Clone, Deserialize)]
struct CheckResult {
    id: String,
    title: String,
    total: usize,
    #[serde(default)]
    summary: Option<String>,
    findings: Vec<Finding>,
    error: Option<String>,
    seconds: f64,
}

#[derive(Debug, Clone, Deserialize)]
struct Report {
    finished_at: String,
    by: String,
    results: Vec<CheckResult>,
}

#[derive(Debug, Clone, Deserialize)]
struct Running {
    by: String,
    checks: Vec<String>,
    current: Option<String>,
    step: String,
    done: u64,
    total: u64,
    finished: Vec<CheckResult>,
}

#[derive(Debug, Clone, Deserialize)]
struct Status {
    checks: Vec<Check>,
    running: Option<Running>,
    last: Option<Report>,
}

/// What taking the sound out did (or would do) to one track.
#[derive(Debug, Clone, Deserialize)]
struct Extracted {
    title: String,
    status: String,
    message: String,
}

#[derive(Default)]
pub struct HealthTab {
    extract: Task<Result<Vec<Extracted>, String>>,
    /// What the last "take the sound out" answered, and whether it was a preview.
    extracted: Option<(bool, Result<Vec<Extracted>, String>)>,
    extract_preview: bool,
    status_task: Task<Result<Status, String>>,
    status: Option<Result<Status, String>>,
    asked_at: Option<Instant>,
    /// The checks ticked to run; None until the first answer (then the quick ones).
    selected: Option<HashSet<String>>,
    start: Task<Result<Status, String>>,
    said: Option<String>,
}

impl HealthTab {
    pub fn opened(&mut self, shell: &Shell) {
        self.ask(shell);
    }

    fn ask(&mut self, shell: &Shell) {
        self.asked_at = Some(Instant::now());
        self.status_task.start_with(shell, |api| async move { api.send_json::<Status>(reqwest::Method::GET, "/api/health", None).await.map_err(|e| e.message) });
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell) {
        if let Some(status) = self.status_task.poll() {
            self.status = Some(status);
        }
        if let Some(started) = self.start.poll() {
            match started {
                Ok(status) => {
                    self.said = None;
                    self.status = Some(Ok(status));
                }
                Err(err) => self.said = Some(err),
            }
        }
        if let Some(done) = self.extract.poll() {
            self.extracted = Some((self.extract_preview, done));
        }
        let running = matches!(&self.status, Some(Ok(s)) if s.running.is_some());
        ui.horizontal(|ui| {
            let asking = self.status_task.is_running();
            if crate::ui::widgets::chip(ui, if asking { "Refreshing…" } else { "Refresh" }, false) && !asking {
                self.ask(shell);
            }
        });
        ui.add_space(6.0);
        if running {
            // Keep asking while a run goes on.
            ui.ctx().request_repaint_after(Duration::from_secs(1));
            if self.asked_at.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) && !self.status_task.is_running() {
                self.ask(shell);
            }
        }
        let status = match &self.status {
            None => {
                ui.label(RichText::new("Loading…").color(P.faint));
                return;
            }
            Some(Err(err)) => {
                ui.label(RichText::new(format!("Couldn't ask the server: {err}")).color(P.danger));
                return;
            }
            Some(Ok(status)) => status.clone(),
        };
        let selected = self.selected.get_or_insert_with(|| status.checks.iter().filter(|c| !c.heavy).map(|c| c.id.clone()).collect());

        hint(ui, "The checks only look: nothing is changed or deleted. What a finding means is for you to decide.");
        section(ui, "Run");
        for check in &status.checks {
            let mut on = selected.contains(&check.id);
            let label = if check.heavy { format!("{}  (reads every file)", check.title) } else { check.title.clone() };
            if ui.checkbox(&mut on, label).on_hover_text(check.description.as_str()).changed() {
                if on {
                    selected.insert(check.id.clone());
                } else {
                    selected.remove(&check.id);
                }
            }
            ui.label(RichText::new(check.description.as_str()).size(12.0).color(P.faint));
        }
        ui.add_space(6.0);
        let ids: Vec<String> = status.checks.iter().filter(|c| selected.contains(&c.id)).map(|c| c.id.clone()).collect();
        if ui.add_enabled(!running && !ids.is_empty() && !self.start.is_running(), egui::Button::new("Run the checks")).clicked() {
            let body = serde_json::json!({ "checks": ids });
            self.start.send_with(shell, |api| async move { api.send_json::<Status>(reqwest::Method::POST, "/api/health/run", Some(body)).await.map_err(|e| e.message) });
        }
        if let Some(said) = &self.said {
            ui.label(RichText::new(said.as_str()).color(P.danger));
        }

        if let Some(run) = &status.running {
            section(ui, "Running");
            ui.label(RichText::new(format!("Started by {}", run.by)).color(P.faint));
            let name = |id: &str| status.checks.iter().find(|c| c.id == id).map_or(id.to_string(), |c| c.title.clone());
            for id in &run.checks {
                let done = run.finished.iter().any(|r| r.id == *id);
                let now = run.current.as_deref() == Some(id.as_str());
                let mark = if done { "done" } else if now { "now" } else { "waiting" };
                ui.label(RichText::new(format!("{}  ·  {mark}", name(id))).color(if now { P.accent } else { P.muted }));
            }
            if run.total > 0 {
                ui.add(egui::ProgressBar::new(run.done as f32 / run.total as f32).desired_width(420.0).text(format!("{}: {} of {}", run.step, run.done, run.total)));
            } else if !run.step.is_empty() {
                ui.label(RichText::new(format!("{}…", run.step)).color(P.faint));
            }
            for result in &run.finished {
                show_result(ui, result);
            }
        } else if let Some(report) = &status.last {
            section(ui, "Last run");
            ui.label(RichText::new(format!("{} by {}", when(&report.finished_at), report.by)).color(P.faint));
            for result in &report.results {
                show_result(ui, result);
            }
            if report.results.iter().any(|r| r.id == "video-tracks" && r.total > 0) {
                self.extract_ui(ui, shell);
            }
        } else {
            ui.add_space(8.0);
            ui.label(RichText::new("Nothing has been run since the server started.").color(P.faint));
        }
    }
}

impl HealthTab {
    /// Tracks that play a video file: take its sound out (the one thing here that changes
    /// the library, so it looks first).
    fn extract_ui(&mut self, ui: &mut egui::Ui, shell: &Shell) {
        section(ui, "Take the sound out of videos");
        hint(ui, "The sound is copied out as it is (nothing is re-encoded) and becomes the track's file; the video file stays as a previous file, and the video as an extra linked to the track.");
        ui.horizontal(|ui| {
            for (label, preview) in [("See what it would do", true), ("Take the sound out", false)] {
                if ui.add_enabled(!self.extract.is_running(), egui::Button::new(label)).clicked() {
                    self.extract_preview = preview;
                    self.extracted = None;
                    let body = serde_json::json!({ "preview": preview });
                    self.extract.send_with(shell, |api| async move { api.send_json::<Vec<Extracted>>(reqwest::Method::POST, "/api/health/extract-audio", Some(body)).await.map_err(|e| e.message) });
                }
            }
        });
        if self.extract.is_running() {
            ui.label(RichText::new("Working…").color(P.faint));
        }
        match &self.extracted {
            Some((_, Err(err))) => {
                ui.label(RichText::new(err.as_str()).color(P.danger));
            }
            Some((preview, Ok(done))) => {
                ui.label(RichText::new(if *preview { "It would:" } else { "Done (run the checks again to see what is left):" }).color(P.muted));
                for one in done {
                    let color = if one.status == "failed" { P.danger } else { P.text };
                    ui.add(egui::Label::new(RichText::new(format!("{}: {}", one.title, one.message)).color(color).size(12.5)).wrap());
                }
            }
            None => {}
        }
    }
}

fn when(timestamp: &str) -> String {
    // "2026-10-12T14:03:22.123Z" → "2026-10-12 14:03 UTC"
    format!("{} UTC", timestamp.get(..16).unwrap_or(timestamp).replace('T', " "))
}

fn show_result(ui: &mut egui::Ui, result: &CheckResult) {
    ui.add_space(6.0);
    if let Some(err) = &result.error {
        ui.label(RichText::new(format!("{}: couldn't run: {err}", result.title)).color(P.danger));
        return;
    }
    if result.total == 0 && result.summary.is_none() {
        ui.label(RichText::new(format!("{}: nothing found ({:.1} s)", result.title, result.seconds)).color(P.muted));
        return;
    }
    let problems = result.findings.iter().filter(|f| f.severity == "problem").count();
    let title = if let Some(summary) = &result.summary {
        format!(
            "{}: {}{} ({:.1} s)",
            result.title,
            summary,
            if problems > 0 { format!(", {problems} problems") } else { String::new() },
            result.seconds
        )
    } else {
        format!("{}: {} found{}", result.title, result.total, if problems > 0 { format!(", {problems} problems") } else { String::new() })
    };
    egui::CollapsingHeader::new(RichText::new(title).strong().color(if problems > 0 { P.danger } else { P.text })).id_salt(&result.id).default_open(problems > 0).show(ui, |ui| {
        for finding in &result.findings {
            let color = if finding.severity == "problem" { P.danger } else { P.muted };
            ui.add(egui::Label::new(RichText::new(finding.message.as_str()).color(color).size(12.5)).wrap());
        }
        if result.total > result.findings.len() {
            ui.label(RichText::new(format!("…and {} more", result.total - result.findings.len())).color(P.faint));
        }
    });
}
