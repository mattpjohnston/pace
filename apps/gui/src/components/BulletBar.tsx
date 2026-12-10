import { Show } from "solid-js";
import type { QuotaWindow } from "../generated";
import { formatDurationOpt, formatPaceVerdict, formatWindowLabel } from "../lib/format";

export interface BulletBarProps {
  providerName: string;
  window: QuotaWindow;
}

export function BulletBar(props: BulletBarProps) {
  const usedPct = () => {
    if (props.window.used >= 1.0) return 100;
    return Math.min(99, Math.round(Math.max(props.window.used, 0) * 100));
  };
  const elapsedPct = () => {
    const e = props.window.elapsed;
    if (e === null) return null;
    return Math.min(Math.max(e, 0), 1) * 100;
  };
  const label = () => formatWindowLabel(props.window.kind, props.window.pool_label);
  const resetText = () => formatDurationOpt(props.window.resets_in_secs);
  const paceVerdict = () => formatPaceVerdict(props.window.pace);

  const verdictDisplay = () => {
    const w = props.window;
    const base = paceVerdict();
    if (w.cost_usd !== null && w.budget_usd !== null) {
      return `$${w.cost_usd.toFixed(2)}/$${w.budget_usd.toFixed(0)} · ${base}`;
    }
    return base;
  };

  const isHot = () => props.window.pace.kind === "burning_hot";
  const isExhausted = () => props.window.pace.kind === "exhausted";

  const fillColor = () => {
    if (isExhausted()) return "var(--crit)";
    if (isHot()) return "var(--warn)";
    return "var(--bar-neutral)";
  };

  const verdictColor = () => {
    if (isExhausted()) return "var(--crit)";
    if (isHot()) return "var(--warn)";
    return "var(--muted)";
  };

  return (
    <div class="grid grid-cols-[3.5rem_1fr_5.2rem_auto] items-center gap-2 py-0.5 text-xs">
      <span class="tabular-nums truncate" style={{ color: "var(--muted)" }}>
        {label()}
      </span>

      <div
        role="meter"
        aria-label={`${props.providerName} ${label()} quota`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={usedPct()}
        aria-valuetext={`${usedPct()}% used, resets ${resetText()}, ${verdictDisplay()}`}
        class="pace-meter-track relative h-2.5 w-full rounded-xs"
        style={{ "background-color": "var(--bar-track)" }}
      >
        <div
          class="h-full rounded-xs transition-[width] duration-150"
          style={{
            width: `${usedPct()}%`,
            "background-color": fillColor(),
          }}
        />
        <Show when={elapsedPct()}>
          {(pct) => (
            <div
              aria-hidden="true"
              title={`Time elapsed: ${Math.round(pct())}%`}
              class="absolute -top-0.5 -bottom-0.5 w-0.5 -translate-x-1/2"
              style={{
                left: `${pct()}%`,
                "background-color": "var(--ink)",
              }}
            />
          )}
        </Show>
      </div>

      <span class="tabular-nums text-right" style={{ color: "var(--ink)" }}>
        <span class="font-medium">{usedPct()}%</span>{" "}
        <span style={{ color: "var(--muted)" }}>· {resetText()}</span>
      </span>

      <span
        class="tabular-nums flex items-center justify-end gap-1 whitespace-nowrap text-right font-medium"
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
        <span>{verdictDisplay()}</span>
      </span>
    </div>
  );
}
