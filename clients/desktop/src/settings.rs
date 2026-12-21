//! What the app remembers about how you like it (`settings.json` in its data folder):
//! the volume, the sound output and a few display choices. Everything else it keeps (the library, covers, the
//! queue) is a copy of what the server has, not a setting.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Default lead-in when jumping just before a line in the lyrics sync editor (`g`), in
/// playback (wall-clock) milliseconds.
pub const DEFAULT_LYRICS_LEAD_IN_MS: u32 = 1500;
/// Maximum configurable lyrics sync lead-in, in milliseconds.
pub const MAX_LYRICS_LEAD_IN_MS: u32 = 5000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 0 to 1, as the slider shows it (see `volume_amplitude`).
    pub volume: f32,
    pub muted: bool,
    /// The sound output's name; None: the system's default.
    pub output: Option<String>,
    /// The columns shown in each kind of track list ("album", "playlist"…), when changed
    /// from the list's own (right-click a column's name).
    pub table_columns: std::collections::HashMap<String, Vec<String>>,
    /// Merging two tracks each alone on a single merges the singles too; merging two
    /// albums with the same tracklist merges their tracks too (the merge views' "along"
    /// box, `a`).
    pub merge_along: bool,
    /// The player bar's right-hand time shows what's left (with a "-"), not the length
    /// (click it).
    pub show_remaining: bool,
    /// Stream copies at this quality (kbps, one the server makes); None: as the server
    /// decides (the original if you may have it).
    pub stream_kbps: Option<u32>,
    /// The equalizer is on, and each band's gain in dB (`playback::eq::BANDS`).
    pub eq_enabled: bool,
    pub eq_gains: [f32; 10],
    /// ReplayGain / loudness normalization is on, and its target loudness in LUFS.
    pub loudness_enabled: bool,
    pub loudness_target_lufs: f32,
    /// Playback speed (0.5..=2.0) and whether pitch correction is enabled.
    pub playback_speed: f32,
    pub playback_preserve_pitch: bool,
    /// Others may see what plays here (Together).
    pub share_listening: bool,
    /// The color theme's name: a built-in's, or one of `custom_themes`.
    pub theme: String,
    /// The themes the user made.
    pub custom_themes: Vec<crate::ui::theme::CustomTheme>,
    /// Looping and shuffling: what happens at the end of a list, and how shuffle picks.
    pub play_order: acetate_core::playback::PlayOrder,
    /// Whether the Bluetooth lyrics timing is in use (else `lyrics_other_delay_ms`).
    pub lyrics_bluetooth: bool,
    /// Audio delay to compensate for in synced lyrics when `lyrics_bluetooth` is on, in
    /// milliseconds (0..=2000: moves lyrics later so they land when the sound is heard).
    pub lyrics_bluetooth_delay_ms: u32,
    /// Audio delay to compensate for in synced lyrics otherwise, in milliseconds.
    pub lyrics_other_delay_ms: u32,
    /// Lead-in when jumping just before a line in the lyrics sync editor (`g`), in
    /// playback (wall-clock) milliseconds (0..=5000).
    pub lyrics_lead_in_ms: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            volume: 0.8,
            muted: false,
            output: None,
            table_columns: Default::default(),
            merge_along: true,
            show_remaining: false,
            stream_kbps: None,
            eq_enabled: false,
            eq_gains: [0.0; 10],
            loudness_enabled: false,
            loudness_target_lufs: acetate_core::playback::loudness::DEFAULT_TARGET_LUFS,
            playback_speed: crate::playback::speed::DEFAULT_SPEED,
            playback_preserve_pitch: crate::playback::speed::DEFAULT_PRESERVE_PITCH,
            share_listening: false,
            theme: crate::ui::theme::DEFAULT_THEME.to_string(),
            custom_themes: Vec::new(),
            play_order: Default::default(),
            lyrics_bluetooth: false,
            lyrics_bluetooth_delay_ms: 0,
            lyrics_other_delay_ms: 0,
            lyrics_lead_in_ms: DEFAULT_LYRICS_LEAD_IN_MS,
        }
    }
}

impl Settings {
    fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("settings.json")
    }

    pub fn load(data_dir: &Path) -> Settings {
        std::fs::read(Settings::path(data_dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    /// Best effort: without the file, the next start uses the defaults.
    pub fn save(&self, data_dir: &Path) {
        let _ = std::fs::create_dir_all(data_dir);
        if let Ok(bytes) = serde_json::to_vec_pretty(self) {
            let _ = std::fs::write(Settings::path(data_dir), bytes);
        }
    }

    /// Audio delay to compensate for in synced lyrics, in milliseconds, for the timing in
    /// use now (Bluetooth or other).
    pub fn lyrics_delay_ms(&self) -> u32 {
        if self.lyrics_bluetooth { self.lyrics_bluetooth_delay_ms } else { self.lyrics_other_delay_ms }
    }
}

/// The slider's position as an amplitude factor. Loudness isn't linear in amplitude, so
/// the slider is cubic: equal steps sound like equal changes, and the low end is usable.
pub fn volume_amplitude(volume: f32, muted: bool) -> f32 {
    if muted { 0.0 } else { volume.clamp(0.0, 1.0).powi(3) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_slider_is_cubic_and_mute_is_silent() {
        assert_eq!(volume_amplitude(1.0, false), 1.0);
        assert_eq!(volume_amplitude(0.5, false), 0.125);
        assert_eq!(volume_amplitude(0.8, true), 0.0);
        assert_eq!(volume_amplitude(3.0, false), 1.0, "clamped");
    }


    #[test]
    fn an_older_file_without_some_settings_reads() {
        let s: Settings = serde_json::from_str(r#"{"volume": 0.3}"#).unwrap();
        assert_eq!(s, Settings { volume: 0.3, ..Settings::default() });
        assert_eq!(s.lyrics_delay_ms(), 0);
        assert_eq!(s.lyrics_lead_in_ms, DEFAULT_LYRICS_LEAD_IN_MS);
    }

    #[test]
    fn lyrics_delay_picks_bluetooth_or_other() {
        let s = Settings { lyrics_bluetooth: false, lyrics_bluetooth_delay_ms: 300, lyrics_other_delay_ms: 40, ..Settings::default() };
        assert_eq!(s.lyrics_delay_ms(), 40);
        assert_eq!(Settings { lyrics_bluetooth: true, ..s }.lyrics_delay_ms(), 300);
    }
}
