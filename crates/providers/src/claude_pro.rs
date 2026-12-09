use crate::cache::{
    find_cached_entry, join_path, load_usage_cache, make_degraded, make_unconfigured,
    snapshot_from_cache, static_label,
};
use chrono::DateTime;
use pace_core::{
    AttributionSummary, Clock, FileSystem, NonEmptyLabel, ProviderAdapter, ProviderId,
    ProviderSnapshot, ProviderState, Ratio, SourceHealth, WindowDuration, WindowKind,
    pacing::make_quota_window,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

/// Synthetic/local budget ceiling used solely when no OAuth/cache snapshot is present
/// and we estimate pressure directly from local `~/.claude/projects/**/*.jsonl` logs.
const LOCAL_5H_ESTIMATED_TOKEN_CAP: u64 = 1_500_000;
const LOCAL_7D_ESTIMATED_TOKEN_CAP: u64 = 12_000_000;

/// Adapter for Anthropic Claude Pro / Claude Code.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClaudeProAdapter;

#[derive(Debug, Deserialize)]
struct ClaudeLogRecord {
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    message: Option<ClaudeMessage>,
}

#[derive(Debug, Deserialize)]
struct ClaudeMessage {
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

#[derive(Debug, Default)]
struct ParsedClaudeLogs {
    tokens_5h: u64,
    tokens_7d: u64,
    input_total: u64,
    cache_read_total: u64,
    by_project: BTreeMap<String, u64>,
    by_model: BTreeMap<String, u64>,
    buckets_5h: [u64; 10],
    parse_errors: usize,
    valid_records: usize,
}

fn parse_claude_projects(fs: &dyn FileSystem, claude_dir: &str, now_secs: u64) -> ParsedClaudeLogs {
    let mut stats = ParsedClaudeLogs::default();
    let projects_dir = join_path(claude_dir, &["projects"]);
    let Ok(projects) = fs.list_dir(&projects_dir) else {
        return stats;
    };

    for project_name in projects {
        let project_path = join_path(&projects_dir, &[&project_name]);
        let Ok(files) = fs.list_dir(&project_path) else {
            continue;
        };
        for file in files {
            let is_jsonl = Path::new(&file)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"));
            if !is_jsonl {
                continue;
            }
            let file_path = join_path(&project_path, &[&file]);
            let Ok(content) = fs.read_to_string(&file_path) else {
                continue;
            };
            ingest_jsonl_content(&mut stats, &project_name, &content, now_secs);
        }
    }

    stats
}

fn ingest_jsonl_content(
    stats: &mut ParsedClaudeLogs,
    project_name: &str,
    content: &str,
    now_secs: u64,
) {
    let five_hours_secs = WindowDuration::ROLLING_5H.as_secs();
    let seven_days_secs = WindowDuration::WEEKLY_7D.as_secs();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<ClaudeLogRecord>(trimmed) else {
            stats.parse_errors += 1;
            continue;
        };
        let Some(msg) = rec.message else {
            continue;
        };
        let Some(usage) = msg.usage else {
            continue;
        };

        stats.valid_records += 1;
        // Weight output tokens and uncached input heavily; cache reads are far cheaper.
        let weighted_tokens = usage
            .input
            .saturating_add(usage.output.saturating_mul(4))
            .saturating_add(usage.cache_creation_input)
            .saturating_add(usage.cache_read_input / 10);

        stats.input_total = stats
            .input_total
            .saturating_add(usage.input)
            .saturating_add(usage.cache_read_input);
        stats.cache_read_total = stats
            .cache_read_total
            .saturating_add(usage.cache_read_input);

        let clean_project = project_name
            .rsplit(['-', '/', '\\'])
            .find(|s| !s.is_empty())
            .unwrap_or(project_name)
            .to_owned();
        *stats.by_project.entry(clean_project).or_insert(0) += weighted_tokens;

        if let Some(model) = msg.model.filter(|m| !m.trim().is_empty()) {
            *stats.by_model.entry(model).or_insert(0) += weighted_tokens;
        }

        let age_secs = rec
            .timestamp
            .as_deref()
            .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
            .and_then(|dt| u64::try_from(dt.timestamp()).ok())
            .map_or(0, |ts| now_secs.saturating_sub(ts));

        if age_secs <= seven_days_secs {
            stats.tokens_7d = stats.tokens_7d.saturating_add(weighted_tokens);
        }
        if age_secs <= five_hours_secs {
            stats.tokens_5h = stats.tokens_5h.saturating_add(weighted_tokens);
            let bucket_width = five_hours_secs / 10;
            let from_oldest = five_hours_secs.saturating_sub(age_secs);
            let idx = usize::try_from((from_oldest / bucket_width).min(9)).unwrap_or(9);
            stats.buckets_5h[idx] = stats.buckets_5h[idx].saturating_add(weighted_tokens);
        }
    }
}

fn build_attribution(stats: &ParsedClaudeLogs) -> Option<AttributionSummary> {
    let (top_project, _) = stats.by_project.iter().max_by_key(|(_, v)| *v)?;
    let top_model = stats
        .by_model
        .iter()
        .max_by_key(|(_, v)| *v)
        .map_or("claude-sonnet", |(k, _)| k.as_str());

    let project = NonEmptyLabel::new(top_project).ok()?;
    let model = NonEmptyLabel::new(top_model).ok()?;
    let cache_hit_ratio = if stats.input_total > 0 {
        Ratio::from_parts(stats.cache_read_total, stats.input_total).ok()
    } else {
        None
    };

    Some(AttributionSummary {
        top_project: project,
        top_model: model,
        cache_hit_ratio,
    })
}

fn build_local_snapshot(
    id: ProviderId,
    detected_path: Option<String>,
    stats: &ParsedClaudeLogs,
    attribution: Option<AttributionSummary>,
) -> ProviderSnapshot {
    if stats.valid_records > 0 {
        let rolling_used =
            Ratio::from_parts(stats.tokens_5h, LOCAL_5H_ESTIMATED_TOKEN_CAP).unwrap_or(Ratio::ZERO);
        let weekly_used =
            Ratio::from_parts(stats.tokens_7d, LOCAL_7D_ESTIMATED_TOKEN_CAP).unwrap_or(Ratio::ZERO);
        let rolling_elapsed = Ratio::from_parts(1, 2).unwrap_or(Ratio::ZERO);
        let weekly_elapsed = Ratio::from_parts(3, 7).unwrap_or(Ratio::ZERO);

        let peak = stats.buckets_5h.iter().copied().max().unwrap_or(1).max(1);
        let sparkline = stats
            .buckets_5h
            .iter()
            .map(|&v| {
                Ratio::from_parts(v, peak)
                    .unwrap_or(Ratio::ZERO)
                    .percent_rounded()
            })
            .collect();

        return ProviderSnapshot {
            id,
            display_name: static_label(id.display_name()),
            short_code: static_label(id.short_code()),
            source_health: SourceHealth::LiveLocal,
            detected_path,
            state: ProviderState::Active {
                plan_label: static_label("Claude Pro (Local Est.)"),
                windows: vec![
                    make_quota_window(
                        WindowKind::Rolling5h,
                        rolling_used,
                        rolling_elapsed,
                        WindowDuration::ROLLING_5H,
                        None,
                        None,
                    ),
                    make_quota_window(
                        WindowKind::Weekly7d,
                        weekly_used,
                        weekly_elapsed,
                        WindowDuration::WEEKLY_7D,
                        None,
                        None,
                    ),
                ],
                sparkline,
                top_attribution: attribution,
            },
        };
    }

    if stats.parse_errors > 0 {
        return make_degraded(
            id,
            detected_path,
            "Unable to parse Claude JSONL session records",
        );
    }

    make_unconfigured(
        id,
        SourceHealth::DetectedNoApi,
        detected_path,
        "Claude Code detected (~/.claude); awaiting session logs or pace usage cache",
    )
}

impl ProviderAdapter for ClaudeProAdapter {
    fn id(&self) -> ProviderId {
        ProviderId::ClaudePro
    }

    fn probe(&self, fs: &dyn FileSystem, clock: &dyn Clock) -> ProviderSnapshot {
        let Some(home) = fs.home_dir() else {
            return make_unconfigured(
                self.id(),
                SourceHealth::Missing,
                None,
                "No HOME directory available",
            );
        };

        let claude_dir = join_path(home, &[".claude"]);
        let claude_exists = fs.exists(&claude_dir);
        let detected_path = claude_exists.then(|| claude_dir.clone());
        let now = clock.now_unix_secs();

        let log_stats = if claude_exists {
            Some(parse_claude_projects(fs, &claude_dir, now))
        } else {
            None
        };
        let attribution = log_stats.as_ref().and_then(build_attribution);

        match load_usage_cache(fs) {
            Ok(Some(cache)) => {
                if let Some(entry) = find_cached_entry(&cache, self.id()) {
                    return snapshot_from_cache(
                        self.id(),
                        entry,
                        detected_path,
                        clock,
                        attribution,
                    );
                }
            }
            Ok(None) => {}
            Err(err) => return make_degraded(self.id(), detected_path, &err),
        }

        if let Some(stats) = log_stats {
            return build_local_snapshot(self.id(), detected_path, &stats, attribution);
        }

        make_unconfigured(
            self.id(),
            SourceHealth::Missing,
            None,
            "Install Claude Code (~/.claude) or populate ~/.cache/pace/usage.json",
        )
    }
}
