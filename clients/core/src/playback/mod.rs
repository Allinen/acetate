//! What plays, as the clients see it: the queue (`queue`), play counting (`scrobble`) and
//! the view of the player a UI draws from. The audio itself is each platform's.

pub mod loudness;
pub mod on_disk;
pub mod player;
pub mod queue;
pub mod scrobble;

use std::sync::Arc;
use std::time::{Duration, Instant};

use uuid::Uuid;

/// Where a queued item's audio comes from.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum AudioSource {
    /// A file in the library (`file_id`).
    #[default]
    File,
    /// A file that didn't import, kept for review (`file_id` is its entry's id): heard
    /// like any track, but it isn't one (no plays counted).
    NotImported,
    /// An extra's file (vocals, a stem…; `file_id` is the extra file's id): not a track
    /// either (no plays counted).
    Extra,
}

/// One queued track, with what the UI shows about it.
#[derive(Debug, Clone, PartialEq)]
pub struct QueueItem {
    pub track_id: Uuid,
    pub file_id: Uuid,
    pub source: AudioSource,
    pub title: String,
    pub artist: String,
    /// Its main album's title, for the system's media controls.
    pub album: Option<String>,
    pub duration_ms: Option<i64>,
    pub cover: Option<crate::catalog::model::Cover>,
    /// The file's codec ("flac", "mp3"…), if known.
    pub codec: Option<String>,
    /// The file's SHA-256 (hex) as the server keeps it, if the catalog says: what it's kept
    /// under when downloaded.
    pub sha256: Option<String>,
}

impl QueueItem {
    /// Where its audio is fetched from.
    pub fn stream_path(&self) -> String {
        match self.source {
            AudioSource::File => format!("/api/files/{}/stream", self.file_id),
            AudioSource::NotImported => format!("/api/ingest-problems/{}/audio", self.file_id),
            AudioSource::Extra => format!("/api/extra-files/{}/stream", self.file_id),
        }
    }
}

/// A track (a position in the catalog) as the queue keeps it.
pub fn queue_item(catalog: &crate::catalog::Catalog, i: u32) -> QueueItem {
    let t = catalog.track_at(i);
    QueueItem {
        track_id: t.id(),
        file_id: t.file_id(),
        source: Default::default(),
        title: t.title().to_string(),
        artist: t.artist_display().to_string(),
        album: catalog.main_album(t).map(|a| a.title().to_string()),
        duration_ms: t.duration_ms(),
        cover: t.cover(),
        codec: t.codec().map(str::to_string),
        sha256: t.sha256(),
    }
}

/// What happens when the last track of the list ends (with repeat-one off).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListEnd {
    /// The list starts over; a list of a single track stops after it.
    #[default]
    LoopUnlessSingle,
    /// The list starts over, even a single track.
    Loop,
    /// Playback stops.
    Stop,
}

/// How shuffle picks what comes next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShuffleStyle {
    /// A random order with every track once; looping, another round.
    #[default]
    Rounds,
    /// Each next track picked at random from the whole list: one can come twice before
    /// another comes at all. It never ends.
    Random,
}

/// The order things play in: the choices about looping and shuffling (kept by each
/// device, see the settings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PlayOrder {
    pub list_end: ListEnd,
    pub shuffle_style: ShuffleStyle,
    /// A shuffled list that loops plays the same order every round (else a new one each
    /// round, never starting with the track that just ended).
    pub same_order_each_round: bool,
}

/// What the UI needs about playback.
#[derive(Clone)]
pub struct PlayerView {
    /// What plays (or last played, with `playing` false).
    pub current: Option<QueueItem>,
    /// It came from the queue (else from the list or history).
    pub current_queued: bool,
    /// It came from playback history (stepped back or picked from Previously played).
    pub current_history: bool,
    /// The list played from, and where in it playback is.
    pub list: Arc<Vec<QueueItem>>,
    pub list_index: usize,
    /// The list's track that plays after the current one (past the end: its start, when
    /// it loops), queued tracks aside.
    pub list_next: Option<usize>,
    /// Where playback is in the list's round, and how many tracks a round has (the list
    /// can hold the round before and after too). None: shuffled fully at random.
    pub round: Option<(usize, usize)>,
    /// Tracks stepped back past via Previous, ready to play forward again.
    pub forward: Arc<Vec<QueueItem>>,
    /// Tracks queued by hand, next up.
    pub queued: Arc<Vec<QueueItem>>,
    /// Tracks played before the current one (oldest first, most recent last).
    pub history: Arc<Vec<QueueItem>>,
    pub position: Duration,
    /// When `position` was read: the UI moves the progress bar on from there.
    pub at: Instant,
    /// Rate at which `position_now` advances between reports (normally the playback speed;
    /// slowed down temporarily while waiting for audio to catch up so display never steps back).
    pub rate: f32,
    pub paused: bool,
    pub playing: bool,
    /// The current track plays again when it ends.
    pub repeat: bool,
    pub shuffle: bool,
    /// The volume slider (0 to 1) and mute.
    pub volume: f32,
    pub muted: bool,
}

impl Default for PlayerView {
    fn default() -> Self {
        PlayerView {
            current: None,
            current_queued: false,
            current_history: false,
            list: Arc::default(),
            list_index: 0,
            list_next: None,
            round: None,
            forward: Arc::default(),
            queued: Arc::default(),
            history: Arc::default(),
            position: Duration::ZERO,
            at: Instant::now(),
            rate: 1.0,
            paused: false,
            playing: false,
            repeat: false,
            shuffle: false,
            volume: 1.0,
            muted: false,
        }
    }
}

impl PlayerView {
    pub fn current(&self) -> Option<&QueueItem> {
        if self.playing { self.current.as_ref() } else { None }
    }

    /// What plays after the current track.
    pub fn next(&self) -> Option<&QueueItem> {
        if self.repeat {
            return self.current();
        }
        self.forward.first().or_else(|| self.queued.first()).or_else(|| self.list.get(self.list_next?))
    }

    /// The position now, moved on smoothly since the last report while playing.
    pub fn position_now(&self) -> Duration {
        if self.playing && !self.paused && self.rate.is_finite() && self.rate > 0.0 {
            self.position + self.at.elapsed().mul_f32(self.rate)
        } else {
            self.position
        }
    }
}

/// A random number, from a small xorshift generator seeded from the clock: good enough
/// for a playlist, no crate needed.
fn random_numbers() -> impl FnMut() -> u64 {
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15)
        | 1;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    }
}

/// A random place in a list of `len` (0 if it's empty).
pub fn random_index(len: usize) -> usize {
    if len == 0 { 0 } else { (random_numbers()() % len as u64) as usize }
}

/// Puts `items` in a random order (Fisher–Yates).
pub fn shuffle<T>(items: &mut [T]) {
    let mut random = random_numbers();
    for i in (1..items.len()).rev() {
        let j = (random() % (i as u64 + 1)) as usize;
        items.swap(i, j);
    }
}


#[cfg(test)]
mod tests {
    use super::random_index;

    #[test]
    fn a_random_index_stays_inside_the_list() {
        assert_eq!(random_index(0), 0);
        assert_eq!(random_index(1), 0);
        assert!((0..50).all(|_| random_index(7) < 7));
    }
}
