use std::path::{Path, PathBuf};
use std::process::ExitCode;

use acetate_audioprint::{FORMAT, Print, compare, print_file};
use clap::{Parser, Subcommand};

/// The print format is part of the version so callers storing prints can tell when theirs are stale.
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (print format 1)");

#[derive(Parser)]
#[command(name = "audioprint", version = VERSION, about = "Measure audio files and compare two recordings")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print an audio file: its measurements go to stdout as JSON, the print to --out.
    Print {
        file: PathBuf,
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
    /// Compare two recordings (audio files or prints), as JSON.
    Compare { a: PathBuf, b: PathBuf },
}

fn load(path: &Path) -> Result<Print, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if Print::is_print(&bytes) {
        return Print::from_bytes(&bytes).map_err(|e| format!("{}: {e}", path.display()));
    }
    print_file(path)
}

fn run(cli: Cli) -> Result<String, String> {
    match cli.command {
        Command::Print { file, out } => {
            let print = print_file(&file)?;
            if let Some(out) = out {
                std::fs::write(&out, print.to_bytes()).map_err(|e| format!("{}: {e}", out.display()))?;
            }
            Ok(serde_json::to_string(&print.info).expect("serializable"))
        }
        Command::Compare { a, b } => {
            let report = compare(&load(&a)?, &load(&b)?);
            Ok(serde_json::to_string(&report).expect("serializable"))
        }
    }
}

fn main() -> ExitCode {
    assert!(VERSION.ends_with(&format!("(print format {FORMAT})")), "VERSION names the print format");
    match run(Cli::parse()) {
        Ok(out) => {
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("audioprint: {e}");
            ExitCode::FAILURE
        }
    }
}
