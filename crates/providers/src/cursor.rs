use crate::cache::{CacheLoad, detect_first_home_entry, probe_local_only_with_cache};
use crate::spend::{
    CachedSpendEvent, DateMapper, ParsedCachedFile, optional_cost_fields,
    parse_json_timestamp_unix, parse_nonneg_cost_raw, replay_extra_events,
};
use pace_core::{
    Clock, CommandRunner, ExactMicroDecimal, FileSystem, FsError, ProviderId, ProviderSnapshot,
    TokenCounts,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::HashMap;

const CURSOR_DIR_SPECS: [&[&str]; 3] = [
    &[".cursor"],
    &[".config", "Cursor"],
    &["Library", "Application Support", "Cursor"],
];
// Canonical precedence: explicit Pace export wins over third-party tracker log.
pub(crate) const CURSOR_FILE_SPECS: [(&[&str], &str); 2] = [
    (&[".cache", "pace"], "cursor-usage.jsonl"),
    (&[".cursor-usage-tracker", "logs"], "usage-tokens.jsonl"),
];
const CURSOR_HINT: &str = "Cursor detected; Pace intentionally does not read Cursor's credential-bearing database. Run `pace budget set cursor <usd>/month` with a non-secret usage export (~/.cache/pace/cursor-usage.jsonl) or usage.json.";

#[derive(Debug, Default, Deserialize)]
struct CursorExportLine {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    request_id: Option<serde_json::Value>,
    #[serde(default, rename = "requestId")]
    request_id_camel: Option<serde_json::Value>,
    #[serde(default)]
    event_id: Option<serde_json::Value>,
    #[serde(default, rename = "eventId")]
    event_id_camel: Option<serde_json::Value>,
    #[serde(default)]
    timestamp: Option<serde_json::Value>,
    #[serde(default)]
    model: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
    input_tokens: u64,
    #[serde(
        default,
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
    output_tokens: u64,
    #[serde(
        default,
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
    cache_read_tokens: u64,
    #[serde(
        default,
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
    cache_creation_tokens: u64,
    #[serde(default)]
    cost_usd: Option<Box<RawValue>>,
}

fn extract_cursor_line_id(line: &CursorExportLine) -> Option<String> {
    let candidates = [
        &line.id,
        &line.request_id,
        &line.request_id_camel,
        &line.event_id,
        &line.event_id_camel,
    ];
    for val in candidates.into_iter().flatten() {
        match val {
            serde_json::Value::String(s) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
            serde_json::Value::Number(n) => return Some(n.to_string()),
            _ => {}
        }
    }
    None
}

/// Returns the first detected real Cursor directory or non-secret usage export path.
/// Never reads Cursor's credential-bearing local database or `storage.json`.
#[must_use]
pub(crate) fn detect_local_cursor_path(fs: &dyn FileSystem) -> Option<String> {
    detect_first_home_entry(fs, &CURSOR_DIR_SPECS, &CURSOR_FILE_SPECS)
}

/// Probes local Cursor presence and optional `usage.json` cache fallback.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    _cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    probe_local_only_with_cache(
        ProviderId::Cursor,
        detect_local_cursor_path(fs),
        CURSOR_HINT,
        clock,
        cache,
    )
}

/// Parses one non-secret Cursor usage export JSONL file using symlink-safe reads.
pub(crate) fn parse_cursor_file(
    fs: &dyn FileSystem,
    file_path: &str,
    dates: &DateMapper,
) -> Result<ParsedCachedFile, FsError> {
    let fallback_ts = fs.mtime_unix_secs(file_path).unwrap_or(0);
    let mut extra_events: Vec<CachedSpendEvent> = Vec::new();
    let mut seen_by_id: HashMap<String, usize> = HashMap::new();

    fs.visit_lines_matching(
        file_path,
        &[
            "\"input_tokens\"",
            "\"output_tokens\"",
            "\"cache_read_tokens\"",
            "\"cache_creation_tokens\"",
            "\"cost_usd\"",
        ],
        &mut |raw| {
            let Ok(line) = serde_json::from_str::<CursorExportLine>(raw) else {
                return;
            };
            let tokens = TokenCounts {
                input: line.input_tokens,
                output: line.output_tokens,
                cache_read: line.cache_read_tokens,
                cache_write: line.cache_creation_tokens,
                reasoning: 0,
            };
            let cost = line
                .cost_usd
                .as_deref()
                .and_then(|raw_cost| parse_nonneg_cost_raw(raw_cost.get()));
            if tokens.is_empty() && cost.as_ref().is_none_or(ExactMicroDecimal::is_zero) {
                return;
            }
            let clean_id = extract_cursor_line_id(&line);
            let parsed_ts = line.timestamp.as_ref().and_then(parse_json_timestamp_unix);
            let model = line
                .model
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "unknown".to_owned());
            let (reported_cost_microusd, reported_cost_exact) = optional_cost_fields(cost);
            let event = CachedSpendEvent {
                ts_unix_secs: parsed_ts.unwrap_or(fallback_ts),
                ts_inferred: parsed_ts.is_none(),
                provider: ProviderId::Cursor,
                model,
                model_is_explicit: true,
                model_ts_unix_secs: parsed_ts,
                project: "cursor".to_owned(),
                tokens,
                session_id: None,
                message_id: clean_id.clone(),
                reported_cost_microusd,
                reported_cost_exact,
            };
            if let Some(id) = clean_id {
                if let Some(&idx) = seen_by_id.get(&id) {
                    let prev = &extra_events[idx];
                    if (
                        event.tokens.total(),
                        event.reported_cost_microusd.unwrap_or(0),
                        !event.ts_inferred,
                    ) > (
                        prev.tokens.total(),
                        prev.reported_cost_microusd.unwrap_or(0),
                        !prev.ts_inferred,
                    ) {
                        extra_events[idx] = event;
                    }
                    return;
                }
                seen_by_id.insert(id, extra_events.len());
            }
            extra_events.push(event);
        },
    )?;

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
    use super::{detect_local_cursor_path, probe_with_cache};
    use crate::cache::CacheLoad;
    use crate::fs_adapter::{NullCommandRunner, RealFileSystem};
    use crate::spend::probe_spend;
    use pace_core::{
        FileSystem, FsError, ProviderId, ProviderState, QuotaModel, SourceHealth, VirtualClock,
    };
    use std::fs;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    struct RecordingFs {
        inner: RealFileSystem,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl RecordingFs {
        fn record(&self, path: &str) {
            if let Ok(mut guard) = self.seen.lock() {
                guard.push(path.to_owned());
            }
        }
    }

    impl FileSystem for RecordingFs {
        fn home_dir(&self) -> Option<&str> {
            self.inner.home_dir()
        }
        fn cache_dir(&self) -> Option<String> {
            self.inner.cache_dir()
        }
        fn config_dir(&self) -> Option<String> {
            self.inner.config_dir()
        }
        fn data_dir(&self) -> Option<String> {
            self.inner.data_dir()
        }
        fn is_dir(&self, path: &str) -> bool {
            self.record(path);
            self.inner.is_dir(path)
        }
        fn is_real_dir(&self, path: &str) -> bool {
            self.record(path);
            self.inner.is_real_dir(path)
        }
        fn check_real_dir(&self, path: &str) -> Result<bool, FsError> {
            self.record(path);
            self.inner.check_real_dir(path)
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError> {
            self.record(path);
            self.inner.mtime_unix_secs(path)
        }
        fn file_mtime_nanos(&self, path: &str) -> Result<u128, FsError> {
            self.record(path);
            self.inner.file_mtime_nanos(path)
        }
        fn file_size_bytes(&self, path: &str) -> Result<u64, FsError> {
            self.record(path);
            self.inner.file_size_bytes(path)
        }
        fn read_to_string(&self, path: &str) -> Result<String, FsError> {
            self.record(path);
            self.inner.read_to_string(path)
        }
        fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            self.record(path);
            self.inner.read_head(path, max_bytes)
        }
        fn read_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), FsError> {
            self.record(path);
            self.inner.read_bytes_bounded(path, max_bytes)
        }
        fn read_regular_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), FsError> {
            self.record(path);
            self.inner.read_regular_bytes_bounded(path, max_bytes)
        }
        fn read_tail(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            self.record(path);
            self.inner.read_tail(path, max_bytes)
        }
        fn read_tail_filtered(
            &self,
            path: &str,
            max_scan_bytes: usize,
            needle: &str,
            max_out_bytes: usize,
        ) -> Result<Vec<String>, FsError> {
            self.record(path);
            self.inner
                .read_tail_filtered(path, max_scan_bytes, needle, max_out_bytes)
        }
        fn visit_lines_matching(
            &self,
            path: &str,
            needles: &[&str],
            visit: &mut dyn FnMut(&str),
        ) -> Result<(), FsError> {
            self.record(path);
            self.inner.visit_lines_matching(path, needles, visit)
        }
        fn list_dir(&self, path: &str) -> Result<Vec<String>, FsError> {
            self.record(path);
            self.inner.list_dir(path)
        }
    }

    #[test]
    fn cursor_allowlist_cache_only_tokens_and_precedence_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        fs::create_dir_all(home.join(".config/Cursor/User/globalStorage"))?;
        fs::write(
            home.join(".config/Cursor/User/globalStorage/storage.json"),
            r#"{"secret":"never-touch"}"#,
        )?;
        let export_dir = home.join(".cache/pace");
        fs::create_dir_all(&export_dir)?;
        // Includes cache-only lines (no input_tokens / output_tokens / cost_usd keys).
        fs::write(
            export_dir.join("cursor-usage.jsonl"),
            concat!(
                "invalid json\n",
                r#"{"timestamp":"2025-12-06T12:00:00Z","model":"gpt-4o","input_tokens":1000000,"output_tokens":0}"#,
                "\n",
                r#"{"timestamp":1765022400,"model":"claude-sonnet-4","cache_read_tokens":1000000}"#,
                "\n",
                r#"{"timestamp":1765022460,"model":"claude-sonnet-4","cache_creation_tokens":1000000}"#,
                "\n",
            ),
        )?;
        // Secondary tracker export must NOT be summed when canonical export exists.
        let secondary_dir = home.join(".cursor-usage-tracker/logs");
        fs::create_dir_all(&secondary_dir)?;
        fs::write(
            secondary_dir.join("usage-tokens.jsonl"),
            r#"{"timestamp":1765022400,"model":"gpt-4o","input_tokens":555555,"cost_usd":9.99}"#,
        )?;

        let seen = Arc::new(Mutex::new(Vec::new()));
        let fs_handle = RecordingFs {
            inner: RealFileSystem::with_home(home.to_string_lossy().into_owned()),
            seen: Arc::clone(&seen),
        };
        assert!(detect_local_cursor_path(&fs_handle).is_some());

        let clock = VirtualClock::new(1_765_022_500);
        let snap = probe_with_cache(&fs_handle, &NullCommandRunner, &clock, &CacheLoad::Missing);
        assert_eq!(snap.source_health, SourceHealth::DetectedNoApi);
        assert_eq!(snap.quota_model, Some(QuotaModel::LocalSessionOnly));
        assert!(matches!(
            snap.state,
            ProviderState::Unconfigured { ref hint }
                if hint.as_str().contains("pace budget set cursor")
                    && hint.as_str().contains("credential-bearing database")
        ));

        let spend = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        let cursor = spend
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::Cursor)
            .ok_or("missing cursor spend")?;
        assert_eq!(cursor.today_tokens, 3_000_000);
        // gpt-4o 1M in ($2.50) + sonnet-4 1M cache read ($0.30) + sonnet-4 1M cache write ($3.75) = $6.55.
        assert!((cursor.today_cost_usd - 6.55).abs() < 1e-6);
        assert_eq!(spend.recent_tokens_per_min, Some(600_000));

        // Strict allowlist: only expected root/config/export paths may be inspected.
        let allowed_suffixes = [
            "",
            "/.cursor",
            "/.config",
            "/.config/Cursor",
            "/.cache",
            "/.cache/pace",
            "/.cache/pace/cursor-usage.jsonl",
            "/.cursor-usage-tracker",
            "/.cursor-usage-tracker/logs",
            "/.cursor-usage-tracker/logs/usage-tokens.jsonl",
            "/.claude",
            "/.codex",
            "/.gemini",
            "/.grok",
            "/.copilot",
            "/.kimi",
            "/.kimi-code",
            "/.aider",
            "/.config/aider",
        ];
        let home_norm = home.to_string_lossy().replace('\\', "/");
        let paths = seen.lock().map_err(|_| "mutex poisoned")?.clone();
        for p in &paths {
            let p_norm = p.replace('\\', "/");
            let rel = p_norm.strip_prefix(&home_norm).unwrap_or(p_norm.as_str());
            assert!(
                allowed_suffixes.contains(&rel),
                "unexpected path accessed outside allowlist: {rel}"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cursor_rejects_symlinked_export_parent_and_file() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let outside = TempDir::new()?;
        let home = tmp.path();
        fs::write(
            outside.path().join("cursor-usage.jsonl"),
            r#"{"timestamp":1765022400,"model":"gpt-4o","input_tokens":100000}"#,
        )?;
        fs::create_dir_all(home.join(".cache"))?;
        std::os::unix::fs::symlink(outside.path(), home.join(".cache/pace"))?;

        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        assert_eq!(detect_local_cursor_path(&fs_handle), None);
        let clock = VirtualClock::new(1_765_022_500);
        let spend = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        assert_eq!(spend.today.total_tokens, 0);

        // Also test a symlinked export file directly inside a real `~/.cache/pace` directory.
        fs::remove_file(home.join(".cache/pace"))?;
        fs::create_dir_all(home.join(".cache/pace"))?;
        std::os::unix::fs::symlink(
            outside.path().join("cursor-usage.jsonl"),
            home.join(".cache/pace/cursor-usage.jsonl"),
        )?;
        assert_eq!(detect_local_cursor_path(&fs_handle), None);
        let spend_file_sym = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        assert_eq!(spend_file_sym.today.total_tokens, 0);
        Ok(())
    }

    #[test]
    fn cursor_deduplicates_optional_ids_and_preserves_idless_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let export_dir = tmp.path().join(".cache/pace");
        fs::create_dir_all(&export_dir)?;
        fs::write(
            export_dir.join("cursor-usage.jsonl"),
            concat!(
                r#"{"id":"evt-1","timestamp":1765022400,"model":"gpt-4o","input_tokens":100,"output_tokens":20}"#,
                "\n",
                r#"{"id":"evt-1","timestamp":1765022400,"model":"gpt-4o","input_tokens":100,"output_tokens":20}"#,
                "\n",
                r#"{"request_id":"req-2","timestamp":1765022410,"model":"gpt-4o","input_tokens":200,"output_tokens":10}"#,
                "\n",
                r#"{"requestId":"req-2","timestamp":1765022410,"model":"gpt-4o","input_tokens":250,"output_tokens":50}"#,
                "\n",
                r#"{"timestamp":1765022420,"model":"gpt-4o","input_tokens":40,"output_tokens":10}"#,
                "\n",
                r#"{"timestamp":1765022420,"model":"gpt-4o","input_tokens":40,"output_tokens":10}"#,
                "\n",
            ),
        )?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let clock = VirtualClock::new(1_765_022_500);
        let spend = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        let cursor = spend
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::Cursor)
            .ok_or("missing cursor spend")?;
        // evt-1: 120, req-2 (richer): 300, two idless rows: 50 + 50 = 100 => total 520.
        assert_eq!(cursor.today_tokens, 520);
        Ok(())
    }

    #[test]
    fn cursor_handles_multiple_id_keys_and_non_string_ids_losslessly()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let export_dir = tmp.path().join(".cache/pace");
        fs::create_dir_all(&export_dir)?;
        let log_path = export_dir.join("cursor-usage.jsonl");
        fs::write(
            &log_path,
            concat!(
                r#"{"id":"evt-1","request_id":"req-9","timestamp":1765022400,"model":"gpt-4o","input_tokens":100,"output_tokens":0}"#,
                "\n",
                r#"{"id":"evt-1","timestamp":1765022400,"model":"gpt-4o","input_tokens":100,"output_tokens":0}"#,
                "\n",
                r#"{"request_id":"r-2","requestId":"r-2","timestamp":1765022400,"model":"gpt-4o","input_tokens":70,"output_tokens":0}"#,
                "\n",
                r#"{"id":12345,"timestamp":1765022400,"model":"gpt-4o","input_tokens":50,"output_tokens":0}"#,
                "\n",
                r#"{"id":12345,"timestamp":1765022400,"model":"gpt-4o","input_tokens":50,"output_tokens":0}"#,
                "\n",
                r#"{"id":{"nested":1},"timestamp":1765022400,"model":"gpt-4o","input_tokens":30,"output_tokens":0}"#,
                "\n",
                r#"{"id":"tie-ts","model":"gpt-4o","input_tokens":40,"output_tokens":0}"#,
                "\n",
                r#"{"id":"tie-ts","timestamp":1765022400,"model":"gpt-4o","input_tokens":40,"output_tokens":0}"#,
                "\n",
            ),
        )?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let clock = VirtualClock::new(1_765_022_500);
        let spend = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        let cursor = spend
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::Cursor)
            .ok_or("missing cursor spend")?;
        // evt-1: 100, r-2: 70, 12345: 50, nested obj (idless): 30, tie-ts: 40 => 290.
        assert_eq!(cursor.today_tokens, 290);
        // tie-ts explicit timestamp must beat the earlier inferred-mtime duplicate.
        assert!(!spend.has_estimated_daily);
        Ok(())
    }
}
