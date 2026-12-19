import { Show } from "solid-js";
import type { QuotaWindow } from "../generated";
import {
  formatDurationOpt,
  formatPaceVerdict,
  formatWindowLabel,
  ratioToPercentRounded,
} from "../lib/format";

export interface BulletBarProps {
  providerName: string;
  window: QuotaWindow;
}

export function BulletBar(props: BulletBarProps) {
  const usedPct = () => ratioToPercentRounded(props.window.used);
  const usedBarPct = () => Math.min(Math.max(props.window.used, 0), 1) * 100;
  const elapsedPct = () => {
    const e = props.window.elapsed;
    if (e === null) return null;
    return Math.min(Math.max(e, 0), 1) * 100;
  };
  const baseLabel = () => formatWindowLabel(props.window.kind, null);
  const fullLabel = () => formatWindowLabel(props.window.kind, props.window.pool_label);
  const resetText = () => formatDurationOpt(props.window.resets_in_secs);
  const paceVerdict = () => formatPaceVerdict(props.window.pace, props.window.used);

  const ariaVerdict = () => {
    const w = props.window;
    const base = paceVerdict();
    if (w.cost_usd !== null && w.budget_usd !== null) {
      return `$${w.cost_usd.toFixed(2)}/$${w.budget_usd.toFixed(0)} · ${base}`;
    }
    return base;
  };

  const visualVerdict = () => {
    const w = props.window;
    const base = ariaVerdict();
    if (
      w.pace.kind === "burning_hot" &&
      Number.isFinite(w.pace.overrun_ratio) &&
      w.pace.overrun_ratio >= 1.1 &&
      w.pace.overrun_ratio < 10
    ) {
      return `${w.pace.overrun_ratio.toFixed(1)}× pace · ${base}`;
    }
    if (
      w.pace.kind === "on_pace" &&
      w.cost_usd === null &&
      Number.isFinite(w.pace.headroom) &&
      w.pace.headroom >= 0.01
    ) {
      return `${base} · ${Math.round(w.pace.headroom * 100)}% reserve`;
    }
    return base;
  };

  const leftNote = () => {
    if (props.window.pace.kind === "unknown" && props.window.used <= 0) {
      return null;
    }
    return `${Math.max(0, 100 - usedPct())}% left`;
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
    return "var(--muted)";
  };

  return (
    <div class="flex flex-col gap-1 py-1 text-xs">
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
          class="tabular-nums shrink-0 whitespace-nowrap text-right text-[11.5px]"
          style={{ color: "var(--muted)" }}
        >
          <strong class="font-semibold" style={{ color: statAccentColor() }}>
            {usedPct()}%
          </strong>
          {props.window.resets_in_secs !== null && <span> · {resetText()}</span>}
        </span>
      </div>

      <div
        role="meter"
        aria-label={`${props.providerName} ${fullLabel()} quota`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={usedPct()}
        aria-valuetext={
          props.window.resets_in_secs === null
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
          </Show>
          <div
            data-testid="bullet-fill"
            class="pace-bullet-fill"
            style={{
              width: `${usedBarPct()}%`,
              "background-color": fillColor(),
            }}
          />
        </div>
        <Show when={elapsedPct() !== null}>
          <div
            aria-hidden="true"
            title={`Time elapsed: ${Math.round(elapsedPct() ?? 0)}%`}
            data-over-fill={
              usedBarPct() > 0 && usedBarPct() >= (elapsedPct() ?? 0) ? "true" : "false"
            }
            class="pace-bullet-tick"
            style={{
              left: `${elapsedPct() ?? 0}%`,
            }}
          />
        </Show>
      </div>

      <div class="flex items-baseline justify-between gap-2 text-[11px]">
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
            <span class="tabular-nums shrink-0 whitespace-nowrap" style={{ color: "var(--muted)" }}>
              {note()}
            </span>
          )}
        </Show>
      </div>
    </div>
  );
}
