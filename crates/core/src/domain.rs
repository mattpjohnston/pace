use core::fmt;
use core::num::NonZeroU64;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use ts_rs::TS;

/// Schema version for `DashboardSnapshot` payloads shared across CLI, TUI, and GUI.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;

/// Errors produced when constructing validated domain refinement types.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DomainError {
    /// Ratio was outside `[0.0, 1.0]` or non-finite.
    #[error("ratio must be finite and within 0.0..=1.0, got {0}")]
    InvalidRatio(String),
    /// Denominator was zero when building a ratio.
    #[error("ratio denominator must be non-zero")]
    ZeroDenominator,
    /// Duration in seconds was zero.
    #[error("window duration must be greater than zero seconds")]
    ZeroDuration,
    /// Label was blank after trimming whitespace.
    #[error("label must not be empty")]
    EmptyLabel,
}

/// Finite normalized ratio strictly constrained to `[0.0, 1.0]`.
#[derive(Clone, Copy, PartialEq, PartialOrd, TS)]
#[ts(type = "number")]
pub struct Ratio(f64);

impl Ratio {
    /// Zero (`0.0`).
    pub const ZERO: Self = Self(0.0);
    /// Full (`1.0`).
    pub const ONE: Self = Self(1.0);

    /// Constructs a [`Ratio`] after checking finiteness and bounds `[0.0, 1.0]`.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidRatio`] if `value` is `NaN`, infinite, `< 0.0`, or `> 1.0`.
    pub fn new(value: f64) -> Result<Self, DomainError> {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(DomainError::InvalidRatio(value.to_string()));
        }
        let normalized = if value <= 0.0 { 0.0 } else { value };
        Ok(Self(normalized))
    }

    /// Constructs a [`Ratio`] from a finite float by clamping into `[0.0, 1.0]`.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidRatio`] if `value` is `NaN` or infinite.
    pub fn clamped(value: f64) -> Result<Self, DomainError> {
        if !value.is_finite() {
            return Err(DomainError::InvalidRatio(value.to_string()));
        }
        Ok(Self(value.clamp(0.0, 1.0)))
    }

    /// Constructs a [`Ratio`] from integer numerator/denominator counts, clamping excess to `1.0`.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::ZeroDenominator`] if `cap == 0`.
    pub fn from_parts(used: u64, cap: u64) -> Result<Self, DomainError> {
        if cap == 0 {
            return Err(DomainError::ZeroDenominator);
        }
        let capped = used.min(cap);
        let scaled = u128::from(capped)
            .saturating_mul(1_000_000)
            .checked_div(u128::from(cap))
            .unwrap_or(1_000_000);
        let micro = u32::try_from(scaled.min(1_000_000)).unwrap_or(1_000_000);
        Ok(Self(f64::from(micro) / 1_000_000.0))
    }

    /// Returns the underlying `f64` value in `[0.0, 1.0]`.
    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }

    /// Returns the integer percentage rounded to `[0, 100]`.
    #[must_use]
    pub fn percent_rounded(self) -> u8 {
        let pct = self.0.mul_add(100.0, 0.5);
        (0_u8..=100).rfind(|&n| pct >= f64::from(n)).unwrap_or(0)
    }
}

impl fmt::Debug for Ratio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ratio({:.4})", self.0)
    }
}

impl Serialize for Ratio {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.0)
    }
}

impl<'de> Deserialize<'de> for Ratio {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f64::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

/// Strictly positive duration in seconds for a quota reset window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, TS)]
#[ts(type = "number")]
pub struct WindowDuration(NonZeroU64);

impl WindowDuration {
    /// Standard 5-hour rolling window (`18_000` seconds).
    pub const ROLLING_5H: Self = Self(NonZeroU64::MIN.saturating_add(17_999));
    /// Standard 7-day rolling or calendar window (`604_800` seconds).
    pub const WEEKLY_7D: Self = Self(NonZeroU64::MIN.saturating_add(604_799));
    /// Daily 24-hour window (`86_400` seconds).
    pub const DAILY_24H: Self = Self(NonZeroU64::MIN.saturating_add(86_399));
    /// 30-day billing window (`2_592_000` seconds).
    pub const MONTHLY_30D: Self = Self(NonZeroU64::MIN.saturating_add(2_591_999));

    /// Constructs a [`WindowDuration`] from non-zero seconds.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::ZeroDuration`] when `seconds == 0`.
    pub const fn new(seconds: u64) -> Result<Self, DomainError> {
        match NonZeroU64::new(seconds) {
            Some(nz) => Ok(Self(nz)),
            None => Err(DomainError::ZeroDuration),
        }
    }

    /// Returns the window duration in seconds.
    #[must_use]
    pub const fn as_secs(self) -> u64 {
        self.0.get()
    }
}

/// Trimmed non-empty string label guaranteed by construction and deserialization.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, TS)]
#[ts(type = "string")]
pub struct NonEmptyLabel(String);

impl NonEmptyLabel {
    /// Creates a [`NonEmptyLabel`] after trimming surrounding whitespace.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::EmptyLabel`] if the trimmed label is empty.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, DomainError> {
        let trimmed = raw.as_ref().trim();
        if trimmed.is_empty() {
            return Err(DomainError::EmptyLabel);
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Borrows the validated label slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns a guaranteed non-empty fallback label (`"pace"`).
    #[must_use]
    pub fn fallback() -> Self {
        Self("pace".to_owned())
    }
}

impl<'de> Deserialize<'de> for NonEmptyLabel {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for NonEmptyLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Secret-holding wrapper that masks `Debug`/`Display` and omits `Serialize` by design.
#[derive(Clone, PartialEq, Eq)]
pub struct Redacted<T>(T);

impl<T> Redacted<T> {
    /// Wraps a sensitive value so it can never be accidentally logged or serialized.
    #[must_use]
    pub const fn new(inner: T) -> Self {
        Self(inner)
    }

    /// Returns whether the wrapped string has non-zero length without exposing its contents.
    #[must_use]
    pub fn is_present(&self) -> bool
    where
        T: AsRef<str>,
    {
        !self.0.as_ref().trim().is_empty()
    }
}

impl<T> fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl<T> fmt::Display for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Closed set of Tier-1 AI providers tracked by `pace`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    /// Google AI Ultra / Antigravity / Gemini CLI.
    GoogleUltra,
    /// `OpenAI` `ChatGPT` Plus / Codex CLI.
    ChatGptPlus,
    /// Anthropic Claude Pro / Claude Code.
    ClaudePro,
    /// `OpenCode` Go subscription pool.
    OpenCodeGo,
    /// xAI Grok Ultra / Grok Build weekly pool.
    GrokUltra,
}

impl ProviderId {
    /// Canonical ordered list of all Tier-1 providers.
    pub const ALL: [Self; 5] = [
        Self::ClaudePro,
        Self::GoogleUltra,
        Self::ChatGptPlus,
        Self::OpenCodeGo,
        Self::GrokUltra,
    ];

    /// Human-readable provider name.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::GoogleUltra => "Google Ultra",
            Self::ChatGptPlus => "ChatGPT Plus",
            Self::ClaudePro => "Claude Pro",
            Self::OpenCodeGo => "OpenCode Go",
            Self::GrokUltra => "Grok Ultra",
        }
    }

    /// Compact identifier used in Layer 0 statusbar / tmux / Waybar output.
    #[must_use]
    pub const fn short_code(self) -> &'static str {
        match self {
            Self::GoogleUltra => "Gemini",
            Self::ChatGptPlus => "Codex",
            Self::ClaudePro => "Claude",
            Self::OpenCodeGo => "OpenCode",
            Self::GrokUltra => "Grok",
        }
    }

    /// Kebab-case slug for CLI flags and snapshot matching.
    #[must_use]
    pub const fn cli_slug(self) -> &'static str {
        match self {
            Self::GoogleUltra => "google-ultra",
            Self::ChatGptPlus => "chatgpt-plus",
            Self::ClaudePro => "claude-pro",
            Self::OpenCodeGo => "opencode-go",
            Self::GrokUltra => "grok-ultra",
        }
    }
}

/// Time window cadence for a provider quota meter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    /// Rolling 5-hour session window.
    #[serde(rename = "rolling_5h")]
    Rolling5h,
    /// Rolling or calendar 7-day weekly cap.
    #[serde(rename = "weekly_7d")]
    Weekly7d,
    /// Monthly billing cycle pool (e.g. `OpenCode` Go).
    Monthly,
    /// Daily spend or request budget.
    DailyApi,
}

impl WindowKind {
    /// Compact axis label rendered next to each bullet bar.
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Rolling5h => "5h",
            Self::Weekly7d => "7d",
            Self::Monthly => "30d",
            Self::DailyApi => "Day",
        }
    }
}

/// Actionable pacing state derived by comparing consumed quota against elapsed window time.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaceStatus {
    /// Consumed quota is at or below the elapsed-time pace marker.
    OnPace {
        /// Normalized headroom (`elapsed - used`).
        headroom: Ratio,
    },
    /// Consumed quota exceeds the elapsed-time pace marker and risks early exhaustion.
    BurningHot {
        /// Multiplier over neutral pace (`used / elapsed`, or burst factor at `t = 0`).
        overrun_ratio: f64,
        /// Projected seconds until 100% exhaustion at the current burn rate.
        projected_exhaustion_secs: u64,
    },
    /// Quota has reached 100% consumption.
    Exhausted,
    /// Window telemetry is unavailable or incomplete.
    Unknown,
}

/// Single quota bullet-graph window inside an active provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct QuotaWindow {
    /// Window cadence (`5h`, `7d`, `30d`, `Day`).
    pub kind: WindowKind,
    /// Fraction of quota consumed (`0.0..=1.0`).
    pub used: Ratio,
    /// Fraction of window time elapsed (`0.0..=1.0`) — renders the vertical bullet pace tick.
    pub elapsed: Ratio,
    /// Total duration of this window in seconds.
    pub window_secs: u64,
    /// Remaining seconds until window reset.
    pub resets_in_secs: u64,
    /// Actionable pacing status derived from `(used, elapsed, window_secs)`.
    pub pace: PaceStatus,
    /// Optional estimated spend in USD for this window.
    pub cost_usd: Option<f64>,
    /// Optional dollar cap in USD for pool-based plans (such as `OpenCode` Go).
    pub budget_usd: Option<f64>,
}

/// Layer 2 attribution summary pinpointing which repo and model consumed the most quota.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct AttributionSummary {
    /// Most active local repository or workspace name.
    pub top_project: NonEmptyLabel,
    /// Primary model driving token consumption.
    pub top_model: NonEmptyLabel,
    /// Prompt cache hit ratio when observable locally.
    pub cache_hit_ratio: Option<Ratio>,
}

/// Underlying data source reliability for a probed provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum SourceHealth {
    /// Parsed directly from local provider session or JSONL logs.
    LiveLocal,
    /// Loaded from pace's non-secret local telemetry snapshot file.
    SnapshotCache,
    /// Local install/config detected, but provider exposes no local quota endpoint.
    DetectedNoApi,
    /// Provider directory or CLI was not detected locally.
    Missing,
    /// Local files existed, but telemetry payload could not be parsed cleanly.
    ParseError,
}

/// Current operational state for a provider in the dashboard snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProviderState {
    /// Provider is active and reporting one or more quota windows.
    Active {
        /// Subscription tier or runtime label (e.g. `Claude Pro`, `Antigravity`).
        plan_label: NonEmptyLabel,
        /// Ordered quota windows (typically 1–3).
        windows: Vec<QuotaWindow>,
        /// Normalized recent burn samples (`0..=100`) for Layer 2 sparklines.
        sparkline: Vec<u8>,
        /// Optional top project/model attribution for Layer 2 inspector.
        top_attribution: Option<AttributionSummary>,
    },
    /// Provider was not detected or has no telemetry configured yet.
    Unconfigured {
        /// Short setup hint shown only in Inspector / `pace doctor`.
        hint: NonEmptyLabel,
    },
    /// Provider is detected but cannot report quota cleanly right now.
    Degraded {
        /// Sanitized reason (never contains secrets).
        reason: NonEmptyLabel,
    },
}

/// Complete status snapshot for one Tier-1 provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProviderSnapshot {
    /// Closed provider identifier.
    pub id: ProviderId,
    /// Human-readable display name.
    pub display_name: NonEmptyLabel,
    /// Short name for compact surfaces.
    pub short_code: NonEmptyLabel,
    /// Telemetry source health.
    pub source_health: SourceHealth,
    /// Safe directory path detected locally (never points to raw secrets).
    pub detected_path: Option<String>,
    /// Current state (`Active`, `Unconfigured`, or `Degraded`).
    pub state: ProviderState,
}

/// Single highest-pressure bottleneck surfaced in Layer 0 statusbar / tray icon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct BottleneckSummary {
    /// Bottleneck provider ID.
    pub provider_id: ProviderId,
    /// Short label (e.g. `Claude`).
    pub provider_short: NonEmptyLabel,
    /// Most constrained window (`5h`, `7d`, etc.).
    pub window_kind: WindowKind,
    /// Rounded used percentage (`0..=100`).
    pub used_percent: u8,
    /// Seconds until reset.
    pub resets_in_secs: u64,
    /// Pacing verdict for exception-only color encoding.
    pub pace: PaceStatus,
}

/// Top-level immutable snapshot shared across CLI, TUI, and GUI IPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct DashboardSnapshot {
    /// Contract schema version.
    pub schema_version: u32,
    /// Capture timestamp (injected via `Clock` trait).
    pub captured_at_unix_secs: u64,
    /// Count of providers currently in `ProviderState::Active`.
    pub active_count: u8,
    /// Total Tier-1 providers evaluated (`5`).
    pub total_providers: u8,
    /// Single highest-pressure window for Layer 0 ambient glanceability.
    pub bottleneck: Option<BottleneckSummary>,
    /// Ordered list of provider snapshots.
    pub providers: Vec<ProviderSnapshot>,
}
