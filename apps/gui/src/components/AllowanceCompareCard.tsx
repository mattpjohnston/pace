import { createMemo, createSignal, For, Show } from "solid-js";
import type { DashboardSnapshot } from "../generated";
import {
  type AllowanceComparisonGroup,
  type AllowanceComparisonSeries,
  type AllowanceComparisonStatusMarker,
  buildSharedAllowanceComparison,
  formatHistoryTimestamp,
  resolveComparisonSampleAtTimestamp,
  type ResolvedComparisonSample,
  spanRequiresHistoryDate,
} from "../lib/format";
import { BurnScrubber } from "./BurnScrubber";
import { ProviderGlyph } from "./Icons";

export interface AllowanceCompareCardProps {
  snapshot: DashboardSnapshot;
}

function peerHeading(series: AllowanceComparisonSeries): string {
  const parts = [series.displayName];
  if (series.accountLabel) {
    parts.push(series.accountLabel);
  }
  if (series.poolLabel) {
    parts.push(series.poolLabel);
  }
  return parts.join(" · ");
}

function formatSpanBounds(
  minTs: number,
  maxTs: number,
  refNowUnix: number,
  includeDate: boolean,
): string {
  const start = formatHistoryTimestamp(minTs, refNowUnix, undefined, includeDate);
  const end = formatHistoryTimestamp(maxTs, refNowUnix, undefined, includeDate);
  return `${start}–${end}`;
}

function noReadingDetail(
  reason: Extract<ResolvedComparisonSample, { kind: "no_reading" }>["reason"],
): string {
  switch (reason) {
    case "before_first":
      return "Before first sample";
    case "offline_gap":
      return "Offline gap";
    case "after_last":
      return "No recent sample";
    case "empty":
      return "No samples";
  }
}

function statusSymbol(kind: AllowanceComparisonStatusMarker["kind"]): string {
  return kind === "exhausted" ? "×" : "▲";
}

function statusColor(kind: AllowanceComparisonStatusMarker["kind"]): string {
  return kind === "exhausted" ? "var(--crit)" : "var(--warn)";
}

function nearestTimestamp(timestamps: readonly number[], targetTs: number): number {
  let best = timestamps[0] ?? targetTs;
  let bestDist = Math.abs(best - targetTs);
  for (let i = 1; i < timestamps.length; i += 1) {
    const ts = timestamps[i];
    if (ts === undefined) continue;
    const dist = Math.abs(ts - targetTs);
    if (dist < bestDist) {
      best = ts;
      bestDist = dist;
    }
  }
  return best;
}

function resolveGroupTimestamp(group: AllowanceComparisonGroup, pinnedTs: number | null): number {
  if (pinnedTs === null) {
    return group.maxTs;
  }
  if (pinnedTs <= group.minTs) {
    return group.minTs;
  }
  if (pinnedTs >= group.maxTs) {
    return group.maxTs;
  }
  return nearestTimestamp(group.timestamps, pinnedTs);
}

function peerValueText(
  series: AllowanceComparisonSeries,
  resolved: ResolvedComparisonSample,
  refNowUnix: number,
  includeDate: boolean,
): string {
  const name = peerHeading(series);
  if (resolved.kind === "no_reading") {
    return `${name} No reading (${noReadingDetail(resolved.reason).toLowerCase()})`;
  }
  const pct = Math.min(100, Math.max(0, Math.round(resolved.point.used_percent)));
  const extras: string[] = [];
  if (!resolved.exact) {
    const stamp = formatHistoryTimestamp(
      resolved.point.observed_at_unix_secs,
      refNowUnix,
      undefined,
      includeDate,
    );
    extras.push(`at ${stamp}`);
  }
  if (resolved.point.reset_boundary) {
    extras.push("reset boundary");
  }
  if (resolved.point.offline_gap) {
    extras.push("after offline gap");
  }
  return extras.length > 0 ? `${name} ${pct}% (${extras.join(", ")})` : `${name} ${pct}%`;
}

export function AllowanceCompareCard(props: AllowanceCompareCardProps) {
  const refNowUnix = createMemo(
    () => props.snapshot.evaluated_at_unix_secs ?? props.snapshot.captured_at_unix_secs,
  );
  const groups = createMemo(() => buildSharedAllowanceComparison(props.snapshot, refNowUnix()));

  const [selectedGroupKey, setSelectedGroupKey] = createSignal<string | null>(null);
  const [pinnedByGroup, setPinnedByGroup] = createSignal<Record<string, number>>({});

  const activeGroup = createMemo<AllowanceComparisonGroup | null>(() => {
    const list = groups();
    if (list.length === 0) {
      return null;
    }
    const chosen = selectedGroupKey();
    return list.find((g) => g.key === chosen) ?? list[0] ?? null;
  });

  const isFallback = createMemo(() => {
    const chosen = selectedGroupKey();
    return chosen !== null && !groups().some((g) => g.key === chosen);
  });

  const handleSelectGroup = (groupKey: string) => {
    setSelectedGroupKey(groupKey);
    setPinnedByGroup((prev) => {
      if (!(groupKey in prev)) {
        return prev;
      }
      const next = { ...prev };
      delete next[groupKey];
      return next;
    });
  };

  const setGroupPinnedTs = (group: AllowanceComparisonGroup, nextTs: number | null) => {
    setSelectedGroupKey(group.key);
    setPinnedByGroup((prev) => {
      if (nextTs === null || nextTs >= group.maxTs) {
        if (!(group.key in prev)) {
          return prev;
        }
        const next = { ...prev };
        delete next[group.key];
        return next;
      }
      if (prev[group.key] === nextTs) {
        return prev;
      }
      return { ...prev, [group.key]: nextTs };
    });
  };

  const handleScrubTimestamp = (
    group: AllowanceComparisonGroup,
    rawTs: number,
  ): number | undefined => {
    if (group.timestamps.length === 0) {
      return undefined;
    }
    const snapped = nearestTimestamp(group.timestamps, rawTs);
    setGroupPinnedTs(group, snapped >= group.maxTs ? null : snapped);
    return snapped;
  };

  const handleSliderKeyDown = (
    group: AllowanceComparisonGroup,
    curIdx: number,
    e: KeyboardEvent,
  ) => {
    if (group.timestamps.length === 0) {
      return;
    }
    const lastIdx = group.timestamps.length - 1;
    const pageStep = Math.max(1, Math.round(lastIdx / 4));
    let nextIdx = -1;
    if (e.key === "ArrowLeft" || e.key === "ArrowDown") {
      nextIdx = Math.max(0, curIdx - 1);
    } else if (e.key === "ArrowRight" || e.key === "ArrowUp") {
      nextIdx = Math.min(lastIdx, curIdx + 1);
    } else if (e.key === "PageDown") {
      nextIdx = Math.max(0, curIdx - pageStep);
    } else if (e.key === "PageUp") {
      nextIdx = Math.min(lastIdx, curIdx + pageStep);
    } else if (e.key === "Home") {
      nextIdx = 0;
    } else if (e.key === "End") {
      nextIdx = lastIdx;
    } else {
      return;
    }
    e.preventDefault();
    const targetTs = group.timestamps[nextIdx];
    if (targetTs !== undefined) {
      setGroupPinnedTs(group, nextIdx >= lastIdx ? null : targetTs);
    }
  };

  const groupKeys = createMemo(() => groups().map((g) => g.key));

  return (
    <Show when={activeGroup()}>
      {(group) => {
        const activeTs = createMemo(() => {
          const g = group();
          const pinned = isFallback() ? null : (pinnedByGroup()[g.key] ?? null);
          return resolveGroupTimestamp(g, pinned);
        });
        const activeSliderIdx = createMemo(() => {
          const g = group();
          if (g.timestamps.length === 0) {
            return 0;
          }
          const idx = g.timestamps.indexOf(activeTs());
          return idx >= 0 ? idx : Math.max(0, g.timestamps.length - 1);
        });
        const isLatest = createMemo(() => activeTs() >= group().maxTs);
        const includeDate = createMemo(() =>
          spanRequiresHistoryDate(group().minTs, group().maxTs, refNowUnix()),
        );
        const sharedValueText = createMemo(() => {
          const g = group();
          const target = activeTs();
          const now = refNowUnix();
          const withDate = includeDate();
          const stamp = formatHistoryTimestamp(target, now, undefined, withDate);
          const prefix = isLatest() ? `Latest, ${stamp}` : stamp;
          const peers = g.series.map((s) =>
            peerValueText(s, resolveComparisonSampleAtTimestamp(s.points, target), now, withDate),
          );
          return `${prefix}: ${peers.join("; ")}`;
        });
        const groupSeriesKeys = createMemo(() => group().series.map((s) => s.key));
        const seriesByKey = createMemo(() => {
          const map = new Map<string, AllowanceComparisonSeries>();
          for (const item of group().series) {
            map.set(item.key, item);
          }
          return map;
        });

        return (
          <section
            aria-label="Allowance history comparison"
            class="pace-compare-section"
            data-testid="allowance-compare-card"
          >
            <div class="pace-compare-head">
              <div class="pace-s-group-label m-0">Allowance history comparison</div>
              <Show when={groups().length >= 2}>
                <div
                  role="group"
                  aria-label="Comparison window cadence"
                  class="pace-segmented pace-compare-switcher"
                >
                  <For each={groupKeys()}>
                    {(groupKey) => {
                      const entry = () => groups().find((g) => g.key === groupKey);
                      const active = () => group().key === groupKey;
                      return (
                        <button
                          type="button"
                          aria-pressed={active() ? "true" : "false"}
                          onClick={() => handleSelectGroup(groupKey)}
                          class="pace-seg-btn cursor-pointer"
                        >
                          {entry()?.label ?? groupKey}
                        </button>
                      );
                    }}
                  </For>
                </div>
              </Show>
            </div>

            <div class="pace-s-group pace-compare-card">
              <div class="pace-compare-meta">
                <span class="min-w-0 max-w-full break-words">
                  {group().label} window · {group().series.length} accounts ·{" "}
                  <span class="pace-compare-mono whitespace-normal">
                    {formatSpanBounds(group().minTs, group().maxTs, refNowUnix(), includeDate())}
                  </span>
                </span>
                <span
                  class="pace-compare-ts pace-compare-mono"
                  data-testid="allowance-compare-timestamp"
                >
                  {isLatest()
                    ? `Latest · ${formatHistoryTimestamp(activeTs(), refNowUnix(), undefined, includeDate())}`
                    : formatHistoryTimestamp(activeTs(), refNowUnix(), undefined, includeDate())}
                </span>
              </div>

              <div class="pace-compare-rows">
                <For each={groupSeriesKeys()}>
                  {(seriesKey) => {
                    const item = createMemo(() => seriesByKey().get(seriesKey));
                    return (
                      <Show when={item()}>
                        {(series) => {
                          const resolved = createMemo(() =>
                            resolveComparisonSampleAtTimestamp(series().points, activeTs()),
                          );
                          return (
                            <div
                              class="pace-compare-row"
                              data-testid={`compare-peer-${series().key}`}
                            >
                              <div class="pace-compare-row-top">
                                <div class="flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-0.5">
                                  <span class="shrink-0" style={{ color: "var(--muted)" }}>
                                    <ProviderGlyph id={series().providerId} class="h-3.5 w-3.5" />
                                  </span>
                                  <span
                                    class="min-w-0 truncate text-[12px] font-medium"
                                    style={{ color: "var(--ink)" }}
                                    title={peerHeading(series())}
                                  >
                                    {peerHeading(series())}
                                  </span>
                                  <For each={series().statusMarkers}>
                                    {(marker) => (
                                      <span
                                        class="pace-compare-status"
                                        style={{ color: statusColor(marker.kind) }}
                                      >
                                        <span aria-hidden="true">{statusSymbol(marker.kind)}</span>{" "}
                                        {marker.label}
                                      </span>
                                    )}
                                  </For>
                                </div>

                                <div
                                  class="pace-compare-reading pace-compare-mono"
                                  data-testid={`compare-reading-${series().key}`}
                                  data-no-reading={
                                    resolved().kind === "no_reading" ? "true" : "false"
                                  }
                                >
                                  {(() => {
                                    const r = resolved();
                                    if (r.kind === "no_reading") {
                                      return <span class="pace-compare-missing">No reading</span>;
                                    }
                                    const pct = Math.min(
                                      100,
                                      Math.max(0, Math.round(r.point.used_percent)),
                                    );
                                    return (
                                      <>
                                        <Show when={r.point.reset_boundary}>
                                          <span class="pace-compare-event">Reset</span>
                                        </Show>
                                        <Show when={r.point.offline_gap}>
                                          <span class="pace-compare-event">Gap</span>
                                        </Show>
                                        <span class="pace-compare-pct">{pct}%</span>
                                      </>
                                    );
                                  })()}
                                </div>
                              </div>

                              <div class="pace-compare-plot-wrap">
                                <div
                                  class="pace-compare-y-axis pace-compare-mono"
                                  aria-hidden="true"
                                >
                                  <span class="pace-compare-y-max">100</span>
                                  <span class="pace-compare-y-min">0</span>
                                </div>
                                <div class="min-w-0 flex-1">
                                  <BurnScrubber
                                    samples={[]}
                                    historyPoints={series().points}
                                    referenceNowUnix={refNowUnix()}
                                    timeBounds={{ minTs: group().minTs, maxTs: group().maxTs }}
                                    highlightTimestamp={activeTs()}
                                    onHighlightTimestamp={(ts) => {
                                      handleScrubTimestamp(group(), ts);
                                    }}
                                    hideInput
                                    neutralStroke
                                    severity={series().severity}
                                    label={`${peerHeading(series())} ${group().label} allowance history`}
                                    heightPx={46}
                                  />
                                </div>
                              </div>

                              <div class="pace-compare-row-foot">
                                <span>
                                  {(() => {
                                    const r = resolved();
                                    if (r.kind === "no_reading") {
                                      return noReadingDetail(r.reason);
                                    }
                                    return r.exact
                                      ? "Observed"
                                      : `Nearest ${formatHistoryTimestamp(r.point.observed_at_unix_secs, refNowUnix(), undefined, includeDate())}`;
                                  })()}
                                </span>
                                <Show when={series().resetCount > 0 || series().gapCount > 0}>
                                  <span class="flex shrink-0 items-center gap-2 whitespace-nowrap">
                                    <Show when={series().resetCount > 0}>
                                      <span style={{ color: "var(--ink)" }}>
                                        ↻ {series().resetCount}{" "}
                                        {series().resetCount === 1 ? "reset" : "resets"}
                                      </span>
                                    </Show>
                                    <Show when={series().gapCount > 0}>
                                      <span>
                                        ⋯ {series().gapCount}{" "}
                                        {series().gapCount === 1 ? "gap" : "gaps"}
                                      </span>
                                    </Show>
                                  </span>
                                </Show>
                              </div>
                            </div>
                          );
                        }}
                      </Show>
                    );
                  }}
                </For>
              </div>

              <div class="pace-compare-scrubber">
                <input
                  type="range"
                  min={group().minTs}
                  max={group().maxTs}
                  step={1}
                  disabled={group().maxTs <= group().minTs}
                  value={activeTs()}
                  aria-label={`Compare ${group().label} allowance history`}
                  aria-valuetext={sharedValueText()}
                  class="pace-compare-range"
                  onInput={(e) => {
                    const snapped = handleScrubTimestamp(group(), Number(e.currentTarget.value));
                    if (snapped !== undefined) {
                      e.currentTarget.value = String(snapped);
                    }
                  }}
                  onKeyDown={(e) => handleSliderKeyDown(group(), activeSliderIdx(), e)}
                />
                <div class="pace-compare-axis-row pace-compare-mono">
                  <span class="pace-compare-axis-label">
                    {formatHistoryTimestamp(group().minTs, refNowUnix(), undefined, includeDate())}
                  </span>
                  <span class="pace-compare-axis-label text-right">
                    {formatHistoryTimestamp(group().maxTs, refNowUnix(), undefined, includeDate())}
                  </span>
                </div>
              </div>
            </div>
          </section>
        );
      }}
    </Show>
  );
}
