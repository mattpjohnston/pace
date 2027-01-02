use crate::cache::{
    CacheLoad, elapsed_from_reset, join_path, make_degraded, make_stale_attempt, make_unconfigured,
    parse_rfc3339_unix, push_unique_path, resolve_cache_fallback, static_label,
};
#[cfg(test)]
use crate::http_curl::CURL_HTTP_STATUS_MARKER as CLAUDE_OAUTH_HTTP_MARKER;
use crate::http_curl::{
    ApiBackoffState, CurlHttpError, DEFAULT_CURL_MAX_BYTES, clear_backoff_if_older,
    curl_get_json_with_headers, hash_cred_generation, load_active_backoff, pace_cache_candidates,
    persist_pace_cache_json,
};
use pace_core::{
    AttributionSummary, Clock, CommandError, CommandRunner, FileSystem, FsError, NonEmptyLabel,
    ProviderId, ProviderSnapshot, ProviderState, QuotaWindow, Ratio, RefreshAttempt,
    RefreshAttemptKind, ResetTokensSummary, SourceHealth, WindowDuration, WindowKind,
    pacing::make_quota_window,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

const MAX_RECENT_CLAUDE_FILES: usize = 12;
const MAX_CLAUDE_SUBAGENT_DEPTH: usize = 6;
const CLAUDE_SCAN_BYTES: usize = 4 * 1024 * 1024;
const CLAUDE_KEPT_BYTES: usize = 512 * 1024;
const STATUSLINE_STALE_SECS: u64 = 86_400;
const STATUSLINE_LIVE_PREFER_SECS: u64 = 300;
const STATUSLINE_RESET_JITTER_SECS: u64 = 60;

const CLAUDE_OAUTH_USAGE_URL: &str =
    "https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1";
const CLAUDE_OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";
const CLAUDE_OAUTH_USER_AGENT: &str = "claude-code/2.1.357";
const CLAUDE_KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
const OAUTH_FRESH_TTL_SECS: u64 = 300;
const OAUTH_STATUSLINE_RESET_TTL_SECS: u64 = 900;
const OAUTH_GRACE_TTL_SECS: u64 = 1_800;
const OAUTH_RATE_LIMIT_BACKOFF_SECS: u64 = 600;
const OAUTH_TRANSIENT_BACKOFF_SECS: u64 = 120;
const OAUTH_AUTH_BACKOFF_SECS: u64 = 300;
const OAUTH_MISSING_CURL_BACKOFF_SECS: u64 = 1_800;
const OAUTH_KEYCHAIN_DENIED_BACKOFF_SECS: u64 = 21_600;
const MAX_CREDENTIALS_FILE_BYTES: usize = 128 * 1024;
const MAX_STATUSLINE_CACHE_FILE_BYTES: usize = 64 * 1024;
const MAX_OAUTH_CACHE_FILE_BYTES: usize = 64 * 1024;
const MAX_OAUTH_TOKEN_BYTES: usize = 4096;
const OAUTH_CURL_TIMEOUT_MS: u64 = 6_000;
const KEYCHAIN_METADATA_TIMEOUT_MS: u64 = 2_000;
const KEYCHAIN_TIMEOUT_MS: u64 = 10_000;
#[cfg(not(test))]
const OAUTH_LOCK_WAIT_MS: u64 = 1_500;
#[cfg(test)]
const OAUTH_LOCK_WAIT_MS: u64 = 60;
#[cfg(not(test))]
const OAUTH_LOCK_POLL_MS: u64 = 25;
#[cfg(test)]
const OAUTH_LOCK_POLL_MS: u64 = 5;

#[derive(Debug, Clone)]
struct ParsedLineSample {
    msg_id: Option<String>,
    timestamp_secs: u64,
    output: u64,
    weighted_tokens: u64,
    input: u64,
    cache_read: u64,
    cache_creation: u64,
    project: String,
    model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClaudeStatuslineCache {
    #[serde(default)]
    observed_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cred_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rate_limits: Option<ClaudeStatuslineLimits>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClaudeStatuslineLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    five_hour: Option<ClaudeWindowMetric>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seven_day: Option<ClaudeWindowMetric>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct ClaudeWindowMetric {
    used_percentage: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resets_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_at: Option<u64>,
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
    #[serde(
        default,
        rename = "input_tokens",
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
    input: u64,
    #[serde(
        default,
        rename = "output_tokens",
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
    output: u64,
    #[serde(
        default,
        rename = "cache_read_input_tokens",
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
    cache_read_input: u64,
    #[serde(
        default,
        rename = "cache_creation_input_tokens",
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
    cache_creation_input: u64,
}

#[derive(Debug, Clone)]
struct DedupedMessageSample {
    output: u64,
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

fn recent_regular_jsonl_mtime(fs: &dyn FileSystem, path: &str, cutoff: u64) -> Option<u64> {
    let nanos = fs.file_mtime_nanos(path).ok()?;
    let secs = u64::try_from(nanos / 1_000_000_000).unwrap_or(u64::MAX);
    (secs >= cutoff).then_some(secs)
}

fn collect_recent_subagent_jsonl(
    fs: &dyn FileSystem,
    dir: &str,
    cutoff: u64,
    depth: usize,
    found: &mut Vec<(u64, String)>,
) {
    let Ok(entries) = fs.list_dir(dir) else {
        return;
    };
    for name in entries {
        let child = join_path(dir, &[&name]);
        let is_jsonl = Path::new(&name)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
        if is_jsonl {
            if let Some(mtime) = recent_regular_jsonl_mtime(fs, &child, cutoff) {
                found.push((mtime, child));
            }
        } else if depth < MAX_CLAUDE_SUBAGENT_DEPTH && fs.is_real_dir(&child) {
            collect_recent_subagent_jsonl(fs, &child, cutoff, depth + 1, found);
        }
    }
}

fn collect_recent_claude_jsonl(
    fs: &dyn FileSystem,
    claude_dir: &str,
    now_secs: u64,
) -> Vec<(u64, String)> {
    let Ok(Some(resolved_claude)) = fs.resolve_dir(claude_dir) else {
        return Vec::new();
    };
    let Ok(Some(projects_dir)) = fs.resolve_dir(&join_path(&resolved_claude, &["projects"])) else {
        return Vec::new();
    };
    let Ok(projects) = fs.list_dir(&projects_dir) else {
        return Vec::new();
    };
    let cutoff = now_secs.saturating_sub(WindowDuration::WEEKLY_7D.as_secs());
    let mut found = Vec::new();

    for project_name in projects {
        let project_path = join_path(&projects_dir, &[&project_name]);
        if !fs.is_real_dir(&project_path) {
            continue;
        }
        let Ok(entries) = fs.list_dir(&project_path) else {
            continue;
        };
        for entry in entries {
            let entry_path = join_path(&project_path, &[&entry]);
            let is_jsonl = Path::new(&entry)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
            if is_jsonl {
                if let Some(mtime) = recent_regular_jsonl_mtime(fs, &entry_path, cutoff) {
                    found.push((mtime, entry_path));
                }
            } else if fs.is_real_dir(&entry_path) {
                let subagents_dir = join_path(&entry_path, &["subagents"]);
                if fs.is_real_dir(&subagents_dir) {
                    collect_recent_subagent_jsonl(fs, &subagents_dir, cutoff, 0, &mut found);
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

fn parse_claude_file_samples(fs: &dyn FileSystem, file_path: &str) -> Vec<ParsedLineSample> {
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
        if msg
            .model
            .as_deref()
            .map(str::trim)
            .is_some_and(|m| m.eq_ignore_ascii_case("<synthetic>"))
        {
            continue;
        }

        let weighted_tokens = usage
            .input
            .saturating_add(usage.output.saturating_mul(4))
            .saturating_add(usage.cache_creation_input)
            .saturating_add(usage.cache_read_input / 10);

        samples.push(ParsedLineSample {
            msg_id: msg.id.filter(|id| !id.trim().is_empty()),
            timestamp_secs,
            output: usage.output,
            weighted_tokens,
            input: usage.input,
            cache_read: usage.cache_read_input,
            cache_creation: usage.cache_creation_input,
            project: project_label_from_record(rec.cwd.as_deref(), file_path),
            model: msg.model.filter(|m| !m.trim().is_empty()),
        });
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

    for (_, file_path) in files {
        for raw_sample in parse_claude_file_samples(fs, &file_path) {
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
                output: raw_sample.output,
                weighted_tokens: raw_sample.weighted_tokens,
                input: raw_sample.input,
                cache_read: raw_sample.cache_read,
                cache_creation: raw_sample.cache_creation,
                project: raw_sample.project,
                model: raw_sample.model,
                age_secs,
            };

            let replace = deduped.get(&key).is_none_or(|prev| {
                (
                    sample.output,
                    sample.weighted_tokens,
                    sample.model.is_some(),
                ) > (prev.output, prev.weighted_tokens, prev.model.is_some())
            });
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
) -> Option<QuotaWindow> {
    if let Some(resets_at) = metric.resets_at
        && resets_at <= now_secs
    {
        if observed_at < resets_at {
            // Unobserved post-reset cycle: discard rather than fabricating 0% idle.
            return None;
        }
        return Some(make_quota_window(
            kind,
            None,
            Ratio::ZERO,
            None,
            duration,
            Some(observed_at),
            None,
            None,
        ));
    }

    let used = Ratio::clamped(metric.used_percentage / 100.0).unwrap_or(Ratio::ZERO);
    let elapsed = metric
        .resets_at
        .and_then(|ts| elapsed_from_reset(ts, duration, now_secs));
    Some(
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
        .with_resets_at(
            metric
                .resets_at
                .filter(|&ts| elapsed.is_some() && ts > now_secs),
        ),
    )
}

fn parse_statusline_window_value(val: &serde_json::Value) -> Option<ClaudeWindowMetric> {
    let obj = val.as_object()?;
    let used_percentage = obj
        .get("used_percentage")
        .and_then(serde_json::Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)?;
    let resets_at = obj.get("resets_at").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(parse_rfc3339_unix))
    });
    let observed_at = obj
        .get("observed_at")
        .and_then(serde_json::Value::as_u64)
        .filter(|&ts| ts > 0);
    Some(ClaudeWindowMetric {
        used_percentage,
        resets_at,
        observed_at,
    })
}

fn parse_statusline_limits_value(val: &serde_json::Value) -> Option<ClaudeStatuslineLimits> {
    let obj = val.as_object()?;
    Some(ClaudeStatuslineLimits {
        five_hour: obj.get("five_hour").and_then(parse_statusline_window_value),
        seven_day: obj.get("seven_day").and_then(parse_statusline_window_value),
    })
}

fn parse_statusline_cache_str(raw: &str) -> Result<ClaudeStatuslineCache, String> {
    let val: serde_json::Value = serde_json::from_str(raw)
        .map_err(|err| format!("Invalid claude-statusline.json: {err}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "Invalid claude-statusline.json: expected JSON object".to_owned())?;
    let observed_at = match obj.get("observed_at") {
        None | Some(serde_json::Value::Null) => 0,
        Some(v) => v.as_u64().ok_or_else(|| {
            "Invalid claude-statusline.json: `observed_at` must be an unsigned integer".to_owned()
        })?,
    };
    let cred_fingerprint = obj
        .get("cred_fingerprint")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let rate_limits = obj
        .get("rate_limits")
        .and_then(parse_statusline_limits_value);
    Ok(ClaudeStatuslineCache {
        observed_at,
        cred_fingerprint,
        rate_limits,
    })
}

fn statusline_pct_ppm(pct: f64) -> u32 {
    Ratio::clamped(pct / 100.0).unwrap_or(Ratio::ZERO).to_ppm()
}

fn merge_same_cycle_metric(
    ex: ClaudeWindowMetric,
    ex_obs: u64,
    inc: ClaudeWindowMetric,
    now_secs: u64,
) -> (Option<ClaudeWindowMetric>, bool) {
    let ex_ppm = statusline_pct_ppm(ex.used_percentage);
    let inc_ppm = statusline_pct_ppm(inc.used_percentage);
    let merged_reset = match (ex.resets_at, inc.resets_at) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    if inc_ppm > ex_ppm {
        return (
            Some(ClaudeWindowMetric {
                used_percentage: inc.used_percentage,
                resets_at: merged_reset,
                observed_at: Some(now_secs),
            }),
            true,
        );
    }
    if inc_ppm < ex_ppm {
        return (
            Some(ClaudeWindowMetric {
                observed_at: Some(ex_obs),
                ..ex
            }),
            false,
        );
    }
    let merged_obs = now_secs.max(ex_obs);
    let changed = merged_obs != ex_obs || merged_reset != ex.resets_at;
    (
        Some(ClaudeWindowMetric {
            used_percentage: ex.used_percentage.max(inc.used_percentage),
            resets_at: merged_reset,
            observed_at: Some(merged_obs),
        }),
        changed,
    )
}

const fn with_obs(metric: ClaudeWindowMetric, obs: u64) -> ClaudeWindowMetric {
    ClaudeWindowMetric {
        observed_at: Some(obs),
        ..metric
    }
}

fn merge_live_statusline_pair(
    ex: ClaudeWindowMetric,
    ex_obs: u64,
    inc: ClaudeWindowMetric,
    duration_secs: u64,
    now_secs: u64,
) -> (Option<ClaudeWindowMetric>, bool) {
    if inc.resets_at.is_some_and(|r| r <= now_secs) {
        return (Some(with_obs(ex, ex_obs)), false);
    }
    match (ex.resets_at, inc.resets_at) {
        (Some(old_r), Some(new_r)) => {
            if new_r > old_r.saturating_add(STATUSLINE_RESET_JITTER_SECS) {
                (Some(with_obs(inc, now_secs)), true)
            } else if old_r > new_r.saturating_add(STATUSLINE_RESET_JITTER_SECS) {
                (Some(with_obs(ex, ex_obs)), false)
            } else {
                merge_same_cycle_metric(ex, ex_obs, inc, now_secs)
            }
        }
        (Some(old_r), None) if old_r <= now_secs => (Some(with_obs(inc, now_secs)), true),
        (Some(old_r), None) => {
            let carried = ClaudeWindowMetric {
                resets_at: Some(old_r),
                ..inc
            };
            merge_same_cycle_metric(ex, ex_obs, carried, now_secs)
        }
        (None, Some(new_r)) => {
            if ex_obs < new_r.saturating_sub(duration_secs) {
                (Some(with_obs(inc, now_secs)), true)
            } else if statusline_pct_ppm(inc.used_percentage)
                >= statusline_pct_ppm(ex.used_percentage)
            {
                merge_same_cycle_metric(ex, ex_obs, inc, now_secs)
            } else {
                let adopted = ClaudeWindowMetric {
                    resets_at: Some(new_r),
                    ..with_obs(ex, ex_obs)
                };
                (Some(adopted), true)
            }
        }
        (None, None) if now_secs.saturating_sub(ex_obs) >= duration_secs => {
            (Some(with_obs(inc, now_secs)), true)
        }
        (None, None) => merge_same_cycle_metric(ex, ex_obs, inc, now_secs),
    }
}

fn merge_statusline_window(
    existing: Option<&ClaudeWindowMetric>,
    existing_fallback_obs: u64,
    incoming: Option<&ClaudeWindowMetric>,
    duration_secs: u64,
    now_secs: u64,
) -> (Option<ClaudeWindowMetric>, bool) {
    let live_ex = existing.and_then(|ex| {
        let obs = ex.observed_at.unwrap_or(existing_fallback_obs);
        let fresh = obs > 0
            && obs <= now_secs.saturating_add(300)
            && now_secs.saturating_sub(obs) <= STATUSLINE_STALE_SECS
            && statusline_window_survives(ex, obs, now_secs);
        fresh.then_some((*ex, obs))
    });
    match (live_ex, incoming.copied()) {
        (None, None) => (None, false),
        (Some((ex, ex_obs)), None) => (Some(with_obs(ex, ex_obs)), false),
        (None, Some(inc)) => {
            if inc.resets_at.is_some_and(|r| r <= now_secs)
                && statusline_pct_ppm(inc.used_percentage) > 0
            {
                return (None, false);
            }
            (Some(with_obs(inc, now_secs)), true)
        }
        (Some((ex, ex_obs)), Some(inc)) => {
            merge_live_statusline_pair(ex, ex_obs, inc, duration_secs, now_secs)
        }
    }
}

fn statusline_same_identity(ex: &ClaudeStatuslineCache, incoming_fp: Option<&str>) -> bool {
    statusline_cred_fingerprint(ex) == clean_fingerprint(incoming_fp)
}

fn read_existing_statusline_cache_for_merge(target: &Path) -> Option<ClaudeStatuslineCache> {
    use std::io::Read as _;
    let file = crate::fs_adapter::open_regular_file_nofollow(target).ok()?;
    let limit =
        u64::try_from(MAX_STATUSLINE_CACHE_FILE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    if bytes.len() > MAX_STATUSLINE_CACHE_FILE_BYTES {
        return None;
    }
    let raw = std::str::from_utf8(&bytes).ok()?;
    parse_statusline_cache_str(raw).ok()
}

fn persist_statusline_cache_atomic(
    safe_dir: &Path,
    target: &Path,
    wrapper: &ClaudeStatuslineCache,
) -> Result<(), String> {
    use std::io::Write as _;

    if crate::fs_adapter::path_has_symlink_component(safe_dir) {
        return Err(format!(
            "refusing to write claude-statusline cache under symlinked path {}",
            safe_dir.display()
        ));
    }
    if fs::symlink_metadata(target).is_ok_and(|m| !m.file_type().is_file()) {
        return Err(
            "refusing to overwrite symlink or non-regular claude-statusline.json".to_owned(),
        );
    }
    let encoded = serde_json::to_string(wrapper).map_err(|err| err.to_string())?;
    let mut tmp = tempfile::NamedTempFile::new_in(safe_dir).map_err(|err| err.to_string())?;
    tmp.write_all(encoded.as_bytes())
        .map_err(|err| err.to_string())?;
    tmp.persist(target).map_err(|err| err.error.to_string())?;
    let snap = safe_dir.join("last-snapshot.json");
    if !crate::fs_adapter::path_has_symlink_component(safe_dir)
        && fs::symlink_metadata(&snap).is_ok_and(|m| m.file_type().is_file())
    {
        let _ = fs::remove_file(snap);
    }
    Ok(())
}

/// Merges valid Claude Code `statusLine` rate limits monotonically into `<out_dir>/claude-statusline.json`.
///
/// Invalidates `last-snapshot.json` only when cached limits actually advance. Returns `Ok(true)`
/// if the cache file was updated, or `Ok(false)` when the payload contained no valid limits or
/// only older/lower idle readings for the current window.
///
/// # Errors
///
/// Returns an error if `stdin_buf` is not valid JSON or if cache persistence fails.
pub fn cache_claude_statusline_rate_limits_in_dir(
    stdin_buf: &str,
    out_dir: &Path,
    cred_fingerprint: Option<&str>,
    now_secs: u64,
) -> Result<bool, String> {
    let payload: serde_json::Value = serde_json::from_str(stdin_buf)
        .map_err(|err| format!("invalid statusLine JSON on stdin: {err}"))?;
    let Some(incoming) = payload
        .get("rate_limits")
        .and_then(parse_statusline_limits_value)
    else {
        return Ok(false);
    };
    if incoming.five_hour.is_none() && incoming.seven_day.is_none() {
        return Ok(false);
    }

    let safe_dir = crate::budgets::ensure_real_subdirs(out_dir, &[])?;
    crate::budgets::with_dir_lock(&safe_dir, "claude-statusline.lock", || {
        let target = safe_dir.join("claude-statusline.json");
        let normalized_fp = clean_fingerprint(cred_fingerprint).map(str::to_owned);
        let existing = read_existing_statusline_cache_for_merge(&target)
            .filter(|ex| statusline_same_identity(ex, normalized_fp.as_deref()));
        let ex_obs = existing.as_ref().map_or(0, |ex| ex.observed_at);
        let ex_limits = existing.as_ref().and_then(|ex| ex.rate_limits.as_ref());

        let (five_hour, five_hour_updated) = merge_statusline_window(
            ex_limits.and_then(|l| l.five_hour.as_ref()),
            ex_obs,
            incoming.five_hour.as_ref(),
            WindowDuration::ROLLING_5H.as_secs(),
            now_secs,
        );
        let (seven_day, seven_day_updated) = merge_statusline_window(
            ex_limits.and_then(|l| l.seven_day.as_ref()),
            ex_obs,
            incoming.seven_day.as_ref(),
            WindowDuration::WEEKLY_7D.as_secs(),
            now_secs,
        );
        if five_hour.is_none() && seven_day.is_none() {
            return Ok(false);
        }
        if existing.is_some() && !five_hour_updated && !seven_day_updated {
            return Ok(false);
        }

        let merged_obs = [five_hour, seven_day]
            .into_iter()
            .flatten()
            .filter_map(|m| m.observed_at)
            .max()
            .unwrap_or(now_secs);
        let wrapper = ClaudeStatuslineCache {
            observed_at: merged_obs,
            cred_fingerprint: normalized_fp,
            rate_limits: Some(ClaudeStatuslineLimits {
                five_hour,
                seven_day,
            }),
        };
        persist_statusline_cache_atomic(&safe_dir, &target, &wrapper)?;
        Ok(true)
    })
}

const STATUSLINE_FP_PREFIX: &str = "v1:";
const STATUSLINE_FP_DOMAIN_TAG: &[u8] = b"claude-statusline-fp-v1\0";

fn statusline_cache_paths(fs: &dyn FileSystem, home: Option<&str>) -> Vec<String> {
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
    if let Some(h) = home {
        push_unique_path(
            &mut paths,
            join_path(h, &[".cache", "pace", "claude-statusline.json"]),
        );
        push_unique_path(
            &mut paths,
            join_path(h, &[".cache", "rex-quota", "claude-statusline.json"]),
        );
    }
    paths
}

fn try_parse_statusline_bytes(
    bytes: &[u8],
    truncated: bool,
    now_secs: u64,
    saw_valid_file: &mut bool,
) -> Result<Option<ClaudeStatuslineCache>, String> {
    if truncated {
        return Err(format!(
            "claude-statusline.json exceeds {MAX_STATUSLINE_CACHE_FILE_BYTES} byte limit"
        ));
    }
    let raw = std::str::from_utf8(bytes)
        .map_err(|_| "Invalid claude-statusline.json: non-UTF-8 content".to_owned())?;
    let parsed = parse_statusline_cache_str(raw)?;
    *saw_valid_file = true;
    let fresh = parsed.observed_at > 0
        && parsed.observed_at <= now_secs.saturating_add(300)
        && now_secs.saturating_sub(parsed.observed_at) <= STATUSLINE_STALE_SECS;
    Ok(fresh.then_some(parsed))
}

fn read_statusline_candidates_and_fingerprint(
    fs: &dyn FileSystem,
    home: Option<&str>,
    now_secs: u64,
    parse_snapshot: bool,
) -> (
    Result<Option<ClaudeStatuslineCache>, String>,
    Option<String>,
) {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let mut hasher = Sha256::new();
    hasher.update(STATUSLINE_FP_DOMAIN_TAG);
    let mut found_any = false;
    let mut first_err: Option<String> = None;
    let mut saw_valid_file = false;
    let mut chosen: Option<ClaudeStatuslineCache> = None;

    for path in statusline_cache_paths(fs, home) {
        match fs.read_regular_bytes_bounded(&path, MAX_STATUSLINE_CACHE_FILE_BYTES) {
            Ok((bytes, truncated)) => {
                found_any = true;
                hasher.update(if truncated {
                    b"trunc:".as_slice()
                } else {
                    b"ok:".as_slice()
                });
                hasher.update(bytes.len().to_be_bytes());
                hasher.update(&bytes);
                if parse_snapshot && chosen.is_none() {
                    match try_parse_statusline_bytes(
                        &bytes,
                        truncated,
                        now_secs,
                        &mut saw_valid_file,
                    ) {
                        Ok(Some(sl)) => chosen = Some(sl),
                        Err(err) if !saw_valid_file && first_err.is_none() => first_err = Some(err),
                        Ok(None) | Err(_) => {}
                    }
                }
            }
            Err(FsError::NotFound(_)) => hasher.update(b"missing"),
            Err(err) => {
                found_any = true;
                hasher.update(b"err");
                if parse_snapshot && chosen.is_none() && !saw_valid_file && first_err.is_none() {
                    first_err = Some(err.to_string());
                }
            }
        }
        hasher.update(b";");
    }

    let fp = found_any.then(|| {
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(STATUSLINE_FP_PREFIX.len() + 64);
        hex.push_str(STATUSLINE_FP_PREFIX);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    });
    let result = chosen.map_or_else(|| first_err.map_or(Ok(None), Err), |sl| Ok(Some(sl)));
    (result, fp)
}

/// Computes a versioned content fingerprint over local `claude-statusline.json` candidates so
/// dashboard publication and cache validation reject superseded Claude readings (including
/// same-second hook updates).
#[must_use]
pub(crate) fn statusline_state_fingerprint(fs: &dyn FileSystem) -> Option<String> {
    read_statusline_candidates_and_fingerprint(fs, fs.home_dir(), 0, false).1
}

#[cfg(test)]
fn load_statusline_cache(
    fs: &dyn FileSystem,
    home: &str,
    now_secs: u64,
) -> Result<Option<ClaudeStatuslineCache>, String> {
    read_statusline_candidates_and_fingerprint(fs, Some(home), now_secs, true).0
}

#[derive(Debug, Deserialize)]
struct ClaudeCredentialsFile {
    #[serde(default, rename = "claudeAiOauth")]
    claude_ai_oauth: Option<ClaudeAiOauth>,
}

#[derive(Debug, Deserialize)]
struct ClaudeAiOauth {
    #[serde(default, rename = "accessToken")]
    access_token: Option<String>,
    #[serde(default, rename = "expiresAt")]
    expires_at: Option<u64>,
    #[serde(default, rename = "subscriptionType")]
    subscription_type: Option<String>,
    #[serde(default, rename = "rateLimitTier")]
    rate_limit_tier: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ClaudeOauthUsageResponse {
    #[serde(default)]
    five_hour: Option<ClaudeOauthUsageWindow>,
    #[serde(default)]
    seven_day: Option<ClaudeOauthUsageWindow>,
    #[serde(default)]
    seven_day_sonnet: Option<ClaudeOauthUsageWindow>,
    #[serde(default)]
    seven_day_opus: Option<ClaudeOauthUsageWindow>,
    #[serde(default)]
    cedar_ember: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ClaudeOauthUsageWindow {
    #[serde(default)]
    utilization: Option<f64>,
    #[serde(default)]
    utilization_precise: Option<f64>,
    #[serde(default)]
    resets_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClaudeOauthUsageCache {
    observed_at: u64,
    #[serde(default)]
    cred_fingerprint: Option<String>,
    plan_label: String,
    windows: Vec<ClaudeOauthCachedWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reset_tokens: Option<ResetTokensSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClaudeOauthCachedWindow {
    kind: WindowKind,
    #[serde(default)]
    pool_label: Option<String>,
    used_percentage: f64,
    #[serde(default)]
    resets_at: Option<u64>,
    window_secs: u64,
}

type ClaudeOauthBackoff = ApiBackoffState;

enum KeychainMetaOutcome {
    Found { cred_fingerprint: Option<String> },
    NotFound,
    Unavailable,
}

enum KeychainReadOutcome {
    Found(String),
    NotFound,
    InteractionNotAllowed,
    DeniedOrFailed,
}

enum OauthFetchOutcome {
    Success(ClaudeOauthUsageCache),
    NoCredentials,
    InteractionNotAllowed,
    Backoff { secs: u64, reason: &'static str },
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_hex_utf8(raw: &str) -> Option<String> {
    let stripped = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))
        .unwrap_or_else(|| raw.trim());
    let compact: Vec<u8> = stripped
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let (pairs, rem) = compact.as_chunks::<2>();
    if pairs.is_empty() || !rem.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    String::from_utf8(out).ok()
}

fn decode_claude_credentials_payload(raw: &str) -> Option<ClaudeAiOauth> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = if trimmed.starts_with('{') {
        serde_json::from_str::<ClaudeCredentialsFile>(trimmed).ok()
    } else {
        decode_hex_utf8(trimmed)
            .and_then(|decoded| serde_json::from_str::<ClaudeCredentialsFile>(&decoded).ok())
    };
    parsed.and_then(|file| file.claude_ai_oauth)
}

fn is_valid_oauth_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_OAUTH_TOKEN_BYTES
        && token
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
}

const fn normalize_expires_at_secs(raw: u64) -> u64 {
    if raw >= 100_000_000_000 {
        raw / 1_000
    } else {
        raw
    }
}

fn map_claude_oauth_plan_label(
    subscription_type: Option<&str>,
    rate_limit_tier: Option<&str>,
) -> String {
    crate::cache::map_claude_plan_label(subscription_type, rate_limit_tier).to_owned()
}

fn push_oauth_window(
    out: &mut Vec<ClaudeOauthCachedWindow>,
    raw: Option<&ClaudeOauthUsageWindow>,
    kind: WindowKind,
    pool_label: Option<&str>,
    duration: WindowDuration,
) {
    let Some(metric) = raw else {
        return;
    };
    let used_pct = metric
        .utilization_precise
        .filter(|v| v.is_finite() && *v >= 0.0)
        .or_else(|| metric.utilization.filter(|v| v.is_finite() && *v >= 0.0));
    let Some(used_percentage) = used_pct else {
        return;
    };
    let resets_at = metric
        .resets_at
        .as_deref()
        .and_then(|iso| parse_rfc3339_unix(iso.trim()));
    out.push(ClaudeOauthCachedWindow {
        kind,
        pool_label: pool_label.map(str::to_owned),
        used_percentage: used_percentage.clamp(0.0, 100.0),
        resets_at,
        window_secs: duration.as_secs(),
    });
}

fn parse_oauth_usage_response(
    body: &str,
    plan_label: String,
    cred_fingerprint: Option<String>,
    now_secs: u64,
) -> Option<ClaudeOauthUsageCache> {
    let parsed: ClaudeOauthUsageResponse = serde_json::from_str(body).ok()?;
    let mut windows = Vec::new();
    push_oauth_window(
        &mut windows,
        parsed.five_hour.as_ref(),
        WindowKind::Rolling5h,
        None,
        WindowDuration::ROLLING_5H,
    );
    push_oauth_window(
        &mut windows,
        parsed.seven_day.as_ref(),
        WindowKind::Weekly7d,
        None,
        WindowDuration::WEEKLY_7D,
    );
    push_oauth_window(
        &mut windows,
        parsed.seven_day_sonnet.as_ref(),
        WindowKind::Weekly7d,
        Some("Sonnet"),
        WindowDuration::WEEKLY_7D,
    );
    push_oauth_window(
        &mut windows,
        parsed.seven_day_opus.as_ref(),
        WindowKind::Weekly7d,
        Some("Opus"),
        WindowDuration::WEEKLY_7D,
    );
    if windows.is_empty() {
        return None;
    }
    let reset_tokens = parsed
        .cedar_ember
        .as_ref()
        .and_then(|ce| crate::cache::parse_claude_cedar_ember_value(ce, now_secs));
    Some(ClaudeOauthUsageCache {
        observed_at: now_secs,
        cred_fingerprint,
        plan_label,
        windows,
        reset_tokens,
    })
}

fn cache_window_is_live(w: &ClaudeOauthCachedWindow, now_secs: u64) -> bool {
    w.resets_at.is_none_or(|ts| ts > now_secs)
}

fn load_oauth_usage_cache(
    fs: &dyn FileSystem,
    home: &str,
    now_secs: u64,
    max_age_secs: u64,
    current_fingerprint: Option<&str>,
    require_all_windows_live: bool,
) -> Option<ClaudeOauthUsageCache> {
    // Require a concrete non-empty generation fingerprint so unavailable metadata (`None`)
    // never matches another unkeyed cache entry across account changes.
    let expected = current_fingerprint?;
    for path in pace_cache_candidates(fs, home, "claude-oauth-usage.json") {
        let Ok((bytes, false)) = fs.read_regular_bytes_bounded(&path, MAX_OAUTH_CACHE_FILE_BYTES)
        else {
            continue;
        };
        let Ok(raw) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<ClaudeOauthUsageCache>(raw) else {
            continue;
        };
        if parsed.cred_fingerprint.as_deref() != Some(expected) {
            continue;
        }
        let windows_eligible = if require_all_windows_live {
            parsed
                .windows
                .iter()
                .all(|w| cache_window_is_live(w, now_secs))
        } else {
            parsed
                .windows
                .iter()
                .any(|w| cache_window_is_live(w, now_secs))
        };
        if parsed.observed_at > 0
            && parsed.observed_at <= now_secs.saturating_add(300)
            && now_secs.saturating_sub(parsed.observed_at) <= max_age_secs
            && !parsed.windows.is_empty()
            && windows_eligible
        {
            return Some(parsed);
        }
    }
    None
}

fn is_credential_sensitive_backoff(reason: &str) -> bool {
    matches!(reason, "keychain_denied" | "unauthorized" | "token_expired")
}

fn load_active_oauth_backoff(
    fs: &dyn FileSystem,
    home: &str,
    now_secs: u64,
    current_fingerprint: Option<&str>,
) -> Option<ClaudeOauthBackoff> {
    // Only credential-sensitive backoffs invalidate when credential generation changes;
    // rate-limit (429), missing-curl, and transient network backoffs stay active until expiry.
    load_active_backoff(
        fs,
        home,
        "claude-oauth-backoff.json",
        now_secs,
        current_fingerprint,
        is_credential_sensitive_backoff,
    )
}

#[cfg(test)]
thread_local! {
    static TEST_ON_LOCK_WOULD_BLOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn notify_test_lock_would_block() {
    TEST_ON_LOCK_WOULD_BLOCK.with(|slot| {
        if let Some(cb) = slot.borrow_mut().take() {
            cb();
        }
    });
}

fn acquire_oauth_refresh_lock(cache_root: &Path) -> Option<fs::File> {
    let dir = crate::budgets::ensure_real_subdirs(cache_root, &["pace"]).ok()?;
    let lock_path = dir.join("claude-oauth.lock");
    let file = crate::fs_adapter::open_lock_file_nofollow(&lock_path).ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(OAUTH_LOCK_WAIT_MS);
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(fs::TryLockError::WouldBlock) => {
                #[cfg(test)]
                notify_test_lock_would_block();
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(OAUTH_LOCK_POLL_MS));
            }
            Err(fs::TryLockError::Error(_)) => return None,
        }
    }
}

fn clear_oauth_backoff_if_older(cache_root: &Path, fetch_started_at: u64, now_secs: u64) {
    clear_backoff_if_older(
        cache_root,
        "claude-oauth-backoff.json",
        fetch_started_at,
        now_secs,
    );
}

fn parse_keychain_mdat_unix(stdout: &str) -> Option<u64> {
    let line = stdout.lines().find(|l| l.contains("\"mdat\""))?;
    let (_, after_eq) = line.split_once('=')?;
    let start_quote = after_eq.find('"')?;
    let rest = &after_eq[start_quote + 1..];
    let end_quote = rest.find('"')?;
    let raw = rest[..end_quote].trim();
    // macOS `security` renders timedate attributes as `YYYYMMDDHHMMSSZ\000`.
    let compact = raw.split('\\').next().unwrap_or(raw).trim();
    if compact.len() < 15 || !compact.as_bytes()[..14].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let iso = format!(
        "{}-{}-{}T{}:{}:{}Z",
        &compact[0..4],
        &compact[4..6],
        &compact[6..8],
        &compact[8..10],
        &compact[10..12],
        &compact[12..14],
    );
    parse_rfc3339_unix(&iso)
}

fn keychain_metadata_fingerprint(stdout: &str) -> Option<String> {
    let mdat = parse_keychain_mdat_unix(stdout)?;
    let mut normalized = format!("mdat={mdat}\n");
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("\"acct\"") || trimmed.starts_with("\"cdat\"") {
            normalized.push_str(trimmed);
            normalized.push('\n');
        }
    }
    Some(hash_cred_generation("keychain", normalized.as_bytes()))
}

fn read_macos_claude_keychain_metadata(cmd: &dyn CommandRunner) -> KeychainMetaOutcome {
    // Querying without `-w` reads public metadata (`mdat`, `cdat`, `acct`) only — never prompts.
    match cmd.run(
        "security",
        &["find-generic-password", "-s", CLAUDE_KEYCHAIN_SERVICE],
        KEYCHAIN_METADATA_TIMEOUT_MS,
    ) {
        Ok(out) if out.exit_code == 0 => KeychainMetaOutcome::Found {
            cred_fingerprint: keychain_metadata_fingerprint(&out.stdout),
        },
        Ok(out) if out.exit_code == 44 => KeychainMetaOutcome::NotFound,
        Ok(out)
            if out
                .stderr
                .to_ascii_lowercase()
                .contains("could not be found") =>
        {
            KeychainMetaOutcome::NotFound
        }
        Err(CommandError::NotFound(_)) => KeychainMetaOutcome::NotFound,
        Ok(_) | Err(CommandError::TimedOut { .. } | CommandError::ExecutionFailed { .. }) => {
            KeychainMetaOutcome::Unavailable
        }
    }
}

fn read_macos_claude_keychain(cmd: &dyn CommandRunner) -> KeychainReadOutcome {
    match cmd.run(
        "security",
        &["find-generic-password", "-s", CLAUDE_KEYCHAIN_SERVICE, "-w"],
        KEYCHAIN_TIMEOUT_MS,
    ) {
        Ok(out) if out.exit_code == 0 => KeychainReadOutcome::Found(out.stdout),
        Ok(out) if out.exit_code == 44 => KeychainReadOutcome::NotFound,
        Ok(out)
            if out
                .stderr
                .to_ascii_lowercase()
                .contains("could not be found") =>
        {
            KeychainReadOutcome::NotFound
        }
        Ok(out)
            if out.exit_code == 36
                || out
                    .stderr
                    .to_ascii_lowercase()
                    .contains("interaction is not allowed") =>
        {
            KeychainReadOutcome::InteractionNotAllowed
        }
        Ok(_) | Err(CommandError::TimedOut { .. } | CommandError::ExecutionFailed { .. }) => {
            KeychainReadOutcome::DeniedOrFailed
        }
        Err(CommandError::NotFound(_)) => KeychainReadOutcome::NotFound,
    }
}

enum LoadedOauthCreds {
    Ready {
        oauth: ClaudeAiOauth,
        cred_fingerprint: Option<String>,
    },
    Outcome(OauthFetchOutcome),
}

fn load_claude_oauth_credentials(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    claude_dir: &str,
    keychain_fingerprint: Option<String>,
    allow_macos_keychain: bool,
) -> LoadedOauthCreds {
    let cred_path = join_path(claude_dir, &[".credentials.json"]);
    match fs.read_regular_bytes_bounded(&cred_path, MAX_CREDENTIALS_FILE_BYTES) {
        Ok((bytes, false)) if !bytes.is_empty() => {
            // Derive file fingerprint and request credentials from the exact same bounded read
            // so an A -> B -> A file swap can never bind B's usage response to A's fingerprint.
            let file_fp = Some(hash_cred_generation("file", &bytes));
            std::str::from_utf8(&bytes)
                .ok()
                .and_then(decode_claude_credentials_payload)
                .map_or(
                    LoadedOauthCreds::Outcome(OauthFetchOutcome::NoCredentials),
                    |oauth| LoadedOauthCreds::Ready {
                        oauth,
                        cred_fingerprint: file_fp,
                    },
                )
        }
        Err(FsError::NotFound(_)) if allow_macos_keychain => {
            match read_macos_claude_keychain(cmd) {
                KeychainReadOutcome::Found(raw) => decode_claude_credentials_payload(&raw).map_or(
                    LoadedOauthCreds::Outcome(OauthFetchOutcome::NoCredentials),
                    |oauth| LoadedOauthCreds::Ready {
                        oauth,
                        cred_fingerprint: keychain_fingerprint,
                    },
                ),
                KeychainReadOutcome::NotFound => {
                    LoadedOauthCreds::Outcome(OauthFetchOutcome::NoCredentials)
                }
                KeychainReadOutcome::InteractionNotAllowed => {
                    LoadedOauthCreds::Outcome(OauthFetchOutcome::InteractionNotAllowed)
                }
                KeychainReadOutcome::DeniedOrFailed => {
                    LoadedOauthCreds::Outcome(OauthFetchOutcome::Backoff {
                        secs: OAUTH_KEYCHAIN_DENIED_BACKOFF_SECS,
                        reason: "keychain_denied",
                    })
                }
            }
        }
        Ok(_) | Err(_) => LoadedOauthCreds::Outcome(OauthFetchOutcome::NoCredentials),
    }
}

fn classify_oauth_status_response(
    http_status: u16,
    body: &str,
    plan_label: String,
    cred_fingerprint: Option<String>,
    now_secs: u64,
) -> OauthFetchOutcome {
    match http_status {
        200 => parse_oauth_usage_response(body, plan_label, cred_fingerprint, now_secs).map_or(
            OauthFetchOutcome::Backoff {
                secs: OAUTH_TRANSIENT_BACKOFF_SECS,
                reason: "parse_error",
            },
            OauthFetchOutcome::Success,
        ),
        401 | 403 => OauthFetchOutcome::Backoff {
            secs: OAUTH_AUTH_BACKOFF_SECS,
            reason: "unauthorized",
        },
        429 => OauthFetchOutcome::Backoff {
            secs: OAUTH_RATE_LIMIT_BACKOFF_SECS,
            reason: "rate_limited",
        },
        _ => OauthFetchOutcome::Backoff {
            secs: OAUTH_TRANSIENT_BACKOFF_SECS,
            reason: "http_error",
        },
    }
}

fn fetch_claude_oauth_usage(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    claude_dir: &str,
    keychain_fingerprint: Option<String>,
    clock: &dyn Clock,
    allow_macos_keychain: bool,
) -> (OauthFetchOutcome, Option<String>) {
    let (oauth, cred_fingerprint) = match load_claude_oauth_credentials(
        fs,
        cmd,
        claude_dir,
        keychain_fingerprint.clone(),
        allow_macos_keychain,
    ) {
        LoadedOauthCreds::Ready {
            oauth,
            cred_fingerprint,
        } => (oauth, cred_fingerprint),
        LoadedOauthCreds::Outcome(outcome) => return (outcome, keychain_fingerprint),
    };
    let Some(token) = oauth.access_token.as_deref() else {
        return (OauthFetchOutcome::NoCredentials, cred_fingerprint);
    };
    if let Some(exp) = oauth.expires_at
        && exp > 0
        && normalize_expires_at_secs(exp) <= clock.now_unix_secs()
    {
        return (
            OauthFetchOutcome::Backoff {
                secs: OAUTH_AUTH_BACKOFF_SECS,
                reason: "token_expired",
            },
            cred_fingerprint,
        );
    }
    if !is_valid_oauth_token(token) {
        return (OauthFetchOutcome::NoCredentials, cred_fingerprint);
    }
    let plan_label = map_claude_oauth_plan_label(
        oauth.subscription_type.as_deref(),
        oauth.rate_limit_tier.as_deref(),
    );
    let auth_header = format!("Bearer {token}");
    let (http_status, body) = match curl_get_json_with_headers(
        cmd,
        CLAUDE_OAUTH_USAGE_URL,
        &[
            ("Authorization", &auth_header),
            ("Accept", "application/json"),
            ("anthropic-beta", CLAUDE_OAUTH_BETA_HEADER),
            ("User-Agent", CLAUDE_OAUTH_USER_AGENT),
        ],
        OAUTH_CURL_TIMEOUT_MS,
        DEFAULT_CURL_MAX_BYTES,
    ) {
        Ok(res) => res,
        Err(CurlHttpError::CurlNotFound) => {
            return (
                OauthFetchOutcome::Backoff {
                    secs: OAUTH_MISSING_CURL_BACKOFF_SECS,
                    reason: "curl_not_found",
                },
                cred_fingerprint,
            );
        }
        Err(CurlHttpError::InvalidOutput) => {
            return (
                OauthFetchOutcome::Backoff {
                    secs: OAUTH_TRANSIENT_BACKOFF_SECS,
                    reason: "invalid_http_output",
                },
                cred_fingerprint,
            );
        }
        Err(CurlHttpError::InvalidUrl | CurlHttpError::InvalidHeader) => {
            return (OauthFetchOutcome::NoCredentials, cred_fingerprint);
        }
        Err(CurlHttpError::NetworkError) => {
            return (
                OauthFetchOutcome::Backoff {
                    secs: OAUTH_TRANSIENT_BACKOFF_SECS,
                    reason: "network_error",
                },
                cred_fingerprint,
            );
        }
    };

    let completed_at = clock.now_unix_secs();
    let outcome = classify_oauth_status_response(
        http_status,
        &body,
        plan_label,
        cred_fingerprint.clone(),
        completed_at,
    );
    (outcome, cred_fingerprint)
}

fn build_oauth_snapshot(
    cached: &ClaudeOauthUsageCache,
    source_health: SourceHealth,
    detected_path: Option<String>,
    now_secs: u64,
    sparkline: Vec<u8>,
    attribution: Option<AttributionSummary>,
) -> Option<ProviderSnapshot> {
    let mut windows = Vec::with_capacity(cached.windows.len());
    let mut dropped_expired = 0usize;
    for w in &cached.windows {
        let duration = WindowDuration::new(w.window_secs).unwrap_or(match w.kind {
            WindowKind::Rolling5h => WindowDuration::ROLLING_5H,
            WindowKind::Weekly7d => WindowDuration::WEEKLY_7D,
            WindowKind::DailyApi => WindowDuration::DAILY_24H,
            WindowKind::Monthly | WindowKind::Balance => WindowDuration::MONTHLY_30D,
        });
        let pool_label = w
            .pool_label
            .as_deref()
            .and_then(|s| NonEmptyLabel::new(s).ok());
        if let Some(resets_at) = w.resets_at
            && resets_at <= now_secs
        {
            // Discard windows whose reset has already passed rather than fabricating 0% usage.
            dropped_expired += 1;
            continue;
        }
        let used = Ratio::clamped(w.used_percentage / 100.0).unwrap_or(Ratio::ZERO);
        let elapsed = w
            .resets_at
            .and_then(|ts| elapsed_from_reset(ts, duration, now_secs));
        windows.push(
            make_quota_window(
                w.kind,
                pool_label,
                used,
                elapsed,
                duration,
                Some(cached.observed_at),
                None,
                None,
            )
            .with_resets_at(w.resets_at.filter(|&ts| elapsed.is_some() && ts > now_secs)),
        );
    }
    if windows.is_empty() {
        return None;
    }
    let plan_label = NonEmptyLabel::new(&cached.plan_label)
        .unwrap_or_else(|_| static_label(ProviderId::ClaudePro.display_name()));
    let last_attempt = (dropped_expired > 0).then(|| {
        make_stale_attempt(
            now_secs,
            "Shorter window reset since last Claude OAuth sync",
        )
    });
    Some(ProviderSnapshot {
        id: ProviderId::ClaudePro,
        display_name: static_label(ProviderId::ClaudePro.display_name()),
        short_code: static_label(ProviderId::ClaudePro.short_code()),
        account_label: None,
        account_active: None,
        source_health,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline,
            allowance_history: Vec::new(),
            top_attribution: attribution,
        },
        last_attempt,
        reset_tokens: cached
            .reset_tokens
            .clone()
            .filter(|rt| rt.is_active_at(now_secs)),
        quota_model: None,
        credit_balances: Vec::new(),
    })
}

fn build_statusline_snapshot(
    sl: &ClaudeStatuslineCache,
    source_health: SourceHealth,
    detected_path: Option<String>,
    now_secs: u64,
    sparkline: Vec<u8>,
    attribution: Option<AttributionSummary>,
) -> Option<ProviderSnapshot> {
    let limits = sl.rate_limits.as_ref()?;
    let mut windows = Vec::new();
    let mut dropped_expired = 0usize;
    if let Some(w5) = &limits.five_hour {
        match statusline_window(
            w5,
            WindowKind::Rolling5h,
            WindowDuration::ROLLING_5H,
            w5.observed_at.unwrap_or(sl.observed_at),
            now_secs,
        ) {
            Some(win) => windows.push(win),
            None => dropped_expired += 1,
        }
    }
    if let Some(w7) = &limits.seven_day {
        match statusline_window(
            w7,
            WindowKind::Weekly7d,
            WindowDuration::WEEKLY_7D,
            w7.observed_at.unwrap_or(sl.observed_at),
            now_secs,
        ) {
            Some(win) => windows.push(win),
            None => dropped_expired += 1,
        }
    }
    if windows.is_empty() {
        return None;
    }
    let last_attempt = (dropped_expired > 0).then(|| {
        make_stale_attempt(
            now_secs,
            "Shorter window reset since last Claude statusline update",
        )
    });
    Some(ProviderSnapshot {
        id: ProviderId::ClaudePro,
        display_name: static_label(ProviderId::ClaudePro.display_name()),
        short_code: static_label(ProviderId::ClaudePro.short_code()),
        account_label: None,
        account_active: None,
        source_health,
        detected_path,
        state: ProviderState::Active {
            plan_label: static_label(ProviderId::ClaudePro.display_name()),
            windows,
            sparkline,
            allowance_history: Vec::new(),
            top_attribution: attribution,
        },
        last_attempt,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    })
}

/// Probes Claude / Claude Code via local statusline cache, read-only Claude Code OAuth usage,
/// or `usage.json`, enriched with deduped recent JSONL attribution.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    probe_with_cache_and_options(fs, cmd, clock, cache, None, false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OauthRefreshMode {
    /// Normal 5-minute TTL live OAuth refresh when no fresh statusline owns quota meters.
    Live,
    /// Fresh local statusline owns quota meters; refresh OAuth at a slower 15m cadence solely
    /// to keep reset-token availability current without extra network churn.
    BackgroundResetOnly,
    /// Never perform a live OAuth fetch (read-only fingerprint lookup).
    Skip,
}

struct OauthResolveCtx<'a> {
    home: &'a str,
    claude_dir: &'a str,
    claude_exists: bool,
    clock: &'a dyn Clock,
    refresh_mode: OauthRefreshMode,
    persist_cache_root: Option<&'a Path>,
    allow_macos_keychain: bool,
}

struct ResolvedOauthEntry {
    cache: ClaudeOauthUsageCache,
    source_health: SourceHealth,
}

struct OauthResolution {
    entry: Option<ResolvedOauthEntry>,
    missing_curl: bool,
    attempt_failure: Option<RefreshAttempt>,
}

fn oauth_reason_to_attempt(
    reason: &str,
    attempted_at_unix_secs: u64,
    retry_after_unix_secs: Option<u64>,
) -> RefreshAttempt {
    let (kind, detail) = match reason {
        "token_expired" => (
            RefreshAttemptKind::AuthExpired,
            "Claude OAuth token expired — run `claude` locally or sign in",
        ),
        "unauthorized" => (
            RefreshAttemptKind::AuthExpired,
            "Claude OAuth credentials rejected; sign in via `claude` CLI",
        ),
        "keychain_denied" => (
            RefreshAttemptKind::KeychainDenied,
            "macOS Keychain access denied for Claude Code credentials",
        ),
        "interaction_not_allowed" => (
            RefreshAttemptKind::KeychainDenied,
            "macOS Keychain is locked — unlock Keychain or run `claude`",
        ),
        "keychain_unavailable" => (
            RefreshAttemptKind::KeychainDenied,
            "macOS Keychain metadata unavailable for Claude Code credentials",
        ),
        "rate_limited" => (
            RefreshAttemptKind::RateLimited,
            "Anthropic usage API rate-limited — waiting for backoff",
        ),
        "curl_not_found" => (
            RefreshAttemptKind::TransientError,
            "`curl` is unavailable for Claude OAuth usage lookup",
        ),
        _ => (
            RefreshAttemptKind::TransientError,
            "Claude OAuth usage refresh failed transiently",
        ),
    };
    RefreshAttempt {
        kind,
        attempted_at_unix_secs,
        detail: NonEmptyLabel::new(detail).ok(),
        retry_after_unix_secs,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ClaudeSnapshotAuth {
    NonOauth,
    OauthKeyed { fingerprint: String },
    OauthUnkeyed,
}

/// Returns the current Claude OAuth credential generation fingerprint (SHA-256 digest),
/// or `None` when no credentials are available. Never returns token material.
#[must_use]
pub fn current_oauth_fingerprint(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    allow_macos_keychain: bool,
) -> Option<String> {
    let home = fs.home_dir()?;
    let claude_dir = join_path(home, &[".claude"]);
    let claude_exists = fs.is_dir(&claude_dir);
    let zero_clock = pace_core::VirtualClock::new(0);
    let ctx = OauthResolveCtx {
        home,
        claude_dir: &claude_dir,
        claude_exists,
        clock: &zero_clock,
        refresh_mode: OauthRefreshMode::Skip,
        persist_cache_root: None,
        allow_macos_keychain,
    };
    match resolve_credential_generation(fs, cmd, &ctx) {
        CredentialGeneration::Present {
            cred_fingerprint, ..
        } => cred_fingerprint,
        CredentialGeneration::Absent => None,
    }
}

enum CredentialGeneration {
    Present {
        cred_fingerprint: Option<String>,
        can_live_fetch: bool,
    },
    Absent,
}

fn resolve_credential_generation(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    ctx: &OauthResolveCtx<'_>,
) -> CredentialGeneration {
    if !ctx.claude_exists {
        return CredentialGeneration::Absent;
    }
    let cred_path = join_path(ctx.claude_dir, &[".credentials.json"]);
    match fs.read_regular_bytes_bounded(&cred_path, MAX_CREDENTIALS_FILE_BYTES) {
        Ok((bytes, false)) if !bytes.is_empty() => {
            return CredentialGeneration::Present {
                cred_fingerprint: Some(hash_cred_generation("file", &bytes)),
                can_live_fetch: true,
            };
        }
        Err(FsError::NotFound(_)) => {}
        Ok(_) | Err(_) => return CredentialGeneration::Absent,
    }
    if ctx.allow_macos_keychain {
        return match read_macos_claude_keychain_metadata(cmd) {
            KeychainMetaOutcome::Found { cred_fingerprint } => CredentialGeneration::Present {
                cred_fingerprint,
                can_live_fetch: true,
            },
            KeychainMetaOutcome::NotFound => CredentialGeneration::Absent,
            KeychainMetaOutcome::Unavailable => CredentialGeneration::Present {
                cred_fingerprint: None,
                can_live_fetch: false,
            },
        };
    }
    CredentialGeneration::Absent
}

enum LockedRefreshOutcome {
    Resolved(OauthResolution),
    SignedOut,
    FallBackToGrace {
        missing_curl: bool,
        cred_fingerprint: Option<String>,
        attempt_failure: Option<RefreshAttempt>,
    },
}

fn commit_locked_oauth_outcome(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    ctx: &OauthResolveCtx<'_>,
    cred_fingerprint: Option<String>,
    fetch_started_at: u64,
    outcome: OauthFetchOutcome,
) -> LockedRefreshOutcome {
    if matches!(outcome, OauthFetchOutcome::NoCredentials) {
        if let Some(root) = ctx.persist_cache_root {
            let _ = fs::remove_file(root.join("pace").join("claude-oauth-usage.json"));
        }
        return LockedRefreshOutcome::SignedOut;
    }

    // Revalidate credential generation across ALL outcomes (success, backoff, and interaction
    // errors) so mid-flight sign-out or account switches never persist stale backoffs or resurrect
    // the previous account's grace cache.
    let post_fp = match resolve_credential_generation(fs, cmd, ctx) {
        CredentialGeneration::Absent => {
            if let Some(root) = ctx.persist_cache_root {
                let _ = fs::remove_file(root.join("pace").join("claude-oauth-usage.json"));
            }
            return LockedRefreshOutcome::SignedOut;
        }
        CredentialGeneration::Present {
            cred_fingerprint: fp,
            ..
        } => fp,
    };
    let same_concrete_gen = match (cred_fingerprint.as_deref(), post_fp.as_deref()) {
        (Some(before), Some(after)) => before == after,
        _ => false,
    };
    if cred_fingerprint != post_fp {
        return LockedRefreshOutcome::SignedOut;
    }

    let commit_now = ctx.clock.now_unix_secs();
    match outcome {
        OauthFetchOutcome::Success(entry) => {
            if let Some(root) = ctx.persist_cache_root {
                // Persist cache only when a concrete generation fingerprint is available so
                // unavailable metadata never writes an unkeyed cache file.
                if same_concrete_gen {
                    persist_pace_cache_json(root, "claude-oauth-usage.json", &entry);
                }
                clear_oauth_backoff_if_older(root, fetch_started_at, commit_now);
            }
            LockedRefreshOutcome::Resolved(OauthResolution {
                entry: Some(ResolvedOauthEntry {
                    cache: entry,
                    source_health: SourceHealth::LiveLocal,
                }),
                missing_curl: false,
                attempt_failure: None,
            })
        }
        OauthFetchOutcome::Backoff { secs, reason } => {
            let retry_after = commit_now.saturating_add(secs);
            if let Some(root) = ctx.persist_cache_root
                && (!is_credential_sensitive_backoff(reason) || same_concrete_gen)
            {
                let backoff = ClaudeOauthBackoff {
                    retry_after_unix: retry_after,
                    written_at_unix: commit_now,
                    cred_fingerprint: if same_concrete_gen {
                        cred_fingerprint.clone()
                    } else {
                        None
                    },
                    reason: reason.to_owned(),
                };
                persist_pace_cache_json(root, "claude-oauth-backoff.json", &backoff);
            }
            LockedRefreshOutcome::FallBackToGrace {
                missing_curl: reason == "curl_not_found",
                cred_fingerprint: if same_concrete_gen {
                    cred_fingerprint
                } else {
                    None
                },
                attempt_failure: Some(oauth_reason_to_attempt(
                    reason,
                    commit_now,
                    Some(retry_after),
                )),
            }
        }
        OauthFetchOutcome::InteractionNotAllowed => LockedRefreshOutcome::FallBackToGrace {
            missing_curl: false,
            cred_fingerprint: if same_concrete_gen {
                cred_fingerprint
            } else {
                None
            },
            attempt_failure: Some(oauth_reason_to_attempt(
                "interaction_not_allowed",
                commit_now,
                None,
            )),
        },
        OauthFetchOutcome::NoCredentials => LockedRefreshOutcome::SignedOut,
    }
}

fn attempt_locked_oauth_refresh(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    ctx: &OauthResolveCtx<'_>,
) -> LockedRefreshOutcome {
    let _lock = if let Some(root) = ctx.persist_cache_root {
        let Some(guard) = acquire_oauth_refresh_lock(root) else {
            // Revalidate credential generation after lock wait timeout so a sign-out or
            // account switch during contention never resurrects the previous account's cache.
            return match resolve_credential_generation(fs, cmd, ctx) {
                CredentialGeneration::Present {
                    cred_fingerprint, ..
                } => LockedRefreshOutcome::FallBackToGrace {
                    missing_curl: false,
                    cred_fingerprint,
                    attempt_failure: None,
                },
                CredentialGeneration::Absent => LockedRefreshOutcome::SignedOut,
            };
        };
        Some(guard)
    } else {
        None
    };

    // Re-check credential generation, cache, and backoff under the cross-process lock.
    let CredentialGeneration::Present {
        cred_fingerprint,
        can_live_fetch,
    } = resolve_credential_generation(fs, cmd, ctx)
    else {
        if let Some(root) = ctx.persist_cache_root {
            let _ = fs::remove_file(root.join("pace").join("claude-oauth-usage.json"));
        }
        return LockedRefreshOutcome::SignedOut;
    };

    let locked_now = ctx.clock.now_unix_secs();
    let background_reset = ctx.refresh_mode == OauthRefreshMode::BackgroundResetOnly;
    let fresh_ttl = if background_reset {
        OAUTH_STATUSLINE_RESET_TTL_SECS
    } else {
        OAUTH_FRESH_TTL_SECS
    };
    if let Some(fresh) = load_oauth_usage_cache(
        fs,
        ctx.home,
        locked_now,
        fresh_ttl,
        cred_fingerprint.as_deref(),
        !background_reset,
    ) {
        return LockedRefreshOutcome::Resolved(OauthResolution {
            entry: Some(ResolvedOauthEntry {
                cache: fresh,
                source_health: SourceHealth::LiveLocal,
            }),
            missing_curl: false,
            attempt_failure: None,
        });
    }
    if !can_live_fetch {
        return LockedRefreshOutcome::FallBackToGrace {
            missing_curl: false,
            cred_fingerprint,
            attempt_failure: Some(oauth_reason_to_attempt(
                "keychain_unavailable",
                locked_now,
                None,
            )),
        };
    }
    if let Some(backoff) =
        load_active_oauth_backoff(fs, ctx.home, locked_now, cred_fingerprint.as_deref())
    {
        let attempt_failure = Some(oauth_reason_to_attempt(
            &backoff.reason,
            backoff.written_at_unix,
            Some(backoff.retry_after_unix),
        ));
        return LockedRefreshOutcome::FallBackToGrace {
            missing_curl: backoff.reason == "curl_not_found",
            cred_fingerprint,
            attempt_failure,
        };
    }

    let fetch_started_at = locked_now;
    let (outcome, used_fingerprint) = fetch_claude_oauth_usage(
        fs,
        cmd,
        ctx.claude_dir,
        cred_fingerprint,
        ctx.clock,
        ctx.allow_macos_keychain,
    );
    commit_locked_oauth_outcome(fs, cmd, ctx, used_fingerprint, fetch_started_at, outcome)
}

fn resolve_oauth_usage_entry(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    ctx: &OauthResolveCtx<'_>,
    cred_gen: CredentialGeneration,
) -> OauthResolution {
    let CredentialGeneration::Present {
        cred_fingerprint,
        can_live_fetch,
    } = cred_gen
    else {
        if let Some(root) = ctx.persist_cache_root
            && let Some(_lock) = acquire_oauth_refresh_lock(root)
            && matches!(
                resolve_credential_generation(fs, cmd, ctx),
                CredentialGeneration::Absent
            )
        {
            let _ = fs::remove_file(root.join("pace").join("claude-oauth-usage.json"));
        }
        return OauthResolution {
            entry: None,
            missing_curl: false,
            attempt_failure: None,
        };
    };

    let background_reset = ctx.refresh_mode == OauthRefreshMode::BackgroundResetOnly;
    let fresh_ttl = if background_reset {
        OAUTH_STATUSLINE_RESET_TTL_SECS
    } else {
        OAUTH_FRESH_TTL_SECS
    };
    if let Some(fresh) = load_oauth_usage_cache(
        fs,
        ctx.home,
        ctx.clock.now_unix_secs(),
        fresh_ttl,
        cred_fingerprint.as_deref(),
        !background_reset,
    ) {
        return OauthResolution {
            entry: Some(ResolvedOauthEntry {
                cache: fresh,
                source_health: SourceHealth::LiveLocal,
            }),
            missing_curl: false,
            attempt_failure: None,
        };
    }

    let (missing_curl, grace_fingerprint, attempt_failure) =
        if ctx.refresh_mode != OauthRefreshMode::Skip && can_live_fetch {
            match attempt_locked_oauth_refresh(fs, cmd, ctx) {
                LockedRefreshOutcome::Resolved(res) => return res,
                LockedRefreshOutcome::SignedOut => {
                    return OauthResolution {
                        entry: None,
                        missing_curl: false,
                        attempt_failure: None,
                    };
                }
                LockedRefreshOutcome::FallBackToGrace {
                    missing_curl,
                    cred_fingerprint: locked_fp,
                    attempt_failure,
                } => (missing_curl, locked_fp, attempt_failure),
            }
        } else if !can_live_fetch {
            (
                false,
                cred_fingerprint,
                Some(oauth_reason_to_attempt(
                    "keychain_unavailable",
                    ctx.clock.now_unix_secs(),
                    None,
                )),
            )
        } else {
            (false, cred_fingerprint, None)
        };

    let grace = load_oauth_usage_cache(
        fs,
        ctx.home,
        ctx.clock.now_unix_secs(),
        OAUTH_GRACE_TTL_SECS,
        grace_fingerprint.as_deref(),
        false,
    )
    .map(|cache| ResolvedOauthEntry {
        cache,
        source_health: SourceHealth::SnapshotCache,
    });
    OauthResolution {
        entry: grace,
        missing_curl,
        attempt_failure,
    }
}

fn statusline_has_limits(sl: &ClaudeStatuslineCache) -> bool {
    sl.rate_limits
        .as_ref()
        .is_some_and(|l| l.five_hour.is_some() || l.seven_day.is_some())
}

fn statusline_window_survives(m: &ClaudeWindowMetric, observed_at: u64, now_secs: u64) -> bool {
    !m.resets_at
        .is_some_and(|reset| reset <= now_secs && observed_at < reset)
}

fn statusline_min_window_observed_at(sl: &ClaudeStatuslineCache) -> u64 {
    let Some(l) = sl.rate_limits.as_ref() else {
        return sl.observed_at;
    };
    [l.five_hour.as_ref(), l.seven_day.as_ref()]
        .into_iter()
        .flatten()
        .map(|m| m.observed_at.unwrap_or(sl.observed_at))
        .min()
        .unwrap_or(sl.observed_at)
}

fn statusline_all_limits_live(sl: &ClaudeStatuslineCache, now_secs: u64) -> bool {
    sl.rate_limits.as_ref().is_some_and(|l| {
        (l.five_hour.is_some() || l.seven_day.is_some())
            && l.five_hour.as_ref().is_none_or(|m| {
                statusline_window_survives(m, m.observed_at.unwrap_or(sl.observed_at), now_secs)
            })
            && l.seven_day.as_ref().is_none_or(|m| {
                statusline_window_survives(m, m.observed_at.unwrap_or(sl.observed_at), now_secs)
            })
    })
}

fn statusline_has_any_live_limit(sl: &ClaudeStatuslineCache, now_secs: u64) -> bool {
    sl.rate_limits.as_ref().is_some_and(|l| {
        l.five_hour.as_ref().is_some_and(|m| {
            statusline_window_survives(m, m.observed_at.unwrap_or(sl.observed_at), now_secs)
        }) || l.seven_day.as_ref().is_some_and(|m| {
            statusline_window_survives(m, m.observed_at.unwrap_or(sl.observed_at), now_secs)
        })
    })
}

fn clean_fingerprint(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

fn statusline_cred_fingerprint(sl: &ClaudeStatuslineCache) -> Option<&str> {
    clean_fingerprint(sl.cred_fingerprint.as_deref())
}

fn statusline_matches_oauth(sl: &ClaudeStatuslineCache, oauth: &ResolvedOauthEntry) -> bool {
    matches!(
        (
            statusline_cred_fingerprint(sl),
            clean_fingerprint(oauth.cache.cred_fingerprint.as_deref()),
        ),
        (Some(a), Some(b)) if a == b
    )
}

fn statusline_mismatches_fingerprint(sl: &ClaudeStatuslineCache, current_fp: Option<&str>) -> bool {
    matches!(
        (statusline_cred_fingerprint(sl), clean_fingerprint(current_fp)),
        (Some(a), Some(b)) if a != b
    )
}

fn enrich_statusline_with_oauth_metadata(
    mut snap: ProviderSnapshot,
    sl: &ClaudeStatuslineCache,
    oauth_entry: Option<&ResolvedOauthEntry>,
    now_secs: u64,
) -> (ProviderSnapshot, ClaudeSnapshotAuth) {
    let Some(oauth) = oauth_entry.filter(|o| statusline_matches_oauth(sl, o)) else {
        return (snap, ClaudeSnapshotAuth::NonOauth);
    };
    let active_rt = oauth
        .cache
        .reset_tokens
        .clone()
        .filter(|tokens| tokens.is_active_at(now_secs));
    let mut used_oauth = active_rt.is_some();
    if let Some(rt) = active_rt {
        snap = snap.with_reset_tokens(Some(rt));
    }
    let neutral = ProviderId::ClaudePro.display_name();
    if let ProviderState::Active {
        ref mut plan_label, ..
    } = snap.state
        && let Ok(oauth_plan) = NonEmptyLabel::new(&oauth.cache.plan_label)
        && oauth_plan.as_str() != neutral
    {
        *plan_label = oauth_plan;
        used_oauth = true;
    }
    if used_oauth {
        let auth =
            oauth
                .cache
                .cred_fingerprint
                .as_ref()
                .map_or(ClaudeSnapshotAuth::OauthUnkeyed, |fp| {
                    ClaudeSnapshotAuth::OauthKeyed {
                        fingerprint: fp.clone(),
                    }
                });
        return (snap, auth);
    }
    (snap, ClaudeSnapshotAuth::NonOauth)
}

/// Provenance of the primary `ClaudePro` snapshot produced by a local probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaudeStatuslineSource {
    /// Active reading directly built from `claude-statusline.json`.
    Reading,
    /// `Degraded` snapshot directly caused by a `claude-statusline.json` read/parse error.
    Error,
    /// Snapshot came from OAuth, `usage.json` fallback, or `Unconfigured` (not statusline).
    None,
}

/// Output of probing local Claude telemetry together with statusline cache metadata.
pub(crate) struct ClaudeProbeOutput {
    pub(crate) snapshot: ProviderSnapshot,
    pub(crate) auth: ClaudeSnapshotAuth,
    pub(crate) statusline_fp: Option<String>,
    pub(crate) statusline_source: ClaudeStatuslineSource,
}

fn select_live_claude_snapshot(
    fresh_statusline: Option<&ClaudeStatuslineCache>,
    oauth_entry: Option<&ResolvedOauthEntry>,
    statusline: Option<&ClaudeStatuslineCache>,
    detected_path: Option<String>,
    now_secs: u64,
    sparkline: Vec<u8>,
    attribution: Option<AttributionSummary>,
) -> Option<(ProviderSnapshot, ClaudeSnapshotAuth, ClaudeStatuslineSource)> {
    if let Some(sl) = fresh_statusline
        && let Some(snap) = build_statusline_snapshot(
            sl,
            SourceHealth::LiveLocal,
            detected_path.clone(),
            now_secs,
            sparkline.clone(),
            attribution.clone(),
        )
    {
        let (enriched, auth) =
            enrich_statusline_with_oauth_metadata(snap, sl, oauth_entry, now_secs);
        return Some((enriched, auth, ClaudeStatuslineSource::Reading));
    }

    let valid_statusline = statusline.filter(|sl| {
        statusline_has_limits(sl)
            && !oauth_entry.is_some_and(|oauth| {
                statusline_mismatches_fingerprint(sl, oauth.cache.cred_fingerprint.as_deref())
            })
    });
    let prefer_statusline_over_oauth = match (oauth_entry, valid_statusline) {
        (Some(oauth), Some(sl)) => statusline_min_window_observed_at(sl) > oauth.cache.observed_at,
        (None, Some(_)) => true,
        _ => false,
    };

    if prefer_statusline_over_oauth
        && let Some(sl) = valid_statusline
        && let Some(snap) = build_statusline_snapshot(
            sl,
            SourceHealth::SnapshotCache,
            detected_path.clone(),
            now_secs,
            sparkline.clone(),
            attribution.clone(),
        )
    {
        let (enriched, auth) =
            enrich_statusline_with_oauth_metadata(snap, sl, oauth_entry, now_secs);
        return Some((enriched, auth, ClaudeStatuslineSource::Reading));
    }
    if let Some(oauth) = oauth_entry
        && let Some(snap) = build_oauth_snapshot(
            &oauth.cache,
            oauth.source_health,
            detected_path.clone(),
            now_secs,
            sparkline.clone(),
            attribution.clone(),
        )
    {
        let auth =
            oauth
                .cache
                .cred_fingerprint
                .as_ref()
                .map_or(ClaudeSnapshotAuth::OauthUnkeyed, |fp| {
                    ClaudeSnapshotAuth::OauthKeyed {
                        fingerprint: fp.clone(),
                    }
                });
        return Some((snap, auth, ClaudeStatuslineSource::None));
    }
    valid_statusline.and_then(|sl| {
        let snap = build_statusline_snapshot(
            sl,
            SourceHealth::SnapshotCache,
            detected_path,
            now_secs,
            sparkline,
            attribution,
        )?;
        let (enriched, auth) =
            enrich_statusline_with_oauth_metadata(snap, sl, oauth_entry, now_secs);
        Some((enriched, auth, ClaudeStatuslineSource::Reading))
    })
}

/// Probes Claude with optional real-disk OAuth cache persistence and macOS Keychain lookup.
#[must_use]
pub fn probe_with_cache_and_options(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
    persist_cache_root: Option<&Path>,
    allow_macos_keychain: bool,
) -> ProviderSnapshot {
    probe_with_auth_and_options(
        fs,
        cmd,
        clock,
        cache,
        persist_cache_root,
        allow_macos_keychain,
    )
    .0
}

fn oauth_refresh_mode_for_statusline(fresh: Option<&ClaudeStatuslineCache>) -> OauthRefreshMode {
    fresh.map_or(OauthRefreshMode::Live, |sl| {
        if statusline_cred_fingerprint(sl).is_some() {
            OauthRefreshMode::BackgroundResetOnly
        } else {
            OauthRefreshMode::Skip
        }
    })
}

fn filter_statusline_for_gen(
    statusline: Option<ClaudeStatuslineCache>,
    cred_gen: &CredentialGeneration,
) -> Option<ClaudeStatuslineCache> {
    let current_fp = match cred_gen {
        CredentialGeneration::Present {
            cred_fingerprint, ..
        } => cred_fingerprint.as_deref(),
        CredentialGeneration::Absent => None,
    };
    statusline.filter(|sl| !statusline_mismatches_fingerprint(sl, current_fp))
}

struct ClaudeFinalizeCtx<'a> {
    fs: &'a dyn FileSystem,
    clock: &'a dyn Clock,
    cache: &'a CacheLoad,
    claude_dir: &'a str,
    claude_exists: bool,
    detected_path: Option<String>,
    statusline: Option<&'a ClaudeStatuslineCache>,
    fresh_statusline: Option<&'a ClaudeStatuslineCache>,
    post_now_secs: u64,
}

fn finalize_claude_probe_snapshot(
    ctx: ClaudeFinalizeCtx<'_>,
    oauth_res: OauthResolution,
) -> (ProviderSnapshot, ClaudeSnapshotAuth, ClaudeStatuslineSource) {
    let has_live_source = oauth_res.entry.is_some()
        || ctx
            .statusline
            .is_some_and(|sl| statusline_has_any_live_limit(sl, ctx.post_now_secs));
    let statusline_all_expired = ctx.statusline.is_some_and(|sl| {
        statusline_has_limits(sl) && !statusline_has_any_live_limit(sl, ctx.post_now_secs)
    });
    let (attribution, sparkline) = if ctx.claude_exists && has_live_source {
        parse_claude_attribution(ctx.fs, ctx.claude_dir, ctx.post_now_secs)
    } else {
        (None, Vec::new())
    };
    if let Some((mut snap, auth, source)) = select_live_claude_snapshot(
        ctx.fresh_statusline,
        oauth_res.entry.as_ref(),
        ctx.statusline,
        ctx.detected_path.clone(),
        ctx.post_now_secs,
        sparkline,
        attribution,
    ) {
        if snap.source_health == SourceHealth::SnapshotCache && oauth_res.attempt_failure.is_some()
        {
            snap.last_attempt = oauth_res.attempt_failure;
        }
        return (snap, auth, source);
    }
    if let Some(mut cached) = resolve_cache_fallback(
        ProviderId::ClaudePro,
        ctx.cache,
        ctx.detected_path.as_deref(),
        ctx.clock,
    ) {
        if oauth_res.attempt_failure.is_some() {
            cached.last_attempt = oauth_res.attempt_failure;
        }
        return (
            cached,
            ClaudeSnapshotAuth::NonOauth,
            ClaudeStatuslineSource::None,
        );
    }
    (
        unconfigured_claude_snapshot(
            ctx.claude_exists,
            oauth_res,
            ctx.detected_path,
            statusline_all_expired,
            ctx.post_now_secs,
        ),
        ClaudeSnapshotAuth::NonOauth,
        ClaudeStatuslineSource::None,
    )
}

pub(crate) fn probe_with_auth_statusline_and_options(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
    persist_cache_root: Option<&Path>,
    allow_macos_keychain: bool,
) -> ClaudeProbeOutput {
    let Some(home) = fs.home_dir() else {
        return ClaudeProbeOutput {
            snapshot: make_unconfigured(
                ProviderId::ClaudePro,
                SourceHealth::Missing,
                None,
                "No HOME directory available",
            ),
            auth: ClaudeSnapshotAuth::NonOauth,
            statusline_fp: None,
            statusline_source: ClaudeStatuslineSource::None,
        };
    };

    let claude_dir = join_path(home, &[".claude"]);
    let claude_exists = fs.is_dir(&claude_dir);
    let detected_path = claude_exists.then(|| claude_dir.clone());
    let now_secs = clock.now_unix_secs();

    let (statusline_res, statusline_fp) =
        read_statusline_candidates_and_fingerprint(fs, Some(home), now_secs, true);
    let statusline = match statusline_res {
        Ok(sl) => sl,
        Err(err) => {
            return ClaudeProbeOutput {
                snapshot: make_degraded(ProviderId::ClaudePro, detected_path, &err),
                auth: ClaudeSnapshotAuth::NonOauth,
                statusline_fp,
                statusline_source: ClaudeStatuslineSource::Error,
            };
        }
    };
    let gen_ctx = OauthResolveCtx {
        home,
        claude_dir: &claude_dir,
        claude_exists,
        clock,
        refresh_mode: OauthRefreshMode::Skip,
        persist_cache_root,
        allow_macos_keychain,
    };
    let cred_gen = resolve_credential_generation(fs, cmd, &gen_ctx);
    let statusline = filter_statusline_for_gen(statusline, &cred_gen);
    let fresh_statusline = statusline.as_ref().filter(|sl| {
        statusline_all_limits_live(sl, now_secs)
            && now_secs.saturating_sub(statusline_min_window_observed_at(sl))
                <= STATUSLINE_LIVE_PREFER_SECS
    });
    let refresh_mode = oauth_refresh_mode_for_statusline(fresh_statusline);
    let oauth_res = resolve_oauth_usage_entry(
        fs,
        cmd,
        &OauthResolveCtx {
            refresh_mode,
            ..gen_ctx
        },
        cred_gen,
    );
    // Re-read wall clock after potentially slow OAuth fetch so countdowns match post-request time.
    let post_now_secs = clock.now_unix_secs();
    let (snapshot, auth, statusline_source) = finalize_claude_probe_snapshot(
        ClaudeFinalizeCtx {
            fs,
            clock,
            cache,
            claude_dir: &claude_dir,
            claude_exists,
            detected_path,
            statusline: statusline.as_ref(),
            fresh_statusline,
            post_now_secs,
        },
        oauth_res,
    );
    ClaudeProbeOutput {
        snapshot,
        auth,
        statusline_fp,
        statusline_source,
    }
}

pub(crate) fn probe_with_auth_and_options(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
    persist_cache_root: Option<&Path>,
    allow_macos_keychain: bool,
) -> (ProviderSnapshot, ClaudeSnapshotAuth) {
    let out = probe_with_auth_statusline_and_options(
        fs,
        cmd,
        clock,
        cache,
        persist_cache_root,
        allow_macos_keychain,
    );
    (out.snapshot, out.auth)
}

fn unconfigured_claude_snapshot(
    claude_exists: bool,
    oauth_res: OauthResolution,
    detected_path: Option<String>,
    statusline_all_expired: bool,
    post_now_secs: u64,
) -> ProviderSnapshot {
    if claude_exists {
        let attempt_failure = oauth_res.attempt_failure.or_else(|| {
            statusline_all_expired.then(|| {
                make_stale_attempt(
                    post_now_secs,
                    "Claude statusline windows reset since last update",
                )
            })
        });
        let hint = attempt_failure
            .as_ref()
            .and_then(|a| a.detail.as_ref())
            .map_or_else(
                || {
                    if oauth_res.missing_curl {
                        "Claude Code detected (~/.claude); install `curl` for OAuth usage or run `pace setup --claude` for statusLine hook"
                    } else {
                        "Claude Code detected (~/.claude); sign in via `claude` CLI or run `pace setup --claude`"
                    }
                    .to_owned()
                },
                |d| d.as_str().to_owned(),
            );
        make_unconfigured(
            ProviderId::ClaudePro,
            SourceHealth::DetectedNoApi,
            detected_path,
            &hint,
        )
        .with_last_attempt(attempt_failure)
    } else {
        make_unconfigured(
            ProviderId::ClaudePro,
            SourceHealth::Missing,
            None,
            "Install Claude Code (`claude`) or add claude_pro to usage.json",
        )
    }
}

#[cfg(test)]
pub(crate) fn test_credentials_path(claude_dir: &Path) -> std::path::PathBuf {
    claude_dir.join(".credentials.json")
}

#[cfg(test)]
mod tests {
    use super::{
        CLAUDE_OAUTH_HTTP_MARKER, clear_oauth_backoff_if_older, decode_claude_credentials_payload,
        hash_cred_generation, keychain_metadata_fingerprint, probe_with_cache_and_options,
    };
    use crate::RealFileSystem;
    use crate::cache::CacheLoad;
    use pace_core::{
        CommandError, CommandOutput, CommandRunner, ProviderState, SourceHealth, VirtualClock,
        WindowKind,
    };
    use std::fs;
    use std::sync::Mutex;
    use tempfile::TempDir;

    const SAMPLE_KEYCHAIN_META: &str = r#"keychain: "/Users/user/Library/Keychains/login.keychain-db"
attributes:
    "mdat"<timedate>=0x32303236313231383136303034305A00  "20261218160040Z\000"
    "svce"<blob>="Claude Code-credentials"
"#;

    struct RecordedCall {
        program: String,
        args: Vec<String>,
        stdin: Option<String>,
    }

    struct FakeCmd {
        keychain_meta_out: Option<Result<CommandOutput, CommandError>>,
        keychain_secret_out: Option<Result<CommandOutput, CommandError>>,
        curl_out: Option<Result<CommandOutput, CommandError>>,
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl FakeCmd {
        fn new(
            keychain_secret_out: Option<Result<CommandOutput, CommandError>>,
            curl_out: Option<Result<CommandOutput, CommandError>>,
        ) -> Self {
            let meta = keychain_secret_out.as_ref().map(|_| {
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: SAMPLE_KEYCHAIN_META.to_owned(),
                    stderr: String::new(),
                })
            });
            Self {
                keychain_meta_out: meta,
                keychain_secret_out,
                curl_out,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn with_keychain_meta(
            keychain_meta_out: Option<Result<CommandOutput, CommandError>>,
            keychain_secret_out: Option<Result<CommandOutput, CommandError>>,
            curl_out: Option<Result<CommandOutput, CommandError>>,
        ) -> Self {
            Self {
                keychain_meta_out,
                keychain_secret_out,
                curl_out,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn call_count(&self, program: &str) -> usize {
            self.calls.lock().map_or(0, |c| {
                c.iter().filter(|call| call.program == program).count()
            })
        }

        fn secret_keychain_calls(&self) -> usize {
            self.calls.lock().map_or(0, |c| {
                c.iter()
                    .filter(|call| {
                        call.program == "security" && call.args.iter().any(|a| a == "-w")
                    })
                    .count()
            })
        }
    }

    fn encode_hex(raw: &str) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(raw.len() * 2);
        for byte in raw.bytes() {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    impl CommandRunner for FakeCmd {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(RecordedCall {
                    program: program.to_owned(),
                    args: args.iter().map(|s| (*s).to_owned()).collect(),
                    stdin: None,
                });
            }
            if program == "security" {
                let wants_secret = args.contains(&"-w");
                let selected = if wants_secret {
                    &self.keychain_secret_out
                } else {
                    &self.keychain_meta_out
                };
                if let Some(out) = selected {
                    return out.clone();
                }
            }
            Err(CommandError::NotFound(program.to_owned()))
        }

        fn run_with_stdin(
            &self,
            program: &str,
            args: &[&str],
            stdin: &str,
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(RecordedCall {
                    program: program.to_owned(),
                    args: args.iter().map(|s| (*s).to_owned()).collect(),
                    stdin: Some(stdin.to_owned()),
                });
            }
            if program == "curl"
                && let Some(out) = &self.curl_out
            {
                return out.clone();
            }
            Err(CommandError::NotFound(program.to_owned()))
        }
    }

    #[test]
    fn oauth_credentials_decode_plain_and_hex_and_reject_unsafe_tokens()
    -> Result<(), Box<dyn std::error::Error>> {
        let plain = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-test","expiresAt":1900000000000,"subscriptionType":"max"}}"#;
        let decoded_plain = decode_claude_credentials_payload(plain);
        assert_eq!(
            decoded_plain
                .as_ref()
                .and_then(|c| c.access_token.as_deref()),
            Some("sk-ant-oat01-test")
        );

        let hex = encode_hex(plain);
        let decoded_hex = decode_claude_credentials_payload(&hex);
        assert_eq!(
            decoded_hex
                .as_ref()
                .and_then(|c| c.subscription_type.as_deref()),
            Some("max")
        );

        // Verify production fetch path enforces token validation and preserves 4096-byte OAuth cap.
        for (len, expect_curl) in [(4089, true), (4090, true), (4096, true), (4097, false)] {
            let tok_tmp = TempDir::new()?;
            let tok_claude = tok_tmp.path().join(".claude");
            fs::create_dir_all(&tok_claude)?;
            let tok = "a".repeat(len);
            fs::write(
                tok_claude.join(".credentials.json"),
                format!(
                    r#"{{"claudeAiOauth":{{"accessToken":"{tok}","expiresAt":1800000000000,"subscriptionType":"pro"}}}}"#
                ),
            )?;
            let tok_fs = RealFileSystem::with_home(tok_tmp.path().to_string_lossy().into_owned());
            let tok_cmd = FakeCmd::new(
                None,
                Some(Ok(CommandOutput {
                    exit_code: 0,
                    stdout: format!(
                        "{{\"five_hour\":{{\"utilization\":10.0,\"resets_at\":\"2026-12-18T20:00:00Z\"}}}}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"
                    ),
                    stderr: String::new(),
                })),
            );
            let _ = super::fetch_claude_oauth_usage(
                &tok_fs,
                &tok_cmd,
                &tok_claude.to_string_lossy(),
                None,
                &VirtualClock::new(1_797_600_000),
                false,
            );
            assert_eq!(
                tok_cmd.call_count("curl"),
                usize::from(expect_curl),
                "len={len}"
            );
            if expect_curl {
                let calls = tok_cmd.calls.lock().map_err(|_| "lock poisoned")?;
                let first_is_disable =
                    calls[0].args.first().map(String::as_str) == Some("--disable");
                let has_auth = calls[0]
                    .stdin
                    .as_deref()
                    .is_some_and(|s| s.contains(&format!("Authorization: Bearer {tok}")));
                drop(calls);
                assert!(first_is_disable);
                assert!(has_auth);
            }
        }
        for bad_tok in ["bad\"quote", "bad\nnewline", ""] {
            let bad_tmp = TempDir::new()?;
            let bad_claude = bad_tmp.path().join(".claude");
            fs::create_dir_all(&bad_claude)?;
            let escaped = bad_tok.replace('"', "\\\"").replace('\n', "\\n");
            fs::write(
                bad_claude.join(".credentials.json"),
                format!(
                    r#"{{"claudeAiOauth":{{"accessToken":"{escaped}","expiresAt":1800000000000,"subscriptionType":"pro"}}}}"#
                ),
            )?;
            let bad_fs = RealFileSystem::with_home(bad_tmp.path().to_string_lossy().into_owned());
            let bad_cmd = FakeCmd::new(None, None);
            let (out, _) = super::fetch_claude_oauth_usage(
                &bad_fs,
                &bad_cmd,
                &bad_claude.to_string_lossy(),
                None,
                &VirtualClock::new(1_797_600_000),
                false,
            );
            assert!(matches!(out, super::OauthFetchOutcome::NoCredentials));
        }
        Ok(())
    }

    #[test]
    fn linux_credentials_oauth_fetches_via_stdin_caches_and_never_persists_token()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(&cache_dir)?;
        let secret_token = "sk-ant-oat01-super-secret-value";
        fs::write(
            claude_dir.join(".credentials.json"),
            format!(
                r#"{{"claudeAiOauth":{{"accessToken":"{secret_token}","expiresAt":1900000000000,"subscriptionType":"max"}}}}"#
            ),
        )?;

        let usage_body = format!(
            "{{\"five_hour\":{{\"utilization\":16.0,\"utilization_precise\":15.4,\"resets_at\":\"2026-12-18T20:00:00Z\"}},\"seven_day\":{{\"utilization\":5.0,\"resets_at\":\"2026-12-24T00:00:00Z\"}}}}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"
        );
        let cmd = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: usage_body,
                stderr: String::new(),
            })),
        );
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let clock = VirtualClock::new(1_797_600_000);

        let snap = probe_with_cache_and_options(
            &fs_handle,
            &cmd,
            &clock,
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(snap.source_health, SourceHealth::LiveLocal);
        assert_eq!(cmd.call_count("curl"), 1);
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &snap.state
        else {
            return Err("expected Active snapshot".into());
        };
        assert_eq!(plan_label.as_str(), "Claude Max");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, WindowKind::Rolling5h);
        assert!((windows[0].used.get() - 0.154).abs() < 1e-4);

        // Verify `--disable` is the first curl argument, token is only on stdin, and never cached.
        let calls = cmd.calls.lock().map_err(|_| "lock poisoned")?;
        assert_eq!(calls[0].args.first().map(String::as_str), Some("--disable"));
        assert!(!calls[0].args.iter().any(|arg| arg.contains(secret_token)));
        assert!(
            calls[0]
                .stdin
                .as_deref()
                .is_some_and(|s| s.contains(secret_token))
        );
        drop(calls);

        let cached_raw = fs::read_to_string(cache_dir.join("pace/claude-oauth-usage.json"))?;
        assert!(!cached_raw.contains(secret_token));

        // Second probe within 5-min TTL uses disk cache with zero additional curl calls.
        let snap2 = probe_with_cache_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(1_797_600_120),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(snap2.source_health, SourceHealth::LiveLocal);
        assert_eq!(cmd.call_count("curl"), 1);

        // Removing `.credentials.json` (sign-out) invalidates cached usage immediately.
        fs::remove_file(claude_dir.join(".credentials.json"))?;
        let signed_out = probe_with_cache_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(1_797_600_130),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert!(matches!(
            signed_out.state,
            ProviderState::Unconfigured { .. }
        ));
        assert!(!cache_dir.join("pace/claude-oauth-usage.json").exists());
        Ok(())
    }

    #[test]
    fn macos_keychain_denial_and_429_respect_backoff_without_reprompting()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(&cache_dir)?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let now = 1_797_600_000;

        // Non-GUI SSH/locked-screen exit 36 must NOT persist a 6-hour denial backoff.
        let non_gui_cmd = FakeCmd::new(
            Some(Ok(CommandOutput {
                exit_code: 36,
                stdout: String::new(),
                stderr: "User interaction is not allowed.".to_owned(),
            })),
            None,
        );
        let _ = probe_with_cache_and_options(
            &fs_handle,
            &non_gui_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert_eq!(non_gui_cmd.secret_keychain_calls(), 1);
        assert!(!cache_dir.join("pace/claude-oauth-backoff.json").exists());

        // Explicit user denial (exit 128) persists 6-hour backoff without re-prompting.
        let denied_cmd = FakeCmd::new(
            Some(Ok(CommandOutput {
                exit_code: 128,
                stdout: String::new(),
                stderr: "User canceled the operation.".to_owned(),
            })),
            None,
        );
        let _ = probe_with_cache_and_options(
            &fs_handle,
            &denied_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert_eq!(denied_cmd.secret_keychain_calls(), 1);
        assert!(cache_dir.join("pace/claude-oauth-backoff.json").exists());

        // Next poll 60s later must NOT re-invoke secret `security -w` while backoff is active.
        let _ = probe_with_cache_and_options(
            &fs_handle,
            &denied_cmd,
            &VirtualClock::new(now + 60),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert_eq!(denied_cmd.secret_keychain_calls(), 1);

        // Creating `.credentials.json` clears stale Keychain denial backoff immediately.
        fs::write(
            claude_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-newfile","expiresAt":1900000000000,"subscriptionType":"pro"}}"#,
        )?;
        let fresh_curl_cmd = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{{\"five_hour\":{{\"utilization\":10.0,\"resets_at\":\"2026-12-18T20:00:00Z\"}}}}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"
                ),
                stderr: String::new(),
            })),
        );
        let recovered = probe_with_cache_and_options(
            &fs_handle,
            &fresh_curl_cmd,
            &VirtualClock::new(now + 65),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert_eq!(recovered.source_health, SourceHealth::LiveLocal);
        assert_eq!(fresh_curl_cmd.call_count("curl"), 1);
        assert!(!cache_dir.join("pace/claude-oauth-backoff.json").exists());
        Ok(())
    }

    #[test]
    fn oauth_429_grace_cache_is_snapshot_cache_and_yields_to_newer_statusline()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let now = 1_797_600_000;

        let plain = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-keychain","expiresAt":1900000000000,"subscriptionType":"pro"}}"#;
        let hex = encode_hex(plain);
        let meta_fp =
            keychain_metadata_fingerprint(SAMPLE_KEYCHAIN_META).ok_or("missing keychain fp")?;
        fs::write(
            cache_dir.join("pace/claude-oauth-usage.json"),
            format!(
                r#"{{"observed_at":{},"cred_fingerprint":"{meta_fp}","plan_label":"Claude Pro","windows":[{{"kind":"rolling_5h","used_percentage":25.0,"resets_at":1797610000,"window_secs":18000}}]}}"#,
                now - 600
            ),
        )?;
        let rate_limited_cmd = FakeCmd::new(
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: hex,
                stderr: String::new(),
            })),
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("{{\"error\":\"rate_limit\"}}\n{CLAUDE_OAUTH_HTTP_MARKER}429\n"),
                stderr: String::new(),
            })),
        );
        let grace_snap = probe_with_cache_and_options(
            &fs_handle,
            &rate_limited_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert_eq!(grace_snap.source_health, SourceHealth::SnapshotCache);
        assert!(matches!(grace_snap.state, ProviderState::Active { .. }));
        assert!(cache_dir.join("pace/claude-oauth-backoff.json").exists());

        // HTTP 429 rate-limit backoff must NOT be bypassed by creating/touching `.credentials.json`.
        fs::write(
            claude_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-touched","expiresAt":1900000000000,"subscriptionType":"pro"}}"#,
        )?;
        let _ = probe_with_cache_and_options(
            &fs_handle,
            &rate_limited_cmd,
            &VirtualClock::new(now + 30),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert_eq!(rate_limited_cmd.call_count("curl"), 1);

        // Newer statusline telemetry (301s old) must beat older OAuth grace cache (1700s old)
        // AND classify non-fresh (>5m) statusline fallback as SnapshotCache.
        fs::remove_file(claude_dir.join(".credentials.json"))?;
        fs::write(
            cache_dir.join("pace/claude-oauth-usage.json"),
            format!(
                r#"{{"observed_at":{},"cred_fingerprint":"{meta_fp}","plan_label":"Claude Pro","windows":[{{"kind":"rolling_5h","used_percentage":88.0,"resets_at":1797610000,"window_secs":18000}}]}}"#,
                now - 1_700
            ),
        )?;
        fs::write(
            cache_dir.join("pace/claude-statusline.json"),
            format!(
                r#"{{"observed_at":{},"rate_limits":{{"five_hour":{{"used_percentage":12.0,"resets_at":1797610000}}}}}}"#,
                now - 301
            ),
        )?;
        let newer_sl = probe_with_cache_and_options(
            &fs_handle,
            &rate_limited_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert_eq!(newer_sl.source_health, SourceHealth::SnapshotCache);
        let ProviderState::Active { windows, .. } = newer_sl.state else {
            return Err("expected Active snapshot from newer statusline".into());
        };
        assert!((windows[0].used.get() - 0.12).abs() < 1e-4);
        Ok(())
    }

    #[test]
    fn macos_keychain_signout_and_missing_curl_and_newer_backoff_behave_safely()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let now = 1_797_600_000;
        let meta_fp =
            keychain_metadata_fingerprint(SAMPLE_KEYCHAIN_META).ok_or("missing keychain fp")?;

        // 1. Keychain sign-out (metadata exit 44) immediately invalidates fresh cache without calling `-w`.
        fs::write(
            cache_dir.join("pace/claude-oauth-usage.json"),
            format!(
                r#"{{"observed_at":{},"cred_fingerprint":"{meta_fp}","plan_label":"Claude Pro","windows":[{{"kind":"rolling_5h","used_percentage":40.0,"resets_at":1797610000,"window_secs":18000}}]}}"#,
                now - 30
            ),
        )?;
        let signed_out_cmd = FakeCmd::with_keychain_meta(
            Some(Ok(CommandOutput {
                exit_code: 44,
                stdout: String::new(),
                stderr: "The specified item could not be found in the keychain.".to_owned(),
            })),
            None,
            None,
        );
        let signed_out = probe_with_cache_and_options(
            &fs_handle,
            &signed_out_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert!(matches!(
            signed_out.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(signed_out_cmd.secret_keychain_calls(), 0);
        assert!(!cache_dir.join("pace/claude-oauth-usage.json").exists());

        // 2. Missing `curl` does NOT delete cached usage, records backoff, and gives actionable hint.
        fs::write(
            claude_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-nocurl","expiresAt":1900000000000,"subscriptionType":"pro"}}"#,
        )?;
        let no_curl_cmd = FakeCmd::with_keychain_meta(None, None, None);
        let no_curl_snap = probe_with_cache_and_options(
            &fs_handle,
            &no_curl_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        let ProviderState::Unconfigured { hint } = no_curl_snap.state else {
            return Err("expected Unconfigured with curl diagnostic".into());
        };
        assert!(hint.as_str().contains("curl"));
        assert!(cache_dir.join("pace/claude-oauth-backoff.json").exists());

        // 3. A newer backoff written concurrently (`written_at_unix > fetch_started_at`) is preserved.
        fs::write(
            cache_dir.join("pace/claude-oauth-backoff.json"),
            format!(
                r#"{{"retry_after_unix":{},"written_at_unix":{},"cred_fingerprint":null,"reason":"rate_limited"}}"#,
                now + 600,
                now + 5
            ),
        )?;
        clear_oauth_backoff_if_older(&cache_dir, now, now + 6);
        assert!(cache_dir.join("pace/claude-oauth-backoff.json").exists());
        clear_oauth_backoff_if_older(&cache_dir, now + 10, now + 11);
        assert!(!cache_dir.join("pace/claude-oauth-backoff.json").exists());
        Ok(())
    }

    #[test]
    fn oauth_lock_contention_skips_fetch_and_midflight_signout_never_resurrects_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        struct SignOutMidFlightCmd {
            cred_to_delete: std::path::PathBuf,
        }
        impl CommandRunner for SignOutMidFlightCmd {
            fn run(
                &self,
                program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                Err(CommandError::NotFound(program.to_owned()))
            }
            fn run_with_stdin(
                &self,
                _program: &str,
                _args: &[&str],
                _stdin: &str,
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                let _ = fs::remove_file(&self.cred_to_delete);
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: format!(
                        "{{\"five_hour\":{{\"utilization\":45.0,\"resets_at\":\"2026-12-18T20:00:00Z\"}}}}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"
                    ),
                    stderr: String::new(),
                })
            }
        }

        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        let cred_file = claude_dir.join(".credentials.json");
        let cred_bytes = br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-locktest","expiresAt":1900000000000,"subscriptionType":"pro"}}"#;
        fs::write(&cred_file, cred_bytes)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cred_fp = hash_cred_generation("file", cred_bytes);
        let now = 1_797_600_000;

        // 1. Holding `claude-oauth.lock` prevents a contended probe from invoking curl or mutating backoff.
        fs::write(
            cache_dir.join("pace/claude-oauth-usage.json"),
            format!(
                r#"{{"observed_at":{},"cred_fingerprint":"{cred_fp}","plan_label":"Claude Pro","windows":[{{"kind":"rolling_5h","used_percentage":22.0,"resets_at":1797610000,"window_secs":18000}}]}}"#,
                now - 600
            ),
        )?;
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(cache_dir.join("pace/claude-oauth.lock"))?;
        lock_file.lock()?;
        let contended_cmd = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{{\"five_hour\":{{\"utilization\":99.0,\"resets_at\":\"2026-12-18T20:00:00Z\"}}}}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"
                ),
                stderr: String::new(),
            })),
        );
        let contended_snap = probe_with_cache_and_options(
            &fs_handle,
            &contended_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(contended_cmd.call_count("curl"), 0);
        assert_eq!(contended_snap.source_health, SourceHealth::SnapshotCache);
        drop(lock_file);

        // 2. Deleting `.credentials.json` mid-flight prevents committing/resurrecting old account data.
        let midflight = SignOutMidFlightCmd {
            cred_to_delete: cred_file,
        };
        let post_signout = probe_with_cache_and_options(
            &fs_handle,
            &midflight,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert!(matches!(
            post_signout.state,
            ProviderState::Unconfigured { .. }
        ));
        assert!(!cache_dir.join("pace/claude-oauth-usage.json").exists());
        Ok(())
    }

    #[test]
    fn same_second_credentials_replacement_invalidates_cached_usage_immediately()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(&cache_dir)?;
        let cred_file = claude_dir.join(".credentials.json");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let now = 1_797_600_000;

        // First account populates cache with 15% usage.
        fs::write(
            &cred_file,
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-account-aaaa","expiresAt":1900000000000,"subscriptionType":"pro"}}"#,
        )?;
        let cmd_a = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{{\"five_hour\":{{\"utilization\":15.0,\"resets_at\":\"2026-12-18T20:00:00Z\"}}}}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"
                ),
                stderr: String::new(),
            })),
        );
        let snap_a = probe_with_cache_and_options(
            &fs_handle,
            &cmd_a,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(snap_a.source_health, SourceHealth::LiveLocal);
        assert_eq!(cmd_a.call_count("curl"), 1);

        // Same-second, same-byte-length replacement for a different account must invalidate cache.
        fs::write(
            &cred_file,
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-account-bbbb","expiresAt":1900000000000,"subscriptionType":"max"}}"#,
        )?;
        let cmd_b = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{{\"five_hour\":{{\"utilization\":62.0,\"resets_at\":\"2026-12-18T20:00:00Z\"}}}}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"
                ),
                stderr: String::new(),
            })),
        );
        let snap_b = probe_with_cache_and_options(
            &fs_handle,
            &cmd_b,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(cmd_b.call_count("curl"), 1);
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = snap_b.state
        else {
            return Err("expected Active snapshot for replacement account".into());
        };
        assert_eq!(plan_label.as_str(), "Claude Max");
        assert!((windows[0].used.get() - 0.62).abs() < 1e-4);
        Ok(())
    }

    #[test]
    fn missing_keychain_mdat_never_matches_or_persists_unkeyed_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let now = 1_797_600_000;

        // Pre-seed an unkeyed (`cred_fingerprint: null`) cache entry; it must NEVER match.
        fs::write(
            cache_dir.join("pace/claude-oauth-usage.json"),
            format!(
                r#"{{"observed_at":{},"cred_fingerprint":null,"plan_label":"Stale","windows":[{{"kind":"rolling_5h","used_percentage":95.0,"resets_at":1797610000,"window_secs":18000}}]}}"#,
                now - 10
            ),
        )?;
        let meta_without_mdat = "attributes:\n    \"svce\"<blob>=\"Claude Code-credentials\"\n";
        let plain = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-nomdat","expiresAt":1900000000000,"subscriptionType":"pro"}}"#;
        let cmd = FakeCmd::with_keychain_meta(
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: meta_without_mdat.to_owned(),
                stderr: String::new(),
            })),
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: encode_hex(plain),
                stderr: String::new(),
            })),
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{{\"five_hour\":{{\"utilization\":18.0,\"resets_at\":\"2026-12-18T20:00:00Z\"}}}}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"
                ),
                stderr: String::new(),
            })),
        );
        let snap = probe_with_cache_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert_eq!(cmd.call_count("curl"), 1);
        assert_eq!(snap.source_health, SourceHealth::LiveLocal);
        let ProviderState::Active { windows, .. } = snap.state else {
            return Err("expected live Active snapshot when mdat is absent".into());
        };
        assert!((windows[0].used.get() - 0.18).abs() < 1e-4);

        // Removing the stale file and re-probing confirms no unkeyed cache file is written.
        fs::remove_file(cache_dir.join("pace/claude-oauth-usage.json"))?;
        let _ = probe_with_cache_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(now + 5),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert!(!cache_dir.join("pace/claude-oauth-usage.json").exists());
        Ok(())
    }

    #[test]
    fn midflight_signout_during_429_deletes_cache_and_writes_no_backoff()
    -> Result<(), Box<dyn std::error::Error>> {
        struct SignOutOn429Cmd {
            cred_to_delete: std::path::PathBuf,
        }
        impl CommandRunner for SignOutOn429Cmd {
            fn run(
                &self,
                program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                Err(CommandError::NotFound(program.to_owned()))
            }
            fn run_with_stdin(
                &self,
                _program: &str,
                _args: &[&str],
                _stdin: &str,
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                let _ = fs::remove_file(&self.cred_to_delete);
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: format!(
                        "{{\"error\":\"rate_limit\"}}\n{CLAUDE_OAUTH_HTTP_MARKER}429\n"
                    ),
                    stderr: String::new(),
                })
            }
        }

        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        let cred_file = claude_dir.join(".credentials.json");
        let cred_bytes = br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-signout429","expiresAt":1900000000000,"subscriptionType":"pro"}}"#;
        fs::write(&cred_file, cred_bytes)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cred_fp = hash_cred_generation("file", cred_bytes);
        let now = 1_797_600_000;

        // Pre-seed a stale-but-within-grace cache entry that must NOT be resurrected on sign-out.
        fs::write(
            cache_dir.join("pace/claude-oauth-usage.json"),
            format!(
                r#"{{"observed_at":{},"cred_fingerprint":"{cred_fp}","plan_label":"Claude Pro","windows":[{{"kind":"rolling_5h","used_percentage":77.0,"resets_at":1797610000,"window_secs":18000}}]}}"#,
                now - 600
            ),
        )?;

        let cmd = SignOutOn429Cmd {
            cred_to_delete: cred_file,
        };
        let snap = probe_with_cache_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert!(matches!(snap.state, ProviderState::Unconfigured { .. }));
        assert!(!cache_dir.join("pace/claude-oauth-usage.json").exists());
        assert!(!cache_dir.join("pace/claude-oauth-backoff.json").exists());
        Ok(())
    }

    struct TestLockHookGuard;

    impl Drop for TestLockHookGuard {
        fn drop(&mut self) {
            super::TEST_ON_LOCK_WOULD_BLOCK.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    #[test]
    fn lock_contention_signout_never_resurrects_previous_account_grace_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        let cred_file = claude_dir.join(".credentials.json");
        let cred_bytes = br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-contended","expiresAt":1900000000000,"subscriptionType":"pro"}}"#;
        fs::write(&cred_file, cred_bytes)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cred_fp = hash_cred_generation("file", cred_bytes);
        let now = 1_797_600_000;

        fs::write(
            cache_dir.join("pace/claude-oauth-usage.json"),
            format!(
                r#"{{"observed_at":{},"cred_fingerprint":"{cred_fp}","plan_label":"Claude Pro","windows":[{{"kind":"rolling_5h","used_percentage":55.0,"resets_at":1797610000,"window_secs":18000}}]}}"#,
                now - 600
            ),
        )?;
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(cache_dir.join("pace/claude-oauth.lock"))?;
        lock_file.lock()?;

        // Delete credentials strictly when `WouldBlock` lock contention is first observed.
        let saw_contention = Arc::new(AtomicBool::new(false));
        let removed_ok = Arc::new(AtomicBool::new(false));
        let saw_clone = Arc::clone(&saw_contention);
        let removed_clone = Arc::clone(&removed_ok);
        let cred_to_remove = cred_file.clone();
        super::TEST_ON_LOCK_WOULD_BLOCK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                saw_clone.store(true, Ordering::Release);
                if fs::remove_file(&cred_to_remove).is_ok() {
                    removed_clone.store(true, Ordering::Release);
                }
            }));
        });
        let _hook_guard = TestLockHookGuard;

        let contended_cmd = FakeCmd::new(None, None);
        let contended_snap = probe_with_cache_and_options(
            &fs_handle,
            &contended_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        drop(lock_file);
        assert!(
            saw_contention.load(Ordering::Acquire),
            "expected lock contention (`WouldBlock`) before timeout"
        );
        assert!(
            removed_ok.load(Ordering::Acquire) && !cred_file.exists(),
            "expected credentials file to be removed during lock contention"
        );
        assert!(matches!(
            contended_snap.state,
            ProviderState::Unconfigured { .. }
        ));
        Ok(())
    }

    #[test]
    fn missing_keychain_mdat_401_never_persists_or_matches_unkeyed_auth_backoff()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let now = 1_797_600_000;

        let meta_without_mdat = "attributes:\n    \"svce\"<blob>=\"Claude Code-credentials\"\n";
        let plain = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-unkeyed401","expiresAt":1900000000000,"subscriptionType":"pro"}}"#;
        let cmd_401 = FakeCmd::with_keychain_meta(
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: meta_without_mdat.to_owned(),
                stderr: String::new(),
            })),
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: encode_hex(plain),
                stderr: String::new(),
            })),
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("{{\"error\":\"unauthorized\"}}\n{CLAUDE_OAUTH_HTTP_MARKER}401\n"),
                stderr: String::new(),
            })),
        );
        let _ = probe_with_cache_and_options(
            &fs_handle,
            &cmd_401,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert!(!cache_dir.join("pace/claude-oauth-backoff.json").exists());

        // Even a pre-existing unkeyed auth backoff on disk must NOT suppress a subsequent account.
        fs::write(
            cache_dir.join("pace/claude-oauth-backoff.json"),
            format!(
                r#"{{"retry_after_unix":{},"written_at_unix":{},"cred_fingerprint":null,"reason":"unauthorized"}}"#,
                now + 900,
                now
            ),
        )?;
        let cmd_200 = FakeCmd::with_keychain_meta(
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: meta_without_mdat.to_owned(),
                stderr: String::new(),
            })),
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: encode_hex(plain),
                stderr: String::new(),
            })),
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{{\"five_hour\":{{\"utilization\":21.0,\"resets_at\":\"2026-12-18T20:00:00Z\"}}}}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"
                ),
                stderr: String::new(),
            })),
        );
        let recovered = probe_with_cache_and_options(
            &fs_handle,
            &cmd_200,
            &VirtualClock::new(now + 10),
            &CacheLoad::Missing,
            Some(&cache_dir),
            true,
        );
        assert_eq!(cmd_200.call_count("curl"), 1);
        assert_eq!(recovered.source_health, SourceHealth::LiveLocal);
        Ok(())
    }

    struct AbaCredsFs {
        inner: RealFileSystem,
        cred_path: String,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl pace_core::FileSystem for AbaCredsFs {
        fn home_dir(&self) -> Option<&str> {
            self.inner.home_dir()
        }
        fn config_dir(&self) -> Option<String> {
            self.inner.config_dir()
        }
        fn cache_dir(&self) -> Option<String> {
            self.inner.cache_dir()
        }
        fn data_dir(&self) -> Option<String> {
            self.inner.data_dir()
        }
        fn is_dir(&self, path: &str) -> bool {
            self.inner.is_dir(path)
        }
        fn read_to_string(&self, path: &str) -> Result<String, pace_core::FsError> {
            self.inner.read_to_string(path)
        }
        fn read_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), pace_core::FsError> {
            if path == self.cred_path {
                // Reads 0 & 1 (initial + locked generation check) see A;
                // read 2 (credential load for curl) sees B; read 3 (post-fetch check) sees A again!
                let n = self.reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                let raw = if n == 2 {
                    br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-account-b","expiresAt":1900000000000,"subscriptionType":"max"}}"#
                } else {
                    br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-account-a","expiresAt":1900000000000,"subscriptionType":"pro"}}"#
                };
                return Ok((raw.to_vec(), false));
            }
            self.inner.read_bytes_bounded(path, max_bytes)
        }
        fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, pace_core::FsError> {
            self.inner.read_head(path, max_bytes)
        }
        fn read_tail(&self, path: &str, max_bytes: usize) -> Result<String, pace_core::FsError> {
            self.inner.read_tail(path, max_bytes)
        }
        fn read_tail_filtered(
            &self,
            path: &str,
            max_bytes: usize,
            needle: &str,
            max_matches: usize,
        ) -> Result<Vec<String>, pace_core::FsError> {
            self.inner
                .read_tail_filtered(path, max_bytes, needle, max_matches)
        }
        fn list_dir(&self, path: &str) -> Result<Vec<String>, pace_core::FsError> {
            self.inner.list_dir(path)
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, pace_core::FsError> {
            self.inner.mtime_unix_secs(path)
        }
    }

    #[test]
    fn aba_credentials_swap_before_curl_is_rejected_and_never_persisted_under_wrong_account()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(&cache_dir)?;
        let cred_path = claude_dir.join(".credentials.json");
        fs::write(
            &cred_path,
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-account-a","expiresAt":1900000000000,"subscriptionType":"pro"}}"#,
        )?;
        let aba_fs = AbaCredsFs {
            inner: RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            cred_path: cred_path.to_string_lossy().into_owned(),
            reads: std::sync::atomic::AtomicUsize::new(0),
        };
        let cmd = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{{\"five_hour\":{{\"utilization\":88.0,\"resets_at\":\"2026-12-18T20:00:00Z\"}}}}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"
                ),
                stderr: String::new(),
            })),
        );
        let snap = probe_with_cache_and_options(
            &aba_fs,
            &cmd,
            &VirtualClock::new(1_797_600_000),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert!(matches!(snap.state, ProviderState::Unconfigured { .. }));
        assert!(!cache_dir.join("pace/claude-oauth-usage.json").exists());
        Ok(())
    }

    #[test]
    fn expired_oauth_window_triggers_refresh_and_never_fabricates_zero_usage()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        let cred_bytes = br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-expired-win","expiresAt":1900000000000,"subscriptionType":"pro"}}"#;
        fs::write(claude_dir.join(".credentials.json"), cred_bytes)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cred_fp = hash_cred_generation("file", cred_bytes);
        let now = 1_797_600_000;

        // Seed a 20s-old cache whose 5h window reset 10s ago while 7d is still live.
        fs::write(
            cache_dir.join("pace/claude-oauth-usage.json"),
            format!(
                r#"{{"observed_at":{},"cred_fingerprint":"{cred_fp}","plan_label":"Claude Pro","windows":[{{"kind":"rolling_5h","used_percentage":98.0,"resets_at":{},"window_secs":18000}},{{"kind":"weekly_7d","used_percentage":33.0,"resets_at":{},"window_secs":604800}}]}}"#,
                now - 20,
                now - 10,
                now + 200_000
            ),
        )?;

        // 1. Under HTTP 429 grace fallback, drop the expired 5h window (keep only live 7d, never 0% 5h).
        let cmd_429 = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("{{\"error\":\"rate_limit\"}}\n{CLAUDE_OAUTH_HTTP_MARKER}429\n"),
                stderr: String::new(),
            })),
        );
        let grace = probe_with_cache_and_options(
            &fs_handle,
            &cmd_429,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(cmd_429.call_count("curl"), 1);
        assert_eq!(grace.source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            grace.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::RateLimited)
        );
        let ProviderState::Active { windows, .. } = grace.state else {
            return Err("expected live 7d window to remain active during 429 grace".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);

        // 2. When ALL cached windows are expired, even grace fallback must NOT fabricate 0% usage.
        fs::write(
            cache_dir.join("pace/claude-oauth-usage.json"),
            format!(
                r#"{{"observed_at":{},"cred_fingerprint":"{cred_fp}","plan_label":"Claude Pro","windows":[{{"kind":"rolling_5h","used_percentage":98.0,"resets_at":{},"window_secs":18000}}]}}"#,
                now - 20,
                now - 10
            ),
        )?;
        let all_expired = probe_with_cache_and_options(
            &fs_handle,
            &cmd_429,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert!(matches!(
            all_expired.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(
            all_expired.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::RateLimited)
        );
        Ok(())
    }

    #[test]
    fn oauth_countdown_uses_post_request_clock() -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        struct SharedClock(Arc<AtomicU64>);
        impl pace_core::Clock for SharedClock {
            fn now_unix_secs(&self) -> u64 {
                self.0.load(Ordering::Acquire)
            }
        }
        struct SteppingCurlCmd {
            clock_now: Arc<AtomicU64>,
            response: String,
        }
        impl CommandRunner for SteppingCurlCmd {
            fn run(
                &self,
                _program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                Err(CommandError::NotFound("unused".to_owned()))
            }
            fn run_with_stdin(
                &self,
                program: &str,
                _args: &[&str],
                _stdin: &str,
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                if program == "curl" {
                    self.clock_now.fetch_add(5, Ordering::AcqRel);
                    return Ok(CommandOutput {
                        exit_code: 0,
                        stdout: self.response.clone(),
                        stderr: String::new(),
                    });
                }
                Err(CommandError::NotFound(program.to_owned()))
            }
        }

        // 2025-12-06T05:47:42Z == 1_765_000_062 (62s after t0 = 1_765_000_000).
        let t0 = 1_765_000_000;
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(&cache_dir)?;
        fs::write(
            claude_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-demo","expiresAt":1900000000000,"subscriptionType":"pro"}}"#,
        )?;
        let clock_val = Arc::new(AtomicU64::new(t0));
        let cmd = SteppingCurlCmd {
            clock_now: Arc::clone(&clock_val),
            response: format!(
                "{{\"five_hour\":{{\"utilization\":80.0,\"resets_at\":\"2025-12-06T05:47:42Z\"}}}}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"
            ),
        };
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let snap = probe_with_cache_and_options(
            &fs_handle,
            &cmd,
            &SharedClock(Arc::clone(&clock_val)),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        let ProviderState::Active { windows, .. } = snap.state else {
            return Err("expected Active Claude snapshot".into());
        };
        assert_eq!(windows[0].observed_at_unix_secs, Some(t0 + 5));
        let rem = windows[0].resets_in_secs.ok_or("missing resets_in_secs")?;
        // 62s - 5s = 57s; Ratio::from_parts(17_943, 18_000) truncates to 996_833 ppm -> 58s (<1m), never pre-request 62s (1m).
        assert_eq!(rem, 58);
        Ok(())
    }

    #[test]
    fn expired_statusline_drops_unobserved_windows_and_token_expired_sets_auth_attempt()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_600_000;
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        fs::write(
            claude_dir.join(".credentials.json"),
            format!(
                r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-oat01-expired","expiresAt":{},"subscriptionType":"pro"}}}}"#,
                (now - 60) * 1000
            ),
        )?;
        // Statusline observed 2h ago: 5h reset 1h ago (unobserved), 7d still live.
        fs::write(
            cache_dir.join("pace/claude-statusline.json"),
            format!(
                r#"{{"observed_at":{},"rate_limits":{{"five_hour":{{"used_percentage":59.0,"resets_at":{}}},"seven_day":{{"used_percentage":12.0,"resets_at":{}}}}}}}"#,
                now - 7_200,
                now - 3_600,
                now + 90_000
            ),
        )?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cmd = FakeCmd::new(None, None);
        let partial = probe_with_cache_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(partial.source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            partial.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::AuthExpired)
        );
        let ProviderState::Active { windows, .. } = partial.state else {
            return Err("expected surviving 7d statusline window".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);

        // When all statusline windows reset after observed_at, do not fabricate 0% idle.
        fs::write(
            cache_dir.join("pace/claude-statusline.json"),
            format!(
                r#"{{"observed_at":{},"rate_limits":{{"five_hour":{{"used_percentage":59.0,"resets_at":{}}}}}}}"#,
                now - 7_200,
                now - 3_600
            ),
        )?;
        let all_reset = probe_with_cache_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert!(matches!(
            all_reset.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(
            all_reset.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::AuthExpired)
        );
        Ok(())
    }

    #[test]
    fn recently_reset_statusline_allows_oauth_recovery_and_marks_stale_without_creds()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_600_000;
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        // 2m-old statusline whose sole 5h window reset 1m ago must not suppress OAuth recovery.
        fs::write(
            cache_dir.join("pace/claude-statusline.json"),
            format!(
                r#"{{"observed_at":{},"rate_limits":{{"five_hour":{{"used_percentage":80.0,"resets_at":{}}}}}}}"#,
                now - 120,
                now - 60
            ),
        )?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let no_creds = probe_with_cache_and_options(
            &fs_handle,
            &FakeCmd::new(None, None),
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert!(matches!(no_creds.state, ProviderState::Unconfigured { .. }));
        assert_eq!(
            no_creds.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::Stale)
        );

        fs::write(
            claude_dir.join(".credentials.json"),
            format!(
                r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-oat01-live","expiresAt":{},"subscriptionType":"pro"}}}}"#,
                (now + 3_600) * 1000
            ),
        )?;
        let reset_iso = jiff::Timestamp::from_second(i64::try_from(now + 10_000)?)?.to_string();
        let curl_cmd = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    r#"{{"five_hour":{{"utilization":22.0,"resets_at":"{reset_iso}"}}}}
{CLAUDE_OAUTH_HTTP_MARKER}200
"#
                ),
                stderr: String::new(),
            })),
        );
        let recovered = probe_with_cache_and_options(
            &fs_handle,
            &curl_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(recovered.source_health, SourceHealth::LiveLocal);
        assert_eq!(curl_cmd.call_count("curl"), 1);
        let ProviderState::Active { windows, .. } = recovered.state else {
            return Err("expected recovered Active OAuth snapshot".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), 22);
        Ok(())
    }

    #[test]
    fn oauth_rate_limit_overrides_stale_usage_json_attempt()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_600_000;
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        fs::write(
            claude_dir.join(".credentials.json"),
            format!(
                r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-oat01-live","expiresAt":{},"subscriptionType":"pro"}}}}"#,
                (now + 3_600) * 1000
            ),
        )?;
        let cache_json = format!(
            r#"{{"providers":{{"claude-pro":{{"plan_label":"Claude Pro","observed_at_unix":{},"windows":[{{"kind":"rolling_5h","used_ratio":0.8,"resets_at_unix":{}}},{{"kind":"weekly_7d","used_ratio":0.2,"resets_at_unix":{}}}]}}}}}}"#,
            now - 7_200,
            now - 3_600,
            now + 90_000
        );
        let parsed: crate::cache::UsageCacheFile = serde_json::from_str(&cache_json)?;
        let cmd = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("\n{CLAUDE_OAUTH_HTTP_MARKER}429\n"),
                stderr: String::new(),
            })),
        );
        let snap = probe_with_cache_and_options(
            &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            &cmd,
            &VirtualClock::new(now),
            &CacheLoad::Loaded(parsed),
            Some(&cache_dir),
            false,
        );
        let att = snap.last_attempt.ok_or("expected RateLimited attempt")?;
        assert_eq!(att.kind, pace_core::RefreshAttemptKind::RateLimited);
        assert!(att.retry_after_unix_secs.is_some_and(|ts| ts > now));
        Ok(())
    }

    #[test]
    fn oauth_response_parses_caches_and_expires_reset_tokens()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            CLAUDE_OAUTH_USAGE_URL, CLAUDE_OAUTH_USER_AGENT, ClaudeOauthUsageCache,
            build_oauth_snapshot,
        };
        use pace_core::NonEmptyLabel;

        let now = 1_797_600_000_u64;
        assert_eq!(
            CLAUDE_OAUTH_USAGE_URL,
            "https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1"
        );
        assert_eq!(CLAUDE_OAUTH_USER_AGENT, "claude-code/2.1.357");

        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        fs::write(
            claude_dir.join(".credentials.json"),
            format!(
                r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-oat01-live","expiresAt":{},"subscriptionType":"pro"}}}}"#,
                (now + 3_600) * 1000
            ),
        )?;
        let body = serde_json::json!({
            "five_hour": { "utilization": 30.0, "resets_at": "2026-12-23T00:00:00Z" },
            "seven_day": { "utilization": 15.0, "resets_at": "2026-12-30T00:00:00Z" },
            "cedar_ember": {
                "eligible": true,
                "resets_left_total": 1,
                "next_grant_id": "opaque-next-id",
                "grants": [{
                    "id": "opaque-grant-id",
                    "label": "Holiday Reset",
                    "resets_left": 1,
                    "starts_at": now - 60,
                    "ends_at": now + 1_800,
                    "clears": ["five_hour", "seven_day"],
                    "paused": false,
                    "usable_now": true,
                    "use_requires_limit": false
                }]
            }
        });
        let curl_cmd = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("{body}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"),
                stderr: String::new(),
            })),
        );
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let snap = probe_with_cache_and_options(
            &fs_handle,
            &curl_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        let rt = snap.reset_tokens.ok_or("expected reset_tokens")?;
        assert_eq!(rt.available_count, 1);
        assert!(rt.usable_now);
        assert_eq!(
            rt.scope_label.as_ref().map(NonEmptyLabel::as_str),
            Some("5h & 7d")
        );
        assert_eq!(rt.earliest_expires_at_unix_secs, Some(now + 1_800));

        let cached_raw = fs::read_to_string(cache_dir.join("pace/claude-oauth-usage.json"))?;
        assert!(!cached_raw.contains("opaque-grant-id"));
        assert!(!cached_raw.contains("opaque-next-id"));

        // Once clock passes grant expiry, cached snapshot omits reset_tokens without refetching.
        let cached_parsed: ClaudeOauthUsageCache = serde_json::from_str(&cached_raw)?;
        let expired_snap = build_oauth_snapshot(
            &cached_parsed,
            SourceHealth::SnapshotCache,
            None,
            now + 1_800,
            Vec::new(),
            None,
        )
        .ok_or("expected snapshot")?;
        assert!(expired_snap.reset_tokens.is_none());
        Ok(())
    }

    #[test]
    fn oauth_malformed_cedar_ember_preserves_windows_and_fresh_statusline_keeps_cached_resets()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            CLAUDE_OAUTH_HTTP_MARKER, ClaudeOauthUsageCache, ClaudeSnapshotAuth,
            hash_cred_generation, parse_oauth_usage_response, probe_with_auth_and_options,
        };
        use pace_core::NonEmptyLabel;

        let now = 1_797_600_000_u64;
        let malformed_body = serde_json::json!({
            "five_hour": { "utilization": 40.0, "resets_at": "2026-12-23T00:00:00Z" },
            "seven_day": { "utilization": 18.0, "resets_at": "2026-12-30T00:00:00Z" },
            "cedar_ember": {
                "eligible": true,
                "grants": null,
                "cooldown_until": { "unexpected": "object" }
            }
        })
        .to_string();
        let parsed =
            parse_oauth_usage_response(&malformed_body, "Claude Pro".to_owned(), None, now)
                .ok_or("malformed cedar_ember must not fail usage response")?;
        assert_eq!(parsed.windows.len(), 2);
        assert!(parsed.reset_tokens.is_none());

        // Fresh statusline retains active reset_tokens from matching-fingerprint OAuth cache.
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        let cred_bytes = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-oat01-match","expiresAt":{},"subscriptionType":"pro"}}}}"#,
            (now + 3_600) * 1000
        );
        fs::write(claude_dir.join(".credentials.json"), cred_bytes.as_bytes())?;
        let fp = hash_cred_generation("file", cred_bytes.as_bytes());
        let oauth_cache = ClaudeOauthUsageCache {
            observed_at: now - 120,
            cred_fingerprint: Some(fp.clone()),
            plan_label: "Claude Pro".to_owned(),
            windows: parsed.windows,
            reset_tokens: Some(pace_core::ResetTokensSummary {
                available_count: 1,
                usable_now: true,
                requires_limit: false,
                earliest_expires_at_unix_secs: Some(now + 7_200),
                scope_label: Some(NonEmptyLabel::new("5h & 7d")?),
                redeem_hint: None,
            }),
        };
        let cache_json = serde_json::to_string(&oauth_cache)?;
        fs::write(cache_dir.join("pace/claude-oauth-usage.json"), cache_json)?;
        let sl_json = serde_json::json!({
            "observed_at": now - 10,
            "cred_fingerprint": fp,
            "rate_limits": { "five_hour": { "used_percentage": 55.0, "resets_at": now + 3_600 } }
        });
        fs::write(
            cache_dir.join("pace/claude-statusline.json"),
            sl_json.to_string(),
        )?;
        let no_curl = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("\n{CLAUDE_OAUTH_HTTP_MARKER}500\n"),
                stderr: String::new(),
            })),
        );
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let (snap, auth) = probe_with_auth_and_options(
            &fs_handle,
            &no_curl,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(snap.source_health, SourceHealth::LiveLocal);
        assert_eq!(
            snap.reset_tokens.as_ref().map(|rt| rt.available_count),
            Some(1)
        );
        assert_eq!(auth, ClaudeSnapshotAuth::OauthKeyed { fingerprint: fp });
        assert_eq!(no_curl.call_count("curl"), 0);
        // Switching credentials invalidates the cached OAuth reset token on the statusline snapshot.
        let other = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-oat01-other","expiresAt":{},"subscriptionType":"pro"}}}}"#,
            (now + 3_600) * 1000
        );
        fs::write(claude_dir.join(".credentials.json"), other.as_bytes())?;
        let (sw_snap, sw_auth) = probe_with_auth_and_options(
            &fs_handle,
            &no_curl,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert!(sw_snap.reset_tokens.is_none());
        assert_eq!(sw_auth, ClaudeSnapshotAuth::NonOauth);
        Ok(())
    }

    #[test]
    fn fresh_statusline_refreshes_stale_oauth_cache_for_reset_tokens()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            CLAUDE_OAUTH_HTTP_MARKER, ClaudeOauthCachedWindow, ClaudeOauthUsageCache,
            ClaudeSnapshotAuth, hash_cred_generation, probe_with_auth_and_options,
        };
        use pace_core::WindowDuration;

        let now = 1_797_600_000_u64;
        let tmp = TempDir::new()?;
        let (claude_dir, cache_dir) = (tmp.path().join(".claude"), tmp.path().join(".cache"));
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(cache_dir.join("pace"))?;
        let cred_bytes = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-oat01-live","expiresAt":{},"subscriptionType":"pro"}}}}"#,
            (now + 3_600) * 1000
        );
        fs::write(claude_dir.join(".credentials.json"), cred_bytes.as_bytes())?;
        let fp = hash_cred_generation("file", cred_bytes.as_bytes());
        let sl = serde_json::json!({
            "observed_at": now - 10,
            "cred_fingerprint": fp,
            "rate_limits": { "five_hour": { "used_percentage": 55.0, "resets_at": now + 3_600 } }
        });
        fs::write(
            cache_dir.join("pace/claude-statusline.json"),
            sl.to_string(),
        )?;
        let oauth_body = serde_json::json!({
            "five_hour": { "utilization": 55.0, "resets_at": "2026-12-23T00:00:00Z" },
            "cedar_ember": { "eligible": true, "grants": [{ "resets_left": 1, "ends_at": now + 7_200, "usable_now": true }] }
        });
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let probe_age = |age_secs: u64, reset_tokens| -> Result<_, Box<dyn std::error::Error>> {
            let entry = ClaudeOauthUsageCache {
                observed_at: now - age_secs,
                cred_fingerprint: Some(fp.clone()),
                plan_label: "Claude Pro".to_owned(),
                windows: vec![ClaudeOauthCachedWindow {
                    kind: WindowKind::Weekly7d,
                    pool_label: None,
                    used_percentage: 20.0,
                    resets_at: Some(now + 86_400),
                    window_secs: WindowDuration::WEEKLY_7D.as_secs(),
                }],
                reset_tokens,
            };
            fs::write(
                cache_dir.join("pace/claude-oauth-usage.json"),
                serde_json::to_string(&entry)?,
            )?;
            let cmd = FakeCmd::new(
                None,
                Some(Ok(CommandOutput {
                    exit_code: 0,
                    stdout: format!("{oauth_body}\n{CLAUDE_OAUTH_HTTP_MARKER}200\n"),
                    stderr: String::new(),
                })),
            );
            let res = probe_with_auth_and_options(
                &fs_handle,
                &cmd,
                &VirtualClock::new(now),
                &CacheLoad::Missing,
                Some(&cache_dir),
                false,
            );
            Ok((res, cmd.call_count("curl")))
        };

        let cached_reset = pace_core::ResetTokensSummary {
            available_count: 2,
            usable_now: true,
            requires_limit: false,
            earliest_expires_at_unix_secs: Some(now + 7_200),
            scope_label: None,
            redeem_hint: None,
        };
        // At 600s (> 300s normal TTL, <= 900s background TTL), fresh statusline skips curl.
        let ((snap_600, _), calls_600) = probe_age(600, Some(cached_reset))?;
        assert_eq!(calls_600, 0);
        assert_eq!(snap_600.reset_tokens.map(|rt| rt.available_count), Some(2));
        // At 901s (> 900s background TTL), fresh statusline triggers one background OAuth refresh.
        let ((snap, auth), calls_901) = probe_age(901, None)?;
        assert_eq!(calls_901, 1);
        assert_eq!(snap.source_health, SourceHealth::LiveLocal);
        assert_eq!(snap.reset_tokens.map(|rt| rt.available_count), Some(1));
        assert_eq!(auth, ClaudeSnapshotAuth::OauthKeyed { fingerprint: fp });
        Ok(())
    }

    #[test]
    fn statusline_plan_label_defaults_neutral_inherits_oauth_tier_and_resets_on_signout()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            ClaudeOauthCachedWindow, ClaudeOauthUsageCache, ClaudeSnapshotAuth,
            hash_cred_generation, probe_with_auth_and_options,
        };
        use pace_core::WindowDuration;

        let now = 1_797_650_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_dir = tmp.path().join(".cache");
        let pace_cache = cache_dir.join("pace");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(&pace_cache)?;
        fs::write(
            pace_cache.join("claude-statusline.json"),
            format!(
                r#"{{"observed_at":{now},"rate_limits":{{"five_hour":{{"used_percentage":15.0,"resets_at":{}}}}}}}"#,
                now + 7_200
            ),
        )?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let no_cmd = crate::NullCommandRunner;

        // 1. Without OAuth credentials, statusline uses neutral "Claude" and NonOauth auth.
        let (no_oauth_snap, no_oauth_auth) = probe_with_auth_and_options(
            &fs_handle,
            &no_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(no_oauth_auth, ClaudeSnapshotAuth::NonOauth);
        let ProviderState::Active { plan_label, .. } = no_oauth_snap.state else {
            return Err("expected Active statusline snapshot".into());
        };
        assert_eq!(plan_label.as_str(), "Claude");

        // 2. Matching OAuth cache upgrades statusline plan_label to "Claude Max" with OauthKeyed auth.
        let cred_a = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-oat01-max","expiresAt":{},"subscriptionType":"max"}}}}"#,
            (now + 3_600) * 1000
        );
        fs::write(claude_dir.join(".credentials.json"), cred_a.as_bytes())?;
        let fp_a = hash_cred_generation("file", cred_a.as_bytes());
        fs::write(
            pace_cache.join("claude-statusline.json"),
            format!(
                r#"{{"observed_at":{now},"cred_fingerprint":"{fp_a}","rate_limits":{{"five_hour":{{"used_percentage":15.0,"resets_at":{}}}}}}}"#,
                now + 7_200
            ),
        )?;
        let oauth_entry = ClaudeOauthUsageCache {
            observed_at: now - 30,
            cred_fingerprint: Some(fp_a.clone()),
            plan_label: "Claude Max".to_owned(),
            windows: vec![ClaudeOauthCachedWindow {
                kind: WindowKind::Rolling5h,
                pool_label: None,
                used_percentage: 20.0,
                resets_at: Some(now + 7_200),
                window_secs: WindowDuration::ROLLING_5H.as_secs(),
            }],
            reset_tokens: None,
        };
        fs::write(
            pace_cache.join("claude-oauth-usage.json"),
            serde_json::to_string(&oauth_entry)?,
        )?;
        let (max_snap, max_auth) = probe_with_auth_and_options(
            &fs_handle,
            &no_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(
            max_auth,
            ClaudeSnapshotAuth::OauthKeyed { fingerprint: fp_a }
        );
        let ProviderState::Active { plan_label, .. } = max_snap.state else {
            return Err("expected Active OAuth-enriched statusline snapshot".into());
        };
        assert_eq!(plan_label.as_str(), "Claude Max");

        // 3. Removing credentials reverts plan_label back to neutral "Claude" and NonOauth auth.
        fs::remove_file(claude_dir.join(".credentials.json"))?;
        let (signed_out_snap, signed_out_auth) = probe_with_auth_and_options(
            &fs_handle,
            &no_cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(signed_out_auth, ClaudeSnapshotAuth::NonOauth);
        let ProviderState::Active { plan_label, .. } = signed_out_snap.state else {
            return Err("expected Active snapshot after signout".into());
        };
        assert_eq!(plan_label.as_str(), "Claude");
        Ok(())
    }

    #[test]
    fn corrupt_or_oversized_primary_statusline_falls_back_to_legacy_rex_quota()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::load_statusline_cache;
        let now = 1_797_700_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let cache_dir = tmp.path().join(".cache");
        let pace_dir = cache_dir.join("pace");
        let legacy_dir = cache_dir.join("rex-quota");
        fs::create_dir_all(&pace_dir)?;
        fs::create_dir_all(&legacy_dir)?;
        let primary = pace_dir.join("claude-statusline.json");
        let legacy = legacy_dir.join("claude-statusline.json");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        // Corrupt primary with no fallback returns error.
        fs::write(&primary, "{not-json")?;
        assert!(load_statusline_cache(&fs_handle, &tmp.path().to_string_lossy(), now).is_err());

        // Valid fresh legacy fallback recovers from corrupt primary.
        let valid_legacy = format!(
            r#"{{"observed_at":{now},"rate_limits":{{"five_hour":{{"used_percentage":33.0,"resets_at":{}}}}}}}"#,
            now + 3_600
        );
        fs::write(&legacy, &valid_legacy)?;
        let loaded = load_statusline_cache(&fs_handle, &tmp.path().to_string_lossy(), now)?
            .ok_or("expected legacy fallback")?;
        assert_eq!(loaded.observed_at, now);

        // Oversized primary (> 64 KiB) also falls back to legacy.
        let big = format!(r#"{{"observed_at":{now},"pad":"{}"}}"#, "x".repeat(70_000));
        fs::write(&primary, big)?;
        let loaded_big = load_statusline_cache(&fs_handle, &tmp.path().to_string_lossy(), now)?
            .ok_or("expected legacy fallback for oversized primary")?;
        assert_eq!(loaded_big.observed_at, now);

        // Unix symlink primary falls back to legacy.
        #[cfg(unix)]
        {
            fs::remove_file(&primary)?;
            std::os::unix::fs::symlink(&legacy, &primary)?;
            let loaded_sym = load_statusline_cache(&fs_handle, &tmp.path().to_string_lossy(), now)?
                .ok_or("expected legacy fallback for symlink primary")?;
            assert_eq!(loaded_sym.observed_at, now);
        }
        Ok(())
    }

    #[test]
    fn attribution_filters_synthetic_model_and_breaks_ties_strictly()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::parse_claude_attribution;
        let now = 1_797_702_200_u64;
        let tmp = tempfile::TempDir::new()?;
        let proj = tmp.path().join(".claude/projects/-src-pace");
        fs::create_dir_all(&proj)?;
        let body = concat!(
            r#"{"timestamp":"2026-12-19T17:40:00Z","cwd":"/src/fake","message":{"id":"syn-1","model":"<synthetic>","usage":{"input_tokens":999999,"output_tokens":999999}}}"#,
            "\n",
            r#"{"timestamp":"2026-12-19T17:41:00Z","cwd":"/src/alpha","message":{"id":"m-1","model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":50}}}"#,
            "\n",
            r#"{"timestamp":"2026-12-19T17:42:00Z","cwd":"/src/beta","message":{"id":"m-1","model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":50}}}"#,
            "\n",
        );
        fs::write(proj.join("s1.jsonl"), body)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let (attr, spark) = parse_claude_attribution(
            &fs_handle,
            &tmp.path().join(".claude").to_string_lossy(),
            now,
        );
        let attr = attr.ok_or("expected attribution")?;
        assert_eq!(attr.top_model.as_str(), "claude-sonnet-4-6");
        assert_eq!(attr.top_project.as_str(), "alpha");
        assert_ne!(spark, [] as [u8; 0]);
        Ok(())
    }

    #[test]
    fn unlabelled_and_mismatched_statusline_never_inherit_oauth_metadata()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            CLAUDE_OAUTH_HTTP_MARKER, ClaudeOauthCachedWindow, ClaudeOauthUsageCache,
            ClaudeSnapshotAuth, hash_cred_generation, probe_with_auth_and_options,
        };
        use pace_core::WindowDuration;

        let now = 1_797_700_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let (claude_dir, cache_dir) = (tmp.path().join(".claude"), tmp.path().join(".cache"));
        let pace_cache = cache_dir.join("pace");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(&pace_cache)?;
        let cred_b = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-oat01-acct-b","expiresAt":{},"subscriptionType":"max"}}}}"#,
            (now + 3_600) * 1000
        );
        fs::write(claude_dir.join(".credentials.json"), cred_b.as_bytes())?;
        let fp_b = hash_cred_generation("file", cred_b.as_bytes());
        let oauth_b = ClaudeOauthUsageCache {
            observed_at: now - 30,
            cred_fingerprint: Some(fp_b.clone()),
            plan_label: "Claude Max".to_owned(),
            windows: vec![ClaudeOauthCachedWindow {
                kind: WindowKind::Rolling5h,
                pool_label: None,
                used_percentage: 81.0,
                resets_at: Some(now + 7_200),
                window_secs: WindowDuration::ROLLING_5H.as_secs(),
            }],
            reset_tokens: Some(pace_core::ResetTokensSummary {
                available_count: 2,
                usable_now: true,
                requires_limit: false,
                earliest_expires_at_unix_secs: Some(now + 7_200),
                scope_label: None,
                redeem_hint: None,
            }),
        };
        fs::write(
            pace_cache.join("claude-oauth-usage.json"),
            serde_json::to_string(&oauth_b)?,
        )?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cmd = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("\n{CLAUDE_OAUTH_HTTP_MARKER}500\n"),
                stderr: String::new(),
            })),
        );

        // 1. Fresh unlabelled statusline stays neutral, inherits no OAuth metadata, and skips curl.
        fs::write(
            pace_cache.join("claude-statusline.json"),
            format!(
                r#"{{"observed_at":{now},"rate_limits":{{"five_hour":{{"used_percentage":12.0,"resets_at":{}}}}}}}"#,
                now + 7_200
            ),
        )?;
        let (unlab_snap, unlab_auth) = probe_with_auth_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(unlab_auth, ClaudeSnapshotAuth::NonOauth);
        assert!(unlab_snap.reset_tokens.is_none());
        assert_eq!(cmd.call_count("curl"), 0);
        assert_active_plan_and_pct(&unlab_snap, "Claude", 12)?;

        // 2. Statusline stamped with Account A yields completely to Account B's OAuth snapshot.
        fs::write(
            pace_cache.join("claude-statusline.json"),
            format!(
                r#"{{"observed_at":{now},"cred_fingerprint":"sha256:acct-a","rate_limits":{{"five_hour":{{"used_percentage":12.0,"resets_at":{}}}}}}}"#,
                now + 7_200
            ),
        )?;
        let (b_snap, b_auth) = probe_with_auth_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(b_auth, ClaudeSnapshotAuth::OauthKeyed { fingerprint: fp_b });
        assert_active_plan_and_pct(&b_snap, "Claude Max", 81)
    }

    fn assert_active_plan_and_pct(
        snap: &pace_core::ProviderSnapshot,
        expected_plan: &str,
        expected_pct: u8,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &snap.state
        else {
            return Err("expected Active snapshot".into());
        };
        assert_eq!(plan_label.as_str(), expected_plan);
        assert_eq!(windows[0].used.percent_rounded(), expected_pct);
        Ok(())
    }

    #[test]
    fn statusline_hook_enforces_monotonicity_tolerates_bad_fields_and_preserves_limits()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{cache_claude_statusline_rate_limits_in_dir, load_statusline_cache};

        let tmp = TempDir::new()?;
        let pace_dir = tmp.path().join(".cache/pace");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let t0 = 1_797_700_000_u64;
        let short_reset = t0 + 10_000;
        let weekly_reset = t0 + 400_000;

        // 1. Busy session writes 80% (5h) and 40% (7d).
        let busy = format!(
            r#"{{"rate_limits":{{"five_hour":{{"used_percentage":80.0,"resets_at":{short_reset}}},"seven_day":{{"used_percentage":40.0,"resets_at":{weekly_reset}}}}}}}"#
        );
        assert!(cache_claude_statusline_rate_limits_in_dir(
            &busy, &pace_dir, None, t0
        )?);

        // 2. Idle session redraws with lower 20% for same 5h reset (#114): must NOT downgrade or bump timestamp.
        let idle = format!(
            r#"{{"rate_limits":{{"five_hour":{{"used_percentage":20.0,"resets_at":{short_reset}}},"seven_day":{{"used_percentage":15.0,"resets_at":{weekly_reset}}}}}}}"#
        );
        assert!(!cache_claude_statusline_rate_limits_in_dir(
            &idle,
            &pace_dir,
            None,
            t0 + 60
        )?);
        let after_idle = load_statusline_cache(&fs_handle, &tmp.path().to_string_lossy(), t0 + 60)?
            .ok_or("expected cached limits after idle")?;
        assert_eq!(after_idle.observed_at, t0);
        let l1 = after_idle.rate_limits.as_ref().ok_or("missing limits")?;
        assert_eq!(
            l1.five_hour
                .map(|w| super::statusline_pct_ppm(w.used_percentage)),
            Some(800_000)
        );
        assert_eq!(
            l1.seven_day
                .map(|w| super::statusline_pct_ppm(w.used_percentage)),
            Some(400_000)
        );

        // 3. Empty `rate_limits: {}` must NOT wipe captured limits (#122).
        assert!(!cache_claude_statusline_rate_limits_in_dir(
            r#"{"rate_limits":{}}"#,
            &pace_dir,
            None,
            t0 + 120
        )?);

        // 4. Null percentage in one window + ISO string resets_at in the sibling (#119) preserves both!
        let mixed = r#"{"rate_limits":{"five_hour":{"used_percentage":null,"resets_at":"bad"},"seven_day":{"used_percentage":55.0,"resets_at":"2026-12-26T00:00:00Z","extra":true},"future_field":[1,2]}}"#;
        assert!(cache_claude_statusline_rate_limits_in_dir(
            mixed,
            &pace_dir,
            None,
            t0 + 180
        )?);
        let after_mixed =
            load_statusline_cache(&fs_handle, &tmp.path().to_string_lossy(), t0 + 180)?
                .ok_or("expected cached limits after mixed payload")?;
        let l2 = after_mixed.rate_limits.as_ref().ok_or("missing limits")?;
        assert_eq!(
            l2.five_hour
                .map(|w| super::statusline_pct_ppm(w.used_percentage)),
            Some(800_000)
        );
        assert_eq!(l2.five_hour.and_then(|w| w.observed_at), Some(t0));
        assert_eq!(
            l2.seven_day
                .map(|w| super::statusline_pct_ppm(w.used_percentage)),
            Some(550_000)
        );
        assert!(l2.seven_day.and_then(|w| w.resets_at).is_some());
        assert_eq!(l2.seven_day.and_then(|w| w.observed_at), Some(t0 + 180));

        // 5. Newer reset cycle legitimately accepts a lower percentage (e.g., 5% after rollover).
        let next_cycle = format!(
            r#"{{"rate_limits":{{"five_hour":{{"used_percentage":5.0,"resets_at":{}}}}}}}"#,
            short_reset + 18_000
        );
        assert!(cache_claude_statusline_rate_limits_in_dir(
            &next_cycle,
            &pace_dir,
            None,
            t0 + 200
        )?);
        let after_rollover =
            load_statusline_cache(&fs_handle, &tmp.path().to_string_lossy(), t0 + 200)?
                .ok_or("expected cached limits after rollover")?;
        let l3 = after_rollover
            .rate_limits
            .as_ref()
            .ok_or("missing limits")?;
        assert_eq!(
            l3.five_hour
                .map(|w| super::statusline_pct_ppm(w.used_percentage)),
            Some(50_000)
        );
        Ok(())
    }

    #[test]
    fn statusline_reader_tolerates_null_window_and_iso_resets_at_on_disk()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::load_statusline_cache;
        let tmp = TempDir::new()?;
        let pace_dir = tmp.path().join(".cache/pace");
        fs::create_dir_all(&pace_dir)?;
        let now = 1_797_700_000_u64;
        fs::write(
            pace_dir.join("claude-statusline.json"),
            format!(
                r#"{{"observed_at":{now},"rate_limits":{{"five_hour":{{"used_percentage":null,"resets_at":"not-a-ts"}},"seven_day":{{"used_percentage":62.0,"resets_at":"2026-12-25T12:00:00Z","unexpected":1}}}}}}"#
            ),
        )?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let loaded = load_statusline_cache(&fs_handle, &tmp.path().to_string_lossy(), now)?
            .ok_or("expected lenient parse")?;
        let limits = loaded.rate_limits.ok_or("missing limits")?;
        assert!(limits.five_hour.is_none());
        let w7 = limits.seven_day.ok_or("missing seven_day")?;
        assert_eq!(super::statusline_pct_ppm(w7.used_percentage), 620_000);
        assert!(w7.resets_at.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn claude_attribution_ignores_symlinked_subagent_dirs_cycles_and_leaves()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        let now = 1_797_700_000_u64;
        let home = TempDir::new()?;
        let ext = TempDir::new()?;
        let sub_dir = home.path().join(".claude/projects/demo/sess-1/subagents");
        fs::create_dir_all(&sub_dir)?;
        let line = |id: &str, cwd: &str, out: u64| {
            format!(
                r#"{{"timestamp":"2026-12-19T17:00:00Z","cwd":"{cwd}","message":{{"id":"{id}","model":"claude-sonnet-4-6","usage":{{"input_tokens":10,"output_tokens":{out}}}}}}}"#
            )
        };
        fs::write(sub_dir.join("legit.jsonl"), line("m1", "/work/legit", 100))?;
        fs::write(
            ext.path().join("leak.jsonl"),
            line("m2", "/work/escaped", 50_000),
        )?;
        symlink(ext.path(), sub_dir.join("ext-dir"))?;
        symlink(&sub_dir, sub_dir.join("cycle"))?;
        symlink(ext.path().join("leak.jsonl"), sub_dir.join("link.jsonl"))?;

        let fs_handle = RealFileSystem::with_home(home.path().to_string_lossy().into_owned());
        let claude_dir = home.path().join(".claude");
        let files =
            super::collect_recent_claude_jsonl(&fs_handle, &claude_dir.to_string_lossy(), now);
        assert_eq!(files.len(), 1);
        assert!(files[0].1.ends_with("legit.jsonl"));
        let (summary, _) =
            super::parse_claude_attribution(&fs_handle, &claude_dir.to_string_lossy(), now);
        let summary = summary.ok_or("expected legit attribution summary")?;
        assert_eq!(summary.top_project.as_str(), "legit");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn statusline_hook_refuses_symlinked_cache_parent_or_leaf_dir()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        let now = 1_797_700_000_u64;
        let home = TempDir::new()?;
        let real_target = TempDir::new()?;
        let sentinel = real_target.path().join("last-snapshot.json");
        fs::write(&sentinel, "keep-sentinel")?;
        let payload = format!(
            r#"{{"rate_limits":{{"five_hour":{{"used_percentage":42.0,"resets_at":{}}}}}}}"#,
            now + 3_600
        );

        let link_parent = home.path().join("link-cache");
        symlink(real_target.path(), &link_parent)?;
        assert!(
            super::cache_claude_statusline_rate_limits_in_dir(
                &payload,
                &link_parent.join("pace"),
                None,
                now,
            )
            .is_err()
        );
        assert!(!real_target.path().join("pace").exists());

        let real_cache = home.path().join(".cache");
        fs::create_dir_all(&real_cache)?;
        let link_leaf = real_cache.join("pace");
        symlink(real_target.path(), &link_leaf)?;
        assert!(
            super::cache_claude_statusline_rate_limits_in_dir(&payload, &link_leaf, None, now)
                .is_err()
        );
        assert!(!real_target.path().join("claude-statusline.lock").exists());
        assert!(!real_target.path().join("claude-statusline.json").exists());
        assert_eq!(fs::read_to_string(&sentinel)?, "keep-sentinel");
        Ok(())
    }

    #[test]
    fn statusline_hook_separates_unlabelled_and_identified_accounts()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{cache_claude_statusline_rate_limits_in_dir, load_statusline_cache};

        let tmp = TempDir::new()?;
        let pace_dir = tmp.path().join(".cache/pace");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let t0 = 1_797_700_000_u64;
        let reset = t0 + 10_000;
        let mk = |pct: f64| {
            format!(
                r#"{{"rate_limits":{{"five_hour":{{"used_percentage":{pct},"resets_at":{reset}}}}}}}"#
            )
        };

        assert!(cache_claude_statusline_rate_limits_in_dir(
            &mk(90.0),
            &pace_dir,
            None,
            t0
        )?);
        assert!(cache_claude_statusline_rate_limits_in_dir(
            &mk(10.0),
            &pace_dir,
            Some("fp-a"),
            t0 + 10,
        )?);
        let after_a = load_statusline_cache(&fs_handle, &tmp.path().to_string_lossy(), t0 + 10)?
            .ok_or("missing fp-a cache")?;
        assert_eq!(after_a.cred_fingerprint.as_deref(), Some("fp-a"));
        assert_eq!(
            after_a
                .rate_limits
                .and_then(|l| l.five_hour)
                .map(|w| super::statusline_pct_ppm(w.used_percentage)),
            Some(100_000)
        );

        assert!(cache_claude_statusline_rate_limits_in_dir(
            &mk(90.0),
            &pace_dir,
            Some("fp-a"),
            t0 + 20,
        )?);
        assert!(cache_claude_statusline_rate_limits_in_dir(
            &mk(15.0),
            &pace_dir,
            None,
            t0 + 30,
        )?);
        let after_anon = load_statusline_cache(&fs_handle, &tmp.path().to_string_lossy(), t0 + 30)?
            .ok_or("missing unlabelled cache")?;
        assert_eq!(after_anon.cred_fingerprint, None);
        assert_eq!(
            after_anon
                .rate_limits
                .and_then(|l| l.five_hour)
                .map(|w| super::statusline_pct_ppm(w.used_percentage)),
            Some(150_000)
        );
        Ok(())
    }

    #[test]
    fn statusline_hook_rejects_expired_incoming_reset_over_live_reading()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{cache_claude_statusline_rate_limits_in_dir, load_statusline_cache};

        let tmp = TempDir::new()?;
        let pace_dir = tmp.path().join(".cache/pace");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let t0 = 1_797_700_000_u64;

        let expired_only = format!(
            r#"{{"rate_limits":{{"five_hour":{{"used_percentage":95.0,"resets_at":{}}}}}}}"#,
            t0 - 10
        );
        assert!(!cache_claude_statusline_rate_limits_in_dir(
            &expired_only,
            &pace_dir,
            None,
            t0,
        )?);

        assert!(cache_claude_statusline_rate_limits_in_dir(
            r#"{"rate_limits":{"five_hour":{"used_percentage":80.0}}}"#,
            &pace_dir,
            None,
            t0,
        )?);
        let delayed_expired = format!(
            r#"{{"rate_limits":{{"five_hour":{{"used_percentage":95.0,"resets_at":{}}}}}}}"#,
            t0 + 10
        );
        assert!(!cache_claude_statusline_rate_limits_in_dir(
            &delayed_expired,
            &pace_dir,
            None,
            t0 + 60,
        )?);
        let loaded = load_statusline_cache(&fs_handle, &tmp.path().to_string_lossy(), t0 + 60)?
            .ok_or("expected preserved live reading")?;
        let snap = super::build_statusline_snapshot(
            &loaded,
            SourceHealth::LiveLocal,
            None,
            t0 + 60,
            Vec::new(),
            None,
        )
        .ok_or("expected active snapshot")?;
        let ProviderState::Active { windows, .. } = snap.state else {
            return Err("expected Active snapshot".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), 80);
        Ok(())
    }

    #[test]
    fn statusline_fresh_sibling_does_not_suppress_oauth_for_stale_window()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            CLAUDE_OAUTH_HTTP_MARKER, ClaudeOauthCachedWindow, ClaudeOauthUsageCache,
            hash_cred_generation, probe_with_auth_and_options,
        };
        use pace_core::WindowDuration;

        let now = 1_797_700_000_u64;
        let home = TempDir::new()?;
        let claude_dir = home.path().join(".claude");
        let cache_dir = home.path().join(".cache");
        let pace_dir = cache_dir.join("pace");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(&pace_dir)?;
        let cred_raw = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"test-oauth-tok-fresh","expiresAt":{},"subscriptionType":"pro"}}}}"#,
            (now + 3_600) * 1000
        );
        fs::write(claude_dir.join(".credentials.json"), cred_raw.as_bytes())?;
        let fp = hash_cred_generation("file", cred_raw.as_bytes());
        fs::write(
            pace_dir.join("claude-statusline.json"),
            format!(
                r#"{{"observed_at":{now},"cred_fingerprint":"{fp}","rate_limits":{{"five_hour":{{"used_percentage":25.0,"resets_at":{},"observed_at":{now}}},"seven_day":{{"used_percentage":12.0,"resets_at":{},"observed_at":{}}}}}}}"#,
                now + 10_000,
                now + 400_000,
                now - 7_200,
            ),
        )?;
        let oauth_cache = ClaudeOauthUsageCache {
            observed_at: now - 600,
            plan_label: "Claude Pro".to_owned(),
            cred_fingerprint: Some(fp),
            windows: vec![
                ClaudeOauthCachedWindow {
                    kind: WindowKind::Rolling5h,
                    pool_label: None,
                    used_percentage: 50.0,
                    resets_at: Some(now + 10_000),
                    window_secs: WindowDuration::ROLLING_5H.as_secs(),
                },
                ClaudeOauthCachedWindow {
                    kind: WindowKind::Weekly7d,
                    pool_label: None,
                    used_percentage: 70.0,
                    resets_at: Some(now + 400_000),
                    window_secs: WindowDuration::WEEKLY_7D.as_secs(),
                },
            ],
            reset_tokens: None,
        };
        fs::write(
            pace_dir.join("claude-oauth-usage.json"),
            serde_json::to_string(&oauth_cache)?,
        )?;
        let fs_handle = RealFileSystem::with_home(home.path().to_string_lossy().into_owned());
        let cmd = FakeCmd::new(
            None,
            Some(Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("\n{CLAUDE_OAUTH_HTTP_MARKER}500\n"),
                stderr: String::new(),
            })),
        );
        let (snap, _) = probe_with_auth_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_dir),
            false,
        );
        assert_eq!(
            cmd.call_count("curl"),
            1,
            "stale 7d sibling must not skip live OAuth refresh"
        );
        assert_ne!(snap.source_health, SourceHealth::LiveLocal);
        let ProviderState::Active { windows, .. } = snap.state else {
            return Err("expected Active snapshot".into());
        };
        assert_eq!(windows[1].used.percent_rounded(), 70);
        Ok(())
    }

    #[test]
    fn corrupt_primary_statusline_not_masked_by_expired_legacy_fallback_but_recovers_on_fresh()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{load_statusline_cache, probe_with_auth_and_options};

        let now = 1_797_700_000_u64;
        let home = TempDir::new()?;
        let pace_dir = home.path().join(".cache/pace");
        let legacy_dir = home.path().join(".cache/rex-quota");
        fs::create_dir_all(&pace_dir)?;
        fs::create_dir_all(&legacy_dir)?;
        fs::create_dir_all(home.path().join(".claude"))?;
        fs::write(pace_dir.join("claude-statusline.json"), "{corrupt-primary")?;

        // 1. Expired valid legacy fallback must NOT silence the corrupt primary error.
        let expired_ts = now - super::STATUSLINE_STALE_SECS - 600;
        fs::write(
            legacy_dir.join("claude-statusline.json"),
            format!(
                r#"{{"observed_at":{expired_ts},"rate_limits":{{"five_hour":{{"used_percentage":15.0,"resets_at":{}}}}}}}"#,
                expired_ts + 10_000
            ),
        )?;
        let fs_handle = RealFileSystem::with_home(home.path().to_string_lossy().into_owned());
        assert!(
            load_statusline_cache(&fs_handle, &home.path().to_string_lossy(), now).is_err(),
            "expired legacy file must not mask corrupt primary statusline"
        );
        let (deg_snap, _) = probe_with_auth_and_options(
            &fs_handle,
            &FakeCmd::new(None, None),
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            None,
            false,
        );
        assert!(matches!(deg_snap.state, ProviderState::Degraded { .. }));

        // 2. Fresh valid legacy fallback still recovers cleanly over a corrupt primary.
        fs::write(
            legacy_dir.join("claude-statusline.json"),
            format!(
                r#"{{"observed_at":{now},"rate_limits":{{"five_hour":{{"used_percentage":33.0,"resets_at":{}}}}}}}"#,
                now + 10_000
            ),
        )?;
        let loaded = load_statusline_cache(&fs_handle, &home.path().to_string_lossy(), now)?
            .ok_or("expected fresh legacy recovery")?;
        assert_eq!(
            loaded
                .rate_limits
                .and_then(|l| l.five_hour)
                .map(|w| super::statusline_pct_ppm(w.used_percentage)),
            Some(330_000)
        );
        Ok(())
    }
}
