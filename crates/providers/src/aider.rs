use crate::cache::{CacheLoad, detect_first_home_entry, probe_local_only_with_cache};
use crate::spend::{
    CachedSpendEvent, CandidateFile, DateMapper, ParsedCachedFile, collect_single_file_roots,
    optional_cost_fields, parse_json_timestamp_unix, parse_nonneg_cost_raw, replay_extra_events,
};
use pace_core::{
    Clock, CommandRunner, ExactMicroDecimal, FileSystem, FsError, ProviderId, ProviderSnapshot,
    TokenCounts,
};
use serde::Deserialize;
use serde_json::value::RawValue;

const AIDER_DIR_SPECS: [&[&str]; 1] = [&[".aider"]];
// Canonical precedence: `~/.aider/analytics.jsonl` wins over `~/.config/aider/analytics.jsonl`.
const AIDER_FILE_SPECS: [(&[&str], &str); 2] = [
    (&[".aider"], "analytics.jsonl"),
    (&[".config", "aider"], "analytics.jsonl"),
];
const AIDER_HINT: &str = "Aider detected; enable `--analytics-log ~/.aider/analytics.jsonl` and run `pace budget set aider <usd>/month` to track local spend.";

#[derive(Debug, Deserialize)]
struct AiderLine {
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    time: Option<serde_json::Value>,
    #[serde(default)]
    properties: Option<AiderProperties>,
}

#[derive(Debug, Default, Deserialize)]
struct AiderProperties {
    #[serde(default)]
    main_model: Option<String>,
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    cost: Option<Box<RawValue>>,
}

/// Returns the first detected real local Aider directory or `analytics.jsonl` without reading secrets.
#[must_use]
pub(crate) fn detect_local_aider_path(fs: &dyn FileSystem) -> Option<String> {
    detect_first_home_entry(fs, &AIDER_DIR_SPECS, &AIDER_FILE_SPECS)
}

/// Probes local Aider presence and optional `usage.json` cache fallback.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    _cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    probe_local_only_with_cache(
        ProviderId::Aider,
        detect_local_aider_path(fs),
        AIDER_HINT,
        clock,
        cache,
    )
}

/// Collects non-secret `analytics.jsonl` files under `~/.aider` and `~/.config/aider`.
#[must_use]
pub(crate) fn collect_aider_roots(
    fs: &dyn FileSystem,
    home: &str,
    cutoff_secs: u64,
    partial: &mut bool,
) -> Vec<(String, Vec<CandidateFile>)> {
    collect_single_file_roots(fs, home, &AIDER_FILE_SPECS, cutoff_secs, partial)
}

/// Parses one Aider `analytics.jsonl` file using symlink-safe regular file reads.
pub(crate) fn parse_aider_file(
    fs: &dyn FileSystem,
    file_path: &str,
    dates: &DateMapper,
) -> Result<ParsedCachedFile, FsError> {
    let fallback_ts = fs.mtime_unix_secs(file_path).unwrap_or(0);
    let mut extra_events: Vec<CachedSpendEvent> = Vec::new();

    fs.visit_lines_matching(file_path, &["\"message_send\""], &mut |raw| {
        let Ok(line) = serde_json::from_str::<AiderLine>(raw) else {
            return;
        };
        if line.event.as_deref() != Some("message_send") {
            return;
        }
        let Some(props) = line.properties else {
            return;
        };
        let tokens = TokenCounts {
            input: props.prompt_tokens,
            output: props.completion_tokens,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
        };
        let cost = props
            .cost
            .as_deref()
            .and_then(|raw_cost| parse_nonneg_cost_raw(raw_cost.get()));
        if tokens.is_empty() && cost.as_ref().is_none_or(ExactMicroDecimal::is_zero) {
            return;
        }
        let parsed_ts = line.time.as_ref().and_then(parse_json_timestamp_unix);
        let model = props
            .main_model
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        let (reported_cost_microusd, reported_cost_exact) = optional_cost_fields(cost);
        extra_events.push(CachedSpendEvent {
            ts_unix_secs: parsed_ts.unwrap_or(fallback_ts),
            ts_inferred: parsed_ts.is_none(),
            provider: ProviderId::Aider,
            model,
            project: "aider".to_owned(),
            tokens,
            session_id: None,
            message_id: None,
            reported_cost_microusd,
            reported_cost_exact,
        });
    })?;

    let entries = replay_extra_events(dates, &extra_events);
    Ok(ParsedCachedFile::from_extra_events(
        entries,
        extra_events,
        true,
        false,
    ))
}

#[cfg(test)]
mod tests {
    use super::{detect_local_aider_path, probe_with_cache};
    use crate::cache::CacheLoad;
    use crate::fs_adapter::{NullCommandRunner, RealFileSystem};
    use crate::spend::probe_spend;
    use pace_core::{ProviderId, ProviderState, QuotaModel, SourceHealth, VirtualClock};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn aider_analytics_handles_reported_priced_unpriced_and_canonical_precedence()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let cfg_aider = home.join(".config/aider");
        fs::create_dir_all(&cfg_aider)?;
        fs::write(
            cfg_aider.join("analytics.jsonl"),
            concat!(
                "corrupt json\n",
                r#"{"event":"other","time":1765000000,"properties":{"prompt_tokens":999,"completion_tokens":999,"cost":9.0}}"#,
                "\n",
                r#"{"event":"message_send","time":1765000000,"properties":{"main_model":"claude-sonnet-4","prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500,"cost":0.25}}"#,
                "\n",
                r#"{"event":"message_send","time":1765000005,"properties":{"main_model":"deepseek-v3","prompt_tokens":1000000,"completion_tokens":1000000,"total_tokens":2000000}}"#,
                "\n",
                r#"{"event":"message_send","time":1765000010,"properties":{"main_model":"local-mystery-model","prompt_tokens":500,"completion_tokens":100,"cost":-5.0}}"#,
                "\n",
                r#"{"event":"message_send","time":1765000015,"properties":{"main_model":"free-model","prompt_tokens":200,"completion_tokens":50,"cost":-0.0}}"#,
                "\n",
            ),
        )?;

        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        assert!(detect_local_aider_path(&fs_handle).is_some());

        let clock = VirtualClock::new(1_765_000_100);
        let snap = probe_with_cache(&fs_handle, &NullCommandRunner, &clock, &CacheLoad::Missing);
        assert_eq!(snap.source_health, SourceHealth::DetectedNoApi);
        assert_eq!(snap.quota_model, Some(QuotaModel::LocalSessionOnly));
        assert!(matches!(
            snap.state,
            ProviderState::Unconfigured { ref hint }
                if hint.as_str().contains("--analytics-log")
                    && hint.as_str().contains("pace budget set aider")
        ));

        let spend = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        let aider = spend
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::Aider)
            .ok_or("missing aider spend")?;
        // 1500 + 2_000_000 + 600 + 250 = 2_002_350
        assert_eq!(aider.today_tokens, 2_002_350);
        // reported 0.25 + deepseek-v3 (0.27 + 1.10 = 1.37) + unpriced 0 + `-0.0` free 0 = 1.62
        assert!((aider.today_cost_usd - 1.62).abs() < 1e-6);
        assert!(aider.has_unpriced);

        // When canonical `~/.aider/analytics.jsonl` also exists, secondary log is NOT summed.
        fs::create_dir_all(home.join(".aider"))?;
        fs::write(
            home.join(".aider/analytics.jsonl"),
            r#"{"event":"message_send","time":1765000020,"properties":{"main_model":"gpt-4o","prompt_tokens":100,"completion_tokens":50,"cost":0.10}}"#,
        )?;
        let deduped = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        let aider_only = deduped
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::Aider)
            .ok_or("missing canonical aider spend")?;
        assert_eq!(aider_only.today_tokens, 150);
        assert!((aider_only.today_cost_usd - 0.10).abs() < 1e-6);
        Ok(())
    }
}
