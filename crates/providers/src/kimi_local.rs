//! Zero-secret local scanner for Kimi CLI session logs.
//!
//! Privacy boundary: `visit_lines_matching` scans local `wire.jsonl` files solely to match
//! `StatusUpdate` records and never extracts, retains, or logs prompt or turn text. Sibling
//! `state.json`/`metadata.json` reads are bounded (`<= 64 KiB`, symlink-safe) and extract only
//! `work_dir`/`cwd` basename and `model`. `config.toml` and auth files are never read.

use crate::cache::{CacheLoad, detect_first_home_entry, join_path, probe_local_only_with_cache};
use crate::spend::{
    CachedSpendEvent, CandidateFile, DateMapper, ParsedCachedFile, is_read_failure,
    is_real_dir_checked, parse_json_timestamp_unix, path_basename, provider_retention_roots,
    push_candidate_with_aux_fingerprint, replay_extra_events, resolve_provider_dir_under,
};
use pace_core::{
    Clock, CommandRunner, FileSystem, FsError, ProviderId, ProviderSnapshot, TokenCounts,
};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::path::Path;

const KIMI_META_MAX_BYTES: usize = 64 * 1024;
const KIMI_DIR_SPECS: [&[&str]; 2] = [&[".kimi"], &[".kimi-code"]];
const KIMI_ROOT_NAMES: [&str; 2] = [".kimi", ".kimi-code"];
const KIMI_META_FILES: [&str; 2] = ["state.json", "metadata.json"];
pub(crate) const KIMI_HINT: &str = "Kimi CLI detected; run `pace auth set kimi` for live balance or `pace budget set kimi <usd>/month` to track local spend.";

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
    #[serde(
        default,
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
    input_other: u64,
    #[serde(
        default,
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
    output: u64,
    #[serde(
        default,
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
    input_cache_read: u64,
    #[serde(
        default,
        deserialize_with = "crate::spend::deserialize_null_default_u64"
    )]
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
    model_ts: Option<u64>,
    model_is_explicit: bool,
    project: String,
    session_id: Option<String>,
    message_id: Option<String>,
    tokens: TokenCounts,
}

/// Returns the first detected real local Kimi CLI config directory without reading secrets.
#[must_use]
pub(crate) fn detect_local_kimi_path(fs: &dyn FileSystem) -> Option<String> {
    detect_first_home_entry(fs, &KIMI_DIR_SPECS, &[])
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

fn kimi_meta_fingerprint(fs: &dyn FileSystem, session_dir: &str) -> (u128, u64) {
    let mut hasher = Sha256::new();
    for name in KIMI_META_FILES {
        hasher.update(name.as_bytes());
        let candidate = join_path(session_dir, &[name]);
        if let Ok(mtime) = fs.file_mtime_nanos(&candidate) {
            hasher.update([1]);
            hasher.update(mtime.to_be_bytes());
            hasher.update(fs.file_size_bytes(&candidate).unwrap_or(0).to_be_bytes());
        } else {
            hasher.update([0]);
        }
    }
    let digest = hasher.finalize();
    let mut hi = [0_u8; 16];
    let mut lo = [0_u8; 8];
    hi.copy_from_slice(&digest[0..16]);
    lo.copy_from_slice(&digest[16..24]);
    (u128::from_be_bytes(hi), u64::from_be_bytes(lo))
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

fn kimi_session_key_from_dir(session_dir: &str) -> Option<String> {
    let path = Path::new(session_dir);
    let sess = path.file_name()?.to_str()?.trim();
    if sess.is_empty() {
        return None;
    }
    let hash = path
        .parent()
        .and_then(Path::file_name)
        .and_then(std::ffi::OsStr::to_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    Some(hash.map_or_else(|| sess.to_owned(), |h| format!("{h}/{sess}")))
}

fn read_kimi_session_meta(
    fs: &dyn FileSystem,
    wire_path: &str,
) -> (Option<String>, String, Option<String>, bool, bool) {
    let Some(session_dir) = kimi_session_dir_from_wire(wire_path) else {
        return (None, "kimi".to_owned(), None, true, false);
    };
    let session_id = kimi_session_key_from_dir(&session_dir);
    let mut project: Option<String> = None;
    let mut model: Option<String> = None;
    let mut cacheable = true;
    let mut partial = false;
    // Merge available fields across both `state.json` and `metadata.json`.
    for name in KIMI_META_FILES {
        let meta_path = join_path(&session_dir, &[name]);
        match fs.read_regular_bytes_bounded(&meta_path, KIMI_META_MAX_BYTES) {
            Ok((bytes, truncated)) => {
                if truncated {
                    continue;
                }
                if let Ok(meta) = serde_json::from_slice::<KimiSessionMeta>(&bytes) {
                    if project.is_none() {
                        project = meta
                            .work_dir
                            .as_deref()
                            .or(meta.cwd.as_deref())
                            .and_then(path_basename);
                    }
                    if model.is_none() {
                        model = clean_non_empty(meta.model);
                    }
                }
            }
            Err(FsError::NotFound(_)) => {}
            Err(err) => {
                cacheable = false;
                partial |= is_read_failure(&err);
            }
        }
    }
    (
        session_id,
        project.unwrap_or_else(|| "kimi".to_owned()),
        model,
        cacheable,
        partial,
    )
}

fn collect_kimi_root_files(
    fs: &dyn FileSystem,
    home: &str,
    root_name: &str,
    cutoff_secs: u64,
    partial: &mut bool,
) -> Vec<CandidateFile> {
    let Some(sessions_dir) =
        resolve_provider_dir_under(fs, home, &[root_name, "sessions"], partial)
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
            let aux_fp = kimi_meta_fingerprint(fs, &sess_dir);
            let direct_wire = join_path(&sess_dir, &["wire.jsonl"]);
            push_candidate_with_aux_fingerprint(
                fs,
                direct_wire,
                aux_fp,
                cutoff_secs,
                &mut found,
                partial,
            );
            let agents_dir = join_path(&sess_dir, &["agents"]);
            if is_real_dir_checked(fs, &agents_dir, partial) {
                let main_dir = join_path(&agents_dir, &["main"]);
                if is_real_dir_checked(fs, &main_dir, partial) {
                    let nested_wire = join_path(&main_dir, &["wire.jsonl"]);
                    push_candidate_with_aux_fingerprint(
                        fs,
                        nested_wire,
                        aux_fp,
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
) -> Vec<(Vec<String>, Vec<CandidateFile>)> {
    KIMI_ROOT_NAMES
        .iter()
        .map(|root| {
            let roots = provider_retention_roots(fs, home, &[&[root], &[root, "sessions"]]);
            let files = collect_kimi_root_files(fs, home, root, cutoff_secs, partial);
            (roots, files)
        })
        .collect()
}

fn clean_non_empty(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn fold_payload_meta(
    mut p: KimiStatusPayload,
    mut ts: Option<u64>,
    mut msg_id: Option<String>,
    mut model: Option<String>,
    mut usage: Option<KimiTokenUsage>,
) -> (
    Option<u64>,
    Option<String>,
    Option<String>,
    Option<KimiTokenUsage>,
) {
    loop {
        ts = p
            .timestamp
            .as_ref()
            .and_then(parse_json_timestamp_unix)
            .or(ts);
        msg_id = clean_non_empty(p.message_id).or(msg_id);
        model = clean_non_empty(p.model).or(model);
        if p.token_usage.is_some() {
            usage = p.token_usage;
        }
        match p.payload {
            Some(next) => p = *next,
            None => break,
        }
    }
    (ts, msg_id, model, usage)
}

fn extract_status_update(line: KimiWireLine) -> Option<KimiStatusUpdate> {
    let outer_ts = line.timestamp.as_ref().and_then(parse_json_timestamp_unix);
    let outer_id = clean_non_empty(line.message_id);
    let outer_model = clean_non_empty(line.model);

    let is_direct = line.kind.as_deref() == Some("StatusUpdate")
        || line.method.as_deref() == Some("StatusUpdate");
    let inner = if is_direct {
        line.params.or(line.payload)
    } else if line.method.as_deref() == Some("event")
        && let Some(params) = line.params
        && params.kind.as_deref() == Some("StatusUpdate")
    {
        Some(params)
    } else if let Some(msg) = line.message
        && msg.kind.as_deref() == Some("StatusUpdate")
    {
        Some(msg)
    } else {
        return None;
    };

    let (ts, msg_id, model, usage_opt) = match inner {
        Some(p) => fold_payload_meta(p, outer_ts, outer_id, outer_model, line.token_usage),
        None => (outer_ts, outer_id, outer_model, line.token_usage),
    };
    let tokens = usage_opt?.to_token_counts();
    (!tokens.is_empty()).then_some(KimiStatusUpdate {
        ts,
        msg_id,
        model,
        tokens,
    })
}

fn should_replace_kimi_model(prev: &KimiMsgAcc, incoming: &KimiMsgAcc) -> bool {
    let Some(in_model) = incoming.model.as_deref() else {
        return false;
    };
    let Some(prev_model) = prev.model.as_deref() else {
        return true;
    };
    match (prev.model_is_explicit, incoming.model_is_explicit) {
        (false, true) => true,
        (true, false) => false,
        _ => {
            (incoming.model_ts.is_some(), incoming.model_ts, in_model)
                > (prev.model_ts.is_some(), prev.model_ts, prev_model)
        }
    }
}

fn merge_kimi_acc(prev: &mut KimiMsgAcc, incoming: KimiMsgAcc) {
    prev.tokens = TokenCounts {
        input: prev.tokens.input.max(incoming.tokens.input),
        output: prev.tokens.output.max(incoming.tokens.output),
        cache_read: prev.tokens.cache_read.max(incoming.tokens.cache_read),
        cache_write: prev.tokens.cache_write.max(incoming.tokens.cache_write),
        reasoning: 0,
    };
    let take_ts = match (prev.has_explicit_ts, incoming.has_explicit_ts) {
        (false, true) => true,
        (true, false) => false,
        (true, true) | (false, false) => incoming.ts_unix_secs > prev.ts_unix_secs,
    };
    if take_ts {
        prev.ts_unix_secs = incoming.ts_unix_secs;
        prev.has_explicit_ts = incoming.has_explicit_ts;
    }
    if should_replace_kimi_model(prev, &incoming) {
        prev.model = incoming.model;
        prev.model_ts = incoming.model_ts;
        prev.model_is_explicit = incoming.model_is_explicit;
    }
}

fn acc_to_event(rec: KimiMsgAcc, meta_model: Option<&str>) -> CachedSpendEvent {
    let (model, model_is_explicit, model_ts_unix_secs) = match rec.model {
        Some(m) => (m, rec.model_is_explicit, rec.model_ts),
        None => (
            meta_model.map_or_else(|| "unknown".to_owned(), ToOwned::to_owned),
            false,
            None,
        ),
    };
    CachedSpendEvent {
        ts_unix_secs: rec.ts_unix_secs,
        ts_inferred: !rec.has_explicit_ts,
        provider: ProviderId::Kimi,
        model,
        model_is_explicit,
        model_ts_unix_secs,
        project: rec.project,
        tokens: rec.tokens,
        session_id: rec.session_id,
        message_id: rec.message_id,
        reported_cost_microusd: None,
        reported_cost_exact: None,
    }
}

/// Deduplicates Kimi events across direct/nested `wire.jsonl` files and retained cache entries
/// by `(session_id, message_id)`.
#[must_use]
pub(crate) fn reconcile_kimi_events(events: Vec<CachedSpendEvent>) -> Vec<CachedSpendEvent> {
    let mut keyed: HashMap<(String, String), KimiMsgAcc> = HashMap::new();
    let mut anonymous: Vec<CachedSpendEvent> = Vec::new();
    for ev in events {
        if let (Some(sid), Some(mid)) = (ev.session_id.clone(), ev.message_id.clone()) {
            let model = (!ev.model.is_empty() && ev.model != "unknown").then_some(ev.model);
            let rec = KimiMsgAcc {
                ts_unix_secs: ev.ts_unix_secs,
                has_explicit_ts: !ev.ts_inferred,
                model_ts: ev.model_ts_unix_secs,
                model_is_explicit: model.is_some() && ev.model_is_explicit,
                model,
                project: ev.project,
                session_id: Some(sid.clone()),
                message_id: Some(mid.clone()),
                tokens: ev.tokens,
            };
            if let Some(prev) = keyed.get_mut(&(sid.clone(), mid.clone())) {
                merge_kimi_acc(prev, rec);
            } else {
                keyed.insert((sid, mid), rec);
            }
        } else {
            anonymous.push(ev);
        }
    }
    anonymous.extend(keyed.into_values().map(|rec| acc_to_event(rec, None)));
    anonymous
}

/// Parses one Kimi CLI `wire.jsonl` file using symlink-safe regular file reads.
pub(crate) fn parse_kimi_file(
    fs: &dyn FileSystem,
    file_path: &str,
    dates: &DateMapper,
) -> Result<ParsedCachedFile, FsError> {
    let fallback_ts = fs.mtime_unix_secs(file_path).unwrap_or(0);
    let (session_id, project, meta_model, cacheable, partial) =
        read_kimi_session_meta(fs, file_path);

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
            model_ts: update.model.as_ref().and(update.ts),
            model_is_explicit: update.model.is_some(),
            model: update.model,
            project: project.clone(),
            session_id: session_id.clone(),
            message_id: update.msg_id.clone(),
            tokens: update.tokens,
        };
        if let Some(id) = update.msg_id {
            if let Some(prev) = keyed.get_mut(&id) {
                merge_kimi_acc(prev, rec);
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
        .map(|rec| acc_to_event(rec, meta_model.as_deref()))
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
    use crate::registry::probe_all;
    use crate::spend::probe_spend;
    use pace_core::{ProviderId, ProviderState, QuotaModel, SourceHealth, VirtualClock};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn kimi_wire_envelopes_dedupe_cross_file_and_isolate_prompts()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let sess_dir = home.join(".kimi/sessions/hash1/sess-1");
        let main_dir = sess_dir.join("agents/main");
        fs::create_dir_all(&main_dir)?;
        let sentinel = "SUPER_SECRET_PROMPT_SENTINEL_9481";
        // `state.json` supplies work_dir only; fallback `metadata.json` supplies model.
        fs::write(
            sess_dir.join("state.json"),
            format!(r#"{{"work_dir":"/src/my-kimi-app","prompt":"{sentinel}"}}"#),
        )?;
        fs::write(sess_dir.join("metadata.json"), r#"{"model":"kimi-k2.5"}"#)?;
        // Direct + nested `wire.jsonl` share `(hash1/sess-1, m1)` and include reverse-order midnight updates.
        fs::write(
            sess_dir.join("wire.jsonl"),
            format!(
                concat!(
                    "not json at all\n",
                    r#"{{"type":"TurnBegin","prompt":"{0}"}}"#,
                    "\n",
                    r#"{{"type":"SteerInput","text":"{0}"}}"#,
                    "\n",
                    r#"{{"jsonrpc":"2.0","method":"event","params":{{"type":"StatusUpdate","timestamp":1765000000,"message_id":"m_event","payload":{{"token_usage":{{"input_other":1000,"output":200}}}}}}}}"#,
                    "\n",
                    r#"{{"jsonrpc":"2.0","method":"event","params":{{"type":"StatusUpdate","timestamp":1765000000,"message_id":"m1","payload":{{"token_usage":{{"input_other":2000,"output":400}}}}}}}}"#,
                    "\n",
                ),
                sentinel
            ),
        )?;
        fs::write(
            main_dir.join("wire.jsonl"),
            concat!(
                r#"{"message":{"type":"StatusUpdate","payload":{"timestamp":"2025-12-06T00:05:00Z","message_id":"m2","model":"kimi-k2-thinking","token_usage":{"input_other":100,"output":50}}}}"#,
                "\n",
                r#"{"message":{"type":"StatusUpdate","payload":{"timestamp":"2025-12-05T23:55:00Z","message_id":"m2","model":"kimi-k2","token_usage":{"input_other":300,"output":150}}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"StatusUpdate","params":{"timestamp":1765000020,"message_id":"m1","model":"moonshot-v1-8k","token_usage":{"input_other":1000000,"output":1000000}}}"#,
                "\n",
            ),
        )?;

        #[cfg(unix)]
        {
            let outside = TempDir::new()?;
            let target = outside.path().join("wire.jsonl");
            fs::write(
                &target,
                r#"{"type":"StatusUpdate","timestamp":1765000020,"message_id":"sym","model":"kimi-k2","token_usage":{"input_other":999999,"output":999999}}"#,
            )?;
            let sym_sess = home.join(".kimi-code/sessions/h2/s2");
            fs::create_dir_all(&sym_sess)?;
            std::os::unix::fs::symlink(&target, sym_sess.join("wire.jsonl"))?;
        }

        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        assert!(detect_local_kimi_path(&fs_handle).is_some());

        let clock = VirtualClock::new(1_765_000_100);
        let snap = probe_with_cache(&fs_handle, &NullCommandRunner, &clock, &CacheLoad::Missing);
        assert_eq!(snap.source_health, SourceHealth::DetectedNoApi);
        assert_eq!(snap.quota_model, Some(QuotaModel::LocalSessionOnly));
        assert!(matches!(
            snap.state,
            ProviderState::Unconfigured { ref hint }
                if hint.as_str().contains("pace budget set kimi")
                    && hint.as_str().contains("pace auth set kimi")
        ));

        let dash_json = serde_json::to_string(&probe_all(&fs_handle, &NullCommandRunner, &clock))?;
        assert!(!dash_json.contains(sentinel));

        let spend = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        let spend_json = serde_json::to_string(&spend)?;
        assert!(!spend_json.contains(sentinel));
        let kimi = spend
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::Kimi)
            .ok_or("missing kimi spend")?;
        // m1 reconciled across direct+nested = 2_000_000 (moonshot-v1-8k)
        // m_event from documented `method == "event"` envelope = 1_200 (fallback kimi-k2.5)
        // m2 max(100,300)+max(50,150) = 450 on 2025-12-06 (kimi-k2-thinking).
        assert_eq!(kimi.today_tokens, 2_001_650);
        assert_eq!(
            kimi.top_project
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("my-kimi-app")
        );
        let m_ev_row = spend
            .by_model
            .iter()
            .find(|m| m.provider_id == ProviderId::Kimi && m.model.as_str() == "kimi-k2.5")
            .ok_or("expected documented method=event record to be retained")?;
        assert_eq!(m_ev_row.total_tokens, 1_200);
        let m2_row = spend
            .by_model
            .iter()
            .find(|m| m.provider_id == ProviderId::Kimi && m.model.as_str() == "kimi-k2-thinking")
            .ok_or("expected newer kimi-k2-thinking model to win reverse-order dedupe")?;
        assert_eq!(m2_row.total_tokens, 450);
        Ok(())
    }

    #[test]
    fn kimi_model_precedence_and_retained_cache_dedupe_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        // Model precedence: `(t3, None), (t1, kimi-k2), (t2, kimi-k2.5)` yields `kimi-k2.5` at `t3` in both orders.
        let mk = |ts: u64, model: Option<&str>| super::KimiMsgAcc {
            ts_unix_secs: ts,
            has_explicit_ts: true,
            model_ts: model.map(|_| ts),
            model_is_explicit: model.is_some(),
            model: model.map(ToOwned::to_owned),
            project: "p".to_owned(),
            session_id: Some("h/s".to_owned()),
            message_id: Some("m".to_owned()),
            tokens: pace_core::TokenCounts::default(),
        };
        let mut order_a = mk(300, None);
        super::merge_kimi_acc(&mut order_a, mk(100, Some("kimi-k2")));
        super::merge_kimi_acc(&mut order_a, mk(200, Some("kimi-k2.5")));
        assert_eq!(order_a.ts_unix_secs, 300);
        assert_eq!(order_a.model.as_deref(), Some("kimi-k2.5"));
        let mut order_b = mk(200, Some("kimi-k2.5"));
        super::merge_kimi_acc(&mut order_b, mk(100, Some("kimi-k2")));
        super::merge_kimi_acc(&mut order_b, mk(300, None));
        assert_eq!(order_b.ts_unix_secs, 300);
        assert_eq!(order_b.model.as_deref(), Some("kimi-k2.5"));

        // Explicit model beats session-default model regardless of merge order.
        let mut def = mk(400, Some("kimi-k2"));
        def.model_is_explicit = false;
        let exp = mk(100, Some("kimi-k2.5"));
        super::merge_kimi_acc(&mut def, exp);
        assert_eq!(def.model.as_deref(), Some("kimi-k2.5"));

        // Retained-cache deduplication across pruned direct `wire.jsonl` and live nested `wire.jsonl`.
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let sess_dir = home.join(".kimi/sessions/hash1/sess-1");
        let main_dir = sess_dir.join("agents/main");
        fs::create_dir_all(&main_dir)?;
        fs::write(
            sess_dir.join("wire.jsonl"),
            concat!(
                r#"{"jsonrpc":"2.0","method":"event","params":{"type":"StatusUpdate","timestamp":1765000000,"message_id":"m_event","payload":{"token_usage":{"input_other":1000,"output":200}}}}"#,
                "\n",
                r#"{"type":"StatusUpdate","timestamp":1765000000,"message_id":"m1","model":"moonshot-v1-8k","token_usage":{"input_other":2000,"output":400}}"#,
                "\n",
            ),
        )?;
        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(1_765_000_100);
        let cache_dir = home.join(".cache");
        let _ = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        fs::remove_file(sess_dir.join("wire.jsonl"))?;
        fs::write(
            main_dir.join("wire.jsonl"),
            r#"{"jsonrpc":"2.0","method":"StatusUpdate","params":{"timestamp":1765000030,"message_id":"m1","model":"moonshot-v1-8k","token_usage":{"input_other":1000500,"output":1000000}}}"#,
        )?;
        let retained_dedup = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        let kimi_ret = retained_dedup
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::Kimi)
            .ok_or("missing retained kimi")?;
        assert_eq!(kimi_ret.today_tokens, 2_001_700);
        Ok(())
    }

    #[test]
    fn kimi_metadata_fallback_handles_empty_malformed_oversized_and_cache_invalidation()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let cache_dir = home.join(".cache");
        let sess_dir = home.join(".kimi/sessions/h1/s1");
        fs::create_dir_all(&sess_dir)?;
        fs::write(
            sess_dir.join("wire.jsonl"),
            r#"{"type":"StatusUpdate","timestamp":1765000000,"message_id":"m1","token_usage":{"input_other":100,"output":50}}"#,
        )?;
        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(1_765_000_060);

        let assert_top = |snap: &pace_core::SpendSnapshot, model: &str, project: Option<&str>| {
            assert_eq!(
                snap.by_provider[0]
                    .top_model
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str),
                Some(model)
            );
            if let Some(proj) = project {
                assert_eq!(
                    snap.by_provider[0]
                        .top_project
                        .as_ref()
                        .map(pace_core::NonEmptyLabel::as_str),
                    Some(proj)
                );
            }
        };

        // Oversized `state.json` (> 64 KiB) falls through cleanly to `metadata.json`.
        fs::write(sess_dir.join("state.json"), vec![b'x'; 70 * 1024])?;
        fs::write(sess_dir.join("metadata.json"), r#"{"model":"kimi-k2"}"#)?;
        let s1 = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_top(&s1, "kimi-k2", None);

        // Updating `metadata.json` ALONE (leaving oversized `state.json` untouched) invalidates cache.
        let state_before = fs::read_to_string(sess_dir.join("state.json"))?;
        fs::write(
            sess_dir.join("metadata.json"),
            r#"{"work_dir":"/src/updated","model":"kimi-k2.5"}"#,
        )?;
        assert_eq!(
            fs::read_to_string(sess_dir.join("state.json"))?,
            state_before
        );
        let s2 = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_top(&s2, "kimi-k2.5", Some("updated"));

        // Updating `state.json` ALONE (leaving `metadata.json` untouched) invalidates cache.
        let meta_before = fs::read_to_string(sess_dir.join("metadata.json"))?;
        fs::write(
            sess_dir.join("state.json"),
            r#"{"work_dir":"/src/state-only","model":"kimi-k2"}"#,
        )?;
        assert_eq!(
            fs::read_to_string(sess_dir.join("metadata.json"))?,
            meta_before
        );
        let s_state = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_top(&s_state, "kimi-k2", Some("state-only"));

        // Empty `state.json` + empty `metadata.json` stay safe with fallback labels.
        fs::write(sess_dir.join("state.json"), "")?;
        fs::write(sess_dir.join("metadata.json"), "")?;
        let s3 = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            true,
        );
        assert_eq!(s3.today.total_tokens, 150);
        Ok(())
    }

    #[test]
    fn kimi_cross_file_reconcile_preserves_missing_model_ts() {
        let mut undated_merged = super::KimiMsgAcc {
            ts_unix_secs: 300,
            has_explicit_ts: true,
            model_ts: None,
            model_is_explicit: false,
            model: None,
            project: "p".to_owned(),
            session_id: Some("h/s".to_owned()),
            message_id: Some("m_cross".to_owned()),
            tokens: pace_core::TokenCounts::default(),
        };
        super::merge_kimi_acc(
            &mut undated_merged,
            super::KimiMsgAcc {
                ts_unix_secs: 100,
                has_explicit_ts: false,
                model_ts: None,
                model_is_explicit: true,
                model: Some("kimi-k2".to_owned()),
                project: "p".to_owned(),
                session_id: Some("h/s".to_owned()),
                message_id: Some("m_cross".to_owned()),
                tokens: pace_core::TokenCounts::default(),
            },
        );
        let undated_ev = super::acc_to_event(undated_merged, None);
        assert_eq!(undated_ev.ts_unix_secs, 300);
        assert_eq!(undated_ev.model_ts_unix_secs, None);
        let dated_ev = super::CachedSpendEvent {
            ts_unix_secs: 200,
            ts_inferred: false,
            provider: ProviderId::Kimi,
            model: "kimi-k2.5".to_owned(),
            model_is_explicit: true,
            model_ts_unix_secs: Some(200),
            project: "p".to_owned(),
            tokens: pace_core::TokenCounts::default(),
            session_id: Some("h/s".to_owned()),
            message_id: Some("m_cross".to_owned()),
            reported_cost_microusd: None,
            reported_cost_exact: None,
        };
        let reconciled = super::reconcile_kimi_events(vec![undated_ev, dated_ev]);
        assert_eq!(reconciled.len(), 1);
        assert_eq!(reconciled[0].ts_unix_secs, 300);
        assert_eq!(reconciled[0].model, "kimi-k2.5");
        assert_eq!(reconciled[0].model_ts_unix_secs, Some(200));
    }

    #[test]
    fn kimi_malformed_state_falls_back_to_metadata() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let sess_dir = home.join(".kimi/sessions/h1/s1");
        fs::create_dir_all(&sess_dir)?;
        fs::write(
            sess_dir.join("wire.jsonl"),
            r#"{"type":"StatusUpdate","timestamp":1765000000,"message_id":"m1","token_usage":{"input_other":100,"output":50}}"#,
        )?;
        fs::write(sess_dir.join("state.json"), "{bad json")?;
        fs::write(
            sess_dir.join("metadata.json"),
            r#"{"work_dir":"/src/updated","model":"kimi-k2.5"}"#,
        )?;
        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(1_765_000_060);
        let snap = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        assert_eq!(
            snap.by_provider[0]
                .top_model
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("kimi-k2.5")
        );
        assert_eq!(
            snap.by_provider[0]
                .top_project
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("updated")
        );
        Ok(())
    }
}
