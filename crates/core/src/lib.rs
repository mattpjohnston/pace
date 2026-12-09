pub mod domain;
pub mod pacing;
pub mod ports;
pub mod sim;

pub use domain::{
    AttributionSummary, BottleneckSummary, DashboardSnapshot, DomainError, NonEmptyLabel,
    PaceStatus, ProviderId, ProviderSnapshot, ProviderState, QuotaWindow, Ratio, Redacted,
    SourceHealth, WindowDuration, WindowKind,
};
pub use pacing::{build_dashboard, evaluate_pace, remaining_secs, select_bottleneck};
pub use ports::{Clock, FileSystem, FsError, ProviderAdapter};
pub use sim::{SimConfig, SimReport, SimViolation, VirtualClock, run_simulation};
