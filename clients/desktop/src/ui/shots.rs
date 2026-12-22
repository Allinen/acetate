//! Dev-only screenshot driver (for UI reviews): `ACETATE_SHOT=<dir>` makes the app save
//! PNGs of itself as it runs, and `ACETATE_SHOT_SCRIPT` walks it through pages and states.
//! Steps are separated by `;` or newlines, in order:
//!
//! - `wait:<seconds>` — pause (lets pages load, animations settle)
//! - `ready` — wait until the library has arrived (the catalog loads after logging in)
//! - `go:<page>` — `albums`, `artists`, `tracks`, `queue`, `liked`, `settings`, `review`,
//!   `trash`, `changes`, `groupings`, `now-playing`, `together`, or `album:<uuid>`,
//!   `artist:<uuid>`, `track:<uuid>`, `playlist:<uuid>`, `grouping:<uuid>`, `extra:<uuid>`
//! - `shot:<name>` — save `<dir>/<name>.png` (the run waits for the file to appear)
//! - `edit` — toggle edit mode
//! - `keys` — open the `?` overlay
//! - `palette` — open the command palette
//! - `quit` — close the app

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, ViewportCommand};
use uuid::Uuid;

use crate::ui::{Action, Page, Shell};

/// What the app itself carries out (the `?` overlay and the palette belong to `App`, not
/// the shell).
pub enum Effect {
    Keys,
    Palette,
}

pub struct Runner {
    dir: Option<PathBuf>,
    steps: Vec<Step>,
    next: usize,
    /// When the current step ends: a `wait:`'s time, or a shot's file appearing.
    until: Option<Instant>,
    /// The shot whose file is waited for, so it isn't taken again.
    pending: Option<PathBuf>,
}

#[derive(Clone, PartialEq)]
enum Step {
    Wait(Duration),
    Ready,
    Go(Page),
    Shot(PathBuf),
    Edit,
    Keys,
    Palette,
    Quit,
}

impl Runner {
    pub fn from_env() -> Runner {
        let dir = std::env::var("ACETATE_SHOT").ok().filter(|d| !d.is_empty()).map(PathBuf::from);
        let steps: Vec<Step> = std::env::var("ACETATE_SHOT_SCRIPT")
            .unwrap_or_default()
            .split([';', '\n'])
            .filter_map(|s| {
                let s = s.trim();
                if s.is_empty() {
                    None
                } else {
                    Some(parse_step(s, dir.as_deref().unwrap_or(Path::new("."))))
                }
            })
            .flatten()
            .collect();
        if !steps.is_empty() {
            eprintln!("shots: {} steps, dir {dir:?}", steps.len());
        }
        Runner { dir, steps, next: 0, until: None, pending: None }
    }

    /// Runs the script's next steps; the effects say what `App` should do itself. Does
    /// nothing when `ACETATE_SHOT` isn't set.
    ///
    /// Each step moves on at once; a step that needs time (a wait, a page settling, a
    /// shot's file appearing) sets `until`, and the next step runs when it passes.
    pub fn frame(&mut self, ctx: &egui::Context, shell: &mut Shell) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.dir.is_none() {
            return effects;
        }
        // Frames keep coming while the run is on (a wait's deadline alone is not enough:
        // under X11 it can be lost, and the run would stall).
        ctx.request_repaint();
        // While a step is waiting: a shot's file appearing ends it early; a wait runs its
        // course. (A shot whose file never comes moves on, rather than stalling the run.)
        if let Some(until) = self.until {
            let now = Instant::now();
            if let Some(path) = self.pending.take() {
                if path.exists() {
                    self.until = None;
                } else if until > now {
                    self.pending = Some(path);
                    ctx.request_repaint_after(until - now);
                    return effects;
                } else {
                    self.until = None;
                }
            } else if until > now {
                ctx.request_repaint_after(until - now);
                return effects;
            } else {
                self.until = None;
            }
        }
        // `ready`: wait for the catalog (it arrives from the server after logging in).
        if self.steps.get(self.next) == Some(&Step::Ready) && shell.catalog.value.is_none() {
            ctx.request_repaint_after(Duration::from_millis(200));
            return effects;
        }
        let Some(step) = self.steps.get(self.next).cloned() else { return effects };
        eprintln!("shots: running step {} of {}", self.next + 1, self.steps.len());
        self.next += 1;
        match step {
            Step::Wait(d) => self.until = Some(Instant::now() + d),
            Step::Ready => {}
            Step::Go(page) => {
                shell.act(Action::Go(page));
                // The page slides and fades in for 0.24 s (see `ui`); let it settle.
                self.until = Some(Instant::now() + Duration::from_millis(350));
            }
            Step::Shot(path) => {
                eprintln!("shots: asking for {path:?}");
                let dest = path.clone();
                ctx.request_screenshot(move |img| {
                    let [width, height] = img.size;
                    // Color32 is four bytes (RGBA), so the pixels are the bytes.
                    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(img.pixels.as_ptr().cast::<u8>(), img.pixels.len() * 4) };
                    let saved = image::save_buffer_with_format(&dest, bytes, width as u32, height as u32, image::ColorType::Rgba8, image::ImageFormat::Png);
                    eprintln!("shots: saved {dest:?} {width}x{height} {saved:?}");
                });
                self.pending = Some(path);
                self.until = Some(Instant::now() + Duration::from_secs(5));
            }
            Step::Edit => {
                shell.act(Action::ToggleEditMode);
                self.until = Some(Instant::now() + Duration::from_millis(400));
            }
            Step::Keys => effects.push(Effect::Keys),
            Step::Palette => effects.push(Effect::Palette),
            Step::Quit => ctx.send_viewport_cmd(ViewportCommand::Close),
        }
        effects
    }
}

fn parse_step(s: &str, dir: &Path) -> Option<Step> {
    let (kind, arg) = s.split_once(':').unwrap_or((s, ""));
    Some(match kind {
        "wait" => Step::Wait(Duration::from_secs_f32(arg.parse().ok()?)),
        "ready" => Step::Ready,
        "go" => Step::Go(parse_page(arg)?),
        "shot" => Step::Shot(dir.join(format!("{arg}.png"))),
        "edit" => Step::Edit,
        "keys" => Step::Keys,
        "palette" => Step::Palette,
        "quit" => Step::Quit,
        _ => return None,
    })
}

fn parse_page(s: &str) -> Option<Page> {
    let (kind, id) = s.split_once(':').unwrap_or((s, ""));
    let uuid = || Uuid::parse_str(id).ok();
    Some(match kind {
        "albums" => Page::Albums,
        "artists" => Page::Artists,
        "tracks" => Page::Tracks,
        "queue" => Page::Queue,
        "liked" => Page::Liked,
        "settings" => Page::Settings,
        "review" => Page::Review,
        "trash" => Page::Trash,
        "changes" => Page::Changes,
        "groupings" => Page::Groupings,
        "now-playing" => Page::NowPlaying,
        "together" => Page::Together,
        "album" => Page::Album(uuid()?),
        "artist" => Page::Artist(uuid()?),
        "track" => Page::Track(uuid()?),
        "playlist" => Page::Playlist(uuid()?),
        "grouping" => Page::Grouping(uuid()?),
        "extra" => Page::Extra(uuid()?),
        _ => return None,
    })
}