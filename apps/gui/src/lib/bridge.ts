import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type {
  DailySpendBucket,
  DashboardSnapshot,
  MenuBarLayoutRule,
  MenuBarPredicate,
  MenuBarSeverity,
  MenuBarToken,
  ModelSpendSummary,
  ProjectSpendSummary,
  ProviderId,
  ProviderSpendSummary,
  SetupActionResult,
  SetupStatus,
  SpendSnapshot,
  SpendTotals,
  TokenCounts,
  UpdateNotice,
  WebConnectorState,
  WebConnectorStatus,
} from "../generated";
export type {
  DailySpendBucket,
  MenuBarLayoutRule,
  MenuBarPredicate,
  MenuBarSeverity,
  MenuBarToken,
  ModelSpendSummary,
  ProjectSpendSummary,
  ProviderId,
  ProviderSpendSummary,
  SetupActionResult,
  SetupStatus,
  SpendSnapshot,
  SpendTotals,
  TokenCounts,
  UpdateNotice,
  WebConnectorState,
  WebConnectorStatus,
};

/**
 * Deterministic preview snapshot used only outside Tauri (Vite browser preview or Playwright).
 */
export const PREVIEW_SNAPSHOT: DashboardSnapshot = {
  schema_version: 2,
  captured_at_unix_secs: 1_765_000_000,
  active_count: 4,
  degraded_count: 0,
  total_providers: 5,
  bottleneck: {
    provider_id: "claude_pro",
    provider_short: "Claude",
    pool_label: null,
    window_kind: "rolling_5h",
    used_percent: 72,
    resets_in_secs: 10_800,
    pace: {
      kind: "burning_hot",
      overrun_ratio: 1.8,
      projected_exhaustion_secs: 2_800,
    },
    plan_label: "Claude Pro",
    account_label: "Personal",
    source_health: "live_local",
    observed_at_unix_secs: 1_764_999_900,
    observation_id: "obs-claude5h0001",
  },
  providers: [
    {
      id: "claude_pro",
      display_name: "Claude",
      short_code: "Claude",
      account_label: "Personal",
      source_health: "live_local",
      detected_path: "~/.claude",
      state: {
        status: "active",
        plan_label: "Claude Pro",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.72,
            elapsed: 0.4,
            window_secs: 18_000,
            resets_in_secs: 10_800,
            pace: {
              kind: "burning_hot",
              overrun_ratio: 1.8,
              projected_exhaustion_secs: 2_800,
            },
            observed_at_unix_secs: 1_764_999_900,
            cost_usd: null,
            budget_usd: null,
          },
          {
            kind: "weekly_7d",
            pool_label: null,
            used: 0.39,
            elapsed: 0.5,
            window_secs: 604_800,
            resets_in_secs: 302_400,
            pace: {
              kind: "on_pace",
              headroom: 0.11,
            },
            observed_at_unix_secs: 1_764_999_900,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [8, 12, 16, 22, 29, 35, 42, 48, 54, 61, 67, 72],
        allowance_history: [
          {
            observed_at_unix_secs: 1_764_989_100,
            used_percent: 42,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_990_000,
            used_percent: 58,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_990_900,
            used_percent: 71,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_991_800,
            used_percent: 84,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_993_000,
            used_percent: 6,
            window_kind: "rolling_5h",
            reset_boundary: true,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_993_900,
            used_percent: 18,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_994_800,
            used_percent: 29,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_997_500,
            used_percent: 41,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: true,
          },
          {
            observed_at_unix_secs: 1_764_998_100,
            used_percent: 48,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_998_700,
            used_percent: 56,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_999_300,
            used_percent: 64,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_999_900,
            used_percent: 72,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
        ],
        top_attribution: {
          top_project: "pace",
          top_model: "claude-sonnet-4-6",
          cache_hit_ratio: 0.89,
        },
      },
    },
    {
      id: "google_ultra",
      display_name: "Google AI",
      short_code: "Gemini",
      account_label: null,
      source_health: "live_local",
      detected_path: "~/.gemini",
      state: {
        status: "active",
        plan_label: "Google AI",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: "Gemini",
            used: 0.34,
            elapsed: 0.6,
            window_secs: 18_000,
            resets_in_secs: 7_200,
            pace: {
              kind: "on_pace",
              headroom: 0.26,
            },
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [12, 16, 18, 23, 28, 31, 34],
        allowance_history: [
          {
            observed_at_unix_secs: 1_764_996_400,
            used_percent: 12,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_997_600,
            used_percent: 20,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_998_800,
            used_percent: 28,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_765_000_000,
            used_percent: 34,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
        ],
        top_attribution: {
          top_project: "pace",
          top_model: "gemini-4-neon",
          cache_hit_ratio: null,
        },
      },
    },
    {
      id: "chat_gpt_plus",
      display_name: "ChatGPT",
      short_code: "Codex",
      account_label: null,
      source_health: "live_local",
      detected_path: "~/.codex",
      state: {
        status: "active",
        plan_label: "ChatGPT Plus",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.24,
            elapsed: 0.35,
            window_secs: 18_000,
            resets_in_secs: 11_700,
            pace: {
              kind: "on_pace",
              headroom: 0.11,
            },
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [10, 12, 15, 18, 22, 24],
        allowance_history: [
          {
            observed_at_unix_secs: 1_764_997_300,
            used_percent: 10,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_998_200,
            used_percent: 16,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_999_100,
            used_percent: 21,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_765_000_000,
            used_percent: 24,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
        ],
        top_attribution: {
          top_project: "pace",
          top_model: "gpt-5-codex",
          cache_hit_ratio: null,
        },
      },
    },
    {
      id: "open_code_go",
      display_name: "OpenCode",
      short_code: "OpenCode",
      account_label: null,
      source_health: "live_local",
      detected_path: "~/.config/opencode",
      state: {
        status: "active",
        plan_label: "OpenCode Go",
        windows: [
          {
            kind: "monthly",
            pool_label: null,
            used: 0.42,
            elapsed: 0.5,
            window_secs: 2_592_000,
            resets_in_secs: 1_296_000,
            pace: {
              kind: "on_pace",
              headroom: 0.08,
            },
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: 4.2,
            budget_usd: 10.0,
          },
        ],
        sparkline: [15, 22, 30, 36, 42],
        allowance_history: [
          {
            observed_at_unix_secs: 1_764_996_400,
            used_percent: 28,
            window_kind: "monthly",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_764_998_200,
            used_percent: 35,
            window_kind: "monthly",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_765_000_000,
            used_percent: 42,
            window_kind: "monthly",
            reset_boundary: false,
            offline_gap: false,
          },
        ],
        top_attribution: null,
      },
    },
    {
      id: "grok_ultra",
      display_name: "Grok",
      short_code: "Grok",
      account_label: null,
      source_health: "detected_no_api",
      detected_path: "~/.grok",
      state: {
        status: "unconfigured",
        hint: "Run `grok login` or add grok_ultra to usage.json",
      },
    },
  ],
};

export const PREVIEW_SETUP_STATUS: SetupStatus = {
  launch_at_login: false,
  launch_at_login_supported: true,
  claude_detected: true,
  claude_hook: { kind: "not_configured" },
  cli_link: { kind: "not_applicable" },
  web_connectors: [
    {
      provider: "claude_pro",
      display_name: "Claude",
      site_label: "claude.ai",
      syncing: false,
      state: { kind: "disconnected" },
    },
    {
      provider: "chat_gpt_plus",
      display_name: "ChatGPT",
      site_label: "chatgpt.com",
      syncing: false,
      state: { kind: "disconnected" },
    },
    {
      provider: "open_code_go",
      display_name: "OpenCode",
      site_label: "opencode.ai",
      syncing: false,
      state: { kind: "disconnected" },
    },
    {
      provider: "grok_ultra",
      display_name: "Grok",
      site_label: "grok.com",
      syncing: false,
      state: { kind: "disconnected" },
    },
    {
      provider: "google_ultra",
      display_name: "Google AI",
      site_label: "gemini.google.com",
      syncing: false,
      state: { kind: "disconnected" },
    },
  ],
};

const ZERO_TOKENS: TokenCounts = {
  input: 0,
  output: 0,
  cache_read: 0,
  cache_write: 0,
  reasoning: 0,
};

function addTokenCounts(a: TokenCounts, b: TokenCounts): TokenCounts {
  return {
    input: a.input + b.input,
    output: a.output + b.output,
    cache_read: a.cache_read + b.cache_read,
    cache_write: a.cache_write + b.cache_write,
    reasoning: a.reasoning + b.reasoning,
  };
}

function subTokenCounts(a: TokenCounts, b: TokenCounts): TokenCounts {
  return {
    input: Math.max(0, a.input - b.input),
    output: Math.max(0, a.output - b.output),
    cache_read: Math.max(0, a.cache_read - b.cache_read),
    cache_write: Math.max(0, a.cache_write - b.cache_write),
    reasoning: Math.max(0, a.reasoning - b.reasoning),
  };
}

function allocateBandTokens(
  days: ReadonlyArray<Omit<DailySpendBucket, "tokens">>,
  target: TokenCounts,
): DailySpendBucket[] {
  const activeIndices = days
    .map((d, idx) => (d.total_tokens > 0 ? idx : -1))
    .filter((idx) => idx >= 0);
  const reasoningIndices = activeIndices.filter((idx) =>
    days[idx]?.by_provider.some((p) => p.provider_id === "chat_gpt_plus"),
  );
  const totalBandTokens = activeIndices.reduce(
    (acc, idx) => acc + (days[idx]?.total_tokens ?? 0),
    0,
  );
  const totalReasonCap = reasoningIndices.reduce(
    (acc, idx) => acc + (days[idx]?.total_tokens ?? 0),
    0,
  );
  const lastActiveIdx = activeIndices.at(-1) ?? -1;
  const lastReasonIdx = reasoningIndices.at(-1) ?? -1;

  let remInput = target.input;
  let remOutput = target.output;
  let remCacheWrite = target.cache_write;
  let remReasoning = target.reasoning;

  const out: DailySpendBucket[] = days.map((d) => ({ ...d, tokens: { ...ZERO_TOKENS } }));
  for (const idx of activeIndices) {
    const day = days[idx];
    if (!day) continue;
    const isLastActive = idx === lastActiveIdx;
    const hasReason = reasoningIndices.includes(idx);
    const reasoning = hasReason
      ? idx === lastReasonIdx
        ? remReasoning
        : Math.min(
            remReasoning,
            Math.round((target.reasoning * day.total_tokens) / Math.max(1, totalReasonCap)),
          )
      : 0;
    remReasoning -= reasoning;

    const input = isLastActive
      ? remInput
      : Math.min(
          remInput,
          Math.round((target.input * day.total_tokens) / Math.max(1, totalBandTokens)),
        );
    remInput -= input;

    const output = isLastActive
      ? remOutput
      : Math.min(
          remOutput,
          Math.round((target.output * day.total_tokens) / Math.max(1, totalBandTokens)),
        );
    remOutput -= output;

    const cacheWrite = isLastActive
      ? remCacheWrite
      : Math.min(
          remCacheWrite,
          Math.round((target.cache_write * day.total_tokens) / Math.max(1, totalBandTokens)),
        );
    remCacheWrite -= cacheWrite;

    const cacheRead = Math.max(0, day.total_tokens - input - output - cacheWrite - reasoning);
    out[idx] = {
      ...day,
      tokens: {
        input,
        output,
        cache_read: cacheRead,
        cache_write: cacheWrite,
        reasoning,
      },
    };
  }
  return out;
}

const PREVIEW_SPEND_TODAY: SpendTotals = {
  tokens: {
    input: 1_420_000,
    output: 310_000,
    cache_read: 16_200_000,
    cache_write: 420_000,
    reasoning: 80_000,
  },
  total_tokens: 18_430_000,
  cost_usd: 14.2,
  cache_savings_usd: 41.8,
  cache_hit_ratio: 0.898,
};

const PREVIEW_SPEND_LAST_7D: SpendTotals = {
  tokens: {
    input: 8_950_000,
    output: 1_940_000,
    cache_read: 98_400_000,
    cache_write: 2_310_000,
    reasoning: 520_000,
  },
  total_tokens: 112_120_000,
  cost_usd: 86.45,
  cache_savings_usd: 254.2,
  cache_hit_ratio: 0.897,
};

const PREVIEW_SPEND_PERIOD_30D: SpendTotals = {
  tokens: {
    input: 24_600_000,
    output: 5_180_000,
    cache_read: 268_400_000,
    cache_write: 6_120_000,
    reasoning: 1_480_000,
  },
  total_tokens: 305_780_000,
  cost_usd: 218.4,
  cache_savings_usd: 684.5,
  cache_hit_ratio: 0.897,
};

const RAW_PREVIEW_DAILY_30D: ReadonlyArray<Omit<DailySpendBucket, "tokens">> = [
  {
    date: "2025-11-07",
    cost_usd: 3.1,
    total_tokens: 4_200_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 3.1, total_tokens: 4_200_000, has_unpriced: false },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-08",
    cost_usd: 0,
    total_tokens: 0,
    by_provider: [],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-09",
    cost_usd: 1.8,
    total_tokens: 2_500_000,
    by_provider: [
      {
        provider_id: "google_ultra",
        cost_usd: 1.8,
        total_tokens: 2_500_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-10",
    cost_usd: 6.4,
    total_tokens: 8_900_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 4.2, total_tokens: 5_400_000, has_unpriced: false },
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 2.2,
        total_tokens: 3_500_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-11",
    cost_usd: 8.2,
    total_tokens: 12_100_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 2.5, total_tokens: 3_200_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 2.7,
        total_tokens: 3_900_000,
        has_unpriced: false,
      },
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 3.0,
        total_tokens: 5_000_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-12",
    cost_usd: 5.1,
    total_tokens: 7_300_000,
    by_provider: [
      {
        provider_id: "google_ultra",
        cost_usd: 3.2,
        total_tokens: 4_600_000,
        has_unpriced: false,
      },
      { provider_id: "claude_pro", cost_usd: 1.9, total_tokens: 2_700_000, has_unpriced: false },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-13",
    cost_usd: 4.9,
    total_tokens: 6_800_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 4.9, total_tokens: 6_800_000, has_unpriced: false },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-14",
    cost_usd: 9.6,
    total_tokens: 13_400_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 6.1, total_tokens: 8_300_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 3.5,
        total_tokens: 5_100_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-15",
    cost_usd: 2.2,
    total_tokens: 3_100_000,
    by_provider: [
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 2.2,
        total_tokens: 3_100_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-16",
    cost_usd: 0,
    total_tokens: 0,
    by_provider: [],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-17",
    cost_usd: 7.5,
    total_tokens: 10_600_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 4.6, total_tokens: 6_200_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 2.9,
        total_tokens: 4_400_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-18",
    cost_usd: 11.4,
    total_tokens: 18_600_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 3.6, total_tokens: 6_400_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 4.4,
        total_tokens: 6_300_000,
        has_unpriced: false,
      },
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 3.4,
        total_tokens: 5_900_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-19",
    cost_usd: 6.8,
    total_tokens: 9_500_000,
    by_provider: [
      {
        provider_id: "google_ultra",
        cost_usd: 4.1,
        total_tokens: 5_900_000,
        has_unpriced: false,
      },
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 2.7,
        total_tokens: 3_600_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-20",
    cost_usd: 5.9,
    total_tokens: 8_200_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 5.9, total_tokens: 8_200_000, has_unpriced: false },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-21",
    cost_usd: 8.7,
    total_tokens: 12_100_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 5.1, total_tokens: 7_000_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 3.6,
        total_tokens: 5_100_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-22",
    cost_usd: 3.4,
    total_tokens: 4_900_000,
    by_provider: [
      {
        provider_id: "open_code_go",
        cost_usd: 1.2,
        total_tokens: 2_100_000,
        has_unpriced: false,
      },
      { provider_id: "claude_pro", cost_usd: 2.2, total_tokens: 2_800_000, has_unpriced: false },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-23",
    cost_usd: 1.5,
    total_tokens: 2_300_000,
    by_provider: [
      {
        provider_id: "google_ultra",
        cost_usd: 1.5,
        total_tokens: 2_300_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-24",
    cost_usd: 9.2,
    total_tokens: 13_480_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 5.8, total_tokens: 7_900_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 1.4,
        total_tokens: 2_200_000,
        has_unpriced: false,
      },
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 2.0,
        total_tokens: 3_380_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-25",
    cost_usd: 10.1,
    total_tokens: 14_200_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 6.4, total_tokens: 8_800_000, has_unpriced: false },
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 3.7,
        total_tokens: 5_400_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-26",
    cost_usd: 7.3,
    total_tokens: 10_400_000,
    by_provider: [
      {
        provider_id: "google_ultra",
        cost_usd: 4.5,
        total_tokens: 6_400_000,
        has_unpriced: false,
      },
      { provider_id: "claude_pro", cost_usd: 2.8, total_tokens: 4_000_000, has_unpriced: false },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-27",
    cost_usd: 6.2,
    total_tokens: 8_600_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 4.0, total_tokens: 5_500_000, has_unpriced: false },
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 2.2,
        total_tokens: 3_100_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-28",
    cost_usd: 8.9,
    total_tokens: 16_820_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 5.3, total_tokens: 7_400_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 0.6,
        total_tokens: 3_020_000,
        has_unpriced: false,
      },
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 1.5,
        total_tokens: 2_200_000,
        has_unpriced: false,
      },
      {
        provider_id: "open_code_go",
        cost_usd: 1.5,
        total_tokens: 4_200_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-29",
    cost_usd: 3.75,
    total_tokens: 5_660_000,
    by_provider: [
      {
        provider_id: "google_ultra",
        cost_usd: 2.25,
        total_tokens: 3_460_000,
        has_unpriced: false,
      },
      {
        provider_id: "open_code_go",
        cost_usd: 1.5,
        total_tokens: 2_200_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-11-30",
    cost_usd: 9.8,
    total_tokens: 13_900_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 6.0, total_tokens: 8_200_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 3.8,
        total_tokens: 5_700_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-12-01",
    cost_usd: 12.6,
    total_tokens: 15_400_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 7.4, total_tokens: 8_100_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 5.2,
        total_tokens: 7_300_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-12-02",
    cost_usd: 15.8,
    total_tokens: 17_900_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 9.5, total_tokens: 9_400_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 4.1,
        total_tokens: 5_800_000,
        has_unpriced: false,
      },
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 2.2,
        total_tokens: 2_700_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-12-03",
    cost_usd: 11.2,
    total_tokens: 15_300_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 6.8, total_tokens: 9_100_000, has_unpriced: false },
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 4.4,
        total_tokens: 6_200_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-12-04",
    cost_usd: 13.45,
    total_tokens: 17_990_000,
    by_provider: [
      {
        provider_id: "google_ultra",
        cost_usd: 7.25,
        total_tokens: 9_890_000,
        has_unpriced: false,
      },
      { provider_id: "claude_pro", cost_usd: 6.2, total_tokens: 8_100_000, has_unpriced: false },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-12-05",
    cost_usd: 9.4,
    total_tokens: 13_200_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 5.9, total_tokens: 7_900_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 3.5,
        total_tokens: 5_300_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
  {
    date: "2025-12-06",
    cost_usd: 14.2,
    total_tokens: 18_430_000,
    by_provider: [
      { provider_id: "claude_pro", cost_usd: 8.4, total_tokens: 10_600_000, has_unpriced: false },
      {
        provider_id: "google_ultra",
        cost_usd: 4.2,
        total_tokens: 5_630_000,
        has_unpriced: false,
      },
      {
        provider_id: "chat_gpt_plus",
        cost_usd: 1.6,
        total_tokens: 2_200_000,
        has_unpriced: false,
      },
    ],
    has_unpriced: false,
    has_estimated_allocation: false,
  },
];

const PREVIEW_DAILY_30D: DailySpendBucket[] = [
  ...allocateBandTokens(
    RAW_PREVIEW_DAILY_30D.slice(0, 23),
    subTokenCounts(PREVIEW_SPEND_PERIOD_30D.tokens, PREVIEW_SPEND_LAST_7D.tokens),
  ),
  ...allocateBandTokens(
    RAW_PREVIEW_DAILY_30D.slice(23, 29),
    subTokenCounts(PREVIEW_SPEND_LAST_7D.tokens, PREVIEW_SPEND_TODAY.tokens),
  ),
  {
    ...(RAW_PREVIEW_DAILY_30D[29] as Omit<DailySpendBucket, "tokens">),
    tokens: { ...PREVIEW_SPEND_TODAY.tokens },
  },
];

export const PREVIEW_SPEND_SNAPSHOT: SpendSnapshot = {
  schema_version: 1,
  captured_at_unix_secs: 1_765_000_000,
  today_date: "2025-12-06",
  window_days: 30,
  today: PREVIEW_SPEND_TODAY,
  last_7d: PREVIEW_SPEND_LAST_7D,
  period: PREVIEW_SPEND_PERIOD_30D,
  daily: PREVIEW_DAILY_30D,
  by_provider: [
    {
      provider_id: "claude_pro",
      display_name: "Claude",
      short_code: "Claude",
      today_cost_usd: 8.4,
      today_tokens: 10_600_000,
      period_cost_usd: 118.6,
      period_tokens: 156_200_000,
      tokens: {
        input: 12_100_000,
        output: 2_480_000,
        cache_read: 137_900_000,
        cache_write: 3_720_000,
        reasoning: 0,
      },
      cache_savings_usd: 382.4,
      cache_hit_ratio: 0.897,
      top_model: "claude-sonnet-4-6",
      top_project: "pace",
      has_unpriced: false,
      today_has_unpriced: false,
      has_partial_coverage: false,
    },
    {
      provider_id: "google_ultra",
      display_name: "Google AI",
      short_code: "Gemini",
      today_cost_usd: 4.2,
      today_tokens: 5_630_000,
      period_cost_usd: 64.5,
      period_tokens: 94_800_000,
      tokens: {
        input: 7_900_000,
        output: 1_620_000,
        cache_read: 84_100_000,
        cache_write: 1_180_000,
        reasoning: 0,
      },
      cache_savings_usd: 198.2,
      cache_hit_ratio: 0.902,
      top_model: "gemini-4-neon",
      top_project: "pace",
      has_unpriced: false,
      today_has_unpriced: false,
      has_partial_coverage: false,
    },
    {
      provider_id: "chat_gpt_plus",
      display_name: "ChatGPT",
      short_code: "Codex",
      today_cost_usd: 1.6,
      today_tokens: 2_200_000,
      period_cost_usd: 31.1,
      period_tokens: 46_280_000,
      tokens: {
        input: 3_800_000,
        output: 920_000,
        cache_read: 38_860_000,
        cache_write: 1_220_000,
        reasoning: 1_480_000,
      },
      cache_savings_usd: 91.5,
      cache_hit_ratio: 0.886,
      top_model: "gpt-5.3-codex",
      top_project: "pace",
      has_unpriced: false,
      today_has_unpriced: false,
      has_partial_coverage: false,
    },
    {
      provider_id: "open_code_go",
      display_name: "OpenCode",
      short_code: "OpenCode",
      today_cost_usd: 0,
      today_tokens: 0,
      period_cost_usd: 4.2,
      period_tokens: 8_500_000,
      tokens: {
        input: 800_000,
        output: 160_000,
        cache_read: 7_540_000,
        cache_write: 0,
        reasoning: 0,
      },
      cache_savings_usd: 12.4,
      cache_hit_ratio: 0.904,
      top_model: "deepseek-v4.1-flash",
      top_project: "baro",
      has_unpriced: false,
      today_has_unpriced: false,
      has_partial_coverage: false,
    },
  ],
  by_model: [
    {
      provider_id: "claude_pro",
      model: "claude-sonnet-4-6",
      tokens: {
        input: 9_800_000,
        output: 2_010_000,
        cache_read: 118_400_000,
        cache_write: 3_120_000,
        reasoning: 0,
      },
      total_tokens: 133_330_000,
      cost_usd: 94.2,
      cache_hit_ratio: 0.902,
      priced: true,
      has_unpriced: false,
    },
    {
      provider_id: "google_ultra",
      model: "gemini-4-neon",
      tokens: {
        input: 7_900_000,
        output: 1_620_000,
        cache_read: 84_100_000,
        cache_write: 1_180_000,
        reasoning: 0,
      },
      total_tokens: 94_800_000,
      cost_usd: 64.5,
      cache_hit_ratio: 0.902,
      priced: true,
      has_unpriced: false,
    },
    {
      provider_id: "chat_gpt_plus",
      model: "gpt-5.3-codex",
      tokens: {
        input: 3_800_000,
        output: 920_000,
        cache_read: 38_860_000,
        cache_write: 1_220_000,
        reasoning: 1_480_000,
      },
      total_tokens: 46_280_000,
      cost_usd: 31.1,
      cache_hit_ratio: 0.886,
      priced: true,
      has_unpriced: false,
    },
    {
      provider_id: "claude_pro",
      model: "claude-opus-4-6",
      tokens: {
        input: 2_300_000,
        output: 470_000,
        cache_read: 19_500_000,
        cache_write: 600_000,
        reasoning: 0,
      },
      total_tokens: 22_870_000,
      cost_usd: 24.4,
      cache_hit_ratio: 0.87,
      priced: true,
      has_unpriced: false,
    },
    {
      provider_id: "open_code_go",
      model: "deepseek-v4.1-flash",
      tokens: {
        input: 800_000,
        output: 160_000,
        cache_read: 7_540_000,
        cache_write: 0,
        reasoning: 0,
      },
      total_tokens: 8_500_000,
      cost_usd: 4.2,
      cache_hit_ratio: 0.904,
      priced: true,
      has_unpriced: false,
    },
  ],
  by_project: [
    {
      project: "pace",
      total_tokens: 241_200_000,
      cost_usd: 174.8,
      providers: ["claude_pro", "google_ultra", "chat_gpt_plus"],
      has_unpriced: false,
    },
    {
      project: "baro",
      total_tokens: 46_180_000,
      cost_usd: 31.2,
      providers: ["claude_pro", "open_code_go"],
      has_unpriced: false,
    },
    {
      project: "dotfiles",
      total_tokens: 18_400_000,
      cost_usd: 12.4,
      providers: ["google_ultra", "chat_gpt_plus"],
      has_unpriced: false,
    },
  ],
  has_unpriced_models: false,
  has_partial_coverage: false,
  partial_providers: [],
  has_estimated_daily: false,
  recent_tokens_per_min: 14_200,
  pricing_note: "API-equivalent estimate from local session logs",
};

export type SpendWindowDays = 7 | 30 | 90;

function formatUtcIsoDate(ms: number): string {
  return new Date(ms).toISOString().slice(0, 10);
}

/** Builds a deterministic, conserved preview SpendSnapshot for `7d`, `30d`, or `90d`. */
export function buildPreviewSpendSnapshot(windowDays: number): SpendSnapshot {
  if (windowDays === 30) {
    return PREVIEW_SPEND_SNAPSHOT;
  }
  if (windowDays <= 7) {
    const daily = PREVIEW_SPEND_SNAPSHOT.daily.slice(-7);
    const byProvider: ProviderSpendSummary[] = [];
    for (const base of PREVIEW_SPEND_SNAPSHOT.by_provider) {
      let periodTokens = 0;
      let periodCost = 0;
      for (const day of daily) {
        const slice = day.by_provider.find((p) => p.provider_id === base.provider_id);
        if (slice) {
          periodTokens += slice.total_tokens;
          periodCost += slice.cost_usd;
        }
      }
      if (periodTokens === 0 && periodCost === 0) {
        continue;
      }
      const scale = base.period_tokens > 0 ? periodTokens / base.period_tokens : 0;
      const input = Math.round(base.tokens.input * scale);
      const output = Math.round(base.tokens.output * scale);
      const cacheWrite = Math.round(base.tokens.cache_write * scale);
      const reasoning = Math.round(base.tokens.reasoning * scale);
      const cacheRead = Math.max(0, periodTokens - input - output - cacheWrite - reasoning);
      byProvider.push({
        ...base,
        period_tokens: periodTokens,
        period_cost_usd: Number(periodCost.toFixed(2)),
        tokens: { input, output, cache_read: cacheRead, cache_write: cacheWrite, reasoning },
      });
    }
    byProvider.sort((a, b) => b.period_tokens - a.period_tokens);
    return {
      ...PREVIEW_SPEND_SNAPSHOT,
      window_days: 7,
      period: PREVIEW_SPEND_SNAPSHOT.last_7d,
      daily,
      by_provider: byProvider,
    };
  }

  // 90-day preview: deterministically prepend 60 historical days before 2025-11-07.
  const firstMs = Date.parse("2025-11-07T00:00:00Z");
  const earlier: DailySpendBucket[] = [];
  let extraTokens = { ...ZERO_TOKENS };
  let extraCost = 0;
  for (let i = 60; i >= 1; i -= 1) {
    const template = PREVIEW_DAILY_30D[(60 - i) % PREVIEW_DAILY_30D.length];
    const date = formatUtcIsoDate(firstMs - i * 86_400_000);
    if (!template) continue;
    const cost = Number((template.cost_usd * 0.75).toFixed(2));
    const tokens: TokenCounts = {
      input: Math.round(template.tokens.input * 0.75),
      output: Math.round(template.tokens.output * 0.75),
      cache_read: Math.round(template.tokens.cache_read * 0.75),
      cache_write: Math.round(template.tokens.cache_write * 0.75),
      reasoning: Math.round(template.tokens.reasoning * 0.75),
    };
    const total =
      tokens.input + tokens.output + tokens.cache_read + tokens.cache_write + tokens.reasoning;
    extraTokens = addTokenCounts(extraTokens, tokens);
    extraCost += cost;
    earlier.push({
      date,
      cost_usd: cost,
      tokens,
      total_tokens: total,
      by_provider: template.by_provider.map((p) => ({
        ...p,
        cost_usd: Number((p.cost_usd * 0.75).toFixed(2)),
        total_tokens: Math.round(p.total_tokens * 0.75),
      })),
      has_unpriced: false,
      has_estimated_allocation: false,
    });
  }
  const periodTokens = addTokenCounts(PREVIEW_SPEND_SNAPSHOT.period.tokens, extraTokens);
  const periodTotal =
    periodTokens.input +
    periodTokens.output +
    periodTokens.cache_read +
    periodTokens.cache_write +
    periodTokens.reasoning;
  const cacheDenom = periodTokens.input + periodTokens.cache_read + periodTokens.cache_write;
  return {
    ...PREVIEW_SPEND_SNAPSHOT,
    window_days: 90,
    period: {
      tokens: periodTokens,
      total_tokens: periodTotal,
      cost_usd: Number((PREVIEW_SPEND_SNAPSHOT.period.cost_usd + extraCost).toFixed(2)),
      cache_savings_usd: Number((PREVIEW_SPEND_SNAPSHOT.period.cache_savings_usd * 2.5).toFixed(2)),
      cache_hit_ratio: cacheDenom > 0 ? periodTokens.cache_read / cacheDenom : null,
    },
    daily: [...earlier, ...PREVIEW_SPEND_SNAPSHOT.daily],
    by_provider: PREVIEW_SPEND_SNAPSHOT.by_provider.map((p) => ({
      ...p,
      period_tokens: Math.round(p.period_tokens * 2.5),
      period_cost_usd: Number((p.period_cost_usd * 2.5).toFixed(2)),
    })),
    by_model: PREVIEW_SPEND_SNAPSHOT.by_model.map((m) => ({
      ...m,
      total_tokens: Math.round(m.total_tokens * 2.5),
      cost_usd: Number((m.cost_usd * 2.5).toFixed(2)),
    })),
    by_project: PREVIEW_SPEND_SNAPSHOT.by_project.map((proj) => ({
      ...proj,
      total_tokens: Math.round(proj.total_tokens * 2.5),
      cost_usd: Number((proj.cost_usd * 2.5).toFixed(2)),
    })),
  };
}

export type MenuBarDisplay = "icon_only" | "icon_percent" | "icon_full" | "custom";
export const MAX_MENU_BAR_RULES = 8;

export function defaultMenuBarRules(): MenuBarLayoutRule[] {
  return [
    { token: "pace", when: { kind: "when_used_at_least", min_used_percent: 70 } },
    { token: "resetCountdown", when: { kind: "when_reset_within_secs", max_secs: 3_600 } },
  ];
}

function isMenuBarToken(value: unknown): value is MenuBarToken {
  return (
    value === "pace" ||
    value === "resetCountdown" ||
    value === "resetAbsolute" ||
    value === "tokensSparkline"
  );
}

function isMenuBarSeverity(value: unknown): value is MenuBarSeverity {
  return value === "burning_hot" || value === "exhausted";
}

function sanitizeMenuBarPredicate(raw: unknown): MenuBarPredicate | null {
  if (typeof raw !== "object" || raw === null) {
    return null;
  }
  const obj = raw as Record<string, unknown>;
  switch (obj.kind) {
    case "always":
      return { kind: "always" };
    case "when_pace_at_least":
      return isMenuBarSeverity(obj.min_severity)
        ? { kind: "when_pace_at_least", min_severity: obj.min_severity }
        : null;
    case "when_used_at_least": {
      const n = typeof obj.min_used_percent === "number" ? obj.min_used_percent : Number.NaN;
      if (!Number.isFinite(n)) {
        return null;
      }
      return {
        kind: "when_used_at_least",
        min_used_percent: Math.max(0, Math.min(100, Math.round(n))),
      };
    }
    case "when_reset_within_secs": {
      const n = typeof obj.max_secs === "number" ? obj.max_secs : Number.NaN;
      if (!Number.isFinite(n)) {
        return null;
      }
      return {
        kind: "when_reset_within_secs",
        max_secs: Math.max(0, Math.floor(n)),
      };
    }
    default:
      return null;
  }
}

export function sanitizeMenuBarRules(raw: unknown): MenuBarLayoutRule[] {
  if (!Array.isArray(raw)) {
    return defaultMenuBarRules();
  }
  const out: MenuBarLayoutRule[] = [];
  for (const item of raw) {
    if (out.length >= MAX_MENU_BAR_RULES) {
      break;
    }
    if (typeof item !== "object" || item === null) {
      continue;
    }
    const rec = item as Record<string, unknown>;
    if (!isMenuBarToken(rec.token)) {
      continue;
    }
    const when = sanitizeMenuBarPredicate(rec.when);
    if (!when) {
      continue;
    }
    out.push({ token: rec.token, when });
  }
  return out;
}
export type TrayColorMode = "template" | "dark_bar" | "light_bar";
export type EffectivePlatformTheme = "macos" | "windows" | "linux";
export type TrayFocus =
  | "auto"
  | "overall"
  | "claude_pro"
  | "google_ultra"
  | "chat_gpt_plus"
  | "open_code_go"
  | "grok_ultra"
  | "git_hub_copilot";
export type ColorScheme = "auto" | "light" | "dark";
export type UiPalette = "slate" | "stone";
export type RowDensity = "comfortable" | "compact";
export type PopoverLayout = "all" | "single";
export type AppIconVariant = "bright" | "twilight" | "mono";
export type SettingsTab = "appearance" | "menubar" | "providers" | "spend" | "general";

export interface UiAppearance {
  app_version: string;
  host_platform: EffectivePlatformTheme;
  effective_theme: EffectivePlatformTheme;
  tray_title_supported: boolean;
  tray_color_mode: TrayColorMode;
  menu_bar_display: MenuBarDisplay;
  menu_bar_rules: MenuBarLayoutRule[];
  tray_focus: TrayFocus;
  color_scheme: ColorScheme;
  palette: UiPalette;
  density: RowDensity;
  default_layout: PopoverLayout;
  app_icon: AppIconVariant;
  show_popover_spend: boolean;
  show_tray_tokens: boolean;
  notify_on_reset: boolean;
  revision: number;
}

export interface UiPreferencesPatch {
  menu_bar_display?: MenuBarDisplay;
  menu_bar_rules?: MenuBarLayoutRule[];
  tray_focus?: TrayFocus;
  color_scheme?: ColorScheme;
  palette?: UiPalette;
  density?: RowDensity;
  default_layout?: PopoverLayout;
  app_icon?: AppIconVariant;
  show_popover_spend?: boolean;
  show_tray_tokens?: boolean;
  notify_on_reset?: boolean;
}

export function sanitizeSettingsTab(raw: string | null | undefined): SettingsTab {
  switch (raw?.trim()) {
    case "menubar":
      return "menubar";
    case "providers":
      return "providers";
    case "spend":
      return "spend";
    case "general":
      return "general";
    default:
      return "appearance";
  }
}

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

function shiftPreviewSnapshotToNow(base: DashboardSnapshot): DashboardSnapshot {
  const delta = Math.floor(Date.now() / 1000) - base.captured_at_unix_secs;
  if (delta === 0) {
    return base;
  }
  const shiftOpt = (ts: number | null | undefined): number | null =>
    ts === null || ts === undefined ? null : ts + delta;
  return {
    ...base,
    captured_at_unix_secs: base.captured_at_unix_secs + delta,
    evaluated_at_unix_secs: shiftOpt(base.evaluated_at_unix_secs),
    bottleneck: base.bottleneck
      ? {
          ...base.bottleneck,
          observed_at_unix_secs: shiftOpt(base.bottleneck.observed_at_unix_secs),
          resets_at_unix_secs: shiftOpt(base.bottleneck.resets_at_unix_secs),
        }
      : null,
    providers: base.providers.map((p) => {
      if (p.state.status !== "active") {
        return p;
      }
      return {
        ...p,
        state: {
          ...p.state,
          windows: p.state.windows.map((w) => ({
            ...w,
            observed_at_unix_secs: shiftOpt(w.observed_at_unix_secs),
            resets_at_unix_secs: shiftOpt(w.resets_at_unix_secs),
          })),
        },
      };
    }),
  };
}

export async function fetchDashboardSnapshot(force = false): Promise<DashboardSnapshot> {
  if (isTauriRuntime()) {
    return invoke<DashboardSnapshot>("get_dashboard_snapshot", { force });
  }
  return shiftPreviewSnapshotToNow(PREVIEW_SNAPSHOT);
}

export async function fetchSpendSnapshot(
  force = false,
  waitForFresh = false,
  windowDays?: number,
): Promise<SpendSnapshot> {
  if (isTauriRuntime()) {
    return invoke<SpendSnapshot>("get_spend_snapshot", {
      force,
      waitForFresh,
      ...(windowDays !== undefined ? { windowDays } : {}),
    });
  }
  return buildPreviewSpendSnapshot(windowDays ?? 30);
}

export interface UpdateInstallState {
  installing: boolean;
  message: string | null;
}

const DEFAULT_UPDATE_INSTALL_STATE: UpdateInstallState = {
  installing: false,
  message: null,
};

export async function fetchUpdateNotice(): Promise<UpdateNotice | null> {
  if (isTauriRuntime()) {
    return invoke<UpdateNotice | null>("get_update_notice");
  }
  return null;
}

export async function checkForUpdatesNow(): Promise<string> {
  if (isTauriRuntime()) {
    return invoke<string>("check_for_updates_now");
  }
  return "Up to date";
}

export async function fetchUpdateInstallState(): Promise<UpdateInstallState> {
  if (isTauriRuntime()) {
    return invoke<UpdateInstallState>("get_update_install_state");
  }
  return DEFAULT_UPDATE_INSTALL_STATE;
}

export async function installInAppUpdate(): Promise<string> {
  if (isTauriRuntime()) {
    return invoke<string>("install_in_app_update");
  }
  throw new Error("In-app updates require the pace desktop runtime");
}

export async function fetchSetupStatus(): Promise<SetupStatus> {
  if (isTauriRuntime()) {
    return invoke<SetupStatus>("get_setup_status");
  }
  return PREVIEW_SETUP_STATUS;
}

export async function setLaunchAtLogin(enabled: boolean): Promise<SetupActionResult> {
  if (isTauriRuntime()) {
    return invoke<SetupActionResult>("set_launch_at_login", { enabled });
  }
  throw new Error("Launch at login requires the pace desktop runtime");
}

export async function installMacosCli(): Promise<SetupActionResult> {
  if (isTauriRuntime()) {
    return invoke<SetupActionResult>("install_macos_cli");
  }
  throw new Error("CLI installation requires the pace desktop runtime");
}

export async function connectWebProvider(provider: ProviderId): Promise<SetupActionResult> {
  if (isTauriRuntime()) {
    return invoke<SetupActionResult>("connect_web_provider", { provider });
  }
  throw new Error("Web account sign-in requires the pace desktop runtime");
}

export async function refreshWebProvider(provider: ProviderId): Promise<SetupActionResult> {
  if (isTauriRuntime()) {
    return invoke<SetupActionResult>("refresh_web_provider", { provider });
  }
  throw new Error("Web account sync requires the pace desktop runtime");
}

export async function disconnectWebProvider(provider: ProviderId): Promise<SetupActionResult> {
  if (isTauriRuntime()) {
    return invoke<SetupActionResult>("disconnect_web_provider", { provider });
  }
  throw new Error("Web account disconnect requires the pace desktop runtime");
}

export async function openSettingsWindow(tab?: SettingsTab): Promise<void> {
  if (isTauriRuntime()) {
    await invoke("open_settings_window", { tab: tab ?? "appearance" });
  }
}

export async function closeSettingsWindow(): Promise<void> {
  if (isTauriRuntime()) {
    await invoke("close_settings_window");
  }
}

export async function takePendingSettingsTab(): Promise<SettingsTab | null> {
  if (isTauriRuntime()) {
    const raw = await invoke<string | null>("take_pending_settings_tab");
    return raw ? sanitizeSettingsTab(raw) : null;
  }
  return null;
}

export async function subscribeSettingsTab(onTab: (tab: SettingsTab) => void): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<string>("pace://settings-tab", (event) => {
    onTab(sanitizeSettingsTab(event.payload));
  });
}

/**
 * Subscribing makes Tauri hold the native close until `closeSettingsWindow` destroys the window.
 * `onCloseRequested` from the window API would need the `allow-destroy` capability instead.
 */
export async function subscribeSettingsCloseRequested(
  onCloseRequested: () => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return getCurrentWindow().listen("tauri://close-requested", () => {
    onCloseRequested();
  });
}

export async function subscribeSettingsQuitRequested(
  onQuitRequested: () => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return getCurrentWindow().listen("pace://quit-requested", () => {
    onQuitRequested();
  });
}

export async function finishAppQuit(): Promise<void> {
  if (isTauriRuntime()) {
    await invoke("finish_app_quit");
  }
}

export async function hidePopoverWindow(): Promise<void> {
  if (isTauriRuntime()) {
    await invoke("hide_popover");
  }
}

export async function startPopoverBottomResize(
  hostPlatform: EffectivePlatformTheme = detectBrowserPlatform(),
): Promise<boolean> {
  if (!isTauriRuntime() || hostPlatform === "macos") {
    // Tauri Runtime Wry 2.13.0 discards Tao's NotSupported error on macOS, so
    // `startResizeDragging("South")` resolves as a no-op; caller uses manual drag directly.
    return false;
  }
  try {
    await getCurrentWindow().startResizeDragging("South");
    return true;
  } catch {
    return false;
  }
}

export async function manualResizePopoverWindow(height: number): Promise<number | null> {
  if (isTauriRuntime()) {
    const applied = await invoke<number | null>("manual_resize_popover", { height });
    return typeof applied === "number" && Number.isFinite(applied) ? applied : null;
  }
  return null;
}

export async function resizePopoverWindow(height: number): Promise<number | null> {
  if (isTauriRuntime()) {
    const applied = await invoke<number | null>("resize_popover", { height });
    return typeof applied === "number" && Number.isFinite(applied) ? applied : null;
  }
  return null;
}

export async function subscribePopoverAutoHeight(
  onHeight: (height: number) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<number>("pace://popover-auto-height", (event) => {
    if (typeof event.payload === "number" && Number.isFinite(event.payload)) {
      onHeight(event.payload);
    }
  });
}

export async function subscribePopoverManualResize(
  onHeight: (height: number) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<number>("pace://popover-manual-resize", (event) => {
    if (typeof event.payload === "number" && Number.isFinite(event.payload)) {
      onHeight(event.payload);
    }
  });
}

export interface ProbeStateSnapshot {
  probing: boolean;
  seq: number;
}

export async function fetchProbeInFlight(): Promise<ProbeStateSnapshot> {
  if (isTauriRuntime()) {
    return invoke<ProbeStateSnapshot>("is_probe_in_flight");
  }
  return { probing: false, seq: 0 };
}

export async function subscribeProbeState(
  onProbing: (state: ProbeStateSnapshot) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<ProbeStateSnapshot>("pace://probe-state", (event) => {
    onProbing(event.payload);
  });
}

export interface FocusWarningTarget {
  provider_id: ProviderId;
  account_label: string | null;
  window_kind: import("../generated").WindowKind;
  pool_label: string | null;
  observation_id: string | null;
  used_percent: number;
  used_ppm: number | null;
  window_secs?: number | null;
  observed_at_unix_secs: number | null;
  resets_at_unix_secs: number | null;
  resets_in_secs: number | null;
  pace_kind: import("../generated").PaceStatus["kind"];
}

export async function subscribeFocusWarning(
  onFocus: (target: FocusWarningTarget) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<FocusWarningTarget>("pace://focus-warning", (event) => {
    onFocus(event.payload);
  });
}

export async function subscribeSnapshotUpdates(
  onSnapshot: (snapshot: DashboardSnapshot) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<DashboardSnapshot>("pace://snapshot", (event) => {
    onSnapshot(event.payload);
  });
}

export async function subscribeSpendUpdates(
  onSpend: (spend: SpendSnapshot) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<SpendSnapshot>("pace://spend", (event) => {
    onSpend(event.payload);
  });
}

export async function subscribeUpdateNotice(
  onUpdate: (notice: UpdateNotice | null) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<UpdateNotice | null>("pace://update", (event) => {
    onUpdate(event.payload);
  });
}

export async function subscribeUpdateInstallState(
  onState: (state: UpdateInstallState) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<UpdateInstallState>("pace://update-install", (event) => {
    onState(event.payload);
  });
}

export async function subscribeSetupUpdated(onSetupUpdated: () => void): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen("pace://setup-updated", () => {
    onSetupUpdated();
  });
}

export function detectBrowserPlatform(): EffectivePlatformTheme {
  if (typeof navigator !== "undefined") {
    const ua = navigator.userAgent.toLowerCase();
    if (ua.includes("mac") || ua.includes("darwin")) {
      return "macos";
    }
    if (ua.includes("win")) {
      return "windows";
    }
  }
  return "linux";
}

function defaultPreviewTrayColorMode(host: EffectivePlatformTheme): TrayColorMode {
  if (host === "macos") {
    return "template";
  }
  const prefersDark =
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-color-scheme: dark)").matches;
  return prefersDark ? "light_bar" : "dark_bar";
}

function sanitizeTrayColorMode(raw: unknown, fallback: TrayColorMode): TrayColorMode {
  if (raw === "template" || raw === "dark_bar" || raw === "light_bar") {
    return raw;
  }
  return fallback;
}

function sanitizeMenuBarDisplay(raw: unknown, fallback: MenuBarDisplay): MenuBarDisplay {
  if (raw === "icon_only" || raw === "icon_percent" || raw === "icon_full" || raw === "custom") {
    return raw;
  }
  return fallback;
}

export function defaultPreviewUiAppearance(): UiAppearance {
  const host = detectBrowserPlatform();
  return {
    app_version: "1.6.0",
    host_platform: host,
    effective_theme: host,
    tray_title_supported: host !== "windows",
    tray_color_mode: defaultPreviewTrayColorMode(host),
    menu_bar_display: "icon_only",
    menu_bar_rules: defaultMenuBarRules(),
    tray_focus: "auto",
    color_scheme: "auto",
    palette: "slate",
    density: "comfortable",
    default_layout: "all",
    app_icon: "bright",
    show_popover_spend: false,
    show_tray_tokens: false,
    notify_on_reset: true,
    revision: 0,
  };
}

export function normalizeUiAppearance(raw: Partial<UiAppearance>): UiAppearance {
  const base = defaultPreviewUiAppearance();
  const host = raw.host_platform ?? base.host_platform;
  const fallbackTrayMode = defaultPreviewTrayColorMode(host);
  return {
    app_version: typeof raw.app_version === "string" ? raw.app_version : base.app_version,
    host_platform: host,
    effective_theme: host,
    tray_title_supported:
      typeof raw.tray_title_supported === "boolean"
        ? raw.tray_title_supported
        : base.tray_title_supported,
    tray_color_mode: sanitizeTrayColorMode(raw.tray_color_mode, fallbackTrayMode),
    menu_bar_display: sanitizeMenuBarDisplay(raw.menu_bar_display, base.menu_bar_display),
    menu_bar_rules: Array.isArray(raw.menu_bar_rules)
      ? sanitizeMenuBarRules(raw.menu_bar_rules)
      : base.menu_bar_rules,
    tray_focus: raw.tray_focus ?? base.tray_focus,
    color_scheme: raw.color_scheme ?? base.color_scheme,
    palette: raw.palette ?? base.palette,
    density: raw.density ?? base.density,
    default_layout: raw.default_layout ?? base.default_layout,
    app_icon: raw.app_icon ?? base.app_icon,
    show_popover_spend:
      typeof raw.show_popover_spend === "boolean"
        ? raw.show_popover_spend
        : base.show_popover_spend,
    show_tray_tokens:
      typeof raw.show_tray_tokens === "boolean" ? raw.show_tray_tokens : base.show_tray_tokens,
    notify_on_reset:
      typeof raw.notify_on_reset === "boolean" ? raw.notify_on_reset : base.notify_on_reset,
    revision: typeof raw.revision === "number" ? raw.revision : base.revision,
  };
}

let previewAppearanceState: UiAppearance | null = null;

function getPreviewAppearanceState(): UiAppearance {
  if (!previewAppearanceState) {
    previewAppearanceState = defaultPreviewUiAppearance();
  }
  return previewAppearanceState;
}

export async function fetchUiAppearance(): Promise<UiAppearance> {
  if (isTauriRuntime()) {
    const raw = await invoke<Partial<UiAppearance>>("get_ui_appearance");
    return normalizeUiAppearance(raw ?? {});
  }
  const current = getPreviewAppearanceState();
  return {
    ...current,
    tray_color_mode: defaultPreviewTrayColorMode(current.host_platform),
  };
}

export async function updateUiPreferences(patch: UiPreferencesPatch): Promise<UiAppearance> {
  if (isTauriRuntime()) {
    const raw = await invoke<Partial<UiAppearance>>("update_ui_preferences", { patch });
    return normalizeUiAppearance(raw ?? {});
  }
  const current = getPreviewAppearanceState();
  const nextRules =
    patch.menu_bar_rules !== undefined
      ? sanitizeMenuBarRules(patch.menu_bar_rules)
      : current.menu_bar_rules;
  previewAppearanceState = {
    ...current,
    ...patch,
    menu_bar_rules: nextRules,
    tray_color_mode: defaultPreviewTrayColorMode(current.host_platform),
    effective_theme: current.host_platform,
    revision: current.revision + 1,
  };
  return { ...previewAppearanceState };
}

export async function subscribeUiAppearance(
  onAppearance: (appearance: UiAppearance) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<Partial<UiAppearance>>("pace://ui-appearance", (event) => {
    onAppearance(normalizeUiAppearance(event.payload ?? {}));
  });
}
