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
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Pro")?,
                    windows: vec![ok_win],
                    sparkline: vec![20],
                    top_attribution: None,
                },
            },
            ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: NonEmptyLabel::new("Grok Ultra")?,
                short_code: NonEmptyLabel::new("Grok")?,
                source_health: SourceHealth::ParseError,
                detected_path: None,
                state: ProviderState::Degraded {
                    reason: NonEmptyLabel::new("cli failed")?,
                },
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
    assert!(conflict_stderr.contains("--force"));
    let still_custom: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path)?)?;
    assert_eq!(still_custom["statusLine"]["command"], "other-tool");

    // `--force` replaces statusLine while preserving unrelated keys.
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
