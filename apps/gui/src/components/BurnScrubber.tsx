import { createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import type { CursorEffect, MotionSpeed } from "../lib/bridge";

export type BurnSeverity = "ok" | "warn" | "crit";

export interface BurnScrubberProps {
  samples: readonly number[];
  severity: BurnSeverity;
  label: string;
  motionSpeed: MotionSpeed;
  cursorTrail: boolean;
  cursorEffect: CursorEffect;
  heightPx?: number;
  replayNonce?: number;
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

function resolveMotionDurationMs(speed: MotionSpeed): number {
  if (speed === "off") {
    return 0;
  }
  if (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  ) {
    return 0;
  }
  return speed === "natural" ? 340 : 155;
}

function pointToCoords(samples: readonly number[], idx: number): { xPct: number; yPct: number } {
  const denom = Math.max(1, samples.length - 1);
  const clampedVal = clampPct(samples[idx] ?? 0);
  const xPct = (idx / denom) * 100;
  const yPct = ((BASE_Y - (clampedVal / 100) * PLOT_H) / SVG_H) * 100;
  return { xPct, yPct };
}

function emitScrubberEffect(
  container: HTMLDivElement,
  dotEl: HTMLElement | undefined,
  samples: readonly number[],
  curIdx: number,
  prevIdx: number,
  effect: CursorEffect,
  durationMs: number,
) {
  if (durationMs <= 0 || curIdx === prevIdx || typeof document === "undefined" || document.hidden) {
    return;
  }
  const prev = pointToCoords(samples, prevIdx);
  const cur = pointToCoords(samples, curIdx);
  if (Math.abs(cur.xPct - prev.xPct) < 0.2) {
    return;
  }

  if (effect === "ripple") {
    for (const [ringIdx, delay] of [0, 55].entries()) {
      const ring = document.createElement("i");
      ring.style.cssText = `position:absolute;pointer-events:none;left:${cur.xPct}%;top:${cur.yPct}%;width:12px;height:12px;transform:translate(-50%,-50%);border:${ringIdx === 0 ? "1.8px" : "1.2px"} solid var(--accent);border-radius:50%`;
      container.append(ring);
      if (typeof ring.animate === "function") {
        const anim = ring.animate(
          [
            { opacity: ringIdx === 0 ? 0.85 : 0.5, transform: "translate(-50%,-50%) scale(0.45)" },
            {
              opacity: 0,
              transform: `translate(-50%,-50%) scale(${ringIdx === 0 ? 2.6 : 3.5})`,
            },
          ],
          { duration: durationMs + 110, delay, easing: "cubic-bezier(0.16, 1, 0.3, 1)" },
        );
        anim.onfinish = () => ring.remove();
      } else {
        ring.remove();
      }
    }
    return;
  }

  if (effect === "warp") {
    const svgNS = "http://www.w3.org/2000/svg";
    const startI = Math.min(prevIdx, curIdx);
    const endI = Math.max(prevIdx, curIdx);
    const denom = Math.max(1, samples.length - 1);
    const segPts: string[] = [];
    for (let i = startI; i <= endI; i += 1) {
      const val = clampPct(samples[i] ?? 0);
      segPts.push(
        `${((i / denom) * SVG_W).toFixed(1)},${(BASE_Y - (val / 100) * PLOT_H).toFixed(1)}`,
      );
    }
    if (segPts.length >= 2) {
      const overlay = document.createElementNS(svgNS, "svg");
      overlay.setAttribute("viewBox", `0 0 ${SVG_W} ${SVG_H}`);
      overlay.setAttribute("preserveAspectRatio", "none");
      overlay.style.cssText =
        "position:absolute;inset:0;width:100%;height:100%;pointer-events:none;overflow:visible";

      const glow = document.createElementNS(svgNS, "polyline");
      glow.setAttribute("points", segPts.join(" "));
      glow.setAttribute("fill", "none");
      glow.setAttribute("stroke", "var(--accent)");
      glow.setAttribute("stroke-width", "9");
      glow.setAttribute("stroke-linecap", "round");
      glow.setAttribute("stroke-linejoin", "round");
      glow.style.filter = "blur(4px)";

      const core = document.createElementNS(svgNS, "polyline");
      core.setAttribute("points", segPts.join(" "));
      core.setAttribute("fill", "none");
      core.setAttribute("stroke", "var(--accent)");
      core.setAttribute("stroke-width", "3.2");
      core.setAttribute("stroke-linecap", "round");
      core.setAttribute("stroke-linejoin", "round");

      overlay.append(glow, core);
      container.append(overlay);
      if (typeof overlay.animate === "function") {
        const anim = overlay.animate([{ opacity: 0.92 }, { opacity: 0 }], {
          duration: durationMs + 90,
          easing: "cubic-bezier(0.16, 1, 0.3, 1)",
        });
        anim.onfinish = () => overlay.remove();
      } else {
        overlay.remove();
      }
    }

    if (dotEl && typeof dotEl.animate === "function") {
      const angle = Math.atan2(cur.yPct - prev.yPct, cur.xPct - prev.xPct) * (180 / Math.PI);
      dotEl.animate(
        [
          {
            transform: `translate(-50%,-50%) rotate(${angle.toFixed(1)}deg) scaleX(2.4) scaleY(0.68)`,
            boxShadow: "0 0 12px var(--accent), 0 0 0 2px var(--surface)",
          },
          {
            transform: "translate(-50%,-50%) rotate(0deg) scaleX(1) scaleY(1)",
            boxShadow: "0 0 0 2px var(--surface)",
          },
        ],
        { duration: durationMs + 60, easing: "cubic-bezier(0.22, 1.3, 0.36, 1)" },
      );
    }
    return;
  }

  // Wake: calm vertical time-curtain fading quietly behind the vertical hairline.
  const dirRight = cur.xPct > prev.xPct;
  const dist = Math.min(22, Math.max(4, Math.abs(cur.xPct - prev.xPct)));
  const wake = document.createElement("i");
  wake.style.cssText = `position:absolute;pointer-events:none;left:${cur.xPct}%;top:0;height:100%;width:${(dist * 0.85).toFixed(2)}%;background:linear-gradient(${dirRight ? "to left" : "to right"}, var(--accent), transparent);transform-origin:${dirRight ? "right" : "left"} center;transform:${dirRight ? "translateX(-100%)" : ""}`;
  container.append(wake);
  if (typeof wake.animate === "function") {
    const anim = wake.animate(
      [
        { opacity: 0.22, transform: `${dirRight ? "translateX(-100%)" : ""} scaleX(1)` },
        { opacity: 0, transform: `${dirRight ? "translateX(-100%)" : ""} scaleX(0.08)` },
      ],
      { duration: durationMs, easing: "ease-out" },
    );
    anim.onfinish = () => wake.remove();
  } else {
    wake.remove();
  }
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
  let dotRef: HTMLElement | undefined;
  let replayTimer: number | undefined;
  let replayRaf: number | undefined;
  let lastSeenReplayNonce: number | undefined;

  const stopReplay = () => {
    if (replayTimer !== undefined) {
      window.clearTimeout(replayTimer);
      replayTimer = undefined;
    }
    if (replayRaf !== undefined) {
      window.cancelAnimationFrame(replayRaf);
      replayRaf = undefined;
    }
  };

  onCleanup(stopReplay);

  const replayDisabled = createMemo(
    () => !props.cursorTrail || resolveMotionDurationMs(props.motionSpeed) <= 0,
  );

  // Stop any active replay immediately if motion or trails are disabled mid-flight.
  createEffect(
    () => replayDisabled(),
    (disabled) => {
      if (disabled) {
        stopReplay();
      }
    },
  );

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

  const commitIndex = (
    nextRaw: number,
    animate: boolean,
    snapshotOpts?: {
      pts: readonly number[];
      cursorTrail: boolean;
      motionSpeed: MotionSpeed;
      cursorEffect: CursorEffect;
    },
  ) => {
    const pts = snapshotOpts?.pts ?? normalizedSamples();
    const latest = Math.max(0, pts.length - 1);
    const clamped = Math.max(0, Math.min(latest, Math.round(nextRaw)));
    const prev = lastCommittedIndex ?? (snapshotOpts ? latest : activeIndex());
    lastCommittedIndex = clamped;
    setScrubbedIndex(clamped >= latest ? null : clamped);
    props.onIndexChange?.(clamped, pts[clamped] ?? 0);
    const trail = snapshotOpts?.cursorTrail ?? props.cursorTrail;
    if (animate && trail && graphRef) {
      const speed = snapshotOpts?.motionSpeed ?? props.motionSpeed;
      const effect = snapshotOpts?.cursorEffect ?? props.cursorEffect;
      const durationMs = resolveMotionDurationMs(speed);
      emitScrubberEffect(graphRef, dotRef, pts, clamped, prev, effect, durationMs);
    }
  };

  createEffect(
    () => ({
      nonce: props.replayNonce ?? 0,
      motionSpeed: props.motionSpeed,
      cursorTrail: props.cursorTrail,
      cursorEffect: props.cursorEffect,
      pts: normalizedSamples(),
    }),
    ({ nonce, motionSpeed, cursorTrail, cursorEffect, pts }) => {
      if (nonce === 0 || nonce === lastSeenReplayNonce) {
        return;
      }
      lastSeenReplayNonce = nonce;
      stopReplay();

      const durationMs = resolveMotionDurationMs(motionSpeed);
      if (durationMs <= 0 || !cursorTrail || pts.length < 3) {
        return;
      }

      const lastIdx = pts.length - 1;
      const mid = Math.floor(lastIdx / 2);
      const curIdx = lastCommittedIndex ?? lastIdx;
      const from = curIdx > mid ? 1 : lastIdx;
      const to = curIdx > mid ? lastIdx : 1;

      if (cursorEffect === "warp") {
        const stops = [
          from,
          Math.round(from + (to - from) * 0.33),
          Math.round(from + (to - from) * 0.66),
          to,
        ];
        let stepIdx = 0;
        const hop = () => {
          const stop = stops[stepIdx];
          if (stop !== undefined) {
            commitIndex(
              stop,
              stepIdx > 0,
              stepIdx === 0 ? { pts, cursorTrail, motionSpeed, cursorEffect } : undefined,
            );
          }
          stepIdx += 1;
          if (stepIdx < stops.length) {
            replayTimer = window.setTimeout(hop, Math.max(130, durationMs));
          }
        };
        hop();
        return;
      }

      const startedAt = performance.now();
      const totalMs = durationMs + 320;
      const tick = (now: number) => {
        const t = Math.min(1, (now - startedAt) / totalMs);
        const eased = t * t * (3 - 2 * t);
        const nextIdx = Math.round(from + (to - from) * eased);
        if (nextIdx !== (lastCommittedIndex ?? activeIndex())) {
          commitIndex(nextIdx, true);
        }
        if (t < 1) {
          replayRaf = window.requestAnimationFrame(tick);
        }
      };
      replayRaf = window.requestAnimationFrame(tick);
    },
  );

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
      commitIndex(nextIdx, true);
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
        stopReplay();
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
        ref={(el) => {
          dotRef = el;
        }}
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
          stopReplay();
          commitIndex(Number(e.currentTarget.value), true);
        }}
      />
    </div>
  );
}
