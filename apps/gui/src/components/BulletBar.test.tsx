import { cleanup, render, screen } from "@solidjs/testing-library";
import { afterEach, describe, expect, test } from "vitest";
import type { QuotaWindow } from "../generated";
import { BulletBar } from "./BulletBar";

describe("BulletBar", () => {
  afterEach(cleanup);

  test("renders accessible meter with burning hot verdict, pool label, remaining %, and reset ETA", () => {
    const win: QuotaWindow = {
      kind: "rolling_5h",
      pool_label: "Gem",
      used: 0.72,
      elapsed: 0.4,
      window_secs: 18_000,
      resets_in_secs: 10_800,
      pace: {
        kind: "burning_hot",
        overrun_ratio: 1.8,
        projected_exhaustion_secs: 2_800,
      },
      observed_at_unix_secs: 1_765_000_000,
      cost_usd: null,
      budget_usd: null,
    };

    render(() => <BulletBar providerName="Google Ultra" window={win} />);

    const meter = screen.getByRole("meter", { name: "Google Ultra 5h·Gem quota" });
    expect(meter.getAttribute("aria-valuenow")).toBe("72");
    expect(meter.getAttribute("aria-valuetext")).toBe("72% used, resets 3h 00m, out in ~46m");
    expect(screen.getByText("72%")).toBeTruthy();
    expect(screen.getByText("· 3h 00m")).toBeTruthy();
    expect(screen.getByText("1.8× pace · out in ~46m")).toBeTruthy();
    expect(screen.getByText("28% left · 9.3%/hr")).toBeTruthy();
  });

  test("renders spend ratio alongside pace verdict without dropping pace", () => {
    const win: QuotaWindow = {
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
      budget_usd: 10,
    };

    render(() => <BulletBar providerName="OpenCode Go" window={win} />);
    expect(screen.getByText("$4.20/$10 · on pace (+8%)")).toBeTruthy();
    expect(screen.getByText("58% left · 3.8%/d")).toBeTruthy();

    const fracWin: QuotaWindow = {
      ...win,
      kind: "daily_api",
      pool_label: "Daily budget",
      used: 0.5,
      window_secs: 86_400,
      resets_in_secs: 43_200,
      pace: { kind: "on_pace", headroom: 0 },
      cost_usd: 1.25,
      budget_usd: 2.5,
    };
    render(() => <BulletBar providerName="OpenCode Go" window={fracWin} />);
    expect(screen.getByText("$1.25/$2.50 · on pace")).toBeTruthy();
    expect(screen.getByText("50% left · 4.1%/hr")).toBeTruthy();

    // Exact half-up cent rounding matches Rust `format_usd_budget_pair` (1.125 -> $1.13).
    const halfCentWin: QuotaWindow = {
      ...fracWin,
      cost_usd: 1.125,
      budget_usd: 2.505,
    };
    render(() => <BulletBar providerName="OpenCode Go" window={halfCentWin} />);
    expect(screen.getByText("$1.13/$2.505 · on pace")).toBeTruthy();
  });

  test("renders unknown pace cleanly when elapsed is null", () => {
    const win: QuotaWindow = {
      kind: "weekly_7d",
      pool_label: null,
      used: 0.2,
      elapsed: null,
      window_secs: 604_800,
      resets_in_secs: null,
      pace: { kind: "unknown" },
      observed_at_unix_secs: 1_765_000_000,
      cost_usd: null,
      budget_usd: null,
    };

    render(() => <BulletBar providerName="Grok Ultra" window={win} />);
    expect(
      screen.getByRole("meter", { name: "Grok Ultra 7d quota" }).getAttribute("aria-valuetext"),
    ).toBe("20% used, reset unknown");
    expect(screen.getByText("reset unknown")).toBeTruthy();
    expect(screen.queryByText(/· —/)).toBeNull();
    // Tick fill-clip layer remains mounted even when elapsed is null so its clip-path
    // transition stays synchronized with the fill bar once reset timing arrives.
    const clipLayer = document.querySelector<HTMLElement>(".pace-tick-layer-fill");
    expect(clipLayer).not.toBeNull();
    expect(clipLayer?.style.clipPath).toBe("inset(0px 80% 0px 0px)");
    expect(clipLayer?.querySelector(".pace-bullet-tick-fill")).toBeNull();

    const idleWin: QuotaWindow = { ...win, used: 0 };
    render(() => <BulletBar providerName="Codex" window={idleWin} />);
    expect(
      screen.getByRole("meter", { name: "Codex 7d quota" }).getAttribute("aria-valuetext"),
    ).toBe("0% used, idle");
    expect(screen.getByText("idle")).toBeTruthy();
  });

  test("renders elapsed marker at 0% and unrounded fill width near rounding boundaries", () => {
    const winZero: QuotaWindow = {
      kind: "rolling_5h",
      pool_label: "Gemini",
      used: 0.6,
      elapsed: 0.0,
      window_secs: 18_000,
      resets_in_secs: 18_000,
      pace: {
        kind: "burning_hot",
      },
      observed_at_unix_secs: 1_765_000_000,
      cost_usd: null,
      budget_usd: null,
    };

    render(() => <BulletBar providerName="Google Ultra" window={winZero} />);
    const tick = screen.getByTitle("Time elapsed: 0%");
    expect(tick.parentElement?.classList.contains("pace-meter-clip")).toBe(true);
    expect(tick.style.getPropertyValue("--tick-pct")).toBe("0%");
    expect(tick.getAttribute("data-over-fill")).toBe("true");
    expect(screen.getByText("burst at reset")).toBeTruthy();

    const winFull: QuotaWindow = {
      ...winZero,
      used: 1,
      elapsed: 1,
      resets_in_secs: 0,
      pace: { kind: "exhausted" },
    };
    render(() => <BulletBar providerName="OpenCode Go" window={winFull} />);
    const tickFull = screen.getByTitle("Time elapsed: 100%");
    expect(tickFull.parentElement?.classList.contains("pace-meter-clip")).toBe(true);
    expect(tickFull.style.getPropertyValue("--tick-pct")).toBe("100%");
    expect(tickFull.getAttribute("data-over-fill")).toBe("true");

    const winEdge: QuotaWindow = {
      kind: "weekly_7d",
      pool_label: null,
      used: 0.404,
      elapsed: 0.405,
      window_secs: 604_800,
      resets_in_secs: 359_856,
      pace: { kind: "on_pace", headroom: 0.001 },
      observed_at_unix_secs: 1_765_000_000,
      cost_usd: null,
      budget_usd: null,
    };

    render(() => <BulletBar providerName="Claude Pro" window={winEdge} />);
    const fills = screen.getAllByTestId("bullet-fill");
    const edgeFill = fills[2];
    expect(edgeFill).toBeDefined();
    expect(parseFloat(edgeFill?.style.width ?? "0")).toBeCloseTo(40.4, 2);
    expect(screen.getByTitle("Time elapsed: 41%").getAttribute("data-over-fill")).toBe("false");

    // Equal usage and elapsed marks the tick as over-fill so it keeps contrast over the bar edge.
    const winEqual: QuotaWindow = {
      ...winEdge,
      used: 0.5,
      elapsed: 0.5,
      pace: { kind: "on_pace", headroom: 0 },
    };
    render(() => <BulletBar providerName="Equal Test" window={winEqual} />);
    expect(screen.getByTitle("Time elapsed: 50%").getAttribute("data-over-fill")).toBe("true");

    // Zero usage at 0% elapsed has no fill underneath, so the pace tick must not mark itself over-fill.
    const winZeroZero: QuotaWindow = {
      ...winZero,
      used: 0,
      elapsed: 0,
      pace: { kind: "on_pace", headroom: 0 },
    };
    render(() => <BulletBar providerName="Grok Ultra" window={winZeroZero} />);
    const ticksAtZero = screen.getAllByTitle("Time elapsed: 0%");
    expect(ticksAtZero[1]?.getAttribute("data-over-fill")).toBe("false");

    // Integer-ppm rounding matches Rust `Ratio::percent_rounded` (0.145 -> 15%, not 14%).
    const winHalfEdge: QuotaWindow = { ...winEdge, used: 0.145 };
    render(() => <BulletBar providerName="Codex" window={winHalfEdge} />);
    expect(
      screen.getByRole("meter", { name: "Codex 7d quota" }).getAttribute("aria-valuenow"),
    ).toBe("15");

    // Nonstandard duration displays actual length ("1h") instead of fixed "5h".
    const winOneHour: QuotaWindow = {
      ...winZero,
      pool_label: null,
      window_secs: 3_600,
      resets_in_secs: 1_800,
    };
    render(() => <BulletBar providerName="Claude Pro" window={winOneHour} />);
    expect(screen.getByRole("meter", { name: "Claude Pro 1h quota" })).toBeTruthy();
    expect(screen.getByText("1h")).toBeTruthy();
  });

  test("renders early_burst neutrally and formats >=10x overrun and omitted burst metrics", () => {
    const earlyWin: QuotaWindow = {
      kind: "rolling_5h",
      pool_label: null,
      used: 0.12,
      elapsed: 0.01,
      window_secs: 18_000,
      resets_in_secs: 17_820,
      pace: { kind: "early_burst" },
      observed_at_unix_secs: 1_765_000_000,
      cost_usd: null,
      budget_usd: null,
    };

    render(() => <BulletBar providerName="Claude Pro" window={earlyWin} />);
    expect(screen.getByText("early burst")).toBeTruthy();
    expect(screen.queryByText("▲")).toBeNull();
    const earlyFill = screen.getByTestId("bullet-fill");
    expect(earlyFill.style.backgroundColor).toBe("var(--bar-neutral)");

    const highOverrunWin: QuotaWindow = {
      ...earlyWin,
      used: 0.65,
      elapsed: 0.052,
      resets_in_secs: 17_064,
      pace: {
        kind: "burning_hot",
        overrun_ratio: 12.5,
        projected_exhaustion_secs: 600,
      },
    };
    render(() => <BulletBar providerName="Codex" window={highOverrunWin} />);
    expect(screen.getByText("≥10× pace · out in ~10m")).toBeTruthy();

    const edgeRoundWin: QuotaWindow = {
      ...highOverrunWin,
      pool_label: "9.96x",
      pace: {
        kind: "burning_hot",
        overrun_ratio: 9.96,
        projected_exhaustion_secs: 600,
      },
    };
    render(() => <BulletBar providerName="Edge 9.96" window={edgeRoundWin} />);
    expect(screen.getAllByText("≥10× pace · out in ~10m")).toHaveLength(2);

    const exactTenWin: QuotaWindow = {
      ...highOverrunWin,
      pool_label: "10x",
      pace: {
        kind: "burning_hot",
        overrun_ratio: 10,
        projected_exhaustion_secs: 600,
      },
    };
    render(() => <BulletBar providerName="Edge 10" window={exactTenWin} />);
    expect(screen.getAllByText("≥10× pace · out in ~10m")).toHaveLength(3);

    const nullBurstWin: QuotaWindow = {
      ...earlyWin,
      used: 0.6,
      elapsed: 0,
      resets_in_secs: 18_000,
      pace: {
        kind: "burning_hot",
        overrun_ratio: null,
        projected_exhaustion_secs: null,
      },
    };
    render(() => <BulletBar providerName="Google Ultra" window={nullBurstWin} />);
    expect(screen.getByText("burst at reset")).toBeTruthy();
  });

  test("omits sustainable rate for balance, unknown, exhausted, and sub-unit reset windows", () => {
    const base: QuotaWindow = {
      kind: "balance",
      pool_label: null,
      used: 0.4,
      elapsed: null,
      window_secs: 2_592_000,
      resets_in_secs: null,
      pace: { kind: "unknown" },
      observed_at_unix_secs: 1_765_000_000,
      cost_usd: null,
      budget_usd: null,
    };
    render(() => <BulletBar providerName="OpenRouter" window={base} />);
    expect(screen.getByText("60% left")).toBeTruthy();

    const exhausted: QuotaWindow = {
      ...base,
      kind: "rolling_5h",
      used: 1,
      elapsed: 0.8,
      window_secs: 18_000,
      resets_in_secs: 3_600,
      pace: { kind: "exhausted" },
    };
    render(() => <BulletBar providerName="Claude Pro" window={exhausted} />);
    expect(screen.getByText("0% left")).toBeTruthy();

    const subHour: QuotaWindow = {
      ...base,
      kind: "rolling_5h",
      used: 0.7,
      elapsed: 0.85,
      window_secs: 18_000,
      resets_in_secs: 2_700,
      pace: { kind: "on_pace", headroom: 0.15 },
    };
    render(() => <BulletBar providerName="Codex" window={subHour} />);
    expect(screen.getByText("on pace (+15%)")).toBeTruthy();
    expect(screen.getByText("30% left")).toBeTruthy();
  });
});
