use clap::{Parser, Subcommand};
use pace_cli::{OutputFormat, render_doctor, render_status};
use pace_core::Clock;
use pace_core::{DashboardSnapshot, FileSystem, SimConfig, run_simulation};
use pace_providers::{RealFileSystem, SystemClock, probe_fixture_dir, probe_local_system_cached};
use std::fs;
use std::io::{IsTerminal, Read, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use tempfile::NamedTempFile;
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
        /// Force a live probe bypassing the 30s local snapshot cache.
        #[arg(long)]
        fresh: bool,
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
    /// Hook integrations that capture non-secret rate limits from local AI CLI tools.
    Hook {
        #[command(subcommand)]
        hook: HookCommand,
    },
}

#[derive(Debug, Subcommand)]
enum HookCommand {
    /// Read Claude Code `statusLine` JSON from stdin and cache its `rate_limits` locally.
    ClaudeStatusline,
}

fn load_snapshot(fixture_dir: Option<&str>, now: u64, fresh: bool) -> DashboardSnapshot {
    fixture_dir.map_or_else(
        || probe_local_system_cached(if fresh { 0 } else { 30 }),
        |dir| probe_fixture_dir(dir, now),
    )
}

fn run_claude_statusline_hook() -> Result<(), String> {
    let mut stdin_buf = String::new();
    std::io::stdin()
        .read_to_string(&mut stdin_buf)
        .map_err(|err| err.to_string())?;
    let payload: serde_json::Value = serde_json::from_str(&stdin_buf)
        .map_err(|err| format!("invalid statusLine JSON on stdin: {err}"))?;
    let Some(rate_limits) = payload.get("rate_limits").filter(|v| v.is_object()) else {
        return Ok(());
    };

    let fs_handle = RealFileSystem::from_env();
    let cache_root = fs_handle
        .cache_dir()
        .ok_or_else(|| "unable to resolve cache directory".to_owned())?;
    let out_dir = PathBuf::from(cache_root).join("pace");
    fs::create_dir_all(&out_dir).map_err(|err| err.to_string())?;

    let wrapper = serde_json::json!({
        "observed_at": SystemClock.now_unix_secs(),
        "rate_limits": rate_limits,
    });
    let encoded = serde_json::to_string(&wrapper).map_err(|err| err.to_string())?;
    let target = out_dir.join("claude-statusline.json");
    let mut tmp = NamedTempFile::new_in(&out_dir).map_err(|err| err.to_string())?;
    tmp.write_all(encoded.as_bytes())
        .map_err(|err| err.to_string())?;
    tmp.persist(&target).map_err(|err| err.error.to_string())?;
    // Invalidate any stale 30s status snapshot so immediate CLI reads reflect new rate_limits.
    let _ = fs::remove_file(out_dir.join("last-snapshot.json"));
    tracing::info!(target = %target.display(), "wrote claude-statusline rate_limits cache");
    Ok(())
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

    let cmd = cli.command.unwrap_or_else(|| {
        if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
            Command::Tui {
                fixture_dir: None,
                now: 1_765_000_000,
            }
        } else {
            Command::Status {
                format: OutputFormat::Text,
                fresh: false,
                fixture_dir: None,
                now: 1_765_000_000,
            }
        }
    });

    match cmd {
        Command::Tui { fixture_dir, now } => {
            let res = pace_tui::run_tui(move || load_snapshot(fixture_dir.as_deref(), now, true));
            if let Err(err) = res {
                eprintln!("pace tui error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Command::Status {
            format,
            fresh,
            fixture_dir,
            now,
        } => {
            tracing::info!(?format, fresh, "running pace status");
            let snapshot = load_snapshot(fixture_dir.as_deref(), now, fresh);
            tracing::info!(
                active = snapshot.active_count,
                degraded = snapshot.degraded_count,
                total = snapshot.total_providers,
                "snapshot ready"
            );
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
            tracing::info!("running pace doctor");
            let snapshot = load_snapshot(fixture_dir.as_deref(), now, true);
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
        Command::Hook {
            hook: HookCommand::ClaudeStatusline,
        } => {
            if let Err(err) = run_claude_statusline_hook() {
                eprintln!("pace hook error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
    }
}
