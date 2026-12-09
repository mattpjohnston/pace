use crate::chatgpt_plus::ChatGptPlusAdapter;
use crate::claude_pro::ClaudeProAdapter;
use crate::fs_adapter::{RealFileSystem, SystemClock};
use crate::google_ultra::GoogleUltraAdapter;
use crate::grok_ultra::GrokUltraAdapter;
use crate::opencode_go::OpenCodeGoAdapter;
use pace_core::{
    Clock, DashboardSnapshot, FileSystem, ProviderAdapter, VirtualClock, build_dashboard,
};

/// Probes all 5 Tier-1 providers using the injected [`FileSystem`] and [`Clock`].
#[must_use]
pub fn probe_all(fs: &dyn FileSystem, clock: &dyn Clock) -> DashboardSnapshot {
    let adapters: [&dyn ProviderAdapter; 5] = [
        &ClaudeProAdapter,
        &GoogleUltraAdapter,
        &ChatGptPlusAdapter,
        &OpenCodeGoAdapter,
        &GrokUltraAdapter,
    ];

    let snapshots = adapters
        .iter()
        .map(|adapter| adapter.probe(fs, clock))
        .collect();

    build_dashboard(clock.now_unix_secs(), snapshots)
}

/// Probes the real host user environment (`$HOME` / `%USERPROFILE%`).
#[must_use]
pub fn probe_local_system() -> DashboardSnapshot {
    let fs = RealFileSystem::from_env();
    let clock = SystemClock;
    probe_all(&fs, &clock)
}

/// Probes a synthetic fixture home directory with a deterministic clock (for tests and `--fixture-dir`).
#[must_use]
pub fn probe_fixture_dir(fixture_home: &str, now_unix_secs: u64) -> DashboardSnapshot {
    let fs = RealFileSystem::with_home(fixture_home);
    let clock = VirtualClock::new(now_unix_secs);
    probe_all(&fs, &clock)
}
