//! Dev-only screenshot and UI control harness (compiled only with `debug_assertions`).
//!
//! Two ways to drive the app without OS-level screenshots or synthetic global input:
//!
//! 1. **Control socket** (Unix): `ACETATE_CONTROL=<socket_path>` starts a local JSON-lines
//!    server. Send one JSON object per line, get one JSON response line back. Use
//!    `scripts/ui-shot.py` to talk to it safely against the local demo/dev database.
//! 2. **One-shot script**: `ACETATE_SHOT=<dir>` and `ACETATE_SHOT_SCRIPT=<steps>` walks the
//!    app through pages and states, saves PNGs, and exits when done. Steps are separated
//!    by `;` or newlines: `wait:<s`, `ready`, `go:<page>`, `shot:<name>`, `edit`, `keys`,
//!    `palette`, `quit`.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, Event, Key, Modifiers, MouseWheelUnit, PointerButton, Pos2, Vec2, ViewportCommand};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::ui::theme;
use crate::ui::views::palette::Mode as PaletteMode;
use crate::ui::views::Pages;
use crate::ui::{Action, Page, Shell};

/// What `Runner` needs from `App` on each frame.
pub struct HarnessState<'a> {
    pub shell: &'a mut Shell,
    pub pages: &'a mut Pages,
    pub page: Page,
    pub keys_open: &'a mut bool,
}

struct ControlReq {
    cmd: Value,
    reply: Sender<Value>,
}

/// An active wait before replying to a control request (or advancing a one-shot script).
enum Wait {
    Until {
        deadline: Instant,
        reply: Option<Sender<Value>>,
        result: Value,
    },
    Shot {
        path: PathBuf,
        deadline: Instant,
        reply: Option<Sender<Value>>,
        saved: std::sync::Arc<std::sync::Mutex<Option<Result<(usize, usize), String>>>>,
    },
    Ready {
        deadline: Instant,
        reply: Option<Sender<Value>>,
    },
}

/// Queued synthetic egui input events, drained in `raw_input_hook`.
struct PendingInput {
    events: Vec<Event>,
    /// Delay by this many frames before injecting (e.g., key release on the frame after press).
    frames_left: u8,
}

pub struct Runner {
    dir: Option<PathBuf>,
    steps: Vec<ScriptStep>,
    next: usize,
    #[cfg(unix)]
    socket_path: Option<PathBuf>,
    control_rx: Option<Receiver<ControlReq>>,
    wait: Option<Wait>,
    pending_inputs: Vec<PendingInput>,
}

#[derive(Clone, PartialEq)]
enum ScriptStep {
    Wait(Duration),
    Ready,
    Go(String),
    Shot(PathBuf),
    Edit,
    Keys,
    Palette,
    Quit,
}

impl Runner {
    pub fn from_env() -> Runner {
        let dir = std::env::var("ACETATE_SHOT").ok().filter(|d| !d.is_empty()).map(PathBuf::from);
        let steps: Vec<ScriptStep> = std::env::var("ACETATE_SHOT_SCRIPT")
            .unwrap_or_default()
            .split([';', '\n'])
            .filter_map(|s| {
                let s = s.trim();
                if s.is_empty() {
                    None
                } else {
                    parse_script_step(s, dir.as_deref().unwrap_or(Path::new(".")))
                }
            })
            .collect();
        if !steps.is_empty() {
            eprintln!("shots: {} script steps, dir {dir:?}", steps.len());
        }

        #[cfg(unix)]
        let (socket_path, control_rx) = start_control_socket();
        #[cfg(not(unix))]
        let control_rx: Option<Receiver<ControlReq>> = None;

        Runner {
            dir,
            steps,
            next: 0,
            #[cfg(unix)]
            socket_path,
            control_rx,
            wait: None,
            pending_inputs: Vec::new(),
        }
    }

    /// True when either one-shot script mode or the control socket is active.
    pub fn active(&self) -> bool {
        self.dir.is_some() || self.control_rx.is_some()
    }

    /// Injects any queued egui input events before a frame runs.
    pub fn raw_input_hook(&mut self, raw_input: &mut egui::RawInput) {
        if self.pending_inputs.is_empty() {
            return;
        }
        let mut keep = Vec::new();
        for mut item in std::mem::take(&mut self.pending_inputs) {
            if item.frames_left == 0 {
                raw_input.events.extend(item.events);
            } else {
                item.frames_left -= 1;
                keep.push(item);
            }
        }
        self.pending_inputs = keep;
    }

    /// Processes waiting conditions, control socket requests, and one-shot script steps.
    pub fn frame(&mut self, ctx: &egui::Context, state: &mut HarnessState<'_>) {
        if !self.active() {
            return;
        }

        // Keep frames coming while a wait or queued input is in flight (under X11 a single
        // `request_repaint_after` can occasionally be dropped).
        if self.wait.is_some() || !self.pending_inputs.is_empty() {
            ctx.request_repaint();
        }

        // 1. Advance any active wait condition.
        if let Some(wait) = self.wait.take() {
            let now = Instant::now();
            match wait {
                Wait::Until { deadline, reply, result } => {
                    if now < deadline {
                        self.wait = Some(Wait::Until { deadline, reply, result });
                        ctx.request_repaint_after(deadline - now);
                        return;
                    }
                    if let Some(reply) = reply {
                        let _ = reply.send(result);
                    }
                }
                Wait::Shot { path, deadline, reply, saved } => {
                    let done = saved.lock().unwrap().take();
                    if let Some(res) = done {
                        let resp = match res {
                            Ok((width, height)) => json!({
                                "ok": true,
                                "path": path.to_string_lossy(),
                                "width": width,
                                "height": height,
                            }),
                            Err(err) => json!({ "ok": false, "error": err }),
                        };
                        if let Some(reply) = reply {
                            let _ = reply.send(resp);
                        }
                    } else if now < deadline {
                        self.wait = Some(Wait::Shot { path, deadline, reply, saved });
                        ctx.request_repaint_after(Duration::from_millis(50));
                        return;
                    } else if let Some(reply) = reply {
                        let _ = reply.send(json!({ "ok": false, "error": "screenshot timed out" }));
                    }
                }
                Wait::Ready { deadline, reply } => {
                    if state.shell.catalog.value.is_some() {
                        if let Some(reply) = reply {
                            let _ = reply.send(json!({ "ok": true, "ready": true }));
                        }
                    } else if now < deadline {
                        self.wait = Some(Wait::Ready { deadline, reply });
                        ctx.request_repaint_after(Duration::from_millis(150));
                        return;
                    } else if let Some(reply) = reply {
                        let _ = reply.send(json!({ "ok": false, "error": "timed out waiting for catalog" }));
                    }
                }
            }
        }

        // 2. Handle one control socket request per frame (if any).
        if let Some(req) = self.control_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            let (resp, wait) = self.exec_cmd(ctx, state, &req.cmd, Some(req.reply.clone()));
            if let Some(wait) = wait {
                self.wait = Some(wait);
                ctx.request_repaint();
            } else if let Some(resp) = resp {
                let _ = req.reply.send(resp);
            }
            return;
        }

        // 3. Otherwise, advance the one-shot script (if `ACETATE_SHOT` is set).
        if self.dir.is_some() {
            let Some(step) = self.steps.get(self.next).cloned() else { return };
            eprintln!("shots: running step {} of {}", self.next + 1, self.steps.len());
            self.next += 1;
            ctx.request_repaint();
            let cmd = match step {
                ScriptStep::Wait(d) => json!({ "cmd": "wait", "ms": d.as_millis() as u64 }),
                ScriptStep::Ready => json!({ "cmd": "ready" }),
                ScriptStep::Go(page) => json!({ "cmd": "go", "page": page }),
                ScriptStep::Shot(path) => json!({ "cmd": "shot", "path": path.to_string_lossy() }),
                ScriptStep::Edit => json!({ "cmd": "edit" }),
                ScriptStep::Keys => json!({ "cmd": "keys" }),
                ScriptStep::Palette => json!({ "cmd": "palette" }),
                ScriptStep::Quit => json!({ "cmd": "quit" }),
            };
            let (_resp, wait) = self.exec_cmd(ctx, state, &cmd, None);
            self.wait = wait;
        }
    }

    fn exec_cmd(
        &mut self,
        ctx: &egui::Context,
        state: &mut HarnessState<'_>,
        cmd: &Value,
        reply: Option<Sender<Value>>,
    ) -> (Option<Value>, Option<Wait>) {
        let name = cmd.get("cmd").and_then(Value::as_str).unwrap_or("");
        match name {
            "state" => (Some(build_state(ctx, state)), None),
            "list" => (Some(build_list(state.shell, cmd)), None),
            "go" => {
                let Some(target) = cmd.get("page").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'page'" })), None);
                };
                match resolve_page(state.shell, target) {
                    Ok((page, label)) => {
                        state.shell.act(Action::Go(page));
                        let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(350);
                        let res = json!({ "ok": true, "page": format_page(page), "label": label });
                        let wait = Wait::Until {
                            deadline: Instant::now() + Duration::from_millis(wait_ms),
                            reply,
                            result: res,
                        };
                        (None, Some(wait))
                    }
                    Err(err) => (Some(json!({ "ok": false, "error": err })), None),
                }
            }
            "back" => {
                state.shell.act(Action::Back);
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(350);
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: json!({ "ok": true }) }))
            }
            "forward" => {
                state.shell.act(Action::Forward);
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(350);
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: json!({ "ok": true }) }))
            }
            "tab" => {
                let Some(tab_name) = cmd.get("name").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'name'" })), None);
                };
                match state.pages.settings.set_tab(tab_name) {
                    Ok(chosen) => {
                        let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(180);
                        let res = json!({ "ok": true, "tab": chosen });
                        (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: res }))
                    }
                    Err(err) => (Some(json!({ "ok": false, "error": err })), None),
                }
            }
            "edit" => {
                let desired = cmd.get("on").and_then(Value::as_bool);
                match desired {
                    Some(on) if state.shell.edit_mode != on => state.shell.act(Action::ToggleEditMode),
                    None => state.shell.act(Action::ToggleEditMode),
                    Some(_) => {}
                }
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(250);
                let next_mode = desired.unwrap_or(!state.shell.edit_mode);
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: json!({ "ok": true, "edit_mode": next_mode }) }))
            }
            "keys" => {
                let next = cmd.get("open").and_then(Value::as_bool).unwrap_or(!*state.keys_open);
                *state.keys_open = next;
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(120), reply, result: json!({ "ok": true, "keys_open": next }) }))
            }
            "palette" => {
                let currently = state.pages.palette.is_open();
                let next = cmd.get("open").and_then(Value::as_bool).unwrap_or(!currently);
                if next {
                    if !currently {
                        state.pages.palette.open(ctx, PaletteMode::Search);
                    }
                    if let Some(q) = cmd.get("query").and_then(Value::as_str) {
                        state.pages.palette.set_query(q.to_string());
                    }
                } else {
                    state.pages.palette.close();
                }
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(if cmd.get("query").is_some() { 250 } else { 120 });
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: json!({ "ok": true, "palette_open": next }) }))
            }
            "messages" => {
                let next = cmd.get("open").and_then(Value::as_bool).unwrap_or(!state.shell.messages.open);
                state.shell.messages.open = next;
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(120), reply, result: json!({ "ok": true, "messages_open": next }) }))
            }
            "theme" => {
                let Some(theme_name) = cmd.get("name").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'name'" })), None);
                };
                let found = theme::find(theme_name, &state.shell.settings.custom_themes);
                state.shell.settings.theme = theme_name.to_string();
                theme::set_palette(ctx, found.into());
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(150);
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: json!({ "ok": true, "theme": theme_name }) }))
            }
            "resize" => {
                let Some(w) = cmd.get("width").and_then(Value::as_f64) else {
                    return (Some(json!({ "ok": false, "error": "missing 'width'" })), None);
                };
                let Some(h) = cmd.get("height").and_then(Value::as_f64) else {
                    return (Some(json!({ "ok": false, "error": "missing 'height'" })), None);
                };
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(w as f32, h as f32)));
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(250);
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: json!({ "ok": true, "width": w, "height": h }) }))
            }
            "scroll" => {
                let dx = cmd.get("dx").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let dy = cmd.get("dy").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let rect = ctx.content_rect();
                let x = cmd.get("x").and_then(Value::as_f64).unwrap_or((rect.center().x) as f64) as f32;
                let y = cmd.get("y").and_then(Value::as_f64).unwrap_or((rect.center().y) as f64) as f32;
                self.pending_inputs.push(PendingInput {
                    events: vec![
                        Event::PointerMoved(Pos2::new(x, y)),
                        Event::MouseWheel {
                            unit: MouseWheelUnit::Point,
                            delta: Vec2::new(dx, dy),
                            phase: egui::TouchPhase::Move,
                            source: egui::MouseWheelSource::Wheel,
                            modifiers: Modifiers::NONE,
                        },
                    ],
                    frames_left: 0,
                });
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(180);
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: json!({ "ok": true }) }))
            }
            "click" => {
                let Some(x) = cmd.get("x").and_then(Value::as_f64) else {
                    return (Some(json!({ "ok": false, "error": "missing 'x'" })), None);
                };
                let Some(y) = cmd.get("y").and_then(Value::as_f64) else {
                    return (Some(json!({ "ok": false, "error": "missing 'y'" })), None);
                };
                let button = match cmd.get("button").and_then(Value::as_str).unwrap_or("left") {
                    "right" => PointerButton::Secondary,
                    "middle" => PointerButton::Middle,
                    _ => PointerButton::Primary,
                };
                let pos = Pos2::new(x as f32, y as f32);
                self.pending_inputs.push(PendingInput {
                    events: vec![
                        Event::PointerMoved(pos),
                        Event::PointerButton { pos, button, pressed: true, modifiers: Modifiers::NONE },
                    ],
                    frames_left: 0,
                });
                self.pending_inputs.push(PendingInput {
                    events: vec![Event::PointerButton { pos, button, pressed: false, modifiers: Modifiers::NONE }],
                    frames_left: 1,
                });
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(200);
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: json!({ "ok": true }) }))
            }
            "key" => {
                let Some(key_name) = cmd.get("key").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'key'" })), None);
                };
                let Some(key) = Key::from_name(key_name).or_else(|| parse_key_alias(key_name)) else {
                    return (Some(json!({ "ok": false, "error": format!("unknown key '{key_name}'") })), None);
                };
                let modifiers = Modifiers {
                    alt: cmd.get("alt").and_then(Value::as_bool).unwrap_or(false),
                    ctrl: cmd.get("ctrl").and_then(Value::as_bool).unwrap_or(false),
                    shift: cmd.get("shift").and_then(Value::as_bool).unwrap_or(false),
                    mac_cmd: false,
                    command: cmd.get("ctrl").and_then(Value::as_bool).unwrap_or(false),
                };
                self.pending_inputs.push(PendingInput {
                    events: vec![Event::Key { key, physical_key: Some(key), pressed: true, repeat: false, modifiers }],
                    frames_left: 0,
                });
                self.pending_inputs.push(PendingInput {
                    events: vec![Event::Key { key, physical_key: Some(key), pressed: false, repeat: false, modifiers }],
                    frames_left: 1,
                });
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(180);
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: json!({ "ok": true, "key": key_name }) }))
            }
            "type" => {
                let Some(text) = cmd.get("text").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'text'" })), None);
                };
                self.pending_inputs.push(PendingInput {
                    events: vec![Event::Text(text.to_string())],
                    frames_left: 0,
                });
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(180);
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: json!({ "ok": true }) }))
            }
            "action" => {
                let Some(action_name) = cmd.get("name").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'name'" })), None);
                };
                let action = match action_name {
                    "refresh" => Action::RefreshLibrary,
                    "pause" => Action::TogglePause,
                    "next" => Action::Next,
                    "previous" => Action::Previous,
                    "mute" => Action::ToggleMute,
                    "repeat" => Action::ToggleRepeat,
                    "shuffle" => Action::ToggleShuffle,
                    other => return (Some(json!({ "ok": false, "error": format!("unknown action '{other}'") })), None),
                };
                state.shell.act(action);
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(180);
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(wait_ms), reply, result: json!({ "ok": true, "action": action_name }) }))
            }
            "wait" => {
                let ms = cmd.get("ms").and_then(Value::as_u64).unwrap_or(300);
                (None, Some(Wait::Until { deadline: Instant::now() + Duration::from_millis(ms), reply, result: json!({ "ok": true }) }))
            }
            "ready" => {
                let timeout_ms = cmd.get("timeout_ms").and_then(Value::as_u64).unwrap_or(30_000);
                if state.shell.catalog.value.is_some() {
                    (Some(json!({ "ok": true, "ready": true })), None)
                } else {
                    (None, Some(Wait::Ready { deadline: Instant::now() + Duration::from_millis(timeout_ms), reply }))
                }
            }
            "shot" => {
                let Some(raw_path) = cmd.get("path").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'path'" })), None);
                };
                let path = PathBuf::from(raw_path);
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    if let Err(err) = std::fs::create_dir_all(parent) {
                        return (Some(json!({ "ok": false, "error": format!("mkdir {}: {err}", parent.display()) })), None);
                    }
                }
                eprintln!("shots: asking for {path:?}");
                let dest = path.clone();
                let saved = std::sync::Arc::new(std::sync::Mutex::new(None));
                let slot = saved.clone();
                ctx.request_screenshot(move |img| {
                    let [width, height] = img.size;
                    // Color32 is four bytes (RGBA), so the pixels are the bytes.
                    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(img.pixels.as_ptr().cast::<u8>(), img.pixels.len() * 4) };
                    let res = image::save_buffer_with_format(&dest, bytes, width as u32, height as u32, image::ColorType::Rgba8, image::ImageFormat::Png);
                    eprintln!("shots: saved {dest:?} {width}x{height} {res:?}");
                    *slot.lock().unwrap() = Some(match res {
                        Ok(()) => Ok((width, height)),
                        Err(e) => Err(e.to_string()),
                    });
                });
                (None, Some(Wait::Shot { path, deadline: Instant::now() + Duration::from_secs(5), reply, saved }))
            }
            "quit" => {
                ctx.send_viewport_cmd(ViewportCommand::Close);
                (Some(json!({ "ok": true })), None)
            }
            other => (Some(json!({ "ok": false, "error": format!("unknown cmd '{other}'") })), None),
        }
    }
}

#[cfg(unix)]
impl Drop for Runner {
    fn drop(&mut self) {
        if let Some(path) = self.socket_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
fn start_control_socket() -> (Option<PathBuf>, Option<Receiver<ControlReq>>) {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let Some(path) = std::env::var("ACETATE_CONTROL").ok().filter(|p| !p.is_empty()).map(PathBuf::from) else {
        return (None, None);
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(err) => {
            eprintln!("shots: failed to bind control socket {}: {err}", path.display());
            return (None, None);
        }
    };
    eprintln!("shots: control socket listening at {}", path.display());
    let (tx, rx) = mpsc::channel::<ControlReq>();
    std::thread::Builder::new()
        .name("acetate-control".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let Ok(mut writer) = stream.try_clone() else { continue };
                let reader = BufReader::new(stream);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let cmd: Value = match serde_json::from_str(trimmed) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = writeln!(writer, "{}", json!({ "ok": false, "error": format!("invalid json: {err}") }));
                            continue;
                        }
                    };
                    let (rtx, rrx) = mpsc::channel();
                    if tx.send(ControlReq { cmd, reply: rtx }).is_err() {
                        return;
                    }
                    let resp = rrx.recv_timeout(Duration::from_secs(35)).unwrap_or_else(|_| json!({ "ok": false, "error": "app did not respond" }));
                    if writeln!(writer, "{resp}").is_err() {
                        break;
                    }
                }
            }
        })
        .ok();
    (Some(path), Some(rx))
}

fn build_state(ctx: &egui::Context, state: &HarnessState<'_>) -> Value {
    let rect = ctx.content_rect();
    let catalog = state.shell.catalog.value.as_deref();
    let counts = catalog.map(|c| {
        json!({
            "albums": c.album_count(),
            "artists": c.artists.len(),
            "tracks": c.track_count(),
            "playlists": state.shell.playlists.list(Some(c)).len(),
            "groupings": c.groupings.len(),
            "extras": c.extras.len(),
        })
    });
    let page_title = catalog.and_then(|c| match state.page {
        Page::Album(id) => c.album(id).map(|a| a.title().to_string()),
        Page::Artist(id) => c.artist(id).map(|a| a.label()),
        Page::Track(id) => c.track(id).map(|t| t.title().to_string()),
        Page::Playlist(id) => state.shell.playlists.list(Some(c)).into_iter().find(|p| p.id == id).map(|p| p.name.clone()),
        Page::Grouping(id) => c.grouping(id).map(|g| g.name.clone()),
        Page::Extra(id) => c.extras.iter().find(|e| e.id == id).map(|e| e.name.clone()),
        _ => None,
    });
    json!({
        "ok": true,
        "logged_in": state.shell.api.session().is_some(),
        "catalog_ready": catalog.is_some(),
        "page": format_page(state.page),
        "page_title": page_title,
        "edit_mode": state.shell.edit_mode,
        "keys_open": *state.keys_open,
        "palette_open": state.pages.palette.is_open(),
        "messages_open": state.shell.messages.open,
        "modal_open": state.shell.modal_was_open,
        "settings_tab": state.pages.settings.tab_name(),
        "theme": state.shell.settings.theme,
        "viewport": [rect.width(), rect.height()],
        "counts": counts,
    })
}

fn build_list(shell: &Shell, cmd: &Value) -> Value {
    let Some(cat) = shell.catalog.value.as_deref() else {
        return json!({ "ok": false, "error": "catalog not loaded yet" });
    };
    let kind = cmd.get("kind").and_then(Value::as_str).unwrap_or("");
    let query = cmd.get("query").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
    let limit = cmd.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
    let matches = |s: &str| query.is_empty() || s.to_ascii_lowercase().contains(&query);

    let items: Vec<Value> = match kind {
        "albums" => cat
            .albums()
            .filter(|a| matches(a.title()) || matches(a.artist_display()))
            .take(limit)
            .map(|a| json!({ "id": a.id(), "title": a.title(), "artist": a.artist_display(), "tracks": a.track_count() }))
            .collect(),
        "artists" => cat
            .artists
            .iter()
            .filter(|a| matches(&a.name) || matches(&a.disambiguation))
            .take(limit)
            .map(|a| json!({ "id": a.id, "name": a.label(), "albums": a.album_count, "tracks": a.track_count }))
            .collect(),
        "tracks" => cat
            .tracks()
            .filter(|t| matches(t.title()) || matches(t.artist_display()))
            .take(limit)
            .map(|t| json!({ "id": t.id(), "title": t.title(), "artist": t.artist_display() }))
            .collect(),
        "playlists" => shell
            .playlists
            .list(Some(cat))
            .into_iter()
            .filter(|p| matches(&p.name))
            .take(limit)
            .map(|p| json!({ "id": p.id, "name": p.name, "entries": p.entries }))
            .collect(),
        "groupings" => cat
            .groupings
            .iter()
            .filter(|g| matches(&g.name) || matches(&g.kind))
            .take(limit)
            .map(|g| json!({ "id": g.id, "name": g.name, "kind": g.kind }))
            .collect(),
        "extras" => cat
            .extras
            .iter()
            .filter(|e| matches(&e.name) || matches(&e.kind))
            .take(limit)
            .map(|e| json!({ "id": e.id, "name": e.name, "kind": e.kind }))
            .collect(),
        other => return json!({ "ok": false, "error": format!("unknown list kind '{other}'") }),
    };
    json!({ "ok": true, "kind": kind, "items": items })
}

fn resolve_page(shell: &Shell, s: &str) -> Result<(Page, String), String> {
    let (kind, arg) = s.split_once(':').unwrap_or((s, ""));
    let fixed = match kind {
        "albums" => Some(Page::Albums),
        "artists" => Some(Page::Artists),
        "tracks" => Some(Page::Tracks),
        "queue" => Some(Page::Queue),
        "liked" => Some(Page::Liked),
        "settings" => Some(Page::Settings),
        "review" => Some(Page::Review),
        "trash" => Some(Page::Trash),
        "changes" => Some(Page::Changes),
        "groupings" => Some(Page::Groupings),
        "now-playing" | "playing" => Some(Page::NowPlaying),
        "together" => Some(Page::Together),
        _ => None,
    };
    if let Some(page) = fixed {
        return Ok((page, kind.to_string()));
    }
    if arg.is_empty() {
        return Err(format!("unknown page '{s}'"));
    }
    let uuid = Uuid::parse_str(arg).ok();
    let index = arg.parse::<usize>().ok();
    let q = arg.to_ascii_lowercase();
    let cat = shell.catalog.value.as_deref();

    match kind {
        "album" => {
            if let Some(id) = uuid {
                let label = cat.and_then(|c| c.album(id)).map(|a| a.title().to_string()).unwrap_or_else(|| id.to_string());
                return Ok((Page::Album(id), label));
            }
            let c = cat.ok_or("catalog not loaded yet")?;
            let album = if let Some(i) = index {
                c.albums().nth(i)
            } else {
                c.albums().find(|a| a.title().to_ascii_lowercase().contains(&q) || a.artist_display().to_ascii_lowercase().contains(&q))
            }
            .ok_or_else(|| format!("no album matching '{arg}'"))?;
            Ok((Page::Album(album.id()), album.title().to_string()))
        }
        "artist" => {
            if let Some(id) = uuid {
                let label = cat.and_then(|c| c.artist(id)).map(|a| a.label()).unwrap_or_else(|| id.to_string());
                return Ok((Page::Artist(id), label));
            }
            let c = cat.ok_or("catalog not loaded yet")?;
            let artist = if let Some(i) = index {
                c.artists.get(i)
            } else {
                c.artists.iter().find(|a| a.name.to_ascii_lowercase().contains(&q))
            }
            .ok_or_else(|| format!("no artist matching '{arg}'"))?;
            Ok((Page::Artist(artist.id), artist.label()))
        }
        "track" => {
            if let Some(id) = uuid {
                let label = cat.and_then(|c| c.track(id)).map(|t| t.title().to_string()).unwrap_or_else(|| id.to_string());
                return Ok((Page::Track(id), label));
            }
            let c = cat.ok_or("catalog not loaded yet")?;
            let track = if let Some(i) = index {
                c.tracks().nth(i)
            } else {
                c.tracks().find(|t| t.title().to_ascii_lowercase().contains(&q) || t.artist_display().to_ascii_lowercase().contains(&q))
            }
            .ok_or_else(|| format!("no track matching '{arg}'"))?;
            Ok((Page::Track(track.id()), track.title().to_string()))
        }
        "playlist" => {
            if let Some(id) = uuid {
                let label = shell.playlists.list(cat).into_iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_else(|| id.to_string());
                return Ok((Page::Playlist(id), label));
            }
            let list = shell.playlists.list(cat);
            let p = if let Some(i) = index {
                list.get(i)
            } else {
                list.iter().find(|p| p.name.to_ascii_lowercase().contains(&q))
            }
            .ok_or_else(|| format!("no playlist matching '{arg}'"))?;
            Ok((Page::Playlist(p.id), p.name.clone()))
        }
        "grouping" => {
            if let Some(id) = uuid {
                let label = cat.and_then(|c| c.grouping(id)).map(|g| g.name.clone()).unwrap_or_else(|| id.to_string());
                return Ok((Page::Grouping(id), label));
            }
            let c = cat.ok_or("catalog not loaded yet")?;
            let g = if let Some(i) = index {
                c.groupings.get(i)
            } else {
                c.groupings.iter().find(|g| g.name.to_ascii_lowercase().contains(&q))
            }
            .ok_or_else(|| format!("no grouping matching '{arg}'"))?;
            Ok((Page::Grouping(g.id), g.name.clone()))
        }
        "extra" => {
            if let Some(id) = uuid {
                let label = cat.and_then(|c| c.extras.iter().find(|e| e.id == id)).map(|e| e.name.clone()).unwrap_or_else(|| id.to_string());
                return Ok((Page::Extra(id), label));
            }
            let c = cat.ok_or("catalog not loaded yet")?;
            let e = if let Some(i) = index {
                c.extras.get(i)
            } else {
                c.extras.iter().find(|e| e.name.to_ascii_lowercase().contains(&q))
            }
            .ok_or_else(|| format!("no extra matching '{arg}'"))?;
            Ok((Page::Extra(e.id), e.name.clone()))
        }
        _ => Err(format!("unknown page '{s}'")),
    }
}

fn format_page(page: Page) -> String {
    match page {
        Page::Albums => "albums".into(),
        Page::Artists => "artists".into(),
        Page::Tracks => "tracks".into(),
        Page::Album(id) => format!("album:{id}"),
        Page::Artist(id) => format!("artist:{id}"),
        Page::NowPlaying => "now-playing".into(),
        Page::Queue => "queue".into(),
        Page::Liked => "liked".into(),
        Page::Playlist(id) => format!("playlist:{id}"),
        Page::Track(id) => format!("track:{id}"),
        Page::Settings => "settings".into(),
        Page::Review => "review".into(),
        Page::Trash => "trash".into(),
        Page::Changes => "changes".into(),
        Page::Grouping(id) => format!("grouping:{id}"),
        Page::Groupings => "groupings".into(),
        Page::Extra(id) => format!("extra:{id}"),
        Page::Together => "together".into(),
    }
}

fn parse_key_alias(name: &str) -> Option<Key> {
    Some(match name.to_ascii_lowercase().as_str() {
        "esc" | "escape" => Key::Escape,
        "enter" | "return" => Key::Enter,
        "tab" => Key::Tab,
        "space" => Key::Space,
        "backspace" | "bs" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "up" | "arrowup" => Key::ArrowUp,
        "down" | "arrowdown" => Key::ArrowDown,
        "left" | "arrowleft" => Key::ArrowLeft,
        "right" | "arrowright" => Key::ArrowRight,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "pgup" => Key::PageUp,
        "pagedown" | "pgdn" => Key::PageDown,
        "slash" | "/" => Key::Slash,
        "question" | "?" => Key::Questionmark,
        "comma" | "," => Key::Comma,
        "plus" | "+" => Key::Plus,
        "minus" | "-" => Key::Minus,
        _ => return None,
    })
}

fn parse_script_step(s: &str, dir: &Path) -> Option<ScriptStep> {
    let (kind, arg) = s.split_once(':').unwrap_or((s, ""));
    Some(match kind {
        "wait" => ScriptStep::Wait(Duration::from_secs_f32(arg.parse().ok()?)),
        "ready" => ScriptStep::Ready,
        "go" => ScriptStep::Go(arg.to_string()),
        "shot" => ScriptStep::Shot(dir.join(format!("{arg}.png"))),
        "edit" => ScriptStep::Edit,
        "keys" => ScriptStep::Keys,
        "palette" => ScriptStep::Palette,
        "quit" => ScriptStep::Quit,
        _ => return None,
    })
}
