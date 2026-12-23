pub mod domain;
pub mod pacing;
pub mod ports;
pub mod sim;

pub use domain::{
    AttributionSummary, BottleneckSummary, DashboardSnapshot, DomainError, NonEmptyLabel,
    ObservedWarning, PaceStatus, ProviderId, ProviderSnapshot, ProviderState, QuotaWindow, Ratio,
    RefreshAttempt, RefreshAttemptKind, SourceHealth, UsdAmount, WindowDuration, WindowKind,
};
pub use pacing::{
    STALE_OBSERVATION_SECS, SnapshotFreshnessSummary, build_dashboard, compute_observation_id,
    evaluate_pace, extract_observed_warning, extract_observed_warning_for_bottleneck,
    make_quota_window, provider_freshness_tag, remaining_secs, select_bottleneck,
    select_bottleneck_at, snapshot_ref_now, summarize_snapshot_freshness,
};
pub use ports::{Clock, CommandError, CommandOutput, CommandRunner, FileSystem, FsError};
pub use sim::{SimConfig, SimReport, SimViolation, VirtualClock, run_simulation};
