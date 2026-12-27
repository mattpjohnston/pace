import { createEffect, createMemo, createSignal, For, Show } from "solid-js";
import type { DailySpendBucket, ProviderId, SpendSnapshot } from "../generated";
import type { SpendWindowDays } from "../lib/bridge";
import {
  buildTokenSplitSegments,
  formatSpendDateShort,
  formatSpendEstimate,
  formatTokensCompact,
  formatTokensPerMin,
  ratioToPercentRounded,
} from "../lib/format";
import { ProviderGlyph } from "./Icons";

export interface SpendPanelProps {
  spendSnapshot: SpendSnapshot | null;
  windowDays?: SpendWindowDays | undefined;
  refreshing?: boolean | undefined;
  errorMessage?: string | null | undefined;
  onRefreshSpend?: (() => void) | undefined;
  onChangeWindowDays?: ((days: SpendWindowDays) => void) | undefined;
  showPopoverSpend: boolean;
  onToggleShowPopoverSpend: (next: boolean) => void;
}

type BreakdownTab = "providers" | "models" | "projects";

const PERIOD_OPTIONS: ReadonlyArray<{ value: SpendWindowDays; label: string }> = [
  { value: 7, label: "7d" },
  { value: 30, label: "30d" },
  { value: 90, label: "90d" },
];

const BREAKDOWN_OPTIONS: ReadonlyArray<{ value: BreakdownTab; label: string }> = [
  { value: "providers", label: "Providers" },
  { value: "models", label: "Models" },
  { value: "projects", label: "Projects" },
];

function providerShortName(id: ProviderId): string {
  switch (id) {
    case "claude_pro":
      return "Claude";
    case "google_ultra":
      return "Gemini";
    case "chat_gpt_plus":
      return "Codex";
    case "open_code_go":
      return "OpenCode";
    case "grok_ultra":
      return "Grok";
    case "git_hub_copilot":
      return "Copilot";
  }
}

function dayMetric(day: DailySpendBucket): number {
  return day.total_tokens;
}

function formatDayProviderSplit(day: DailySpendBucket): string {
  if (day.by_provider.length === 0) {
    return "No logged activity";
  }
  const head = day.by_provider
    .slice(0, 3)
    .map((slice) => {
      const est = formatSpendEstimate(slice.cost_usd, slice.total_tokens, slice.has_unpriced).text;
      return `${providerShortName(slice.provider_id)} ${formatTokensCompact(slice.total_tokens)} (${est})`;
    })
    .join(" · ");
  const extra = day.by_provider.length - 3;
  return extra > 0 ? `${head} · +${extra} more` : head;
}

export function SpendPanel(props: SpendPanelProps) {
  const [breakdown, setBreakdown] = createSignal<BreakdownTab>("providers");
  const [hoveredDate, setHoveredDate] = createSignal<string | null>(null);
  const [selectedDate, setSelectedDate] = createSignal<string | null>(null);
  let chartRef: HTMLDivElement | undefined;

  const days = createMemo(() => props.spendSnapshot?.daily ?? []);

  // Keep scrubbed date selection valid across midnight window rollovers without resetting active days.
  createEffect(
    () => days().map((d) => d.date),
    (dates) => {
      const dateSet = new Set(dates);
      setHoveredDate((cur) => (cur !== null && dateSet.has(cur) ? cur : null));
      setSelectedDate((cur) => (cur !== null && dateSet.has(cur) ? cur : null));
    },
  );

  const maxDayMetric = createMemo(() => {
    let maxVal = 0;
    for (const d of days()) {
      const v = dayMetric(d);
      if (v > maxVal) {
        maxVal = v;
      }
    }
    return maxVal;
  });

  const peakDay = createMemo<DailySpendBucket | null>(() => {
    const list = days();
    let best: DailySpendBucket | null = null;
    let bestVal = 0;
    for (const d of list) {
      const v = dayMetric(d);
      if (v > bestVal) {
        bestVal = v;
        best = d;
      }
    }
    return best;
  });

  const findDateIdx = (date: string | null): number | null => {
    if (date === null) return null;
    const idx = days().findIndex((d) => d.date === date);
    return idx >= 0 ? idx : null;
  };
  const activeDayIdx = createMemo<number | null>(
    () => findDateIdx(hoveredDate()) ?? findDateIdx(selectedDate()),
  );
  const activeDay = createMemo<DailySpendBucket | null>(() => {
    const idx = activeDayIdx();
    if (idx === null) {
      return null;
    }
    return days()[idx] ?? null;
  });

  const indexFromClientX = (clientX: number): number | null => {
    const list = days();
    if (!chartRef || list.length === 0) {
      return null;
    }
    const rect = chartRef.getBoundingClientRect();
    if (rect.width <= 0) {
      return null;
    }
    const rel = Math.max(0, Math.min(0.999999, (clientX - rect.left) / rect.width));
    return Math.min(list.length - 1, Math.floor(rel * list.length));
  };

  const handleChartKeyDown = (event: KeyboardEvent) => {
    const list = days();
    if (list.length === 0) {
      return;
    }
    const current = activeDayIdx() ?? list.length - 1;
    let next = -1;
    if (event.key === "ArrowLeft" || event.key === "ArrowDown") {
      next = Math.max(0, current - 1);
    } else if (event.key === "ArrowRight" || event.key === "ArrowUp") {
      next = Math.min(list.length - 1, current + 1);
    } else if (event.key === "Home") {
      next = 0;
    } else if (event.key === "End") {
      next = list.length - 1;
    } else if (event.key === "Escape") {
      if (selectedDate() !== null || hoveredDate() !== null) {
        event.preventDefault();
        event.stopPropagation();
        setSelectedDate(null);
        setHoveredDate(null);
      }
      return;
    } else {
      return;
    }
    event.preventDefault();
    setHoveredDate(null);
    setSelectedDate(list[next]?.date ?? null);
  };

  const chartValueText = () => {
    const list = days();
    const idx = activeDayIdx() ?? Math.max(0, list.length - 1);
    const d = list[idx];
    if (!d) {
      return "No daily spend data";
    }
    const estText = formatSpendEstimate(d.cost_usd, d.total_tokens, d.has_unpriced).spoken;
    const estSuffix = d.has_estimated_allocation ? ", estimated daily split" : "";
    return `${formatSpendDateShort(d.date)}: ${formatTokensCompact(d.total_tokens)} tokens, ${estText}${estSuffix}`;
  };

  const maxProviderVal = createMemo(() => {
    const snap = props.spendSnapshot;
    if (!snap) return 0;
    return snap.by_provider.reduce((acc, p) => Math.max(acc, p.period_tokens), 0);
  });

  const maxModelVal = createMemo(() => {
    const snap = props.spendSnapshot;
    if (!snap) return 0;
    return snap.by_model.reduce((acc, m) => Math.max(acc, m.total_tokens), 0);
  });

  const maxProjectVal = createMemo(() => {
    const snap = props.spendSnapshot;
    if (!snap) return 0;
    return snap.by_project.reduce((acc, p) => Math.max(acc, p.total_tokens), 0);
  });

  const selectedWindowDays = (): SpendWindowDays => {
    if (props.windowDays !== undefined) {
      return props.windowDays;
    }
    const w = props.spendSnapshot?.window_days;
    if (w === 7 || w === 30 || w === 90) {
      return w;
    }
    return 30;
  };

  const activeBurnRate = (): number | null => {
    const rate = props.spendSnapshot?.recent_tokens_per_min;
    return typeof rate === "number" && Number.isFinite(rate) && rate > 0 ? rate : null;
  };

  const handlePeriodKeyDown = (event: KeyboardEvent, idx: number) => {
    const vals = PERIOD_OPTIONS.map((o) => o.value);
    let next = -1;
    if (event.key === "ArrowRight" || event.key === "ArrowDown") {
      next = (idx + 1) % vals.length;
    } else if (event.key === "ArrowLeft" || event.key === "ArrowUp") {
      next = (idx - 1 + vals.length) % vals.length;
    } else if (event.key === "Home") {
      next = 0;
    } else if (event.key === "End") {
      next = vals.length - 1;
    } else {
      return;
    }
    event.preventDefault();
    const target = vals[next];
    if (target !== undefined) {
      props.onChangeWindowDays?.(target);
      const currentTarget = event.currentTarget;
      if (currentTarget instanceof HTMLElement) {
        const group = currentTarget.closest('[role="radiogroup"]');
        group?.querySelectorAll<HTMLElement>('[role="radio"]').item(next)?.focus();
      }
    }
  };

  const handleBreakdownKeyDown = (event: KeyboardEvent, idx: number) => {
    const vals = BREAKDOWN_OPTIONS.map((o) => o.value);
    let next = -1;
    if (event.key === "ArrowRight" || event.key === "ArrowDown") {
      next = (idx + 1) % vals.length;
    } else if (event.key === "ArrowLeft" || event.key === "ArrowUp") {
      next = (idx - 1 + vals.length) % vals.length;
    } else if (event.key === "Home") {
      next = 0;
    } else if (event.key === "End") {
      next = vals.length - 1;
    } else {
      return;
    }
    event.preventDefault();
    const target = vals[next];
    if (target) {
      setBreakdown(target);
      const currentTarget = event.currentTarget;
      if (currentTarget instanceof HTMLElement) {
        const group = currentTarget.closest('[role="radiogroup"]');
        group?.querySelectorAll<HTMLElement>('[role="radio"]').item(next)?.focus();
      }
    }
  };

  return (
    <div id="settings-panel-spend" role="tabpanel" aria-labelledby="settings-tab-spend">
      <div class="mb-3.5 flex flex-wrap items-center justify-between gap-2">
        <div class="flex min-w-0 items-baseline gap-2">
          <h1 class="text-[15px] font-semibold tracking-tight">Usage &amp; Spend</h1>
          <Show when={activeBurnRate()}>
            {(rate) => (
              <span
                data-testid="spend-active-rate"
                class="pace-spend-num tabular-nums shrink-0 text-[11px]"
                style={{ color: "var(--muted)" }}
              >
                {formatTokensPerMin(rate())}
              </span>
            )}
          </Show>
        </div>
        <div class="flex shrink-0 items-center gap-1.5">
          <Show when={props.onChangeWindowDays}>
            <div role="radiogroup" aria-label="Spend lookback period" class="pace-segmented">
              <For each={PERIOD_OPTIONS}>
                {(opt, idx) => (
                  <button
                    type="button"
                    role="radio"
                    aria-checked={selectedWindowDays() === opt.value ? "true" : "false"}
                    tabindex={selectedWindowDays() === opt.value ? 0 : -1}
                    onClick={() => props.onChangeWindowDays?.(opt.value)}
                    onKeyDown={(e) => handlePeriodKeyDown(e, idx())}
                    class="pace-seg-btn cursor-pointer"
                  >
                    {opt.label}
                  </button>
                )}
              </For>
            </div>
          </Show>
          <Show when={props.onRefreshSpend}>
            <button
              type="button"
              disabled={Boolean(props.refreshing)}
              onClick={() => props.onRefreshSpend?.()}
              class="pace-btn min-h-6 shrink-0 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium disabled:cursor-default disabled:opacity-60"
            >
              {props.refreshing ? "Scanning…" : "Refresh"}
            </button>
          </Show>
        </div>
      </div>

      <Show when={props.errorMessage && props.spendSnapshot}>
        <div
          role="alert"
          class="mb-3 rounded-lg border px-2.5 py-1.5 text-xs"
          style={{
            "border-color": "var(--warn)",
            "background-color": "var(--group)",
            color: "var(--warn)",
          }}
        >
          Spend refresh failed (showing previous scan): {props.errorMessage}
        </div>
      </Show>

      <Show
        when={props.spendSnapshot}
        fallback={
          <Show
            when={props.errorMessage}
            fallback={
              <div class="pace-s-group py-4 text-xs" style={{ color: "var(--muted)" }}>
                {props.refreshing
                  ? "Scanning local session logs for token usage & spend…"
                  : "Spend telemetry has not loaded yet."}
              </div>
            }
          >
            {(err) => (
              <div
                role="alert"
                class="pace-s-group flex items-center justify-between gap-2 py-3 text-xs"
                style={{ color: "var(--warn)" }}
              >
                <span class="min-w-0 break-words [overflow-wrap:anywhere]">
                  Unable to load spend telemetry: {err()}
                </span>
                <Show when={props.onRefreshSpend}>
                  <button
                    type="button"
                    onClick={() => props.onRefreshSpend?.()}
                    class="pace-btn min-h-6 shrink-0 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium"
                  >
                    Retry
                  </button>
                </Show>
              </div>
            )}
          </Show>
        }
      >
        {(snap) => {
          const hasData = () =>
            snap().period.total_tokens > 0 ||
            snap().period.cost_usd > 0 ||
            snap().by_provider.length > 0;
          const periodLabel = () =>
            `${snap().window_days} days${snap().has_partial_coverage ? " (partial)" : ""}`;
          const midIdx = () => Math.floor(days().length / 2);
          const todayHasUnpriced = () =>
            days().find((d) => d.date === snap().today_date)?.has_unpriced ?? false;
          const periodHasUnpriced = () =>
            days().some((d) => d.has_unpriced) || snap().by_provider.some((p) => p.has_unpriced);
          const weekHasUnpriced = () =>
            days()
              .slice(-7)
              .some((d) => d.has_unpriced) ||
            (snap().window_days < 7 && snap().has_unpriced_models);
          const todayEst = () =>
            formatSpendEstimate(
              snap().today.cost_usd,
              snap().today.total_tokens,
              todayHasUnpriced(),
              true,
            );
          const weekEst = () =>
            formatSpendEstimate(
              snap().last_7d.cost_usd,
              snap().last_7d.total_tokens,
              weekHasUnpriced(),
              true,
            );
          const periodEst = () =>
            formatSpendEstimate(
              snap().period.cost_usd,
              snap().period.total_tokens,
              periodHasUnpriced(),
              true,
            );

          const partialNames = () =>
            snap()
              .partial_providers.map((id) => providerShortName(id))
              .join(", ");
          const coverageSummary = () => {
            const count = snap().by_provider.length;
            const provWord = count === 1 ? "provider" : "providers";
            const names = partialNames();
            const partialSuffix =
              snap().partial_providers.length > 0
                ? ` · ${snap().partial_providers.length} partial (${names})`
                : "";
            return `Local CLI logs only · ${count} ${provWord} observed${partialSuffix}`;
          };

          return (
            <>
              <Show when={snap().has_partial_coverage}>
                <div
                  role="status"
                  data-testid="spend-partial-notice"
                  class="mb-3 rounded-lg border px-2.5 py-1.5 text-xs"
                  style={{
                    "border-color": "var(--warn)",
                    "background-color": "var(--group)",
                    color: "var(--warn)",
                  }}
                >
                  Incomplete spend coverage{partialNames() ? ` (${partialNames()})` : ""}: one or
                  more provider spend probes failed or returned partial windows.
                </div>
              </Show>
              <Show
                when={hasData()}
                fallback={
                  <div class="pace-s-group py-4 text-xs" style={{ color: "var(--muted)" }}>
                    <p class="font-medium" style={{ color: "var(--ink)" }}>
                      No local token logs found in the last {snap().window_days} days.
                    </p>
                    <p class="mt-1 leading-relaxed">
                      Session logs from Claude Code, Codex, Gemini (Antigravity), GitHub Copilot,
                      Grok, and OpenCode appear here automatically as you work.
                    </p>
                  </div>
                }
              >
                <p
                  data-testid="spend-coverage-summary"
                  class="mb-2 text-[11px]"
                  style={{ color: "var(--muted)" }}
                >
                  {coverageSummary()}
                </p>
                {/* Token-First KPI Summary Strip */}
                <div
                  class="pace-spend-kpi-grid"
                  data-testid="spend-kpi-grid"
                  data-cols={snap().window_days === 7 || snap().window_days === 1 ? "3" : "4"}
                >
                  <div class="pace-spend-kpi">
                    <span class="pace-spend-kpi-label">Today</span>
                    <strong class="pace-spend-kpi-val pace-spend-num tabular-nums">
                      {formatTokensCompact(snap().today.total_tokens)} tok
                    </strong>
                    <span class="pace-spend-kpi-sub pace-spend-num tabular-nums">
                      {todayEst().text}
                      <Show when={todayEst().hasPartialQualification}>
                        <span class="sr-only"> (excludes unpriced models)</span>
                      </Show>
                    </span>
                  </div>
                  <Show when={snap().window_days !== 7}>
                    <div class="pace-spend-kpi">
                      <span class="pace-spend-kpi-label">7 days</span>
                      <strong class="pace-spend-kpi-val pace-spend-num tabular-nums">
                        {formatTokensCompact(snap().last_7d.total_tokens)} tok
                      </strong>
                      <span class="pace-spend-kpi-sub pace-spend-num tabular-nums">
                        {weekEst().text}
                        <Show when={weekEst().hasPartialQualification}>
                          <span class="sr-only"> (excludes unpriced models)</span>
                        </Show>
                      </span>
                    </div>
                  </Show>
                  <Show when={snap().window_days !== 1}>
                    <div class="pace-spend-kpi">
                      <span class="pace-spend-kpi-label">{periodLabel()}</span>
                      <strong class="pace-spend-kpi-val pace-spend-num tabular-nums">
                        {formatTokensCompact(snap().period.total_tokens)} tok
                      </strong>
                      <span class="pace-spend-kpi-sub pace-spend-num tabular-nums">
                        {periodEst().text}
                        <Show when={periodEst().hasPartialQualification}>
                          <span class="sr-only"> (excludes unpriced models)</span>
                        </Show>
                      </span>
                    </div>
                  </Show>
                  <div class="pace-spend-kpi">
                    <span class="pace-spend-kpi-label">Cache hit</span>
                    <strong class="pace-spend-kpi-val pace-spend-num tabular-nums">
                      {snap().period.cache_hit_ratio !== null
                        ? `${ratioToPercentRounded(snap().period.cache_hit_ratio ?? 0)}%`
                        : "—"}
                    </strong>
                    <span class="pace-spend-kpi-sub pace-spend-num tabular-nums">
                      {formatTokensCompact(snap().period.tokens.cache_read)} cached
                    </span>
                  </div>
                </div>

                {/* Daily Rectilinear Bar Chart */}
                <div class="pace-s-group-label">Daily Activity</div>
                <div class="pace-live-well">
                  <div
                    class="pace-spend-readout mb-2 flex min-h-4 items-center justify-between gap-2 text-[11px] leading-4"
                    data-testid="spend-chart-readout"
                  >
                    <Show
                      when={activeDay()}
                      fallback={
                        <div class="flex w-full flex-wrap items-center justify-between gap-x-2 gap-y-0.5">
                          <span class="shrink-0 font-medium" style={{ color: "var(--ink)" }}>
                            Last {snap().window_days} days
                          </span>
                          <span
                            class="pace-spend-num tabular-nums"
                            style={{ color: "var(--muted)" }}
                          >
                            {(() => {
                              const pk = peakDay();
                              if (!pk) return "No activity";
                              const est = formatSpendEstimate(
                                pk.cost_usd,
                                pk.total_tokens,
                                pk.has_unpriced,
                              ).text;
                              return `Peak ${formatTokensCompact(pk.total_tokens)} tok (${est}) · ${formatSpendDateShort(pk.date)}`;
                            })()}
                          </span>
                        </div>
                      }
                    >
                      {(day) => {
                        const dayEst = () =>
                          formatSpendEstimate(
                            day().cost_usd,
                            day().total_tokens,
                            day().has_unpriced,
                          );
                        return (
                          <div class="pace-spend-readout-row flex w-full items-center justify-between gap-x-2 gap-y-0.5">
                            <span
                              class="pace-spend-num tabular-nums shrink-0 font-medium"
                              style={{ color: "var(--ink)" }}
                            >
                              {formatSpendDateShort(day().date)} ·{" "}
                              {formatTokensCompact(day().total_tokens)} tok · {dayEst().text}
                              <Show when={dayEst().hasPartialQualification}>
                                <span class="sr-only"> (excludes unpriced models)</span>
                              </Show>
                              {day().has_estimated_allocation ? " · est." : ""}
                            </span>
                            <span
                              class="pace-spend-num tabular-nums min-w-0 truncate text-[10.5px]"
                              style={{ color: "var(--muted)" }}
                            >
                              {formatDayProviderSplit(day())}
                            </span>
                          </div>
                        );
                      }}
                    </Show>
                  </div>

                  <div
                    ref={(el) => {
                      chartRef = el;
                    }}
                    role="slider"
                    tabindex={0}
                    aria-label="Daily spend activity chart"
                    aria-valuemin={1}
                    aria-valuemax={Math.max(1, days().length)}
                    aria-valuenow={(activeDayIdx() ?? Math.max(0, days().length - 1)) + 1}
                    aria-valuetext={chartValueText()}
                    data-testid="spend-daily-chart"
                    class="pace-spend-bars"
                    onPointerMove={(e) => {
                      const idx = indexFromClientX(e.clientX);
                      if (idx !== null) {
                        setHoveredDate(days()[idx]?.date ?? null);
                      }
                    }}
                    onPointerDown={(e) => {
                      const idx = indexFromClientX(e.clientX);
                      // Focus before updating selection so Solid 2 deferred writes never let
                      // onFocus overwrite the clicked day with today.
                      e.currentTarget.focus();
                      if (idx !== null) {
                        setSelectedDate(days()[idx]?.date ?? null);
                        setHoveredDate(null);
                      }
                    }}
                    onPointerLeave={() => setHoveredDate(null)}
                    onKeyDown={handleChartKeyDown}
                    onFocus={() => {
                      const list = days();
                      if (list.length > 0) {
                        setSelectedDate((cur) => cur ?? list[list.length - 1]?.date ?? null);
                      }
                    }}
                    onBlur={() => setSelectedDate(null)}
                  >
                    <For each={days()}>
                      {(day, index) => {
                        const unpricedOnly = () =>
                          day.cost_usd <= 0 && day.total_tokens > 0 && Boolean(day.has_unpriced);
                        const pct = () => {
                          const maxVal = maxDayMetric();
                          const v = dayMetric(day);
                          if (maxVal <= 0 || v <= 0) return 0;
                          return Math.max(4, Math.round((v / maxVal) * 100));
                        };
                        const isActive = () => activeDayIdx() === index();
                        const isToday = () => day.date === snap().today_date;
                        return (
                          <div
                            class="pace-spend-bar-col"
                            data-active={isActive() ? "true" : "false"}
                            data-today={isToday() ? "true" : "false"}
                            data-unpriced={unpricedOnly() ? "true" : "false"}
                            data-estimated={day.has_estimated_allocation ? "true" : "false"}
                          >
                            <div
                              class="pace-spend-bar-fill"
                              style={{
                                height: `${pct()}%`,
                                opacity: pct() === 0 ? 0.25 : 1,
                              }}
                            />
                          </div>
                        );
                      }}
                    </For>
                  </div>

                  <Show when={days().length > 0}>
                    <div
                      class="pace-spend-num mt-1.5 flex items-center justify-between text-[10px] tabular-nums"
                      style={{ color: "var(--muted-soft)" }}
                    >
                      <span>{formatSpendDateShort(days()[0]?.date ?? "")}</span>
                      <Show when={days().length >= 5}>
                        <span>{formatSpendDateShort(days()[midIdx()]?.date ?? "")}</span>
                      </Show>
                      <span>{formatSpendDateShort(days()[days().length - 1]?.date ?? "")}</span>
                    </div>
                  </Show>
                  <div
                    data-testid="spend-token-split"
                    class="mt-2 flex min-h-4 flex-wrap items-baseline gap-x-2.5 gap-y-0.5 border-t pt-1.5 text-[10.5px]"
                    style={{ "border-color": "var(--rule)", color: "var(--muted)" }}
                  >
                    {(() => {
                      const scrubbed = activeDay();
                      const scopeLabel = scrubbed
                        ? formatSpendDateShort(scrubbed.date)
                        : `${snap().window_days}d split`;
                      const tokens = scrubbed ? scrubbed.tokens : snap().period.tokens;
                      const isEmpty = scrubbed
                        ? scrubbed.total_tokens === 0
                        : snap().period.total_tokens === 0;
                      const segments = buildTokenSplitSegments(tokens);
                      return (
                        <>
                          <span class="shrink-0 font-medium" style={{ color: "var(--ink)" }}>
                            {scopeLabel}
                          </span>
                          <Show when={!isEmpty} fallback={<span>No tokens logged</span>}>
                            <For each={segments}>
                              {(seg) => (
                                <span class="inline-flex items-baseline gap-1 whitespace-nowrap">
                                  <span>{seg.label}</span>
                                  <span
                                    class="pace-spend-num tabular-nums"
                                    style={{ color: "var(--ink)" }}
                                  >
                                    {seg.value}
                                  </span>
                                </span>
                              )}
                            </For>
                          </Show>
                        </>
                      );
                    })()}
                  </div>
                  <Show when={snap().has_estimated_daily}>
                    <p
                      data-testid="spend-estimated-note"
                      class="mt-1 text-[10.5px]"
                      style={{ color: "var(--muted)" }}
                    >
                      Historical OpenCode daily bars are step-weighted estimates from aggregate
                      windows.
                    </p>
                  </Show>
                </div>

                {/* Breakdown Section */}
                <div class="mt-3.5 mb-2 flex items-center justify-between gap-2">
                  <div class="pace-s-group-label m-0">Breakdown</div>
                  <div
                    role="radiogroup"
                    aria-label="Spend breakdown grouping"
                    class="pace-segmented"
                  >
                    <For each={BREAKDOWN_OPTIONS}>
                      {(opt, idx) => (
                        <button
                          type="button"
                          role="radio"
                          aria-checked={breakdown() === opt.value ? "true" : "false"}
                          tabindex={breakdown() === opt.value ? 0 : -1}
                          onClick={() => setBreakdown(opt.value)}
                          onKeyDown={(e) => handleBreakdownKeyDown(e, idx())}
                          class="pace-seg-btn cursor-pointer"
                        >
                          {opt.label}
                        </button>
                      )}
                    </For>
                  </div>
                </div>

                <div class="pace-s-group" data-testid="spend-breakdown-list">
                  <Show when={breakdown() === "providers"}>
                    <For each={snap().by_provider}>
                      {(prov) => {
                        const pct = () => {
                          const maxVal = maxProviderVal();
                          if (maxVal <= 0 || prov.period_tokens <= 0) return 0;
                          return Math.max(2, Math.round((prov.period_tokens / maxVal) * 100));
                        };
                        const est = () =>
                          formatSpendEstimate(
                            prov.period_cost_usd,
                            prov.period_tokens,
                            prov.has_unpriced,
                            true,
                          );
                        return (
                          <div class="pace-spend-row">
                            <div class="flex min-w-0 items-baseline justify-between gap-2">
                              <span class="inline-flex min-w-0 items-center gap-1.5 text-[12px] font-medium">
                                <span style={{ color: "var(--muted)" }}>
                                  <ProviderGlyph id={prov.provider_id} class="h-3.5 w-3.5" />
                                </span>
                                <span class="truncate">
                                  {prov.display_name}
                                  {prov.has_partial_coverage ? " (partial)" : ""}
                                </span>
                              </span>
                              <span class="pace-spend-num tabular-nums shrink-0 text-[11.5px]">
                                <strong class="font-medium">
                                  {formatTokensCompact(prov.period_tokens)} tok
                                </strong>
                                <span style={{ color: "var(--muted)" }}>
                                  {" "}
                                  · {est().text}
                                  <Show when={est().hasPartialQualification}>
                                    <span class="sr-only"> (excludes unpriced models)</span>
                                  </Show>
                                  {prov.cache_hit_ratio !== null
                                    ? ` · ${ratioToPercentRounded(prov.cache_hit_ratio)}% cache`
                                    : ""}
                                </span>
                              </span>
                            </div>
                            <div class="pace-spend-bar-track" aria-hidden="true">
                              <div class="pace-spend-bar-meter" style={{ width: `${pct()}%` }} />
                            </div>
                          </div>
                        );
                      }}
                    </For>
                  </Show>

                  <Show when={breakdown() === "models"}>
                    <For each={snap().by_model}>
                      {(item) => {
                        const pct = () => {
                          const maxVal = maxModelVal();
                          if (maxVal <= 0 || item.total_tokens <= 0) return 0;
                          return Math.max(2, Math.round((item.total_tokens / maxVal) * 100));
                        };
                        const est = () =>
                          formatSpendEstimate(
                            item.cost_usd,
                            item.total_tokens,
                            item.has_unpriced || !item.priced,
                            true,
                          );
                        return (
                          <div class="pace-spend-row">
                            <div class="flex min-w-0 items-baseline justify-between gap-2">
                              <span class="inline-flex min-w-0 items-center gap-1.5">
                                <code class="min-w-0 truncate font-mono text-[11px]">
                                  {item.model}
                                </code>
                                <span
                                  class="shrink-0 text-[10px]"
                                  style={{ color: "var(--muted-soft)" }}
                                >
                                  {providerShortName(item.provider_id)}
                                </span>
                              </span>
                              <span class="pace-spend-num tabular-nums shrink-0 text-[11.5px]">
                                <strong class="font-medium">
                                  {formatTokensCompact(item.total_tokens)} tok
                                </strong>
                                <span style={{ color: "var(--muted)" }}>
                                  {" "}
                                  · {est().text}
                                  <Show when={est().hasPartialQualification}>
                                    <span class="sr-only"> (excludes unpriced models)</span>
                                  </Show>
                                </span>
                              </span>
                            </div>
                            <div class="pace-spend-bar-track" aria-hidden="true">
                              <div class="pace-spend-bar-meter" style={{ width: `${pct()}%` }} />
                            </div>
                          </div>
                        );
                      }}
                    </For>
                  </Show>

                  <Show when={breakdown() === "projects"}>
                    <For each={snap().by_project}>
                      {(proj) => {
                        const pct = () => {
                          const maxVal = maxProjectVal();
                          if (maxVal <= 0 || proj.total_tokens <= 0) return 0;
                          return Math.max(2, Math.round((proj.total_tokens / maxVal) * 100));
                        };
                        const est = () =>
                          formatSpendEstimate(
                            proj.cost_usd,
                            proj.total_tokens,
                            proj.has_unpriced,
                            true,
                          );
                        return (
                          <div class="pace-spend-row">
                            <div class="flex min-w-0 items-baseline justify-between gap-2">
                              <span class="inline-flex min-w-0 items-center gap-1.5">
                                <code class="min-w-0 truncate font-mono text-[11.5px] font-medium">
                                  {proj.project}
                                </code>
                                <span
                                  class="shrink-0 text-[10px]"
                                  style={{ color: "var(--muted-soft)" }}
                                >
                                  {proj.providers.map(providerShortName).join(", ")}
                                </span>
                              </span>
                              <span class="pace-spend-num tabular-nums shrink-0 text-[11.5px]">
                                <strong class="font-medium">
                                  {formatTokensCompact(proj.total_tokens)} tok
                                </strong>
                                <span style={{ color: "var(--muted)" }}>
                                  {" "}
                                  · {est().text}
                                  <Show when={est().hasPartialQualification}>
                                    <span class="sr-only"> (excludes unpriced models)</span>
                                  </Show>
                                </span>
                              </span>
                            </div>
                            <div class="pace-spend-bar-track" aria-hidden="true">
                              <div class="pace-spend-bar-meter" style={{ width: `${pct()}%` }} />
                            </div>
                          </div>
                        );
                      }}
                    </For>
                  </Show>
                </div>
              </Show>
            </>
          );
        }}
      </Show>

      {/* Popover visibility preference */}
      <div class="pace-s-group-label">Popover Display</div>
      <div class="pace-s-group">
        <div class="pace-s-row">
          <div>
            Today&apos;s usage strip
            <span class="pace-s-sub">
              Opt-in daily tokens &amp; API-estimate line in the popover (off by default)
            </span>
          </div>
          <button
            type="button"
            role="switch"
            aria-label="Show today's spend in popover"
            aria-checked={props.showPopoverSpend ? "true" : "false"}
            onClick={() => props.onToggleShowPopoverSpend(!props.showPopoverSpend)}
            class="pace-switch shrink-0 cursor-pointer"
          >
            <span class="pace-switch-thumb" aria-hidden="true" />
          </button>
        </div>
      </div>

      <p class="pace-s-note">
        {props.spendSnapshot?.pricing_note ??
          "API-equivalent estimate from local session logs — aggregates token metadata only; never persists prompts or secrets."}
        {props.spendSnapshot?.has_unpriced_models &&
        !(props.spendSnapshot?.pricing_note ?? "").includes("$0")
          ? " Models without known API pricing are counted in tokens at $0."
          : ""}
      </p>
    </div>
  );
}
