// Numeric code indexing several parallel arrays by the same index reads better as plain loops.
#![allow(clippy::needless_range_loop)]

pub mod compare;
pub mod constellation;
pub mod decode;
pub mod print;

use std::path::Path;

pub use compare::{AudioSummary, RelationKind, RelationMatch, Report, classify_relation, compare, compare_unchanged, summarize};
pub use constellation::{ConstellationHasher, PROFILE as CONSTELLATION_PROFILE};
pub use print::{FORMAT, Print, Printer};

pub fn print_file(path: &Path) -> Result<Print, String> {
    let mut printer = Printer::new();
    decode::decode_file(path, |samples| printer.push(samples))?;
    Ok(printer.finish())
}

/// Decodes `path` once via ffmpeg, returning both the full [`Print`] and the sorted
/// constellation `(hash, offset_frame)` pairs.
pub fn print_and_hash_file(path: &Path) -> Result<(Print, Vec<(i32, i32)>), String> {
    let mut printer = Printer::new();
    let mut hasher = ConstellationHasher::new();
    decode::decode_file(path, |samples| {
        printer.push(samples);
        hasher.push(samples);
    })?;
    Ok((printer.finish(), hasher.finish()))
}

/// In-memory equivalent of [`print_and_hash_file`] for 44.1 kHz interleaved stereo samples.
pub fn print_and_hash_samples(samples: &[f32]) -> (Print, Vec<(i32, i32)>) {
    let mut printer = Printer::new();
    let mut hasher = ConstellationHasher::new();
    printer.push(samples);
    hasher.push(samples);
    (printer.finish(), hasher.finish())
}

#[cfg(test)]
mod tests;
