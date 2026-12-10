pub mod domain;
pub mod pacing;
pub mod ports;
pub mod sim;

pub use domain::{
    AttributionSummary, BottleneckSummary, DashboardSnapshot, DomainError, NonEmptyLabel,
    PaceStatus, ProviderId, ProviderSnapshot, ProviderState, QuotaWindow, Ratio, SourceHealth,
    UsdAmount, WindowDuration, WindowKind,
};
pub use pacing::{
    build_dashboard, evaluate_pace, make_quota_window, remaining_secs, select_bottleneck,
};
pub use ports::{
    Clock, CommandError, CommandOutput, CommandRunner, FileSystem, FsError, ProviderAdapter,
};
pub use sim::{SimConfig, SimReport, SimViolation, VirtualClock, run_simulation};
