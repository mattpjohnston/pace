import type {
  AllowanceHistoryPoint,
  BottleneckSummary,
  CreditBalanceEntry,
  DashboardSnapshot,
  MenuBarLayoutRule,
  MenuBarPredicate,
  MenuBarToken,
  PaceStatus,
  ProviderId,
  ProviderSnapshot,
  QuotaWindow,
  RefreshAttempt,
  SourceHealth,
  TokenCounts,
  WindowKind,
} from "../generated";

/** Short display name for a built-in or custom provider identifier. */
export function providerShortName(id: ProviderId): string {
  switch (id) {
    case "google_ultra":
      return "Gemini";
    case "chat_gpt_plus":
      return "Codex";
    case "claude_pro":
      return "Claude";
    case "open_code_go":
      return "OpenCode";
    case "grok_ultra":
      return "Grok";
    case "git_hub_copilot":
      return "Copilot";
    case "openrouter":
      return "OpenRouter";
    case "kimi":
      return "Kimi";
    case "deepseek":
      return "DeepSeek";
    case "cursor":
      return "Cursor";
    case "aider":
      return "Aider";
    default:
      return id.startsWith("custom:") ? id.slice("custom:".length) : id;
  }
}

/** Mirrors `pace_core::Ratio::clamped` parts-per-million conversion (`0..=1_000_000`). */
export function ratioToPpm(value: number): number {
  if (!Number.isFinite(value) || value <= 0) {
    return 0;
  }
  if (value >= 1) {
    return 1_000_000;
  }
  return Math.min(999_999, Math.max(1, Math.floor(value * 1_000_000 + 0.5)));
}

/** Mirrors `pace_core::Ratio::percent_rounded` (`0..=100`, capping `< 1.0` at `99`). */
export function ratioToPercentRounded(value: number): number {
  const ppm = ratioToPpm(value);
  if (ppm >= 1_000_000) {
    return 100;
  }
  return Math.min(99, Math.floor((ppm + 5_000) / 10_000));
}

export function formatDurationCompact(totalSecs: number): string {
  if (totalSecs < 60) {
    return "<1m";
  }
  const days = Math.floor(totalSecs / 86_400);
  if (days >= 100) {
    return `${days}d`;
  }
  const hours = Math.floor((totalSecs % 86_400) / 3_600);
  const mins = Math.floor((totalSecs % 3_600) / 60);

  if (days > 0) {
    return `${days}d ${hours}h`;
  }
  if (hours > 0) {
    return `${hours}h ${String(mins).padStart(2, "0")}m`;
  }
  return `${mins}m`;
}

export function formatDurationOpt(totalSecs: number | null): string {
  if (totalSecs === null) {
    return "—";
  }
  return formatDurationCompact(totalSecs);
}

function defaultWindowDurationSecs(kind: WindowKind): number {
  switch (kind) {
    case "rolling_5h":
      return 18_000;
    case "weekly_7d":
      return 604_800;
    case "monthly":
    case "balance":
      return 2_592_000;
    case "daily_api":
      return 86_400;
  }
}

function formatWindowDurationShort(secs: number): string {
  if (secs % 86_400 === 0) {
    return `${secs / 86_400}d`;
  }
  if (secs % 3_600 === 0) {
    return `${secs / 3_600}h`;
  }
  if (secs < 3_600 && secs % 60 === 0) {
    return `${secs / 60}m`;
  }
  if (secs < 86_400 && secs % 60 === 0) {
    return `${Math.floor(secs / 3_600)}h${Math.floor((secs % 3_600) / 60)}m`;
  }
  if (secs >= 86_400 && secs % 3_600 === 0) {
    return `${Math.floor(secs / 86_400)}d${Math.floor((secs % 86_400) / 3_600)}h`;
  }
  if (secs < 60) {
    return `${secs}s`;
  }
  if (secs < 3_600) {
    return `${Math.floor(secs / 60)}m${secs % 60}s`;
  }
  if (secs < 86_400) {
    return `${Math.floor(secs / 3_600)}h${Math.floor((secs % 3_600) / 60)}m`;
  }
  return `${Math.floor(secs / 86_400)}d${Math.floor((secs % 86_400) / 3_600)}h`;
}

export function formatWindowLabel(
  kind: WindowKind,
  poolLabel: string | null,
  windowSecs?: number | null,
): string {
  if (kind === "balance") {
    return poolLabel ?? "Balance";
  }
  const base =
    windowSecs !== undefined &&
    windowSecs !== null &&
    windowSecs > 0 &&
    windowSecs !== defaultWindowDurationSecs(kind)
      ? formatWindowDurationShort(windowSecs)
      : (() => {
          switch (kind) {
            case "rolling_5h":
              return "5h";
            case "weekly_7d":
              return "7d";
            case "monthly":
              return "30d";
            case "daily_api":
              return "Day";
          }
        })();
  return poolLabel ? `${base}·${poolLabel}` : base;
}

/** Formats a monetary credit balance preserving sign and sub-cent precision. */
export function formatCurrencyBalance(currency: string, amount: number): string {
  const sign = amount < 0 ? "-" : "";
  const abs = Math.abs(amount);
  if (abs > 0 && abs < 0.0001) {
    if (currency === "USD") {
      return `${sign}<$0.0001 USD`;
    }
    if (currency === "CNY") {
      return `${sign}<¥0.0001 CNY`;
    }
    return `${sign}<${currency} 0.0001`;
  }
  const formatted = (() => {
    if (Number.isFinite(abs) && abs < 1e13) {
      if (abs >= 0.0001 && abs < 0.01) {
        const units = Math.floor(abs * 10_000 + 0.5);
        return `${Math.floor(units / 10_000)}.${String(units % 10_000).padStart(4, "0")}`;
      }
      const units = Math.floor(abs * 100 + 0.5);
      return `${Math.floor(units / 100)}.${String(units % 100).padStart(2, "0")}`;
    }
    const decimals = abs >= 0.0001 && abs < 0.01 ? 4 : 2;
    return abs.toFixed(decimals);
  })();
  if (currency === "USD") {
    return `${sign}$${formatted} USD`;
  }
  if (currency === "CNY") {
    return `${sign}¥${formatted} CNY`;
  }
  return `${sign}${currency} ${formatted}`;
}

/** Formats a single `CreditBalanceEntry` without fabricating percentage denominators. */
export function formatCreditBalance(entry: CreditBalanceEntry): string {
  if (entry.remaining !== null && entry.remaining !== undefined) {
    const base = formatCurrencyBalance(entry.currency, entry.remaining);
    const cash = entry.cash_balance;
    const voucher = entry.voucher_balance;
    const breakdown =
      cash !== null && cash !== undefined && voucher !== null && voucher !== undefined
        ? ` (cash ${formatCurrencyBalance(entry.currency, cash)}, voucher ${formatCurrencyBalance(entry.currency, voucher)})`
        : "";
    const note = entry.note ? ` · ${entry.note}` : "";
    return `${base} remaining${breakdown}${note}`;
  }
  return entry.note ?? `${entry.currency} connected`;
}

export function providerSupportsLocalBudget(id: ProviderId): boolean {
  return id !== "openrouter" && id !== "deepseek" && !id.startsWith("custom:");
}

export function isLocalBudgetWindow(providerId: ProviderId, window: QuotaWindow | null): boolean {
  return providerSupportsLocalBudget(providerId) && window?.is_local_budget === true;
}

export function effectiveWindowSourceHealth(
  providerId: ProviderId,
  sourceHealth: SourceHealth,
  window: QuotaWindow | null,
): SourceHealth {
  if (isLocalBudgetWindow(providerId, window)) {
    if (sourceHealth === "snapshot_cache" && window?.local_budget_live !== true) {
      return "snapshot_cache";
    }
    return "live_local";
  }
  return sourceHealth;
}

export function formatPaceVerdict(
  pace: PaceStatus,
  usedRatio?: number,
  hasKnownReset = false,
): string {
  switch (pace.kind) {
    case "on_pace": {
      const headroomPct = ratioToPercentRounded(pace.headroom);
      return headroomPct >= 1 ? `on pace (+${headroomPct}%)` : "on pace";
    }
    case "early_burst":
      return "early burst";
    case "burning_hot":
      return pace.projected_exhaustion_secs === null || pace.projected_exhaustion_secs === undefined
        ? "burst at reset"
        : `out in ~${formatDurationCompact(pace.projected_exhaustion_secs)}`;
    case "exhausted":
      return "exhausted";
    case "unknown":
      if (usedRatio !== undefined && usedRatio <= 0) {
        return "idle";
      }
      return hasKnownReset ? "pace unknown" : "reset unknown";
  }
}

export function formatSustainableBurnRate(
  window: QuotaWindow,
  resetsInSecs: number | null,
): string | null {
  if (
    window.kind === "balance" ||
    window.elapsed === null ||
    window.pace.kind === "unknown" ||
    window.pace.kind === "exhausted" ||
    resetsInSecs === null ||
    resetsInSecs <= 0
  ) {
    return null;
  }
  const usedPpm = ratioToPpm(window.used);
  if (usedPpm >= 1_000_000) {
    return null;
  }
  const isPerDay = window.window_secs >= 2 * 86_400 && resetsInSecs >= 86_400;
  const unitSecs = isPerDay ? 86_400 : 3_600;
  if (resetsInSecs < unitSecs) {
    return null;
  }
  const suffix = isPerDay ? "/d" : "/hr";
  const remainingPpm = 1_000_000 - usedPpm;
  const ppmPerUnit = Math.floor((remainingPpm * unitSecs) / resetsInSecs);
  const tenths = Math.floor(ppmPerUnit / 1_000);
  if (tenths === 0) {
    return `<0.1%${suffix}`;
  }
  if (tenths >= 100 || tenths % 10 === 0) {
    return `${Math.floor(tenths / 10)}%${suffix}`;
  }
  return `${Math.floor(tenths / 10)}.${tenths % 10}%${suffix}`;
}

export function formatFreshness(capturedAtUnix: number, nowUnix: number): string {
  const age = Math.max(0, nowUnix - capturedAtUnix);
  if (age < 15) {
    return "now";
  }
  if (age < 60) {
    return `${age}s ago`;
  }
  return `${formatDurationCompact(age)} ago`;
}

/** Mirrors `pace_tui::format_tokens_compact` (`850`, `18.4K`, `420K`, `12.6M`, `1.4B`). */
export function formatTokensCompact(tokens: number): string {
  if (!Number.isFinite(tokens) || tokens <= 0) {
    return "0";
  }
  const n = Math.floor(tokens);
  if (n < 1_000) {
    return String(n);
  }
  if (n < 99_950) {
    const tenths = Math.floor((n + 50) / 100);
    return `${Math.floor(tenths / 10)}.${tenths % 10}K`;
  }
  if (n < 999_500) {
    return `${Math.floor((n + 500) / 1_000)}K`;
  }
  if (n < 99_950_000) {
    const tenths = Math.floor((n + 50_000) / 100_000);
    return `${Math.floor(tenths / 10)}.${tenths % 10}M`;
  }
  if (n < 999_500_000) {
    return `${Math.floor((n + 500_000) / 1_000_000)}M`;
  }
  const tenths = Math.floor((n + 50_000_000) / 100_000_000);
  return `${Math.floor(tenths / 10)}.${tenths % 10}B`;
}

/** Mirrors `pace_core::format_tokens_per_min` (`14.2K tok/min`). */
export function formatTokensPerMin(rate: number): string {
  return `${formatTokensCompact(rate)} tok/min`;
}

export interface TokenSplitSegment {
  label: string;
  value: string;
}

/** Builds ordered token category split items (`In`, `Out`, `Cache read`, `Cache write`, + `Reasoning` when > 0). */
export function buildTokenSplitSegments(tokens: TokenCounts): ReadonlyArray<TokenSplitSegment> {
  const segments: TokenSplitSegment[] = [
    { label: "In", value: formatTokensCompact(tokens.input) },
    { label: "Out", value: formatTokensCompact(tokens.output) },
    { label: "Cache read", value: formatTokensCompact(tokens.cache_read) },
    { label: "Cache write", value: formatTokensCompact(tokens.cache_write) },
  ];
  if (tokens.reasoning > 0) {
    segments.push({ label: "Reasoning", value: formatTokensCompact(tokens.reasoning) });
  }
  return segments;
}

/** Mirrors `pace_tui::format_usd_compact` (`$0.00`, `<$0.01`, `$14.20`, `$1,240`). */
export function formatUsdCompact(usd: number): string {
  if (!Number.isFinite(usd) || usd <= 0) {
    return "$0.00";
  }
  if (usd < 0.005) {
    return "<$0.01";
  }
  if (usd < 1_000) {
    const micro = Math.round(usd * 1_000_000);
    const cents = Math.floor((micro + 5_000) / 10_000);
    if (cents < 100_000) {
      return `$${Math.floor(cents / 100)}.${String(cents % 100).padStart(2, "0")}`;
    }
  }
  const whole = Math.round(usd);
  return `$${String(whole).replace(/\B(?=(\d{3})+(?!\d))/g, ",")}`;
}

/**
 * Formats an API-equivalent USD reading honestly with an explicit `est.` label when priced,
 * `unpriced` / `Unpriced` for unpriced-only buckets, and `est. $X.XX+` for mixed buckets.
 */
export function formatSpendEstimate(
  costUsd: number,
  totalTokens: number,
  hasUnpriced: boolean,
  capitalize = false,
): { text: string; spoken: string; hasPartialQualification: boolean } {
  if (!hasUnpriced) {
    const formatted = formatUsdCompact(costUsd);
    return {
      text: `est. ${formatted}`,
      spoken: `API-equivalent estimate ${formatted}`,
      hasPartialQualification: false,
    };
  }
  if (costUsd <= 0 && totalTokens > 0) {
    return {
      text: capitalize ? "Unpriced" : "unpriced",
      spoken: "unpriced",
      hasPartialQualification: false,
    };
  }
  if (costUsd > 0) {
    const formatted = formatUsdCompact(costUsd);
    return {
      text: `est. ${formatted}+`,
      spoken: `API-equivalent estimate ${formatted} plus unpriced models`,
      hasPartialQualification: true,
    };
  }
  const formatted = formatUsdCompact(0);
  return {
    text: `est. ${formatted}`,
    spoken: `API-equivalent estimate ${formatted}`,
    hasPartialQualification: false,
  };
}

const SHORT_MONTHS = [
  "Jan",
  "Feb",
  "Mar",
  "Apr",
  "May",
  "Jun",
  "Jul",
  "Aug",
  "Sep",
  "Oct",
  "Nov",
  "Dec",
] as const;

/** Formats `YYYY-MM-DD` to `Dec 20` without local timezone shifting. */
export function formatSpendDateShort(ymd: string): string {
  const parts = ymd.split("-");
  if (parts.length !== 3) {
    return ymd;
  }
  const monthIdx = Number.parseInt(parts[1] ?? "", 10) - 1;
  const day = Number.parseInt(parts[2] ?? "", 10);
  const month = SHORT_MONTHS[monthIdx];
  if (!month || !Number.isFinite(day)) {
    return ymd;
  }
  return `${month} ${day}`;
}

const STALE_OBSERVATION_SECS = 600;

export function formatObservedAge(
  observedAtUnix: number | null,
  capturedAtUnix: number,
  nowUnix: number,
): string {
  const ts = observedAtUnix ?? capturedAtUnix;
  return formatFreshness(ts, nowUnix);
}

const HISTORY_WEEKDAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"] as const;

function resolveLocalUtcOffsetSecs(unixSecs: number, utcOffsetSecs?: number): number {
  if (utcOffsetSecs !== undefined && Number.isFinite(utcOffsetSecs)) {
    return utcOffsetSecs;
  }
  return -new Date(unixSecs * 1_000).getTimezoneOffset() * 60;
}

/** Formats a history sample timestamp as `HH:MM`, `Day HH:MM`, or `Dec 21 09:00` when `includeDate` is true. */
export function formatHistoryTimestamp(
  observedAtUnix: number,
  referenceNowUnix: number,
  utcOffsetSecs?: number,
  includeDate?: boolean,
): string {
  const offset = resolveLocalUtcOffsetSecs(observedAtUnix, utcOffsetSecs);
  const shifted = observedAtUnix + offset;
  const refOffset = resolveLocalUtcOffsetSecs(referenceNowUnix, utcOffsetSecs);
  const refShifted = referenceNowUnix + refOffset;
  const obsDay = Math.floor(shifted / 86_400);
  const refDay = Math.floor(refShifted / 86_400);
  const secOfDay = ((shifted % 86_400) + 86_400) % 86_400;
  const hour = Math.floor(secOfDay / 3_600);
  const minute = Math.floor((secOfDay % 3_600) / 60);
  const hhmm = `${String(hour).padStart(2, "0")}:${String(minute).padStart(2, "0")}`;
  if (includeDate) {
    const obsDate = new Date(shifted * 1_000);
    const refDate = new Date(refShifted * 1_000);
    const month = SHORT_MONTHS[obsDate.getUTCMonth()] ?? "Jan";
    const day = obsDate.getUTCDate();
    if (obsDate.getUTCFullYear() !== refDate.getUTCFullYear()) {
      return `${month} ${day} ${obsDate.getUTCFullYear()} ${hhmm}`;
    }
    return `${month} ${day} ${hhmm}`;
  }
  if (obsDay !== refDay) {
    const wdIdx = (((obsDay + 4) % 7) + 7) % 7;
    return `${HISTORY_WEEKDAYS[wdIdx] ?? "Sun"} ${hhmm}`;
  }
  return hhmm;
}

/** Returns true when a comparison span or endpoint sits >= 7 local calendar days apart. */
export function spanRequiresHistoryDate(
  minTs: number,
  maxTs: number,
  referenceNowUnix: number,
  utcOffsetSecs?: number,
): boolean {
  const dayOf = (ts: number) =>
    Math.floor((ts + resolveLocalUtcOffsetSecs(ts, utcOffsetSecs)) / 86_400);
  const minDay = dayOf(minTs);
  const maxDay = dayOf(maxTs);
  const refDay = dayOf(referenceNowUnix);
  return maxDay - minDay >= 7 || Math.abs(minDay - refDay) >= 7 || Math.abs(maxDay - refDay) >= 7;
}

/** Returns true when a timestamped allowance history ring has >= 2 points with change, reset, or gap markers. */
export function hasUsableAllowanceHistory(
  points: readonly AllowanceHistoryPoint[] | null | undefined,
): boolean {
  if (!points || points.length < 2) {
    return false;
  }
  return points.some(
    (pt, idx) =>
      idx > 0 &&
      (pt.used_percent !== points[idx - 1]?.used_percent || pt.reset_boundary || pt.offline_gap),
  );
}

/** Formats the concise visible scrub readout for a timestamped allowance history sample. */
export function formatHistoryReadout(
  points: readonly AllowanceHistoryPoint[],
  index: number | null,
  referenceNowUnix: number,
  utcOffsetSecs?: number,
): string {
  const total = points.length;
  if (total === 0) {
    return "No samples";
  }
  const resolvedIdx = index === null ? total - 1 : Math.max(0, Math.min(total - 1, index));
  const pt = points[resolvedIdx];
  if (!pt) {
    return "No samples";
  }
  const ts = formatHistoryTimestamp(pt.observed_at_unix_secs, referenceNowUnix, utcOffsetSecs);
  const pct = Math.min(100, Math.max(0, Math.round(pt.used_percent)));
  const prefix = resolvedIdx >= total - 1 ? "Latest · " : "";
  const marker =
    pt.reset_boundary && pt.offline_gap
      ? " · Reset · Gap"
      : pt.reset_boundary
        ? " · Reset"
        : pt.offline_gap
          ? " · Offline gap"
          : "";
  return `${prefix}${ts} · ${pct}%${marker}`;
}

/** Formats screen-reader `aria-valuetext` for a timestamped allowance history sample. */
export function formatHistoryValueText(
  points: readonly AllowanceHistoryPoint[],
  index: number,
  referenceNowUnix: number,
  utcOffsetSecs?: number,
): string {
  const total = points.length;
  const resolvedIdx = Math.max(0, Math.min(total - 1, index));
  const pt = points[resolvedIdx];
  if (!pt) {
    return "No samples";
  }
  const ts = formatHistoryTimestamp(pt.observed_at_unix_secs, referenceNowUnix, utcOffsetSecs);
  const pct = Math.min(100, Math.max(0, Math.round(pt.used_percent)));
  const parts = [resolvedIdx >= total - 1 ? `Latest, ${ts}` : ts, `${pct}% used`];
  if (pt.reset_boundary) {
    parts.push("reset boundary");
  }
  if (pt.offline_gap) {
    parts.push("after offline gap");
  }
  return parts.join(", ");
}

/** Resolves the index matching a pinned observation timestamp, clamping safely when evicted. */
export function resolveHistoryIndexForTimestamp(
  points: readonly AllowanceHistoryPoint[],
  pinnedTimestamp: number | null,
): number | null {
  if (pinnedTimestamp === null || points.length === 0) {
    return null;
  }
  const exact = points.findIndex((pt) => pt.observed_at_unix_secs === pinnedTimestamp);
  if (exact >= 0) {
    return exact;
  }
  const firstTs = points[0]?.observed_at_unix_secs ?? 0;
  if (pinnedTimestamp < firstTs) {
    return 0;
  }
  const lastTs = points[points.length - 1]?.observed_at_unix_secs ?? 0;
  if (pinnedTimestamp > lastTs) {
    return null;
  }
  for (let i = points.length - 1; i >= 0; i -= 1) {
    if ((points[i]?.observed_at_unix_secs ?? 0) <= pinnedTimestamp) {
      return i;
    }
  }
  return 0;
}

/** Counts reset boundaries and offline gaps across a timestamped history ring. */
export function summarizeHistoryEvents(points: readonly AllowanceHistoryPoint[]): {
  resetCount: number;
  gapCount: number;
  windowKind: WindowKind | null;
} {
  let resetCount = 0;
  let gapCount = 0;
  for (let i = 1; i < points.length; i += 1) {
    const pt = points[i];
    if (pt?.reset_boundary) {
      resetCount += 1;
    }
    if (pt?.offline_gap) {
      gapCount += 1;
    }
  }
  const windowKind = points[points.length - 1]?.window_kind ?? null;
  return { resetCount, gapCount, windowKind };
}

const COMPARISON_WINDOW_KINDS: ReadonlyArray<WindowKind> = [
  "rolling_5h",
  "weekly_7d",
  "monthly",
  "daily_api",
];

/** Mirrors `pace_core::ALLOWANCE_HISTORY_OFFLINE_GAP_SECS` (`> 30m`). */
const ALLOWANCE_HISTORY_OFFLINE_GAP_SECS = 1_800;

export type AllowanceComparisonSeverity = "ok" | "warn" | "crit";

export type AllowanceComparisonStatusMarker =
  | { kind: "burning_hot"; label: string }
  | { kind: "exhausted"; label: string }
  | { kind: "degraded"; label: string };

export interface AllowanceComparisonSeries {
  key: string;
  providerId: ProviderSnapshot["id"];
  displayName: string;
  shortCode: string;
  accountLabel: string | null;
  accountActive: boolean | null;
  poolLabel: string | null;
  planLabel: string;
  windowKind: WindowKind;
  points: AllowanceHistoryPoint[];
  severity: AllowanceComparisonSeverity;
  statusMarkers: AllowanceComparisonStatusMarker[];
  resetCount: number;
  gapCount: number;
  firstTs: number;
  lastTs: number;
}

export interface AllowanceComparisonGroup {
  key: string;
  durationSecs: number;
  windowKind: WindowKind;
  label: string;
  minTs: number;
  maxTs: number;
  timestamps: number[];
  series: AllowanceComparisonSeries[];
}

export type ResolvedComparisonSample =
  | {
      kind: "sample";
      index: number;
      point: AllowanceHistoryPoint;
      exact: boolean;
    }
  | {
      kind: "no_reading";
      reason: "before_first" | "offline_gap" | "after_last" | "empty";
    };

/**
 * Resolves a peer account's observation at a shared comparison timestamp without fabricating
 * intermediate values. Returns `no_reading` before the peer's first sample, strictly inside an
 * offline gap, or more than 30 minutes after the peer's latest sample.
 */
export function resolveComparisonSampleAtTimestamp(
  points: readonly AllowanceHistoryPoint[],
  targetTs: number,
): ResolvedComparisonSample {
  const len = points.length;
  if (len === 0) {
    return { kind: "no_reading", reason: "empty" };
  }
  const first = points[0];
  const last = points[len - 1];
  if (!first || !last) {
    return { kind: "no_reading", reason: "empty" };
  }
  if (targetTs < first.observed_at_unix_secs) {
    return { kind: "no_reading", reason: "before_first" };
  }
  if (targetTs > last.observed_at_unix_secs) {
    if (targetTs - last.observed_at_unix_secs > ALLOWANCE_HISTORY_OFFLINE_GAP_SECS) {
      return { kind: "no_reading", reason: "after_last" };
    }
    return { kind: "sample", index: len - 1, point: last, exact: false };
  }
  for (let i = 0; i < len; i += 1) {
    const cur = points[i];
    if (!cur) continue;
    if (cur.observed_at_unix_secs === targetTs) {
      return { kind: "sample", index: i, point: cur, exact: true };
    }
    if (cur.observed_at_unix_secs > targetTs) {
      const prev = points[i - 1];
      if (!prev) {
        return { kind: "no_reading", reason: "before_first" };
      }
      // Rely on the ring's recorded `offline_gap` marker rather than raw timestamp delta:
      // `AllowanceHistoryRing` coalesces continuous flat plateaus by advancing the last
      // endpoint timestamp, so healthy steady readings can legitimately sit > 30m apart.
      if (cur.offline_gap) {
        return { kind: "no_reading", reason: "offline_gap" };
      }
      const distPrev = targetTs - prev.observed_at_unix_secs;
      const distCur = cur.observed_at_unix_secs - targetTs;
      return distPrev <= distCur
        ? { kind: "sample", index: i - 1, point: prev, exact: false }
        : { kind: "sample", index: i, point: cur, exact: false };
    }
  }
  return { kind: "sample", index: len - 1, point: last, exact: true };
}

function normalizeComparisonPoints(
  points: readonly AllowanceHistoryPoint[],
  windowKind: WindowKind,
): AllowanceHistoryPoint[] {
  const byTs = new Map<number, AllowanceHistoryPoint>();
  for (const pt of points) {
    if (pt.window_kind !== windowKind) {
      continue;
    }
    const clampedPct = Math.min(100, Math.max(0, Math.round(pt.used_percent)));
    byTs.set(pt.observed_at_unix_secs, { ...pt, used_percent: clampedPct });
  }
  return Array.from(byTs.values()).sort(
    (a, b) => a.observed_at_unix_secs - b.observed_at_unix_secs,
  );
}

/** Mirrors `pace_providers::history::select_primary_history_window` (`min_by_key` keeps first on ties). */
function selectPrimaryHistoryWindow(windows: readonly QuotaWindow[]): QuotaWindow | null {
  let best: QuotaWindow | null = null;
  for (const win of windows) {
    if (best === null || win.window_secs < best.window_secs) {
      best = win;
    }
  }
  return best;
}

/** Mirrors `pace_providers::history::history_window_duration_key` (canonicalize monthly to 30d). */
function historyWindowDurationKey(windowKind: WindowKind, windowSecs: number): number {
  return windowKind === "monthly" ? 2_592_000 : windowSecs;
}

function comparisonStatusForProvider(
  provider: ProviderSnapshot,
  windowKind: WindowKind,
  capturedAtUnix: number,
  nowUnix: number,
): {
  severity: AllowanceComparisonSeverity;
  statusMarkers: AllowanceComparisonStatusMarker[];
  poolLabel: string | null;
} {
  const statusMarkers: AllowanceComparisonStatusMarker[] = [];
  let severity: AllowanceComparisonSeverity = "ok";
  let poolLabel: string | null = null;
  if (provider.state.status === "active") {
    const primary = selectPrimaryHistoryWindow(provider.state.windows);
    if (primary && primary.kind === windowKind) {
      poolLabel = primary.pool_label;
      if (primary.pace.kind === "exhausted") {
        severity = "crit";
        statusMarkers.push({ kind: "exhausted", label: "Exhausted" });
      } else if (primary.pace.kind === "burning_hot") {
        severity = "warn";
        statusMarkers.push({ kind: "burning_hot", label: "Burning hot" });
      }
    }
  }
  if (isProviderStaleOrFailing(provider, capturedAtUnix, nowUnix)) {
    const label =
      provider.last_attempt && provider.last_attempt.kind !== "ok"
        ? formatRefreshAttemptShort(provider.last_attempt)
        : "Stale";
    if (severity === "ok") {
      severity = "warn";
    }
    statusMarkers.push({ kind: "degraded", label });
  }
  return { severity, statusMarkers, poolLabel };
}

/**
 * Builds shared-scale comparison groups across connected active accounts sharing the same known
 * `window_kind` and normalized duration (`rolling_5h` / `weekly_7d` / `daily_api` exact
 * `window_secs`, `monthly` normalized to `2_592_000`). Excludes points with unknown `window_kind`,
 * never mixes cadences or durations on one axis, and omits groups with fewer than 2 accounts.
 */
export function buildSharedAllowanceComparison(
  snapshot: DashboardSnapshot,
  nowUnix?: number,
): AllowanceComparisonGroup[] {
  const effectiveNow = nowUnix ?? snapshot.evaluated_at_unix_secs ?? snapshot.captured_at_unix_secs;
  const buckets = new Map<
    string,
    {
      windowKind: WindowKind;
      durationSecs: number;
      series: AllowanceComparisonSeries[];
      seenKeys: Map<string, number>;
    }
  >();

  const pushCandidate = (
    provider: ProviderSnapshot & {
      state: Extract<ProviderSnapshot["state"], { status: "active" }>;
    },
    windowKind: WindowKind,
    durationSecs: number,
  ) => {
    const rawHistory = provider.state.allowance_history;
    if (!rawHistory || rawHistory.length < 2) {
      return;
    }
    const points = normalizeComparisonPoints(rawHistory, windowKind);
    if (points.length < 2) {
      return;
    }
    const first = points[0];
    const last = points[points.length - 1];
    if (!first || !last) {
      return;
    }
    const bucketKey = `${windowKind}:${durationSecs}`;
    let bucket = buckets.get(bucketKey);
    if (!bucket) {
      bucket = { windowKind, durationSecs, series: [], seenKeys: new Map<string, number>() };
      buckets.set(bucketKey, bucket);
    }
    const baseKey = providerInstanceKey(provider);
    const count = (bucket.seenKeys.get(baseKey) ?? 0) + 1;
    bucket.seenKeys.set(baseKey, count);
    const key = count === 1 ? baseKey : `${baseKey}#${count}`;
    const { resetCount, gapCount } = summarizeHistoryEvents(points);
    const { severity, statusMarkers, poolLabel } = comparisonStatusForProvider(
      provider,
      windowKind,
      snapshot.captured_at_unix_secs,
      effectiveNow,
    );
    bucket.series.push({
      key,
      providerId: provider.id,
      displayName: provider.display_name,
      shortCode: provider.short_code,
      accountLabel: provider.account_label ?? null,
      accountActive: provider.account_active ?? null,
      poolLabel,
      planLabel: provider.state.plan_label,
      windowKind,
      points,
      severity,
      statusMarkers,
      resetCount,
      gapCount,
      firstTs: first.observed_at_unix_secs,
      lastTs: last.observed_at_unix_secs,
    });
  };

  for (const provider of snapshot.providers) {
    if (provider.state.status !== "active") {
      continue;
    }
    const rawHistory = provider.state.allowance_history;
    if (!rawHistory || rawHistory.length < 2) {
      continue;
    }
    const activeProvider = provider as ProviderSnapshot & {
      state: Extract<ProviderSnapshot["state"], { status: "active" }>;
    };
    if (activeProvider.state.windows.length > 0) {
      const primary = selectPrimaryHistoryWindow(activeProvider.state.windows);
      if (!primary) {
        continue;
      }
      const durationSecs = historyWindowDurationKey(primary.kind, primary.window_secs);
      pushCandidate(activeProvider, primary.kind, durationSecs);
    } else {
      for (const windowKind of COMPARISON_WINDOW_KINDS) {
        pushCandidate(activeProvider, windowKind, defaultWindowDurationSecs(windowKind));
      }
    }
  }

  const groups: AllowanceComparisonGroup[] = [];
  for (const [key, bucket] of buckets) {
    if (bucket.series.length < 2) {
      continue;
    }
    let minTs = Infinity;
    let maxTs = -Infinity;
    const tsSet = new Set<number>();
    for (const entry of bucket.series) {
      if (entry.firstTs < minTs) {
        minTs = entry.firstTs;
      }
      if (entry.lastTs > maxTs) {
        maxTs = entry.lastTs;
      }
      for (const pt of entry.points) {
        tsSet.add(pt.observed_at_unix_secs);
      }
    }
    const timestamps = Array.from(tsSet).sort((a, b) => a - b);

    groups.push({
      key,
      durationSecs: bucket.durationSecs,
      windowKind: bucket.windowKind,
      label: formatWindowLabel(bucket.windowKind, null, bucket.durationSecs),
      minTs,
      maxTs,
      timestamps,
      series: bucket.series,
    });
  }

  groups.sort((a, b) => {
    if (a.durationSecs !== b.durationSecs) {
      return a.durationSecs - b.durationSecs;
    }
    return (
      COMPARISON_WINDOW_KINDS.indexOf(a.windowKind) - COMPARISON_WINDOW_KINDS.indexOf(b.windowKind)
    );
  });

  return groups;
}

export function isStaleObservation(
  sourceHealth: SourceHealth,
  observedAtUnix: number | null,
  capturedAtUnix: number,
  nowUnix: number,
): boolean {
  if (sourceHealth === "snapshot_cache") {
    return true;
  }
  const ts = observedAtUnix ?? capturedAtUnix;
  return Math.max(0, nowUnix - ts) >= STALE_OBSERVATION_SECS;
}

export function providerOldestObservedAt(
  provider: ProviderSnapshot,
  capturedAtUnix: number,
): number | null {
  if (provider.state.status !== "active") {
    return null;
  }
  let oldest: number | null = null;
  for (const win of provider.state.windows) {
    const ts = win.observed_at_unix_secs ?? capturedAtUnix;
    if (oldest === null || ts < oldest) {
      oldest = ts;
    }
  }
  for (const bal of provider.credit_balances ?? []) {
    const ts = bal.observed_at_unix_secs ?? capturedAtUnix;
    if (oldest === null || ts < oldest) {
      oldest = ts;
    }
  }
  return oldest;
}

export function providerInstanceKey(
  provider: Pick<ProviderSnapshot, "id" | "account_label">,
): string {
  return `${provider.id}::${provider.account_label ?? ""}`;
}

export function isProviderStaleOrFailing(
  provider: ProviderSnapshot,
  capturedAtUnix: number,
  nowUnix: number,
): boolean {
  if (provider.last_attempt && provider.last_attempt.kind !== "ok") {
    return true;
  }
  if (provider.state.status !== "active") {
    return false;
  }
  if (provider.source_health === "snapshot_cache") {
    return true;
  }
  const oldest = providerOldestObservedAt(provider, capturedAtUnix);
  return oldest !== null && Math.max(0, nowUnix - oldest) >= STALE_OBSERVATION_SECS;
}

/** Mirrors `pace_core::provider_freshness_tag` for Layer 0 tray parity. */
export function providerFreshnessTag(
  provider: ProviderSnapshot,
  capturedAtUnix: number,
  refNow: number,
): string | null {
  if (provider.last_attempt && provider.last_attempt.kind !== "ok") {
    return provider.last_attempt.kind.replaceAll("_", "-");
  }
  if (provider.state.status === "active") {
    if (provider.source_health === "snapshot_cache") {
      return "stale";
    }
    const oldest = providerOldestObservedAt(provider, capturedAtUnix);
    if (oldest !== null && Math.max(0, refNow - oldest) >= STALE_OBSERVATION_SECS) {
      return "stale";
    }
  }
  return null;
}

export interface TrayFreshnessSummary {
  bottleneckTag: string | null;
  attentionCount: number;
  otherAttentionCount: number;
  hasNonStaleFailure: boolean;
}

/**
 * Locates the index of the active provider snapshot matching `bottleneck`.
 * Matches `(provider_id, account_label)` first and falls back to `provider_id`
 * only when `bottleneck.account_label` is absent.
 */
export function findBottleneckProviderIndex(
  providers: readonly ProviderSnapshot[],
  bottleneck: Pick<BottleneckSummary, "provider_id" | "account_label">,
): number {
  const targetAccount = bottleneck.account_label ?? null;
  const exact = providers.findIndex(
    (p) =>
      p.state.status === "active" &&
      p.id === bottleneck.provider_id &&
      (p.account_label ?? null) === targetAccount,
  );
  if (exact >= 0) {
    return exact;
  }
  if (targetAccount !== null) {
    return -1;
  }
  return providers.findIndex((p) => p.state.status === "active" && p.id === bottleneck.provider_id);
}

/** Mirrors `pace_core::summarize_snapshot_freshness` without double-counting degraded providers. */
export function summarizeTrayFreshness(
  snapshot: DashboardSnapshot,
  nowUnix?: number,
): TrayFreshnessSummary {
  const refNow = nowUnix ?? snapshot.evaluated_at_unix_secs ?? snapshot.captured_at_unix_secs;
  let attentionCount = 0;
  let hasNonStaleFailure = false;
  let bottleneckTag: string | null = null;
  const bottleneckIdx = snapshot.bottleneck
    ? findBottleneckProviderIndex(snapshot.providers, snapshot.bottleneck)
    : -1;

  for (let idx = 0; idx < snapshot.providers.length; idx += 1) {
    const p = snapshot.providers[idx];
    if (!p || p.state.status === "degraded") {
      continue;
    }
    const tag = providerFreshnessTag(p, snapshot.captured_at_unix_secs, refNow);
    if (tag !== null) {
      attentionCount += 1;
      if (p.last_attempt && p.last_attempt.kind !== "ok" && p.last_attempt.kind !== "stale") {
        hasNonStaleFailure = true;
      }
    }
    if (idx === bottleneckIdx) {
      bottleneckTag = tag;
    }
  }

  if (bottleneckTag === null && snapshot.bottleneck) {
    const bObs = snapshot.bottleneck.observed_at_unix_secs ?? snapshot.captured_at_unix_secs;
    if (
      snapshot.bottleneck.source_health === "snapshot_cache" ||
      Math.max(0, refNow - bObs) >= STALE_OBSERVATION_SECS
    ) {
      bottleneckTag = "stale";
    }
  }

  const otherAttentionCount =
    bottleneckTag !== null ? Math.max(0, attentionCount - 1) : attentionCount;
  return {
    bottleneckTag,
    attentionCount,
    otherAttentionCount,
    hasNonStaleFailure,
  };
}

export function formatRefreshAttemptShort(attempt: RefreshAttempt): string {
  switch (attempt.kind) {
    case "needs_attention":
      return "Session expired";
    case "auth_expired":
      return "Auth expired";
    case "keychain_denied":
      return "Keychain blocked";
    case "rate_limited":
      return "Rate limited";
    case "transient_error":
      return "Refresh failed";
    case "stale":
      return "Stale";
    case "disconnect_incomplete":
      return "Disconnect incomplete";
    case "ok":
      return "Updated";
  }
}

export type SnapshotHealthKind = "exhausted" | "warning" | "healthy" | "neutral";

export interface SnapshotHealthSummary {
  kind: SnapshotHealthKind;
  label: string;
  allKnownOnPace: boolean;
  hasDegraded: boolean;
  footerSummary: string;
  footerTitle: string | null;
  footerDetailSuffix: string | null;
  bottleneck: BottleneckSummary | null;
}

/**
 * Single source of truth for aggregate popover health shared by the header status dot,
 * header bottleneck summary, and footer summary. Validates `snapshot.bottleneck` against
 * active provider windows so stale exceptions cannot contradict live state, uses neutral
 * status for empty/idle/unknown telemetry, green only for confirmed `on_pace` windows,
 * and exception priority `exhausted -> burning_hot / degraded -> healthy -> neutral`.
 */
export function summarizeSnapshotHealth(
  snapshot: DashboardSnapshot | null | undefined,
  nowUnix?: number,
): SnapshotHealthSummary {
  if (!snapshot) {
    return {
      kind: "neutral",
      label: "Loading quota telemetry",
      allKnownOnPace: false,
      hasDegraded: false,
      footerSummary: "No active providers",
      footerTitle: null,
      footerDetailSuffix: null,
      bottleneck: null,
    };
  }

  const effectiveNow = nowUnix ?? snapshot.evaluated_at_unix_secs ?? snapshot.captured_at_unix_secs;
  const active = snapshot.providers.filter((p) => p.state.status === "active");
  const degraded = snapshot.providers.filter((p) => p.state.status === "degraded");
  const hasNonStaleFailure = (p: ProviderSnapshot): boolean =>
    Boolean(p.last_attempt && p.last_attempt.kind !== "ok" && p.last_attempt.kind !== "stale");
  const failedActive = active.filter(hasNonStaleFailure);
  const staleActive = active.filter(
    (p) =>
      !hasNonStaleFailure(p) &&
      isProviderStaleOrFailing(p, snapshot.captured_at_unix_secs, effectiveNow),
  );
  const failedUnconfigured = snapshot.providers.filter(
    (p) => p.state.status === "unconfigured" && hasNonStaleFailure(p),
  );
  const staleUnconfigured = snapshot.providers.filter(
    (p) => p.state.status === "unconfigured" && p.last_attempt?.kind === "stale",
  );
  const staleProviders = [...staleActive, ...staleUnconfigured];
  const failedProviders = [...failedActive, ...failedUnconfigured];
  const staleCount = staleProviders.length;
  const failedCount = failedProviders.length;
  const stalePart = staleCount > 0 ? `${staleCount} stale` : null;
  const failedPart = failedCount > 0 ? `${failedCount} needs attention` : null;
  const attentionProviders = [...staleProviders, ...failedProviders];
  const rawBottleneck = snapshot.bottleneck;
  const bottleneck = (() => {
    if (!rawBottleneck) {
      return null;
    }
    const provIdx = findBottleneckProviderIndex(active, rawBottleneck);
    const prov = provIdx >= 0 ? active[provIdx] : undefined;
    if (!prov || prov.state.status !== "active") {
      return null;
    }
    const matchesWindow = prov.state.windows.some(
      (w) =>
        w.kind === rawBottleneck.window_kind &&
        w.pool_label === rawBottleneck.pool_label &&
        w.pace.kind === rawBottleneck.pace.kind,
    );
    return matchesWindow ? rawBottleneck : null;
  })();

  const exhaustedCount = active.filter(
    (p) => p.state.status === "active" && p.state.windows.some((w) => w.pace.kind === "exhausted"),
  ).length;
  const overPaceCount = active.filter(
    (p) =>
      p.state.status === "active" &&
      p.state.windows.some((w) => w.pace.kind === "exhausted" || w.pace.kind === "burning_hot"),
  ).length;
  const hasExhaustedWindow = exhaustedCount > 0;
  const hasBurningHotWindow = active.some(
    (p) =>
      p.state.status === "active" && p.state.windows.some((w) => w.pace.kind === "burning_hot"),
  );
  const hasFallbackDegraded = snapshot.providers.length === 0 && snapshot.degraded_count > 0;
  const hasDegraded = degraded.length > 0 || hasFallbackDegraded;
  const degradedShortNames = degraded.map((p) => p.short_code).join(", ");
  const degradedDisplayNames = degraded.map((p) => p.display_name).join(", ");
  const degradedPart =
    degraded.length === 1
      ? `Degraded: ${degradedShortNames}`
      : degraded.length >= 2
        ? `${degraded.length} degraded`
        : hasFallbackDegraded
          ? `${snapshot.degraded_count} degraded`
          : null;
  const footerDetailSuffix = degraded.length >= 2 ? `(${degradedDisplayNames})` : null;
  const staleNames = staleProviders.map((p) => p.display_name).join(", ");
  const failedNames = failedProviders.map((p) => p.display_name).join(", ");
  const buildFooterTitle = (summary: string): string | null => {
    const parts: string[] = [];
    if (degraded.length >= 2) {
      parts.push(degradedDisplayNames);
    }
    if (stalePart) {
      parts.push(`${stalePart}: ${staleNames}`);
    }
    if (failedPart) {
      parts.push(`${failedPart}: ${failedNames}`);
    }
    return parts.length > 0 ? `${summary} (${parts.join("; ")})` : null;
  };

  if (hasExhaustedWindow) {
    const footerSummary = degradedPart
      ? `${exhaustedCount} exhausted · ${degradedPart}`
      : `${active.length} active · ${overPaceCount} over pace`;
    return {
      kind: "exhausted",
      label: hasDegraded ? "Quota exhausted and provider degraded" : "Quota exhausted",
      allKnownOnPace: false,
      hasDegraded,
      footerSummary,
      footerTitle: buildFooterTitle(footerSummary),
      footerDetailSuffix,
      bottleneck,
    };
  }

  if (hasBurningHotWindow || hasDegraded) {
    const label =
      hasBurningHotWindow && hasDegraded
        ? "Ahead of pace and provider degraded"
        : hasBurningHotWindow
          ? "Ahead of pace"
          : "Provider degraded";
    let footerSummary: string;
    if (degradedPart) {
      if (overPaceCount > 0) {
        footerSummary = `${active.length} active · ${overPaceCount} over pace · ${degradedPart}`;
      } else {
        footerSummary =
          active.length > 0 ? `${active.length} active · ${degradedPart}` : degradedPart;
      }
    } else {
      footerSummary = `${active.length} active · ${overPaceCount} over pace`;
    }
    return {
      kind: "warning",
      label,
      allKnownOnPace: false,
      hasDegraded,
      footerSummary,
      footerTitle: buildFooterTitle(footerSummary),
      footerDetailSuffix,
      bottleneck,
    };
  }

  const allKnownOnPace =
    active.length > 0 &&
    attentionProviders.length === 0 &&
    active.every(
      (p) =>
        p.state.status === "active" &&
        p.state.windows.length > 0 &&
        p.state.windows.every((w) => w.pace.kind === "on_pace"),
    );

  if (attentionProviders.length > 0) {
    const allNames = attentionProviders.map((p) => p.display_name).join(", ");
    const parts: string[] = [];
    if (active.length > 0) {
      parts.push(`${active.length} active`);
    }
    if (stalePart) {
      parts.push(stalePart);
    }
    if (failedPart) {
      parts.push(stalePart ? `${failedCount} attention` : failedPart);
    }
    const footerSummary = parts.join(" · ");
    return {
      kind: "warning",
      label: "Telemetry stale or refresh needs attention",
      allKnownOnPace: false,
      hasDegraded: false,
      footerSummary,
      footerTitle: `${footerSummary} (${allNames})`,
      footerDetailSuffix: `(${allNames})`,
      bottleneck,
    };
  }

  if (allKnownOnPace) {
    return {
      kind: "healthy",
      label: "All active quotas on pace",
      allKnownOnPace: true,
      hasDegraded: false,
      footerSummary: `${active.length} active · all on pace`,
      footerTitle: null,
      footerDetailSuffix: null,
      bottleneck,
    };
  }

  return {
    kind: "neutral",
    label: active.length === 0 ? "No active providers" : "Pace unknown or idle",
    allKnownOnPace: false,
    hasDegraded: false,
    footerSummary: active.length === 0 ? "No active providers" : `${active.length} active`,
    footerTitle: null,
    footerDetailSuffix: null,
    bottleneck,
  };
}

export interface MenuBarEvalInput {
  used_percent: number;
  pace: PaceStatus;
  resets_in_secs: number | null;
  resets_at_unix_secs: number | null;
  ref_now_unix_secs: number;
  utc_offset_secs: number;
  sparkline_samples: readonly number[];
  degraded_count: number;
  bottleneck_stale: boolean;
  other_attention: number;
}

const MENU_BAR_MAX_RULES = 8;
const MENU_BAR_WEEKDAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"] as const;
const MENU_BAR_SPARK_CHARS = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"] as const;

/** Derives remaining seconds until reset from `resets_in_secs` or an absolute `resets_at_unix_secs` anchor. */
export function effectiveResetsInSecs(
  resetsInSecs: number | null,
  resetsAtUnixSecs: number | null | undefined,
  refNow: number,
): number | null {
  if (resetsInSecs !== null) {
    return resetsInSecs;
  }
  if (resetsAtUnixSecs !== null && resetsAtUnixSecs !== undefined && resetsAtUnixSecs > refNow) {
    return resetsAtUnixSecs - refNow;
  }
  return null;
}

function evaluateMenuBarPredicate(input: MenuBarEvalInput, predicate: MenuBarPredicate): boolean {
  switch (predicate.kind) {
    case "always":
      return true;
    case "when_pace_at_least":
      if (input.pace.kind === "exhausted") {
        return true;
      }
      if (input.pace.kind === "burning_hot") {
        return predicate.min_severity === "burning_hot";
      }
      return false;
    case "when_used_at_least": {
      const threshold = Math.max(0, Math.min(100, Math.round(predicate.min_used_percent)));
      return input.used_percent >= threshold;
    }
    case "when_reset_within_secs": {
      const rem = effectiveResetsInSecs(
        input.resets_in_secs,
        input.resets_at_unix_secs,
        input.ref_now_unix_secs,
      );
      return rem !== null && rem <= predicate.max_secs;
    }
  }
}

function renderMenuBarPaceMarker(pace: PaceStatus): string {
  switch (pace.kind) {
    case "burning_hot":
      return " ▲";
    case "exhausted":
      return " ×";
    case "unknown":
      return " ?";
    case "on_pace":
    case "early_burst":
      return "";
  }
}

function renderMenuBarResetAbsolute(input: MenuBarEvalInput): string | null {
  const resetTs =
    input.resets_at_unix_secs ??
    (input.resets_in_secs !== null ? input.ref_now_unix_secs + input.resets_in_secs : null);
  if (resetTs === null) {
    return null;
  }
  const awaySecs = Math.max(0, resetTs - input.ref_now_unix_secs);
  const shifted = resetTs + input.utc_offset_secs;
  const days = Math.floor(shifted / 86_400);
  const secOfDay = ((shifted % 86_400) + 86_400) % 86_400;
  const hour = Math.floor(secOfDay / 3_600);
  const minute = Math.floor((secOfDay % 3_600) / 60);
  const hhmm = `${String(hour).padStart(2, "0")}:${String(minute).padStart(2, "0")}`;
  if (awaySecs > 86_400) {
    const wdIdx = (((days + 4) % 7) + 7) % 7;
    const wd = MENU_BAR_WEEKDAYS[wdIdx] ?? "Sun";
    return `${wd} ${hhmm}`;
  }
  return hhmm;
}

function renderMenuBarSparkline(samples: readonly number[]): string | null {
  if (samples.length === 0) {
    return null;
  }
  const tail = samples.slice(-8).map((v) => (Number.isFinite(v) && v > 0 ? Math.floor(v) : 0));
  let maxVal = 0;
  for (const v of tail) {
    if (v > maxVal) {
      maxVal = v;
    }
  }
  if (maxVal === 0) {
    return (MENU_BAR_SPARK_CHARS[0] ?? "▁").repeat(tail.length);
  }
  const half = Math.floor(maxVal / 2);
  let out = "";
  for (const v of tail) {
    const idx = Math.min(7, Math.floor((v * 7 + half) / maxVal));
    out += MENU_BAR_SPARK_CHARS[idx] ?? "█";
  }
  return out;
}

function renderMenuBarToken(input: MenuBarEvalInput, token: MenuBarToken): string | null {
  switch (token) {
    case "pace":
      return `${input.used_percent}%${renderMenuBarPaceMarker(input.pace)}`;
    case "resetCountdown": {
      const rem = effectiveResetsInSecs(
        input.resets_in_secs,
        input.resets_at_unix_secs,
        input.ref_now_unix_secs,
      );
      return rem !== null ? formatDurationCompact(rem) : null;
    }
    case "resetAbsolute":
      return renderMenuBarResetAbsolute(input);
    case "tokensSparkline":
      return renderMenuBarSparkline(input.sparkline_samples);
  }
}

/** Mirrors `pace_core::render_menu_bar_rules` for live Settings preview parity. */
export function renderMenuBarRules(
  input: MenuBarEvalInput,
  rules: readonly MenuBarLayoutRule[],
): string {
  const seen = new Set<MenuBarToken>();
  const segments: string[] = [];

  for (const rule of rules.slice(0, MENU_BAR_MAX_RULES)) {
    if (seen.has(rule.token)) {
      continue;
    }
    if (!evaluateMenuBarPredicate(input, rule.when)) {
      continue;
    }
    const rendered = renderMenuBarToken(input, rule.token);
    if (rendered && rendered.length > 0) {
      seen.add(rule.token);
      segments.push(rendered);
    }
  }

  let out = segments.join(" · ");
  const anomalies: string[] = [];
  if (input.bottleneck_stale) {
    anomalies.push("~");
  }
  if (input.degraded_count > 0) {
    anomalies.push(`!${input.degraded_count}`);
  }
  if (input.other_attention > 0) {
    anomalies.push(`~${input.other_attention}`);
  }
  if (anomalies.length > 0) {
    out = out ? `${out} ${anomalies.join(" ")}` : anomalies.join(" ");
  }
  return out;
}
