//! The queue, in three parts:
//!
//! - **the list** (automatic): what was played from (an album, a playlist, a table),
//!   and where in it playback is. Playing something from a page replaces it. Shuffle
//!   mixes this part.
//! - **the queue** (manual): tracks queued by hand (`q` at its end, Shift+Q at its
//!   start). They play before the list goes on, and stay when another list is played.
//! - **the history**: tracks played before the current one (kept across list changes,
//!   capped at `HISTORY`), so Previous always goes back to what was actually heard.
//!   Stepping back keeps displaced tracks ahead in `forward` so Next returns to them.
//!
//! When the list ends it starts over, or playback stops (`PlayOrder::list_end`). In its
//! own order, or shuffled with the same order every round, it starts over from the top. A
//! shuffled list that gets a new order every round has the next round added to its end
//! as the last track of a round plays, and the round before it is dropped once the new
//! one plays (kept until then for Previous). Shuffled fully at random, the list is what
//! played (the last `HISTORY`), what plays, and one track picked ahead. Adding ahead of
//! time keeps what comes next known, so it can be loaded for gapless playback.
//!
//! Nothing here plays anything: the controller asks what comes next, hands it to the
//! audio thread, and tells the queue when it plays.

use std::sync::Arc;

use super::{ListEnd, PlayOrder, QueueItem, ShuffleStyle};

/// How many previously played tracks are kept (for Previous and the Queue page).
pub const HISTORY: usize = 100;

/// Where the current track came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    List,
    Queued,
    History,
}

/// What plays, and where it came from.
#[derive(Debug, Clone)]
pub struct Current {
    pub item: QueueItem,
    pub origin: Origin,
}

impl Current {
    pub fn from_list(&self) -> bool {
        self.origin == Origin::List
    }

    pub fn queued(&self) -> bool {
        self.origin == Origin::Queued
    }

    pub fn from_history(&self) -> bool {
        self.origin == Origin::History
    }
}

/// What comes after the current track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upcoming {
    /// The same track again (looping it).
    Again,
    /// A track stepped back past via Previous, ready to play forward again.
    Forward(usize),
    /// This track of the queue (the first, unless the ones before it can't play: they're
    /// passed over).
    Queued(usize),
    /// This track of the list.
    List(usize),
}

/// A place in the queue, list, or history (for the Queue page).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Forward(usize),
    Queued(usize),
    List(usize),
    History(usize),
}

#[derive(Default)]
pub struct Queue {
    pub list: Arc<Vec<QueueItem>>,
    /// Where in the list playback is: its current track, or (while a queued or history
    /// track plays) the list's last one played.
    pub list_index: usize,
    /// While shuffled: the list in its own order, and each shuffled item's place in it.
    original: Option<(Vec<usize>, Arc<Vec<QueueItem>>)>,
    pub queued: Arc<Vec<QueueItem>>,
    /// Tracks played before the current one (oldest first, most recent last; capped at `HISTORY`).
    pub history: Arc<Vec<QueueItem>>,
    /// Tracks stepped back past via Previous, in the order they play forward again.
    pub forward: Arc<Vec<QueueItem>>,
    /// Each `forward` track's original `Origin`, parallel to `forward`.
    forward_origins: Vec<Origin>,
    pub current: Option<Current>,
    order: PlayOrder,
    /// Where in the list the round that plays begins (before it: the round before, kept
    /// for Previous). Looping in place starts over from here.
    round_start: usize,
    /// Where the tracks added ahead of time begin (the next round, or a random pick),
    /// until playback reaches them.
    ahead: Option<usize>,
}

impl Queue {
    /// Empties the list and the queue while keeping the user's `PlayOrder` settings.
    pub fn clear(&mut self) {
        let order = self.order;
        *self = Queue { order, ..Queue::default() };
    }

    /// Plays from a list: `start` first, then the rest (shuffled: the others in a random
    /// order). The queue stays. Returns the track to play.
    pub fn play_list(&mut self, items: Vec<QueueItem>, start: usize, shuffled: bool) -> Option<QueueItem> {
        let start = start.min(items.len().checked_sub(1)?);
        self.round_start = 0;
        self.ahead = None;
        if shuffled {
            let order: Vec<usize> = match self.order.shuffle_style {
                ShuffleStyle::Rounds => {
                    let mut order: Vec<usize> = (0..items.len()).filter(|&i| i != start).collect();
                    super::shuffle(&mut order);
                    order.insert(0, start);
                    order
                }
                // The rest is picked as it goes.
                ShuffleStyle::Random => vec![start],
            };
            self.list = Arc::new(order.iter().map(|&i| items[i].clone()).collect());
            self.original = Some((order, Arc::new(items)));
            self.list_index = 0;
        } else {
            self.list = Arc::new(items);
            self.original = None;
            self.list_index = start;
        }
        self.play(Place::List(self.list_index))
    }

    /// Brings back a list kept from an earlier run, at `index`. Shuffled, it's shuffled
    /// again from there: its own order wasn't kept. (A track it holds twice, from the round
    /// after added ahead, is kept once.)
    pub fn restore_list(&mut self, items: Vec<QueueItem>, index: usize, shuffled: bool) -> Option<QueueItem> {
        if !shuffled {
            return self.play_list(items, index, false);
        }
        let current = items.get(index).map(|i| i.track_id);
        let mut seen = std::collections::HashSet::new();
        let items: Vec<QueueItem> = items.into_iter().filter(|i| seen.insert(i.track_id)).collect();
        let index = items.iter().position(|i| Some(i.track_id) == current).unwrap_or(0);
        self.play_list(items, index, false);
        self.set_shuffled(true);
        self.current.as_ref().map(|c| c.item.clone())
    }

    /// The choices about looping and shuffling. Changed while shuffled, the rest of the
    /// list is shuffled again the new way.
    pub fn set_order(&mut self, order: PlayOrder) {
        if order == self.order {
            return;
        }
        let reshuffle = self.original.is_some() && order.shuffle_style != self.order.shuffle_style;
        if reshuffle {
            self.set_shuffled(false);
        }
        self.retract();
        self.order = order;
        if reshuffle {
            self.set_shuffled(true);
        } else {
            self.extend();
        }
    }

    /// What comes after the current track.
    pub fn upcoming(&self, repeat: bool) -> Option<Upcoming> {
        self.upcoming_where(repeat, |_| true)
    }

    /// What comes after the current track that can play (`playable`: offline, what's on
    /// this device), passing over the ones that can't. Looping, it's the same track.
    pub fn upcoming_where(&self, repeat: bool, playable: impl Fn(&QueueItem) -> bool) -> Option<Upcoming> {
        if repeat && self.current.is_some() {
            return Some(Upcoming::Again);
        }
        self.forward
            .iter()
            .position(&playable)
            .map(Upcoming::Forward)
            .or_else(|| self.queued.iter().position(&playable).map(Upcoming::Queued))
            .or_else(|| self.list_after(playable).map(Upcoming::List))
    }

    /// The list's track after the current one (queued tracks aside): past the end, the
    /// start of the round when the list loops.
    pub fn list_next(&self) -> Option<usize> {
        self.list_after(|_| true)
    }

    /// Where playback is in the round that plays, and how many tracks a round has (None:
    /// shuffled fully at random, there are no rounds).
    pub fn round_place(&self) -> Option<(usize, usize)> {
        if self.original.is_some() && self.order.shuffle_style == ShuffleStyle::Random {
            return None;
        }
        let len = self.original.as_ref().map_or(self.list.len(), |(_, o)| o.len());
        // Rounds are each a whole list long, the one before too.
        let at = (self.list_index as isize - self.round_start as isize).rem_euclid(len.max(1) as isize) as usize;
        Some((at, len))
    }

    fn list_after(&self, playable: impl Fn(&QueueItem) -> bool) -> Option<usize> {
        if self.list.is_empty() {
            return None;
        }
        let last = self.list_index.min(self.list.len() - 1);
        (last + 1..self.list.len())
            .find(|&i| playable(&self.list[i]))
            .or_else(|| if self.loops() { (self.round_start.min(last)..=last).find(|&i| playable(&self.list[i])) } else { None })
    }

    /// Whether the list starts over when it ends.
    fn loops(&self) -> bool {
        match self.order.list_end {
            ListEnd::Loop => true,
            ListEnd::Stop => false,
            ListEnd::LoopUnlessSingle => self.original.as_ref().map_or(self.list.len(), |(_, o)| o.len()) > 1,
        }
    }

    /// At the end of a shuffled list, adds what comes next to it: the next round (a new
    /// order, not starting with the track that ends this one), or a random pick.
    fn extend(&mut self) {
        if self.ahead.is_some() || self.list_index + 1 < self.list.len() {
            return;
        }
        let loops = self.loops();
        let PlayOrder { list_end, shuffle_style, same_order_each_round } = self.order;
        let Some((order, original)) = self.original.as_mut() else { return };
        let len = original.len();
        let last = order.get(self.list_index).copied();
        let picks: Vec<usize> = match shuffle_style {
            ShuffleStyle::Random if len > 1 || (len == 1 && list_end == ListEnd::Loop) => {
                let mut pick = super::random_index(len - 1);
                if len > 1 && last.is_some_and(|last| pick >= last) {
                    pick += 1;
                }
                vec![pick]
            }
            ShuffleStyle::Rounds if loops && !same_order_each_round && len > 0 => {
                let mut round: Vec<usize> = (0..len).collect();
                super::shuffle(&mut round);
                if len > 1 && Some(round[0]) == last {
                    round.swap(0, len - 1);
                }
                round
            }
            _ => return,
        };
        self.ahead = Some(self.list.len());
        Arc::make_mut(&mut self.list).extend(picks.iter().map(|&i| original[i].clone()));
        order.extend(picks);
    }

    /// Takes back what `extend` added that hasn't played (to add it again after a change).
    fn retract(&mut self) {
        if let Some(ahead) = self.ahead.take() {
            Arc::make_mut(&mut self.list).truncate(ahead);
            if let Some((order, _)) = self.original.as_mut() {
                order.truncate(ahead);
            }
        }
    }

    /// Playback moved to `list_index`: into what was added ahead, it's part of the list
    /// now (the round before the one that ended is dropped, or what played beyond
    /// `HISTORY`), and what comes after it is added.
    fn reached(&mut self) {
        if let Some(ahead) = self.ahead.filter(|&a| self.list_index >= a) {
            self.ahead = None;
            let drop = match self.order.shuffle_style {
                ShuffleStyle::Random => self.list_index.saturating_sub(HISTORY),
                ShuffleStyle::Rounds => std::mem::replace(&mut self.round_start, ahead),
            };
            if drop > 0 {
                Arc::make_mut(&mut self.list).drain(..drop);
                if let Some((order, _)) = self.original.as_mut() {
                    order.drain(..drop);
                }
                self.list_index -= drop;
                self.round_start = self.round_start.saturating_sub(drop);
            }
        }
        self.extend();
    }

    pub fn item(&self, upcoming: Upcoming) -> Option<&QueueItem> {
        match upcoming {
            Upcoming::Again => self.current.as_ref().map(|c| &c.item),
            Upcoming::Forward(i) => self.forward.get(i),
            Upcoming::Queued(i) => self.queued.get(i),
            Upcoming::List(i) => self.list.get(i),
        }
    }

    /// The upcoming track plays now.
    pub fn advance(&mut self, upcoming: Upcoming) {
        match upcoming {
            Upcoming::Again => {}
            Upcoming::Forward(i) => {
                self.play(Place::Forward(i));
            }
            Upcoming::Queued(i) => {
                self.play(Place::Queued(i));
            }
            Upcoming::List(i) => {
                self.play(Place::List(i));
            }
        }
    }

    /// Records `item` in playback history, keeping at most `HISTORY` tracks.
    fn push_history(&mut self, item: QueueItem) {
        let history = Arc::make_mut(&mut self.history);
        history.push(item);
        if history.len() > HISTORY {
            let drop = history.len() - HISTORY;
            history.drain(..drop);
        }
    }

    fn clear_forward(&mut self) {
        if !self.forward.is_empty() {
            self.forward = Arc::default();
            self.forward_origins.clear();
        }
    }

    /// Replaces the playback history (used when restoring a saved session), capped at `HISTORY`.
    pub fn set_history(&mut self, mut items: Vec<QueueItem>) {
        if items.len() > HISTORY {
            items.drain(..items.len() - HISTORY);
        }
        self.history = Arc::new(items);
    }

    /// Plays a place: a list track (the list goes on from there), a queued or forward one
    /// (it and the ones before it leave that section), or a track from history. Returns
    /// the track.
    pub fn play(&mut self, place: Place) -> Option<QueueItem> {
        let item = match place {
            Place::List(i) => {
                let item = self.list.get(i)?.clone();
                if let Some(prev) = self.current.take() {
                    self.push_history(prev.item);
                }
                self.clear_forward();
                self.list_index = i;
                self.current = Some(Current { item: item.clone(), origin: Origin::List });
                self.reached();
                item
            }
            Place::Queued(i) => {
                if i >= self.queued.len() {
                    return None;
                }
                if let Some(prev) = self.current.take() {
                    self.push_history(prev.item);
                }
                self.clear_forward();
                let queued = Arc::make_mut(&mut self.queued);
                let item = queued.drain(..=i).next_back()?;
                self.current = Some(Current { item: item.clone(), origin: Origin::Queued });
                item
            }
            Place::Forward(i) => {
                if i >= self.forward.len() {
                    return None;
                }
                if let Some(prev) = self.current.take() {
                    self.push_history(prev.item);
                }
                let item = Arc::make_mut(&mut self.forward).drain(..=i).next_back()?;
                let mut origin = self.forward_origins.drain(..=i).next_back().unwrap_or(Origin::History);
                if origin == Origin::List && !self.list.get(self.list_index).is_some_and(|l| l.track_id == item.track_id) {
                    origin = Origin::History;
                }
                self.current = Some(Current { item: item.clone(), origin });
                item
            }
            Place::History(i) => {
                let item = self.history.get(i)?.clone();
                if let Some(prev) = self.current.take() {
                    self.push_history(prev.item);
                }
                self.clear_forward();
                self.current = Some(Current { item: item.clone(), origin: Origin::History });
                item
            }
        };
        Some(item)
    }

    /// Whether there is a previously played track to go back to.
    pub fn has_previous(&self) -> bool {
        !self.history.is_empty()
    }

    /// Steps back to the previously played track. The current track is kept ahead in
    /// `forward` so Next returns to it (unless stepping straight back in the same list).
    pub fn step_back(&mut self) -> Option<QueueItem> {
        let prev = Arc::make_mut(&mut self.history).pop()?;
        let displaced = self.current.take();
        // Stepping straight back within the same list with nothing pending ahead keeps
        // `list_index` aligned so the list continues naturally.
        let in_list_before = displaced.as_ref().is_some_and(|c| c.from_list())
            && self.forward.is_empty()
            && self.queued.is_empty()
            && self.list_index > 0
            && self.list.get(self.list_index - 1).is_some_and(|i| i.track_id == prev.track_id);
        if in_list_before {
            self.list_index -= 1;
            self.current = Some(Current { item: prev.clone(), origin: Origin::List });
            return Some(prev);
        }
        let back_to_list_current = displaced.as_ref().is_some_and(|c| c.queued())
            && self.list.get(self.list_index).is_some_and(|i| i.track_id == prev.track_id);
        if let Some(cur) = displaced {
            Arc::make_mut(&mut self.forward).insert(0, cur.item);
            self.forward_origins.insert(0, cur.origin);
        }
        let origin = if back_to_list_current { Origin::List } else { Origin::History };
        self.current = Some(Current { item: prev.clone(), origin });
        Some(prev)
    }

    /// Queues tracks by hand: at the end of the queue, or (`first`) at its start (in
    /// their order). With nothing playing, the first of them plays: returned.
    pub fn enqueue(&mut self, items: Vec<QueueItem>, first: bool) -> Option<QueueItem> {
        let queued = Arc::make_mut(&mut self.queued);
        if first {
            queued.splice(0..0, items);
        } else {
            queued.extend(items);
        }
        if self.current.is_none() { self.play(Place::Queued(0)) } else { None }
    }

    /// Takes a place out (not the one playing). Returns whether it did.
    pub fn remove(&mut self, place: Place) -> bool {
        match place {
            Place::Forward(i) if i < self.forward.len() => {
                Arc::make_mut(&mut self.forward).remove(i);
                self.forward_origins.remove(i);
                true
            }
            Place::Queued(i) if i < self.queued.len() => {
                Arc::make_mut(&mut self.queued).remove(i);
                true
            }
            Place::History(i) if i < self.history.len() => {
                Arc::make_mut(&mut self.history).remove(i);
                true
            }
            Place::List(i) if i < self.list.len() && !(self.same_track(i, self.list_index) && self.playing_from_list()) => {
                let Some((order, _)) = self.original.as_ref() else {
                    Arc::make_mut(&mut self.list).remove(i);
                    if i < self.list_index || (i == self.list_index && !self.playing_from_list() && self.list_index > 0) {
                        self.list_index -= 1;
                    }
                    return true;
                };
                // Shuffled, the track goes from the list everywhere it is in it (the
                // next round, what played at random), and from the list's own order.
                let gone = order[i];
                self.retract();
                let Some((order, original)) = self.original.as_mut() else { return true };
                let (mut kept, mut list_index, mut round_start) = (0, self.list_index, self.round_start);
                let list = Arc::make_mut(&mut self.list);
                for j in 0..order.len() {
                    if order[j] == gone {
                        list_index -= usize::from(j < self.list_index);
                        round_start -= usize::from(j < self.round_start);
                    } else {
                        order[kept] = order[j];
                        list.swap(kept, j);
                        kept += 1;
                    }
                }
                order.truncate(kept);
                list.truncate(kept);
                Arc::make_mut(original).remove(gone);
                for o in order.iter_mut() {
                    if *o > gone {
                        *o -= 1;
                    }
                }
                self.list_index = list_index.min(kept.saturating_sub(1));
                self.round_start = round_start;
                self.extend();
                true
            }
            _ => false,
        }
    }

    /// Empties the queue (the list stays).
    pub fn clear_queued(&mut self) -> bool {
        let had = !self.queued.is_empty();
        self.queued = Arc::default();
        had
    }

    /// Moves a queued track to another place in the queue. Returns whether it did.
    pub fn move_queued(&mut self, from: usize, to: usize) -> bool {
        let len = self.queued.len();
        if from == to || from >= len || to >= len {
            return false;
        }
        let queued = Arc::make_mut(&mut self.queued);
        let item = queued.remove(from);
        queued.insert(to, item);
        true
    }

    /// Shuffles the rest of the list (what's played and playing stays), or puts it back
    /// in its own order, from where playback is in it.
    pub fn set_shuffled(&mut self, on: bool) {
        self.retract();
        self.round_start = 0;
        if on {
            if self.original.is_some() {
                return;
            }
            let fixed = (self.list_index + 1).min(self.list.len());
            let order: Vec<usize> = match self.order.shuffle_style {
                ShuffleStyle::Rounds => {
                    let mut order: Vec<usize> = (0..self.list.len()).collect();
                    super::shuffle(&mut order[fixed..]);
                    order
                }
                // What played stays; the rest is picked as it goes.
                ShuffleStyle::Random => (0..fixed).collect(),
            };
            let list = self.list.clone();
            self.list = Arc::new(order.iter().map(|&i| list[i].clone()).collect());
            self.original = Some((order, list));
            self.extend();
        } else if let Some((order, original)) = self.original.take() {
            self.list_index = order.get(self.list_index).copied().unwrap_or(0);
            self.list = original;
        }
    }

    /// Whether two places of the list hold the same track of the list's own (shuffled, a
    /// track can be in it twice).
    fn same_track(&self, a: usize, b: usize) -> bool {
        match &self.original {
            Some((order, _)) => order.get(a).is_some() && order.get(a) == order.get(b),
            None => a == b,
        }
    }

    fn playing_from_list(&self) -> bool {
        self.current.as_ref().is_some_and(|c| c.from_list())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use uuid::Uuid;

    pub(crate) fn item(n: u128) -> QueueItem {
        QueueItem {
            track_id: Uuid::from_u128(n),
            file_id: Uuid::from_u128(n),
            source: Default::default(),
            title: n.to_string(),
            artist: String::new(),
            album: None,
            duration_ms: None,
            cover: None,
            codec: None,
            sha256: None,
        }
    }

    fn items(ns: &[u128]) -> Vec<QueueItem> {
        ns.iter().map(|&n| item(n)).collect()
    }

    fn titles(items: &[QueueItem]) -> Vec<String> {
        items.iter().map(|i| i.title.clone()).collect()
    }

    /// A queue that stops at the end of the list.
    fn stops() -> Queue {
        with(ListEnd::Stop, ShuffleStyle::Rounds, false)
    }

    fn with(list_end: ListEnd, shuffle_style: ShuffleStyle, same_order_each_round: bool) -> Queue {
        let mut q = Queue::default();
        q.set_order(PlayOrder { list_end, shuffle_style, same_order_each_round });
        q
    }

    /// Plays `n` more tracks (fewer if it ends); the titles of all played, the current first.
    fn play_n(q: &mut Queue, n: usize) -> Vec<String> {
        let mut played = vec![q.current.as_ref().unwrap().item.title.clone()];
        for _ in 0..n {
            let Some(next) = q.upcoming(false) else { break };
            q.advance(next);
            played.push(q.current.as_ref().unwrap().item.title.clone());
        }
        played
    }

    fn sorted(mut titles: Vec<String>) -> Vec<String> {
        titles.sort_by_key(|t| t.parse::<u32>().unwrap());
        titles
    }

    /// Plays on to the end; the titles in the order they played.
    fn play_out(q: &mut Queue) -> Vec<String> {
        let mut played = vec![q.current.as_ref().unwrap().item.title.clone()];
        while let Some(next) = q.upcoming(false) {
            q.advance(next);
            played.push(q.current.as_ref().unwrap().item.title.clone());
        }
        played
    }

    #[test]
    fn queued_tracks_play_before_the_list_goes_on() {
        let mut q = stops();
        q.play_list(items(&[1, 2, 3]), 0, false);
        q.enqueue(items(&[10]), false); // q
        q.enqueue(items(&[11]), false); // q: after 10
        q.enqueue(items(&[20, 21]), true); // Shift+Q: before 10, in their order
        assert_eq!(play_out(&mut q), ["1", "20", "21", "10", "11", "2", "3"]);
    }

    #[test]
    fn playing_another_list_keeps_the_queue() {
        let mut q = stops();
        q.play_list(items(&[1, 2]), 0, false);
        q.enqueue(items(&[10]), false);
        q.play_list(items(&[5, 6, 7]), 1, false);
        assert_eq!(play_out(&mut q), ["6", "10", "7"]);
    }

    #[test]
    fn previous_from_a_queued_track_goes_back_to_the_lists_and_next_returns() {
        let mut q = stops();
        q.play_list(items(&[1, 2, 3]), 1, false);
        q.enqueue(items(&[10]), false);
        q.advance(q.upcoming(false).unwrap()); // 10 plays
        assert_eq!(q.step_back().map(|i| i.title), Some("2".into()), "2, the list's last one");
        assert!(!q.has_previous(), "1 was never played");
        // Next goes forward to 10, then continues with 3.
        assert_eq!(play_out(&mut q), ["2", "10", "3"]);
    }

    #[test]
    fn history_persists_across_new_lists_and_next_resumes_the_new_list() {
        let mut q = stops();
        q.play_list(items(&[1, 2]), 0, false);
        q.advance(q.upcoming(false).unwrap()); // 2 plays; history = [1]
        // Starting a new list mid-album keeps 2 in history (not 10).
        q.play_list(items(&[10, 11, 12]), 1, false); // 11 plays; history = [1, 2]
        assert_eq!(titles(&q.history), ["1", "2"]);
        // Previous goes back to 2, then 1.
        assert_eq!(q.step_back().map(|i| i.title), Some("2".into()));
        assert_eq!(q.step_back().map(|i| i.title), Some("1".into()));
        assert!(!q.has_previous());
        // Next walks forward through 2, then resumes the new list at 11, 12.
        assert_eq!(play_out(&mut q), ["1", "2", "11", "12"]);
    }

    #[test]
    fn history_is_capped_at_limit() {
        let mut q = stops();
        let all: Vec<u128> = (1..=150).collect();
        q.play_list(items(&all), 0, false);
        play_n(&mut q, 140);
        assert_eq!(q.history.len(), HISTORY);
        assert_eq!(q.history.last().unwrap().title, "140");
    }

    #[test]
    fn with_nothing_playing_queueing_plays() {
        let mut q = stops();
        assert_eq!(q.enqueue(items(&[10, 11]), false).map(|i| i.title), Some("10".into()));
        assert_eq!(titles(&q.queued), ["11"]);
    }

    #[test]
    fn the_queue_page_plays_removes_and_moves() {
        let mut q = stops();
        q.play_list(items(&[1, 2, 3, 4]), 0, false);
        q.enqueue(items(&[10, 11, 12]), false);
        assert!(q.move_queued(2, 0)); // 12, 10, 11
        assert!(q.remove(Place::Queued(1))); // 12, 11
        assert!(q.remove(Place::List(2))); // the list: 1, 2, 4
        assert!(!q.remove(Place::List(0)), "not the one playing");
        // Playing a queued track skips the ones before it.
        q.play(Place::Queued(1));
        assert!(q.queued.is_empty());
        assert_eq!(play_out(&mut q), ["11", "2", "4"]);
    }

    #[test]
    fn shuffle_mixes_the_rest_of_the_list_only_and_unshuffles_from_where_it_is() {
        let mut q = stops();
        q.play_list(items(&(1..=50).collect::<Vec<_>>()), 9, false); // "10" plays
        q.enqueue(items(&[100]), false);
        q.set_shuffled(true);
        assert_eq!(q.list[9].title, "10", "what played stays");
        assert_eq!(titles(&q.queued), ["100"], "the queue isn't shuffled");
        let mut rest = titles(&q.list[10..]);
        rest.sort_by_key(|t| t.parse::<u32>().unwrap());
        assert_eq!(rest, (11..=50).map(|n| n.to_string()).collect::<Vec<_>>());
        // Two more list tracks play, then shuffle goes off: the own order, from there.
        q.play(Place::List(11));
        let playing = q.current.as_ref().unwrap().item.title.clone();
        q.set_shuffled(false);
        assert_eq!(q.list[q.list_index].title, playing);
    }

    #[test]
    fn what_cant_play_is_passed_over() {
        let mut q = stops();
        q.play_list(items(&[1, 2, 3, 4]), 0, false);
        q.enqueue(items(&[10, 11]), false);
        let playable = |i: &QueueItem| !["2", "10"].contains(&i.title.as_str());
        let mut played = vec!["1".to_string()];
        while let Some(next) = q.upcoming_where(false, playable) {
            q.advance(next);
            played.push(q.current.as_ref().unwrap().item.title.clone());
        }
        assert_eq!(played, ["1", "11", "3", "4"]);
        assert!(q.queued.is_empty(), "passed over is played past");
        // Looping stays on the track.
        assert_eq!(q.upcoming_where(true, |_| false), Some(Upcoming::Again));
    }

    #[test]
    fn a_list_loops_and_a_single_track_stops() {
        let mut q = with(ListEnd::LoopUnlessSingle, ShuffleStyle::Rounds, false);
        q.play_list(items(&[1, 2, 3]), 1, false);
        assert_eq!(play_n(&mut q, 5), ["2", "3", "1", "2", "3", "1"]);
        assert_eq!(q.list.len(), 3, "looping in order adds nothing");
        q.play_list(items(&[7]), 0, false);
        assert_eq!(q.upcoming(false), None);
        assert_eq!(q.list_next(), None);
        // Always looping, a single track plays again; stopping, a list ends.
        q.set_order(PlayOrder { list_end: ListEnd::Loop, ..Default::default() });
        assert_eq!(q.upcoming(false), Some(Upcoming::List(0)));
        q.set_order(PlayOrder { list_end: ListEnd::Stop, ..Default::default() });
        q.play_list(items(&[1, 2]), 0, false);
        assert_eq!(play_n(&mut q, 5), ["1", "2"]);
    }

    #[test]
    fn queued_tracks_play_before_the_list_starts_over() {
        let mut q = with(ListEnd::LoopUnlessSingle, ShuffleStyle::Rounds, false);
        q.play_list(items(&[1, 2]), 1, false);
        q.enqueue(items(&[10]), false);
        assert_eq!(play_n(&mut q, 3), ["2", "10", "1", "2"]);
    }

    #[test]
    fn each_shuffled_round_plays_every_track_once_in_a_new_order() {
        let tracks: Vec<u128> = (1..=20).collect();
        let all: Vec<String> = tracks.iter().map(|n| n.to_string()).collect();
        let mut q = with(ListEnd::LoopUnlessSingle, ShuffleStyle::Rounds, false);
        q.play_list(items(&tracks), 4, true);
        let played = play_n(&mut q, 59);
        assert_eq!(played[0], "5");
        let rounds: Vec<&[String]> = played.chunks(20).collect();
        for round in &rounds {
            assert_eq!(sorted(round.to_vec()), all);
        }
        assert_ne!(rounds[0], rounds[1], "(1 in 20! that they're the same by chance)");
        for pair in played.windows(2) {
            assert_ne!(pair[0], pair[1], "a round never starts with the track that ended the one before");
        }
        assert!(q.list.len() <= 60, "only the round before is kept (and the next, added ahead)");
        // Previous from a round's first track goes back into the round before.
        let before = played[played.len() - 2].clone();
        assert_eq!(q.step_back().map(|i| i.title), Some(before));
    }

    #[test]
    fn the_same_shuffled_order_every_round() {
        let mut q = with(ListEnd::LoopUnlessSingle, ShuffleStyle::Rounds, true);
        q.play_list(items(&(1..=10).collect::<Vec<_>>()), 0, true);
        let played = play_n(&mut q, 29);
        assert_eq!(played[..10], played[10..20]);
        assert_eq!(played[10..20], played[20..30]);
        assert_eq!(q.list.len(), 10);
    }

    #[test]
    fn shuffled_at_random_never_ends_and_never_plays_a_track_twice_in_a_row() {
        let mut q = with(ListEnd::Stop, ShuffleStyle::Random, false);
        q.play_list(items(&[1, 2, 3]), 0, true);
        let played = play_n(&mut q, 300);
        assert_eq!(played.len(), 301, "it doesn't stop");
        assert_eq!(sorted({ let mut p = played.clone(); p.dedup(); p.sort(); p.dedup(); p }), ["1", "2", "3"]);
        assert!(played.windows(2).all(|p| p[0] != p[1]));
        assert!(q.list.len() <= HISTORY + 2, "what played is kept up to HISTORY");
        // A single track stops, unless looping always.
        q.play_list(items(&[7]), 0, true);
        assert_eq!(q.upcoming(false), None);
    }

    #[test]
    fn changing_the_order_takes_back_what_was_added_ahead() {
        let mut q = with(ListEnd::LoopUnlessSingle, ShuffleStyle::Rounds, false);
        q.play_list(items(&[1, 2, 3]), 0, true);
        play_n(&mut q, 2);
        assert_eq!(q.list.len(), 6, "the next round, added as the last one plays");
        q.set_order(PlayOrder { list_end: ListEnd::Stop, ..Default::default() });
        assert_eq!(q.list.len(), 3);
        assert_eq!(q.upcoming(false), None);
        // Unshuffling from the second round: the own order, from the track playing.
        q.set_order(PlayOrder::default());
        q.advance(q.upcoming(false).unwrap());
        let playing = q.current.as_ref().unwrap().item.title.clone();
        q.set_shuffled(false);
        assert_eq!(titles(&q.list), ["1", "2", "3"]);
        assert_eq!(q.list[q.list_index].title, playing);
    }

    #[test]
    fn removing_a_shuffled_track_takes_it_out_of_the_next_round_too() {
        let mut q = with(ListEnd::LoopUnlessSingle, ShuffleStyle::Rounds, false);
        q.play_list(items(&[1, 2, 3, 4]), 0, true);
        play_n(&mut q, 3); // the last of the round plays; the next is added
        let gone = (0..q.list_index).find(|&i| q.list[i].title != q.list[q.list_index].title).unwrap();
        let title = q.list[gone].title.clone();
        assert!(q.remove(Place::List(gone)));
        assert!(titles(&q.list).iter().all(|t| *t != title));
        let played = play_n(&mut q, 6);
        assert!(played.iter().all(|t| *t != title));
        assert!(!q.remove(Place::List(q.list_index)), "not the one playing");
    }

    #[test]
    fn a_kept_shuffled_list_comes_back_shuffled_with_each_track_once() {
        let mut q = with(ListEnd::LoopUnlessSingle, ShuffleStyle::Rounds, false);
        // A list kept while the next round was added: 3 played, the round after.
        let kept = items(&[3, 1, 2, 1, 3, 2]);
        assert_eq!(q.restore_list(kept, 2, true).map(|i| i.title), Some("2".into()));
        assert_eq!(sorted(titles(&q.list[..3])), ["1", "2", "3"]);
        assert_eq!(q.list[q.list_index].title, "2");
        assert_eq!(q.list.len(), 6, "it was the round's last: the next is added");
    }
}
