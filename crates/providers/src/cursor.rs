use crate::cache::{CacheLoad, join_path, probe_local_only_with_cache};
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

const CURSOR_DIR_SPECS: [&[&str]; 3] = [
    &[".cursor"],
    &[".config", "Cursor"],
    &["Library", "Application Support", "Cursor"],
];
const CURSOR_FILE_SPECS: [(&[&str], &str); 2] = [
    (&[".cursor-usage-tracker", "logs"], "usage-tokens.jsonl"),
    (&[".cache", "pace"], "cursor-usage.jsonl"),
];
const CURSOR_HINT: &str = "Cursor detected; Pace intentionally does not read Cursor's credential-bearing database. Run `pace budget set cursor <usd>/month` with a non-secret usage export (~/.cache/pace/cursor-usage.jsonl) or usage.json.";

#[derive(Debug, Default, Deserialize)]
struct CursorExportLine {
    #[serde(default)]
    timestamp: Option<serde_json::Value>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_tokens: u64,
    #[serde(default)]
    cache_creation_tokens: u64,
    #[serde(default)]
    cost_usd: Option<Box<RawValue>>,
}

/// Returns the first detected Cursor directory or non-secret usage export path.
/// Never reads Cursor's credential-bearing local database or `storage.json`.
#[must_use]
pub(crate) fn detect_local_cursor_path(fs: &dyn FileSystem) -> Option<String> {
    let home = fs.home_dir()?;
    for dirs in CURSOR_DIR_SPECS {
        let mut path = home.to_owned();
        for seg in dirs {
            path = join_path(&path, &[seg]);
        }
        if fs.is_dir(&path) {
            return Some(path);
        }
    }
    for (dirs, file) in CURSOR_FILE_SPECS {
        let mut path = home.to_owned();
        for seg in dirs {
            path = join_path(&path, &[seg]);
        }
        let full = join_path(&path, &[file]);
        if fs.file_mtime_nanos(&full).is_ok() {
            return Some(full);
        }
    }
    None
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

/// Collects optional strictly non-secret Cursor usage export JSONL files.
#[must_use]
pub(crate) fn collect_cursor_roots(
    fs: &dyn FileSystem,
    home: &str,
    cutoff_secs: u64,
    partial: &mut bool,
) -> Vec<(String, Vec<CandidateFile>)> {
    collect_single_file_roots(fs, home, &CURSOR_FILE_SPECS, cutoff_secs, partial)
}

/// Parses one non-secret Cursor usage export JSONL file using symlink-safe reads.
pub(crate) fn parse_cursor_file(
    fs: &dyn FileSystem,
    file_path: &str,
    dates: &DateMapper,
) -> Result<ParsedCachedFile, FsError> {
    let fallback_ts = fs.mtime_unix_secs(file_path).unwrap_or(0);
    let mut extra_events: Vec<CachedSpendEvent> = Vec::new();

    fs.visit_lines_matching(
        file_path,
        &["\"input_tokens\"", "\"output_tokens\"", "\"cost_usd\""],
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
            let ts_unix_secs = line
                .timestamp
                .as_ref()
                .and_then(parse_json_timestamp_unix)
                .unwrap_or(fallback_ts);
            let model = line
                .model
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "unknown".to_owned());
            let (reported_cost_microusd, reported_cost_exact) = optional_cost_fields(cost);
            extra_events.push(CachedSpendEvent {
                ts_unix_secs,
                provider: ProviderId::Cursor,
                model,
                project: "cursor".to_owned(),
                tokens,
                reported_cost_microusd,
                reported_cost_exact,
            });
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
    fn cursor_detects_presence_scans_export_and_never_touches_forbidden_files()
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
        fs::write(
            export_dir.join("cursor-usage.jsonl"),
            concat!(
                "invalid json\n",
                r#"{"timestamp":"2025-12-06T12:00:00Z","model":"gpt-4o","input_tokens":1000000,"output_tokens":0,"cache_read_tokens":0,"cache_creation_tokens":0}"#,
                "\n",
                r#"{"timestamp":1765022400,"model":"custom","input_tokens":500,"output_tokens":250,"cost_usd":1.25}"#,
                "\n",
            ),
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
        assert_eq!(cursor.today_tokens, 1_000_750);
        // gpt-4o 1M input = $2.50 + reported $1.25 = $3.75
        assert!((cursor.today_cost_usd - 3.75).abs() < 1e-6);

        let paths = seen.lock().map_err(|_| "mutex poisoned")?.clone();
        assert!(
            paths
                .iter()
                .all(|p| !p.contains("storage.json") && !p.contains("globalStorage")),
            "unexpected forbidden path access: {paths:?}"
        );
        Ok(())
    }
}
