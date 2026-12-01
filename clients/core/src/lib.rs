//! What every Acetate client shares, with no UI and no audio: talking to the server, who's
//! logged in, the library kept locally and its lookups, playlists, details, lyrics, the
//! queue and play counting. The desktop (egui) and the phone build on it.
//!
//! - `api`: talking to the server; `account`: who's logged in, what they may do.
//! - `catalog`: the library kept locally, and its lookups.
//! - `changes`: the changelist, what was changed lately.
//! - `commandline`: the `key:value` line the pages are driven by.
//! - `editor`: the track editor's engine (operations, the line, previews, applying).
//! - `details`: everything about one track, album or artist, for their pages.
//! - `lyrics`: synced lyrics (LRC).
//! - `memory`: how much memory the app holds, and giving freed memory back.
//! - `messages`: the toasts and snackbars shown, kept to read again.
//! - `playback`: the queue, and the view of the player a UI draws from.
//! - `outbox`: stars, ratings, plays and playlist additions, kept until the server has them.
//! - `playlists`: playlists, kept locally like the catalog.
//! - `resume`: the queue kept between runs.
//! - `proposals`: what tools propose for artists, accounts and lost songs.
//! - `review`: the review flags.
//! - `theme`: the color themes, built in and made by the user.
//! - `title_credits`: credits written into titles, found by the rules the user picks.
//! - `together`: listening together (a shared session) and what others listen to.

// Answers from background work arrive in shared slots (`Arc<Mutex<Option<…>>>`), which
// clippy counts as "very complex types".
#![allow(clippy::type_complexity, clippy::too_many_arguments)]

pub mod account;
pub mod api;
pub mod blobs;
pub mod catalog;
pub mod changes;
pub mod editor;
pub mod extensions;
pub mod format;
pub mod commandline;
pub mod details;
pub mod links;
pub mod offline;
pub mod outbox;
pub mod lyrics;
pub mod memory;
pub mod messages;
pub mod playback;
pub mod playlists;
pub mod proposals;
pub mod release;
pub mod resume;
pub mod review;
pub mod theme;
pub mod title_credits;
pub mod together;

use std::sync::Arc;

/// How background work tells the UI that something arrived and should be drawn again. The
/// desktop repaints its window; the phone calls back into Kotlin.
pub trait Wake: Send + Sync {
    fn changed(&self);
}

/// A shared `Wake`, handed to whatever works in the background.
pub type Waker = Arc<dyn Wake>;

/// A `Waker` that does nothing (tests).
pub struct NoWake;

impl Wake for NoWake {
    fn changed(&self) {}
}
