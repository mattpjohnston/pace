pub mod cache;
pub mod chatgpt_plus;
pub mod claude_pro;
pub mod fs_adapter;
pub mod github_copilot;
pub mod google_ultra;
pub mod grok_ultra;
pub mod opencode_go;
pub mod registry;
pub mod setup;
pub mod spend;
pub mod update;
pub mod watchdog;
pub mod web_parsers;
pub mod web_telemetry;

pub use fs_adapter::{
    NullCommandRunner, RealCommandRunner, RealFileSystem, SystemClock, augmented_search_path,
    local_utc_offset_secs, resolve_program_path,
};
pub use registry::{
    RECENT_LIVE_GRACE_SECS, load_cached_snapshot, load_local_retained_observation,
    load_retained_observation, preserve_recent_live_on_timeout, probe_all, probe_fixture_dir,
    probe_fixture_with_cmd, probe_local_instant, probe_local_presence, probe_local_system,
    probe_local_system_cached, probe_local_system_fresh, record_local_observation,
    record_local_warning, record_observation_in_cache, record_warning_in_cache,
};
pub use spend::{local_tz_offset_secs, probe_fixture_spend, probe_local_spend_cached, probe_spend};
