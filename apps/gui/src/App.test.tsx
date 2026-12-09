import { fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { describe, expect, test } from "vitest";
import App from "./App";

describe("App progressive disclosure", () => {
  test("shows compact popover first, collapses idle Grok, and switches to Inspector", async () => {
    render(() => <App />);

    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
    });

    // Unconfigured provider is collapsed cleanly into the footer rather than cluttering rows.
    expect(screen.getByText("Idle: Grok")).toBeTruthy();
    expect(screen.queryByText("Sync via ~/.cache/pace/usage.json")).toBeNull();

    const inspectorBtn = screen.getByRole("button", { name: "Inspector" });
    fireEvent.click(inspectorBtn);

    await waitFor(() => {
      expect(screen.getByText("Sync via ~/.cache/pace/usage.json")).toBeTruthy();
      expect(screen.getByRole("img", { name: "Claude Pro burn trend" })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Compact HUD" }));
    await waitFor(() => {
      expect(screen.queryByText("Sync via ~/.cache/pace/usage.json")).toBeNull();
    });
  });
});
