import { render, screen } from "@solidjs/testing-library";
import { describe, expect, test } from "vitest";
import type { QuotaWindow } from "../generated";
import { BulletBar } from "./BulletBar";

describe("BulletBar", () => {
  test("renders accessible meter with burning hot verdict", () => {
    const win: QuotaWindow = {
      kind: "rolling_5h",
      used: 0.72,
      elapsed: 0.4,
      window_secs: 18_000,
      resets_in_secs: 10_800,
      pace: {
        kind: "burning_hot",
        overrun_ratio: 1.8,
        projected_exhaustion_secs: 2_800,
      },
      cost_usd: null,
      budget_usd: null,
    };

    render(() => <BulletBar providerName="Claude Pro" window={win} />);

    const meter = screen.getByRole("meter", { name: "Claude Pro 5h quota" });
    expect(meter.getAttribute("aria-valuenow")).toBe("72");
    expect(screen.getByText("72%")).toBeTruthy();
    expect(screen.getByText("out in ~46m")).toBeTruthy();
  });

  test("renders spend ratio when cost and budget are present", () => {
    const win: QuotaWindow = {
      kind: "monthly",
      used: 0.42,
      elapsed: 0.5,
      window_secs: 2_592_000,
      resets_in_secs: 1_296_000,
      pace: {
        kind: "on_pace",
        headroom: 0.08,
      },
      cost_usd: 4.2,
      budget_usd: 10,
    };

    render(() => <BulletBar providerName="OpenCode Go" window={win} />);
    expect(screen.getByText("$4.20/$10")).toBeTruthy();
  });
});
