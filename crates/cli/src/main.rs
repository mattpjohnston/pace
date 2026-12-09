use clap::{Parser, Subcommand};
use pace_cli::{OutputFormat, render_doctor, render_status};
use pace_core::{DashboardSnapshot, SimConfig, run_simulation};
use pace_providers::{probe_fixture_dir, probe_local_system};
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "pace", version, about = "Modern AI quota pacing monitor")]
struct Cli {
    /// Emit structured diagnostics to stderr.
    #[arg(long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Launch the interactive Ratatui dashboard (Layer 1 HUD & Layer 2 Inspector).
    Tui {
        /// Optional synthetic home directory for deterministic preview/testing.
        #[arg(long)]
        fixture_dir: Option<String>,
        /// Deterministic UNIX timestamp used alongside `--fixture-dir`.
        #[arg(long, default_value_t = 1_765_000_000)]
        now: u64,
    },
    /// Emit Layer 0 ambient status for Waybar, tmux, Starship, scripts, or JSON consumers.
    Status {
        /// Output format.
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
        /// Optional synthetic home directory for deterministic testing.
        #[arg(long)]
        fixture_dir: Option<String>,
        /// Deterministic UNIX timestamp used alongside `--fixture-dir`.
        #[arg(long, default_value_t = 1_765_000_000)]
        now: u64,
    },
    /// Inspect local provider detection paths and telemetry source health.
    Doctor {
        /// Optional synthetic home directory for deterministic testing.
        #[arg(long)]
        fixture_dir: Option<String>,
        /// Deterministic UNIX timestamp used alongside `--fixture-dir`.
        #[arg(long, default_value_t = 1_765_000_000)]
        now: u64,
    },
    /// Run deterministic multi-provider simulation checking all invariants across ticks.
    Sim {
        /// Deterministic PRNG seed.
        #[arg(long, default_value_t = 42)]
        seed: u64,
        /// Number of simulation steps to run.
        #[arg(long, default_value_t = 240)]
        ticks: u64,
        /// Virtual seconds per tick.
        #[arg(long, default_value_t = 300)]
        step_secs: u64,
    },
}

fn load_snapshot(fixture_dir: Option<&str>, now: u64) -> DashboardSnapshot {
    fixture_dir.map_or_else(probe_local_system, |dir| probe_fixture_dir(dir, now))
}

fn init_tracing(verbose: bool) {
    let filter = if verbose {
        EnvFilter::new("info")
    } else {
        EnvFilter::try_from_env("PACE_LOG").unwrap_or_else(|_| EnvFilter::new("warn"))
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    let cmd = cli.command.unwrap_or(Command::Tui {
        fixture_dir: None,
        now: 1_765_000_000,
    });

    match cmd {
        Command::Tui { fixture_dir, now } => {
            let res = pace_tui::run_tui(|| load_snapshot(fixture_dir.as_deref(), now));
            if let Err(err) = res {
                eprintln!("pace tui error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Command::Status {
            format,
            fixture_dir,
            now,
        } => {
            let snapshot = load_snapshot(fixture_dir.as_deref(), now);
            match render_status(&snapshot, format) {
                Ok(out) => {
                    println!("{out}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("pace status error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Doctor { fixture_dir, now } => {
            let snapshot = load_snapshot(fixture_dir.as_deref(), now);
            println!("{}", render_doctor(&snapshot));
            ExitCode::SUCCESS
        }
        Command::Sim {
            seed,
            ticks,
            step_secs,
        } => {
            let cfg = SimConfig {
                seed,
                ticks,
                step_secs,
            };
            match run_simulation(cfg) {
                Ok(report) => {
                    println!(
                        "sim ok: seed={} ticks={} resets={} burning_hot={} exhausted={} active={}/{}",
                        report.seed,
                        report.ticks,
                        report.resets_observed,
                        report.burning_hot_events,
                        report.exhausted_events,
                        report.final_snapshot.active_count,
                        report.final_snapshot.total_providers
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("{err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
