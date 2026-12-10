use crate::cache::{
    CacheLoad, elapsed_from_reset, find_cached_entry, join_path, make_degraded, make_unconfigured,
    parse_rfc3339_unix, push_unique_path, snapshot_from_cache, static_label,
};
use pace_core::{
    AttributionSummary, Clock, FileSystem, FsError, NonEmptyLabel, ProviderId, ProviderSnapshot,
    ProviderState, QuotaWindow, Ratio, SourceHealth, WindowDuration, WindowKind,
    pacing::make_quota_window,
};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

const MAX_RECENT_CLAUDE_FILES: usize = 12;
const CLAUDE_SCAN_BYTES: usize = 4 * 1024 * 1024;
const CLAUDE_KEPT_BYTES: usize = 512 * 1024;
const STATUSLINE_STALE_SECS: u64 = 86_400;
const CLAUDE_MEMO_CAPACITY: usize = 64;

#[derive(Debug, Clone)]
struct MemoizedLineSample {
    msg_id: Option<String>,
    timestamp_secs: u64,
    weighted_tokens: u64,
    input: u64,
    cache_read: u64,
    cache_creation: u64,
    project: String,
    model: Option<String>,
}

type ClaudeFileMemoKey = (String, u64, u64);

fn claude_file_memo() -> &'static Mutex<HashMap<ClaudeFileMemoKey, Vec<MemoizedLineSample>>> {
    static MEMO: OnceLock<Mutex<HashMap<ClaudeFileMemoKey, Vec<MemoizedLineSample>>>> =
        OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Deserialize)]
struct ClaudeStatuslineCache {
    #[serde(default)]
    observed_at: u64,
    #[serde(default)]
    rate_limits: Option<ClaudeStatuslineLimits>,
}

#[derive(Debug, Deserialize)]
struct ClaudeStatuslineLimits {
    #[serde(default)]
    five_hour: Option<ClaudeWindowMetric>,
    #[serde(default)]
    seven_day: Option<ClaudeWindowMetric>,
}

#[derive(Debug, Deserialize)]
struct ClaudeWindowMetric {
    used_percentage: f64,
    #[serde(default)]
    resets_at: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ClaudeLogRecord {
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    message: Option<ClaudeMessage>,
}

#[derive(Debug, Deserialize)]
struct ClaudeMessage {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    usage: Option<ClaudeTokenUsage>,
}

#[derive(Debug, Deserialize)]
struct ClaudeTokenUsage {
    #[serde(default, rename = "input_tokens")]
    input: u64,
    #[serde(default, rename = "output_tokens")]
    output: u64,
    #[serde(default, rename = "cache_read_input_tokens")]
    cache_read_input: u64,
    #[serde(default, rename = "cache_creation_input_tokens")]
    cache_creation_input: u64,
}

#[derive(Debug, Clone)]
struct DedupedMessageSample {
    weighted_tokens: u64,
    input: u64,
    cache_read: u64,
    cache_creation: u64,
    project: String,
    model: Option<String>,
    age_secs: u64,
}

#[derive(Debug, Default)]
struct ParsedClaudeAttribution {
    by_project: BTreeMap<String, u64>,
    by_model: BTreeMap<String, u64>,
    input_denominator: u64,
    cache_read_total: u64,
    buckets_5h: [u64; 10],
    samples_count: usize,
}

fn collect_recent_claude_jsonl(
    fs: &dyn FileSystem,
    claude_dir: &str,
    now_secs: u64,
) -> Vec<(u64, u64, String)> {
    let projects_dir = join_path(claude_dir, &["projects"]);
    let Ok(projects) = fs.list_dir(&projects_dir) else {
        return Vec::new();
    };
    let cutoff = now_secs.saturating_sub(WindowDuration::WEEKLY_7D.as_secs());
    let mut found = Vec::new();

    for project_name in projects {
        let project_path = join_path(&projects_dir, &[&project_name]);
        let Ok(entries) = fs.list_dir(&project_path) else {
            continue;
        };
        for entry in entries {
            let entry_path = join_path(&project_path, &[&entry]);
            let is_jsonl = Path::new(&entry)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
            if is_jsonl {
                if let Ok(mtime) = fs.mtime_unix_secs(&entry_path)
                    && mtime >= cutoff
                {
                    let len = fs.file_len(&entry_path).unwrap_or(0);
                    found.push((mtime, len, entry_path));
                }
            } else if fs.is_dir(&entry_path) {
                let subagents_dir = join_path(&entry_path, &["subagents"]);
                if let Ok(sub_files) = fs.list_dir(&subagents_dir) {
                    for sub in sub_files {
                        let sub_is_jsonl = Path::new(&sub)
                            .extension()
                            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
                        if sub_is_jsonl {
                            let sub_path = join_path(&subagents_dir, &[&sub]);
                            if let Ok(mtime) = fs.mtime_unix_secs(&sub_path)
                                && mtime >= cutoff
                            {
                                let len = fs.file_len(&sub_path).unwrap_or(0);
                                found.push((mtime, len, sub_path));
                            }
                        }
                    }
                }
            }
        }
    }

    found.sort_by_key(|a| std::cmp::Reverse(a.0));
    found.truncate(MAX_RECENT_CLAUDE_FILES);
    found
}

fn project_label_from_record(cwd: Option<&str>, fallback_path: &str) -> String {
    if let Some(dir) = cwd
        && let Some(base) = dir.rsplit(['/', '\\']).find(|s| !s.trim().is_empty())
    {
        return base.to_owned();
    }

    // Never split the UUID .jsonl filename; locate the project directory right under `projects`.
    let segments: Vec<&str> = fallback_path
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    let project_segment = segments
        .windows(2)
        .find_map(|pair| (pair[0] == "projects").then_some(pair[1]))
        .or_else(|| segments.iter().rev().nth(1).copied());

    project_segment
        .and_then(|seg| seg.rsplit('-').find(|s| !s.is_empty() && *s != "projects"))
        .unwrap_or("workspace")
        .to_owned()
}

fn summarize_deduped_samples(
    deduped: HashMap<String, DedupedMessageSample>,
) -> (Option<AttributionSummary>, Vec<u8>) {
    let mut stats = ParsedClaudeAttribution::default();
    let five_hours = WindowDuration::ROLLING_5H.as_secs();
    let bucket_width = five_hours / 10;

    for sample in deduped.into_values() {
        stats.samples_count += 1;
        let proj_total = stats.by_project.entry(sample.project).or_insert(0);
        *proj_total = proj_total.saturating_add(sample.weighted_tokens);
        if let Some(model) = sample.model {
            let model_total = stats.by_model.entry(model).or_insert(0);
            *model_total = model_total.saturating_add(sample.weighted_tokens);
        }
        stats.input_denominator = stats
            .input_denominator
            .saturating_add(sample.input)
            .saturating_add(sample.cache_creation)
            .saturating_add(sample.cache_read);
        stats.cache_read_total = stats.cache_read_total.saturating_add(sample.cache_read);

        if sample.age_secs <= five_hours {
            let from_oldest = five_hours.saturating_sub(sample.age_secs);
            let idx = usize::try_from((from_oldest / bucket_width).min(9)).unwrap_or(9);
            stats.buckets_5h[idx] = stats.buckets_5h[idx].saturating_add(sample.weighted_tokens);
        }
    }

    if stats.samples_count == 0 {
        return (None, Vec::new());
    }

    let peak = stats.buckets_5h.iter().copied().max().unwrap_or(0);
    let sparkline = if peak == 0 {
        Vec::new()
    } else {
        stats
            .buckets_5h
            .iter()
            .map(|&v| {
                Ratio::from_parts(v, peak)
                    .unwrap_or(Ratio::ZERO)
                    .percent_rounded()
            })
            .collect()
    };

    let attribution = stats
        .by_project
        .iter()
        .max_by_key(|(_, v)| *v)
        .and_then(|(proj, _)| {
            let top_model = stats
                .by_model
                .iter()
                .max_by_key(|(_, v)| *v)
                .map_or("claude", |(k, _)| k.as_str());
            let project = NonEmptyLabel::new(proj).ok()?;
            let model = NonEmptyLabel::new(top_model).ok()?;
            let cache_hit_ratio = if stats.input_denominator > 0 {
                Ratio::from_parts(stats.cache_read_total, stats.input_denominator).ok()
            } else {
                None
            };
            Some(AttributionSummary {
                top_project: project,
                top_model: model,
                cache_hit_ratio,
            })
        });

    (attribution, sparkline)
}

fn parse_claude_file_samples(
    fs: &dyn FileSystem,
    file_path: &str,
    mtime: u64,
    file_len: u64,
) -> Vec<MemoizedLineSample> {
    let key = (file_path.to_owned(), mtime, file_len);
    if let Ok(guard) = claude_file_memo().lock()
        && let Some(cached) = guard.get(&key)
    {
        return cached.clone();
    }

    let Ok(lines) =
        fs.read_tail_filtered(file_path, CLAUDE_SCAN_BYTES, "\"usage\"", CLAUDE_KEPT_BYTES)
    else {
        return Vec::new();
    };

    let mut samples = Vec::new();
    for trimmed in lines {
        let Ok(rec) = serde_json::from_str::<ClaudeLogRecord>(&trimmed) else {
            continue;
        };
        let Some(timestamp_secs) = rec.timestamp.as_deref().and_then(parse_rfc3339_unix) else {
            continue;
        };
        let Some(msg) = rec.message else {
            continue;
        };
        let Some(usage) = msg.usage else {
            continue;
        };

        let weighted_tokens = usage
            .input
            .saturating_add(usage.output.saturating_mul(4))
            .saturating_add(usage.cache_creation_input)
            .saturating_add(usage.cache_read_input / 10);

        samples.push(MemoizedLineSample {
            msg_id: msg.id.filter(|id| !id.trim().is_empty()),
            timestamp_secs,
            weighted_tokens,
            input: usage.input,
            cache_read: usage.cache_read_input,
            cache_creation: usage.cache_creation_input,
            project: project_label_from_record(rec.cwd.as_deref(), file_path),
            model: msg.model.filter(|m| !m.trim().is_empty()),
        });
    }

    if let Ok(mut guard) = claude_file_memo().lock() {
        if guard.len() >= CLAUDE_MEMO_CAPACITY {
            guard.clear();
        }
        guard.insert(key, samples.clone());
    }
    samples
}

fn parse_claude_attribution(
    fs: &dyn FileSystem,
    claude_dir: &str,
    now_secs: u64,
) -> (Option<AttributionSummary>, Vec<u8>) {
    let files = collect_recent_claude_jsonl(fs, claude_dir, now_secs);
    if files.is_empty() {
        return (None, Vec::new());
    }

    let mut deduped: HashMap<String, DedupedMessageSample> = HashMap::new();
    let mut seq = 0_u64;
    let seven_days = WindowDuration::WEEKLY_7D.as_secs();

    for (mtime, file_len, file_path) in files {
        for raw_sample in parse_claude_file_samples(fs, &file_path, mtime, file_len) {
            if raw_sample.timestamp_secs > now_secs.saturating_add(60) {
                continue;
            }
            let age_secs = now_secs.saturating_sub(raw_sample.timestamp_secs);
            if age_secs > seven_days {
                continue;
            }

            let key = raw_sample.msg_id.unwrap_or_else(|| {
                seq += 1;
                format!("anon-{seq}")
            });
            let sample = DedupedMessageSample {
                weighted_tokens: raw_sample.weighted_tokens,
                input: raw_sample.input,
                cache_read: raw_sample.cache_read,
                cache_creation: raw_sample.cache_creation,
                project: raw_sample.project,
                model: raw_sample.model,
                age_secs,
            };

            let replace = deduped
                .get(&key)
                .is_none_or(|prev| sample.weighted_tokens >= prev.weighted_tokens);
            if replace {
                deduped.insert(key, sample);
            }
        }
    }

    summarize_deduped_samples(deduped)
}

fn statusline_window(
    metric: &ClaudeWindowMetric,
    kind: WindowKind,
    duration: WindowDuration,
    observed_at: u64,
    now_secs: u64,
) -> QuotaWindow {
    if let Some(resets_at) = metric.resets_at
        && resets_at <= now_secs
    {
        return make_quota_window(
            kind,
            None,
            Ratio::ZERO,
            None,
            duration,
            Some(observed_at),
            None,
            None,
        );
    }

    let used = Ratio::clamped(metric.used_percentage / 100.0).unwrap_or(Ratio::ZERO);
    let elapsed = metric
        .resets_at
        .and_then(|ts| elapsed_from_reset(ts, duration, now_secs));
    make_quota_window(
        kind,
        None,
        used,
        elapsed,
        duration,
        Some(observed_at),
        None,
        None,
    )
}

fn load_statusline_cache(
    fs: &dyn FileSystem,
    home: &str,
    now_secs: u64,
) -> Result<Option<ClaudeStatuslineCache>, String> {
    let mut paths = Vec::new();
    if let Some(cache) = fs.cache_dir() {
        push_unique_path(
            &mut paths,
            join_path(&cache, &["pace", "claude-statusline.json"]),
        );
        push_unique_path(
            &mut paths,
            join_path(&cache, &["rex-quota", "claude-statusline.json"]),
        );
    }
    push_unique_path(
        &mut paths,
        join_path(home, &[".cache", "pace", "claude-statusline.json"]),
    );
    push_unique_path(
        &mut paths,
        join_path(home, &[".cache", "rex-quota", "claude-statusline.json"]),
    );

    for path in paths {
        match fs.read_to_string(&path) {
            Ok(raw) => {
                let parsed: ClaudeStatuslineCache = serde_json::from_str(&raw)
                    .map_err(|err| format!("Invalid claude-statusline.json: {err}"))?;
                if parsed.observed_at > 0
                    && now_secs.saturating_sub(parsed.observed_at) <= STATUSLINE_STALE_SECS
                {
                    return Ok(Some(parsed));
                }
            }
            Err(FsError::NotFound(_)) => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    Ok(None)
}

/// Probes Claude Pro / Claude Code via statusline rate-limit cache or `usage.json`, enriched with deduped recent JSONL attribution.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    let Some(home) = fs.home_dir() else {
        return make_unconfigured(
            ProviderId::ClaudePro,
            SourceHealth::Missing,
            None,
            "No HOME directory available",
        );
    };

    let claude_dir = join_path(home, &[".claude"]);
    let claude_exists = fs.is_dir(&claude_dir);
    let detected_path = claude_exists.then(|| claude_dir.clone());
    let now_secs = clock.now_unix_secs();

    let statusline = match load_statusline_cache(fs, home, now_secs) {
        Ok(sl) => sl,
        Err(err) => return make_degraded(ProviderId::ClaudePro, detected_path, &err),
    };

    let cache_entry = match cache {
        CacheLoad::Loaded(file) => find_cached_entry(file, ProviderId::ClaudePro),
        CacheLoad::Missing | CacheLoad::Corrupt(_) => None,
    };

    let (attribution, sparkline) =
        if claude_exists && (statusline.is_some() || cache_entry.is_some()) {
            parse_claude_attribution(fs, &claude_dir, now_secs)
        } else {
            (None, Vec::new())
        };

    if let Some(sl) = statusline
        && let Some(limits) = &sl.rate_limits
    {
        let mut windows = Vec::new();
        if let Some(w5) = &limits.five_hour {
            windows.push(statusline_window(
                w5,
                WindowKind::Rolling5h,
                WindowDuration::ROLLING_5H,
                sl.observed_at,
                now_secs,
            ));
        }
        if let Some(w7) = &limits.seven_day {
            windows.push(statusline_window(
                w7,
                WindowKind::Weekly7d,
                WindowDuration::WEEKLY_7D,
                sl.observed_at,
                now_secs,
            ));
        }
        if !windows.is_empty() {
            let final_spark = if sparkline.is_empty() {
                windows.iter().map(|w| w.used.percent_rounded()).collect()
            } else {
                sparkline
            };
            return ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: static_label(ProviderId::ClaudePro.display_name()),
                short_code: static_label(ProviderId::ClaudePro.short_code()),
                source_health: SourceHealth::LiveLocal,
                detected_path,
                state: ProviderState::Active {
                    plan_label: static_label("Claude Pro"),
                    windows,
                    sparkline: final_spark,
                    top_attribution: attribution,
                },
            };
        }
    }

    if let Some(entry) = cache_entry {
        return snapshot_from_cache(
            ProviderId::ClaudePro,
            entry,
            detected_path,
            clock,
            attribution,
        );
    }

    if let CacheLoad::Corrupt(err) = cache {
        return make_degraded(ProviderId::ClaudePro, detected_path, err);
    }

    if claude_exists {
        return make_unconfigured(
            ProviderId::ClaudePro,
            SourceHealth::DetectedNoApi,
            detected_path,
            "Claude Code detected (~/.claude); wire `pace hook claude-statusline` in ~/.claude/settings.json for live 5h/7d rate limits",
        );
    }

    make_unconfigured(
        ProviderId::ClaudePro,
        SourceHealth::Missing,
        None,
        "Install Claude Code (~/.claude) or wire `pace hook claude-statusline`",
    )
}
