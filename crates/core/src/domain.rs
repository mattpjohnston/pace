use core::fmt;
use core::num::NonZeroU64;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Cow;
use thiserror::Error;
use ts_rs::TS;

/// Schema version for `DashboardSnapshot` payloads shared across CLI, TUI, and GUI IPC.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 2;

/// Maximum number of timestamped allowance history points retained per provider account.
pub const MAX_ALLOWANCE_HISTORY_POINTS: usize = 96;

/// Minimum elapsed time in seconds between consecutive observations to flag an offline gap (`> 30m`).
pub const ALLOWANCE_HISTORY_OFFLINE_GAP_SECS: u64 = 1_800;

/// Clock/API jitter tolerance in seconds when comparing window reset anchors across polls.
pub const ALLOWANCE_HISTORY_RESET_JITTER_SECS: u64 = 60;

/// Minimum single-step percentage drop for the same window cadence that indicates a reset boundary.
pub const ALLOWANCE_HISTORY_RESET_DROP_PCT: u8 = 15;

/// Maximum forward clock skew in seconds tolerated for allowance history timestamps (`5m`,
/// matching provider telemetry skew bounds) before future points are rejected or pruned.
pub const ALLOWANCE_HISTORY_FUTURE_SKEW_SECS: u64 = 300;

/// Errors produced when constructing validated domain refinement types.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DomainError {
    /// Ratio was outside `[0.0, 1.0]` or non-finite.
    #[error("ratio must be finite and within 0.0..=1.0, got {0}")]
    InvalidRatio(String),
    /// Percentage was outside `0..=100`.
    #[error("percentage must be within 0..=100, got {0}")]
    InvalidPercent(u8),
    /// Denominator was zero when building a ratio.
    #[error("ratio denominator must be non-zero")]
    ZeroDenominator,
    /// Duration in seconds was zero.
    #[error("window duration must be greater than zero seconds")]
    ZeroDuration,
    /// Label was blank after trimming whitespace.
    #[error("label must not be empty")]
    EmptyLabel,
    /// Monetary USD amount was negative or non-finite.
    #[error("USD amount must be finite and >= 0.0, got {0}")]
    InvalidUsdAmount(String),
    /// Monetary budget limit was zero.
    #[error("budget limit must be greater than zero USD")]
    ZeroBudget,
    /// Provider identifier or custom slug failed validation.
    #[error("invalid provider identifier: {0}")]
    InvalidProviderId(String),
}

fn u64_to_f64_exact(value: u64) -> f64 {
    let hi = u32::try_from(value >> 32).unwrap_or(u32::MAX);
    let lo = u32::try_from(value & u64::from(u32::MAX)).unwrap_or(u32::MAX);
    f64::mul_add(f64::from(hi), 4_294_967_296.0, f64::from(lo))
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "2026-12-10: callers pass finite non-negative values clamped to <= 1e13 (< 2^53)"
)]
fn round_nonneg_f64_to_u64(value: f64, max_units: u64) -> u64 {
    value.clamp(0.0, u64_to_f64_exact(max_units)) as u64
}

fn f64_to_ppm(value: f64) -> u32 {
    if value <= 0.0 {
        return 0;
    }
    if value >= 1.0 {
        return 1_000_000;
    }
    let rounded = round_nonneg_f64_to_u64(value.mul_add(1_000_000.0, 0.5), 999_999);
    u32::try_from(rounded).unwrap_or(999_999).max(1)
}

/// Finite normalized ratio stored as exact integer parts-per-million (`0..=1_000_000`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, TS)]
#[ts(type = "number")]
pub struct Ratio(u32);

impl Ratio {
    /// Zero (`0.0`).
    pub const ZERO: Self = Self(0);
    /// Full (`1.0`).
    pub const ONE: Self = Self(1_000_000);

    /// Constructs a [`Ratio`] after checking finiteness and bounds `[0.0, 1.0]`.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidRatio`] if `value` is `NaN`, infinite, `< 0.0`, or `> 1.0`.
    pub fn new(value: f64) -> Result<Self, DomainError> {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(DomainError::InvalidRatio(value.to_string()));
        }
        Ok(Self(f64_to_ppm(value)))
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
        Ok(Self(f64_to_ppm(value.clamp(0.0, 1.0))))
    }

    /// Constructs a [`Ratio`] from integer numerator/denominator counts, clamping excess to `1.0`.
    /// Preserves non-zero positivity (`>= 1 ppm`) when `used > 0` so early seconds never become `0.0`.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::ZeroDenominator`] if `cap == 0`.
    pub fn from_parts(used: u64, cap: u64) -> Result<Self, DomainError> {
        if cap == 0 {
            return Err(DomainError::ZeroDenominator);
        }
        let capped = used.min(cap);
        if capped == 0 {
            return Ok(Self::ZERO);
        }
        if capped == cap {
            return Ok(Self::ONE);
        }
        let scaled = u128::from(capped)
            .saturating_mul(1_000_000)
            .checked_div(u128::from(cap))
            .unwrap_or(999_999);
        let micro = u32::try_from(scaled.clamp(1, 999_999)).unwrap_or(999_999);
        Ok(Self(micro))
    }

    /// Returns the underlying `f64` value in `[0.0, 1.0]`.
    #[must_use]
    pub fn get(self) -> f64 {
        f64::from(self.0) / 1_000_000.0
    }

    /// Returns exact integer parts-per-million (`0..=1_000_000`).
    #[must_use]
    pub const fn to_ppm(self) -> u32 {
        self.0
    }

    /// Returns the integer percentage rounded to `[0, 100]`, capping `< 1.0` at `99`.
    #[must_use]
    pub fn percent_rounded(self) -> u8 {
        if self.0 >= 1_000_000 {
            return 100;
        }
        u8::try_from(((self.0 + 5_000) / 10_000).min(99)).unwrap_or(99)
    }
}

impl fmt::Debug for Ratio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ratio({:.4})", self.get())
    }
}

impl Serialize for Ratio {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.get())
    }
}

impl<'de> Deserialize<'de> for Ratio {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f64::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

/// Finite non-negative monetary amount in USD quantized to `$0.0001` (`tenths of a cent`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, TS)]
#[ts(type = "number")]
pub struct UsdAmount(u64);

impl UsdAmount {
    /// Zero USD (`$0.00`).
    pub const ZERO: Self = Self(0);
    /// Maximum supported amount in tenths of a cent (`$1_000_000_000.0000`).
    pub const MAX_TENTH_CENTS: u64 = 10_000_000_000_000;

    /// Constructs a validated non-negative [`UsdAmount`] quantized to `$0.0001`.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidUsdAmount`] if `value` is `NaN`, infinite, negative, or exceeds `$1_000_000_000`.
    pub fn new(value: f64) -> Result<Self, DomainError> {
        const MAX_USD: f64 = 1_000_000_000.0;
        if !value.is_finite() || value < 0.0 || value > MAX_USD {
            return Err(DomainError::InvalidUsdAmount(value.to_string()));
        }
        let units = round_nonneg_f64_to_u64(value.mul_add(10_000.0, 0.5), Self::MAX_TENTH_CENTS);
        Ok(Self(units))
    }

    /// Constructs a [`UsdAmount`] from exact integer tenths of a cent (`$0.0001` units).
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidUsdAmount`] when `units > Self::MAX_TENTH_CENTS`.
    pub fn from_tenth_cents(units: u64) -> Result<Self, DomainError> {
        if units > Self::MAX_TENTH_CENTS {
            return Err(DomainError::InvalidUsdAmount(format!(
                "{}.{:04}",
                units / 10_000,
                units % 10_000
            )));
        }
        Ok(Self(units))
    }

    /// Returns the exact quantized integer representation in tenths of a cent (`$0.0001` units).
    #[must_use]
    pub const fn to_tenth_cents(self) -> u64 {
        self.0
    }

    /// Returns the quantized USD value.
    #[must_use]
    pub fn get(self) -> f64 {
        u64_to_f64_exact(self.0) / 10_000.0
    }
}

impl fmt::Debug for UsdAmount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UsdAmount({:.4})", self.get())
    }
}

impl Serialize for UsdAmount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.get())
    }
}

impl<'de> Deserialize<'de> for UsdAmount {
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

/// Schema version for persisted local spend budget configuration (`budgets.json`).
pub const BUDGET_CONFIG_SCHEMA_VERSION: u32 = 1;

/// Maximum number of local spend budget rules accepted in a [`BudgetConfig`].
pub const MAX_BUDGET_RULES: usize = 64;

/// Billing or allowance model exposed by a provider snapshot or adapter descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum QuotaModel {
    /// Rolling or calendar subscription quota windows (e.g. 5h, 7d, monthly).
    SubscriptionWindow,
    /// Monetary spend or credit balance compared against a budget cap.
    CreditBalance,
    /// Local session activity only without an upstream quota meter.
    LocalSessionOnly,
}

/// Calendar cadence for a user-configured local spend budget rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum BudgetPeriod {
    /// Local calendar day (`YYYY-MM-DD`).
    Daily,
    /// Local calendar month (`YYYY-MM`).
    Monthly,
}

impl BudgetPeriod {
    /// Corresponding quota window cadence for this budget period.
    #[must_use]
    pub const fn window_kind(self) -> WindowKind {
        match self {
            Self::Daily => WindowKind::DailyApi,
            Self::Monthly => WindowKind::Monthly,
        }
    }

    /// Human-readable pool label rendered alongside the budget meter.
    #[must_use]
    pub const fn pool_label(self) -> &'static str {
        match self {
            Self::Daily => "Daily budget",
            Self::Monthly => "Monthly budget",
        }
    }

    /// Compact CLI/spec slug for this budget period.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Daily => "day",
            Self::Monthly => "month",
        }
    }

    /// Parses a case-insensitive budget period token (`day|daily|d`, `month|monthly|mo|m`).
    #[must_use]
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "day" | "daily" | "d" => Some(Self::Daily),
            "month" | "monthly" | "mo" | "m" => Some(Self::Monthly),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct RawBudgetRule {
    provider_id: ProviderId,
    #[serde(default)]
    account_label: Option<NonEmptyLabel>,
    period: BudgetPeriod,
    limit_usd: UsdAmount,
}

/// Validated strictly positive local spend budget rule for one provider (and optional account).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
pub struct BudgetRule {
    /// Provider receiving this local spend budget window.
    pub provider_id: ProviderId,
    /// Optional exact account label scope (`None` applies to single/active account).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<NonEmptyLabel>,
    /// Calendar period (`daily` or `monthly`).
    pub period: BudgetPeriod,
    /// Strictly positive dollar budget cap.
    pub limit_usd: UsdAmount,
}

impl BudgetRule {
    /// Constructs a validated [`BudgetRule`] enforcing `limit_usd > UsdAmount::ZERO`.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::ZeroBudget`] when `limit_usd` is zero.
    pub fn new(
        provider_id: ProviderId,
        account_label: Option<NonEmptyLabel>,
        period: BudgetPeriod,
        limit_usd: UsdAmount,
    ) -> Result<Self, DomainError> {
        if limit_usd == UsdAmount::ZERO {
            return Err(DomainError::ZeroBudget);
        }
        Ok(Self {
            provider_id,
            account_label,
            period,
            limit_usd,
        })
    }
}

impl<'de> Deserialize<'de> for BudgetRule {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawBudgetRule::deserialize(deserializer)?;
        Self::new(
            raw.provider_id,
            raw.account_label,
            raw.period,
            raw.limit_usd,
        )
        .map_err(serde::de::Error::custom)
    }
}

#[derive(Deserialize)]
struct RawBudgetConfig {
    schema_version: u32,
    #[serde(default)]
    rules: Vec<BudgetRule>,
}

/// Validated local spend budget configuration persisted at `<config_dir>/pace/budgets.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
pub struct BudgetConfig {
    /// Schema version (`BUDGET_CONFIG_SCHEMA_VERSION`).
    pub schema_version: u32,
    /// Configured budget rules (bounded by `MAX_BUDGET_RULES`).
    #[serde(default)]
    pub rules: Vec<BudgetRule>,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            schema_version: BUDGET_CONFIG_SCHEMA_VERSION,
            rules: Vec::new(),
        }
    }
}

impl BudgetConfig {
    /// Inserts or replaces a rule matching `(provider_id, account_label, period)`.
    ///
    /// # Errors
    ///
    /// Returns an error when inserting a new rule would exceed [`MAX_BUDGET_RULES`].
    pub fn upsert(&mut self, rule: BudgetRule) -> Result<(), &'static str> {
        if let Some(existing) = self.rules.iter_mut().find(|r| {
            r.provider_id == rule.provider_id
                && r.account_label == rule.account_label
                && r.period == rule.period
        }) {
            existing.limit_usd = rule.limit_usd;
            return Ok(());
        }
        if self.rules.len() >= MAX_BUDGET_RULES {
            return Err("budget rule limit exceeded (max 64)");
        }
        self.rules.push(rule);
        Ok(())
    }

    /// Removes rules matching `(provider_id, account_label)` and optional `period_filter`.
    /// Returns the number of rules removed.
    pub fn remove(
        &mut self,
        provider_id: ProviderId,
        account_label: Option<&str>,
        period_filter: Option<BudgetPeriod>,
    ) -> usize {
        let orig = self.rules.len();
        self.rules.retain(|r| {
            let same_provider = r.provider_id == provider_id;
            let same_account = r.account_label.as_ref().map(NonEmptyLabel::as_str) == account_label;
            let same_period = period_filter.is_none_or(|p| r.period == p);
            !(same_provider && same_account && same_period)
        });
        orig - self.rules.len()
    }

    /// Returns effective rules for `(provider_id, account_label)`, ordered `Daily` then `Monthly`.
    /// An exact `(provider_id, Some(account_label))` rule overrides an unscoped rule for the same period.
    #[must_use]
    pub fn rules_for_provider(
        &self,
        provider_id: ProviderId,
        account_label: Option<&str>,
    ) -> Vec<&BudgetRule> {
        let mut resolved = Vec::new();
        for period in [BudgetPeriod::Daily, BudgetPeriod::Monthly] {
            let exact = account_label.and_then(|acct| {
                self.rules.iter().find(|r| {
                    r.provider_id == provider_id
                        && r.period == period
                        && r.account_label.as_ref().map(NonEmptyLabel::as_str) == Some(acct)
                })
            });
            let found = exact.or_else(|| {
                self.rules.iter().find(|r| {
                    r.provider_id == provider_id && r.period == period && r.account_label.is_none()
                })
            });
            if let Some(rule) = found {
                resolved.push(rule);
            }
        }
        resolved
    }
}

impl<'de> Deserialize<'de> for BudgetConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawBudgetConfig::deserialize(deserializer)?;
        if raw.schema_version != BUDGET_CONFIG_SCHEMA_VERSION {
            return Err(serde::de::Error::custom(format!(
                "unsupported budgets schema_version {}, expected {BUDGET_CONFIG_SCHEMA_VERSION}",
                raw.schema_version
            )));
        }
        if raw.rules.len() > MAX_BUDGET_RULES {
            return Err(serde::de::Error::custom(format!(
                "budgets config contains {} rules, max is {MAX_BUDGET_RULES}",
                raw.rules.len()
            )));
        }
        Ok(Self {
            schema_version: raw.schema_version,
            rules: raw.rules,
        })
    }
}

/// Static capability flags describing a built-in provider adapter.
#[allow(
    clippy::struct_excessive_bools,
    reason = "2026-12-28: orthogonal static provider capability flags mirrored in JSON/TS"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderCapabilities {
    /// Primary billing/allowance model exposed by this provider.
    pub quota_model: QuotaModel,
    /// Whether the provider is always emitted even when unconfigured locally.
    pub always_present: bool,
    /// Whether Pace supports an isolated desktop web-session connector.
    pub supports_web_connector: bool,
    /// Whether multiple named accounts can be represented via `usage.json`.
    pub supports_multi_account: bool,
    /// Whether local spend logs can feed a user-configured dollar budget window.
    pub supports_local_budget: bool,
}

/// Static metadata descriptor for a built-in or custom provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDescriptor {
    /// Provider identifier.
    pub id: ProviderId,
    /// Human-readable tier-neutral provider name.
    pub display_name: Cow<'static, str>,
    /// Compact identifier used in Layer 0 statusbar output.
    pub short_code: Cow<'static, str>,
    /// Canonical kebab-case CLI slug (or `"custom:<slug>"`) and cache key.
    pub cli_slug: Cow<'static, str>,
    /// Neutral aliases accepted alongside `cli_slug` and serde `snake_case`.
    pub aliases: &'static [&'static str],
    /// Static capability flags.
    pub capabilities: ProviderCapabilities,
}

const CUSTOM_PROVIDER_PREFIX: &str = "custom:";
const CUSTOM_SLUG_MIN_LEN: usize = 2;
const CUSTOM_SLUG_MAX_LEN: usize = 32;
const CUSTOM_WIRE_MAX_LEN: usize = CUSTOM_PROVIDER_PREFIX.len() + CUSTOM_SLUG_MAX_LEN;

/// Stack-allocated validated custom provider identifier storing `"custom:<slug>"`.
///
/// `<slug>` must match ASCII `[a-z0-9][a-z0-9_-]{1,31}` (2..=32 bytes, no leading `-`/`_`,
/// no uppercase, whitespace, or path characters).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CustomProviderId {
    len: u8,
    bytes: [u8; CUSTOM_WIRE_MAX_LEN],
}

impl CustomProviderId {
    /// Reserved validated identifier (`"custom:plugins"`) for `providers.toml` configuration diagnostics.
    pub const PLUGINS_CONFIG_ERROR: Self = Self {
        len: 14,
        bytes: [
            b'c', b'u', b's', b't', b'o', b'm', b':', b'p', b'l', b'u', b'g', b'i', b'n', b's', 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
    };

    /// Reserved validated identifier (`"custom:budgets"`) for `budgets.json` configuration diagnostics.
    pub const BUDGETS_CONFIG_ERROR: Self = Self {
        len: 14,
        bytes: [
            b'c', b'u', b's', b't', b'o', b'm', b':', b'b', b'u', b'd', b'g', b'e', b't', b's', 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
    };

    /// Validates a custom provider slug (`[a-z0-9][a-z0-9_-]{1,31}`) and stores `"custom:<slug>"`.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidProviderId`] when `slug` violates length or ASCII rules.
    pub fn new(slug: &str) -> Result<Self, DomainError> {
        let raw = slug.as_bytes();
        if raw.len() < CUSTOM_SLUG_MIN_LEN || raw.len() > CUSTOM_SLUG_MAX_LEN {
            return Err(DomainError::InvalidProviderId(slug.to_owned()));
        }
        let Some((&first, rest)) = raw.split_first() else {
            return Err(DomainError::InvalidProviderId(slug.to_owned()));
        };
        if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
            return Err(DomainError::InvalidProviderId(slug.to_owned()));
        }
        if !rest
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
        {
            return Err(DomainError::InvalidProviderId(slug.to_owned()));
        }
        let mut bytes = [0u8; CUSTOM_WIRE_MAX_LEN];
        let prefix = CUSTOM_PROVIDER_PREFIX.as_bytes();
        let total = prefix.len() + raw.len();
        let Some(prefix_dst) = bytes.get_mut(..prefix.len()) else {
            return Err(DomainError::InvalidProviderId(slug.to_owned()));
        };
        prefix_dst.copy_from_slice(prefix);
        let Some(slug_dst) = bytes.get_mut(prefix.len()..total) else {
            return Err(DomainError::InvalidProviderId(slug.to_owned()));
        };
        slug_dst.copy_from_slice(raw);
        let len =
            u8::try_from(total).map_err(|_| DomainError::InvalidProviderId(slug.to_owned()))?;
        Ok(Self { len, bytes })
    }

    /// Validates a wire identifier of the form `"custom:<slug>"`.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidProviderId`] when `raw` lacks the `"custom:"` prefix or has an invalid slug.
    pub fn from_wire(raw: &str) -> Result<Self, DomainError> {
        let slug = raw
            .strip_prefix(CUSTOM_PROVIDER_PREFIX)
            .ok_or_else(|| DomainError::InvalidProviderId(raw.to_owned()))?;
        Self::new(slug)
    }

    /// Returns the validated wire identifier (`"custom:<slug>"`).
    #[must_use]
    pub fn wire_id(&self) -> &str {
        let end = usize::from(self.len).min(self.bytes.len());
        self.bytes
            .get(..end)
            .and_then(|slice| core::str::from_utf8(slice).ok())
            .unwrap_or(CUSTOM_PROVIDER_PREFIX)
    }

    /// Returns the validated slug without the `"custom:"` prefix.
    #[must_use]
    pub fn slug(&self) -> &str {
        let wire = self.wire_id();
        wire.strip_prefix(CUSTOM_PROVIDER_PREFIX).unwrap_or(wire)
    }
}

impl fmt::Debug for CustomProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CustomProviderId")
            .field(&self.wire_id())
            .finish()
    }
}

impl fmt::Display for CustomProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.wire_id())
    }
}

impl Serialize for CustomProviderId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.wire_id())
    }
}

impl<'de> Deserialize<'de> for CustomProviderId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_wire(&raw).map_err(serde::de::Error::custom)
    }
}

/// Extensible identifier for built-in and custom AI providers tracked by `pace`.
///
/// The 6 core wire strings are stable `schema_version: 2` identifiers covering all subscription
/// tiers for each provider. Optional built-ins use lowercase slugs and custom providers use
/// `"custom:<slug>"`. Deserialization accepts canonical wire IDs, CLI slugs, and neutral aliases
/// via [`ProviderId::from_cli_slug_or_alias`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, TS)]
#[ts(
    type = "\"google_ultra\" | \"chat_gpt_plus\" | \"claude_pro\" | \"open_code_go\" | \"grok_ultra\" | \"git_hub_copilot\" | \"openrouter\" | \"kimi\" | \"deepseek\" | \"cursor\" | \"aider\" | `custom:${string}`"
)]
pub enum ProviderId {
    /// Google AI (Antigravity / Gemini CLI); wire ID covers all Google AI tiers.
    GoogleUltra,
    /// `OpenAI` `ChatGPT` / Codex CLI; wire ID covers all `ChatGPT` tiers.
    ChatGptPlus,
    /// Anthropic Claude / Claude Code; wire ID covers all Claude tiers.
    ClaudePro,
    /// `OpenCode` CLI and subscription pools; wire ID covers all `OpenCode` tiers.
    OpenCodeGo,
    /// xAI Grok / Grok Build; wire ID covers all Grok tiers.
    GrokUltra,
    /// GitHub Copilot monthly premium requests and local CLI/app telemetry.
    GitHubCopilot,
    /// `OpenRouter` credit balance and optional API usage.
    OpenRouter,
    /// Kimi / Moonshot credit balance and API usage.
    Kimi,
    /// `DeepSeek` credit balance and API usage.
    DeepSeek,
    /// Cursor local session activity.
    Cursor,
    /// Aider local session activity.
    Aider,
    /// User-defined custom provider (`"custom:<slug>"`).
    Custom(CustomProviderId),
}

impl Serialize for ProviderId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.wire_id())
    }
}

impl<'de> Deserialize<'de> for ProviderId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_cli_slug_or_alias(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown provider identifier `{raw}`")))
    }
}

const CAP_SUB_WEB: ProviderCapabilities = ProviderCapabilities {
    quota_model: QuotaModel::SubscriptionWindow,
    always_present: true,
    supports_web_connector: true,
    supports_multi_account: true,
    supports_local_budget: true,
};
const CAP_SUB_NO_WEB: ProviderCapabilities = ProviderCapabilities {
    quota_model: QuotaModel::SubscriptionWindow,
    always_present: true,
    supports_web_connector: false,
    supports_multi_account: true,
    supports_local_budget: true,
};
const CAP_OPT_CREDIT: ProviderCapabilities = ProviderCapabilities {
    quota_model: QuotaModel::CreditBalance,
    always_present: false,
    supports_web_connector: false,
    supports_multi_account: true,
    supports_local_budget: false,
};
const CAP_OPT_CREDIT_BUDGET: ProviderCapabilities = ProviderCapabilities {
    quota_model: QuotaModel::CreditBalance,
    always_present: false,
    supports_web_connector: false,
    supports_multi_account: true,
    supports_local_budget: true,
};
const CAP_OPT_LOCAL_SESSION: ProviderCapabilities = ProviderCapabilities {
    quota_model: QuotaModel::LocalSessionOnly,
    always_present: false,
    supports_web_connector: false,
    supports_multi_account: true,
    supports_local_budget: true,
};

impl ProviderId {
    /// Canonical ordered list of the 6 always-present core Tier-1 providers.
    pub const CORE: [Self; 6] = [
        Self::ClaudePro,
        Self::GoogleUltra,
        Self::ChatGptPlus,
        Self::OpenCodeGo,
        Self::GrokUltra,
        Self::GitHubCopilot,
    ];

    /// Backwards-compatible alias for [`Self::CORE`].
    pub const ALL: [Self; 6] = Self::CORE;

    /// Optional built-in providers omitted when unconfigured locally.
    pub const OPTIONAL_BUILTIN: [Self; 5] = [
        Self::OpenRouter,
        Self::Kimi,
        Self::DeepSeek,
        Self::Cursor,
        Self::Aider,
    ];

    /// All 11 built-in providers (`CORE` followed by `OPTIONAL_BUILTIN`).
    pub const BUILTIN: [Self; 11] = [
        Self::ClaudePro,
        Self::GoogleUltra,
        Self::ChatGptPlus,
        Self::OpenCodeGo,
        Self::GrokUltra,
        Self::GitHubCopilot,
        Self::OpenRouter,
        Self::Kimi,
        Self::DeepSeek,
        Self::Cursor,
        Self::Aider,
    ];

    const fn builtin_meta(
        self,
    ) -> Option<(
        &'static str,
        &'static str,
        &'static str,
        &'static [&'static str],
        ProviderCapabilities,
    )> {
        Some(match self {
            Self::GoogleUltra => (
                "Google AI",
                "Gemini",
                "google-ultra",
                &["google", "gemini", "google-ultra"],
                CAP_SUB_WEB,
            ),
            Self::ChatGptPlus => (
                "ChatGPT",
                "Codex",
                "chatgpt-plus",
                &["chatgpt", "codex", "chatgpt-plus", "chatgpt_plus"],
                CAP_SUB_WEB,
            ),
            Self::ClaudePro => (
                "Claude",
                "Claude",
                "claude-pro",
                &["claude", "claude-pro"],
                CAP_SUB_WEB,
            ),
            Self::OpenCodeGo => (
                "OpenCode",
                "OpenCode",
                "opencode-go",
                &["opencode", "opencode-go", "opencode_go"],
                CAP_SUB_WEB,
            ),
            Self::GrokUltra => (
                "Grok",
                "Grok",
                "grok-ultra",
                &["grok", "grok-ultra"],
                CAP_SUB_WEB,
            ),
            Self::GitHubCopilot => (
                "GitHub Copilot",
                "Copilot",
                "github-copilot",
                &["copilot", "github-copilot", "github_copilot"],
                CAP_SUB_NO_WEB,
            ),
            Self::OpenRouter => (
                "OpenRouter",
                "OpenRouter",
                "openrouter",
                &["openrouter", "open-router"],
                CAP_OPT_CREDIT,
            ),
            Self::Kimi => (
                "Kimi",
                "Kimi",
                "kimi",
                &["kimi", "kimi-code", "moonshot"],
                CAP_OPT_CREDIT_BUDGET,
            ),
            Self::DeepSeek => (
                "DeepSeek",
                "DeepSeek",
                "deepseek",
                &["deepseek", "deep-seek"],
                CAP_OPT_CREDIT,
            ),
            Self::Cursor => (
                "Cursor",
                "Cursor",
                "cursor",
                &["cursor"],
                CAP_OPT_LOCAL_SESSION,
            ),
            Self::Aider => ("Aider", "Aider", "aider", &["aider"], CAP_OPT_LOCAL_SESSION),
            Self::Custom(_) => return None,
        })
    }

    /// Static capability flags for this provider without heap allocation.
    #[must_use]
    pub const fn capabilities(self) -> ProviderCapabilities {
        match self.builtin_meta() {
            Some((_, _, _, _, capabilities)) => capabilities,
            None => CAP_OPT_CREDIT,
        }
    }

    /// Canonical descriptor table entry for this provider.
    #[must_use]
    pub fn descriptor(self) -> ProviderDescriptor {
        if let Some((display_name, short_code, cli_slug, aliases, capabilities)) =
            self.builtin_meta()
        {
            return ProviderDescriptor {
                id: self,
                display_name: Cow::Borrowed(display_name),
                short_code: Cow::Borrowed(short_code),
                cli_slug: Cow::Borrowed(cli_slug),
                aliases,
                capabilities,
            };
        }
        let slug = self.display_name().to_owned();
        let wire = self.wire_id().to_owned();
        ProviderDescriptor {
            id: self,
            display_name: Cow::Owned(slug.clone()),
            short_code: Cow::Owned(slug),
            cli_slug: Cow::Owned(wire),
            aliases: &[],
            capabilities: CAP_OPT_CREDIT,
        }
    }

    /// Resolves a provider by canonical wire ID, CLI slug, neutral alias, or exact `"custom:<slug>"`.
    #[must_use]
    pub fn from_cli_slug_or_alias(raw: &str) -> Option<Self> {
        if raw.starts_with(CUSTOM_PROVIDER_PREFIX) {
            return CustomProviderId::from_wire(raw).ok().map(Self::Custom);
        }
        let needle = raw.trim().to_ascii_lowercase();
        match needle.as_str() {
            "google_ultra" | "google-ultra" | "google" | "gemini" => Some(Self::GoogleUltra),
            "chat_gpt_plus" | "chatgpt-plus" | "chatgpt_plus" | "chatgpt" | "codex" => {
                Some(Self::ChatGptPlus)
            }
            "claude_pro" | "claude-pro" | "claude" => Some(Self::ClaudePro),
            "open_code_go" | "opencode-go" | "opencode_go" | "opencode" => Some(Self::OpenCodeGo),
            "grok_ultra" | "grok-ultra" | "grok" => Some(Self::GrokUltra),
            "git_hub_copilot" | "github-copilot" | "github_copilot" | "copilot" => {
                Some(Self::GitHubCopilot)
            }
            "openrouter" | "open-router" => Some(Self::OpenRouter),
            "kimi" | "kimi-code" | "moonshot" => Some(Self::Kimi),
            "deepseek" | "deep-seek" => Some(Self::DeepSeek),
            "cursor" => Some(Self::Cursor),
            "aider" => Some(Self::Aider),
            _ => None,
        }
    }

    /// Stable serialized wire identifier (unchanged for all 6 core providers).
    #[must_use]
    pub fn wire_id(&self) -> &str {
        match self {
            Self::GoogleUltra => "google_ultra",
            Self::ChatGptPlus => "chat_gpt_plus",
            Self::ClaudePro => "claude_pro",
            Self::OpenCodeGo => "open_code_go",
            Self::GrokUltra => "grok_ultra",
            Self::GitHubCopilot => "git_hub_copilot",
            Self::OpenRouter => "openrouter",
            Self::Kimi => "kimi",
            Self::DeepSeek => "deepseek",
            Self::Cursor => "cursor",
            Self::Aider => "aider",
            Self::Custom(id) => id.wire_id(),
        }
    }

    /// Human-readable tier-neutral provider name.
    #[must_use]
    pub fn display_name(&self) -> &str {
        match self {
            Self::Custom(id) => id.slug(),
            other => other.builtin_meta().map_or("", |m| m.0),
        }
    }

    /// Compact identifier used in Layer 0 statusbar / tmux / Waybar output.
    #[must_use]
    pub fn short_code(&self) -> &str {
        match self {
            Self::Custom(id) => id.slug(),
            other => other.builtin_meta().map_or("", |m| m.1),
        }
    }

    /// Kebab-case slug for CLI flags and cache keys (`"custom:<slug>"` for custom providers).
    #[must_use]
    pub fn cli_slug(&self) -> &str {
        match self {
            Self::Custom(id) => id.wire_id(),
            other => other.builtin_meta().map_or("", |m| m.2),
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
    /// Non-recurring or unspecified-cadence credit balance window (never rendered as `30d`).
    Balance,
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
            Self::Balance => "Bal",
        }
    }

    /// Standard duration in seconds associated with this window cadence.
    #[must_use]
    pub const fn default_duration_secs(self) -> u64 {
        match self {
            Self::Rolling5h => 18_000,
            Self::Weekly7d => 604_800,
            Self::Monthly | Self::Balance => 2_592_000,
            Self::DailyApi => 86_400,
        }
    }

    /// Display label for this window, deriving a compact duration label when `window_secs`
    /// differs from the cadence's standard duration (e.g. `3_600` seconds renders `"1h"`).
    #[must_use]
    pub fn duration_label(self, window_secs: Option<u64>) -> String {
        if self == Self::Balance {
            return "Balance".to_owned();
        }
        let Some(secs) = window_secs.filter(|&s| s > 0 && s != self.default_duration_secs()) else {
            return self.short_label().to_owned();
        };
        if secs.is_multiple_of(86_400) {
            format!("{}d", secs / 86_400)
        } else if secs.is_multiple_of(3_600) {
            format!("{}h", secs / 3_600)
        } else if secs < 3_600 && secs.is_multiple_of(60) {
            format!("{}m", secs / 60)
        } else if secs < 86_400 && secs.is_multiple_of(60) {
            format!("{}h{}m", secs / 3_600, (secs % 3_600) / 60)
        } else if secs >= 86_400 && secs.is_multiple_of(3_600) {
            format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3_600)
        } else if secs < 60 {
            format!("{secs}s")
        } else if secs < 3_600 {
            format!("{}m{}s", secs / 60, secs % 60)
        } else if secs < 86_400 {
            format!("{}h{}m", secs / 3_600, (secs % 3_600) / 60)
        } else {
            format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3_600)
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RawPaceStatus {
    OnPace {
        headroom: Ratio,
    },
    EarlyBurst,
    BurningHot {
        #[serde(default)]
        overrun_ratio: Option<f64>,
        #[serde(default)]
        projected_exhaustion_secs: Option<u64>,
    },
    Exhausted,
    Unknown,
}

/// Actionable pacing state derived by comparing consumed quota against elapsed window time.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaceStatus {
    /// Consumed quota is at or below the elapsed-time pace marker.
    OnPace {
        /// Normalized headroom (`elapsed - used`).
        headroom: Ratio,
    },
    /// Consumed quota exceeds elapsed time during the window warm-up below 50% usage.
    EarlyBurst,
    /// Consumed quota exceeds the elapsed-time pace marker and risks early exhaustion.
    BurningHot {
        /// Multiplier over neutral pace (`used / elapsed`, capped at `99.99`), omitted at `elapsed == 0`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overrun_ratio: Option<f64>,
        /// Projected seconds until 100% exhaustion at the current burn rate, omitted at `elapsed == 0`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        projected_exhaustion_secs: Option<u64>,
    },
    /// Quota has reached 100% consumption.
    Exhausted,
    /// Window elapsed/reset telemetry is unavailable or expired.
    Unknown,
}

impl<'de> Deserialize<'de> for PaceStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawPaceStatus::deserialize(deserializer)?;
        match raw {
            RawPaceStatus::OnPace { headroom } => Ok(Self::OnPace { headroom }),
            RawPaceStatus::EarlyBurst => Ok(Self::EarlyBurst),
            RawPaceStatus::BurningHot {
                overrun_ratio,
                projected_exhaustion_secs,
            } => match (overrun_ratio, projected_exhaustion_secs) {
                (Some(ratio), Some(eta)) => {
                    if !ratio.is_finite() || ratio <= 1.0 || ratio > 99.99 {
                        return Err(serde::de::Error::custom(format!(
                            "burning_hot overrun_ratio must be in (1.0, 99.99], got {ratio}"
                        )));
                    }
                    Ok(Self::BurningHot {
                        overrun_ratio: Some(ratio),
                        projected_exhaustion_secs: Some(eta),
                    })
                }
                (None, None) => Ok(Self::BurningHot {
                    overrun_ratio: None,
                    projected_exhaustion_secs: None,
                }),
                (Some(_), None) | (None, Some(_)) => Err(serde::de::Error::custom(
                    "burning_hot overrun_ratio and projected_exhaustion_secs must both be present or both omitted",
                )),
            },
            RawPaceStatus::Exhausted => Ok(Self::Exhausted),
            RawPaceStatus::Unknown => Ok(Self::Unknown),
        }
    }
}

/// Single quota bullet-graph window inside an active provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct QuotaWindow {
    /// Window cadence (`5h`, `7d`, `30d`, `Day`).
    pub kind: WindowKind,
    /// Optional sub-pool label (e.g. `Gemini`, `Claude & GPT`).
    pub pool_label: Option<NonEmptyLabel>,
    /// Fraction of quota consumed (`0.0..=1.0`).
    pub used: Ratio,
    /// Fraction of window time elapsed (`0.0..=1.0`) when known, omitted when unknown.
    pub elapsed: Option<Ratio>,
    /// Non-zero duration of this window in seconds.
    pub window_secs: WindowDuration,
    /// Remaining seconds until window reset when known.
    pub resets_in_secs: Option<u64>,
    /// Actionable pacing status derived from `(used, elapsed, window_secs)`.
    pub pace: PaceStatus,
    /// UNIX timestamp when this window sample was observed.
    pub observed_at_unix_secs: Option<u64>,
    /// Optional estimated spend in USD for this window.
    pub cost_usd: Option<UsdAmount>,
    /// Optional dollar cap in USD for pool-based plans (such as `OpenCode` Go).
    pub budget_usd: Option<UsdAmount>,
    /// Immutable UNIX timestamp when this window resets when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_unix_secs: Option<u64>,
    /// `true` when Pace synthesized this window from a local `budgets.json` rule rather than
    /// provider, web, or imported telemetry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_local_budget: bool,
    /// `true` when this local-budget window was computed freshly during the current sweep
    /// (or served from a fresh grace cache hit) rather than carried across a timeout or aged
    /// ambient snapshot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_budget_live: bool,
}

impl QuotaWindow {
    /// Attaches an immutable reset UNIX timestamp anchor to this window.
    #[must_use]
    pub const fn with_resets_at(mut self, resets_at_unix_secs: Option<u64>) -> Self {
        self.resets_at_unix_secs = resets_at_unix_secs;
        self
    }

    /// Marks whether this window was synthesized from a local `budgets.json` rule.
    #[must_use]
    pub const fn with_local_budget(mut self, is_local_budget: bool) -> Self {
        self.is_local_budget = is_local_budget;
        self
    }

    /// Marks whether this local-budget window is backed by a fresh calculation rather than an
    /// aged or timeout-carried cached snapshot.
    #[must_use]
    pub const fn with_local_budget_live(mut self, local_budget_live: bool) -> Self {
        self.local_budget_live = local_budget_live;
        self
    }
}

/// Layer 2 attribution summary pinpointing which repo and model consumed the most quota.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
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
    /// Parsed directly from live provider CLI or session rate-limit telemetry.
    LiveLocal,
    /// Fetched directly from an opt-in read-only provider HTTPS balance API.
    LiveApi,
    /// Captured from `pace`'s isolated in-app `WebView` session telemetry sink.
    WebSession,
    /// Captured from the optional companion browser extension telemetry sink.
    BrowserExtension,
    /// Loaded from pace's non-secret local telemetry snapshot file.
    SnapshotCache,
    /// Local install/config detected, but provider exposes no live quota snapshot yet.
    DetectedNoApi,
    /// Provider directory or CLI was not detected locally.
    Missing,
    /// Local files existed, but telemetry payload could not be parsed cleanly.
    ParseError,
}

impl SourceHealth {
    /// Kebab-case identifier for human-readable CLI and TUI provenance lines.
    #[must_use]
    pub const fn kebab_slug(self) -> &'static str {
        match self {
            Self::LiveLocal => "live-local",
            Self::LiveApi => "live-api",
            Self::WebSession => "web-session",
            Self::BrowserExtension => "browser-extension",
            Self::SnapshotCache => "snapshot-cache",
            Self::DetectedNoApi => "detected-no-api",
            Self::Missing => "missing",
            Self::ParseError => "parse-error",
        }
    }
}

#[derive(Deserialize)]
struct RawAllowanceHistoryPoint {
    observed_at_unix_secs: u64,
    used_percent: u8,
    #[serde(default)]
    window_kind: Option<WindowKind>,
    #[serde(default)]
    reset_boundary: bool,
    #[serde(default)]
    offline_gap: bool,
}

/// Single timestamped allowance reading recorded in a provider account's bounded local history ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
pub struct AllowanceHistoryPoint {
    /// UNIX timestamp in seconds when this allowance reading was observed.
    pub observed_at_unix_secs: u64,
    /// Rounded consumed quota percentage (`0..=100`).
    pub used_percent: u8,
    /// Window cadence tracked by this reading when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_kind: Option<WindowKind>,
    /// True when a quota window reset occurred between the previous reading and this point.
    #[serde(default)]
    pub reset_boundary: bool,
    /// True when an offline/unobserved gap (`> 30m`) preceded this reading.
    #[serde(default)]
    pub offline_gap: bool,
}

impl AllowanceHistoryPoint {
    /// Constructs a validated [`AllowanceHistoryPoint`].
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidPercent`] if `used_percent > 100`.
    pub const fn new(
        observed_at_unix_secs: u64,
        used_percent: u8,
        window_kind: Option<WindowKind>,
        reset_boundary: bool,
        offline_gap: bool,
    ) -> Result<Self, DomainError> {
        if used_percent > 100 {
            return Err(DomainError::InvalidPercent(used_percent));
        }
        Ok(Self {
            observed_at_unix_secs,
            used_percent,
            window_kind,
            reset_boundary,
            offline_gap,
        })
    }

    /// Constructs an [`AllowanceHistoryPoint`] from a validated [`Ratio`].
    #[must_use]
    pub fn from_ratio(
        observed_at_unix_secs: u64,
        used: Ratio,
        window_kind: Option<WindowKind>,
        reset_boundary: bool,
        offline_gap: bool,
    ) -> Self {
        Self {
            observed_at_unix_secs,
            used_percent: used.percent_rounded(),
            window_kind,
            reset_boundary,
            offline_gap,
        }
    }
}

impl<'de> Deserialize<'de> for AllowanceHistoryPoint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawAllowanceHistoryPoint::deserialize(deserializer)?;
        Self::new(
            raw.observed_at_unix_secs,
            raw.used_percent,
            raw.window_kind,
            raw.reset_boundary,
            raw.offline_gap,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Input observation fed into an [`AllowanceHistoryRing`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowanceObservation {
    /// UNIX timestamp in seconds when the window reading was observed.
    pub observed_at_unix_secs: u64,
    /// Rounded consumed quota percentage (`0..=100`).
    pub used_percent: u8,
    /// Window cadence tracked for this reading when known.
    pub window_kind: Option<WindowKind>,
    /// Optional sub-pool label used to prevent cross-pool false reset detection.
    pub pool_label: Option<String>,
    /// Immutable UNIX timestamp when this window resets when known.
    pub resets_at_unix_secs: Option<u64>,
}

#[derive(Deserialize)]
struct RawAllowanceHistoryRing {
    #[serde(default)]
    points: Vec<AllowanceHistoryPoint>,
    #[serde(default)]
    last_resets_at_unix_secs: Option<u64>,
    #[serde(default)]
    last_pool_label: Option<String>,
}

/// Bounded, strictly monotonic local ring of timestamped allowance readings for one provider account.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AllowanceHistoryRing {
    points: Vec<AllowanceHistoryPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_resets_at_unix_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_pool_label: Option<String>,
}

impl AllowanceHistoryRing {
    /// Creates an empty [`AllowanceHistoryRing`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            points: Vec::new(),
            last_resets_at_unix_secs: None,
            last_pool_label: None,
        }
    }

    /// Borrows the ordered, bounded history points (oldest first).
    #[must_use]
    pub fn points(&self) -> &[AllowanceHistoryPoint] {
        &self.points
    }

    /// Returns the number of stored points (`<= MAX_ALLOWANCE_HISTORY_POINTS`).
    #[must_use]
    pub const fn len(&self) -> usize {
        self.points.len()
    }

    /// Returns `true` when no points have been recorded yet.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Returns the newest recorded observation timestamp when non-empty.
    #[must_use]
    pub fn latest_observed_at(&self) -> Option<u64> {
        self.points.last().map(|pt| pt.observed_at_unix_secs)
    }

    /// Returns the last tracked reset anchor timestamp when known.
    #[must_use]
    pub const fn last_resets_at_unix_secs(&self) -> Option<u64> {
        self.last_resets_at_unix_secs
    }

    /// Drops the oldest points from the front so at most `max_points` remain.
    pub fn trim_oldest(&mut self, max_points: usize) {
        if self.points.len() > max_points {
            let excess = self.points.len() - max_points;
            self.points.drain(0..excess);
        }
    }

    /// Constructs an [`AllowanceHistoryRing`] from deserialized parts while enforcing strict
    /// timestamp monotonicity and the [`MAX_ALLOWANCE_HISTORY_POINTS`] cap.
    #[must_use]
    pub fn from_sanitized(
        raw_points: Vec<AllowanceHistoryPoint>,
        last_resets_at_unix_secs: Option<u64>,
        last_pool_label: Option<String>,
    ) -> Self {
        let mut points: Vec<AllowanceHistoryPoint> =
            Vec::with_capacity(raw_points.len().min(MAX_ALLOWANCE_HISTORY_POINTS));
        for pt in raw_points {
            if points
                .last()
                .is_none_or(|prev| pt.observed_at_unix_secs > prev.observed_at_unix_secs)
            {
                points.push(pt);
            }
        }
        let mut ring = Self {
            points,
            last_resets_at_unix_secs,
            last_pool_label,
        };
        ring.trim_oldest(MAX_ALLOWANCE_HISTORY_POINTS);
        ring
    }

    /// Prunes any points whose timestamp lies strictly beyond
    /// `now_unix_secs + ALLOWANCE_HISTORY_FUTURE_SKEW_SECS` (for example after a forward clock
    /// jump was corrected by NTP), returning `true` when at least one point was removed.
    pub fn prune_future_beyond(&mut self, now_unix_secs: u64) -> bool {
        let max_allowed = now_unix_secs.saturating_add(ALLOWANCE_HISTORY_FUTURE_SKEW_SECS);
        let orig_len = self.points.len();
        self.points
            .retain(|pt| pt.observed_at_unix_secs <= max_allowed);
        if self.points.len() == orig_len {
            return false;
        }
        // Clear reset anchor metadata that may have originated from a pruned future point so the
        // next valid observation establishes a clean anchor without false reset markers.
        self.last_resets_at_unix_secs = None;
        if self.points.is_empty() {
            self.last_pool_label = None;
        }
        true
    }

    fn is_reset_boundary(
        &self,
        prev: AllowanceHistoryPoint,
        obs: &AllowanceObservation,
        comparable_window: bool,
    ) -> bool {
        if !comparable_window {
            return false;
        }
        // Idle rolling windows often report a sliding `resets_at = now + full_window` at 0%;
        // ignore passed resets on idle 0% -> 0% ticks and sliding `resets_at` advances from 0%.
        let idle_zero_window = prev.used_percent == 0 && obs.used_percent == 0;
        let reset_time_passed = !idle_zero_window
            && self.last_resets_at_unix_secs.is_some_and(|prev_reset| {
                prev.observed_at_unix_secs < prev_reset && obs.observed_at_unix_secs >= prev_reset
            });
        let reset_time_advanced = prev.used_percent > 0
            && matches!(
                (self.last_resets_at_unix_secs, obs.resets_at_unix_secs),
                (Some(prev_reset), Some(new_reset))
                    if new_reset > prev_reset.saturating_add(ALLOWANCE_HISTORY_RESET_JITTER_SECS)
            );
        let sharp_usage_drop =
            prev.used_percent.saturating_sub(obs.used_percent) >= ALLOWANCE_HISTORY_RESET_DROP_PCT;
        reset_time_passed || reset_time_advanced || sharp_usage_drop
    }

    fn try_upgrade_same_second_tail(
        &mut self,
        prev: AllowanceHistoryPoint,
        obs: AllowanceObservation,
    ) -> bool {
        let same_window_kind = match (prev.window_kind, obs.window_kind) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let same_pool = match (self.last_pool_label.as_deref(), obs.pool_label.as_deref()) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let same_cycle = match (self.last_resets_at_unix_secs, obs.resets_at_unix_secs) {
            (Some(prev_reset), Some(new_reset)) => {
                new_reset.abs_diff(prev_reset) <= ALLOWANCE_HISTORY_RESET_JITTER_SECS
            }
            _ => true,
        };
        if !same_window_kind || !same_pool || !same_cycle || obs.used_percent <= prev.used_percent {
            return false;
        }
        if let Some(last) = self.points.last_mut() {
            last.used_percent = obs.used_percent;
            if last.window_kind.is_none() {
                last.window_kind = obs.window_kind;
            }
        }
        if (self.last_resets_at_unix_secs.is_none() || prev.used_percent == 0)
            && let Some(new_reset) = obs.resets_at_unix_secs
        {
            self.last_resets_at_unix_secs = Some(new_reset);
        }
        if obs.pool_label.is_some() {
            self.last_pool_label = obs.pool_label;
        }
        true
    }

    fn record_at_inner(
        &mut self,
        obs: AllowanceObservation,
        now_unix_secs: u64,
        allow_same_second_upgrade: bool,
    ) -> Result<bool, DomainError> {
        if obs.used_percent > 100 {
            return Err(DomainError::InvalidPercent(obs.used_percent));
        }
        let pruned = self.prune_future_beyond(now_unix_secs);
        let max_allowed = now_unix_secs.saturating_add(ALLOWANCE_HISTORY_FUTURE_SKEW_SECS);
        if obs.observed_at_unix_secs > max_allowed {
            return Ok(pruned);
        }
        let recorded = self.record_inner(obs, allow_same_second_upgrade)?;
        Ok(pruned || recorded)
    }

    /// Records `obs` relative to `now_unix_secs` while protecting against forward clock skew.
    ///
    /// - Rejects observations strictly beyond `now_unix_secs + ALLOWANCE_HISTORY_FUTURE_SKEW_SECS`
    ///   without inserting them.
    /// - Prunes any previously persisted points beyond that future horizon so a prior forward
    ///   clock jump (later corrected by NTP) cannot permanently freeze recording.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidPercent`] when `obs.used_percent > 100`.
    pub fn record_at(
        &mut self,
        obs: AllowanceObservation,
        now_unix_secs: u64,
    ) -> Result<bool, DomainError> {
        self.record_at_inner(obs, now_unix_secs, false)
    }

    /// Records `obs` relative to `now_unix_secs` like [`Self::record_at`], additionally permitting
    /// a validated same-second monotonic upgrade (`obs.used_percent > last.used_percent`) within
    /// the matching reset cycle to replace the tail point in place without duplicating timestamps.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidPercent`] when `obs.used_percent > 100`.
    pub fn record_at_allowing_same_second_upgrade(
        &mut self,
        obs: AllowanceObservation,
        now_unix_secs: u64,
    ) -> Result<bool, DomainError> {
        self.record_at_inner(obs, now_unix_secs, true)
    }

    /// Records a new allowance observation while enforcing bounds, strict timestamp monotonicity,
    /// reset-boundary detection, and offline-gap detection.
    ///
    /// Returns `Ok(true)` when the ring changed and `Ok(false)` when a stale or duplicate
    /// timestamp was ignored.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidPercent`] when `obs.used_percent > 100`.
    pub fn record(&mut self, obs: AllowanceObservation) -> Result<bool, DomainError> {
        self.record_inner(obs, false)
    }

    fn record_inner(
        &mut self,
        obs: AllowanceObservation,
        allow_same_second_upgrade: bool,
    ) -> Result<bool, DomainError> {
        if obs.used_percent > 100 {
            return Err(DomainError::InvalidPercent(obs.used_percent));
        }

        let Some(&prev) = self.points.last() else {
            self.points.push(AllowanceHistoryPoint {
                observed_at_unix_secs: obs.observed_at_unix_secs,
                used_percent: obs.used_percent,
                window_kind: obs.window_kind,
                reset_boundary: false,
                offline_gap: false,
            });
            self.last_resets_at_unix_secs = obs.resets_at_unix_secs;
            self.last_pool_label = obs.pool_label;
            return Ok(true);
        };

        if obs.observed_at_unix_secs < prev.observed_at_unix_secs {
            return Ok(false);
        }
        if obs.observed_at_unix_secs == prev.observed_at_unix_secs {
            return Ok(allow_same_second_upgrade && self.try_upgrade_same_second_tail(prev, obs));
        }

        let delta_secs = obs.observed_at_unix_secs - prev.observed_at_unix_secs;
        let offline_gap = delta_secs > ALLOWANCE_HISTORY_OFFLINE_GAP_SECS;

        let same_window_kind = match (prev.window_kind, obs.window_kind) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let same_pool = match (self.last_pool_label.as_deref(), obs.pool_label.as_deref()) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let comparable_window = same_window_kind && same_pool;
        let reset_boundary = self.is_reset_boundary(prev, &obs, comparable_window);

        if comparable_window {
            if let Some(new_reset) = obs.resets_at_unix_secs {
                let keep_prev_anchor = !reset_boundary
                    && prev.used_percent > 0
                    && self.last_resets_at_unix_secs.is_some_and(|prev_reset| {
                        new_reset.abs_diff(prev_reset) <= ALLOWANCE_HISTORY_RESET_JITTER_SECS
                    });
                if !keep_prev_anchor {
                    self.last_resets_at_unix_secs = Some(new_reset);
                }
            } else if reset_boundary {
                self.last_resets_at_unix_secs = None;
            }
            if obs.pool_label.is_some() {
                self.last_pool_label = obs.pool_label;
            }
        } else {
            self.last_resets_at_unix_secs = obs.resets_at_unix_secs;
            self.last_pool_label = obs.pool_label;
        }

        // Coalesce continuous identical flat plateaus so 30s steady polling preserves multi-hour history
        // while keeping both plateau endpoints, every transition, and every reset/gap marker intact.
        let can_extend_plateau = !reset_boundary
            && !offline_gap
            && prev.used_percent == obs.used_percent
            && prev.window_kind == obs.window_kind
            && !prev.reset_boundary
            && !prev.offline_gap
            && self.points.len() >= 2
            && self
                .points
                .get(self.points.len() - 2)
                .is_some_and(|before_prev| {
                    before_prev.used_percent == obs.used_percent
                        && before_prev.window_kind == obs.window_kind
                });
        if can_extend_plateau {
            if let Some(last) = self.points.last_mut() {
                last.observed_at_unix_secs = obs.observed_at_unix_secs;
            }
            return Ok(true);
        }

        self.points.push(AllowanceHistoryPoint {
            observed_at_unix_secs: obs.observed_at_unix_secs,
            used_percent: obs.used_percent,
            window_kind: obs.window_kind,
            reset_boundary,
            offline_gap,
        });
        self.trim_oldest(MAX_ALLOWANCE_HISTORY_POINTS);
        Ok(true)
    }
}

impl<'de> Deserialize<'de> for AllowanceHistoryRing {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawAllowanceHistoryRing::deserialize(deserializer)?;
        Ok(Self::from_sanitized(
            raw.points,
            raw.last_resets_at_unix_secs,
            raw.last_pool_label,
        ))
    }
}

/// Current operational state for a provider in the dashboard snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProviderState {
    /// Provider is active and reporting one or more quota windows.
    Active {
        /// Detected subscription tier label, or neutral provider name when tier is unavailable (e.g. `Claude Max`, `Google AI`).
        plan_label: NonEmptyLabel,
        /// Ordered quota windows.
        windows: Vec<QuotaWindow>,
        /// Normalized recent burn samples (`0..=100`) for Layer 2 sparklines.
        sparkline: Vec<u8>,
        /// Bounded local timestamped allowance history recording reset boundaries and offline gaps.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowance_history: Vec<AllowanceHistoryPoint>,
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

/// Outcome classification for the most recent refresh attempt of a provider,
/// kept separate from any retained [`ProviderState`] observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum RefreshAttemptKind {
    /// Latest refresh succeeded.
    Ok,
    /// Local OAuth token expired or credentials were rejected.
    AuthExpired,
    /// Web session requires interactive re-authentication or challenge completion.
    NeedsAttention,
    /// OS keychain access was denied or locked.
    KeychainDenied,
    /// Upstream provider rate-limited usage requests.
    RateLimited,
    /// Network, CLI, or parse failure prevented refreshing.
    TransientError,
    /// Observation age or expired reset window leaves telemetry stale.
    Stale,
    /// Disconnecting a web session failed to finish cleanup and needs retry.
    DisconnectIncomplete,
}

impl RefreshAttemptKind {
    /// Compact machine-readable slug matching serde `snake_case` naming with hyphens.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::AuthExpired => "auth-expired",
            Self::NeedsAttention => "needs-attention",
            Self::KeychainDenied => "keychain-denied",
            Self::RateLimited => "rate-limited",
            Self::TransientError => "transient-error",
            Self::Stale => "stale",
            Self::DisconnectIncomplete => "disconnect-incomplete",
        }
    }
}

/// Typed outcome metadata for a provider's latest refresh attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RefreshAttempt {
    /// Classification of the refresh outcome.
    pub kind: RefreshAttemptKind,
    /// UNIX timestamp when this attempt occurred.
    pub attempted_at_unix_secs: u64,
    /// Optional secret-free human explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<NonEmptyLabel>,
    /// Optional UNIX timestamp after which retry backoff lifts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_unix_secs: Option<u64>,
}

impl RefreshAttempt {
    /// Returns `true` when the latest refresh attempt did not succeed.
    #[must_use]
    pub const fn is_failure(&self) -> bool {
        !matches!(self.kind, RefreshAttemptKind::Ok)
    }
}

/// Non-secret summary of redeemable usage-limit reset tokens available on a provider account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ResetTokensSummary {
    /// Count of active, non-expired reset tokens available (`>= 1` when present on a snapshot).
    pub available_count: u16,
    /// Whether at least one available token can be redeemed immediately.
    pub usable_now: bool,
    /// Whether available tokens require reaching a quota limit before redemption.
    #[serde(default)]
    pub requires_limit: bool,
    /// Earliest expiration timestamp (UNIX seconds) among active tokens, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_expires_at_unix_secs: Option<u64>,
    /// Optional concise scope or grant label (e.g. `5h & 7d`, `Codex limits`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_label: Option<NonEmptyLabel>,
    /// Optional secret-free instruction showing where to redeem the token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redeem_hint: Option<NonEmptyLabel>,
}

impl ResetTokensSummary {
    /// Returns `true` when at least one token is available and its earliest known expiry is still in the future.
    #[must_use]
    pub const fn is_active_at(&self, now_secs: u64) -> bool {
        self.available_count > 0
            && match self.earliest_expires_at_unix_secs {
                Some(exp) => exp > now_secs,
                None => true,
            }
    }
}

/// Formats a monetary balance with currency symbol/code, sign, and sub-cent precision.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "2026-12-29: guarded finite non-negative abs < 1e13 fits safely in u64"
)]
pub fn format_currency_balance(currency: &str, amount: f64) -> String {
    let sign = if amount < 0.0 { "-" } else { "" };
    let abs = amount.abs();
    if abs > 0.0 && abs < 0.0001 {
        return match currency {
            "USD" => format!("{sign}<$0.0001 USD"),
            "CNY" => format!("{sign}<¥0.0001 CNY"),
            other => format!("{sign}<{other} 0.0001"),
        };
    }
    let formatted_num = if abs.is_finite() && abs < 1.0e13 {
        if (0.0001..0.01).contains(&abs) {
            let units = abs.mul_add(10_000.0, 0.5).floor() as u64;
            format!("{}.{:04}", units / 10_000, units % 10_000)
        } else {
            let units = abs.mul_add(100.0, 0.5).floor() as u64;
            format!("{}.{:02}", units / 100, units % 100)
        }
    } else {
        let decimals = if (0.0001..0.01).contains(&abs) { 4 } else { 2 };
        format!("{abs:.decimals$}")
    };
    match currency {
        "USD" => format!("{sign}${formatted_num} USD"),
        "CNY" => format!("{sign}¥{formatted_num} CNY"),
        other => format!("{sign}{other} {formatted_num}"),
    }
}

/// Selects one headline active credit balance across all providers: first preferring any positive
/// monetary balance, then any numeric balance, then a verified-only balance entry.
#[must_use]
pub fn select_headline_credit_balance(
    providers: &[ProviderSnapshot],
) -> Option<(&ProviderSnapshot, String)> {
    if let Some((p, b)) = providers.iter().find_map(|p| {
        matches!(p.state, ProviderState::Active { .. }).then(|| {
            p.credit_balances
                .iter()
                .find(|b| b.remaining.is_some_and(|r| r > 0.0))
                .map(|b| (p, b))
        })?
    }) && let Some(rem) = b.remaining
    {
        return Some((p, format_currency_balance(b.currency.as_str(), rem)));
    }
    if let Some((p, b)) = providers.iter().find_map(|p| {
        matches!(p.state, ProviderState::Active { .. }).then(|| {
            p.credit_balances
                .iter()
                .find(|b| b.remaining.is_some())
                .map(|b| (p, b))
        })?
    }) && let Some(rem) = b.remaining
    {
        return Some((p, format_currency_balance(b.currency.as_str(), rem)));
    }
    providers
        .iter()
        .find(|p| matches!(p.state, ProviderState::Active { .. }) && !p.credit_balances.is_empty())
        .map(|p| (p, "verified".to_owned()))
}

#[derive(Deserialize)]
struct RawCreditBalanceEntry {
    currency: NonEmptyLabel,
    #[serde(default)]
    remaining: Option<f64>,
    #[serde(default)]
    cash_balance: Option<f64>,
    #[serde(default)]
    voucher_balance: Option<f64>,
    #[serde(default)]
    note: Option<NonEmptyLabel>,
    #[serde(default)]
    observed_at_unix_secs: Option<u64>,
}

/// Non-secret monetary credit balance observation kept separate from percentage quota windows.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
pub struct CreditBalanceEntry {
    /// ISO-like uppercase ASCII currency code (2..=8 chars, e.g. `USD`, `CNY`).
    pub currency: NonEmptyLabel,
    /// Remaining credit balance in `currency` (`None` when upstream only verifies key/usage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    /// Optional cash balance breakdown in `currency`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash_balance: Option<f64>,
    /// Optional promotional/voucher balance breakdown in `currency`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voucher_balance: Option<f64>,
    /// Optional sanitized human note (e.g. verified key usage summary without a hard cap).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<NonEmptyLabel>,
    /// UNIX timestamp when this monetary balance was observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at_unix_secs: Option<u64>,
}

impl CreditBalanceEntry {
    /// Validates and constructs a [`CreditBalanceEntry`].
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidUsdAmount`] for non-finite amounts or invalid currency codes.
    pub fn new(
        currency: &str,
        remaining: Option<f64>,
        cash_balance: Option<f64>,
        voucher_balance: Option<f64>,
        note: Option<NonEmptyLabel>,
        observed_at_unix_secs: Option<u64>,
    ) -> Result<Self, DomainError> {
        let code = currency.trim();
        if !(2..=8).contains(&code.len()) || !code.bytes().all(|b| b.is_ascii_uppercase()) {
            return Err(DomainError::InvalidUsdAmount(format!(
                "invalid currency code: {code}"
            )));
        }
        for val in [remaining, cash_balance, voucher_balance]
            .into_iter()
            .flatten()
        {
            if !val.is_finite() {
                return Err(DomainError::InvalidUsdAmount(val.to_string()));
            }
        }
        Ok(Self {
            currency: NonEmptyLabel::new(code)?,
            remaining,
            cash_balance,
            voucher_balance,
            note,
            observed_at_unix_secs,
        })
    }
}

impl<'de> Deserialize<'de> for CreditBalanceEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawCreditBalanceEntry::deserialize(deserializer)?;
        Self::new(
            raw.currency.as_str(),
            raw.remaining,
            raw.cash_balance,
            raw.voucher_balance,
            raw.note,
            raw.observed_at_unix_secs,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Complete status snapshot for one built-in or custom provider account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProviderSnapshot {
    /// Built-in or custom provider identifier (`custom:<slug>` for custom providers).
    pub id: ProviderId,
    /// Human-readable display name.
    pub display_name: NonEmptyLabel,
    /// Short name for compact surfaces.
    pub short_code: NonEmptyLabel,
    /// Optional non-secret account or workspace scope label when known (`None` when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<NonEmptyLabel>,
    /// Whether this snapshot represents the active local account when multiple accounts exist
    /// for the same provider (`Some(true)` active, `Some(false)` read-only sibling, `None` single-account).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_active: Option<bool>,
    /// Telemetry source health.
    pub source_health: SourceHealth,
    /// Safe directory path detected locally (never points to raw secrets).
    pub detected_path: Option<String>,
    /// Current state (`Active`, `Unconfigured`, or `Degraded`).
    pub state: ProviderState,
    /// Outcome of the most recent refresh attempt when distinct from or explaining `state`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt: Option<RefreshAttempt>,
    /// Optional non-secret summary of redeemable quota-reset tokens available on this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_tokens: Option<ResetTokensSummary>,
    /// Optional billing/allowance model (`subscription_window`, `credit_balance`, `local_session_only`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_model: Option<QuotaModel>,
    /// Optional provider-reported monetary credit balances kept independent of quota windows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credit_balances: Vec<CreditBalanceEntry>,
}

impl ProviderSnapshot {
    /// Marks whether this snapshot is the active or read-only account in a multi-account group.
    #[must_use]
    pub const fn with_account_active(mut self, active: Option<bool>) -> Self {
        self.account_active = active;
        self
    }

    /// Attaches the provider's billing/allowance model classification.
    #[must_use]
    pub const fn with_quota_model(mut self, model: Option<QuotaModel>) -> Self {
        self.quota_model = model;
        self
    }

    /// Attaches provider-reported monetary credit balance observations.
    #[must_use]
    pub fn with_credit_balances(mut self, credit_balances: Vec<CreditBalanceEntry>) -> Self {
        self.credit_balances = credit_balances;
        self
    }

    /// Returns a stable composite key identifying `(provider_id, account_label)`.
    #[must_use]
    pub fn instance_key(&self) -> String {
        format!(
            "{}::{}",
            self.id.cli_slug(),
            self.account_label
                .as_ref()
                .map_or("", NonEmptyLabel::as_str)
        )
    }

    /// Attaches typed refresh-attempt metadata without altering the retained observation state.
    #[must_use]
    pub fn with_last_attempt(mut self, last_attempt: Option<RefreshAttempt>) -> Self {
        self.last_attempt = last_attempt;
        self
    }

    /// Attaches an active reset-token summary to this provider snapshot.
    #[must_use]
    pub fn with_reset_tokens(mut self, reset_tokens: Option<ResetTokensSummary>) -> Self {
        self.reset_tokens = reset_tokens.filter(|rt| rt.available_count > 0);
        self
    }
}

/// Single highest-pressure bottleneck surfaced in Layer 0 statusbar / tray icon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct BottleneckSummary {
    /// Bottleneck provider ID.
    pub provider_id: ProviderId,
    /// Short label (e.g. `Claude`).
    pub provider_short: NonEmptyLabel,
    /// Optional sub-pool label (e.g. `Gemini`, `Claude & GPT`).
    pub pool_label: Option<NonEmptyLabel>,
    /// Most constrained window (`5h`, `7d`, etc.).
    pub window_kind: WindowKind,
    /// Rounded used percentage (`0..=100`).
    pub used_percent: u8,
    /// Seconds until reset when known.
    pub resets_in_secs: Option<u64>,
    /// Pacing verdict for exception-only color encoding.
    pub pace: PaceStatus,
    /// Detected plan label of the limiting provider when active (e.g. `Claude Max`, `ChatGPT`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_label: Option<NonEmptyLabel>,
    /// Optional non-secret account scope label when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<NonEmptyLabel>,
    /// Telemetry source health for the limiting provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_health: Option<SourceHealth>,
    /// Observation UNIX timestamp for the limiting quota window when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at_unix_secs: Option<u64>,
    /// Deterministic local opaque observation reference (`obs-<12 hex>`) free of secrets/paths/emails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<NonEmptyLabel>,
    /// Immutable UNIX timestamp when the limiting window resets when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_unix_secs: Option<u64>,
    /// Exact consumed quota in integer parts-per-million (`0..=1_000_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_ppm: Option<u32>,
    /// Total duration of the limiting window in seconds when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_secs: Option<u64>,
}

/// Immutable, secret-free record of one limiting warning observation for `pace inspect` and handoff.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ObservedWarning {
    /// Deterministic local opaque observation reference (`obs-<12 hex>`).
    pub observation_id: NonEmptyLabel,
    /// Snapshot capture timestamp when this observation was recorded.
    pub captured_at_unix_secs: u64,
    /// UNIX timestamp when cached window countdowns and pace verdicts were evaluated
    /// (`Some(now_secs)` when advanced or promoted from cache; defaults to `captured_at_unix_secs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluated_at_unix_secs: Option<u64>,
    /// Provider owning the limiting window.
    pub provider_id: ProviderId,
    /// Human-readable provider display name.
    pub display_name: NonEmptyLabel,
    /// Short provider code.
    pub short_code: NonEmptyLabel,
    /// Active plan label (e.g. `Claude Pro`).
    pub plan_label: NonEmptyLabel,
    /// Optional non-secret account or workspace scope label (`None` when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<NonEmptyLabel>,
    /// Source health of the limiting provider observation.
    pub source_health: SourceHealth,
    /// Exact limiting quota window snapshot.
    pub window: QuotaWindow,
    /// Optional non-secret local project/model attribution observed alongside the warning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_attribution: Option<AttributionSummary>,
    /// Short codes of providers that were degraded at the time of capture (no paths or secrets).
    #[serde(default)]
    pub degraded_providers: Vec<NonEmptyLabel>,
    /// Typed outcome of the provider's latest refresh attempt when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt: Option<RefreshAttempt>,
}

/// Top-level immutable snapshot shared across CLI, TUI, and GUI IPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct DashboardSnapshot {
    /// Contract schema version.
    pub schema_version: u32,
    /// Capture timestamp (injected via `Clock` trait).
    pub captured_at_unix_secs: u64,
    /// UNIX timestamp when cached window countdowns and pace verdicts were evaluated
    /// (`Some(now_secs)` when advanced or promoted from cache; defaults to `captured_at_unix_secs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluated_at_unix_secs: Option<u64>,
    /// Count of providers currently in `ProviderState::Active`.
    pub active_count: u8,
    /// Count of providers currently in `ProviderState::Degraded`.
    pub degraded_count: u8,
    /// Total Tier-1 providers evaluated (`6`).
    pub total_providers: u8,
    /// Single highest-pressure window for Layer 0 ambient glanceability.
    pub bottleneck: Option<BottleneckSummary>,
    /// Ordered list of provider snapshots.
    pub providers: Vec<ProviderSnapshot>,
}

/// Escapes XML/Pango markup metacharacters (`&`, `<`, `>`) for markup-aware surfaces
/// such as Waybar Pango fields and Linux `notify-send` notification bodies.
#[must_use]
pub fn escape_markup_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{escape_markup_text, format_currency_balance};

    #[test]
    fn format_currency_balance_preserves_sub_cent_and_tiny_positive_values() {
        assert_eq!(format_currency_balance("USD", 0.0), "$0.00 USD");
        assert_eq!(format_currency_balance("USD", 0.001), "$0.0010 USD");
        assert_eq!(format_currency_balance("USD", 0.00001), "<$0.0001 USD");
        assert_eq!(format_currency_balance("USD", -0.00001), "-<$0.0001 USD");
        assert_eq!(format_currency_balance("CNY", 0.00001), "<¥0.0001 CNY");
        assert_eq!(format_currency_balance("USD", 0.125), "$0.13 USD");
        assert_eq!(format_currency_balance("USD", -0.125), "-$0.13 USD");
    }

    #[test]
    fn escape_markup_text_escapes_xml_and_pango_metacharacters() {
        assert_eq!(escape_markup_text("plain 5h"), "plain 5h");
        assert_eq!(escape_markup_text("5h & 7d"), "5h &amp; 7d");
        assert_eq!(
            escape_markup_text("Claude & GPT <5h> &amp;"),
            "Claude &amp; GPT &lt;5h&gt; &amp;amp;"
        );
    }
}
