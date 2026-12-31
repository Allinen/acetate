//! Settings, in tabs (`h`/`l` or the arrows move between them): Sound; This computer (the
//! downloads, the library kept here, memory); Appearance (the color theme); Account; and for admins the Server (what it
//! stores), the Mirror of its files and the Vocabulary; for those who manage users, Users;
//! General. Each tab is its own file.

use eframe::egui::{self, RichText};

use super::settings_account::AccountTab;
use super::settings_appearance::AppearanceTab;
use super::settings_computer::ComputerTab;
use super::settings_general::GeneralTab;
use super::settings_health::HealthTab;
use super::settings_mirror::MirrorSection;
use super::settings_server::ServerTab;
use super::settings_sound::SoundTab;
use super::settings_users::UsersTab;
use super::settings_vocabulary::VocabularyTab;
use crate::playback::PlayerView;
use crate::ui::theme::{bold, font, medium, PALETTE as P};
use crate::ui::{widgets, Shell};

#[derive(Clone, Copy, PartialEq, Default)]
enum Tab {
    #[default]
    Sound,
    Computer,
    Appearance,
    Account,
    /// Admins.
    Server,
    /// Admins.
    Mirror,
    /// Admins.
    Vocabulary,
    /// Admins.
    Health,
    /// Those who manage users.
    Users,
    General,
}

impl Tab {
    const ALL: [Tab; 10] = [Tab::Sound, Tab::Computer, Tab::Appearance, Tab::Account, Tab::Server, Tab::Mirror, Tab::Vocabulary, Tab::Health, Tab::Users, Tab::General];

    fn name(self) -> &'static str {
        match self {
            Tab::Sound => "Sound",
            Tab::Computer => "This computer",
            Tab::Appearance => "Appearance",
            Tab::Account => "Account",
            Tab::Server => "Server",
            Tab::Mirror => "Mirror",
            Tab::Vocabulary => "Vocabulary",
            Tab::Health => "Health",
            Tab::Users => "Users",
            Tab::General => "General",
        }
    }

    fn admin_only(self) -> bool {
        matches!(self, Tab::Server | Tab::Mirror | Tab::Vocabulary | Tab::Health)
    }
}

#[derive(Default)]
pub struct SettingsPage {
    /// The tab shown (kept while the app runs).
    tab: Tab,
    sound: SoundTab,
    computer: ComputerTab,
    appearance: AppearanceTab,
    account: AccountTab,
    server: ServerTab,
    /// The mirror, and moving the folder everything's kept in (shown in This computer).
    mirror: MirrorSection,
    vocabulary: VocabularyTab,
    users: UsersTab,
    health: HealthTab,
    general: GeneralTab,
}

pub fn size(bytes: i64) -> String {
    acetate_core::format::bytes(bytes.max(0) as u64)
}

impl SettingsPage {
    pub fn opened(&mut self, shell: &Shell) {
        self.mirror.opened(shell);
        self.sound.opened(shell);
        self.computer.opened(shell);
        self.general.opened(shell);
        self.account.opened(shell);
        if shell.account.can("manage_users") {
            self.users.opened(shell);
        }
        if shell.account.can("admin") {
            self.vocabulary.opened(shell);
            self.health.opened(shell);
            self.server.opened(shell);
        }
    }

    #[cfg(debug_assertions)]
    pub fn tab_name(&self) -> &'static str {
        self.tab.name()
    }

    #[cfg(debug_assertions)]
    pub fn tab_names(&self, shell: &Shell) -> Vec<(&'static str, bool, bool)> {
        let admin = shell.account.can("admin");
        let manager = shell.account.can("manage_users");
        Tab::ALL
            .into_iter()
            .map(|t| {
                let visible = if t == Tab::Users { manager } else { admin || !t.admin_only() };
                (t.name(), visible, t == self.tab)
            })
            .collect()
    }

    #[cfg(debug_assertions)]
    pub fn open_calibrator(&mut self, shell: &mut Shell) {
        self.tab = Tab::Sound;
        self.sound.open_calibrator(shell);
    }

    #[cfg(debug_assertions)]
    pub fn close_calibrator(&mut self) {
        self.sound.close_calibrator();
    }

    #[cfg(debug_assertions)]
    pub fn set_tab(&mut self, name: &str) -> Result<&'static str, String> {
        let want = name.trim().to_ascii_lowercase();
        let tab = Tab::ALL
            .into_iter()
            .find(|t| t.name().to_ascii_lowercase() == want)
            .or_else(|| Tab::ALL.into_iter().find(|t| t.name().to_ascii_lowercase().contains(&want)))
            .ok_or_else(|| format!("unknown settings tab '{name}'"))?;
        self.tab = tab;
        Ok(tab.name())
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, player: &PlayerView) {
        let admin = shell.account.can("admin");
        let manager = shell.account.can("manage_users");
        let tabs: Vec<Tab> = Tab::ALL.into_iter().filter(|t| if *t == Tab::Users { manager } else { admin || !t.admin_only() }).collect();
        if !tabs.contains(&self.tab) {
            self.tab = Tab::Sound;
        }
        // Outside text fields (there the letters are for the text) and open popups.
        if !ui.ctx().egui_wants_keyboard_input() && !shell.modal_was_open {
            let key = |k: egui::Key| ui.ctx().input(|i| i.key_pressed(k) && i.modifiers.is_none());
            let at = tabs.iter().position(|&t| t == self.tab).unwrap_or(0);
            if (key(egui::Key::ArrowLeft) || key(egui::Key::H)) && at > 0 {
                self.tab = tabs[at - 1];
            } else if (key(egui::Key::ArrowRight) || key(egui::Key::L)) && at + 1 < tabs.len() {
                self.tab = tabs[at + 1];
            }
        }
        if self.tab != Tab::Sound {
            self.sound.close_calibrator();
        }

        ui.label(RichText::new("Settings").font(font(30.0, bold())));
        ui.add_space(12.0);
        ui.horizontal_wrapped(|ui| {
            for &tab in &tabs {
                if widgets::chip(ui, tab.name(), tab == self.tab) {
                    self.tab = tab;
                }
            }
        });
        ui.add_space(4.0);
        // The tab's page fades in when switched to.
        ui.multiply_opacity(widgets::appear(ui.ctx(), egui::Id::unique(("settings-tab", self.tab.name())), 0.12));
        egui::ScrollArea::vertical().id_salt(self.tab.name()).auto_shrink([false, false]).show(ui, |ui| match self.tab {
            Tab::Sound => self.sound.show(ui, shell, player),
            Tab::Computer => self.computer.show(ui, shell, &mut self.mirror),
            Tab::Appearance => self.appearance.show(ui, shell),
            Tab::Account => self.account.show(ui, shell),
            Tab::Server if shell.connection.is_offline() => super::offline(ui, "The server's settings"),
            Tab::Server => self.server.show(ui, shell),
            Tab::Mirror => self.mirror.show(ui, shell),
            Tab::Vocabulary if shell.connection.is_offline() => super::offline(ui, "The vocabulary"),
            Tab::Vocabulary => self.vocabulary.show(ui, shell),
            Tab::Health if shell.connection.is_offline() => super::offline(ui, "The health checks"),
            Tab::Health => self.health.show(ui, shell),
            Tab::Users if shell.connection.is_offline() => super::offline(ui, "The users"),
            Tab::Users => self.users.show(ui, shell),
            Tab::General => self.general.show(ui, shell),
        });
    }
}

pub fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(18.0);
    ui.label(RichText::new(title).font(font(18.0, bold())));
    ui.add_space(8.0);
}

pub fn hint(ui: &mut egui::Ui, text: &str) {
    ui.add_space(4.0);
    ui.label(RichText::new(text).font(font(12.5, medium())).color(P.faint));
}
