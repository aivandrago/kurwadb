//! kurwa: look into a kurwa-core store from the command line. Read-only: it never takes the store's lock and never
//! writes to its directory, so it is safe next to the process that has the store open (see `kurwa_core::readonly`).

mod mask;
mod open;
mod out;
#[cfg(feature = "tui")]
mod tui;
mod view;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "kurwa", version, about = "Read-only look into a kurwa-core store: stats, keys, values, search, verify.")]
pub struct Cli {
    /// The store directory.
    #[arg(short, long, global = true, env = "KURWA_DIR", default_value = ".")]
    pub dir: PathBuf,
    /// Read a private copy of the directory (made in the temporary directory, removed after) instead of the files
    /// themselves.
    #[arg(long, global = true)]
    pub snapshot: bool,
    /// Machine-readable output.
    #[arg(long, global = true)]
    pub json: bool,
    /// Show values that look like secrets (masked by default).
    #[arg(long, global = true)]
    pub show_secrets: bool,
    /// Colours: auto (only on a terminal), always or never.
    #[arg(long, global = true, default_value = "auto", value_parser = ["auto", "always", "never"])]
    pub color: String,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Open a store read-only and say what is in it (a short summary; `stats` has the details).
    Open {
        /// The store directory (instead of --dir).
        dir: PathBuf,
    },
    /// Counts and sizes by collection, cache, counters, chains and workspace.
    Stats,
    /// Collections, or the keys of one: records (ids), `cache`, `counters`, `chains` or `chain:<name>`.
    Ls {
        collection: Option<String>,
        /// Keys that start with this (record ids as decimal numbers).
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Start after this key (the "next" value a listing printed).
        #[arg(long)]
        cursor: Option<String>,
        /// Records with an indexed field of this value, e.g. `--field ws=hs` (repeatable).
        #[arg(long)]
        field: Vec<String>,
        /// Add a short preview of each value.
        #[arg(long)]
        preview: bool,
        /// Include expired cache entries and counters.
        #[arg(long)]
        expired: bool,
    },
    /// One value: a record (pretty JSON, fields, text, vector, its versions in the log), a cache entry, a counter or
    /// a chain row.
    Get {
        collection: String,
        key: String,
        /// Print the stored body as it is (still masked unless --show-secrets).
        #[arg(long)]
        raw: bool,
        /// The whole vector, not only its first values.
        #[arg(long)]
        full: bool,
        /// Show the bodies of the earlier versions too.
        #[arg(long)]
        history: bool,
    },
    /// Search a collection the way devops-operator does: full text and, with the embedding model, vectors.
    Search {
        collection: String,
        text: String,
        #[arg(long, default_value_t = 10)]
        k: usize,
        /// auto (hybrid when the collection has vectors and a model is found), hybrid, text or vector.
        #[arg(long, default_value = "auto", value_parser = ["auto", "hybrid", "text", "vector"])]
        mode: String,
        /// The embedding model directory (model2vec: vocab.txt, model.safetensors).
        #[arg(long, env = "KURWA_EMBED_MODEL")]
        model: Option<PathBuf>,
        /// Only records with an indexed field of this value (repeatable).
        #[arg(long)]
        field: Vec<String>,
    },
    /// Check checksums, the hash chains and the indexes; the exit code is 1 when a problem is found.
    Verify,
    /// A keyboard-only terminal view: collections, keys, the value.
    #[cfg(feature = "tui")]
    Tui,
    /// Your AI's memory on this machine: a page to read and check it, and an MCP server for the AI.
    /// `kurwa ui --help` lists its options.
    #[cfg(feature = "ui")]
    Ui,
    /// Checks a connector: a signed file of knowledge that somebody publishes (`check <file>`).
    #[cfg(feature = "ui")]
    Connector,
}

fn main() -> ExitCode {
    // everything after `kurwa ui` is its own, also --dir, which is a global option of the other commands
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == "ui") {
        #[cfg(feature = "ui")]
        return ExitCode::from(kurwa_ui::run(args.into_iter().skip(1)));
    }
    #[cfg(feature = "ui")]
    if args.first().is_some_and(|a| a == "connector") {
        return ExitCode::from(kurwa_ui::connector::run(&args[1..]));
    }
    let cli = Cli::parse();
    match view::run(&cli) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("kurwa: {e}");
            ExitCode::from(2)
        }
    }
}
