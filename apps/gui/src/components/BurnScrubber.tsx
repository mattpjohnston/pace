import { createEffect, createMemo, createSignal, For, Show } from "solid-js";
import type { AllowanceHistoryPoint } from "../generated";
import {
  formatHistoryValueText,
  resolveComparisonSampleAtTimestamp,
  resolveHistoryIndexForTimestamp,
} from "../lib/format";

export type BurnSeverity = "ok" | "warn" | "crit";

export interface BurnScrubberTimeBounds {
  minTs: number;
  maxTs: number;
}

export interface BurnScrubberProps {
  samples: readonly number[];
  historyPoints?: readonly AllowanceHistoryPoint[] | undefined;
  referenceNowUnix?: number | undefined;
  timeBounds?: BurnScrubberTimeBounds | undefined;
  highlightTimestamp?: number | null | undefined;
  onHighlightTimestamp?: ((observedAtUnix: number) => void) | undefined;
  hideInput?: boolean | undefined;
  neutralStroke?: boolean | undefined;
  severity: BurnSeverity;
  label: string;
  heightPx?: number;
  onIndexChange?: (index: number, value: number) => void;
  onHistoryTimestampChange?: (observedAtUnix: number | null) => void;
  valueText?: (index: number, value: number, total: number) => string;
}

const SVG_W = 300;
const SVG_H = 54;
const BASE_Y = 50;
const PLOT_H = 44;

function clampPct(value: number): number {
  return Math.min(100, Math.max(0, value));
}

function clamp01(value: number): number {
  return Math.min(1, Math.max(0, value));
}

function pointToCoords(
  samples: readonly number[],
  idx: number,
  xFracs?: readonly number[] | null,
): { xPct: number; yPct: number } {
  const denom = Math.max(1, samples.length - 1);
  const clampedVal = clampPct(samples[idx] ?? 0);
  const xFrac = xFracs?.[idx] ?? idx / denom;
  const xPct = clamp01(xFrac) * 100;
  const yPct = ((BASE_Y - (clampedVal / 100) * PLOT_H) / SVG_H) * 100;
  return { xPct, yPct };
}

export function BurnScrubber(props: BurnScrubberProps) {
  const activeHistory = createMemo<readonly AllowanceHistoryPoint[] | null>(() =>
    props.historyPoints && props.historyPoints.length >= 2 ? props.historyPoints : null,
  );

  const isExternallyHighlighted = createMemo(
    () =>
      activeHistory() !== null &&
      props.highlightTimestamp !== undefined &&
      props.highlightTimestamp !== null,
  );

  const effectiveTimeBounds = createMemo<BurnScrubberTimeBounds | null>(() => {
    const history = activeHistory();
    if (!history) {
      return null;
    }
    if (props.timeBounds) {
      return props.timeBounds;
    }
    const firstTs = history[0]?.observed_at_unix_secs ?? 0;
    const lastTs = history[history.length - 1]?.observed_at_unix_secs ?? firstTs;
    return { minTs: firstTs, maxTs: lastTs };
  });

  const externalResolution = createMemo(() => {
    const history = activeHistory();
    const targetTs = props.highlightTimestamp;
    if (!history || targetTs === undefined || targetTs === null) {
      return null;
    }
    return resolveComparisonSampleAtTimestamp(history, targetTs);
  });

  const normalizedSamples = createMemo(() => {
    const history = activeHistory();
    if (history) {
      return history.map((pt) => clampPct(pt.used_percent));
    }
    if (props.samples.length >= 2) {
      return props.samples.map(clampPct);
    }
    const single = clampPct(props.samples[0] ?? 0);
    return [single, single];
  });

  const [scrubbedIndex, setScrubbedIndex] = createSignal<number | null>(null);
  const [scrubbedTimestamp, setScrubbedTimestamp] = createSignal<number | null>(null);
  const activeIndex = createMemo(() => {
    const history = activeHistory();
    const extRes = externalResolution();
    if (extRes) {
      return extRes.kind === "sample" ? extRes.index : Math.max(0, (history?.length ?? 1) - 1);
    }
    if (history) {
      const latest = Math.max(0, history.length - 1);
      const resolved = resolveHistoryIndexForTimestamp(history, scrubbedTimestamp());
      return resolved === null ? latest : resolved;
    }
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
  // In history mode, anchor the scrubbed point to its observation timestamp so full-ring
  // evictions keep the readout pinned to the exact sample the user inspected.
  createEffect(
    () => {
      const external = isExternallyHighlighted();
      const history = activeHistory();
      const pts = normalizedSamples();
      const idx = activeIndex();
      const pinnedTs = scrubbedTimestamp();
      return {
        external,
        hasHistory: history !== null,
        firstTs: history?.[0]?.observed_at_unix_secs ?? null,
        lastTs: history?.[history.length - 1]?.observed_at_unix_secs ?? null,
        pinnedTs,
        hasExactPinned:
          history !== null &&
          pinnedTs !== null &&
          history.some((pt) => pt.observed_at_unix_secs === pinnedTs),
        sig: pts.join(","),
        idx,
        val: pts[idx] ?? 0,
      };
    },
    (state, prev) => {
      if (state.external) {
        return;
      }
      if (prev === undefined) {
        lastCommittedIndex = state.idx;
        return;
      }
      if (!state.hasHistory && state.pinnedTs !== null) {
        setScrubbedTimestamp(null);
        props.onHistoryTimestampChange?.(null);
      } else if (state.hasHistory && !prev.hasHistory) {
        setScrubbedIndex(null);
      } else if (state.hasHistory && state.pinnedTs !== null && !state.hasExactPinned) {
        if (state.firstTs !== null && state.pinnedTs < state.firstTs) {
          setScrubbedTimestamp(state.firstTs);
          props.onHistoryTimestampChange?.(state.firstTs);
        } else if (state.lastTs !== null && state.pinnedTs > state.lastTs) {
          setScrubbedTimestamp(null);
          props.onHistoryTimestampChange?.(null);
        }
      }
      if (state.idx !== lastCommittedIndex) {
        lastCommittedIndex = state.idx;
        if (!state.hasHistory) {
          setScrubbedIndex((cur) => (cur === null ? null : Math.min(cur, state.idx)));
        }
        props.onIndexChange?.(state.idx, state.val);
      }
    },
  );

  const commitIndex = (nextRaw: number) => {
    const history = activeHistory();
    const pts = normalizedSamples();
    const latest = Math.max(0, pts.length - 1);
    const clamped = Math.max(0, Math.min(latest, Math.round(nextRaw)));
    lastCommittedIndex = clamped;
    if (history) {
      const nextTs = clamped >= latest ? null : (history[clamped]?.observed_at_unix_secs ?? null);
      setScrubbedTimestamp(nextTs);
      setScrubbedIndex(null);
      props.onHistoryTimestampChange?.(nextTs);
    } else {
      setScrubbedIndex(clamped >= latest ? null : clamped);
    }
    props.onIndexChange?.(clamped, pts[clamped] ?? 0);
  };

  const strokeColor = () => {
    if (props.severity === "crit") return "var(--crit-fill)";
    if (props.severity === "warn") return "var(--warn-fill)";
    if (props.neutralStroke) return "var(--bar-neutral)";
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

  const historyXFracs = createMemo<readonly number[] | null>(() => {
    const history = activeHistory();
    const bounds = effectiveTimeBounds();
    if (!history || !bounds) {
      return null;
    }
    const denom = Math.max(1, history.length - 1);
    const span = bounds.maxTs - bounds.minTs;
    if (span <= 0) {
      return history.map((_, idx) => idx / denom);
    }
    return history.map((pt) => clamp01((pt.observed_at_unix_secs - bounds.minTs) / span));
  });

  const historyGeometry = createMemo(() => {
    const history = activeHistory();
    const xFracs = historyXFracs();
    if (!history || !xFracs) {
      return null;
    }
    const denom = Math.max(1, history.length - 1);
    const coords = history.map((pt, idx) => ({
      idx,
      x: clamp01(xFracs[idx] ?? idx / denom) * SVG_W,
      y: BASE_Y - (clampPct(pt.used_percent) / 100) * PLOT_H,
      reset: pt.reset_boundary,
      gap: pt.offline_gap,
    }));

    type Coord = (typeof coords)[number];
    const segments: Array<{
      id: number;
      coords: Coord[];
      poly: string;
      area: string;
    }> = [];
    const gaps: Array<{ idx: number; x1: number; x2: number }> = [];
    const resets: Array<{ idx: number; x: number }> = [];

    let current: Coord[] = [];
    const flushSegment = () => {
      if (current.length === 0) return;
      const first = current[0];
      const last = current[current.length - 1];
      if (!first || !last) return;
      const poly = current.map((c) => `${c.x.toFixed(1)},${c.y.toFixed(1)}`).join(" ");
      const area = `${first.x.toFixed(1)},${BASE_Y} ${poly} ${last.x.toFixed(1)},${BASE_Y}`;
      segments.push({ id: segments.length, coords: current, poly, area });
      current = [];
    };

    for (let i = 0; i < coords.length; i += 1) {
      const cur = coords[i];
      if (!cur) continue;
      const prev = i > 0 ? coords[i - 1] : undefined;
      if (prev && (cur.gap || cur.reset)) {
        flushSegment();
        if (cur.gap) {
          gaps.push({ idx: cur.idx, x1: prev.x, x2: cur.x });
        }
        if (cur.reset) {
          const resetX = cur.gap ? cur.x : (prev.x + cur.x) / 2;
          resets.push({ idx: cur.idx, x: resetX });
        }
      }
      current.push(cur);
    }
    flushSegment();

    return { segments, gaps, resets };
  });

  const activeCoords = createMemo(() =>
    pointToCoords(normalizedSamples(), activeIndex(), historyXFracs()),
  );

  const cursorXPct = createMemo(() => {
    const bounds = effectiveTimeBounds();
    const targetTs = props.highlightTimestamp;
    if (isExternallyHighlighted() && bounds && targetTs !== undefined && targetTs !== null) {
      const span = bounds.maxTs - bounds.minTs;
      return span <= 0 ? 100 : clamp01((targetTs - bounds.minTs) / span) * 100;
    }
    return activeCoords().xPct;
  });

  const isGapHighlight = createMemo(() => externalResolution()?.kind === "no_reading");

  const activeValueText = createMemo(() => {
    const pts = normalizedSamples();
    const idx = activeIndex();
    const val = Math.round(pts[idx] ?? 0);
    if (props.valueText) {
      return props.valueText(idx, val, pts.length);
    }
    const history = activeHistory();
    if (history) {
      const refNow =
        props.referenceNowUnix ?? history[history.length - 1]?.observed_at_unix_secs ?? 0;
      return formatHistoryValueText(history, idx, refNow);
    }
    const stamp = idx >= pts.length - 1 ? "Latest" : `Bucket ${idx + 1} of ${pts.length}`;
    return `${stamp}, ${val}% of peak`;
  });

  const scrubPointer = (clientX: number) => {
    if (!graphRef) return;
    const rect = graphRef.getBoundingClientRect();
    if (rect.width <= 0) return;
    const frac = clamp01((clientX - rect.left) / rect.width);
    const bounds = effectiveTimeBounds();
    if (isExternallyHighlighted() && props.onHighlightTimestamp && bounds) {
      const span = bounds.maxTs - bounds.minTs;
      props.onHighlightTimestamp(bounds.minTs + frac * span);
      return;
    }
    const xFracs = historyXFracs();
    let nextIdx: number;
    if (xFracs && xFracs.length > 0) {
      nextIdx = 0;
      let bestDist = Infinity;
      for (let i = 0; i < xFracs.length; i += 1) {
        const dist = Math.abs((xFracs[i] ?? 0) - frac);
        if (dist < bestDist) {
          bestDist = dist;
          nextIdx = i;
        }
      }
    } else {
      nextIdx = Math.round(frac * (normalizedSamples().length - 1));
    }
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
      data-history-mode={activeHistory() ? "true" : "false"}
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
        <Show when={props.timeBounds !== undefined}>
          <line
            x1="0"
            y1={BASE_Y - PLOT_H}
            x2={SVG_W}
            y2={BASE_Y - PLOT_H}
            stroke="var(--rule)"
            stroke-opacity="0.7"
            stroke-width="1"
            stroke-dasharray="2 3"
            vector-effect="non-scaling-stroke"
          />
        </Show>
        <line x1="0" y1={BASE_Y} x2={SVG_W} y2={BASE_Y} stroke="var(--rule)" stroke-width="1" />
        <Show
          when={historyGeometry()}
          fallback={
            <>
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
            </>
          }
        >
          {(geom) => (
            <>
              <For each={geom().gaps}>
                {(gap) => (
                  <g data-offline-gap-marker={gap.idx} class="pace-history-gap">
                    <rect
                      x={gap.x1.toFixed(1)}
                      y="4"
                      width={Math.max(2, gap.x2 - gap.x1).toFixed(1)}
                      height={BASE_Y - 4}
                      fill="var(--bar-track)"
                      fill-opacity="0.65"
                    />
                    <line
                      x1={gap.x1.toFixed(1)}
                      y1="4"
                      x2={gap.x1.toFixed(1)}
                      y2={BASE_Y}
                      stroke="var(--muted-soft)"
                      stroke-opacity="0.65"
                      stroke-width="1"
                      stroke-dasharray="2 2"
                      vector-effect="non-scaling-stroke"
                    />
                    <line
                      x1={gap.x2.toFixed(1)}
                      y1="4"
                      x2={gap.x2.toFixed(1)}
                      y2={BASE_Y}
                      stroke="var(--muted-soft)"
                      stroke-opacity="0.65"
                      stroke-width="1"
                      stroke-dasharray="2 2"
                      vector-effect="non-scaling-stroke"
                    />
                    <line
                      x1={gap.x1.toFixed(1)}
                      y1={(BASE_Y - PLOT_H / 2).toFixed(1)}
                      x2={gap.x2.toFixed(1)}
                      y2={(BASE_Y - PLOT_H / 2).toFixed(1)}
                      stroke="var(--muted-soft)"
                      stroke-opacity="0.85"
                      stroke-width="1.2"
                      stroke-dasharray="2 3"
                      vector-effect="non-scaling-stroke"
                    />
                  </g>
                )}
              </For>
              <For each={geom().segments}>
                {(seg) => (
                  <g data-history-segment={seg.id}>
                    <Show
                      when={seg.coords.length >= 2}
                      fallback={
                        <Show when={seg.coords[0]}>
                          {(pt) => (
                            <>
                              <line
                                x1={pt().x.toFixed(1)}
                                y1={pt().y.toFixed(1)}
                                x2={pt().x.toFixed(1)}
                                y2={BASE_Y}
                                stroke={strokeColor()}
                                stroke-opacity="0.3"
                                stroke-width="1.2"
                                vector-effect="non-scaling-stroke"
                              />
                              <circle
                                cx={pt().x.toFixed(1)}
                                cy={pt().y.toFixed(1)}
                                r="2.2"
                                fill={strokeColor()}
                              />
                            </>
                          )}
                        </Show>
                      }
                    >
                      <polygon points={seg.area} fill={strokeColor()} opacity="0.085" />
                      <polyline
                        points={seg.poly}
                        fill="none"
                        stroke={strokeColor()}
                        stroke-width="1.5"
                        stroke-linejoin="round"
                        stroke-linecap="round"
                        vector-effect="non-scaling-stroke"
                      />
                    </Show>
                  </g>
                )}
              </For>
              <For each={geom().resets}>
                {(reset) => (
                  <g data-reset-boundary-marker={reset.idx} class="pace-history-reset">
                    <line
                      x1={reset.x.toFixed(1)}
                      y1="4"
                      x2={reset.x.toFixed(1)}
                      y2={BASE_Y}
                      stroke="var(--ink)"
                      stroke-opacity="0.6"
                      stroke-width="1.25"
                      stroke-dasharray="3 2"
                      vector-effect="non-scaling-stroke"
                    />
                    <circle cx={reset.x.toFixed(1)} cy="5" r="2.2" fill="var(--ink)" />
                  </g>
                )}
              </For>
            </>
          )}
        </Show>
      </svg>

      <i
        aria-hidden="true"
        class="pace-scrub-cursor"
        data-gap={isGapHighlight() ? "true" : undefined}
        style={{ left: `${cursorXPct()}%` }}
      />
      <Show when={!isGapHighlight()}>
        <i
          aria-hidden="true"
          class="pace-scrub-dot"
          style={{
            left: `${activeCoords().xPct}%`,
            top: `${activeCoords().yPct}%`,
          }}
        />
      </Show>

      <Show when={!props.hideInput}>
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
      </Show>
    </div>
  );
}
