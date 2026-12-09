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
