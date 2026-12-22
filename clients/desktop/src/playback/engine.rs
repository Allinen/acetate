//! Playback: native decoding (symphonia, through rodio) and gapless track changes.
//!
//! The audio device has to stay on one thread, so a dedicated thread owns it and the
//! rodio `Player`, and takes `Command`s over a channel. Everything else (the queue, which
//! track is next, downloading) is the controller's.
//!
//! Gapless: the player plays one `Chain`, a source that plays the current track and,
//! the moment it ends, goes on with whatever is in its "next" slot. The slot can be
//! filled, replaced or emptied at any time until then (rodio's own queue can't take back
//! a sound once it's queued), so turning repeat or shuffle on or off changes what comes
//! next even in a track's last second.
//!
//! Every track goes through the equalizer (`eq`) and then a `Tap`, which copies what's played (mixed down to mono)
//! into a shared `Scope` for the visualizer.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use uuid::Uuid;

use rodio::source::SeekError;
use rodio::{ChannelCount, Decoder, DeviceSinkBuilder, Player, Sample, SampleRate, Source};

use super::eq::{Equalized, Equalizer, Gains};
use super::loudness::{LoudnessConfig, Normalized, TrackLoudnessSlot};
use super::opus::OpusSource;
use super::speed::{Speed, SpeedConfig};
use super::stream::RemoteFile;

/// What the audio thread can be told to do.
pub enum Command {
    /// Stop whatever plays and play this file (it may still be downloading), from `at`;
    /// `paused`: ready, but paused (a queue restored after a restart).
    /// `fade`: the old one fades out and the new one in, very briefly (comparing two
    /// files: no click, and the new one is opened and positioned before the old one is
    /// touched, so the switch is seamless). `follow`: start where the old one is at the
    /// moment of the switch, not at `at`.
    /// Two files (with their ids) decoded side by side, in step, one heard: switching
    /// between them (`side_b`) is instant, and the same moment of both. `at`, `follow`:
    /// as in `Replace`, for when they start playing (not when only the side changes).
    Compare { a: (Uuid, RemoteFile), b: (Uuid, RemoteFile), side_b: bool, at: Duration, follow: bool },
    /// Opens two files for a `Compare` at `at`, ahead of it, so it starts at once.
    Warm { a: (Uuid, RemoteFile), b: (Uuid, RemoteFile), at: Duration },
    Replace { file: RemoteFile, loudness: Arc<TrackLoudnessSlot>, paused: bool, at: Duration, fade: bool, follow: bool },
    /// What to play when the current track ends (None: nothing, stop there). Replaces
    /// whatever was there before.
    SetNext(Option<(RemoteFile, Arc<TrackLoudnessSlot>)>),
    Pause,
    Resume,
    /// Jump to this point of the current track.
    Seek(Duration),
    /// Loudness, as an amplitude factor (0: silent, 1: as the file is).
    Volume(f32),
    /// Stop, and forget what was playing and what was next (logging out).
    Stop,
    /// Play through this output device (by its name; None: the system's default). What
    /// played stops: the controller starts it again there.
    Output(Option<String>),
    /// The equalizer: on or off, and each band's gain (dB). Applies at once, to what plays too.
    Equalizer(bool, Gains),
    /// Loudness normalization: on or off, and target loudness in LUFS. Applies at once.
    Loudness(bool, f32),
    /// Start (`Some`) or stop (`None`) the lyrics-timing calibration beat on the mixer.
    Calibrate(Option<Arc<super::calibrate::Shared>>),
}

/// What the audio thread reports, read by the controller.
#[derive(Debug, Clone, Copy, Default)]
pub struct Status {
    /// A track is playing (or paused), not finished.
    pub playing: bool,
    /// How far into the current track.
    pub position: Duration,
    pub paused: bool,
    /// Counts the times playback went on to the track in the "next" slot.
    pub switches: u64,
    /// Counts explicit stream replacements (starting or restarting a track).
    pub replaces: u64,
}

/// The most recent samples played (mono), for the visualizer.
#[derive(Default)]
pub struct Scope {
    pub samples: VecDeque<f32>,
    pub sample_rate: u32,
}

/// How many samples the scope keeps (enough for one FFT window).
pub const SCOPE_LEN: usize = 4096;

type Track = Box<dyn Source + Send>;

/// A fading switch (see `Command::Replace`): out, then in.
const FADE_OUT: Duration = Duration::from_millis(6);
const FADE_IN: Duration = Duration::from_millis(12);
const FADE_STEPS: u32 = 3;

/// Shared between the audio thread's commands and the `Chain` the player plays.
#[derive(Default)]
struct Control {
    next: Mutex<Option<Track>>,
    ended: AtomicBool,
    switches: AtomicU64,
    /// Samples (all channels) played of the current track, and its rate × channels,
    /// for the position.
    played: AtomicU64,
    per_second: AtomicU64,
}

impl Control {
    fn position(&self) -> Duration {
        let per_second = self.per_second.load(Relaxed).max(1);
        Duration::from_secs_f64(self.played.load(Relaxed) as f64 / per_second as f64)
    }
}

/// Starts the audio thread. Errors (no audio device, a file that doesn't decode) are
/// reported through `errors`.
pub fn start(
    errors: impl Fn(String) + Send + 'static,
) -> (mpsc::Sender<Command>, Arc<Mutex<Status>>, Arc<Mutex<Scope>>, Arc<SpeedConfig>) {
    let (sender, receiver) = mpsc::channel::<Command>();
    let status = Arc::new(Mutex::new(Status::default()));
    let scope = Arc::new(Mutex::new(Scope::default()));
    let speed_config = Arc::new(SpeedConfig::default());
    let (shared, tap_scope, engine_speed) = (status.clone(), scope.clone(), speed_config.clone());
    std::thread::spawn(move || {
        let Some(mut device) = open_output(None, &errors) else { return };
        let mut player = Player::connect_new(device.mixer());
        let mut volume = 1.0;
        let mut control: Option<Arc<Control>> = None;
        let mut switches_before = 0; // switches of chains that ended
        let mut replaces = 0u64;
        // A fade in going on: since when (the volume goes from 0 to `volume`).
        let mut fading_in: Option<std::time::Instant> = None;
        // Two files playing side by side, one heard (see `Command::Compare`).
        let mut pair: Option<Pair_> = None;
        // Two files opened and in place, waiting for `Compare`.
        let mut warm: Option<Warm> = None;
        let mut calibration: Option<(Player, Arc<super::calibrate::Shared>)> = None;
        let equalizer = Arc::new(Equalizer::default());
        let loudness_config = Arc::new(LoudnessConfig::default());
        let speed_config = engine_speed;
        let open_track = |file: RemoteFile, slot: Arc<TrackLoudnessSlot>| -> Result<Track, String> {
            Ok(Box::new(Equalized::new(Normalized::new(decode(file)?, loudness_config.clone(), slot), equalizer.clone())))
        };
        loop {
            // Short waits while fading in (the volume moves in small steps), else 30 ms.
            let wait = if fading_in.is_some() { Duration::from_millis(5) } else { Duration::from_millis(30) };
            match receiver.recv_timeout(wait) {
                Ok(command) => match command {
                    Command::Replace { file, loudness, paused, at, fade, follow } => {
                        pair = None;
                        // Open the new one first, while the old one plays on.
                        let opened = open_track(file, loudness);
                        if replace(&mut player, &mut control, &mut switches_before, &mut fading_in, volume, opened, paused, at, false, fade, follow, &speed_config, &tap_scope, &errors).is_some() {
                            replaces += 1;
                        }
                    }
                    Command::Compare { a, b, side_b, at, follow } => {
                        // The same two files already play side by side: just hear the other.
                        let live = pair.as_ref().filter(|p| {
                            p.a == a.0 && p.b == b.0 && control.as_ref().is_some_and(|c| Arc::ptr_eq(c, &p.control) && c.switches.load(Relaxed) == 0 && !c.ended.load(Relaxed))
                        });
                        if let Some(p) = live {
                            p.select.store(side_b, Relaxed);
                            player.play();
                        } else {
                            pair = None;
                            // Warmed up (see `Command::Warm`) for exactly this: already open and
                            // in place.
                            let warmed = warm.take().filter(|w| w.a == a.0 && w.b == b.0 && w.at == at && !follow);
                            let was_warm = warmed.is_some();
                            let (select, opened) = match warmed {
                                Some(w) => {
                                    w.select.store(side_b, Relaxed);
                                    (w.select, Ok(w.track))
                                }
                                None => {
                                    let select = Arc::new(AtomicBool::new(side_b));
                                    let opened = match (decode(a.1), decode(b.1)) {
                                        (Ok(x), Ok(y)) => {
                                            let (x, y) = unify(x, y);
                                            Ok(Box::new(Equalized::new(Pair::new(x, y, select.clone()), equalizer.clone())) as Track)
                                        }
                                        (Err(err), _) | (_, Err(err)) => Err(err),
                                    };
                                    (select, opened)
                                }
                            };
                            // (A warm pair is placed already: it only needs to say where.)
                            let fresh = replace(&mut player, &mut control, &mut switches_before, &mut fading_in, volume, opened, false, at, was_warm, true, follow, &speed_config, &tap_scope, &errors);
                            if let Some(control) = fresh {
                                replaces += 1;
                                pair = Some(Pair_ { a: a.0, b: b.0, select, control });
                            }
                        }
                    }
                    Command::Warm { a, b, at } => {
                        warm = None;
                        if let (Ok(x), Ok(y)) = (decode(a.1), decode(b.1)) {
                            let (x, y) = unify(x, y);
                            let select = Arc::new(AtomicBool::new(false));
                            let mut track: Track = Box::new(Equalized::new(Pair::new(x, y, select.clone()), equalizer.clone()));
                            // (Seeking is what takes the time: the download is asked to go there.)
                            if at > Duration::ZERO {
                                let _ = track.try_seek(at);
                            }
                            warm = Some(Warm { a: a.0, b: b.0, at, select, track });
                        }
                    }
                    Command::SetNext(next) => {
                        let track = match next.map(|(file, slot)| open_track(file, slot)) {
                            Some(Ok(track)) => Some(track),
                            Some(Err(err)) => {
                                errors(err);
                                None
                            }
                            None => None,
                        };
                        match (&control, track) {
                            // The current track already ended (the next wasn't ready in
                            // time): play it now, as a switch.
                            (Some(c), Some(track)) if c.ended.load(Relaxed) => {
                                switches_before += c.switches.load(Relaxed) + 1;
                                let new = Arc::new(Control::default());
                                player.append(Tap::new(Chain::new(track, new.clone(), speed_config.clone()), tap_scope.clone()));
                                control = Some(new);
                            }
                            (Some(c), track) => *c.next.lock().unwrap() = track,
                            (None, _) => {}
                        }
                    }
                    Command::Stop => {
                        pair = None;
                        warm = None;
                        calibration = None;
                        player.clear();
                        if let Some(old) = control.take() {
                            switches_before += old.switches.load(Relaxed);
                        }
                    }
                    Command::Pause => player.pause(),
                    Command::Resume => player.play(),
                    Command::Seek(position) => {
                        if let Err(err) = player.try_seek(position) {
                            errors(format!("Couldn't jump there in the track: {err}"));
                        }
                    }
                    Command::Volume(amplitude) => {
                        volume = amplitude;
                        player.set_volume(volume);
                        if let Some((cal, _)) = &calibration {
                            cal.set_volume(volume);
                        }
                    }
                    Command::Equalizer(enabled, gains) => equalizer.set(enabled, gains),
                    Command::Loudness(enabled, target_lufs) => loudness_config.set(enabled, target_lufs),
                    Command::Calibrate(shared) => {
                        calibration = shared.map(|shared| {
                            let cal = Player::connect_new(device.mixer());
                            cal.set_volume(volume);
                            cal.append(super::calibrate::Metronome::new(shared.clone()));
                            (cal, shared)
                        });
                    }
                    Command::Output(name) => {
                        if let Some(opened) = open_output(name.as_deref(), &errors) {
                            pair = None;
                            player.stop();
                            if let Some(old) = control.take() {
                                switches_before += old.switches.load(Relaxed);
                            }
                            device = opened;
                            player = Player::connect_new(device.mixer());
                            player.set_volume(volume);
                            if let Some((_, shared)) = calibration.take() {
                                let cal = Player::connect_new(device.mixer());
                                cal.set_volume(volume);
                                cal.append(super::calibrate::Metronome::new(shared.clone()));
                                calibration = Some((cal, shared));
                            }
                        }
                    }
                },
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            if let Some(since) = fading_in {
                let done = (since.elapsed().as_secs_f32() / FADE_IN.as_secs_f32()).min(1.0);
                player.set_volume(volume * done);
                if done >= 1.0 {
                    fading_in = None;
                }
            }
            let (playing, position, switches) = match &control {
                Some(c) => (!c.ended.load(Relaxed), c.position(), switches_before + c.switches.load(Relaxed)),
                None => (false, Duration::ZERO, switches_before),
            };
            *shared.lock().unwrap() = Status { playing, position, paused: player.is_paused(), switches, replaces };
        }
    });
    (sender, status, scope, speed_config)
}

/// What `Command::Compare` set going: which files, which one is heard, and the chain.
struct Pair_ {
    a: Uuid,
    b: Uuid,
    select: Arc<AtomicBool>,
    control: Arc<Control>,
}

/// Two files opened and positioned, waiting (see `Command::Warm`).
struct Warm {
    a: Uuid,
    b: Uuid,
    at: Duration,
    select: Arc<AtomicBool>,
    track: Track,
}

/// Puts `opened` in place of what plays (see `Command::Replace`); the new chain's control.
#[allow(clippy::too_many_arguments)]
fn replace(
    player: &mut Player,
    control: &mut Option<Arc<Control>>,
    switches_before: &mut u64,
    fading_in: &mut Option<std::time::Instant>,
    volume: f32,
    opened: Result<Track, String>,
    paused: bool,
    at: Duration,
    placed: bool,
    fade: bool,
    follow: bool,
    speed_config: &Arc<SpeedConfig>,
    tap_scope: &Arc<Mutex<Scope>>,
    errors: &impl Fn(String),
) -> Option<Arc<Control>> {
    let track = match opened {
        Ok(track) => track,
        Err(err) => {
            errors(err);
            return None;
        }
    };
    let new = Arc::new(Control::default());
    let mut chain = Chain::new(track, new.clone(), speed_config.clone());
    let started = std::time::Instant::now();
    let from = match (&*control, follow) {
        (Some(old), true) if !player.empty() => old.position(),
        _ => at,
    };
    if placed {
        chain.placed_at(at);
    } else if from > Duration::ZERO {
        let _ = chain.try_seek(from);
        if let (true, false, Some(old)) = (follow, player.is_paused(), &*control) {
            // Seeking took time, in which the old one played on: seek again (quick now),
            // to where it is.
            let rate = speed_config.read().0;
            let _ = chain.try_seek(old.position() + started.elapsed().mul_f32(rate) / 4);
        }
    }
    if fade && !player.is_paused() && !player.empty() {
        for step in (0..FADE_STEPS).rev() {
            player.set_volume(volume * step as f32 / FADE_STEPS as f32);
            std::thread::sleep(FADE_OUT / FADE_STEPS);
        }
    }
    player.clear();
    player.set_volume(volume);
    *fading_in = None;
    if let Some(old) = control.take() {
        *switches_before += old.switches.load(Relaxed);
    }
    if paused {
        player.pause();
    }
    if fade && !paused {
        player.set_volume(0.0);
        *fading_in = Some(std::time::Instant::now());
    }
    player.append(Tap::new(chain, tap_scope.clone()));
    if !paused {
        player.play();
    }
    *control = Some(new.clone());
    Some(new)
}

/// Both in one format (the higher sample rate, the more channels), converting the one
/// that differs, so they can be played in step.
fn unify(x: Track, y: Track) -> (Track, Track) {
    let rate = x.sample_rate().max(y.sample_rate());
    let channels = x.channels().max(y.channels());
    let convert = |t: Track| -> Track {
        if t.sample_rate() == rate && t.channels() == channels {
            t
        } else {
            Box::new(rodio::source::UniformSourceIterator::new(t, channels, rate))
        }
    };
    (convert(x), convert(y))
}

/// Two tracks of the same format (see `unify`) played in step (each sample of both is read), one
/// heard. The switch is a short crossfade (a few ms, against a click). Ends with the
/// heard one.
struct Pair {
    a: Track,
    b: Track,
    /// The one heard: b (else a).
    select: Arc<AtomicBool>,
    /// How much of b is heard (0..=1), moving towards what `select` says.
    mix: f32,
    step: f32,
}

impl Pair {
    fn new(a: Track, b: Track, select: Arc<AtomicBool>) -> Pair {
        let mix = if select.load(Relaxed) { 1.0 } else { 0.0 };
        let samples_per_ms = a.sample_rate().get() as f32 * a.channels().get() as f32 / 1000.0;
        Pair { a, b, select, mix, step: 1.0 / (samples_per_ms * 4.0) }
    }
}

impl Iterator for Pair {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        let (x, y) = (self.a.next(), self.b.next());
        let target = if self.select.load(Relaxed) { 1.0 } else { 0.0 };
        if self.mix < target {
            self.mix = (self.mix + self.step).min(target);
        } else if self.mix > target {
            self.mix = (self.mix - self.step).max(target);
        }
        let heard_ended = if target > 0.5 { y.is_none() } else { x.is_none() };
        if heard_ended && self.mix == target {
            return None;
        }
        Some(x.unwrap_or(0.0) * (1.0 - self.mix) + y.unwrap_or(0.0) * self.mix)
    }
}

impl Source for Pair {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> ChannelCount {
        self.a.channels()
    }
    fn sample_rate(&self) -> SampleRate {
        self.a.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.a.try_seek(position)?;
        self.b.try_seek(position)
    }
}

/// The names of the output devices there are (the system's default first).
pub fn outputs() -> Vec<String> {
    use rodio::cpal::traits::{DeviceTrait, HostTrait};
    let host = rodio::cpal::default_host();
    let default = host.default_output_device().and_then(|d| d.description().ok()).map(|d| d.name().to_string());
    let mut names: Vec<String> = host
        .output_devices()
        .map(|devices| devices.filter_map(|d| d.description().ok().map(|d| d.name().to_string())).collect())
        .unwrap_or_default();
    names.dedup();
    if let Some(default) = default {
        names.retain(|n| *n != default);
        names.insert(0, default);
    }
    names
}

/// Opens an output device by name (None, or one that isn't there anymore: the default).
fn open_output(name: Option<&str>, errors: &impl Fn(String)) -> Option<rodio::MixerDeviceSink> {
    use rodio::cpal::traits::{DeviceTrait, HostTrait};
    if let Some(name) = name {
        let host = rodio::cpal::default_host();
        let device = host
            .output_devices()
            .ok()
            .and_then(|mut devices| devices.find(|d| d.description().ok().is_some_and(|desc| desc.name() == name)));
        match device.map(DeviceSinkBuilder::from_device).map(|b| b.and_then(|b| b.open_stream())) {
            Some(Ok(sink)) => return Some(sink),
            Some(Err(err)) => errors(format!("Couldn't use the output “{name}” ({err}); using the default one.")),
            None => errors(format!("The output “{name}” isn't there anymore; using the default one.")),
        }
    }
    match DeviceSinkBuilder::open_default_sink() {
        Ok(sink) => Some(sink),
        Err(err) => {
            errors(format!("No sound output: {err}. Is a sound device connected?"));
            None
        }
    }
}

/// Counts input samples consumed from a track (in track-time, before `Speed` stretches
/// or resamples it) so `Chain` can report exact playback position at any speed.
struct Counted {
    inner: Track,
    consumed: u64,
}

impl Iterator for Counted {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        let s = self.inner.next()?;
        self.consumed += 1;
        Some(s)
    }
}

impl Source for Counted {
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }
    fn channels(&self) -> ChannelCount {
        self.inner.channels()
    }
    fn sample_rate(&self) -> SampleRate {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(position)
    }
}

/// Plays the current track, then (gaplessly) the one in the control's "next" slot, and
/// so on. Each track gets its own `Speed` wrapper so track boundaries never mix formats
/// or carry buffered audio across songs. Like rodio's queue, a change of track is also a
/// span boundary, so a different sample rate or channel count is picked up; and a track
/// that ends mid-frame is padded with silence, so channels don't get swapped.
struct Chain {
    current: Speed<Counted>,
    speed_config: Arc<SpeedConfig>,
    control: Arc<Control>,
    /// Samples of the current span given out so far.
    in_span: usize,
    padding: usize,
    /// Output samples emitted since last publishing `control.played`.
    since_publish: u64,
}

impl Chain {
    fn new(track: Track, control: Arc<Control>, speed_config: Arc<SpeedConfig>) -> Chain {
        control.per_second.store(per_second(&track), Relaxed);
        control.played.store(0, Relaxed);
        let current = Speed::new(Counted { inner: track, consumed: 0 }, speed_config.clone());
        Chain { current, speed_config, control, in_span: 0, padding: 0, since_publish: 0 }
    }

    /// The track is at `position` already (seeked before it was handed over): the position
    /// shown counts from there.
    fn placed_at(&mut self, position: Duration) {
        let offset = (position.as_secs_f64() * per_second(&self.current.inner().inner) as f64) as u64;
        self.current.inner_mut().consumed = offset;
        self.control.played.store(offset, Relaxed);
    }

    /// Track-time input samples played so far (excluding lookahead samples buffered in `Speed`).
    fn current_played(&self) -> u64 {
        self.current.inner().consumed.saturating_sub(self.current.buffered_input_samples() as u64)
    }

    /// Goes on with the next track; false if there is none.
    fn go_next(&mut self) -> bool {
        let Some(next) = self.control.next.lock().unwrap().take() else { return false };
        self.control.played.store(0, Relaxed);
        self.control.per_second.store(per_second(&next), Relaxed);
        self.current = Speed::new(Counted { inner: next, consumed: 0 }, self.speed_config.clone());
        self.since_publish = 0;
        self.control.switches.fetch_add(1, Relaxed);
        true
    }
}

fn per_second(track: &Track) -> u64 {
    track.sample_rate().get() as u64 * track.channels().get() as u64
}

impl Iterator for Chain {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        loop {
            if self.padding > 0 {
                self.padding -= 1;
                return Some(0.0);
            }
            if let Some(sample) = self.current.next() {
                self.in_span += 1;
                self.since_publish += 1;
                if self.since_publish >= 1024 {
                    self.since_publish = 0;
                    self.control.played.store(self.current_played(), Relaxed);
                }
                return Some(sample);
            }
            // The track ended: finish the frame, then the next one.
            let channels = self.current.channels().get() as usize;
            let partial = self.in_span % channels;
            self.in_span = 0;
            if partial > 0 {
                self.padding = channels - partial;
                continue;
            }
            if !self.go_next() {
                self.control.played.store(self.current_played(), Relaxed);
                self.control.ended.store(true, Relaxed);
                return None;
            }
        }
    }
}

impl Source for Chain {
    fn current_span_len(&self) -> Option<usize> {
        // The end of a track must end a span too: never return None (which permanently
        // locks rodio's UniformSourceIterator to one sample rate / channel count), and
        // never return Some(0) while more tracks may follow.
        if let Some(len) = self.current.current_span_len()
            && len > 0
        {
            return Some(len);
        }
        let (left, _) = self.current.size_hint();
        if left > 0 {
            return Some(left);
        }
        let channels = self.current.channels().get() as usize;
        Some(512usize.div_ceil(channels) * channels)
    }
    fn channels(&self) -> ChannelCount {
        self.current.channels()
    }
    fn sample_rate(&self) -> SampleRate {
        self.current.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.current.try_seek(position)?;
        let offset = (position.as_secs_f64() * per_second(&self.current.inner().inner) as f64) as u64;
        self.current.inner_mut().consumed = offset;
        self.since_publish = 0;
        self.control.played.store(offset, Relaxed);
        Ok(())
    }
}

/// Decodes a file as it downloads (reads wait for bytes still on their way). Gapless:
/// encoder padding (MP3, AAC) is left out. What rodio can't decode may be Opus, which is
/// decoded on its own (see `opus`).
fn decode(file: RemoteFile) -> Result<Track, String> {
    let length = file.len();
    let again = file.clone();
    let decoded = Decoder::builder().with_data(file).with_byte_len(length).with_seekable(true).with_gapless(true).build();
    match decoded {
        Ok(decoder) => Ok(Box::new(decoder)),
        Err(err) => match OpusSource::new(Box::new(again)) {
            Ok(opus) => Ok(Box::new(opus)),
            Err(_) => Err(format!("Couldn't play this file: it doesn't decode ({err}).")),
        },
    }
}

/// Passes a source through unchanged, copying what's played (mono) into the `Scope`.
/// Samples are collected locally and handed over in batches, so the audio callback
/// rarely touches the lock.
struct Tap<S> {
    inner: S,
    scope: Arc<Mutex<Scope>>,
    batch: Vec<f32>,
    /// Channels of the current frame added up so far.
    frame_sum: f32,
    frame_channels: u16,
}

impl<S: Source> Tap<S> {
    fn new(inner: S, scope: Arc<Mutex<Scope>>) -> Tap<S> {
        Tap { inner, scope, batch: Vec::with_capacity(512), frame_sum: 0.0, frame_channels: 0 }
    }

    fn flush(&mut self) {
        let mut scope = self.scope.lock().unwrap();
        scope.sample_rate = self.inner.sample_rate().get();
        scope.samples.extend(self.batch.drain(..));
        let excess = scope.samples.len().saturating_sub(SCOPE_LEN);
        scope.samples.drain(..excess);
    }
}

impl<S: Source> Iterator for Tap<S> {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        let sample = self.inner.next()?;
        self.frame_sum += sample;
        self.frame_channels += 1;
        if self.frame_channels >= self.inner.channels().get() {
            self.batch.push(self.frame_sum / self.frame_channels as f32);
            self.frame_sum = 0.0;
            self.frame_channels = 0;
            if self.batch.len() >= 512 {
                self.flush();
            }
        }
        Some(sample)
    }
}

impl<S: Source> Source for Tap<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }
    fn channels(&self) -> ChannelCount {
        self.inner.channels()
    }
    fn sample_rate(&self) -> SampleRate {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;
    use std::num::NonZero;

    fn track(channels: u16, samples: &[f32]) -> Track {
        Box::new(SamplesBuffer::new(NonZero::new(channels).unwrap(), NonZero::new(48_000).unwrap(), samples.to_vec()))
    }

    #[test]
    fn a_pair_switches_in_step_without_a_gap() {
        let select = Arc::new(AtomicBool::new(false));
        let mut pair = Pair::new(track(1, &[1.0; 4000]), track(1, &[2.0; 4000]), select.clone());
        for _ in 0..1000 {
            assert_eq!(pair.next(), Some(1.0));
        }
        select.store(true, Relaxed);
        // A short crossfade, then only b, from the same moment (never silence).
        let after: Vec<f32> = (0..1000).map(|_| pair.next().unwrap()).collect();
        assert!(after.iter().all(|s| (1.0..=2.0).contains(s)));
        assert_eq!(after[999], 2.0);
        // b ends: so does the pair.
        assert_eq!(pair.by_ref().count(), 2000);
    }

    fn sine_track(channels: u16, rate: u32, hz: f32, seconds: f32) -> Track {
        let frames = (rate as f32 * seconds) as usize;
        let mut samples = Vec::with_capacity(frames * channels as usize);
        for i in 0..frames {
            let v = (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin() * 0.5;
            for _ in 0..channels {
                samples.push(v);
            }
        }
        Box::new(SamplesBuffer::new(NonZero::new(channels).unwrap(), NonZero::new(rate).unwrap(), samples))
    }

    fn estimate_hz_channel0(interleaved: &[f32], channels: usize, rate: u32) -> f32 {
        let ch0: Vec<f32> = interleaved.iter().copied().step_by(channels).collect();
        let crossings = ch0.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        crossings as f32 * rate as f32 / ch0.len() as f32
    }

    #[test]
    fn the_next_slot_can_change_until_the_last_sample() {
        let control = Arc::new(Control::default());
        let speed = Arc::new(SpeedConfig::default());
        let mut chain = Chain::new(track(1, &[1.0, 1.0, 1.0]), control.clone(), speed);
        *control.next.lock().unwrap() = Some(track(1, &[2.0]));
        assert_eq!(chain.next(), Some(1.0));
        assert_eq!(chain.next(), Some(1.0));
        // One sample left: the next track is changed (say, repeat was turned on).
        *control.next.lock().unwrap() = Some(track(1, &[3.0, 3.0]));
        assert_eq!(chain.next(), Some(1.0));
        assert_eq!(chain.next(), Some(3.0), "the new next track, gapless");
        assert_eq!(control.switches.load(Relaxed), 1);
        // Emptied (repeat turned off at the end of the queue): it stops after this one.
        *control.next.lock().unwrap() = None;
        assert_eq!(chain.next(), Some(3.0));
        assert_eq!(chain.next(), None);
        assert!(control.ended.load(Relaxed));
    }

    #[test]
    fn a_track_cut_off_mid_frame_is_padded() {
        let control = Arc::new(Control::default());
        let speed = Arc::new(SpeedConfig::default());
        // Stereo, but ends mid-frame (3 samples): one silent sample completes the frame.
        let chain = Chain::new(track(2, &[1.0, 1.0, 1.0]), control.clone(), speed);
        *control.next.lock().unwrap() = Some(track(2, &[2.0, 2.0]));
        assert_eq!(chain.collect::<Vec<f32>>(), [1.0, 1.0, 1.0, 0.0, 2.0, 2.0]);
        assert_eq!(control.switches.load(Relaxed), 1);
        assert!(control.ended.load(Relaxed));
    }

    /// Playing a slowed track followed by a different-sample-rate track at 1x through
    /// rodio's mixer (`UniformSourceIterator`) must play the second track at normal speed
    /// and pitch (not stay locked to the first track's sample rate).
    #[test]
    fn slowed_track_then_next_track_at_unity_keeps_correct_sample_rate_in_mixer() {
        let out_rate = 48_000u32;
        let (mixer, mut mixer_out) = rodio::mixer::mixer(NonZero::new(2).unwrap(), NonZero::new(out_rate).unwrap());
        let player = Player::connect_new(&mixer);
        let speed = Arc::new(SpeedConfig::default());
        let scope = Arc::new(Mutex::new(Scope::default()));

        // Song 1: 44.1 kHz stereo, played slowed at 0.5x.
        speed.set(0.5, true);
        let c1 = Arc::new(Control::default());
        player.append(Tap::new(Chain::new(sine_track(2, 44_100, 440.0, 1.0), c1, speed.clone()), scope.clone()));
        player.play();

        // Pull 0.25 s of slowed audio through the mixer so UniformSourceIterator is active.
        for _ in 0..(out_rate as usize * 2 / 4) {
            mixer_out.next().unwrap();
        }

        // Switch back to 1.0x and replace with Song 2 at 96 kHz stereo (440 Hz tone).
        // Drive the mixer from a helper thread while `player.clear()` waits for the old
        // source to skip out.
        speed.set(1.0, true);
        let done_clearing = Arc::new(AtomicBool::new(false));
        let flag = done_clearing.clone();
        let puller = std::thread::spawn(move || {
            while !flag.load(Relaxed) {
                for _ in 0..256 {
                    mixer_out.next();
                }
            }
            mixer_out
        });
        player.clear();
        done_clearing.store(true, Relaxed);
        let mut mixer_out = puller.join().unwrap();

        let c2 = Arc::new(Control::default());
        player.append(Tap::new(Chain::new(sine_track(2, 96_000, 440.0, 0.5), c2, speed.clone()), scope));
        player.play();

        // Collect 0.4 s of Song 2 output; after the brief initial transition span, the
        // measured frequency must be ~440 Hz (not 44.1/96 * 440 ≈ 202 Hz).
        let out: Vec<f32> = (0..(out_rate as usize * 2 * 4 / 10)).map(|_| mixer_out.next().unwrap()).collect();
        let steady = &out[(out_rate as usize * 2 / 10)..];
        let hz = estimate_hz_channel0(steady, 2, out_rate);
        assert!((hz - 440.0).abs() < 15.0, "expected ~440 Hz at 1x, got {hz} Hz");
    }

    #[test]
    fn gapless_chain_across_sample_rates_while_slowed_preserves_pitch() {
        let out_rate = 48_000u32;
        let speed = Arc::new(SpeedConfig::default());
        speed.set(0.75, true);
        let control = Arc::new(Control::default());
        let chain = Chain::new(sine_track(1, 44_100, 440.0, 0.25), control.clone(), speed.clone());
        *control.next.lock().unwrap() = Some(sine_track(2, 96_000, 440.0, 0.4));

        let mut uniform = rodio::source::UniformSourceIterator::new(chain, NonZero::new(2).unwrap(), NonZero::new(out_rate).unwrap());
        let out: Vec<f32> = uniform.by_ref().collect();
        assert_eq!(control.switches.load(Relaxed), 1);

        // Second half of output comes strictly from Track 2 (96 kHz stereo at 0.75x WSOLA):
        // pitch must stay ~440 Hz.
        let tail = &out[(out.len() * 6 / 10)..(out.len() * 9 / 10)];
        let hz = estimate_hz_channel0(tail, 2, out_rate);
        assert!((hz - 440.0).abs() < 25.0, "track 2 pitch drifted after gapless switch: {hz} Hz");
    }

    #[test]
    fn position_tracks_source_time_accurately_when_slowed() {
        let speed = Arc::new(SpeedConfig::default());
        speed.set(0.5, true);
        let control = Arc::new(Control::default());
        let mut chain = Chain::new(sine_track(2, 48_000, 440.0, 2.0), control.clone(), speed);

        // First 2048 output samples (~21 ms real time = ~10.7 ms track time at 0.5x) must
        // NOT jump ahead by the ~50 ms WSOLA lookahead buffer.
        for _ in 0..2048 {
            chain.next().unwrap();
        }
        let early = control.position();
        assert!(early < Duration::from_millis(25), "position jumped ahead on startup: {early:?}");

        // After 1.0 s of real-time output (96_000 stereo samples) at 0.5x, track position
        // should be ~0.5 s.
        for _ in 0..(48_000 * 2 - 2048) {
            chain.next().unwrap();
        }
        let mid = control.position();
        assert!(mid.abs_diff(Duration::from_millis(500)) < Duration::from_millis(40), "expected ~500 ms at 0.5x, got {mid:?}");
    }
}
