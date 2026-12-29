use crate::cache::{CacheLoad, join_path, probe_local_only_with_cache};
use crate::spend::{
    CachedSpendEvent, CandidateFile, DateMapper, ParsedCachedFile, is_read_failure,
    is_real_dir_checked, parse_json_timestamp_unix, path_basename, push_candidate_if_recent,
    replay_extra_events, resolve_real_dir_under,
};
use pace_core::{
    Clock, CommandRunner, FileSystem, FsError, ProviderId, ProviderSnapshot, TokenCounts,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

const KIMI_META_MAX_BYTES: usize = 64 * 1024;
const KIMI_ROOT_NAMES: [&str; 2] = [".kimi", ".kimi-code"];
const KIMI_HINT: &str = "Kimi CLI detected; run `pace budget set kimi <usd>/month` to track local spend or `pace auth set kimi` for balance polling.";

#[derive(Debug, Default, Deserialize)]
struct KimiSessionMeta {
    #[serde(default)]
    work_dir: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct KimiTokenUsage {
    #[serde(default)]
    input_other: u64,
    #[serde(default)]
    output: u64,
    #[serde(default)]
    input_cache_read: u64,
    #[serde(default)]
    input_cache_creation: u64,
}

impl KimiTokenUsage {
    const fn to_token_counts(&self) -> TokenCounts {
        TokenCounts {
            input: self.input_other,
            output: self.output,
            cache_read: self.input_cache_read,
            cache_write: self.input_cache_creation,
            reasoning: 0,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct KimiStatusPayload {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    timestamp: Option<serde_json::Value>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    token_usage: Option<KimiTokenUsage>,
    #[serde(default)]
    payload: Option<Box<Self>>,
}

#[derive(Debug, Deserialize)]
struct KimiWireLine {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    timestamp: Option<serde_json::Value>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    token_usage: Option<KimiTokenUsage>,
    #[serde(default)]
    params: Option<KimiStatusPayload>,
    #[serde(default)]
    payload: Option<KimiStatusPayload>,
    #[serde(default)]
    message: Option<KimiStatusPayload>,
}

struct KimiStatusUpdate {
    ts: Option<u64>,
    msg_id: Option<String>,
    model: Option<String>,
    tokens: TokenCounts,
}

struct KimiMsgAcc {
    ts_unix_secs: u64,
    has_explicit_ts: bool,
    model: Option<String>,
    tokens: TokenCounts,
}

/// Returns the first detected local Kimi CLI config directory without reading secrets.
#[must_use]
pub(crate) fn detect_local_kimi_path(fs: &dyn FileSystem) -> Option<String> {
    let home = fs.home_dir()?;
    for root in KIMI_ROOT_NAMES {
        let path = join_path(home, &[root]);
        if fs.is_dir(&path) {
            return Some(path);
        }
    }
    None
}

/// Probes local Kimi CLI presence and optional `usage.json` cache fallback.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    _cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    probe_local_only_with_cache(
        ProviderId::Kimi,
        detect_local_kimi_path(fs),
        KIMI_HINT,
        clock,
        cache,
    )
}

fn kimi_aux_path(fs: &dyn FileSystem, session_dir: &str) -> Option<String> {
    for name in ["state.json", "metadata.json"] {
        let candidate = join_path(session_dir, &[name]);
        if fs.file_mtime_nanos(&candidate).is_ok() {
            return Some(candidate);
        }
    }
    None
}

fn kimi_session_dir_from_wire(wire_path: &str) -> Option<String> {
    let parent = Path::new(wire_path).parent()?;
    let session_dir = if parent.file_name().and_then(std::ffi::OsStr::to_str) == Some("main")
        && parent
            .parent()
            .and_then(Path::file_name)
            .and_then(std::ffi::OsStr::to_str)
            == Some("agents")
    {
        parent.parent()?.parent()?
    } else {
        parent
    };
    Some(session_dir.to_string_lossy().into_owned())
}

fn read_kimi_session_meta(
    fs: &dyn FileSystem,
    wire_path: &str,
) -> (String, Option<String>, bool, bool) {
    let Some(session_dir) = kimi_session_dir_from_wire(wire_path) else {
        return ("kimi".to_owned(), None, true, false);
    };
    for name in ["state.json", "metadata.json"] {
        let meta_path = join_path(&session_dir, &[name]);
        match fs.read_regular_bytes_bounded(&meta_path, KIMI_META_MAX_BYTES) {
            Ok((bytes, truncated)) => {
                if truncated {
                    return ("kimi".to_owned(), None, true, false);
                }
                if let Ok(meta) = serde_json::from_slice::<KimiSessionMeta>(&bytes) {
                    let project = meta
                        .work_dir
                        .as_deref()
                        .or(meta.cwd.as_deref())
                        .and_then(path_basename)
                        .unwrap_or_else(|| "kimi".to_owned());
                    let model = meta
                        .model
                        .map(|m| m.trim().to_owned())
                        .filter(|m| !m.is_empty());
                    return (project, model, true, false);
                }
            }
            Err(FsError::NotFound(_)) => {}
            Err(err) => return ("kimi".to_owned(), None, false, is_read_failure(&err)),
        }
    }
    ("kimi".to_owned(), None, true, false)
}

fn collect_kimi_root_files(
    fs: &dyn FileSystem,
    home: &str,
    root_name: &str,
    cutoff_secs: u64,
    partial: &mut bool,
) -> Vec<CandidateFile> {
    let Some(sessions_dir) = resolve_real_dir_under(fs, home, &[root_name, "sessions"], partial)
    else {
        return Vec::new();
    };
    let Ok(hashes) = fs.list_dir(&sessions_dir).map_err(|err| {
        if is_read_failure(&err) {
            *partial = true;
        }
    }) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for hash_entry in hashes {
        let hash_dir = join_path(&sessions_dir, &[&hash_entry]);
        if !is_real_dir_checked(fs, &hash_dir, partial) {
            continue;
        }
        let Ok(sessions) = fs.list_dir(&hash_dir).map_err(|err| {
            if is_read_failure(&err) {
                *partial = true;
            }
        }) else {
            continue;
        };
        for sess_entry in sessions {
            let sess_dir = join_path(&hash_dir, &[&sess_entry]);
            if !is_real_dir_checked(fs, &sess_dir, partial) {
                continue;
            }
            let aux = kimi_aux_path(fs, &sess_dir);
            let direct_wire = join_path(&sess_dir, &["wire.jsonl"]);
            push_candidate_if_recent(
                fs,
                direct_wire,
                aux.as_deref(),
                cutoff_secs,
                &mut found,
                partial,
            );
            let agents_dir = join_path(&sess_dir, &["agents"]);
            if is_real_dir_checked(fs, &agents_dir, partial) {
                let main_dir = join_path(&agents_dir, &["main"]);
                if is_real_dir_checked(fs, &main_dir, partial) {
                    let nested_wire = join_path(&main_dir, &["wire.jsonl"]);
                    push_candidate_if_recent(
                        fs,
                        nested_wire,
                        aux.as_deref(),
                        cutoff_secs,
                        &mut found,
                        partial,
                    );
                }
            }
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.mtime_secs));
    found
}

/// Collects non-secret `wire.jsonl` session files under `~/.kimi/sessions` and `~/.kimi-code/sessions`.
#[must_use]
pub(crate) fn collect_kimi_roots(
    fs: &dyn FileSystem,
    home: &str,
    cutoff_secs: u64,
    partial: &mut bool,
) -> Vec<(String, Vec<CandidateFile>)> {
    KIMI_ROOT_NAMES
        .iter()
        .map(|root| {
            let root_path = join_path(home, &[root]);
            let files = collect_kimi_root_files(fs, home, root, cutoff_secs, partial);
            (root_path, files)
        })
        .collect()
}

fn clean_non_empty(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn extract_status_update(line: KimiWireLine) -> Option<KimiStatusUpdate> {
    let outer_ts = line.timestamp.as_ref().and_then(parse_json_timestamp_unix);
    let outer_id = clean_non_empty(line.message_id);
    let outer_model = clean_non_empty(line.model);

    let is_direct = line.kind.as_deref() == Some("StatusUpdate")
        || line.method.as_deref() == Some("StatusUpdate");
    let inner = if is_direct {
        line.params.or(line.payload)
    } else if let Some(msg) = line.message
        && msg.kind.as_deref() == Some("StatusUpdate")
    {
        if msg.token_usage.is_some() {
            Some(msg)
        } else {
            msg.payload.map(|b| *b)
        }
    } else {
        return None;
    };

    let (ts, msg_id, model, usage) = match inner {
        Some(p) => {
            let inner_ts = p.timestamp.as_ref().and_then(parse_json_timestamp_unix);
            let inner_id = clean_non_empty(p.message_id);
            let inner_model = clean_non_empty(p.model);
            let inner_usage = p
                .token_usage
                .or_else(|| p.payload.and_then(|sub| sub.token_usage))
                .or(line.token_usage)?;
            (
                inner_ts.or(outer_ts),
                inner_id.or(outer_id),
                inner_model.or(outer_model),
                inner_usage,
            )
        }
        None => (outer_ts, outer_id, outer_model, line.token_usage?),
    };

    let tokens = usage.to_token_counts();
    (!tokens.is_empty()).then_some(KimiStatusUpdate {
        ts,
        msg_id,
        model,
        tokens,
    })
}

fn merge_kimi_message(prev: &mut KimiMsgAcc, incoming: KimiMsgAcc) {
    let advances = incoming.tokens.output >= prev.tokens.output
        && incoming.tokens.total() >= prev.tokens.total();
    prev.tokens = TokenCounts {
        input: prev.tokens.input.max(incoming.tokens.input),
        output: prev.tokens.output.max(incoming.tokens.output),
        cache_read: prev.tokens.cache_read.max(incoming.tokens.cache_read),
        cache_write: prev.tokens.cache_write.max(incoming.tokens.cache_write),
        reasoning: 0,
    };
    if incoming.has_explicit_ts && (!prev.has_explicit_ts || advances) {
        prev.ts_unix_secs = incoming.ts_unix_secs;
        prev.has_explicit_ts = true;
    }
    if let Some(model) = incoming.model {
        prev.model = Some(model);
    }
}

/// Parses one Kimi CLI `wire.jsonl` file using symlink-safe regular file reads.
pub(crate) fn parse_kimi_file(
    fs: &dyn FileSystem,
    file_path: &str,
    dates: &DateMapper,
) -> Result<ParsedCachedFile, FsError> {
    let fallback_ts = fs.mtime_unix_secs(file_path).unwrap_or(0);
    let (project, meta_model, cacheable, partial) = read_kimi_session_meta(fs, file_path);

    let mut keyed: HashMap<String, KimiMsgAcc> = HashMap::new();
    let mut anonymous: Vec<KimiMsgAcc> = Vec::new();

    fs.visit_lines_matching(file_path, &["\"StatusUpdate\""], &mut |raw| {
        let Ok(line) = serde_json::from_str::<KimiWireLine>(raw) else {
            return;
        };
        let Some(update) = extract_status_update(line) else {
            return;
        };
        let rec = KimiMsgAcc {
            ts_unix_secs: update.ts.unwrap_or(fallback_ts),
            has_explicit_ts: update.ts.is_some(),
            model: update.model,
            tokens: update.tokens,
        };
        if let Some(id) = update.msg_id {
            if let Some(prev) = keyed.get_mut(&id) {
                merge_kimi_message(prev, rec);
            } else {
                keyed.insert(id, rec);
            }
        } else {
            anonymous.push(rec);
        }
    })?;

    anonymous.extend(keyed.into_values());
    let extra_events: Vec<CachedSpendEvent> = anonymous
        .into_iter()
        .map(|rec| CachedSpendEvent {
            ts_unix_secs: rec.ts_unix_secs,
            provider: ProviderId::Kimi,
            model: rec
                .model
                .or_else(|| meta_model.clone())
                .unwrap_or_else(|| "unknown".to_owned()),
            project: project.clone(),
            tokens: rec.tokens,
            reported_cost_microusd: None,
            reported_cost_exact: None,
        })
        .collect();
    let entries = replay_extra_events(dates, &extra_events);
    Ok(ParsedCachedFile::from_extra_events(
        entries,
        extra_events,
        cacheable,
        partial,
    ))
}

#[cfg(test)]
mod tests {
    use super::{detect_local_kimi_path, probe_with_cache};
    use crate::cache::CacheLoad;
    use crate::fs_adapter::{NullCommandRunner, RealFileSystem};
    use crate::spend::probe_spend;
    use pace_core::{ProviderId, ProviderState, QuotaModel, SourceHealth, VirtualClock};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn kimi_wire_dedupes_message_ids_reads_meta_and_rejects_symlinks()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let sess_dir = home.join(".kimi/sessions/hash1/sess-1");
        let main_dir = sess_dir.join("agents/main");
        fs::create_dir_all(&main_dir)?;
        fs::write(
            sess_dir.join("state.json"),
            r#"{"work_dir":"/src/my-kimi-app","model":"kimi-k2.5","prompt":"never-read"}"#,
        )?;
        fs::write(
            main_dir.join("wire.jsonl"),
            concat!(
                "not json at all\n",
                r#"{"type":"StatusUpdate","timestamp":1765000000.5,"message_id":"m1","token_usage":{"input_other":1000,"output":200,"input_cache_read":100,"input_cache_creation":50}}"#,
                "\n",
                r#"{"message":{"type":"StatusUpdate","payload":{"timestamp":1765000010,"message_id":"m1","model":"kimi-k2-thinking","token_usage":{"input_other":1500,"output":500,"input_cache_read":300,"input_cache_creation":50}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"StatusUpdate","params":{"timestamp":1765000020,"message_id":"m2","model":"moonshot-v1-8k","token_usage":{"input_other":1000000,"output":1000000}}}"#,
                "\n",
            ),
        )?;

        #[cfg(unix)]
        {
            let outside = TempDir::new()?;
            let secret_target = outside.path().join("wire.jsonl");
            fs::write(
                &secret_target,
                r#"{"type":"StatusUpdate","timestamp":1765000020,"message_id":"sym","model":"kimi-k2","token_usage":{"input_other":999999,"output":999999}}"#,
            )?;
            let sym_sess = home.join(".kimi-code/sessions/h2/s2");
            fs::create_dir_all(&sym_sess)?;
            std::os::unix::fs::symlink(&secret_target, sym_sess.join("wire.jsonl"))?;
        }

        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let detected = detect_local_kimi_path(&fs_handle);
        assert!(detected.is_some());

        let clock = VirtualClock::new(1_765_000_100);
        let snap = probe_with_cache(&fs_handle, &NullCommandRunner, &clock, &CacheLoad::Missing);
        assert_eq!(snap.source_health, SourceHealth::DetectedNoApi);
        assert_eq!(snap.quota_model, Some(QuotaModel::LocalSessionOnly));
        assert!(matches!(
            snap.state,
            ProviderState::Unconfigured { ref hint } if hint.as_str().contains("pace budget set kimi")
        ));

        let spend = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        let kimi = spend
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::Kimi)
            .ok_or("missing kimi spend")?;
        // m1 deduped (1500+500+300+50 = 2350) + m2 (2_000_000) = 2_002_350; symlink ignored.
        assert_eq!(kimi.today_tokens, 2_002_350);
        assert_eq!(
            kimi.top_project
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("my-kimi-app")
        );
        // m2 moonshot-v1-8k: $0.20 + $2.00 = $2.20; m1 kimi-k2-thinking: small positive cost.
        assert!(kimi.today_cost_usd > 2.20 && kimi.today_cost_usd < 2.21);
        Ok(())
    }
}
