//! Comparing a track's current file against a local file on disk before uploading it:
//! opens in a modal over the track page, probes the local file's audio metadata and
//! SHA-256 on a background thread, and plays both sides in step (`Space` for the current
//! server file, `Shift+Space` for the local file, starting from the middle). Nothing is
//! uploaded until the user clicks "Replace current file".

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, Key, Modifiers, RichText, Vec2};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use symphonia::core::codecs::audio::well_known::{
    CODEC_ID_AAC, CODEC_ID_ALAC, CODEC_ID_FLAC, CODEC_ID_MP3, CODEC_ID_OPUS, CODEC_ID_VORBIS,
};
use symphonia::core::codecs::audio::AudioCodecId;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use uuid::Uuid;

use crate::catalog::Catalog;
use crate::details::TrackDetail;
use crate::playback::PlayerView;
use crate::ui::task::Task;
use crate::ui::theme::{bold, font, medium, semibold, PALETTE as P};
use crate::ui::{files, modal, playing_track, widgets, Action, Shell};

/// Audio extensions offered by the file picker.
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "m4a", "mp4", "aac", "alac", "opus", "ogg", "oga", "wav", "aif", "aiff", "wv", "ape",
];

/// Metadata probed from the local file without uploading it.
#[derive(Debug, Clone)]
pub struct LocalInfo {
    pub filename: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub codec: Option<String>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    pub channels: Option<usize>,
    pub duration: Option<Duration>,
    pub bitrate_kbps: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct Replaced {
    #[allow(dead_code)]
    track_id: Uuid,
    #[allow(dead_code)]
    old_file_id: Uuid,
    #[allow(dead_code)]
    new_file_id: Uuid,
}

/// What happened when the modal asked to close.
pub enum Outcome {
    /// The server track's file was replaced (refresh its details).
    Replaced,
    /// Closed without changing the server.
    Closed,
}

pub struct CompareLocal {
    pub track_id: Uuid,
    /// Synthetic id used for the local file during A/B playback (never sent to the server).
    local_id: Uuid,
    path: PathBuf,
    probe: Task<Result<LocalInfo, String>>,
    info: Option<LocalInfo>,
    probe_error: Option<String>,
    warmed: bool,
    /// Both files are warmed ahead for instant A/B switching; cleared on drop.
    kept_by: Option<(Arc<crate::playback::Controller>, tokio::runtime::Handle)>,
    /// Optional origin label (defaults to "local" when empty) or raw source JSON.
    origin: String,
    /// Optional replacement reason (e.g. "flac upgrade").
    reason: String,
    uploading: Task<Result<(), String>>,
    upload_error: Option<String>,
    /// Answer from "Choose another file…".
    picked: Arc<Mutex<Vec<PathBuf>>>,
}

impl Drop for CompareLocal {
    fn drop(&mut self) {
        if let Some((controller, runtime)) = self.kept_by.take() {
            runtime.spawn(async move { controller.prepare(Vec::new()).await });
        }
    }
}

impl CompareLocal {
    pub fn open(shell: &Shell, track_id: Uuid, path: PathBuf) -> Self {
        let mut view = Self {
            track_id,
            local_id: Uuid::new_v4(),
            path: path.clone(),
            probe: Task::default(),
            info: None,
            probe_error: None,
            warmed: false,
            kept_by: None,
            origin: "local".to_string(),
            reason: String::new(),
            uploading: Task::default(),
            upload_error: None,
            picked: Arc::default(),
        };
        view.start_probe(shell, path);
        view
    }

    fn start_probe(&mut self, shell: &Shell, path: PathBuf) {
        self.path = path.clone();
        self.local_id = Uuid::new_v4();
        self.info = None;
        self.probe_error = None;
        self.warmed = false;
        self.upload_error = None;
        self.probe.start(shell, async move {
            tokio::task::spawn_blocking(move || probe_file(&path))
                .await
                .map_err(|err| err.to_string())?
        });
    }

    fn server_duration(&self, catalog: &Catalog, track_id: Uuid) -> Option<Duration> {
        catalog.track(track_id).and_then(|t| t.duration_ms()).map(|ms| Duration::from_millis(ms.max(0) as u64))
    }

    fn middle(&self, catalog: &Catalog) -> Duration {
        let server_dur = self.server_duration(catalog, self.track_id);
        let local_dur = self.info.as_ref().and_then(|i| i.duration);
        let shorter = match (server_dur, local_dur) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => return Duration::ZERO,
        };
        (shorter / 2).min(shorter.saturating_sub(Duration::from_secs(1)))
    }

    fn local_playing(&self, player: &PlayerView) -> bool {
        player.current().is_some_and(|c| c.file_id == self.local_id)
    }

    fn server_playing(&self, player: &PlayerView) -> bool {
        playing_track(player) == Some(self.track_id)
    }

    fn play_side(&self, shell: &mut Shell, catalog: &Catalog, player: &PlayerView, play_local: bool) {
        let Some(index) = catalog.track_index(self.track_id) else { return };
        let server_on = self.server_playing(player);
        let local_on = self.local_playing(player);
        if (play_local && local_on) || (!play_local && server_on) {
            shell.act(Action::TogglePause);
            return;
        }
        let follow = if play_local { server_on } else { local_on };
        let at = if follow { player.position_now() } else { self.middle(catalog) };
        let target_len = if play_local {
            self.info.as_ref().and_then(|i| i.duration)
        } else {
            self.server_duration(catalog, self.track_id)
        };
        let at = target_len.map_or(at, |l| at.min(l.saturating_sub(Duration::from_secs(1))));
        let name = self.info.as_ref().map(|i| i.filename.clone()).unwrap_or_else(|| {
            self.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "Local file".to_string())
        });
        let duration_ms = self.info.as_ref().and_then(|i| i.duration).map(|d| d.as_millis() as i64);
        shell.act(Action::CompareLocal {
            track: index,
            local_id: self.local_id,
            local_path: self.path.clone(),
            local_title: name,
            local_duration_ms: duration_ms,
            play_local,
            at,
            follow,
        });
    }

    fn start_replace(&mut self, shell: &Shell) {
        let path = self.path.clone();
        let track_id = self.track_id;
        let filename = self
            .info
            .as_ref()
            .map(|i| i.filename.clone())
            .unwrap_or_else(|| path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "audio".to_string()));
        let origin_json = build_origin_json(&self.origin);
        let reason = self.reason.trim().to_string();
        self.upload_error = None;
        self.uploading.send_with(shell, move |api| async move {
            let bytes = tokio::fs::read(&path)
                .await
                .map_err(|err| format!("Couldn't read {}: {err}", path.display()))?;
            api.replace_file::<Replaced>(track_id, bytes, &filename, &origin_json, &reason)
                .await
                .map(|_| ())
                .map_err(|err| err.message)
        });
    }

    pub fn show(&mut self, ctx: &egui::Context, shell: &mut Shell, catalog: &Catalog, detail: &TrackDetail, player: &PlayerView) -> Option<Outcome> {
        shell.modal_open = true;

        let picked = self.picked.lock().unwrap().pop();
        if let Some(new_path) = picked {
            self.start_probe(shell, new_path);
        }

        if let Some(result) = self.probe.poll() {
            match result {
                Ok(info) => self.info = Some(info),
                Err(err) => self.probe_error = Some(err),
            }
        }

        if let Some(result) = self.uploading.poll() {
            match result {
                Ok(()) => return Some(Outcome::Replaced),
                Err(err) => self.upload_error = Some(err),
            }
        }

        // Warm both files ahead of the first play so the first switch is instant.
        if !self.warmed && self.info.is_some() {
            self.warmed = true;
            if let Some(index) = catalog.track_index(self.track_id) {
                shell.act(Action::WarmLocal {
                    track: index,
                    local_id: self.local_id,
                    local_path: self.path.clone(),
                    at: self.middle(catalog),
                });
                self.kept_by = Some((shell.controller.clone(), shell.runtime.handle().clone()));
            }
        }

        // Keyboard A/B playback while no text field has focus.
        let mut play_req: Option<bool> = None;
        if !ctx.egui_wants_keyboard_input() && self.info.is_some() {
            if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Space)) {
                play_req = Some(true);
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Space)) {
                play_req = Some(false);
            }
        }

        let uploading = self.uploading.is_running();
        let can_replace = shell.account.can("replace_file");
        let identical = self.info.as_ref().is_some_and(|i| i.sha256.eq_ignore_ascii_case(&detail.file.sha256));
        let server_active = self.server_playing(player);
        let local_active = self.local_playing(player);
        let server_on = server_active && !player.paused;
        let local_on = local_active && !player.paused;
        let server_dur = self.server_duration(catalog, self.track_id);
        let mut do_replace = false;
        let mut do_pick = false;
        let mut do_close = false;

        let title = format!("Compare with local file — {}", detail.title);
        let closed = modal::show(ctx, "compare-local", &title, Vec2::new(780.0, 520.0), |ui| {
            let footer_h = 44.0;
            egui::ScrollArea::vertical()
                .id_salt("compare-local-body")
                .max_height((ui.available_height() - footer_h).max(120.0))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.label(RichText::new("Listen side by side without uploading. Space plays the current file, Shift+Space plays the local file (switching keeps the same moment).").color(P.muted).small());
                    ui.add_space(10.0);

                    if identical {
                        egui::Frame::NONE
                            .fill(P.accent_soft)
                            .corner_radius(8)
                            .inner_margin(egui::Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.label(RichText::new("Identical file — the SHA-256 matches the file already on the server.").font(font(13.0, semibold())).color(P.accent));
                            });
                        ui.add_space(8.0);
                    }

                    // Side-by-side comparison cards
                    let gap = 12.0;
                    let col_w = ((ui.available_width() - gap) / 2.0).floor().max(180.0);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        // Current (server) file
                        card(ui, col_w, server_active, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Current file").font(font(14.0, bold())));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    let label = if server_on { "Pause  (Space)" } else { "Play  (Space)" };
                                    if ui.button(label).clicked() {
                                        play_req = Some(false);
                                    }
                                });
                            });
                            ui.add(egui::Label::new(RichText::new(&detail.file.uploaded_filename).color(P.muted).small()).truncate())
                                .on_hover_text(&detail.file.uploaded_filename);
                            ui.add_space(8.0);
                            let f = &detail.file;
                            specs_grid(
                                ui,
                                "compare-server-specs",
                                f.codec.as_deref(),
                                f.sample_rate.map(|r| r as u32),
                                f.bit_depth.map(|d| d as u32),
                                f.bitrate.map(|b| b as u32),
                                f.channels.map(|c| c as usize),
                                server_dur,
                                f.size_bytes.max(0) as u64,
                                Some(f.sha256.as_str()),
                            );
                        });

                        // Local file
                        card(ui, col_w, local_active, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Local file").font(font(14.0, bold())));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    let label = if local_on { "Pause  (Shift+Space)" } else { "Play  (Shift+Space)" };
                                    if ui.add_enabled(self.info.is_some(), egui::Button::new(label)).clicked() {
                                        play_req = Some(true);
                                    }
                                });
                            });
                            let shown_name = self.info.as_ref().map(|i| i.filename.clone()).unwrap_or_else(|| {
                                self.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| self.path.display().to_string())
                            });
                            ui.add(egui::Label::new(RichText::new(shown_name).color(P.muted).small()).truncate())
                                .on_hover_text(self.path.display().to_string());
                            ui.add_space(8.0);
                            if let Some(info) = &self.info {
                                specs_grid(
                                    ui,
                                    "compare-local-specs",
                                    info.codec.as_deref(),
                                    info.sample_rate,
                                    info.bit_depth,
                                    info.bitrate_kbps,
                                    info.channels,
                                    info.duration,
                                    info.size_bytes,
                                    Some(info.sha256.as_str()),
                                );
                            } else if let Some(err) = &self.probe_error {
                                ui.label(RichText::new(err).color(P.danger).small());
                            } else {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(RichText::new("Reading file info and SHA-256…").color(P.muted).small());
                                });
                            }
                        });
                    });

                    if server_active || local_active {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let which = if local_active { "Local file" } else { "Current file" };
                            let state = if player.paused { "paused" } else { "playing" };
                            ui.label(RichText::new(format!("{which} {state} · {}", widgets::clock(player.position_now()))).color(P.accent).font(font(13.0, medium())));
                        });
                    }

                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(10.0);

                    // Origin & reason fields for replacing
                    egui::Grid::new("compare-local-form").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                        ui.label(RichText::new("Origin").color(P.muted));
                        ui.add_sized([280.0, 24.0], egui::TextEdit::singleline(&mut self.origin).hint_text("local (or source JSON)"));
                        ui.end_row();
                        ui.label(RichText::new("Reason").color(P.muted));
                        ui.add_sized([280.0, 24.0], egui::TextEdit::singleline(&mut self.reason).hint_text("e.g. better master, flac upgrade"));
                        ui.end_row();
                    });

                    if let Some(err) = &self.upload_error {
                        ui.add_space(6.0);
                        ui.label(RichText::new(err).color(P.danger).small());
                    }

                    if !can_replace {
                        ui.add_space(6.0);
                        ui.label(RichText::new("Replacing a track's file needs the replace_file permission.").color(P.muted).small());
                    }
                });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let replace_enabled = can_replace && self.info.is_some() && !identical && !uploading;
                let replace_label = if uploading { "Uploading…" } else { "Replace current file" };
                if widgets::primary_button(ui, replace_label, replace_enabled)
                    .on_hover_text("Upload the local file and make it this track's file. The old file is kept.")
                    .clicked()
                {
                    do_replace = true;
                }
                if uploading {
                    ui.spinner();
                }
                if ui.add_enabled(!uploading, egui::Button::new("Choose another file…")).clicked() {
                    do_pick = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled(!uploading, egui::Button::new("Close")).clicked() {
                        do_close = true;
                    }
                });
            });
        });

        if let Some(play_local) = play_req {
            self.play_side(shell, catalog, player, play_local);
        }
        if do_pick {
            files::choose(shell, "Choose a local audio file", ("Audio files", AUDIO_EXTENSIONS), false, &self.picked);
        }
        if do_replace {
            self.start_replace(shell);
        }
        if (closed || do_close) && !uploading {
            return Some(Outcome::Closed);
        }
        None
    }
}

fn card(ui: &mut egui::Ui, width: f32, active: bool, add: impl FnOnce(&mut egui::Ui)) {
    let stroke = if active { P.accent } else { P.line };
    egui::Frame::NONE
        .fill(P.bg)
        .corner_radius(10)
        .stroke(egui::Stroke::new(if active { 1.5 } else { 1.0 }, stroke))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            let inner_w = (width - 24.0).max(140.0);
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.set_max_width(inner_w);
                add(ui);
            });
        });
}

#[allow(clippy::too_many_arguments)]
fn specs_grid(
    ui: &mut egui::Ui,
    id: &str,
    codec: Option<&str>,
    sample_rate: Option<u32>,
    bit_depth: Option<u32>,
    bitrate_kbps: Option<u32>,
    channels: Option<usize>,
    duration: Option<Duration>,
    size_bytes: u64,
    sha256: Option<&str>,
) {
    let mut format_parts = Vec::new();
    if let Some(c) = codec {
        format_parts.push(c.to_uppercase());
    }
    if let Some(rate) = sample_rate {
        format_parts.push(format!("{} kHz", rate as f32 / 1000.0));
    }
    if let Some(depth) = bit_depth {
        format_parts.push(format!("{depth}-bit"));
    }
    if let Some(br) = bitrate_kbps {
        format_parts.push(format!("{br} kbps"));
    }
    match channels {
        Some(1) => format_parts.push("mono".into()),
        Some(2) | None => {}
        Some(n) => format_parts.push(format!("{n} ch")),
    }
    let format_text = if format_parts.is_empty() { "—".to_string() } else { format_parts.join(" · ") };

    egui::Grid::new(id).num_columns(2).spacing([14.0, 5.0]).show(ui, |ui| {
        ui.label(RichText::new("Format").color(P.faint).small());
        ui.label(RichText::new(format_text).small());
        ui.end_row();
        ui.label(RichText::new("Length").color(P.faint).small());
        ui.label(RichText::new(duration.map(widgets::clock).unwrap_or_else(|| "—".into())).small());
        ui.end_row();
        ui.label(RichText::new("Size").color(P.faint).small());
        ui.label(RichText::new(format!("{:.2} MB", size_bytes as f64 / 1_000_000.0)).small());
        ui.end_row();
        if let Some(hash) = sha256 {
            ui.label(RichText::new("SHA-256").color(P.faint).small());
            let short = hash.get(..12).unwrap_or(hash);
            ui.label(RichText::new(format!("{short}…")).monospace().color(P.faint).small()).on_hover_text(hash);
            ui.end_row();
        }
    });
}

fn build_origin_json(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        trimmed.to_string()
    } else {
        let label = if trimmed.is_empty() { "local" } else { trimmed };
        serde_json::json!({ "platform": "custom", "data": { "label": label } }).to_string()
    }
}

fn probe_file(path: &Path) -> Result<LocalInfo, String> {
    let metadata = std::fs::metadata(path).map_err(|err| format!("Couldn't inspect {}: {err}", path.display()))?;
    let size_bytes = metadata.len();
    let filename = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string());

    // Hash the file in streaming chunks so large lossless files don't spike memory.
    let mut file = File::open(path).map_err(|err| format!("Couldn't open {}: {err}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|err| format!("Couldn't read {}: {err}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let sha256 = hex::encode(hasher.finalize());

    // Probe audio parameters with symphonia.
    let audio_file = File::open(path).map_err(|err| format!("Couldn't open {}: {err}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(audio_file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mut codec = path.extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase());
    let mut sample_rate = None;
    let mut bit_depth = None;
    let mut channels = None;
    let mut duration = None;

    if let Ok(format) = symphonia::default::get_probe().probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        && let Some((track, params)) = format.tracks().iter().find_map(|t| match &t.codec_params {
            Some(CodecParameters::Audio(p)) => Some((t, p)),
            _ => None,
        })
    {
        if let Some(name) = codec_name(params.codec) {
            codec = Some(name.to_string());
        }
        sample_rate = params.sample_rate;
        bit_depth = params.bits_per_sample;
        channels = params.channels.as_ref().map(|c| c.count());
        if let (Some(n_frames), Some(rate)) = (track.duration, params.sample_rate)
            && rate > 0
        {
            let frames = n_frames.get().saturating_sub(track.delay.unwrap_or(0).into());
            duration = Some(Duration::from_secs_f64(frames as f64 / rate as f64));
        }
    }

    let bitrate_kbps = duration
        .filter(|d| d.as_secs_f64() > 0.0)
        .map(|d| ((size_bytes as f64 * 8.0) / d.as_secs_f64() / 1000.0).round() as u32);

    Ok(LocalInfo {
        filename,
        size_bytes,
        sha256,
        codec,
        sample_rate,
        bit_depth,
        channels,
        duration,
        bitrate_kbps,
    })
}

fn codec_name(codec: AudioCodecId) -> Option<&'static str> {
    match codec {
        CODEC_ID_FLAC => Some("flac"),
        CODEC_ID_MP3 => Some("mp3"),
        CODEC_ID_AAC => Some("aac"),
        CODEC_ID_ALAC => Some("alac"),
        CODEC_ID_OPUS => Some("opus"),
        CODEC_ID_VORBIS => Some("vorbis"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_json_formats_label_or_passthrough() {
        assert_eq!(
            build_origin_json("local"),
            r#"{"data":{"label":"local"},"platform":"custom"}"#
        );
        assert_eq!(
            build_origin_json(""),
            r#"{"data":{"label":"local"},"platform":"custom"}"#
        );
        assert_eq!(
            build_origin_json("  discord  "),
            r#"{"data":{"label":"discord"},"platform":"custom"}"#
        );
        let raw = r#"{"platform":"soundcloud","data":{"song_id":123}}"#;
        assert_eq!(build_origin_json(raw), raw);
    }
}
