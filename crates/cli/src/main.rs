use clap::{Parser, Subcommand};
use pace_cli::setup::{
    CLAUDE_STATUSLINE_COMMAND, ClaudeSetupOutcome, DesktopLaunchTarget,
    has_linux_graphical_session, merge_claude_statusline_settings, resolve_desktop_launcher,
    starship_snippet, systemd_service_unit, tmux_snippet, waybar_snippet,
};
use pace_cli::update_cmd::run_update;
use pace_cli::{OutputFormat, render_doctor, render_status};
use pace_core::Clock;
use pace_core::{DashboardSnapshot, FileSystem, SimConfig, run_simulation};
use pace_providers::update::{UPDATE_CHECK_TTL_SECS, check_latest_release_cached};
use pace_providers::{RealFileSystem, SystemClock, probe_fixture_dir, probe_local_system_cached};
use std::fs;
use std::io::{IsTerminal, Read, Write as _};
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, ExitCode, Stdio};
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
    /// Launch the desktop tray & popover GUI (`pace-desktop`).
    Gui,
    /// Detect local AI tools and configure optional shell/bar/Claude Code integrations.
    Setup {
        /// Wire `pace hook claude-statusline` into `~/.claude/settings.json`.
        #[arg(long)]
        claude: bool,
        /// Print a copy-paste Waybar `custom/pace` module snippet.
        #[arg(long)]
        waybar: bool,
        /// Print a copy-paste tmux status-right configuration snippet.
        #[arg(long)]
        tmux: bool,
        /// Print a copy-paste Starship custom prompt module snippet.
        #[arg(long)]
        starship: bool,
        /// Print a systemd user service unit for `pace-desktop`.
        #[arg(long)]
        systemd: bool,
        /// Overwrite an existing non-`pace` `statusLine` entry in `~/.claude/settings.json`.
        #[arg(long)]
        force: bool,
    },
    /// Check for or apply updates for standalone CLI installs.
    Update {
        /// Check whether a newer release is available without modifying binaries.
        #[arg(long)]
        check: bool,
        /// Target a specific release tag or version (e.g. v1.2.0) for standalone installs.
        #[arg(long)]
        version: Option<String>,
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

fn run_gui() -> Result<(), String> {
    if cfg!(target_os = "linux") {
        let display = std::env::var("DISPLAY").ok();
        let wayland = std::env::var("WAYLAND_DISPLAY").ok();
        if !has_linux_graphical_session(display.as_deref(), wayland.as_deref()) {
            return Err(
                "no graphical session detected (DISPLAY and WAYLAND_DISPLAY are unset); run `pace` or `pace tui` in this terminal instead"
                    .to_owned(),
            );
        }
    }

    let env_override = std::env::var("PACE_DESKTOP_BIN").ok();
    let current_exe = std::env::current_exe().ok();
    let path_var = std::env::var_os("PATH");
    let home_dir = RealFileSystem::from_env().home_dir().map(PathBuf::from);
    let target = resolve_desktop_launcher(
        env_override.as_deref(),
        current_exe.as_deref(),
        path_var.as_deref(),
        home_dir.as_deref(),
        std::env::consts::OS,
    )
    .ok_or_else(|| {
        "could not locate `pace-desktop`; install the desktop package from GitHub Releases or run `pace tui`"
            .to_owned()
    })?;

    match target {
        DesktopLaunchTarget::Executable(bin) => {
            ProcessCommand::new(&bin)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|err| format!("failed to launch `{}`: {err}", bin.display()))?;
        }
        DesktopLaunchTarget::MacOsOpenApp { app_name } => {
            ProcessCommand::new("open")
                .args(["-a", &app_name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|err| format!("failed to launch `{app_name}.app`: {err}"))?;
        }
    }
    Ok(())
}

fn configure_claude_statusline(force: bool) -> Result<(), String> {
    let fs_handle = RealFileSystem::from_env();
    let home = fs_handle
        .home_dir()
        .ok_or_else(|| "unable to resolve home directory".to_owned())?;
    let claude_dir = PathBuf::from(home).join(".claude");
    let target = claude_dir.join("settings.json");

    let existing = match fs::read_to_string(&target) {
        Ok(contents) => Some(contents),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(format!("failed to read `{}`: {err}", target.display())),
    };

    match merge_claude_statusline_settings(existing.as_deref(), CLAUDE_STATUSLINE_COMMAND, force)? {
        ClaudeSetupOutcome::AlreadyConfigured => {
            println!(
                "Claude Code statusLine hook already configured in {}",
                target.display()
            );
            Ok(())
        }
        ClaudeSetupOutcome::Conflict { existing_command } => Err(format!(
            "{} already defines statusLine ({existing_command}); re-run with `pace setup --claude --force` to overwrite",
            target.display()
        )),
        ClaudeSetupOutcome::Updated { settings_json } => {
            fs::create_dir_all(&claude_dir)
                .map_err(|err| format!("failed to create `{}`: {err}", claude_dir.display()))?;
            let mut tmp = NamedTempFile::new_in(&claude_dir).map_err(|err| err.to_string())?;
            tmp.write_all(settings_json.as_bytes())
                .map_err(|err| err.to_string())?;
            tmp.persist(&target).map_err(|err| err.error.to_string())?;
            println!(
                "Configured Claude Code statusLine hook in {}",
                target.display()
            );
            Ok(())
        }
    }
}

fn print_setup_overview() {
    let snapshot = probe_local_system_cached(0);
    println!("{}", render_doctor(&snapshot));
    println!(
        "\nNext steps:\n  \
         pace setup --claude     Wire Claude Code's statusLine hook (~/.claude/settings.json)\n  \
         pace setup --waybar     Print Waybar custom module snippet\n  \
         pace setup --tmux       Print tmux status-right snippet\n  \
         pace setup --starship   Print Starship custom prompt snippet\n  \
         pace setup --systemd    Print systemd user unit for the tray app\n  \
         pace tui                Open the interactive terminal dashboard\n  \
         pace gui                Launch the desktop tray app"
    );
}

fn run_status_command(
    format: OutputFormat,
    fresh: bool,
    fixture_dir: Option<&str>,
    now: u64,
) -> ExitCode {
    tracing::info!(?format, fresh, "running pace status");
    let snapshot = load_snapshot(fixture_dir, now, fresh);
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

fn run_sim_command(seed: u64, ticks: u64, step_secs: u64) -> ExitCode {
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

fn run_doctor_command(fixture_dir: Option<&str>, now: u64) -> ExitCode {
    tracing::info!("running pace doctor");
    let snapshot = load_snapshot(fixture_dir, now, true);
    println!("{}", render_doctor(&snapshot));
    if fixture_dir.is_none()
        && let Some(notice) =
            check_latest_release_cached(env!("CARGO_PKG_VERSION"), UPDATE_CHECK_TTL_SECS, 3)
    {
        println!(
            "\nUpdate available: v{} -> v{} ({})",
            notice.current_version, notice.latest_version, notice.channel_hint
        );
    }
    ExitCode::SUCCESS
}

enum SetupSnippetKind {
    Waybar,
    Tmux,
    Starship,
    Systemd,
}

fn run_setup_command(claude: bool, force: bool, snippets: &[SetupSnippetKind]) -> ExitCode {
    if !claude && snippets.is_empty() {
        print_setup_overview();
        return ExitCode::SUCCESS;
    }
    if claude && let Err(err) = configure_claude_statusline(force) {
        eprintln!("pace setup error: {err}");
        return ExitCode::FAILURE;
    }
    for kind in snippets {
        match kind {
            SetupSnippetKind::Waybar => {
                println!(
                    "# Waybar (~/.config/waybar/config.jsonc)\n{}",
                    waybar_snippet()
                );
            }
            SetupSnippetKind::Tmux => {
                println!("# tmux (~/.tmux.conf)\n{}", tmux_snippet());
            }
            SetupSnippetKind::Starship => {
                println!(
                    "# Starship (~/.config/starship.toml)\n{}",
                    starship_snippet()
                );
            }
            SetupSnippetKind::Systemd => {
                let unit = systemd_service_unit("/usr/bin/pace-desktop");
                println!("# systemd user unit (~/.config/systemd/user/pace.service)\n{unit}");
            }
        }
    }
    ExitCode::SUCCESS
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
        } => run_status_command(format, fresh, fixture_dir.as_deref(), now),
        Command::Doctor { fixture_dir, now } => run_doctor_command(fixture_dir.as_deref(), now),
        Command::Sim {
            seed,
            ticks,
            step_secs,
        } => run_sim_command(seed, ticks, step_secs),
        Command::Hook {
            hook: HookCommand::ClaudeStatusline,
        } => match run_claude_statusline_hook() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("pace hook error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Gui => match run_gui() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("pace gui error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Setup {
            claude,
            waybar,
            tmux,
            starship,
            systemd,
            force,
        } => {
            let mut snippets = Vec::new();
            if waybar {
                snippets.push(SetupSnippetKind::Waybar);
            }
            if tmux {
                snippets.push(SetupSnippetKind::Tmux);
            }
            if starship {
                snippets.push(SetupSnippetKind::Starship);
            }
            if systemd {
                snippets.push(SetupSnippetKind::Systemd);
            }
            run_setup_command(claude, force, &snippets)
        }
        Command::Update { check, version } => match run_update(check, version.as_deref()) {
            Ok(msg) => {
                println!("{msg}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("pace update error: {err}");
                ExitCode::FAILURE
            }
        },
    }
}
