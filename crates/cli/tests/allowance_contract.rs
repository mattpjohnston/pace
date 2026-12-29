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
    assert_eq!(claude["display_name"].as_str(), Some("Claude"));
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
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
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
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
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
        quota_model: None,
        credit_balances: Vec::new(),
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
        quota_model: None,
        credit_balances: Vec::new(),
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

#[cfg(unix)]
fn write_executable_script(path: &Path, contents: &str) -> Result<(), Box<dyn Error>> {
    use std::io::Write as _;
    use std::process::Stdio;

    let mut child = Command::new("sh")
        .arg("-c")
        .arg("cat > \"$1\" && chmod 0755 \"$1\"")
        .arg("pace-test-write-exec")
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(contents.as_bytes())?;
    }
    let status = child.wait()?;
    assert!(status.success());
    Ok(())
}

#[cfg(unix)]
fn backdate_all_providers_in_snapshot(
    snapshot_path: &Path,
    shift_secs: u64,
) -> Result<u64, Box<dyn Error>> {
    let mut cached_file: Value = serde_json::from_str(&fs::read_to_string(snapshot_path)?)?;
    let orig_captured = cached_file["captured_at_unix_secs"]
        .as_u64()
        .ok_or("missing captured_at_unix_secs")?;
    let shifted = orig_captured.saturating_sub(shift_secs);
    cached_file["captured_at_unix_secs"] = json!(shifted);
    if let Some(obj) = cached_file.as_object_mut() {
        obj.remove("evaluated_at_unix_secs");
    }
    if let Some(obs) = cached_file["bottleneck"]["observed_at_unix_secs"].as_u64() {
        cached_file["bottleneck"]["observed_at_unix_secs"] = json!(obs.saturating_sub(shift_secs));
    }
    if let Some(providers) = cached_file["providers"].as_array_mut() {
        for p in providers {
            if let Some(att) = p["last_attempt"]["attempted_at_unix_secs"].as_u64() {
                p["last_attempt"]["attempted_at_unix_secs"] = json!(att.saturating_sub(shift_secs));
            }
            if let Some(windows) = p["state"]["windows"].as_array_mut() {
                for w in windows {
                    if let Some(obs) = w["observed_at_unix_secs"].as_u64() {
                        w["observed_at_unix_secs"] = json!(obs.saturating_sub(shift_secs));
                    }
                }
            }
        }
    }
    fs::write(snapshot_path, serde_json::to_string(&cached_file)?)?;
    Ok(shifted)
}

#[cfg(unix)]
struct RemoveFileOnDrop(std::path::PathBuf);

#[cfg(unix)]
impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(unix)]
struct AmbientGrokFixture {
    _tmp: TempDir,
    home: std::path::PathBuf,
    cache_dir: std::path::PathBuf,
    fake_bin: std::path::PathBuf,
    probe_log: std::path::PathBuf,
    pct_file: std::path::PathBuf,
    hold_file: std::path::PathBuf,
    snapshot_path: std::path::PathBuf,
}

#[cfg(unix)]
impl AmbientGrokFixture {
    fn new(initial_pct: &str) -> Result<Self, Box<dyn Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path().to_path_buf();
        let cache_dir = home.join(".cache");
        let fake_bin = home.join("fake-bin");
        fs::create_dir_all(home.join(".grok"))?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        fs::create_dir_all(&fake_bin)?;

        let probe_log = home.join("grok-calls.log");
        let pct_file = home.join("grok-pct.txt");
        let hold_file = home.join("grok-hold.flag");
        let snapshot_path = cache_dir.join("pace/last-snapshot.json");
        let reset_ts = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 86_400;
        fs::write(&pct_file, format!("{initial_pct}\n"))?;

        // Shadow any host CLIs in /usr/local/bin or Homebrew so tests stay fast and hermetic.
        for other in ["agy", "codex", "opencode", "gh", "curl"] {
            write_executable_script(&fake_bin.join(other), "#!/bin/sh\nexit 127\n")?;
        }

        let grok_script = format!(
            "#!/bin/sh\nprintf 'hit\\n' >> \"{}\"\nif [ -x /bin/sleep ]; then SLEEP=/bin/sleep; else SLEEP=/usr/bin/sleep; fi\nif [ -f \"{}\" ]; then\n  i=0\n  while [ -f \"{}\" ] && [ \"$i\" -lt 200 ]; do\n    \"$SLEEP\" 0.05\n    i=$((i + 1))\n  done\nfi\nIFS= read -r pct < \"{}\"\nprintf '{{\"plan\":\"Grok Ultra\",\"used_percent\":%s,\"resets_at_unix\":{reset_ts}}}\\n' \"$pct\"\n",
            probe_log.display(),
            hold_file.display(),
            hold_file.display(),
            pct_file.display()
        );
        write_executable_script(&fake_bin.join("grok"), &grok_script)?;

        Ok(Self {
            _tmp: tmp,
            home,
            cache_dir,
            fake_bin,
            probe_log,
            pct_file,
            hold_file,
            snapshot_path,
        })
    }

    fn run_pace(&self, args: &[&str], no_bg: bool) -> Result<std::process::Output, Box<dyn Error>> {
        let bin = env!("CARGO_BIN_EXE_pace");
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .env("HOME", &self.home)
            .env("XDG_CACHE_HOME", &self.cache_dir)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("PATH", &self.fake_bin)
            .env_remove("NO_COLOR");
        if no_bg {
            cmd.env("PACE_NO_BACKGROUND_REFRESH", "1");
        } else {
            cmd.env_remove("PACE_NO_BACKGROUND_REFRESH");
        }
        Ok(cmd.output()?)
    }

    fn probe_call_count(&self) -> Result<usize, Box<dyn Error>> {
        Ok(fs::read_to_string(&self.probe_log)?.lines().count())
    }

    fn clear_degraded_providers_in_snapshot(&self) -> Result<(), Box<dyn Error>> {
        let mut cached_file: Value =
            serde_json::from_str(&fs::read_to_string(&self.snapshot_path)?)?;
        if let Some(providers) = cached_file["providers"].as_array_mut() {
            for p in providers {
                if p["state"]["status"].as_str() == Some("degraded") {
                    p["source_health"] = json!("missing");
                    p["state"] = json!({"status": "unconfigured", "hint": "Not configured"});
                    if let Some(obj) = p.as_object_mut() {
                        obj.remove("last_attempt");
                    }
                }
            }
        }
        cached_file["degraded_count"] = json!(0);
        fs::write(&self.snapshot_path, serde_json::to_string(&cached_file)?)?;
        Ok(())
    }

    fn assert_layer0_freshness(&self, expect_stale: bool) -> Result<(), Box<dyn Error>> {
        let tmux = self.run_pace(&["status", "--format", "tmux"], true)?;
        assert!(tmux.status.success());
        let tmux_text = String::from_utf8(tmux.stdout)?;
        let waybar = self.run_pace(&["status", "--format", "waybar"], true)?;
        assert!(waybar.status.success());
        let waybar_json: Value = serde_json::from_slice(&waybar.stdout)?;
        if expect_stale {
            assert!(
                tmux_text.contains("#[fg=colour214,bold]") && tmux_text.contains('~'),
                "expected stale amber marker in tmux output, got: {tmux_text}"
            );
            assert_eq!(waybar_json["class"].as_str(), Some("stale"));
        } else {
            assert!(
                tmux_text.contains("#[fg=colour249]Grok 24%") && !tmux_text.contains('~'),
                "expected monochrome non-stale tmux output, got: {tmux_text}"
            );
            assert_eq!(waybar_json["class"].as_str(), Some("on-pace"));
        }
        Ok(())
    }
}

#[cfg(unix)]
#[test]
fn cli_ambient_warm_and_stale_cache_return_immediately_and_honor_fresh()
-> Result<(), Box<dyn Error>> {
    use std::time::{Duration, Instant};

    let fx = AmbientGrokFixture::new("24.0")?;

    // 1. Seed cache via --fresh (1 live grok call).
    let seed = fx.run_pace(&["status", "--format", "json", "--fresh"], true)?;
    assert!(
        seed.status.success(),
        "seed failed: {}",
        String::from_utf8_lossy(&seed.stderr)
    );
    assert_eq!(fx.probe_call_count()?, 1);

    // 2. Warm hit (<= 30s) invokes zero probes even after fake grok value changes.
    fs::write(&fx.pct_file, "61.0\n")?;
    let warm = fx.run_pace(&["status", "--format", "json"], true)?;
    assert!(warm.status.success());
    let warm_json: Value = serde_json::from_slice(&warm.stdout)?;
    assert_eq!(
        provider_json(&warm_json, "grok_ultra")?["source_health"].as_str(),
        Some("live_local")
    );
    assert_eq!(fx.probe_call_count()?, 1);

    // 3. Routine 45s cache hit (> 30s, < 600s) with PACE_NO_BACKGROUND_REFRESH=1 stays monochrome
    //    on tmux and "on-pace" on Waybar while advancing evaluated_at_unix_secs.
    let shifted_routine = backdate_all_providers_in_snapshot(&fx.snapshot_path, 45)?;
    let started = Instant::now();
    let routine_json_out = fx.run_pace(&["status", "--format", "json"], true)?;
    assert!(routine_json_out.status.success());
    assert!(started.elapsed() < Duration::from_secs(2));
    let routine_json: Value = serde_json::from_slice(&routine_json_out.stdout)?;
    assert_eq!(
        routine_json["captured_at_unix_secs"].as_u64(),
        Some(shifted_routine)
    );
    assert!(
        routine_json["evaluated_at_unix_secs"]
            .as_u64()
            .is_some_and(|ev| ev >= shifted_routine + 45)
    );
    let grok_routine = provider_json(&routine_json, "grok_ultra")?;
    assert_eq!(grok_routine["source_health"].as_str(), Some("live_local"));
    assert!(grok_routine.get("last_attempt").is_none());
    assert_eq!(fx.probe_call_count()?, 1);
    assert!(!fx.cache_dir.join("pace/ambient-refresh.lock").exists());

    // Simulate routine 30s/60s tmux and Waybar snippet polling with zero degraded providers
    // (no amber flash or `~` marker).
    fx.clear_degraded_providers_in_snapshot()?;
    fx.assert_layer0_freshness(false)?;

    // 4. Aged cache hit (>= 600s, <= 24h) demotes to snapshot_cache, attaches stale, and flags Layer 0.
    let shifted_captured = backdate_all_providers_in_snapshot(&fx.snapshot_path, 700)?;
    let started_stale = Instant::now();
    let stale_no_bg = fx.run_pace(&["status", "--format", "json"], true)?;
    assert!(stale_no_bg.status.success());
    assert!(started_stale.elapsed() < Duration::from_secs(2));
    let stale_json: Value = serde_json::from_slice(&stale_no_bg.stdout)?;
    assert_eq!(
        stale_json["captured_at_unix_secs"].as_u64(),
        Some(shifted_captured)
    );
    assert!(
        stale_json["evaluated_at_unix_secs"]
            .as_u64()
            .is_some_and(|ev| ev >= shifted_captured + 700)
    );
    let grok_stale = provider_json(&stale_json, "grok_ultra")?;
    assert_eq!(grok_stale["source_health"].as_str(), Some("snapshot_cache"));
    assert_eq!(grok_stale["last_attempt"]["kind"].as_str(), Some("stale"));
    assert_eq!(fx.probe_call_count()?, 1);
    assert!(!fx.cache_dir.join("pace/ambient-refresh.lock").exists());

    fx.assert_layer0_freshness(true)?;

    // Non-TTY default `pace` (no subcommand) uses the same ambient fast path and surfaces `[STALE]`.
    let non_tty = fx.run_pace(&[], true)?;
    assert!(non_tty.status.success());
    let non_tty_text = String::from_utf8(non_tty.stdout)?;
    assert!(
        non_tty_text.contains("Grok") && non_tty_text.contains("[STALE]"),
        "expected stale ambient non-TTY status, got: {non_tty_text}"
    );
    assert_eq!(fx.probe_call_count()?, 1);

    // 5. `--fresh` still bypasses cache and blocks for a live probe.
    fs::write(&fx.pct_file, "78.0\n")?;
    let forced = fx.run_pace(&["status", "--format", "json", "--fresh"], true)?;
    assert!(forced.status.success());
    let forced_json: Value = serde_json::from_slice(&forced.stdout)?;
    assert!(forced_json.get("evaluated_at_unix_secs").is_none());
    let forced_grok = provider_json(&forced_json, "grok_ultra")?;
    assert_eq!(forced_grok["source_health"].as_str(), Some("live_local"));
    let forced_used = forced_grok["state"]["windows"][0]["used"]
        .as_f64()
        .ok_or("missing forced used ratio")?;
    assert!((forced_used - 0.78).abs() < 1e-3);
    assert_eq!(fx.probe_call_count()?, 2);
    Ok(())
}

#[cfg(unix)]
#[test]
fn cli_ambient_stale_cache_deduplicates_detached_background_refresh() -> Result<(), Box<dyn Error>>
{
    use std::time::{Duration, Instant};

    let fx = AmbientGrokFixture::new("24.0")?;
    let seed = fx.run_pace(&["status", "--format", "json", "--fresh"], true)?;
    assert!(seed.status.success());
    assert_eq!(fx.probe_call_count()?, 1);

    fs::write(&fx.pct_file, "61.0\n")?;
    let _ = backdate_all_providers_in_snapshot(&fx.snapshot_path, 700)?;

    // Hold fake grok open to prove rapid ambient polls return without waiting on stdio EOF or CLI latency.
    fs::write(&fx.hold_file, "hold")?;
    let hold_guard = RemoveFileOnDrop(fx.hold_file.clone());
    let bg_started = Instant::now();
    let poll_1 = fx.run_pace(&["status", "--format", "json"], false)?;
    assert!(poll_1.status.success());
    let poll_2 = fx.run_pace(&["status", "--format", "json"], false)?;
    assert!(poll_2.status.success());
    assert!(
        bg_started.elapsed() < Duration::from_secs(3),
        "ambient stale polls blocked on detached background probe ({:?})",
        bg_started.elapsed()
    );
    let poll_1_json: Value = serde_json::from_slice(&poll_1.stdout)?;
    assert_eq!(
        provider_json(&poll_1_json, "grok_ultra")?["source_health"].as_str(),
        Some("snapshot_cache")
    );
    let poll_2_json: Value = serde_json::from_slice(&poll_2.stdout)?;
    assert_eq!(
        provider_json(&poll_2_json, "grok_ultra")?["source_health"].as_str(),
        Some("snapshot_cache")
    );
    drop(hold_guard);

    // Wait for observable background refresh completion (`last-snapshot.json` reflects 61% used).
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    let mut refreshed = false;
    while Instant::now() < wait_deadline {
        if let Ok(raw) = fs::read_to_string(&fx.snapshot_path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Ok(grok) = provider_json(&val, "grok_ultra")
            && grok["state"]["windows"][0]["used"]
                .as_f64()
                .is_some_and(|u| (u - 0.61).abs() < 1e-3)
        {
            refreshed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        refreshed,
        "expected detached background refresh to update last-snapshot.json to 61%"
    );
    assert_eq!(fx.probe_call_count()?, 2);

    // Subsequent ambient poll hits warm cache (<= 30s) with fresh 61% data and zero additional probes.
    let post_bg = fx.run_pace(&["status", "--format", "json"], false)?;
    assert!(post_bg.status.success());
    let post_bg_json: Value = serde_json::from_slice(&post_bg.stdout)?;
    let post_grok = provider_json(&post_bg_json, "grok_ultra")?;
    assert_eq!(post_grok["source_health"].as_str(), Some("live_local"));
    assert_eq!(fx.probe_call_count()?, 2);
    Ok(())
}

#[cfg(unix)]
#[test]
fn cli_ambient_stale_cache_does_not_serve_invalidated_web_fingerprint() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new()?;
    let home = tmp.path();
    let cache_dir = home.join(".cache");
    let web_dir = cache_dir.join("pace/web-telemetry");
    fs::create_dir_all(home.join(".claude"))?;
    fs::create_dir_all(&web_dir)?;

    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let bin = env!("CARGO_BIN_EXE_pace");

    // Seed initial snapshot with no web telemetry.
    let seed = Command::new(bin)
        .args(["status", "--format", "json", "--fresh"])
        .env("HOME", home)
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("PATH", "")
        .env("PACE_NO_BACKGROUND_REFRESH", "1")
        .output()?;
    assert!(seed.status.success());

    // Backdate snapshot to 120s (stale range) and mutate web-telemetry to invalidate fingerprint.
    let snapshot_path = cache_dir.join("pace/last-snapshot.json");
    let _ = backdate_all_providers_in_snapshot(&snapshot_path, 120)?;
    fs::write(
        web_dir.join("claude-pro.json"),
        format!(
            r#"{{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude Pro","captured_at_unix_secs":{},"windows":[{{"kind":"rolling_5h","used_ratio":0.52,"resets_at_unix":{}}}]}}"#,
            now,
            now + 10_000
        ),
    )?;

    // Ambient read must NOT serve mismatched stale cache; it must probe live and reflect web_session.
    let after = Command::new(bin)
        .args(["status", "--format", "json"])
        .env("HOME", home)
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("PATH", "")
        .env("PACE_NO_BACKGROUND_REFRESH", "1")
        .output()?;
    assert!(after.status.success());
    let after_json: Value = serde_json::from_slice(&after.stdout)?;
    let claude = provider_json(&after_json, "claude_pro")?;
    assert_eq!(claude["source_health"].as_str(), Some("web_session"));
    assert!(claude.get("last_attempt").is_none());
    let used = claude["state"]["windows"][0]["used"]
        .as_f64()
        .ok_or("missing claude used ratio")?;
    assert!((used - 0.52).abs() < 1e-3);
    Ok(())
}
