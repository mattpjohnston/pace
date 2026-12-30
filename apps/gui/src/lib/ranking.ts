import type { BottleneckSummary, ProviderSnapshot, QuotaWindow } from "../generated";
import {
  effectiveResetsInSecs,
  effectiveWindowSourceHealth,
  isStaleObservation,
  ratioToPercentRounded,
  ratioToPpm,
} from "./format";

/** Canonical lexicographic urgency key mirroring `pace_core::WindowUrgencyKey`. */
interface WindowUrgencyKey {
  readonly tier: number;
  readonly hardness: number;
  readonly freshness: number;
  readonly primary: number;
  readonly secondary: number;
  readonly tertiary: number;
}

function urgencyKeyWithFreshness(
  win: QuotaWindow,
  refNow: number,
  freshness: number,
): WindowUrgencyKey {
  const usedPpm = ratioToPpm(win.used);
  const hardness = win.is_local_budget === true ? 0 : 1;
  switch (win.pace.kind) {
    case "exhausted":
      return {
        tier: 4,
        hardness,
        freshness,
        primary: effectiveResetsInSecs(win.resets_in_secs, win.resets_at_unix_secs, refNow) ?? 0,
        secondary: usedPpm,
        tertiary: 0,
      };
    case "burning_hot": {
      const eta = win.pace.projected_exhaustion_secs;
      if (eta === null || eta === undefined) {
        return {
          tier: 3,
          hardness,
          freshness,
          primary: 0,
          secondary: -Number.MAX_SAFE_INTEGER,
          tertiary: usedPpm,
        };
      }
      const rem = effectiveResetsInSecs(win.resets_in_secs, win.resets_at_unix_secs, refNow);
      const lockout = rem === null ? 0 : Math.max(0, rem - eta);
      return {
        tier: 3,
        hardness,
        freshness,
        primary: lockout,
        // Negative ETA preserves ascending-ETA tie-break without MAX_SAFE_INTEGER precision loss.
        secondary: -eta,
        tertiary: usedPpm,
      };
    }
    case "early_burst":
      if (usedPpm > 0) {
        return {
          tier: 2,
          hardness,
          freshness,
          primary: usedPpm,
          secondary: 1_000_000,
          tertiary: 0,
        };
      }
      return { tier: 0, hardness, freshness, primary: 0, secondary: 0, tertiary: 0 };
    case "on_pace":
      if (usedPpm > 0) {
        return {
          tier: 2,
          hardness,
          freshness,
          primary: usedPpm,
          secondary: Math.max(0, 1_000_000 - ratioToPpm(win.pace.headroom)),
          tertiary: 0,
        };
      }
      return { tier: 0, hardness, freshness, primary: 0, secondary: 0, tertiary: 0 };
    case "unknown":
      if (usedPpm > 0) {
        return { tier: 1, hardness, freshness, primary: usedPpm, secondary: 0, tertiary: 0 };
      }
      return { tier: 0, hardness, freshness, primary: 0, secondary: 0, tertiary: 0 };
  }
}

/** Ranks a quota window assuming a fresh observation (`freshness = 1`). */
function windowUrgencyKey(win: QuotaWindow, refNow: number): WindowUrgencyKey {
  return urgencyKeyWithFreshness(win, refNow, 1);
}

/** Ranks a provider window including effective freshness relative to `evalNow`. */
function providerWindowUrgencyKey(
  provider: ProviderSnapshot,
  win: QuotaWindow,
  capturedAtUnixSecs: number,
  evalNowUnixSecs: number,
): WindowUrgencyKey {
  const sourceHealth = effectiveWindowSourceHealth(provider.id, provider.source_health, win);
  const stale = isStaleObservation(
    sourceHealth,
    win.observed_at_unix_secs,
    capturedAtUnixSecs,
    evalNowUnixSecs,
  );
  return urgencyKeyWithFreshness(win, evalNowUnixSecs, stale ? 0 : 1);
}

/** Lexicographic comparator over `WindowUrgencyKey` (positive when `a` is more urgent than `b`). */
function compareUrgencyKeys(a: WindowUrgencyKey, b: WindowUrgencyKey): number {
  if (a.tier !== b.tier) return a.tier - b.tier;
  if (a.hardness !== b.hardness) return a.hardness - b.hardness;
  if (a.freshness !== b.freshness) return a.freshness - b.freshness;
  if (a.primary !== b.primary) return a.primary - b.primary;
  if (a.secondary !== b.secondary) return a.secondary - b.secondary;
  return a.tertiary - b.tertiary;
}

/** Returns `true` when `candidate` strictly outranks `current`. */
export function isMoreUrgentWindow(
  candidate: QuotaWindow,
  current: QuotaWindow,
  refNow: number,
): boolean {
  return (
    compareUrgencyKeys(windowUrgencyKey(candidate, refNow), windowUrgencyKey(current, refNow)) > 0
  );
}

/** Returns the single most urgent window in `windows`, preserving first occurrence on ties. */
export function pickMostUrgentWindow(
  windows: readonly QuotaWindow[],
  refNow: number,
): QuotaWindow | null {
  let best: QuotaWindow | null = null;
  let bestKey: WindowUrgencyKey | null = null;
  for (const w of windows) {
    const key = windowUrgencyKey(w, refNow);
    if (!bestKey || compareUrgencyKeys(key, bestKey) > 0) {
      best = w;
      bestKey = key;
    }
  }
  return best;
}

/** Selects the highest-pressure active window across `providers`, mirroring `select_bottleneck_evaluated_at`. */
export function selectProvidersBottleneck(
  providers: readonly ProviderSnapshot[],
  capturedAtUnixSecs: number,
  evalNowUnixSecs: number,
): { bottleneck: BottleneckSummary; provider: ProviderSnapshot } | null {
  const skipInactiveSiblings = providers.some((p) => p.account_active !== false);
  let bestKey: WindowUrgencyKey | null = null;
  let bestProvider: ProviderSnapshot | null = null;
  let bestWin: QuotaWindow | null = null;
  for (const provider of providers) {
    if (skipInactiveSiblings && provider.account_active === false) {
      continue;
    }
    if (provider.state.status !== "active") {
      continue;
    }
    for (const w of provider.state.windows) {
      const key = providerWindowUrgencyKey(provider, w, capturedAtUnixSecs, evalNowUnixSecs);
      if (!bestKey || compareUrgencyKeys(key, bestKey) > 0) {
        bestKey = key;
        bestProvider = provider;
        bestWin = w;
      }
    }
  }
  if (!bestWin || !bestProvider || bestProvider.state.status !== "active") {
    return null;
  }
  const sourceHealth = effectiveWindowSourceHealth(
    bestProvider.id,
    bestProvider.source_health,
    bestWin,
  );
  return {
    provider: bestProvider,
    bottleneck: {
      provider_id: bestProvider.id,
      provider_short: bestProvider.short_code,
      pool_label: bestWin.pool_label,
      window_kind: bestWin.kind,
      used_percent: ratioToPercentRounded(bestWin.used),
      resets_in_secs: bestWin.resets_in_secs,
      pace: bestWin.pace,
      plan_label: bestProvider.state.plan_label,
      account_label: bestProvider.account_label ?? null,
      source_health: sourceHealth,
      observed_at_unix_secs: bestWin.observed_at_unix_secs,
      observation_id: null,
      resets_at_unix_secs: bestWin.resets_at_unix_secs ?? null,
      used_ppm: ratioToPpm(bestWin.used),
      window_secs: bestWin.window_secs,
    },
  };
}
