//! What decides what plays, for a platform that does the sound itself (Android's Media3):
//! the queue, repeat and shuffle, the quality, counting listens and keeping the queue
//! between runs, with no audio and no UI. The platform's player is an `Engine` this asks
//! things of, and tells this what happens (`on_transition`, `on_position`…).
//!
//! The same rules as the desktop's controller: the platform player holds the current
//! track and the one that comes next (its "next" slot), so playback goes on gaplessly. When
//! something changes what comes next (repeat, shuffle, the queue, the quality) the slot is
//! filled again with the right one.
//!
//! Everything here is a plain call that returns at once. The engine is only called after
//! the state is updated and its lock let go, so an engine may tell this about what it did
//! from inside the call.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use uuid::Uuid;

use super::on_disk::OnDisk;
use super::queue::{self, Queue, Upcoming};
use super::scrobble::Listen;
use super::{AudioSource, PlayerView, QueueItem};
use crate::resume::Resume;

/// Something to load into the platform player: the track and where its audio is fetched
/// from (a path on the server, with the quality applied).
#[derive(Debug, Clone, PartialEq)]
pub struct Load {
    pub item: QueueItem,
    pub path: String,
    /// The file on this device, when it's downloaded (play that, not `path`).
    pub local: Option<std::path::PathBuf>,
}

/// Where a downloaded file is, by its hash on the server.
pub type LocalFiles = Arc<dyn Fn(&str) -> Option<std::path::PathBuf> + Send + Sync>;

/// The platform's player.
pub trait Engine: Send + Sync {
    /// Plays this now, from `at`, paused or not, in place of what plays. The next slot is
    /// emptied (it's filled again by `set_next`).
    fn play(&self, load: &Load, at: Duration, paused: bool);
    /// What plays after the current track, gaplessly (None: nothing).
    fn set_next(&self, load: Option<&Load>);
    fn set_paused(&self, paused: bool);
    fn seek(&self, to: Duration);
    /// Goes on to what is in the next slot, now.
    fn skip(&self);
    fn stop(&self);
}

enum Command {
    Play(Load, Duration, bool),
    SetNext(Option<Load>),
    Paused(bool),
    Seek(Duration),
    Skip,
    Stop,
}

/// What is in the engine's next slot.
#[derive(Clone, PartialEq)]
struct Slot {
    upcoming: Upcoming,
    load: Load,
}

struct State {
    queue: Queue,
    slot: Option<Slot>,
    repeat: bool,
    shuffle: bool,
    quality: Option<u32>,
    position: Duration,
    /// When `position` was reported.
    at: Instant,
    /// Playback speed rate (1.0 = normal), used to advance `PlayerView::position_now`.
    speed: f32,
    playing: bool,
    paused: bool,
    listen: Listen,
    local: Option<LocalFiles>,
    /// While offline, what can play (the rest is passed over).
    on_disk: OnDisk,
    /// Something to tell the user (tracks passed over), handed to `notify` after the change.
    notice: Option<String>,
}

pub struct Player {
    state: Mutex<State>,
    engine: Mutex<Option<Arc<dyn Engine>>>,
    runtime: tokio::runtime::Handle,
    waker: crate::Waker,
    resume: Mutex<Option<Resume>>,
    /// Where listens go (None: nowhere, for tests).
    outbox: Mutex<Option<Arc<crate::outbox::Outbox>>>,
    /// Tells the user something, in words.
    notify: Mutex<Option<Arc<dyn Fn(String) + Send + Sync>>>,
}

impl Player {
    pub fn new(runtime: tokio::runtime::Handle, waker: crate::Waker) -> Player {
        Player {
            state: Mutex::new(State {
                queue: Queue::default(),
                slot: None,
                repeat: false,
                shuffle: false,
                quality: None,
                position: Duration::ZERO,
                at: Instant::now(),
                speed: 1.0,
                playing: false,
                paused: false,
                listen: Listen::default(),
                local: None,
                on_disk: OnDisk::default(),
                notice: None,
            }),
            engine: Mutex::new(None),
            runtime,
            waker,
            resume: Mutex::new(None),
            outbox: Mutex::new(None),
            notify: Mutex::new(None),
        }
    }

    /// What can play while offline (the app fills it in when the server goes away).
    pub fn on_disk(&self) -> OnDisk {
        self.state.lock().unwrap().on_disk.clone()
    }

    /// Where notices go (tracks passed over: not on this device).
    pub fn on_notice(&self, notify: Arc<dyn Fn(String) + Send + Sync>) {
        *self.notify.lock().unwrap() = Some(notify);
    }

    /// What's on the device changed, or the server went or came: the next slot is filled
    /// again if what comes next is no longer what it holds.
    pub fn playable_changed(&self) {
        self.change(|_, _| {});
    }

    /// The platform's player, once it's there. If something is loaded already (a queue
    /// brought back at start, before the player started), it's handed over, paused.
    pub fn attach(&self, engine: Arc<dyn Engine>) {
        *self.engine.lock().unwrap() = Some(engine);
        let mut commands = Vec::new();
        {
            let mut s = self.state.lock().unwrap();
            if let Some(item) = s.queue.current.as_ref().map(|c| c.item.clone()) {
                s.slot = None;
                s.paused = true;
                commands.push(Command::Play(s.load_of(&item), s.position, true));
                s.fill_next_slot(&mut commands);
            }
        }
        self.run(commands);
    }

    /// Keeps the queue between runs from now on (see `resume`).
    pub fn keep_with(&self, resume: Resume) {
        *self.resume.lock().unwrap() = Some(resume);
    }

    /// Where downloaded files are: what's there plays from the device.
    pub fn set_local(&self, find: LocalFiles) {
        self.state.lock().unwrap().local = Some(find);
    }

    /// Where listens go from now on (the outbox of whoever is logged in).
    pub fn send_listens_to(&self, outbox: Option<Arc<crate::outbox::Outbox>>) {
        *self.outbox.lock().unwrap() = outbox;
    }

    // ---- What to play ----

    /// Plays from a list (an album, a playlist), starting with `start`. Shuffled (if
    /// shuffle is on): `start` first, then the others in a random order. The hand-made
    /// queue stays.
    pub fn play_list(&self, items: Vec<QueueItem>, start: usize) {
        self.play_list_at(items, start, Duration::ZERO, false);
    }

    fn play_list_at(&self, items: Vec<QueueItem>, start: usize, at: Duration, paused: bool) {
        self.change(|s, out| {
            let shuffled = s.shuffle;
            if let Some(item) = s.queue.play_list(items, start, shuffled) {
                s.start(item, at, paused, out);
            }
        });
    }

    /// Plays a place in the queue or the list now.
    pub fn play_place(&self, place: queue::Place) {
        self.change(|s, out| {
            if let Some(item) = s.queue.play(place) {
                s.start(item, Duration::ZERO, false, out);
            }
        });
    }

    /// The next track (even when looping this one).
    pub fn next(&self) {
        self.change(|s, out| {
            let on_disk = s.on_disk.clone();
            let Some(upcoming) = s.queue.upcoming_where(false, |i| on_disk.playable(i)) else { return };
            // Already in the next slot: go on to it.
            let loaded = s.slot.as_ref().is_some_and(|slot| slot.upcoming == upcoming);
            let item = s.queue.item(upcoming).cloned();
            s.queue.advance(upcoming);
            let Some(item) = item else { return };
            if loaded {
                s.slot = None;
                s.note_start(&item);
                out.push(Command::Skip);
            } else {
                s.start(item, Duration::ZERO, false, out);
            }
        });
    }

    /// The track played before, or this one again from its start when it has played more
    /// than 3 seconds (or there is no history).
    pub fn previous(&self) {
        self.change(|s, out| {
            if s.position <= Duration::from_secs(3) && s.queue.has_previous() {
                if let Some(item) = s.queue.step_back() {
                    s.start(item, Duration::ZERO, false, out);
                }
            } else {
                s.seek(Duration::ZERO, out);
            }
        });
    }

    pub fn toggle_repeat(&self) {
        self.change(|s, _| s.repeat = !s.repeat);
    }

    /// The choices about looping and shuffling (see `PlayOrder`).
    pub fn set_order(&self, order: super::PlayOrder) {
        self.change(|s, _| s.queue.set_order(order));
    }

    pub fn toggle_shuffle(&self) {
        self.change(|s, _| {
            s.shuffle = !s.shuffle;
            let on = s.shuffle;
            s.queue.set_shuffled(on);
        });
    }

    /// Queues tracks by hand: at the end of the queue, or (`first`) at its start. With
    /// nothing playing, the first plays.
    pub fn enqueue(&self, items: Vec<QueueItem>, first: bool) {
        self.change(|s, out| {
            if let Some(item) = s.queue.enqueue(items, first) {
                s.start(item, Duration::ZERO, false, out);
            }
        });
    }

    pub fn remove(&self, place: queue::Place) {
        self.change(|s, _| {
            s.queue.remove(place);
        });
    }

    pub fn clear_queued(&self) {
        self.change(|s, _| {
            s.queue.clear_queued();
        });
    }

    pub fn move_queued(&self, from: usize, to: usize) {
        self.change(|s, _| {
            s.queue.move_queued(from, to);
        });
    }

    /// Streams copies at this quality (kbps; None: what the server gives). Applies from
    /// the next track: what plays goes on, and the next slot is filled again.
    pub fn set_quality(&self, kbps: Option<u32>) {
        self.change(|s, _| s.quality = kbps);
    }

    // ---- The player ----

    pub fn set_paused(&self, paused: bool) {
        self.change(|s, out| {
            if s.queue.current.is_some() {
                s.paused = paused;
                out.push(Command::Paused(paused));
            }
        });
    }

    pub fn seek(&self, to: Duration) {
        self.change(|s, out| s.seek(to, out));
    }

    /// Updates the playback speed rate used to interpolate `PlayerView::position_now`
    /// between platform position reports.
    pub fn set_speed(&self, speed: f32) {
        let speed = if speed.is_finite() && speed > 0.0 { speed } else { 1.0 };
        let mut s = self.state.lock().unwrap();
        let now = Instant::now();
        if s.playing && !s.paused {
            let delta = now.saturating_duration_since(s.at).mul_f32(s.speed);
            s.position += delta;
        }
        s.at = now;
        s.speed = speed;
    }

    /// Stops and empties the list and the queue.
    pub fn stop(&self) {
        self.change(|s, out| {
            s.queue.clear();
            s.slot = None;
            s.playing = false;
            s.paused = false;
            s.position = Duration::ZERO;
            out.push(Command::Stop);
        });
    }

    /// The queue as it was when the app last closed: loaded, paused at `at`.
    #[allow(clippy::too_many_arguments)]
    pub fn restore(
        &self,
        list: Vec<QueueItem>,
        list_index: usize,
        queued: Vec<QueueItem>,
        current_queued: Option<QueueItem>,
        history: Vec<QueueItem>,
        at: Duration,
        repeat: bool,
        shuffle: bool,
    ) {
        self.change(|s, out| {
            s.repeat = repeat;
            s.shuffle = shuffle;
            s.queue.restore_list(list, list_index, shuffle);
            s.queue.queued = Arc::new(queued);
            s.queue.set_history(history);
            if let Some(item) = current_queued {
                s.queue.current = Some(queue::Current { item, origin: queue::Origin::Queued });
            }
            if let Some(item) = s.queue.current.as_ref().map(|c| c.item.clone()) {
                s.start(item, at, true, out);
            }
        });
    }

    /// Brings back the queue kept by `keep_with` (from the last run), paused where it was,
    /// if nothing is loaded yet. Tracks that are gone from the catalog are left out.
    pub fn restore_saved(&self, catalog: &crate::catalog::Catalog) {
        if self.state.lock().unwrap().queue.current.is_some() {
            return;
        }
        let Some((list, queue, position)) = self.resume.lock().unwrap().as_ref().and_then(|r| r.load()) else { return };
        let item = |id: &Uuid| catalog.track_index(*id).map(|i| super::queue_item(catalog, i));
        let (mut items, mut before) = (Vec::new(), 0);
        for (n, id) in list.tracks.iter().enumerate() {
            if let Some(found) = item(id) {
                before += usize::from(n < queue.index);
                items.push(found);
            }
        }
        let index = before.min(items.len().saturating_sub(1));
        let queued = queue.queued.iter().filter_map(item).collect();
        let current_queued = queue.current_queued.as_ref().and_then(item);
        let history = queue.history.iter().filter_map(item).collect();
        let playing = current_queued.as_ref().or(items.get(index)).map(|i: &QueueItem| i.track_id);
        let at = position.filter(|p| Some(p.track) == playing).map_or(Duration::ZERO, |p| Duration::from_millis(p.position_ms));
        self.restore(items, index, queued, current_queued, history, at, queue.repeat, queue.shuffle);
    }

    // ---- What the platform's player tells ----

    /// The platform's player went on to the item in the next slot by itself.
    pub fn on_transition(&self) {
        self.change(|s, _| {
            let Some(slot) = s.slot.take() else { return };
            s.queue.advance(slot.upcoming);
            let item = slot.load.item;
            s.note_start(&item);
        });
    }

    /// Called regularly (about twice a second) while it plays, and when something about
    /// it changes: how far into the current track, and whether it plays or waits.
    pub fn on_position(&self, position: Duration, playing: bool, paused: bool) {
        let (heard, view, flipped) = {
            let mut s = self.state.lock().unwrap();
            let flipped = (s.playing, s.paused) != (playing, paused);
            s.position = position;
            s.at = Instant::now();
            s.playing = playing;
            s.paused = paused;
            let current = s.queue.current.as_ref().map(|c| c.item.clone());
            let length = current.as_ref().and_then(|c| c.duration_ms).map(|ms| Duration::from_millis(ms.max(0) as u64));
            // A file that didn't import, or an extra, isn't a track: nothing to count.
            let track = current.filter(|c| c.source == AudioSource::File).map(|c| c.track_id);
            let heard = s.listen.update(track.filter(|_| playing), length, position, paused);
            (heard, s.view(), flipped)
        };
        // Starting, pausing and stopping show in the UI as they happen.
        if flipped {
            self.waker.changed();
        }
        if let Some(track) = heard {
            self.report_listen(track);
        }
        if let Some(resume) = self.resume.lock().unwrap().as_mut() {
            resume.save(&view, &self.runtime);
        }
    }

    /// Playback ended: nothing comes after the last track.
    pub fn on_ended(&self) {
        self.change(|s, _| {
            s.playing = false;
            s.paused = false;
        });
    }

    pub fn view(&self) -> PlayerView {
        self.state.lock().unwrap().view()
    }

    // ---- Inside ----

    /// Runs a change of state, then does what it asked of the engine, and fills the next
    /// slot if what comes next is no longer what it holds.
    fn change(&self, f: impl FnOnce(&mut State, &mut Vec<Command>)) {
        let mut commands = Vec::new();
        let notice = {
            let mut s = self.state.lock().unwrap();
            f(&mut s, &mut commands);
            s.fill_next_slot(&mut commands);
            s.notice.take()
        };
        self.run(commands);
        if let (Some(notice), Some(notify)) = (notice, self.notify.lock().unwrap().clone()) {
            notify(notice);
        }
        self.waker.changed();
    }

    fn run(&self, commands: Vec<Command>) {
        let Some(engine) = self.engine.lock().unwrap().clone() else { return };
        for command in commands {
            match command {
                Command::Play(load, at, paused) => engine.play(&load, at, paused),
                Command::SetNext(load) => engine.set_next(load.as_ref()),
                Command::Paused(paused) => engine.set_paused(paused),
                Command::Seek(to) => engine.seek(to),
                Command::Skip => engine.skip(),
                Command::Stop => engine.stop(),
            }
        }
    }

    /// A listen, to the outbox (sent now, or when the server is back).
    fn report_listen(&self, track: Uuid) {
        let Some(outbox) = self.outbox.lock().unwrap().clone() else { return };
        outbox.push(crate::outbox::Change::played(track));
        self.waker.changed();
    }
}

/// Whether the platform's player (Media3) decodes this codec (by the name the library
/// keeps it under).
fn platform_plays(codec: &str) -> bool {
    matches!(codec, "flac" | "mp3" | "aac" | "opus" | "vorbis") || (codec.starts_with("pcm_") && codec.ends_with("le"))
}

impl State {
    fn path_of(&self, item: &QueueItem) -> String {
        let path = item.stream_path();
        match (item.source, self.quality) {
            (AudioSource::File, Some(kbps)) => format!("{path}?kbps={kbps}"),
            // What the platform can't decode comes as a copy it can.
            (AudioSource::File, None) if !item.codec.as_deref().is_none_or(platform_plays) => format!("{path}?transcode=true"),
            _ => path,
        }
    }

    fn load_of(&self, item: &QueueItem) -> Load {
        let local = item.sha256.as_deref().zip(self.local.as_ref()).and_then(|(sha, find)| find(sha));
        Load { item: item.clone(), path: self.path_of(item), local }
    }

    /// Starts `item` now: the engine plays it, and its next slot is empty. While offline,
    /// one not on the device is passed over for the next that is (none: nothing plays).
    fn start(&mut self, mut item: QueueItem, mut at: Duration, paused: bool, out: &mut Vec<Command>) {
        let on_disk = self.on_disk.clone();
        let mut skipped = 0;
        while !on_disk.playable(&item) {
            skipped += 1;
            let next = self.queue.upcoming_where(false, |i| on_disk.playable(i)).and_then(|upcoming| {
                let next = self.queue.item(upcoming).cloned();
                self.queue.advance(upcoming);
                next
            });
            match next {
                Some(next) => (item, at) = (next, Duration::ZERO),
                None => {
                    self.notice = Some("Not on this device, and nothing after it is: nothing to play offline.".into());
                    self.slot = None;
                    self.playing = false;
                    self.paused = false;
                    out.push(Command::Stop);
                    return;
                }
            }
        }
        if skipped > 0 {
            self.notice = Some(format!("Not on this device: skipped {skipped}."));
        }
        self.slot = None;
        self.note_start(&item);
        self.position = at;
        self.at = Instant::now();
        self.paused = paused;
        self.playing = true;
        out.push(Command::Play(self.load_of(&item), at, paused));
    }

    /// Something else plays now (the view shows its start).
    fn note_start(&mut self, _item: &QueueItem) {
        self.position = Duration::ZERO;
        self.at = Instant::now();
        self.playing = true;
    }

    fn seek(&mut self, to: Duration, out: &mut Vec<Command>) {
        if self.queue.current.is_some() {
            self.position = to;
            self.at = Instant::now();
            out.push(Command::Seek(to));
        }
    }

    /// If what comes next isn't what the slot holds, it's filled again (emptied: nothing
    /// comes next).
    fn fill_next_slot(&mut self, out: &mut Vec<Command>) {
        if self.queue.current.is_none() {
            return;
        }
        let on_disk = self.on_disk.clone();
        let want = self.queue.upcoming_where(self.repeat, |i| on_disk.playable(i)).and_then(|upcoming| {
            let load = self.load_of(self.queue.item(upcoming)?);
            Some(Slot { upcoming, load })
        });
        if want != self.slot {
            out.push(Command::SetNext(want.as_ref().map(|s| s.load.clone())));
            self.slot = want;
        }
    }

    fn view(&self) -> PlayerView {
        let q = &self.queue;
        PlayerView {
            current: q.current.as_ref().map(|c| c.item.clone()),
            current_queued: q.current.as_ref().is_some_and(|c| c.queued()),
            current_history: q.current.as_ref().is_some_and(|c| c.from_history()),
            list: q.list.clone(),
            list_index: q.list_index,
            list_next: q.list_next(),
            round: q.round_place(),
            forward: q.forward.clone(),
            queued: q.queued.clone(),
            history: q.history.clone(),
            position: self.position,
            at: self.at,
            rate: self.speed,
            paused: self.paused,
            playing: self.playing,
            repeat: self.repeat,
            shuffle: self.shuffle,
            volume: 1.0,
            muted: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Weak;

    /// Writes down what it's asked, one line each; and asks the player about itself from
    /// inside every call (which must not wait on a lock the call holds).
    #[derive(Default)]
    struct Fake {
        log: Mutex<Vec<String>>,
        player: Mutex<Weak<Player>>,
    }

    impl Fake {
        fn note(&self, line: String) {
            if let Some(player) = self.player.lock().unwrap().upgrade() {
                player.view();
            }
            self.log.lock().unwrap().push(line);
        }

        /// What was asked since last time.
        fn took(&self) -> Vec<String> {
            std::mem::take(&mut *self.log.lock().unwrap())
        }
    }

    impl Engine for Fake {
        fn play(&self, load: &Load, at: Duration, paused: bool) {
            self.note(format!("play {} @{}{}", load.item.title, at.as_secs(), if paused { " paused" } else { "" }));
        }
        fn set_next(&self, load: Option<&Load>) {
            self.note(format!("next {}", load.map_or("-".to_string(), |l| format!("{} {}", l.item.title, l.path))));
        }
        fn set_paused(&self, paused: bool) {
            self.note(format!("paused {paused}"));
        }
        fn seek(&self, to: Duration) {
            self.note(format!("seek {}", to.as_secs()));
        }
        fn skip(&self) {
            self.note("skip".into());
        }
        fn stop(&self) {
            self.note("stop".into());
        }
    }

    fn item(n: u128) -> QueueItem {
        QueueItem {
            track_id: Uuid::from_u128(n),
            file_id: Uuid::from_u128(n),
            source: AudioSource::File,
            title: n.to_string(),
            artist: String::new(),
            album: None,
            duration_ms: Some(100_000),
            codec: None,
            sha256: None,
            cover: None,
        }
    }

    fn items(ns: &[u128]) -> Vec<QueueItem> {
        ns.iter().map(|&n| item(n)).collect()
    }

    fn path(n: u128) -> String {
        format!("/api/files/{}/stream", Uuid::from_u128(n))
    }

    struct Rig {
        player: Arc<Player>,
        engine: Arc<Fake>,
        _runtime: tokio::runtime::Runtime,
    }

    fn rig() -> Rig {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let player = Arc::new(Player::new(runtime.handle().clone(), Arc::new(crate::NoWake)));
        let engine = Arc::new(Fake::default());
        *engine.player.lock().unwrap() = Arc::downgrade(&player);
        player.attach(engine.clone());
        Rig { player, engine, _runtime: runtime }
    }

    fn current(p: &Player) -> String {
        p.view().current.map(|c| c.title).unwrap_or_default()
    }

    /// Items with hashes; `here`: which are on the device.
    fn offline_with(r: &Rig, ns: &[u128], here: &[u128]) -> Vec<QueueItem> {
        let hash = |n: u128| format!("{n:064x}");
        let on_disk = r.player.on_disk();
        on_disk.set(Some(here.iter().map(|&n| super::super::on_disk::parse(&hash(n)).unwrap()).collect()));
        ns.iter().map(|&n| QueueItem { sha256: Some(hash(n)), ..item(n) }).collect()
    }

    #[test]
    fn offline_what_isnt_on_the_device_is_passed_over() {
        let r = rig();
        r.player.set_order(super::super::PlayOrder { list_end: super::super::ListEnd::Stop, ..Default::default() });
        let notices = Arc::new(Mutex::new(Vec::new()));
        let n = notices.clone();
        r.player.on_notice(Arc::new(move |text| n.lock().unwrap().push(text)));
        let list = offline_with(&r, &[1, 2, 3], &[1, 3]);
        r.player.play_list(list.clone(), 0);
        assert_eq!(r.engine.took(), ["play 1 @0", &format!("next 3 {}", path(3))], "2 isn't next: 3 is");
        r.player.on_transition();
        assert_eq!(current(&r.player), "3");
        // Starting on one that isn't here starts the next that is.
        r.player.play_list(list.clone(), 1);
        assert_eq!(r.engine.took()[0], "play 3 @0");
        assert_eq!(notices.lock().unwrap().last().unwrap(), "Not on this device: skipped 1.");
        // None after it: nothing plays.
        let none = offline_with(&r, &[4, 5], &[]);
        r.player.play_list(none, 0);
        assert_eq!(r.engine.took(), ["stop"]);
        assert!(!r.player.view().playing);
        // Online (nothing limits it): nothing is passed over.
        r.player.on_disk().set(None);
        r.player.play_list(list, 1);
        assert_eq!(r.engine.took(), ["play 2 @0", &format!("next 3 {}", path(3))]);
    }

    #[test]
    fn a_list_plays_and_the_next_slot_holds_what_follows() {
        let r = rig();
        r.player.set_order(super::super::PlayOrder { list_end: super::super::ListEnd::Stop, ..Default::default() });
        r.player.play_list(items(&[1, 2, 3]), 0);
        assert_eq!(r.engine.took(), ["play 1 @0", &format!("next 2 {}", path(2))]);
        // The platform went on by itself: 2 plays, 3 is next, then nothing is.
        r.player.on_transition();
        assert_eq!((current(&r.player), r.engine.took()), ("2".into(), vec![format!("next 3 {}", path(3))]));
        r.player.on_transition();
        assert_eq!((current(&r.player), r.engine.took()), ("3".into(), vec![]));
        r.player.on_transition();
        assert_eq!(current(&r.player), "3", "nothing was in the slot: nothing changes");
    }

    #[test]
    fn a_list_that_loops_has_its_start_in_the_slot_at_its_end() {
        let r = rig();
        r.player.play_list(items(&[1, 2]), 0);
        r.player.on_transition();
        assert_eq!(r.engine.took().last().unwrap(), &format!("next 1 {}", path(1)));
        assert_eq!(r.player.view().next().map(|i| i.title.clone()), Some("1".into()));
        r.player.on_transition();
        assert_eq!(current(&r.player), "1");
        r.engine.took();
        // A single track stops after it.
        r.player.play_list(items(&[5]), 0);
        assert_eq!(r.engine.took(), ["play 5 @0"]);
    }

    #[test]
    fn next_goes_on_to_what_is_loaded() {
        let r = rig();
        r.player.set_order(super::super::PlayOrder { list_end: super::super::ListEnd::Stop, ..Default::default() });
        r.player.play_list(items(&[1, 2, 3]), 0);
        r.engine.took();
        r.player.next();
        assert_eq!(r.engine.took(), ["skip".to_string(), format!("next 3 {}", path(3))]);
        assert_eq!(current(&r.player), "2");
        r.player.next();
        r.player.next();
        assert_eq!(current(&r.player), "3", "the last one stays");
    }

    #[test]
    fn previous_restarts_after_three_seconds_else_goes_back() {
        let r = rig();
        r.player.play_list(items(&[1, 2, 3]), 0);
        r.player.next();
        r.engine.took();
        r.player.on_position(Duration::from_secs(10), true, false);
        r.player.previous();
        assert_eq!(r.engine.took(), ["seek 0"]);
        assert_eq!(current(&r.player), "2");
        r.player.on_position(Duration::from_secs(1), true, false);
        r.player.previous();
        assert_eq!(r.engine.took(), ["play 1 @0".to_string(), format!("next 2 {}", path(2))]);
        r.player.on_position(Duration::from_secs(1), true, false);
        r.player.previous();
        assert_eq!(r.engine.took(), ["seek 0"], "no more history: this one again");
    }

    #[test]
    fn previous_crosses_into_earlier_list_and_next_returns() {
        let r = rig();
        r.player.play_list(items(&[1, 2]), 0);
        r.player.play_list(items(&[5, 6, 7]), 1); // 6 plays; history = [1]
        r.engine.took();
        r.player.on_position(Duration::from_secs(1), true, false);
        r.player.previous();
        assert_eq!(current(&r.player), "1");
        assert_eq!(r.engine.took(), ["play 1 @0".to_string(), format!("next 6 {}", path(6))]);
        r.player.next();
        assert_eq!(current(&r.player), "6");
        r.player.next();
        assert_eq!(current(&r.player), "7");
    }

    #[test]
    fn repeat_makes_the_current_track_the_next_one() {
        let r = rig();
        r.player.play_list(items(&[1, 2]), 0);
        r.engine.took();
        r.player.toggle_repeat();
        assert_eq!(r.engine.took(), [format!("next 1 {}", path(1))]);
        r.player.on_transition();
        // 1 plays again; the slot was used up, so 1 is put there again.
        assert_eq!((current(&r.player), r.engine.took()), ("1".into(), vec![format!("next 1 {}", path(1))]));
        r.player.toggle_repeat();
        assert_eq!(r.engine.took(), [format!("next 2 {}", path(2))]);
    }

    #[test]
    fn queueing_changes_the_slot_and_plays_when_idle() {
        let r = rig();
        r.player.enqueue(items(&[10, 11]), false);
        assert_eq!(r.engine.took(), ["play 10 @0".to_string(), format!("next 11 {}", path(11))]);
        r.player.play_list(items(&[1, 2]), 0);
        r.engine.took();
        r.player.enqueue(items(&[20]), false);
        assert_eq!(r.engine.took(), Vec::<String>::new(), "11 was first in the queue already");
        r.player.enqueue(items(&[30]), true);
        assert_eq!(r.engine.took(), [format!("next 30 {}", path(30))]);
        r.player.remove(queue::Place::Queued(0));
        assert_eq!(r.engine.took(), [format!("next 11 {}", path(11))]);
        r.player.clear_queued();
        assert_eq!(r.engine.took(), [format!("next 2 {}", path(2))]);
    }

    #[test]
    fn the_ui_is_woken_when_playing_starts_or_pauses_but_not_for_every_position() {
        struct Count(std::sync::atomic::AtomicUsize);
        impl crate::Wake for Count {
            fn changed(&self) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let count = Arc::new(Count(Default::default()));
        let player = Player::new(runtime.handle().clone(), count.clone());
        let woken = || count.0.load(std::sync::atomic::Ordering::SeqCst);
        player.on_position(Duration::from_secs(1), false, true);
        let before = woken();
        player.on_position(Duration::from_secs(2), true, false);
        assert_eq!(woken(), before + 1, "it began playing");
        player.on_position(Duration::from_secs(3), true, false);
        assert_eq!(woken(), before + 1, "a position alone is not news");
    }

    #[test]
    fn what_the_platform_cannot_decode_is_asked_for_as_a_copy() {
        assert!(platform_plays("flac") && platform_plays("pcm_s16le"));
        assert!(!platform_plays("alac") && !platform_plays("pcm_s16be") && !platform_plays("wavpack"));
        let mut item = QueueItem {
            track_id: Uuid::from_u128(1),
            file_id: Uuid::from_u128(2),
            source: AudioSource::File,
            title: String::new(),
            artist: String::new(),
            album: None,
            duration_ms: None,
            cover: None,
            codec: Some("alac".into()),
            sha256: None,
        };
        let state = State {
            queue: Queue::default(),
            slot: None,
            repeat: false,
            shuffle: false,
            quality: None,
            position: Duration::ZERO,
            at: Instant::now(),
            speed: 1.0,
            playing: false,
            paused: false,
            listen: Listen::default(),
            local: None,
            on_disk: OnDisk::default(),
            notice: None,
        };
        assert!(state.path_of(&item).ends_with("?transcode=true"));
        item.codec = Some("flac".into());
        assert!(!state.path_of(&item).contains('?'));
        item.codec = None;
        assert!(!state.path_of(&item).contains('?'));
    }

    #[test]
    fn the_quality_applies_to_what_comes_next() {
        let r = rig();
        r.player.play_list(items(&[1, 2]), 0);
        r.engine.took();
        r.player.set_quality(Some(128));
        assert_eq!(r.engine.took(), [format!("next 2 {}?kbps=128", path(2))]);
        r.player.set_quality(None);
        assert_eq!(r.engine.took(), [format!("next 2 {}", path(2))]);
    }

    #[test]
    fn shuffle_keeps_what_plays_and_mixes_the_rest() {
        let r = rig();
        r.player.play_list(items(&(1..=30).collect::<Vec<_>>()), 4);
        r.engine.took();
        r.player.toggle_shuffle();
        let v = r.player.view();
        assert!(v.shuffle);
        assert_eq!(current(&r.player), "5");
        // (By chance the shuffled order may already have 6 next: then nothing changes below.)
        // (Nothing sent: the slot already held 6.)
        let first = r.engine.took();
        let six_was_next = first.is_empty() || first.last().cloned() == Some(format!("next 6 {}", path(6)));
        let mut all: Vec<_> = v.list.iter().map(|i| i.title.clone()).collect();
        all.sort_by_key(|t| t.parse::<u32>().unwrap());
        assert_eq!(all.len(), 30);
        r.player.toggle_shuffle();
        assert!(!r.player.view().shuffle);
        // Back in order, still on 5, so 6 is next.
        let took = r.engine.took();
        assert!(took.last().cloned() == Some(format!("next 6 {}", path(6))) || (six_was_next && took.is_empty()), "{took:?} {six_was_next}");
    }

    #[test]
    fn pausing_seeking_and_stopping() {
        let r = rig();
        r.player.set_paused(true);
        assert_eq!(r.engine.took(), Vec::<String>::new(), "nothing plays: nothing to pause");
        r.player.play_list(items(&[1, 2]), 0);
        r.engine.took();
        r.player.set_paused(true);
        r.player.seek(Duration::from_secs(42));
        assert_eq!(r.engine.took(), ["paused true", "seek 42"]);
        assert_eq!(r.player.view().position, Duration::from_secs(42));
        r.player.stop();
        assert_eq!(r.engine.took(), ["stop"]);
        assert!(r.player.view().current.is_none());
    }

    #[test]
    fn a_restored_queue_waits_paused_where_it_was() {
        let r = rig();
        r.player.restore(items(&[1, 2, 3]), 1, items(&[10]), None, items(&[9]), Duration::from_secs(30), true, false);
        assert_eq!(r.engine.took(), ["play 2 @30 paused".to_string(), format!("next 2 {}", path(2))], "repeat is on");
        let v = r.player.view();
        assert!(v.paused && v.repeat && v.playing);
        assert_eq!(v.queued.len(), 1);
        assert_eq!(v.history.len(), 1);
    }

    #[test]
    fn an_engine_that_comes_late_gets_what_is_loaded() {
        let r = rig();
        let late = Arc::new(Fake::default());
        let player = Arc::new(Player::new(r._runtime.handle().clone(), Arc::new(crate::NoWake)));
        player.restore(items(&[1, 2]), 0, vec![], None, vec![], Duration::from_secs(7), false, false);
        player.attach(late.clone());
        assert_eq!(late.took(), ["play 1 @7 paused".to_string(), format!("next 2 {}", path(2))]);
    }

    #[test]
    fn playing_another_list_keeps_the_queue() {
        let r = rig();
        r.player.play_list(items(&[1, 2]), 0);
        r.player.enqueue(items(&[10]), false);
        r.player.play_list(items(&[5, 6, 7]), 1);
        r.engine.took();
        r.player.next();
        assert_eq!(current(&r.player), "10");
        r.player.next();
        assert_eq!(current(&r.player), "7");
    }

    #[test]
    fn playback_speed_sets_view_rate() {
        let r = rig();
        r.player.play_list(items(&[1]), 0);
        assert_eq!(r.player.view().rate, 1.0);
        r.player.set_speed(0.5);
        assert_eq!(r.player.view().rate, 0.5);
        r.player.set_speed(1.5);
        assert_eq!(r.player.view().rate, 1.5);
        r.player.set_speed(0.0);
        assert_eq!(r.player.view().rate, 1.0, "non-positive speed falls back to 1x");
        r.player.set_speed(f32::NAN);
        assert_eq!(r.player.view().rate, 1.0, "NaN speed falls back to 1x");
    }
}
