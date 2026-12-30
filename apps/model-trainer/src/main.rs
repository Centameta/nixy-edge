//! `model-trainer` — offline dataset export, baseline training, and evaluation
//! CLI for schema-1 EWMA models (`docs/m5-scale-analytics.md` §4.2.1, §4.4).

mod cli;
mod dataset;
mod eval;
mod export;
mod train;

use std::error::Error;

use cli::Command;

fn main() {
    if let Err(error) = run(std::env::args().skip(1)) {
        eprintln!("model-trainer: {error}");
        std::process::exit(1);
    }
}

/// Parse arguments and dispatch the selected subcommand.
pub(crate) fn run(args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error + Send + Sync>> {
    match cli::parse_args(args)? {
        Command::Export(args) => export::run(&args),
        Command::Train(args) => train::run(&args),
        Command::Eval(args) => eval::run(&args),
    }
}
