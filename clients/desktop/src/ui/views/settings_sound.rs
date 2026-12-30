//! Settings, Sound: the output, volume, streaming quality, the play order, lyrics timing
//! and the equalizer.


use eframe::egui::{self, RichText};

use super::settings::{hint, section};
use crate::playback::calibrate::{self, Calibration, MAX_DELAY_MS};
use crate::playback::PlayerView;
use crate::ui::task::Fetched;
use crate::ui::theme::{bold, font, medium, semibold, PALETTE as P};
use crate::ui::{widgets, Action, Shell};

#[derive(Default)]
pub struct SoundTab {
    /// The sound outputs there are, listed in the background when the page opens (it can
    /// take a moment).
    outputs: Fetched<Vec<String>>,
    /// The qualities the server makes copies at (`GET /api/qualities`), the default first.
    qualities: Fetched<Vec<u32>>,
    /// Open lyrics-timing calibration popup (dropping it stops its metronome).
    calibrator: Option<Calibrator>,
}

impl SoundTab {
    pub fn close_calibrator(&mut self) {
        self.calibrator = None;
    }

    #[cfg(debug_assertions)]
    pub fn open_calibrator(&mut self, shell: &mut Shell) {
        if self.calibrator.is_none() {
            let player = shell.controller.view.lock().unwrap().clone();
            if player.playing && !player.paused {
                shell.act(Action::TogglePause);
            }
            self.calibrator = Some(Calibrator::open(shell));
        }
    }

    pub fn opened(&mut self, shell: &Shell) {
        self.outputs.start(shell, async { tokio::task::spawn_blocking(crate::playback::engine::outputs).await.unwrap_or_default() });
        #[derive(serde::Deserialize)]
        struct Qualities {
            kbps: Vec<u32>,
        }
        self.qualities.start_with(shell, |api| async move { api.send_json::<Qualities>(reqwest::Method::GET, "/api/qualities", None).await.map(|q| q.kbps).unwrap_or_default() });
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, player: &PlayerView) {
        egui::Grid::new("sound").num_columns(2).spacing([24.0, 10.0]).show(ui, |ui| {
            ui.label(RichText::new("Output").color(P.muted));
            let outputs = self.outputs.get().cloned();
            let current = shell.settings.output.clone();
            let shown = current.clone().unwrap_or_else(|| "The system's default".into());
            egui::ComboBox::from_id_salt("output").selected_text(shown).width(320.0).show_ui(ui, |ui| {
                if ui.selectable_label(current.is_none(), "The system's default").clicked() {
                    shell.act(Action::SetOutput(None));
                }
                match &outputs {
                    None => {
                        ui.label(RichText::new("Looking for outputs…").color(P.faint));
                    }
                    Some(names) => {
                        for name in names {
                            if ui.selectable_label(current.as_deref() == Some(name.as_str()), name).clicked() {
                                shell.act(Action::SetOutput(Some(name.clone())));
                            }
                        }
                    }
                }
            });
            ui.end_row();

            ui.label(RichText::new("Volume").color(P.muted));
            ui.horizontal(|ui| {
                let mut volume = player.volume;
                let slider = egui::Slider::new(&mut volume, 0.0..=1.0).show_value(false);
                if ui.add_sized([240.0, 20.0], slider).changed() {
                    shell.act(Action::SetVolume(volume));
                }
                ui.label(RichText::new(format!("{}%", (player.volume * 100.0).round())).color(P.muted));
                let mut muted = player.muted;
                if ui.checkbox(&mut muted, "Muted").changed() {
                    shell.act(Action::ToggleMute);
                }
            });
            ui.end_row();
        });
        egui::Grid::new("quality").num_columns(2).spacing([24.0, 10.0]).show(ui, |ui| {
            ui.label(RichText::new("Streaming quality").color(P.muted));
            let current = shell.settings.stream_kbps;
            let qualities = self.qualities.get().cloned();
            let shown = match current {
                None => "Automatic".to_string(),
                Some(k) => format!("{k} kbps copy"),
            };
            egui::ComboBox::from_id_salt("stream-quality").selected_text(shown).width(320.0).show_ui(ui, |ui| {
                if ui.selectable_label(current.is_none(), "Automatic: the original if you may have it, else the server's usual copy").clicked() {
                    shell.act(Action::SetStreamQuality(None));
                }
                for k in qualities.iter().flatten() {
                    if ui.selectable_label(current == Some(*k), format!("{k} kbps copy")).clicked() {
                        shell.act(Action::SetStreamQuality(Some(*k)));
                    }
                }
            });
            ui.end_row();
        });
        hint(ui, "Copies are Opus, made by the server (and kept there). A lower quality downloads less; it applies from the next track.");
        hint(ui, "9 and 0 turn it down and up, m mutes, anywhere outside a text field.");

        section(ui, "Play order");
        play_order(ui, shell);

        section(ui, "Playback speed");
        playback_speed(ui, shell);

        section(ui, "Lyrics timing");
        self.lyrics_timing(ui, shell, player);

        section(ui, "Loudness normalization");
        loudness_normalization(ui, shell);

        section(ui, "Equalizer");
        self.equalizer(ui, shell);
    }

    fn equalizer(&mut self, ui: &mut egui::Ui, shell: &mut Shell) {
        use crate::playback::eq::{headroom_db, BANDS, RANGE_DB};
        let (mut enabled, mut gains) = (shell.settings.eq_enabled, shell.settings.eq_gains);
        let mut changed = false;
        ui.horizontal(|ui| {
            changed |= ui.checkbox(&mut enabled, "On").changed();
            if ui.add_enabled(gains != [0.0; 10], egui::Button::new("Flat")).clicked() {
                gains = [0.0; 10];
                changed = true;
            }
        });
        ui.add_space(6.0);
        ui.add_enabled_ui(enabled, |ui| {
            ui.horizontal(|ui| {
                for (gain, &hz) in gains.iter_mut().zip(&BANDS) {
                    ui.vertical(|ui| {
                        ui.set_width(52.0);
                        ui.vertical_centered(|ui| {
                            ui.label(RichText::new(format!("{:+.0}", *gain)).color(P.muted).small());
                            let slider = egui::Slider::new(gain, -RANGE_DB..=RANGE_DB).vertical().show_value(false);
                            if ui.add_sized([20.0, 140.0], slider).double_clicked() {
                                *gain = 0.0;
                            }
                            let name = if hz >= 1000.0 { format!("{}k", hz / 1000.0) } else { format!("{hz}") };
                            ui.label(RichText::new(name).color(P.faint).small());
                        });
                    });
                }
            });
        });
        if changed || (enabled, gains) != (shell.settings.eq_enabled, shell.settings.eq_gains) {
            shell.act(Action::SetEqualizer(enabled, gains));
        }
        let headroom = headroom_db(&gains);
        let note = if enabled && headroom < -0.05 { format!(" The sound is lowered by {:.0} dB to make room for the boosts, so they can't clip.", -headroom) } else { String::new() };
        hint(ui, &format!("Gain in dB per band (Hz); double-click a band to flatten it.{note}"));
    }
}

fn playback_speed(ui: &mut egui::Ui, shell: &mut Shell) {
    let (mut speed, mut preserve_pitch) = (shell.settings.playback_speed, shell.settings.playback_preserve_pitch);
    speed_controls(ui, &mut speed, &mut preserve_pitch, true);
    if (speed - shell.settings.playback_speed).abs() > 1e-4 || preserve_pitch != shell.settings.playback_preserve_pitch {
        shell.act(Action::SetPlaybackSpeed(speed, preserve_pitch));
    }
    hint(ui, "Slow down or speed up playback (0.5× to 2.0×). With pitch correction on, tempo changes without shifting pitch; off plays like tape or vinyl.");
}

/// Shared speed slider, preset chips, reset button, and pitch-correction toggle (used in
/// Settings → Sound and the player bar popup).
pub(super) fn speed_controls(ui: &mut egui::Ui, speed: &mut f32, preserve_pitch: &mut bool, wide: bool) {
    use crate::playback::speed::{DEFAULT_SPEED, MAX_SPEED, MIN_SPEED, PRESETS};
    ui.horizontal_wrapped(|ui| {
        for preset in PRESETS {
            let active = (*speed - preset).abs() < 0.005;
            if widgets::chip(ui, &format_speed(preset), active) {
                *speed = preset;
            }
        }
    });
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let slider = egui::Slider::new(speed, MIN_SPEED..=MAX_SPEED).step_by(0.05).show_value(false);
        let width = if wide { 240.0 } else { 180.0 };
        if ui.add_sized([width, 20.0], slider).double_clicked() {
            *speed = DEFAULT_SPEED;
        }
        ui.label(RichText::new(format_speed(*speed)).color(P.muted));
        if (*speed - DEFAULT_SPEED).abs() > 0.005 && ui.button("Reset").clicked() {
            *speed = DEFAULT_SPEED;
        }
    });
    ui.add_space(4.0);
    ui.checkbox(preserve_pitch, "Preserve pitch (pitch correction)");
}

pub(super) fn format_speed(speed: f32) -> String {
    let rounded = (speed * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < 0.005 {
        format!("{:.0}×", rounded)
    } else if (rounded * 10.0 - (rounded * 10.0).round()).abs() < 0.05 {
        format!("{:.1}×", rounded)
    } else {
        format!("{:.2}×", rounded)
    }
}

fn loudness_normalization(ui: &mut egui::Ui, shell: &mut Shell) {
    use acetate_core::playback::loudness::{DEFAULT_TARGET_LUFS, MAX_TARGET_LUFS, MIN_TARGET_LUFS};
    let mut enabled = shell.settings.loudness_enabled;
    let mut target = shell.settings.loudness_target_lufs;
    ui.horizontal(|ui| {
        ui.checkbox(&mut enabled, "On");
        ui.add_space(12.0);
        ui.add_enabled_ui(enabled, |ui| {
            ui.label(RichText::new("Target").color(P.muted));
            let slider = egui::Slider::new(&mut target, MIN_TARGET_LUFS..=MAX_TARGET_LUFS).step_by(0.5).show_value(false);
            ui.add_sized([180.0, 20.0], slider);
            ui.label(RichText::new(format!("{target:.1} LUFS")).color(P.muted));
            if (target - DEFAULT_TARGET_LUFS).abs() > 0.05 && ui.button("Default").clicked() {
                target = DEFAULT_TARGET_LUFS;
            }
        });
    });
    if (enabled, target) != (shell.settings.loudness_enabled, shell.settings.loudness_target_lufs) {
        shell.act(Action::SetLoudness(enabled, target));
    }
    hint(ui, "Evens out volume differences between tracks (ReplayGain) using integrated loudness, without clipping peaks.");
}

/// What happens at the end of a list, and how shuffle picks (repeat-one, `r`, and shuffle,
/// `z`, are switched on the player).
fn play_order(ui: &mut egui::Ui, shell: &mut Shell) {
    use acetate_core::playback::{ListEnd, ShuffleStyle};
    let mut order = shell.settings.play_order;
    egui::Grid::new("play-order").num_columns(2).spacing([24.0, 10.0]).show(ui, |ui| {
        ui.label(RichText::new("At the end of a list").color(P.muted));
        let ends = [
            (ListEnd::LoopUnlessSingle, "Start over; a single track stops"),
            (ListEnd::Loop, "Start over, even a single track"),
            (ListEnd::Stop, "Stop"),
        ];
        choice(ui, "list-end", &mut order.list_end, &ends);
        ui.end_row();

        ui.label(RichText::new("Shuffle").color(P.muted));
        let styles = [
            (ShuffleStyle::Rounds, "Every track once, then again"),
            (ShuffleStyle::Random, "Fully random: a track can come twice before another once"),
        ];
        choice(ui, "shuffle-style", &mut order.shuffle_style, &styles);
        ui.end_row();

        ui.label(RichText::new("Shuffled lists that start over").color(P.muted));
        let rounds = [(false, "A new order each time"), (true, "The same order each time")];
        ui.add_enabled_ui(order.shuffle_style == ShuffleStyle::Rounds && order.list_end != ListEnd::Stop, |ui| {
            choice(ui, "same-order", &mut order.same_order_each_round, &rounds);
        });
        ui.end_row();
    });
    hint(ui, "Looping the track that plays (r, or the player's loop button) comes first. Tracks queued by hand play once, before the list goes on.");
    if order != shell.settings.play_order {
        shell.act(Action::SetPlayOrder(order));
    }
}

/// Audio delay for synced lyrics (Bluetooth vs everything else, 0..=2000 ms), a switch for
/// which one is in use, and an interactive tap-to-beat calibrator.
impl SoundTab {
    fn lyrics_timing(&mut self, ui: &mut egui::Ui, shell: &mut Shell, player: &PlayerView) {
        let mut bluetooth = shell.settings.lyrics_bluetooth;
        let mut bluetooth_ms = shell.settings.lyrics_bluetooth_delay_ms;
        let mut other_ms = shell.settings.lyrics_other_delay_ms;
        let mut lead_in_ms = shell.settings.lyrics_lead_in_ms;
        let mut open_calibrator = false;
        egui::Grid::new("lyrics-timing").num_columns(2).spacing([24.0, 10.0]).show(ui, |ui| {
            ui.label(RichText::new("In use").color(P.muted));
            ui.horizontal(|ui| {
                if widgets::chip(ui, "Other", !bluetooth) {
                    bluetooth = false;
                }
                if widgets::chip(ui, "Bluetooth", bluetooth) {
                    bluetooth = true;
                }
                ui.add_space(8.0);
                if widgets::chip(ui, "Calibrate…", false) {
                    open_calibrator = true;
                }
            });
            ui.end_row();

            for (label, active, ms) in [("Bluetooth", bluetooth, &mut bluetooth_ms), ("Other", !bluetooth, &mut other_ms)] {
                ui.label(RichText::new(label).color(if active { P.text } else { P.muted }));
                ui.horizontal(|ui| {
                    delay_controls(ui, [240.0, 20.0], ms);
                });
                ui.end_row();
            }

            ui.label(RichText::new("Sync lead-in").color(P.muted));
            ui.horizontal(|ui| {
                use crate::settings::{DEFAULT_LYRICS_LEAD_IN_MS, MAX_LYRICS_LEAD_IN_MS};
                let mut secs = lead_in_ms as f32 / 1000.0;
                let max_secs = MAX_LYRICS_LEAD_IN_MS as f32 / 1000.0;
                let slider = egui::Slider::new(&mut secs, 0.0..=max_secs).step_by(0.1).show_value(false);
                let resp = ui.add_sized([240.0, 20.0], slider);
                if resp.double_clicked() {
                    lead_in_ms = DEFAULT_LYRICS_LEAD_IN_MS;
                } else if resp.changed() {
                    lead_in_ms = ((secs * 10.0).round() as u32 * 100).min(MAX_LYRICS_LEAD_IN_MS);
                }
                ui.label(RichText::new(format!("{:.1} s", lead_in_ms as f32 / 1000.0)).color(P.muted));
                if lead_in_ms != DEFAULT_LYRICS_LEAD_IN_MS && ui.button("Default").clicked() {
                    lead_in_ms = DEFAULT_LYRICS_LEAD_IN_MS;
                }
            });
            ui.end_row();
        });
        hint(
            ui,
            "How much the sound is delayed on its way to your ears: delays synced lyrics by this much so a line lights up as it is sung (and counts when timing lyrics too). Sync lead-in is how many playback seconds before a line g jumps in the lyrics sync editor.",
        );
        if (bluetooth, bluetooth_ms, other_ms) != (shell.settings.lyrics_bluetooth, shell.settings.lyrics_bluetooth_delay_ms, shell.settings.lyrics_other_delay_ms) {
            shell.act(Action::SetLyricsTiming { bluetooth, bluetooth_delay_ms: bluetooth_ms, other_delay_ms: other_ms });
        }
        if lead_in_ms != shell.settings.lyrics_lead_in_ms {
            shell.act(Action::SetLyricsLeadIn(lead_in_ms));
        }
        if open_calibrator && self.calibrator.is_none() {
            if player.playing && !player.paused {
                shell.act(Action::TogglePause);
            }
            self.calibrator = Some(Calibrator::open(shell));
        }
        if let Some(cal) = &mut self.calibrator
            && cal.show(shell, player)
        {
            self.calibrator = None;
        }
    }
}

/// Interactive audio-delay calibrator: plays `tick · tick · tick · ding · (rest)` and
/// measures how long after the 4th beat (`ding`) the listener taps.
struct Calibrator {
    session: Calibration,
    was: (bool, u32, u32),
    /// Up to the last 24 `(cycle, signed_delay_ms)` taps.
    taps: Vec<(i64, i64)>,
    last_tap_at: Option<std::time::Instant>,
    /// Off while tapping so the screen doesn't bias the ear; turn on afterwards to verify.
    preview_flash: bool,
}

impl Calibrator {
    fn open(shell: &Shell) -> Calibrator {
        let s = &shell.settings;
        Calibrator {
            session: shell.controller.start_calibration(),
            was: (s.lyrics_bluetooth, s.lyrics_bluetooth_delay_ms, s.lyrics_other_delay_ms),
            taps: Vec::new(),
            last_tap_at: None,
            preview_flash: false,
        }
    }

    fn record_tap(&mut self, position: Option<std::time::Duration>, delay_ms: &mut u32) {
        self.last_tap_at = Some(std::time::Instant::now());
        let Some(pos) = position else { return };
        let Some((cycle, raw)) = calibrate::tap_cycle_and_delay_ms(pos.as_millis() as i64) else { return };
        if let Some(last) = self.taps.last_mut().filter(|(c, _)| *c == cycle) {
            last.1 = raw;
        } else {
            if self.taps.len() >= 24 {
                self.taps.remove(0);
            }
            self.taps.push((cycle, raw));
        }
        let values: Vec<i64> = self.taps.iter().map(|(_, d)| *d).collect();
        if let Some(est) = calibrate::estimate_delay_ms(&values) {
            *delay_ms = est;
        }
    }

    /// Draws the calibration popup. True when closed.
    fn show(&mut self, shell: &mut Shell, player: &PlayerView) -> bool {
        shell.modal_open = true;
        let ctx = shell.ctx.clone();
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
        let position = self.session.position_now();

        let mut bluetooth = shell.settings.lyrics_bluetooth;
        let mut bluetooth_ms = shell.settings.lyrics_bluetooth_delay_ms;
        let mut other_ms = shell.settings.lyrics_other_delay_ms;
        let mut done = false;
        let mut cancelled = false;

        let closed = crate::ui::modal::show(&ctx, "lyrics-calibrate", "Calibrate lyrics timing", egui::Vec2::new(560.0, 480.0), |ui| {
            let active_ms = if bluetooth { &mut bluetooth_ms } else { &mut other_ms };

            // Keys (consumed before widgets so Space/Enter don't also click a focused button).
            if !ui.ctx().egui_wants_keyboard_input() {
                let take = |m: egui::Modifiers, k: egui::Key| ui.ctx().input_mut(|i| i.consume_key(m, k));
                if take(egui::Modifiers::NONE, egui::Key::Space) || take(egui::Modifiers::NONE, egui::Key::Enter) {
                    self.record_tap(position, active_ms);
                }
                if take(egui::Modifiers::SHIFT, egui::Key::ArrowLeft) {
                    *active_ms = active_ms.saturating_sub(10);
                } else if take(egui::Modifiers::NONE, egui::Key::ArrowLeft) {
                    *active_ms = active_ms.saturating_sub(1);
                }
                if take(egui::Modifiers::SHIFT, egui::Key::ArrowRight) {
                    *active_ms = (*active_ms + 10).min(MAX_DELAY_MS);
                } else if take(egui::Modifiers::NONE, egui::Key::ArrowRight) {
                    *active_ms = (*active_ms + 1).min(MAX_DELAY_MS);
                }
                if take(egui::Modifiers::NONE, egui::Key::R) {
                    self.taps.clear();
                    *active_ms = if bluetooth { self.was.1 } else { self.was.2 };
                }
                if take(egui::Modifiers::NONE, egui::Key::V) {
                    self.preview_flash = !self.preview_flash;
                }
            }

            let footer_h = 44.0;
            let mut switched_to = None;
            egui::ScrollArea::vertical()
                .id_salt("lyrics-calibrate-body")
                .max_height((ui.available_height() - footer_h).max(120.0))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Calibrating").color(P.muted));
                        if widgets::chip(ui, "Other", !bluetooth) && bluetooth {
                            switched_to = Some(false);
                        }
                        if widgets::chip(ui, "Bluetooth", bluetooth) && !bluetooth {
                            switched_to = Some(true);
                        }
                        if player.muted {
                            ui.label(RichText::new("· Muted").color(P.danger));
                            if ui.small_button("Unmute").clicked() {
                                shell.act(Action::ToggleMute);
                            }
                        } else if player.volume <= 0.01 {
                            ui.label(RichText::new("· Volume is 0 — turn it up to hear the beats").color(P.danger));
                        }
                    });
                    if let Some(to) = switched_to {
                        bluetooth = to;
                        self.taps.clear();
                    }
                    let active_ms = if bluetooth { &mut bluetooth_ms } else { &mut other_ms };

                    ui.add_space(6.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new("Listen to the four beats (tick · tick · tick · ding) and press Space on the 4th beat, without looking at the screen.")
                                .color(P.muted),
                        )
                        .wrap(),
                    );
                    ui.add_space(10.0);

                    egui::Frame::NONE
                        .fill(P.bg)
                        .corner_radius(10)
                        .stroke(egui::Stroke::new(1.0, P.line))
                        .inner_margin(egui::Margin::same(16))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical_centered(|ui| {
                                ui.label(RichText::new(format!("{} ms", *active_ms)).font(font(34.0, bold())).color(P.accent));
                                let values: Vec<i64> = self.taps.iter().map(|(_, d)| *d).collect();
                                let detail = match (position, values.len()) {
                                    (None, _) => "Starting the beat…".to_string(),
                                    (_, 0) => "Waiting for taps on the 4th beat…".to_string(),
                                    (_, 1) => format!("1 tap ({} ms) — tap a few more times to steady it", values[0].max(0)),
                                    (_, n) => {
                                        let last = values.last().copied().unwrap_or(0).max(0);
                                        let spread = calibrate::spread_ms(&values).unwrap_or(0);
                                        format!("from {n} taps · last {last} ms · ±{spread} ms")
                                    }
                                };
                                ui.label(RichText::new(detail).font(font(12.5, medium())).color(P.faint));
                            });
                            ui.add_space(12.0);
                            let flash = self
                                .last_tap_at
                                .map(|at| (1.0 - at.elapsed().as_secs_f32() / 0.16).clamp(0.0, 1.0))
                                .unwrap_or(0.0);
                            let fill = widgets::lerp(P.surface_hi, P.accent_soft, flash);
                            let stroke = egui::Stroke::new(1.0, widgets::lerp(P.line, P.accent, flash));
                            let button = egui::Button::new(RichText::new("Tap on the 4th beat  (Space / Enter)").font(font(14.5, semibold())).color(P.text))
                                .fill(fill)
                                .stroke(stroke)
                                .corner_radius(8);
                            if ui.add_sized([ui.available_width(), 46.0], button).clicked() {
                                self.record_tap(position, active_ms);
                            }
                        });

                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Fine-tune").color(P.muted));
                        delay_controls(ui, [180.0, 20.0], active_ms);
                        ui.label(RichText::new("← / →  ±1 ms  (Shift: ±10 ms)").color(P.faint).small());
                    });

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.preview_flash, "Show beat flash to check by eye  (v)");
                        if self.preview_flash {
                            ui.add_space(12.0);
                            let heard = position.map(|p| p.as_millis() as i64 - *active_ms as i64).and_then(calibrate::active_beat);
                            for i in 0..4 {
                                let lit = heard.filter(|(b, _)| *b == i).map_or(0.0, |(_, k)| k);
                                let radius = if i == 3 { 8.5 } else { 6.5 };
                                let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(22.0), egui::Sense::hover());
                                let target = if i == 3 { P.accent } else { P.text };
                                let fill = widgets::lerp(P.surface_hi, target, lit);
                                ui.painter().circle_filled(rect.center(), radius, fill);
                            }
                        }
                    });
                });

            let active_ms = if bluetooth { &mut bluetooth_ms } else { &mut other_ms };
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if widgets::primary_button(ui, "Done", true).clicked() {
                    done = true;
                }
                if ui.add_enabled(!self.taps.is_empty(), egui::Button::new("Reset taps  (r)")).clicked() {
                    self.taps.clear();
                    *active_ms = if bluetooth { self.was.1 } else { self.was.2 };
                }
                if ui.button("Cancel").clicked() {
                    cancelled = true;
                }
            });
        });

        if cancelled || (closed && !done) {
            let (bt, bt_ms, oth_ms) = self.was;
            shell.act(Action::SetLyricsTiming { bluetooth: bt, bluetooth_delay_ms: bt_ms, other_delay_ms: oth_ms });
            return true;
        }
        if (bluetooth, bluetooth_ms, other_ms) != (shell.settings.lyrics_bluetooth, shell.settings.lyrics_bluetooth_delay_ms, shell.settings.lyrics_other_delay_ms) {
            shell.act(Action::SetLyricsTiming { bluetooth, bluetooth_delay_ms: bluetooth_ms, other_delay_ms: other_ms });
        }
        done
    }
}

fn choice<T: PartialEq + Copy>(ui: &mut egui::Ui, id: &str, value: &mut T, options: &[(T, &str)]) {
    let shown = options.iter().find(|(v, _)| v == value).map_or("", |(_, name)| *name);
    egui::ComboBox::from_id_salt(id).selected_text(shown).width(320.0).show_ui(ui, |ui| {
        for (v, name) in options {
            ui.selectable_value(value, *v, *name);
        }
    });
}

/// Unstepped 1 ms slider + `DragValue` for a delay in `0..=MAX_DELAY_MS`. The slider works
/// on a local copy so it never rounds or touches `ms` while the `DragValue` is being typed
/// into.
fn delay_controls(ui: &mut egui::Ui, slider_size: [f32; 2], ms: &mut u32) -> egui::Response {
    let mut slider_ms = *ms;
    let slider_resp = ui
        .scope(|ui| {
            ui.spacing_mut().slider_width = slider_size[0];
            let slider = egui::Slider::new(&mut slider_ms, 0..=MAX_DELAY_MS).smart_aim(false).show_value(false);
            ui.add_sized(slider_size, slider)
        })
        .inner;
    if slider_resp.double_clicked() {
        *ms = 0;
    } else if slider_resp.changed() {
        *ms = slider_ms;
    }
    ui.add(egui::DragValue::new(ms).range(0..=MAX_DELAY_MS).speed(2).suffix(" ms"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn erasing_delay_field_and_typing_digits_keeps_every_digit() {
        for start in [0_u32, 300_u32] {
            let ctx = egui::Context::default();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(600.0, 200.0));
            let mut ms = start;
            let mut run = |events: Vec<egui::Event>| -> egui::Rect {
                let mut drag_rect = egui::Rect::NOTHING;
                let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
                let mut out = ctx.run_ui(input, |ui| {
                    ui.horizontal(|ui| {
                        drag_rect = delay_controls(ui, [240.0, 20.0], &mut ms).rect;
                    });
                });
                out.textures_delta.clear();
                drag_rect
            };
            let at = run(Vec::new()).center();
            let click = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
            let key = |k| egui::Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
            run(vec![egui::Event::PointerMoved(at)]);
            run(vec![click(true)]);
            run(vec![click(false)]);
            run(Vec::new());
            // Move caret to end and erase digit-by-digit until completely empty, then wait a frame
            // and type "2", "6", "3" across separate frames.
            run(vec![key(egui::Key::ArrowRight)]);
            for _ in 0..4 {
                run(vec![key(egui::Key::Backspace)]);
            }
            run(Vec::new());
            for ch in ["2", "6", "3"] {
                run(vec![egui::Event::Text(ch.into())]);
                run(Vec::new());
            }
            assert_eq!(ms, 263, "starting from {start}");
        }
    }
}
