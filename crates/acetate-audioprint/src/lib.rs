// Numeric code indexing several parallel arrays by the same index reads better as plain loops.
#![allow(clippy::needless_range_loop)]

pub mod compare;
pub mod decode;
pub mod print;

use std::path::Path;

pub use compare::{Report, compare};
pub use print::{FORMAT, Print, Printer};

pub fn print_file(path: &Path) -> Result<Print, String> {
    let mut printer = Printer::new();
    decode::decode_file(path, |samples| printer.push(samples))?;
    Ok(printer.finish())
}

#[cfg(test)]
mod tests;
