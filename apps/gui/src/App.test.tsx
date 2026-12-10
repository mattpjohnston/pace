import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, describe, expect, test } from "vitest";
import App from "./App";
import { PopoverView } from "./components/PopoverView";
import { PREVIEW_SNAPSHOT } from "./lib/bridge";

afterEach(cleanup);

describe("App progressive disclosure", () => {
  test("shows compact popover first, collapses idle Grok, and switches to Inspector", async () => {
    render(() => <App />);

    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
    });

    expect(screen.getByText("Idle: Grok")).toBeTruthy();
    expect(screen.queryByText("Run `grok login` or add grok_ultra to usage.json")).toBeNull();

    const inspectorBtn = screen.getByRole("button", { name: "Inspector" });
    fireEvent.click(inspectorBtn);

    await waitFor(() => {
      expect(screen.getByText("Run `grok login` or add grok_ultra to usage.json")).toBeTruthy();
      expect(screen.getByRole("img", { name: "Claude Pro burn trend" })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Compact HUD" }));
    await waitFor(() => {
      expect(screen.queryByText("Run `grok login` or add grok_ultra to usage.json")).toBeNull();
    });
  });

  test("surfaces degraded providers with amber warning instead of hiding them in Idle", () => {
    const withDegraded = {
      ...PREVIEW_SNAPSHOT,
      degraded_count: 1,
      providers: PREVIEW_SNAPSHOT.providers.map((p) =>
        p.id === "grok_ultra"
          ? {
              ...p,
              source_health: "parse_error" as const,
              state: { status: "degraded" as const, reason: "Invalid quota payload" },
            }
          : p,
      ),
    };

    render(() => <PopoverView snapshot={withDegraded} onOpenInspector={() => {}} />);
    expect(screen.getByText("▲ Grok Ultra")).toBeTruthy();
    expect(screen.getByText("Degraded: Grok")).toBeTruthy();
    expect(screen.queryByText(/Idle:.*Grok/)).toBeNull();
  });
});
