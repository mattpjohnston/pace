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
    let output = Command::new(bin).args(args).output()?;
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
    assert_eq!(parsed.total_providers, 5);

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
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Pro")?,
                    windows: vec![ok_win],
                    sparkline: vec![20],
                    top_attribution: None,
                },
                last_attempt: None,
            },
            ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: NonEmptyLabel::new("Grok Ultra")?,
                short_code: NonEmptyLabel::new("Grok")?,
                account_label: None,
                source_health: SourceHealth::ParseError,
                detected_path: None,
                state: ProviderState::Degraded {
                    reason: NonEmptyLabel::new("cli failed")?,
                },
                last_attempt: None,
            },
        ],
    );

    let waybar = pace_cli::render_status(&snapshot, pace_cli::OutputFormat::Waybar)?;
    assert!(waybar.contains("+1!"));
    let tmux = pace_cli::render_status(&snapshot, pace_cli::OutputFormat::Tmux)?;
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
    assert!(out.contains("ExecStart=/usr/bin/pace-desktop"));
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
