import { createEffect, createMemo, createSignal, For, onCleanup, Show } from "solid-js";
import type {
  AllowanceHistoryPoint,
  CreditBalanceEntry,
  DashboardSnapshot,
  ProviderId,
  ProviderSnapshot,
  ProviderSpendSummary,
  QuotaWindow,
  RefreshAttempt,
  ResetTokensSummary,
  SetupStatus,
  SourceHealth,
  SpendSnapshot,
  WebConnectorStatus,
} from "../generated";
import type { FocusWarningTarget, PopoverLayout, SettingsTab, UiAppearance } from "../lib/bridge";
import {
  effectiveResetsInSecs,
  effectiveWindowSourceHealth,
  formatCreditBalance,
  formatCurrencyBalance,
  formatDurationCompact,
  formatHistoryReadout,
  formatHistoryTimestamp,
  formatObservedAge,
  formatRefreshAttemptShort,
  formatSpendEstimate,
  formatTokensCompact,
  formatWindowLabel,
  hasUsableAllowanceHistory,
  isProviderStaleOrFailing,
  isStaleObservation,
  providerInstanceKey,
  providerOldestObservedAt,
  ratioToPercentRounded,
  ratioToPpm,
  resolveHistoryIndexForTimestamp,
  summarizeHistoryEvents,
  summarizeSnapshotHealth,
} from "../lib/format";
import { BulletBar } from "./BulletBar";
import { BurnScrubber, type BurnSeverity } from "./BurnScrubber";
import { ProviderGlyph } from "./Icons";

export interface PopoverViewProps {
  snapshot: DashboardSnapshot;
  spendSnapshot?: SpendSnapshot | null;
  uiAppearance: UiAppearance;
  refreshing?: boolean;
  nowUnix?: number;
  focusTarget?: FocusWarningTarget | null;
  focusNonce?: number;
  setupStatus?: SetupStatus | null;
  setupBusy?: boolean;
  setupMessage?: string | null;
  onToggleLaunchAtLogin?: () => void;
  onInstallCli?: () => void;
  onConnectWebProvider?: (provider: ProviderId) => void;
  onRefreshWebProvider?: (provider: ProviderId) => void;
  onExpandedRowKeysChange?: (keys: ReadonlySet<string>) => void;
  onOpenSettings: (tab?: SettingsTab) => void;
}

function isConnectedProvider(provider: ProviderSnapshot): boolean {
  return (
    provider.state.status === "active" ||
    provider.state.status === "degraded" ||
    (provider.state.status === "unconfigured" &&
      Boolean(provider.last_attempt && provider.last_attempt.kind !== "ok"))
  );
}

function providerSeverity(
  provider: ProviderSnapshot,
  capturedAtUnix: number,
  nowUnix: number,
): BurnSeverity {
  if (provider.state.status === "degraded") {
    return "warn";
  }
  if (provider.state.status === "unconfigured") {
    return provider.last_attempt && provider.last_attempt.kind !== "ok" ? "warn" : "ok";
  }
  if (provider.state.windows.some((w) => w.pace.kind === "exhausted")) {
    return "crit";
  }
  if (
    provider.state.windows.some((w) => w.pace.kind === "burning_hot") ||
    isProviderStaleOrFailing(provider, capturedAtUnix, nowUnix)
  ) {
    return "warn";
  }
  return "ok";
}

function sourceNoteLabel(health: SourceHealth): string {
  switch (health) {
    case "live_local":
      return "Live via local CLI";
    case "live_api":
      return "Live via API";
    case "browser_extension":
      return "Synced from browser";
    case "web_session":
      return "Synced from web";
    case "snapshot_cache":
      return "Cached local telemetry";
    case "detected_no_api":
    case "missing":
    case "parse_error":
      return "Local telemetry";
  }
}

function hasUsableTrace(samples: readonly number[]): boolean {
  return samples.length >= 2 && samples.some((v, idx) => idx > 0 && v !== samples[idx - 1]);
}

function formatActivityReadout(samples: readonly number[], index: number | null): string {
  const total = samples.length;
  if (total === 0) {
    return "No samples";
  }
  const resolvedIdx = index === null ? total - 1 : Math.max(0, Math.min(total - 1, index));
  const val = Math.round(samples[resolvedIdx] ?? 0);
  const stamp = resolvedIdx >= total - 1 ? "Latest" : `Bucket ${resolvedIdx + 1}/${total}`;
  return `${stamp} · ${val}% of peak`;
}

function windowMatches(
  win: QuotaWindow,
  kind: QuotaWindow["kind"],
  poolLabel: string | null,
  windowSecs: number | null = null,
): boolean {
  return (
    win.kind === kind &&
    (win.pool_label ?? null) === (poolLabel ?? null) &&
    (windowSecs === null || win.window_secs === windowSecs)
  );
}

function windowUrgencyTuple(win: QuotaWindow, refNow: number): readonly [number, number, number] {
  const used = win.used;
  switch (win.pace.kind) {
    case "exhausted":
      return [
        3,
        effectiveResetsInSecs(win.resets_in_secs, win.resets_at_unix_secs, refNow) ?? 0,
        used,
      ];
    case "burning_hot":
      return [2, -win.pace.projected_exhaustion_secs, used];
    case "on_pace":
      return [1, -win.pace.headroom, used];
    case "unknown":
      return [0, used, 0];
  }
}

function isMoreUrgentWindow(candidate: QuotaWindow, current: QuotaWindow, refNow: number): boolean {
  const a = windowUrgencyTuple(candidate, refNow);
  const b = windowUrgencyTuple(current, refNow);
  if (a[0] !== b[0]) return a[0] > b[0];
  if (a[1] !== b[1]) return a[1] > b[1];
  return a[2] > b[2];
}

function pickMatchingWindow(
  windows: readonly QuotaWindow[],
  kind: QuotaWindow["kind"],
  poolLabel: string | null,
  windowSecs: number | null = null,
  refNow = 0,
): QuotaWindow | null {
  let best: QuotaWindow | null = null;
  for (const w of windows) {
    if (!windowMatches(w, kind, poolLabel, windowSecs)) {
      continue;
    }
    if (!best || isMoreUrgentWindow(w, best, refNow)) {
      best = w;
    }
  }
  return best;
}

interface ObservationAnchor {
  used_percent: number;
  used_ppm: number | null;
  window_secs: number | null;
  observed_at_unix_secs: number | null;
  resets_at_unix_secs: number | null;
  resets_in_secs: number | null;
}

function windowMatchesAnchor(
  win: QuotaWindow,
  capturedAt: number,
  anchor: ObservationAnchor,
): boolean {
  if (anchor.used_ppm !== null) {
    if (ratioToPpm(win.used) !== anchor.used_ppm) {
      return false;
    }
  } else if (ratioToPercentRounded(win.used) !== anchor.used_percent) {
    return false;
  }
  if (anchor.window_secs !== null && win.window_secs !== anchor.window_secs) {
    return false;
  }
  if (win.observed_at_unix_secs !== anchor.observed_at_unix_secs) {
    return false;
  }
  const winResetAt =
    win.resets_at_unix_secs ??
    (win.resets_in_secs !== null
      ? (win.observed_at_unix_secs ?? capturedAt) + win.resets_in_secs
      : null);
  if (anchor.resets_at_unix_secs !== null) {
    return winResetAt === anchor.resets_at_unix_secs;
  }
  return win.resets_in_secs === anchor.resets_in_secs && (win.resets_at_unix_secs ?? null) === null;
}

function pickAnchoredOrUrgentWindow(
  windows: readonly QuotaWindow[],
  kind: QuotaWindow["kind"],
  poolLabel: string | null,
  capturedAt: number,
  anchor: ObservationAnchor,
): QuotaWindow | null {
  for (const w of windows) {
    if (
      windowMatches(w, kind, poolLabel, anchor.window_secs) &&
      windowMatchesAnchor(w, capturedAt, anchor)
    ) {
      return w;
    }
  }
  return pickMatchingWindow(windows, kind, poolLabel, anchor.window_secs, capturedAt);
}

function activeResetTokens(
  rt: ResetTokensSummary | null | undefined,
  nowUnix: number,
): ResetTokensSummary | null {
  if (!rt || rt.available_count <= 0) {
    return null;
  }
  const exp = rt.earliest_expires_at_unix_secs ?? null;
  if (exp !== null && exp <= nowUnix) {
    return null;
  }
  return rt;
}

function formatResetTokensHeadline(rt: ResetTokensSummary): string {
  const noun = rt.available_count === 1 ? "reset" : "resets";
  const state = rt.usable_now ? "available" : "banked";
  return `${rt.available_count} ${noun} ${state}`;
}

function formatResetTokensRightStatus(rt: ResetTokensSummary, nowUnix: number): string {
  const exp = rt.earliest_expires_at_unix_secs ?? null;
  if (exp !== null) {
    return `exp ${formatDurationCompact(exp - nowUnix)}`;
  }
  if (rt.usable_now) {
    return "ready";
  }
  return rt.requires_limit ? "at limit" : "cooldown";
}

function formatResetTokensDrawerStatus(rt: ResetTokensSummary): string {
  if (rt.usable_now) {
    return "Ready to redeem";
  }
  return rt.requires_limit ? "Usable at limit" : "On cooldown";
}

function ProviderTraceDrawer(props: {
  providerId: ProviderId;
  displayName: string;
  accountLabel: string | null;
  samples: readonly number[];
  allowanceHistory?: readonly AllowanceHistoryPoint[] | undefined;
  severity: BurnSeverity;
  attribution: string | null;
  providerSpend: ProviderSpendSummary | null;
  windowDays: number;
  detectedPath: string | null;
  sourceHealth: SourceHealth;
  lastAttempt: RefreshAttempt | null;
  resetTokens: ResetTokensSummary | null;
  observedWindow: QuotaWindow | null;
  creditBalances?: readonly CreditBalanceEntry[] | undefined;
  capturedAtUnix: number;
  nowUnix: number;
  observationId: string | null;
  uiAppearance: UiAppearance;
  onOpenSpend: () => void;
}) {
  const [scrubIndex, setScrubIndex] = createSignal<number | null>(null);
  const [scrubTimestamp, setScrubTimestamp] = createSignal<number | null>(null);
  const [copyState, setCopyState] = createSignal<"idle" | "copied" | "failed">("idle");
  const useHistory = createMemo(() => hasUsableAllowanceHistory(props.allowanceHistory));
  const useSparkline = createMemo(() => !useHistory() && hasUsableTrace(props.samples));
  const showTrace = createMemo(() => useHistory() || useSparkline());
  const seriesLength = createMemo(() =>
    useHistory() ? (props.allowanceHistory?.length ?? 0) : props.samples.length,
  );
  const resolvedHistoryIndex = createMemo(() =>
    useHistory() && props.allowanceHistory
      ? resolveHistoryIndexForTimestamp(props.allowanceHistory, scrubTimestamp())
      : null,
  );
  const historyMeta = createMemo(() => {
    if (!useHistory() || !props.allowanceHistory) {
      return null;
    }
    const summary = summarizeHistoryEvents(props.allowanceHistory);
    const first = props.allowanceHistory[0];
    const last = props.allowanceHistory[props.allowanceHistory.length - 1];
    const spanText =
      first && last
        ? `${formatHistoryTimestamp(first.observed_at_unix_secs, props.nowUnix)} – ${formatHistoryTimestamp(last.observed_at_unix_secs, props.nowUnix)}`
        : null;
    return { ...summary, spanText };
  });
  let copyTimer: number | undefined;

  onCleanup(() => {
    if (copyTimer !== undefined) {
      window.clearTimeout(copyTimer);
    }
  });

  // Preserve scrubbed bucket across live refreshes, anchoring history selections by timestamp
  // and resetting when the trace disappears.
  createEffect(
    () => ({ show: showTrace(), len: seriesLength(), historyMode: useHistory() }),
    ({ show, len, historyMode }) => {
      if (!show) {
        setScrubIndex(null);
        setScrubTimestamp(null);
        return;
      }
      if (!historyMode) {
        setScrubTimestamp(null);
      }
      setScrubIndex((cur) => {
        if (cur === null || len === 0) {
          return cur;
        }
        return Math.max(0, Math.min(len - 1, cur));
      });
    },
  );

  const readout = () => {
    if (useHistory() && props.allowanceHistory) {
      return formatHistoryReadout(props.allowanceHistory, resolvedHistoryIndex(), props.nowUnix);
    }
    return formatActivityReadout(props.samples, scrubIndex());
  };
  const hasSpend = () =>
    props.providerSpend !== null &&
    (props.providerSpend.today_tokens > 0 ||
      props.providerSpend.today_cost_usd > 0 ||
      props.providerSpend.period_tokens > 0 ||
      props.providerSpend.period_cost_usd > 0);
  const observedReading = () => {
    const win = props.observedWindow;
    if (!win) {
      const balances = props.creditBalances ?? [];
      if (balances.length === 0) {
        return null;
      }
      const timestamps = balances
        .map((b) => b.observed_at_unix_secs)
        .filter((ts): ts is number => ts !== null && ts !== undefined);
      const oldestTs = timestamps.length > 0 ? Math.min(...timestamps) : null;
      const age = formatObservedAge(oldestTs, props.capturedAtUnix, props.nowUnix);
      const stale = isStaleObservation(
        props.sourceHealth,
        oldestTs,
        props.capturedAtUnix,
        props.nowUnix,
      );
      return {
        windowLabel: "Credit balance",
        readingText: `observed ${age}`,
        stale,
      };
    }
    const age = formatObservedAge(win.observed_at_unix_secs, props.capturedAtUnix, props.nowUnix);
    const stale = isStaleObservation(
      props.sourceHealth,
      win.observed_at_unix_secs,
      props.capturedAtUnix,
      props.nowUnix,
    );
    return {
      windowLabel: formatWindowLabel(win.kind, win.pool_label, win.window_secs),
      readingText: `${ratioToPercentRounded(win.used)}% · observed ${age}`,
      stale,
    };
  };

  const handleCopyObservation = async () => {
    const obsId = props.observationId;
    if (!obsId) {
      return;
    }
    let ok = false;
    if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
      try {
        await navigator.clipboard.writeText(obsId);
        ok = true;
      } catch {
        ok = false;
      }
    }
    setCopyState(ok ? "copied" : "failed");
    if (copyTimer !== undefined) {
      window.clearTimeout(copyTimer);
    }
    copyTimer = window.setTimeout(() => {
      setCopyState("idle");
    }, 1_400);
  };

  return (
    <div class="pace-scrub-drawer" data-has-trace={showTrace() ? "true" : "false"}>
      <Show when={showTrace()}>
        <div
          class={`mb-1.5 flex text-[11px] ${useHistory() ? "flex-col" : "items-baseline justify-between gap-2"}`}
        >
          <strong class="shrink-0 font-semibold" style={{ color: "var(--ink)" }}>
            {useHistory() ? "Allowance history" : "Activity trend"}
          </strong>
          <span
            class={`tabular-nums ${useHistory() ? "pace-history-readout whitespace-nowrap" : "truncate"}`}
            style={{ color: "var(--muted)" }}
          >
            {readout()}
          </span>
        </div>
        <BurnScrubber
          samples={props.samples}
          historyPoints={useHistory() ? props.allowanceHistory : undefined}
          referenceNowUnix={props.nowUnix}
          severity={props.severity}
          label={
            useHistory()
              ? `Scrub ${props.displayName} allowance history`
              : `Scrub ${props.displayName} activity history`
          }
          onIndexChange={(idx) => setScrubIndex(idx)}
          onHistoryTimestampChange={(ts) => setScrubTimestamp(ts)}
        />
        <Show when={historyMeta()}>
          {(meta) => (
            <div
              class="pace-history-legend mt-1 flex min-w-0 items-center justify-between gap-2 text-[10px]"
              style={{ color: "var(--muted)" }}
            >
              <span class="pace-history-readout tabular-nums min-w-0 truncate">
                {meta().windowKind ? `${formatWindowLabel(meta().windowKind!, null)} · ` : ""}
                {meta().spanText ?? ""}
              </span>
              <Show when={meta().resetCount > 0 || meta().gapCount > 0}>
                <span class="flex shrink-0 items-center gap-2 whitespace-nowrap">
                  <Show when={meta().resetCount > 0}>
                    <span data-history-legend="reset" style={{ color: "var(--ink)" }}>
                      ↻ {meta().resetCount} {meta().resetCount === 1 ? "reset" : "resets"}
                    </span>
                  </Show>
                  <Show when={meta().gapCount > 0}>
                    <span data-history-legend="gap">
                      ⋯ {meta().gapCount} {meta().gapCount === 1 ? "gap" : "gaps"}
                    </span>
                  </Show>
                </span>
              </Show>
            </div>
          )}
        </Show>
      </Show>

      <Show when={observedReading()}>
        {(obs) => (
          <div
            class={`text-[10.5px] ${showTrace() ? "mt-1.5" : ""}`}
            style={{ color: "var(--muted)" }}
          >
            <div class="flex items-center justify-between gap-2">
              <strong
                title={props.accountLabel ?? "Account unknown"}
                class="min-w-0 flex-1 truncate font-medium"
                style={{ color: "var(--ink)" }}
              >
                {props.accountLabel ?? "Account unknown"}
              </strong>
              <Show when={props.observationId}>
                <button
                  type="button"
                  aria-label={`Copy ${props.displayName} observation reference`}
                  onClick={() => {
                    void handleCopyObservation();
                  }}
                  class="pace-expand-cue shrink-0 cursor-pointer"
                >
                  {copyState() === "copied"
                    ? "Copied"
                    : copyState() === "failed"
                      ? "Unavailable"
                      : "Copy ref"}
                </button>
              </Show>
            </div>
            <div class="tabular-nums mt-0.5 flex min-w-0 items-baseline gap-1">
              <span title={obs().windowLabel} class="min-w-0 truncate">
                {obs().windowLabel}
              </span>
              <span class="shrink-0 whitespace-nowrap">
                {obs().readingText}
                <Show when={obs().stale}>
                  <span style={{ color: "var(--warn)" }}> · Stale</span>
                </Show>
              </span>
            </div>
          </div>
        )}
      </Show>

      <Show when={props.resetTokens}>
        {(rt) => {
          const expiryText = () => {
            const exp = rt().earliest_expires_at_unix_secs ?? null;
            return exp !== null ? `exp ${formatDurationCompact(exp - props.nowUnix)}` : null;
          };
          const detailLine = () => {
            const parts: string[] = [];
            if (rt().scope_label) {
              parts.push(rt().scope_label ?? "");
            }
            if (rt().redeem_hint) {
              parts.push(rt().redeem_hint ?? "");
            }
            return parts.join(" · ");
          };
          return (
            <div
              data-drawer-reset-tokens="true"
              class={`text-[10.5px] ${showTrace() || observedReading() ? "mt-1.5" : ""}`}
              style={{ color: "var(--muted)" }}
            >
              <div class="flex items-baseline justify-between gap-2">
                <strong class="min-w-0 truncate font-medium" style={{ color: "var(--ink)" }}>
                  ↻ {formatResetTokensHeadline(rt())}
                </strong>
                <span class="tabular-nums shrink-0 whitespace-nowrap">
                  {formatResetTokensDrawerStatus(rt())}
                  {expiryText() ? ` · ${expiryText()}` : ""}
                </span>
              </div>
              <Show when={detailLine()}>
                {(line) => (
                  <p class="mt-0.5 leading-snug break-words [overflow-wrap:anywhere]">{line()}</p>
                )}
              </Show>
            </div>
          );
        }}
      </Show>

      <Show when={props.lastAttempt && props.lastAttempt.kind !== "ok" ? props.lastAttempt : null}>
        {(att) => {
          const retryNote = () => {
            const retryAt = att().retry_after_unix_secs;
            if (retryAt === null || retryAt === undefined || retryAt <= props.nowUnix) {
              return null;
            }
            return ` · retry in ${formatDurationCompact(retryAt - props.nowUnix)}`;
          };
          return (
            <p
              class="mt-1.5 text-[10.5px] leading-snug break-words [overflow-wrap:anywhere]"
              style={{ color: "var(--warn)" }}
            >
              {att().detail ?? formatRefreshAttemptShort(att())}
              {retryNote() ?? ""}
            </p>
          );
        }}
      </Show>

      <Show when={hasSpend() ? props.providerSpend : null}>
        {(spend) => {
          const periodFmt = () =>
            formatSpendEstimate(
              spend().period_cost_usd,
              spend().period_tokens,
              spend().has_unpriced,
            );
          return (
            <div
              class={`text-[10.5px] ${showTrace() || observedReading() || props.resetTokens !== null ? "mt-1.5" : ""}`}
              style={{ color: "var(--muted)" }}
            >
              <div class="flex items-center justify-between gap-2">
                <span class="min-w-0 truncate">Local usage (all accounts)</span>
                <button
                  type="button"
                  onClick={() => props.onOpenSpend()}
                  class="pace-foot-link shrink-0 cursor-pointer text-[10.5px]"
                >
                  Usage ›
                </button>
              </div>
              <div class="pace-spend-num tabular-nums mt-0.5 truncate">
                <strong class="font-medium" style={{ color: "var(--ink)" }}>
                  Today {formatTokensCompact(spend().today_tokens)} tok
                </strong>{" "}
                · {props.windowDays}d {formatTokensCompact(spend().period_tokens)} ·{" "}
                <span>
                  {periodFmt().text}
                  <Show when={periodFmt().hasPartialQualification}>
                    <span class="sr-only"> (excludes unpriced models)</span>
                  </Show>
                </span>
                {spend().has_partial_coverage ? " (partial)" : ""}
                {spend().cache_hit_ratio !== null
                  ? ` · ${ratioToPercentRounded(spend().cache_hit_ratio ?? 0)}% cache`
                  : ""}
              </div>
            </div>
          );
        }}
      </Show>

      <div
        class={`flex items-center justify-between gap-2 text-[10.5px] ${
          showTrace() || observedReading() || props.resetTokens !== null || hasSpend()
            ? "mt-1.5"
            : ""
        }`}
        style={{ color: "var(--muted)" }}
      >
        <Show
          when={props.attribution}
          fallback={<span class="truncate">{props.detectedPath ?? "Local session"}</span>}
        >
          {(summary) => (
            <code
              title={summary()}
              class="min-w-0 truncate font-mono text-[10px]"
              style={{ color: "var(--ink)" }}
            >
              {summary()}
            </code>
          )}
        </Show>
        <span class="shrink-0 whitespace-nowrap">
          {sourceNoteLabel(
            effectiveWindowSourceHealth(
              props.providerId,
              props.sourceHealth,
              props.observedWindow ?? null,
            ),
          )}
        </span>
      </div>
    </div>
  );
}

function severityRank(sev: BurnSeverity): number {
  if (sev === "crit") return 2;
  if (sev === "warn") return 1;
  return 0;
}

interface ConnectedProviderGroup {
  id: ProviderId;
  displayName: string;
  shortCode: string;
  accounts: ProviderSnapshot[];
}

function groupWorstSeverity(
  accounts: readonly ProviderSnapshot[],
  capturedAtUnix: number,
  nowUnix: number,
): BurnSeverity {
  let worst: BurnSeverity = "ok";
  for (const acct of accounts) {
    const sev = providerSeverity(acct, capturedAtUnix, nowUnix);
    if (severityRank(sev) > severityRank(worst)) {
      worst = sev;
    }
  }
  return worst;
}

function accountRowKey(provider: ProviderSnapshot & { rowKey?: string }): string {
  return provider.rowKey ?? providerInstanceKey(provider);
}

function defaultAccountKeyForGroup(group: ConnectedProviderGroup): string | null {
  const preferred = group.accounts.find((p) => p.account_active === true) ?? group.accounts[0];
  return preferred ? accountRowKey(preferred) : null;
}

function resolveFocusAccount(
  connected: readonly ProviderSnapshot[],
  target: FocusWarningTarget,
): ProviderSnapshot | null {
  const targetAccount = target.account_label ?? null;
  const exact = connected.find(
    (p) =>
      p.id === target.provider_id &&
      (p.account_label ?? null) === targetAccount &&
      p.state.status === "active",
  );
  if (exact) {
    return exact;
  }
  if (targetAccount === null) {
    return (
      connected.find(
        (p) =>
          p.id === target.provider_id && p.account_active === true && p.state.status === "active",
      ) ??
      connected.find((p) => p.id === target.provider_id && p.state.status === "active") ??
      null
    );
  }
  return null;
}

export function PopoverView(props: PopoverViewProps) {
  const [selectedFilter, setSelectedFilter] = createSignal<"all" | ProviderId>("all");
  const [expandedIds, setExpandedIds] = createSignal<ReadonlySet<string>>(new Set());
  type HighlightedWindow = {
    rowKey: string;
    account_label: string | null;
    window_kind: QuotaWindow["kind"];
    pool_label: string | null;
    observation_id: string | null;
    anchored_used_percent: number;
    anchored_used_ppm: number | null;
    anchored_window_secs: number | null;
    anchored_observed_at: number | null;
    anchored_resets_at: number | null;
    anchored_resets_in_secs: number | null;
  };
  const [rawHighlightedWindow, setRawHighlightedWindow] = createSignal<
    (HighlightedWindow & { id: number }) | null
  >(null);
  const [clearedHighlightId, setClearedHighlightId] = createSignal(0);
  let nextHighlightId = 0;
  let lastAppliedDefaultLayout: PopoverLayout | null = null;
  let lastHandledFocusNonce = 0;

  const connectedProviders = createMemo(() => props.snapshot.providers.filter(isConnectedProvider));
  const isHighlightPresent = (
    connected: ReadonlyArray<ProviderSnapshot>,
    hi: HighlightedWindow,
  ): boolean =>
    connected.some(
      (p) =>
        accountRowKey(p) === hi.rowKey &&
        p.state.status === "active" &&
        p.state.windows.some((w) =>
          windowMatches(w, hi.window_kind, hi.pool_label, hi.anchored_window_secs),
        ),
    );
  const highlightedWindow = createMemo<HighlightedWindow | null>(() => {
    const hi = rawHighlightedWindow();
    if (hi === null || hi.id === clearedHighlightId()) {
      return null;
    }
    return isHighlightPresent(connectedProviders(), hi) ? hi : null;
  });
  const connectedGroups = createMemo((): ReadonlyArray<ConnectedProviderGroup> => {
    const byId = new Map<ProviderId, ConnectedProviderGroup>();
    const order: ConnectedProviderGroup[] = [];
    for (const provider of connectedProviders()) {
      const existing = byId.get(provider.id);
      if (existing) {
        existing.accounts.push(provider);
      } else {
        const group: ConnectedProviderGroup = {
          id: provider.id,
          displayName: provider.display_name,
          shortCode: provider.short_code,
          accounts: [provider],
        };
        byId.set(provider.id, group);
        order.push(group);
      }
    }
    return order;
  });
  const connectedGroupById = createMemo(() => {
    const map = new Map<ProviderId, ConnectedProviderGroup>();
    for (const g of connectedGroups()) {
      map.set(g.id, g);
    }
    return map;
  });
  const connectedGroupIds = createMemo<ReadonlyArray<ProviderId>>(() =>
    connectedGroups().map((g) => g.id),
  );
  const spendByProvider = createMemo(() => {
    const map = new Map<ProviderId, ProviderSpendSummary>();
    for (const item of props.spendSnapshot?.by_provider ?? []) {
      map.set(item.provider_id, item);
    }
    return map;
  });
  const showPopoverSpendStrip = createMemo(() => {
    const spend = props.spendSnapshot;
    return (
      props.uiAppearance.show_popover_spend &&
      spend !== null &&
      spend !== undefined &&
      (spend.today.total_tokens > 0 ||
        spend.today.cost_usd > 0 ||
        spend.period.total_tokens > 0 ||
        spend.period.cost_usd > 0)
    );
  });
  const effectiveNow = () => props.nowUnix ?? props.snapshot.captured_at_unix_secs;
  const snapshotHealth = createMemo(() => summarizeSnapshotHealth(props.snapshot, effectiveNow()));
  const connectorForProvider = (id: ProviderId): WebConnectorStatus | undefined =>
    props.setupStatus?.web_connectors.find((c) => c.provider === id);

  // Apply persisted default layout on first populated render and on preference changes.
  createEffect(
    () => {
      const connected = connectedProviders();
      const groups = connectedGroups();
      const connectedIds = groups.map((g) => g.id);
      const nonce = props.focusNonce ?? 0;
      const target = props.focusTarget ?? null;
      const pendingFocusAccount =
        target !== null && nonce > 0 && nonce !== lastHandledFocusNonce
          ? resolveFocusAccount(connected, target)
          : null;
      const hi = highlightedWindow();
      const activeHighlightedAccount =
        hi !== null ? (connected.find((p) => accountRowKey(p) === hi.rowKey) ?? null) : null;
      const preferredAccount = pendingFocusAccount ?? activeHighlightedAccount;
      const fallbackGroup = groups[0];
      return {
        connectedIds,
        layoutPref: props.uiAppearance.default_layout,
        current: selectedFilter(),
        preferredFocusId: preferredAccount?.id ?? null,
        preferredExpandKey:
          preferredAccount !== null
            ? accountRowKey(preferredAccount)
            : fallbackGroup
              ? defaultAccountKeyForGroup(fallbackGroup)
              : null,
      };
    },
    ({ connectedIds, layoutPref, current, preferredFocusId, preferredExpandKey }) => {
      if (layoutPref !== lastAppliedDefaultLayout) {
        if (layoutPref === "single") {
          if (connectedIds.length > 1) {
            const targetId = preferredFocusId ?? connectedIds[0];
            if (targetId) {
              setSelectedFilter(targetId);
              if (preferredExpandKey) {
                setExpandedIds((prev) => {
                  const next = new Set(prev);
                  next.add(preferredExpandKey);
                  return next;
                });
              }
            }
            lastAppliedDefaultLayout = layoutPref;
            return;
          }
          if (connectedIds.length === 1) {
            setSelectedFilter("all");
            lastAppliedDefaultLayout = layoutPref;
            return;
          }
          // Wait for connected providers to populate before locking initial single-tab layout.
          return;
        }
        setSelectedFilter("all");
        lastAppliedDefaultLayout = layoutPref;
        return;
      }

      if (connectedIds.length <= 1) {
        if (current !== "all") {
          setSelectedFilter("all");
        }
        return;
      }
      if (current !== "all" && !connectedIds.includes(current)) {
        setSelectedFilter("all");
      }
    },
  );

  // Clear vanished highlights permanently without writing a signal this effect reads.
  createEffect(
    () => {
      const hi = rawHighlightedWindow();
      if (hi === null) {
        return null;
      }
      return {
        id: hi.id,
        stillPresent: isHighlightPresent(connectedProviders(), hi),
      };
    },
    (state) => {
      if (state !== null && !state.stillPresent) {
        setClearedHighlightId(state.id);
      }
    },
  );

  // Jump to the focused warning window when tray/header triggers focus.
  createEffect(
    () => {
      const connected = connectedProviders();
      const groupCount = connectedGroups().length;
      const nonce = props.focusNonce ?? 0;
      const target = props.focusTarget ?? null;
      const resolvedTargetAccount = target !== null ? resolveFocusAccount(connected, target) : null;
      return {
        groupCount,
        nonce,
        target: target ? { ...target } : null,
        resolvedTargetRowKey: resolvedTargetAccount ? accountRowKey(resolvedTargetAccount) : null,
        resolvedInstanceKey: resolvedTargetAccount
          ? providerInstanceKey(resolvedTargetAccount)
          : null,
        resolvedTargetAccountLabel: resolvedTargetAccount
          ? (resolvedTargetAccount.account_label ?? null)
          : null,
        defaultLayout: props.uiAppearance.default_layout,
      };
    },
    ({
      groupCount,
      nonce,
      target,
      resolvedTargetRowKey,
      resolvedInstanceKey,
      resolvedTargetAccountLabel,
      defaultLayout,
    }) => {
      if (
        !target ||
        nonce === 0 ||
        nonce === lastHandledFocusNonce ||
        resolvedTargetRowKey === null ||
        resolvedInstanceKey === null
      ) {
        return;
      }
      const rowKey = resolvedTargetRowKey;
      lastHandledFocusNonce = nonce;
      if (groupCount > 1) {
        setSelectedFilter((currentFilter) =>
          currentFilter !== "all" && currentFilter !== target.provider_id
            ? defaultLayout === "single"
              ? target.provider_id
              : "all"
            : currentFilter,
        );
      }
      setExpandedIds((prev) => {
        const next = new Set(prev);
        next.add(rowKey);
        return next;
      });
      setRawHighlightedWindow({
        id: ++nextHighlightId,
        rowKey,
        account_label: resolvedTargetAccountLabel,
        window_kind: target.window_kind,
        pool_label: target.pool_label,
        observation_id: target.observation_id,
        anchored_used_percent: target.used_percent,
        anchored_used_ppm: target.used_ppm ?? null,
        anchored_window_secs: target.window_secs ?? null,
        anchored_observed_at: target.observed_at_unix_secs ?? null,
        anchored_resets_at: target.resets_at_unix_secs ?? null,
        anchored_resets_in_secs: target.resets_in_secs ?? null,
      });
      if (typeof document !== "undefined") {
        const prefersReduced =
          typeof window !== "undefined" &&
          typeof window.matchMedia === "function" &&
          window.matchMedia("(prefers-reduced-motion: reduce)").matches;
        queueMicrotask(() => {
          const accountSections = Array.from(
            document.querySelectorAll<HTMLElement>("[data-provider-account-section]"),
          );
          const el =
            accountSections.find(
              (node) => node.dataset.providerAccountSection === resolvedInstanceKey,
            ) ??
            document.querySelector<HTMLElement>(`[data-provider-section="${target.provider_id}"]`);
          if (el && typeof el.scrollIntoView === "function") {
            el.scrollIntoView({
              block: "nearest",
              behavior: prefersReduced ? "auto" : "smooth",
            });
          }
          const disclosure =
            el?.querySelector<HTMLButtonElement>("[data-provider-account-disclosure]") ??
            el?.querySelector<HTMLButtonElement>(
              `[data-provider-disclosure="${target.provider_id}"]`,
            );
          if (disclosure?.isConnected && typeof disclosure.focus === "function") {
            disclosure.focus({ preventScroll: true });
          }
        });
      }
    },
  );

  const visibleGroupIds = createMemo<ReadonlyArray<ProviderId>>(() => {
    const ids = connectedGroupIds();
    const filter = selectedFilter();
    if (filter === "all" || ids.length <= 1) {
      return ids;
    }
    return ids.filter((id) => id === filter);
  });

  const toggleExpanded = (rowKey: string) => {
    setExpandedIds((prev) => {
      const next = new Set(prev);
      if (next.has(rowKey)) {
        next.delete(rowKey);
      } else {
        next.add(rowKey);
      }
      return next;
    });
  };

  createEffect(
    () => expandedIds(),
    (keys) => {
      props.onExpandedRowKeysChange?.(keys);
    },
  );

  const cliLink = () => props.setupStatus?.cli_link;
  const webConnectors = () => props.setupStatus?.web_connectors ?? [];

  const renderAccountSection = (
    getProvider: () => ProviderSnapshot,
    inFleetGroup: () => boolean,
    accountIndex: () => number,
  ) => {
    const instanceKey = () => providerInstanceKey(getProvider());
    const rowKey = () => accountRowKey(getProvider());
    const isExpanded = () => expandedIds().has(rowKey());
    const connector = () => connectorForProvider(getProvider().id);
    const sev = () =>
      providerSeverity(getProvider(), props.snapshot.captured_at_unix_secs, effectiveNow());
    const accountTitle = () => getProvider().account_label ?? "Account";
    const accessibleScope = () =>
      inFleetGroup()
        ? `${getProvider().display_name} ${accountTitle()}`
        : getProvider().display_name;
    const isReadOnlyFleetSibling = () => inFleetGroup() && getProvider().account_active === false;
    const isDisconnectIncomplete = () => {
      if (getProvider().last_attempt?.kind === "disconnect_incomplete") {
        return true;
      }
      if (isReadOnlyFleetSibling()) {
        return false;
      }
      const connState = connector()?.state;
      return (
        connState?.kind === "needs_attention" &&
        connState.attention_kind === "disconnect_incomplete"
      );
    };
    const disconnectIncompleteReason = () => {
      if (isReadOnlyFleetSibling()) {
        return null;
      }
      const connState = connector()?.state;
      if (
        connState?.kind === "needs_attention" &&
        connState.attention_kind === "disconnect_incomplete"
      ) {
        return connState.reason;
      }
      return null;
    };
    const canReconnect = () => {
      if (isReadOnlyFleetSibling()) return false;
      if (isDisconnectIncomplete() || !props.onConnectWebProvider) return false;
      const conn = connector();
      if (!conn) return false;
      const p = getProvider();
      return (
        p.last_attempt?.kind === "needs_attention" ||
        (p.state.status === "degraded" && conn.state.kind === "connected")
      );
    };
    const canSyncWeb = () =>
      !isReadOnlyFleetSibling() &&
      !isDisconnectIncomplete() &&
      Boolean(props.onRefreshWebProvider) &&
      getProvider().source_health === "web_session" &&
      connector()?.state.kind === "connected";
    const canSignInWeb = () =>
      !isReadOnlyFleetSibling() &&
      !isDisconnectIncomplete() &&
      Boolean(props.onConnectWebProvider) &&
      !canReconnect() &&
      !canSyncWeb() &&
      getProvider().last_attempt?.kind === "auth_expired" &&
      connector()?.state.kind === "disconnected";

    const renderAccountBadge = () => (
      <Show
        when={
          inFleetGroup() &&
          getProvider().account_active !== null &&
          getProvider().account_active !== undefined
        }
      >
        <span
          class="pace-account-badge"
          data-account-state={getProvider().account_active ? "active" : "readonly"}
        >
          {getProvider().account_active ? "Active" : "Read-only"}
        </span>
      </Show>
    );

    const fallbackMessage = () => {
      const p = getProvider();
      return (
        (isDisconnectIncomplete()
          ? (disconnectIncompleteReason() ?? p.last_attempt?.detail ?? null)
          : null) ??
        (p.state.status === "degraded"
          ? p.state.reason
          : p.state.status === "unconfigured"
            ? (p.last_attempt?.detail ?? p.state.hint)
            : "")
      );
    };

    return (
      <Show
        when={(() => {
          const st = getProvider().state;
          return st.status === "active" ? st : null;
        })()}
        fallback={
          <section
            aria-label={
              getProvider().state.status === "degraded"
                ? `${accessibleScope()} degraded`
                : `${accessibleScope()} needs attention`
            }
            data-provider-account-section={instanceKey()}
            class={
              inFleetGroup()
                ? "pace-fleet-account flex min-w-0 flex-col gap-1 text-xs"
                : "flex min-w-0 flex-col gap-1 text-xs"
            }
          >
            <div class="flex min-w-0 items-center justify-between gap-2">
              <span
                class="inline-flex min-w-0 items-center gap-1.5 font-semibold"
                style={{ color: "var(--warn)" }}
              >
                <Show when={!inFleetGroup()}>
                  <ProviderGlyph id={getProvider().id} class="h-3.5 w-3.5 shrink-0" />
                </Show>
                <span class="truncate">
                  ▲ {inFleetGroup() ? accountTitle() : getProvider().display_name}
                </span>
                {renderAccountBadge()}
              </span>
              <div class="flex shrink-0 items-center gap-2">
                <Show when={canReconnect()}>
                  <button
                    type="button"
                    aria-label={`Reconnect ${getProvider().display_name}`}
                    disabled={props.setupBusy}
                    onClick={() => props.onConnectWebProvider?.(getProvider().id)}
                    class="pace-expand-cue shrink-0 cursor-pointer font-medium disabled:cursor-default disabled:opacity-60"
                    style={{ color: "var(--warn)" }}
                  >
                    Reconnect
                  </button>
                </Show>
                <Show when={canSignInWeb()}>
                  <button
                    type="button"
                    aria-label={`Sign in to ${getProvider().display_name}`}
                    disabled={props.setupBusy}
                    onClick={() => props.onConnectWebProvider?.(getProvider().id)}
                    class="pace-expand-cue shrink-0 cursor-pointer font-medium disabled:cursor-default disabled:opacity-60"
                    style={{ color: "var(--warn)" }}
                  >
                    Sign in
                  </button>
                </Show>
                <button
                  type="button"
                  aria-label={
                    isDisconnectIncomplete() ? `Manage ${getProvider().display_name}` : undefined
                  }
                  onClick={() => props.onOpenSettings("providers")}
                  class="pace-expand-cue shrink-0 cursor-pointer"
                  style={isDisconnectIncomplete() ? { color: "var(--warn)" } : undefined}
                >
                  {isDisconnectIncomplete() ? "Manage" : "Fix"}
                </button>
              </div>
            </div>
            <p
              title={fallbackMessage()}
              class="text-[11px] leading-snug break-words [overflow-wrap:anywhere]"
              style={{ color: "var(--muted)" }}
            >
              {fallbackMessage()}
            </p>
          </section>
        }
      >
        {(active) => {
          const hasTrace = createMemo(
            () =>
              hasUsableAllowanceHistory(active().allowance_history) ||
              hasUsableTrace(active().sparkline),
          );
          const attributionText = createMemo(() => {
            const attr = active().top_attribution;
            if (!attr) return null;
            const cache =
              attr.cache_hit_ratio !== null
                ? ` · ${Math.round(attr.cache_hit_ratio * 100)}% cache`
                : "";
            return `${attr.top_project} · ${attr.top_model}${cache}`;
          });

          const drawerId = () =>
            inFleetGroup()
              ? `provider-drawer-${getProvider().id}::account:${accountIndex()}`
              : `provider-drawer-${getProvider().id}`;
          const bottleneckMatchesProvider = () => {
            const p = getProvider();
            const b = snapshotHealth().bottleneck;
            return b &&
              b.provider_id === p.id &&
              (b.account_label ?? null) === (p.account_label ?? null)
              ? b
              : null;
          };
          const focusedWinForProvider = () => {
            const capturedAt = props.snapshot.captured_at_unix_secs;
            const hi = highlightedWindow();
            if (hi && hi.rowKey === rowKey()) {
              const hit = pickAnchoredOrUrgentWindow(
                active().windows,
                hi.window_kind,
                hi.pool_label,
                capturedAt,
                {
                  used_percent: hi.anchored_used_percent,
                  used_ppm: hi.anchored_used_ppm,
                  window_secs: hi.anchored_window_secs,
                  observed_at_unix_secs: hi.anchored_observed_at,
                  resets_at_unix_secs: hi.anchored_resets_at,
                  resets_in_secs: hi.anchored_resets_in_secs,
                },
              );
              if (hit) {
                return hit;
              }
            }
            const b = bottleneckMatchesProvider();
            if (b) {
              const hit = pickAnchoredOrUrgentWindow(
                active().windows,
                b.window_kind,
                b.pool_label,
                capturedAt,
                {
                  used_percent: b.used_percent,
                  used_ppm: b.used_ppm ?? null,
                  window_secs: b.window_secs ?? null,
                  observed_at_unix_secs: b.observed_at_unix_secs ?? null,
                  resets_at_unix_secs: b.resets_at_unix_secs ?? null,
                  resets_in_secs: b.resets_in_secs,
                },
              );
              if (hit) {
                return hit;
              }
            }
            return active().windows[0] ?? null;
          };
          const drawerObservationId = () => {
            const p = getProvider();
            const hi = highlightedWindow();
            const win = focusedWinForProvider();
            const capturedAt = props.snapshot.captured_at_unix_secs;
            const b = bottleneckMatchesProvider();
            if (
              b &&
              win &&
              b.observation_id &&
              windowMatches(win, b.window_kind, b.pool_label, b.window_secs ?? null) &&
              windowMatchesAnchor(win, capturedAt, {
                used_percent: b.used_percent,
                used_ppm: b.used_ppm ?? null,
                window_secs: b.window_secs ?? null,
                observed_at_unix_secs: b.observed_at_unix_secs ?? null,
                resets_at_unix_secs: b.resets_at_unix_secs ?? null,
                resets_in_secs: b.resets_in_secs,
              })
            ) {
              return b.observation_id;
            }
            if (
              hi &&
              win &&
              hi.rowKey === rowKey() &&
              (p.account_label ?? null) === hi.account_label &&
              hi.observation_id &&
              windowMatches(win, hi.window_kind, hi.pool_label, hi.anchored_window_secs) &&
              windowMatchesAnchor(win, capturedAt, {
                used_percent: hi.anchored_used_percent,
                used_ppm: hi.anchored_used_ppm,
                window_secs: hi.anchored_window_secs,
                observed_at_unix_secs: hi.anchored_observed_at,
                resets_at_unix_secs: hi.anchored_resets_at,
                resets_in_secs: hi.anchored_resets_in_secs,
              })
            ) {
              return hi.observation_id;
            }
            return null;
          };
          return (
            <section
              aria-label={accessibleScope()}
              data-provider-section={inFleetGroup() ? undefined : getProvider().id}
              data-provider-account-section={instanceKey()}
              class={
                inFleetGroup()
                  ? "pace-fleet-account flex min-w-0 flex-col"
                  : "flex min-w-0 flex-col"
              }
            >
              <div class="mb-1 flex min-w-0 items-center justify-between gap-2">
                <button
                  type="button"
                  data-provider-disclosure={inFleetGroup() ? undefined : getProvider().id}
                  data-provider-account-disclosure={instanceKey()}
                  aria-expanded={isExpanded() ? "true" : "false"}
                  aria-controls={drawerId()}
                  onClick={() => toggleExpanded(rowKey())}
                  class="pace-prov-btn cursor-pointer"
                >
                  <Show
                    when={!inFleetGroup()}
                    fallback={
                      <>
                        <span
                          title={accountTitle()}
                          class="pace-prov-name min-w-0 truncate text-[12px] font-medium"
                        >
                          {accountTitle()}
                        </span>
                        <Show when={active().plan_label !== getProvider().display_name}>
                          <span
                            class="max-w-[110px] shrink-0 truncate text-[11px]"
                            style={{ color: "var(--muted)" }}
                            title={active().plan_label}
                          >
                            · {active().plan_label}
                          </span>
                        </Show>
                        {renderAccountBadge()}
                      </>
                    }
                  >
                    <span style={{ color: "var(--muted)" }}>
                      <ProviderGlyph id={getProvider().id} class="h-3.5 w-3.5" />
                    </span>
                    <h2
                      title={active().plan_label}
                      class="pace-prov-name min-w-0 truncate text-[12.5px] font-semibold tracking-tight"
                    >
                      {active().plan_label}
                    </h2>
                  </Show>
                </button>
                <button
                  type="button"
                  aria-expanded={isExpanded() ? "true" : "false"}
                  aria-controls={drawerId()}
                  onClick={() => toggleExpanded(rowKey())}
                  aria-label={
                    hasTrace()
                      ? isExpanded()
                        ? `Hide ${accessibleScope()} trace`
                        : `Show ${accessibleScope()} trace`
                      : isExpanded()
                        ? `Hide ${accessibleScope()} details`
                        : `Show ${accessibleScope()} details`
                  }
                  class="pace-expand-cue shrink-0 cursor-pointer"
                >
                  {hasTrace()
                    ? isExpanded()
                      ? "Hide trace"
                      : "Trace"
                    : isExpanded()
                      ? "Hide"
                      : "Details"}
                </button>
              </div>

              <div class="flex flex-col gap-1">
                <For each={active().windows}>
                  {(win) => {
                    const isHighlighted = () => {
                      const hi = highlightedWindow();
                      return (
                        hi !== null && hi.rowKey === rowKey() && focusedWinForProvider() === win
                      );
                    };
                    return (
                      <BulletBar
                        providerName={accessibleScope()}
                        window={win}
                        highlighted={isHighlighted()}
                        nowUnix={effectiveNow()}
                      />
                    );
                  }}
                </For>
              </div>

              <Show when={(getProvider().credit_balances?.length ?? 0) > 0}>
                <div
                  class="flex flex-col gap-0.5 text-[11px]"
                  data-provider-credit-balances={inFleetGroup() ? instanceKey() : getProvider().id}
                >
                  <For each={getProvider().credit_balances ?? []}>
                    {(bal) => {
                      const rem = () => bal.remaining;
                      return (
                        <div class="flex min-w-0 items-baseline justify-between gap-2">
                          <span
                            class="min-w-0 flex-1 truncate"
                            style={{ color: "var(--muted)" }}
                            title={formatCreditBalance(bal)}
                          >
                            {rem() !== null && rem() !== undefined
                              ? `${bal.currency} balance`
                              : (bal.note ?? `${bal.currency} connected`)}
                          </span>
                          <Show when={rem() !== null && rem() !== undefined}>
                            <span
                              class="tabular-nums shrink-0 font-mono text-[11.5px] font-medium whitespace-nowrap"
                              style={{ color: "var(--ink)" }}
                            >
                              {formatCurrencyBalance(bal.currency, rem() ?? 0)}
                            </span>
                          </Show>
                        </div>
                      );
                    }}
                  </For>
                </div>
              </Show>

              <Show when={activeResetTokens(getProvider().reset_tokens, effectiveNow())}>
                {(rt) => (
                  <div
                    data-provider-reset-tokens={inFleetGroup() ? instanceKey() : getProvider().id}
                    class="tabular-nums mt-0.5 flex min-w-0 items-baseline justify-between gap-2 text-[10.5px]"
                    style={{ color: "var(--muted)" }}
                  >
                    <span title={rt().redeem_hint ?? undefined} class="min-w-0 flex-1 truncate">
                      <span style={{ color: "var(--ink)" }} class="font-medium">
                        ↻ {formatResetTokensHeadline(rt())}
                      </span>
                      {rt().scope_label ? ` · ${rt().scope_label}` : ""}
                    </span>
                    <span class="shrink-0 whitespace-nowrap">
                      {formatResetTokensRightStatus(rt(), effectiveNow())}
                    </span>
                  </div>
                )}
              </Show>

              <Show
                when={
                  isProviderStaleOrFailing(
                    getProvider(),
                    props.snapshot.captured_at_unix_secs,
                    effectiveNow(),
                  ) || isDisconnectIncomplete()
                }
              >
                {(() => {
                  const oldest = () =>
                    providerOldestObservedAt(getProvider(), props.snapshot.captured_at_unix_secs);
                  const ageText = () =>
                    formatObservedAge(
                      oldest(),
                      props.snapshot.captured_at_unix_secs,
                      effectiveNow(),
                    );
                  const reasonShort = () => {
                    if (isDisconnectIncomplete()) {
                      return "Disconnect incomplete";
                    }
                    const att = getProvider().last_attempt;
                    if (att && att.kind !== "ok") {
                      return formatRefreshAttemptShort(att);
                    }
                    return "Stale";
                  };
                  const fullTooltip = () =>
                    (isDisconnectIncomplete() ? disconnectIncompleteReason() : null) ??
                    getProvider().last_attempt?.detail ??
                    reasonShort();
                  return (
                    <div
                      data-provider-freshness-warn={
                        inFleetGroup() ? instanceKey() : getProvider().id
                      }
                      class="tabular-nums mt-0.5 flex min-w-0 items-center justify-between gap-2 text-[10.5px]"
                      style={{ color: "var(--warn)" }}
                    >
                      <span title={fullTooltip()} class="min-w-0 flex-1 truncate font-medium">
                        ▲ Observed {ageText()} · {reasonShort()}
                      </span>
                      <Show
                        when={isDisconnectIncomplete()}
                        fallback={
                          <Show
                            when={canReconnect()}
                            fallback={
                              <Show
                                when={canSyncWeb()}
                                fallback={
                                  <Show when={canSignInWeb()}>
                                    <button
                                      type="button"
                                      aria-label={`Sign in to ${getProvider().display_name}`}
                                      disabled={props.setupBusy}
                                      onClick={() => props.onConnectWebProvider?.(getProvider().id)}
                                      class="pace-expand-cue shrink-0 cursor-pointer font-medium disabled:cursor-default disabled:opacity-60"
                                      style={{ color: "var(--warn)" }}
                                    >
                                      Sign in
                                    </button>
                                  </Show>
                                }
                              >
                                <button
                                  type="button"
                                  aria-label={`Sync ${getProvider().display_name}`}
                                  disabled={props.setupBusy || connector()?.syncing}
                                  onClick={() => props.onRefreshWebProvider?.(getProvider().id)}
                                  class="pace-expand-cue shrink-0 cursor-pointer font-medium disabled:cursor-default disabled:opacity-60"
                                  style={{ color: "var(--warn)" }}
                                >
                                  {connector()?.syncing ? "Syncing…" : "Sync"}
                                </button>
                              </Show>
                            }
                          >
                            <button
                              type="button"
                              aria-label={`Reconnect ${getProvider().display_name}`}
                              disabled={props.setupBusy}
                              onClick={() => props.onConnectWebProvider?.(getProvider().id)}
                              class="pace-expand-cue shrink-0 cursor-pointer font-medium disabled:cursor-default disabled:opacity-60"
                              style={{ color: "var(--warn)" }}
                            >
                              Reconnect
                            </button>
                          </Show>
                        }
                      >
                        <button
                          type="button"
                          aria-label={`Manage ${getProvider().display_name}`}
                          onClick={() => props.onOpenSettings("providers")}
                          class="pace-expand-cue shrink-0 cursor-pointer font-medium"
                          style={{ color: "var(--warn)" }}
                        >
                          Manage
                        </button>
                      </Show>
                    </div>
                  );
                })()}
              </Show>

              <div id={drawerId()} hidden={!isExpanded()}>
                <Show when={isExpanded()}>
                  <ProviderTraceDrawer
                    providerId={getProvider().id}
                    displayName={accessibleScope()}
                    accountLabel={getProvider().account_label ?? null}
                    samples={active().sparkline}
                    allowanceHistory={active().allowance_history}
                    severity={sev()}
                    attribution={attributionText()}
                    providerSpend={spendByProvider().get(getProvider().id) ?? null}
                    windowDays={props.spendSnapshot?.window_days ?? 30}
                    detectedPath={getProvider().detected_path}
                    sourceHealth={getProvider().source_health}
                    lastAttempt={getProvider().last_attempt ?? null}
                    resetTokens={activeResetTokens(getProvider().reset_tokens, effectiveNow())}
                    observedWindow={focusedWinForProvider()}
                    creditBalances={getProvider().credit_balances ?? []}
                    capturedAtUnix={props.snapshot.captured_at_unix_secs}
                    nowUnix={effectiveNow()}
                    observationId={drawerObservationId()}
                    uiAppearance={props.uiAppearance}
                    onOpenSpend={() => props.onOpenSettings("spend")}
                  />
                </Show>
              </div>
            </section>
          );
        }}
      </Show>
    );
  };

  return (
    <div class="flex min-h-0 flex-1 flex-col">
      <Show when={connectedGroupIds().length > 1}>
        <div class="pace-filter-wrap">
          <nav aria-label="Filter providers" class="pace-filter-strip">
            <button
              type="button"
              class="pace-f-pill cursor-pointer"
              aria-pressed={selectedFilter() === "all" ? "true" : "false"}
              onClick={() => setSelectedFilter("all")}
            >
              <ProviderGlyph id="all" class="h-3.5 w-3.5 shrink-0" />
              <span class="max-w-full truncate">All</span>
            </button>
            <For each={connectedGroupIds()}>
              {(groupId) => {
                const group = createMemo(() => connectedGroupById().get(groupId));
                const sev = createMemo(() => {
                  const g = group();
                  return g
                    ? groupWorstSeverity(
                        g.accounts,
                        props.snapshot.captured_at_unix_secs,
                        effectiveNow(),
                      )
                    : "ok";
                });
                return (
                  <Show when={group()}>
                    {(g) => (
                      <button
                        type="button"
                        class="pace-f-pill cursor-pointer"
                        aria-label={
                          sev() === "ok"
                            ? undefined
                            : `${g().shortCode}, ${sev() === "crit" ? "exhausted" : "warning"}`
                        }
                        aria-pressed={selectedFilter() === groupId ? "true" : "false"}
                        onClick={() => {
                          setSelectedFilter(groupId);
                          const defaultKey = defaultAccountKeyForGroup(g());
                          if (defaultKey) {
                            setExpandedIds((prev) => {
                              const next = new Set(prev);
                              next.add(defaultKey);
                              return next;
                            });
                          }
                        }}
                      >
                        <ProviderGlyph id={groupId} class="h-3.5 w-3.5 shrink-0" />
                        <span class="max-w-full truncate">{g().shortCode}</span>
                        <Show when={sev() !== "ok"}>
                          <svg
                            aria-hidden="true"
                            class="pace-f-dot"
                            data-severity={sev()}
                            viewBox="0 0 10 10"
                          >
                            <Show
                              when={sev() === "warn"}
                              fallback={
                                <path d="M2 2l6 6M8 2L2 8" stroke="currentColor" stroke-width="2" />
                              }
                            >
                              <polygon points="5,0 10,9 0,9" fill="currentColor" />
                            </Show>
                          </svg>
                        </Show>
                      </button>
                    )}
                  </Show>
                );
              }}
            </For>
          </nav>
        </div>
      </Show>

      <div class="flex min-h-0 flex-1 flex-col overflow-y-auto py-0.5">
        <Show
          when={connectedProviders().length > 0}
          fallback={
            <div
              class="flex flex-col gap-2.5 px-3.5 py-3 text-xs"
              style={{ color: "var(--muted)" }}
            >
              <div>
                <p class="font-semibold" style={{ color: "var(--ink)" }}>
                  {props.refreshing ? "Checking local AI tools…" : "Get started"}
                </p>
                <p class="mt-0.5">
                  {props.refreshing
                    ? "Live quotas appear automatically as each CLI responds."
                    : "Sign in to a web account or use a local AI CLI."}
                </p>
              </div>

              <Show
                when={props.setupStatus}
                fallback={
                  <p class="text-[11px]" style={{ color: "var(--muted)" }}>
                    Checking local tools…
                  </p>
                }
              >
                <div class="flex flex-col gap-2">
                  <Show when={cliLink()?.kind === "installable"}>
                    <div
                      class="flex items-center justify-between gap-2 rounded-lg border px-2.5 py-2"
                      style={{
                        "border-color": "var(--rule)",
                        "background-color": "var(--surface-subtle)",
                      }}
                    >
                      <div class="min-w-0">
                        <p class="font-medium" style={{ color: "var(--ink)" }}>
                          pace CLI
                        </p>
                        <p class="truncate font-mono text-[10px]">
                          {(() => {
                            const link = cliLink();
                            return link?.kind === "installable" ? link.target_path : "";
                          })()}
                        </p>
                      </div>
                      <button
                        type="button"
                        disabled={props.setupBusy || !props.onInstallCli}
                        onClick={() => props.onInstallCli?.()}
                        class="pace-btn min-h-6 shrink-0 cursor-pointer px-2 py-1 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                      >
                        {props.setupBusy ? "Working…" : "Install pace CLI"}
                      </button>
                    </div>
                  </Show>

                  <Show when={webConnectors().length > 0}>
                    <div
                      class="flex flex-col gap-1.5 rounded-lg border px-2.5 py-2"
                      style={{
                        "border-color": "var(--rule)",
                        "background-color": "var(--surface-subtle)",
                      }}
                    >
                      <div class="flex items-baseline justify-between gap-2">
                        <p class="font-medium" style={{ color: "var(--ink)" }}>
                          Web accounts
                        </p>
                        <span class="text-[10px]">Isolated sign-in</span>
                      </div>
                      <div class="flex flex-col gap-1.5">
                        <For each={webConnectors()}>
                          {(connector) => {
                            const kind = () => connector.state.kind;
                            const isDisconnectIncomplete = () =>
                              connector.state.kind === "needs_attention" &&
                              connector.state.attention_kind === "disconnect_incomplete";
                            const detail = () => {
                              if (connector.state.kind === "signing_in") {
                                return {
                                  text: `Signing in at ${connector.site_label}…`,
                                  warn: false,
                                };
                              }
                              if (connector.state.kind === "needs_attention") {
                                return { text: connector.state.reason, warn: true };
                              }
                              if (connector.state.kind === "connected") {
                                if (connector.syncing) {
                                  return { text: "Syncing…", warn: false };
                                }
                                if (connector.state.note) {
                                  return { text: connector.state.note, warn: false };
                                }
                                return { text: `Connected · ${connector.site_label}`, warn: false };
                              }
                              return { text: connector.site_label, warn: false };
                            };
                            return (
                              <div class="flex items-center justify-between gap-2 text-[11px]">
                                <div class="min-w-0">
                                  <p class="truncate font-medium" style={{ color: "var(--ink)" }}>
                                    {connector.display_name}
                                  </p>
                                  <p
                                    title={detail().text}
                                    class="truncate text-[10px]"
                                    style={{
                                      color: detail().warn ? "var(--warn)" : "var(--muted)",
                                    }}
                                  >
                                    {detail().text}
                                  </p>
                                </div>
                                <Show
                                  when={kind() === "connected"}
                                  fallback={
                                    <Show
                                      when={isDisconnectIncomplete()}
                                      fallback={
                                        <button
                                          type="button"
                                          aria-label={
                                            kind() === "signing_in"
                                              ? `Focus ${connector.display_name} sign-in`
                                              : kind() === "needs_attention"
                                                ? `Reconnect ${connector.display_name}`
                                                : `Sign in to ${connector.display_name}`
                                          }
                                          disabled={props.setupBusy || !props.onConnectWebProvider}
                                          onClick={() =>
                                            props.onConnectWebProvider?.(connector.provider)
                                          }
                                          class="pace-btn min-h-6 shrink-0 cursor-pointer px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                                          style={{
                                            "border-color":
                                              kind() === "needs_attention"
                                                ? "var(--warn)"
                                                : "var(--rule)",
                                            color:
                                              kind() === "needs_attention"
                                                ? "var(--warn)"
                                                : "var(--ink)",
                                          }}
                                        >
                                          {kind() === "signing_in"
                                            ? "Focus"
                                            : kind() === "needs_attention"
                                              ? "Reconnect"
                                              : "Sign in"}
                                        </button>
                                      }
                                    >
                                      <button
                                        type="button"
                                        aria-label={`Manage ${connector.display_name}`}
                                        onClick={() => props.onOpenSettings("providers")}
                                        class="pace-btn min-h-6 shrink-0 cursor-pointer px-2 py-0.5 text-[11px] font-medium"
                                        style={{
                                          "border-color": "var(--warn)",
                                          color: "var(--warn)",
                                        }}
                                      >
                                        Manage
                                      </button>
                                    </Show>
                                  }
                                >
                                  <button
                                    type="button"
                                    aria-label={`Sync ${connector.display_name}`}
                                    disabled={
                                      props.setupBusy ||
                                      connector.syncing ||
                                      !props.onRefreshWebProvider
                                    }
                                    onClick={() => props.onRefreshWebProvider?.(connector.provider)}
                                    class="pace-btn min-h-6 shrink-0 cursor-pointer px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                                  >
                                    {connector.syncing ? "Syncing…" : "Sync"}
                                  </button>
                                </Show>
                              </div>
                            );
                          }}
                        </For>
                      </div>
                    </div>
                  </Show>

                  <Show when={props.setupStatus?.launch_at_login_supported}>
                    <div
                      class="flex items-center justify-between gap-2 rounded-lg border px-2.5 py-1.5"
                      style={{
                        "border-color": "var(--rule)",
                        "background-color": "var(--surface-subtle)",
                      }}
                    >
                      <span class="font-medium" style={{ color: "var(--ink)" }}>
                        Launch at login
                      </span>
                      <button
                        type="button"
                        role="switch"
                        aria-label="Launch at login"
                        aria-checked={props.setupStatus?.launch_at_login ? "true" : "false"}
                        disabled={props.setupBusy || !props.onToggleLaunchAtLogin}
                        onClick={() => props.onToggleLaunchAtLogin?.()}
                        class="pace-switch shrink-0 cursor-pointer disabled:cursor-default disabled:opacity-60"
                      >
                        <span class="pace-switch-thumb" aria-hidden="true" />
                      </button>
                    </div>
                  </Show>
                </div>
              </Show>

              <p class="text-[11px]">
                Or use Claude Code, Codex, Gemini, GitHub Copilot, OpenCode, or Grok CLI locally for
                automatic detection.
              </p>
            </div>
          }
        >
          <For each={visibleGroupIds()}>
            {(groupId) => {
              const group = createMemo(() => connectedGroupById().get(groupId));
              const accounts = createMemo(() => group()?.accounts ?? []);
              const inFleetGroup = () => accounts().length >= 2;
              return (
                <Show when={group()}>
                  {(g) => (
                    <section
                      aria-label={inFleetGroup() ? `${g().displayName} accounts` : undefined}
                      data-provider-fleet={inFleetGroup() ? groupId : undefined}
                      data-provider-section={inFleetGroup() ? groupId : undefined}
                      class="pace-prov-section flex min-w-0 flex-col"
                    >
                      <Show when={inFleetGroup()}>
                        <div class="mb-1 flex min-w-0 items-center justify-between gap-2">
                          <div class="inline-flex min-w-0 items-center gap-1.5">
                            <span style={{ color: "var(--muted)" }}>
                              <ProviderGlyph id={groupId} class="h-3.5 w-3.5 shrink-0" />
                            </span>
                            <h2
                              title={g().displayName}
                              class="min-w-0 truncate text-[12.5px] font-semibold tracking-tight"
                            >
                              {g().displayName}
                            </h2>
                          </div>
                          <span
                            class="tabular-nums shrink-0 text-[10.5px]"
                            style={{ color: "var(--muted)" }}
                          >
                            {accounts().length} accounts
                          </span>
                        </div>
                      </Show>
                      <For each={accounts()} keyed={accountRowKey}>
                        {(account, idx) => renderAccountSection(account, inFleetGroup, idx)}
                      </For>
                    </section>
                  )}
                </Show>
              );
            }}
          </For>
        </Show>
      </div>

      <Show when={props.setupMessage}>
        {(msg) => (
          <p
            role="status"
            aria-live="polite"
            class="shrink-0 border-t px-3 py-1.5 text-[11px] break-words [overflow-wrap:anywhere]"
            style={{
              "border-color": "var(--rule)",
              "background-color": "var(--surface-subtle)",
              color: "var(--ink)",
            }}
          >
            {msg()}
          </p>
        )}
      </Show>

      <Show when={showPopoverSpendStrip() ? props.spendSnapshot : null}>
        {(spend) => {
          const hasToday = () => spend().today.total_tokens > 0 || spend().today.cost_usd > 0;
          const todayHasUnpriced = () =>
            spend().daily.find((d) => d.date === spend().today_date)?.has_unpriced ?? false;
          const periodHasUnpriced = () =>
            spend().daily.some((d) => d.has_unpriced) ||
            spend().by_provider.some((p) => p.has_unpriced);
          const todayFmt = () =>
            formatSpendEstimate(
              spend().today.cost_usd,
              spend().today.total_tokens,
              todayHasUnpriced(),
            );
          const periodFmt = () =>
            formatSpendEstimate(
              spend().period.cost_usd,
              spend().period.total_tokens,
              periodHasUnpriced(),
            );
          const partialSuffix = () => (spend().has_partial_coverage ? " (partial)" : "");
          const partialSpoken = () =>
            spend().has_partial_coverage ? ", incomplete provider coverage" : "";
          return (
            <button
              type="button"
              data-testid="popover-spend-strip"
              onClick={() => props.onOpenSettings("spend")}
              class="pace-popover-spend shrink-0 cursor-pointer"
              aria-label={`Open Usage and Spend details: ${
                hasToday()
                  ? `Today ${formatTokensCompact(spend().today.total_tokens)} tokens, ${todayFmt().spoken}, ${spend().window_days} day ${formatTokensCompact(spend().period.total_tokens)} tokens, ${periodFmt().spoken}${partialSpoken()}`
                  : `${spend().window_days} day ${formatTokensCompact(spend().period.total_tokens)} tokens, ${periodFmt().spoken}${partialSpoken()}`
              }`}
            >
              <span class="pace-spend-num tabular-nums min-w-0 truncate">
                <Show
                  when={hasToday()}
                  fallback={
                    <>
                      <strong class="font-medium" style={{ color: "var(--ink)" }}>
                        {spend().window_days}d {formatTokensCompact(spend().period.total_tokens)}{" "}
                        tok
                      </strong>
                      <span>
                        {" "}
                        · {periodFmt().text}
                        {partialSuffix()}
                      </span>
                    </>
                  }
                >
                  <strong class="font-medium" style={{ color: "var(--ink)" }}>
                    Today {formatTokensCompact(spend().today.total_tokens)} tok
                  </strong>
                  <span> · {todayFmt().text}</span>
                </Show>
              </span>
              <span class="pace-spend-num tabular-nums shrink-0 whitespace-nowrap">
                <Show when={hasToday()} fallback={<span>Usage ›</span>}>
                  {spend().window_days}d {formatTokensCompact(spend().period.total_tokens)}
                  {partialSuffix()} ›
                </Show>
              </span>
            </button>
          );
        }}
      </Show>

      <footer
        class="flex shrink-0 items-center justify-between gap-2 border-t px-3 py-2 text-[11px]"
        style={{ "border-color": "var(--rule)", color: "var(--muted)" }}
      >
        <span
          class="min-w-0 truncate"
          title={snapshotHealth().footerTitle ?? undefined}
          style={{
            color:
              snapshotHealth().kind === "exhausted"
                ? "var(--crit)"
                : snapshotHealth().kind === "warning"
                  ? "var(--warn)"
                  : "var(--muted)",
          }}
        >
          {snapshotHealth().footerSummary}
          <Show when={snapshotHealth().footerDetailSuffix}>
            {(suffix) => <span class="sr-only"> {suffix()}</span>}
          </Show>
        </span>
        <button
          type="button"
          onClick={() => props.onOpenSettings("appearance")}
          class="pace-foot-link shrink-0 cursor-pointer"
        >
          Settings…
        </button>
      </footer>
    </div>
  );
}
