import { createEffect, createMemo, createSignal } from "solid-js";

export type BurnSeverity = "ok" | "warn" | "crit";

export interface BurnScrubberProps {
  samples: readonly number[];
  severity: BurnSeverity;
  label: string;
  heightPx?: number;
  onIndexChange?: (index: number, value: number) => void;
  valueText?: (index: number, value: number, total: number) => string;
}

const SVG_W = 300;
const SVG_H = 54;
const BASE_Y = 50;
const PLOT_H = 44;

function clampPct(value: number): number {
  return Math.min(100, Math.max(0, value));
}

function pointToCoords(samples: readonly number[], idx: number): { xPct: number; yPct: number } {
  const denom = Math.max(1, samples.length - 1);
  const clampedVal = clampPct(samples[idx] ?? 0);
  const xPct = (idx / denom) * 100;
  const yPct = ((BASE_Y - (clampedVal / 100) * PLOT_H) / SVG_H) * 100;
  return { xPct, yPct };
}

export function BurnScrubber(props: BurnScrubberProps) {
  const normalizedSamples = createMemo(() => {
    if (props.samples.length >= 2) {
      return props.samples.map(clampPct);
    }
    const single = clampPct(props.samples[0] ?? 0);
    return [single, single];
  });

  const [scrubbedIndex, setScrubbedIndex] = createSignal<number | null>(null);
  const activeIndex = createMemo(() => {
    const latest = Math.max(0, normalizedSamples().length - 1);
    const manual = scrubbedIndex();
    if (manual === null) {
      return latest;
    }
    return Math.max(0, Math.min(latest, manual));
  });
  let lastCommittedIndex: number | null = null;
  let graphRef: HTMLDivElement | undefined;

  // Follow the latest sample on refresh only if the user hasn't scrubbed earlier history.
  createEffect(
    () => {
      const pts = normalizedSamples();
      const idx = activeIndex();
      return {
        sig: pts.join(","),
        idx,
        val: pts[idx] ?? 0,
      };
    },
    ({ idx, val }, prev) => {
      if (prev === undefined) {
        lastCommittedIndex = idx;
        return;
      }
      if (idx !== lastCommittedIndex) {
        lastCommittedIndex = idx;
        setScrubbedIndex((cur) => (cur === null ? null : Math.min(cur, idx)));
        props.onIndexChange?.(idx, val);
      }
    },
  );

  const commitIndex = (nextRaw: number) => {
    const pts = normalizedSamples();
    const latest = Math.max(0, pts.length - 1);
    const clamped = Math.max(0, Math.min(latest, Math.round(nextRaw)));
    lastCommittedIndex = clamped;
    setScrubbedIndex(clamped >= latest ? null : clamped);
    props.onIndexChange?.(clamped, pts[clamped] ?? 0);
  };

  const strokeColor = () => {
    if (props.severity === "crit") return "var(--crit-fill)";
    if (props.severity === "warn") return "var(--warn-fill)";
    return "var(--accent)";
  };

  const polyPoints = createMemo(() => {
    const pts = normalizedSamples();
    const denom = Math.max(1, pts.length - 1);
    return pts
      .map((val, idx) => {
        const x = (idx / denom) * SVG_W;
        const y = BASE_Y - (val / 100) * PLOT_H;
        return `${x.toFixed(1)},${y.toFixed(1)}`;
      })
      .join(" ");
  });

  const activeCoords = createMemo(() => pointToCoords(normalizedSamples(), activeIndex()));

  const activeValueText = createMemo(() => {
    const pts = normalizedSamples();
    const idx = activeIndex();
    const val = Math.round(pts[idx] ?? 0);
    if (props.valueText) {
      return props.valueText(idx, val, pts.length);
    }
    const stamp = idx >= pts.length - 1 ? "Latest" : `Bucket ${idx + 1} of ${pts.length}`;
    return `${stamp}, ${val}% of peak`;
  });

  const scrubPointer = (clientX: number) => {
    if (!graphRef) return;
    const rect = graphRef.getBoundingClientRect();
    if (rect.width <= 0) return;
    const frac = Math.max(0, Math.min(1, (clientX - rect.left) / rect.width));
    const nextIdx = Math.round(frac * (normalizedSamples().length - 1));
    if (nextIdx !== activeIndex()) {
      commitIndex(nextIdx);
    }
  };

  return (
    <div
      ref={(el) => {
        graphRef = el;
      }}
      class="pace-scrub-graph"
      style={{ height: `${props.heightPx ?? 54}px` }}
      onPointerDown={(e) => {
        if (e.button !== 0) return;
        if (typeof e.currentTarget.setPointerCapture === "function") {
          try {
            e.currentTarget.setPointerCapture(e.pointerId);
          } catch {
            // Synthetic tests without active pointer id ignore capture cleanly.
          }
        }
        scrubPointer(e.clientX);
      }}
      onPointerMove={(e) => {
        if (
          typeof e.currentTarget.hasPointerCapture === "function" &&
          e.currentTarget.hasPointerCapture(e.pointerId)
        ) {
          scrubPointer(e.clientX);
        }
      }}
    >
      <svg
        viewBox={`0 0 ${SVG_W} ${SVG_H}`}
        preserveAspectRatio="none"
        class="block h-full w-full overflow-visible"
        aria-hidden="true"
      >
        <line x1="0" y1={BASE_Y} x2={SVG_W} y2={BASE_Y} stroke="var(--rule)" stroke-width="1" />
        <polygon
          points={`0,${BASE_Y} ${polyPoints()} ${SVG_W},${BASE_Y}`}
          fill={strokeColor()}
          opacity="0.085"
        />
        <polyline
          points={polyPoints()}
          fill="none"
          stroke={strokeColor()}
          stroke-width="1.5"
          stroke-linejoin="round"
          stroke-linecap="round"
          vector-effect="non-scaling-stroke"
        />
      </svg>

      <i aria-hidden="true" class="pace-scrub-cursor" style={{ left: `${activeCoords().xPct}%` }} />
      <i
        aria-hidden="true"
        class="pace-scrub-dot"
        style={{
          left: `${activeCoords().xPct}%`,
          top: `${activeCoords().yPct}%`,
        }}
      />

      <input
        type="range"
        min={0}
        max={Math.max(1, normalizedSamples().length - 1)}
        value={activeIndex()}
        aria-label={props.label}
        aria-valuetext={activeValueText()}
        class="pace-scrub-range"
        onInput={(e) => {
          commitIndex(Number(e.currentTarget.value));
        }}
      />
    </div>
  );
}
