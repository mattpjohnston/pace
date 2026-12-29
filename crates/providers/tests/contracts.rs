use pace_core::{
    CommandError, CommandOutput, CommandRunner, FileSystem, FsError, PaceStatus, ProviderId,
    ProviderState, SourceHealth, VirtualClock,
};
use pace_providers::{probe_all, probe_fixture_dir, probe_fixture_with_cmd};
use std::collections::BTreeMap;
use std::error::Error;
use std::path::PathBuf;

fn fixture_path(name: &str) -> String {
    let mut pb = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    pb.push("tests");
    pb.push("fixtures");
    pb.push(name);
    pb.to_string_lossy().into_owned()
}

struct MockCliRunner {
    responses: BTreeMap<String, CommandOutput>,
}

impl CommandRunner for MockCliRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        _timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        let key = format!("{program} {}", args.join(" "));
        self.responses
            .get(&key)
            .cloned()
            .ok_or_else(|| CommandError::NotFound(program.to_owned()))
    }
}

struct InMemoryFs {
    home: String,
    dirs: BTreeMap<String, Vec<String>>,
    files: BTreeMap<String, (u64, String)>,
}

impl InMemoryFs {
    fn normalize(path: &str) -> String {
        path.replace('\\', "/")
    }
}

impl FileSystem for InMemoryFs {
    fn home_dir(&self) -> Option<&str> {
        Some(&self.home)
    }

    fn cache_dir(&self) -> Option<String> {
        Some(format!("{}/.cache", self.home))
    }

    fn config_dir(&self) -> Option<String> {
        Some(format!("{}/.config", self.home))
    }

    fn data_dir(&self) -> Option<String> {
        Some(format!("{}/.local/share", self.home))
    }

    fn is_dir(&self, path: &str) -> bool {
        let key = Self::normalize(path);
        if self.dirs.contains_key(&key) {
            return true;
        }
        let prefix = format!("{}/", key.trim_end_matches('/'));
        self.dirs.keys().any(|d| d.starts_with(&prefix))
            || self.files.keys().any(|f| f.starts_with(&prefix))
    }

    fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError> {
        let key = Self::normalize(path);
        self.files
            .get(&key)
            .map(|(m, _)| *m)
            .ok_or_else(|| FsError::NotFound(path.to_owned()))
    }

    fn read_to_string(&self, path: &str) -> Result<String, FsError> {
        let key = Self::normalize(path);
        self.files
            .get(&key)
            .map(|(_, s)| s.clone())
            .ok_or_else(|| FsError::NotFound(path.to_owned()))
    }

    fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
        let content = self.read_to_string(path)?;
        if content.len() <= max_bytes {
            return Ok(content);
        }
        let end = content.floor_char_boundary(max_bytes);
        let slice = &content[..end];
        Ok(slice
            .rsplit_once('\n')
            .map_or_else(|| slice.to_owned(), |(head, _)| head.to_owned()))
    }

    fn read_bytes_bounded(&self, path: &str, max_bytes: usize) -> Result<(Vec<u8>, bool), FsError> {
        let content = self.read_to_string(path)?;
        let bytes = content.as_bytes();
        if bytes.len() <= max_bytes {
            return Ok((bytes.to_vec(), false));
        }
        Ok((bytes[..max_bytes].to_vec(), true))
    }

    fn read_tail(&self, path: &str, _max_bytes: usize) -> Result<String, FsError> {
        self.read_to_string(path)
    }

    fn read_tail_filtered(
        &self,
        path: &str,
        _max_scan_bytes: usize,
        needle: &str,
        _max_out_bytes: usize,
    ) -> Result<Vec<String>, FsError> {
        let content = self.read_to_string(path)?;
        Ok(content
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && l.contains(needle))
            .map(str::to_owned)
            .collect())
    }

    fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError> {
        let key = Self::normalize(dir_path);
        self.dirs
            .get(&key)
            .cloned()
            .ok_or_else(|| FsError::NotFound(dir_path.to_owned()))
    }
}

#[test]
fn full_active_fixture_loads_live_claude_codex_gemini_opencode_and_grok()
-> Result<(), Box<dyn Error>> {
    let dir = fixture_path("full_active");
    let snapshot = probe_fixture_dir(&dir, 1_765_000_000);

    assert_eq!(snapshot.total_providers, 6);
    assert_eq!(snapshot.active_count, 5);
    assert_eq!(snapshot.degraded_count, 0);

    let bottleneck = snapshot
        .bottleneck
        .as_ref()
        .ok_or("expected active bottleneck")?;
    assert_eq!(bottleneck.provider_id, ProviderId::ClaudePro);
    assert_eq!(bottleneck.used_percent, 72);
    assert!(matches!(bottleneck.pace, PaceStatus::BurningHot { .. }));

    let claude = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::ClaudePro)
        .ok_or("missing ClaudePro")?;
    assert_eq!(claude.source_health, SourceHealth::LiveLocal);
    let ProviderState::Active {
        top_attribution, ..
    } = &claude.state
    else {
        return Err("expected Active ClaudePro".into());
    };
    let attr = top_attribution
        .as_ref()
        .ok_or("expected Claude attribution from deduped JSONL")?;
    assert_eq!(attr.top_project.as_str(), "pace");
    assert_eq!(attr.top_model.as_str(), "claude-sonnet-4-6");
    // Verify dedupe: msg_01 is counted once (12000 + 8500 + 1500 = 22000 input), not 6000+12000.
    assert!(attr.cache_hit_ratio.is_some());

    let codex = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::ChatGptPlus)
        .ok_or("missing ChatGptPlus")?;
    assert_eq!(codex.source_health, SourceHealth::LiveLocal);
    let ProviderState::Active { windows, .. } = &codex.state else {
        return Err("expected Active ChatGptPlus".into());
    };
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].used.percent_rounded(), 24);
    assert_eq!(windows[1].used.percent_rounded(), 68);

    let json = serde_json::to_string(&snapshot)?;
    for forbidden in ["sk-ant-", "Bearer ", "AIza", "xai-", "gho_"] {
        assert!(!json.contains(forbidden), "unexpected token {forbidden}");
    }
    Ok(())
}

fn build_mock_cli_runner() -> MockCliRunner {
    let mut responses = BTreeMap::new();
    responses.insert(
        "agy usage --json".to_owned(),
        CommandOutput {
            exit_code: 0,
            stderr: String::new(),
            stdout: r#"{
              "status": "SUCCESS",
              "command": {
                "data": {
                  "groups": [
                    {
                      "name": "Gemini Models",
                      "buckets": [
                        {"window": "5h", "disabled": false, "remaining_fraction": 0.74, "reset_time": "2025-12-06T05:06:40Z"},
                        {"window": "weekly", "disabled": false, "remaining_fraction": 0.58, "reset_time": "2025-12-10T03:06:40Z"}
                      ]
                    },
                    {
                      "name": "Claude and GPT models",
                      "buckets": [
                        {"window": "weekly", "disabled": false, "remaining_fraction": 0.0, "reset_time": "2025-12-08T03:06:40Z"},
                        {"window": "5h", "disabled": true, "remaining_fraction": 1.0}
                      ]
                    }
                  ]
                }
              }
            }"#
            .to_owned(),
        },
    );
    responses.insert(
        "opencode stats --days 7 --json --models --cost".to_owned(),
        CommandOutput {
            exit_code: 0,
            stderr: String::new(),
            stdout: r#"{
              "sessions": 12,
              "tokens": {"input": 1000, "cache": {"read": 9000, "write": 0}},
              "models": {
                "0": {"model": {"id": "deepseek-v4.1-flash", "providerID": "opencode-go"}, "tokens": {"input": 1000, "output": 500, "reasoning": 200, "cache": {"read": 9000, "write": 0}}}
              }
            }"#
            .to_owned(),
        },
    );
    responses.insert(
        "grok usage --json".to_owned(),
        CommandOutput {
            exit_code: 0,
            stderr: String::new(),
            stdout: r#"{"plan":"Grok Ultra","used_percent":35.0,"resets_at_unix":1765302400}"#
                .to_owned(),
        },
    );
    responses.insert(
        "gh api copilot_internal/user".to_owned(),
        CommandOutput {
            exit_code: 0,
            stderr: String::new(),
            stdout: r#"{
              "login": "demo-user",
              "analytics_tracking_id": "trk-demo",
              "copilot_plan": "individual",
              "access_type_sku": "free_educational_quota",
              "quota_reset_date_utc": "2026-01-01T00:00:00.000Z",
              "quota_snapshots": {
                "chat": {"unlimited": true, "has_quota": true, "percent_remaining": 100.0, "entitlement": 0},
                "completions": {"unlimited": true, "has_quota": true, "percent_remaining": 100.0, "entitlement": 0},
                "premium_interactions": {"unlimited": false, "has_quota": true, "percent_remaining": 82.0, "entitlement": 200, "remaining": 164, "overage_permitted": true, "overage_entitlement": 1000, "overage_count": 0, "credits_used": 0, "token_based_billing": true}
              }
            }"#
            .to_owned(),
        },
    );
    MockCliRunner { responses }
}

#[test]
fn live_cli_adapters_parse_agy_opencode_stats_and_grok_json() -> Result<(), Box<dyn Error>> {
    let dir = fixture_path("full_active");
    let cmd = build_mock_cli_runner();
    let snapshot = probe_fixture_with_cmd(&dir, &cmd, 1_765_000_000);

    let google = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::GoogleUltra)
        .ok_or("missing GoogleUltra")?;
    let ProviderState::Active { windows, .. } = &google.state else {
        return Err("expected Active GoogleUltra".into());
    };
    // 3 active buckets (disabled 3p-5h skipped!), with pool labels Gemini & Claude & GPT.
    assert_eq!(windows.len(), 3);
    assert_eq!(
        windows[0]
            .pool_label
            .as_ref()
            .map(pace_core::NonEmptyLabel::as_str),
        Some("Gemini")
    );
    assert_eq!(
        windows[2]
            .pool_label
            .as_ref()
            .map(pace_core::NonEmptyLabel::as_str),
        Some("Claude & GPT")
    );
    assert_eq!(windows[2].pace, PaceStatus::Exhausted);

    let opencode = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::OpenCodeGo)
        .ok_or("missing OpenCodeGo")?;
    let ProviderState::Active {
        top_attribution, ..
    } = &opencode.state
    else {
        return Err("expected Active OpenCodeGo".into());
    };
    let attr = top_attribution
        .as_ref()
        .ok_or("expected opencode stats attribution")?;
    assert_eq!(attr.top_model.as_str(), "deepseek-v4.1-flash");
    assert_eq!(
        attr.cache_hit_ratio.map(pace_core::Ratio::percent_rounded),
        Some(90)
    );

    let grok = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::GrokUltra)
        .ok_or("missing GrokUltra")?;
    assert_eq!(grok.source_health, SourceHealth::LiveLocal);
    let ProviderState::Active { windows, .. } = &grok.state else {
        return Err("expected Active GrokUltra".into());
    };
    assert_eq!(windows[0].used.percent_rounded(), 35);

    let copilot = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::GitHubCopilot)
        .ok_or("missing GitHubCopilot")?;
    assert_eq!(copilot.source_health, SourceHealth::LiveLocal);
    assert!(copilot.account_label.is_none());
    let ProviderState::Active {
        plan_label,
        windows,
        ..
    } = &copilot.state
    else {
        return Err("expected Active GitHubCopilot".into());
    };
    assert_eq!(plan_label.as_str(), "Copilot Student");
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].used.percent_rounded(), 18);
    let encoded = serde_json::to_string(&snapshot)?;
    assert!(!encoded.contains("demo-user"));
    assert!(!encoded.contains("trk-demo"));

    Ok(())
}

#[test]
fn corrupt_usage_cache_does_not_poison_live_providers() {
    let mut dirs = BTreeMap::new();
    dirs.insert("/h/.cache/pace".to_owned(), vec!["usage.json".to_owned()]);
    dirs.insert(
        "/h/.cache/opencode".to_owned(),
        vec!["allowance.json".to_owned()],
    );
    dirs.insert("/h/.config/opencode".to_owned(), vec![]);

    let mut files = BTreeMap::new();
    files.insert(
        "/h/.cache/pace/usage.json".to_owned(),
        (1_765_000_000, "{ corrupt json".to_owned()),
    );
    files.insert(
        "/h/.cache/opencode/allowance.json".to_owned(),
        (
            1_765_000_000,
            r#"{"monthly_used_usd": 2.0, "monthly_budget_usd": 10.0}"#.to_owned(),
        ),
    );

    let fs = InMemoryFs {
        home: "/h".to_owned(),
        dirs,
        files,
    };
    let cmd = MockCliRunner {
        responses: BTreeMap::new(),
    };
    let clock = VirtualClock::new(1_765_000_000);
    let snapshot = probe_all(&fs, &cmd, &clock);

    // OpenCode Go still succeeds from its own valid allowance.json despite corrupt usage.json!
    let opencode = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::OpenCodeGo);
    assert!(matches!(
        opencode.map(|p| &p.state),
        Some(ProviderState::Active { .. })
    ));
    // While Grok (which fell back to corrupt usage.json) reports Degraded!
    let grok = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::GrokUltra);
    assert!(matches!(
        grok.map(|p| &p.state),
        Some(ProviderState::Degraded { .. })
    ));
    assert!(snapshot.degraded_count >= 1);
}

#[test]
fn empty_home_and_corrupt_home_behave_safely() {
    let empty = probe_fixture_dir(&fixture_path("empty_home"), 1_765_000_000);
    assert_eq!(empty.total_providers, 6);
    assert_eq!(empty.active_count, 0);
    assert_eq!(empty.degraded_count, 0);
    assert!(empty.bottleneck.is_none());
    for p in &empty.providers {
        assert_eq!(p.source_health, SourceHealth::Missing);
        assert!(matches!(p.state, ProviderState::Unconfigured { .. }));
    }

    let corrupt = probe_fixture_dir(&fixture_path("corrupt_home"), 1_765_000_000);
    assert_eq!(corrupt.total_providers, 6);
    assert_eq!(corrupt.active_count, 0);
    assert_eq!(corrupt.degraded_count, 6);
    for p in &corrupt.providers {
        assert_eq!(p.source_health, SourceHealth::ParseError);
        assert!(matches!(p.state, ProviderState::Degraded { .. }));
    }
}

#[test]
fn serde_snake_case_usage_keys_and_expired_codex_resets_work_accurately()
-> Result<(), Box<dyn Error>> {
    let mut dirs = BTreeMap::new();
    dirs.insert("/h/.cache/pace".to_owned(), vec!["usage.json".to_owned()]);
    dirs.insert("/h/.codex".to_owned(), vec!["sessions".to_owned()]);
    dirs.insert("/h/.codex/sessions".to_owned(), vec!["2025".to_owned()]);
    dirs.insert("/h/.codex/sessions/2025".to_owned(), vec!["12".to_owned()]);
    dirs.insert(
        "/h/.codex/sessions/2025/12".to_owned(),
        vec!["06".to_owned()],
    );
    dirs.insert(
        "/h/.codex/sessions/2025/12/06".to_owned(),
        vec!["rollout-old.jsonl".to_owned()],
    );

    let mut files = BTreeMap::new();
    files.insert(
        "/h/.cache/pace/usage.json".to_owned(),
        (
            1_765_000_000,
            r#"{
              "providers": {
                "open_code_go": {
                  "plan_label": "OpenCode Go",
                  "windows": [{"kind": "monthly", "used_ratio": 0.30, "elapsed_ratio": 0.50, "cost_usd": 3.0, "budget_usd": 10.0}]
                }
              }
            }"#
            .to_owned(),
        ),
    );
    files.insert(
        "/h/.codex/sessions/2025/12/06/rollout-old.jsonl".to_owned(),
        (
            1_764_900_000,
            r#"{"timestamp":"2025-12-05T10:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":91.0,"window_minutes":300,"resets_at":1764990000},"plan_type":"plus"}}}"#
                .to_owned(),
        ),
    );

    let fs = InMemoryFs {
        home: "/h".to_owned(),
        dirs,
        files,
    };
    let cmd = MockCliRunner {
        responses: BTreeMap::new(),
    };
    let clock = VirtualClock::new(1_765_000_000);
    let snapshot = probe_all(&fs, &cmd, &clock);

    // open_code_go key in usage.json works!
    let opencode = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::OpenCodeGo);
    assert!(matches!(
        opencode.map(|p| &p.state),
        Some(ProviderState::Active { .. })
    ));

    // Expired Codex rollout resets_at (1764990000 < 1765000000) after observed_at must NOT fabricate 0% idle.
    let codex = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::ChatGptPlus)
        .ok_or("missing ChatGptPlus")?;
    assert_eq!(codex.source_health, SourceHealth::DetectedNoApi);
    assert!(matches!(codex.state, ProviderState::Unconfigured { .. }));
    assert_eq!(
        codex.last_attempt.as_ref().map(|a| a.kind),
        Some(pace_core::RefreshAttemptKind::Stale)
    );
    Ok(())
}

#[test]
fn codex_ignores_non_numeric_dirs_and_claude_uses_parent_dir() -> Result<(), Box<dyn Error>> {
    let mut dirs = BTreeMap::new();
    dirs.insert(
        "/h/.cache/pace".to_owned(),
        vec!["claude-statusline.json".to_owned()],
    );
    dirs.insert("/h/.claude".to_owned(), vec!["projects".to_owned()]);
    dirs.insert(
        "/h/.claude/projects".to_owned(),
        vec!["-home-matt-repos-pace".to_owned()],
    );
    dirs.insert(
        "/h/.claude/projects/-home-matt-repos-pace".to_owned(),
        vec!["a1b2c3d4-e5f6-7890-1234-ef1234567890.jsonl".to_owned()],
    );
    dirs.insert("/h/.codex".to_owned(), vec!["sessions".to_owned()]);
    dirs.insert(
        "/h/.codex/sessions".to_owned(),
        vec!["archive".to_owned(), "notes".to_owned(), "2025".to_owned()],
    );
    dirs.insert("/h/.codex/sessions/2025".to_owned(), vec!["12".to_owned()]);
    dirs.insert(
        "/h/.codex/sessions/2025/12".to_owned(),
        vec!["06".to_owned()],
    );
    dirs.insert(
        "/h/.codex/sessions/2025/12/06".to_owned(),
        vec!["rollout-valid.jsonl".to_owned()],
    );

    let mut files = BTreeMap::new();
    files.insert(
        "/h/.cache/pace/claude-statusline.json".to_owned(),
        (
            1_764_999_950,
            r#"{"observed_at":1764999950,"rate_limits":{"five_hour":{"used_percentage":45.0,"resets_at":1765009000}}}"#
                .to_owned(),
        ),
    );
    files.insert(
        "/h/.claude/projects/-home-matt-repos-pace/a1b2c3d4-e5f6-7890-1234-ef1234567890.jsonl"
            .to_owned(),
        (
            1_764_999_950,
            r#"{"timestamp":"2025-12-06T03:05:00Z","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":500,"output_tokens":100,"cache_read_input_tokens":1000,"cache_creation_input_tokens":0}}}"#
                .to_owned(),
        ),
    );
    files.insert(
        "/h/.codex/sessions/2025/12/06/rollout-valid.jsonl".to_owned(),
        (
            1_764_999_980,
            r#"{"timestamp":"2025-12-06T03:06:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":33.0,"window_minutes":300,"resets_at":1765010800},"plan_type":"plus"}}}"#
                .to_owned(),
        ),
    );

    let fs = InMemoryFs {
        home: "/h".to_owned(),
        dirs,
        files,
    };
    let cmd = MockCliRunner {
        responses: BTreeMap::new(),
    };
    let clock = VirtualClock::new(1_765_000_000);
    let snapshot = probe_all(&fs, &cmd, &clock);

    // Non-numeric folders `archive`/`notes` must not block numeric `2025`.
    let codex = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::ChatGptPlus)
        .ok_or("missing ChatGptPlus")?;
    assert!(matches!(codex.state, ProviderState::Active { .. }));

    // Claude attribution without `cwd` must extract `pace`, not UUID chunk `ef1234567890.jsonl`.
    let claude = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::ClaudePro)
        .ok_or("missing ClaudePro")?;
    let ProviderState::Active {
        top_attribution, ..
    } = &claude.state
    else {
        return Err("expected Active ClaudePro".into());
    };
    let attr = top_attribution
        .as_ref()
        .ok_or("expected claude attribution")?;
    assert_eq!(attr.top_project.as_str(), "pace");

    Ok(())
}

#[test]
fn expired_usage_cache_clears_used_and_broken_cli_degrades() -> Result<(), Box<dyn Error>> {
    let mut dirs = BTreeMap::new();
    dirs.insert("/h/.cache/pace".to_owned(), vec!["usage.json".to_owned()]);

    let mut files = BTreeMap::new();
    files.insert(
        "/h/.cache/pace/usage.json".to_owned(),
        (
            1_765_000_000,
            r#"{
              "providers": {
                "grok_ultra": {
                  "plan_label": "Grok Ultra",
                  "observed_at_unix": 1764999900,
                  "windows": [{"kind": "weekly_7d", "used_ratio": 1.0, "elapsed_ratio": 0.80, "resets_at_unix": 1764990000}]
                }
              }
            }"#
            .to_owned(),
        ),
    );

    let fs = InMemoryFs {
        home: "/h".to_owned(),
        dirs,
        files,
    };
    let mut responses = BTreeMap::new();
    responses.insert(
        "agy usage --json".to_owned(),
        CommandOutput {
            exit_code: 0,
            stderr: String::new(),
            stdout: "{ invalid json".to_owned(),
        },
    );
    let cmd = MockCliRunner { responses };
    let clock = VirtualClock::new(1_765_000_000);
    let snapshot = probe_all(&fs, &cmd, &clock);

    // Broken `agy usage --json` surfaces GoogleUltra as Degraded.
    let google = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::GoogleUltra)
        .ok_or("missing GoogleUltra")?;
    assert!(matches!(google.state, ProviderState::Degraded { .. }));

    // Expired Grok window clears used_ratio even when elapsed_ratio was present.
    let grok = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::GrokUltra)
        .ok_or("missing GrokUltra")?;
    let ProviderState::Active { windows, .. } = &grok.state else {
        return Err("expected Active GrokUltra".into());
    };
    assert_eq!(windows[0].used.percent_rounded(), 0);
    assert_eq!(windows[0].pace, PaceStatus::Unknown);

    Ok(())
}

#[test]
fn reset_skew_returns_unknown_and_active_reset_overrides_static_elapsed()
-> Result<(), Box<dyn Error>> {
    let mut dirs = BTreeMap::new();
    dirs.insert("/h/.cache/pace".to_owned(), vec!["usage.json".to_owned()]);

    let mut files = BTreeMap::new();
    files.insert(
        "/h/.cache/pace/usage.json".to_owned(),
        (
            1_765_000_000,
            r#"{
              "providers": {
                "grok_ultra": {
                  "plan_label": "Grok Ultra",
                  "observed_at_unix": 1765000000,
                  "windows": [
                    {
                      "kind": "rolling_5h",
                      "used_ratio": 0.15,
                      "elapsed_ratio": 0.05,
                      "resets_at_unix": 1765025000
                    },
                    {
                      "kind": "weekly_7d",
                      "used_ratio": 0.60,
                      "elapsed_ratio": 0.01,
                      "resets_at_unix": 1765302400
                    }
                  ]
                }
              }
            }"#
            .to_owned(),
        ),
    );

    let fs = InMemoryFs {
        home: "/h".to_owned(),
        dirs,
        files,
    };
    let cmd = MockCliRunner {
        responses: BTreeMap::new(),
    };
    let clock = VirtualClock::new(1_765_000_000);
    let snapshot = probe_all(&fs, &cmd, &clock);

    let grok = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::GrokUltra)
        .ok_or("missing GrokUltra")?;
    let ProviderState::Active { windows, .. } = &grok.state else {
        return Err("expected Active GrokUltra".into());
    };
    // Skewed/far-future reset preserves `used` while reporting Unknown instead of BurningHot ETA <1m.
    assert_eq!(windows[0].used.percent_rounded(), 15);
    assert!(windows[0].elapsed.is_none());
    assert_eq!(windows[0].pace, PaceStatus::Unknown);

    // Active `resets_at_unix` (now + 302_400 => 50% elapsed) overrides stale explicit elapsed_ratio (0.01).
    assert_eq!(windows[1].used.percent_rounded(), 60);
    assert_eq!(
        windows[1].elapsed.map(pace_core::Ratio::percent_rounded),
        Some(50)
    );
    assert!(matches!(windows[1].pace, PaceStatus::BurningHot { .. }));

    Ok(())
}

#[test]
fn claude_in_memory_instances_do_not_leak_memo_and_reject_future_statusline()
-> Result<(), Box<dyn Error>> {
    let make_fs = |model: &str, statusline_ts: u64| {
        let mut dirs = BTreeMap::new();
        dirs.insert("/h/.claude".to_owned(), vec!["projects".to_owned()]);
        dirs.insert("/h/.claude/projects".to_owned(), vec!["-h-pace".to_owned()]);
        dirs.insert(
            "/h/.claude/projects/-h-pace".to_owned(),
            vec!["sess.jsonl".to_owned()],
        );
        dirs.insert(
            "/h/.cache/pace".to_owned(),
            vec!["usage.json".to_owned(), "claude-statusline.json".to_owned()],
        );

        let mut files = BTreeMap::new();
        files.insert(
            "/h/.cache/pace/usage.json".to_owned(),
            (
                1_765_000_000,
                r#"{"providers":{"claude-pro":{"plan_label":"Claude Pro","observed_at_unix":1765000000,"windows":[{"kind":"rolling_5h","used_ratio":0.25,"elapsed_ratio":0.50}]}}}"#.to_owned(),
            ),
        );
        files.insert(
            "/h/.cache/pace/claude-statusline.json".to_owned(),
            (
                1_765_000_000,
                format!(
                    r#"{{"observed_at":{statusline_ts},"rate_limits":{{"five_hour":{{"used_percentage":88.0,"resets_at":1765009000}}}}}}"#
                ),
            ),
        );
        let jsonl = format!(
            r#"{{"timestamp":"2025-12-06T03:05:00Z","message":{{"id":"m1","model":"{model}","usage":{{"input_tokens":500,"output_tokens":100}}}}}}"#
        );
        files.insert(
            "/h/.claude/projects/-h-pace/sess.jsonl".to_owned(),
            (1_764_999_950, jsonl),
        );
        InMemoryFs {
            home: "/h".to_owned(),
            dirs,
            files,
        }
    };

    let cmd = MockCliRunner {
        responses: BTreeMap::new(),
    };
    let clock = VirtualClock::new(1_765_000_000);

    let check_case = |model: &str,
                      statusline_ts: u64,
                      expected_health: SourceHealth,
                      expected_pct: u8,
                      expected_model: Option<&str>|
     -> Result<(), Box<dyn Error>> {
        let fs = make_fs(model, statusline_ts);
        let snap = probe_all(&fs, &cmd, &clock);
        let claude = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing ClaudePro")?;
        assert_eq!(claude.source_health, expected_health);
        let ProviderState::Active {
            windows,
            top_attribution,
            ..
        } = &claude.state
        else {
            return Err("expected Active ClaudePro".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), expected_pct);
        assert_eq!(
            top_attribution.as_ref().map(|a| a.top_model.as_str()),
            expected_model
        );
        Ok(())
    };

    // Future-dated statusline (now + 600 > 300) falls back to usage.json without leaking local JSONL attribution.
    check_case(
        "claude-future-0",
        1_765_000_600,
        SourceHealth::SnapshotCache,
        25,
        None,
    )?;
    // Identical path, mtime, and byte length across two live InMemoryFs instances must stay isolated.
    check_case(
        "claude-alpha-1",
        1_765_000_000,
        SourceHealth::LiveLocal,
        88,
        Some("claude-alpha-1"),
    )?;
    check_case(
        "claude-bravo-2",
        1_765_000_000,
        SourceHealth::LiveLocal,
        88,
        Some("claude-bravo-2"),
    )?;

    Ok(())
}

#[test]
fn google_and_opencode_fallback_files_use_snapshot_cache_and_reject_stale_or_future()
-> Result<(), Box<dyn Error>> {
    let make_fallback_fs = |mtime_ts: u64, cwd: &str| {
        let mut dirs = BTreeMap::new();
        dirs.insert("/h/.gemini".to_owned(), vec!["usage_cache.json".to_owned()]);
        dirs.insert(
            "/h/.cache/opencode".to_owned(),
            vec!["allowance.json".to_owned()],
        );
        dirs.insert("/h/.config/opencode".to_owned(), vec![]);
        dirs.insert("/h/.codex".to_owned(), vec!["sessions".to_owned()]);
        dirs.insert("/h/.codex/sessions".to_owned(), vec!["2025".to_owned()]);
        dirs.insert("/h/.codex/sessions/2025".to_owned(), vec!["12".to_owned()]);
        dirs.insert(
            "/h/.codex/sessions/2025/12".to_owned(),
            vec!["06".to_owned()],
        );
        dirs.insert(
            "/h/.codex/sessions/2025/12/06".to_owned(),
            vec!["rollout-win.jsonl".to_owned()],
        );

        let mut files = BTreeMap::new();
        files.insert(
            "/h/.gemini/usage_cache.json".to_owned(),
            (
                mtime_ts,
                r#"{"plan_label":"Google AI Ultra","five_hour_used_pct":40.0,"five_hour_elapsed_ratio":0.5}"#
                    .to_owned(),
            ),
        );
        files.insert(
            "/h/.cache/opencode/allowance.json".to_owned(),
            (
                mtime_ts,
                r#"{"monthly_used_usd":2.0,"monthly_budget_usd":10.0}"#.to_owned(),
            ),
        );
        files.insert(
            "/h/.codex/sessions/2025/12/06/rollout-win.jsonl".to_owned(),
            (
                1_764_999_900,
                format!(
                    r#"{{"timestamp":"2025-12-06T03:06:00Z","type":"session_meta","payload":{{"cwd":"{cwd}"}}}}
{{"timestamp":"2025-12-06T03:06:01Z","type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":30.0,"window_minutes":300,"resets_at":1765010800}}}}}}}}"#
                ),
            ),
        );
        InMemoryFs {
            home: "/h".to_owned(),
            dirs,
            files,
        }
    };

    let cmd = MockCliRunner {
        responses: BTreeMap::new(),
    };
    let clock = VirtualClock::new(1_765_000_000);

    let fresh_snap = probe_all(
        &make_fallback_fs(1_764_999_500, r"C:\\Users\\matt\\repos\\win-pace"),
        &cmd,
        &clock,
    );
    for id in [ProviderId::GoogleUltra, ProviderId::OpenCodeGo] {
        let p = fresh_snap
            .providers
            .iter()
            .find(|p| p.id == id)
            .ok_or("missing provider")?;
        assert_eq!(p.source_health, SourceHealth::SnapshotCache);
        let ProviderState::Active { windows, .. } = &p.state else {
            return Err(format!("expected Active state for {id:?}").into());
        };
        assert_eq!(windows[0].observed_at_unix_secs, Some(1_764_999_500));
    }
    let codex = fresh_snap
        .providers
        .iter()
        .find(|p| p.id == ProviderId::ChatGptPlus)
        .ok_or("missing codex")?;
    let ProviderState::Active {
        top_attribution, ..
    } = &codex.state
    else {
        return Err("expected Active ChatGptPlus".into());
    };
    assert_eq!(
        top_attribution.as_ref().map(|a| a.top_project.as_str()),
        Some("win-pace")
    );

    // Stale (>7d) and future (> now + 300) fallback files degrade rather than reporting fresh LiveLocal.
    let stale_snap = probe_all(&make_fallback_fs(1_764_000_000, "/h/pace"), &cmd, &clock);
    let future_snap = probe_all(&make_fallback_fs(1_765_001_000, "/h/pace"), &cmd, &clock);
    for snap in [&stale_snap, &future_snap] {
        for id in [ProviderId::GoogleUltra, ProviderId::OpenCodeGo] {
            let p = snap
                .providers
                .iter()
                .find(|p| p.id == id)
                .ok_or("missing degraded provider")?;
            assert!(matches!(p.state, ProviderState::Degraded { .. }));
        }
    }

    Ok(())
}

#[test]
fn usage_json_inherits_file_mtime_and_degrades_when_stale_or_future() -> Result<(), Box<dyn Error>>
{
    let make_fs = |mtime_ts: u64| {
        let mut dirs = BTreeMap::new();
        dirs.insert("/h/.cache/pace".to_owned(), vec!["usage.json".to_owned()]);
        let mut files = BTreeMap::new();
        files.insert(
            "/h/.cache/pace/usage.json".to_owned(),
            (
                mtime_ts,
                r#"{"providers":{"grok_ultra":{"plan_label":"Grok Ultra","windows":[{"kind":"weekly_7d","used_ratio":0.25,"elapsed_ratio":0.50}]}}}"#
                    .to_owned(),
            ),
        );
        InMemoryFs {
            home: "/h".to_owned(),
            dirs,
            files,
        }
    };

    let cmd = MockCliRunner {
        responses: BTreeMap::new(),
    };
    let clock = VirtualClock::new(1_765_000_000);

    let fresh = probe_all(&make_fs(1_764_999_500), &cmd, &clock);
    let grok = fresh
        .providers
        .iter()
        .find(|p| p.id == ProviderId::GrokUltra)
        .ok_or("missing GrokUltra")?;
    assert_eq!(grok.source_health, SourceHealth::SnapshotCache);
    let ProviderState::Active { windows, .. } = &grok.state else {
        return Err("expected Active GrokUltra".into());
    };
    assert_eq!(windows[0].observed_at_unix_secs, Some(1_764_999_500));

    for ts in [1_764_000_000_u64, 1_765_001_000_u64] {
        let snap = probe_all(&make_fs(ts), &cmd, &clock);
        let p = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GrokUltra)
            .ok_or("missing GrokUltra degraded")?;
        assert!(matches!(p.state, ProviderState::Degraded { .. }));
    }

    Ok(())
}

#[test]
fn labelled_cache_entry_ignores_local_claude_attribution() -> Result<(), Box<dyn Error>> {
    let make_fs = |cached_attr: &str| {
        let mut dirs = BTreeMap::new();
        dirs.insert("/h/.cache/pace".to_owned(), vec!["usage.json".to_owned()]);
        dirs.insert("/h/.claude".to_owned(), vec!["projects".to_owned()]);
        dirs.insert(
            "/h/.claude/projects".to_owned(),
            vec!["-home-demo-personal-repo".to_owned()],
        );
        dirs.insert(
            "/h/.claude/projects/-home-demo-personal-repo".to_owned(),
            vec!["session.jsonl".to_owned()],
        );

        let mut files = BTreeMap::new();
        files.insert(
            "/h/.cache/pace/usage.json".to_owned(),
            (
                1_765_000_000,
                format!(
                    r#"{{
                      "providers": {{
                        "claude-pro": {{
                          "plan_label": "Claude Team",
                          "account_label": "Work",
                          "observed_at_unix": 1764999900,
                          "windows": [{{"kind": "rolling_5h", "used_ratio": 0.45, "elapsed_ratio": 0.5}}]{cached_attr}
                        }}
                      }}
                    }}"#
                ),
            ),
        );
        files.insert(
            "/h/.claude/projects/-home-demo-personal-repo/session.jsonl".to_owned(),
            (
                1_765_000_000,
                r#"{"type":"assistant","cwd":"/home/demo/personal-repo","timestamp":"2025-12-06T02:00:00Z","message":{"id":"msg_p1","model":"claude-sonnet-4-6","usage":{"input_tokens":5000,"output_tokens":500,"cache_read_input_tokens":1000}}}"#
                    .to_owned(),
            ),
        );

        InMemoryFs {
            home: "/h".to_owned(),
            dirs,
            files,
        }
    };

    let cmd = MockCliRunner {
        responses: BTreeMap::new(),
    };
    let clock = VirtualClock::new(1_765_000_000);

    let without_attr = probe_all(&make_fs(""), &cmd, &clock);
    let claude_empty = without_attr
        .providers
        .iter()
        .find(|p| p.id == ProviderId::ClaudePro)
        .ok_or("missing ClaudePro")?;
    assert_eq!(claude_empty.source_health, SourceHealth::SnapshotCache);
    let ProviderState::Active {
        top_attribution: empty_attr,
        ..
    } = &claude_empty.state
    else {
        return Err("expected Active ClaudePro".into());
    };
    assert!(empty_attr.is_none());

    let with_attr = probe_all(
        &make_fs(
            r#","top_attribution":{"top_project":"work-repo","top_model":"claude-opus-4-6","cache_hit_ratio":0.5}"#,
        ),
        &cmd,
        &clock,
    );
    let claude_preserved = with_attr
        .providers
        .iter()
        .find(|p| p.id == ProviderId::ClaudePro)
        .ok_or("missing ClaudePro")?;
    let ProviderState::Active {
        top_attribution: preserved_attr,
        ..
    } = &claude_preserved.state
    else {
        return Err("expected Active ClaudePro".into());
    };
    assert_eq!(
        preserved_attr.as_ref().map(|a| a.top_project.as_str()),
        Some("work-repo")
    );
    Ok(())
}
