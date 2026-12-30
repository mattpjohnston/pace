import { Show } from "solid-js";
import type { QuotaWindow } from "../generated";
import {
  effectiveResetsInSecs as computeEffectiveResetsInSecs,
  formatDurationOpt,
  formatPaceVerdict,
  formatSustainableBurnRate,
  formatWindowLabel,
  ratioToPercentRounded,
} from "../lib/format";

export interface BulletBarProps {
  providerName: string;
  window: QuotaWindow;
  highlighted?: boolean;
  nowUnix?: number | undefined;
}

function formatUsdBudgetSpent(usd: number): string {
  if (!Number.isFinite(usd) || usd <= 0) return "$0.00";
  const tenthCents = Math.floor(usd * 10_000 + 0.5);
  const cents = Math.floor((tenthCents + 50) / 100);
  return `$${Math.floor(cents / 100)}.${String(cents % 100).padStart(2, "0")}`;
}

function formatUsdBudgetLimit(usd: number): string {
  if (!Number.isFinite(usd) || usd <= 0) return "$0";
  const tenthCents = Math.round(usd * 10_000);
  if (tenthCents === 0) return "$0";
  if (tenthCents % 10_000 === 0) return `$${tenthCents / 10_000}`;
  if (tenthCents % 100 === 0) return `$${(tenthCents / 10_000).toFixed(2)}`;
  return `$${(tenthCents / 10_000).toFixed(4).replace(/0+$/, "")}`;
}

export function BulletBar(props: BulletBarProps) {
  const usedPct = () => ratioToPercentRounded(props.window.used);
  const usedBarPct = () => Math.min(Math.max(props.window.used, 0), 1) * 100;
  const elapsedPct = () => {
    const e = props.window.elapsed;
    if (e === null) return null;
    return Math.min(Math.max(e, 0), 1) * 100;
  };
  const baseLabel = () => formatWindowLabel(props.window.kind, null, props.window.window_secs);
  const fullLabel = () =>
    formatWindowLabel(props.window.kind, props.window.pool_label, props.window.window_secs);
  const effectiveResetsInSecs = () =>
    props.nowUnix !== undefined
      ? computeEffectiveResetsInSecs(
          props.window.resets_in_secs,
          props.window.resets_at_unix_secs,
          props.nowUnix,
        )
      : props.window.resets_in_secs;
  const hasKnownReset = () =>
    effectiveResetsInSecs() !== null ||
    (props.window.resets_at_unix_secs !== null && props.window.resets_at_unix_secs !== undefined);
  const resetText = () => formatDurationOpt(effectiveResetsInSecs());
  const paceVerdict = () =>
    formatPaceVerdict(props.window.pace, props.window.used, hasKnownReset());

  const ariaVerdict = () => {
    const w = props.window;
    const base = paceVerdict();
    if (w.cost_usd !== null && w.budget_usd !== null) {
      return `${formatUsdBudgetSpent(w.cost_usd)}/${formatUsdBudgetLimit(w.budget_usd)} · ${base}`;
    }
    return base;
  };

  const visualVerdict = () => {
    const w = props.window;
    const base = ariaVerdict();
    if (
      w.pace.kind === "burning_hot" &&
      w.pace.overrun_ratio !== null &&
      w.pace.overrun_ratio !== undefined &&
      Number.isFinite(w.pace.overrun_ratio)
    ) {
      if (w.pace.overrun_ratio >= 9.95) {
        return `≥10× pace · ${base}`;
      }
      if (w.pace.overrun_ratio >= 1.05) {
        return `${w.pace.overrun_ratio.toFixed(1)}× pace · ${base}`;
      }
    }
    return base;
  };

  const leftNote = () => {
    if (props.window.pace.kind === "unknown" && props.window.used <= 0) {
      return null;
    }
    const rem = `${Math.max(0, 100 - usedPct())}% left`;
    const safe = formatSustainableBurnRate(props.window, effectiveResetsInSecs());
    return safe ? `${rem} · ${safe}` : rem;
  };

  const isHot = () => props.window.pace.kind === "burning_hot";
  const isExhausted = () => props.window.pace.kind === "exhausted";

  const fillColor = () => {
    if (isExhausted()) return "var(--crit-fill)";
    if (isHot()) return "var(--warn-fill)";
    return "var(--bar-neutral)";
  };

  const statAccentColor = () => {
    if (isExhausted()) return "var(--crit)";
    if (isHot()) return "var(--warn)";
    return "var(--ink)";
  };

  const verdictColor = () => {
    if (isExhausted()) return "var(--crit)";
    if (isHot()) return "var(--warn)";
    return "var(--muted-soft)";
  };

  return (
    <div
      class="pace-window-row flex flex-col gap-1 py-[3px] text-xs"
      data-highlighted={props.highlighted ? "true" : undefined}
    >
      <div class="flex items-baseline justify-between gap-2">
        <span class="tabular-nums min-w-0 truncate font-medium" style={{ color: "var(--ink)" }}>
          {baseLabel()}
          <Show when={props.window.pool_label}>
            {(pool) => (
              <span class="font-normal" style={{ color: "var(--muted)" }}>
                {" "}
                · {pool()}
              </span>
            )}
          </Show>
        </span>

        <span
          class="pace-reading-cols tabular-nums shrink-0 text-[11.5px]"
          style={{ color: "var(--muted)" }}
        >
          <strong class="pace-reading-pct font-medium" style={{ color: statAccentColor() }}>
            {usedPct()}%
          </strong>
          <span
            class="pace-reading-reset"
            aria-hidden={effectiveResetsInSecs() === null ? "true" : undefined}
          >
            {effectiveResetsInSecs() !== null ? `· ${resetText()}` : ""}
          </span>
        </span>
      </div>

      <div
        role="meter"
        aria-label={`${props.providerName} ${fullLabel()} quota`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={usedPct()}
        aria-valuetext={
          effectiveResetsInSecs() === null
            ? `${usedPct()}% used, ${ariaVerdict()}`
            : `${usedPct()}% used, resets ${resetText()}, ${ariaVerdict()}`
        }
        class="pace-meter-track"
      >
        <div class="pace-meter-clip">
          <Show when={elapsedPct() !== null}>
            <div
              aria-hidden="true"
              class="pace-bullet-elapsed"
              style={{ width: `${elapsedPct() ?? 0}%` }}
            />
            <div
              aria-hidden="true"
              title={`Time elapsed: ${Math.round(elapsedPct() ?? 0)}%`}
              data-layer="track"
              data-over-fill={
                usedBarPct() > 0 && usedBarPct() >= (elapsedPct() ?? 0) ? "true" : "false"
              }
              class="pace-bullet-tick pace-bullet-tick-track"
              style={{
                "--tick-pct": `${elapsedPct() ?? 0}%`,
              }}
            />
          </Show>
          <div
            data-testid="bullet-fill"
            class="pace-bullet-fill"
            style={{
              width: `${usedBarPct()}%`,
              "background-color": fillColor(),
            }}
          />
          <div
            aria-hidden="true"
            class="pace-tick-layer-fill"
            style={{
              "clip-path": `inset(0 ${100 - usedBarPct()}% 0 0)`,
            }}
          >
            <Show when={elapsedPct() !== null}>
              <div
                data-layer="fill"
                data-over-fill="true"
                class="pace-bullet-tick pace-bullet-tick-fill"
                style={{
                  "--tick-pct": `${elapsedPct() ?? 0}%`,
                }}
              />
            </Show>
          </div>
        </div>
      </div>

      <div class="flex items-baseline justify-between gap-2 text-[10.5px]">
        <span
          class={`tabular-nums flex min-w-0 items-center gap-1 truncate ${
            isHot() || isExhausted() ? "font-medium" : "font-normal"
          }`}
          style={{ color: verdictColor() }}
        >
          {isHot() && (
            <span aria-hidden="true" title="Ahead of pace">
              ▲
            </span>
          )}
          {isExhausted() && (
            <span aria-hidden="true" title="Exhausted">
              ×
            </span>
          )}
          <span class="truncate">{visualVerdict()}</span>
        </span>
        <Show when={leftNote()}>
          {(note) => (
            <span
              class="tabular-nums shrink-0 whitespace-nowrap"
              style={{ color: "var(--muted-soft)" }}
            >
              {note()}
            </span>
          )}
        </Show>
      </div>
    </div>
  );
}
