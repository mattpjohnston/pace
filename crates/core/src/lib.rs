pub mod domain;
pub mod pacing;
pub mod ports;
pub mod sim;

pub use domain::{
    AttributionSummary, BottleneckSummary, DashboardSnapshot, DomainError, NonEmptyLabel,
    ObservedWarning, PaceStatus, ProviderId, ProviderSnapshot, ProviderState, QuotaWindow, Ratio,
    SourceHealth, UsdAmount, WindowDuration, WindowKind,
};
pub use pacing::{
    build_dashboard, compute_observation_id, evaluate_pace, extract_observed_warning,
    extract_observed_warning_for_bottleneck, make_quota_window, remaining_secs, select_bottleneck,
    select_bottleneck_at,
};
pub use ports::{Clock, CommandError, CommandOutput, CommandRunner, FileSystem, FsError};
pub use sim::{SimConfig, SimReport, SimViolation, VirtualClock, run_simulation};
