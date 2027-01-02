use crate::domain::{NonEmptyLabel, ProviderId, Ratio};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use ts_rs::TS;

/// Current JSON contract version for [`SpendSnapshot`].
pub const SPEND_SCHEMA_VERSION: u32 = 1;

/// Default lookback horizon for local token & spend reporting.
pub const DEFAULT_SPEND_WINDOW_DAYS: u16 = 30;

/// Maximum lookback horizon accepted by [`build_spend_snapshot`].
pub const MAX_SPEND_WINDOW_DAYS: u16 = 90;

/// Trailing window in seconds used to compute active token burn rate (`5` minutes).
pub const RECENT_RATE_WINDOW_SECS: u64 = 300;

/// Maximum positive microdollar magnitude parsed from `OpenCode` reported cost JSON.
pub const MAX_OPENCODE_MICROUSD: u64 = 9_000_000_000_000_000;

const MAX_OPENCODE_PICO: u128 = (MAX_OPENCODE_MICROUSD as u128) * 1_000_000;
const SECS_PER_DAY: i64 = 86_400;
const MICROUSD_PER_USD: f64 = 1_000_000.0;

/// Non-negative sparse exact decimal measured in microdollars (`10^-6 USD`).
///
/// `frac_digits` stores only non-zero digits (`1..=9`) indexed from `0` (`10^-7 USD`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExactMicroDecimal {
    micro_int: u128,
    frac_digits: BTreeMap<u64, u8>,
}

impl<'de> Deserialize<'de> for ExactMicroDecimal {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawExactMicroDecimal {
            micro_int: u128,
            #[serde(default)]
            frac_digits: BTreeMap<u64, u8>,
        }
        let raw = RawExactMicroDecimal::deserialize(deserializer)?;
        let mut frac_digits = BTreeMap::new();
        for (pos, digit) in raw.frac_digits {
            if digit >= 10 {
                return Err(serde::de::Error::custom(
                    "ExactMicroDecimal frac_digits entries must be in 0..=9",
                ));
            }
            if digit != 0 {
                frac_digits.insert(pos, digit);
            }
        }
        Ok(Self {
            micro_int: raw.micro_int,
            frac_digits,
        })
    }
}

impl ExactMicroDecimal {
    /// Returns the saturation sentinel representing `MAX_OPENCODE_MICROUSD`.
    #[must_use]
    pub const fn saturated() -> Self {
        Self {
            micro_int: MAX_OPENCODE_MICROUSD as u128,
            frac_digits: BTreeMap::new(),
        }
    }

    /// Constructs an exact integer microdollar value.
    #[must_use]
    pub const fn from_microusd(micro: u64) -> Self {
        Self {
            micro_int: micro as u128,
            frac_digits: BTreeMap::new(),
        }
    }

    /// Constructs an exact decimal from picodollars (`10^-12 USD`).
    #[must_use]
    pub fn from_pico(pico: u128) -> Self {
        let mut out = Self {
            micro_int: pico / 1_000_000,
            frac_digits: BTreeMap::new(),
        };
        let mut rem = pico % 1_000_000;
        let mut pos = 5_u64;
        while rem > 0 {
            let d = u8::try_from(rem % 10).unwrap_or(0);
            if d > 0 {
                out.frac_digits.insert(pos, d);
            }
            rem /= 10;
            if rem > 0 {
                pos -= 1;
            }
        }
        out
    }

    /// Returns `true` when the value is exactly zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.micro_int == 0 && self.frac_digits.is_empty()
    }

    /// Returns `true` when there are no non-zero fractional digits below 1 microdollar.
    #[must_use]
    pub fn is_whole_microusd(&self) -> bool {
        self.frac_digits.is_empty()
    }

    /// Compares fractional digits at or after `start_pos` (`0` = `10^-7 USD`, `6` = `10^-13 USD`).
    #[must_use]
    pub fn compare_tail_from(&self, other: &Self, start_pos: u64) -> std::cmp::Ordering {
        let mut a = self.frac_digits.range(start_pos..);
        let mut b = other.frac_digits.range(start_pos..);
        loop {
            match (a.next(), b.next()) {
                (None, None) => return std::cmp::Ordering::Equal,
                (Some(_), None) => return std::cmp::Ordering::Greater,
                (None, Some(_)) => return std::cmp::Ordering::Less,
                (Some((&pa, &da)), Some((&pb, &db))) => match pa.cmp(&pb) {
                    std::cmp::Ordering::Less => return std::cmp::Ordering::Greater,
                    std::cmp::Ordering::Greater => return std::cmp::Ordering::Less,
                    std::cmp::Ordering::Equal => {
                        if da != db {
                            return da.cmp(&db);
                        }
                    }
                },
            }
        }
    }

    /// Truncates to whole picodollars without clamping to `MAX_OPENCODE_PICO`.
    #[must_use]
    pub fn to_pico_trunc_unclamped(&self) -> u128 {
        let mut pico = self.micro_int.saturating_mul(1_000_000);
        for (&pos, &d) in self.frac_digits.range(0..6) {
            let exp = u32::try_from(5 - pos).unwrap_or(0);
            pico = pico.saturating_add(u128::from(d).saturating_mul(10_u128.pow(exp)));
        }
        pico
    }

    /// Adds a single decimal digit `val` at fractional index `pos` with sparse carry propagation.
    pub fn add_frac_digit(&mut self, mut pos: u64, mut val: u8) {
        if val == 0 {
            return;
        }
        loop {
            let cur = self.frac_digits.get(&pos).copied().unwrap_or(0);
            let sum = cur + val;
            let digit = sum % 10;
            let carry = sum / 10;
            if digit == 0 {
                self.frac_digits.remove(&pos);
            } else {
                self.frac_digits.insert(pos, digit);
            }
            if carry == 0 {
                return;
            }
            if pos == 0 {
                self.micro_int = self.micro_int.saturating_add(u128::from(carry));
                return;
            }
            pos -= 1;
            val = carry;
        }
    }

    fn parse_signed_exp(exp_str: &str) -> Option<i128> {
        let (neg, digits) = exp_str.strip_prefix('-').map_or_else(
            || {
                exp_str
                    .strip_prefix('+')
                    .map_or((false, exp_str), |rest| (false, rest))
            },
            |rest| (true, rest),
        );
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut mag = 0_u128;
        for b in digits.bytes() {
            mag = mag.saturating_mul(10).saturating_add(u128::from(b - b'0'));
        }
        if neg {
            Some(
                i128::try_from(mag)
                    .ok()
                    .and_then(i128::checked_neg)
                    .unwrap_or(i128::MIN),
            )
        } else {
            Some(i128::try_from(mag).unwrap_or(i128::MAX))
        }
    }

    /// Parses a non-negative JSON number literal (in USD) into exact microdollar precision.
    #[must_use]
    pub fn parse_positive_json_number(raw: &str) -> Option<Self> {
        let s = raw.trim();
        let (mantissa, exp10) = if let Some((m, e)) = s.split_once(['e', 'E']) {
            (m, Self::parse_signed_exp(e)?)
        } else {
            (s, 0_i128)
        };
        let (int_part, frac_part) = if let Some((i, f)) = mantissa.split_once('.') {
            if f.is_empty() {
                return None;
            }
            (i, f)
        } else {
            (mantissa, "")
        };
        if int_part.is_empty()
            || (int_part.len() > 1 && int_part.starts_with('0'))
            || !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let all_digits: Vec<u8> = int_part
            .bytes()
            .chain(frac_part.bytes())
            .map(|b| b - b'0')
            .collect();
        let first_nz = all_digits.iter().position(|&d| d != 0)?;
        let last_nz = all_digits.iter().rposition(|&d| d != 0)?;
        let int_len = i128::try_from(int_part.len()).unwrap_or(i128::MAX);
        let first_i128 = i128::try_from(first_nz).unwrap_or(i128::MAX);
        let lead_micro_place = exp10
            .saturating_add(int_len)
            .saturating_sub(1)
            .saturating_sub(first_i128)
            .saturating_add(6);
        if lead_micro_place >= 16 {
            return Some(Self::saturated());
        }
        let mut out = Self::default();
        for (offset, &d) in all_digits[first_nz..=last_nz].iter().enumerate() {
            if d == 0 {
                continue;
            }
            let off_i128 = i128::try_from(offset).unwrap_or(i128::MAX);
            let Some(place) = lead_micro_place.checked_sub(off_i128) else {
                break;
            };
            if place >= 0 {
                let p = u32::try_from(place).unwrap_or(16);
                let term = u128::from(d).saturating_mul(10_u128.saturating_pow(p));
                out.micro_int = out.micro_int.saturating_add(term);
                if out.micro_int >= u128::from(MAX_OPENCODE_MICROUSD) {
                    return Some(Self::saturated());
                }
            } else {
                let pos_u128 = place.unsigned_abs().saturating_sub(1);
                if let Ok(pos) = u64::try_from(pos_u128) {
                    out.add_frac_digit(pos, d);
                } else {
                    if out.is_zero() {
                        // Preserve a strictly positive infinitesimal so `0.5 µUSD - ε < 0.5 µUSD`.
                        out.add_frac_digit(u64::MAX, 1);
                    }
                    break;
                }
            }
        }
        Some(out)
    }

    /// Adds `other` into `self` in place without premature clamping.
    pub fn add_assign(&mut self, other: &Self) {
        for (&pos, &digit) in other.frac_digits.iter().rev() {
            self.add_frac_digit(pos, digit);
        }
        self.micro_int = self.micro_int.saturating_add(other.micro_int);
    }

    /// Returns the exact sum `self + other`.
    #[must_use]
    pub fn plus(&self, other: &Self) -> Self {
        if self.is_zero() {
            return other.clone();
        }
        if other.is_zero() {
            return self.clone();
        }
        let mut out = self.clone();
        out.add_assign(other);
        out
    }
}

impl Ord for ExactMicroDecimal {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.micro_int
            .cmp(&other.micro_int)
            .then_with(|| self.compare_tail_from(other, 0))
    }
}

impl PartialOrd for ExactMicroDecimal {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Non-negative exact difference `pos - neg` preserving sparse fractional precision across subtractions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExactMicroDelta {
    pos: ExactMicroDecimal,
    neg: ExactMicroDecimal,
}

impl ExactMicroDelta {
    /// Wraps a non-negative [`ExactMicroDecimal`] as a delta with zero negative term.
    #[must_use]
    pub const fn from_decimal(pos: ExactMicroDecimal) -> Self {
        Self {
            pos,
            neg: ExactMicroDecimal {
                micro_int: 0,
                frac_digits: BTreeMap::new(),
            },
        }
    }

    /// Constructs an exact integer microdollar delta.
    #[must_use]
    pub const fn from_microusd(micro: u64) -> Self {
        Self::from_decimal(ExactMicroDecimal::from_microusd(micro))
    }

    /// Constructs an exact picodollar delta.
    #[must_use]
    pub fn from_pico(pico: u128) -> Self {
        Self::from_decimal(ExactMicroDecimal::from_pico(pico))
    }

    /// Returns `true` when `pos <= neg` (zero clamped value).
    #[must_use]
    pub fn is_zero(&self) -> bool {
        if self.neg.is_zero() {
            self.pos.is_zero()
        } else {
            self.pos <= self.neg
        }
    }

    /// Returns `true` when the value is an exact whole number of microdollars (`neg == 0` and no fraction).
    #[must_use]
    pub fn is_whole_microusd(&self) -> bool {
        self.neg.is_zero() && self.pos.is_whole_microusd()
    }

    /// Adds `other` into `self` in place.
    pub fn add_assign(&mut self, other: &Self) {
        if other.is_zero() {
            return;
        }
        if self.is_zero() {
            self.clone_from(other);
            return;
        }
        self.pos.add_assign(&other.pos);
        self.neg.add_assign(&other.neg);
    }

    /// Returns the exact sum `self + other`.
    #[must_use]
    pub fn plus(&self, other: &Self) -> Self {
        if self.is_zero() {
            return other.clone();
        }
        if other.is_zero() {
            return self.clone();
        }
        let mut out = self.clone();
        out.add_assign(other);
        out
    }

    /// Returns `max(self - other, 0)` without borrowing across sparse exponents.
    #[must_use]
    pub fn saturating_sub(&self, other: &Self) -> Self {
        if other.is_zero() {
            return self.clone();
        }
        if self <= other {
            return Self::default();
        }
        if self.neg.is_zero() && other.neg.is_zero() {
            return Self {
                pos: self.pos.clone(),
                neg: other.pos.clone(),
            };
        }
        Self {
            pos: self.pos.plus(&other.neg),
            neg: self.neg.plus(&other.pos),
        }
    }

    /// Truncates to whole picodollars clamped to `MAX_OPENCODE_PICO`.
    #[must_use]
    pub fn to_pico_trunc(&self) -> u128 {
        if self.is_zero() {
            return 0;
        }
        let mut diff = self
            .pos
            .to_pico_trunc_unclamped()
            .saturating_sub(self.neg.to_pico_trunc_unclamped());
        if self.pos.compare_tail_from(&self.neg, 6) == std::cmp::Ordering::Less {
            diff = diff.saturating_sub(1);
        }
        diff.min(MAX_OPENCODE_PICO)
    }

    /// Rounds half-up to exact whole microdollars without intermediate picodollar truncation.
    #[must_use]
    pub fn to_microusd(&self) -> u64 {
        if self.is_zero() {
            return 0;
        }
        let mut pos_half = self.pos.clone();
        pos_half.add_frac_digit(0, 5);
        let mut diff = pos_half.micro_int.saturating_sub(self.neg.micro_int);
        if pos_half.compare_tail_from(&self.neg, 0) == std::cmp::Ordering::Less {
            diff = diff.saturating_sub(1);
        }
        u64::try_from(diff)
            .unwrap_or(MAX_OPENCODE_MICROUSD)
            .min(MAX_OPENCODE_MICROUSD)
    }
}

impl PartialEq for ExactMicroDelta {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for ExactMicroDelta {}

impl Ord for ExactMicroDelta {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if self.neg.is_zero() && other.neg.is_zero() {
            return self.pos.cmp(&other.pos);
        }
        self.pos.plus(&other.neg).cmp(&other.pos.plus(&self.neg))
    }
}

impl PartialOrd for ExactMicroDelta {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Normalized token counters where `input` strictly excludes cached input reads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct TokenCounts {
    /// Uncached prompt/input tokens.
    pub input: u64,
    /// Non-reasoning output completion tokens.
    pub output: u64,
    /// Prompt cache read tokens.
    pub cache_read: u64,
    /// Prompt cache creation/write tokens.
    pub cache_write: u64,
    /// Reasoning/thinking output tokens (priced at output rate).
    pub reasoning: u64,
}

impl TokenCounts {
    /// Sum of all token categories.
    #[must_use]
    pub const fn total(self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.reasoning)
    }

    /// Returns `true` when all counters are zero.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.total() == 0
    }

    /// Saturating element-wise sum.
    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            output: self.output.saturating_add(other.output),
            cache_read: self.cache_read.saturating_add(other.cache_read),
            cache_write: self.cache_write.saturating_add(other.cache_write),
            reasoning: self.reasoning.saturating_add(other.reasoning),
        }
    }

    /// Prompt cache hit ratio (`cache_read / (input + cache_read + cache_write)`), when input > 0.
    #[must_use]
    pub fn cache_hit_ratio(self) -> Option<Ratio> {
        let denom = self
            .input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write);
        (denom > 0)
            .then(|| Ratio::from_parts(self.cache_read, denom).ok())
            .flatten()
    }
}

/// API-equivalent pricing rates in microdollars (`1 USD = 1_000_000`) per 1 million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelPricing {
    /// Uncached input rate in microdollars per 1M tokens.
    pub input_per_1m: u64,
    /// Output (and reasoning) rate in microdollars per 1M tokens.
    pub output_per_1m: u64,
    /// Prompt cache read rate in microdollars per 1M tokens.
    pub cache_read_per_1m: u64,
    /// Prompt cache write/creation rate in microdollars per 1M tokens.
    pub cache_write_per_1m: u64,
}

impl ModelPricing {
    /// Constructs pricing from rates in millidollars (`$0.001`) per 1M tokens
    /// (e.g. `3_000` = `$3.00 / 1M`, `175` = `$0.175 / 1M`, `25` = `$0.025 / 1M`).
    const fn millidollars(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Self {
        Self {
            input_per_1m: input * 1_000,
            output_per_1m: output * 1_000,
            cache_read_per_1m: cache_read * 1_000,
            cache_write_per_1m: cache_write * 1_000,
        }
    }

    /// Computes exact integer API-equivalent cost in microdollars using `u128` intermediates.
    #[must_use]
    pub fn estimate_cost_microusd(self, tokens: TokenCounts) -> u64 {
        self.estimate_cost_with_1h_cache_microusd(tokens, 0)
    }

    /// Computes API-equivalent cost in exact picodollars (`1 USD = 1_000_000_000_000`).
    #[must_use]
    pub fn estimate_cost_pico(self, tokens: TokenCounts) -> u128 {
        self.estimate_cost_with_1h_cache_pico(tokens, 0)
    }

    /// Computes API-equivalent cost in exact picodollars (`1 USD = 1_000_000_000_000`),
    /// where `cache_write_1h_tokens` (subset of `tokens.cache_write`) is billed at Anthropic's
    /// 1-hour cache creation rate (`2.0x` input instead of `1.25x` 5m rate).
    fn estimate_cost_with_1h_cache_pico(
        self,
        tokens: TokenCounts,
        cache_write_1h_tokens: u64,
    ) -> u128 {
        let out_total = u128::from(tokens.output).saturating_add(u128::from(tokens.reasoning));
        let long_ttl_writes = cache_write_1h_tokens.min(tokens.cache_write);
        let short_ttl_writes = tokens.cache_write.saturating_sub(long_ttl_writes);
        let rate_1h = self
            .input_per_1m
            .saturating_mul(2)
            .max(self.cache_write_per_1m);
        u128::from(tokens.input)
            .saturating_mul(u128::from(self.input_per_1m))
            .saturating_add(out_total.saturating_mul(u128::from(self.output_per_1m)))
            .saturating_add(
                u128::from(tokens.cache_read).saturating_mul(u128::from(self.cache_read_per_1m)),
            )
            .saturating_add(
                u128::from(short_ttl_writes).saturating_mul(u128::from(self.cache_write_per_1m)),
            )
            .saturating_add(u128::from(long_ttl_writes).saturating_mul(u128::from(rate_1h)))
    }

    /// Computes estimated picodollars saved by prompt cache reads versus uncached input pricing.
    fn estimate_cache_savings_pico(self, tokens: TokenCounts) -> u128 {
        let delta = self.input_per_1m.saturating_sub(self.cache_read_per_1m);
        u128::from(tokens.cache_read).saturating_mul(u128::from(delta))
    }

    /// Computes API-equivalent cost where `cache_write_1h_tokens` (subset of `tokens.cache_write`)
    /// is billed at Anthropic's 1-hour cache creation rate (`2.0x` input instead of `1.25x` 5m rate).
    #[must_use]
    pub fn estimate_cost_with_1h_cache_microusd(
        self,
        tokens: TokenCounts,
        cache_write_1h_tokens: u64,
    ) -> u64 {
        pico_to_microusd(self.estimate_cost_with_1h_cache_pico(tokens, cache_write_1h_tokens))
    }

    /// Computes estimated USD saved by prompt cache reads versus uncached input pricing.
    #[must_use]
    pub fn estimate_cache_savings_microusd(self, tokens: TokenCounts) -> u64 {
        pico_to_microusd(self.estimate_cache_savings_pico(tokens))
    }
}

fn pico_to_microusd(pico: u128) -> u64 {
    u64::try_from(pico.saturating_add(500_000) / 1_000_000).unwrap_or(u64::MAX)
}

fn strip_bedrock_vendor_prefix(s: &str) -> &str {
    const VENDORS: &[&str] = &["anthropic.", "deepseek.", "openai.", "google.", "moonshot."];
    const BEDROCK_GEO_PREFIXES: &[&str] = &[
        "us", "eu", "ap", "apac", "global", "us-gov", "jp", "au", "ca", "sa", "me", "af",
    ];
    for vendor in VENDORS {
        if let Some(rest) = s.strip_prefix(vendor) {
            return rest;
        }
    }
    if let Some((geo, after_geo)) = s.split_once('.')
        && BEDROCK_GEO_PREFIXES.contains(&geo)
    {
        for vendor in VENDORS {
            if let Some(rest) = after_geo.strip_prefix(vendor) {
                return rest;
            }
        }
    }
    s
}

fn is_vertex_date_tag(tag: &str) -> bool {
    if tag.len() != 8 || !tag.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some(year) = tag.get(..4).and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    if !(2020..=2099).contains(&year) {
        return false;
    }
    let (Some(m), Some(d)) = (tag.get(4..6), tag.get(6..8)) else {
        return false;
    };
    ymd_to_days_since_epoch(&format!("{year:04}-{m}-{d}")).is_some()
}

fn normalize_model_key(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let without_vendor = trimmed
        .rsplit_once('/')
        .map_or(trimmed.as_str(), |(_, tail)| tail);
    let without_models = without_vendor
        .strip_prefix("models/")
        .unwrap_or(without_vendor);
    let without_bedrock = strip_bedrock_vendor_prefix(without_models);
    // Strip only numeric Bedrock-style version suffixes (e.g. `:0`, `:1`), never custom tags
    // such as `gpt-5:local-gguf`.
    let without_version = match without_bedrock.rsplit_once(':') {
        Some((base, tag)) if !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => without_bedrock,
    };
    let normalized_at = match without_version.rsplit_once('@') {
        Some((base, date)) if is_vertex_date_tag(date) => format!("{base}-{date}"),
        _ => without_version.to_owned(),
    };
    normalized_at.replace('_', "-")
}

/// Sentinel project label for telemetry sources without local workspace metadata.
pub const UNATTRIBUTED_PROJECT: &str = "(unattributed)";

fn is_known_suffix(rest: &str) -> bool {
    let Some(tail) = rest.strip_prefix('-') else {
        return false;
    };
    !tail.is_empty()
        && tail.split('-').all(|seg| {
            !seg.is_empty()
                && (seg.bytes().all(|b| b.is_ascii_digit())
                    || matches!(
                        seg,
                        "latest"
                            | "preview"
                            | "exp"
                            | "chat"
                            | "codex"
                            | "max"
                            | "spark"
                            | "low"
                            | "medium"
                            | "high"
                            | "xhigh"
                            | "tiered"
                            | "thinking"
                            | "reasoning"
                            | "non"
                            | "fast"
                            | "free"
                            | "instruct"
                            | "turbo"
                            | "1m"
                            | "v1"
                            | "v2"
                    ))
        })
}

fn matches_model_base(m: &str, base: &str) -> bool {
    m == base || m.strip_prefix(base).is_some_and(is_known_suffix)
}

fn matches_moonshot_v1(m: &str, base: &str) -> bool {
    matches!(
        m.strip_prefix(base),
        Some("" | "-0430" | "-vision-preview" | "-auto")
    )
}

fn matches_any(m: &str, bases: &[&str]) -> bool {
    bases.iter().any(|&b| matches_model_base(m, b))
}

fn lookup_claude_pricing(m: &str) -> Option<ModelPricing> {
    if matches_any(
        m,
        &[
            "claude-opus-4-5",
            "claude-opus-4.5",
            "claude-opus-4-6",
            "claude-opus-4.6",
            "claude-opus-4-8",
            "claude-opus-4.8",
            "claude-opus-5",
            "claude-opus-5-5",
            "claude-opus-5.5",
        ],
    ) {
        return Some(ModelPricing::millidollars(5_000, 25_000, 500, 6_250));
    }
    if matches_any(
        m,
        &[
            "claude-opus-4-0",
            "claude-opus-4.0",
            "claude-opus-4-1",
            "claude-opus-4.1",
        ],
    ) || m == "claude-opus-4"
        || m.strip_prefix("claude-opus-4-").is_some_and(|tail| {
            let first = tail.split('-').next().unwrap_or("");
            first.len() >= 4
                && first.bytes().all(|b| b.is_ascii_digit())
                && is_known_suffix(&format!("-{tail}"))
        })
    {
        return Some(ModelPricing::millidollars(15_000, 75_000, 1_500, 18_750));
    }
    if matches_any(
        m,
        &[
            "claude-3-5-sonnet",
            "claude-sonnet-3-5",
            "claude-sonnet-3.5",
            "claude-3-7-sonnet",
            "claude-sonnet-3-7",
            "claude-sonnet-3.7",
            "claude-sonnet-4",
            "claude-sonnet-4-0",
            "claude-sonnet-4.0",
            "claude-sonnet-4-5",
            "claude-sonnet-4.5",
            "claude-sonnet-4-6",
            "claude-sonnet-4.6",
            "claude-sonnet-5",
            "claude-sonnet-5-5",
            "claude-sonnet-5.5",
        ],
    ) {
        return Some(ModelPricing::millidollars(3_000, 15_000, 300, 3_750));
    }
    if matches_any(
        m,
        &["claude-3-5-haiku", "claude-haiku-3-5", "claude-haiku-3.5"],
    ) {
        return Some(ModelPricing::millidollars(800, 4_000, 80, 1_000));
    }
    if matches_any(
        m,
        &[
            "claude-haiku-4",
            "claude-haiku-4-5",
            "claude-haiku-4.5",
            "claude-haiku-5",
            "claude-haiku-5-5",
            "claude-haiku-5.5",
        ],
    ) {
        return Some(ModelPricing::millidollars(1_000, 5_000, 100, 1_250));
    }
    None
}

fn lookup_openai_pricing(m: &str) -> Option<ModelPricing> {
    if matches_any(m, &["gpt-5.4-pro"]) {
        return Some(ModelPricing::millidollars(30_000, 180_000, 30_000, 30_000));
    }
    if matches_any(m, &["gpt-5.2-pro"]) {
        return Some(ModelPricing::millidollars(21_000, 168_000, 21_000, 21_000));
    }
    if matches_any(m, &["gpt-5-pro"]) {
        return Some(ModelPricing::millidollars(15_000, 120_000, 15_000, 15_000));
    }
    if matches_any(m, &["gpt-4.1-nano"]) {
        return Some(ModelPricing::millidollars(100, 400, 25, 100));
    }
    if matches_any(m, &["gpt-4.1-mini"]) {
        return Some(ModelPricing::millidollars(400, 1_600, 100, 400));
    }
    if matches_any(m, &["gpt-5.4-nano"]) {
        return Some(ModelPricing::millidollars(200, 1_250, 20, 200));
    }
    if matches_any(m, &["gpt-5.4-mini"]) {
        return Some(ModelPricing::millidollars(750, 4_500, 75, 750));
    }
    if matches_any(
        m,
        &[
            "gpt-5-nano",
            "gpt-5.0-nano",
            "gpt-5.1-nano",
            "gpt-5.2-nano",
            "gpt-5.3-nano",
        ],
    ) {
        return Some(ModelPricing::millidollars(50, 400, 5, 50));
    }
    if matches_any(
        m,
        &[
            "gpt-5-mini",
            "gpt-5.0-mini",
            "gpt-5.1-mini",
            "gpt-5.2-mini",
            "gpt-5.3-mini",
        ],
    ) {
        return Some(ModelPricing::millidollars(250, 2_000, 25, 250));
    }
    if matches_any(m, &["codex-mini", "codex-mini-latest"]) {
        return Some(ModelPricing::millidollars(1_500, 6_000, 375, 1_500));
    }
    if matches_any(m, &["gpt-5.4"]) {
        return Some(ModelPricing::millidollars(2_500, 15_000, 250, 2_500));
    }
    if matches_any(
        m,
        &[
            "gpt-5.2",
            "gpt-5.3",
            "gpt-6-luna",
            "gpt-6.1-sol",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6.3-astra",
        ],
    ) {
        return Some(ModelPricing::millidollars(1_750, 14_000, 175, 1_750));
    }
    if matches_any(m, &["gpt-5", "gpt-5.0", "gpt-5.1"]) {
        return Some(ModelPricing::millidollars(1_250, 10_000, 125, 1_250));
    }
    if matches_any(m, &["gpt-4o-mini"]) {
        return Some(ModelPricing::millidollars(150, 600, 75, 150));
    }
    if matches_any(m, &["gpt-4.1"]) {
        return Some(ModelPricing::millidollars(2_000, 8_000, 500, 2_000));
    }
    if matches_any(m, &["gpt-4o"]) {
        return Some(ModelPricing::millidollars(2_500, 10_000, 1_250, 2_500));
    }
    if matches_any(m, &["o3-pro"]) {
        return Some(ModelPricing::millidollars(20_000, 80_000, 20_000, 20_000));
    }
    if matches_any(m, &["o3-mini"]) {
        return Some(ModelPricing::millidollars(1_100, 4_400, 550, 1_100));
    }
    if matches_any(m, &["o4-mini"]) {
        return Some(ModelPricing::millidollars(1_100, 4_400, 275, 1_100));
    }
    if matches_any(m, &["o3"]) {
        return Some(ModelPricing::millidollars(2_000, 8_000, 500, 2_000));
    }
    None
}

fn lookup_other_pricing(m: &str) -> Option<ModelPricing> {
    if matches_any(
        m,
        &[
            "gemini-2.0-flash-lite",
            "gemini-2.5-flash-lite",
            "gemini-3.5-flash-lite",
        ],
    ) {
        return Some(ModelPricing::millidollars(100, 400, 10, 100));
    }
    if matches_any(
        m,
        &[
            "gemini-2.5-flash",
            "gemini-3-flash",
            "gemini-3.5-flash",
            "gemini-4-carbon",
        ],
    ) {
        return Some(ModelPricing::millidollars(300, 2_500, 30, 300));
    }
    if matches_any(m, &["gemini-2.5-pro"]) {
        return Some(ModelPricing::millidollars(1_250, 10_000, 125, 1_250));
    }
    if matches_any(
        m,
        &[
            "gemini-3-pro",
            "gemini-3.5-pro",
            "gemini-4-neon",
            "gemini-4-hydrogen",
            "gemini-helium",
        ],
    ) {
        return Some(ModelPricing::millidollars(2_000, 12_000, 200, 2_000));
    }
    if matches_any(m, &["grok-4.7-build"]) {
        return Some(ModelPricing::millidollars(680, 2_040, 170, 680));
    }
    if matches_any(m, &["grok-code", "grok-3-mini", "grok-4-fast"]) {
        return Some(ModelPricing::millidollars(200, 1_500, 50, 200));
    }
    if matches_any(m, &["grok-4.7", "grok-4", "grok-3", "grok-2"]) {
        return Some(ModelPricing::millidollars(3_000, 15_000, 750, 3_000));
    }
    // Official DeepSeek V3 published rate (api-docs.deepseek.com): $0.27 in / $1.10 out / $0.07 cache hit.
    if matches_any(m, &["deepseek-v3"]) {
        return Some(ModelPricing::millidollars(270, 1_100, 70, 270));
    }
    // DeepSeek V3.1/V3.2 and V4 explicit versioned IDs. Moving aliases (`deepseek-chat`,
    // `deepseek-reasoner`) intentionally stay unpriced (`None`) so rates are never guessed.
    if matches_any(
        m,
        &[
            "deepseek-v4.1-flash",
            "deepseek-v4-pro",
            "deepseek-v3.1",
            "deepseek-v3.2",
        ],
    ) {
        return Some(ModelPricing::millidollars(280, 420, 28, 280));
    }
    // Official DeepSeek R1 published rate (api-docs.deepseek.com): $0.55 in / $2.19 out / $0.14 cache hit.
    if matches_any(m, &["deepseek-r1"]) {
        return Some(ModelPricing::millidollars(550, 2_190, 140, 550));
    }
    // Official Moonshot Kimi K2.5 published rate (platform.moonshot.ai): $0.60 in / $3.00 out / $0.10 cache hit.
    if matches_any(m, &["kimi-k2.5"]) {
        return Some(ModelPricing::millidollars(600, 3_000, 100, 600));
    }
    if matches_any(m, &["kimi-k2", "kimi-k3.1-pro"]) {
        return Some(ModelPricing::millidollars(600, 2_500, 150, 600));
    }
    // Official Moonshot v1 rates (platform.moonshot.ai): 8k $0.20/$2.00, 32k $1.00/$3.00, 128k $2.00/$5.00.
    if matches_moonshot_v1(m, "moonshot-v1-8k") {
        return Some(ModelPricing::millidollars(200, 2_000, 200, 200));
    }
    if matches_moonshot_v1(m, "moonshot-v1-32k") {
        return Some(ModelPricing::millidollars(1_000, 3_000, 1_000, 1_000));
    }
    if matches_moonshot_v1(m, "moonshot-v1-128k") {
        return Some(ModelPricing::millidollars(2_000, 5_000, 2_000, 2_000));
    }
    if matches_any(m, &["qwen2.5", "qwen3", "qwen-3", "qwen4-max"]) {
        return Some(ModelPricing::millidollars(400, 1_200, 100, 400));
    }
    if matches_any(m, &["glm-4", "glm-4.5", "glm-5", "glm-5.4"]) {
        return Some(ModelPricing::millidollars(500, 2_000, 100, 500));
    }
    if matches_any(m, &["minimax-m1", "minimax-m2", "minimax-m2.5"]) {
        return Some(ModelPricing::millidollars(300, 1_200, 60, 300));
    }
    None
}

/// Resolves canonical API-equivalent model pricing, returning `None` for unrecognized models
/// so Pace never fabricates dollar figures for unknown local/custom models.
#[must_use]
pub fn lookup_model_pricing(model: &str) -> Option<ModelPricing> {
    let normalized = normalize_model_key(model);
    if normalized.is_empty() {
        return None;
    }
    if normalized.contains("claude") {
        return lookup_claude_pricing(&normalized);
    }
    lookup_openai_pricing(&normalized).or_else(|| lookup_other_pricing(&normalized))
}

/// Pure Howard Hinnant civil-from-days conversion (`days` since 1970-01-01 -> `(year, month, day)`).
///
/// Clamps extreme out-of-range inputs to years `0000..=9999` so calendar arithmetic can never overflow.
#[must_use]
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // 0000-01-01 = -719_528, 9999-12-31 = 2_932_896.
    let clamped = days.clamp(-719_528, 2_932_896);
    let z = clamped + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    let month = u32::try_from(m).unwrap_or(1);
    let day = u32::try_from(d).unwrap_or(1);
    (year, month, day)
}

/// Pure Howard Hinnant days-from-civil conversion (`(year, month, day)` -> days since 1970-01-01).
#[must_use]
pub(crate) fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let m = i64::from(month);
    let d = i64::from(day);
    let y_adj = year - i64::from(m <= 2);
    let era = y_adj.div_euclid(400);
    let yoe = y_adj - era * 400;
    let m_adj = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * m_adj + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Pure Howard Hinnant civil-from-days conversion (`days` since 1970-01-01 -> `YYYY-MM-DD`).
///
/// Clamps extreme out-of-range inputs to years `0000..=9999` so calendar arithmetic can never overflow.
#[must_use]
pub fn days_since_epoch_to_ymd(days: i64) -> String {
    let (year, m, d) = civil_from_days(days);
    format!("{year:04}-{m:02}-{d:02}")
}

/// Pure Howard Hinnant days-from-civil conversion (`YYYY-MM-DD` -> days since 1970-01-01).
///
/// Strictly validates ASCII `YYYY-MM-DD` within `1970..=9999` without overflowing on corrupt input.
#[must_use]
pub fn ymd_to_days_since_epoch(ymd: &str) -> Option<i64> {
    let bytes = ymd.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !bytes[0..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let y: i64 = ymd[0..4].parse().ok()?;
    let m: u32 = ymd[5..7].parse().ok()?;
    let d: u32 = ymd[8..10].parse().ok()?;
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    (days_since_epoch_to_ymd(days) == ymd).then_some(days)
}

/// Converts a UNIX timestamp plus timezone offset (seconds east of UTC) into `YYYY-MM-DD`.
#[must_use]
pub fn unix_secs_to_ymd(unix_secs: u64, tz_offset_secs: i32) -> String {
    let shifted = i128::from(unix_secs).saturating_add(i128::from(tz_offset_secs));
    let days = shifted.div_euclid(i128::from(SECS_PER_DAY));
    let days_i64 = i64::try_from(days).unwrap_or(0);
    days_since_epoch_to_ymd(days_i64)
}

/// Atomic, additive, sync-ready daily rollup entry produced by local provider log scanners.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendRollupEntry {
    /// Local calendar date (`YYYY-MM-DD`).
    pub date: String,
    /// Provider owning this session telemetry.
    pub provider: ProviderId,
    /// Model identifier reported in local session logs.
    pub model: NonEmptyLabel,
    /// Workspace/project basename (never contains prompt text or credentials).
    pub project: NonEmptyLabel,
    /// Normalized token counters (`input` excludes cached reads).
    pub tokens: TokenCounts,
    /// Optional subset of `tokens.cache_write` billed at Anthropic's 1-hour cache-creation rate (`2.0x` input).
    #[serde(default)]
    pub cache_write_1h_tokens: u64,
    /// Optional provider-reported cost in microdollars (e.g. Grok `costUsdTicks` or `OpenCode` API cost).
    #[serde(default)]
    pub reported_cost_microusd: Option<u64>,
    /// Optional exact signed-decimal reported cost preserving arbitrary fractional precision across rollups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_cost_exact: Option<ExactMicroDelta>,
    /// True if `date` was reconstructed from a multi-day aggregate (e.g. `OpenCode` step-weighted split)
    /// rather than observed directly from per-message timestamps.
    #[serde(default)]
    pub estimated_date: bool,
}

/// Aggregate token & USD spend totals for a single horizon (`today`, `7d`, or `30d`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
pub struct SpendTotals {
    /// Breakdown by token category.
    pub tokens: TokenCounts,
    /// Total tokens across all categories.
    pub total_tokens: u64,
    /// API-equivalent USD spend (exact microdollar sum projected to USD).
    pub cost_usd: f64,
    /// Estimated USD saved via prompt cache reads.
    pub cache_savings_usd: f64,
    /// Prompt cache hit ratio across the horizon.
    pub cache_hit_ratio: Option<Ratio>,
}

/// Per-provider contribution inside a single daily spend bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProviderDaySpend {
    /// Provider identifier.
    pub provider_id: ProviderId,
    /// API-equivalent USD spend for this provider on this day.
    pub cost_usd: f64,
    /// Total tokens for this provider on this day.
    pub total_tokens: u64,
    /// True if any contribution for this provider on this day lacked pricing.
    #[serde(default)]
    pub has_unpriced: bool,
}

/// Formats a token count into compact human-readable form (`850`, `18.4K`, `420K`, `12.6M`, `1.4B`).
#[must_use]
pub fn format_tokens_compact(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    if tokens < 99_950 {
        let tenths = (tokens + 50) / 100;
        return format!("{}.{}K", tenths / 10, tenths % 10);
    }
    if tokens < 999_500 {
        let k = (tokens + 500) / 1_000;
        return format!("{k}K");
    }
    if tokens < 99_950_000 {
        let tenths = (tokens + 50_000) / 100_000;
        return format!("{}.{}M", tenths / 10, tenths % 10);
    }
    if tokens < 999_500_000 {
        let m = (tokens + 500_000) / 1_000_000;
        return format!("{m}M");
    }
    let tenths = tokens.saturating_add(50_000_000) / 100_000_000;
    format!("{}.{}B", tenths / 10, tenths % 10)
}

/// Formats a [`TokenCounts`] split (`in / out / cache read / cache write` + `reasoning` when `> 0`).
#[must_use]
pub fn format_token_split(tokens: TokenCounts) -> String {
    let base = format!(
        "in {} · out {} · cache read {} · cache write {}",
        format_tokens_compact(tokens.input),
        format_tokens_compact(tokens.output),
        format_tokens_compact(tokens.cache_read),
        format_tokens_compact(tokens.cache_write),
    );
    if tokens.reasoning > 0 {
        format!(
            "{base} · reasoning {}",
            format_tokens_compact(tokens.reasoning)
        )
    } else {
        base
    }
}

/// Formats an integer active token burn rate (`12.4K tok/min`).
#[must_use]
pub fn format_tokens_per_min(rate: u64) -> String {
    format!("{} tok/min", format_tokens_compact(rate))
}

/// Converts total tokens observed within [`RECENT_RATE_WINDOW_SECS`] into an integer
/// tokens/minute rate (`None` when idle or rounding to `0`).
#[must_use]
pub const fn tokens_per_min_over_recent_window(recent_tokens: u64) -> Option<u64> {
    const WINDOW_MINS: u64 = RECENT_RATE_WINDOW_SECS / 60;
    let q = recent_tokens / WINDOW_MINS;
    let r = recent_tokens % WINDOW_MINS;
    let rounded = q.saturating_add(if r * 2 >= WINDOW_MINS { 1 } else { 0 });
    if rounded == 0 { None } else { Some(rounded) }
}

/// One calendar day in the contiguous daily spend series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct DailySpendBucket {
    /// Calendar date (`YYYY-MM-DD`).
    pub date: String,
    /// Total API-equivalent USD spend across all providers on this day.
    pub cost_usd: f64,
    /// Breakdown by token category across all providers on this day.
    #[serde(default)]
    pub tokens: TokenCounts,
    /// Total tokens across all providers on this day (`tokens.total()`).
    pub total_tokens: u64,
    /// Non-zero per-provider slices sorted by cost descending.
    pub by_provider: Vec<ProviderDaySpend>,
    /// True if any entry on this day had tokens without reported cost or catalog pricing.
    #[serde(default)]
    pub has_unpriced: bool,
    /// True if any provider contribution on this day was reconstructed from multi-day aggregates.
    #[serde(default)]
    pub has_estimated_allocation: bool,
}

/// Per-provider summary over today and the active lookback window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProviderSpendSummary {
    /// Provider identifier.
    pub provider_id: ProviderId,
    /// Human-readable display name.
    pub display_name: NonEmptyLabel,
    /// Short provider code.
    pub short_code: NonEmptyLabel,
    /// API-equivalent USD spend today.
    pub today_cost_usd: f64,
    /// Total tokens today.
    pub today_tokens: u64,
    /// API-equivalent USD spend over the full window.
    pub period_cost_usd: f64,
    /// Total tokens over the full window.
    pub period_tokens: u64,
    /// Detailed token counts over the full window.
    pub tokens: TokenCounts,
    /// Estimated USD saved via prompt caching over the full window.
    pub cache_savings_usd: f64,
    /// Prompt cache hit ratio over the full window.
    pub cache_hit_ratio: Option<Ratio>,
    /// Highest-spend/token model observed for this provider.
    pub top_model: Option<NonEmptyLabel>,
    /// Highest-spend/token project observed for this provider.
    pub top_project: Option<NonEmptyLabel>,
    /// True if any model under this provider in the lookback window was unpriced.
    #[serde(default)]
    pub has_unpriced: bool,
    /// True if any model under this provider today was unpriced.
    #[serde(default)]
    pub today_has_unpriced: bool,
    /// True if this specific provider's spend probe failed or returned incomplete horizons.
    #[serde(default)]
    pub has_partial_coverage: bool,
}

/// Per-model spend & token breakdown row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ModelSpendSummary {
    /// Provider under which this model ran.
    pub provider_id: ProviderId,
    /// Model identifier.
    pub model: NonEmptyLabel,
    /// Detailed token counts.
    pub tokens: TokenCounts,
    /// Total tokens across all categories.
    pub total_tokens: u64,
    /// API-equivalent USD spend.
    pub cost_usd: f64,
    /// Prompt cache hit ratio for this model.
    pub cache_hit_ratio: Option<Ratio>,
    /// Whether this model matched pricing or reported cost (`false` means tokens counted at `$0`).
    pub priced: bool,
    /// True if any entry for this model had tokens without reported cost or catalog pricing.
    #[serde(default)]
    pub has_unpriced: bool,
}

/// Per-project spend & token breakdown row across providers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProjectSpendSummary {
    /// Workspace/project basename.
    pub project: NonEmptyLabel,
    /// Total tokens across providers.
    pub total_tokens: u64,
    /// API-equivalent USD spend across providers.
    pub cost_usd: f64,
    /// Providers active in this project.
    pub providers: Vec<ProviderId>,
    /// True if any entry attributed to this project in the lookback window was unpriced.
    #[serde(default)]
    pub has_unpriced: bool,
}

/// Complete local-first token & API-equivalent spend snapshot shared across CLI, TUI, and GUI IPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct SpendSnapshot {
    /// Contract schema version.
    pub schema_version: u32,
    /// Capture timestamp in UNIX seconds.
    pub captured_at_unix_secs: u64,
    /// Resolved local calendar date for "today" (`YYYY-MM-DD`).
    pub today_date: String,
    /// Lookback window in days (`1..=90`, default `30`).
    pub window_days: u16,
    /// Totals for `today_date`.
    pub today: SpendTotals,
    /// Totals for the last 7 calendar days (`[today-6 ..= today]`).
    pub last_7d: SpendTotals,
    /// Totals for the requested lookback window (`[today-(window_days-1) ..= today]`).
    pub period: SpendTotals,
    /// Contiguous daily buckets ordered oldest -> newest (`len == window_days`).
    pub daily: Vec<DailySpendBucket>,
    /// Per-provider totals sorted by period cost (then tokens) descending.
    pub by_provider: Vec<ProviderSpendSummary>,
    /// Top models sorted by cost (then tokens) descending.
    pub by_model: Vec<ModelSpendSummary>,
    /// Top projects sorted by cost (then tokens) descending.
    pub by_project: Vec<ProjectSpendSummary>,
    /// True if any observed model had neither reported cost nor catalog pricing.
    pub has_unpriced_models: bool,
    /// True if any provider probe failed or returned incomplete horizon coverage.
    #[serde(default)]
    pub has_partial_coverage: bool,
    /// Providers whose spend probe failed or returned incomplete horizon coverage.
    #[serde(default)]
    pub partial_providers: Vec<ProviderId>,
    /// True if any historical daily bucket was reconstructed from multi-day aggregates.
    #[serde(default)]
    pub has_estimated_daily: bool,
    /// Active token burn rate in tokens/minute over the trailing 5-minute window (`None` when idle or `0`).
    #[serde(default)]
    pub recent_tokens_per_min: Option<u64>,
    /// Concise provenance note rendered in Layer 2 surfaces.
    pub pricing_note: String,
}

impl SpendSnapshot {
    /// Returns this snapshot with `recent_tokens_per_min` set (`Some(0)` normalized to `None`).
    #[must_use]
    pub const fn with_recent_tokens_per_min(mut self, rate: Option<u64>) -> Self {
        self.recent_tokens_per_min = match rate {
            Some(0) | None => None,
            Some(v) => Some(v),
        };
        self
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "USD display projection from exact u64 microdollars intentionally rounds at display scale"
)]
fn microusd_to_usd(micro: u64) -> f64 {
    (micro as f64) / MICROUSD_PER_USD
}

#[derive(Default)]
struct TotalsAcc {
    tokens: TokenCounts,
    cost: ExactMicroDelta,
    savings_pico: u128,
}

impl TotalsAcc {
    fn add(&mut self, tokens: TokenCounts, cost: &ExactMicroDelta, savings_pico: u128) {
        self.tokens = self.tokens.saturating_add(tokens);
        self.cost.add_assign(cost);
        self.savings_pico = self.savings_pico.saturating_add(savings_pico);
    }

    fn finish(&self) -> SpendTotals {
        SpendTotals {
            tokens: self.tokens,
            total_tokens: self.tokens.total(),
            cost_usd: microusd_to_usd(self.cost.to_microusd()),
            cache_savings_usd: microusd_to_usd(pico_to_microusd(self.savings_pico)),
            cache_hit_ratio: self.tokens.cache_hit_ratio(),
        }
    }
}

#[derive(Default)]
struct ProviderAcc {
    today_cost: ExactMicroDelta,
    today_tokens: u64,
    period_cost: ExactMicroDelta,
    period_tokens: u64,
    tokens: TokenCounts,
    savings_pico: u128,
    by_model: BTreeMap<String, (ExactMicroDelta, u64)>,
    by_project: BTreeMap<String, (ExactMicroDelta, u64)>,
    has_unpriced: bool,
    today_has_unpriced: bool,
}

#[derive(Default)]
struct ModelAcc {
    tokens: TokenCounts,
    cost: ExactMicroDelta,
    priced: bool,
    has_unpriced: bool,
}

#[derive(Default)]
struct ProjectAcc {
    total_tokens: u64,
    cost: ExactMicroDelta,
    providers: BTreeSet<ProviderId>,
    has_unpriced: bool,
}

#[derive(Default)]
struct DayAcc {
    cost: ExactMicroDelta,
    tokens: TokenCounts,
    by_provider: BTreeMap<ProviderId, (ExactMicroDelta, u64, bool)>,
    has_unpriced: bool,
    has_estimated_allocation: bool,
}

fn static_non_empty(raw: &str) -> NonEmptyLabel {
    NonEmptyLabel::new(raw).unwrap_or_else(|_| NonEmptyLabel::fallback())
}

fn score_entry(entry: &SpendRollupEntry) -> (ExactMicroDelta, u128, bool) {
    let pricing = lookup_model_pricing(entry.model.as_str());
    let savings = pricing.map_or(0, |p| p.estimate_cache_savings_pico(entry.tokens));
    if let Some(exact) = &entry.reported_cost_exact {
        return (exact.clone(), savings, true);
    }
    if let Some(reported) = entry.reported_cost_microusd {
        return (ExactMicroDelta::from_microusd(reported), savings, true);
    }
    pricing.map_or_else(
        || (ExactMicroDelta::default(), 0, false),
        |p| {
            (
                ExactMicroDelta::from_pico(
                    p.estimate_cost_with_1h_cache_pico(entry.tokens, entry.cache_write_1h_tokens),
                ),
                savings,
                true,
            )
        },
    )
}

struct RollupAccumulator {
    today_acc: TotalsAcc,
    last_7d_acc: TotalsAcc,
    period_acc: TotalsAcc,
    days_map: BTreeMap<i64, DayAcc>,
    providers_map: BTreeMap<ProviderId, ProviderAcc>,
    models_map: BTreeMap<(ProviderId, String), ModelAcc>,
    projects_map: BTreeMap<String, ProjectAcc>,
    has_unpriced_models: bool,
    has_estimated_daily: bool,
}

impl RollupAccumulator {
    fn new(start_day: i64, today_day: i64) -> Self {
        let mut days_map = BTreeMap::new();
        for d in start_day..=today_day {
            days_map.insert(d, DayAcc::default());
        }
        Self {
            today_acc: TotalsAcc::default(),
            last_7d_acc: TotalsAcc::default(),
            period_acc: TotalsAcc::default(),
            days_map,
            providers_map: BTreeMap::new(),
            models_map: BTreeMap::new(),
            projects_map: BTreeMap::new(),
            has_unpriced_models: false,
            has_estimated_daily: false,
        }
    }

    fn ingest(
        &mut self,
        entry: &SpendRollupEntry,
        start_day: i64,
        week_start: i64,
        today_day: i64,
    ) {
        if entry.tokens.is_empty()
            && entry.reported_cost_microusd.unwrap_or(0) == 0
            && entry
                .reported_cost_exact
                .as_ref()
                .is_none_or(ExactMicroDelta::is_zero)
        {
            return;
        }
        let Some(day_num) = ymd_to_days_since_epoch(&entry.date) else {
            return;
        };
        let earliest_needed = start_day.min(week_start);
        if day_num < earliest_needed || day_num > today_day {
            return;
        }
        let (cost, savings, priced) = score_entry(entry);
        let tok_total = entry.tokens.total();

        if !priced && tok_total > 0 {
            self.has_unpriced_models = true;
        }
        if day_num >= week_start {
            self.last_7d_acc.add(entry.tokens, &cost, savings);
        }
        if day_num == today_day {
            self.today_acc.add(entry.tokens, &cost, savings);
        }
        if day_num < start_day {
            return;
        }
        self.period_acc.add(entry.tokens, &cost, savings);

        if let Some(day) = self.days_map.get_mut(&day_num) {
            day.cost.add_assign(&cost);
            day.tokens = day.tokens.saturating_add(entry.tokens);
            if !priced && tok_total > 0 {
                day.has_unpriced = true;
            }
            if entry.estimated_date && (tok_total > 0 || !cost.is_zero()) {
                day.has_estimated_allocation = true;
                self.has_estimated_daily = true;
            }
            let slot = day.by_provider.entry(entry.provider).or_default();
            slot.0.add_assign(&cost);
            slot.1 = slot.1.saturating_add(tok_total);
            if !priced && tok_total > 0 {
                slot.2 = true;
            }
        }

        let prov = self.providers_map.entry(entry.provider).or_default();
        if day_num == today_day {
            prov.today_cost.add_assign(&cost);
            prov.today_tokens = prov.today_tokens.saturating_add(tok_total);
            if !priced && tok_total > 0 {
                prov.today_has_unpriced = true;
            }
        }
        prov.period_cost.add_assign(&cost);
        prov.period_tokens = prov.period_tokens.saturating_add(tok_total);
        prov.tokens = prov.tokens.saturating_add(entry.tokens);
        prov.savings_pico = prov.savings_pico.saturating_add(savings);
        if !priced && tok_total > 0 {
            prov.has_unpriced = true;
        }
        let m_slot = prov
            .by_model
            .entry(entry.model.as_str().to_owned())
            .or_default();
        m_slot.0.add_assign(&cost);
        m_slot.1 = m_slot.1.saturating_add(tok_total);
        let p_slot = prov
            .by_project
            .entry(entry.project.as_str().to_owned())
            .or_default();
        p_slot.0.add_assign(&cost);
        p_slot.1 = p_slot.1.saturating_add(tok_total);

        let model_acc = self
            .models_map
            .entry((entry.provider, entry.model.as_str().to_owned()))
            .or_default();
        model_acc.tokens = model_acc.tokens.saturating_add(entry.tokens);
        model_acc.cost.add_assign(&cost);
        model_acc.priced = model_acc.priced || priced;
        if !priced && tok_total > 0 {
            model_acc.has_unpriced = true;
        }

        let proj_acc = self
            .projects_map
            .entry(entry.project.as_str().to_owned())
            .or_default();
        proj_acc.total_tokens = proj_acc.total_tokens.saturating_add(tok_total);
        proj_acc.cost.add_assign(&cost);
        proj_acc.providers.insert(entry.provider);
        if !priced && tok_total > 0 {
            proj_acc.has_unpriced = true;
        }
    }
}

fn finalize_daily(days_map: BTreeMap<i64, DayAcc>) -> Vec<DailySpendBucket> {
    days_map
        .into_iter()
        .map(|(day_num, acc)| {
            let mut slices: Vec<(ProviderId, ExactMicroDelta, u64, bool)> = acc
                .by_provider
                .into_iter()
                .filter(|(_, (cost, toks, _))| !cost.is_zero() || *toks > 0)
                .map(|(id, (cost, toks, unpriced))| (id, cost, toks, unpriced))
                .collect();
            slices.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
            DailySpendBucket {
                date: days_since_epoch_to_ymd(day_num),
                cost_usd: microusd_to_usd(acc.cost.to_microusd()),
                tokens: acc.tokens,
                total_tokens: acc.tokens.total(),
                by_provider: slices
                    .into_iter()
                    .map(
                        |(provider_id, cost, total_tokens, has_unpriced)| ProviderDaySpend {
                            provider_id,
                            cost_usd: microusd_to_usd(cost.to_microusd()),
                            total_tokens,
                            has_unpriced,
                        },
                    )
                    .collect(),
                has_unpriced: acc.has_unpriced,
                has_estimated_allocation: acc.has_estimated_allocation,
            }
        })
        .collect()
}

fn finalize_providers(
    providers_map: BTreeMap<ProviderId, ProviderAcc>,
    partial_set: &BTreeSet<ProviderId>,
) -> Vec<ProviderSpendSummary> {
    let mut rows: Vec<(u64, ExactMicroDelta, ProviderSpendSummary)> = providers_map
        .into_iter()
        .map(|(id, acc)| {
            let top_model = acc
                .by_model
                .iter()
                .max_by(|(_, a), (_, b)| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
                .and_then(|(k, _)| NonEmptyLabel::new(k).ok());
            let top_project = acc
                .by_project
                .iter()
                .filter(|(k, _)| k.as_str() != UNATTRIBUTED_PROJECT)
                .max_by(|(_, a), (_, b)| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
                .and_then(|(k, _)| NonEmptyLabel::new(k).ok());
            let summary = ProviderSpendSummary {
                provider_id: id,
                display_name: static_non_empty(id.display_name()),
                short_code: static_non_empty(id.short_code()),
                today_cost_usd: microusd_to_usd(acc.today_cost.to_microusd()),
                today_tokens: acc.today_tokens,
                period_cost_usd: microusd_to_usd(acc.period_cost.to_microusd()),
                period_tokens: acc.period_tokens,
                tokens: acc.tokens,
                cache_savings_usd: microusd_to_usd(pico_to_microusd(acc.savings_pico)),
                cache_hit_ratio: acc.tokens.cache_hit_ratio(),
                top_model,
                top_project,
                has_unpriced: acc.has_unpriced,
                today_has_unpriced: acc.today_has_unpriced,
                has_partial_coverage: partial_set.contains(&id),
            };
            (acc.period_tokens, acc.period_cost, summary)
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    rows.into_iter().map(|(_, _, row)| row).collect()
}

fn finalize_models(models_map: BTreeMap<(ProviderId, String), ModelAcc>) -> Vec<ModelSpendSummary> {
    let mut rows: Vec<(u64, ExactMicroDelta, ModelSpendSummary)> = models_map
        .into_iter()
        .map(|((provider_id, model_name), acc)| {
            let total_tokens = acc.tokens.total();
            let summary = ModelSpendSummary {
                provider_id,
                model: static_non_empty(&model_name),
                tokens: acc.tokens,
                total_tokens,
                cost_usd: microusd_to_usd(acc.cost.to_microusd()),
                cache_hit_ratio: acc.tokens.cache_hit_ratio(),
                priced: acc.priced,
                has_unpriced: acc.has_unpriced,
            };
            (total_tokens, acc.cost, summary)
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    rows.into_iter().map(|(_, _, row)| row).collect()
}

fn finalize_projects(projects_map: BTreeMap<String, ProjectAcc>) -> Vec<ProjectSpendSummary> {
    let mut rows: Vec<(u64, ExactMicroDelta, ProjectSpendSummary)> = projects_map
        .into_iter()
        .map(|(project_name, acc)| {
            let summary = ProjectSpendSummary {
                project: static_non_empty(&project_name),
                total_tokens: acc.total_tokens,
                cost_usd: microusd_to_usd(acc.cost.to_microusd()),
                providers: acc.providers.into_iter().collect(),
                has_unpriced: acc.has_unpriced,
            };
            (acc.total_tokens, acc.cost, summary)
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    rows.into_iter().map(|(_, _, row)| row).collect()
}

/// Builds a normalized [`SpendSnapshot`] purely from rollup entries and injected clock/timezone.
#[must_use]
pub fn build_spend_snapshot(
    now_unix_secs: u64,
    tz_offset_secs: i32,
    window_days: u16,
    entries: &[SpendRollupEntry],
) -> SpendSnapshot {
    build_spend_snapshot_with_coverage(now_unix_secs, tz_offset_secs, window_days, entries, &[])
}

/// Builds a normalized [`SpendSnapshot`] with explicit provider coverage provenance when one or
/// more upstream provider probes failed or returned incomplete horizons.
#[must_use]
pub fn build_spend_snapshot_with_coverage(
    now_unix_secs: u64,
    tz_offset_secs: i32,
    window_days: u16,
    entries: &[SpendRollupEntry],
    partial_providers: &[ProviderId],
) -> SpendSnapshot {
    let clamped_days = window_days.clamp(1, MAX_SPEND_WINDOW_DAYS);
    let today_date = unix_secs_to_ymd(now_unix_secs, tz_offset_secs);
    let today_day = ymd_to_days_since_epoch(&today_date).unwrap_or(0);
    let start_day = today_day - i64::from(clamped_days - 1);
    let week_start = today_day - 6;

    let mut acc = RollupAccumulator::new(start_day, today_day);
    for entry in entries {
        acc.ingest(entry, start_day, week_start, today_day);
    }

    let partial_set: BTreeSet<ProviderId> = partial_providers.iter().copied().collect();
    let has_partial_coverage = !partial_set.is_empty();

    let mut qualifiers: Vec<&str> = Vec::new();
    if acc.has_unpriced_models {
        qualifiers.push("some unrecognized models counted at $0");
    }
    if has_partial_coverage {
        qualifiers.push("incomplete provider coverage due to failed spend probe");
    }
    if acc.has_estimated_daily {
        qualifiers.push("historical daily split is step-weighted or uses inferred file dates");
    }
    if acc.providers_map.contains_key(&ProviderId::OpenCodeGo) {
        qualifiers.push("OpenCode totals cover all configured OpenCode providers");
    }
    let pricing_note = if qualifiers.is_empty() {
        "API-equivalent estimate from local session logs".to_owned()
    } else {
        format!(
            "API-equivalent estimate from local session logs ({})",
            qualifiers.join("; ")
        )
    };

    SpendSnapshot {
        schema_version: SPEND_SCHEMA_VERSION,
        captured_at_unix_secs: now_unix_secs,
        today_date,
        window_days: clamped_days,
        today: acc.today_acc.finish(),
        last_7d: acc.last_7d_acc.finish(),
        period: acc.period_acc.finish(),
        daily: finalize_daily(acc.days_map),
        by_provider: finalize_providers(acc.providers_map, &partial_set),
        by_model: finalize_models(acc.models_map),
        by_project: finalize_projects(acc.projects_map),
        has_unpriced_models: acc.has_unpriced_models,
        has_partial_coverage,
        partial_providers: partial_set.into_iter().collect(),
        has_estimated_daily: acc.has_estimated_daily,
        recent_tokens_per_min: None,
        pricing_note,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ExactMicroDecimal, ExactMicroDelta, NonEmptyLabel, ProviderId, SpendRollupEntry,
        TokenCounts, build_spend_snapshot, days_since_epoch_to_ymd, lookup_model_pricing,
        unix_secs_to_ymd, ymd_to_days_since_epoch,
    };

    #[test]
    fn calendar_roundtrip_handles_leap_days_and_timezone_offsets() {
        assert_eq!(days_since_epoch_to_ymd(0), "1970-01-01");
        assert_eq!(ymd_to_days_since_epoch("1970-01-01"), Some(0));
        let leap = ymd_to_days_since_epoch("2024-02-29");
        assert!(leap.is_some());
        assert_eq!(
            leap.map(days_since_epoch_to_ymd).as_deref(),
            Some("2024-02-29")
        );
        assert_eq!(ymd_to_days_since_epoch("2025-02-29"), None);
        // Extreme / corrupt years must return None instead of overflowing calendar math.
        assert_eq!(ymd_to_days_since_epoch("9223372036854775807-01-01"), None);
        assert_eq!(ymd_to_days_since_epoch("1969-12-31"), None);
        assert_eq!(ymd_to_days_since_epoch("2026-1-5"), None);

        // 2026-12-20T01:00:00Z -> UTC is 2026-12-20; UTC-5 (EST) is still 2026-12-19.
        let ts = 1_797_728_400;
        assert_eq!(unix_secs_to_ymd(ts, 0), "2026-12-20");
        assert_eq!(unix_secs_to_ymd(ts, -18_000), "2026-12-19");
        assert_eq!(unix_secs_to_ymd(ts + 82_800, 7_200), "2026-12-21");
    }

    #[test]
    fn pricing_catalog_invariants_hold() -> Result<(), Box<dyn std::error::Error>> {
        let sonnet = lookup_model_pricing("claude-sonnet-4-6")
            .ok_or("expected pricing for claude-sonnet-4-6")?;
        let tokens = TokenCounts {
            input: 1_000_000,
            output: 100_000,
            cache_read: 2_000_000,
            cache_write: 0,
            reasoning: 0,
        };
        assert_eq!(sonnet.estimate_cost_microusd(tokens), 5_100_000);
        assert_eq!(sonnet.estimate_cache_savings_microusd(tokens), 5_400_000);
        let with_1h = TokenCounts {
            cache_write: 1_000_000,
            ..TokenCounts::default()
        };
        assert_eq!(
            sonnet.estimate_cost_with_1h_cache_microusd(with_1h, 1_000_000),
            6_000_000
        );
        assert_eq!(
            sonnet.estimate_cost_with_1h_cache_microusd(with_1h, 0),
            3_750_000
        );
        let fractional_mix = TokenCounts {
            cache_read: 2,
            cache_write: 2,
            ..TokenCounts::default()
        };
        assert_eq!(sonnet.estimate_cost_microusd(fractional_mix), 8);

        let gpt54 = lookup_model_pricing("gpt-5.4").ok_or("expected gpt-5.4 pricing")?;
        assert_eq!(
            (
                gpt54.input_per_1m,
                gpt54.output_per_1m,
                gpt54.cache_read_per_1m
            ),
            (2_500_000, 15_000_000, 250_000)
        );
        for unpriced in [
            "completely-custom-local-gguf",
            "unknown",
            "gemini",
            "gpt-99-custom",
            "grok-experimental-unknown",
        ] {
            assert!(lookup_model_pricing(unpriced).is_none(), "{unpriced}");
        }
        Ok(())
    }

    #[test]
    fn rollup_window_invariants_hold() -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_770_000; // 2026-12-20 UTC
        let tokens = TokenCounts {
            input: 1_000_000,
            output: 100_000,
            cache_read: 2_000_000,
            cache_write: 0,
            reasoning: 0,
        };
        let grok_tok = TokenCounts {
            input: 100_000,
            output: 50_000,
            cache_read: 500_000,
            cache_write: 0,
            reasoning: 0,
        };
        let entries = vec![
            SpendRollupEntry {
                date: "2026-12-20".to_owned(),
                provider: ProviderId::ClaudePro,
                model: NonEmptyLabel::new("claude-sonnet-4-6")?,
                project: NonEmptyLabel::new("pace")?,
                tokens,
                cache_write_1h_tokens: 0,
                reported_cost_microusd: None,
                reported_cost_exact: None,
                estimated_date: false,
            },
            SpendRollupEntry {
                date: "2026-12-15".to_owned(),
                provider: ProviderId::GrokUltra,
                model: NonEmptyLabel::new("grok-4.7-build")?,
                project: NonEmptyLabel::new("pace")?,
                tokens: grok_tok,
                cache_write_1h_tokens: 0,
                reported_cost_microusd: Some(258_435),
                reported_cost_exact: None,
                estimated_date: false,
            },
            SpendRollupEntry {
                date: "2026-11-01".to_owned(), // outside 30-day window
                provider: ProviderId::ChatGptPlus,
                model: NonEmptyLabel::new("gpt-5-codex")?,
                project: NonEmptyLabel::new("old")?,
                tokens,
                cache_write_1h_tokens: 0,
                reported_cost_microusd: None,
                reported_cost_exact: None,
                estimated_date: false,
            },
        ];

        let snap = build_spend_snapshot(now, 0, 30, &entries);
        assert_eq!(snap.today_date, "2026-12-20");
        assert_eq!(snap.daily.len(), 30);
        assert!(snap.today.cost_usd <= snap.last_7d.cost_usd);
        assert!(snap.last_7d.cost_usd <= snap.period.cost_usd);
        assert_eq!(snap.today.total_tokens, 3_100_000);
        assert_eq!(snap.last_7d.total_tokens, 3_750_000);

        let one_day = build_spend_snapshot(now, 0, 1, &entries);
        assert_eq!(one_day.daily.len(), 1);
        assert_eq!(one_day.period.total_tokens, 3_100_000);
        assert_eq!(one_day.last_7d.total_tokens, 3_750_000);
        assert_eq!(snap.period.total_tokens, 3_750_000);
        assert_eq!(snap.by_provider.len(), 2);
        assert_eq!(snap.by_project.len(), 1);
        assert!(!snap.has_unpriced_models);
        Ok(())
    }

    #[test]
    fn catalog_pricing_is_invariant_to_rollup_partitioning() {
        let now_part = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let make_entry = |input: u64| SpendRollupEntry {
            date: "2026-12-20".to_owned(),
            provider: ProviderId::ChatGptPlus,
            model: NonEmptyLabel::new("gpt-5-mini").unwrap_or_else(|_| NonEmptyLabel::fallback()),
            project: NonEmptyLabel::new("pace").unwrap_or_else(|_| NonEmptyLabel::fallback()),
            tokens: TokenCounts {
                input,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        };
        let combined = build_spend_snapshot(now_part, 0, 7, &[make_entry(4)]);
        let split = build_spend_snapshot(
            now_part,
            0,
            7,
            &[make_entry(1), make_entry(1), make_entry(1), make_entry(1)],
        );
        assert!((combined.today.cost_usd - 0.000_001).abs() < 1e-12);
        assert!((split.today.cost_usd - combined.today.cost_usd).abs() < 1e-12);
        assert!((split.last_7d.cost_usd - combined.last_7d.cost_usd).abs() < 1e-12);
        assert!((split.period.cost_usd - combined.period.cost_usd).abs() < 1e-12);
        assert!(
            (split.by_provider[0].period_cost_usd - combined.by_provider[0].period_cost_usd).abs()
                < 1e-12
        );
        assert!((split.by_model[0].cost_usd - combined.by_model[0].cost_usd).abs() < 1e-12);
        assert!((split.by_project[0].cost_usd - combined.by_project[0].cost_usd).abs() < 1e-12);
    }

    #[test]
    fn reported_cost_submicro_pico_accumulates_before_rounding()
    -> Result<(), Box<dyn std::error::Error>> {
        let now_part = 1_797_768_000_u64;
        let dec_a = ExactMicroDecimal::parse_positive_json_number("0.0000002500005")
            .ok_or("parse dec_a failed")?;
        let dec_b = ExactMicroDecimal::parse_positive_json_number("0.0000002499995")
            .ok_or("parse dec_b failed")?;
        let make_sub = |dec: ExactMicroDecimal| SpendRollupEntry {
            date: "2026-12-20".to_owned(),
            provider: ProviderId::OpenCodeGo,
            model: NonEmptyLabel::new("gpt-4.1-mini").unwrap_or_else(|_| NonEmptyLabel::fallback()),
            project: NonEmptyLabel::new("pace").unwrap_or_else(|_| NonEmptyLabel::fallback()),
            tokens: TokenCounts::default(),
            cache_write_1h_tokens: 0,
            reported_cost_microusd: Some(0),
            reported_cost_exact: Some(ExactMicroDelta::from_decimal(dec)),
            estimated_date: false,
        };
        let snap = build_spend_snapshot(now_part, 0, 7, &[make_sub(dec_a), make_sub(dec_b)]);
        assert!((snap.today.cost_usd - 0.000_001).abs() < 1e-12);
        Ok(())
    }

    #[test]
    fn extreme_negative_exponents_preserve_positive_infinitesimal()
    -> Result<(), Box<dyn std::error::Error>> {
        let half =
            ExactMicroDecimal::parse_positive_json_number("0.0000005").ok_or("parse half")?;
        let eps = ExactMicroDecimal::parse_positive_json_number("1e-9223372036854775808")
            .ok_or("parse eps")?;
        let sub = ExactMicroDelta::from_decimal(half)
            .saturating_sub(&ExactMicroDelta::from_decimal(eps.clone()));
        assert_eq!(sub.to_microusd(), 0);
        assert_eq!(
            sub.plus(&ExactMicroDelta::from_decimal(eps)).to_microusd(),
            1
        );
        let ultra = ExactMicroDecimal::parse_positive_json_number("1e-999999999999999999999999999")
            .ok_or("parse ultra")?;
        assert!(!ultra.is_zero());
        Ok(())
    }

    fn assert_pricing_cases(
        cases: &[(&str, u64, u64, u64)],
    ) -> Result<(), Box<dyn std::error::Error>> {
        for &(model, inp, out, cache_read) in cases {
            let p =
                lookup_model_pricing(model).ok_or_else(|| format!("missing pricing: {model}"))?;
            assert_eq!(p.input_per_1m, inp, "input mismatch for {model}");
            assert_eq!(p.output_per_1m, out, "output mismatch for {model}");
            assert_eq!(
                p.cache_read_per_1m, cache_read,
                "cache_read mismatch for {model}"
            );
        }
        Ok(())
    }

    #[test]
    fn kimi_moonshot_and_deepseek_pricing_variants_hold() -> Result<(), Box<dyn std::error::Error>>
    {
        let cases: &[(&str, u64, u64, u64)] = &[
            ("deepseek-v3", 270_000, 1_100_000, 70_000),
            ("deepseek-v3.2", 280_000, 420_000, 28_000),
            ("deepseek-r1", 550_000, 2_190_000, 140_000),
            ("kimi-k2", 600_000, 2_500_000, 150_000),
            ("kimi-k2-0711-preview", 600_000, 2_500_000, 150_000),
            ("kimi-k2-0905-preview", 600_000, 2_500_000, 150_000),
            ("kimi-k2-thinking", 600_000, 2_500_000, 150_000),
            ("kimi-k2.5", 600_000, 3_000_000, 100_000),
            ("moonshot-v1-8k", 200_000, 2_000_000, 200_000),
            ("moonshot-v1-8k-0430", 200_000, 2_000_000, 200_000),
            ("moonshot-v1-8k-vision-preview", 200_000, 2_000_000, 200_000),
            ("moonshot-v1-32k", 1_000_000, 3_000_000, 1_000_000),
            ("moonshot-v1-128k", 2_000_000, 5_000_000, 2_000_000),
            ("moonshot-v1-128k-auto", 2_000_000, 5_000_000, 2_000_000),
        ];
        assert_pricing_cases(cases)?;
        for unknown in [
            "deepseek-chat",
            "deepseek-reasoner",
            "moonshot-v1-8k-preview",
            "moonshot-v1-8k-9999",
            "moonshot-v1-8k-9999-preview",
            "moonshot-v1-8k-codex",
            "moonshot-v1-32k-turbo",
            "moonshot-v1-128k-free",
            "kimi-unknown-local",
            "moonshot-v9-mystery",
        ] {
            assert!(
                lookup_model_pricing(unknown).is_none(),
                "custom model unexpectedly priced: {unknown}"
            );
        }
        // Complete decimal (integer + fraction) saturates at MAX_OPENCODE_MICROUSD before rounding.
        let sat = ExactMicroDecimal::parse_positive_json_number("9000000000.999999")
            .ok_or("parse sat")?;
        assert_eq!(
            ExactMicroDelta::from_decimal(sat).to_microusd(),
            super::MAX_OPENCODE_MICROUSD
        );
        let summed = ExactMicroDelta::from_microusd(super::MAX_OPENCODE_MICROUSD)
            .plus(&ExactMicroDelta::from_microusd(5));
        assert_eq!(summed.to_microusd(), super::MAX_OPENCODE_MICROUSD);
        Ok(())
    }

    #[test]
    fn pricing_variants_and_short_window_unpriced_warnings_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        // Table-driven official API pricing regressions for Pro / mini / nano / Flash-Lite variants.
        let cases: &[(&str, u64, u64, u64)] = &[
            ("gpt-5.4-pro", 30_000_000, 180_000_000, 30_000_000),
            ("gpt-5.2-pro", 21_000_000, 168_000_000, 21_000_000),
            ("gpt-5-pro", 15_000_000, 120_000_000, 15_000_000),
            ("gpt-5.4-mini", 750_000, 4_500_000, 75_000),
            ("gpt-5.4-nano", 200_000, 1_250_000, 20_000),
            ("gpt-5-nano", 50_000, 400_000, 5_000),
            ("gpt-4.1-mini", 400_000, 1_600_000, 100_000),
            ("codex-mini-latest", 1_500_000, 6_000_000, 375_000),
            ("o3-pro", 20_000_000, 80_000_000, 20_000_000),
            ("o3-mini", 1_100_000, 4_400_000, 550_000),
            ("o4-mini", 1_100_000, 4_400_000, 275_000),
            ("gemini-2.5-flash-lite", 100_000, 400_000, 10_000),
            ("gemini-2.5-flash", 300_000, 2_500_000, 30_000),
            ("gemini-2.5-pro", 1_250_000, 10_000_000, 125_000),
            (
                "gemini-4-hydrogen-tiered-xhigh",
                2_000_000,
                12_000_000,
                200_000,
            ),
            ("claude-opus-4-8", 5_000_000, 25_000_000, 500_000),
            ("claude-sonnet-5-5", 3_000_000, 15_000_000, 300_000),
            ("claude-haiku-5-5", 1_000_000, 5_000_000, 100_000),
            ("deepseek-v4.1-flash-free", 280_000, 420_000, 28_000),
            ("grok-4.7-build", 680_000, 2_040_000, 170_000),
            ("grok-4.7", 3_000_000, 15_000_000, 750_000),
            ("kimi-k3.1-pro", 600_000, 2_500_000, 150_000),
            ("qwen4-max", 400_000, 1_200_000, 100_000),
            ("glm-5.4", 500_000, 2_000_000, 100_000),
        ];
        assert_pricing_cases(cases)?;
        // Broad prefix/substring matching and arbitrary colon tags must NOT fabricate prices.
        for custom in [
            "gpt-5-local-gguf",
            "gpt-5:local-gguf",
            "claude-sonnet-4-local-gguf",
            "gemini-2.5-flash-custom-7b",
            "grok-4-experimental-unknown",
        ] {
            assert!(
                lookup_model_pricing(custom).is_none(),
                "custom model unexpectedly priced: {custom}"
            );
        }
        let now = 1_797_770_000; // 2026-12-20 UTC
        let custom_entries = vec![SpendRollupEntry {
            date: "2026-12-20".to_owned(),
            provider: ProviderId::ChatGptPlus,
            model: NonEmptyLabel::new("gpt-5-local-gguf")?,
            project: NonEmptyLabel::new("lab")?,
            tokens: TokenCounts {
                input: 0,
                output: 1_000_000,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        }];
        let custom_snap = build_spend_snapshot(now, 0, 7, &custom_entries);
        assert_eq!(custom_snap.last_7d.cost_usd, 0.0);
        assert!(custom_snap.has_unpriced_models);
        assert!(!custom_snap.by_model[0].priced);

        // Short lookback (`--days 1`) still flags `has_unpriced_models` when yesterday's 7d usage is unpriced.
        let now = 1_797_770_000; // 2026-12-20 UTC
        let unpriced_entries = vec![SpendRollupEntry {
            date: "2026-12-19".to_owned(),
            provider: ProviderId::OpenCodeGo,
            model: NonEmptyLabel::new("local-mystery-model")?,
            project: NonEmptyLabel::new("lab")?,
            tokens: TokenCounts {
                input: 10_000,
                output: 1_000,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        }];
        let short_unpriced = build_spend_snapshot(now, 0, 1, &unpriced_entries);
        assert_eq!(short_unpriced.last_7d.total_tokens, 11_000);
        assert!(short_unpriced.has_unpriced_models);
        assert!(short_unpriced.pricing_note.contains("unrecognized models"));
        Ok(())
    }

    #[test]
    fn recent_rate_and_token_split_helpers_respect_boundaries() {
        assert_eq!(super::tokens_per_min_over_recent_window(0), None);
        assert_eq!(super::tokens_per_min_over_recent_window(2), None);
        assert_eq!(super::tokens_per_min_over_recent_window(3), Some(1));
        assert_eq!(super::tokens_per_min_over_recent_window(500), Some(100));
        assert_eq!(super::tokens_per_min_over_recent_window(502), Some(100));
        assert_eq!(super::tokens_per_min_over_recent_window(503), Some(101));
        assert_eq!(
            super::tokens_per_min_over_recent_window(u64::MAX),
            Some(u64::MAX / 5)
        );

        let snap =
            build_spend_snapshot(1_797_770_000, 0, 7, &[]).with_recent_tokens_per_min(Some(0));
        assert_eq!(snap.recent_tokens_per_min, None);
        let active = snap.with_recent_tokens_per_min(Some(14_200));
        assert_eq!(active.recent_tokens_per_min, Some(14_200));

        let no_reason = TokenCounts {
            input: 1_420_000,
            output: 310_000,
            cache_read: 16_200_000,
            cache_write: 420_000,
            reasoning: 0,
        };
        assert_eq!(
            super::format_token_split(no_reason),
            "in 1.4M · out 310K · cache read 16.2M · cache write 420K"
        );
        let with_reason = TokenCounts {
            reasoning: 80_000,
            ..no_reason
        };
        assert_eq!(
            super::format_token_split(with_reason),
            "in 1.4M · out 310K · cache read 16.2M · cache write 420K · reasoning 80.0K"
        );
        assert_eq!(super::format_tokens_per_min(14_200), "14.2K tok/min");
    }

    #[test]
    fn opencode_pricing_note_discloses_mixed_provider_scope_only_when_present()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_770_000;
        let claude_only = vec![SpendRollupEntry {
            date: "2026-12-20".to_owned(),
            provider: ProviderId::ClaudePro,
            model: NonEmptyLabel::new("claude-sonnet-4-6")?,
            project: NonEmptyLabel::new("pace")?,
            tokens: TokenCounts {
                input: 1_000,
                output: 100,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        }];
        let snap_without = build_spend_snapshot(now, 0, 7, &claude_only);
        assert!(
            !snap_without
                .pricing_note
                .contains("configured OpenCode providers")
        );

        let mut with_opencode = claude_only;
        with_opencode.push(SpendRollupEntry {
            date: "2026-12-20".to_owned(),
            provider: ProviderId::OpenCodeGo,
            model: NonEmptyLabel::new("claude-sonnet-4-6")?,
            project: NonEmptyLabel::new("pace")?,
            tokens: TokenCounts {
                input: 500,
                output: 50,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        });
        let snap_with = build_spend_snapshot(now, 0, 7, &with_opencode);
        assert!(
            snap_with
                .pricing_note
                .contains("OpenCode totals cover all configured OpenCode providers")
        );
        Ok(())
    }

    #[test]
    fn bedrock_region_prefixed_claude_models_are_priced_and_custom_tags_stay_unpriced()
    -> Result<(), Box<dyn std::error::Error>> {
        let cases: &[(&str, u64, u64, u64)] = &[
            (
                "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
                3_000_000,
                15_000_000,
                300_000,
            ),
            (
                "eu.anthropic.claude-opus-4-6-v1",
                5_000_000,
                25_000_000,
                500_000,
            ),
            (
                "ap.anthropic.claude-haiku-4-5-20251001-v1:0",
                1_000_000,
                5_000_000,
                100_000,
            ),
            (
                "apac.anthropic.claude-sonnet-4-20250514-v1:0",
                3_000_000,
                15_000_000,
                300_000,
            ),
            (
                "global.anthropic.claude-opus-4-5-20251101-v1:0",
                5_000_000,
                25_000_000,
                500_000,
            ),
            (
                "us-gov.anthropic.claude-3-7-sonnet-20250219-v1:0",
                3_000_000,
                15_000_000,
                300_000,
            ),
            (
                "arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-sonnet-4-5-20250929-v1:0",
                3_000_000,
                15_000_000,
                300_000,
            ),
            ("claude-sonnet-4-5@20250929", 3_000_000, 15_000_000, 300_000),
        ];
        assert_pricing_cases(cases)?;
        assert!(lookup_model_pricing("claude-sonnet-4-5@20240229").is_some());
        assert!(lookup_model_pricing("us.anthropic.claude-sonnet-4-local-gguf").is_none());
        assert!(lookup_model_pricing("us.anthropic.claude-sonnet-4-5@custom").is_none());
        assert!(lookup_model_pricing("local.anthropic.claude-sonnet-4-5").is_none());
        assert!(lookup_model_pricing("staging.anthropic.claude-opus-4-6").is_none());
        assert!(lookup_model_pricing("claude-sonnet-4-5@1").is_none());
        assert!(lookup_model_pricing("claude-sonnet-4-5@20259999").is_none());
        assert!(lookup_model_pricing("claude-sonnet-4-5@20250231").is_none());
        assert!(lookup_model_pricing("claude-sonnet-4-5@20260229").is_none());
        assert!(lookup_model_pricing("claude-sonnet-4-5@20250431").is_none());
        Ok(())
    }

    #[test]
    fn spend_breakdowns_preserve_all_rows_past_twelve_and_conserve_totals()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_770_000;
        let mut entries = Vec::new();
        for idx in 1..=16_u64 {
            entries.push(SpendRollupEntry {
                date: "2026-12-20".to_owned(),
                provider: ProviderId::ClaudePro,
                model: NonEmptyLabel::new(format!("custom-model-{idx:02}"))?,
                project: NonEmptyLabel::new(format!("proj-{idx:02}"))?,
                tokens: TokenCounts {
                    input: idx * 1_000,
                    output: 500,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                },
                cache_write_1h_tokens: 0,
                reported_cost_microusd: None,
                reported_cost_exact: None,
                estimated_date: false,
            });
        }
        let snap = build_spend_snapshot(now, 0, 30, &entries);
        assert_eq!(snap.by_model.len(), 16);
        assert_eq!(snap.by_project.len(), 16);
        let model_sum: u64 = snap.by_model.iter().map(|m| m.total_tokens).sum();
        let proj_sum: u64 = snap.by_project.iter().map(|p| p.total_tokens).sum();
        assert_eq!(model_sum, snap.period.total_tokens);
        assert_eq!(proj_sum, snap.period.total_tokens);
        Ok(())
    }
}
