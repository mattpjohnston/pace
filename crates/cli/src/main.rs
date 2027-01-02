use clap::{ColorChoice, CommandFactory as _, FromArgMatches as _, Parser, Subcommand};
use pace_cli::auth_cmd::{
    SecretInputError, execute_auth_delete, execute_auth_set, parse_auth_account,
    parse_auth_provider, parse_auth_region, read_secret_interactive_or_stdin, render_auth_list,
};
use pace_cli::setup::{
    DesktopLaunchTarget, has_linux_graphical_session, resolve_desktop_launcher,
    resolve_systemd_desktop_launcher, starship_snippet, systemd_service_unit, tmux_snippet,
    waybar_snippet,
};
use pace_cli::update_cmd::run_update;
use pace_cli::{
    ColorMode, FailOnCondition, OutputFormat, PREFLIGHT_TRIPPED_EXIT_CODE, SpendGroupBy,
    SpendOutputFormat, StatusPreflightPolicy, evaluate_status_preflight, render_budget_list,
    render_doctor, render_inspect, render_provider_test_result, render_providers_list,
    render_spend, render_status_with_color, supported_budget_provider_slugs_help,
    valid_provider_slugs_help,
};
use pace_core::Clock;
use pace_core::{
    BudgetConfig, BudgetPeriod, BudgetRule, DEFAULT_SPEND_WINDOW_DAYS, DashboardSnapshot,
    FileSystem, NonEmptyLabel, ProviderId, ProviderState, SimConfig, SpendSnapshot, VirtualClock,
    extract_observed_warning, run_simulation,
};
use pace_providers::budgets::{
    BUDGETS_FILE_NAME, BudgetsLoad, detect_known_accounts_for_provider, ensure_real_subdirs,
    load_budgets_from_dir, parse_budget_spec, save_budgets_to_dir, verify_real_subdirs_existing,
    with_budgets_lock,
};
use pace_providers::custom_plugins::{
    CUSTOM_PROVIDER_SCHEMA_VERSION, CustomProvidersListReport, PluginsConfigLoad,
    build_list_report, execute_custom_plugin, load_providers_config, parse_custom_provider_arg,
    providers_config_path,
};
use pace_providers::secret_store::{
    AuthIndex, AuthIndexLoad, DEFAULT_ACCOUNT_LABEL, OsSecretStore, load_auth_index_from_dir,
};
use pace_providers::setup::{
    CLAUDE_STATUSLINE_COMMAND, ClaudeHookInstallMode, ClaudeHookInstallResult,
    configure_claude_statusline_with_mode, decode_chain_hex,
};
use pace_providers::update::{UPDATE_CHECK_TTL_SECS, check_latest_release_cached};
use pace_providers::{
    RealCommandRunner, RealFileSystem, ScopedCommandRunner, SystemClock,
    load_local_retained_observation, load_retained_observation, probe_fixture_dir,
    probe_fixture_spend, probe_local_instant, probe_local_spend_cached,
    probe_local_system_ambient_with_refresh, probe_local_system_cached, probe_local_system_fresh,
    record_observation_in_cache, run_locked_background_refresh, spawn_detached_refresh_executable,
};
use std::fs;
use std::io::{IsTerminal, Read, Write as _};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Child;
use std::process::{Command as ProcessCommand, ExitCode, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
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
        /// Force a blocking live probe bypassing the local snapshot cache.
        #[arg(long)]
        fresh: bool,
        /// Exit with code 3 if any listed condition is active (repeatable or comma-separated).
        #[arg(long, value_enum, value_delimiter = ',')]
        fail_on: Vec<FailOnCondition>,
        /// Exit with code 3 if any active quota window reaches or exceeds this percentage (1..=100).
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
        max_used_pct: Option<u8>,
        /// Optional synthetic home directory for deterministic testing.
        #[arg(long)]
        fixture_dir: Option<String>,
        /// Deterministic UNIX timestamp used alongside `--fixture-dir`.
        #[arg(long, default_value_t = 1_765_000_000)]
        now: u64,
    },
    /// Summarize local-first daily token usage and API-equivalent spend across providers.
    #[command(visible_alias = "usage")]
    Spend {
        /// Rolling lookback window in days (1..=90).
        #[arg(long, default_value_t = DEFAULT_SPEND_WINDOW_DAYS, value_parser = clap::value_parser!(u16).range(1..=90))]
        days: u16,
        /// Output format (`text`, `json`, or `toon`). `--format toon` emits a compact projection containing all breakdown groups.
        #[arg(long, value_enum, default_value_t = SpendOutputFormat::Text)]
        format: SpendOutputFormat,
        /// Shorthand for `--format json` emitting the full structured `SpendSnapshot` JSON.
        #[arg(long, conflicts_with = "format")]
        json: bool,
        /// Breakdown dimension for text table output (`--format json` emits the full `SpendSnapshot`; `--format toon` emits a compact projection containing all breakdown groups).
        #[arg(long, value_enum, default_value_t = SpendGroupBy::Provider)]
        by: SpendGroupBy,
        /// Force a fresh external CLI stats probe (bypassing the 5-minute `OpenCode` cache).
        #[arg(long)]
        fresh: bool,
        /// Optional synthetic home directory for deterministic testing.
        #[arg(long)]
        fixture_dir: Option<String>,
        /// Deterministic UNIX timestamp used alongside `--fixture-dir`.
        #[arg(long, default_value_t = 1_765_000_000)]
        now: u64,
    },
    /// Inspect the current limiting warning, or a retained observation ID without probing live.
    Inspect {
        /// Optional opaque observation reference (`obs-...`). Reads retained local history without probing live when supplied.
        observation_id: Option<String>,
        /// Emit structured JSON (`ObservedWarning`).
        #[arg(long)]
        json: bool,
        /// Optional synthetic home directory for deterministic testing.
        #[arg(long)]
        fixture_dir: Option<String>,
        /// Deterministic UNIX timestamp used alongside `--fixture-dir`.
        #[arg(long, default_value_t = 1_765_000_000)]
        now: u64,
    },
    /// Inspect local provider detection paths and telemetry source health.
    Doctor {
        /// Emit structured JSON (`DashboardSnapshot`).
        #[arg(long)]
        json: bool,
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
    /// Configure local USD spend budget caps tracked against local session logs.
    Budget {
        #[command(subcommand)]
        budget: BudgetCommand,
    },
    /// Inspect and test opt-in custom local command plugins (`providers.toml`).
    Providers {
        #[command(subcommand)]
        providers: ProvidersCommand,
    },
    /// Manage opt-in API keys in the OS secret store (`openrouter`, `kimi`, `deepseek`).
    Auth {
        #[command(subcommand)]
        auth: AuthCommand,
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
        /// Preserve an existing Claude `statusLine` command by wrapping it with `pace hook claude-statusline --chain`.
        #[arg(long, conflicts_with = "force")]
        chain: bool,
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
    /// Internal detached background snapshot refresh for ambient CLI reads.
    #[command(name = "__refresh", hide = true)]
    Refresh,
}

#[derive(Debug, Subcommand)]
enum HookCommand {
    /// Read Claude Code `statusLine` JSON from stdin and cache its `rate_limits` locally.
    ClaudeStatusline {
        /// Optional existing `statusLine` shell command to invoke with the same stdin JSON and forward stdout.
        #[arg(long, conflicts_with = "chain_hex")]
        chain: Option<String>,
        /// Hex-encoded `statusLine` shell command (used on Windows for shell-agnostic transport).
        #[arg(long, conflicts_with = "chain")]
        chain_hex: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum AuthCommand {
    /// Store or replace an API key read from piped stdin or a hidden TTY prompt (never argv).
    Set {
        /// Provider slug (`openrouter`, `kimi`, `deepseek`).
        provider: String,
        /// Optional account slot label (defaults to `default`).
        #[arg(long, default_value = DEFAULT_ACCOUNT_LABEL)]
        account: String,
        /// Optional API region for `kimi` (`global` or `cn`).
        #[arg(long)]
        region: Option<String>,
        /// Rejected for mutating keyring commands so fixtures never alter host credentials.
        #[arg(long)]
        fixture_dir: Option<String>,
    },
    /// List configured non-secret API key slots from `auth-index.json`.
    List {
        /// Emit structured `AuthIndex` JSON.
        #[arg(long)]
        json: bool,
        /// Optional synthetic home directory for isolated testing (`<dir>/.config/pace`).
        #[arg(long)]
        fixture_dir: Option<String>,
    },
    /// Delete an API key from the OS secret store and clear matching local balance caches.
    Delete {
        /// Provider slug (`openrouter`, `kimi`, `deepseek`).
        provider: String,
        /// Account slot label to remove (defaults to `default`).
        #[arg(long, default_value = DEFAULT_ACCOUNT_LABEL)]
        account: String,
        /// Rejected for mutating keyring commands so fixtures never alter host credentials.
        #[arg(long)]
        fixture_dir: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum BudgetCommand {
    /// Add or replace a local spend budget rule (`<amount>/<day|month>`).
    Set {
        /// Canonical provider slug or neutral alias (e.g. `opencode`, `claude`, `codex`).
        provider: String,
        /// Strictly positive USD budget spec (`<amount>/<day|month>`, e.g. `10/day`, `$2.50/day`, `25/month`).
        spec: String,
        /// Optional exact account label scope.
        #[arg(long)]
        account: Option<String>,
        /// Optional synthetic home directory for isolated testing (`<dir>/.config/pace`).
        #[arg(long)]
        fixture_dir: Option<String>,
    },
    /// List configured local spend budget rules.
    List {
        /// Emit structured `BudgetConfig` JSON.
        #[arg(long)]
        json: bool,
        /// Optional synthetic home directory for isolated testing (`<dir>/.config/pace`).
        #[arg(long)]
        fixture_dir: Option<String>,
    },
    /// Remove matching local spend budget rule(s).
    Unset {
        /// Canonical provider slug or neutral alias.
        provider: String,
        /// Optional period filter (`day` or `month`).
        #[arg(long)]
        period: Option<String>,
        /// Optional exact account label scope.
        #[arg(long)]
        account: Option<String>,
        /// Optional synthetic home directory for isolated testing (`<dir>/.config/pace`).
        #[arg(long)]
        fixture_dir: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ProvidersCommand {
    /// List configured custom plugins from `providers.toml`.
    List {
        /// Emit structured JSON listing all configured entries.
        #[arg(long)]
        json: bool,
        /// Optional synthetic home directory for isolated testing (`<dir>/.config/pace`).
        #[arg(long)]
        fixture_dir: Option<String>,
    },
    /// Run a configured custom plugin once and validate its `pace_provider_v1` JSON output.
    Test {
        /// Custom provider slug (`my-proxy`) or wire ID (`custom:my-proxy`).
        id: String,
        /// Emit the resulting `ProviderSnapshot` as JSON.
        #[arg(long)]
        json: bool,
        /// Optional synthetic home directory for isolated testing (`<dir>/.config/pace`).
        #[arg(long)]
        fixture_dir: Option<String>,
        /// Deterministic UNIX timestamp used for evaluating reset countdowns.
        #[arg(long)]
        now: Option<u64>,
    },
}

fn spawn_current_pace_refresh() -> bool {
    std::env::current_exe().is_ok_and(|exe| spawn_detached_refresh_executable(&exe))
}

fn load_snapshot(fixture_dir: Option<&str>, now: u64, fresh: bool) -> DashboardSnapshot {
    fixture_dir.map_or_else(
        || {
            if fresh {
                probe_local_system_fresh()
            } else {
                probe_local_system_ambient_with_refresh(spawn_current_pace_refresh).snapshot
            }
        },
        |dir| probe_fixture_dir(dir, now),
    )
}

fn load_spend_snapshot(
    fixture_dir: Option<&str>,
    now: u64,
    days: u16,
    fresh: bool,
) -> SpendSnapshot {
    fixture_dir.map_or_else(
        || probe_local_spend_cached(days, fresh),
        |dir| probe_fixture_spend(dir, now, days),
    )
}

const MAX_HOOK_STDIN_BYTES: usize = 1_048_576;
const MAX_CHAIN_STDOUT_BYTES: usize = 64 * 1024;
const MAX_CHAIN_STDERR_BYTES: usize = 16 * 1024;
const CHAIN_TIMEOUT_MS: u64 = 5_000;
const CHAIN_PIPE_CHUNK_BYTES: usize = 8 * 1024;
const CHAIN_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

fn write_stdout_line(text: &str) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    match writeln!(out, "{text}").and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err),
    }
}

fn write_stderr_line(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{text}");
}

fn print_stdout_or_fail(context: &str, text: &str) -> ExitCode {
    match write_stdout_line(text) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            write_stderr_line(&format!("{context}: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn cache_claude_statusline_rate_limits(stdin_buf: &str) -> Result<(), String> {
    let fs_handle = RealFileSystem::from_env();
    let cache_root = fs_handle
        .cache_dir()
        .ok_or_else(|| "unable to resolve cache directory".to_owned())?;
    let out_dir = PathBuf::from(cache_root).join("pace");

    let cred_fingerprint = pace_providers::claude_pro::current_oauth_fingerprint(
        &fs_handle,
        &RealCommandRunner,
        cfg!(target_os = "macos"),
    );
    let updated = pace_providers::claude_pro::cache_claude_statusline_rate_limits_in_dir(
        stdin_buf,
        &out_dir,
        cred_fingerprint.as_deref(),
        SystemClock.now_unix_secs(),
    )?;
    if updated {
        tracing::info!(
            target = %out_dir.join("claude-statusline.json").display(),
            "wrote claude-statusline rate_limits cache"
        );
    }
    Ok(())
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChainShell {
    PosixSh(PathBuf),
    PowerShell(PathBuf),
    Cmd,
}

#[cfg(any(windows, test))]
fn is_truthy_env(val: Option<&str>) -> bool {
    val.map(str::trim).is_some_and(|v| {
        v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
    })
}

#[cfg(any(windows, test))]
fn token_file_name_lower(token: &str) -> String {
    let normalized = token.replace('\\', "/");
    normalized
        .rsplit('/')
        .next()
        .unwrap_or(&normalized)
        .to_ascii_lowercase()
}

#[cfg(any(windows, test))]
fn is_wsl_launcher(path: &Path) -> bool {
    let normalized = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let name = token_file_name_lower(&normalized);
    matches!(name.as_str(), "wsl" | "wsl.exe")
        || normalized.ends_with("/system32/bash.exe")
        || normalized.ends_with("/sysnative/bash.exe")
        || normalized.ends_with("/syswow64/bash.exe")
        || normalized.contains("/windowsapps/")
}

#[cfg(any(windows, test))]
fn is_valid_bash_executable(path: &Path) -> bool {
    let name = token_file_name_lower(&path.to_string_lossy());
    matches!(name.as_str(), "bash" | "bash.exe" | "sh" | "sh.exe") && !is_wsl_launcher(path)
}

#[cfg(any(windows, test))]
fn is_git_for_windows_bash(path: &Path) -> bool {
    if !is_valid_bash_executable(path) {
        return false;
    }
    let normalized = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    normalized.ends_with("/git/bin/bash.exe") || normalized.ends_with("/git/usr/bin/bash.exe")
}

#[cfg(any(windows, test))]
#[derive(Clone)]
struct WindowsShellEnv<'a> {
    use_powershell_tool: Option<&'a str>,
    git_bash_path: Option<&'a str>,
    local_app_data: Option<&'a str>,
    msystem: Option<&'a str>,
    shlvl: Option<&'a str>,
    bash_env: Option<&'a str>,
    shell_env: Option<&'a str>,
    path_bashes: Vec<PathBuf>,
    path_pwsh: Option<PathBuf>,
    path_powershell: Option<PathBuf>,
}

#[cfg(any(windows, test))]
fn non_empty_str(v: Option<&str>) -> Option<&str> {
    v.map(str::trim).filter(|s| !s.is_empty())
}

#[cfg(any(windows, test))]
fn find_git_bash<F>(env: &WindowsShellEnv<'_>, resolve_file: &F) -> Option<PathBuf>
where
    F: Fn(&Path) -> Option<PathBuf>,
{
    if let Some(raw) = non_empty_str(env.git_bash_path) {
        let path = PathBuf::from(raw);
        if is_valid_bash_executable(&path)
            && let Some(resolved) = resolve_file(&path)
            && is_valid_bash_executable(&resolved)
        {
            return Some(resolved);
        }
    }
    for standard in [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\bash.exe",
        r"C:\Program Files (x86)\Git\usr\bin\bash.exe",
    ] {
        let path = PathBuf::from(standard);
        if let Some(resolved) = resolve_file(&path)
            && is_git_for_windows_bash(&resolved)
        {
            return Some(resolved);
        }
    }
    if let Some(local_app) = non_empty_str(env.local_app_data) {
        for rel in [
            r"Programs\Git\bin\bash.exe",
            r"Programs\Git\usr\bin\bash.exe",
        ] {
            let path = PathBuf::from(format!(r"{local_app}\{rel}"));
            if let Some(resolved) = resolve_file(&path)
                && is_git_for_windows_bash(&resolved)
            {
                return Some(resolved);
            }
        }
    }
    for cand in [env.bash_env, env.shell_env] {
        if let Some(raw) = non_empty_str(cand) {
            let path = PathBuf::from(raw);
            if is_git_for_windows_bash(&path)
                && let Some(resolved) = resolve_file(&path)
                && is_git_for_windows_bash(&resolved)
            {
                return Some(resolved);
            }
        }
    }
    env.path_bashes.iter().find_map(|p| {
        if !is_git_for_windows_bash(p) {
            return None;
        }
        let resolved = resolve_file(p)?;
        is_git_for_windows_bash(&resolved).then_some(resolved)
    })
}

#[cfg(any(windows, test))]
fn resolve_windows_chain_shell_with<F>(env: &WindowsShellEnv<'_>, resolve_file: F) -> ChainShell
where
    F: Fn(&Path) -> Option<PathBuf>,
{
    let find_bash = || find_git_bash(env, &resolve_file);
    let find_ps = || {
        if let Some(ref p) = env.path_pwsh {
            return Some(p.clone());
        }
        if let Some(ref p) = env.path_powershell {
            return Some(p.clone());
        }
        let sys_ps = PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
        resolve_file(&sys_ps)
    };

    if is_truthy_env(env.use_powershell_tool)
        && let Some(ps) = find_ps()
    {
        return ChainShell::PowerShell(ps);
    }
    if (non_empty_str(env.msystem).is_some()
        || non_empty_str(env.shlvl).is_some()
        || non_empty_str(env.git_bash_path).is_some())
        && let Some(bash) = find_bash()
    {
        return ChainShell::PosixSh(bash);
    }
    if let Some(bash) = find_bash() {
        return ChainShell::PosixSh(bash);
    }
    if let Some(ps) = find_ps() {
        return ChainShell::PowerShell(ps);
    }
    ChainShell::Cmd
}

#[cfg(any(windows, test))]
fn format_cmd_c_raw_arg(chain_cmd: &str) -> String {
    format!("\"{chain_cmd}\"")
}

#[cfg(windows)]
fn find_exes_on_path(name: &str) -> Vec<PathBuf> {
    let Some(path_var) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            found.push(candidate);
        }
    }
    found
}

fn build_chained_shell_command(chain_cmd: &str) -> ProcessCommand {
    #[cfg(windows)]
    {
        let use_ps = std::env::var("CLAUDE_CODE_USE_POWERSHELL_TOOL").ok();
        let git_bash = std::env::var("CLAUDE_CODE_GIT_BASH_PATH").ok();
        let local_app = std::env::var("LOCALAPPDATA").ok();
        let msystem = std::env::var("MSYSTEM").ok();
        let shlvl = std::env::var("SHLVL").ok();
        let bash_env = std::env::var("BASH").ok();
        let shell_env = std::env::var("SHELL").ok();
        let env = WindowsShellEnv {
            use_powershell_tool: use_ps.as_deref(),
            git_bash_path: git_bash.as_deref(),
            local_app_data: local_app.as_deref(),
            msystem: msystem.as_deref(),
            shlvl: shlvl.as_deref(),
            bash_env: bash_env.as_deref(),
            shell_env: shell_env.as_deref(),
            path_bashes: find_exes_on_path("bash.exe"),
            path_pwsh: find_exes_on_path("pwsh.exe").into_iter().next(),
            path_powershell: find_exes_on_path("powershell.exe").into_iter().next(),
        };
        let resolve_real = |p: &Path| {
            let canonical = fs::canonicalize(p).ok()?;
            canonical.is_file().then_some(canonical)
        };
        match resolve_windows_chain_shell_with(&env, resolve_real) {
            ChainShell::PosixSh(bash) => {
                let mut cmd = ProcessCommand::new(bash);
                cmd.args(["-c", chain_cmd]);
                cmd
            }
            ChainShell::PowerShell(ps) => {
                let mut cmd = ProcessCommand::new(ps);
                cmd.args(["-NoProfile", "-Command", chain_cmd]);
                cmd
            }
            ChainShell::Cmd => {
                use std::os::windows::process::CommandExt as _;
                let mut cmd = ProcessCommand::new("cmd");
                cmd.args(["/S", "/C"])
                    .raw_arg(format_cmd_c_raw_arg(chain_cmd));
                cmd
            }
        }
    }
    #[cfg(not(windows))]
    {
        let mut cmd = ProcessCommand::new("sh");
        cmd.args(["-c", chain_cmd]);
        cmd
    }
}

#[cfg(unix)]
fn wait_for_cleanup_child(mut child: Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                if matches!(child.try_wait(), Ok(None)) {
                    drop(std::thread::spawn(move || {
                        let _ = child.wait();
                    }));
                }
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[cfg(unix)]
struct ChainedChild {
    child: Child,
    pid: u32,
}

#[cfg(unix)]
impl ChainedChild {
    fn spawn(mut cmd: ProcessCommand) -> Result<Self, String> {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
        let child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn chained statusLine command: {err}"))?;
        let pid = child.id();
        Ok(Self { child, pid })
    }

    const fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.stdin.take()
    }

    const fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout.take()
    }

    const fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.stderr.take()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn kill_tree(&mut self) {
        let group_target = format!("-{}", self.pid);
        let kill_bin = if Path::new("/bin/kill").exists() {
            "/bin/kill"
        } else {
            "kill"
        };
        if let Ok(helper) = ProcessCommand::new(kill_bin)
            .args(["-s", "KILL", "--", &group_target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            wait_for_cleanup_child(helper, CHAIN_CLEANUP_TIMEOUT);
        }
        let _ = self.child.kill();
        let wait_deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < wait_deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(windows)]
struct ChainedChild {
    child: Box<dyn process_wrap::std::ChildWrapper>,
}

#[cfg(windows)]
impl ChainedChild {
    fn spawn(cmd: ProcessCommand) -> Result<Self, String> {
        use process_wrap::std::{CommandWrap, JobObject, KillOnDrop};
        let mut wrap = CommandWrap::from(cmd);
        wrap.wrap(JobObject);
        wrap.wrap(KillOnDrop);
        let child = wrap
            .spawn()
            .map_err(|err| format!("failed to spawn chained statusLine command: {err}"))?;
        Ok(Self { child })
    }

    fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.stdin().take()
    }

    fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout().take()
    }

    fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.stderr().take()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn kill_tree(&mut self) {
        let _ = self.child.start_kill();
        let wait_deadline = Instant::now() + CHAIN_CLEANUP_TIMEOUT;
        while Instant::now() < wait_deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

enum PipeEvent {
    Chunk(Vec<u8>),
    Overflow,
}

fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    max_bytes: usize,
) -> mpsc::Receiver<PipeEvent> {
    let (tx, rx) = mpsc::channel();
    let Some(mut reader) = pipe else {
        return rx;
    };
    drop(std::thread::spawn(move || {
        let mut scratch = vec![0_u8; CHAIN_PIPE_CHUNK_BYTES];
        let mut total = 0_usize;
        let mut overflowed = false;
        loop {
            match reader.read(&mut scratch) {
                Ok(0) => break,
                Ok(n) => {
                    if !overflowed {
                        if total.saturating_add(n) > max_bytes {
                            overflowed = true;
                            if tx.send(PipeEvent::Overflow).is_err() {
                                break;
                            }
                        } else {
                            total += n;
                            if tx.send(PipeEvent::Chunk(scratch[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }));
    rx
}

struct CapturedPipe {
    bytes: Vec<u8>,
    overflowed: bool,
    timed_out: bool,
}

fn drain_pipe_until(rx: &mpsc::Receiver<PipeEvent>, deadline: Instant) -> CapturedPipe {
    let mut bytes = Vec::new();
    let mut overflowed = false;
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        let recv = if wait.is_zero() {
            match rx.try_recv() {
                Ok(ev) => Ok(ev),
                Err(mpsc::TryRecvError::Disconnected) => Err(mpsc::RecvTimeoutError::Disconnected),
                Err(mpsc::TryRecvError::Empty) => Err(mpsc::RecvTimeoutError::Timeout),
            }
        } else {
            rx.recv_timeout(wait)
        };
        match recv {
            Ok(PipeEvent::Chunk(chunk)) => bytes.extend_from_slice(&chunk),
            Ok(PipeEvent::Overflow) => overflowed = true,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return CapturedPipe {
                    bytes,
                    overflowed,
                    timed_out: false,
                };
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return CapturedPipe {
                    bytes,
                    overflowed,
                    timed_out: true,
                };
            }
        }
    }
}

struct ChainedRunResult {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_overflowed: bool,
}

fn run_chained_statusline_with_timeout(
    chain_cmd: &str,
    stdin_bytes: &[u8],
    timeout: Duration,
) -> Result<ChainedRunResult, String> {
    let mut cmd = build_chained_shell_command(chain_cmd);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = ChainedChild::spawn(cmd)?;

    let payload = stdin_bytes.to_vec();
    if let Some(mut stdin) = child.take_stdin() {
        drop(std::thread::spawn(move || {
            let _ = stdin.write_all(&payload);
            let _ = stdin.flush();
        }));
    }

    let stdout_rx = spawn_bounded_pipe_reader(child.take_stdout(), MAX_CHAIN_STDOUT_BYTES);
    let stderr_rx = spawn_bounded_pipe_reader(child.take_stderr(), MAX_CHAIN_STDERR_BYTES);

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                child.kill_tree();
                return Err(format!(
                    "chained statusLine command timed out after {}ms",
                    timeout.as_millis()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(err) => {
                child.kill_tree();
                return Err(format!("failed waiting on chained statusLine: {err}"));
            }
        }
    };

    let stdout_cap = drain_pipe_until(&stdout_rx, deadline);
    if stdout_cap.timed_out {
        child.kill_tree();
        return Err(format!(
            "chained statusLine command timed out after {}ms",
            timeout.as_millis()
        ));
    }
    let stderr_cap = drain_pipe_until(&stderr_rx, deadline);
    if stderr_cap.timed_out {
        child.kill_tree();
        return Err(format!(
            "chained statusLine command timed out after {}ms",
            timeout.as_millis()
        ));
    }

    Ok(ChainedRunResult {
        status,
        stdout: stdout_cap.bytes,
        stderr: stderr_cap.bytes,
        stdout_overflowed: stdout_cap.overflowed,
    })
}

fn exit_code_from_status(status: ExitStatus) -> ExitCode {
    let raw = status.code().unwrap_or(1);
    let clamped = u8::try_from(raw.clamp(1, 255)).unwrap_or(1);
    ExitCode::from(clamped)
}

fn forward_chained_statusline_command(
    chain_cmd: &str,
    stdin_bytes: &[u8],
) -> Result<ExitCode, String> {
    let run = run_chained_statusline_with_timeout(
        chain_cmd,
        stdin_bytes,
        Duration::from_millis(CHAIN_TIMEOUT_MS),
    )?;
    if !run.stderr.is_empty() {
        let mut err_out = std::io::stderr().lock();
        let _ = err_out.write_all(&run.stderr);
        let _ = err_out.flush();
    }
    if !run.status.success() {
        return Ok(exit_code_from_status(run.status));
    }
    if run.stdout_overflowed {
        return Err(format!(
            "chained statusLine output exceeded {MAX_CHAIN_STDOUT_BYTES} byte limit"
        ));
    }
    if !run.stdout.is_empty() {
        let mut out = std::io::stdout().lock();
        if let Err(err) = out.write_all(&run.stdout).and_then(|()| out.flush())
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(err.to_string());
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn resolve_hook_chain_command(
    chain: Option<&str>,
    chain_hex: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(raw_hex) = chain_hex {
        return decode_chain_hex(raw_hex.trim()).map(Some);
    }
    if let Some(raw_chain) = chain {
        let trimmed = raw_chain.trim();
        if trimmed.is_empty() {
            return Err("`--chain` command must not be empty".to_owned());
        }
        return Ok(Some(trimmed.to_owned()));
    }
    Ok(None)
}

fn run_claude_statusline_hook(
    chain: Option<&str>,
    chain_hex: Option<&str>,
) -> Result<ExitCode, String> {
    let chain_cmd = resolve_hook_chain_command(chain, chain_hex)?;

    let mut stdin_bytes = Vec::new();
    let limit = u64::try_from(MAX_HOOK_STDIN_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    std::io::stdin()
        .take(limit)
        .read_to_end(&mut stdin_bytes)
        .map_err(|err| err.to_string())?;
    if stdin_bytes.len() > MAX_HOOK_STDIN_BYTES {
        return Err(format!(
            "statusLine stdin payload exceeded {MAX_HOOK_STDIN_BYTES} byte limit"
        ));
    }

    match std::str::from_utf8(&stdin_bytes)
        .map_err(|err| format!("statusLine stdin is not valid UTF-8: {err}"))
        .and_then(cache_claude_statusline_rate_limits)
    {
        Ok(()) => {}
        Err(err) if chain_cmd.is_some() => {
            tracing::warn!(reason = %err, "skipping claude-statusline cache write before chained command");
        }
        Err(err) => return Err(err),
    }

    if let Some(cmd) = chain_cmd.as_deref() {
        return forward_chained_statusline_command(cmd, &stdin_bytes);
    }
    Ok(ExitCode::SUCCESS)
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

fn configure_claude_statusline(mode: ClaudeHookInstallMode) -> Result<(), String> {
    let fs_handle = RealFileSystem::from_env();
    let home = fs_handle
        .home_dir()
        .ok_or_else(|| "unable to resolve home directory".to_owned())?;
    match configure_claude_statusline_with_mode(Path::new(home), CLAUDE_STATUSLINE_COMMAND, mode)? {
        ClaudeHookInstallResult::AlreadyConfigured { path } => {
            write_stdout_line(&format!(
                "Claude Code statusLine hook already configured in {}",
                path.display()
            ))
            .map_err(|err| err.to_string())?;
            Ok(())
        }
        ClaudeHookInstallResult::Conflict {
            path,
            existing_command,
        } => Err(format!(
            "{} already defines statusLine ({existing_command}); re-run with `pace setup --claude --chain` to keep it alongside pace, or `--force` to overwrite",
            path.display()
        )),
        ClaudeHookInstallResult::Updated { path } => {
            let verb = if mode == ClaudeHookInstallMode::Chain {
                "Chained"
            } else {
                "Configured"
            };
            write_stdout_line(&format!(
                "{verb} Claude Code statusLine hook in {}",
                path.display()
            ))
            .map_err(|err| err.to_string())?;
            Ok(())
        }
    }
}

fn print_setup_overview() -> ExitCode {
    let snapshot = probe_local_system_fresh();
    if let Err(err) = write_stdout_line(&render_doctor(&snapshot)) {
        write_stderr_line(&format!("pace setup error: {err}"));
        return ExitCode::FAILURE;
    }
    print_stdout_or_fail(
        "pace setup error",
        "\nNext steps:\n  \
         pace setup --claude     Wire Claude Code's statusLine hook (~/.claude/settings.json)\n  \
         pace setup --waybar     Print Waybar custom module snippet\n  \
         pace setup --tmux       Print tmux status-right snippet\n  \
         pace setup --starship   Print Starship custom prompt snippet\n  \
         pace setup --systemd    Print systemd user unit for the tray app\n  \
         pace tui                Open the interactive terminal dashboard\n  \
         pace gui                Launch the desktop tray app",
    )
}

fn run_status_command(
    format: OutputFormat,
    fresh: bool,
    preflight: &StatusPreflightPolicy,
    fixture_dir: Option<&str>,
    now: u64,
    color_mode: ColorMode,
) -> ExitCode {
    tracing::info!(?format, fresh, "running pace status");
    let snapshot = load_snapshot(fixture_dir, now, fresh);
    tracing::info!(
        active = snapshot.active_count,
        degraded = snapshot.degraded_count,
        total = snapshot.total_providers,
        "snapshot ready"
    );
    match render_status_with_color(&snapshot, format, color_mode) {
        Ok(out) => {
            if let Err(err) = write_stdout_line(&out) {
                write_stderr_line(&format!("pace status error: {err}"));
                return ExitCode::FAILURE;
            }
            evaluate_status_preflight(&snapshot, preflight).map_or(ExitCode::SUCCESS, |reason| {
                tracing::info!(?reason, "pace status preflight condition tripped");
                ExitCode::from(PREFLIGHT_TRIPPED_EXIT_CODE)
            })
        }
        Err(err) => {
            write_stderr_line(&format!("pace status error: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn run_spend_command(
    days: u16,
    format: SpendOutputFormat,
    by: SpendGroupBy,
    fresh: bool,
    fixture_dir: Option<&str>,
    now: u64,
) -> ExitCode {
    tracing::info!(days, ?format, ?by, fresh, "running pace spend");
    let snapshot = load_spend_snapshot(fixture_dir, now, days, fresh);
    match render_spend(&snapshot, by, format) {
        Ok(out) => print_stdout_or_fail("pace spend error", &out),
        Err(err) => {
            write_stderr_line(&format!("pace spend error: {err}"));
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
        Ok(report) => print_stdout_or_fail(
            "pace sim error",
            &format!(
                "sim ok: seed={} ticks={} resets={} burning_hot={} exhausted={} active={}/{}",
                report.seed,
                report.ticks,
                report.resets_observed,
                report.burning_hot_events,
                report.exhausted_events,
                report.final_snapshot.active_count,
                report.final_snapshot.total_providers
            ),
        ),
        Err(err) => {
            write_stderr_line(&err.to_string());
            ExitCode::FAILURE
        }
    }
}

fn run_inspect_command(
    observation_id: Option<&str>,
    json: bool,
    fixture_dir: Option<&str>,
    now: u64,
) -> ExitCode {
    let warning = if let Some(id) = observation_id {
        let found = fixture_dir.map_or_else(
            || load_local_retained_observation(id),
            |dir| {
                let fs = RealFileSystem::with_home(dir);
                load_retained_observation(&fs, id)
            },
        );
        let Some(obs) = found else {
            write_stderr_line(&format!(
                "pace inspect: observation `{id}` not found in local retained observations"
            ));
            return ExitCode::FAILURE;
        };
        obs
    } else {
        let snapshot = load_snapshot(fixture_dir, now, false);
        if let Some(dir) = fixture_dir {
            let fs = RealFileSystem::with_home(dir);
            if let Some(cache) = fs.cache_dir() {
                record_observation_in_cache(Path::new(&cache), &snapshot);
            }
        }
        let Some(obs) = extract_observed_warning(&snapshot) else {
            let empty = if json {
                "null"
            } else {
                "No active warning observation available."
            };
            return print_stdout_or_fail("pace inspect error", empty);
        };
        obs
    };

    // Read wall clock after any live probe so freshness checks reflect completion time.
    let ref_now = if fixture_dir.is_some() {
        now
    } else {
        SystemClock.now_unix_secs()
    };
    match render_inspect(&warning, ref_now, json) {
        Ok(out) => print_stdout_or_fail("pace inspect error", &out),
        Err(err) => {
            write_stderr_line(&format!("pace inspect error: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn run_doctor_command(json: bool, fixture_dir: Option<&str>, now: u64) -> ExitCode {
    tracing::info!("running pace doctor");
    let snapshot = load_snapshot(fixture_dir, now, true);
    if json {
        return match serde_json::to_string_pretty(&snapshot) {
            Ok(out) => print_stdout_or_fail("pace doctor error", &out),
            Err(err) => {
                write_stderr_line(&format!("pace doctor error: {err}"));
                ExitCode::FAILURE
            }
        };
    }
    if let Err(err) = write_stdout_line(&render_doctor(&snapshot)) {
        write_stderr_line(&format!("pace doctor error: {err}"));
        return ExitCode::FAILURE;
    }
    if fixture_dir.is_none()
        && let Some(notice) =
            check_latest_release_cached(env!("CARGO_PKG_VERSION"), UPDATE_CHECK_TTL_SECS, 3)
    {
        return print_stdout_or_fail(
            "pace doctor error",
            &format!(
                "\nUpdate available: v{} -> v{} ({})",
                notice.current_version, notice.latest_version, notice.channel_hint
            ),
        );
    }
    ExitCode::SUCCESS
}

struct BudgetDirTarget {
    base: PathBuf,
    subdirs: Vec<String>,
}

impl BudgetDirTarget {
    fn from_root(home: Option<&str>, root: &str, leaf: &str) -> Self {
        let root_path = Path::new(root);
        if let Some(h) = home
            && let Ok(rel) = root_path.strip_prefix(Path::new(h))
        {
            let mut subdirs: Vec<String> = rel
                .components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect();
            subdirs.push(leaf.to_owned());
            return Self {
                base: PathBuf::from(h),
                subdirs,
            };
        }
        Self {
            base: root_path.to_path_buf(),
            subdirs: vec![leaf.to_owned()],
        }
    }

    fn subdir_refs(&self) -> Vec<&str> {
        self.subdirs.iter().map(String::as_str).collect()
    }
}

fn resolve_budget_targets(
    fixture_dir: Option<&str>,
) -> Result<(BudgetDirTarget, Option<BudgetDirTarget>), String> {
    if let Some(dir) = fixture_dir {
        let base = PathBuf::from(dir);
        return Ok((
            BudgetDirTarget {
                base: base.clone(),
                subdirs: vec![".config".to_owned(), "pace".to_owned()],
            },
            Some(BudgetDirTarget {
                base,
                subdirs: vec![".cache".to_owned(), "pace".to_owned()],
            }),
        ));
    }
    let fs_handle = RealFileSystem::from_env();
    let config_root = fs_handle
        .config_dir()
        .ok_or_else(|| "unable to resolve config directory".to_owned())?;
    let home = fs_handle.home_dir();
    let config_target = BudgetDirTarget::from_root(home, &config_root, "pace");
    let cache_target = fs_handle
        .cache_dir()
        .map(|cache_root| BudgetDirTarget::from_root(home, &cache_root, "pace"));
    Ok((config_target, cache_target))
}

fn budget_scope_display(account_label: Option<&NonEmptyLabel>) -> &str {
    account_label.map_or("all accounts", NonEmptyLabel::as_str)
}

fn parse_budget_provider(raw: &str) -> Result<ProviderId, String> {
    ProviderId::from_cli_slug_or_alias(raw).ok_or_else(|| {
        format!(
            "unknown provider `{raw}` (valid: {})",
            valid_provider_slugs_help()
        )
    })
}

fn parse_budget_account(raw: Option<&str>) -> Result<Option<NonEmptyLabel>, String> {
    raw.map(|label| {
        NonEmptyLabel::new(label).map_err(|_| "account label must not be empty".to_owned())
    })
    .transpose()
}

fn verify_cache_target(cache_target: Option<&BudgetDirTarget>) -> Result<Option<PathBuf>, String> {
    let Some(target) = cache_target else {
        return Ok(None);
    };
    let refs = target.subdir_refs();
    verify_real_subdirs_existing(&target.base, &refs)
}

fn invalidate_snapshot_cache(cache_target: Option<&BudgetDirTarget>) -> Result<(), String> {
    let Some(pace_dir) = verify_cache_target(cache_target)? else {
        return Ok(());
    };
    let snap = pace_dir.join("last-snapshot.json");
    match fs::remove_file(&snap) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("failed to invalidate {}: {err}", snap.display())),
    }
}

fn load_editable_budgets_in_dir(pace_dir: &Path) -> Result<BudgetConfig, String> {
    match load_budgets_from_dir(pace_dir) {
        BudgetsLoad::Missing => Ok(BudgetConfig::default()),
        BudgetsLoad::Loaded(cfg) => Ok(cfg),
        BudgetsLoad::Corrupt(err) => Err(format!(
            "cannot modify corrupt {}: {err}",
            pace_dir.join(BUDGETS_FILE_NAME).display()
        )),
    }
}

fn warn_if_budget_account_unmatched(
    provider_id: ProviderId,
    account_label: &NonEmptyLabel,
    known: &[String],
) {
    if known.iter().any(|k| k == account_label.as_str()) {
        return;
    }
    let slug = provider_id.cli_slug();
    if known.is_empty() {
        write_stderr_line(&format!(
            "pace budget warning: no labeled `{slug}` account is currently detected matching `{account_label}`; omit `--account` to apply to all `{slug}` accounts"
        ));
    } else {
        write_stderr_line(&format!(
            "pace budget warning: no detected `{slug}` account matches `{account_label}` (detected: {}); rule saved but will not apply until a matching account is detected",
            known.join(", ")
        ));
    }
}

fn run_budget_set_command(
    provider_raw: &str,
    spec_raw: &str,
    account_raw: Option<&str>,
    fixture_dir: Option<&str>,
) -> ExitCode {
    let provider_id = match parse_budget_provider(provider_raw) {
        Ok(id) => id,
        Err(err) => {
            write_stderr_line(&format!("pace budget: {err}"));
            return ExitCode::from(2);
        }
    };
    if !provider_id.capabilities().supports_local_budget {
        write_stderr_line(&format!(
            "pace budget: local budgets are not yet supported for `{}` (supported: {})",
            provider_id.cli_slug(),
            supported_budget_provider_slugs_help()
        ));
        return ExitCode::from(2);
    }
    let (limit_usd, period) = match parse_budget_spec(spec_raw) {
        Ok(parsed) => parsed,
        Err(err) => {
            write_stderr_line(&format!("pace budget: {err}"));
            return ExitCode::from(2);
        }
    };
    let account_label = match parse_budget_account(account_raw) {
        Ok(label) => label,
        Err(err) => {
            write_stderr_line(&format!("pace budget: {err}"));
            return ExitCode::from(2);
        }
    };
    let rule = match BudgetRule::new(provider_id, account_label, period, limit_usd) {
        Ok(rule) => rule,
        Err(err) => {
            write_stderr_line(&format!("pace budget: {err}"));
            return ExitCode::from(2);
        }
    };

    // Collect known labels before invalidating `last-snapshot.json` so cached accounts inform warnings.
    let known_accounts = rule.account_label.as_ref().map(|_| {
        let fs_handle =
            fixture_dir.map_or_else(RealFileSystem::from_env, RealFileSystem::with_home);
        detect_known_accounts_for_provider(&fs_handle, rule.provider_id)
    });

    let result = (|| -> Result<PathBuf, String> {
        let (config_target, cache_target) = resolve_budget_targets(fixture_dir)?;
        let _ = verify_cache_target(cache_target.as_ref())?;
        let config_refs = config_target.subdir_refs();
        let pace_dir = ensure_real_subdirs(&config_target.base, &config_refs)?;
        let config_root = pace_dir
            .parent()
            .ok_or_else(|| "invalid budget config directory".to_owned())?;
        with_budgets_lock(&pace_dir, || {
            let mut config = load_editable_budgets_in_dir(&pace_dir)?;
            config.upsert(rule.clone()).map_err(str::to_owned)?;
            let path = save_budgets_to_dir(config_root, &config)?;
            invalidate_snapshot_cache(cache_target.as_ref())?;
            Ok(path)
        })
    })();
    match result {
        Ok(path) => {
            if let (Some(acct), Some(known)) =
                (rule.account_label.as_ref(), known_accounts.as_deref())
            {
                warn_if_budget_account_unmatched(rule.provider_id, acct, known);
            }
            let scope = budget_scope_display(rule.account_label.as_ref());
            print_stdout_or_fail(
                "pace budget error",
                &format!(
                    "Set {} ({scope}) {} budget to {} in {}",
                    rule.provider_id.cli_slug(),
                    rule.period.slug(),
                    pace_tui::format::format_usd_budget_limit(rule.limit_usd),
                    path.display()
                ),
            )
        }
        Err(err) => {
            write_stderr_line(&format!("pace budget error: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn run_budget_list_command(json: bool, fixture_dir: Option<&str>) -> ExitCode {
    let result = (|| -> Result<String, String> {
        let (config_target, _) = resolve_budget_targets(fixture_dir)?;
        let config_refs = config_target.subdir_refs();
        let config = match verify_real_subdirs_existing(&config_target.base, &config_refs)? {
            None => BudgetConfig::default(),
            Some(pace_dir) => match load_budgets_from_dir(&pace_dir) {
                BudgetsLoad::Missing => BudgetConfig::default(),
                BudgetsLoad::Loaded(cfg) => cfg,
                BudgetsLoad::Corrupt(err) => return Err(err),
            },
        };
        render_budget_list(&config, json).map_err(|err| err.to_string())
    })();
    match result {
        Ok(out) => print_stdout_or_fail("pace budget error", &out),
        Err(err) => {
            write_stderr_line(&format!("pace budget error: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn run_budget_unset_command(
    provider_raw: &str,
    period_raw: Option<&str>,
    account_raw: Option<&str>,
    fixture_dir: Option<&str>,
) -> ExitCode {
    let provider_id = match parse_budget_provider(provider_raw) {
        Ok(id) => id,
        Err(err) => {
            write_stderr_line(&format!("pace budget: {err}"));
            return ExitCode::from(2);
        }
    };
    let period_filter = match period_raw {
        Some(raw) => {
            if let Some(period) = BudgetPeriod::parse_str(raw) {
                Some(period)
            } else {
                write_stderr_line(&format!(
                    "pace budget: invalid budget period `{raw}` (expected day|daily|d or month|monthly|mo|m)"
                ));
                return ExitCode::from(2);
            }
        }
        None => None,
    };
    let account_label = match parse_budget_account(account_raw) {
        Ok(label) => label,
        Err(err) => {
            write_stderr_line(&format!("pace budget: {err}"));
            return ExitCode::from(2);
        }
    };
    let scope = budget_scope_display(account_label.as_ref());

    let result = (|| -> Result<usize, String> {
        let (config_target, cache_target) = resolve_budget_targets(fixture_dir)?;
        let _ = verify_cache_target(cache_target.as_ref())?;
        let config_refs = config_target.subdir_refs();
        let Some(pace_dir) = verify_real_subdirs_existing(&config_target.base, &config_refs)?
        else {
            return Ok(0);
        };
        let config_root = pace_dir
            .parent()
            .ok_or_else(|| "invalid budget config directory".to_owned())?;
        with_budgets_lock(&pace_dir, || {
            let mut config = load_editable_budgets_in_dir(&pace_dir)?;
            let removed = config.remove(
                provider_id,
                account_label.as_ref().map(NonEmptyLabel::as_str),
                period_filter,
            );
            if removed == 0 {
                return Ok(0);
            }
            save_budgets_to_dir(config_root, &config)?;
            invalidate_snapshot_cache(cache_target.as_ref())?;
            Ok(removed)
        })
    })();
    match result {
        Ok(0) => print_stdout_or_fail(
            "pace budget error",
            &format!(
                "No matching budget rule found for {} ({scope}).",
                provider_id.cli_slug()
            ),
        ),
        Ok(removed) => {
            let noun = if removed == 1 { "rule" } else { "rules" };
            print_stdout_or_fail(
                "pace budget error",
                &format!(
                    "Removed {removed} budget {noun} for {} ({scope}).",
                    provider_id.cli_slug()
                ),
            )
        }
        Err(err) => {
            write_stderr_line(&format!("pace budget error: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn run_providers_list_command(json: bool, fixture_dir: Option<&str>) -> ExitCode {
    let fs_handle = fixture_dir.map_or_else(RealFileSystem::from_env, RealFileSystem::with_home);
    let report = match load_providers_config(&fs_handle) {
        PluginsConfigLoad::Missing => {
            let path = fs_handle.config_dir().map_or_else(
                || "providers.toml".to_owned(),
                |dir| {
                    providers_config_path(Path::new(&dir))
                        .to_string_lossy()
                        .into_owned()
                },
            );
            CustomProvidersListReport {
                schema_version: CUSTOM_PROVIDER_SCHEMA_VERSION,
                config_path: path,
                providers: Vec::new(),
            }
        }
        PluginsConfigLoad::Loaded(cfg) => build_list_report(&cfg),
        PluginsConfigLoad::Error { reason, .. } => {
            write_stderr_line(&format!("pace providers error: {reason}"));
            return ExitCode::FAILURE;
        }
    };
    match render_providers_list(&report, json) {
        Ok(out) => print_stdout_or_fail("pace providers error", &out),
        Err(err) => {
            write_stderr_line(&format!("pace providers error: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn run_providers_test_command(
    id_raw: &str,
    json: bool,
    fixture_dir: Option<&str>,
    now: Option<u64>,
) -> ExitCode {
    let custom_id = match parse_custom_provider_arg(id_raw) {
        Ok(id) => id,
        Err(err) => {
            write_stderr_line(&format!("pace providers: {err}"));
            return ExitCode::from(2);
        }
    };
    let fs_handle = fixture_dir.map_or_else(RealFileSystem::from_env, RealFileSystem::with_home);
    let cfg = match load_providers_config(&fs_handle) {
        PluginsConfigLoad::Missing => {
            write_stderr_line("pace providers error: providers.toml not found");
            return ExitCode::FAILURE;
        }
        PluginsConfigLoad::Error { reason, .. } => {
            write_stderr_line(&format!("pace providers error: {reason}"));
            return ExitCode::FAILURE;
        }
        PluginsConfigLoad::Loaded(cfg) => cfg,
    };
    let Some(entry) = cfg.providers.iter().find(|p| p.custom_id == custom_id) else {
        let configured: Vec<&str> = cfg.providers.iter().map(|p| p.custom_id.slug()).collect();
        let hint = if configured.is_empty() {
            "none configured".to_owned()
        } else {
            format!("configured: {}", configured.join(", "))
        };
        write_stderr_line(&format!(
            "pace providers: `{}` not found in providers.toml ({hint})",
            custom_id.wire_id()
        ));
        return ExitCode::FAILURE;
    };
    if !entry.enabled {
        write_stderr_line(&format!(
            "note: `{}` is disabled (enabled = false) in providers.toml",
            entry.custom_id.wire_id()
        ));
    }
    let scoped_runner = fixture_dir.map(|dir| ScopedCommandRunner::for_fixture(Path::new(dir)));
    let runner: &dyn pace_core::CommandRunner = match scoped_runner.as_ref() {
        Some(scoped) => scoped,
        None => &RealCommandRunner,
    };
    let snapshot = if let Some(ts) = now {
        let clock = VirtualClock::new(ts);
        execute_custom_plugin(entry, Some(&cfg.config_path), runner, &clock)
    } else {
        execute_custom_plugin(entry, Some(&cfg.config_path), runner, &SystemClock)
    };
    let is_degraded = matches!(snapshot.state, ProviderState::Degraded { .. });
    match render_provider_test_result(&snapshot, json) {
        Ok(out) => {
            if is_degraded {
                if json {
                    let _ = write_stdout_line(&out);
                }
                if let ProviderState::Degraded { reason } = &snapshot.state {
                    write_stderr_line(&format!("pace providers error: {reason}"));
                }
                ExitCode::FAILURE
            } else {
                print_stdout_or_fail("pace providers error", &out)
            }
        }
        Err(err) => {
            write_stderr_line(&format!("pace providers error: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn run_providers_command(providers: ProvidersCommand) -> ExitCode {
    match providers {
        ProvidersCommand::List { json, fixture_dir } => {
            run_providers_list_command(json, fixture_dir.as_deref())
        }
        ProvidersCommand::Test {
            id,
            json,
            fixture_dir,
            now,
        } => run_providers_test_command(&id, json, fixture_dir.as_deref(), now),
    }
}

fn run_auth_set_command(
    provider: &str,
    account: &str,
    region: Option<&str>,
    fixture_dir: Option<&str>,
) -> ExitCode {
    if fixture_dir.is_some() {
        write_stderr_line("pace auth: --fixture-dir cannot modify the host OS secret store");
        return ExitCode::from(2);
    }
    let provider_id = match parse_auth_provider(provider) {
        Ok(id) => id,
        Err(err) => {
            write_stderr_line(&format!("pace auth: {err}"));
            return ExitCode::from(2);
        }
    };
    let account_label = match parse_auth_account(account) {
        Ok(a) => a,
        Err(err) => {
            write_stderr_line(&format!("pace auth: {err}"));
            return ExitCode::from(2);
        }
    };
    let parsed_region = match parse_auth_region(provider_id, region) {
        Ok(r) => r,
        Err(err) => {
            write_stderr_line(&format!("pace auth: {err}"));
            return ExitCode::from(2);
        }
    };
    let secret = match read_secret_interactive_or_stdin(provider_id, &account_label) {
        Ok(s) => s,
        Err(SecretInputError::Cancelled) => return ExitCode::from(130),
        Err(SecretInputError::Failed(err)) => {
            write_stderr_line(&format!("pace auth: {err}"));
            return ExitCode::from(2);
        }
    };
    let result = (|| -> Result<PathBuf, String> {
        let (config_target, cache_target) = resolve_budget_targets(None)?;
        let cache_dir = verify_cache_target(cache_target.as_ref())?;
        let config_refs = config_target.subdir_refs();
        let cmd = RealCommandRunner;
        let store = OsSecretStore::new(&cmd);
        let now = SystemClock.now_unix_secs();
        execute_auth_set(
            &store,
            &config_target.base,
            &config_refs,
            cache_dir.as_deref(),
            provider_id,
            &account_label,
            parsed_region,
            &secret,
            now,
        )
    })();
    match result {
        Ok(path) => print_stdout_or_fail(
            "pace auth error",
            &format!(
                "Stored {} ({account_label}) API key in OS secret store; updated {}",
                provider_id.cli_slug(),
                path.display()
            ),
        ),
        Err(err) => {
            write_stderr_line(&format!("pace auth error: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn run_auth_list_command(json: bool, fixture_dir: Option<&str>) -> ExitCode {
    let result = (|| -> Result<String, String> {
        let (config_target, _) = resolve_budget_targets(fixture_dir)?;
        let config_refs = config_target.subdir_refs();
        let index = match verify_real_subdirs_existing(&config_target.base, &config_refs)? {
            None => AuthIndex::default(),
            Some(pace_dir) => match load_auth_index_from_dir(&pace_dir) {
                AuthIndexLoad::Missing => AuthIndex::default(),
                AuthIndexLoad::Loaded(idx) => idx,
                AuthIndexLoad::Corrupt(err) => return Err(err),
            },
        };
        render_auth_list(&index, json).map_err(|err| err.to_string())
    })();
    match result {
        Ok(out) => print_stdout_or_fail("pace auth error", &out),
        Err(err) => {
            write_stderr_line(&format!("pace auth error: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn run_auth_delete_command(provider: &str, account: &str, fixture_dir: Option<&str>) -> ExitCode {
    if fixture_dir.is_some() {
        write_stderr_line("pace auth: --fixture-dir cannot modify the host OS secret store");
        return ExitCode::from(2);
    }
    let provider_id = match parse_auth_provider(provider) {
        Ok(id) => id,
        Err(err) => {
            write_stderr_line(&format!("pace auth: {err}"));
            return ExitCode::from(2);
        }
    };
    let account_label = match parse_auth_account(account) {
        Ok(a) => a,
        Err(err) => {
            write_stderr_line(&format!("pace auth: {err}"));
            return ExitCode::from(2);
        }
    };
    let result = (|| -> Result<(bool, bool), String> {
        let (config_target, cache_target) = resolve_budget_targets(None)?;
        let cache_dir = verify_cache_target(cache_target.as_ref())?;
        let config_refs = config_target.subdir_refs();
        let cmd = RealCommandRunner;
        let store = OsSecretStore::new(&cmd);
        execute_auth_delete(
            &store,
            &config_target.base,
            &config_refs,
            cache_dir.as_deref(),
            provider_id,
            &account_label,
        )
    })();
    match result {
        Ok((false, false)) => print_stdout_or_fail(
            "pace auth error",
            &format!(
                "No API key slot found for {} ({account_label}).",
                provider_id.cli_slug()
            ),
        ),
        Ok(_) => print_stdout_or_fail(
            "pace auth error",
            &format!(
                "Deleted {} ({account_label}) API key and cleared local balance cache.",
                provider_id.cli_slug()
            ),
        ),
        Err(err) => {
            write_stderr_line(&format!("pace auth error: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn run_auth_command(auth: AuthCommand) -> ExitCode {
    match auth {
        AuthCommand::Set {
            provider,
            account,
            region,
            fixture_dir,
        } => run_auth_set_command(
            &provider,
            &account,
            region.as_deref(),
            fixture_dir.as_deref(),
        ),
        AuthCommand::List { json, fixture_dir } => {
            run_auth_list_command(json, fixture_dir.as_deref())
        }
        AuthCommand::Delete {
            provider,
            account,
            fixture_dir,
        } => run_auth_delete_command(&provider, &account, fixture_dir.as_deref()),
    }
}

fn run_budget_command(budget: BudgetCommand) -> ExitCode {
    match budget {
        BudgetCommand::Set {
            provider,
            spec,
            account,
            fixture_dir,
        } => run_budget_set_command(&provider, &spec, account.as_deref(), fixture_dir.as_deref()),
        BudgetCommand::List { json, fixture_dir } => {
            run_budget_list_command(json, fixture_dir.as_deref())
        }
        BudgetCommand::Unset {
            provider,
            period,
            account,
            fixture_dir,
        } => run_budget_unset_command(
            &provider,
            period.as_deref(),
            account.as_deref(),
            fixture_dir.as_deref(),
        ),
    }
}

enum SetupSnippetKind {
    Waybar,
    Tmux,
    Starship,
    Systemd,
}

fn run_setup_command(
    claude: bool,
    mode: ClaudeHookInstallMode,
    snippets: &[SetupSnippetKind],
) -> ExitCode {
    if !claude && snippets.is_empty() {
        return print_setup_overview();
    }
    if claude && let Err(err) = configure_claude_statusline(mode) {
        write_stderr_line(&format!("pace setup error: {err}"));
        return ExitCode::FAILURE;
    }
    for kind in snippets {
        let text = match kind {
            SetupSnippetKind::Waybar => format!(
                "# Waybar (~/.config/waybar/config.jsonc)\n{}",
                waybar_snippet()
            ),
            SetupSnippetKind::Tmux => format!("# tmux (~/.tmux.conf)\n{}", tmux_snippet()),
            SetupSnippetKind::Starship => format!(
                "# Starship (~/.config/starship.toml)\n{}",
                starship_snippet()
            ),
            SetupSnippetKind::Systemd => {
                let env_override = std::env::var("PACE_DESKTOP_BIN").ok();
                let appimage_env = std::env::var("APPIMAGE").ok();
                let appdir_env = std::env::var_os("APPDIR")
                    .map(PathBuf::from)
                    .filter(|p| !p.as_os_str().is_empty());
                let current_exe = std::env::current_exe().ok();
                let path_var = std::env::var_os("PATH");
                let resolved = resolve_systemd_desktop_launcher(
                    env_override.as_deref(),
                    appimage_env.as_deref(),
                    appdir_env.as_deref(),
                    current_exe.as_deref(),
                    path_var.as_deref(),
                );
                let unit = systemd_service_unit(&resolved.to_string_lossy());
                format!("# systemd user unit (~/.config/systemd/user/pace.service)\n{unit}")
            }
        };
        if let Err(err) = write_stdout_line(&text) {
            write_stderr_line(&format!("pace setup error: {err}"));
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn init_tracing(verbose: bool, color_mode: ColorMode) {
    let filter = if verbose {
        EnvFilter::new("info")
    } else {
        EnvFilter::try_from_env("PACE_LOG").unwrap_or_else(|_| EnvFilter::new("error"))
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(!color_mode.is_no_color())
        .with_writer(std::io::stderr)
        .try_init();
}

#[cfg(unix)]
const fn is_disconnect_errno(err: rustix::io::Errno) -> bool {
    use rustix::io::Errno;
    matches!(err, Errno::IO | Errno::NXIO | Errno::NOTTY | Errno::BADF)
}

#[cfg(target_os = "macos")]
fn dev_tty_eof_now_macos(fd: std::os::fd::BorrowedFd<'_>) -> bool {
    use std::os::fd::AsRawFd as _;

    let mut pfds = [filedescriptor::pollfd {
        fd: fd.as_raw_fd(),
        events: filedescriptor::POLLIN,
        revents: 0,
    }];
    if let Ok(n) = filedescriptor::poll(&mut pfds, Some(Duration::ZERO))
        && n > 0
        && (pfds[0].revents & filedescriptor::POLLIN) != 0
    {
        return match rustix::io::ioctl_fionread(fd) {
            Ok(0) => true,
            Ok(_) => false,
            Err(err) => is_disconnect_errno(err),
        };
    }
    false
}

#[cfg(target_os = "macos")]
fn watch_dev_tty_eof_macos(input: &std::os::fd::OwnedFd, stop: &std::sync::atomic::AtomicBool) {
    use std::os::fd::AsRawFd as _;
    use std::sync::atomic::Ordering;

    let mut eof_since: Option<Instant> = None;
    while !stop.load(Ordering::Acquire) {
        match rustix::termios::tcgetattr(input) {
            Err(err) if is_disconnect_errno(err) => std::process::exit(0),
            Err(_) => {
                eof_since = None;
            }
            Ok(_) => {}
        }
        let mut pfds = [filedescriptor::pollfd {
            fd: input.as_raw_fd(),
            events: filedescriptor::POLLIN,
            revents: 0,
        }];
        let poll_timeout = if eof_since.is_some() {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(100)
        };
        match filedescriptor::poll(&mut pfds, Some(poll_timeout)) {
            Ok(0) => {
                eof_since = None;
            }
            Ok(_) if (pfds[0].revents & filedescriptor::POLLIN) != 0 => {
                match rustix::io::ioctl_fionread(input) {
                    Err(err) if is_disconnect_errno(err) => std::process::exit(0),
                    Ok(0) => {
                        // Require 250ms of uninterrupted EOF so rapid keystrokes drained
                        // between select() and FIONREAD cannot trigger a false exit.
                        let start = *eof_since.get_or_insert_with(Instant::now);
                        if start.elapsed() >= Duration::from_millis(250) {
                            std::process::exit(0);
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Ok(_) | Err(_) => {
                        eof_since = None;
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
            Ok(_) => {
                eof_since = None;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                eof_since = None;
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

#[cfg(unix)]
fn is_fd_hung_up(fd: std::os::fd::BorrowedFd<'_>) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let zero = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let mut fds = [PollFd::new(&fd, PollFlags::HUP)];
    if let Ok(n) = poll(&mut fds, Some(&zero))
        && n > 0
    {
        let revents = fds[0].revents();
        if !revents.contains(PollFlags::NVAL) && revents.intersects(PollFlags::HUP | PollFlags::ERR)
        {
            return true;
        }
        #[cfg(target_os = "macos")]
        if revents.contains(PollFlags::NVAL) {
            return rustix::termios::tcgetattr(fd).is_err_and(is_disconnect_errno)
                || dev_tty_eof_now_macos(fd);
        }
    }
    rustix::termios::tcgetattr(fd).is_err_and(is_disconnect_errno)
}

#[cfg(unix)]
struct TerminalWatchGuard {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    disconnected: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    stdin_is_tty: bool,
    stdout_matches_ctrl: bool,
    stderr_matches_ctrl: bool,
}

#[cfg(unix)]
impl TerminalWatchGuard {
    fn shutdown(&mut self) -> bool {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.disconnected.load(std::sync::atomic::Ordering::Acquire)
    }
}

#[cfg(unix)]
impl Drop for TerminalWatchGuard {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[cfg(unix)]
fn matching_ctrl_outputs(
    ctrl_fd: std::os::fd::BorrowedFd<'_>,
    stdout: &std::io::Stdout,
    stderr: &std::io::Stderr,
) -> (bool, bool) {
    use std::os::fd::AsFd as _;
    let Ok(ctrl_sid) = rustix::termios::tcgetsid(ctrl_fd) else {
        return (false, false);
    };
    let out_match =
        stdout.is_terminal() && rustix::termios::tcgetsid(stdout.as_fd()).ok() == Some(ctrl_sid);
    let err_match =
        stderr.is_terminal() && rustix::termios::tcgetsid(stderr.as_fd()).ok() == Some(ctrl_sid);
    (out_match, err_match)
}

#[cfg(unix)]
fn select_watched_tty() -> std::io::Result<(std::os::fd::OwnedFd, bool, bool, bool)> {
    use std::os::fd::{AsFd, OwnedFd};

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    if stdin.is_terminal() {
        let cloned = stdin.as_fd().try_clone_to_owned()?;
        let (out_match, err_match) = matching_ctrl_outputs(cloned.as_fd(), &stdout, &stderr);
        return Ok((cloned, true, out_match, err_match));
    }
    let dev_tty: OwnedFd = std::fs::File::open("/dev/tty")
        .map_err(|err| {
            std::io::Error::new(
                err.kind(),
                format!(
                    "pace tui requires an interactive terminal on stdin or a controlling /dev/tty: {err}"
                ),
            )
        })?
        .into();
    let (out_match, err_match) = matching_ctrl_outputs(dev_tty.as_fd(), &stdout, &stderr);
    // Prefer a real tty FD (stdout/stderr) belonging to the same controlling session
    // so macOS poll() sees POLLHUP instead of POLLNVAL without tracking an unrelated PTY.
    let chosen = if out_match {
        drop(dev_tty);
        stdout.as_fd().try_clone_to_owned()?
    } else if err_match {
        drop(dev_tty);
        stderr.as_fd().try_clone_to_owned()?
    } else {
        dev_tty
    };
    Ok((chosen, false, out_match, err_match))
}

// Crossterm 0.29 can retry EOF or EIO inside a read forever, even during
// Ratatui's initial cursor query. Watch the same input independently for
// the lifetime of the TUI command. No terminal remains to restore on hangup.
#[cfg(unix)]
fn watch_terminal_disconnect() -> std::io::Result<TerminalWatchGuard> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;
    use std::os::fd::AsFd;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (input, stdin_is_tty, stdout_matches_ctrl, stderr_matches_ctrl) = select_watched_tty()?;
    let stop = Arc::new(AtomicBool::new(false));
    let disconnected = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread_disconnected = Arc::clone(&disconnected);
    let handle = std::thread::Builder::new()
        .name("terminal-watch".into())
        .spawn(move || {
            // Re-arm periodically on macOS, where a keypress can mask a later hangup.
            // Use a 100ms slice so shutdown joins crisply and frees the watched FD.
            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: 100_000_000,
            };
            let mut fds = [PollFd::new(&input, PollFlags::HUP)];
            loop {
                if thread_stop.load(Ordering::Acquire) {
                    break;
                }
                match poll(&mut fds, Some(&timeout)) {
                    Ok(0) => {
                        if rustix::termios::tcgetattr(&input).is_err_and(is_disconnect_errno) {
                            std::process::exit(0);
                        }
                    }
                    Err(Errno::INTR) => {}
                    Err(_) => {
                        if rustix::termios::tcgetattr(&input).is_err_and(is_disconnect_errno) {
                            std::process::exit(0);
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Ok(_) => {
                        let events = fds[0].revents();
                        // macOS can report NVAL for a healthy but unpollable /dev/tty.
                        if !events.contains(PollFlags::NVAL)
                            && events.intersects(PollFlags::HUP | PollFlags::ERR)
                        {
                            std::process::exit(0);
                        }
                        #[cfg(target_os = "macos")]
                        if events.contains(PollFlags::NVAL) {
                            watch_dev_tty_eof_macos(&input, &thread_stop);
                            break;
                        }
                        if rustix::termios::tcgetattr(&input).is_err_and(is_disconnect_errno) {
                            std::process::exit(0);
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
            if is_fd_hung_up(input.as_fd()) {
                thread_disconnected.store(true, Ordering::Release);
            }
        })?;
    Ok(TerminalWatchGuard {
        stop,
        disconnected,
        handle: Some(handle),
        stdin_is_tty,
        stdout_matches_ctrl,
        stderr_matches_ctrl,
    })
}

fn run_tui_command(fixture_dir: Option<&str>, now: u64, color_mode: ColorMode) -> ExitCode {
    #[cfg(unix)]
    let mut terminal_watch = match watch_terminal_disconnect() {
        Ok(guard) => guard,
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "pace tui error: {err}");
            return ExitCode::FAILURE;
        }
    };
    #[cfg(unix)]
    let (stdin_is_tty, stdout_matches_ctrl, stderr_matches_ctrl) = (
        terminal_watch.stdin_is_tty,
        terminal_watch.stdout_matches_ctrl,
        terminal_watch.stderr_matches_ctrl,
    );
    let initial = fixture_dir.map_or_else(probe_local_instant, |dir| probe_fixture_dir(dir, now));
    let initial_spend =
        fixture_dir.map(|dir| probe_fixture_spend(dir, now, DEFAULT_SPEND_WINDOW_DAYS));
    let auto_refresh = fixture_dir.is_none();
    let fixture_owned = fixture_dir.map(str::to_owned);
    let spend_fixture = fixture_owned.clone();
    #[cfg(unix)]
    let was_disconnected = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(unix)]
    let disconnected_flag = std::sync::Arc::clone(&was_disconnected);
    let before_restore = move || {
        #[cfg(unix)]
        if terminal_watch.shutdown() {
            disconnected_flag.store(true, std::sync::atomic::Ordering::Release);
        }
    };
    let res = pace_tui::run_tui_with_spend_color_and_before_restore(
        initial,
        initial_spend,
        auto_refresh,
        color_mode,
        move |force| {
            fixture_owned.as_deref().map_or_else(
                || {
                    if force {
                        probe_local_system_fresh()
                    } else {
                        probe_local_system_cached(0)
                    }
                },
                |dir| probe_fixture_dir(dir, now),
            )
        },
        move |window_days, force| {
            Some(load_spend_snapshot(
                spend_fixture.as_deref(),
                now,
                window_days,
                force,
            ))
        },
        before_restore,
    );
    if let Err(err) = res {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd as _;
            if was_disconnected.load(std::sync::atomic::Ordering::Acquire)
                || (stdin_is_tty && is_fd_hung_up(std::io::stdin().as_fd()))
                || (stdout_matches_ctrl && is_fd_hung_up(std::io::stdout().as_fd()))
                || (stderr_matches_ctrl && is_fd_hung_up(std::io::stderr().as_fd()))
            {
                return ExitCode::SUCCESS;
            }
        }
        // Write without `eprintln!` so a closed PTY stderr cannot panic.
        let _ = writeln!(std::io::stderr(), "pace tui error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn collect_setup_snippets(flags: [Option<SetupSnippetKind>; 4]) -> Vec<SetupSnippetKind> {
    flags.into_iter().flatten().collect()
}

const fn resolve_claude_hook_mode(chain: bool, force: bool) -> ClaudeHookInstallMode {
    if chain {
        ClaudeHookInstallMode::Chain
    } else if force {
        ClaudeHookInstallMode::Replace
    } else {
        ClaudeHookInstallMode::Safe
    }
}

fn default_command() -> Command {
    if std::io::stdout().is_terminal()
        && std::io::stdin().is_terminal()
        && std::env::var_os("TERM").is_none_or(|term| !term.is_empty() && term != "dumb")
    {
        Command::Tui {
            fixture_dir: None,
            now: 1_765_000_000,
        }
    } else {
        Command::Status {
            format: OutputFormat::Text,
            fresh: false,
            fail_on: Vec::new(),
            max_used_pct: None,
            fixture_dir: None,
            now: 1_765_000_000,
        }
    }
}

const fn resolve_spend_format(format: SpendOutputFormat, json: bool) -> SpendOutputFormat {
    if json {
        SpendOutputFormat::Json
    } else {
        format
    }
}

fn run_update_command(check: bool, version: Option<&str>) -> ExitCode {
    match run_update(check, version) {
        Ok(msg) => print_stdout_or_fail("pace update error", &msg),
        Err(err) => {
            write_stderr_line(&format!("pace update error: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn dispatch_command(cmd: Command, color_mode: ColorMode) -> ExitCode {
    match cmd {
        Command::Tui { fixture_dir, now } => {
            run_tui_command(fixture_dir.as_deref(), now, color_mode)
        }
        Command::Status {
            format,
            fresh,
            fail_on,
            max_used_pct,
            fixture_dir,
            now,
        } => run_status_command(
            format,
            fresh,
            &StatusPreflightPolicy {
                fail_on,
                max_used_pct,
            },
            fixture_dir.as_deref(),
            now,
            color_mode,
        ),
        Command::Spend {
            days,
            format,
            json,
            by,
            fresh,
            fixture_dir,
            now,
        } => run_spend_command(
            days,
            resolve_spend_format(format, json),
            by,
            fresh,
            fixture_dir.as_deref(),
            now,
        ),
        Command::Inspect {
            observation_id,
            json,
            fixture_dir,
            now,
        } => run_inspect_command(observation_id.as_deref(), json, fixture_dir.as_deref(), now),
        Command::Doctor {
            json,
            fixture_dir,
            now,
        } => run_doctor_command(json, fixture_dir.as_deref(), now),
        Command::Sim {
            seed,
            ticks,
            step_secs,
        } => run_sim_command(seed, ticks, step_secs),
        Command::Hook {
            hook: HookCommand::ClaudeStatusline { chain, chain_hex },
        } => match run_claude_statusline_hook(chain.as_deref(), chain_hex.as_deref()) {
            Ok(code) => code,
            Err(err) => {
                write_stderr_line(&format!("pace hook error: {err}"));
                ExitCode::FAILURE
            }
        },
        Command::Budget { budget } => run_budget_command(budget),
        Command::Providers { providers } => run_providers_command(providers),
        Command::Auth { auth } => run_auth_command(auth),
        Command::Gui => match run_gui() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                write_stderr_line(&format!("pace gui error: {err}"));
                ExitCode::FAILURE
            }
        },
        Command::Setup {
            claude,
            waybar,
            tmux,
            starship,
            systemd,
            chain,
            force,
        } => {
            let snippets = collect_setup_snippets([
                waybar.then_some(SetupSnippetKind::Waybar),
                tmux.then_some(SetupSnippetKind::Tmux),
                starship.then_some(SetupSnippetKind::Starship),
                systemd.then_some(SetupSnippetKind::Systemd),
            ]);
            let mode = resolve_claude_hook_mode(chain, force);
            run_setup_command(claude, mode, &snippets)
        }
        Command::Update { check, version } => run_update_command(check, version.as_deref()),
        Command::Refresh => {
            let _ = run_locked_background_refresh();
            ExitCode::SUCCESS
        }
    }
}

fn cli_command(color_mode: ColorMode) -> clap::Command {
    let choice = if color_mode.is_no_color() {
        ColorChoice::Never
    } else {
        ColorChoice::Auto
    };
    Cli::command().color(choice)
}

fn parse_cli(color_mode: ColorMode) -> Cli {
    let mut cmd = cli_command(color_mode);
    let mut matches = cmd.get_matches_mut();
    match Cli::from_arg_matches_mut(&mut matches) {
        Ok(cli) => cli,
        Err(err) => err.format(&mut cmd).exit(),
    }
}

fn main() -> ExitCode {
    let color_mode = ColorMode::from_env();
    let cli = parse_cli(color_mode);
    let cmd = cli.command.unwrap_or_else(default_command);

    // Never emit tracing logs to stderr while the alternate-screen TUI owns the terminal.
    if !matches!(cmd, Command::Tui { .. }) {
        init_tracing(cli.verbose, color_mode);
    }

    dispatch_command(cmd, color_mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_chain_shell_selection_matches_claude_bash_and_powershell_rules() {
        let wsl_bash = PathBuf::from(r"C:\Windows\System32\bash.exe");
        let git_bash = PathBuf::from(r"C:\Program Files\Git\bin\bash.exe");
        let pwsh = PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe");
        let base_env = WindowsShellEnv {
            use_powershell_tool: None,
            git_bash_path: None,
            local_app_data: None,
            msystem: None,
            shlvl: None,
            bash_env: None,
            shell_env: None,
            path_bashes: vec![wsl_bash.clone()],
            path_pwsh: Some(pwsh.clone()),
            path_powershell: None,
        };
        let git_installed = |p: &Path| (p == git_bash.as_path()).then(|| p.to_path_buf());

        // With BOTH WSL launcher on PATH and Git for Windows installed, Git Bash wins by default
        // (even for commands starting with `$` like `$HOME/.local/bin/statusline`).
        assert_eq!(
            resolve_windows_chain_shell_with(&base_env, git_installed),
            ChainShell::PosixSh(git_bash.clone())
        );
        // If ONLY WSL, Cygwin, or standalone MSYS2 are present (no Git for Windows), never select
        // them — and reject a standard Git path symlinked to Cygwin or a bash.exe symlinked to WSL.
        let non_git_env = WindowsShellEnv {
            git_bash_path: Some(r"C:\Tools\bash.exe"),
            bash_env: Some(r"C:\msys64\usr\bin\bash.exe"),
            path_bashes: vec![
                wsl_bash.clone(),
                PathBuf::from(r"C:\cygwin64\bin\bash.exe"),
                PathBuf::from(r"C:\msys64\usr\bin\bash.exe"),
            ],
            ..base_env.clone()
        };
        let resolve_symlinks = |p: &Path| {
            if p == Path::new(r"C:\Tools\bash.exe") {
                Some(PathBuf::from(r"C:\Windows\System32\wsl.exe"))
            } else {
                Some(p.to_path_buf())
            }
        };
        assert_eq!(
            resolve_windows_chain_shell_with(&non_git_env, resolve_symlinks),
            ChainShell::PosixSh(git_bash.clone())
        );
        assert_eq!(
            resolve_windows_chain_shell_with(&non_git_env, |p| {
                if p == Path::new(r"C:\Tools\bash.exe") {
                    Some(PathBuf::from(r"C:\Windows\System32\wsl.exe"))
                } else if p == git_bash.as_path() {
                    Some(PathBuf::from(r"C:\cygwin64\bin\bash.exe"))
                } else if !p.to_string_lossy().contains(r"\Git\") {
                    Some(p.to_path_buf())
                } else {
                    None
                }
            }),
            ChainShell::PowerShell(pwsh.clone())
        );
        // When Claude's PowerShell mode is enabled, PowerShell wins consistently.
        let ps_env = WindowsShellEnv {
            use_powershell_tool: Some("1"),
            ..base_env
        };
        assert_eq!(
            resolve_windows_chain_shell_with(&ps_env, git_installed),
            ChainShell::PowerShell(pwsh)
        );
        let empty_env = WindowsShellEnv {
            use_powershell_tool: None,
            git_bash_path: None,
            local_app_data: None,
            msystem: None,
            shlvl: None,
            bash_env: None,
            shell_env: None,
            path_bashes: vec![wsl_bash],
            path_pwsh: None,
            path_powershell: None,
        };
        assert_eq!(
            resolve_windows_chain_shell_with(&empty_env, |_| None),
            ChainShell::Cmd
        );
        assert_eq!(
            format_cmd_c_raw_arg(r#""C:\Program Files\Tool\bar.exe" --flag"#),
            r#"""C:\Program Files\Tool\bar.exe" --flag""#
        );
    }

    #[test]
    fn cli_command_sets_clap_color_choice_from_color_mode() {
        let no_color_cmd = cli_command(ColorMode::NoColor);
        assert_eq!(no_color_cmd.get_color(), ColorChoice::Never);

        let default_cmd = cli_command(ColorMode::Color);
        assert_eq!(default_cmd.get_color(), ColorChoice::Auto);
    }

    #[test]
    fn cli_auth_rejects_key_flag_and_parses_list_fixture_dir() {
        assert!(
            Cli::try_parse_from(["pace", "auth", "set", "openrouter", "--key", "sk-nope"]).is_err()
        );
        assert!(Cli::try_parse_from(["pace", "auth", "set", "openrouter", "sk-nope"]).is_err());
        assert!(
            Cli::try_parse_from([
                "pace",
                "auth",
                "list",
                "--json",
                "--fixture-dir",
                "/tmp/pace-fixture"
            ])
            .is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn chained_hook_enforces_shared_deadline_across_stdout_and_stderr_and_captures_delayed_stderr()
    -> Result<(), Box<dyn std::error::Error>> {
        std::thread::scope(|s| -> Result<(), Box<dyn std::error::Error>> {
            // 1. Background descendant holding stdout open times out promptly.
            let h_stdout = s.spawn(|| {
                let started = Instant::now();
                let outcome = run_chained_statusline_with_timeout(
                    "sleep 3 &",
                    b"{}",
                    Duration::from_millis(250),
                );
                assert!(outcome.is_err(), "expected stdout timeout error");
                assert!(started.elapsed() < Duration::from_secs(2));
            });

            // 2. Background descendant holding stderr open times out promptly too.
            let h_stderr = s.spawn(|| {
                let started_err = Instant::now();
                let err_outcome = run_chained_statusline_with_timeout(
                    "sleep 3 >/dev/null &",
                    b"{}",
                    Duration::from_millis(250),
                );
                assert!(err_outcome.is_err(), "expected stderr timeout error");
                assert!(started_err.elapsed() < Duration::from_secs(2));
            });

            // 3. Delayed stderr emitted after root shell exits (within deadline) is preserved.
            let delayed = run_chained_statusline_with_timeout(
                "(sleep 0.15; printf 'delayed-err\\n' >&2) >/dev/null & exit 7",
                b"{}",
                Duration::from_secs(2),
            )?;
            assert_eq!(delayed.status.code(), Some(7));
            assert!(String::from_utf8_lossy(&delayed.stderr).contains("delayed-err"));

            h_stdout
                .join()
                .map_err(|_| "stdout timeout thread panicked")?;
            h_stderr
                .join()
                .map_err(|_| "stderr timeout thread panicked")?;
            Ok(())
        })
    }

    #[cfg(windows)]
    #[test]
    fn windows_job_object_and_cmd_quoted_path_work() -> Result<(), Box<dyn std::error::Error>> {
        // 1. JobObject terminates a surviving descendant after the shell root exits.
        let started = Instant::now();
        let outcome = run_chained_statusline_with_timeout(
            r#"powershell -NoProfile -Command "$null = Start-Process -NoNewWindow powershell -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 10'""#,
            b"{}",
            Duration::from_millis(600),
        );
        assert!(outcome.is_err(), "expected Windows JobObject timeout error");
        assert!(started.elapsed() < Duration::from_secs(5));

        // 2. `cmd /S /C` with `raw_arg` preserves quoted executable paths containing spaces.
        use std::os::windows::process::CommandExt as _;
        let tmp = tempfile::tempdir()?;
        let spaced = tmp.path().join("dir with spaces");
        std::fs::create_dir_all(&spaced)?;
        let script = spaced.join("hook.cmd");
        std::fs::write(&script, "@echo off\r\necho quoted-cmd-ok\r\n")?;
        let chain_cmd = format!("\"{}\"", script.display());
        let mut cmd = ProcessCommand::new("cmd");
        cmd.args(["/S", "/C"])
            .raw_arg(format_cmd_c_raw_arg(&chain_cmd));
        let out = cmd.output()?;
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("quoted-cmd-ok"));
        Ok(())
    }
}
