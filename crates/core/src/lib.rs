pub mod domain;
pub mod menubar;
pub mod notifications;
pub mod pacing;
pub mod ports;
pub mod sim;
pub mod spend;

pub use domain::{
    ALLOWANCE_HISTORY_FUTURE_SKEW_SECS, ALLOWANCE_HISTORY_OFFLINE_GAP_SECS,
    ALLOWANCE_HISTORY_RESET_DROP_PCT, ALLOWANCE_HISTORY_RESET_JITTER_SECS, AllowanceHistoryPoint,
    AllowanceHistoryRing, AllowanceObservation, AttributionSummary, BUDGET_CONFIG_SCHEMA_VERSION,
    BottleneckSummary, BudgetConfig, BudgetPeriod, BudgetRule, CreditBalanceEntry,
    CustomProviderId, DashboardSnapshot, DomainError, MAX_ALLOWANCE_HISTORY_POINTS,
    MAX_BUDGET_RULES, NonEmptyLabel, ObservedWarning, PaceStatus, ProviderCapabilities,
    ProviderDescriptor, ProviderId, ProviderSnapshot, ProviderState, QuotaModel, QuotaWindow,
    Ratio, RefreshAttempt, RefreshAttemptKind, ResetTokensSummary, SourceHealth, UsdAmount,
    WindowDuration, WindowKind, escape_markup_text, format_currency_balance,
    select_headline_credit_balance,
};
pub use menubar::{
    MAX_MENU_BAR_RULES, MenuBarEvalInput, MenuBarLayoutRule, MenuBarPredicate, MenuBarSeverity,
    MenuBarToken, default_menu_bar_rules, render_menu_bar_rules, sanitize_menu_bar_rules,
};
pub use notifications::{
    LimitResetNotificationReceipt, MAX_RESET_RECEIPTS, RESET_BOUNDARY_JITTER_SECS,
    RESET_NOTIFICATIONS_SCHEMA_VERSION, RESET_NOTIFY_MIN_USED_PERCENT,
    RESET_TOKEN_EXPIRY_LEAD_SECS, ResetNotificationEvent, ResetNotificationState,
    ResetTokenExpiryKey, ResetTokenExpiryNotificationEvent, ResetTokenExpiryNotificationReceipt,
    TrackedResetWindow, WindowIdentityKey, evaluate_reset_notifications,
    evaluate_reset_token_expiry_notifications, has_receipt, has_token_expiry_receipt,
    record_receipt, record_token_expiry_receipt,
};
pub use pacing::{
    STALE_OBSERVATION_SECS, SnapshotFreshnessSummary, SustainableBurnRate, SustainableRateUnit,
    WARMUP_OVERRIDE_USED_PPM, WindowUrgencyKey, budget_used_ratio, build_dashboard,
    build_dashboard_evaluated_at, calendar_day_window, calendar_month_window,
    compute_observation_id, effective_resets_in_secs, evaluate_pace, extract_observed_warning,
    extract_observed_warning_for_bottleneck, find_bottleneck_provider_idx, format_on_pace_verdict,
    format_sustainable_burn_rate, is_attached_local_budget_window, make_budget_quota_window,
    make_quota_window, provider_freshness_tag, provider_min_observed_ts,
    provider_window_urgency_key_at, remaining_secs, select_bottleneck, select_bottleneck_at,
    select_bottleneck_evaluated_at, snapshot_ref_now, summarize_snapshot_freshness,
    sustainable_burn_rate, warmup_secs_for_window, window_urgency_sort_key_at,
    windows_and_balances_min_observed_ts,
};
pub use ports::{
    Clock, CommandError, CommandOutput, CommandRunner, FileSystem, FsError, SecretStore,
    SecretStoreError,
};
pub use sim::{
    SimConfig, SimReport, SimViolation, VirtualClock, run_fleet_simulation, run_simulation,
};
pub use spend::{
    DEFAULT_SPEND_WINDOW_DAYS, DailySpendBucket, ExactMicroDecimal, ExactMicroDelta,
    MAX_OPENCODE_MICROUSD, MAX_SPEND_WINDOW_DAYS, ModelPricing, ModelSpendSummary,
    ProjectSpendSummary, ProviderDaySpend, ProviderSpendSummary, RECENT_RATE_WINDOW_SECS,
    SPEND_SCHEMA_VERSION, SpendRollupEntry, SpendSnapshot, SpendTotals, TokenCounts,
    UNATTRIBUTED_PROJECT, build_spend_snapshot, build_spend_snapshot_with_coverage,
    days_since_epoch_to_ymd, format_token_split, format_tokens_compact, format_tokens_per_min,
    lookup_model_pricing, tokens_per_min_over_recent_window, unix_secs_to_ymd,
    ymd_to_days_since_epoch,
};
