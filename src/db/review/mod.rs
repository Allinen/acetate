//! Review flags, audio duplicate/relation detection, and track proposals.
//!
//! Review flags are things a person should look at, noticed by ingest (possible duplicates,
//! ambiguous artist names), left by a merge (tracks whose credits it moved), raised by
//! automatic checks (missing title, cover…), flagged by hand, or proposed by a tool.
//! Nothing is changed automatically; resolving a flag just records that someone looked
//! (and what they did), and adopting a proposal applies it as a normal track edit.

mod audio_dups;
mod flags;
mod proposals;

pub use audio_dups::*;
pub use flags::*;
pub use proposals::*;
