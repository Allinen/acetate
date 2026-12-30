//! The sidebar: the logo, the sections (a highlight slides to the current one), the
//! playlists (Liked songs first, then yours, then others' public ones) and, at the
//! bottom, who's logged in and the library's state.

use eframe::egui::{self, Align2, Pos2, Rect, RichText, Sense, Vec2};

use crate::account::Release;
use crate::update::Progress;
use crate::ui::theme::{bold, font, medium, semibold, PALETTE as P};
use crate::ui::{widgets, Action, Page, Shell};

pub fn show(ui: &mut egui::Ui, shell: &mut Shell, page: Page, username: &str) {
    let ctx = ui.ctx().clone();
    ui.horizontal(|ui| {
        widgets::logo(ui, &shell.logo, 24.0);
        ui.label(RichText::new("acetate").font(font(20.0, bold())));
    });
    ui.add_space(26.0);

    let items = [
        ("Albums", "1", Page::Albums),
        ("Artists", "2", Page::Artists),
        ("Tracks", "3", Page::Tracks),
        ("Now playing", "4", Page::NowPlaying),
        ("Queue", "5", Page::Queue),
        ("Review", "6", Page::Review),
    ];
    // An album's page belongs to Albums, an artist's to Artists.
    let active = match page {
        Page::Albums | Page::Album(_) => Some(0),
        // Groupings are browsed from Artists.
        Page::Artists | Page::Artist(_) | Page::Groupings | Page::Grouping(_) => Some(1),
        Page::Tracks => Some(2),
        Page::NowPlaying => Some(3),
        Page::Queue => Some(4),
        Page::Review => Some(5),
        // Playlists are marked in their own list below.
        Page::Liked | Page::Playlist(_) | Page::Track(_) | Page::Settings | Page::Trash | Page::Changes | Page::Extra(_) | Page::Together => None,
    };
    let height = 36.0;
    let top = ui.cursor().top();
    let width = ui.available_width();
    // The highlight slides between sections. Coming back from a page without one (a
    // playlist, settings) it fades in where the section is, not slides from where it was.
    let shown = ctx.animate_bool_with_time(egui::Id::unique("sidebar-highlight-shown"), active.is_some(), 0.15);
    let last_y = egui::Id::unique("sidebar-highlight-y");
    let was_shown = egui::Id::unique("sidebar-highlight-was");
    let y = match active {
        Some(active) => {
            let came_back = !ctx.data(|d| d.get_temp::<bool>(was_shown)).unwrap_or(false);
            let time = if came_back { 0.0 } else { 0.22 };
            ctx.animate_value_with_time(egui::Id::unique("sidebar-highlight"), top + active as f32 * (height + 4.0), time)
        }
        None => ctx.data(|d| d.get_temp::<f32>(last_y)).unwrap_or(top),
    };
    ctx.data_mut(|d| d.insert_temp(was_shown, active.is_some()));
    ctx.data_mut(|d| d.insert_temp(last_y, y));
    if shown > 0.0 {
        let pill = Rect::from_min_size(Pos2::new(ui.cursor().left(), y), Vec2::new(width, height));
        ui.painter().rect_filled(pill, 8, P.surface_hi.gamma_multiply(shown));
        ui.painter().rect_filled(Rect::from_min_size(pill.min + Vec2::new(0.0, 9.0), Vec2::new(3.0, 18.0)), 2, P.accent.gamma_multiply(shown));
    }

    // Entries exactly `height + 4` apart, as the highlight assumes (egui's own spacing
    // between widgets is left out here).
    ui.spacing_mut().item_spacing.y = 0.0;
    for (n, (label, key, view)) in items.into_iter().enumerate() {
        let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
        let hover = ctx.animate_bool_with_time(response.id, response.hovered(), 0.12);
        let color = if Some(n) == active { P.text } else { widgets::lerp(P.muted, P.text, hover) };
        ui.painter().text(rect.left_center() + Vec2::new(16.0 + hover * 2.0, 0.0), Align2::LEFT_CENTER, label, font(14.0, medium()), color);
        ui.painter().text(rect.right_center() - Vec2::new(10.0, 0.0), Align2::RIGHT_CENTER, key, font(11.0, medium()), P.faint);
        if response.clicked() {
            shell.act(Action::Go(view));
        }
        ui.add_space(4.0);
    }
    ui.spacing_mut().item_spacing.y = 6.0;

    // Footer pinned at the bottom of the sidebar so its exact height is reserved before the
    // playlists scroll area takes the rest (preventing overlap on short viewports or when
    // status/update/offline notices grow).
    egui::Panel::bottom("sidebar-footer")
        .frame(egui::Frame::NONE)
        .show_separator_line(false)
        .show(ui, |ui| {
            ui.add_space(8.0);
            // The server can't be reached: since when, and a way to ask it now.
            if let acetate_core::api::Connection::Offline { since } = shell.connection {
                let how_long = since.elapsed().ok().and_then(|d| widgets::how_long(d.as_secs()));
                let text = match how_long {
                    Some(how_long) => format!("Offline for {how_long}"),
                    None => "Offline".to_string(),
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(text).color(P.danger).font(font(12.5, medium())))
                        .on_hover_text("The server can't be reached. What's kept here still plays; it's asked again now and then.");
                    // "Trying…" while the server is asked (a connection gives up after 4 s).
                    let id = egui::Id::unique("try-now");
                    let now = ui.ctx().input(|i| i.time);
                    let asked = ui.ctx().data(|d| d.get_temp::<f64>(id)).is_some_and(|at| now - at < 4.0);
                    let label = if asked { "Trying…" } else { "Try now" };
                    let response = widgets::chip_morph(ui, "try-now", label, asked).on_hover_cursor(egui::CursorIcon::PointingHand);
                    if response.clicked() && !asked {
                        shell.api.try_now();
                        ui.ctx().data_mut(|d| d.insert_temp(id, now));
                    }
                    if asked {
                        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
                    }
                });
                let waiting = match shell.outbox.as_ref().map_or(0, |o| o.len()) {
                    0 => None,
                    1 => Some("1 change waits to be sent".to_string()),
                    n => Some(format!("{n} changes wait to be sent")),
                };
                if let Some(waiting) = waiting {
                    ui.add(egui::Label::new(RichText::new(waiting).color(P.faint).small()).wrap())
                        .on_hover_text("Stars, ratings, plays and playlist additions made offline: sent when the server is back.");
                }
                ui.add_space(4.0);
                ui.ctx().request_repaint_after(std::time::Duration::from_secs(30));
            }
            // The server is on a newer release: the app is offered it (only ever forwards: an
            // older server isn't followed, see `update`).
            if let Some(server) = shell.account.server.clone() {
                match (server.release(), shell.update.progress()) {
                    (_, Progress::Done(version)) => {
                        ui.add(egui::Label::new(RichText::new(format!("Updated to {version}: restart to use it")).color(P.accent).font(font(12.5, medium()))).wrap());
                        ui.add_space(4.0);
                    }
                    (_, Progress::Downloading(..)) => {
                        ui.label(RichText::new("Downloading the update…").color(P.muted).font(font(12.5, medium())));
                        ui.add_space(4.0);
                    }
                    (_, Progress::Installing) => {
                        ui.label(RichText::new("Installing the update…").color(P.muted).font(font(12.5, medium())));
                        ui.add_space(4.0);
                    }
                    (Release::ServerNewer, progress) => {
                        if let Progress::Failed(err) = progress {
                            ui.add(egui::Label::new(RichText::new(format!("The update failed: {err}")).color(P.danger).small()).wrap());
                        }
                        ui.add(egui::Label::new(RichText::new(format!("Acetate {} is out on the server", server.version)).color(P.muted).small()).wrap());
                        if widgets::chip(ui, &format!("Update to {}", server.version), false) {
                            shell.update.start(shell.runtime.handle(), &server, &shell.waker);
                        }
                        ui.add_space(4.0);
                    }
                    (Release::ServerOlder, _) => {
                        if let Some(warning) = server.warning() {
                            ui.label(RichText::new("Server is older").color(P.danger).font(font(12.5, medium()))).on_hover_text(warning);
                            ui.add_space(4.0);
                        }
                    }
                    _ => {}
                }
            }
            let status = ui.add(egui::Label::new(RichText::new(shell.library_status()).color(P.faint).small()).wrap().sense(Sense::click()));
            if status.on_hover_text("F5: check for changes now").clicked() {
                shell.act(Action::RefreshLibrary);
            }
            ui.label(RichText::new(username).color(P.muted).font(font(13.0, medium())));
            // Two balanced rows of utility links that fit within the sidebar width (and wrap
            // cleanly if ever constrained).
            let link = || font(14.0, medium());
            ui.horizontal_wrapped(|ui| {
                let together = RichText::new("Together").font(link()).color(if page == Page::Together { P.text } else if shell.together.in_session() { P.accent } else { P.muted });
                if ui.add(egui::Button::new(together).frame(false)).on_hover_text("Listen along with others").clicked() {
                    shell.act(Action::Go(Page::Together));
                }
                let settings = RichText::new("Settings").font(link()).color(if page == Page::Settings { P.text } else { P.muted });
                if ui.add(egui::Button::new(settings).frame(false)).on_hover_text("Ctrl+,").clicked() {
                    shell.act(Action::Go(Page::Settings));
                }
                // Everyone's: playlists go there too.
                let trash = RichText::new("Trash").font(link()).color(if page == Page::Trash { P.text } else { P.muted });
                if ui.add(egui::Button::new(trash).frame(false)).clicked() {
                    shell.act(Action::Go(Page::Trash));
                }
            });
            ui.horizontal_wrapped(|ui| {
                if shell.account.can("view_history") {
                    let changes = RichText::new("Changes").font(link()).color(if page == Page::Changes { P.text } else { P.muted });
                    if ui.add(egui::Button::new(changes).frame(false)).on_hover_text("What was changed lately in the metadata").clicked() {
                        shell.act(Action::Go(Page::Changes));
                    }
                }
                if ui.add(egui::Button::new(RichText::new("Keys").font(link()).color(P.muted)).frame(false)).on_hover_text("?").clicked() {
                    shell.act(Action::ShowKeys);
                }
                if ui.add(egui::Button::new(RichText::new("Log out").font(link()).color(P.muted)).frame(false)).clicked() {
                    shell.act(Action::LogOut);
                }
            });
            if shell.account.can("edit_metadata") {
                ui.add_space(6.0);
                let label = if shell.edit_mode { "Edit mode" } else { "Listen mode" };
                let tip = if shell.edit_mode {
                    "Back to listening (e)"
                } else if shell.connection.is_offline() {
                    "Offline: editing needs the server"
                } else {
                    "Edit the library (e)"
                };
                if widgets::chip_morph(ui, "edit-mode", label, shell.edit_mode).on_hover_text(tip).clicked() {
                    shell.act(Action::ToggleEditMode);
                }
            }
        });

    // Playlists, between the sections and the bottom footer (scrolls when there are many or
    // when the window is very short, clipping cleanly above the footer).
    let avail = (ui.available_height() - 18.0).max(0.0);
    if avail >= 1.0 {
        ui.add_space(18.0);
        let catalog = shell.catalog.value.clone();
        let playlists: Vec<(uuid::Uuid, String, bool)> =
            shell.playlists.list(catalog.as_deref()).iter().map(|p| (p.id, p.name.clone(), p.mine)).collect();
        egui::ScrollArea::vertical()
            .id_salt("sidebar-playlists")
            .min_scrolled_height(0.0)
            .max_height(avail)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("PLAYLISTS").font(font(11.0, semibold())).color(P.faint));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let plus = ui.add(egui::Button::new(RichText::new("+").font(font(16.0, medium())).color(P.muted)).frame(false));
                        if plus.on_hover_text("New playlist").clicked() {
                            shell.act(Action::NewPlaylist);
                        }
                    });
                });
                ui.add_space(4.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                if playlist_item(ui, "Liked songs", true, page == Page::Liked, true, Some("7")) {
                    shell.act(Action::Go(Page::Liked));
                }
                for (id, name, mine) in playlists {
                    if playlist_item(ui, &name, mine, page == Page::Playlist(id), false, None) {
                        shell.act(Action::Go(Page::Playlist(id)));
                    }
                }
            });
    }
}

/// One playlist in the sidebar. `mine`: others' are shown dimmer. `liked`: with a star.
fn playlist_item(ui: &mut egui::Ui, name: &str, mine: bool, current: bool, liked: bool, key: Option<&str>) -> bool {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), Sense::click());
    let hover = ui.ctx().animate_bool_with_time(response.id, response.hovered(), 0.12);
    // Hover is a fainter pill, the current one a full pill (fading between).
    let on = ui.ctx().animate_bool_with_time(response.id.with("current"), current, 0.15);
    ui.painter().rect_filled(rect, 7, P.surface_hi.gamma_multiply((hover * 0.5).max(on)));
    let base = if mine { P.muted } else { P.faint };
    let color = if current { P.text } else { widgets::lerp(base, P.text, hover) };
    let mut left = rect.left() + 12.0;
    if liked {
        widgets::draw_star(ui.painter(), Pos2::new(left + 5.0, rect.center().y), 6.0, P.accent);
        left += 18.0;
    }
    // The key that goes there (Liked songs: 7), as the sections show theirs.
    let right = match key {
        Some(key) => {
            ui.painter().text(rect.right_center() - Vec2::new(10.0, 0.0), Align2::RIGHT_CENTER, key, font(11.0, medium()), P.faint);
            rect.right() - 26.0
        }
        None => rect.right() - 6.0,
    };
    widgets::text_in(ui.painter(), Rect::from_min_max(Pos2::new(left, rect.top()), Pos2::new(right, rect.bottom())), name, font(13.5, medium()), color);
    response.clicked()
}
