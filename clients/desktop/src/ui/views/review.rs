//! The Review page (6): the workbench for fixing the library, hands on the keyboard.
//!
//! Left, the tracks that need a look: every track with an open review flag, each saying
//! why. The flags are the server's, all kinds alike: those ingest and merges raise (fix
//! later, possible duplicate, ambiguous artist, artist merged) and those the server
//! raises itself for what a track is missing (no title, artists, album, cover, release
//! date), with their names from `/api/vocab`. Which tracks have which comes with the
//! library kept on this computer (`Catalog::issues`), so filtering and counting are
//! instant even for the whole library. Filter by flag kind or text and group by folder,
//! note, artist or kind. Other tabs open their own workbenches.
//!
//! Right, the selected track's form, with the cursor already in the first field that
//! needs fixing, and the file's name, folder and tags to fix from.
//!
//! A proposal (changes a tool suggests) shows what it would change and why, to adopt or
//! reject (`review_proposal`). A track that may be a lost song shows that lost song, to say
//! whether it is. The proposals tabs show lost songs a tool found (`review_lost`) and
//! tools' proposed changes to artists, albums, accounts and lost songs (`review_proposals`).
//!
//! Keys: Ctrl+Enter saves; then, if the server says nothing's missing anymore, "fix
//! later" is marked done and the next track comes. Ctrl+↓/↑ next/previous (anywhere);
//! outside text fields also j/k or ↓/↑, Space plays the track (or pauses it), u skips, d (Ctrl+D anywhere)
//! marks its flags done (of the chip's kind, if one's chosen). Ctrl+M compares a possible
//! duplicate side by side (to merge), and closes it again. b (or "Bulk…"), with a chip
//! chosen: the bulk tools for the marked tracks, else what's shown (`review_bulk`).
//!
//! Marking many, as in a track table (`marking`, the same tools): the box in front of a
//! row, `x`, or Ctrl+click marks or unmarks one; Shift+click or Shift+↑/↓ a range; Ctrl+A
//! everything shown; Esc clears. While any are marked, the change for all of them
//! (`edit::editor`) takes the place of the one track's form (Ctrl+E: the cursor in it;
//! Ctrl+Enter is its own then); Ctrl+M merges the two marked. Marking doesn't change
//! which track is selected (a plain click does): unmarking them all brings its form back.
//! A marked track that leaves the list for good (fixed, marked done, merged away) leaves
//! the marks too, and so does one the bulk tools settled (its flags of the chip's kind),
//! though other flags keep it in the list; one only hidden by a chip or the filter stays
//! marked.

use std::collections::HashMap;
use std::sync::Arc;

use eframe::egui::{self, Key, Modifiers, RichText, Sense, Vec2};
use uuid::Uuid;

use super::merge::{MergeView, Outcome};
use crate::account::Vocab;
use crate::catalog::Catalog;
use crate::playback::PlayerView;
use crate::review::Flag;
use crate::ui::theme::{bold, font, medium, semibold, PALETTE as P};
use crate::ui::{playing_track, widgets, Action, Shell};

const ROW: f32 = 46.0;
const DETAIL_MAX_WIDTH: f32 = 1200.0;

pub(super) fn split_workbench(rest: egui::Rect) -> (egui::Rect, egui::Rect) {
    let list_width = (rest.width() * 0.28).clamp(240.0, 480.0);
    let list = egui::Rect::from_min_size(rest.min, Vec2::new(list_width, rest.height()));
    let detail_left = list.right() + 24.0;
    let detail = egui::Rect::from_min_max(
        egui::pos2(detail_left, rest.top()),
        egui::pos2(rest.right().min(detail_left + DETAIL_MAX_WIDTH), rest.bottom()),
    );
    (list, detail)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
enum Mode {
    #[default]
    Flags,
    ToolProposals,
    ProposedLost,
    Unlinked,
    DuplicateCovers,
    NotImported,
    Unused,
}

impl Mode {
    const ALL: [Self; 7] = [
        Self::Flags, Self::ToolProposals, Self::ProposedLost, Self::Unlinked,
        Self::DuplicateCovers, Self::NotImported, Self::Unused,
    ];

    #[cfg(debug_assertions)]
    fn id(self) -> &'static str {
        match self {
            Self::Flags => "flags",
            Self::ToolProposals => "tool_proposals",
            Self::ProposedLost => "proposed_lost",
            Self::Unlinked => "unlinked_extras",
            Self::DuplicateCovers => "duplicate_covers",
            Self::NotImported => "not_imported",
            Self::Unused => "unused",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Flags => "Track flags",
            Self::ToolProposals => "Proposals from tools",
            Self::ProposedLost => "Proposed lost songs",
            Self::Unlinked => "Unlinked extras",
            Self::DuplicateCovers => "Duplicate covers",
            Self::NotImported => "Didn't import",
            Self::Unused => "Nobody uses",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Group {
    #[default]
    Folder,
    Note,
    Artist,
    Kind,
    None,
}

impl Group {
    const ALL: [Group; 5] = [Group::Folder, Group::Note, Group::Artist, Group::Kind, Group::None];

    fn name(self) -> &'static str {
        match self {
            Group::Folder => "folder",
            Group::Note => "import note",
            Group::Artist => "artist",
            Group::Kind => "kind of flag",
            Group::None => "nothing",
        }
    }
}

/// A track in the list: its place in the catalog, the kinds of its open flags (in the
/// server's order), and the group it's in. (Copied, not positions in a flag list: those
/// change the moment a flag is marked done, before the rows are made again.)
struct Entry {
    track: u32,
    kinds: Vec<String>,
    group: String,
}

enum Row {
    Header(String, usize),
    Track(usize),
}

#[derive(Default)]
pub struct Review {
    mode: Mode,
    group: Group,
    covers_by_artist: bool,
    /// Only tracks with a flag of this kind (a chip); None: every track with any.
    only: Option<String>,
    /// `only` starts as "fix later" (the first time the page is shown).
    started: bool,
    filter: String,
    filter_pins: super::FilterPins,
    mode_filters: HashMap<Mode, String>,
    entries: Vec<Entry>,
    rows: Vec<Row>,
    /// How many tracks have each kind (before `only` narrows the list).
    counts: HashMap<String, usize>,
    /// What the list was built from: (catalog generation, flags version, filters).
    built_for: Option<(u64, u64, String)>,
    selected: Option<Uuid>,
    /// Where the selected track was in the list (to go on from there once it's left it).
    selected_at: usize,
    /// Scroll the list to the selected track.
    scroll_to_selected: bool,
    /// Put the line that fixes the first thing missing in the editor (once it's there).
    focus_first: bool,
    /// The line last prefilled for a flag: (the track, the flag's kind, the line).
    prefilled: Option<(Uuid, String, String)>,
    /// Tracks fixed or marked done here, this session.
    done: usize,
    notice: Option<String>,
    asked_flags: bool,
    /// Two tracks side by side, to merge (in place of the form).
    merge: Option<MergeView>,
    /// Pairs judged "not the same" here: (the flagged track, the other). A duplicate flag
    /// is settled once every track it names has been judged.
    not_same: std::collections::HashSet<(Uuid, Uuid)>,
    /// Tracks merged away here: gone from the list and from other flags' suggestions at
    /// once (the server's lists catch up a moment later).
    merged_away: std::collections::HashSet<Uuid>,
    /// Just applied: (the track, its automatic flags then, the library's generation then).
    /// What it's missing until the library catches up (the library's flags are older).
    fresh: Option<(Uuid, Vec<String>, u64)>,
    /// The bulk tools, open.
    bulk: Option<super::review_bulk::ReviewBulk>,
    /// The kind and the marked tracks the bulk tools were last opened on. One left with no
    /// open flag of the kind (adopted, rejected, marked done) leaves the marks: the chip
    /// hides it now, and another kind's flag would keep it marked out of sight.
    bulk_ran_on: Option<(String, std::collections::HashSet<Uuid>)>,
    /// Marked tracks, and the tools for them (as in a track table).
    marking: super::marking::Marking,
    /// Files that didn't import.
    not_imported: super::not_imported::NotImported,
    /// Duplicate covers waiting for visual comparison & merge.
    duplicate_covers: super::review_covers::DuplicateCovers,
    asked_duplicate_covers: bool,
    /// Extras linked to nothing (videos imported from disk…), shown in place of the list.
    unlinked: super::unlinked_extras::UnlinkedExtras,
    asked_not_imported: bool,
    /// Proposals' adopting and rejecting.
    proposals: super::review_proposal::Proposals,
    /// Tracks that may be lost songs.
    lost_found: super::review_lost::LostFound,
    proposed_lost: super::review_lost::ProposedLost,
    /// Tools' proposals about artists, accounts and lost songs.
    tool_proposals: super::review_proposals::ProposalsFromTools,
}

impl Review {
    #[cfg(debug_assertions)]
    pub fn mode_name(&self) -> &'static str {
        self.mode.id()
    }

    #[cfg(debug_assertions)]
    pub fn chip_name(&self) -> Option<&str> {
        if self.mode == Mode::Flags { self.only.as_deref() } else { Some(self.mode.id()) }
    }

    #[cfg(debug_assertions)]
    pub fn group_name(&self) -> &'static str {
        if self.mode == Mode::DuplicateCovers {
            return if self.covers_by_artist { "artist" } else { "none" };
        }
        match self.group {
            Group::Folder => "folder",
            Group::Note => "note",
            Group::Artist => "artist",
            Group::Kind => "kind",
            Group::None => "none",
        }
    }

    #[cfg(debug_assertions)]
    pub fn selected_track(&self) -> Option<Uuid> {
        self.selected
    }

    #[cfg(debug_assertions)]
    pub fn marking_mut(&mut self) -> &mut super::marking::Marking {
        &mut self.marking
    }

    #[cfg(debug_assertions)]
    pub fn is_busy(&self) -> bool {
        self.not_imported.is_busy()
            || self.duplicate_covers.is_busy()
            || self.unlinked.is_busy()
            || self.tool_proposals.is_busy()
            || self.proposed_lost.is_busy()
            || self.lost_found.is_busy()
            || self.bulk.as_ref().is_some_and(|b| b.is_busy())
            || self.marking.is_busy()
    }

    #[cfg(debug_assertions)]
    pub fn supports_marking(&self) -> bool {
        matches!(self.mode, Mode::Flags | Mode::NotImported | Mode::DuplicateCovers | Mode::Unlinked)
    }

    #[cfg(debug_assertions)]
    pub fn marked_count(&self) -> usize {
        match self.mode {
            Mode::NotImported => self.not_imported.marked_count(),
            Mode::DuplicateCovers => self.duplicate_covers.marked_count(),
            Mode::Unlinked => self.unlinked.marked_count(),
            Mode::Flags => self.marking.count(),
            _ => 0,
        }
    }

    #[cfg(debug_assertions)]
    pub fn mark_clear(&mut self) {
        match self.mode {
            Mode::NotImported => self.not_imported.mark_clear(),
            Mode::DuplicateCovers => self.duplicate_covers.mark_clear(),
            Mode::Unlinked => self.unlinked.mark_clear(),
            Mode::Flags => self.marking.clear(),
            _ => {}
        }
    }

    #[cfg(debug_assertions)]
    pub fn mark_all(&mut self, shell: &Shell, catalog: &Catalog) -> usize {
        let filter = self.mode_filters.get(&self.mode).map_or("", String::as_str);
        match self.mode {
            Mode::NotImported => self.not_imported.mark_all(filter),
            Mode::DuplicateCovers => self.duplicate_covers.mark_all(),
            Mode::Unlinked => self.unlinked.mark_all(catalog, filter),
            Mode::Flags => {
                self.build(shell, catalog);
                let keys: Vec<super::marking::Key> = self.entries.iter().map(|e| (catalog.track_at(e.track).id(), 0)).collect();
                let n = keys.len();
                self.marking.set_keys(keys);
                n
            }
            _ => 0,
        }
    }

    #[cfg(debug_assertions)]
    pub fn mark_indices(&mut self, shell: &Shell, catalog: &Catalog, indices: &[usize]) -> Result<usize, String> {
        let filter = self.mode_filters.get(&self.mode).map_or("", String::as_str);
        match self.mode {
            Mode::NotImported => self.not_imported.mark_indices(filter, indices),
            Mode::DuplicateCovers => self.duplicate_covers.mark_indices(indices),
            Mode::Unlinked => self.unlinked.mark_indices(catalog, filter, indices),
            Mode::Flags => {
                self.build(shell, catalog);
                let mut keys = Vec::with_capacity(indices.len());
                for &i in indices {
                    let Some(e) = self.entries.get(i) else {
                        return Err(format!("review index {i} out of range ({} entries)", self.entries.len()));
                    };
                    keys.push((catalog.track_at(e.track).id(), 0));
                }
                let n = keys.len();
                self.marking.set_keys(keys);
                Ok(n)
            }
            _ => Err("row marking is unavailable on this Review tab".into()),
        }
    }

    #[cfg(debug_assertions)]
    pub fn mark_ids(&mut self, ids: &[Uuid]) -> usize {
        match self.mode {
            Mode::NotImported => self.not_imported.mark_ids(ids),
            Mode::DuplicateCovers => self.duplicate_covers.mark_ids(ids),
            Mode::Unlinked => self.unlinked.mark_ids(ids),
            Mode::Flags => {
                self.marking.set_keys(ids.iter().map(|&id| (id, 0)));
                ids.len()
            }
            _ => 0,
        }
    }

    #[cfg(debug_assertions)]
    pub fn review_chips(&mut self, shell: &Shell, catalog: &Catalog) -> Vec<serde_json::Value> {
        self.build(shell, catalog);
        let vocab = shell.account.vocab.clone().unwrap_or_default();
        let mut chips: Vec<_> = self.modes(catalog).into_iter().map(|(mode, count)| {
            serde_json::json!({ "id": mode.id(), "label": mode.label(), "count": count, "active": self.mode == mode })
        }).collect();
        let showing_flags = self.mode == Mode::Flags;
        let everything_count = catalog.issues.iter().filter(|(t, open)| !self.merged_away.contains(t) && open.iter().any(|(id, _)| !shell.flags.done.contains(id))).count();
        chips.push(serde_json::json!({ "id": "everything", "label": "Everything", "count": everything_count, "active": self.only.is_none() && showing_flags }));
        let mut kinds: Vec<String> = vocab.review_kinds.iter().map(|k| k.kind.clone()).collect();
        let mut unknown: Vec<String> = self.counts.keys().filter(|k| !kinds.contains(k)).cloned().collect();
        unknown.sort();
        kinds.extend(unknown);
        for kind in kinds {
            let count = self.counts.get(&kind).copied().unwrap_or(0);
            chips.push(serde_json::json!({
                "id": kind,
                "label": vocab.review_kind_name(&kind),
                "count": count,
                "active": showing_flags && self.only.as_deref() == Some(kind.as_str()),
            }));
        }
        chips
    }

    #[cfg(debug_assertions)]
    pub fn configure(
        &mut self,
        shell: &Shell,
        catalog: &Catalog,
        chip: Option<&str>,
        group: Option<&str>,
        filter: Option<&str>,
        select: Option<&str>,
        fate: Option<&str>,
        target: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        if !self.started {
            self.started = true;
            self.only = Some("fix_later".into());
            self.marking.change_in_place();
        }
        if let Some(chip) = chip {
            let want = chip.trim().to_ascii_lowercase();
            let mode = match want.as_str() {
                "not-imported" | "didnt_import" => Some(Mode::NotImported),
                "duplicate-covers" | "covers" => Some(Mode::DuplicateCovers),
                "unlinked-extras" | "unlinked" => Some(Mode::Unlinked),
                "nobody_uses" | "nobody-uses" => Some(Mode::Unused),
                _ => Mode::ALL.into_iter().find(|mode| mode.id() == want || mode.label().eq_ignore_ascii_case(&want)),
            };
            if let Some(mode) = mode {
                self.mode = mode;
            } else if matches!(want.as_str(), "everything" | "all") {
                self.mode = Mode::Flags;
                self.only = None;
            } else {
                self.build(shell, catalog);
                let vocab = shell.account.vocab.clone().unwrap_or_default();
                let resolved = vocab
                    .review_kinds
                    .iter()
                    .find(|k| k.kind.eq_ignore_ascii_case(&want) || k.name.eq_ignore_ascii_case(&want))
                    .map(|k| k.kind.clone())
                    .or_else(|| self.counts.keys().find(|k| k.eq_ignore_ascii_case(&want)).cloned());
                let Some(kind) = resolved else {
                    let mut valid = vec!["everything"];
                    valid.extend(Mode::ALL.map(Mode::id));
                    valid.extend(vocab.review_kinds.iter().map(|k| k.kind.as_str()));
                    return Err(format!("unknown review chip '{chip}' (valid: {})", valid.join(", ")));
                };
                self.mode = Mode::Flags;
                self.only = Some(kind);
            }
        }
        if let Some(group) = group {
            let group = match group.trim().to_ascii_lowercase().as_str() {
                "folder" => Group::Folder,
                "note" | "import_note" | "import note" => Group::Note,
                "artist" => Group::Artist,
                "kind" | "kind_of_flag" => Group::Kind,
                "none" | "nothing" => Group::None,
                other => return Err(format!("unknown review group '{other}' (expected: folder, note, artist, kind, none)")),
            };
            if self.mode == Mode::DuplicateCovers {
                self.covers_by_artist = group == Group::Artist;
            } else {
                self.group = group;
            }
        }
        let mode_filter = if self.mode == Mode::Flags { &mut self.filter } else { self.mode_filters.entry(self.mode).or_default() };
        if let Some(filter) = filter {
            filter.clone_into(mode_filter);
        }
        let filter = mode_filter.clone();
        if let Some(fate) = fate {
            self.not_imported.set_fate(fate)?;
        }
        if let Some(target) = target {
            self.unlinked.set_target(target)?;
        }
        if self.mode == Mode::Flags {
            self.build(shell, catalog);
        }
        let mut selected_id = if self.mode == Mode::Flags { self.selected } else { None };
        if let Some(selector) = select {
            selected_id = Some(if self.mode == Mode::NotImported {
                self.not_imported.select_by(&filter, selector)?
            } else if self.mode == Mode::DuplicateCovers {
                self.duplicate_covers.select_by(selector)?
            } else if self.mode == Mode::Unlinked {
                self.unlinked.select_by(catalog, &filter, selector)?
            } else if self.mode != Mode::Flags {
                return Err("select is unavailable on this Review tab".into());
            } else if let Ok(id) = Uuid::parse_str(selector) {
                if let Some(pos) = self.position(catalog, id) {
                    self.select(catalog, pos);
                } else if catalog.track_index(id).is_some() {
                    self.selected = Some(id);
                    self.merge = None;
                } else {
                    return Err(format!("no track with id '{id}'"));
                }
                id
            } else {
                let idx = selector.parse::<usize>().map_err(|_| format!("invalid selector '{selector}' (expected index or UUID)"))?;
                if idx >= self.entries.len() {
                    return Err(format!("review index {idx} out of range ({} entries)", self.entries.len()));
                }
                self.select(catalog, idx);
                self.selected.unwrap()
            });
        }
        Ok(serde_json::json!({
            "ok": true,
            "mode": self.mode_name(),
            "chip": self.chip_name(),
            "group": self.group_name(),
            "filter": filter,
            "entries": self.entries.len(),
            "selected": selected_id,
        }))
    }

    #[cfg(debug_assertions)]
    pub fn open_review_bulk(&mut self, shell: &Shell, catalog: &Catalog) -> Result<(), String> {
        if !self.started {
            self.started = true;
            self.only = Some("fix_later".into());
            self.marking.change_in_place();
        }
        self.build(shell, catalog);
        if self.only.is_none() {
            return Err("review_bulk requires a flag chip to be selected (use 'review --chip <kind>')".into());
        }
        if self.entries.is_empty() {
            return Err("no entries shown for the current review chip".into());
        }
        self.open_bulk(shell, catalog);
        Ok(())
    }

    #[cfg(debug_assertions)]
    pub fn open_merge_pair(&mut self, shell: &Shell, catalog: &Catalog, left: Option<Uuid>, right: Option<Uuid>) -> Result<(Uuid, Uuid), String> {
        self.build(shell, catalog);
        if let (Some(l), Some(r)) = (left, right) {
            self.merge = Some(MergeView::new(l, r));
            return Ok((l, r));
        }
        let marked = self.marking.ordered(self.entries.len(), |n| self.entries.get(n).map(|e| (catalog.track_at(e.track).id(), 0)));
        if marked.len() == 2 && left.is_none() && right.is_none() {
            self.marking.open_merge_modal(marked[0], marked[1]);
            return Ok((marked[0], marked[1]));
        }
        let id = left.or(self.selected).ok_or_else(|| "no track selected on Review".to_string())?;
        let other = right
            .or_else(|| self.duplicate_target(shell, catalog, id))
            .or_else(|| self.alternate_target(shell, catalog, id))
            .ok_or_else(|| "no possible duplicate or alternate version to compare for the selected track".to_string())?;
        self.proposals.hand_off_warm();
        self.merge = Some(MergeView::new(id, other));
        Ok((id, other))
    }

    #[cfg(debug_assertions)]
    pub fn active_not_imported_editor_mut(&mut self) -> Option<&mut crate::ui::edit::editor::TrackEditor> {
        if self.mode == Mode::NotImported {
            self.not_imported.active_editor_mut()
        } else {
            None
        }
    }

    #[cfg(debug_assertions)]
    pub fn marked_or_selected_ids(&mut self, shell: &Shell, catalog: &Catalog) -> Vec<Uuid> {
        self.build(shell, catalog);
        let marked = self.marking.ordered(self.entries.len(), |n| self.entries.get(n).map(|e| (catalog.track_at(e.track).id(), 0)));
        if !marked.is_empty() {
            return marked;
        }
        self.selected.or_else(|| self.entries.first().map(|e| catalog.track_at(e.track).id())).into_iter().collect()
    }

    #[cfg(debug_assertions)]
    pub fn close_modals(&mut self) {
        self.bulk = None;
        self.merge = None;
        self.marking.close_all_popups();
    }

    pub fn opened(&mut self) {
        self.asked_flags = false;
        self.tool_proposals.opened();
        self.asked_not_imported = false;
        self.asked_duplicate_covers = false;
        self.focus_first = true;
    }

    fn modes(&self, catalog: &Catalog) -> [(Mode, Option<usize>); Mode::ALL.len()] {
        Mode::ALL.map(|mode| {
            let count = match mode {
                Mode::Flags => None,
                Mode::ToolProposals => Some(self.tool_proposals.count()),
                Mode::ProposedLost => Some(self.proposed_lost.count(catalog)),
                Mode::Unlinked => Some(catalog.extras.iter().filter(|e| e.links.is_empty()).count()),
                Mode::DuplicateCovers => Some(self.duplicate_covers.count()),
                Mode::NotImported => Some(self.not_imported.matching("")),
                Mode::Unused => Some(unused(catalog).len()),
            };
            (mode, count)
        })
    }

    pub fn show(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Arc<Catalog>, player: &PlayerView) {
        if !shell.account.can("edit_metadata") {
            ui.label(RichText::new("Review is for fixing the library: it needs the edit_metadata permission.").color(P.muted));
            return;
        }
        if !self.started {
            self.started = true;
            self.only = Some("fix_later".into());
            self.marking.change_in_place();
        }
        for err in shell.flags.poll() {
            shell.controller.report(err);
        }
        if !self.asked_flags {
            self.asked_flags = true;
            shell.flags.refresh(&shell.api, shell.runtime.handle(), &shell.waker);
        }
        if !self.asked_not_imported {
            self.asked_not_imported = true;
            self.not_imported.refresh(shell);
        }
        self.not_imported.poll(shell);
        if !self.asked_duplicate_covers {
            self.asked_duplicate_covers = true;
            self.duplicate_covers.refresh(shell);
        }
        self.duplicate_covers.poll(shell);
        self.tool_proposals.poll(shell);
        self.proposed_lost.poll(shell, catalog);

        ui.label(RichText::new("Review").font(font(28.0, bold())));
        ui.horizontal_wrapped(|ui| {
            for (mode, count) in self.modes(catalog) {
                let label = match count {
                    Some(count) => format!("{} {}", mode.label(), crate::ui::thousands(count)),
                    None => mode.label().to_string(),
                };
                if widgets::chip(ui, &label, self.mode == mode) {
                    self.mode = mode;
                }
            }
        });
        ui.separator();

        if self.mode != Mode::Flags {
            let filter = self.mode_filters.entry(self.mode).or_default();
            match self.mode {
                Mode::ToolProposals => {
                    ui.set_max_width(ui.available_width().min(DETAIL_MAX_WIDTH));
                    self.tool_proposals.show(ui, shell, filter);
                }
                Mode::ProposedLost => {
                    ui.set_max_width(ui.available_width().min(DETAIL_MAX_WIDTH));
                    self.proposed_lost.show(ui, shell, catalog, filter);
                }
                Mode::DuplicateCovers => {
                    super::filter(ui, filter, "filter: title or artist");
                    self.duplicate_covers.show(ui, shell, filter, &mut self.covers_by_artist);
                }
                Mode::Unlinked => {
                    super::filter(ui, filter, "filter: title or file");
                    self.unlinked.show(ui, shell, catalog, filter);
                }
                Mode::Unused => {
                    super::filter(ui, filter, "filter: artist or album");
                    unused_list(ui, shell, catalog, filter);
                }
                Mode::NotImported => {
                    super::filter(ui, filter, "filter: words, folder, reason, tags");
                    self.not_imported.show(ui, shell, catalog, filter);
                }
                Mode::Flags => unreachable!(),
            }
            return;
        }

        // The bulk and marking popups get the keys before the workbench.
        self.build(shell, catalog);
        if let Some(bulk) = &mut self.bulk
            && bulk.show(shell, catalog)
        {
            self.bulk = None;
        }
        let entries = &self.entries;
        let id_at = |n: usize| entries.get(n).map(|e| (catalog.track_at(e.track).id(), 0));
        self.marking.popups(&ui.ctx().clone(), shell, player, entries.len(), id_at, None);
        ui.horizontal_wrapped(|ui| {
            super::filter_field(
                ui, egui::Id::unique(super::FILTER_ID), catalog, &mut self.filter, &mut self.filter_pins,
                "filter: title, artist:, album:, flag:", 300.0, true,
            );
            egui::ComboBox::from_id_salt("review-group").selected_text(format!("group by {}", self.group.name())).show_ui(ui, |ui| {
                for group in Group::ALL {
                    ui.selectable_value(&mut self.group, group, group.name());
                }
            });
            if shell.flags.loading {
                ui.label(RichText::new("checking for new flags…").color(P.faint).small());
            } else if let Some(err) = &shell.flags.error {
                ui.label(RichText::new(format!("couldn't check for new flags: {err}")).color(P.danger).small());
            }
        });
        self.build(shell, catalog);
        let vocab = shell.account.vocab.clone().unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            if widgets::chip(ui, "Everything", self.only.is_none()) {
                self.only = None;
            }
            let mut kinds: Vec<String> = vocab.review_kinds.iter().map(|k| k.kind.clone()).collect();
            let mut unknown: Vec<String> = self.counts.keys().filter(|k| !kinds.contains(k)).cloned().collect();
            unknown.sort();
            kinds.extend(unknown);
            for kind in kinds {
                let count = self.counts.get(&kind).copied().unwrap_or(0);
                let active = self.only.as_ref() == Some(&kind);
                if count == 0 && !active {
                    continue;
                }
                let text = format!("{} {}", vocab.review_kind_name(&kind), crate::ui::thousands(count));
                if widgets::chip(ui, &text, active) {
                    self.only = if active { None } else { Some(kind) };
                }
            }
        });
        ui.add_space(4.0);
        self.keys(ui.ctx(), shell, catalog, player);
        self.build(shell, catalog);
        let left = self.entries.len();
        let mut status = format!("{} to go", crate::ui::thousands(left));
        if self.done > 0 {
            status = format!("{} done this session · {status}", self.done);
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new(status).color(P.faint).small());
            let tip = if self.only.is_some() { "The bulk tools for the marked tracks, else what's shown (b)" } else { "Choose a kind of flag first (a chip)" };
            if ui.add_enabled(self.only.is_some() && !self.entries.is_empty(), egui::Button::new("Bulk…").small()).on_hover_text(tip).on_disabled_hover_text(tip).clicked() {
                self.open_bulk(shell, catalog);
            }
        });
        ui.add_space(6.0);
        let entries = &self.entries;
        let id_at = |n: usize| entries.get(n).map(|e| (catalog.track_at(e.track).id(), 0));
        self.marking.bar(ui, shell, catalog, entries.len(), id_at, "review");

        if let Some(notice) = &self.notice {
            ui.label(RichText::new(notice).color(P.muted));
            ui.add_space(4.0);
        }

        // ---- The list, and the selected track ----
        let rest = ui.available_rect_before_wrap();
        let (list_rect, editor_rect) = split_workbench(rest);
        let mut list_ui = ui.new_child(egui::UiBuilder::new().max_rect(list_rect));
        self.list(&mut list_ui, shell, catalog, player, &vocab);
        let mut editor_ui = ui.new_child(egui::UiBuilder::new().max_rect(editor_rect));
        // Tracks marked: the change for all of them instead of the one track's form.
        if self.marking.is_empty() {
            self.editor(&mut editor_ui, shell, catalog, player, &vocab);
        } else {
            let entries = &self.entries;
            self.marking.change(&mut editor_ui, shell, entries.len(), |n| entries.get(n).map(|e| (catalog.track_at(e.track).id(), 0)), None);
        }
        ui.allocate_rect(rest, Sense::hover());
    }

    /// Rebuilds the list when the library, the flags or the filters changed.
    fn build(&mut self, shell: &Shell, catalog: &Catalog) {
        let mut merged_ids: Vec<Uuid> = self.merged_away.iter().copied().collect();
        merged_ids.sort_unstable();
        let mut not_same_ids: Vec<(Uuid, Uuid)> = self.not_same.iter().copied().collect();
        not_same_ids.sort_unstable();
        let key = format!("{:?}|{:?}|{}|{:?}|{:?}", self.group, self.only, self.filter, merged_ids, not_same_ids);
        let built_for = (shell.generation, shell.flags.version, key);
        if self.built_for.as_ref() == Some(&built_for) {
            return;
        }
        // Where each flagged track's file came from, its import note, and its merge
        // targets (from the flags' details: automatic flags don't have them).
        let flags = &shell.flags.list;
        let vocab = shell.account.vocab.clone().unwrap_or_default();
        let done = &shell.flags.done;
        let mut file_of: HashMap<Uuid, &str> = HashMap::new();
        let mut note_of: HashMap<Uuid, &str> = HashMap::new();
        for f in flags.iter() {
            if let Some(path) = f.imported_from.as_deref() {
                file_of.entry(f.track_id).or_insert(path);
            }
            if !f.note().is_empty() {
                note_of.entry(f.track_id).or_insert(f.note());
            }
        }
        let targets_of = merge_targets_by_track(flags, catalog, done, &self.merged_away, &self.not_same);
        // Every track with an open flag (not marked done here), newest flag first.
        let mut flagged: Vec<(Uuid, u32, Vec<String>)> = catalog
            .issues
            .iter()
            .filter_map(|(track, open)| {
                let open: Vec<&(Uuid, String)> = open.iter().filter(|(id, _)| !done.contains(id)).collect();
                let newest = open.iter().map(|(id, _)| *id).max()?;
                let mut kinds: Vec<String> = Vec::new();
                for (_, kind) in open {
                    if !kinds.contains(kind) {
                        kinds.push(kind.clone());
                    }
                }
                if self.merged_away.contains(track) {
                    return None;
                }
                Some((newest, catalog.track_index(*track)?, kinds))
            })
            .collect();
        flagged.sort_by_key(|f| std::cmp::Reverse(f.0));
        // Marked tracks that left the list for good aren't marked anymore.
        let still: std::collections::HashSet<u32> = flagged.iter().map(|f| f.1).collect();
        self.marking.retain(|id| catalog.track_index(*id).is_some_and(|i| still.contains(&i)));
        if let Some((kind, ran_on)) = &self.bulk_ran_on {
            self.marking.retain(|id| !ran_on.contains(id) || has_open(&catalog.issues, done, kind, id));
        }

        // Words (in the title, artists, album or the file's path) and `key:value` parts,
        // also matching merge targets (possible duplicates and alternate-version proposals).
        let query = crate::catalog::query::Query::parse(&self.filter);
        self.counts.clear();
        let mut entries = Vec::new();
        for (_, i, kinds) in flagged {
            let track = catalog.track_at(i);
            let path = file_of.get(&track.id()).copied().unwrap_or("");
            let targets = targets_of.get(&track.id()).map(Vec::as_slice).unwrap_or(&[]);
            if !query.matches_track_with_related(catalog, i, path, targets) {
                continue;
            }
            for kind in &kinds {
                *self.counts.entry(kind.clone()).or_default() += 1;
            }
            if self.only.as_ref().is_some_and(|only| !kinds.contains(only)) {
                continue;
            }
            let group = match self.group {
                Group::Folder if path.is_empty() => "(folder not known)".to_string(),
                Group::Folder => folder(path).to_string(),
                Group::Note => note_of.get(&track.id()).copied().unwrap_or("(no note)").to_string(),
                Group::Artist if track.artist_display().is_empty() => "(no artist)".to_string(),
                Group::Artist => track.artist_display().to_string(),
                Group::Kind => kinds.first().map(|k| vocab.review_kind_name(k).to_string()).unwrap_or_default(),
                Group::None => String::new(),
            };
            entries.push(Entry { track: i, kinds, group });
        }
        // Groups by name (unknown ones last), the order within kept.
        if self.group != Group::None {
            entries.sort_by(|a, b| (a.group.starts_with('('), &a.group).cmp(&(b.group.starts_with('('), &b.group)));
        }
        let mut rows = Vec::new();
        for (n, e) in entries.iter().enumerate() {
            if self.group != Group::None && (n == 0 || entries[n - 1].group != e.group) {
                let count = entries[n..].iter().take_while(|x| x.group == e.group).count();
                rows.push(Row::Header(e.group.clone(), count));
            }
            rows.push(Row::Track(n));
        }
        self.entries = entries;
        self.rows = rows;
        self.built_for = Some(built_for);

        // The selected track left the list (fixed, marked done): the one now in its place.
        let still_there = self.selected.is_some_and(|id| self.position(catalog, id).is_some());
        if !still_there && !self.entries.is_empty() {
            let at = self.selected_at.min(self.entries.len() - 1);
            self.select(catalog, at);
        }
    }

    fn position(&self, catalog: &Catalog, id: Uuid) -> Option<usize> {
        let index = catalog.track_index(id)?;
        self.entries.iter().position(|e| e.track == index)
    }

    fn select(&mut self, catalog: &Catalog, at: usize) {
        let Some(entry) = self.entries.get(at) else { return };
        let next = catalog.track_at(entry.track).id();
        if self.selected != Some(next) {
            self.proposals.release_warm();
        }
        self.selected = Some(next);
        self.selected_at = at;
        self.scroll_to_selected = true;
        self.focus_first = true;
        self.notice = None;
        self.merge = None;
    }

    /// Moves by `by` in the list (and loads the one after, so moving on doesn't wait).
    fn step(&mut self, shell: &mut Shell, catalog: &Catalog, by: isize) {
        if self.entries.is_empty() {
            return;
        }
        let at = self.selected.and_then(|id| self.position(catalog, id)).unwrap_or(self.selected_at);
        let next = (at as isize + by).clamp(0, self.entries.len() as isize - 1) as usize;
        self.select(catalog, next);
        ctx_stop_text(&shell.ctx);
        if let Some(after) = self.entries.get(next + 1) {
            shell.track_details.get(catalog.track_at(after.track).id());
        }
    }

    /// Marks `track`'s open flags done: only "fix later" (`only_fix_later`: a save that
    /// fixed it), else those of the chosen chip's kind, or all of them. If it's the one
    /// selected, on to the next: the list is made again, and if the track is still in it
    /// (it has other flags), the next one is chosen.
    fn mark_done(&mut self, shell: &mut Shell, catalog: &Catalog, track: Uuid, resolution: &str, only_fix_later: bool) {
        let kind: Option<String> = if only_fix_later { Some("fix_later".into()) } else { self.only.clone() };
        let ids: Vec<Uuid> = catalog
            .issues
            .get(&track)
            .into_iter()
            .flatten()
            .filter(|(_, k)| kind.as_ref().is_none_or(|only| k == only))
            .map(|(id, _)| *id)
            .collect();
        if let Some(at) = self.position(catalog, track) {
            self.selected_at = at;
        }
        if !ids.is_empty() {
            shell.flags.resolve(&shell.api, shell.runtime.handle(), &ids, resolution);
            // The library catches up (its flags), for this and every other client.
            shell.act(Action::RefreshLibrary);
            self.done += 1;
            self.build(shell, catalog);
        } else {
            let vocab = shell.account.vocab.clone().unwrap_or_default();
            self.notice = Some(match &kind {
                Some(k) => format!("No “{}” flags on this track.", vocab.review_kind_name(k)),
                None => "No open flags on this track.".to_string(),
            });
        }
        if self.selected == Some(track) && self.position(catalog, track).is_some() {
            self.step(shell, catalog, 1);
        }
    }

    /// An edit of `track` was applied, leaving it these flags (the server's, checked as
    /// it was written): nothing missing anymore, "fix later" is marked done and the next
    /// track comes; else it says what's left.
    fn after_saved(&mut self, shell: &mut Shell, catalog: &Catalog, track: Uuid, flags: Vec<String>) {
        let vocab = shell.account.vocab.clone().unwrap_or_default();
        let missing: Vec<&String> = flags.iter().filter(|k| vocab.is_automatic(k)).collect();
        if missing.is_empty() {
            // Counted even when it had no "fix later" (only something missing).
            let fix_later = catalog.issues.get(&track).is_some_and(|f| f.iter().any(|(_, k)| k == "fix_later"));
            if !fix_later {
                self.done += 1;
            }
            self.mark_done(shell, catalog, track, "fixed", true);
        } else {
            let names: Vec<&str> = missing.iter().map(|k| vocab.review_kind_name(k)).collect();
            self.notice = Some(format!("Saved. Still: {}.", names.join(", ")));
            self.fresh = Some((track, missing.into_iter().cloned().collect(), shell.generation));
            self.focus_first = true;
        }
    }

    /// The tracks a duplicate flag names that are still there to compare: not merged
    /// away here, not the flagged track itself, and in the library.
    fn duplicates(&self, flag: &Flag, catalog: &Catalog) -> Vec<Uuid> {
        duplicate_ids(flag)
            .into_iter()
            .filter(|id| *id != flag.track_id && !self.merged_away.contains(id) && catalog.track_index(*id).is_some())
            .collect()
    }

    /// First unjudged duplicate target on `id`, if any.
    fn duplicate_target(&self, shell: &Shell, catalog: &Catalog, id: Uuid) -> Option<Uuid> {
        shell
            .flags
            .list
            .iter()
            .filter(|f| f.track_id == id && f.kind == "possible_duplicate")
            .flat_map(|f| self.duplicates(f, catalog))
            .find(|other| !self.not_same.contains(&(id, *other)))
    }

    /// First alternate-version proposal target on `id`, if any.
    fn alternate_target(&self, shell: &Shell, catalog: &Catalog, id: Uuid) -> Option<Uuid> {
        shell
            .flags
            .list
            .iter()
            .filter(|f| f.track_id == id && f.kind == "proposal")
            .flat_map(|f| super::review_proposal::alternate_targets(f, catalog, &self.merged_away))
            .next()
    }

    /// Opens the merge view with the first duplicate of the selected track not judged
    /// yet (or, if none, the first alternate-version proposal target): this one on the
    /// left (kept), the other on the right (merged into it; `s` swaps). Kept, so a track
    /// with several duplicates stays in the list and the next one can be merged into it too.
    fn open_merge(&mut self, shell: &Shell, catalog: &Catalog) {
        let Some(id) = self.selected else { return };
        let other = self.duplicate_target(shell, catalog, id).or_else(|| self.alternate_target(shell, catalog, id));
        match other {
            Some(other) => {
                self.proposals.hand_off_warm();
                self.merge = Some(MergeView::new(id, other));
            }
            None => self.notice = Some("No possible duplicate or alternate version to compare here.".into()),
        }
    }

    /// `track` and `other` aren't the same song: a duplicate flag on `track` is settled
    /// once every track it names has been judged so.
    fn judged_not_same(&mut self, shell: &mut Shell, catalog: &Catalog, track: Uuid, other: Uuid) {
        let has_dupe = shell
            .flags
            .list
            .iter()
            .any(|f| f.track_id == track && f.kind == "possible_duplicate" && self.duplicates(f, catalog).contains(&other));
        if !has_dupe {
            return;
        }
        self.not_same.insert((track, other));
        let settled: Vec<Uuid> = shell
            .flags
            .list
            .iter()
            .filter(|f| f.track_id == track && f.kind == "possible_duplicate")
            .filter(|f| self.duplicates(f, catalog).iter().all(|o| self.not_same.contains(&(track, *o))))
            .map(|f| f.id)
            .collect();
        if settled.is_empty() {
            self.notice = Some("Noted: not the same. It names other tracks too; judge those as well.".into());
        } else {
            shell.flags.resolve(&shell.api, shell.runtime.handle(), &settled, "not a duplicate");
            self.done += 1;
            self.notice = Some("Marked: not the same.".into());
        }
    }

    /// The bulk tools, for the chosen chip's kind and the tracks marked (none: those shown).
    fn open_bulk(&mut self, shell: &Shell, catalog: &Catalog) {
        let Some(kind) = self.only.clone() else { return };
        let entries = &self.entries;
        let id_at = |n: usize| entries.get(n).map(|e| (catalog.track_at(e.track).id(), 0));
        let marked = self.marking.marked_rows(entries.len(), id_at);
        let tracks: Vec<u32> = if marked.is_empty() { entries.iter().map(|e| e.track).collect() } else { marked.iter().map(|&n| entries[n].track).collect() };
        self.bulk_ran_on = (!marked.is_empty()).then(|| (kind.clone(), tracks.iter().map(|&i| catalog.track_at(i).id()).collect()));
        self.bulk = Some(super::review_bulk::ReviewBulk::open(shell, catalog, &kind, tracks, !marked.is_empty(), &self.filter));
    }

    fn keys(&mut self, ctx: &egui::Context, shell: &mut Shell, catalog: &Catalog, player: &PlayerView) {
        if shell.palette_open || shell.modal_open {
            return;
        }
        // The marks' keys first (Ctrl+M is theirs while tracks are marked).
        let at = self.selected.and_then(|id| self.position(catalog, id)).unwrap_or(self.selected_at);
        let entries = &self.entries;
        let id_at = |n: usize| entries.get(n).map(|e| (catalog.track_at(e.track).id(), 0));
        self.marking.keys(ctx, shell, at, entries.len(), id_at);
        let (next, previous, merge) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::COMMAND, Key::ArrowDown),
                i.consume_key(Modifiers::COMMAND, Key::ArrowUp),
                // Ctrl+M: works in a text field too (and plain m is mute).
                i.consume_key(Modifiers::COMMAND, Key::M),
            )
        });
        if merge {
            if self.merge.is_some() {
                self.merge = None;
            } else {
                self.open_merge(shell, catalog);
            }
        }
        if next {
            self.step(shell, catalog, 1);
        }
        if previous {
            self.step(shell, catalog, -1);
        }
        // The merge view, while open, has its own keys (Esc closes it, not the page).
        if self.merge.is_some() {
            shell.form_dirty = true;
            return;
        }
        // Ctrl+Enter with nothing to change: it was checked and is fine as it is. (With
        // changes, it's the editor's: it applies them. With tracks marked, the change for
        // them is shown instead.)
        let editor = self.selected.and_then(|id| shell.track_editors.get(&id));
        let blank = editor.is_none_or(|e| e.is_blank() && !e.applying_or_applied());
        let rows = editor.is_some_and(|e| e.takes_keys());
        if self.marking.is_empty()
            && blank
            && let Some(id) = self.selected
            && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter))
        {
            self.mark_done(shell, catalog, id, "checked: fine as it is", true);
        }
        // Ctrl+D: done, in a text field too (plain d is typed there).
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::D))
            && self.marking.is_empty()
            && let Some(id) = self.selected
        {
            self.mark_done(shell, catalog, id, "done", false);
            return;
        }
        // In a text field, or on the editor's rows: the keys are theirs.
        if ctx.egui_wants_keyboard_input() || rows {
            return;
        }
        let key = |k: Key| ctx.input(|i| i.key_pressed(k) && i.modifiers.is_none());
        let shift = |k: Key| ctx.input(|i| i.key_pressed(k) && i.modifiers.matches_exact(Modifiers::SHIFT));
        let mut acted = true;
        if shift(Key::ArrowDown) || shift(Key::ArrowUp) {
            // A range: the rows passed over take the starting row's state.
            self.step(shell, catalog, if shift(Key::ArrowDown) { 1 } else { -1 });
            // (The cursor stays out of the form: the next Shift+↓/↑ goes on.)
            self.focus_first = false;
            let to = self.selected.and_then(|id| self.position(catalog, id)).unwrap_or(at);
            let entries = &self.entries;
            self.marking.range_to(at, to, |n| entries.get(n).map(|e| (catalog.track_at(e.track).id(), 0)));
        } else if key(Key::J) || key(Key::ArrowDown) || key(Key::K) || key(Key::ArrowUp) {
            self.step(shell, catalog, if key(Key::J) || key(Key::ArrowDown) { 1 } else { -1 });
            // Ranges start from the cursor.
            if let Some(n) = self.selected.and_then(|id| self.position(catalog, id)) {
                self.marking.cursor_at(n);
            }
        } else if key(Key::U) {
            self.step(shell, catalog, 1);
        } else if key(Key::D)
            && self.marking.is_empty()
            && let Some(id) = self.selected
        {
            self.mark_done(shell, catalog, id, "done", false);
        } else if key(Key::B) && self.only.is_some() && !self.entries.is_empty() {
            self.open_bulk(shell, catalog);
        } else if shift(Key::Space)
            && let Some(id) = self.selected
            && let Some(other) = self.alternate_target(shell, catalog, id)
        {
            super::merge::play(shell, catalog, player, other, id);
        } else if key(Key::Space)
            && let Some(id) = self.selected
        {
            if let Some(other) = self.alternate_target(shell, catalog, id) {
                super::merge::play(shell, catalog, player, id, other);
            } else if playing_track(player) == Some(id) {
                shell.act(Action::TogglePause);
            } else if let Some(index) = catalog.track_index(id) {
                shell.act(Action::Play { tracks: vec![index], start: 0 });
            }
        } else {
            acted = false;
        }
        // The key's character is still in this frame's input: taken out, or the next
        // track's first field (which gets the cursor right away) would type it ("d").
        if acted {
            ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Text(_))));
        }
    }

    fn list(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Catalog, player: &PlayerView, vocab: &Vocab) {
        if self.rows.is_empty() {
            if let Some(err) = &shell.flags.error {
                ui.label(RichText::new(format!("Couldn't load the flags: {err}")).color(P.danger));
                if ui.button("Try again").clicked() {
                    shell.flags.refresh(&shell.api, shell.runtime.handle(), &shell.waker);
                }
                return;
            }
            let text = if shell.flags.list.is_empty() && shell.flags.loading {
                "Loading the flags…".to_string()
            } else {
                match &self.only {
                    Some(kind) => format!("Nothing with “{}” (or nothing matches the filter).", vocab.review_kind_name(kind)),
                    None => "Nothing needs a look (or nothing matches the filter).".to_string(),
                }
            };
            ui.label(RichText::new(text).color(P.muted));
            return;
        }
        let selected_row = self.selected.and_then(|id| self.position(catalog, id)).and_then(|e| self.rows.iter().position(|r| matches!(r, Row::Track(n) if *n == e)));
        let mut area = egui::ScrollArea::vertical().id_salt("review-list").auto_shrink([false, false]);
        if self.scroll_to_selected {
            self.scroll_to_selected = false;
            if let Some(row) = selected_row {
                area = area.vertical_scroll_offset((row as f32 * ROW - ui.available_height() / 2.0).max(0.0));
            }
        }
        let playing = playing_track(player);
        let (mut clicked, mut boxed) = (None, None);
        // No gap between rows, set before `show_rows` so its row pitch is exactly ROW (the scroll offsets above rely on it).
        ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        area.show_rows(ui, ROW, self.rows.len(), |ui, range| {
            for r in range {
                let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW), Sense::click());
                let painter = ui.painter();
                match &self.rows[r] {
                    Row::Header(name, count) => {
                        let text = format!("{name}  ·  {count}");
                        widgets::text_in(painter, egui::Rect::from_min_size(rect.min + Vec2::new(6.0, 22.0), Vec2::new(rect.width() - 12.0, 16.0)), &text, font(11.5, semibold()), P.faint);
                    }
                    Row::Track(n) => {
                        let e = &self.entries[*n];
                        let t = catalog.track_at(e.track);
                        if Some(r) == selected_row {
                            painter.rect_filled(rect, 8, P.surface_hi);
                        } else if response.hovered() {
                            painter.rect_filled(rect, 8, P.surface);
                        }
                        // The mark's box, in front.
                        let mark = egui::Rect::from_min_size(rect.min + Vec2::new(8.0, (ROW - 18.0) / 2.0), Vec2::splat(18.0));
                        let on_box = |pos: Option<egui::Pos2>| pos.is_some_and(|p| mark.expand(4.0).contains(p));
                        super::marking::paint_box(painter, t.id(), mark, self.marking.contains(&(t.id(), 0)), on_box(response.hover_pos()));
                        let text_left = mark.right() + 10.0 - rect.left();
                        let title = super::track_title(t.title());
                        let color = if playing == Some(t.id()) { P.accent } else { P.text };
                        let unsaved = shell.track_editors.get(&t.id()).is_some_and(|e| e.has_changes());
                        let title = if unsaved { format!("● {title}") } else { title.to_string() };
                        widgets::text_in_og(painter, egui::Rect::from_min_size(rect.min + Vec2::new(text_left, 6.0), Vec2::new(rect.width() - text_left - 10.0, 18.0)), &title, font(13.5, medium()), color, t.original_filename().is_some());
                        let mut sub: Vec<String> = Vec::new();
                        if !t.artist_display().is_empty() {
                            sub.push(t.artist_display().to_string());
                        }
                        // Its flags, but not the chip's own kind (every row has that).
                        let issues: Vec<String> =
                            e.kinds.iter().filter(|k| Some(*k) != self.only.as_ref()).map(|k| vocab.review_kind_name(k).to_lowercase()).collect();
                        if !issues.is_empty() {
                            sub.push(issues.join(", "));
                        }
                        widgets::text_in(painter, egui::Rect::from_min_size(rect.min + Vec2::new(text_left, 25.0), Vec2::new(rect.width() - text_left - 10.0, 16.0)), &sub.join("  ·  "), font(12.0, medium()), P.muted);
                        if response.clicked() {
                            if on_box(response.interact_pointer_pos()) {
                                boxed = Some(*n);
                            } else {
                                clicked = Some(*n);
                            }
                        }
                    }
                }
            }
        });
        });
        // Marking leaves the form as it is; a plain click opens the track.
        let modifiers = ui.input(|i| i.modifiers);
        let from = self.selected.and_then(|id| self.position(catalog, id)).unwrap_or(self.selected_at);
        let entries = &self.entries;
        let id_at = |n: usize| entries.get(n).map(|e| (catalog.track_at(e.track).id(), 0));
        if let Some(n) = boxed {
            self.marking.toggle(n, id_at);
        } else if let Some(n) = clicked {
            self.marking.click(n, from, modifiers, id_at);
            if !modifiers.command && !modifiers.shift {
                self.select(catalog, n);
                self.scroll_to_selected = false;
            }
        }
    }

    fn editor(&mut self, ui: &mut egui::Ui, shell: &mut Shell, catalog: &Arc<Catalog>, player: &PlayerView, vocab: &Vocab) {
        let Some(id) = self.selected else { return };
        let Some(index) = catalog.track_index(id) else { return };
        let track = catalog.track_at(index);
        let mut flags: Vec<Flag> = shell.flags.list.iter().filter(|f| f.track_id == id).cloned().collect();
        // Put the currently filtered flag first, and keep short manual notes (such as
        // `fix_later`) ahead of long proposal diffs so they aren't pushed below the fold.
        flags.sort_by_key(|f| {
            let active = self.only.as_deref() == Some(f.kind.as_str());
            let is_proposal = f.kind == "proposal";
            (!active, is_proposal)
        });
        let path = flags.iter().find_map(|f| f.imported_from.clone());
        let cached = shell.track_details.get(id);
        let (detail, error) = (cached.value.clone(), cached.error.clone());
        // Taken out of the shell while it's shown (showing it needs the shell too).
        let mut ed = shell.track_editors.remove(&id).unwrap_or_default();
        let editor = &mut ed;

        egui::ScrollArea::vertical().id_salt(("review-editor", id)).auto_shrink([false, false]).show(ui, |ui| {
            // ---- What it is, and what's wrong ----
            ui.horizontal(|ui| {
                let size = Vec2::splat(64.0);
                let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                shell.cover(ui, track.cover(), id, rect, 6, 0.2);
                ui.vertical(|ui| {
                    let title = super::track_title(track.title());
                    ui.label(RichText::new(title).font(font(22.0, bold())));
                    ui.label(RichText::new(if track.artist_display().is_empty() { "(no artists)" } else { track.artist_display() }).color(P.muted));
                    let playing = playing_track(player) == Some(id) && !player.paused;
                    let text = if playing { "Pause  (Space)" } else { "Play  (Space)" };
                    if ui.small_button(text).clicked() {
                        if playing_track(player) == Some(id) {
                            shell.act(Action::TogglePause);
                        } else {
                            shell.act(Action::Play { tracks: vec![index], start: 0 });
                        }
                    }
                });
            });
            ui.add_space(6.0);
            if let Some(path) = &path {
                ui.label(RichText::new(format!("File: {}", file_name(path))).color(P.text));
                ui.label(RichText::new(format!("in {}", folder(path))).color(P.faint).small());
            }
            let alt_shortcut = self.alternate_target(shell, catalog, id);
            let merge_alt_shortcut = if self.duplicate_target(shell, catalog, id).is_none() { alt_shortcut } else { None };
            for f in &flags {
                let mut line = vocab.review_kind_name(&f.kind).to_string();
                if !f.note().is_empty() {
                    line = format!("{line}: {}", f.note());
                }
                if let Some(reason) = f.related.get("reason").and_then(|r| r.as_str()) {
                    line = format!("{line} ({reason})");
                }
                ui.label(RichText::new(line).color(P.muted));
                related(ui, shell, f);
                if f.kind == "proposal"
                    && let Some(outcome) = self.proposals.show(
                        ui,
                        shell,
                        catalog,
                        player,
                        f,
                        detail.as_deref(),
                        &self.merged_away,
                        alt_shortcut,
                        merge_alt_shortcut,
                        self.merge.is_none(),
                    )
                {
                    match outcome {
                        super::review_proposal::ProposalOutcome::Notice(notice) => self.notice = Some(notice),
                        super::review_proposal::ProposalOutcome::Merge(left, right) => {
                            self.proposals.hand_off_warm();
                            self.merge = Some(MergeView::new(left, right));
                        }
                    }
                }
                if f.kind == "lost_song_found"
                    && let Some(notice) = self.lost_found.show(ui, shell, catalog, f)
                {
                    self.notice = Some(notice);
                }
                if f.kind == "ambiguous_artist" {
                    let name = f.related.get("name").and_then(|n| n.as_str()).unwrap_or("?");
                    ui.label(RichText::new(format!("Which artist “{name}” is: on its credit below (click one, or c on the row).")).color(P.faint).small());
                }
                if f.kind == "possible_duplicate" {
                    if let Some(agent) = f.related.get("agent").and_then(|a| a.as_str()) {
                        ui.label(RichText::new(format!("Flagged by {agent}")).color(P.faint).small());
                    }
                    let evidence = f.related.get("evidence").and_then(|e| e.as_array()).cloned().unwrap_or_default();
                    for e in &evidence {
                        let label = e.get("label").and_then(|l| l.as_str()).unwrap_or("?");
                        ui.horizontal_wrapped(|ui| {
                            match e.get("url").and_then(|u| u.as_str()) {
                                Some(url) => {
                                    ui.hyperlink_to(label, url).on_hover_text(url);
                                }
                                None => {
                                    ui.label(RichText::new(label).small());
                                }
                            }
                            if let Some(quote) = e.get("quote").and_then(|q| q.as_str()) {
                                ui.label(RichText::new(format!("“{quote}”")).color(P.faint).italics().small());
                            }
                        });
                    }
                    let others = self.duplicates(f, catalog);
                    if others.is_empty() {
                        ui.label(RichText::new("Nothing left to compare (merged already): d marks it done.").color(P.faint).small());
                    }
                    let audio = f.related.get("audio").and_then(|a| a.as_object());
                    let multi = others.len() > 1;
                    let mut shortcut_shown = false;
                    for other in others {
                        let other_title = catalog
                            .track_index(other)
                            .map(|idx| catalog.track_at(idx).title().to_string())
                            .unwrap_or_else(|| other.to_string());
                        if let Some(entry) = audio.and_then(|m| m.get(&other.to_string()))
                            && let Some(summary) = entry.get("summary").and_then(|s| s.as_str())
                        {
                            let verdict = entry.get("verdict").and_then(|v| v.as_str()).unwrap_or("");
                            let color = match verdict {
                                "identical" => P.accent,
                                "different" => P.danger,
                                "same_master" | "transformed" => P.text,
                                _ => P.muted,
                            };
                            let prefix = if multi { format!("“{other_title}” — Audio: ") } else { "Audio: ".to_string() };
                            ui.label(RichText::new(format!("{prefix}{summary}")).color(color).small());
                        }
                        let judged = self.not_same.contains(&(id, other));
                        let text = if judged {
                            if multi { format!("“{other_title}”: judged not the same") } else { "judged not the same".to_string() }
                        } else {
                            let key = if !shortcut_shown {
                                shortcut_shown = true;
                                "  (Ctrl+M)"
                            } else {
                                ""
                            };
                            if multi { format!("Compare “{other_title}”…{key}") } else { format!("Compare and merge…{key}") }
                        };
                        if ui.add_enabled(!judged, egui::Button::new(text).small()).clicked() {
                            self.proposals.hand_off_warm();
                            self.merge = Some(MergeView::new(id, other));
                        }
                    }
                }
            }

            // Two tracks side by side instead of the form.
            if let Some(view) = self.merge.as_mut() {
                ui.add_space(10.0);
                let view_pair = (view.left, view.right);
                match view.show(ui, shell, catalog, player) {
                    Some(Outcome::Merged { kept, gone }) => {
                        self.merge = None;
                        self.merged_away.insert(gone);
                        let settled_proposals: Vec<Uuid> = shell
                            .flags
                            .list
                            .iter()
                            .filter(|f| f.track_id == kept && super::review_proposal::is_relation_only_for(f, gone))
                            .map(|f| f.id)
                            .collect();
                        if !settled_proposals.is_empty() {
                            shell.flags.take_out(&settled_proposals);
                        }
                        self.done += 1;
                        self.notice = Some(if kept == id {
                            "Merged into this track. Undo is on its page.".into()
                        } else {
                            "Merged. Undo is on the kept track's page.".into()
                        });
                        shell.track_details.refresh(kept);
                        shell.track_editors.remove(&gone);
                        shell.flags.refresh(&shell.api, shell.runtime.handle(), &shell.waker);
                        shell.act(Action::RefreshLibrary);
                    }
                    Some(Outcome::NotSame) => {
                        let pair = (view.left, view.right);
                        self.merge = None;
                        self.judged_not_same(shell, catalog, id, if pair.0 == id { pair.1 } else { pair.0 });
                    }
                    Some(Outcome::Shared) => {
                        self.merge = None;
                        self.done += 1;
                        self.notice = Some("Both kept, sharing one file. The other file stays as a previous file.".into());
                        shell.track_details.refresh(view_pair.0);
                        shell.track_details.refresh(view_pair.1);
                        shell.flags.refresh(&shell.api, shell.runtime.handle(), &shell.waker);
                        shell.act(Action::RefreshLibrary);
                    }
                    Some(Outcome::Closed) => self.merge = None,
                    None => shell.form_dirty = true,
                }
                return;
            }

            let Some(d) = detail else {
                let text = error.map(|e| format!("Couldn't load the track: {e}")).unwrap_or_else(|| "Loading…".into());
                ui.label(RichText::new(text).color(P.faint));
                return;
            };

            // What it's missing, as the server says (its open automatic flags): as the edit
            // just applied left it, until the library has caught up.
            let missing: Vec<String> = match &self.fresh {
                Some((track, fresh, generation)) if *track == id && *generation == shell.generation => fresh.clone(),
                _ => catalog
                    .issues
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter(|(flag, kind)| vocab.is_automatic(kind) && !shell.flags.done.contains(flag))
                    .map(|(_, kind)| kind.clone())
                    .collect(),
            };
            ui.add_space(6.0);
            let has_fix_later = flags.iter().any(|f| f.kind == "fix_later" && !shell.flags.done.contains(&f.id));
            let has_other_manual = flags
                .iter()
                .any(|f| !vocab.is_automatic(&f.kind) && f.kind != "fix_later" && !shell.flags.done.contains(&f.id));
            if missing.is_empty() {
                if has_fix_later && !has_other_manual {
                    ui.label(RichText::new("Nothing missing. Ctrl+Enter: done as it is (or apply what's staged, and go on).").color(P.accent));
                } else if !has_other_manual {
                    ui.label(RichText::new("No missing fields.").color(P.muted));
                }
            } else {
                let names: Vec<&str> = missing.iter().map(|k| vocab.review_kind_name(k)).collect();
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(names.join(" · ")).font(font(15.0, semibold())).color(P.danger));
                    if missing.iter().any(|k| k == "credits_in_title")
                        && ui
                            .small_button("Parse title credits…")
                            .on_hover_text("Prefill parse:prefix feat prod to extract artist/producer credits from the title")
                            .clicked()
                    {
                        editor.prefill("parse:prefix feat prod");
                    }
                });
            }
            ui.label(RichText::new("Ctrl+Enter apply and next · Ctrl+↓/↑ next/previous · Esc leaves the commandline; then j/k, Space play, u skip, d done").color(P.faint).small());
            ui.add_space(8.0);

            // A line prefilled for a flag that's gone since (fixed by a bulk edit) goes too;
            // only that one, not the same text typed by hand. (Typing exactly the prefill
            // in the very frame its flag goes would lose it too: harmless, nobody wants
            // "source:" once the source is fixed.)
            if let Some((track, kind, line)) = &self.prefilled
                && *track == id
                && !missing.iter().any(|k| k == kind)
            {
                editor.clear_line_if(line);
                self.prefilled = None;
            }

            // The line that fixes the first thing missing (once, when the track is shown),
            // once the editor has the track as it is (its title, not the library's older one).
            // When viewing a manual triage filter (proposal, possible_duplicate, etc.), leave
            // the line blank instead of auto-opening an unrelated automatic field dropdown.
            if self.focus_first
                && let Some(title) = editor.title(id)
            {
                self.focus_first = false;
                let focusing_manual = self.only.as_deref().is_some_and(|k| !vocab.is_automatic(k));
                let line = if focusing_manual {
                    None
                } else {
                    let active_first = self.only.as_deref().into_iter().filter(|k| missing.iter().any(|m| m == k));
                    active_first
                        .chain(missing.iter().map(String::as_str))
                        .find_map(|k| crate::ui::edit::editor::line_for(k, &title).map(|l| (k.to_string(), l)))
                };
                let line = line.map(|(kind, l)| {
                    self.prefilled = Some((id, kind, l.clone()));
                    l
                });
                match line {
                    Some(line) if editor.is_blank() => editor.prefill(&line),
                    _ => editor.opened(),
                }
                // (Shown, not asked for: a search being typed keeps the cursor.)
                editor.gently();
            }

            editor.show(ui, shell, catalog, &[id], None);
            if let Some(flags_after) = editor.take_saved() {
                self.after_saved(shell, catalog, id, flags_after);
            }


            // The file's own tags, to fix from: a click puts one in its field.
            let tags = d.file.embedded_tags.clone();
            if let Some(tags) = tags.as_object().filter(|t| !t.is_empty()) {
                ui.add_space(12.0);
                ui.label(RichText::new("Tags in the file").font(font(14.0, bold())));
                ui.label(RichText::new("Click one to use it: it goes in the editor's commandline (title:…, artist:…, album:…, date:…).").color(P.faint).small());
                egui::Grid::new(("review-tags", id)).num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
                    for (name, value) in tags {
                        let text = match value {
                            serde_json::Value::String(s) => s.clone(),
                            serde_json::Value::Array(a) => a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("; "),
                            other => other.to_string(),
                        };
                        ui.label(RichText::new(name).color(P.faint));
                        let field = tag_field(name);
                        let label = egui::Label::new(RichText::new(&text).color(if field.is_some() { P.text } else { P.muted })).sense(Sense::click()).truncate();
                        let response = ui.add(label);
                        if let Some(field) = field
                            && response.on_hover_text(format!("Use as the {field}")).clicked()
                        {
                            let key = match field {
                                "release date" => "date",
                                other => other,
                            };
                            editor.prefill(&format!("{key}:{}", crate::ui::edit::editor::quoted(&text)));
                        }
                        ui.end_row();
                    }
                });
            }
        });
        // (Not back if it was merged away meanwhile.)
        if !self.merged_away.contains(&id) {
            shell.track_editors.insert(id, ed);
        }
    }
}

/// The field a tag fills, by its name (as the file has it, in any case).
fn tag_field(name: &str) -> Option<&'static str> {
    match name.to_lowercase().as_str() {
        "title" | "tit2" => Some("title"),
        "artist" | "tpe1" | "albumartist" | "album_artist" | "tpe2" => Some("artist"),
        "album" | "talb" => Some("album"),
        "date" | "year" | "tdrc" | "tyer" | "originaldate" => Some("release date"),
        _ => None,
    }
}

/// Something nobody uses: an artist or an album.
enum Unused<'a> {
    Artist(&'a crate::catalog::model::Artist),
    Album(crate::catalog::Album<'a>),
}

/// Artists credited on nothing (no track, no album, in no grouping) and albums without
/// tracks, as far as the user sees: left behind when credits or tracks moved ("A feat. B"
/// after its credits were fixed). They can't be deleted (old revisions refer to them);
/// an artist is usually merged into the right one.
fn unused(catalog: &Catalog) -> Vec<Unused<'_>> {
    let members: std::collections::HashSet<uuid::Uuid> = catalog.groupings.iter().flat_map(|g| g.artists.iter().copied()).collect();
    let linked: std::collections::HashSet<uuid::Uuid> = catalog.extras.iter().filter(|e| !e.hidden).flat_map(|e| e.links.iter().map(|l| l.1)).collect();
    let artists = catalog
        .artists
        .iter()
        .filter(|a| a.track_count == 0 && a.album_count == 0 && !members.contains(&a.id) && !linked.contains(&a.id))
        .map(Unused::Artist);
    let albums = catalog
        .albums()
        .filter(|a| a.track_count() == 0 && !linked.contains(&a.id()))
        .map(Unused::Album);
    artists.chain(albums).collect()
}

/// `unused`, by name, each opening its page (where an artist is merged). `filter`: words
/// in the name.
fn unused_list(ui: &mut egui::Ui, shell: &mut Shell, catalog: &Catalog, filter: &str) {
    let words: Vec<String> = filter.to_lowercase().split_whitespace().map(str::to_string).collect();
    let name = |u: &Unused| match u {
        Unused::Artist(a) => a.label(),
        Unused::Album(a) => a.title().to_string(),
    };
    let mut shown: Vec<Unused> = unused(catalog).into_iter().filter(|u| {
        let text = name(u).to_lowercase();
        words.iter().all(|w| text.contains(w.as_str()))
    }).collect();
    shown.sort_by_key(|u| name(u).to_lowercase());
    ui.label(RichText::new("Artists credited on nothing and albums without tracks (as far as you can see). They can't be deleted, old versions refer to them: open one to merge it into the right one, or leave it.").color(P.muted));
    ui.add_space(6.0);
    if shown.is_empty() {
        ui.label(RichText::new("None (or nothing matches the filter).").color(P.faint));
        return;
    }
    egui::ScrollArea::vertical().id_salt("unused").auto_shrink([false, false]).show_rows(ui, 32.0, shown.len(), |ui, range| {
        for u in &shown[range] {
            let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width().min(760.0), 32.0), Sense::click());
            if response.hovered() {
                ui.painter().rect_filled(rect, 6, P.surface);
            }
            let (what, page) = match u {
                Unused::Artist(a) => ("artist", crate::ui::Page::Artist(a.id)),
                Unused::Album(a) => ("album", crate::ui::Page::Album(a.id())),
            };
            ui.painter().text(egui::pos2(rect.left() + 10.0, rect.center().y), egui::Align2::LEFT_CENTER, name(u), font(14.0, semibold()), P.text);
            ui.painter().text(egui::pos2(rect.right() - 10.0, rect.center().y), egui::Align2::RIGHT_CENTER, what, font(12.0, medium()), P.faint);
            if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                shell.act(Action::Go(page));
            }
        }
    });
}

/// The tracks a duplicate flag names.
fn duplicate_ids(flag: &Flag) -> Vec<Uuid> {
    let tracks = flag.related_tracks.as_array().cloned().unwrap_or_default();
    tracks.iter().filter_map(|t| t.get("id")?.as_str()?.parse().ok()).collect()
}

/// Catalog indices of active merge targets per flagged track: unjudged `possible_duplicate`
/// tracks and `proposal` alternate-version targets that are still in `catalog` and not
/// merged away in this session.
fn merge_targets_by_track(
    flags: &[Flag],
    catalog: &Catalog,
    done: &std::collections::HashSet<Uuid>,
    merged_away: &std::collections::HashSet<Uuid>,
    not_same: &std::collections::HashSet<(Uuid, Uuid)>,
) -> HashMap<Uuid, Vec<u32>> {
    let mut map: HashMap<Uuid, Vec<u32>> = HashMap::new();
    for f in flags {
        if done.contains(&f.id) {
            continue;
        }
        let targets: Vec<Uuid> = match f.kind.as_str() {
            "possible_duplicate" => duplicate_ids(f)
                .into_iter()
                .filter(|id| *id != f.track_id && !merged_away.contains(id) && !not_same.contains(&(f.track_id, *id)))
                .collect(),
            "proposal" => super::review_proposal::alternate_targets(f, catalog, merged_away),
            _ => continue,
        };
        if targets.is_empty() {
            continue;
        }
        let entry = map.entry(f.track_id).or_default();
        for other in targets {
            if let Some(idx) = catalog.track_index(other)
                && !entry.contains(&idx)
            {
                entry.push(idx);
            }
        }
    }
    map
}

/// A flag's other tracks or artists, as links.
fn related(ui: &mut egui::Ui, shell: &mut Shell, flag: &Flag) {
    let tracks = flag.related_tracks.as_array().cloned().unwrap_or_default();
    let artists = flag.related_artists.as_array().cloned().unwrap_or_default();
    if tracks.is_empty() && artists.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        for t in &tracks {
            let (Some(id), Some(title)) = (t.get("id").and_then(|v| v.as_str()).and_then(|v| v.parse::<Uuid>().ok()), t.get("title").and_then(|v| v.as_str())) else {
                continue;
            };
            let artist = t.get("artist_display").and_then(|v| v.as_str()).unwrap_or("");
            let label = if artist.is_empty() { title.to_string() } else { format!("{title} · {artist}") };
            if widgets::chip(ui, &label, false) {
                shell.act(Action::Go(crate::ui::Page::Track(id)));
            }
        }
        for a in &artists {
            let (Some(id), Some(name)) = (a.get("id").and_then(|v| v.as_str()).and_then(|v| v.parse::<Uuid>().ok()), a.get("name").and_then(|v| v.as_str())) else {
                continue;
            };
            let dis = a.get("disambiguation").and_then(|v| v.as_str()).filter(|d| !d.is_empty()).map(|d| format!(" ({d})")).unwrap_or_default();
            let label = shell.catalog.value.as_ref().and_then(|c| c.artist_label(id)).unwrap_or_else(|| format!("{name}{dis}"));
            if widgets::chip(ui, &label, false) {
                shell.act(Action::Go(crate::ui::Page::Artist(id)));
            }
        }
    });
}

/// Leaves the text field (moving to another track: the cursor goes to that one's first
/// field instead).
fn ctx_stop_text(ctx: &egui::Context) {
    ctx.memory_mut(|m| m.stop_text_input());
}

/// The file name in a path ("/music/a/Song.mp3" → "Song.mp3").
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The folder of a path ("/music/a/Song.mp3" → "/music/a").
fn folder(path: &str) -> &str {
    path.rfind(['/', '\\']).map_or("", |i| &path[..i])
}

/// Whether the track has a flag of `kind` still open (not done here).
fn has_open(issues: &HashMap<Uuid, Vec<(Uuid, String)>>, done: &std::collections::HashSet<Uuid>, kind: &str, track: &Uuid) -> bool {
    issues.get(track).is_some_and(|open| open.iter().any(|(flag, k)| k == kind && !done.contains(flag)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_track_whose_proposal_was_adopted_has_none_open_though_another_flag_is() {
        let (adopted, stale, weak) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let (a, b) = (Uuid::from_u128(10), Uuid::from_u128(11));
        let issues = HashMap::from([
            (a, vec![(adopted, "proposal".to_string()), (weak, "weak_source".to_string())]),
            (b, vec![(stale, "proposal".to_string())]),
        ]);
        let done = std::collections::HashSet::from([adopted]);
        assert!(!has_open(&issues, &done, "proposal", &a));
        assert!(has_open(&issues, &done, "weak_source", &a));
        assert!(has_open(&issues, &done, "proposal", &b), "left open (stale): still marked, to try again");
        assert!(!has_open(&issues, &done, "proposal", &Uuid::from_u128(12)));
    }

    #[test]
    fn paths() {
        assert_eq!(file_name("/music/a/Song.mp3"), "Song.mp3");
        assert_eq!(folder("/music/a/Song.mp3"), "/music/a");
        assert_eq!(folder("Song.mp3"), "");
    }

    #[test]
    fn merge_targets_include_duplicates_and_alternate_proposals() {
        let (a, b, c, d) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3), Uuid::from_u128(4));
        let row = |id: Uuid, title: &str| {
            serde_json::json!([id, title, "Ann", [], [], 1000, id, null, null, null, null, "released", [], "", false, "flac", [], [], null, null, null, null])
        };
        let body = serde_json::json!({
            "format": crate::catalog::model::FORMAT,
            "tracks": {"columns": ["id", "title", "artist_display", "credits", "albums", "duration_ms", "file_id", "cover_id", "cover_key",
                                    "release_date", "year", "status", "genres", "created_at", "is_restricted", "codec", "groupings", "platforms", "original_filename", "bitrate", "sample_rate", "sha256"],
                       "rows": [row(a, "A"), row(b, "B"), row(c, "C"), row(d, "D")]},
            "albums": {"columns": ["id", "title", "kind", "artist_display", "credits", "release_date", "year", "cover_id", "cover_key", "created_at", "track_count", "duration_ms", "groupings"], "rows": []},
            "artists": {"columns": ["id", "name", "disambiguation", "aliases", "track_count", "album_count"], "rows": []},
            "annotations": {"columns": ["kind", "id", "play_count", "last_played_at", "rating", "starred_at"], "rows": []},
            "issues": {"columns": ["track_id", "flags"], "rows": []},
            "groupings": {"columns": ["id", "kind", "name", "track_count", "album_count", "artists"], "rows": []},
            "playlists": []
        });
        let catalog = Catalog::build(crate::catalog::model::parse(body.to_string().as_bytes()).unwrap());
        let mk_flag = |id: u128, kind: &str, track_id: Uuid, related: serde_json::Value, related_tracks: serde_json::Value| Flag {
            id: Uuid::from_u128(id),
            kind: kind.into(),
            track_id,
            track_title: String::new(),
            track_artist: String::new(),
            related,
            related_tracks,
            related_artists: serde_json::json!([]),
            imported_from: None,
        };
        let flags = vec![
            mk_flag(100, "possible_duplicate", a, serde_json::json!({}), serde_json::json!([{"id": b}, {"id": c}])),
            mk_flag(
                101,
                "proposal",
                a,
                serde_json::json!({"relations": [{"kind": "alternate", "track_id": d}, {"kind": "remix_of", "track_id": c}]}),
                serde_json::json!([]),
            ),
            mk_flag(102, "possible_duplicate", b, serde_json::json!({}), serde_json::json!([{"id": a}])),
        ];
        let done = std::collections::HashSet::from([Uuid::from_u128(102)]);
        let merged_away = std::collections::HashSet::new();
        let not_same = std::collections::HashSet::from([(a, c)]);
        let targets = merge_targets_by_track(&flags, &catalog, &done, &merged_away, &not_same);
        let idx = |id: Uuid| catalog.track_index(id).unwrap();
        assert_eq!(targets.get(&a), Some(&vec![idx(b), idx(d)]), "b from duplicate, d from alternate proposal; c skipped (not_same + non-alternate)");
        assert!(!targets.contains_key(&b), "done flag ignored");
    }
}
