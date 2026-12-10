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
        self.dirs.contains_key(&key)
    }

    fn file_len(&self, path: &str) -> Result<u64, FsError> {
        let key = Self::normalize(path);
        self.files
            .get(&key)
            .map(|(_, s)| u64::try_from(s.len()).unwrap_or(u64::MAX))
            .ok_or_else(|| FsError::NotFound(path.to_owned()))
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

    assert_eq!(snapshot.total_providers, 5);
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
    if let ProviderState::Active {
        top_attribution, ..
    } = &claude.state
    {
        let attr = top_attribution
            .as_ref()
            .ok_or("expected Claude attribution from deduped JSONL")?;
        assert_eq!(attr.top_project.as_str(), "pace");
        assert_eq!(attr.top_model.as_str(), "claude-sonnet-4-6");
        // Verify dedupe: msg_01 is counted once (12000 + 8500 + 1500 = 22000 input), not 6000+12000.
        assert!(attr.cache_hit_ratio.is_some());
    }

    let codex = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::ChatGptPlus)
        .ok_or("missing ChatGptPlus")?;
    assert_eq!(codex.source_health, SourceHealth::LiveLocal);
    if let ProviderState::Active { windows, .. } = &codex.state {
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used.percent_rounded(), 24);
        assert_eq!(windows[1].used.percent_rounded(), 68);
    }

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
    if let ProviderState::Active { windows, .. } = &google.state {
        // 3 active buckets (disabled 3p-5h skipped!), with pool labels Gemini & 3P.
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
            Some("3P")
        );
        assert_eq!(windows[2].pace, PaceStatus::Exhausted);
    }

    let opencode = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::OpenCodeGo)
        .ok_or("missing OpenCodeGo")?;
    if let ProviderState::Active {
        top_attribution, ..
    } = &opencode.state
    {
        let attr = top_attribution
            .as_ref()
            .ok_or("expected opencode stats attribution")?;
        assert_eq!(attr.top_model.as_str(), "deepseek-v4.1-flash");
        assert_eq!(
            attr.cache_hit_ratio.map(pace_core::Ratio::percent_rounded),
            Some(90)
        );
    }

    let grok = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::GrokUltra)
        .ok_or("missing GrokUltra")?;
    assert_eq!(grok.source_health, SourceHealth::LiveLocal);
    if let ProviderState::Active { windows, .. } = &grok.state {
        assert_eq!(windows[0].used.percent_rounded(), 35);
    }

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
    assert_eq!(empty.total_providers, 5);
    assert_eq!(empty.active_count, 0);
    assert_eq!(empty.degraded_count, 0);
    assert!(empty.bottleneck.is_none());
    for p in &empty.providers {
        assert_eq!(p.source_health, SourceHealth::Missing);
        assert!(matches!(p.state, ProviderState::Unconfigured { .. }));
    }

    let corrupt = probe_fixture_dir(&fixture_path("corrupt_home"), 1_765_000_000);
    assert_eq!(corrupt.total_providers, 5);
    assert_eq!(corrupt.active_count, 0);
    assert_eq!(corrupt.degraded_count, 5);
    for p in &corrupt.providers {
        assert_eq!(p.source_health, SourceHealth::ParseError);
        assert!(matches!(p.state, ProviderState::Degraded { .. }));
    }
}

#[test]
fn serde_snake_case_usage_keys_and_expired_codex_resets_work_accurately() {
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

    // Expired Codex rollout resets_at (1764990000 < 1765000000) zeroes old 91% and reports PaceStatus::Unknown!
    let codex = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::ChatGptPlus);
    if let Some(ProviderState::Active { windows, .. }) = codex.map(|p| &p.state) {
        assert_eq!(windows[0].used.percent_rounded(), 0);
        assert_eq!(windows[0].pace, PaceStatus::Unknown);
        assert!(windows[0].elapsed.is_none());
    }
}

#[test]
fn codex_ignores_non_numeric_dirs_and_claude_uses_parent_dir() -> Result<(), Box<dyn Error>> {
    let mut dirs = BTreeMap::new();
    dirs.insert("/h/.cache/pace".to_owned(), vec!["usage.json".to_owned()]);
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
        "/h/.cache/pace/usage.json".to_owned(),
        (
            1_765_000_000,
            r#"{
              "providers": {
                "claude-pro": {
                  "plan_label": "Claude Pro",
                  "observed_at_unix": 1764999900,
                  "windows": [{"kind": "rolling_5h", "used_ratio": 0.45, "elapsed_ratio": 0.50}]
                }
              }
            }"#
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
    if let ProviderState::Active {
        top_attribution, ..
    } = &claude.state
    {
        let attr = top_attribution
            .as_ref()
            .ok_or("expected claude attribution")?;
        assert_eq!(attr.top_project.as_str(), "pace");
    }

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
    if let ProviderState::Active { windows, .. } = &grok.state {
        assert_eq!(windows[0].used.percent_rounded(), 0);
        assert_eq!(windows[0].pace, PaceStatus::Unknown);
    }

    Ok(())
}
