use crate::registry::open_regular_file_nofollow;
use pace_core::{
    AllowanceHistoryRing, AllowanceObservation, DashboardSnapshot, ProviderSnapshot, ProviderState,
    QuotaWindow, SourceHealth,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use tempfile::NamedTempFile;

const ALLOWANCE_HISTORY_SCHEMA_VERSION: u32 = 1;
const MAX_ALLOWANCE_HISTORY_FILE_BYTES: usize = 512 * 1024;
const MAX_ALLOWANCE_HISTORY_SCOPES: usize = 96;
const HISTORY_FILE_NAME: &str = "allowance-history.json";
const HISTORY_LOCK_NAME: &str = "allowance-history.lock";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AllowanceHistoryFile {
    schema_version: u32,
    #[serde(default)]
    entries: BTreeMap<String, AllowanceHistoryRing>,
}

const fn history_source_class(source_health: SourceHealth) -> Option<&'static str> {
    match source_health {
        SourceHealth::WebSession => Some("web"),
        SourceHealth::BrowserExtension => Some("ext"),
        SourceHealth::LiveLocal | SourceHealth::SnapshotCache => Some("local"),
        SourceHealth::DetectedNoApi | SourceHealth::Missing | SourceHealth::ParseError => None,
    }
}

const fn window_kind_slug(kind: pace_core::WindowKind) -> &'static str {
    match kind {
        pace_core::WindowKind::Rolling5h => "rolling_5h",
        pace_core::WindowKind::Weekly7d => "weekly_7d",
        pace_core::WindowKind::Monthly => "monthly",
        pace_core::WindowKind::DailyApi => "daily_api",
    }
}

fn history_scope_key(
    id: pace_core::ProviderId,
    account_label: Option<&str>,
    source_class: &str,
    window_kind: pace_core::WindowKind,
    window_secs: u64,
    pool_label: Option<&str>,
) -> String {
    let tail = serde_json::to_string(&(account_label.unwrap_or(""), pool_label.unwrap_or("")))
        .unwrap_or_else(|_| "[\"\",\"\"]".to_owned());
    format!(
        "{}|{source_class}|{}|{window_secs}|{tail}",
        id.cli_slug(),
        window_kind_slug(window_kind)
    )
}

fn web_history_key_prefix(id: pace_core::ProviderId) -> String {
    format!("{}|web|", id.cli_slug())
}

pub(crate) fn select_primary_history_window(windows: &[QuotaWindow]) -> Option<&QuotaWindow> {
    windows.iter().min_by_key(|w| w.window_secs.as_secs())
}

pub(crate) fn primary_history_window_identity(
    windows: &[QuotaWindow],
) -> Option<(pace_core::WindowKind, u64, Option<String>)> {
    let win = select_primary_history_window(windows)?;
    Some((
        win.kind,
        win.window_secs.as_secs(),
        win.pool_label.as_ref().map(|l| l.as_str().to_owned()),
    ))
}

fn observation_from_window(
    provider: &ProviderSnapshot,
    win: &QuotaWindow,
    captured_at_unix_secs: u64,
) -> Option<AllowanceObservation> {
    let observed_at_unix_secs = win.observed_at_unix_secs.or_else(|| {
        matches!(
            provider.source_health,
            SourceHealth::LiveLocal | SourceHealth::WebSession | SourceHealth::BrowserExtension
        )
        .then_some(captured_at_unix_secs)
    })?;
    let resets_at_unix_secs = win.resets_at_unix_secs.or_else(|| {
        win.resets_in_secs
            .map(|rem| observed_at_unix_secs.saturating_add(rem))
    });
    Some(AllowanceObservation {
        observed_at_unix_secs,
        used_percent: win.used.percent_rounded(),
        window_kind: Some(win.kind),
        pool_label: win.pool_label.as_ref().map(|l| l.as_str().to_owned()),
        resets_at_unix_secs,
    })
}

fn read_history_file_nofollow(path: &Path) -> Option<BTreeMap<String, AllowanceHistoryRing>> {
    let (file, _) = open_regular_file_nofollow(path, false)?;
    let mut raw = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, (MAX_ALLOWANCE_HISTORY_FILE_BYTES as u64) + 1),
        &mut raw,
    )
    .ok()?;
    if raw.len() > MAX_ALLOWANCE_HISTORY_FILE_BYTES {
        return None;
    }
    let parsed: AllowanceHistoryFile = serde_json::from_slice(&raw).ok()?;
    (parsed.schema_version == ALLOWANCE_HISTORY_SCHEMA_VERSION).then_some(parsed.entries)
}

fn acquire_history_lock(dir: &Path) -> Option<std::fs::File> {
    let lock_path = dir.join(HISTORY_LOCK_NAME);
    // Retry if simultaneous first-time writers race on `create_new` creation of the sidecar lock file.
    let (file, _) = (0..4).find_map(|_| open_regular_file_nofollow(&lock_path, true))?;
    file.lock().ok()?;
    Some(file)
}

fn evict_oldest_scope(entries: &mut BTreeMap<String, AllowanceHistoryRing>) -> bool {
    let oldest_key = entries
        .iter()
        .min_by_key(|(_, ring)| ring.latest_observed_at().unwrap_or(0))
        .map(|(k, _)| k.clone());
    oldest_key.is_some_and(|key| entries.remove(&key).is_some())
}

fn write_history_file_atomic_checked(
    dir: &Path,
    path: &Path,
    entries: &mut BTreeMap<String, AllowanceHistoryRing>,
) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && !meta.file_type().is_file()
    {
        return Err(format!(
            "refusing to write non-regular history file {}",
            path.display()
        ));
    }
    while entries.len() > MAX_ALLOWANCE_HISTORY_SCOPES {
        if !evict_oldest_scope(entries) {
            break;
        }
    }
    let json = loop {
        let envelope = AllowanceHistoryFile {
            schema_version: ALLOWANCE_HISTORY_SCHEMA_VERSION,
            entries: entries.clone(),
        };
        let serialized = serde_json::to_string(&envelope)
            .map_err(|err| format!("failed to serialize allowance history: {err}"))?;
        if serialized.len() <= MAX_ALLOWANCE_HISTORY_FILE_BYTES {
            break serialized;
        }
        if entries.len() > 1 {
            if !evict_oldest_scope(entries) {
                return Err("failed to evict oldest allowance history scope".to_owned());
            }
        } else if let Some(ring) = entries.values_mut().next() {
            if ring.len() <= 1 {
                return Err("allowance history entry exceeds maximum size".to_owned());
            }
            ring.trim_oldest(ring.len() / 2);
        } else {
            return Err("allowance history exceeds maximum size".to_owned());
        }
    };
    let mut tmp = NamedTempFile::new_in(dir)
        .map_err(|err| format!("failed to create temp file in {}: {err}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = tmp
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    tmp.write_all(json.as_bytes())
        .map_err(|err| format!("failed to write allowance history: {err}"))?;
    tmp.flush()
        .map_err(|err| format!("failed to flush allowance history: {err}"))?;
    tmp.persist(path)
        .map_err(|err| format!("failed to persist {}: {}", path.display(), err.error))?;
    Ok(())
}

fn attach_entries_to_snapshot_with_origin(
    entries: &BTreeMap<String, AllowanceHistoryRing>,
    snapshot: &mut DashboardSnapshot,
    origin_sources: Option<&BTreeMap<String, SourceHealth>>,
) {
    for provider in &mut snapshot.providers {
        let instance_key = provider.instance_key();
        let effective_source = if provider.source_health == SourceHealth::SnapshotCache {
            origin_sources
                .and_then(|map| map.get(&instance_key).copied())
                .unwrap_or(provider.source_health)
        } else {
            provider.source_health
        };
        let Some(source_class) = history_source_class(effective_source) else {
            if let ProviderState::Active {
                allowance_history, ..
            } = &mut provider.state
            {
                allowance_history.clear();
            }
            continue;
        };
        if let ProviderState::Active {
            windows,
            allowance_history,
            ..
        } = &mut provider.state
        {
            if let Some(primary) = select_primary_history_window(windows) {
                let key = history_scope_key(
                    provider.id,
                    provider
                        .account_label
                        .as_ref()
                        .map(pace_core::NonEmptyLabel::as_str),
                    source_class,
                    primary.kind,
                    primary.window_secs.as_secs(),
                    primary
                        .pool_label
                        .as_ref()
                        .map(pace_core::NonEmptyLabel::as_str),
                );
                if let Some(ring) = entries.get(&key)
                    && !ring.is_empty()
                {
                    *allowance_history = ring.points().to_vec();
                } else {
                    allowance_history.clear();
                }
            } else {
                allowance_history.clear();
            }
        }
    }
}

/// Records observed active windows into `<cache_root>/pace/allowance-history.json` and attaches
/// the ring matching each active provider's primary (shortest) window.
///
/// Entries are scoped by `(ProviderId, account_label, source_class, window_kind, window_secs, pool_label)`.
pub fn record_and_attach_allowance_history(cache_root: &Path, snapshot: &mut DashboardSnapshot) {
    let dir = cache_root.join("pace");
    if let Ok(meta) = std::fs::symlink_metadata(&dir)
        && !meta.file_type().is_dir()
    {
        return;
    }
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let Some(_lock) = acquire_history_lock(&dir) else {
        return;
    };
    let path = dir.join(HISTORY_FILE_NAME);
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && !meta.file_type().is_file()
    {
        return;
    }

    let mut entries = read_history_file_nofollow(&path).unwrap_or_default();
    let mut dirty = false;
    for provider in &snapshot.providers {
        let Some(source_class) = history_source_class(provider.source_health) else {
            continue;
        };
        let ProviderState::Active { windows, .. } = &provider.state else {
            continue;
        };
        let account = provider
            .account_label
            .as_ref()
            .map(pace_core::NonEmptyLabel::as_str);
        for win in windows {
            let Some(obs) = observation_from_window(provider, win, snapshot.captured_at_unix_secs)
            else {
                continue;
            };
            let key = history_scope_key(
                provider.id,
                account,
                source_class,
                win.kind,
                win.window_secs.as_secs(),
                win.pool_label
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str),
            );
            let ring = entries.entry(key).or_default();
            if ring.record(obs).unwrap_or(false) {
                dirty = true;
            }
        }
    }

    if dirty {
        let _ = write_history_file_atomic_checked(&dir, &path, &mut entries);
    }

    attach_entries_to_snapshot_with_origin(&entries, snapshot, None);
}

/// Attaches persisted allowance history rings without writing or fabricating samples.
///
/// Uses `origin_sources` captured before staleness demotion so aged web sessions keep looking up
/// their web history ring, and clears any stale or mismatched history when no matching ring exists.
pub fn attach_allowance_history_with_origin(
    cache_root: &Path,
    snapshot: &mut DashboardSnapshot,
    origin_sources: &BTreeMap<String, SourceHealth>,
) {
    let dir = cache_root.join("pace");
    let entries = if std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.file_type().is_dir()) {
        read_history_file_nofollow(&dir.join(HISTORY_FILE_NAME)).unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    attach_entries_to_snapshot_with_origin(&entries, snapshot, Some(origin_sources));
}

/// Attaches persisted allowance history rings from `<cache_root>/pace/allowance-history.json`
/// to active providers in `snapshot` without writing or fabricating samples.
pub fn attach_allowance_history(cache_root: &Path, snapshot: &mut DashboardSnapshot) {
    let dir = cache_root.join("pace");
    let entries = if std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.file_type().is_dir()) {
        read_history_file_nofollow(&dir.join(HISTORY_FILE_NAME)).unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    attach_entries_to_snapshot_with_origin(&entries, snapshot, None);
}

fn remove_corrupt_history_file(path: &Path) -> Result<bool, String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!(
            "failed to remove corrupt allowance history {}: {err}",
            path.display()
        )),
    }
}

/// Removes persisted web-session allowance history rings for `id` from
/// `<cache_root>/pace/allowance-history.json`, leaving local CLI and extension rings intact.
///
/// # Errors
///
/// Returns an error if the history directory/file is non-regular, cannot be locked or read, or
/// updating/removing the file fails.
pub fn remove_web_allowance_history(
    cache_root: &Path,
    id: pace_core::ProviderId,
) -> Result<bool, String> {
    let dir = cache_root.join("pace");
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "refusing to clean non-directory history path {}",
                dir.display()
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "failed to stat history directory {}: {err}",
                dir.display()
            ));
        }
    }
    let path = dir.join(HISTORY_FILE_NAME);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(format!(
                "refusing to clean non-regular history file {}",
                path.display()
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "failed to stat allowance history {}: {err}",
                path.display()
            ));
        }
    }
    let Some(_lock) = acquire_history_lock(&dir) else {
        return Err(format!(
            "failed to acquire lock for allowance history {}",
            path.display()
        ));
    };
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(format!(
                "refusing to clean non-regular history file {}",
                path.display()
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "failed to stat allowance history {}: {err}",
                path.display()
            ));
        }
    }
    let Some((file, _)) = open_regular_file_nofollow(&path, false) else {
        return Err(format!(
            "failed to open allowance history {}",
            path.display()
        ));
    };
    let mut raw = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, (MAX_ALLOWANCE_HISTORY_FILE_BYTES as u64) + 1),
        &mut raw,
    )
    .map_err(|err| format!("failed to read allowance history {}: {err}", path.display()))?;
    if raw.len() > MAX_ALLOWANCE_HISTORY_FILE_BYTES {
        return remove_corrupt_history_file(&path);
    }
    let Ok(mut parsed) = serde_json::from_slice::<AllowanceHistoryFile>(&raw) else {
        return remove_corrupt_history_file(&path);
    };
    if parsed.schema_version != ALLOWANCE_HISTORY_SCHEMA_VERSION {
        return remove_corrupt_history_file(&path);
    }
    let prefix = web_history_key_prefix(id);
    let before = parsed.entries.len();
    parsed.entries.retain(|key, _| !key.starts_with(&prefix));
    if parsed.entries.len() == before {
        return Ok(false);
    }
    if parsed.entries.is_empty() {
        return remove_corrupt_history_file(&path);
    }
    write_history_file_atomic_checked(&dir, &path, &mut parsed.entries)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{
        ALLOWANCE_HISTORY_SCHEMA_VERSION, HISTORY_FILE_NAME, MAX_ALLOWANCE_HISTORY_FILE_BYTES,
        attach_allowance_history, record_and_attach_allowance_history,
    };
    use pace_core::{
        ALLOWANCE_HISTORY_OFFLINE_GAP_SECS, NonEmptyLabel, ProviderId, ProviderSnapshot,
        ProviderState, Ratio, SourceHealth, WindowDuration, WindowKind, build_dashboard,
        make_quota_window,
    };
    use std::fs;
    use tempfile::TempDir;

    fn label(s: &str) -> NonEmptyLabel {
        NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback())
    }

    fn active_provider(
        id: ProviderId,
        account: Option<&str>,
        used: f64,
        observed_at: u64,
        resets_at: Option<u64>,
    ) -> ProviderSnapshot {
        let elapsed = resets_at.and_then(|ra| {
            let dur = WindowDuration::ROLLING_5H.as_secs();
            let rem = ra.saturating_sub(observed_at).min(dur);
            Ratio::from_parts(dur.saturating_sub(rem), dur).ok()
        });
        let win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::clamped(used).unwrap_or(Ratio::ZERO),
            elapsed,
            WindowDuration::ROLLING_5H,
            Some(observed_at),
            None,
            None,
        )
        .with_resets_at(resets_at);
        ProviderSnapshot {
            id,
            display_name: label(id.display_name()),
            short_code: label(id.short_code()),
            account_label: account.map(label),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/tmp/provider".to_owned()),
            state: ProviderState::Active {
                plan_label: label(id.display_name()),
                windows: vec![win],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
        }
    }

    fn first_history(
        snap: &pace_core::DashboardSnapshot,
    ) -> Result<&[pace_core::AllowanceHistoryPoint], Box<dyn std::error::Error>> {
        let ProviderState::Active {
            allowance_history, ..
        } = &snap.providers[0].state
        else {
            return Err("expected active provider".into());
        };
        Ok(allowance_history)
    }

    #[test]
    fn records_scoped_multi_account_rings_with_reset_and_offline_gap()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let t0 = 1_765_000_000_u64;
        let claude = |acct, used, ts, reset| {
            active_provider(ProviderId::ClaudePro, Some(acct), used, ts, Some(reset))
        };

        let mut s1 = build_dashboard(
            t0,
            vec![
                claude("Personal", 0.40, t0, t0 + 10_000),
                claude("Work", 0.80, t0, t0 + 6_000),
            ],
        );
        record_and_attach_allowance_history(tmp.path(), &mut s1);

        // Personal climbs normally; Work resets (resets_at advances).
        let t1 = t0 + 600;
        let mut s2 = build_dashboard(
            t1,
            vec![
                claude("Personal", 0.55, t1, t0 + 10_000),
                claude("Work", 0.05, t1, t1 + 18_000),
            ],
        );
        record_and_attach_allowance_history(tmp.path(), &mut s2);

        // Personal resumes after an offline gap (> 30m).
        let t2 = t1 + ALLOWANCE_HISTORY_OFFLINE_GAP_SECS + 120;
        let mut s3 = build_dashboard(t2, vec![claude("Personal", 0.70, t2, t0 + 10_000)]);
        record_and_attach_allowance_history(tmp.path(), &mut s3);

        let personal_hist = first_history(&s3)?;
        assert_eq!(personal_hist.len(), 3);
        assert_eq!(personal_hist[0].used_percent, 40);
        assert!(!personal_hist[0].reset_boundary && !personal_hist[0].offline_gap);
        assert_eq!(personal_hist[1].used_percent, 55);
        assert!(!personal_hist[1].reset_boundary && !personal_hist[1].offline_gap);
        assert_eq!(personal_hist[2].used_percent, 70);
        assert!(!personal_hist[2].reset_boundary && personal_hist[2].offline_gap);

        // Read-only attach for Work shows isolated Work history with reset boundary and zero Personal leakage.
        let mut cached_work = build_dashboard(t2, vec![claude("Work", 0.05, t1, t1 + 18_000)]);
        attach_allowance_history(tmp.path(), &mut cached_work);
        let work_hist = first_history(&cached_work)?;
        assert_eq!(work_hist.len(), 2);
        assert_eq!(work_hist[0].used_percent, 80);
        assert_eq!(work_hist[1].used_percent, 5);
        assert!(work_hist[1].reset_boundary && !work_hist[1].offline_gap);

        // Re-recording the exact same observed_at timestamp is idempotent (no duplicate point).
        let mut dup = s3.clone();
        record_and_attach_allowance_history(tmp.path(), &mut dup);
        assert_eq!(first_history(&dup)?, personal_hist);

        // Persisted file contains no secret strings or local file paths.
        let raw = fs::read_to_string(tmp.path().join("pace").join(HISTORY_FILE_NAME))?;
        assert!(raw.contains(&format!(
            "\"schema_version\":{ALLOWANCE_HISTORY_SCHEMA_VERSION}"
        )));
        assert!(!raw.contains("/tmp/provider"));
        Ok(())
    }

    #[test]
    fn rejects_oversized_and_symlinked_history_files() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let pace_dir = tmp.path().join("pace");
        fs::create_dir_all(&pace_dir)?;
        let path = pace_dir.join(HISTORY_FILE_NAME);

        // Oversized file is ignored safely on read-only attach.
        fs::write(&path, vec![b' '; MAX_ALLOWANCE_HISTORY_FILE_BYTES + 16])?;
        let mut snap = build_dashboard(
            1_765_000_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                0.50,
                1_765_000_000,
                None,
            )],
        );
        attach_allowance_history(tmp.path(), &mut snap);
        let ProviderState::Active {
            allowance_history, ..
        } = &snap.providers[0].state
        else {
            return Err("expected active".into());
        };
        assert_eq!(allowance_history.as_slice(), []);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            fs::remove_file(&path)?;
            let target = tmp.path().join("outside-target.json");
            fs::write(&target, "untouched")?;
            symlink(&target, &path)?;

            let mut snap2 = build_dashboard(
                1_765_000_000,
                vec![active_provider(
                    ProviderId::ClaudePro,
                    None,
                    0.50,
                    1_765_000_000,
                    None,
                )],
            );
            record_and_attach_allowance_history(tmp.path(), &mut snap2);
            assert_eq!(fs::read_to_string(&target)?, "untouched");
        }
        Ok(())
    }

    fn active_with_source_and_windows(
        id: ProviderId,
        account: Option<&str>,
        source_health: SourceHealth,
        windows: Vec<pace_core::QuotaWindow>,
    ) -> ProviderSnapshot {
        ProviderSnapshot {
            id,
            display_name: label(id.display_name()),
            short_code: label(id.short_code()),
            account_label: account.map(label),
            account_active: None,
            source_health,
            detected_path: Some("/tmp/provider".to_owned()),
            state: ProviderState::Active {
                plan_label: label(id.display_name()),
                windows,
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
        }
    }

    fn win_with(
        kind: WindowKind,
        pool: Option<&str>,
        duration: WindowDuration,
        used: f64,
        observed_at: u64,
        resets_at: Option<u64>,
    ) -> pace_core::QuotaWindow {
        let elapsed = resets_at.and_then(|ra| {
            let dur = duration.as_secs();
            let rem = ra.saturating_sub(observed_at).min(dur);
            Ratio::from_parts(dur.saturating_sub(rem), dur).ok()
        });
        make_quota_window(
            kind,
            pool.map(label),
            Ratio::clamped(used).unwrap_or(Ratio::ZERO),
            elapsed,
            duration,
            Some(observed_at),
            None,
            None,
        )
        .with_resets_at(resets_at)
    }

    #[test]
    fn disconnect_clears_web_history_without_touching_local_ring_or_leaking_accounts()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let t0 = 1_765_000_000_u64;
        let claude_5h = |source, used, ts, reset| {
            build_dashboard(
                ts,
                vec![active_with_source_and_windows(
                    ProviderId::ClaudePro,
                    None,
                    source,
                    vec![win_with(
                        WindowKind::Rolling5h,
                        None,
                        WindowDuration::ROLLING_5H,
                        used,
                        ts,
                        Some(reset),
                    )],
                )],
            )
        };

        // Unlabelled local CLI ring and unlabelled web account A ring stay strictly isolated.
        for (idx, (local_pct, web_pct)) in [(0.10, 0.60), (0.15, 0.70), (0.20, 0.80)]
            .into_iter()
            .enumerate()
        {
            let ts = t0 + (idx as u64) * 300;
            let mut local_snap = claude_5h(SourceHealth::LiveLocal, local_pct, ts, t0 + 18_000);
            record_and_attach_allowance_history(tmp.path(), &mut local_snap);

            let mut web_a = claude_5h(SourceHealth::WebSession, web_pct, ts, t0 + 18_000);
            record_and_attach_allowance_history(tmp.path(), &mut web_a);
            let hist_a = first_history(&web_a)?;
            assert_eq!(hist_a.len(), idx + 1);
            assert_eq!(
                hist_a.last().map(|pt| pt.used_percent),
                Some(Ratio::clamped(web_pct)?.percent_rounded())
            );
            assert!(!hist_a.iter().any(|pt| pt.used_percent <= 20));
        }

        // Disconnect web connector for ClaudePro; web history is removed while local CLI remains.
        assert!(crate::web_telemetry::remove_web_telemetry(
            tmp.path(),
            ProviderId::ClaudePro
        )?);

        let t3 = t0 + 1_200;
        let mut web_b = claude_5h(SourceHealth::WebSession, 0.05, t3, t3 + 18_000);
        record_and_attach_allowance_history(tmp.path(), &mut web_b);
        let hist_b = first_history(&web_b)?;
        assert_eq!(hist_b.len(), 1);
        assert_eq!(hist_b[0].used_percent, 5);
        assert!(!hist_b[0].reset_boundary);

        let mut local_read = claude_5h(SourceHealth::LiveLocal, 0.20, t0 + 600, t0 + 18_000);
        attach_allowance_history(tmp.path(), &mut local_read);
        let local_hist = first_history(&local_read)?;
        assert_eq!(
            local_hist
                .iter()
                .map(|pt| pt.used_percent)
                .collect::<Vec<_>>(),
            vec![10, 15, 20]
        );
        Ok(())
    }

    #[test]
    fn separates_window_kinds_and_pools_so_vanishing_5h_never_joins_with_7d()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let t0 = 1_765_000_000_u64;

        let make_google = |ts: u64, include_5h: bool, p5: f64, p7: f64| {
            let mut wins = Vec::new();
            if include_5h {
                wins.push(win_with(
                    WindowKind::Rolling5h,
                    Some("Gemini"),
                    WindowDuration::ROLLING_5H,
                    p5,
                    ts,
                    Some(t0 + 18_000),
                ));
            }
            wins.push(win_with(
                WindowKind::Weekly7d,
                Some("Claude & GPT"),
                WindowDuration::WEEKLY_7D,
                p7,
                ts,
                Some(t0 + 604_800),
            ));
            build_dashboard(
                ts,
                vec![active_with_source_and_windows(
                    ProviderId::GoogleUltra,
                    None,
                    SourceHealth::LiveLocal,
                    wins,
                )],
            )
        };

        let mut s1 = make_google(t0, true, 0.05, 0.98);
        record_and_attach_allowance_history(tmp.path(), &mut s1);
        let mut s2 = make_google(t0 + 300, true, 0.10, 0.98);
        record_and_attach_allowance_history(tmp.path(), &mut s2);
        assert_eq!(
            first_history(&s2)?
                .iter()
                .map(|pt| (pt.window_kind, pt.used_percent))
                .collect::<Vec<_>>(),
            vec![
                (Some(WindowKind::Rolling5h), 5),
                (Some(WindowKind::Rolling5h), 10)
            ]
        );

        // Once 5h disappears, 7d attaches strictly its own ring (never [5, 10, 100]).
        let mut s3 = make_google(t0 + 600, false, 0.0, 1.0);
        record_and_attach_allowance_history(tmp.path(), &mut s3);
        let hist7 = first_history(&s3)?;
        assert_eq!(
            hist7
                .iter()
                .map(|pt| (pt.window_kind, pt.used_percent))
                .collect::<Vec<_>>(),
            vec![
                (Some(WindowKind::Weekly7d), 98),
                (Some(WindowKind::Weekly7d), 98),
                (Some(WindowKind::Weekly7d), 100),
            ]
        );
        assert!(hist7.iter().all(|pt| !pt.reset_boundary));

        // First-time 7d window after 5h vanishes starts cleanly with 1 point.
        let tmp_fresh = TempDir::new()?;
        let mut f1 = build_dashboard(
            t0,
            vec![active_with_source_and_windows(
                ProviderId::GoogleUltra,
                None,
                SourceHealth::LiveLocal,
                vec![win_with(
                    WindowKind::Rolling5h,
                    Some("Gemini"),
                    WindowDuration::ROLLING_5H,
                    0.05,
                    t0,
                    Some(t0 + 18_000),
                )],
            )],
        );
        record_and_attach_allowance_history(tmp_fresh.path(), &mut f1);
        let mut f2 = make_google(t0 + 300, false, 0.0, 1.0);
        record_and_attach_allowance_history(tmp_fresh.path(), &mut f2);
        let fresh7 = first_history(&f2)?;
        assert_eq!(fresh7.len(), 1);
        assert_eq!(fresh7[0].window_kind, Some(WindowKind::Weekly7d));
        assert_eq!(fresh7[0].used_percent, 100);
        Ok(())
    }
}
