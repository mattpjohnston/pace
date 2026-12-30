import { describe, expect, it } from "vitest";
import fixtureCases from "../../../../crates/core/tests/fixtures/bottleneck_ranking_cases.json";
import type {
  PaceStatus,
  ProviderId,
  ProviderSnapshot,
  QuotaWindow,
  SourceHealth,
  WindowKind,
} from "../generated";
import { selectProvidersBottleneck } from "./ranking";

interface FixtureWindow {
  kind: WindowKind;
  used_ppm: number;
  elapsed_ppm: number | null;
  window_secs: number;
  resets_in_secs: number | null;
  resets_at_unix_secs?: number | null;
  observed_at: number;
  is_local_budget: boolean;
  override_eta_secs?: number;
  override_overrun?: number;
}

interface FixtureCase {
  name: string;
  captured_at: number;
  eval_now: number;
  expected_provider: ProviderId;
  expected_account: string | null;
  expected_window_kind: WindowKind;
  providers: Array<{
    id: ProviderId;
    account_label: string | null;
    account_active: boolean | null;
    source_health: SourceHealth;
    windows: FixtureWindow[];
  }>;
}

function warmupSecsForWindow(windowSecs: number): number {
  if (windowSecs >= 28 * 86_400) return 86_400;
  if (windowSecs >= 7 * 86_400) return 21_600;
  if (windowSecs >= 18_000) return 900;
  return Math.floor(windowSecs / 20);
}

function buildPace(w: FixtureWindow): PaceStatus {
  if (w.override_eta_secs !== undefined && w.override_overrun !== undefined) {
    return {
      kind: "burning_hot",
      overrun_ratio: w.override_overrun,
      projected_exhaustion_secs: w.override_eta_secs,
    };
  }
  if (w.used_ppm >= 1_000_000) {
    return { kind: "exhausted" };
  }
  if (w.elapsed_ppm === null || w.kind === "balance") {
    return { kind: "unknown" };
  }
  if (w.used_ppm <= w.elapsed_ppm) {
    return { kind: "on_pace", headroom: (w.elapsed_ppm - w.used_ppm) / 1_000_000 };
  }
  const warmupSecs = warmupSecsForWindow(w.window_secs);
  const inWarmup = w.elapsed_ppm === 0 || w.elapsed_ppm * w.window_secs < warmupSecs * 1_000_000;
  if (w.used_ppm < 500_000 && inWarmup) {
    return { kind: "early_burst" };
  }
  if (w.elapsed_ppm === 0) {
    return { kind: "burning_hot" };
  }
  const resets =
    w.resets_in_secs ??
    Math.max(0, w.window_secs - Math.floor((w.elapsed_ppm * w.window_secs) / 1_000_000));
  const rawEta = Math.floor(
    ((1_000_000 - w.used_ppm) * w.elapsed_ppm * w.window_secs) / (w.used_ppm * 1_000_000),
  );
  const eta = Math.min(rawEta, Math.max(0, resets - 1));
  const overrun = Math.min(99.99, Math.max(1.0001, w.used_ppm / w.elapsed_ppm));
  return { kind: "burning_hot", overrun_ratio: overrun, projected_exhaustion_secs: eta };
}

function toSnapshot(p: FixtureCase["providers"][number]): ProviderSnapshot {
  const windows: QuotaWindow[] = p.windows.map((w) => ({
    kind: w.kind,
    pool_label: null,
    used: w.used_ppm / 1_000_000,
    elapsed: w.elapsed_ppm === null ? null : w.elapsed_ppm / 1_000_000,
    window_secs: w.window_secs,
    resets_in_secs: w.resets_in_secs,
    resets_at_unix_secs: w.resets_at_unix_secs ?? null,
    pace: buildPace(w),
    observed_at_unix_secs: w.observed_at,
    cost_usd: null,
    budget_usd: null,
    is_local_budget: w.is_local_budget,
    local_budget_live: w.is_local_budget,
  }));
  return {
    id: p.id,
    display_name: p.id,
    short_code: p.id,
    account_label: p.account_label,
    account_active: p.account_active,
    source_health: p.source_health,
    detected_path: null,
    state: {
      status: "active",
      plan_label: p.id,
      windows,
      sparkline: [],
      top_attribution: null,
    },
    last_attempt: null,
    reset_tokens: null,
  };
}

describe("ranking parity with pace-core bottleneck_ranking_cases.json", () => {
  for (const tc of fixtureCases as FixtureCase[]) {
    it(tc.name, () => {
      const picked = selectProvidersBottleneck(
        tc.providers.map(toSnapshot),
        tc.captured_at,
        tc.eval_now,
      );
      expect(picked).not.toBeNull();
      expect(picked?.bottleneck.provider_id).toBe(tc.expected_provider);
      expect(picked?.bottleneck.account_label).toBe(tc.expected_account);
      expect(picked?.bottleneck.window_kind).toBe(tc.expected_window_kind);
    });
  }
});
