import type { QuotaWindow } from "../generated";
import { formatPaceVerdict, formatWindowLabel } from "../lib/format";

export interface BulletBarProps {
  providerName: string;
  window: QuotaWindow;
}

export function BulletBar(props: BulletBarProps) {
  const usedPct = () =>
    Math.round(Math.min(Math.max(props.window.used, 0), 1) * 100);
  const elapsedPct = () => Math.min(Math.max(props.window.elapsed, 0), 1) * 100;
  const label = () => formatWindowLabel(props.window.kind);
  const verdict = () => {
    const w = props.window;
    if (w.cost_usd !== null && w.budget_usd !== null) {
      return `$${w.cost_usd.toFixed(2)}/$${w.budget_usd.toFixed(0)}`;
    }
    return formatPaceVerdict(w.pace);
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
    <div class="grid grid-cols-[2.25rem_1fr_2.6rem_6.75rem] items-center gap-2 py-0.5 text-xs">
      <span class="tabular-nums" style={{ color: "var(--muted)" }}>
        {label()}
      </span>

      <div
        role="meter"
        aria-label={`${props.providerName} ${label()} quota`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={usedPct()}
        aria-valuetext={`${usedPct()}% used, ${verdict()}`}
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
        <div
          aria-hidden="true"
          title={`Time elapsed: ${Math.round(elapsedPct())}%`}
          class="absolute -top-0.5 -bottom-0.5 w-0.5 -translate-x-1/2"
          style={{
            left: `${elapsedPct()}%`,
            "background-color": "var(--ink)",
          }}
        />
      </div>

      <span
        class="tabular-nums text-right font-medium"
        style={{ color: "var(--ink)" }}
      >
        {usedPct()}%
      </span>

      <span
        class="tabular-nums flex items-center justify-end gap-1 truncate text-right font-medium"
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
        <span>{verdict()}</span>
      </span>
    </div>
  );
}
