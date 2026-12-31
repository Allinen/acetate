//! Extras (vocals, stems, samples, clips, project files: not tracks) on a track's, album's,
//! artist's or grouping's page: each with its files (audio plays, anything can be saved), who sees
//! it, and a link to its own page. In edit mode: "Attach extra…" (a name, a kind, files
//! chosen, pasted or dropped; seen like the track it's attached to), linking one that's
//! there already, adding files, unlinking, taking one off (kept: "Taken off" brings it
//! back). See the server's `db::extras`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, RichText};
use uuid::Uuid;

use crate::catalog::model::Cover;
use crate::catalog::search::Part;
use crate::details::{Extra, ExtraFile};
use crate::playback::{AudioSource, QueueItem};
use crate::ui::edit::inline_search::{Choice, InlineSearch};
use crate::ui::theme::{font, medium, semibold, PALETTE as P};
use crate::ui::{thousands, widgets, Action, Page, Shell};

/// The kinds offered (any other can be typed).
/// The kinds of extra the library has (an admin adds them: Settings → Vocabulary).
/// Excludes `lost_song`, which has its own schema and Lost Songs workflow.
pub fn kinds(shell: &Shell) -> Vec<String> {
    shell
        .account
        .vocab
        .as_ref()
        .map(|v| v.extra_kinds.iter().filter(|k| k.as_str() != "lost_song").cloned().collect())
        .unwrap_or_default()
}

/// What extras are shown on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Owner {
    Track(Uuid),
    Album(Uuid),
    Artist(Uuid),
    Grouping(Uuid),
}

impl Owner {
    /// As the server names a link.
    pub fn link(self) -> serde_json::Value {
        match self {
            Owner::Track(id) => serde_json::json!({ "kind": "track", "id": id }),
            Owner::Album(id) => serde_json::json!({ "kind": "album", "id": id }),
            Owner::Artist(id) => serde_json::json!({ "kind": "artist", "id": id }),
            Owner::Grouping(id) => serde_json::json!({ "kind": "grouping", "id": id }),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Owner::Track(_) => "track",
            Owner::Album(_) => "album",
            Owner::Artist(_) => "artist",
            Owner::Grouping(_) => "grouping",
        }
    }

    /// Its details fetched again (its extras are in them).
    pub fn refresh(self, shell: &mut Shell) {
        match self {
            Owner::Track(id) => shell.track_details.refresh(id),
            Owner::Album(id) => shell.album_details.refresh(id),
            Owner::Artist(id) => shell.artist_details.refresh(id),
            Owner::Grouping(id) => shell.grouping_details.refresh(id),
        }
    }
}

/// Plays one of an extra's files (not counted as a play: it isn't a track). `sha256`: the
/// file's hash, if known (it plays from the mirror when it's there).
pub fn play_file(shell: &Shell, extra: &str, file: Uuid, sha256: Option<String>, name: &str, duration_ms: Option<i64>) {
    let item = QueueItem {
        track_id: file,
        file_id: file,
        source: AudioSource::Extra,
        title: extra.to_string(),
        artist: name.to_string(),
        album: None,
        duration_ms,
        cover: None,
        codec: None,
        sha256,
    };
    let controller = shell.controller.clone();
    shell.runtime.spawn(async move { controller.play(vec![item], 0).await });
}

/// Saves one of an extra's files where the user chooses (the system's save dialog).
/// `said`: what happened, when it's done.
pub fn save_file(shell: &Shell, file: Uuid, name: &str, said: &Arc<Mutex<Option<Result<String, String>>>>) {
    let (api, ctx, said, name) = (shell.api.clone(), shell.ctx.clone(), said.clone(), name.to_string());
    shell.runtime.spawn(async move {
        let Some(to) = rfd::AsyncFileDialog::new().set_file_name(&name).save_file().await else { return };
        let path = to.path().to_path_buf();
        let result = async {
            let response = api.stream_from(&format!("/api/extra-files/{file}/stream"), 0).await.map_err(|e| e.message)?;
            let bytes = response.bytes().await.map_err(|e| e.to_string())?;
            tokio::fs::write(&path, &bytes).await.map_err(|e| e.to_string())?;
            Ok(format!("Saved to {}", path.display()))
        }
        .await;
        *said.lock().unwrap() = Some(result);
        ctx.request_repaint();
    });
}

/// How many of their extras' images artist and track pages show (then "+N").
pub const STRIP_IMAGES: usize = 8;

/// The images in `extras` (not taken off), in order: each one to draw and its name.
pub fn images<'a>(extras: impl IntoIterator<Item = &'a Extra>) -> Vec<(Cover, String)> {
    extras
        .into_iter()
        .filter(|e| !e.hidden)
        .flat_map(|e| e.files.iter().filter(|f| !f.hidden && f.is_image()).filter_map(|f| Some((f.thumb()?, f.name.clone()))))
        .collect()
}

/// Opens the gallery over `images` at the one at `at`.
pub fn open_images(ui: &egui::Ui, shell: &mut Shell, images: &[(Cover, String)], at: usize) {
    shell.open_gallery(ui.ctx(), images.iter().map(|(c, name)| (c.key, name.clone())).collect(), at);
}

/// `images` as square thumbnails, `size` across, in rows; at most `max` (then "+N", which
/// opens the next). A click opens the gallery over all of them, there.
pub fn image_grid(ui: &mut egui::Ui, shell: &mut Shell, images: &[(Cover, String)], size: f32, max: Option<usize>) {
    let shown = max.map_or(images.len(), |m| m.min(images.len()));
    let mut open = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
        for (n, (cover, name)) in images[..shown].iter().enumerate() {
            let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::click());
            shell.cover(ui, Some(*cover), cover.id, rect, 4, 0.0);
            if response.on_hover_cursor(egui::CursorIcon::ZoomIn).on_hover_text(name).clicked() {
                open = Some(n);
            }
        }
        if shown < images.len() && ui.link(RichText::new(format!("+{}", images.len() - shown)).color(P.muted)).clicked() {
            open = Some(shown);
        }
    });
    if let Some(n) = open {
        open_images(ui, shell, images, n);
    }
}

/// A file's line: ▶ (audio), its thumbnail and "Watch" (video) or its thumbnail (an image,
/// a click shows it with the extra's others), its name, what it is, and "Save…".
pub fn file_line(ui: &mut egui::Ui, shell: &mut Shell, extra: &Extra, f: &ExtraFile, said: &Arc<Mutex<Option<Result<String, String>>>>) {
    ui.horizontal_wrapped(|ui| {
        if f.is_image() {
            let (rect, response) = ui.allocate_exact_size(egui::Vec2::new(54.0, 54.0), egui::Sense::click());
            shell.cover(ui, f.thumb(), f.id, rect, 4, 0.0);
            if response.on_hover_cursor(egui::CursorIcon::ZoomIn).clicked() {
                let all = images([extra]);
                let at = all.iter().position(|(c, _)| c.id == f.id).unwrap_or(0);
                open_images(ui, shell, &all, at);
            }
        } else if f.is_video() {
            let (rect, response) = ui.allocate_exact_size(egui::Vec2::new(96.0, 54.0), egui::Sense::click());
            shell.cover(ui, f.thumb(), f.id, rect, 4, 0.0);
            let watch = ui.button("▶ Watch").clicked();
            if watch || response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                shell.watch(f.id, &extra.name);
            }
        } else if (f.duration_ms.is_some() || f.codec.is_some()) && ui.small_button("▶").on_hover_text("Play it").clicked() {
            play_file(shell, &extra.name, f.id, f.sha256.clone(), &f.name, f.duration_ms);
        }
        // A folder's file: where it is in it, fainter.
        match f.name.rsplit_once('/') {
            Some((folder, file)) => {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.label(RichText::new(format!("{folder}/")).font(font(13.5, medium())).color(P.faint));
                    ui.label(RichText::new(file).font(font(13.5, medium())));
                });
            }
            None => {
                ui.label(RichText::new(&f.name).font(font(13.5, medium())));
            }
        }
        let mut facts = Vec::new();
        if let (Some(w), Some(h)) = (f.width, f.height) {
            let fps = f.frame_rate.map(|r| format!(" {r:.0} fps")).unwrap_or_default();
            facts.push(format!("{w}×{h}{fps}"));
        }
        if let Some(codec) = &f.video_codec {
            facts.push(codec.to_uppercase());
        }
        if let Some(codec) = &f.codec {
            facts.push(codec.to_uppercase());
        }
        if let (Some(rate), Some(depth)) = (f.sample_rate, f.bit_depth) {
            facts.push(format!("{} kHz {depth}-bit", rate as f32 / 1000.0));
        }
        if let Some(ms) = f.duration_ms {
            facts.push(widgets::length(Some(ms)));
        }
        facts.push(format!("{:.1} MB", f.size_bytes as f64 / 1_000_000.0));
        ui.label(RichText::new(facts.join(" · ")).color(P.faint).small());
        if ui.small_button("Save…").on_hover_text("Save a copy of the file").clicked() {
            save_file(shell, f.id, f.name.rsplit('/').next().unwrap_or(&f.name), said);
        }
    });
}

/// "Seen by everyone" or who sees it.
pub fn access_text(extra: &Extra) -> String {
    if !extra.is_restricted {
        return "seen by everyone".into();
    }
    let groups: Vec<&str> = extra.groups.iter().map(|g| g.name.as_str()).collect();
    if groups.is_empty() { "restricted: admins only".into() } else { format!("restricted: {}", groups.join(", ")) }
}

/// Who sees a new extra.
#[derive(Debug, Clone, PartialEq)]
enum Seen {
    /// Like the track it's attached to (the server's default).
    LikeTrack,
    Everyone,
    /// Admins and these groups.
    Groups(Vec<Uuid>),
}

/// A new extra being made here.
struct Attaching {
    name: String,
    kind: String,
    description: String,
    source: String,
    files: Vec<Given>,
    seen: Seen,
}

/// A file or folder given for a new extra, and its line in the form (worked out once).
struct Given {
    path: PathBuf,
    line: String,
}

impl Given {
    fn new(path: PathBuf) -> Given {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let mb = |bytes: u64| format!("{:.1} MB", bytes as f64 / 1_000_000.0);
        let line = if path.is_dir() {
            match crate::ui::files::expand(std::slice::from_ref(&path)) {
                Ok(files) => {
                    let bytes: u64 = files.iter().filter_map(|f| std::fs::metadata(&f.path).ok()).map(|m| m.len()).sum();
                    format!("{name}/  ·  {}, {}", files_text(files.len()), mb(bytes))
                }
                Err(err) => format!("{name}/  ·  can't be read ({err})"),
            }
        } else {
            let size = std::fs::metadata(&path).map(|m| mb(m.len())).unwrap_or_else(|_| "can't be read".into());
            format!("{name}  ·  {size}")
        };
        Given { path, line }
    }
}

/// A new extra's name when none is typed: the folder's, when one was given, else the first
/// file's (without its extension).
fn default_name(files: &[Given]) -> Option<String> {
    let first = &files.first()?.path;
    let name = if first.is_dir() { first.file_name() } else { first.file_stem() };
    name.map(|n| n.to_string_lossy().to_string())
}

/// A group, to choose who sees an extra.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GroupChoice {
    pub id: Uuid,
    pub name: String,
}

/// The groups (`GET /api/groups`, `manage_access`), asked once.
pub type Groups = Arc<Mutex<Option<Result<Vec<GroupChoice>, String>>>>;

pub fn ask_groups(shell: &Shell, into: &Groups) {
    if into.lock().unwrap().is_some() {
        return;
    }
    *into.lock().unwrap() = Some(Ok(Vec::new()));
    let (api, ctx, into) = (shell.api.clone(), shell.ctx.clone(), into.clone());
    shell.runtime.spawn(async move {
        let result = api.send_json::<Vec<GroupChoice>>(reqwest::Method::GET, "/api/groups", None).await.map_err(|e| e.message);
        *into.lock().unwrap() = Some(result);
        ctx.request_repaint();
    });
}

/// An extra's description and source, as a page shows them (links clickable).
pub fn about(ui: &mut egui::Ui, description: &str, source: &str, lines: Option<usize>) {
    if !source.trim().is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("From").color(P.faint).small());
            crate::ui::edit::notes::text_line(ui, source.trim());
        });
    }
    let all: Vec<&str> = description.lines().collect();
    let shown = lines.map(|n| n.min(all.len())).unwrap_or(all.len());
    for line in &all[..shown] {
        crate::ui::edit::notes::text_line(ui, line);
    }
    if shown < all.len() {
        ui.label(RichText::new("…").color(P.faint));
    }
}

#[derive(Default)]
pub struct ExtrasView {
    owner: Option<Owner>,
    attaching: Option<Attaching>,
    /// Linking one that's there (found by typing).
    linking: Option<InlineSearch>,
    /// Files chosen in the dialog: for the new extra, or (Some) for this one.
    chosen: Arc<Mutex<Vec<PathBuf>>>,
    chosen_for: Option<Uuid>,
    sending: bool,
    progress: Arc<AtomicUsize>,
    uploading: usize,
    answer: Arc<Mutex<Option<Result<String, String>>>>,
    groups: Groups,
    /// A file saved (or not): said, nothing else happens.
    saved: Arc<Mutex<Option<Result<String, String>>>>,
    result: Option<Result<String, String>>,
}

impl ExtrasView {
    /// Whether there's anything to show (outside edit mode: extras that aren't taken off).
    pub fn worth_showing(shell: &Shell, extras: &[Extra]) -> bool {
        (shell.edit_mode && shell.account.can("edit_metadata")) || extras.iter().any(|e| !e.hidden)
    }

    #[cfg(debug_assertions)]
    pub fn open_attach(&mut self, owner: Owner) {
        if self.owner != Some(owner) {
            *self = ExtrasView { owner: Some(owner), ..Default::default() };
        }
        if self.attaching.is_none() {
            self.attaching = Some(Attaching {
                name: String::new(),
                kind: "vocals".into(),
                description: String::new(),
                source: String::new(),
                files: Vec::new(),
                seen: Seen::LikeTrack,
            });
        }
    }

    #[cfg(debug_assertions)]
    pub fn close_attach(&mut self) {
        self.attaching = None;
        self.linking = None;
    }

    /// The extras linked to `owner`. `restricted`: the owner is (a new extra starts so).
    /// `take_files`: dropped or pasted files go to the extra being attached here.
    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, owner: Owner, extras: &[Extra], restricted: bool, take_files: bool) {
        if self.owner != Some(owner) {
            *self = ExtrasView { owner: Some(owner), ..Default::default() };
        }
        let answer = self.answer.lock().unwrap().take();
        if let Some(result) = answer {
            self.sending = false;
            if result.is_ok() {
                self.attaching = None;
            }
            owner.refresh(shell);
            shell.act(Action::RefreshLibrary);
            self.result = Some(result);
        }
        let saved = self.saved.lock().unwrap().take();
        if let Some(result) = saved {
            self.result = Some(result);
        }
        let can = shell.edit_mode && shell.account.can("edit_metadata");
        // Files for the extra being attached, or for one getting more.
        let chosen = std::mem::take(&mut *self.chosen.lock().unwrap());
        if !chosen.is_empty() {
            match (self.chosen_for.take(), self.attaching.as_mut()) {
                (Some(extra), _) => self.upload(shell, extra, chosen, "Files added."),
                (None, Some(a)) => a.files.extend(chosen.into_iter().map(Given::new)),
                (None, None) => {}
            }
        }
        if can && take_files && self.attaching.is_some() && !shell.palette_open && !shell.modal_open {
            // Everything given while the form is open is the new extra's, images and text
            // files too (the page's covers and notes leave them, see `extra_form_pass`).
            shell.extra_form_pass = Some(ui.ctx().cumulative_pass_nr());
            let given = crate::ui::files::given(ui.ctx());
            if let Some(a) = self.attaching.as_mut() {
                a.files.extend(given.into_iter().map(Given::new));
            }
        }

        let said = self.saved.clone();
        let mut take_off: Option<(Uuid, bool)> = None;
        let mut unlink: Option<Uuid> = None;
        let mut add_files: Option<Uuid> = None;
        for extra in extras.iter().filter(|e| !e.hidden) {
            egui::Frame::NONE.fill(P.surface).corner_radius(8).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                crate::ui::theme::on_surface(ui);
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    if widgets::link(ui, &extra.name, font(15.0, semibold()), P.text) {
                        shell.act(Action::Go(Page::Extra(extra.id)));
                    }
                    ui.label(RichText::new(&extra.kind).color(P.accent).small());
                    if extra.is_restricted {
                        ui.label(RichText::new(format!("· {}", access_text(extra))).color(P.muted).small());
                    }
                });
                about(ui, &extra.description, &extra.source, Some(3));
                let shown: Vec<&ExtraFile> = extra.files.iter().filter(|f| !f.hidden).collect();
                if shown.is_empty() {
                    ui.label(RichText::new("No files yet.").color(P.faint));
                }
                for f in shown {
                    file_line(ui, shell, extra, f, &said);
                }
                if can {
                    ui.horizontal_wrapped(|ui| {
                        if ui.small_button("Add files…").clicked() {
                            add_files = Some(extra.id);
                        }
                        let tip = "Only here: the extra stays, on its own page and wherever else it's linked (a track's single goes with it)";
                        if ui.small_button(format!("Not on this {}", owner.name())).on_hover_text(tip).clicked() {
                            unlink = Some(extra.id);
                        }
                        if ui.small_button("Take off everywhere").on_hover_text("Hidden from every page it's on (kept, not deleted: “Taken off” brings it back)").clicked() {
                            take_off = Some((extra.id, true));
                        }
                    });
                }
            });
            ui.add_space(6.0);
        }
        if let Some(extra) = add_files {
            self.chosen_for = Some(extra);
            crate::ui::files::choose(shell, "Files to add", ("Any file", &[]), true, &self.chosen);
        }
        if !can {
            self.result_line(ui);
            return;
        }

        // ---- Edit mode: attach a new one, link one that's there, what was taken off ----
        self.attach_form(ui, shell, owner, restricted);
        if self.linking.is_some() {
            shell.page_takes_back = true;
            if ui.ctx().input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                self.linking = None;
            }
        }
        if let Some(search) = self.linking.as_mut() {
            let catalog = shell.catalog.value.clone();
            let mut cancel_link = false;
            ui.horizontal(|ui| {
                if ui.small_button("Cancel").on_hover_text("Esc").clicked() {
                    cancel_link = true;
                }
            });
            let hit = search.show(ui, shell, catalog.as_deref(), egui::Id::unique("extras-link"), "an extra that's there: type its name", &[]);
            if cancel_link {
                self.linking = None;
            } else if let (Some((Choice::Hit(i), _)), Some(c)) = (hit, catalog.as_deref())
                && let Some(e) = c.extras.get(i as usize)
            {
                let body = serde_json::json!({ "link": owner.link() });
                self.linking = None;
                self.send(shell, format!("/api/extras/{}/links", e.id), body, format!("Linked “{}”.", e.name));
            }
        }
        ui.horizontal_wrapped(|ui| {
            if self.attaching.is_none() && ui.button("Attach extra…").on_hover_text("Vocals, stems, a sample…: files that aren't a track").clicked() {
                self.attaching = Some(Attaching {
                    name: String::new(),
                    kind: "vocals".into(),
                    description: String::new(),
                    source: String::new(),
                    files: Vec::new(),
                    seen: Seen::LikeTrack,
                });
            }
            if self.linking.is_none() && ui.button("Link an existing extra…").clicked() {
                self.linking = Some(InlineSearch::new(Part::Extras));
            }
        });
        let hidden: Vec<&Extra> = extras.iter().filter(|e| e.hidden).collect();
        if !hidden.is_empty() {
            let salt = ("extras-hidden", owner.link().to_string());
            let title = format!("Taken off ({})", hidden.len());
            let _header = egui::CollapsingHeader::new(RichText::new(&title).color(P.muted)).id_salt(salt).show(ui, |ui| {
                for e in hidden {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&e.name).color(P.muted));
                        if ui.small_button("Bring back").clicked() {
                            take_off = Some((e.id, false));
                        }
                    });
                }
            });
            #[cfg(debug_assertions)]
            crate::ui::shots::register_collapsing_id(ui, _header.header_response.id, "extras-hidden", &title);
        }
        if let Some((extra, hidden)) = take_off {
            let text = if hidden { "Taken off (kept: “Taken off” brings it back)." } else { "Brought back." };
            self.send(shell, format!("/api/extras/{extra}/hidden"), serde_json::json!({ "hidden": hidden }), text.into());
        }
        if let Some(extra) = unlink {
            self.send(shell, format!("/api/extras/{extra}/links"), serde_json::json!({ "link": owner.link(), "undo": true }), "Unlinked.".into());
        }
        self.result_line(ui);
    }

    fn result_line(&self, ui: &mut egui::Ui) {
        if self.sending && self.uploading > 0 {
            ui.label(RichText::new(format!("Uploading {} of {}…", self.progress.load(Ordering::Relaxed) + 1, self.uploading)).color(P.muted));
        }
        match &self.result {
            Some(Ok(text)) => {
                ui.label(RichText::new(text.as_str()).color(P.accent));
            }
            Some(Err(err)) => {
                ui.label(RichText::new(err.as_str()).color(P.danger));
            }
            None => {}
        }
    }

    /// "Attach extra…": its name, kind, files, and who'll see it.
    fn attach_form(&mut self, ui: &mut egui::Ui, shell: &mut Shell, owner: Owner, restricted: bool) {
        let Some(a) = self.attaching.as_mut() else { return };
        let mut make = false;
        let mut cancel = false;
        let mut choose = false;
        let mut choose_folder = false;
        egui::Frame::NONE.fill(P.surface).corner_radius(8).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
            crate::ui::theme::on_surface(ui);
            ui.label(RichText::new("A new extra").font(font(14.0, semibold())));
            ui.horizontal(|ui| {
                ui.label("Name");
                let hint = default_name(&a.files).unwrap_or_else(|| "e.g. “Glass Harbor (vocals)”".into());
                ui.add(egui::TextEdit::singleline(&mut a.name).hint_text(hint).desired_width(360.0));
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("Kind");
                for k in &kinds(shell) {
                    if widgets::chip(ui, k, a.kind == *k) {
                        a.kind = k.to_string();
                    }
                }
                ui.add(egui::TextEdit::singleline(&mut a.kind).desired_width(120.0));
            });
            ui.horizontal_wrapped(|ui| {
                choose = ui.button("Choose files…").clicked();
                choose_folder = ui.button("Choose a folder…").clicked();
                ui.label(RichText::new("or paste copied files (Ctrl+V), or drop files or a folder on the window").color(P.faint).small());
            });
            let mut drop_file = None;
            for (n, f) in a.files.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(&f.line);
                    if ui.small_button("×").clicked() {
                        drop_file = Some(n);
                    }
                });
            }
            if let Some(n) = drop_file {
                a.files.remove(n);
            }
            ui.add(egui::TextEdit::multiline(&mut a.description).hint_text("Description (optional)").desired_rows(2).desired_width(f32::INFINITY));
            ui.add(egui::TextEdit::singleline(&mut a.source).hint_text("Source (optional): a link, or where it came from").desired_width(f32::INFINITY));
            // Who sees it: decided before it's made (nothing to leak in between).
            let like = if restricted { format!("like this {} (restricted to its groups)", owner.name()) } else { format!("like this {} (everyone)", owner.name()) };
            if shell.account.can("manage_access") {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Seen by");
                    if widgets::chip(ui, &like, a.seen == Seen::LikeTrack) {
                        a.seen = Seen::LikeTrack;
                    }
                    if widgets::chip(ui, "everyone", a.seen == Seen::Everyone) {
                        a.seen = Seen::Everyone;
                    }
                    if widgets::chip(ui, "only some groups…", matches!(a.seen, Seen::Groups(_))) && !matches!(a.seen, Seen::Groups(_)) {
                        a.seen = Seen::Groups(Vec::new());
                        ask_groups(shell, &self.groups);
                    }
                });
                if let Seen::Groups(chosen) = &mut a.seen {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("admins, and").color(P.faint));
                        match &*self.groups.lock().unwrap() {
                            Some(Ok(all)) if all.is_empty() => {
                                ui.label(RichText::new("loading the groups…").color(P.muted));
                            }
                            Some(Ok(all)) => {
                                for g in all.iter().filter(|g| g.name != "admin") {
                                    let on = chosen.contains(&g.id);
                                    if widgets::chip(ui, &g.name, on) {
                                        if on {
                                            chosen.retain(|x| *x != g.id);
                                        } else {
                                            chosen.push(g.id);
                                        }
                                    }
                                }
                            }
                            Some(Err(err)) => {
                                ui.label(RichText::new(err.as_str()).color(P.danger));
                            }
                            None => {}
                        }
                    });
                }
            } else {
                ui.label(RichText::new(format!("Seen {like}.")).color(P.muted).small());
            }
            ui.horizontal(|ui| {
                let name_ok = !a.name.trim().is_empty() || !a.files.is_empty();
                make = ui.add_enabled(!self.sending && name_ok, egui::Button::new("Attach")).clicked();
                cancel = ui.add_enabled(!self.sending, egui::Button::new("Cancel")).clicked();
            });
        });
        ui.add_space(8.0);
        if choose {
            self.chosen_for = None;
            crate::ui::files::choose(shell, "Files for the extra", ("Any file", &[]), true, &self.chosen);
        }
        if choose_folder {
            self.chosen_for = None;
            crate::ui::files::choose_folder(shell, "A folder for the extra (its files, with their folders)", &self.chosen);
        }
        if cancel {
            self.attaching = None;
        }
        if make && let Some(a) = self.attaching.as_ref() {
            let name = if a.name.trim().is_empty() { default_name(&a.files).unwrap_or_default() } else { a.name.trim().to_string() };
            let mut body = serde_json::json!({
                "name": name, "kind": a.kind.trim(), "links": [owner.link()],
                "description": a.description.trim(), "source": a.source.trim(),
            });
            match &a.seen {
                Seen::LikeTrack => {}
                Seen::Everyone => body["access"] = serde_json::json!({ "restricted": false }),
                Seen::Groups(groups) => body["access"] = serde_json::json!({ "restricted": true, "groups": groups }),
            }
            let given: Vec<PathBuf> = a.files.iter().map(|f| f.path.clone()).collect();
            let files = match crate::ui::files::expand(&given) {
                Ok(files) => files,
                Err(err) => {
                    self.result = Some(Err(format!("Couldn't read the folder: {err}")));
                    return;
                }
            };
            self.sending = true;
            self.result = None;
            self.uploading = files.len();
            self.progress.store(0, Ordering::Relaxed);
            let (api, ctx, answer, progress) = (shell.api.clone(), shell.ctx.clone(), self.answer.clone(), self.progress.clone());
            shell.runtime.spawn(async move {
                let result = async {
                    let made: serde_json::Value = api.send_json(reqwest::Method::POST, "/api/extras", Some(body)).await.map_err(|e| e.message)?;
                    let id = made["id"].as_str().unwrap_or_default().to_string();
                    upload_all(&api, &id, &files, &progress, &ctx, |_| format!("Attached “{name}”.")).await
                }
                .await;
                *answer.lock().unwrap() = Some(result);
                ctx.request_repaint();
            });
        }
    }

    /// More files for an extra there already.
    fn upload(&mut self, shell: &Shell, extra: Uuid, given: Vec<PathBuf>, text: &str) {
        let files = match crate::ui::files::expand(&given) {
            Ok(files) => files,
            Err(err) => {
                self.result = Some(Err(format!("Couldn't read the folder: {err}")));
                return;
            }
        };
        self.sending = true;
        self.result = None;
        self.uploading = files.len();
        self.progress.store(0, Ordering::Relaxed);
        let (api, ctx, answer, progress, text) = (shell.api.clone(), shell.ctx.clone(), self.answer.clone(), self.progress.clone(), text.to_string());
        shell.runtime.spawn(async move {
            let result = upload_all(&api, &extra.to_string(), &files, &progress, &ctx, |_| text).await;
            *answer.lock().unwrap() = Some(result);
            ctx.request_repaint();
        });
    }

    fn send(&mut self, shell: &Shell, path: String, body: serde_json::Value, text: String) {
        self.sending = true;
        self.result = None;
        self.uploading = 0;
        let (api, ctx, answer) = (shell.api.clone(), shell.ctx.clone(), self.answer.clone());
        shell.runtime.spawn(async move {
            let result = api.send_json::<serde_json::Value>(reqwest::Method::POST, &path, Some(body)).await.map(|_| text).map_err(|e| e.message);
            *answer.lock().unwrap() = Some(result);
            ctx.request_repaint();
        });
    }
}

/// Uploads files to an extra, one after another (a big one in chunks, see `Api::upload`),
/// each under its name (a folder's: its path in it, see `files::expand`). Returns `done`
/// (given how many were added) and the files left out: ones an extra has already (the same
/// bytes).
pub async fn upload_all(api: &crate::api::Api, extra: &str, files: &[crate::ui::files::Named], progress: &AtomicUsize, ctx: &egui::Context, done: impl FnOnce(usize) -> String) -> Result<String, String> {
    let mut left_out = Vec::new();
    for (n, crate::ui::files::Named { path, name }) in files.iter().enumerate() {
        let bytes = tokio::fs::read(path).await.map_err(|e| format!("Couldn't read “{name}”: {e}"))?;
        let answer: serde_json::Value = api.upload(&format!("/api/extras/{extra}/files"), bytes, name).await.map_err(|e| format!("“{name}”: {}", e.message))?;
        for already in answer["already"].as_array().into_iter().flatten() {
            let taken_off = if already["hidden"].as_bool() == Some(true) { " (taken off)" } else { "" };
            left_out.push(format!("“{name}” (the extra “{}”{taken_off} has it already)", already["name"].as_str().unwrap_or("?")));
        }
        progress.store(n + 1, Ordering::Relaxed);
        ctx.request_repaint();
    }
    let done = done(files.len() - left_out.len());
    if left_out.is_empty() {
        return Ok(done);
    }
    Ok(format!("{done} Left out {}.", left_out.join(", ")))
}

/// How many files, in words.
pub fn files_text(n: usize) -> String {
    if n == 1 { "1 file".into() } else { format!("{} files", thousands(n)) }
}

// ---- Merging extras (`POST /api/extras/{id}/merge`) ----

#[derive(Debug, Clone, serde::Deserialize)]
pub struct Named {
    pub name: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct Linked {
    pub title: String,
}

/// What merging one extra in does (previewed first).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct MergedExtra {
    pub name: String,
    pub files_moved: Vec<Named>,
    pub files_duplicate: Vec<Named>,
    pub links_moved: Vec<Linked>,
    pub links_duplicate: Vec<Linked>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct MergeReport {
    pub merged: Vec<MergedExtra>,
}

impl MergeReport {
    /// One line for each extra: what moves, what stays.
    pub fn show(&self, ui: &mut egui::Ui) {
        for r in &self.merged {
            let names = |files: &[Named]| files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", ");
            let mut line = format!("“{}”: {} move here", r.name, files_text(r.files_moved.len()));
            if !r.files_moved.is_empty() {
                line += &format!(" ({})", names(&r.files_moved));
            }
            if !r.files_duplicate.is_empty() {
                line += &format!("; {} already here (the same file, kept once), left on the old one ({})", r.files_duplicate.len(), names(&r.files_duplicate));
            }
            if !r.links_moved.is_empty() {
                line += &format!("; belongs to {} too", r.links_moved.iter().map(|l| l.title.as_str()).collect::<Vec<_>>().join(", "));
            }
            if !r.links_duplicate.is_empty() {
                line += &format!("; {} link(s) here already", r.links_duplicate.len());
            }
            ui.label(RichText::new(line).color(P.muted));
        }
    }
}

/// Asks the server to merge `sources` into `into` (`preview`: only say what would happen).
pub async fn merge_request(api: &crate::api::Api, into: Uuid, sources: &[Uuid], preview: bool) -> Result<MergeReport, String> {
    let body = serde_json::json!({ "sources": sources, "preview": preview });
    api.send_json::<MergeReport>(reqwest::Method::POST, &format!("/api/extras/{into}/merge"), Some(body)).await.map_err(|e| e.message)
}
