//! Local analysis, simulation, ingest and evaluation CLI.
//!
//! FR-OUT-04. Commands parse their arguments, report progress on stderr and
//! write machine-readable artefacts; Ctrl-C cancels the running job through
//! the same [`core_types::Cancel`] flag the pipeline polls (CLI-05).

mod analyze_cmd;
mod common;
mod eval_cmd;
mod ingest_cmd;
mod sim_cmd;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use analyze_cmd::AnalyzeArgs;
use eval_cmd::EvalArgs;
use ingest_cmd::IngestArgs;
use sim_cmd::SimArgs;

#[derive(Debug, Parser)]
#[command(
    name = "doppler",
    bin_name = "doppler",
    version,
    about = "Doppler locatability audit tools"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Analyze one recording.
    Analyze(AnalyzeArgs),
    /// Run a simulator scenario.
    Sim(SimArgs),
    /// Ingest ADS-B archives into the local cache.
    Ingest(IngestArgs),
    /// Evaluate a completed run against ground truth.
    Eval(EvalArgs),
}

fn main() {
    init_tracing();
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Analyze(args) => analyze_cmd::run(&args),
        Command::Sim(args) => sim_cmd::run(&args),
        Command::Ingest(args) => ingest_cmd::run(&args),
        Command::Eval(args) => eval_cmd::run(&args),
    };
    if let Err(error) = result {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if let Err(error) = tracing_subscriber::fmt().with_env_filter(filter).try_init() {
        eprintln!("failed to install tracing subscriber: {error}");
    }
}
