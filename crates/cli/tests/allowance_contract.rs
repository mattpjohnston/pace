use pace_cli::{OutputFormat, render_status};
use pace_core::{
    DashboardSnapshot, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio,
    RefreshAttempt, RefreshAttemptKind, STALE_OBSERVATION_SECS, SourceHealth, WindowDuration,
    WindowKind, build_dashboard, domain::SNAPSHOT_SCHEMA_VERSION, pacing::make_quota_window,
};
use pace_providers::{RECENT_LIVE_GRACE_SECS, preserve_recent_live_on_timeout};
use serde_json::{Value, json};
use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

const FIXTURE_NOW: u64 = 1_765_000_000;

fn run_pace_status_json(fixture_dir: &str, now: u64) -> Result<String, Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pace");
    let output = Command::new(bin)
        .args([
            "status",
            "--format",
            "json",
            "--fixture-dir",
            fixture_dir,
            "--now",
            &now.to_string(),
        ])
        .output()?;
    assert!(
        output.status.success(),
        "pace status --format json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn provider_json<'a>(root: &'a Value, id: &str) -> Result<&'a Value, Box<dyn Error>> {
    root["providers"]
        .as_array()
        .ok_or("expected providers array")?
        .iter()
        .find(|p| p["id"].as_str() == Some(id))
        .ok_or_else(|| format!("missing provider `{id}` in JSON output").into())
}

fn assert_required_window_keys(win: &Value) -> Result<(), Box<dyn Error>> {
    let obj = win.as_object().ok_or("expected QuotaWindow JSON object")?;
    for key in [
        "kind",
        "pool_label",
        "used",
        "elapsed",
        "window_secs",
        "resets_in_secs",
        "observed_at_unix_secs",
        "pace",
        "cost_usd",
        "budget_usd",
    ] {
        assert!(
            obj.contains_key(key),
            "QuotaWindow missing documented key `{key}`"
        );
    }
    let used = win["used"]
        .as_f64()
        .ok_or("QuotaWindow.used must be a number")?;
    assert!((0.0..=1.0).contains(&used));
    assert!(win["pace"]["kind"].is_string());
    Ok(())
}

fn seed_contract_fixture(home: &Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(home.join(".claude"))?;
    fs::create_dir_all(home.join(".gemini"))?;
    fs::create_dir_all(home.join(".cache/pace"))?;

    let statusline = format!(
        r#"{{"observed_at":{FIXTURE_NOW},"rate_limits":{{"five_hour":{{"used_percentage":42.0,"resets_at":{}}},"seven_day":{{"used_percentage":31.0,"resets_at":{}}}}}}}"#,
        FIXTURE_NOW + 10_800,
        FIXTURE_NOW + 302_400
    );
    fs::write(home.join(".cache/pace/claude-statusline.json"), statusline)?;
    fs::write(home.join(".gemini/usage_cache.json"), "{invalid json")?;

    let usage_json = format!(
        r#"{{
            "providers": {{
                "opencode-go": {{
                    "plan_label": "OpenCode Go",
                    "account_label": "Personal",
                    "observed_at_unix": {FIXTURE_NOW},
                    "windows": [
                        {{
                            "kind": "monthly",
                            "pool_label": "Pool",
                            "used_ratio": 0.25,
                            "resets_at_unix": {},
                            "cost_usd": 5.0,
                            "budget_usd": 20.0
                        }}
                    ],
                    "reset_tokens": {{
                        "available_count": 2,
                        "usable_now": true,
                        "requires_limit": false,
                        "earliest_expires_at_unix": {},
                        "scope_label": "Monthly pool",
                        "redeem_hint": "Redeem in account settings"
                    }}
                }}
            }}
        }}"#,
        FIXTURE_NOW + 1_296_000,
        FIXTURE_NOW + 2_592_000
    );
    fs::write(home.join(".cache/pace/usage.json"), usage_json)?;
    Ok(())
}

fn assert_top_level_and_bottleneck(root: &Value) -> Result<(), Box<dyn Error>> {
    assert_eq!(
        root["schema_version"].as_u64(),
        Some(u64::from(SNAPSHOT_SCHEMA_VERSION))
    );
    assert_eq!(root["schema_version"].as_u64(), Some(2));
    assert_eq!(root["captured_at_unix_secs"].as_u64(), Some(FIXTURE_NOW));
    assert!(root.get("evaluated_at_unix_secs").is_none());
    assert_eq!(root["active_count"].as_u64(), Some(2));
    assert_eq!(root["degraded_count"].as_u64(), Some(1));
    assert_eq!(root["total_providers"].as_u64(), Some(6));

    let bottleneck = root["bottleneck"]
        .as_object()
        .ok_or("expected non-null bottleneck")?;
    for key in [
        "provider_id",
        "provider_short",
        "pool_label",
        "window_kind",
        "used_percent",
        "resets_in_secs",
        "pace",
        "plan_label",
        "source_health",
        "observed_at_unix_secs",
        "observation_id",
        "resets_at_unix_secs",
        "used_ppm",
        "window_secs",
    ] {
        assert!(
            bottleneck.contains_key(key),
            "bottleneck missing documented key `{key}`"
        );
    }

    let ids: Vec<&str> = root["providers"]
        .as_array()
        .ok_or("expected providers array")?
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            "claude_pro",
            "google_ultra",
            "chat_gpt_plus",
            "open_code_go",
            "grok_ultra",
            "git_hub_copilot",
        ]
    );
    Ok(())
}

fn assert_opencode_optional_fields(root: &Value) -> Result<(), Box<dyn Error>> {
    let opencode = provider_json(root, "open_code_go")?;
    assert_eq!(opencode["account_label"].as_str(), Some("Personal"));
    assert_eq!(opencode["source_health"].as_str(), Some("snapshot_cache"));
    assert_eq!(
        opencode["reset_tokens"]["available_count"].as_u64(),
        Some(2)
    );
    assert_eq!(opencode["reset_tokens"]["usable_now"].as_bool(), Some(true));
    assert_eq!(
        opencode["reset_tokens"]["requires_limit"].as_bool(),
        Some(false)
    );
    assert_eq!(
        opencode["reset_tokens"]["scope_label"].as_str(),
        Some("Monthly pool")
    );
    assert_eq!(
        opencode["reset_tokens"]["redeem_hint"].as_str(),
        Some("Redeem in account settings")
    );

    let oc_win = &opencode["state"]["windows"][0];
    assert_required_window_keys(oc_win)?;
    assert_eq!(oc_win["pool_label"].as_str(), Some("Pool"));
    let cost = oc_win["cost_usd"]
        .as_f64()
        .ok_or("expected cost_usd on open_code_go window")?;
    let budget = oc_win["budget_usd"]
        .as_f64()
        .ok_or("expected budget_usd on open_code_go window")?;
    assert!((cost - 5.0).abs() < 1e-6);
    assert!((budget - 20.0).abs() < 1e-6);
    Ok(())
}

#[test]
fn cli_status_json_documents_current_degraded_and_unconfigured_states() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new()?;
    seed_contract_fixture(tmp.path())?;

    let raw = run_pace_status_json(&tmp.path().to_string_lossy(), FIXTURE_NOW)?;
    let root: Value = serde_json::from_str(&raw)?;
    let typed: DashboardSnapshot = serde_json::from_str(&raw)?;
    assert_eq!(typed.total_providers, 6);
    assert_top_level_and_bottleneck(&root)?;

    // Current live reading for claude_pro.
    let claude = provider_json(&root, "claude_pro")?;
    assert_eq!(claude["display_name"].as_str(), Some("Claude Pro"));
    assert_eq!(claude["short_code"].as_str(), Some("Claude"));
    assert_eq!(claude["source_health"].as_str(), Some("live_local"));
    assert!(claude["detected_path"].is_string());
    assert!(claude.get("last_attempt").is_none());
    assert_eq!(claude["state"]["status"].as_str(), Some("active"));
    let claude_windows = claude["state"]["windows"]
        .as_array()
        .ok_or("expected active claude windows")?;
    assert_eq!(claude_windows.len(), 2);
    for w in claude_windows {
        assert_required_window_keys(w)?;
        assert!(
            w.get("resets_at_unix_secs")
                .and_then(Value::as_u64)
                .is_some()
        );
    }

    assert_opencode_optional_fields(&root)?;

    // No reading for degraded google_ultra and unconfigured grok_ultra.
    let google = provider_json(&root, "google_ultra")?;
    assert_eq!(google["source_health"].as_str(), Some("parse_error"));
    assert_eq!(google["state"]["status"].as_str(), Some("degraded"));
    assert!(
        google["state"]["reason"]
            .as_str()
            .is_some_and(|r| !r.is_empty())
    );
    assert!(google["state"].get("windows").is_none());

    let grok = provider_json(&root, "grok_ultra")?;
    assert_eq!(grok["source_health"].as_str(), Some("missing"));
    assert_eq!(grok["state"]["status"].as_str(), Some("unconfigured"));
    assert!(
        grok["state"]["hint"]
            .as_str()
            .is_some_and(|h| !h.is_empty())
    );
    assert!(grok["state"].get("windows").is_none());

    Ok(())
}

fn build_live_claude(ts: u64) -> Result<ProviderSnapshot, Box<dyn Error>> {
    Ok(ProviderSnapshot {
        id: ProviderId::ClaudePro,
        display_name: NonEmptyLabel::new("Claude Pro")?,
        short_code: NonEmptyLabel::new("Claude")?,
        account_label: None,
        account_active: None,
        source_health: SourceHealth::LiveLocal,
        detected_path: Some("/home/tester/.claude".to_owned()),
        state: ProviderState::Active {
            plan_label: NonEmptyLabel::new("Claude Pro")?,
            windows: vec![
                make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    Ratio::new(0.42)?,
                    Some(Ratio::new(0.40)?),
                    WindowDuration::ROLLING_5H,
                    Some(ts),
                    None,
                    None,
                )
                .with_resets_at(Some(ts + 10_800)),
            ],
            sparkline: vec![42],
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
    })
}

fn build_live_google(ts: u64) -> Result<ProviderSnapshot, Box<dyn Error>> {
    Ok(ProviderSnapshot {
        id: ProviderId::GoogleUltra,
        display_name: NonEmptyLabel::new("Google Ultra")?,
        short_code: NonEmptyLabel::new("Gemini")?,
        account_label: None,
        account_active: None,
        source_health: SourceHealth::LiveLocal,
        detected_path: Some("/home/tester/.gemini".to_owned()),
        state: ProviderState::Active {
            plan_label: NonEmptyLabel::new("Google AI Ultra")?,
            windows: vec![
                make_quota_window(
                    WindowKind::Rolling5h,
                    Some(NonEmptyLabel::new("Gemini")?),
                    Ratio::new(0.26)?,
                    Some(Ratio::new(0.60)?),
                    WindowDuration::ROLLING_5H,
                    Some(ts),
                    None,
                    None,
                )
                .with_resets_at(Some(ts + 7_200)),
            ],
            sparkline: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
    })
}

fn build_timed_out_google(ts: u64) -> Result<ProviderSnapshot, Box<dyn Error>> {
    Ok(ProviderSnapshot {
        id: ProviderId::GoogleUltra,
        display_name: NonEmptyLabel::new("Google Ultra")?,
        short_code: NonEmptyLabel::new("Gemini")?,
        account_label: None,
        account_active: None,
        source_health: SourceHealth::ParseError,
        detected_path: Some("/home/tester/.gemini".to_owned()),
        state: ProviderState::Degraded {
            reason: NonEmptyLabel::new("command `agy` timed out after 10000ms")?,
        },
        last_attempt: Some(RefreshAttempt {
            kind: RefreshAttemptKind::TransientError,
            attempted_at_unix_secs: ts,
            detail: Some(NonEmptyLabel::new("command `agy` timed out after 10000ms")?),
            retry_after_unix_secs: None,
        }),
        reset_tokens: None,
    })
}

fn build_unconfigured_grok() -> Result<ProviderSnapshot, Box<dyn Error>> {
    Ok(ProviderSnapshot {
        id: ProviderId::GrokUltra,
        display_name: NonEmptyLabel::new("Grok Ultra")?,
        short_code: NonEmptyLabel::new("Grok")?,
        account_label: None,
        account_active: None,
        source_health: SourceHealth::Missing,
        detected_path: None,
        state: ProviderState::Unconfigured {
            hint: NonEmptyLabel::new("Install grok CLI")?,
        },
        last_attempt: None,
        reset_tokens: None,
    })
}

#[test]
fn cli_status_json_stale_after_timeout_and_degraded_after_grace_match_contract()
-> Result<(), Box<dyn Error>> {
    assert_eq!(STALE_OBSERVATION_SECS, 600);

    let t0 = FIXTURE_NOW;
    let claude_live = build_live_claude(t0)?;
    let grok_unconfigured = build_unconfigured_grok()?;
    let prior = build_dashboard(
        t0,
        vec![
            claude_live.clone(),
            build_live_google(t0)?,
            grok_unconfigured.clone(),
        ],
    );

    // Timeout within 600s grace preserves the older reading as snapshot_cache.
    let t1 = t0 + 180;
    let fresh_t1 = build_dashboard(
        t1,
        vec![
            claude_live.clone(),
            build_timed_out_google(t1)?,
            grok_unconfigured.clone(),
        ],
    );
    let stale_after_timeout =
        preserve_recent_live_on_timeout(Some(&prior), fresh_t1, t1, RECENT_LIVE_GRACE_SECS);
    let root_t1: Value =
        serde_json::from_str(&render_status(&stale_after_timeout, OutputFormat::Json)?)?;

    assert_eq!(root_t1["schema_version"].as_u64(), Some(2));
    assert_eq!(root_t1["captured_at_unix_secs"].as_u64(), Some(t1));
    assert_eq!(root_t1["active_count"].as_u64(), Some(2));
    assert_eq!(root_t1["degraded_count"].as_u64(), Some(0));

    let google_t1 = provider_json(&root_t1, "google_ultra")?;
    assert_eq!(google_t1["state"]["status"].as_str(), Some("active"));
    assert_eq!(google_t1["source_health"].as_str(), Some("snapshot_cache"));
    assert_eq!(
        google_t1["last_attempt"]["kind"].as_str(),
        Some("transient_error")
    );
    assert_eq!(
        google_t1["last_attempt"]["attempted_at_unix_secs"].as_u64(),
        Some(t1)
    );
    let g_win = &google_t1["state"]["windows"][0];
    assert_required_window_keys(g_win)?;
    assert_eq!(g_win["observed_at_unix_secs"].as_u64(), Some(t0));
    assert_eq!(g_win["resets_at_unix_secs"].as_u64(), Some(t0 + 7_200));
    let rem_t1 = g_win["resets_in_secs"]
        .as_u64()
        .ok_or("expected advanced resets_in_secs")?;
    assert!(rem_t1.abs_diff(7_200 - 180) <= 2);
    let elapsed_t1 = g_win["elapsed"]
        .as_f64()
        .ok_or("expected advanced elapsed on retained window")?;
    assert!(elapsed_t1 > 0.60);
    assert!((elapsed_t1 - 0.61).abs() < 1e-6);
    assert_eq!(g_win["pace"]["kind"].as_str(), Some("on_pace"));
    let headroom_t1 = g_win["pace"]["headroom"]
        .as_f64()
        .ok_or("expected recomputed headroom on retained window")?;
    assert!(headroom_t1 > 0.34);
    assert!((headroom_t1 - 0.35).abs() < 1e-6);

    let ref_now = root_t1
        .get("evaluated_at_unix_secs")
        .and_then(Value::as_u64)
        .unwrap_or(t1);
    let obs_ts = g_win["observed_at_unix_secs"].as_u64().unwrap_or(t1);
    let age_secs = ref_now.saturating_sub(obs_ts);
    assert_eq!(age_secs, 180);
    assert!(age_secs < STALE_OBSERVATION_SECS);

    let claude_t1 = provider_json(&root_t1, "claude_pro")?;
    assert_eq!(claude_t1["source_health"].as_str(), Some("live_local"));
    assert!(claude_t1.get("last_attempt").is_none());

    // Timeout past 600s grace degrades google_ultra with zero windows.
    let t2 = t0 + RECENT_LIVE_GRACE_SECS + 1;
    let fresh_t2 = build_dashboard(
        t2,
        vec![claude_live, build_timed_out_google(t2)?, grok_unconfigured],
    );
    let degraded_after_grace =
        preserve_recent_live_on_timeout(Some(&prior), fresh_t2, t2, RECENT_LIVE_GRACE_SECS);
    let root_t2: Value =
        serde_json::from_str(&render_status(&degraded_after_grace, OutputFormat::Json)?)?;

    assert_eq!(root_t2["active_count"].as_u64(), Some(1));
    assert_eq!(root_t2["degraded_count"].as_u64(), Some(1));
    let google_t2 = provider_json(&root_t2, "google_ultra")?;
    assert_eq!(google_t2["state"]["status"].as_str(), Some("degraded"));
    assert_eq!(google_t2["source_health"].as_str(), Some("parse_error"));
    assert_eq!(
        google_t2["last_attempt"]["kind"].as_str(),
        Some("transient_error")
    );
    assert!(google_t2["state"].get("windows").is_none());

    Ok(())
}

struct BackdatedCachedWindow {
    captured_at: u64,
    resets_at: u64,
    orig_resets_in: u64,
    orig_elapsed: f64,
    orig_headroom: f64,
}

fn backdate_cached_snapshot(
    snapshot_path: &Path,
    shift_secs: u64,
) -> Result<BackdatedCachedWindow, Box<dyn Error>> {
    let mut cached_file: Value = serde_json::from_str(&fs::read_to_string(snapshot_path)?)?;
    assert_eq!(
        cached_file["claude_auth"]["kind"].as_str(),
        Some("non_oauth")
    );
    assert!(cached_file["web_state_fingerprint"].is_string());

    let orig_captured = cached_file["captured_at_unix_secs"]
        .as_u64()
        .ok_or("missing captured_at_unix_secs in cached snapshot")?;
    let captured_at = orig_captured - shift_secs;
    cached_file["captured_at_unix_secs"] = json!(captured_at);
    if let Some(obj) = cached_file.as_object_mut() {
        obj.remove("evaluated_at_unix_secs");
    }

    let providers = cached_file["providers"]
        .as_array_mut()
        .ok_or("missing providers array in cached snapshot")?;
    let claude = providers
        .iter_mut()
        .find(|p| p["id"].as_str() == Some("claude_pro"))
        .ok_or("missing claude_pro in cached snapshot")?;
    let win = &mut claude["state"]["windows"][0];
    let orig_resets_in = win["resets_in_secs"]
        .as_u64()
        .ok_or("missing resets_in_secs in cached snapshot")?;
    let orig_resets_at = win["resets_at_unix_secs"]
        .as_u64()
        .ok_or("missing resets_at_unix_secs in cached snapshot")?;
    let orig_elapsed = win["elapsed"]
        .as_f64()
        .ok_or("missing elapsed in cached snapshot")?;
    let orig_headroom = win["pace"]["headroom"]
        .as_f64()
        .ok_or("missing headroom in cached snapshot")?;
    let resets_at = orig_resets_at - shift_secs;
    win["resets_at_unix_secs"] = json!(resets_at);
    if cached_file["bottleneck"].is_object() {
        cached_file["bottleneck"]["resets_at_unix_secs"] = json!(resets_at);
    }

    fs::write(snapshot_path, serde_json::to_string(&cached_file)?)?;
    Ok(BackdatedCachedWindow {
        captured_at,
        resets_at,
        orig_resets_in,
        orig_elapsed,
        orig_headroom,
    })
}

#[test]
fn cli_status_json_fresh_and_cached_fast_path_share_versioned_contract()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    let home = tmp.path();
    let cache_dir = home.join(".cache");
    fs::create_dir_all(home.join(".claude"))?;
    fs::create_dir_all(cache_dir.join("pace"))?;

    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let observed_at = now - 10;
    let statusline = format!(
        r#"{{"observed_at":{observed_at},"rate_limits":{{"five_hour":{{"used_percentage":33.0,"resets_at":{}}}}}}}"#,
        now + 10_000
    );
    fs::write(cache_dir.join("pace/claude-statusline.json"), statusline)?;

    let bin = env!("CARGO_BIN_EXE_pace");
    let fresh_out = Command::new(bin)
        .args(["status", "--format", "json", "--fresh"])
        .env("HOME", home)
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("PATH", "")
        .output()?;
    assert!(
        fresh_out.status.success(),
        "pace status --format json --fresh failed: {}",
        String::from_utf8_lossy(&fresh_out.stderr)
    );
    let fresh_json: Value = serde_json::from_slice(&fresh_out.stdout)?;
    assert_eq!(fresh_json["schema_version"].as_u64(), Some(2));
    assert!(fresh_json.get("evaluated_at_unix_secs").is_none());

    let snapshot_path = cache_dir.join("pace/last-snapshot.json");
    assert!(snapshot_path.exists());
    let backdated = backdate_cached_snapshot(&snapshot_path, 10)?;

    let cached_out = Command::new(bin)
        .args(["status", "--format", "json"])
        .env("HOME", home)
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("PATH", "")
        .output()?;
    assert!(
        cached_out.status.success(),
        "pace status --format json failed: {}",
        String::from_utf8_lossy(&cached_out.stderr)
    );
    let cached_json: Value = serde_json::from_slice(&cached_out.stdout)?;
    assert_eq!(cached_json["schema_version"].as_u64(), Some(2));
    assert_eq!(
        cached_json["captured_at_unix_secs"].as_u64(),
        Some(backdated.captured_at)
    );
    let evaluated_at = cached_json["evaluated_at_unix_secs"]
        .as_u64()
        .ok_or("expected evaluated_at_unix_secs on aged cached fast-path hit")?;
    assert!(
        evaluated_at >= backdated.captured_at + 10,
        "expected evaluated_at_unix_secs ({evaluated_at}) to advance past backdated capture ({})",
        backdated.captured_at
    );

    let claude = provider_json(&cached_json, "claude_pro")?;
    assert_eq!(claude["state"]["status"].as_str(), Some("active"));
    assert_eq!(claude["source_health"].as_str(), Some("live_local"));
    let win = &claude["state"]["windows"][0];
    assert_eq!(win["observed_at_unix_secs"].as_u64(), Some(observed_at));
    assert_eq!(
        win["resets_at_unix_secs"].as_u64(),
        Some(backdated.resets_at)
    );
    let advanced_resets_in = win["resets_in_secs"]
        .as_u64()
        .ok_or("expected advanced resets_in_secs on cached hit")?;
    assert!(advanced_resets_in < backdated.orig_resets_in);
    let expected_rem = backdated.resets_at.saturating_sub(evaluated_at);
    assert!(advanced_resets_in.abs_diff(expected_rem) <= 2);
    let advanced_elapsed = win["elapsed"]
        .as_f64()
        .ok_or("expected advanced elapsed on cached hit")?;
    assert!(advanced_elapsed > backdated.orig_elapsed);
    assert_eq!(win["pace"]["kind"].as_str(), Some("on_pace"));
    let advanced_headroom = win["pace"]["headroom"]
        .as_f64()
        .ok_or("expected advanced headroom on cached hit")?;
    assert!(advanced_headroom > backdated.orig_headroom);
    assert_eq!(
        cached_json["bottleneck"]["resets_in_secs"].as_u64(),
        Some(advanced_resets_in)
    );

    Ok(())
}

#[test]
fn cli_status_json_multi_account_contract_and_timeout_retention() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    let home = tmp.path();
    fs::create_dir_all(home.join(".claude"))?;
    fs::create_dir_all(home.join(".cache/pace"))?;
    let statusline = format!(
        r#"{{"observed_at":{FIXTURE_NOW},"rate_limits":{{"five_hour":{{"used_percentage":35.0,"resets_at":{}}}}}}}"#,
        FIXTURE_NOW + 10_800
    );
    fs::write(home.join(".cache/pace/claude-statusline.json"), statusline)?;
    let usage_json = format!(
        r#"{{
            "providers": {{
                "claude-pro": {{
                    "plan_label": "Claude Pro",
                    "observed_at_unix": {FIXTURE_NOW},
                    "windows": [{{"kind": "rolling_5h", "used_ratio": 0.35, "resets_at_unix": {}}}],
                    "accounts": [
                        {{
                            "plan_label": "Claude Team",
                            "account_label": "Work",
                            "observed_at_unix": {FIXTURE_NOW},
                            "windows": [{{"kind": "weekly_7d", "used_ratio": 0.80, "resets_at_unix": {}}}]
                        }}
                    ]
                }}
            }}
        }}"#,
        FIXTURE_NOW + 10_800,
        FIXTURE_NOW + 300_000
    );
    fs::write(home.join(".cache/pace/usage.json"), usage_json)?;

    let raw = run_pace_status_json(&home.to_string_lossy(), FIXTURE_NOW)?;
    let root: Value = serde_json::from_str(&raw)?;
    assert_eq!(root["total_providers"].as_u64(), Some(7));
    let claudes: Vec<&Value> = root["providers"]
        .as_array()
        .ok_or("expected providers array")?
        .iter()
        .filter(|p| p["id"].as_str() == Some("claude_pro"))
        .collect();
    assert_eq!(claudes.len(), 2);
    assert!(claudes[0].get("account_label").is_none());
    assert_eq!(claudes[0]["account_active"].as_bool(), Some(true));
    assert_eq!(claudes[1]["account_label"].as_str(), Some("Work"));
    assert_eq!(claudes[1]["account_active"].as_bool(), Some(false));

    let grok = provider_json(&root, "grok_ultra")?;
    assert!(grok.get("account_active").is_none());

    // Timeout retention matches strictly by (id, account_label) across multi-account siblings.
    let prior: DashboardSnapshot = serde_json::from_str(&raw)?;
    let mut fresh = prior.clone();
    fresh.captured_at_unix_secs = FIXTURE_NOW + 60;
    let timed_out_primary = fresh
        .providers
        .iter_mut()
        .find(|p| p.id == ProviderId::ClaudePro && p.account_label.is_none())
        .ok_or("missing primary claude_pro")?;
    timed_out_primary.source_health = SourceHealth::ParseError;
    timed_out_primary.state = ProviderState::Degraded {
        reason: NonEmptyLabel::new("probe timed out after 10000ms")?,
    };
    let retained = preserve_recent_live_on_timeout(
        Some(&prior),
        fresh,
        FIXTURE_NOW + 60,
        RECENT_LIVE_GRACE_SECS,
    );
    let retained_claudes: Vec<&ProviderSnapshot> = retained
        .providers
        .iter()
        .filter(|p| p.id == ProviderId::ClaudePro)
        .collect();
    assert_eq!(retained_claudes.len(), 2);
    assert_eq!(retained_claudes[0].account_active, Some(true));
    assert_eq!(
        retained_claudes[0].source_health,
        SourceHealth::SnapshotCache
    );
    assert!(matches!(
        retained_claudes[0].state,
        ProviderState::Active { .. }
    ));
    assert_eq!(
        retained_claudes[0].last_attempt.as_ref().map(|a| a.kind),
        Some(RefreshAttemptKind::TransientError)
    );
    assert_eq!(retained_claudes[1].account_active, Some(false));
    assert_eq!(
        retained_claudes[1]
            .account_label
            .as_ref()
            .map(NonEmptyLabel::as_str),
        Some("Work")
    );
    assert!(retained_claudes[1].last_attempt.is_none());
    Ok(())
}
