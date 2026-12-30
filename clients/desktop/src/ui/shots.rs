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

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

thread_local! {
    /// Depth counter suppressing `set_repaint_observer` recording for repaints requested by the
    /// harness itself (such as `RequestPaintWhileHidden` or socket wakeups) on the current thread.
    static SUPPRESS_REPAINT_OBSERVE: Cell<usize> = const { Cell::new(0) };
}

fn with_suppressed_observe<R>(f: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            SUPPRESS_REPAINT_OBSERVE.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    SUPPRESS_REPAINT_OBSERVE.with(|d| d.set(d.get() + 1));
    let _reset = Reset;
    f()
}

use eframe::egui::{
    self, accesskit, Event, Key, Modifiers, MouseWheelUnit, Order, PointerButton, Pos2, Rect, Shape,
    Vec2, ViewportCommand,
};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::ui::theme;
use crate::ui::views::palette::Mode as PaletteMode;
use crate::ui::views::Pages;
use crate::ui::{Action, Page, Shell};

/// Returns true when the debug UI harness environment variables are configured.
pub fn env_active() -> bool {
    std::env::var("ACETATE_CONTROL").is_ok_and(|v| !v.is_empty())
        || std::env::var("ACETATE_SHOT").is_ok_and(|v| !v.is_empty())
}

/// Parses `ACETATE_WINDOW_SIZE=WxH` (also accepts `W×H` or `W,H`).
pub fn env_window_size() -> Option<[f32; 2]> {
    let raw = std::env::var("ACETATE_WINDOW_SIZE").ok()?;
    let trimmed = raw.trim();
    let (w, h) = trimmed
        .split_once(['x', 'X', '×', ','])
        .map(|(a, b)| (a.trim(), b.trim()))?;
    let w: f32 = w.parse().ok()?;
    let h: f32 = h.parse().ok()?;
    if w.is_finite() && h.is_finite() && w >= 200.0 && h >= 200.0 {
        Some([w, h])
    } else {
        None
    }
}

fn env_hidden() -> bool {
    std::env::var("ACETATE_HIDDEN")
        .is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0" && !v.trim().eq_ignore_ascii_case("false"))
}

// ---------------------------------------------------------------------------
// Collapsing header registry (populated during UI pass for `collapse` command)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CollapsingEntry {
    id: egui::Id,
    salt: String,
    title: String,
}

#[derive(Clone, Default)]
struct CollapsingRegistry {
    pass: u64,
    entries: Vec<CollapsingEntry>,
}

/// Records a `CollapsingHeader`'s persistent `Id` (`shown.header_response.id`) with a
/// string key and display title.
pub fn register_collapsing_id(ui: &egui::Ui, id: egui::Id, salt: &str, title: &str) {
    let pass = ui.ctx().cumulative_pass_nr();
    ui.ctx().data_mut(|d| {
        let reg = d.get_temp_mut_or_default::<CollapsingRegistry>(egui::Id::unique("shots-collapsing-registry"));
        if reg.pass != pass {
            reg.pass = pass;
            reg.entries.clear();
        }
        reg.entries.push(CollapsingEntry {
            id,
            salt: salt.to_string(),
            title: title.to_string(),
        });
    });
}

fn current_collapsing_entries(ctx: &egui::Context) -> Vec<CollapsingEntry> {
    let pass = ctx.cumulative_pass_nr();
    ctx.data(|d| d.get_temp::<CollapsingRegistry>(egui::Id::unique("shots-collapsing-registry")))
        .filter(|r| r.pass == pass || r.pass + 1 == pass)
        .map(|r| r.entries)
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Inspector plugin (`egui::plugin::Plugin` capturing painted text + AccessKit)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct InspectElement {
    text: String,
    role: String,
    label: Option<String>,
    value: Option<String>,
    placeholder: Option<String>,
    rect: Rect,
    clickable: bool,
    disabled: bool,
    toggled: Option<bool>,
    focused: bool,
    in_modal: bool,
    occluded: bool,
    z_order: u8,
    paint_index: usize,
}

impl InspectElement {
    fn to_json(&self) -> Value {
        let mut obj = json!({
            "text": self.text,
            "role": self.role,
            "rect": [round1(self.rect.min.x), round1(self.rect.min.y), round1(self.rect.width()), round1(self.rect.height())],
            "center": [round1(self.rect.center().x), round1(self.rect.center().y)],
            "clickable": self.clickable,
            "in_modal": self.in_modal,
        });
        let map = obj.as_object_mut().unwrap();
        if let Some(label) = &self.label
            && label != &self.text
        {
            map.insert("label".into(), json!(label));
        }
        if let Some(value) = &self.value {
            map.insert("value".into(), json!(value));
        }
        if let Some(placeholder) = &self.placeholder {
            map.insert("placeholder".into(), json!(placeholder));
        }
        if self.disabled {
            map.insert("disabled".into(), json!(true));
        }
        if let Some(toggled) = self.toggled {
            map.insert("toggled".into(), json!(toggled));
        }
        if self.focused {
            map.insert("focused".into(), json!(true));
        }
        obj
    }

    fn searchable_strings(&self) -> impl Iterator<Item = &str> {
        [
            Some(self.text.as_str()),
            self.label.as_deref(),
            self.value.as_deref(),
            self.placeholder.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
    }
}

#[derive(Clone, Default)]
struct InspectSnapshot {
    elements: Vec<InspectElement>,
    modal: Option<crate::ui::modal::ActiveModal>,
}

struct InspectPlugin {
    snapshot: Arc<Mutex<InspectSnapshot>>,
    layer_counts: Mutex<Vec<(egui::LayerId, usize)>>,
    layer_z: Mutex<std::collections::HashMap<egui::LayerId, (u8, usize)>>,
}

impl InspectPlugin {
    fn new(snapshot: Arc<Mutex<InspectSnapshot>>) -> Self {
        InspectPlugin {
            snapshot,
            layer_counts: Mutex::new(Vec::new()),
            layer_z: Mutex::new(std::collections::HashMap::new()),
        }
    }
}

fn order_rank(order: Order) -> u8 {
    match order {
        Order::Background => 0,
        Order::Middle => 1,
        Order::Foreground => 2,
        Order::Tooltip => 3,
        Order::Debug => 4,
    }
}

fn text_shape_visible(ts: &egui::epaint::TextShape) -> bool {
    if ts.opacity_factor < 0.05 {
        return false;
    }
    if ts.galley.text().trim().is_empty() {
        return false;
    }
    if let Some(color) = ts.override_text_color {
        return color.a() >= 15;
    }
    if ts.fallback_color.a() >= 15 {
        return true;
    }
    ts.galley.job.sections.iter().any(|s| s.format.color != egui::Color32::PLACEHOLDER && s.format.color.a() >= 15)
}

fn collect_shapes_recursive(
    shape: &Shape,
    clip_rect: Rect,
    screen: Rect,
    layer: egui::LayerId,
    paint_index: usize,
    texts: &mut Vec<(String, Rect, egui::LayerId, usize)>,
    fg_rects: &mut Vec<(Rect, egui::LayerId)>,
) {
    match shape {
        Shape::Text(ts) => {
            if !text_shape_visible(ts) {
                return;
            }
            let rect = ts.visual_bounding_rect().intersect(clip_rect).intersect(screen);
            if rect.is_positive() && rect.width() >= 1.0 && rect.height() >= 1.0 {
                let text = ts.galley.text().trim().to_string();
                if !text.is_empty() {
                    texts.push((text, rect, layer, paint_index));
                    if layer.order >= Order::Foreground {
                        fg_rects.push((rect, layer));
                    }
                }
            }
        }
        Shape::Rect(rs) => {
            if layer.order >= Order::Foreground {
                let rect = rs.rect.intersect(clip_rect).intersect(screen);
                // Exclude full-screen veils so we only match foreground widgets/panels.
                let is_veil = rect.width() >= screen.width() - 4.0 && rect.height() >= screen.height() - 4.0;
                if rect.is_positive() && !is_veil && rect.width() >= 4.0 && rect.height() >= 4.0 {
                    fg_rects.push((rect, layer));
                }
            }
        }
        Shape::Vec(shapes) => {
            for s in shapes {
                collect_shapes_recursive(s, clip_rect, screen, layer, paint_index, texts, fg_rects);
            }
        }
        _ => {}
    }
}

impl egui::plugin::Plugin for InspectPlugin {
    fn debug_name(&self) -> &'static str {
        "acetate-shots-inspect"
    }

    fn on_end_pass(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx();
        let area_order: Vec<egui::LayerId> = ctx.memory(|m| m.layer_ids().collect());
        let mut counts = Vec::new();
        let mut z_map = std::collections::HashMap::new();
        let mut z_idx = 0usize;
        ctx.graphics(|g| {
            for order in [Order::Background, Order::Middle, Order::Foreground, Order::Tooltip, Order::Debug] {
                let rank = order_rank(order);
                for &layer_id in &area_order {
                    if layer_id.order == order {
                        z_map.insert(layer_id, (rank, z_idx));
                        z_idx += 1;
                        if let Some(list) = g.get(layer_id) {
                            let len = list.all_entries().len();
                            if len > 0 {
                                counts.push((layer_id, len));
                            }
                        }
                    }
                }
            }
        });
        *self.layer_counts.lock().unwrap() = counts;
        *self.layer_z.lock().unwrap() = z_map;
    }

    fn output_hook(&mut self, ctx: &egui::Context, output: &mut egui::FullOutput) {
        let screen = ctx.content_rect();
        let interactive_rects = ctx.interactive_rects_last_pass();
        let modal = crate::ui::modal::active_after_pass(ctx);
        let layer_counts = std::mem::take(&mut *self.layer_counts.lock().unwrap());
        let layer_z = std::mem::take(&mut *self.layer_z.lock().unwrap());
        let layer_is_above = |top: egui::LayerId, other: egui::LayerId| -> bool {
            if top == other {
                return false;
            }
            let z_top = layer_z.get(&top).copied().unwrap_or((order_rank(top.order), usize::MAX));
            let z_other = layer_z.get(&other).copied().unwrap_or((order_rank(other.order), 0));
            z_top > z_other
        };

        // Map each ClippedShape in `output.shapes` back to its originating LayerId.
        let mut texts: Vec<(String, Rect, egui::LayerId, usize)> = Vec::new();
        let mut fg_rects: Vec<(Rect, egui::LayerId)> = Vec::new();
        let mut layer_cursor = 0usize;
        let mut rem_in_layer = layer_counts.first().map_or(0, |(_, n)| *n);

        for (paint_idx, clipped) in output.shapes.iter().enumerate() {
            while rem_in_layer == 0 && layer_cursor + 1 < layer_counts.len() {
                layer_cursor += 1;
                rem_in_layer = layer_counts[layer_cursor].1;
            }
            let layer = if rem_in_layer > 0 {
                rem_in_layer -= 1;
                layer_counts[layer_cursor].0
            } else {
                let probe = clipped.shape.visual_bounding_rect().intersect(clipped.clip_rect).intersect(screen);
                ctx.layer_id_at(probe.center()).unwrap_or_else(egui::LayerId::background)
            };
            collect_shapes_recursive(
                &clipped.shape,
                clipped.clip_rect,
                screen,
                layer,
                paint_idx,
                &mut texts,
                &mut fg_rects,
            );
        }

        let mut elements: Vec<InspectElement> = Vec::new();

        // 1. Collect AccessKit nodes (buttons, inputs, checkboxes, comboboxes, links, sliders, labels).
        if let Some(update) = &output.platform_output.accesskit_update {
            for (node_id, node) in &update.nodes {
                let role = node.role();
                if matches!(role, accesskit::Role::Window | accesskit::Role::ScrollView | accesskit::Role::TextRun) {
                    continue;
                }
                let Some(b) = node.bounds() else { continue };
                let rect = Rect::from_min_max(Pos2::new(b.x0 as f32, b.y0 as f32), Pos2::new(b.x1 as f32, b.y1 as f32)).intersect(screen);
                if !rect.is_positive() || rect.width() < 2.0 || rect.height() < 2.0 {
                    continue;
                }
                let label = node.label().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                let value = node.value().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                let mut placeholder = node.placeholder().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());

                let is_input = matches!(
                    role,
                    accesskit::Role::TextInput
                        | accesskit::Role::MultilineTextInput
                        | accesskit::Role::SearchInput
                        | accesskit::Role::PasswordInput
                );
                let is_control = is_input
                    || matches!(
                        role,
                        accesskit::Role::Button
                            | accesskit::Role::CheckBox
                            | accesskit::Role::RadioButton
                            | accesskit::Role::ComboBox
                            | accesskit::Role::Link
                            | accesskit::Role::Slider
                            | accesskit::Role::Tab
                            | accesskit::Role::MenuItem
                            | accesskit::Role::DisclosureTriangle
                    );
                if !is_control && label.is_none() && value.is_none() {
                    continue;
                }

                // Match painted text inside this widget's rect to infer exact layer & hint text.
                let mut inner_texts: Vec<&(String, Rect, egui::LayerId, usize)> = texts
                    .iter()
                    .filter(|(_, tr, _, _)| rect.expand(2.0).contains(tr.center()))
                    .collect();
                inner_texts.sort_by_key(|(_, _, l, idx)| (order_rank(l.order), *idx));

                let center = rect.center();
                let top_layer = ctx.layer_id_at(center);

                let (layer_opt, paint_index) = if let Some((_, _, l, idx)) = inner_texts.last() {
                    (Some(*l), *idx)
                } else if let Some((_, l)) = fg_rects.iter().rev().find(|(fr, _)| {
                    let inter = fr.intersect(rect);
                    inter.is_positive() && (inter.area() >= rect.area() * 0.5 || rect.contains(fr.center()))
                }) {
                    (Some(*l), usize::MAX)
                } else {
                    (None, 0)
                };

                let (in_modal, z_order, occluded) = match layer_opt {
                    Some(l) => {
                        let rank = order_rank(l.order);
                        let occ = top_layer.is_some_and(|t| layer_is_above(t, l));
                        (l.order >= Order::Foreground, rank, occ)
                    }
                    None => {
                        let occ = top_layer.is_some_and(|t| t.order > Order::Background);
                        (false, 0, occ)
                    }
                };

                // Pull painted hint text inside empty text inputs so `fill` can match by hint!
                if is_input && value.is_none() && placeholder.is_none() {
                    let combined: String = inner_texts
                        .iter()
                        .filter(|(_, _, l, _)| (l.order >= Order::Foreground) == in_modal)
                        .map(|(t, _, _, _)| t.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !combined.is_empty() {
                        placeholder = Some(combined);
                    }
                }

                let text = label
                    .clone()
                    .or_else(|| value.clone())
                    .or_else(|| placeholder.clone())
                    .or_else(|| inner_texts.last().map(|(t, _, _, _)| t.clone()))
                    .unwrap_or_default();

                let disabled = node.is_disabled();
                let toggled = node.toggled().map(|t| t == accesskit::Toggled::True).or_else(|| node.is_expanded());
                let focused = *node_id == update.focus;
                // Note: egui sets `Sense::click_and_drag()` on all selectable `Label` widgets for
                // text selection, so treat `Role::Label` as non-clickable here; `click_text` still
                // falls back to labels when no clickable control matches.
                let clickable = !disabled
                    && !occluded
                    && role != accesskit::Role::Label
                    && (node.supports_action(accesskit::Action::Click)
                        || node.supports_action(accesskit::Action::Focus)
                        || is_control);

                elements.push(InspectElement {
                    text,
                    role: format!("{role:?}"),
                    label,
                    value,
                    placeholder,
                    rect,
                    clickable,
                    disabled,
                    toggled,
                    focused,
                    in_modal,
                    occluded,
                    z_order,
                    paint_index,
                });
            }
        }

        // 2. Add painted `Shape::Text` shapes not already represented by an AccessKit node on the same layer.
        for (text, rect, layer, paint_idx) in texts {
            let center = rect.center();
            let top_layer = ctx.layer_id_at(center);
            let rank = order_rank(layer.order);
            let in_modal = layer.order >= Order::Foreground;
            let occluded = top_layer.is_some_and(|t| layer_is_above(t, layer));
            let clickable = !occluded
                && interactive_rects
                    .iter()
                    .any(|ir| ir.contains(center) && ir.area() < screen.area() * 0.45);

            let covered = elements.iter().any(|el| {
                el.in_modal == in_modal
                    && el.rect.expand(4.0).contains(center)
                    && (el.text.eq_ignore_ascii_case(&text)
                        || el.label.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(&text))
                        || el.value.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(&text))
                        || el.placeholder.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(&text))
                        || (el.role.contains("Input") && el.rect.contains(center)))
            });
            if covered {
                continue;
            }
            elements.push(InspectElement {
                text,
                role: "Text".into(),
                label: None,
                value: None,
                placeholder: None,
                rect,
                clickable,
                disabled: false,
                toggled: None,
                focused: false,
                in_modal,
                occluded,
                z_order: rank,
                paint_index: paint_idx,
            });
        }

        elements.sort_by(|a, b| {
            b.in_modal
                .cmp(&a.in_modal)
                .then(b.z_order.cmp(&a.z_order))
                .then(a.rect.min.y.total_cmp(&b.rect.min.y))
                .then(a.rect.min.x.total_cmp(&b.rect.min.x))
                .then(a.paint_index.cmp(&b.paint_index))
        });

        *self.snapshot.lock().unwrap() = InspectSnapshot { elements, modal };
    }
}

fn round1(v: f32) -> f64 {
    ((v as f64) * 10.0).round() / 10.0
}

// ---------------------------------------------------------------------------
// Harness state & Runner
// ---------------------------------------------------------------------------

/// What `Runner` needs from `App` on each frame.
pub struct HarnessState<'a> {
    pub shell: &'a mut Shell,
    pub pages: &'a mut Pages,
    pub page: Page,
    pub keys_open: &'a mut bool,
    pub share_dialog: &'a mut Option<crate::ui::share::ShareDialog>,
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
        saved: Arc<Mutex<Option<Result<(usize, usize), String>>>>,
    },
    Ready {
        deadline: Instant,
        reply: Option<Sender<Value>>,
    },
    Edit {
        desired: Option<bool>,
        deadline: Instant,
        frames_waited: u8,
        reply: Option<Sender<Value>>,
    },
    Idle {
        deadline: Instant,
        not_before: Instant,
        animations: bool,
        quiet_frames: u8,
        min_frames: u8,
        fail_on_timeout: bool,
        reply: Option<Sender<Value>>,
        result: Value,
    },
}

/// Queued synthetic egui input events, drained in `raw_input_hook`.
struct PendingInput {
    events: Vec<Event>,
    modifiers: Option<Modifiers>,
    /// Delay by this many frames before injecting.
    frames_left: u8,
}

pub struct Runner {
    dir: Option<PathBuf>,
    steps: Vec<ScriptStep>,
    next: usize,
    #[cfg(unix)]
    socket_path: Option<PathBuf>,
    control_queue: Option<Arc<Mutex<VecDeque<ControlReq>>>>,
    wait: Option<Wait>,
    pending_inputs: Vec<PendingInput>,
    inspect: Arc<Mutex<InspectSnapshot>>,
    last_app_immediate_pass: Arc<AtomicU64>,
    hide_on_start: bool,
    hidden_applied: bool,
    frames_rendered: u32,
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
    pub fn from_env(ctx: &egui::Context) -> Runner {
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
        let (socket_path, control_queue) = start_control_socket(ctx.clone());
        #[cfg(not(unix))]
        let control_queue: Option<Arc<Mutex<VecDeque<ControlReq>>>> = None;

        let inspect = Arc::new(Mutex::new(InspectSnapshot::default()));
        let last_app_immediate_pass = Arc::new(AtomicU64::new(u64::MAX));
        let active = dir.is_some() || control_queue.is_some();
        if active {
            ctx.enable_accesskit();
            ctx.add_plugin(InspectPlugin::new(inspect.clone()));
            let pass_slot = last_app_immediate_pass.clone();
            ctx.set_repaint_observer(move |info| {
                if info.delay == Duration::ZERO && SUPPRESS_REPAINT_OBSERVE.with(|d| d.get() == 0) {
                    pass_slot.store(info.current_cumulative_pass_nr, Ordering::Release);
                }
            });
        }

        Runner {
            dir,
            steps,
            next: 0,
            #[cfg(unix)]
            socket_path,
            control_queue,
            wait: None,
            pending_inputs: Vec::new(),
            inspect,
            last_app_immediate_pass,
            hide_on_start: env_hidden(),
            hidden_applied: false,
            frames_rendered: 0,
        }
    }

    /// True when either one-shot script mode or the control socket is active.
    pub fn active(&self) -> bool {
        self.dir.is_some() || self.control_queue.is_some()
    }

    /// True when there is pending work (socket command, active wait, queued inputs, or script steps).
    pub fn has_work(&self) -> bool {
        if !self.active() {
            return false;
        }
        self.wait.is_some()
            || !self.pending_inputs.is_empty()
            || self.has_pending_control_cmd()
            || (self.dir.is_some() && self.next < self.steps.len())
            || (self.hide_on_start && !self.hidden_applied)
    }

    fn has_pending_control_cmd(&self) -> bool {
        self.control_queue
            .as_ref()
            .is_some_and(|q| !q.lock().unwrap().is_empty())
    }

    /// Whether the harness itself needs an immediate (0-delay) repaint.
    /// Returns false when only `Wait::Idle` is waiting so `ctx.requested_repaint_last_pass()`
    /// accurately reflects only app-driven animations.
    fn wants_immediate_repaint(&self) -> bool {
        if !self.pending_inputs.is_empty() || self.has_pending_control_cmd() || (self.hide_on_start && !self.hidden_applied) {
            return true;
        }
        if self.dir.is_some() && self.next < self.steps.len() && self.wait.is_none() {
            return true;
        }
        matches!(self.wait, Some(Wait::Until { .. } | Wait::Shot { .. } | Wait::Ready { .. } | Wait::Edit { .. }))
    }

    /// Called from `eframe::App::logic` (including while hidden/minimized/occluded).
    pub fn logic(&mut self, ctx: &egui::Context) {
        if self.has_work() {
            with_suppressed_observe(|| {
                ctx.send_viewport_cmd(ViewportCommand::RequestPaintWhileHidden);
                if self.wants_immediate_repaint() {
                    ctx.request_repaint();
                } else {
                    ctx.request_repaint_after(Duration::from_millis(25));
                }
            });
        }
    }

    fn app_animating(&self, ctx: &egui::Context) -> bool {
        self.last_app_immediate_pass.load(Ordering::Acquire) == ctx.cumulative_pass_nr()
    }

    /// Injects any queued egui input events and modifiers before a frame runs.
    pub fn raw_input_hook(&mut self, raw_input: &mut egui::RawInput) {
        if self.pending_inputs.is_empty() {
            return;
        }
        let mut keep = Vec::new();
        for mut item in std::mem::take(&mut self.pending_inputs) {
            if item.frames_left == 0 {
                if let Some(mods) = item.modifiers
                    && !item.events.iter().any(|e| matches!(e, Event::ModifiersChanged(_)))
                {
                    raw_input.events.push(Event::ModifiersChanged(mods));
                }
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

        self.frames_rendered = self.frames_rendered.saturating_add(1);
        if self.hide_on_start && !self.hidden_applied && self.frames_rendered >= 2 {
            self.hidden_applied = true;
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }

        // Keep frames coming while a non-idle wait or queued input is in flight (under X11 a single
        // `request_repaint_after` can occasionally be dropped).
        if self.wants_immediate_repaint() {
            with_suppressed_observe(|| ctx.request_repaint());
        }

        // 1. Advance any active wait condition.
        if let Some(wait) = self.wait.take() {
            let now = Instant::now();
            match wait {
                Wait::Until { deadline, reply, result } => {
                    if now < deadline || !self.pending_inputs.is_empty() {
                        self.wait = Some(Wait::Until { deadline, reply, result });
                        with_suppressed_observe(|| {
                            if now < deadline {
                                ctx.request_repaint_after(deadline - now);
                            } else {
                                ctx.request_repaint();
                            }
                        });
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
                    if is_ready(state.shell) {
                        if let Some(reply) = reply {
                            let _ = reply.send(json!({ "ok": true, "ready": true }));
                        }
                    } else if now < deadline {
                        self.wait = Some(Wait::Ready { deadline, reply });
                        ctx.request_repaint_after(Duration::from_millis(100));
                        return;
                    } else if let Some(reply) = reply {
                        let _ = reply.send(json!({
                            "ok": false,
                            "error": "timed out waiting for app ready",
                            "catalog_loaded": state.shell.catalog.value.is_some(),
                            "catalog_refreshing": state.shell.catalog.refreshing,
                            "me_loaded": state.shell.account.me.is_some(),
                            "vocab_loaded": state.shell.account.vocab.is_some(),
                        }));
                    }
                }
                Wait::Edit { desired, deadline, frames_waited, reply } => {
                    let frames_waited = frames_waited.saturating_add(1);
                    if frames_waited < 2 || now < deadline {
                        self.wait = Some(Wait::Edit { desired, deadline, frames_waited, reply });
                        with_suppressed_observe(|| ctx.request_repaint());
                        return;
                    }
                    let actual = state.shell.edit_mode;
                    let resp = match desired {
                        Some(true) if !actual => json!({
                            "ok": false,
                            "edit_mode": false,
                            "can_edit": state.shell.can_edit(),
                            "error": "edit mode request was refused (missing edit_metadata permission or offline)",
                        }),
                        Some(false) if actual => json!({
                            "ok": false,
                            "edit_mode": true,
                            "error": "edit mode did not turn off",
                        }),
                        _ => json!({
                            "ok": true,
                            "edit_mode": actual,
                            "can_edit": state.shell.can_edit(),
                        }),
                    };
                    if let Some(reply) = reply {
                        let _ = reply.send(resp);
                    }
                }
                Wait::Idle {
                    deadline,
                    not_before,
                    animations,
                    mut quiet_frames,
                    mut min_frames,
                    fail_on_timeout,
                    reply,
                    mut result,
                } => {
                    if !self.pending_inputs.is_empty() {
                        self.wait = Some(Wait::Idle {
                            deadline,
                            not_before,
                            animations,
                            quiet_frames: 0,
                            min_frames,
                            fail_on_timeout,
                            reply,
                            result,
                        });
                        with_suppressed_observe(|| ctx.request_repaint());
                        return;
                    }
                    if min_frames > 0 || now < not_before {
                        min_frames = min_frames.saturating_sub(1);
                        self.wait = Some(Wait::Idle {
                            deadline,
                            not_before,
                            animations,
                            quiet_frames: 0,
                            min_frames,
                            fail_on_timeout,
                            reply,
                            result,
                        });
                        ctx.request_repaint_after(Duration::from_millis(25));
                        return;
                    }
                    let busy = busy_reasons(ctx, state);
                    let animating = animations && self.app_animating(ctx);
                    if busy.is_empty() && !animating {
                        quiet_frames = quiet_frames.saturating_add(1);
                        if quiet_frames >= 2 {
                            if let Some(reply) = reply {
                                let _ = reply.send(result);
                            }
                        } else {
                            self.wait = Some(Wait::Idle {
                                deadline,
                                not_before,
                                animations,
                                quiet_frames,
                                min_frames: 0,
                                fail_on_timeout,
                                reply,
                                result,
                            });
                            ctx.request_repaint_after(Duration::from_millis(25));
                            return;
                        }
                    } else if now < deadline {
                        self.wait = Some(Wait::Idle {
                            deadline,
                            not_before,
                            animations,
                            quiet_frames: 0,
                            min_frames: 0,
                            fail_on_timeout,
                            reply,
                            result,
                        });
                        ctx.request_repaint_after(Duration::from_millis(25));
                        return;
                    } else if let Some(reply) = reply {
                        let causes: Vec<String> = ctx.repaint_causes().into_iter().map(|c| c.to_string()).collect();
                        if fail_on_timeout {
                            let _ = reply.send(json!({
                                "ok": false,
                                "error": "timed out waiting for idle",
                                "busy": busy,
                                "animating": animating,
                                "repaint_causes": causes,
                            }));
                        } else {
                            if let Some(obj) = result.as_object_mut() {
                                obj.insert("idle_timeout".into(), json!(true));
                                if !busy.is_empty() {
                                    obj.insert("busy".into(), json!(busy));
                                }
                                if animating {
                                    obj.insert("animating".into(), json!(true));
                                    obj.insert("repaint_causes".into(), json!(causes));
                                }
                            }
                            let _ = reply.send(result);
                        }
                    }
                }
            }
        }

        // 2. Handle one control socket request per frame (if any).
        let req = self
            .control_queue
            .as_ref()
            .and_then(|q| q.lock().unwrap().pop_front());
        if let Some(req) = req {
            let (resp, wait) = self.exec_cmd(ctx, state, &req.cmd, Some(req.reply.clone()));
            if let Some(wait) = wait {
                self.wait = Some(wait);
                with_suppressed_observe(|| {
                    if self.wants_immediate_repaint() {
                        ctx.request_repaint();
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(25));
                    }
                });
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
            with_suppressed_observe(|| ctx.request_repaint());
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

    fn make_wait(cmd: &Value, default_ms: u64, default_idle: bool, min_frames: u8, reply: Option<Sender<Value>>, result: Value) -> Wait {
        let explicit_wait_ms = cmd.get("wait_ms").and_then(Value::as_u64);
        let use_idle = cmd
            .get("wait_idle")
            .and_then(Value::as_bool)
            .unwrap_or(default_idle && explicit_wait_ms.is_none());
        if use_idle {
            let timeout_ms = cmd.get("timeout_ms").and_then(Value::as_u64).unwrap_or(5_000);
            let animations = cmd.get("animations").and_then(Value::as_bool).unwrap_or(true);
            let min_ms = explicit_wait_ms.unwrap_or(50);
            let now = Instant::now();
            Wait::Idle {
                deadline: now + Duration::from_millis(timeout_ms),
                not_before: now + Duration::from_millis(min_ms),
                animations,
                quiet_frames: 0,
                min_frames,
                fail_on_timeout: false,
                reply,
                result,
            }
        } else {
            let wait_ms = explicit_wait_ms.unwrap_or(default_ms);
            Wait::Until {
                deadline: Instant::now() + Duration::from_millis(wait_ms),
                reply,
                result,
            }
        }
    }

    fn queue_click(&mut self, pos: Pos2, button: PointerButton, modifiers: Modifiers, start_frame: u8) {
        let has_mods = modifiers != Modifiers::NONE;
        // Frame +0: move pointer so hover-gated widgets respond.
        let mut move_events = Vec::new();
        if has_mods {
            move_events.push(Event::ModifiersChanged(modifiers));
        }
        move_events.push(Event::PointerMoved(pos));
        self.pending_inputs.push(PendingInput {
            events: move_events,
            modifiers: has_mods.then_some(modifiers),
            frames_left: start_frame,
        });
        // Frame +1: press.
        self.pending_inputs.push(PendingInput {
            events: vec![
                Event::PointerMoved(pos),
                Event::PointerButton { pos, button, pressed: true, modifiers },
            ],
            modifiers: has_mods.then_some(modifiers),
            frames_left: start_frame + 1,
        });
        // Frame +2: release (keep modifiers active so `response.clicked()` sees Ctrl/Shift/Alt).
        self.pending_inputs.push(PendingInput {
            events: vec![Event::PointerButton { pos, button, pressed: false, modifiers }],
            modifiers: has_mods.then_some(modifiers),
            frames_left: start_frame + 2,
        });
        // Frame +3: reset modifiers cleanly.
        if has_mods {
            self.pending_inputs.push(PendingInput {
                events: vec![Event::ModifiersChanged(Modifiers::NONE)],
                modifiers: Some(Modifiers::NONE),
                frames_left: start_frame + 3,
            });
        }
    }

    fn queue_key(&mut self, key: Key, modifiers: Modifiers, start_frame: u8) {
        let has_mods = modifiers != Modifiers::NONE;
        let mut press_events = Vec::new();
        if has_mods {
            press_events.push(Event::ModifiersChanged(modifiers));
        }
        press_events.push(Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        });
        self.pending_inputs.push(PendingInput {
            events: press_events,
            modifiers: Some(modifiers),
            frames_left: start_frame,
        });

        let mut release_events = vec![Event::Key {
            key,
            physical_key: Some(key),
            pressed: false,
            repeat: false,
            modifiers,
        }];
        if has_mods {
            release_events.push(Event::ModifiersChanged(Modifiers::NONE));
        }
        self.pending_inputs.push(PendingInput {
            events: release_events,
            modifiers: Some(Modifiers::NONE),
            frames_left: start_frame + 1,
        });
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
            "list" => (Some(build_list(state, cmd)), None),
            "inspect" => (Some(self.exec_inspect(cmd)), None),
            "go" => {
                let Some(target) = cmd.get("page").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'page'" })), None);
                };
                match resolve_page(state.shell, target) {
                    Ok((page, label)) => {
                        state.shell.act(Action::Go(page));
                        let res = json!({ "ok": true, "page": format_page(page), "label": label });
                        (None, Some(Self::make_wait(cmd, 350, true, 2, reply, res)))
                    }
                    Err(err) => (Some(json!({ "ok": false, "error": err })), None),
                }
            }
            "back" => {
                state.shell.act(Action::Back);
                (None, Some(Self::make_wait(cmd, 350, true, 2, reply, json!({ "ok": true }))))
            }
            "forward" => {
                state.shell.act(Action::Forward);
                (None, Some(Self::make_wait(cmd, 350, true, 2, reply, json!({ "ok": true }))))
            }
            "tab" => {
                let Some(tab_name) = cmd.get("name").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'name'" })), None);
                };
                if state.page == Page::Trash {
                    let kind = cmd.get("kind").and_then(Value::as_str);
                    match state.pages.trash.set_tab(tab_name, kind) {
                        Ok((chosen, only)) => {
                            let res = json!({ "ok": true, "page": "trash", "tab": chosen, "kind": only });
                            (None, Some(Self::make_wait(cmd, 180, true, 1, reply, res)))
                        }
                        Err(err) => (Some(json!({ "ok": false, "error": err })), None),
                    }
                } else {
                    match state.pages.settings.set_tab(tab_name) {
                        Ok(chosen) => {
                            let res = json!({ "ok": true, "page": "settings", "tab": chosen });
                            (None, Some(Self::make_wait(cmd, 180, true, 1, reply, res)))
                        }
                        Err(err) => (Some(json!({ "ok": false, "error": err })), None),
                    }
                }
            }
            "edit" => {
                let desired = cmd.get("on").and_then(Value::as_bool);
                match desired {
                    Some(on) if state.shell.edit_mode != on => state.shell.act(Action::ToggleEditMode),
                    None => state.shell.act(Action::ToggleEditMode),
                    Some(_) => {}
                }
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(120);
                (
                    None,
                    Some(Wait::Edit {
                        desired,
                        deadline: Instant::now() + Duration::from_millis(wait_ms),
                        frames_waited: 0,
                        reply,
                    }),
                )
            }
            "keys" => {
                let tab = cmd.get("tab").and_then(Value::as_str);
                if let Some(tab) = tab {
                    let is_commands = match tab.trim().to_ascii_lowercase().as_str() {
                        "keys" => false,
                        "commands" => true,
                        other => return (Some(json!({ "ok": false, "error": format!("unknown keys tab '{other}' (expected: keys, commands)") })), None),
                    };
                    ctx.data_mut(|d| d.insert_temp(egui::Id::unique("keys-tab-commands"), is_commands));
                }
                let next = cmd
                    .get("open")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| if tab.is_some() { true } else { !*state.keys_open });
                *state.keys_open = next;
                let active_tab = if ctx.data(|d| d.get_temp::<bool>(egui::Id::unique("keys-tab-commands"))).unwrap_or(false) {
                    "commands"
                } else {
                    "keys"
                };
                (
                    None,
                    Some(Wait::Until {
                        deadline: Instant::now() + Duration::from_millis(cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(120)),
                        reply,
                        result: json!({ "ok": true, "keys_open": next, "tab": active_tab }),
                    }),
                )
            }
            "palette" => {
                let currently = state.pages.palette.is_open();
                let mode_str = cmd.get("mode").and_then(Value::as_str);
                let next = cmd
                    .get("open")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| if mode_str.is_some() || cmd.get("query").is_some() { true } else { !currently });
                if next {
                    if let Some(mode_name) = mode_str {
                        let mode = match resolve_palette_mode(state, cmd, mode_name) {
                            Ok(m) => m,
                            Err(err) => return (Some(json!({ "ok": false, "error": err })), None),
                        };
                        state.pages.palette.open(ctx, mode);
                    } else if !currently {
                        state.pages.palette.open(ctx, PaletteMode::Search);
                    }
                    if let Some(q) = cmd.get("query").and_then(Value::as_str) {
                        state.pages.palette.set_query(q.to_string());
                    }
                } else {
                    state.pages.palette.close();
                }
                let default_ms = if cmd.get("query").is_some() { 250 } else { 120 };
                let res = json!({ "ok": true, "palette_open": next, "mode": mode_str.unwrap_or("search") });
                (None, Some(Self::make_wait(cmd, default_ms, cmd.get("query").is_some(), 2, reply, res)))
            }
            "messages" => {
                let next = cmd.get("open").and_then(Value::as_bool).unwrap_or(!state.shell.messages.open);
                state.shell.messages.open = next;
                (
                    None,
                    Some(Wait::Until {
                        deadline: Instant::now() + Duration::from_millis(cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(120)),
                        reply,
                        result: json!({ "ok": true, "messages_open": next }),
                    }),
                )
            }
            "theme" => {
                let Some(theme_name) = cmd.get("name").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'name'" })), None);
                };
                match resolve_theme(theme_name, &state.shell.settings.custom_themes) {
                    Ok((canonical, palette)) => {
                        state.shell.settings.theme = canonical.clone();
                        theme::set_palette(ctx, palette);
                        let res = json!({ "ok": true, "theme": canonical });
                        (None, Some(Self::make_wait(cmd, 150, true, 1, reply, res)))
                    }
                    Err(valid) => (
                        Some(json!({
                            "ok": false,
                            "error": format!("unknown theme '{theme_name}'"),
                            "valid_themes": valid,
                        })),
                        None,
                    ),
                }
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
                (
                    None,
                    Some(Wait::Until {
                        deadline: Instant::now() + Duration::from_millis(wait_ms),
                        reply,
                        result: json!({ "ok": true, "width": w, "height": h }),
                    }),
                )
            }
            "scroll" => {
                let dx = cmd.get("dx").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let dy = cmd.get("dy").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let steps = cmd.get("steps").and_then(Value::as_u64).unwrap_or(1).clamp(1, 50) as usize;
                let pos = match self.resolve_scroll_pos(ctx, cmd) {
                    Ok(p) => p,
                    Err(err) => return (Some(json!({ "ok": false, "error": err })), None),
                };
                let step_dx = dx / steps as f32;
                let step_dy = dy / steps as f32;
                for s in 0..steps {
                    let mut events = Vec::new();
                    if s == 0 {
                        events.push(Event::PointerMoved(pos));
                    }
                    events.push(Event::MouseWheel {
                        unit: MouseWheelUnit::Point,
                        delta: Vec2::new(step_dx, step_dy),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Wheel,
                        modifiers: Modifiers::NONE,
                    });
                    self.pending_inputs.push(PendingInput {
                        events,
                        modifiers: None,
                        frames_left: s as u8,
                    });
                }
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(180);
                (
                    None,
                    Some(Wait::Until {
                        deadline: Instant::now() + Duration::from_millis(wait_ms),
                        reply,
                        result: json!({ "ok": true, "pos": [round1(pos.x), round1(pos.y)], "steps": steps }),
                    }),
                )
            }
            "click" => {
                let Some(x) = cmd.get("x").and_then(Value::as_f64) else {
                    return (Some(json!({ "ok": false, "error": "missing 'x'" })), None);
                };
                let Some(y) = cmd.get("y").and_then(Value::as_f64) else {
                    return (Some(json!({ "ok": false, "error": "missing 'y'" })), None);
                };
                let button = parse_pointer_button(cmd);
                let modifiers = parse_modifiers(cmd);
                let pos = Pos2::new(x as f32, y as f32);
                self.queue_click(pos, button, modifiers, 0);
                let res = json!({ "ok": true, "pos": [round1(pos.x), round1(pos.y)] });
                (None, Some(Self::make_wait(cmd, 200, false, 3, reply, res)))
            }
            "click_text" => {
                let Some(query) = cmd.get("text").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'text'" })), None);
                };
                let exact = cmd.get("exact").and_then(Value::as_bool).unwrap_or(false);
                let index = cmd.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let modal_only = cmd.get("modal_only").and_then(Value::as_bool).unwrap_or(false);
                let button = parse_pointer_button(cmd);
                let modifiers = parse_modifiers(cmd);
                match self.find_text_element(query, exact, index, modal_only) {
                    Ok((el, total)) => {
                        self.queue_click(el.rect.center(), button, modifiers, 0);
                        let res = json!({
                            "ok": true,
                            "matched": el.to_json(),
                            "match_count": total,
                        });
                        (None, Some(Self::make_wait(cmd, 220, false, 3, reply, res)))
                    }
                    Err(err_json) => (Some(err_json), None),
                }
            }
            "hover" => {
                let (pos, matched) = if let Some(query) = cmd.get("text").and_then(Value::as_str) {
                    let exact = cmd.get("exact").and_then(Value::as_bool).unwrap_or(false);
                    let index = cmd.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let modal_only = cmd.get("modal_only").and_then(Value::as_bool).unwrap_or(false);
                    match self.find_text_element(query, exact, index, modal_only) {
                        Ok((el, _)) => (el.rect.center(), Some(el.to_json())),
                        Err(err_json) => return (Some(err_json), None),
                    }
                } else {
                    let Some(x) = cmd.get("x").and_then(Value::as_f64) else {
                        return (Some(json!({ "ok": false, "error": "missing 'x'/'y' or 'text'" })), None);
                    };
                    let Some(y) = cmd.get("y").and_then(Value::as_f64) else {
                        return (Some(json!({ "ok": false, "error": "missing 'y'" })), None);
                    };
                    (Pos2::new(x as f32, y as f32), None)
                };
                self.pending_inputs.push(PendingInput {
                    events: vec![Event::PointerMoved(pos)],
                    modifiers: None,
                    frames_left: 0,
                });
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(150);
                let mut res = json!({ "ok": true, "pos": [round1(pos.x), round1(pos.y)] });
                if let Some(m) = matched {
                    res.as_object_mut().unwrap().insert("matched".into(), m);
                }
                (
                    None,
                    Some(Wait::Until {
                        deadline: Instant::now() + Duration::from_millis(wait_ms),
                        reply,
                        result: res,
                    }),
                )
            }
            "fill" => {
                let Some(target) = cmd.get("target").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'target'" })), None);
                };
                let Some(text) = cmd.get("text").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'text'" })), None);
                };
                let clear = cmd.get("clear").and_then(Value::as_bool).unwrap_or(false);
                let enter = cmd.get("enter").and_then(Value::as_bool).unwrap_or(false);
                let index = cmd.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let modal_only = cmd.get("modal_only").and_then(Value::as_bool).unwrap_or(false);

                let (matched_json, mut frame) = if target == "@focused" {
                    (None, 0u8)
                } else {
                    match self.find_input_element(target, index, modal_only) {
                        Ok(el) => {
                            self.queue_click(el.rect.center(), PointerButton::Primary, Modifiers::NONE, 0);
                            (Some(el.to_json()), 3u8)
                        }
                        Err(err_json) => return (Some(err_json), None),
                    }
                };
                if clear {
                    let cmd_mod = Modifiers { ctrl: true, command: true, ..Modifiers::NONE };
                    self.queue_key(Key::A, cmd_mod, frame);
                    frame += 2;
                    self.queue_key(Key::Backspace, Modifiers::NONE, frame);
                    frame += 2;
                }
                if !text.is_empty() {
                    self.pending_inputs.push(PendingInput {
                        events: vec![Event::Text(text.to_string())],
                        modifiers: None,
                        frames_left: frame,
                    });
                    frame += 1;
                }
                if enter {
                    self.queue_key(Key::Enter, Modifiers::NONE, frame);
                    frame += 2;
                }
                let mut res = json!({ "ok": true, "target": target, "text": text });
                if let Some(m) = matched_json {
                    res.as_object_mut().unwrap().insert("matched".into(), m);
                }
                (None, Some(Self::make_wait(cmd, 200, false, frame.max(2), reply, res)))
            }
            "key" => {
                let Some(key_name) = cmd.get("key").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'key'" })), None);
                };
                let Some(key) = Key::from_name(key_name).or_else(|| parse_key_alias(key_name)) else {
                    return (Some(json!({ "ok": false, "error": format!("unknown key '{key_name}'") })), None);
                };
                let modifiers = parse_modifiers(cmd);
                self.queue_key(key, modifiers, 0);
                let res = json!({ "ok": true, "key": key_name });
                (None, Some(Self::make_wait(cmd, 180, false, 2, reply, res)))
            }
            "type" => {
                let Some(text) = cmd.get("text").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'text'" })), None);
                };
                self.pending_inputs.push(PendingInput {
                    events: vec![Event::Text(text.to_string())],
                    modifiers: None,
                    frames_left: 0,
                });
                let wait_ms = cmd.get("wait_ms").and_then(Value::as_u64).unwrap_or(180);
                (
                    None,
                    Some(Wait::Until {
                        deadline: Instant::now() + Duration::from_millis(wait_ms),
                        reply,
                        result: json!({ "ok": true }),
                    }),
                )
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
                (
                    None,
                    Some(Wait::Until {
                        deadline: Instant::now() + Duration::from_millis(wait_ms),
                        reply,
                        result: json!({ "ok": true, "action": action_name }),
                    }),
                )
            }
            "wait" => {
                let ms = cmd.get("ms").and_then(Value::as_u64).unwrap_or(300);
                (
                    None,
                    Some(Wait::Until {
                        deadline: Instant::now() + Duration::from_millis(ms),
                        reply,
                        result: json!({ "ok": true }),
                    }),
                )
            }
            "wait_idle" => {
                let timeout_ms = cmd.get("timeout_ms").and_then(Value::as_u64).unwrap_or(12_000);
                let animations = cmd.get("animations").and_then(Value::as_bool).unwrap_or(true);
                let now = Instant::now();
                (
                    None,
                    Some(Wait::Idle {
                        deadline: now + Duration::from_millis(timeout_ms),
                        not_before: now,
                        animations,
                        quiet_frames: 0,
                        min_frames: 1,
                        fail_on_timeout: true,
                        reply,
                        result: json!({ "ok": true, "idle": true }),
                    }),
                )
            }
            "ready" => {
                let timeout_ms = cmd.get("timeout_ms").and_then(Value::as_u64).unwrap_or(30_000);
                if is_ready(state.shell) {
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
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
                    && let Err(err) = std::fs::create_dir_all(parent)
                {
                    return (Some(json!({ "ok": false, "error": format!("mkdir {}: {err}", parent.display()) })), None);
                }
                eprintln!("shots: asking for {path:?}");
                let dest = path.clone();
                let saved = Arc::new(Mutex::new(None));
                let slot = saved.clone();
                let repaint = ctx.clone();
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
                    with_suppressed_observe(|| repaint.request_repaint());
                });
                (None, Some(Wait::Shot { path, deadline: Instant::now() + Duration::from_secs(10), reply, saved }))
            }
            "review" => {
                let Some(catalog) = state.shell.catalog.value.clone() else {
                    return (Some(json!({ "ok": false, "error": "catalog not loaded yet" })), None);
                };
                let chip = cmd.get("chip").and_then(Value::as_str);
                let group = cmd.get("group").and_then(Value::as_str);
                let filter = cmd.get("filter").and_then(Value::as_str);
                let select = cmd.get("select").and_then(Value::as_str).map(str::to_string).or_else(|| {
                    cmd.get("select").and_then(Value::as_u64).map(|n| n.to_string())
                });
                let fate = cmd.get("fate").and_then(Value::as_str);
                let target = cmd.get("target").and_then(Value::as_str);
                match state.pages.review_mut().configure(state.shell, &catalog, chip, group, filter, select.as_deref(), fate, target) {
                    Ok(res) => (None, Some(Self::make_wait(cmd, 250, true, 2, reply, res))),
                    Err(err) => (Some(json!({ "ok": false, "error": err })), None),
                }
            }
            "collapse" => {
                let Some(target) = cmd.get("target").or_else(|| cmd.get("id")).and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'target' (or 'id')" })), None);
                };
                let mode = cmd.get("mode").or_else(|| cmd.get("state")).and_then(Value::as_str).unwrap_or("toggle");
                match self.exec_collapse(ctx, target, mode) {
                    Ok(res) => {
                        let min_frames = if res.get("clicked_fallback").is_some() { 4 } else { 2 };
                        (None, Some(Self::make_wait(cmd, 180, true, min_frames, reply, res)))
                    }
                    Err(err_json) => (Some(err_json), None),
                }
            }
            "mark" => match exec_mark(state, cmd) {
                Ok(res) => (None, Some(Self::make_wait(cmd, 150, false, 1, reply, res))),
                Err(err) => (Some(json!({ "ok": false, "error": err })), None),
            },
            "modal" => {
                let Some(kind) = cmd.get("kind").or_else(|| cmd.get("name")).and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'kind'" })), None);
                };
                match exec_modal(ctx, state, cmd, kind) {
                    Ok(res) => (None, Some(Self::make_wait(cmd, 250, true, 2, reply, res))),
                    Err(err) => (Some(json!({ "ok": false, "error": err })), None),
                }
            }
            "editor" => {
                let line = cmd.get("line").and_then(Value::as_str);
                let clear = cmd.get("clear").and_then(Value::as_bool).unwrap_or(false);
                let stage = cmd.get("stage").and_then(Value::as_bool).unwrap_or(false);
                match exec_editor(ctx, state, line, clear) {
                    Ok(target_kind) => {
                        let min_frames = if stage {
                            self.queue_key(Key::Enter, Modifiers::NONE, 1);
                            3
                        } else {
                            1
                        };
                        let res = json!({
                            "ok": true,
                            "editor": target_kind,
                            "line": line,
                            "cleared": clear,
                            "staged": stage,
                        });
                        (None, Some(Self::make_wait(cmd, 220, stage, min_frames, reply, res)))
                    }
                    Err(err) => (Some(json!({ "ok": false, "error": err })), None),
                }
            }
            "section" => {
                let Some(section_name) = cmd.get("name").and_then(Value::as_str) else {
                    return (Some(json!({ "ok": false, "error": "missing 'name'" })), None);
                };
                let result = match state.page {
                    Page::Artist(_) => state.pages.artist_mut().set_section(section_name),
                    Page::Grouping(_) => state.pages.grouping_mut().set_section(section_name),
                    _ => Err("section is only supported on Artist and Grouping pages".into()),
                };
                match result {
                    Ok(active) => {
                        let res = json!({ "ok": true, "section": active });
                        (None, Some(Self::make_wait(cmd, 200, true, 1, reply, res)))
                    }
                    Err(err) => (Some(json!({ "ok": false, "error": err })), None),
                }
            }
            "quit" => {
                ctx.send_viewport_cmd(ViewportCommand::Close);
                (Some(json!({ "ok": true })), None)
            }
            other => (Some(json!({ "ok": false, "error": format!("unknown cmd '{other}'") })), None),
        }
    }

    fn exec_inspect(&self, cmd: &Value) -> Value {
        let filter = cmd.get("filter").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
        let role_filter = cmd.get("role").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
        let clickable_only = cmd.get("clickable").and_then(Value::as_bool).unwrap_or(false);
        let modal_only = cmd.get("modal_only").and_then(Value::as_bool).unwrap_or(false);
        let include_occluded = cmd.get("include_occluded").and_then(Value::as_bool).unwrap_or(false);
        let limit = cmd.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;

        let snap = self.inspect.lock().unwrap().clone();
        let filtered: Vec<&InspectElement> = snap
            .elements
            .iter()
            .filter(|el| include_occluded || !el.occluded)
            .filter(|el| !modal_only || el.in_modal)
            .filter(|el| !clickable_only || el.clickable)
            .filter(|el| role_filter.is_empty() || el.role.to_ascii_lowercase().contains(&role_filter))
            .filter(|el| {
                filter.is_empty()
                    || el.searchable_strings().any(|s| s.to_ascii_lowercase().contains(&filter))
            })
            .collect();
        let total = filtered.len();
        let elements: Vec<Value> = filtered.into_iter().take(limit).map(InspectElement::to_json).collect();
        json!({
            "ok": true,
            "modal": snap.modal.as_ref().map(modal_json),
            "count": elements.len(),
            "total": total,
            "elements": elements,
        })
    }

    fn find_text_element(&self, query: &str, exact: bool, index: usize, modal_only: bool) -> Result<(InspectElement, usize), Value> {
        let q = query.trim().to_ascii_lowercase();
        let snap = self.inspect.lock().unwrap().clone();
        let mut matches: Vec<(bool, &InspectElement)> = snap
            .elements
            .iter()
            .filter(|el| !el.occluded)
            .filter(|el| !modal_only || el.in_modal)
            .filter_map(|el| {
                let is_exact = el.searchable_strings().any(|s| s.trim().to_ascii_lowercase() == q);
                let is_sub = !exact && el.searchable_strings().any(|s| s.to_ascii_lowercase().contains(&q));
                (is_exact || is_sub).then_some((is_exact, el))
            })
            .collect();

        matches.sort_by(|(ea, a), (eb, b)| {
            b.in_modal
                .cmp(&a.in_modal)
                .then(b.z_order.cmp(&a.z_order))
                .then(b.clickable.cmp(&a.clickable))
                .then(eb.cmp(ea))
                .then(a.text.len().cmp(&b.text.len()))
                .then(a.rect.min.y.total_cmp(&b.rect.min.y))
                .then(a.rect.min.x.total_cmp(&b.rect.min.x))
        });

        let total = matches.len();
        if let Some((_, el)) = matches.get(index) {
            return Ok(((*el).clone(), total));
        }

        // Build helpful diagnostics with closest visible elements.
        let top_matches: Vec<Value> = snap
            .elements
            .iter()
            .filter(|el| !el.occluded && (!modal_only || el.in_modal) && !el.text.is_empty())
            .take(15)
            .map(InspectElement::to_json)
            .collect();
        Err(json!({
            "ok": false,
            "error": if total == 0 {
                format!("no visible element matching '{query}'")
            } else {
                format!("match index {index} out of range (found {total} matches for '{query}')")
            },
            "match_count": total,
            "top_matches": top_matches,
        }))
    }

    fn find_input_element(&self, target: &str, index: usize, modal_only: bool) -> Result<InspectElement, Value> {
        let q = target.trim().to_ascii_lowercase();
        let snap = self.inspect.lock().unwrap().clone();
        let visible: Vec<&InspectElement> = snap
            .elements
            .iter()
            .filter(|el| !el.occluded && (!modal_only || el.in_modal))
            .collect();
        let is_input = |el: &InspectElement| {
            let r = el.role.to_ascii_lowercase();
            r.contains("textinput") || r.contains("searchinput") || r.contains("passwordinput")
        };

        // 1. Direct match on a TextInput (by placeholder, label, value, or text).
        let mut inputs: Vec<(bool, &InspectElement)> = visible
            .iter()
            .copied()
            .filter(|el| is_input(el))
            .filter_map(|el| {
                let exact = el.searchable_strings().any(|s| s.trim().to_ascii_lowercase() == q);
                let sub = el.searchable_strings().any(|s| s.to_ascii_lowercase().contains(&q));
                (exact || sub).then_some((exact, el))
            })
            .collect();
        inputs.sort_by(|(ea, a), (eb, b)| {
            b.in_modal
                .cmp(&a.in_modal)
                .then(b.z_order.cmp(&a.z_order))
                .then(eb.cmp(ea))
                .then(a.rect.min.y.total_cmp(&b.rect.min.y))
        });
        if let Some((_, el)) = inputs.get(index) {
            return Ok((*el).clone());
        }

        // 2. Match a nearby label (e.g. grid row `Name [____]` or stacked label above input).
        let all_inputs: Vec<&InspectElement> = visible.iter().copied().filter(|el| is_input(el)).collect();
        if let Some(label_el) = visible
            .iter()
            .copied()
            .find(|el| !is_input(el) && el.searchable_strings().any(|s| s.to_ascii_lowercase().contains(&q)))
        {
            let lc = label_el.rect.center();
            let mut nearby: Vec<(f32, &InspectElement)> = all_inputs
                .iter()
                .copied()
                .filter(|inp| inp.in_modal == label_el.in_modal)
                .filter_map(|inp| {
                    let ic = inp.rect.center();
                    let same_row = (ic.y - lc.y).abs() <= 28.0 && inp.rect.min.x >= label_el.rect.min.x;
                    let below = ic.y > lc.y && ic.y - lc.y <= 54.0 && (inp.rect.min.x - label_el.rect.min.x).abs() <= 120.0;
                    if same_row {
                        Some(((inp.rect.min.x - label_el.rect.max.x).abs(), inp))
                    } else if below {
                        Some((200.0 + (ic.y - lc.y), inp))
                    } else {
                        None
                    }
                })
                .collect();
            nearby.sort_by(|a, b| a.0.total_cmp(&b.0));
            if let Some((_, inp)) = nearby.get(index) {
                return Ok((*inp).clone());
            }
        }

        // 3. Fallback: any visible element matching text (if index == 0).
        if let Ok((el, _)) = self.find_text_element(target, false, index, modal_only) {
            return Ok(el);
        }

        let available_inputs: Vec<Value> = all_inputs.into_iter().take(15).map(InspectElement::to_json).collect();
        Err(json!({
            "ok": false,
            "error": format!("no input element matching '{target}'"),
            "available_inputs": available_inputs,
        }))
    }

    fn resolve_scroll_pos(&self, ctx: &egui::Context, cmd: &Value) -> Result<Pos2, String> {
        let rect = ctx.content_rect();
        if let (Some(x), Some(y)) = (cmd.get("x").and_then(Value::as_f64), cmd.get("y").and_then(Value::as_f64)) {
            return Ok(Pos2::new(x as f32, y as f32));
        }
        let modal = crate::ui::modal::active_in_ui(ctx);
        if let Some(target) = cmd.get("target").and_then(Value::as_str) {
            let main_left = (rect.left() + 212.0).min(rect.right());
            let main_bottom = (rect.bottom() - 84.0).max(rect.top());
            let mid_y = (rect.top() + main_bottom) * 0.5;
            return match target.trim().to_ascii_lowercase().as_str() {
                "modal" => modal
                    .map(|m| m.rect.center())
                    .ok_or_else(|| "cannot scroll target 'modal': no modal is open".into()),
                "main" => Ok(Pos2::new((main_left + rect.right()) * 0.5, mid_y)),
                "sidebar" => Ok(Pos2::new(rect.left() + 106.0, mid_y)),
                "left" => Ok(Pos2::new((main_left + 190.0).min(rect.right() - 20.0), mid_y)),
                "right" => Ok(Pos2::new((main_left + 440.0 + rect.right()) * 0.5, mid_y)),
                _ => self
                    .find_text_element(target, false, 0, false)
                    .map(|(el, _)| el.rect.center())
                    .map_err(|_| format!("no visible scroll target matching '{target}'")),
            };
        }
        if let Some(m) = modal {
            return Ok(m.rect.center());
        }
        Ok(Pos2::new(
            cmd.get("x").and_then(Value::as_f64).unwrap_or(rect.center().x as f64) as f32,
            cmd.get("y").and_then(Value::as_f64).unwrap_or(rect.center().y as f64) as f32,
        ))
    }

    fn exec_collapse(&mut self, ctx: &egui::Context, target: &str, mode: &str) -> Result<Value, Value> {
        let want_open: Option<bool> = match mode.trim().to_ascii_lowercase().as_str() {
            "open" | "true" | "on" | "expand" => Some(true),
            "close" | "false" | "off" | "collapse" => Some(false),
            "toggle" | "" => None,
            other => return Err(json!({ "ok": false, "error": format!("unknown collapse mode '{other}' (expected: open, close, toggle)") })),
        };
        let q = target.trim().to_ascii_lowercase();
        let entries = current_collapsing_entries(ctx);

        // 1. Exact salt match, exact title match, or substring match in registered CollapsingHeaders.
        let found = entries
            .iter()
            .find(|e| e.salt.eq_ignore_ascii_case(&q))
            .or_else(|| entries.iter().find(|e| e.title.eq_ignore_ascii_case(&q)))
            .or_else(|| {
                entries
                    .iter()
                    .find(|e| e.salt.to_ascii_lowercase().contains(&q) || e.title.to_ascii_lowercase().contains(&q))
            });

        if let Some(entry) = found {
            let mut cs = egui::collapsing_header::CollapsingState::load_with_default_open(ctx, entry.id, false);
            let next = want_open.unwrap_or(!cs.is_open());
            cs.set_open(next);
            cs.store(ctx);
            ctx.request_repaint();
            return Ok(json!({
                "ok": true,
                "id": entry.salt,
                "title": entry.title,
                "open": next,
            }));
        }

        // 2. Direct `Id::unique(target)` lookup for any CollapsingState keyed by unique ID.
        if let Some(mut cs) = egui::collapsing_header::CollapsingState::load(ctx, egui::Id::unique(target)) {
            let next = want_open.unwrap_or(!cs.is_open());
            cs.set_open(next);
            cs.store(ctx);
            ctx.request_repaint();
            return Ok(json!({ "ok": true, "id": target, "open": next }));
        }

        // 3. Fallback: AccessKit DisclosureTriangle matching target (respects open/close state).
        let disclosure = {
            let snap = self.inspect.lock().unwrap();
            snap.elements
                .iter()
                .filter(|el| !el.occluded && el.role == "DisclosureTriangle")
                .find(|el| el.searchable_strings().any(|s| s.to_ascii_lowercase().contains(&q)))
                .cloned()
        };
        if let Some(el) = disclosure {
            let currently_open = el.toggled.unwrap_or(false);
            let next = want_open.unwrap_or(!currently_open);
            if next != currently_open {
                self.queue_click(el.rect.center(), PointerButton::Primary, Modifiers::NONE, 0);
                return Ok(json!({
                    "ok": true,
                    "title": el.text,
                    "open": next,
                    "clicked_fallback": el.to_json(),
                }));
            }
            return Ok(json!({
                "ok": true,
                "title": el.text,
                "open": currently_open,
                "unchanged": true,
            }));
        }

        // 4. Final fallback: click a matching visible header element by text.
        if let Ok((el, _)) = self.find_text_element(target, false, 0, false) {
            self.queue_click(el.rect.center(), PointerButton::Primary, Modifiers::NONE, 0);
            return Ok(json!({
                "ok": true,
                "clicked_fallback": el.to_json(),
                "mode": mode,
            }));
        }

        let available: Vec<Value> = entries
            .iter()
            .map(|e| {
                let open = egui::collapsing_header::CollapsingState::load(ctx, e.id).map(|cs| cs.is_open());
                json!({ "id": e.salt, "title": e.title, "open": open })
            })
            .collect();
        Err(json!({
            "ok": false,
            "error": format!("no collapsing header matching '{target}'"),
            "available": available,
        }))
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
fn start_control_socket(ctx: egui::Context) -> (Option<PathBuf>, Option<Arc<Mutex<VecDeque<ControlReq>>>>) {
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
    let queue: Arc<Mutex<VecDeque<ControlReq>>> = Arc::new(Mutex::new(VecDeque::new()));
    let q_thread = queue.clone();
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
                            let _ = writer.flush();
                            continue;
                        }
                    };
                    let cmd_ms = cmd
                        .get("timeout_ms")
                        .and_then(Value::as_u64)
                        .or_else(|| cmd.get("ms").and_then(Value::as_u64))
                        .unwrap_or(0);
                    let reply_timeout = Duration::from_millis(cmd_ms.saturating_add(20_000).max(120_000));
                    let (rtx, rrx) = mpsc::channel();
                    q_thread.lock().unwrap().push_back(ControlReq { cmd, reply: rtx });
                    with_suppressed_observe(|| ctx.request_repaint());
                    let resp = rrx
                        .recv_timeout(reply_timeout)
                        .unwrap_or_else(|_| json!({ "ok": false, "error": "app did not respond" }));
                    if writeln!(writer, "{resp}").is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            }
        })
        .ok();
    (Some(path), Some(queue))
}

// ---------------------------------------------------------------------------
// Ready, idle, state, list, and semantic command helpers
// ---------------------------------------------------------------------------

fn is_ready(shell: &Shell) -> bool {
    shell.catalog.value.is_some()
        && !shell.catalog.refreshing
        && shell.account.me.is_some()
        && shell.account.vocab.is_some()
}

fn busy_reasons(ctx: &egui::Context, state: &mut HarnessState<'_>) -> Vec<String> {
    let mut reasons = Vec::new();
    let now = ctx.input(|i| i.time);
    let tasks = crate::ui::task::active_count();
    if tasks > 0 {
        reasons.push(format!("tasks({tasks})"));
    }
    if state.shell.covers.is_busy(now) {
        reasons.push("covers".into());
    }
    if state.shell.track_details.any_refreshing() {
        reasons.push("track_details".into());
    }
    if state.shell.album_details.any_refreshing() {
        reasons.push("album_details".into());
    }
    if state.shell.artist_details.any_refreshing() {
        reasons.push("artist_details".into());
    }
    if state.shell.grouping_details.any_refreshing() {
        reasons.push("grouping_details".into());
    }
    if state.shell.catalog.refreshing {
        reasons.push("catalog".into());
    }
    if state.shell.flags.loading {
        reasons.push("flags".into());
    }
    if state.shell.api.session().is_some() && (state.shell.account.me.is_none() || state.shell.account.vocab.is_none()) {
        reasons.push("account".into());
    }
    if state.shell.original.as_ref().is_some_and(|o| o.loaded.is_none()) {
        reasons.push("original".into());
    }
    if state.pages.review().is_busy() {
        reasons.push("review".into());
    }
    if state.pages.changes.is_loading() {
        reasons.push("changes".into());
    }
    if state.pages.trash.is_busy() {
        reasons.push("trash".into());
    }
    if state.shell.track_editors.values().any(|e| e.is_busy()) || state.pages.any_table_busy() {
        reasons.push("track_editors".into());
    }
    if let Page::Playlist(id) = state.page
        && state.shell.playlists.detail(id).refreshing
    {
        reasons.push("playlist".into());
    }
    reasons
}

fn modal_json(m: &crate::ui::modal::ActiveModal) -> Value {
    json!({
        "id": m.id,
        "title": m.title,
        "rect": [round1(m.rect.min.x), round1(m.rect.min.y), round1(m.rect.width()), round1(m.rect.height())],
    })
}

fn build_state(ctx: &egui::Context, state: &mut HarnessState<'_>) -> Value {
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
        Page::Playlist(id) => state.shell.playlists.list(Some(c)).iter().find(|p| p.id == id).map(|p| p.name.clone()),
        Page::Grouping(id) => c.grouping(id).map(|g| g.name.clone()),
        Page::Extra(id) => c.extras.iter().find(|e| e.id == id).map(|e| e.name.clone()),
        _ => None,
    });
    let active_modal = crate::ui::modal::active_in_ui(ctx);
    let modal_open = state.shell.modal_open || egui::Popup::is_any_open(ctx);
    let account_ready = state.shell.account.me.is_some() && state.shell.account.vocab.is_some();
    let can_edit = state.shell.can_edit();
    let busy = busy_reasons(ctx, state);
    let keys_tab = if ctx.data(|d| d.get_temp::<bool>(egui::Id::unique("keys-tab-commands"))).unwrap_or(false) {
        "commands"
    } else {
        "keys"
    };
    json!({
        "ok": true,
        "logged_in": state.shell.api.session().is_some(),
        "catalog_ready": state.shell.catalog.value.is_some(),
        "account_ready": account_ready,
        "can_edit": can_edit,
        "page": format_page(state.page),
        "page_title": page_title,
        "edit_mode": state.shell.edit_mode,
        "keys_open": *state.keys_open,
        "keys_tab": keys_tab,
        "palette_open": state.pages.palette.is_open(),
        "messages_open": state.shell.messages.open,
        "modal_open": modal_open,
        "modal": active_modal.as_ref().map(modal_json),
        "settings_tab": state.pages.settings.tab_name(),
        "trash_tab": state.pages.trash.tab_name(),
        "trash_kind": state.pages.trash.only_kind(),
        "review_mode": state.pages.review().mode_name(),
        "review_chip": state.pages.review().chip_name(),
        "review_group": state.pages.review().group_name(),
        "artist_section": state.pages.artist().section_name(),
        "grouping_section": state.pages.grouping().section_name(),
        "marked_count": state.pages.marked_count(state.page),
        "busy": busy,
        "theme": state.shell.settings.theme,
        "viewport": [round1(rect.width()), round1(rect.height())],
        "counts": counts,
    })
}

fn build_list(state: &mut HarnessState<'_>, cmd: &Value) -> Value {
    let kind = cmd.get("kind").and_then(Value::as_str).unwrap_or("");
    let query = cmd.get("query").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
    let limit = cmd.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
    let matches = |s: &str| query.is_empty() || s.to_ascii_lowercase().contains(&query);

    if kind == "themes" {
        let mut items: Vec<Value> = theme::PRESETS
            .iter()
            .filter(|(n, _)| matches(n))
            .map(|(n, p)| json!({ "name": n, "light": p.is_light(), "builtin": true, "active": state.shell.settings.theme.eq_ignore_ascii_case(n) }))
            .collect();
        items.extend(
            state
                .shell
                .settings
                .custom_themes
                .iter()
                .filter(|t| matches(&t.name))
                .map(|t| json!({ "name": t.name, "light": t.palette().is_light(), "builtin": false, "active": state.shell.settings.theme.eq_ignore_ascii_case(&t.name) })),
        );
        items.truncate(limit);
        return json!({ "ok": true, "kind": kind, "items": items });
    }
    if kind == "settings_tabs" {
        let items: Vec<Value> = state
            .pages
            .settings
            .tab_names(state.shell)
            .into_iter()
            .filter(|(name, _, _)| matches(name))
            .take(limit)
            .map(|(name, visible, active)| json!({ "name": name, "visible": visible, "active": active }))
            .collect();
        return json!({ "ok": true, "kind": kind, "items": items });
    }

    let Some(cat) = state.shell.catalog.value.clone() else {
        return json!({ "ok": false, "error": "catalog not loaded yet" });
    };

    if kind == "review_chips" {
        let items: Vec<Value> = state
            .pages
            .review_mut()
            .review_chips(state.shell, &cat)
            .into_iter()
            .filter(|v| {
                let id = v.get("id").and_then(Value::as_str).unwrap_or("");
                let label = v.get("label").and_then(Value::as_str).unwrap_or("");
                matches(id) || matches(label)
            })
            .take(limit)
            .collect();
        return json!({ "ok": true, "kind": kind, "items": items });
    }

    if kind == "flags" {
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        for f in state.shell.flags.list.iter() {
            if state.shell.flags.done.contains(&f.id) {
                continue;
            }
            let title = if f.track_title.is_empty() {
                cat.track(f.track_id).map(|t| t.title().to_string()).unwrap_or_default()
            } else {
                f.track_title.clone()
            };
            if matches(&f.kind) || matches(&title) || matches(&f.track_artist) {
                seen.insert(f.id);
                items.push(json!({
                    "flag_id": f.id,
                    "track_id": f.track_id,
                    "track_title": title,
                    "kind": f.kind,
                    "related": f.related,
                }));
                if items.len() >= limit {
                    break;
                }
            }
        }
        if items.len() < limit {
            for (track_id, flags) in &cat.issues {
                let title = cat.track(*track_id).map(|t| t.title().to_string()).unwrap_or_default();
                let artist = cat.track(*track_id).map(|t| t.artist_display().to_string()).unwrap_or_default();
                for (flag_id, flag_kind) in flags {
                    if seen.contains(flag_id) || state.shell.flags.done.contains(flag_id) {
                        continue;
                    }
                    if matches(flag_kind) || matches(&title) || matches(&artist) {
                        seen.insert(*flag_id);
                        items.push(json!({
                            "flag_id": flag_id,
                            "track_id": track_id,
                            "track_title": title,
                            "kind": flag_kind,
                            "related": json!({}),
                        }));
                        if items.len() >= limit {
                            break;
                        }
                    }
                }
                if items.len() >= limit {
                    break;
                }
            }
        }
        return json!({ "ok": true, "kind": kind, "items": items });
    }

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
        "playlists" => state
            .shell
            .playlists
            .list(Some(&cat))
            .iter()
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

fn resolve_theme(name: &str, custom: &[theme::CustomTheme]) -> Result<(String, theme::Palette), Vec<String>> {
    let want = name.trim();
    let mapped = match want.to_ascii_lowercase().as_str() {
        "dark" => "Amber",
        "light" => "Paper",
        _ => want,
    };
    if let Some(t) = custom.iter().find(|t| t.name.eq_ignore_ascii_case(mapped)) {
        return Ok((t.name.clone(), t.palette().into()));
    }
    if let Some((n, p)) = theme::PRESETS.iter().find(|(n, _)| n.eq_ignore_ascii_case(mapped)) {
        return Ok(((*n).to_string(), (*p).into()));
    }
    let mut valid: Vec<String> = theme::PRESETS.iter().map(|(n, _)| (*n).to_string()).collect();
    valid.extend(custom.iter().map(|t| t.name.clone()));
    valid.push("dark (alias for Amber)".into());
    valid.push("light (alias for Paper)".into());
    Err(valid)
}

fn resolve_palette_mode(state: &mut HarnessState<'_>, cmd: &Value, mode_name: &str) -> Result<PaletteMode, String> {
    match mode_name.trim().to_ascii_lowercase().as_str() {
        "search" => Ok(PaletteMode::Search),
        "add_to" | "add-to" => {
            let tracks = resolve_track_ids_arg(state, cmd)?;
            Ok(PaletteMode::AddTo(tracks))
        }
        "remove_from" | "remove-from" => {
            let tracks = resolve_track_ids_arg(state, cmd)?;
            Ok(PaletteMode::RemoveFrom(tracks))
        }
        "name" => {
            let playlist = match cmd.get("playlist").and_then(Value::as_str) {
                Some(s) if !s.trim().is_empty() => Some(Uuid::parse_str(s.trim()).map_err(|_| format!("invalid playlist UUID '{s}'"))?),
                _ => None,
            };
            Ok(PaletteMode::Name(playlist))
        }
        other => Err(format!("unknown palette mode '{other}' (expected: search, add_to, remove_from, name)")),
    }
}

fn resolve_track_ids_arg(state: &mut HarnessState<'_>, cmd: &Value) -> Result<Vec<Uuid>, String> {
    if let Some(arr) = cmd.get("tracks").and_then(Value::as_array) {
        let mut ids = Vec::with_capacity(arr.len());
        for v in arr {
            let s = v.as_str().ok_or("tracks entries must be UUID strings")?;
            ids.push(Uuid::parse_str(s).map_err(|_| format!("invalid track UUID '{s}'"))?);
        }
        if !ids.is_empty() {
            return Ok(ids);
        }
    }
    if let Some(table) = state.pages.active_table_mut(state.page) {
        let ids = table.marked_or_selected_ids();
        if !ids.is_empty() {
            return Ok(ids);
        }
    }
    if let Page::Track(id) = state.page {
        return Ok(vec![id]);
    }
    if let Some(cat) = state.shell.catalog.value.as_deref()
        && let Some(first) = cat.tracks().next()
    {
        return Ok(vec![first.id()]);
    }
    Err("no tracks available for palette mode".into())
}

fn exec_mark(state: &mut HarnessState<'_>, cmd: &Value) -> Result<Value, String> {
    let clear = cmd.get("clear").and_then(Value::as_bool).unwrap_or(false);
    let all = cmd.get("all").and_then(Value::as_bool).unwrap_or(false);
    let indices: Option<Vec<usize>> = cmd
        .get("indices")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| v.as_u64().map(|n| n as usize).ok_or_else(|| "indices must be non-negative integers".to_string()))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    let ids: Option<Vec<Uuid>> = cmd
        .get("ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| {
                    let s = v.as_str().ok_or_else(|| "ids must be UUID strings".to_string())?;
                    Uuid::parse_str(s).map_err(|_| format!("invalid UUID '{s}'"))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;

    if state.page == Page::Review {
        let catalog = state.shell.catalog.value.clone().ok_or("catalog not loaded yet")?;
        let review = state.pages.review_mut();
        if !review.supports_marking() {
            return Err("use the visible marking controls on this Review tab".into());
        }
        let count = if clear {
            review.mark_clear();
            0
        } else if all {
            review.mark_all(state.shell, &catalog)
        } else if let Some(indices) = indices {
            review.mark_indices(state.shell, &catalog, &indices)?
        } else if let Some(ids) = ids {
            review.mark_ids(&ids)
        } else {
            return Err("mark requires one of: 'indices', 'ids', 'all', or 'clear'".into());
        };
        return Ok(json!({ "ok": true, "marked_count": count }));
    }

    let Some(table) = state.pages.active_table_mut(state.page) else {
        return Err(format!("marking is not supported on page '{}'", format_page(state.page)));
    };
    let count = if clear {
        table.mark_clear();
        0
    } else if all {
        table.mark_all()
    } else if let Some(indices) = indices {
        table.mark_indices(&indices)?
    } else if let Some(ids) = ids {
        table.mark_ids(&ids)
    } else {
        return Err("mark requires one of: 'indices', 'ids', 'all', or 'clear'".into());
    };
    Ok(json!({ "ok": true, "marked_count": count }))
}

fn resolve_track_query(shell: &Shell, arg: &str, exclude: Option<Uuid>) -> Result<Uuid, String> {
    if let Ok(id) = Uuid::parse_str(arg.trim()) {
        return Ok(id);
    }
    let cat = shell.catalog.value.as_deref().ok_or("catalog not loaded yet")?;
    if let Ok(idx) = arg.trim().parse::<usize>() {
        return cat
            .tracks()
            .nth(idx)
            .map(|t| t.id())
            .ok_or_else(|| format!("track index {idx} out of range"));
    }
    let q = arg.trim().to_ascii_lowercase();
    cat.tracks()
        .find(|t| Some(t.id()) != exclude && (t.title().to_ascii_lowercase().contains(&q) || t.artist_display().to_ascii_lowercase().contains(&q)))
        .map(|t| t.id())
        .ok_or_else(|| format!("no track matching '{arg}'"))
}

fn resolve_album_query(shell: &Shell, arg: Option<&str>, exclude: Uuid) -> Result<Uuid, String> {
    let cat = shell.catalog.value.as_deref().ok_or("catalog not loaded yet")?;
    let Some(arg) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
        return cat
            .albums()
            .find(|a| a.id() != exclude)
            .map(|a| a.id())
            .ok_or_else(|| "no other album in catalog to merge into".into());
    };
    if let Ok(id) = Uuid::parse_str(arg) {
        if id == exclude {
            return Err("cannot merge an album into itself".into());
        }
        return Ok(id);
    }
    if let Ok(idx) = arg.parse::<usize>() {
        let album = cat.albums().nth(idx).ok_or_else(|| format!("album index {idx} out of range"))?;
        if album.id() == exclude {
            return Err("cannot merge an album into itself".into());
        }
        return Ok(album.id());
    }
    let q = arg.to_ascii_lowercase();
    cat.albums()
        .find(|a| a.id() != exclude && (a.title().to_ascii_lowercase().contains(&q) || a.artist_display().to_ascii_lowercase().contains(&q)))
        .map(|a| a.id())
        .ok_or_else(|| format!("no album matching '{arg}'"))
}

fn resolve_artist_query(shell: &Shell, arg: Option<&str>, exclude: Uuid) -> Result<Uuid, String> {
    let cat = shell.catalog.value.as_deref().ok_or("catalog not loaded yet")?;
    let Some(arg) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
        return cat
            .artists
            .iter()
            .find(|a| a.id != exclude)
            .map(|a| a.id)
            .ok_or_else(|| "no other artist in catalog to merge into".into());
    };
    if let Ok(id) = Uuid::parse_str(arg) {
        if id == exclude {
            return Err("cannot merge an artist into itself".into());
        }
        return Ok(id);
    }
    if let Ok(idx) = arg.parse::<usize>() {
        let artist = cat.artists.get(idx).ok_or_else(|| format!("artist index {idx} out of range"))?;
        if artist.id == exclude {
            return Err("cannot merge an artist into itself".into());
        }
        return Ok(artist.id);
    }
    let q = arg.to_ascii_lowercase();
    cat.artists
        .iter()
        .find(|a| a.id != exclude && (a.name.to_ascii_lowercase().contains(&q) || a.label().to_ascii_lowercase().contains(&q)))
        .map(|a| a.id)
        .ok_or_else(|| format!("no artist matching '{arg}'"))
}

fn exec_modal(ctx: &egui::Context, state: &mut HarnessState<'_>, cmd: &Value, kind: &str) -> Result<Value, String> {
    let want = kind.trim().to_ascii_lowercase();
    match want.as_str() {
        "close" => {
            state.shell.original = None;
            state.shell.gallery = None;
            state.shell.watching = None;
            *state.share_dialog = None;
            *state.keys_open = false;
            state.shell.messages.open = false;
            state.pages.close_modals();
            egui::Popup::close_all(ctx);
            Ok(json!({ "ok": true, "modal": "closed" }))
        }
        "bulk_edit" | "bulk-edit" => {
            let Some(table) = state.pages.active_table_mut(state.page) else {
                return Err(format!("bulk_edit requires a track table page (currently on '{}')", format_page(state.page)));
            };
            if table.marked_count() > 0 {
                table.marking_mut().open_bulk_modal(None);
                Ok(json!({ "ok": true, "modal": "bulk_edit", "marked_count": table.marked_count() }))
            } else if let Some(id) = table.marked_or_selected_ids().into_iter().next() {
                table.marking_mut().open_bulk_modal(Some(id));
                Ok(json!({ "ok": true, "modal": "bulk_edit", "quick": id }))
            } else {
                Err("no tracks shown to open bulk_edit on".into())
            }
        }
        "merge" => {
            let left_arg = cmd.get("left").and_then(Value::as_str);
            let right_arg = cmd.get("right").and_then(Value::as_str);
            let left = left_arg.map(|s| resolve_track_query(state.shell, s, None)).transpose()?;
            let right = right_arg.map(|s| resolve_track_query(state.shell, s, left)).transpose()?;
            match state.page {
                Page::Track(id) => {
                    if !state.shell.edit_mode {
                        return Err("merge on a track page requires edit mode (run 'edit on' first)".into());
                    }
                    let l = left.unwrap_or(id);
                    let r = match right {
                        Some(r) => r,
                        None => {
                            let cat = state.shell.catalog.value.as_deref().ok_or("catalog not loaded yet")?;
                            cat.tracks().find(|t| t.id() != l).map(|t| t.id()).ok_or("no second track in catalog")?
                        }
                    };
                    state.pages.track_mut().open_merge(l, r);
                    Ok(json!({ "ok": true, "modal": "merge", "left": l, "right": r }))
                }
                Page::Review => {
                    let catalog = state.shell.catalog.value.clone().ok_or("catalog not loaded yet")?;
                    let (l, r) = state.pages.review_mut().open_merge_pair(state.shell, &catalog, left, right)?;
                    Ok(json!({ "ok": true, "modal": "merge", "left": l, "right": r }))
                }
                _ => {
                    if !state.shell.edit_mode {
                        return Err("merge popup on a track list requires edit mode (run 'edit on' first)".into());
                    }
                    let Some(table) = state.pages.active_table_mut(state.page) else {
                        return Err(format!("merge is not supported on page '{}'", format_page(state.page)));
                    };
                    let (l, r) = match (left, right) {
                        (Some(l), Some(r)) => (l, r),
                        _ => table
                            .first_two_ids()
                            .ok_or("need two tracks (mark two tracks or pass --left and --right)")?,
                    };
                    table.marking_mut().open_merge_modal(l, r);
                    Ok(json!({ "ok": true, "modal": "merge", "left": l, "right": r }))
                }
            }
        }
        "album_merge" | "album-merge" => {
            let Page::Album(id) = state.page else {
                return Err("album_merge requires being on an Album page".into());
            };
            if !state.shell.edit_mode {
                return Err("album_merge requires edit mode (run 'edit on' first)".into());
            }
            let into = resolve_album_query(state.shell, cmd.get("into").and_then(Value::as_str), id)?;
            state.pages.album_mut().open_merge(id, into);
            Ok(json!({ "ok": true, "modal": "album_merge", "from": id, "into": into }))
        }
        "artist_merge" | "artist-merge" => {
            let Page::Artist(id) = state.page else {
                return Err("artist_merge requires being on an Artist page".into());
            };
            if !state.shell.edit_mode {
                return Err("artist_merge requires edit mode (run 'edit on' first)".into());
            }
            let into = resolve_artist_query(state.shell, cmd.get("into").and_then(Value::as_str), id)?;
            state.pages.artist_mut().open_merge(id, into);
            Ok(json!({ "ok": true, "modal": "artist_merge", "from": id, "into": into }))
        }
        "credited_as" | "credited-as" => match state.page {
            Page::Review => {
                let catalog = state.shell.catalog.value.clone().ok_or("catalog not loaded yet")?;
                let tracks = state.pages.review_mut().marked_or_selected_ids(state.shell, &catalog);
                if tracks.is_empty() {
                    return Err("no tracks available on Review for credited_as".into());
                }
                state.pages.review_mut().marking_mut().open_credited_as_modal(tracks.clone());
                Ok(json!({ "ok": true, "modal": "credited_as", "tracks": tracks.len() }))
            }
            Page::Artist(id) => {
                let marked = state.pages.artist_mut().active_table_mut().marked_or_selected_ids();
                let tracks = if !marked.is_empty() {
                    marked
                } else {
                    let cat = state.shell.catalog.value.as_deref().ok_or("catalog not loaded yet")?;
                    cat.artist_tracks(id).iter().map(|&t| cat.track_at(t).id()).collect()
                };
                if tracks.is_empty() {
                    return Err("no tracks available on Artist page for credited_as".into());
                }
                state.pages.artist_mut().open_credited_as(tracks.clone());
                Ok(json!({ "ok": true, "modal": "credited_as", "tracks": tracks.len() }))
            }
            _ => {
                if !state.shell.edit_mode {
                    return Err("credited_as popup on a track list requires edit mode (run 'edit on' first)".into());
                }
                let Some(table) = state.pages.active_table_mut(state.page) else {
                    return Err(format!("credited_as is not supported on page '{}'", format_page(state.page)));
                };
                let tracks = table.marked_or_selected_ids();
                if tracks.is_empty() {
                    return Err("no tracks available for credited_as".into());
                }
                table.marking_mut().open_credited_as_modal(tracks.clone());
                Ok(json!({ "ok": true, "modal": "credited_as", "tracks": tracks.len() }))
            }
        },
        "mark_og" | "mark-og" => match state.page {
            Page::Review => {
                let catalog = state.shell.catalog.value.clone().ok_or("catalog not loaded yet")?;
                let tracks = state.pages.review_mut().marked_or_selected_ids(state.shell, &catalog);
                if tracks.is_empty() {
                    return Err("no tracks available on Review for mark_og".into());
                }
                state.pages.review_mut().marking_mut().open_mark_og_modal(state.shell, tracks.clone());
                Ok(json!({ "ok": true, "modal": "mark_og", "tracks": tracks.len() }))
            }
            _ => {
                if !state.shell.edit_mode {
                    return Err("mark_og popup on a track list requires edit mode (run 'edit on' first)".into());
                }
                let Some(table) = state.pages.active_table_mut(state.page) else {
                    return Err(format!("mark_og is not supported on page '{}'", format_page(state.page)));
                };
                let tracks = table.marked_or_selected_ids();
                if tracks.is_empty() {
                    return Err("no tracks available for mark_og".into());
                }
                table.marking_mut().open_mark_og_modal(state.shell, tracks.clone());
                Ok(json!({ "ok": true, "modal": "mark_og", "tracks": tracks.len() }))
            }
        },
        "review_bulk" | "review-bulk" => {
            if state.page != Page::Review {
                return Err("review_bulk requires being on the Review page".into());
            }
            let catalog = state.shell.catalog.value.clone().ok_or("catalog not loaded yet")?;
            state.pages.review_mut().open_review_bulk(state.shell, &catalog)?;
            Ok(json!({ "ok": true, "modal": "review_bulk" }))
        }
        "to_extra" | "to-extra" => {
            let Page::Track(id) = state.page else {
                return Err("to_extra requires being on a Track page".into());
            };
            if !state.shell.edit_mode {
                return Err("to_extra requires edit mode (run 'edit on' first)".into());
            }
            let title = state
                .shell
                .catalog
                .value
                .as_deref()
                .and_then(|c| c.track(id).map(|t| t.title().to_string()))
                .or_else(|| state.shell.track_details.get(id).value.as_ref().map(|d| d.title.clone()))
                .unwrap_or_default();
            state.pages.track_mut().open_to_extra(id, &title);
            Ok(json!({ "ok": true, "modal": "to_extra", "track": id }))
        }
        "to_collective" | "to-collective" => {
            let Page::Artist(id) = state.page else {
                return Err("to_collective requires being on an Artist page".into());
            };
            state.pages.artist_mut().open_to_collective(state.shell, id);
            Ok(json!({ "ok": true, "modal": "to_collective", "artist": id }))
        }
        "share" => {
            let target = match state.page {
                Page::Track(id) => Some(crate::links::Target::Track(id)),
                Page::Album(id) => Some(crate::links::Target::Album(id)),
                _ => state.shell.list_target.filter(|t| !matches!(t, crate::links::Target::Artist(_))),
            };
            let Some(target) = target else {
                return Err("share requires a Track or Album page (or a selected track/album in a list)".into());
            };
            state.shell.act(Action::CopyShareLink(target));
            Ok(json!({ "ok": true, "modal": "share" }))
        }
        "original" => {
            let cover = match state.page {
                Page::Track(id) => state
                    .shell
                    .catalog
                    .value
                    .as_deref()
                    .and_then(|c| c.track(id)?.cover())
                    .or_else(|| state.shell.track_details.get(id).value.as_ref()?.covers.first()?.cover()),
                Page::Album(id) => state
                    .shell
                    .catalog
                    .value
                    .as_deref()
                    .and_then(|c| c.album(id)?.cover())
                    .or_else(|| state.shell.album_details.get(id).value.as_ref()?.covers.first()?.cover()),
                Page::Extra(id) => state
                    .shell
                    .catalog
                    .value
                    .as_deref()
                    .and_then(|c| c.extras.iter().find(|e| e.id == id)?.thumb()),
                _ => state
                    .shell
                    .catalog
                    .value
                    .as_deref()
                    .and_then(|c| c.albums().find_map(|a| a.cover())),
            };
            let Some(cover) = cover else {
                return Err("no cover image found on the current page".into());
            };
            state.shell.open_original(ctx, cover);
            Ok(json!({ "ok": true, "modal": "original" }))
        }
        "lyrics_sync" | "lyrics-sync" => {
            if !matches!(state.page, Page::Track(_)) {
                return Err("lyrics_sync requires being on a Track page".into());
            }
            if !state.shell.edit_mode {
                return Err("lyrics_sync requires edit mode (run 'edit on' first)".into());
            }
            state.pages.track_mut().open_lyrics_sync();
            Ok(json!({ "ok": true, "modal": "lyrics_sync" }))
        }
        "lyrics_calibrate" | "lyrics-calibrate" => {
            if state.page != Page::Settings {
                return Err("lyrics_calibrate requires being on the Settings page (run 'go settings' first)".into());
            }
            state.pages.settings.open_calibrator(state.shell);
            Ok(json!({ "ok": true, "modal": "lyrics_calibrate" }))
        }
        "compare_local" | "compare-local" => {
            let Page::Track(id) = state.page else {
                return Err("compare_local requires being on a Track page".into());
            };
            let Some(file) = cmd.get("file").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
                return Err("compare_local requires 'file' path".into());
            };
            let path = PathBuf::from(file);
            if !path.is_file() {
                return Err(format!("compare_local file does not exist: {}", path.display()));
            }
            state.pages.track_mut().open_compare_local(state.shell, id, path);
            Ok(json!({ "ok": true, "modal": "compare_local", "file": file }))
        }
        "attach_extra" | "attach-extra" => {
            if !state.shell.edit_mode {
                return Err("attach_extra requires edit mode (run 'edit on' first)".into());
            }
            match state.page {
                Page::Track(id) => state.pages.track_mut().open_attach_extra(id),
                Page::Album(id) => state.pages.album_mut().open_attach_extra(id),
                Page::Artist(id) => state.pages.artist_mut().open_attach_extra(id),
                Page::Grouping(id) => state.pages.grouping_mut().open_attach_extra(id),
                _ => return Err(format!("attach_extra is not supported on page '{}'", format_page(state.page))),
            }
            Ok(json!({ "ok": true, "modal": "attach_extra" }))
        }
        "note" => {
            if !state.shell.edit_mode {
                return Err("note requires edit mode (run 'edit on' first)".into());
            }
            let title = cmd.get("title").and_then(Value::as_str).unwrap_or("");
            match state.page {
                Page::Track(id) => state.pages.track_mut().open_note(id, title),
                Page::Album(id) => state.pages.album_mut().open_note(id, title),
                Page::Artist(id) => state.pages.artist_mut().open_note(id, title),
                _ => return Err(format!("note is not supported on page '{}'", format_page(state.page))),
            }
            Ok(json!({ "ok": true, "modal": "note" }))
        }
        other => Err(format!(
            "unknown modal '{other}' (expected: bulk_edit, merge, album_merge, artist_merge, credited_as, mark_og, review_bulk, to_extra, to_collective, share, original, lyrics_sync, lyrics_calibrate, compare_local, attach_extra, note, close)"
        )),
    }
}

fn exec_editor(ctx: &egui::Context, state: &mut HarnessState<'_>, line: Option<&str>, clear: bool) -> Result<&'static str, String> {
    // 1. Active CreditedAs popup commandline (if open).
    if let Some(cl) = match state.page {
        Page::Artist(_) => state.pages.artist_mut().active_credited_as_cl_mut(),
        Page::Review => state.pages.review_mut().marking_mut().active_credited_as_cl_mut(),
        _ => state
            .pages
            .active_table_mut(state.page)
            .and_then(|t| t.marking_mut().active_credited_as_cl_mut()),
    } {
        if clear {
            cl.text.clear();
        }
        if let Some(line) = line {
            cl.text = line.to_string();
        }
        cl.highlighted = 0;
        cl.focus = true;
        cl.gently = false;
        cl.place_cursor = true;
        cl.cursor_to_end(ctx);
        return Ok("credited_as");
    }

    // 2. Active bulk TrackEditor popup (or Review in-place bulk editor).
    if let Some(editor) = match state.page {
        Page::Artist(_) => state.pages.artist_mut().active_bulk_editor_mut(),
        Page::Review => state.pages.review_mut().marking_mut().active_bulk_editor_mut(),
        _ => state
            .pages
            .active_table_mut(state.page)
            .and_then(|t| t.marking_mut().active_bulk_editor_mut()),
    } {
        editor.set_commandline(ctx, line, clear);
        return Ok("bulk_track_editor");
    }

    // 3. Page-native commandline (Track, Album, Artist, Review).
    match state.page {
        Page::Track(id) => {
            state.shell.track_editors.entry(id).or_default().set_commandline(ctx, line, clear);
            Ok("track_editor")
        }
        Page::Album(_) => {
            state.pages.album_mut().commands_mut().set_commandline(ctx, line, clear);
            Ok("album_commands")
        }
        Page::Artist(_) => {
            state.pages.artist_mut().commands_mut().set_commandline(ctx, line, clear);
            Ok("artist_commands")
        }
        Page::Review => {
            if let Some(editor) = state.pages.review_mut().active_not_imported_editor_mut() {
                editor.set_commandline(ctx, line, clear);
                return Ok("not_imported_editor");
            }
            if let Some(id) = state.pages.review().selected_track() {
                state.shell.track_editors.entry(id).or_default().set_commandline(ctx, line, clear);
                return Ok("review_track_editor");
            }
            Err("no active track editor on Review (select a flagged track or open a not-imported draft)".into())
        }
        _ => Err(format!("no active commandline editor on page '{}'", format_page(state.page))),
    }
}

fn parse_pointer_button(cmd: &Value) -> PointerButton {
    match cmd.get("button").and_then(Value::as_str).unwrap_or("left") {
        "right" => PointerButton::Secondary,
        "middle" => PointerButton::Middle,
        _ => PointerButton::Primary,
    }
}

fn parse_modifiers(cmd: &Value) -> Modifiers {
    let ctrl = cmd.get("ctrl").and_then(Value::as_bool).unwrap_or(false);
    Modifiers {
        alt: cmd.get("alt").and_then(Value::as_bool).unwrap_or(false),
        ctrl,
        shift: cmd.get("shift").and_then(Value::as_bool).unwrap_or(false),
        mac_cmd: false,
        command: ctrl,
    }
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
                let label = shell.playlists.list(cat).iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_else(|| id.to_string());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_theme_handles_aliases_case_and_unknowns() {
        let custom = vec![theme::CustomTheme::new("My Custom".into(), theme::PRESETS[1].1)];
        let (name, _) = resolve_theme("dark", &custom).unwrap();
        assert_eq!(name, "Amber");
        let (name, p) = resolve_theme("LIGHT", &custom).unwrap();
        assert_eq!(name, "Paper");
        assert!(p.light);
        let (name, _) = resolve_theme("ocean", &custom).unwrap();
        assert_eq!(name, "Ocean");
        let (name, _) = resolve_theme("my custom", &custom).unwrap();
        assert_eq!(name, "My Custom");
        let valid = resolve_theme("nonexistent", &custom).unwrap_err();
        assert!(valid.iter().any(|v| v == "Amber"));
        assert!(valid.iter().any(|v| v == "My Custom"));
    }

    #[test]
    fn inspect_plugin_tracks_modal_and_occluded_elements() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        ctx.enable_accesskit();
        let snap = Arc::new(Mutex::new(InspectSnapshot::default()));
        ctx.add_plugin(InspectPlugin::new(snap.clone()));

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0));
        let mut query = String::new();
        let mut time = 0.0f64;
        let mut run_frame = |show_modal: bool| {
            time += 0.25;
            let input = egui::RawInput { screen_rect: Some(screen), time: Some(time), ..Default::default() };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = ui.button("Background Button");
                    ui.add(egui::TextEdit::singleline(&mut query).hint_text("Search library"));
                });
                if show_modal {
                    crate::ui::modal::show(ui.ctx(), "test-modal", "Modal Title", Vec2::new(400.0, 260.0), |ui| {
                        let _ = ui.button("Modal Action");
                    });
                }
            });
            out.textures_delta.clear();
        };

        // Pass 1 without modal: background button and input are visible and not in_modal.
        run_frame(false);
        {
            let s = snap.lock().unwrap();
            assert!(s.modal.is_none());
            assert!(s.elements.iter().any(|e| e.text == "Background Button" && !e.in_modal && !e.occluded && e.clickable));
            assert!(s.elements.iter().any(|e| e.role.contains("TextInput") && e.placeholder.as_deref() == Some("Search library")));
        }

        // Pass 2 with modal: first frame runs Area's sizing pass, second frame paints visibly.
        run_frame(true);
        run_frame(true);
        {
            let s = snap.lock().unwrap();
            assert_eq!(s.modal.as_ref().map(|m| m.id.as_str()), Some("test-modal"));
            assert!(
                s.elements.iter().any(|e| e.text == "Modal Action" && e.in_modal && !e.occluded && e.clickable),
                "modal elements: {:#?}",
                s.elements
            );
            assert!(
                s.elements.iter().any(|e| e.text == "Background Button" && !e.in_modal && e.occluded),
                "bg elements: {:#?}",
                s.elements
            );
        }

        // Pass 3 modal closed: active modal clears immediately without 1-frame lag.
        run_frame(false);
        {
            let s = snap.lock().unwrap();
            assert!(s.modal.is_none());
        }
    }

    #[test]
    fn collapsing_registry_toggles_actual_scoped_id() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let mut body_drawn = false;
        let mut time = 0.0f64;
        let mut run_frame = |body_drawn: &mut bool| {
            *body_drawn = false;
            time += 0.1;
            let input = egui::RawInput { screen_rect: Some(screen), time: Some(time), ..Default::default() };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let shown = egui::CollapsingHeader::new("Proposed lost songs (3)")
                        .id_salt("review-proposed-lost")
                        .show(ui, |ui| {
                            *body_drawn = true;
                            ui.label("Hidden child");
                        });
                    register_collapsing_id(ui, shown.header_response.id, "review-proposed-lost", "Proposed lost songs (3)");
                });
            });
            out.textures_delta.clear();
        };

        run_frame(&mut body_drawn);
        assert!(!body_drawn, "closed by default");

        let entries = current_collapsing_entries(&ctx);
        assert_eq!(entries.len(), 1);
        let mut cs = egui::collapsing_header::CollapsingState::load_with_default_open(&ctx, entries[0].id, false);
        cs.set_open(true);
        cs.store(&ctx);

        run_frame(&mut body_drawn);
        run_frame(&mut body_drawn);
        assert!(body_drawn, "opened via registered scoped id");
    }

    #[test]
    fn repaint_observer_ignores_harness_paint_while_hidden_and_delayed_blinks() {
        let ctx = egui::Context::default();
        let last_app_pass = Arc::new(AtomicU64::new(u64::MAX));
        let slot = last_app_pass.clone();
        ctx.set_repaint_observer(move |info| {
            if info.delay == Duration::ZERO && SUPPRESS_REPAINT_OBSERVE.with(|d| d.get() == 0) {
                slot.store(info.current_cumulative_pass_nr, Ordering::Release);
            }
        });

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0));
        // Frame 1: harness sends RequestPaintWhileHidden + delayed repaint (like cursor blink).
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            with_suppressed_observe(|| {
                ui.ctx().send_viewport_cmd(ViewportCommand::RequestPaintWhileHidden);
            });
            ui.ctx().request_repaint_after(Duration::from_millis(500));
            assert_ne!(last_app_pass.load(Ordering::Acquire), ui.ctx().cumulative_pass_nr());
        });
        out.textures_delta.clear();

        // Frame 2: app animation calls immediate request_repaint().
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            with_suppressed_observe(|| {
                ui.ctx().send_viewport_cmd(ViewportCommand::RequestPaintWhileHidden);
            });
            ui.ctx().request_repaint();
            assert_eq!(last_app_pass.load(Ordering::Acquire), ui.ctx().cumulative_pass_nr());
        });
        out.textures_delta.clear();

        // Frame 3: app stops animating -> immediately quiet again even while RequestPaintWhileHidden runs.
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            with_suppressed_observe(|| {
                ui.ctx().send_viewport_cmd(ViewportCommand::RequestPaintWhileHidden);
            });
            assert_ne!(last_app_pass.load(Ordering::Acquire), ui.ctx().cumulative_pass_nr());
        });
        out.textures_delta.clear();
    }
}
