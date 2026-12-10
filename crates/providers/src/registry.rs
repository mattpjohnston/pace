use crate::cache::{CacheLoad, join_path, load_usage_cache};
use crate::fs_adapter::{NullCommandRunner, RealCommandRunner, RealFileSystem, SystemClock};
use crate::{chatgpt_plus, claude_pro, google_ultra, grok_ultra, opencode_go};
use pace_core::{
    Clock, CommandRunner, DashboardSnapshot, FileSystem, VirtualClock, build_dashboard,
};
use std::fs;
use std::path::Path;
use std::thread;

/// Probes all 5 Tier-1 providers in parallel using the injected boundaries and a single cache load.
#[must_use]
pub fn probe_all(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
) -> DashboardSnapshot {
    let cache = load_usage_cache(fs);
    let cache_ref: &CacheLoad = &cache;

    let snapshots = thread::scope(|s| {
        let h_claude = s.spawn(move || claude_pro::probe_with_cache(fs, clock, cache_ref));
        let h_google = s.spawn(move || google_ultra::probe_with_cache(fs, cmd, clock, cache_ref));
        let h_codex = s.spawn(move || chatgpt_plus::probe_with_cache(fs, clock, cache_ref));
        let h_opencode = s.spawn(move || opencode_go::probe_with_cache(fs, cmd, clock, cache_ref));
        let h_grok = s.spawn(move || grok_ultra::probe_with_cache(fs, cmd, clock, cache_ref));

        let mut results = Vec::with_capacity(5);
        for handle in [h_claude, h_google, h_codex, h_opencode, h_grok] {
            if let Ok(snap) = handle.join() {
                results.push(snap);
            }
        }
        results
    });

    build_dashboard(clock.now_unix_secs(), snapshots)
}

/// Probes the real host user environment (`$HOME` / XDG + real CLI subprocess probes).
#[must_use]
pub fn probe_local_system() -> DashboardSnapshot {
    let fs = RealFileSystem::from_env();
    let cmd = RealCommandRunner;
    let clock = SystemClock;
    probe_all(&fs, &cmd, &clock)
}

/// Returns a cached snapshot when younger than `ttl_secs`, otherwise probes live and writes atomically.
#[must_use]
pub fn probe_local_system_cached(ttl_secs: u64) -> DashboardSnapshot {
    let fs = RealFileSystem::from_env();
    let clock = SystemClock;
    let now = clock.now_unix_secs();

    let cache_path = fs
        .cache_dir()
        .map(|dir| join_path(&dir, &["pace", "last-snapshot.json"]));

    if ttl_secs > 0
        && let Some(path) = &cache_path
        && let Ok(raw) = fs.read_to_string(path)
        && let Ok(cached) = serde_json::from_str::<DashboardSnapshot>(&raw)
        && cached.schema_version == pace_core::domain::SNAPSHOT_SCHEMA_VERSION
        && now.saturating_sub(cached.captured_at_unix_secs) <= ttl_secs
    {
        return cached;
    }

    let snapshot = probe_local_system();
    if let Some(path) = &cache_path
        && let Some(parent) = Path::new(path).parent()
        && fs::create_dir_all(parent).is_ok()
        && let Ok(json) = serde_json::to_string(&snapshot)
    {
        let tmp_path = format!("{path}.tmp");
        if fs::write(&tmp_path, json).is_ok() {
            let _ = fs::rename(&tmp_path, path);
        }
    }
    snapshot
}

/// Probes a synthetic fixture home directory with [`NullCommandRunner`] and deterministic clock.
#[must_use]
pub fn probe_fixture_dir(fixture_home: &str, now_unix_secs: u64) -> DashboardSnapshot {
    let fs = RealFileSystem::with_home(fixture_home);
    let cmd = NullCommandRunner;
    let clock = VirtualClock::new(now_unix_secs);
    probe_all(&fs, &cmd, &clock)
}

/// Probes a synthetic fixture home directory with a caller-supplied [`CommandRunner`] (for contract tests).
#[must_use]
pub fn probe_fixture_with_cmd(
    fixture_home: &str,
    cmd: &dyn CommandRunner,
    now_unix_secs: u64,
) -> DashboardSnapshot {
    let fs = RealFileSystem::with_home(fixture_home);
    let clock = VirtualClock::new(now_unix_secs);
    probe_all(&fs, cmd, &clock)
}
