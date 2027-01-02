use std::error::Error;
use std::path::PathBuf;
use std::process::Command;

fn full_active_fixture_dir() -> String {
    let mut pb = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    pb.pop();
    pb.push("providers");
    pb.push("tests");
    pb.push("fixtures");
    pb.push("full_active");
    pb.to_string_lossy().into_owned()
}

fn run_pace(args: &[&str]) -> Result<String, Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pace");
    let output = Command::new(bin)
        .args(args)
        .env_remove("NO_COLOR")
        .output()?;
    assert!(
        output.status.success(),
        "pace {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn cli_status_formats_match_golden_snapshots() -> Result<(), Box<dyn Error>> {
    let fixture = full_active_fixture_dir();

    for fmt in ["text", "waybar", "tmux", "starship"] {
        let out = run_pace(&[
            "status",
            "--format",
            fmt,
            "--fixture-dir",
            &fixture,
            "--now",
            "1765000000",
        ])?;
        insta::assert_snapshot!(format!("status_{fmt}"), out);
    }

    let json_out = run_pace(&[
        "status",
        "--format",
        "json",
        "--fixture-dir",
        &fixture,
        "--now",
        "1765000000",
    ])?;
    let parsed: pace_core::DashboardSnapshot = serde_json::from_str(&json_out)?;
    assert_eq!(parsed.active_count, 5);
    assert_eq!(parsed.total_providers, 6);

    Ok(())
}

#[test]
fn cli_doctor_and_sim_succeed_deterministically() -> Result<(), Box<dyn Error>> {
    let fixture = full_active_fixture_dir();
    let doctor = run_pace(&["doctor", "--fixture-dir", &fixture, "--now", "1765000000"])?;
    assert!(doctor.contains("claude-pro"));
    assert!(doctor.contains("google-ultra"));
    assert!(doctor.contains("chatgpt-plus"));
    assert!(doctor.contains("opencode-go"));
    assert!(doctor.contains("grok-ultra"));
    assert!(doctor.contains("github-copilot"));
    assert!(!doctor.contains("Update available:"));

    let update_help = run_pace(&["update", "--help"])?;
    assert!(update_help.contains("--check"));
    assert!(update_help.contains("--version"));

    let sim = run_pace(&[
        "sim",
        "--seed",
        "42",
        "--ticks",
        "120",
        "--step-secs",
        "300",
    ])?;
    insta::assert_snapshot!("sim_seed_42", sim);
    Ok(())
}

#[test]
fn cli_hook_claude_statusline_writes_cache_and_pipes_status_when_non_tty()
-> Result<(), Box<dyn Error>> {
    use std::io::Write as _;
    use std::process::Stdio;

    let tmp_dir = tempfile::TempDir::new()?;
    let tmp_home = tmp_dir.path();
    let cache_dir = tmp_home.join(".cache");
    std::fs::create_dir_all(cache_dir.join("pace"))?;
    // Seed a dummy last-snapshot.json to confirm hook invalidates it.
    std::fs::write(cache_dir.join("pace/last-snapshot.json"), "{}")?;

    let bin = env!("CARGO_BIN_EXE_pace");
    let mut child = Command::new(bin)
        .args(["hook", "claude-statusline"])
        .env("HOME", tmp_home)
        .env("XDG_CACHE_HOME", &cache_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;

    let future_reset = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .saturating_add(10_000);
    let payload = format!(
        r#"{{"rate_limits":{{"five_hour":{{"used_percentage":41.5,"resets_at":{future_reset}}}}}}}"#
    );
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success());

    let cached_path = cache_dir.join("pace/claude-statusline.json");
    assert!(cached_path.exists());
    assert!(!cache_dir.join("pace/last-snapshot.json").exists());

    // Running `pace` with piped stdout (non-TTY) and `--verbose` emits diagnostics on stderr and status on stdout.
    let no_arg = Command::new(bin)
        .arg("--verbose")
        .env("HOME", tmp_home)
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("XDG_CONFIG_HOME", tmp_home.join(".config"))
        .env("XDG_DATA_HOME", tmp_home.join(".local/share"))
        .env("PATH", "")
        .output()?;
    assert!(no_arg.status.success());
    let text = String::from_utf8(no_arg.stdout)?;
    assert!(text.contains("Claude"));
    let stderr = String::from_utf8(no_arg.stderr)?;
    assert!(
        stderr.contains("running pace status") || stderr.contains("snapshot ready"),
        "expected verbose diagnostics on stderr, got: {stderr}"
    );

    Ok(())
}

#[cfg(unix)]
#[test]
fn bare_pace_prints_status_on_a_dumb_or_empty_terminal() -> Result<(), Box<dyn Error>> {
    let home = tempfile::TempDir::new()?;
    let script = r"
import os, pty, subprocess, sys
master, slave = pty.openpty()
env = dict(HOME=sys.argv[2], PATH='', TERM=sys.argv[3], PACE_NO_UPDATE_CHECK='1')
subprocess.run([sys.argv[1]], stdin=slave, stdout=slave, env=env, timeout=5, check=True)
os.set_blocking(master, False)
sys.stdout.buffer.write(os.read(master, 4096))
";
    for term in ["dumb", ""] {
        let output = Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(env!("CARGO_BIN_EXE_pace"))
            .arg(home.path())
            .arg(term)
            .output()?;
        assert!(
            output.status.success(),
            "TERM={term:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let status = String::from_utf8(output.stdout)?;
        assert!(
            status.starts_with("pace: idle") && status.lines().count() == 1,
            "{status:?}"
        );
    }
    Ok(())
}

#[test]
fn layer0_surfaces_include_degraded_count_alongside_bottleneck() -> Result<(), Box<dyn Error>> {
    use pace_core::{
        NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio, SourceHealth,
        WindowDuration, WindowKind, build_dashboard, pacing::make_quota_window,
    };

    let ok_win = make_quota_window(
        WindowKind::Rolling5h,
        None,
        Ratio::new(0.20)?,
        Some(Ratio::new(0.50)?),
        WindowDuration::ROLLING_5H,
        Some(1_765_000_000),
        None,
        None,
    );
    let snapshot = build_dashboard(
        1_765_000_000,
        vec![
            ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")?,
                short_code: NonEmptyLabel::new("Claude")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Pro")?,
                    windows: vec![ok_win],
                    sparkline: vec![20],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            },
            ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: NonEmptyLabel::new("Grok Ultra")?,
                short_code: NonEmptyLabel::new("Grok")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::ParseError,
                detected_path: None,
                state: ProviderState::Degraded {
                    reason: NonEmptyLabel::new("cli failed")?,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            },
        ],
    );

    let waybar = pace_cli::render_status(&snapshot, pace_cli::OutputFormat::Waybar)?;
    assert!(waybar.contains("+1!"));
    let tmux = pace_cli::render_status_with_color(
        &snapshot,
        pace_cli::OutputFormat::Tmux,
        pace_cli::ColorMode::Color,
    )?;
    assert!(tmux.contains("+1!") && tmux.contains("colour214"));
    let starship = pace_cli::render_status(&snapshot, pace_cli::OutputFormat::Starship)?;
    assert!(starship.contains("+1!"));
    Ok(())
}

#[test]
fn cli_setup_claude_creates_preserves_idempotent_and_guards_conflicts() -> Result<(), Box<dyn Error>>
{
    let tmp_dir = tempfile::TempDir::new()?;
    let tmp_home = tmp_dir.path();
    let bin = env!("CARGO_BIN_EXE_pace");

    let first = Command::new(bin)
        .args(["setup", "--claude"])
        .env("HOME", tmp_home)
        .output()?;
    assert!(
        first.status.success(),
        "initial setup failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );

    let settings_path = tmp_home.join(".claude/settings.json");
    let raw = std::fs::read_to_string(&settings_path)?;
    let parsed: serde_json::Value = serde_json::from_str(&raw)?;
    assert_eq!(
        parsed["statusLine"]["command"],
        "pace hook claude-statusline"
    );

    // Re-running is idempotent.
    let second = Command::new(bin)
        .args(["setup", "--claude"])
        .env("HOME", tmp_home)
        .output()?;
    assert!(second.status.success());

    // Custom existing statusLine must not be overwritten without --force.
    let custom = serde_json::json!({
        "theme": "dark",
        "statusLine": {
            "type": "command",
            "command": "other-tool"
        }
    });
    std::fs::write(&settings_path, serde_json::to_string_pretty(&custom)?)?;

    let conflict = Command::new(bin)
        .args(["setup", "--claude"])
        .env("HOME", tmp_home)
        .output()?;
    assert!(!conflict.status.success());
    let conflict_stderr = String::from_utf8(conflict.stderr)?;
    assert!(conflict_stderr.contains("--chain"));
    assert!(conflict_stderr.contains("--force"));
    let still_custom: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path)?)?;
    assert_eq!(still_custom["statusLine"]["command"], "other-tool");

    // `--force` replaces statusLine while preserving unrelated keys.
    std::fs::write(&settings_path, serde_json::to_string_pretty(&custom)?)?;
    let forced = Command::new(bin)
        .args(["setup", "--claude", "--force"])
        .env("HOME", tmp_home)
        .output()?;
    assert!(forced.status.success());
    let updated: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path)?)?;
    assert_eq!(updated["theme"], "dark");
    assert_eq!(
        updated["statusLine"]["command"],
        "pace hook claude-statusline"
    );

    Ok(())
}

#[test]
fn cli_setup_claude_chain_wraps_and_forwards_hook_stdin() -> Result<(), Box<dyn Error>> {
    use std::io::Write;
    use std::process::Stdio;

    let bin = env!("CARGO_BIN_EXE_pace");
    let bin_dir = PathBuf::from(bin)
        .parent()
        .ok_or("missing pace binary parent")?
        .to_path_buf();
    let existing_path = std::env::var_os("PATH").unwrap_or_default();
    let mut joined_dirs = vec![bin_dir];
    joined_dirs.extend(std::env::split_paths(&existing_path));
    let test_path = std::env::join_paths(joined_dirs)?;

    let tmp_dir = tempfile::tempdir()?;
    let tmp_home = tmp_dir.path();
    let claude_dir = tmp_home.join(".claude");
    std::fs::create_dir_all(&claude_dir)?;
    let settings_path = claude_dir.join("settings.json");
    let cache_dir = tmp_dir.path().join("chain-cache");
    let hook_payload =
        r#"{"rate_limits":{"five_hour":{"used_percentage":35,"resets_at":1893456000}}}"#;

    #[cfg(unix)]
    let orig_cmd = "cat | sed 's/35/chained-ok/'";
    #[cfg(windows)]
    let orig_cmd =
        r#"$raw = [Console]::In.ReadToEnd(); Write-Output ($raw.Replace("35", "chained-ok"))"#;

    let with_refresh = serde_json::json!({
        "theme": "dark",
        "statusLine": {
            "type": "command",
            "command": orig_cmd,
            "refreshInterval": 60
        }
    });
    std::fs::write(&settings_path, serde_json::to_string_pretty(&with_refresh)?)?;

    let chained = Command::new(bin)
        .args(["setup", "--claude", "--chain"])
        .env("HOME", tmp_home)
        .env("USERPROFILE", tmp_home)
        .output()?;
    assert!(
        chained.status.success(),
        "chain setup failed: {}",
        String::from_utf8_lossy(&chained.stderr)
    );
    let chained_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path)?)?;
    assert_eq!(chained_json["theme"], "dark");
    assert_eq!(chained_json["statusLine"]["refreshInterval"], 60);
    let chained_cmd = chained_json["statusLine"]["command"]
        .as_str()
        .ok_or("missing chained command")?;
    assert!(chained_cmd.contains("hook claude-statusline --chain"));

    // Execute the ACTUAL installed command string via the host shell (round-trip verification).
    #[cfg(unix)]
    let mut roundtrip = {
        let mut c = Command::new("sh");
        c.args(["-c", chained_cmd]);
        c
    };
    #[cfg(windows)]
    let mut roundtrip = {
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-Command", chained_cmd]);
        c.env("CLAUDE_CODE_USE_POWERSHELL_TOOL", "1");
        c
    };
    let mut child = roundtrip
        .env("PATH", &test_path)
        .env("HOME", tmp_home)
        .env("USERPROFILE", tmp_home)
        .env("XDG_CACHE_HOME", &cache_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(hook_payload.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "installed chained command failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8(out.stdout)?.contains("chained-ok"));
    let cached = std::fs::read_to_string(cache_dir.join("pace/claude-statusline.json"))?;
    assert!(cached.contains("35"));

    Ok(())
}

#[cfg(unix)]
#[test]
fn cli_hook_claude_statusline_chain_preserves_failure_and_rejects_overflow()
-> Result<(), Box<dyn Error>> {
    use std::io::Write;
    use std::process::Stdio;

    let bin = env!("CARGO_BIN_EXE_pace");
    let tmp_dir = tempfile::tempdir()?;
    let cache_dir = tmp_dir.path().join("cache");

    // 1. Failing chained command must preserve non-zero exit + stderr and NOT emit partial stdout.
    let mut fail_child = Command::new(bin)
        .args([
            "hook",
            "claude-statusline",
            "--chain",
            "printf 'partial'; printf 'boom\\n' >&2; exit 7",
        ])
        .env("HOME", tmp_dir.path())
        .env("XDG_CACHE_HOME", &cache_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = fail_child.stdin.take() {
        stdin.write_all(b"{}")?;
    }
    let fail_out = fail_child.wait_with_output()?;
    assert_eq!(fail_out.status.code(), Some(7));
    assert_eq!(
        fail_out.stdout,
        Vec::<u8>::new(),
        "failed chained hook leaked stdout: {:?}",
        String::from_utf8_lossy(&fail_out.stdout)
    );
    assert!(String::from_utf8_lossy(&fail_out.stderr).contains("boom"));

    // 2. Oversized >64 KiB stdout must fail explicitly without emitting truncated output.
    let mut big_out_child = Command::new(bin)
        .args([
            "hook",
            "claude-statusline",
            "--chain",
            "head -c 70000 /dev/zero | tr '\\0' 'a'",
        ])
        .env("HOME", tmp_dir.path())
        .env("XDG_CACHE_HOME", &cache_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = big_out_child.stdin.take() {
        stdin.write_all(b"{}")?;
    }
    let big_out = big_out_child.wait_with_output()?;
    assert!(!big_out.status.success());
    assert_eq!(big_out.stdout, Vec::<u8>::new());
    assert!(String::from_utf8_lossy(&big_out.stderr).contains("exceeded"));

    // 3. Oversized >1 MiB stdin must fail explicitly without forwarding truncated JSON.
    let mut big_in_child = Command::new(bin)
        .args(["hook", "claude-statusline", "--chain", "cat"])
        .env("HOME", tmp_dir.path())
        .env("XDG_CACHE_HOME", &cache_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = big_in_child.stdin.take() {
        let oversized = vec![b'x'; 1_048_577];
        let _ = stdin.write_all(&oversized);
    }
    let big_in = big_in_child.wait_with_output()?;
    assert!(!big_in.status.success());
    assert_eq!(big_in.stdout, Vec::<u8>::new());
    assert!(String::from_utf8_lossy(&big_in.stderr).contains("exceeded"));

    Ok(())
}

#[test]
fn cli_setup_prints_integration_snippets() -> Result<(), Box<dyn Error>> {
    let out = run_pace(&["setup", "--waybar", "--tmux", "--starship", "--systemd"])?;
    assert!(out.contains("pace status --format waybar"));
    assert!(out.contains("pace status --format tmux"));
    assert!(out.contains("pace status --format starship"));
    let exec_line = out
        .lines()
        .find(|line| line.starts_with("ExecStart="))
        .ok_or("missing ExecStart= line in systemd snippet")?;
    assert!(
        exec_line.ends_with(" --autostart"),
        "expected ExecStart= to pass --autostart, got: {exec_line}"
    );
    Ok(())
}

fn copy_executable_binary(
    src: &std::path::Path,
    dst: &std::path::Path,
) -> Result<(), Box<dyn Error>> {
    #[cfg(unix)]
    {
        // Copy via an ephemeral child process so concurrent forks cannot inherit a writable FD
        // to the copied binary inode and trigger Linux ETXTBSY on exec.
        let status = Command::new("sh")
            .args(["-c", "cp \"$1\" \"$2\" && chmod 0755 \"$2\""])
            .arg("pace-copy-exec")
            .arg(src)
            .arg(dst)
            .status()?;
        assert!(
            status.success(),
            "failed to copy {} to {}",
            src.display(),
            dst.display()
        );
    }
    #[cfg(not(unix))]
    {
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

#[cfg(unix)]
fn set_executable_mode(path: &std::path::Path) -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn run_setup_systemd_with_env(
    bin: &std::path::Path,
    envs: &[(&str, &std::ffi::OsStr)],
) -> Result<String, Box<dyn Error>> {
    let mut cmd = Command::new(bin);
    cmd.args(["setup", "--systemd"])
        .env_remove("NO_COLOR")
        .env_remove("PACE_DESKTOP_BIN")
        .env_remove("APPIMAGE")
        .env_remove("APPDIR");
    for &(key, val) in envs {
        cmd.env(key, val);
    }
    let output = cmd.output()?;
    assert!(
        output.status.success(),
        "pace setup --systemd failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn cli_setup_systemd_resolves_launcher_and_quotes_spaces() -> Result<(), Box<dyn Error>> {
    use std::ffi::OsStr;

    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_pace"));

    let override_out = run_setup_systemd_with_env(
        bin,
        &[("PACE_DESKTOP_BIN", OsStr::new("/opt/my pace/pace-desktop"))],
    )?;
    assert!(
        override_out.contains("ExecStart=\"/opt/my pace/pace-desktop\" --autostart"),
        "{override_out}"
    );

    let appimage_out = run_setup_systemd_with_env(
        bin,
        &[(
            "APPIMAGE",
            OsStr::new("/home/user/My Apps/Pace_1.6.0.AppImage"),
        )],
    )?;
    assert!(
        appimage_out.contains("ExecStart=\"/home/user/My Apps/Pace_1.6.0.AppImage\" --autostart"),
        "{appimage_out}"
    );

    let tmp = tempfile::TempDir::new()?;
    let pace_name = if cfg!(windows) { "pace.exe" } else { "pace" };

    let isolated_dir = tmp.path().join("isolated");
    std::fs::create_dir_all(&isolated_dir)?;
    let isolated_pace = isolated_dir.join(pace_name);
    copy_executable_binary(bin, &isolated_pace)?;
    let fallback_out = run_setup_systemd_with_env(&isolated_pace, &[("PATH", OsStr::new(""))])?;
    assert!(
        fallback_out.contains("ExecStart=/usr/bin/pace-desktop --autostart"),
        "{fallback_out}"
    );

    #[cfg(unix)]
    {
        let spaced_dir = tmp.path().join("my pace install");
        std::fs::create_dir_all(&spaced_dir)?;
        let spaced_pace = spaced_dir.join(pace_name);
        copy_executable_binary(bin, &spaced_pace)?;
        let sibling_desktop = spaced_dir.join("pace-desktop");
        std::fs::write(&sibling_desktop, b"")?;
        set_executable_mode(&sibling_desktop)?;
        let sibling_out = run_setup_systemd_with_env(&spaced_pace, &[("PATH", OsStr::new(""))])?;
        let expected_sibling = format!(
            "ExecStart=\"{}\" --autostart",
            sibling_desktop.to_string_lossy().replace('\\', "\\\\")
        );
        assert!(
            sibling_out.contains(&expected_sibling),
            "expected `{expected_sibling}` in:\n{sibling_out}"
        );

        let path_dir = tmp.path().join("path-bin");
        std::fs::create_dir_all(&path_dir)?;
        let path_desktop = path_dir.join("pace-desktop");
        std::fs::write(&path_desktop, b"")?;
        set_executable_mode(&path_desktop)?;
        let path_out =
            run_setup_systemd_with_env(&isolated_pace, &[("PATH", path_dir.as_os_str())])?;
        let raw_path = path_desktop.to_string_lossy();
        let expected_path = if raw_path.contains([' ', '\\']) {
            format!(
                "ExecStart=\"{}\" --autostart",
                raw_path.replace('\\', "\\\\")
            )
        } else {
            format!("ExecStart={raw_path} --autostart")
        };
        assert!(
            path_out.contains(&expected_path),
            "expected `{expected_path}` in:\n{path_out}"
        );
    }

    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn cli_gui_reports_headless_error_without_display() -> Result<(), Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pace");
    let out = Command::new(bin)
        .arg("gui")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()?;
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr)?;
    assert!(
        stderr.contains("pace tui"),
        "expected headless hint to mention `pace tui`, got: {stderr}"
    );
    Ok(())
}

#[test]
fn cli_update_rejects_invalid_version_tag_offline() -> Result<(), Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pace");
    let out = Command::new(bin)
        .args(["update", "--check", "--version", "bad/tag"])
        .output()?;
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr)?;
    assert!(
        stderr.contains("invalid release version"),
        "expected invalid version message, got: {stderr}"
    );
    Ok(())
}

#[cfg(unix)]
const fn install_sh_mock_curl_script() -> &'static str {
    r#"#!/bin/sh
set -eu
out=""
write_url=0
while [ $# -gt 0 ]; do
  case "$1" in
    --) shift; break ;;
    --proto) shift 2 ;;
    -w) write_url=1; shift 2 ;;
    -o) out="$2"; shift 2 ;;
    --tlsv1.2|--globoff|-fsSL|-fsSLI) shift ;;
    https://*) break ;;
    *) printf 'unexpected curl option: %s\n' "$1" >&2; exit 3 ;;
  esac
done
if [ $# -ne 1 ] || [ -z "$out" ]; then
  printf 'invalid positional args or missing -o before --\n' >&2
  exit 3
fi
case "$1" in
  -*) printf 'positional url looks like option: %s\n' "$1" >&2; exit 3 ;;
esac
printf '%s\n' "$1" >> "${MOCK_CURL_LOG}"
if [ "$write_url" -eq 1 ]; then
  printf '%s' "$MOCK_LATEST_URL"
else
  cp "${MOCK_ASSETS_DIR}/${1##*/}" "$out"
fi
"#
}

#[cfg(unix)]
struct MockInstallEnv {
    _tmp: tempfile::TempDir,
    path_env: String,
    assets_dir: PathBuf,
    install_dir: PathBuf,
    curl_log: PathBuf,
    script_path: PathBuf,
    archive_name: String,
}

#[cfg(unix)]
fn write_executable_file(path: &std::path::Path, contents: &str) -> Result<(), Box<dyn Error>> {
    use std::io::Write as _;

    // Write via an ephemeral child process so no other thread's concurrent fork() in this test
    // binary can inherit a writable FD to the script inode and trigger Linux ETXTBSY on exec.
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("cat > \"$1\" && chmod 0755 \"$1\"")
        .arg("pace-write-exec")
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(contents.as_bytes())?;
    }
    let status = child.wait()?;
    assert!(status.success());
    Ok(())
}

#[cfg(unix)]
fn write_mock_tar_gz(
    dest_archive: &std::path::Path,
    bin_content: Option<&str>,
    symlink_target: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    let stage = tempfile::TempDir::new()?;
    let mut entries = Vec::new();
    if let Some(target) = symlink_target {
        std::fs::write(stage.path().join("decoy.txt"), "decoy")?;
        std::os::unix::fs::symlink(target, stage.path().join("pace"))?;
        entries.extend(["decoy.txt", "pace"]);
    } else if let Some(body) = bin_content {
        let bin = stage.path().join("pace");
        write_executable_file(&bin, body)?;
        entries.push("pace");
    }
    let status = Command::new("tar")
        .arg("-czf")
        .arg(dest_archive)
        .arg("-C")
        .arg(stage.path())
        .args(&entries)
        .status()?;
    assert!(status.success());
    Ok(())
}

#[cfg(unix)]
fn setup_mock_install_env(target: &str) -> Result<MockInstallEnv, Box<dyn Error>> {
    let tmp = tempfile::TempDir::new()?;
    let mock_bin = tmp.path().join("mock-bin");
    let assets_dir = tmp.path().join("assets");
    let install_dir = tmp.path().join("install-bin");
    let curl_log = tmp.path().join("curl.log");
    std::fs::create_dir_all(&mock_bin)?;
    std::fs::create_dir_all(&assets_dir)?;

    let mock_curl = mock_bin.join("curl");
    write_executable_file(&mock_curl, install_sh_mock_curl_script())?;

    let archive_name = format!("pace-v1.2.0-{target}.tar.gz");
    let archive_path = assets_dir.join(&archive_name);
    write_mock_tar_gz(
        &archive_path,
        Some("#!/bin/sh\necho \"pace 1.2.0\"\n"),
        None,
    )?;
    let archive_sha = pace_providers::update::sha256_hex(&std::fs::read(&archive_path)?);
    std::fs::write(
        assets_dir.join("SHA256SUMS.txt"),
        format!("{archive_sha}  {archive_name}\n"),
    )?;

    Ok(MockInstallEnv {
        _tmp: tmp,
        path_env: format!(
            "{}:{}",
            mock_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ),
        assets_dir,
        install_dir,
        curl_log,
        script_path: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../install.sh"),
        archive_name,
    })
}

#[cfg(unix)]
fn run_mock_install(
    env_cfg: &MockInstallEnv,
    version: &str,
) -> Result<std::process::Output, Box<dyn Error>> {
    Ok(Command::new("sh")
        .arg(&env_cfg.script_path)
        .env("PATH", &env_cfg.path_env)
        .env("PACE_INSTALL_DIR", &env_cfg.install_dir)
        .env("PACE_VERSION", version)
        .env("MOCK_ASSETS_DIR", &env_cfg.assets_dir)
        .env("MOCK_CURL_LOG", &env_cfg.curl_log)
        .output()?)
}

#[cfg(unix)]
#[test]
fn install_sh_downloads_verifies_and_rejects_bad_inputs() -> Result<(), Box<dyn Error>> {
    let Some(target) = pace_providers::update::current_cli_target_triple(
        std::env::consts::OS,
        std::env::consts::ARCH,
    ) else {
        return Ok(());
    };
    let env_cfg = setup_mock_install_env(target)?;

    let ok_out = run_mock_install(&env_cfg, "1.2.0")?;
    assert!(
        ok_out.status.success(),
        "install.sh failed: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert!(String::from_utf8_lossy(&ok_out.stdout).contains("Installed pace 1.2.0"));
    assert!(std::fs::read_to_string(env_cfg.install_dir.join("pace"))?.contains("pace 1.2.0"));

    // Multi-line PACE_VERSION must be rejected before invoking curl.
    std::fs::write(&env_cfg.curl_log, "")?;
    assert!(
        !run_mock_install(&env_cfg, "1.2.0\n/../../evil")?
            .status
            .success()
    );
    assert_eq!(std::fs::read_to_string(&env_cfg.curl_log)?, "");

    // Corrupted checksum must fail without clobbering existing pace binary.
    std::fs::write(
        env_cfg.assets_dir.join("SHA256SUMS.txt"),
        format!("{}  {}\n", "0".repeat(64), env_cfg.archive_name),
    )?;
    assert!(!run_mock_install(&env_cfg, "v1.2.0")?.status.success());
    assert!(std::fs::read_to_string(env_cfg.install_dir.join("pace"))?.contains("pace 1.2.0"));

    // Symlinked pace binary inside archive must be rejected cleanly.
    let archive_path = env_cfg.assets_dir.join(&env_cfg.archive_name);
    write_mock_tar_gz(&archive_path, None, Some("decoy.txt"))?;
    let sym_sha = pace_providers::update::sha256_hex(&std::fs::read(&archive_path)?);
    std::fs::write(
        env_cfg.assets_dir.join("SHA256SUMS.txt"),
        format!("{sym_sha}  {}\n", env_cfg.archive_name),
    )?;
    assert!(!run_mock_install(&env_cfg, "1.2.0")?.status.success());
    assert!(std::fs::read_to_string(env_cfg.install_dir.join("pace"))?.contains("pace 1.2.0"));

    Ok(())
}

#[cfg(unix)]
#[test]
fn install_sh_resolves_latest_redirect_and_rejects_bad_redirects() -> Result<(), Box<dyn Error>> {
    let Some(target) = pace_providers::update::current_cli_target_triple(
        std::env::consts::OS,
        std::env::consts::ARCH,
    ) else {
        return Ok(());
    };
    let env_cfg = setup_mock_install_env(target)?;

    let ok_out = Command::new("sh")
        .arg(&env_cfg.script_path)
        .env("PATH", &env_cfg.path_env)
        .env("PACE_INSTALL_DIR", &env_cfg.install_dir)
        .env_remove("PACE_VERSION")
        .env("MOCK_ASSETS_DIR", &env_cfg.assets_dir)
        .env("MOCK_CURL_LOG", &env_cfg.curl_log)
        .env(
            "MOCK_LATEST_URL",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0/",
        )
        .output()?;
    assert!(
        ok_out.status.success(),
        "unset PACE_VERSION failed: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert!(String::from_utf8_lossy(&ok_out.stdout).contains("Installed pace 1.2.0"));

    let bad_redirect = Command::new("sh")
        .arg(&env_cfg.script_path)
        .env("PATH", &env_cfg.path_env)
        .env("PACE_INSTALL_DIR", &env_cfg.install_dir)
        .env_remove("PACE_VERSION")
        .env("MOCK_ASSETS_DIR", &env_cfg.assets_dir)
        .env("MOCK_CURL_LOG", &env_cfg.curl_log)
        .env(
            "MOCK_LATEST_URL",
            "https://github.com/mattpjohnston/pace/releases/latest",
        )
        .output()?;
    assert!(!bad_redirect.status.success());

    Ok(())
}

fn run_isolated_pace(
    home: &std::path::Path,
    args: &[&str],
) -> Result<std::process::Output, Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pace");
    let out = Command::new(bin)
        .args(args)
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("PATH", "")
        .output()?;
    Ok(out)
}

#[test]
fn cli_inspect_preserves_retained_warning_after_refresh_and_doctor_json()
-> Result<(), Box<dyn Error>> {
    use pace_core::Clock as _;
    let home = tempfile::TempDir::new()?;
    let cache_dir = home.path().join(".cache").join("pace");
    std::fs::create_dir_all(&cache_dir)?;
    let now = pace_providers::SystemClock.now_unix_secs();
    let usage_path = cache_dir.join("usage.json");

    let initial_usage = serde_json::json!({
        "providers": {
            "claude-pro": {
                "plan_label": "Claude Pro",
                "account_label": "Personal",
                "observed_at_unix": now - 30,
                "windows": [{
                    "kind": "rolling_5h",
                    "used_ratio": 0.72,
                    "elapsed_ratio": 0.40,
                    "resets_at_unix": now + 10_800
                }]
            }
        }
    });
    std::fs::write(&usage_path, serde_json::to_string(&initial_usage)?)?;

    let status_1 = run_isolated_pace(home.path(), &["status", "--format", "json", "--fresh"])?;
    assert!(status_1.status.success());
    assert!(!String::from_utf8_lossy(&status_1.stderr).contains("WARN"));
    let snap_1: pace_core::DashboardSnapshot = serde_json::from_slice(&status_1.stdout)?;
    let obs_1 = snap_1
        .bottleneck
        .as_ref()
        .and_then(|b| b.observation_id.as_ref())
        .ok_or("missing obs_1")?
        .as_str()
        .to_owned();
    assert!(obs_1.starts_with("obs-"));
    assert_eq!(
        snap_1
            .bottleneck
            .as_ref()
            .and_then(|b| b.account_label.as_ref())
            .map(pace_core::NonEmptyLabel::as_str),
        Some("Personal")
    );

    let updated_usage = serde_json::json!({
        "providers": {
            "chatgpt-plus": {
                "plan_label": "ChatGPT Plus",
                "account_label": "Work",
                "observed_at_unix": now - 5,
                "windows": [{
                    "kind": "weekly_7d",
                    "used_ratio": 0.96,
                    "elapsed_ratio": 0.25,
                    "resets_at_unix": now + 400_000
                }]
            }
        }
    });
    std::fs::write(&usage_path, serde_json::to_string(&updated_usage)?)?;

    let doctor_out = run_isolated_pace(home.path(), &["doctor", "--json"])?;
    assert!(doctor_out.status.success());
    let snap_2: pace_core::DashboardSnapshot = serde_json::from_slice(&doctor_out.stdout)?;
    assert_eq!(
        snap_2.bottleneck.as_ref().map(|b| b.provider_id),
        Some(pace_core::ProviderId::ChatGptPlus)
    );

    let inspect_json = run_isolated_pace(home.path(), &["inspect", &obs_1, "--json"])?;
    assert!(inspect_json.status.success());
    let obs: pace_core::ObservedWarning = serde_json::from_slice(&inspect_json.stdout)?;
    assert_eq!(obs.observation_id.as_str(), obs_1);
    assert_eq!(obs.provider_id, pace_core::ProviderId::ClaudePro);
    assert_eq!(
        obs.account_label
            .as_ref()
            .map(pace_core::NonEmptyLabel::as_str),
        Some("Personal")
    );
    assert_eq!(obs.window.kind, pace_core::WindowKind::Rolling5h);
    assert_eq!(obs.window.used.percent_rounded(), 72);

    let inspect_text = run_isolated_pace(home.path(), &["inspect", &obs_1])?;
    assert!(inspect_text.status.success());
    let text = String::from_utf8_lossy(&inspect_text.stdout);
    assert!(text.contains(&obs_1) && text.contains("Personal") && text.contains("72% used"));
    assert!(!text.contains(&home.path().to_string_lossy().into_owned()));
    Ok(())
}

#[test]
fn cli_spend_renders_text_groupings_and_json_deterministically() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::TempDir::new()?;
    let home = tmp.path();

    // Seed Claude and Grok local logs inside the synthetic fixture home.
    let claude_dir = home.join(".claude/projects/-home-matt-repos-pace");
    std::fs::create_dir_all(&claude_dir)?;
    std::fs::write(
        claude_dir.join("session.jsonl"),
        concat!(
            r#"{"timestamp":"2025-12-06T12:00:00Z","cwd":"/home/user/repos/pace","message":{"id":"msg_1","model":"claude-sonnet-4-6","usage":{"input_tokens":500000,"output_tokens":100000,"cache_read_input_tokens":2000000,"cache_creation_input_tokens":0}}}"#,
            "\n"
        ),
    )?;

    let grok_dir = home.join(".grok/sessions/proj-hash/sess-1");
    std::fs::create_dir_all(&grok_dir)?;
    std::fs::write(
        grok_dir.join("summary.json"),
        r#"{"info":{"cwd":"/home/user/repos/baro"}}"#,
    )?;
    std::fs::write(
        grok_dir.join("updates.jsonl"),
        concat!(
            r#"{"timestamp":1764928800,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4.7-build":{"inputTokens":1200000,"outputTokens":100000,"cachedReadTokens":1000000,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":5100000000}}}}}}"#,
            "\n"
        ),
    )?;

    let home_str = home.to_string_lossy().into_owned();
    let json_out = run_pace(&[
        "spend",
        "--days",
        "14",
        "--json",
        "--fixture-dir",
        &home_str,
        "--now",
        "1765026000",
    ])?;
    let parsed: pace_core::SpendSnapshot = serde_json::from_str(&json_out)?;
    assert_eq!(parsed.window_days, 14);
    assert_eq!(parsed.by_provider.len(), 2);
    assert!(parsed.today.total_tokens > 0);
    assert!(parsed.period.cost_usd > parsed.today.cost_usd);

    let by_provider = run_pace(&[
        "spend",
        "--days",
        "14",
        "--by",
        "provider",
        "--fixture-dir",
        &home_str,
        "--now",
        "1765026000",
    ])?;
    assert!(by_provider.contains("pace spend — last 14d"));
    assert!(by_provider.contains("Claude"));
    assert!(by_provider.contains("Grok"));

    let by_model = run_pace(&[
        "spend",
        "--days",
        "14",
        "--by",
        "model",
        "--fixture-dir",
        &home_str,
        "--now",
        "1765026000",
    ])?;
    assert!(by_model.contains("claude-sonnet-4-6"));
    assert!(by_model.contains("grok-4.7-build"));

    let by_project = run_pace(&[
        "spend",
        "--days",
        "14",
        "--by",
        "project",
        "--fixture-dir",
        &home_str,
        "--now",
        "1765026000",
    ])?;
    assert!(by_project.contains("pace"));
    assert!(by_project.contains("baro"));

    let empty = tempfile::TempDir::new()?;
    let empty_out = run_pace(&[
        "spend",
        "--fixture-dir",
        &empty.path().to_string_lossy(),
        "--now",
        "1765026000",
    ])?;
    assert!(empty_out.contains("No local token usage logs found"));

    // Out-of-range `--days` must fail argument validation cleanly instead of silently clamping.
    let bin = env!("CARGO_BIN_EXE_pace");
    for bad_days in ["0", "91"] {
        let bad = Command::new(bin)
            .args(["spend", "--days", bad_days])
            .output()?;
        assert!(!bad.status.success(), "expected --days {bad_days} to fail");
    }

    Ok(())
}

#[test]
fn cli_spend_limits_long_columns_and_shows_unpriced_once() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::TempDir::new()?;
    let dir = tmp.path().join(".claude/projects/sample");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("session.jsonl"),
        concat!(
            r#"{"timestamp":"2025-12-06T12:00:00Z","cwd":"/tmp/long-project-name-that-will-overflow","message":{"id":"msg_long","model":"custom-model-name-that-exceeds-the-column","usage":{"input_tokens":1000}}}"#,
            "\n"
        ),
    )?;
    for (by, width) in [("model", 32), ("project", 24)] {
        let out = run_pace(&[
            "spend",
            "--days",
            "7",
            "--by",
            by,
            "--fixture-dir",
            &tmp.path().to_string_lossy(),
            "--now",
            "1765026000",
        ])?;
        let row = out
            .lines()
            .find(|line| line.contains("██"))
            .ok_or("missing spend row")?;
        let (label, reading) = row.split_once('█').ok_or("missing spend bar")?;
        assert_eq!(label.chars().count(), width + 3, "{row}");
        assert!(label.contains('…'), "{row}");
        if by == "model" {
            assert!(label.contains("… (Claude)"), "{row}");
        }
        assert_eq!(reading.matches("unpriced").count(), 1, "{row}");
    }
    Ok(())
}

#[test]
fn cli_spend_escapes_control_chars_in_text_only() -> Result<(), Box<dyn Error>> {
    // Control characters (newlines, ANSI ESC) in session-derived project/model labels must be
    // escaped in human-readable CLI tables while remaining intact in structured JSON output.
    let ctrl_tmp = tempfile::TempDir::new()?;
    let ctrl_claude = ctrl_tmp.path().join(".claude/projects/ctrl");
    std::fs::create_dir_all(&ctrl_claude)?;
    std::fs::write(
        ctrl_claude.join("session.jsonl"),
        concat!(
            r#"{"timestamp":"2025-12-06T12:00:00Z","cwd":"/tmp/evil\n\u001b[31mproj","message":{"id":"msg_ctrl","model":"claude-sonnet-4-6\n\u001b[31m","usage":{"input_tokens":1000,"output_tokens":100,"cache_read_input_tokens":0,"cache_write_input_tokens":0}}}"#,
            "\n"
        ),
    )?;
    let ctrl_home = ctrl_tmp.path().to_string_lossy().into_owned();
    let ctrl_proj_out = run_pace(&[
        "spend",
        "--days",
        "7",
        "--by",
        "project",
        "--fixture-dir",
        &ctrl_home,
        "--now",
        "1765026000",
    ])?;
    assert!(!ctrl_proj_out.contains('\u{1b}'));
    assert!(ctrl_proj_out.contains(r"evil\n\u{1b}[31mproj"));
    assert_eq!(ctrl_proj_out.matches("7d  ").count(), 1, "{ctrl_proj_out}");
    assert!(!ctrl_proj_out.contains("Cache saved"), "{ctrl_proj_out}");
    let ctrl_json_out = run_pace(&[
        "spend",
        "--days",
        "7",
        "--json",
        "--fixture-dir",
        &ctrl_home,
        "--now",
        "1765026000",
    ])?;
    let ctrl_parsed: pace_core::SpendSnapshot = serde_json::from_str(&ctrl_json_out)?;
    assert_eq!(
        ctrl_parsed.by_project[0].project.as_str(),
        "evil\n\u{1b}[31mproj"
    );

    // `--days 1` with usage yesterday and zero today must still print populated 7d totals.
    let yday_tmp = tempfile::TempDir::new()?;
    let yday_claude = yday_tmp.path().join(".claude/projects/p");
    std::fs::create_dir_all(&yday_claude)?;
    std::fs::write(
        yday_claude.join("s.jsonl"),
        concat!(
            r#"{"timestamp":"2025-12-05T12:00:00Z","cwd":"/home/user/repos/pace","message":{"id":"msg_y","model":"claude-sonnet-4-6","usage":{"input_tokens":1000000,"output_tokens":0,"cache_read_input_tokens":1600000,"cache_creation_input_tokens":0}}}"#,
            "\n"
        ),
    )?;
    let yday_out = run_pace(&[
        "spend",
        "--days",
        "1",
        "--fixture-dir",
        &yday_tmp.path().to_string_lossy(),
        "--now",
        "1765026000",
    ])?;
    assert!(
        yday_out.contains("7d  2.6M (est. $3.48)"),
        "got:\n{yday_out}"
    );
    assert!(
        !yday_out.contains("1d  "),
        "duplicate 1d horizon:\n{yday_out}"
    );
    assert!(yday_out.contains("No local token usage logs found in the last 1d window."));
    Ok(())
}

#[test]
fn cli_spend_respects_system_tz_env_and_cache_zone_key() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::TempDir::new()?;
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let event_day_secs = now_secs.saturating_sub(2 * 86_400);
    let utc_day = pace_core::unix_secs_to_ymd(event_day_secs, 0);
    let next_day = pace_core::unix_secs_to_ymd(event_day_secs.saturating_add(86_400), 0);
    let mut parts = utc_day.split('-');
    let (Some(yyyy), Some(mm), Some(dd)) = (parts.next(), parts.next(), parts.next()) else {
        return Err("invalid computed utc_day".into());
    };
    let codex_dir = tmp
        .path()
        .join(".codex/sessions")
        .join(yyyy)
        .join(mm)
        .join(dd);
    std::fs::create_dir_all(&codex_dir)?;
    let rollout_body = format!(
        concat!(
            r#"{{"type":"session_meta","timestamp":"{d}T20:00:00Z","payload":{{"id":"tz-1","cwd":"/src/pace"}}}}"#,
            "\n",
            r#"{{"type":"turn_context","timestamp":"{d}T20:00:00Z","payload":{{"cwd":"/src/pace","model":"gpt-5"}}}}"#,
            "\n",
            r#"{{"type":"event_msg","timestamp":"{d}T20:00:01Z","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":1000000,"output_tokens":0}}}}}}}}"#,
            "\n"
        ),
        d = utc_day,
    );
    std::fs::write(codex_dir.join("rollout-tz.jsonl"), rollout_body)?;
    let bin = env!("CARGO_BIN_EXE_pace");
    let cache_home = tmp.path().join(".cache");
    let empty_path = tmp.path().join("bin");
    std::fs::create_dir_all(&empty_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let stub = empty_path.join("opencode");
        std::fs::write(&stub, "#!/bin/sh\nexit 1\n")?;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))?;
    }

    let run_tz = |tz: &str| -> Result<serde_json::Value, Box<dyn Error>> {
        let out = Command::new(bin)
            .args(["spend", "--json", "--fresh", "--days", "7"])
            .env("HOME", tmp.path())
            .env("XDG_CACHE_HOME", &cache_home)
            .env("PATH", &empty_path)
            .env("TZ", tz)
            .output()?;
        assert!(
            out.status.success(),
            "pace spend TZ={tz} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    };
    let active_days = |snap: &serde_json::Value| -> Result<Vec<String>, Box<dyn Error>> {
        Ok(snap["daily"]
            .as_array()
            .ok_or("missing daily array")?
            .iter()
            .filter(|d| d["total_tokens"].as_u64().unwrap_or(0) > 0)
            .filter_map(|d| d["date"].as_str().map(ToOwned::to_owned))
            .collect())
    };

    let utc = run_tz("UTC")?;
    assert_eq!(utc["last_7d"]["total_tokens"], 1_000_000);
    assert_eq!(active_days(&utc)?, vec![utc_day]);

    let nz = run_tz("Pacific/Auckland")?;
    assert_eq!(nz["last_7d"]["total_tokens"], 1_000_000);
    assert_eq!(active_days(&nz)?, vec![next_day]);

    let ledger_path = cache_home.join("pace").join("token-ledger-v2.json");
    let ledger: serde_json::Value = serde_json::from_slice(&std::fs::read(ledger_path)?)?;
    assert_eq!(ledger["zone_key"], "Pacific/Auckland");
    Ok(())
}

#[cfg(unix)]
#[test]
fn cli_spend_isolates_xdg_data_home_with_trailing_space() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = tempfile::TempDir::new()?;
    let bin = env!("CARGO_BIN_EXE_pace");
    let cache_home = tmp.path().join(".cache");
    let data_plain = tmp.path().join("b");
    let data_space = tmp.path().join("b ");
    let fake_bin = tmp.path().join("bin");
    std::fs::create_dir_all(&data_plain)?;
    std::fs::create_dir_all(&data_space)?;
    std::fs::create_dir_all(&fake_bin)?;

    let stub = fake_bin.join("opencode");
    std::fs::write(
        &stub,
        concat!(
            "#!/bin/sh\n",
            "case \"$XDG_DATA_HOME\" in\n",
            "  *\"/b \") tok=12 ;;\n",
            "  *\"/b\") tok=2 ;;\n",
            "  *) exit 1 ;;\n",
            "esac\n",
            "today=$(date -u +%Y-%m-%d)\n",
            "printf '{\"activity\":[{\"date\":\"%s\",\"steps\":1}],\"models\":[{\"model\":{\"id\":\"gpt-4.1-mini\",\"providerID\":\"openai\"},\"tokens\":{\"input\":%s,\"output\":0,\"reasoning\":0,\"cache\":{\"read\":0,\"write\":0}}}]}' \"$today\" \"$tok\"\n",
        ),
    )?;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))?;

    let run_profile = |data_dir: &std::path::Path, fresh: bool| -> Result<u64, Box<dyn Error>> {
        let mut args = vec!["spend", "--json", "--days", "7"];
        if fresh {
            args.push("--fresh");
        }
        let out = Command::new(bin)
            .args(&args)
            .env("HOME", tmp.path())
            .env("XDG_CACHE_HOME", &cache_home)
            .env("XDG_DATA_HOME", data_dir)
            .env("PATH", &fake_bin)
            .env("TZ", "UTC")
            .output()?;
        assert!(
            out.status.success(),
            "pace spend data={} fresh={fresh} failed: {}",
            data_dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        let snap: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        snap["today"]["total_tokens"]
            .as_u64()
            .ok_or_else(|| "missing today.total_tokens".into())
    };

    assert_eq!(run_profile(&data_plain, false)?, 2);
    assert_eq!(run_profile(&data_space, false)?, 12);
    assert_eq!(run_profile(&data_space, true)?, 12);
    assert_eq!(run_profile(&data_plain, false)?, 2);
    Ok(())
}

#[test]
fn cli_copilot_status_doctor_inspect_and_spend_work_end_to_end() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::TempDir::new()?;
    let now = 1_798_048_800_u64;
    let cache_dir = tmp.path().join(".cache/pace");
    std::fs::create_dir_all(&cache_dir)?;
    std::fs::write(
        cache_dir.join("usage.json"),
        format!(
            r#"{{
              "providers": {{
                "github_copilot": {{
                  "plan_label": "Copilot Student",
                  "observed_at_unix": {now},
                  "windows": [{{
                    "kind": "monthly",
                    "pool_label": "Premium",
                    "used_ratio": 0.85,
                    "resets_at_iso": "2027-01-01T00:00:00Z",
                    "window_secs": 2678400
                  }}]
                }}
              }}
            }}"#
        ),
    )?;
    let copilot_sess = tmp.path().join(".copilot/session-state/cli-sess-1");
    std::fs::create_dir_all(&copilot_sess)?;
    std::fs::write(
        copilot_sess.join("workspace.yaml"),
        "id: cli-sess-1\ncwd: /src/pace\n",
    )?;
    std::fs::write(
        copilot_sess.join("events.jsonl"),
        concat!(
            r#"{"type":"session.start","timestamp":"2026-12-23T17:00:00.000Z","data":{"sessionId":"cli-sess-1","selectedModel":"gpt-6.2-sol"}}"#,
            "\n",
            r#"{"type":"session.shutdown","timestamp":"2026-12-23T17:30:00.000Z","data":{"totalPremiumRequests":1,"totalNanoAiu":0,"modelMetrics":{"gpt-6.2-sol":{"requests":{"count":1,"cost":1},"usage":{"inputTokens":4000,"outputTokens":500,"cacheReadTokens":1000,"cacheWriteTokens":0}}}}}"#,
            "\n"
        ),
    )?;

    let fixture = tmp.path().to_string_lossy().into_owned();
    let now_str = now.to_string();

    let status_text = run_pace(&[
        "status",
        "--format",
        "text",
        "--fixture-dir",
        &fixture,
        "--now",
        &now_str,
    ])?;
    assert!(status_text.contains("Copilot"), "{status_text}");
    assert!(status_text.contains("85%"), "{status_text}");

    let doctor = run_pace(&["doctor", "--fixture-dir", &fixture, "--now", &now_str])?;
    assert!(doctor.contains("github-copilot"), "{doctor}");
    assert!(doctor.contains("Copilot Student"), "{doctor}");

    let inspect = run_pace(&["inspect", "--fixture-dir", &fixture, "--now", &now_str])?;
    assert!(inspect.contains("Copilot Student"), "{inspect}");
    assert!(inspect.contains("Premium"), "{inspect}");

    let spend_json = run_pace(&[
        "spend",
        "--json",
        "--days",
        "7",
        "--fixture-dir",
        &fixture,
        "--now",
        &now_str,
    ])?;
    let spend: pace_core::SpendSnapshot = serde_json::from_str(&spend_json)?;
    assert_eq!(spend.today.total_tokens, 4_500);
    assert!(
        spend
            .by_provider
            .iter()
            .any(|p| p.provider_id == pace_core::ProviderId::GitHubCopilot)
    );
    Ok(())
}

#[test]
fn cli_usage_alias_matches_spend_and_renders_token_split_and_active_rate()
-> Result<(), Box<dyn Error>> {
    let tmp = tempfile::TempDir::new()?;
    let home = tmp.path();
    let claude_dir = home.join(".claude/projects/-home-matt-repos-pace");
    std::fs::create_dir_all(&claude_dir)?;
    // Event 2m before now (1765026000 = 2025-12-06T13:00:00Z -> 12:58:00Z).
    std::fs::write(
        claude_dir.join("session.jsonl"),
        concat!(
            r#"{"timestamp":"2025-12-06T12:58:00Z","cwd":"/home/user/repos/pace","message":{"id":"msg_recent","model":"claude-sonnet-4-6","usage":{"input_tokens":500000,"output_tokens":100000,"cache_read_input_tokens":2000000,"cache_creation_input_tokens":400000}}}"#,
            "\n"
        ),
    )?;
    let codex_dir = home.join(".codex/sessions/2025/12/06");
    std::fs::create_dir_all(&codex_dir)?;
    std::fs::write(
        codex_dir.join("rollout-recent.jsonl"),
        concat!(
            r#"{"type":"session_meta","timestamp":"2025-12-06T12:57:00Z","payload":{"id":"codex-cli-1","cwd":"/home/user/repos/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2025-12-06T12:57:05Z","payload":{"model":"gpt-5.4"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2025-12-06T12:59:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200000,"cached_input_tokens":100000,"output_tokens":80000,"reasoning_output_tokens":30000}}}}"#,
            "\n"
        ),
    )?;

    let home_str = home.to_string_lossy().into_owned();
    let spend_json = run_pace(&[
        "spend",
        "--days",
        "7",
        "--json",
        "--fixture-dir",
        &home_str,
        "--now",
        "1765026000",
    ])?;
    let usage_json = run_pace(&[
        "usage",
        "--days",
        "7",
        "--json",
        "--fixture-dir",
        &home_str,
        "--now",
        "1765026000",
    ])?;
    assert_eq!(spend_json, usage_json);
    let parsed: pace_core::SpendSnapshot = serde_json::from_str(&usage_json)?;
    // 3_000_000 (Claude) + 280_000 (Codex) = 3_280_000 / 5 = 656_000 tok/min.
    assert_eq!(parsed.recent_tokens_per_min, Some(656_000));
    let today_bucket = parsed.daily.last().ok_or("missing today bucket")?;
    assert_eq!(today_bucket.tokens, parsed.today.tokens);
    assert_eq!(today_bucket.tokens.total(), today_bucket.total_tokens);

    let usage_text = run_pace(&[
        "usage",
        "--days",
        "7",
        "--fixture-dir",
        &home_str,
        "--now",
        "1765026000",
    ])?;
    assert!(usage_text.contains("656K tok/min"), "{usage_text}");
    assert!(
        usage_text.contains(
            "tokens in 600K · out 150K · cache read 2.1M · cache write 400K · reasoning 30.0K"
        ),
        "{usage_text}"
    );

    // 10m later -> idle -> tok/min omitted.
    let idle_text = run_pace(&[
        "usage",
        "--days",
        "7",
        "--fixture-dir",
        &home_str,
        "--now",
        "1765026600",
    ])?;
    assert!(!idle_text.contains("tok/min"), "{idle_text}");
    Ok(())
}

#[test]
fn cli_honors_no_color_spec_for_tmux_and_structured_status() -> Result<(), Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pace");
    let fixture = full_active_fixture_dir();
    let status_tmux_args = [
        "status",
        "--format",
        "tmux",
        "--fixture-dir",
        &fixture,
        "--now",
        "1765000000",
    ];

    // NO_COLOR=1, NO_COLOR=0, NO_COLOR=true (any non-empty value) strip tmux directives while keeping markers.
    for val in ["1", "0", "true"] {
        let out = Command::new(bin)
            .args(status_tmux_args)
            .env("NO_COLOR", val)
            .output()?;
        assert!(out.status.success());
        let stdout = String::from_utf8(out.stdout)?;
        assert_eq!(stdout.trim(), "Claude 72% · 3h 00m ! +4~");
        assert!(
            !stdout.contains("#[fg=") && !stdout.contains("#[default]"),
            "NO_COLOR={val} leaked tmux color directive: {stdout:?}"
        );
    }

    // Empty NO_COLOR="" preserves default tmux color directives per https://no-color.org/.
    let empty_tmux = Command::new(bin)
        .args(status_tmux_args)
        .env("NO_COLOR", "")
        .output()?;
    assert!(empty_tmux.status.success());
    let empty_tmux_stdout = String::from_utf8(empty_tmux.stdout)?;
    assert_eq!(
        empty_tmux_stdout.trim(),
        "#[fg=colour214,bold]Claude 72% · 3h 00m ! +4~#[default]"
    );

    // Structured & plain formats remain valid and ANSI-free under NO_COLOR=1.
    for fmt in ["json", "toon", "waybar", "text", "starship"] {
        let out = Command::new(bin)
            .args([
                "status",
                "--format",
                fmt,
                "--fixture-dir",
                &fixture,
                "--now",
                "1765000000",
            ])
            .env("NO_COLOR", "1")
            .output()?;
        assert!(out.status.success());
        let stdout = String::from_utf8(out.stdout)?;
        assert!(
            !stdout.contains('\u{1b}'),
            "NO_COLOR=1 leaked ANSI escape in format {fmt}: {stdout:?}"
        );
        if fmt == "json" || fmt == "waybar" {
            let _: serde_json::Value = serde_json::from_str(&stdout)?;
        }
    }

    Ok(())
}

#[test]
fn cli_honors_no_color_spec_for_clap_help_and_verbose_logs() -> Result<(), Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pace");
    let fixture = full_active_fixture_dir();

    // clap --help, subcommand --help, and parse errors strip ANSI under NO_COLOR=1 even with CLICOLOR_FORCE=1,
    // while NO_COLOR="" preserves default colored clap output when forced.
    for help_args in [&["--help"][..], &["status", "--help"][..]] {
        let no_color_help = Command::new(bin)
            .args(help_args)
            .env("NO_COLOR", "1")
            .env("CLICOLOR_FORCE", "1")
            .output()?;
        assert!(no_color_help.status.success());
        let stdout = String::from_utf8(no_color_help.stdout)?;
        assert!(
            !stdout.contains('\u{1b}'),
            "NO_COLOR=1 leaked ANSI escape in `pace {help_args:?}`: {stdout:?}"
        );

        let empty_color_help = Command::new(bin)
            .args(help_args)
            .env("NO_COLOR", "")
            .env("CLICOLOR_FORCE", "1")
            .output()?;
        assert!(empty_color_help.status.success());
        let empty_stdout = String::from_utf8(empty_color_help.stdout)?;
        assert!(
            empty_stdout.contains('\u{1b}'),
            "expected NO_COLOR=\"\" with CLICOLOR_FORCE=1 to preserve clap ANSI styling in `pace {help_args:?}`"
        );
    }

    let no_color_err = Command::new(bin)
        .arg("--definitely-invalid-flag")
        .env("NO_COLOR", "1")
        .env("CLICOLOR_FORCE", "1")
        .output()?;
    assert!(!no_color_err.status.success());
    let err_stderr = String::from_utf8(no_color_err.stderr)?;
    assert!(
        !err_stderr.contains('\u{1b}'),
        "NO_COLOR=1 leaked ANSI escape in clap error: {err_stderr:?}"
    );

    // --verbose and PACE_LOG stderr logs omit ANSI escapes under NO_COLOR=1 and keep them under NO_COLOR="".
    let status_args = [
        "status",
        "--format",
        "text",
        "--fixture-dir",
        &fixture,
        "--now",
        "1765000000",
    ];
    let verbose_no_color = Command::new(bin)
        .arg("--verbose")
        .args(status_args)
        .env("NO_COLOR", "1")
        .output()?;
    assert!(verbose_no_color.status.success());
    let verbose_nc_stderr = String::from_utf8(verbose_no_color.stderr)?;
    assert!(
        verbose_nc_stderr.contains("running pace status"),
        "expected verbose log line, got: {verbose_nc_stderr:?}"
    );
    assert!(
        !verbose_nc_stderr.contains('\u{1b}'),
        "NO_COLOR=1 leaked ANSI escape in --verbose stderr: {verbose_nc_stderr:?}"
    );

    let env_log_no_color = Command::new(bin)
        .args(status_args)
        .env("PACE_LOG", "info")
        .env("NO_COLOR", "1")
        .output()?;
    assert!(env_log_no_color.status.success());
    let env_log_stderr = String::from_utf8(env_log_no_color.stderr)?;
    assert!(env_log_stderr.contains("running pace status"));
    assert!(
        !env_log_stderr.contains('\u{1b}'),
        "NO_COLOR=1 leaked ANSI escape in PACE_LOG stderr: {env_log_stderr:?}"
    );

    let verbose_empty_no_color = Command::new(bin)
        .arg("--verbose")
        .args(status_args)
        .env("NO_COLOR", "")
        .output()?;
    assert!(verbose_empty_no_color.status.success());
    let verbose_empty_stderr = String::from_utf8(verbose_empty_no_color.stderr)?;
    assert!(verbose_empty_stderr.contains("running pace status"));
    assert!(
        verbose_empty_stderr.contains('\u{1b}'),
        "expected NO_COLOR=\"\" to preserve default tracing ANSI escapes: {verbose_empty_stderr:?}"
    );

    Ok(())
}

#[cfg(unix)]
fn sgr_params_contain_color(params: &str) -> bool {
    for part in params.split(';') {
        let primary = part.split(':').next().unwrap_or("");
        let code = if primary.is_empty() {
            0_u16
        } else {
            primary.parse::<u16>().unwrap_or(0)
        };
        if matches!(
            code,
            30..=38 | 40..=48 | 58 | 90..=97 | 100..=107
        ) {
            return true;
        }
    }
    false
}

#[cfg(unix)]
fn collect_ansi_color_escapes(raw: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let mut i = 0_usize;
    while i < raw.len() {
        if raw[i] != 0x1b {
            i += 1;
            continue;
        }
        match raw.get(i + 1) {
            Some(b'[') => {
                let start = i;
                let mut j = i + 2;
                while j < raw.len() && !(0x40..=0x7e).contains(&raw[j]) {
                    j += 1;
                }
                if j < raw.len() {
                    if raw[j] == b'm' {
                        let params = String::from_utf8_lossy(&raw[i + 2..j]);
                        if sgr_params_contain_color(&params) {
                            found.push(String::from_utf8_lossy(&raw[start..=j]).into_owned());
                        }
                    }
                    i = j + 1;
                } else {
                    break;
                }
            }
            Some(b']') => {
                let start = i;
                let mut j = i + 2;
                while j < raw.len()
                    && raw[j] != 0x07
                    && !(raw[j] == 0x1b && raw.get(j + 1) == Some(&b'\\'))
                {
                    j += 1;
                }
                let body = String::from_utf8_lossy(&raw[i + 2..j]);
                if body.starts_with("4;")
                    || body.starts_with("10;")
                    || body.starts_with("11;")
                    || body.starts_with("12;")
                {
                    found.push(String::from_utf8_lossy(&raw[start..j]).into_owned());
                }
                i = if raw.get(j) == Some(&0x1b) {
                    j + 2
                } else {
                    j + 1
                };
            }
            _ => {
                i += 1;
            }
        }
    }
    found
}

#[cfg(unix)]
fn strip_ansi_csi(raw: &[u8]) -> String {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0_usize;
    while i < raw.len() {
        if raw[i] == 0x1b && raw.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < raw.len() && !(0x40..=0x7e).contains(&raw[i]) {
                i += 1;
            }
            if i < raw.len() {
                i += 1;
            }
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(unix)]
fn run_pace_tui_in_pty(fixture: &str, no_color: Option<&str>) -> Result<Vec<u8>, Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pace");
    let script = r#"
import fcntl, os, pty, re, select, struct, subprocess, sys, termios, time

bin_path, fixture_dir, now_str = sys.argv[1], sys.argv[2], sys.argv[3]
master_fd, slave_fd = pty.openpty()
fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
os.set_blocking(master_fd, False)

proc = subprocess.Popen(
    [bin_path, "tui", "--fixture-dir", fixture_dir, "--now", now_str],
    stdin=slave_fd,
    stdout=slave_fd,
    stderr=slave_fd,
    close_fds=True,
)
os.close(slave_fd)

csi_re = re.compile(rb"\x1b\[[0-9;?]*[ -/]*[@-~]")
captured = bytearray()

def read_until(marker: bytes, timeout: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        r, _, _ = select.select([master_fd], [], [], 0.05)
        if r:
            try:
                chunk = os.read(master_fd, 65536)
                if not chunk:
                    break
                captured.extend(chunk)
            except BlockingIOError:
                pass
            except OSError:
                break
        if marker in csi_re.sub(b"", bytes(captured)):
            return True
        if proc.poll() is not None:
            break
    return marker in csi_re.sub(b"", bytes(captured))

try:
    if not read_until(b"HUD"):
        sys.stderr.write("timed out waiting for HUD frame\n")
        sys.exit(2)
    os.write(master_fd, b"\t")
    if not read_until(b"INSPECTOR"):
        sys.stderr.write("timed out waiting for INSPECTOR frame\n")
        sys.exit(3)
    os.write(master_fd, b"s")
    if not read_until(b"SPEND"):
        sys.stderr.write("timed out waiting for SPEND frame\n")
        sys.exit(4)
    os.write(master_fd, b"q")
    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        r, _, _ = select.select([master_fd], [], [], 0.05)
        if r:
            try:
                chunk = os.read(master_fd, 65536)
                if not chunk:
                    break
                captured.extend(chunk)
            except BlockingIOError:
                pass
            except OSError:
                break
        if proc.poll() is not None:
            break
    rc = proc.wait(timeout=2.0)
    if rc != 0:
        sys.stderr.write(f"pace tui exited with {rc}\n")
        sys.exit(rc)
finally:
    if proc.poll() is None:
        proc.kill()
        proc.wait()
    os.close(master_fd)

sys.stdout.buffer.write(captured)
"#;

    let mut cmd = Command::new("python3");
    cmd.arg("-c")
        .arg(script)
        .arg(bin)
        .arg(fixture)
        .arg("1765000000")
        .env("TERM", "xterm-256color");
    match no_color {
        Some(val) => {
            cmd.env("NO_COLOR", val);
        }
        None => {
            cmd.env_remove("NO_COLOR");
        }
    }
    let out = cmd.output()?;
    assert!(
        out.status.success(),
        "PTY smoke run (NO_COLOR={no_color:?}) failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

#[cfg(unix)]
#[test]
fn cli_tui_pty_smoke_test_honors_no_color_and_emits_color_by_default() -> Result<(), Box<dyn Error>>
{
    let fixture = full_active_fixture_dir();

    // Under NO_COLOR=1, real `pace tui` across HUD, Inspector, and Spend views emits zero ANSI
    // color escapes while rendering all quota content cleanly.
    let no_color_raw = run_pace_tui_in_pty(&fixture, Some("1"))?;
    let no_color_text = strip_ansi_csi(&no_color_raw);
    assert!(
        no_color_text.contains("Claude") && no_color_text.contains("72%"),
        "expected rendered Claude 72% quota in PTY output, got: {no_color_text:?}"
    );
    assert!(no_color_text.contains("INSPECTOR"));
    assert!(no_color_text.contains("SPEND"));
    let leaked_colors = collect_ansi_color_escapes(&no_color_raw);
    assert!(
        leaked_colors.is_empty(),
        "NO_COLOR=1 leaked ANSI color escapes in real PTY TUI output: {leaked_colors:?}"
    );

    // Negative control: with NO_COLOR unset (and empty NO_COLOR=""), real PTY TUI output DOES emit
    // ANSI color SGR sequences for the burning-hot/active quota state.
    for color_env in [None, Some("")] {
        let colored_raw = run_pace_tui_in_pty(&fixture, color_env)?;
        let colored_text = strip_ansi_csi(&colored_raw);
        assert!(colored_text.contains("Claude") && colored_text.contains("72%"));
        let color_escapes = collect_ansi_color_escapes(&colored_raw);
        assert!(
            !color_escapes.is_empty(),
            "expected real PTY TUI output with NO_COLOR={color_env:?} to emit ANSI color escapes"
        );
    }

    Ok(())
}

fn run_budget_isolated(
    fake_home: &std::path::Path,
    args: &[&str],
) -> Result<std::process::Output, Box<dyn Error>> {
    Ok(Command::new(env!("CARGO_BIN_EXE_pace"))
        .args(args)
        .env("HOME", fake_home)
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .env("XDG_CACHE_HOME", fake_home.join(".cache"))
        .output()?)
}

#[test]
fn cli_budget_rejects_invalid_inputs_with_exit_2() -> Result<(), Box<dyn Error>> {
    let fake_home = tempfile::TempDir::new()?;
    let fixture = tempfile::TempDir::new()?;
    let fixture_str = fixture.path().to_string_lossy().into_owned();

    let bad_provider = run_budget_isolated(
        fake_home.path(),
        &[
            "budget",
            "set",
            "unknown-ai",
            "10/day",
            "--fixture-dir",
            &fixture_str,
        ],
    )?;
    assert_eq!(bad_provider.status.code(), Some(2));
    let bad_provider_err = String::from_utf8(bad_provider.stderr)?;
    assert!(bad_provider_err.contains("opencode-go") && bad_provider_err.contains("claude"));

    for bad_spec in ["0/day", "10/week", "bad"] {
        let out = run_budget_isolated(
            fake_home.path(),
            &[
                "budget",
                "set",
                "opencode",
                bad_spec,
                "--fixture-dir",
                &fixture_str,
            ],
        )?;
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {bad_spec}");
    }
    let bad_neg = run_budget_isolated(
        fake_home.path(),
        &[
            "budget",
            "set",
            "opencode",
            "--",
            "-5/day",
            "--fixture-dir",
            &fixture_str,
        ],
    )?;
    assert_eq!(bad_neg.status.code(), Some(2));

    let bad_period = run_budget_isolated(
        fake_home.path(),
        &[
            "budget",
            "unset",
            "opencode",
            "--period",
            "year",
            "--fixture-dir",
            &fixture_str,
        ],
    )?;
    assert_eq!(bad_period.status.code(), Some(2));
    assert!(!fake_home.path().join(".config/pace/budgets.json").exists());
    Ok(())
}

fn assert_budget_status_and_doctor(
    fake_home: &std::path::Path,
    fixture_str: &str,
) -> Result<(), Box<dyn Error>> {
    let status_out = run_budget_isolated(
        fake_home,
        &[
            "status",
            "--format",
            "json",
            "--fixture-dir",
            fixture_str,
            "--now",
            "1765000000",
        ],
    )?;
    assert!(status_out.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout)?;
    let oc = status_json["providers"]
        .as_array()
        .ok_or("missing providers")?
        .iter()
        .find(|p| p["id"].as_str() == Some("open_code_go"))
        .ok_or("missing open_code_go")?;
    assert_eq!(oc["state"]["status"].as_str(), Some("degraded"));
    assert!(
        oc["state"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("unavailable"))
    );

    let codex = status_json["providers"]
        .as_array()
        .ok_or("missing providers")?
        .iter()
        .find(|p| p["id"].as_str() == Some("chat_gpt_plus"))
        .ok_or("missing chat_gpt_plus")?;
    assert_eq!(codex["quota_model"].as_str(), Some("credit_balance"));
    assert_eq!(codex["state"]["status"].as_str(), Some("active"));
    let codex_win = &codex["state"]["windows"][0];
    assert_eq!(codex_win["kind"].as_str(), Some("daily_api"));
    assert_eq!(codex_win["pool_label"].as_str(), Some("Daily budget"));
    assert!(codex_win["elapsed"].as_f64().is_some());
    assert_eq!(codex_win["cost_usd"].as_f64(), Some(0.0));
    assert_eq!(codex_win["budget_usd"].as_f64(), Some(10.0));
    assert_eq!(codex_win["pace"]["kind"].as_str(), Some("on_pace"));

    let doctor_out = run_budget_isolated(
        fake_home,
        &[
            "doctor",
            "--fixture-dir",
            fixture_str,
            "--now",
            "1765000000",
        ],
    )?;
    assert!(doctor_out.status.success());
    assert!(String::from_utf8(doctor_out.stdout)?.contains("model=credit_balance"));
    Ok(())
}

fn seed_budget_rules(
    fake_home: &std::path::Path,
    fixture_str: &str,
    cache_snap: &std::path::Path,
) -> Result<(), Box<dyn Error>> {
    let cases: [(&str, &str, Option<&str>, Option<&str>); 4] = [
        (
            "opencode",
            "10/day",
            None,
            Some("(all accounts) day budget to $10"),
        ),
        ("claude", "2.50/month", Some("Work"), None),
        (
            "opencode",
            "20/month",
            Some("default"),
            Some("(default) month budget to $20"),
        ),
        ("codex", "10/day", None, None),
    ];
    for (idx, (prov, spec, acct, expect)) in cases.into_iter().enumerate() {
        let mut args = vec!["budget", "set", prov, spec];
        if let Some(label) = acct {
            args.extend(["--account", label]);
        }
        args.extend(["--fixture-dir", fixture_str]);
        let out = run_budget_isolated(fake_home, &args)?;
        assert!(
            out.status.success(),
            "budget set {prov} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if idx == 0 {
            assert!(
                !cache_snap.exists(),
                "expected last-snapshot.json invalidation"
            );
        }
        if let Some(needle) = expect {
            assert!(String::from_utf8(out.stdout)?.contains(needle));
        }
    }
    Ok(())
}

#[test]
fn cli_budget_lifecycle_attaches_promotes_and_isolates_home() -> Result<(), Box<dyn Error>> {
    let fake_home = tempfile::TempDir::new()?;
    let fixture = tempfile::TempDir::new()?;
    let fixture_str = fixture.path().to_string_lossy().into_owned();
    let cache_snap = fixture.path().join(".cache/pace/last-snapshot.json");
    std::fs::create_dir_all(cache_snap.parent().ok_or("missing cache parent")?)?;
    std::fs::write(&cache_snap, "{}")?;

    let empty_list = run_budget_isolated(
        fake_home.path(),
        &["budget", "list", "--fixture-dir", &fixture_str],
    )?;
    assert!(empty_list.status.success());
    assert!(String::from_utf8(empty_list.stdout)?.contains("No local spend budgets configured"));
    seed_budget_rules(fake_home.path(), &fixture_str, &cache_snap)?;

    let list_json = run_budget_isolated(
        fake_home.path(),
        &["budget", "list", "--json", "--fixture-dir", &fixture_str],
    )?;
    assert!(list_json.status.success());
    let cfg: pace_core::BudgetConfig = serde_json::from_slice(&list_json.stdout)?;
    assert_eq!(cfg.rules.len(), 4);
    assert_eq!(cfg.rules[0].provider_id, pace_core::ProviderId::OpenCodeGo);
    assert_eq!(cfg.rules[0].period, pace_core::BudgetPeriod::Daily);
    assert_eq!(cfg.rules[0].limit_usd, pace_core::UsdAmount::new(10.0)?);

    let list_text = run_budget_isolated(
        fake_home.path(),
        &["budget", "list", "--fixture-dir", &fixture_str],
    )?;
    let list_str = String::from_utf8(list_text.stdout)?;
    assert!(
        list_str.contains("opencode-go") && list_str.contains("(all)") && list_str.contains("$10")
    );
    assert!(list_str.contains("default") && list_str.contains("$20"));
    assert!(
        list_str.contains("claude-pro") && list_str.contains("Work") && list_str.contains("$2.50")
    );
    for line in list_str.lines() {
        assert_eq!(
            line,
            line.trim_end(),
            "unexpected trailing whitespace: {line:?}"
        );
    }

    assert_budget_status_and_doctor(fake_home.path(), &fixture_str)?;
    assert_budget_unset_and_isolation(fake_home.path(), &fixture_str, &cache_snap)
}

fn assert_budget_unset_and_isolation(
    fake_home: &std::path::Path,
    fixture_str: &str,
    cache_snap: &std::path::Path,
) -> Result<(), Box<dyn Error>> {
    std::fs::write(cache_snap, "{}")?;
    let unset_out = run_budget_isolated(
        fake_home,
        &["budget", "unset", "opencode", "--fixture-dir", fixture_str],
    )?;
    assert!(unset_out.status.success());
    assert!(
        String::from_utf8(unset_out.stdout)?
            .contains("Removed 1 budget rule for opencode-go (all accounts).")
    );
    assert!(!cache_snap.exists());

    // Literal `--account default` rule remains untouched when unscoped rule is removed.
    let remain_json = run_budget_isolated(
        fake_home,
        &["budget", "list", "--json", "--fixture-dir", fixture_str],
    )?;
    let remain_cfg: pace_core::BudgetConfig = serde_json::from_slice(&remain_json.stdout)?;
    assert_eq!(remain_cfg.rules.len(), 3);

    let unset_miss = run_budget_isolated(
        fake_home,
        &["budget", "unset", "opencode", "--fixture-dir", fixture_str],
    )?;
    assert!(unset_miss.status.success());
    assert!(
        String::from_utf8(unset_miss.stdout)?
            .contains("No matching budget rule found for opencode-go (all accounts).")
    );
    assert!(!fake_home.join(".config/pace/budgets.json").exists());
    assert!(!fake_home.join(".cache/pace/last-snapshot.json").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn cli_budget_rejects_symlinked_parent_dirs_without_touching_target() -> Result<(), Box<dyn Error>>
{
    let victim = tempfile::TempDir::new()?;
    let victim_cfg_pace = victim.path().join(".config/pace");
    let victim_cache_pace = victim.path().join(".cache/pace");
    std::fs::create_dir_all(&victim_cfg_pace)?;
    std::fs::create_dir_all(&victim_cache_pace)?;
    let victim_budgets = victim_cfg_pace.join("budgets.json");
    let victim_snap = victim_cache_pace.join("last-snapshot.json");
    std::fs::write(&victim_budgets, r#"{"schema_version":1,"rules":[]}"#)?;
    std::fs::write(&victim_snap, r#"{"sentinel":true}"#)?;

    let fixture = tempfile::TempDir::new()?;
    let fixture_str = fixture.path().to_string_lossy().into_owned();
    std::os::unix::fs::symlink(
        victim.path().join(".config"),
        fixture.path().join(".config"),
    )?;
    std::os::unix::fs::symlink(victim.path().join(".cache"), fixture.path().join(".cache"))?;

    let fake_home = tempfile::TempDir::new()?;
    for args in [
        vec!["budget", "list", "--fixture-dir", &fixture_str],
        vec![
            "budget",
            "set",
            "opencode",
            "10/day",
            "--fixture-dir",
            &fixture_str,
        ],
        vec!["budget", "unset", "opencode", "--fixture-dir", &fixture_str],
    ] {
        let out = run_budget_isolated(fake_home.path(), &args)?;
        assert!(
            !out.status.success(),
            "expected symlink rejection for {args:?}, stdout={:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("symlink"),
            "expected symlink message in stderr for {args:?}, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        std::fs::read_to_string(&victim_budgets)?,
        r#"{"schema_version":1,"rules":[]}"#
    );
    assert_eq!(
        std::fs::read_to_string(&victim_snap)?,
        r#"{"sentinel":true}"#
    );

    // Also reject when only `.cache` is symlinked so `set` never modifies `budgets.json`.
    let cache_only = tempfile::TempDir::new()?;
    let cache_only_str = cache_only.path().to_string_lossy().into_owned();
    std::os::unix::fs::symlink(
        victim.path().join(".cache"),
        cache_only.path().join(".cache"),
    )?;
    let set_cache_sym = run_budget_isolated(
        fake_home.path(),
        &[
            "budget",
            "set",
            "opencode",
            "10/day",
            "--fixture-dir",
            &cache_only_str,
        ],
    )?;
    assert!(!set_cache_sym.status.success());
    assert!(!cache_only.path().join(".config/pace/budgets.json").exists());
    assert_eq!(
        std::fs::read_to_string(&victim_snap)?,
        r#"{"sentinel":true}"#
    );
    Ok(())
}

#[test]
fn cli_budget_concurrent_sets_preserve_all_six_rules() -> Result<(), Box<dyn Error>> {
    let fake_home = tempfile::TempDir::new()?;
    let fixture = tempfile::TempDir::new()?;
    let fixture_str = fixture.path().to_string_lossy().into_owned();
    let providers = ["claude", "google", "codex", "opencode", "grok", "copilot"];
    std::thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let handles: Vec<_> = providers
            .iter()
            .map(|&prov| {
                let home_path = fake_home.path().to_path_buf();
                let fix = fixture_str.clone();
                scope.spawn(move || {
                    run_budget_isolated(
                        &home_path,
                        &["budget", "set", prov, "10/day", "--fixture-dir", &fix],
                    )
                    .map_err(|err| err.to_string())
                })
            })
            .collect();
        for handle in handles {
            let out = handle
                .join()
                .map_err(|_| "concurrent budget set thread panicked")??;
            assert!(
                out.status.success(),
                "concurrent budget set failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(())
    })?;

    let list_json = run_budget_isolated(
        fake_home.path(),
        &["budget", "list", "--json", "--fixture-dir", &fixture_str],
    )?;
    assert!(list_json.status.success());
    let cfg: pace_core::BudgetConfig = serde_json::from_slice(&list_json.stdout)?;
    assert_eq!(
        cfg.rules.len(),
        6,
        "expected all 6 concurrent rules to persist, got: {:?}",
        cfg.rules
    );
    Ok(())
}

#[test]
fn cli_budget_rejects_unsupported_optional_and_custom_set_but_allows_list_and_unset()
-> Result<(), Box<dyn Error>> {
    let fake_home = tempfile::TempDir::new()?;
    let fixture = tempfile::TempDir::new()?;
    let fixture_str = fixture.path().to_string_lossy().into_owned();

    for unsupported in ["openrouter", "deepseek", "custom:my-tool"] {
        let out = run_budget_isolated(
            fake_home.path(),
            &[
                "budget",
                "set",
                unsupported,
                "10/day",
                "--fixture-dir",
                &fixture_str,
            ],
        )?;
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for budget set {unsupported}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("not yet supported") && stderr.contains("claude-pro"),
            "unexpected stderr for {unsupported}: {stderr}"
        );
    }

    // Pre-existing rules for optional/custom providers remain readable and removable.
    let cfg_dir = fixture.path().join(".config").join("pace");
    std::fs::create_dir_all(&cfg_dir)?;
    std::fs::write(
        cfg_dir.join("budgets.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "schema_version": 1,
            "rules": [
                { "provider_id": "openrouter", "period": "daily", "limit_usd": 10.0 },
                { "provider_id": "custom:my-tool", "period": "monthly", "limit_usd": 25.0 }
            ]
        }))?,
    )?;
    let list = run_budget_isolated(
        fake_home.path(),
        &["budget", "list", "--json", "--fixture-dir", &fixture_str],
    )?;
    assert!(list.status.success());
    let parsed: pace_core::BudgetConfig = serde_json::from_slice(&list.stdout)?;
    assert_eq!(parsed.rules.len(), 2);

    for prov in ["openrouter", "custom:my-tool"] {
        let unset = run_budget_isolated(
            fake_home.path(),
            &["budget", "unset", prov, "--fixture-dir", &fixture_str],
        )?;
        assert!(
            unset.status.success(),
            "budget unset {prov} failed: {}",
            String::from_utf8_lossy(&unset.stderr)
        );
    }
    let after = run_budget_isolated(
        fake_home.path(),
        &["budget", "list", "--json", "--fixture-dir", &fixture_str],
    )?;
    assert!(after.status.success());
    let after_cfg: pace_core::BudgetConfig = serde_json::from_slice(&after.stdout)?;
    assert_eq!(after_cfg.rules, [] as [pace_core::BudgetRule; 0]);

    // Tier A local adapters now accept `pace budget set`.
    for (prov, spec) in [
        ("kimi", "20/month"),
        ("aider", "15/month"),
        ("cursor", "10/month"),
    ] {
        let set_out = run_budget_isolated(
            fake_home.path(),
            &["budget", "set", prov, spec, "--fixture-dir", &fixture_str],
        )?;
        assert!(
            set_out.status.success(),
            "budget set {prov} {spec} failed: {}",
            String::from_utf8_lossy(&set_out.stderr)
        );
    }
    let tier_a_list = run_budget_isolated(
        fake_home.path(),
        &["budget", "list", "--json", "--fixture-dir", &fixture_str],
    )?;
    assert!(tier_a_list.status.success());
    let tier_a_cfg: pace_core::BudgetConfig = serde_json::from_slice(&tier_a_list.stdout)?;
    assert_eq!(tier_a_cfg.rules.len(), 3);
    Ok(())
}

#[cfg(unix)]
#[test]
fn cli_auth_list_sanitizes_corrupt_index_stderr_and_rejects_symlink_ancestor()
-> Result<(), Box<dyn Error>> {
    let tmp = tempfile::tempdir()?;
    let real_home = tmp.path().join("real/home");
    let pace_dir = real_home.join(".config/pace");
    std::fs::create_dir_all(&pace_dir)?;
    let bin = env!("CARGO_BIN_EXE_pace");

    // 1. Unknown field sentinel must not appear in CLI stderr.
    std::fs::write(
        pace_dir.join("auth-index.json"),
        r#"{"schema_version":1,"SENTINEL":true}"#,
    )?;
    let out_sentinel = Command::new(bin)
        .args([
            "auth",
            "list",
            "--fixture-dir",
            real_home.to_string_lossy().as_ref(),
        ])
        .env("HOME", tmp.path())
        .output()?;
    assert!(!out_sentinel.status.success());
    let stderr_sentinel = String::from_utf8_lossy(&out_sentinel.stderr);
    assert!(!stderr_sentinel.contains("SENTINEL"), "{stderr_sentinel}");

    // 2. Untrusted numeric schema_version must not appear in CLI stderr.
    std::fs::write(
        pace_dir.join("auth-index.json"),
        r#"{"schema_version":99999,"entries":[]}"#,
    )?;
    let out_ver = Command::new(bin)
        .args([
            "auth",
            "list",
            "--fixture-dir",
            real_home.to_string_lossy().as_ref(),
        ])
        .env("HOME", tmp.path())
        .output()?;
    assert!(!out_ver.status.success());
    let stderr_ver = String::from_utf8_lossy(&out_ver.stderr);
    assert!(!stderr_ver.contains("99999"), "{stderr_ver}");

    // 3. Symlinked ancestor in `--fixture-dir` is rejected even when leaf dir is real.
    let link_parent = tmp.path().join("link");
    std::os::unix::fs::symlink(tmp.path().join("real"), &link_parent)?;
    std::fs::write(
        pace_dir.join("auth-index.json"),
        r#"{"schema_version":1,"entries":[]}"#,
    )?;
    let out_sym = Command::new(bin)
        .args([
            "auth",
            "list",
            "--fixture-dir",
            link_parent.join("home").to_string_lossy().as_ref(),
        ])
        .env("HOME", tmp.path())
        .output()?;
    assert!(!out_sym.status.success());
    let stderr_sym = String::from_utf8_lossy(&out_sym.stderr);
    assert!(
        stderr_sym.contains("symlink"),
        "expected symlink rejection, got: {stderr_sym}"
    );
    Ok(())
}

#[cfg(unix)]
fn seed_disposable_plugin_fixture(
    fixture: &std::path::Path,
) -> Result<std::path::PathBuf, Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt as _;

    let plugin = fixture.join("my-pace-plugin");
    write_executable_file(
        &plugin,
        "#!/bin/sh\nprintf '%s\\n' '{\"contract\":\"pace_provider_v1\",\"status\":\"active\",\"plan_label\":\"Proxy Plan\",\"quota_model\":\"credit_balance\",\"windows\":[{\"label\":\"Monthly credits\",\"kind\":\"monthly\",\"used_percent\":35.0,\"cost_usd\":3.5,\"budget_usd\":10.0}]}'\n",
    )?;
    let pace_dir = fixture.join(".config").join("pace");
    std::fs::create_dir_all(&pace_dir)?;
    std::fs::set_permissions(&pace_dir, std::fs::Permissions::from_mode(0o700))?;
    let cfg_path = pace_dir.join("providers.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "schema_version = 1\n\n[[providers]]\nid = \"my-proxy\"\ndisplay_name = \"My Proxy\"\nshort_code = \"Proxy\"\nenabled = true\ncommand = [\"{}\"]\ntimeout_ms = 5000\n\n[[providers]]\nid = \"off-proxy\"\ndisplay_name = \"Off Proxy\"\nenabled = false\ncommand = [\"{}\", \"--secret-flag\"]\n",
            plugin.display(),
            plugin.display()
        ),
    )?;
    std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600))?;
    Ok(cfg_path)
}

#[cfg(unix)]
fn run_status_empty_path(
    fixture: &std::path::Path,
) -> Result<pace_core::DashboardSnapshot, Box<dyn Error>> {
    let out = Command::new(env!("CARGO_BIN_EXE_pace"))
        .args(["status", "--format", "json", "--fresh"])
        .env("HOME", fixture)
        .env("XDG_CONFIG_HOME", fixture.join(".config"))
        .env("XDG_CACHE_HOME", fixture.join(".cache"))
        .env("PATH", "")
        .output()?;
    assert!(out.status.success());
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[cfg(unix)]
#[test]
fn cli_providers_list_test_and_status_with_disposable_script() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt as _;

    let fake_home = tempfile::TempDir::new()?;
    let fixture = tempfile::TempDir::new()?;
    let fixture_str = fixture.path().to_string_lossy().into_owned();
    let cfg_path = seed_disposable_plugin_fixture(fixture.path())?;

    let list_json = run_budget_isolated(
        fake_home.path(),
        &["providers", "list", "--json", "--fixture-dir", &fixture_str],
    )?;
    assert!(list_json.status.success());
    let list_val: serde_json::Value = serde_json::from_slice(&list_json.stdout)?;
    assert_eq!(list_val["providers"].as_array().map(Vec::len), Some(2));
    assert_eq!(list_val["providers"][0]["id"], "custom:my-proxy");
    assert_eq!(list_val["providers"][1]["enabled"], false);
    assert!(!String::from_utf8_lossy(&list_json.stdout).contains("--secret-flag"));

    let test_slug = run_budget_isolated(
        fake_home.path(),
        &[
            "providers",
            "test",
            "my-proxy",
            "--json",
            "--fixture-dir",
            &fixture_str,
            "--now",
            "1765000000",
        ],
    )?;
    assert!(test_slug.status.success());
    let snap: pace_core::ProviderSnapshot = serde_json::from_slice(&test_slug.stdout)?;
    assert_eq!(snap.id.wire_id(), "custom:my-proxy");
    assert_eq!(snap.display_name.as_str(), "My Proxy");
    assert_eq!(snap.short_code.as_str(), "Proxy");
    let pace_core::ProviderState::Active { windows, .. } = &snap.state else {
        return Err("expected active plugin snapshot".into());
    };
    assert_eq!(windows[0].pace, pace_core::PaceStatus::Unknown);

    let test_disabled = run_budget_isolated(
        fake_home.path(),
        &[
            "providers",
            "test",
            "custom:off-proxy",
            "--fixture-dir",
            &fixture_str,
            "--now",
            "1765000000",
        ],
    )?;
    assert!(test_disabled.status.success());
    assert!(String::from_utf8_lossy(&test_disabled.stderr).contains("disabled (enabled = false)"));

    let dash_ok = run_status_empty_path(fixture.path())?;
    assert_eq!(dash_ok.total_providers, 7);
    assert_eq!(dash_ok.active_count, 1);
    assert!(
        dash_ok
            .providers
            .iter()
            .any(|p| p.id.wire_id() == "custom:my-proxy")
    );

    std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o666))?;
    let list_bad = run_budget_isolated(
        fake_home.path(),
        &["providers", "list", "--fixture-dir", &fixture_str],
    )?;
    assert!(!list_bad.status.success());
    assert!(String::from_utf8_lossy(&list_bad.stderr).contains("writable"));
    let test_bad = run_budget_isolated(
        fake_home.path(),
        &[
            "providers",
            "test",
            "my-proxy",
            "--fixture-dir",
            &fixture_str,
        ],
    )?;
    assert!(!test_bad.status.success());
    assert!(String::from_utf8_lossy(&test_bad.stderr).contains("writable"));

    let dash_bad = run_status_empty_path(fixture.path())?;
    assert_eq!(dash_bad.total_providers, 7);
    assert_eq!(dash_bad.degraded_count, 1);
    assert!(
        dash_bad
            .providers
            .iter()
            .any(|p| p.id.wire_id() == "custom:plugins"
                && matches!(p.state, pace_core::ProviderState::Degraded { .. }))
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn cli_providers_test_fixture_dir_scopes_child_env() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt as _;

    let fake_home = tempfile::TempDir::new()?;
    let fixture = tempfile::TempDir::new()?;
    let fixture_str = fixture.path().to_string_lossy().into_owned();
    let cfg_path = seed_disposable_plugin_fixture(fixture.path())?;
    let script = format!(
        "if [ \"$HOME\" != \"{}\" ] || [ \"$XDG_CACHE_HOME\" != \"{}\" ]; then exit 9; fi; printf '%s\\n' '{{\"contract\":\"pace_provider_v1\",\"status\":\"detected_no_api\",\"hint\":\"env-ok\"}}'",
        fixture.path().display(),
        fixture.path().join(".cache").display()
    );
    std::fs::write(
        &cfg_path,
        format!(
            "schema_version = 1\n\n[[providers]]\nid = \"env-check\"\ndisplay_name = \"Env Check\"\nenabled = true\ncommand = [\"/bin/sh\", \"-c\", {}]\n",
            serde_json::to_string(&script)?
        ),
    )?;
    std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600))?;
    let env_test = run_budget_isolated(
        fake_home.path(),
        &[
            "providers",
            "test",
            "env-check",
            "--fixture-dir",
            &fixture_str,
        ],
    )?;
    assert!(
        env_test.status.success(),
        "env-check failed: {}",
        String::from_utf8_lossy(&env_test.stderr)
    );
    assert!(String::from_utf8_lossy(&env_test.stdout).contains("env-ok"));
    Ok(())
}

#[test]
fn cli_hook_claude_statusline_stamps_cred_fingerprint_only_when_claude_present()
-> Result<(), Box<dyn Error>> {
    use std::io::Write;
    use std::process::Stdio;

    let bin = env!("CARGO_BIN_EXE_pace");
    let future_reset = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .saturating_add(10_000);
    let payload = format!(
        r#"{{"rate_limits":{{"five_hour":{{"used_percentage":21.0,"resets_at":{future_reset}}}}}}}"#
    );

    let run_hook = |home: &std::path::Path,
                    cache: &std::path::Path|
     -> Result<serde_json::Value, Box<dyn Error>> {
        let mut child = Command::new(bin)
            .args(["hook", "claude-statusline"])
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CACHE_HOME", cache)
            .env("PATH", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        assert!(
            out.status.success(),
            "hook failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let raw = std::fs::read_to_string(cache.join("pace/claude-statusline.json"))?;
        Ok(serde_json::from_str(&raw)?)
    };

    // 1. Without ~/.claude, cred_fingerprint is omitted.
    let tmp_no_claude = tempfile::TempDir::new()?;
    let cache_no_claude = tmp_no_claude.path().join(".cache");
    let val_absent = run_hook(tmp_no_claude.path(), &cache_no_claude)?;
    assert!(val_absent.get("cred_fingerprint").is_none());

    // 2. With ~/.claude and credentials, cred_fingerprint is stamped as a sha256 digest (no token).
    let tmp_with = tempfile::TempDir::new()?;
    let claude_dir = tmp_with.path().join(".claude");
    let cache_with = tmp_with.path().join(".cache");
    std::fs::create_dir_all(&claude_dir)?;
    let creds = format!(
        r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-oat01-hook-test","expiresAt":{},"subscriptionType":"pro"}}}}"#,
        future_reset * 1000
    );
    std::fs::write(claude_dir.join(".credentials.json"), creds)?;
    let val_present = run_hook(tmp_with.path(), &cache_with)?;
    let fp = val_present["cred_fingerprint"]
        .as_str()
        .ok_or("expected cred_fingerprint")?;
    assert_eq!(fp.len(), 64);
    assert!(fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert!(!fp.contains("sk-ant-oat01"));
    Ok(())
}

fn named_fixture_dir(name: &str) -> String {
    let mut pb = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    pb.pop();
    pb.push("providers");
    pb.push("tests");
    pb.push("fixtures");
    pb.push(name);
    pb.to_string_lossy().into_owned()
}

fn run_pace_raw(args: &[&str]) -> Result<std::process::Output, Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pace");
    Ok(Command::new(bin)
        .args(args)
        .env("PATH", "")
        .env_remove("NO_COLOR")
        .env_remove("PACE_LOG")
        .output()?)
}

#[test]
fn cli_status_preflight_exit_codes_full_active_and_formats() -> Result<(), Box<dyn Error>> {
    let fx = named_fixture_dir("full_active");
    let default_out = run_pace_raw(&["status", "--fixture-dir", &fx, "--now", "1765000000"])?;
    assert_eq!(default_out.status.code(), Some(0));

    for (fmt, check) in [
        ("text", "Claude 5h 72%"),
        ("json", "\"used_percent\": 72"),
        ("toon", "obs_id: obs-e891bc6acf74"),
    ] {
        let out = run_pace_raw(&[
            "status",
            "--format",
            fmt,
            "--fail-on",
            "hot",
            "--fixture-dir",
            &fx,
            "--now",
            "1765000000",
        ])?;
        assert_eq!(out.status.code(), Some(3), "expected exit 3 for {fmt}");
        assert!(out.stderr.is_empty(), "expected clean stderr for {fmt}");
        let stdout = String::from_utf8(out.stdout)?;
        assert!(stdout.contains(check), "missing {check:?} in {stdout}");
        if fmt == "json" {
            let parsed: serde_json::Value = serde_json::from_str(&stdout)?;
            assert_eq!(parsed["bottleneck"]["used_percent"], 72);
        }
    }

    for (extra, expected) in [
        (vec!["--fail-on", "stale"], 3),
        (vec!["--fail-on", "exhausted"], 0),
        (vec!["--fail-on", "degraded"], 0),
        (vec!["--fail-on", "exhausted,hot"], 3),
        (vec!["--fail-on", "exhausted", "--fail-on", "hot"], 3),
        (vec!["--max-used-pct", "72"], 3),
        (vec!["--max-used-pct", "73"], 0),
    ] {
        let mut args = vec!["status", "--fixture-dir", &fx, "--now", "1765000000"];
        args.extend(extra);
        let out = run_pace_raw(&args)?;
        assert_eq!(out.status.code(), Some(expected), "args={args:?}");
        assert!(out.stderr.is_empty(), "args={args:?}");
    }
    Ok(())
}

#[test]
fn cli_status_preflight_exit_codes_corrupt_empty_and_exhausted() -> Result<(), Box<dyn Error>> {
    let corrupt = named_fixture_dir("corrupt_home");
    let corrupt_default =
        run_pace_raw(&["status", "--fixture-dir", &corrupt, "--now", "1765000000"])?;
    assert_eq!(corrupt_default.status.code(), Some(0));

    let corrupt_deg = run_pace_raw(&[
        "status",
        "--format",
        "json",
        "--fail-on",
        "degraded",
        "--fixture-dir",
        &corrupt,
        "--now",
        "1765000000",
    ])?;
    assert_eq!(corrupt_deg.status.code(), Some(3));
    let parsed: serde_json::Value = serde_json::from_slice(&corrupt_deg.stdout)?;
    assert_eq!(parsed["degraded_count"], 6);
    assert_eq!(
        run_pace_raw(&[
            "status",
            "--fail-on",
            "hot",
            "--fixture-dir",
            &corrupt,
            "--now",
            "1765000000"
        ])?
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_pace_raw(&[
            "status",
            "--fail-on",
            "stale",
            "--fixture-dir",
            &corrupt,
            "--now",
            "1765000000"
        ])?
        .status
        .code(),
        Some(0)
    );

    let empty = named_fixture_dir("empty_home");
    assert_eq!(
        run_pace_raw(&[
            "status",
            "--fail-on",
            "exhausted,hot,degraded,stale",
            "--max-used-pct",
            "1",
            "--fixture-dir",
            &empty,
            "--now",
            "1765000000",
        ])?
        .status
        .code(),
        Some(0)
    );

    let tmp = tempfile::TempDir::new()?;
    std::fs::create_dir_all(tmp.path().join(".claude"))?;
    std::fs::create_dir_all(tmp.path().join(".cache/pace"))?;
    let now = 1_765_000_000_u64;
    let payload = format!(
        r#"{{"observed_at":{now},"rate_limits":{{"five_hour":{{"used_percentage":100.0,"resets_at":{}}}}}}}"#,
        now + 3_600
    );
    std::fs::write(
        tmp.path().join(".cache/pace/claude-statusline.json"),
        payload,
    )?;
    let fx = tmp.path().to_string_lossy().into_owned();
    for flag in [
        vec!["--fail-on", "exhausted"],
        vec!["--fail-on", "hot"],
        vec!["--max-used-pct", "100"],
    ] {
        let mut args = vec!["status", "--fixture-dir", &fx, "--now", "1765000000"];
        args.extend(flag);
        assert_eq!(run_pace_raw(&args)?.status.code(), Some(3), "args={args:?}");
    }
    Ok(())
}

#[test]
fn cli_status_preflight_rejects_invalid_flags_with_exit_2() -> Result<(), Box<dyn Error>> {
    let empty = named_fixture_dir("empty_home");
    for bad in [
        vec!["--fail-on", "bogus"],
        vec!["--fail-on", ""],
        vec!["--fail-on", "hot,"],
        vec!["--fail-on", ",hot"],
        vec!["--max-used-pct", "0"],
        vec!["--max-used-pct", "101"],
        vec!["--max-used-pct", "-5"],
        vec!["--max-used-pct", "abc"],
    ] {
        let mut args = vec!["status", "--fixture-dir", &empty, "--now", "1765000000"];
        args.extend(bad);
        let out = run_pace_raw(&args)?;
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, got {:?}, stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "expected empty stdout for {args:?}, got {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    Ok(())
}

fn send_claude_hook_payload(
    home: &std::path::Path,
    cache: &std::path::Path,
    payload: &str,
) -> Result<std::process::Output, Box<dyn Error>> {
    use std::io::Write as _;
    use std::process::Stdio;
    let bin = env!("CARGO_BIN_EXE_pace");
    let mut child = Command::new(bin)
        .args(["hook", "claude-statusline"])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CACHE_HOME", cache)
        .env("PATH", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload.as_bytes())?;
    }
    Ok(child.wait_with_output()?)
}

#[test]
fn cli_hook_statusline_monotonic_lenient_and_preserves_limits() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::TempDir::new()?;
    let cache = tmp.path().join(".cache");
    std::fs::create_dir_all(tmp.path().join(".claude"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let short_reset = now + 10_000;
    let weekly_reset = now + 400_000;

    let busy = format!(
        r#"{{"rate_limits":{{"five_hour":{{"used_percentage":80.0,"resets_at":{short_reset}}},"seven_day":{{"used_percentage":40.0,"resets_at":{weekly_reset}}}}}}}"#
    );
    assert!(
        send_claude_hook_payload(tmp.path(), &cache, &busy)?
            .status
            .success()
    );

    // #114: idle session lower reading for same window must not overwrite 80%.
    let idle = format!(
        r#"{{"rate_limits":{{"five_hour":{{"used_percentage":20.0,"resets_at":{short_reset}}}}}}}"#
    );
    assert!(
        send_claude_hook_payload(tmp.path(), &cache, &idle)?
            .status
            .success()
    );

    // #122: empty rate_limits object must not wipe existing limits.
    assert!(
        send_claude_hook_payload(tmp.path(), &cache, r#"{"rate_limits":{}}"#)?
            .status
            .success()
    );

    // #119: null percentage in one window and extra fields must not break the Claude reading.
    let bad_field =
        r#"{"rate_limits":{"five_hour":{"used_percentage":null,"resets_at":"bad"},"extra":123}}"#;
    assert!(
        send_claude_hook_payload(tmp.path(), &cache, bad_field)?
            .status
            .success()
    );

    let out = Command::new(env!("CARGO_BIN_EXE_pace"))
        .args([
            "status",
            "--format",
            "json",
            "--fresh",
            "--max-used-pct",
            "75",
        ])
        .env("HOME", tmp.path())
        .env("USERPROFILE", tmp.path())
        .env("XDG_CACHE_HOME", &cache)
        .env("XDG_CONFIG_HOME", tmp.path().join(".config"))
        .env("XDG_DATA_HOME", tmp.path().join(".local/share"))
        .env("PATH", "")
        .output()?;
    assert_eq!(out.status.code(), Some(3));
    let snap: pace_core::DashboardSnapshot = serde_json::from_slice(&out.stdout)?;
    let claude = snap
        .providers
        .iter()
        .find(|p| p.id == pace_core::ProviderId::ClaudePro)
        .ok_or("missing claude")?;
    let pace_core::ProviderState::Active { windows, .. } = &claude.state else {
        return Err("expected active Claude after idle/empty/malformed hooks".into());
    };
    assert_eq!(windows[0].used.percent_rounded(), 80);
    Ok(())
}

#[cfg(unix)]
#[test]
fn cli_broken_pipe_exits_cleanly_without_panic() -> Result<(), Box<dyn Error>> {
    use std::process::Stdio;
    let empty = named_fixture_dir("empty_home");
    for args in [
        vec![
            "doctor",
            "--json",
            "--fixture-dir",
            &empty,
            "--now",
            "1765000000",
        ],
        vec![
            "status",
            "--format",
            "json",
            "--fixture-dir",
            &empty,
            "--now",
            "1765000000",
        ],
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pace"))
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // Close read end of stdout before pace finishes writing to trigger EPIPE.
        drop(child.stdout.take());
        let out = child.wait_with_output()?;
        assert_eq!(
            out.status.code(),
            Some(0),
            "expected clean exit 0 on broken pipe for {args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("panicked"),
            "unexpected panic on stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

#[test]
fn cli_spend_subagents_null_tokens_bedrock_and_full_breakdowns() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::TempDir::new()?;
    let proj_root = tmp.path().join(".claude/projects");
    for idx in 1..=14_u32 {
        let pdir = proj_root.join(format!("-src-proj{idx:02}"));
        std::fs::create_dir_all(&pdir)?;
        std::fs::write(
            pdir.join("sess.jsonl"),
            format!(
                r#"{{"timestamp":"2025-12-06T12:00:00Z","cwd":"/src/proj{idx:02}","message":{{"id":"m-{idx}","model":"us.anthropic.claude-sonnet-4-5-20250929-v1:0","usage":{{"input_tokens":10000,"output_tokens":0,"cache_read_input_tokens":null}}}}}}"#
            ),
        )?;
    }
    let wf_dir = proj_root.join("-src-proj01/sess/subagents/workflows/wf-1");
    std::fs::create_dir_all(&wf_dir)?;
    std::fs::write(
        wf_dir.join("agent-1.jsonl"),
        r#"{"timestamp":"2025-12-06T12:05:00Z","cwd":"/src/proj01","message":{"id":"m-wf","model":"us.anthropic.claude-sonnet-4-5-20250929-v1:0","usage":{"input_tokens":1000000,"output_tokens":0,"cache_read_input_tokens":null}}}"#,
    )?;
    let fx = tmp.path().to_string_lossy().into_owned();
    let raw = run_pace(&[
        "spend",
        "--days",
        "7",
        "--json",
        "--fixture-dir",
        &fx,
        "--now",
        "1765022400",
    ])?;
    let snap: pace_core::SpendSnapshot = serde_json::from_str(&raw)?;
    assert_eq!(snap.by_project.len(), 14);
    assert_eq!(snap.period.total_tokens, 1_140_000);
    assert!(!snap.has_unpriced_models);
    assert!(snap.period.cost_usd > 3.0);
    let proj_tok: u64 = snap.by_project.iter().map(|p| p.total_tokens).sum();
    assert_eq!(proj_tok, snap.period.total_tokens);
    Ok(())
}

#[cfg(unix)]
#[test]
fn cli_symlinked_claude_and_corrupt_or_unmatched_budgets_fail_closed() -> Result<(), Box<dyn Error>>
{
    use std::os::unix::fs::symlink;
    let fake_home = tempfile::TempDir::new()?;

    // #117: symlinked ~/.claude with exceeded budget trips `--fail-on exhausted` (exit 3).
    let ext = tempfile::TempDir::new()?;
    let ext_proj = ext.path().join("claude/projects/demo");
    std::fs::create_dir_all(&ext_proj)?;
    std::fs::write(
        ext_proj.join("s.jsonl"),
        r#"{"timestamp":"2025-12-06T11:00:00Z","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":5000000,"output_tokens":0}}}"#,
    )?;
    let fx1 = tempfile::TempDir::new()?;
    symlink(ext.path().join("claude"), fx1.path().join(".claude"))?;
    let fx1_str = fx1.path().to_string_lossy().into_owned();
    assert!(
        run_budget_isolated(
            fake_home.path(),
            &[
                "budget",
                "set",
                "claude",
                "1/day",
                "--fixture-dir",
                &fx1_str
            ],
        )?
        .status
        .success()
    );
    let sym_status = run_budget_isolated(
        fake_home.path(),
        &[
            "status",
            "--fail-on",
            "exhausted",
            "--fixture-dir",
            &fx1_str,
            "--now",
            "1765022400",
        ],
    )?;
    assert_eq!(sym_status.status.code(), Some(3));

    // #118: damaged budgets.json surfaces degraded error in doctor and trips `--fail-on exhausted`.
    std::fs::write(fx1.path().join(".config/pace/budgets.json"), "{broken json")?;
    let corrupt_status = run_budget_isolated(
        fake_home.path(),
        &[
            "status",
            "--fail-on",
            "exhausted",
            "--fixture-dir",
            &fx1_str,
            "--now",
            "1765022400",
        ],
    )?;
    assert_eq!(corrupt_status.status.code(), Some(3));
    let corrupt_doc = run_budget_isolated(
        fake_home.path(),
        &["doctor", "--fixture-dir", &fx1_str, "--now", "1765022400"],
    )?;
    assert!(String::from_utf8(corrupt_doc.stdout)?.contains("budgets.json"));

    // #124: unmatched --account warns on `budget set`, surfaces in `doctor`, and fails closed.
    let fx2 = tempfile::TempDir::new()?;
    let fx2_str = fx2.path().to_string_lossy().into_owned();
    let set_unmatched = run_budget_isolated(
        fake_home.path(),
        &[
            "budget",
            "set",
            "claude",
            "1/day",
            "--account",
            "Wrok",
            "--fixture-dir",
            &fx2_str,
        ],
    )?;
    assert!(set_unmatched.status.success());
    assert!(String::from_utf8_lossy(&set_unmatched.stderr).contains("Wrok"));
    let doc_unmatched = run_budget_isolated(
        fake_home.path(),
        &["doctor", "--fixture-dir", &fx2_str, "--now", "1765022400"],
    )?;
    assert!(String::from_utf8(doc_unmatched.stdout)?.contains("Wrok"));
    let status_unmatched = run_budget_isolated(
        fake_home.path(),
        &[
            "status",
            "--fail-on",
            "exhausted",
            "--fixture-dir",
            &fx2_str,
            "--now",
            "1765022400",
        ],
    )?;
    assert_eq!(status_unmatched.status.code(), Some(3));
    Ok(())
}

#[test]
fn cli_budget_set_reads_cached_snapshot_accounts_before_invalidating() -> Result<(), Box<dyn Error>>
{
    let fake_home = tempfile::TempDir::new()?;
    let fx = tempfile::TempDir::new()?;
    let cache_pace = fx.path().join(".cache/pace");
    std::fs::create_dir_all(&cache_pace)?;
    let snap_path = cache_pace.join("last-snapshot.json");
    std::fs::write(
        &snap_path,
        r#"{"snapshot":{"providers":[{"id":"claude_pro","account_label":"Work"}]}}"#,
    )?;
    let fx_str = fx.path().to_string_lossy().into_owned();
    let set_matched = run_budget_isolated(
        fake_home.path(),
        &[
            "budget",
            "set",
            "claude",
            "1/day",
            "--account",
            "Work",
            "--fixture-dir",
            &fx_str,
        ],
    )?;
    assert!(set_matched.status.success());
    let stderr = String::from_utf8_lossy(&set_matched.stderr);
    assert!(
        !stderr.contains("pace budget warning"),
        "expected no spurious warning when Work was in last-snapshot.json, got: {stderr}"
    );
    assert!(
        !snap_path.exists(),
        "budget set must still invalidate last-snapshot.json"
    );
    Ok(())
}
