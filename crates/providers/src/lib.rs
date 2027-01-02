pub mod aider;
pub mod budgets;
pub mod cache;
pub mod chatgpt_plus;
pub mod claude_pro;
pub mod cursor;
pub mod custom_plugins;
pub mod deepseek;
pub mod fs_adapter;
pub mod github_copilot;
pub mod google_ultra;
pub mod grok_ultra;
pub mod history;
pub mod http_curl;
pub mod kimi_local;
pub mod moonshot_api;
pub mod opencode_go;
pub mod openrouter;
pub mod registry;
pub mod secret_store;
pub mod setup;
pub mod spend;
mod tier_b_balance;
pub mod update;
pub mod watchdog;
pub mod web_parsers;
pub mod web_telemetry;

pub use budgets::{
    BUDGETS_FILE_NAME, BudgetsLoad, MAX_BUDGETS_FILE_BYTES, attach_local_budgets, budgets_path,
    budgets_state_fingerprint, detect_known_accounts_for_provider,
    is_unmatched_budget_account_message, load_budgets, parse_budget_spec, save_budgets_to_dir,
};
pub use custom_plugins::{
    CUSTOM_PROVIDER_CONTRACT, CUSTOM_PROVIDER_SCHEMA_VERSION, CustomPluginEntry,
    CustomProviderListRow, CustomProvidersConfig, CustomProvidersListReport,
    DEFAULT_PLUGIN_TIMEOUT_MS, MAX_ENABLED_CUSTOM_PLUGINS, MAX_PLUGIN_DEGRADED_HINT_CHARS,
    MAX_PLUGIN_HINT_CHARS, MAX_PLUGIN_LABEL_CHARS, MAX_PLUGIN_STDOUT_BYTES, MAX_PLUGIN_TIMEOUT_MS,
    MAX_PLUGIN_WINDOWS, MAX_PROVIDERS_CONFIG_BYTES, MIN_PLUGIN_TIMEOUT_MS,
    PROVIDERS_CONFIG_FILE_NAME, PluginsConfigLoad, build_list_report, execute_custom_plugin,
    execute_custom_plugin_with_timeout_flag, load_providers_config,
    load_providers_config_with_fingerprint, make_config_error_snapshot, parse_custom_provider_arg,
    parse_plugin_payload, parse_providers_config_str, providers_config_path,
    providers_config_state_fingerprint,
};
pub use fs_adapter::{
    NullCommandRunner, RealCommandRunner, RealFileSystem, ScopedCommandRunner, SystemClock,
    augmented_search_path, local_utc_offset_secs, resolve_program_path,
};
pub use registry::{
    AMBIENT_STALE_MAX_AGE_SECS, AMBIENT_WARM_TTL_SECS, AmbientCacheOutcome, AmbientProbeResult,
    BACKGROUND_REFRESH_COOLDOWN_SECS, BACKGROUND_REFRESH_DISABLE_ENV, ProviderAdapter,
    ProviderProbeContext, ProviderProbeOutcome, ProviderRegistry, RECENT_LIVE_GRACE_SECS,
    is_background_refresh_disabled, load_cached_snapshot, load_local_retained_observation,
    load_retained_observation, preserve_recent_live_on_timeout, probe_all,
    probe_all_with_secret_store, probe_ambient_with, probe_fixture_dir, probe_fixture_with_cmd,
    probe_local_instant, probe_local_presence, probe_local_system, probe_local_system_ambient,
    probe_local_system_ambient_with_refresh, probe_local_system_cached, probe_local_system_fresh,
    record_local_observation, record_local_warning, record_observation_in_cache,
    record_warning_in_cache, run_locked_background_refresh, spawn_detached_refresh_executable,
    try_trigger_background_refresh,
};
pub use spend::{local_tz_offset_secs, probe_fixture_spend, probe_local_spend_cached, probe_spend};
pub use tier_b_balance::{invalidate_tier_b_slot_caches, tier_b_cache_slot_key};
