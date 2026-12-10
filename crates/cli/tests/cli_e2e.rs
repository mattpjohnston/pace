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

    let tmp_home = std::env::temp_dir().join("pace_cli_hook_e2e");
    let _ = std::fs::remove_dir_all(&tmp_home);
    std::fs::create_dir_all(&tmp_home)?;

    let bin = env!("CARGO_BIN_EXE_pace");
    let mut child = Command::new(bin)
        .args(["hook", "claude-statusline"])
        .env("HOME", &tmp_home)
        .env("XDG_CACHE_HOME", tmp_home.join(".cache"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(
            br#"{"rate_limits":{"five_hour":{"used_percentage":41.5,"resets_at":1799999999}}}"#,
        )?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success());

    let cached_path = tmp_home.join(".cache/pace/claude-statusline.json");
    assert!(cached_path.exists());

    // Running `pace` with piped stdout (non-TTY) prints status instead of crashing into raw mode.
    let no_arg = Command::new(bin)
        .env("HOME", &tmp_home)
        .env("XDG_CACHE_HOME", tmp_home.join(".cache"))
        .output()?;
    assert!(no_arg.status.success());
    let text = String::from_utf8(no_arg.stdout)?;
    assert!(text.contains("Claude"));

    let _ = std::fs::remove_dir_all(&tmp_home);
    Ok(())
}
