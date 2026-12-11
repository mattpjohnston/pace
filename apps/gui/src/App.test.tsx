import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { afterEach, describe, expect, test, vi } from "vitest";
import App from "./App";
import { PopoverView } from "./components/PopoverView";
import * as bridge from "./lib/bridge";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("App progressive disclosure", () => {
  test("passes force flag cleanly between focus refresh and explicit refresh triggers", async () => {
    const fetchSpy = vi
      .spyOn(bridge, "fetchDashboardSnapshot")
      .mockResolvedValue(bridge.PREVIEW_SNAPSHOT);

    render(() => <App />);
    await waitFor(() => {
      expect(fetchSpy).toHaveBeenCalledWith(false);
    });

    fireEvent.click(screen.getByRole("button", { name: "Refresh quota telemetry" }));
    await waitFor(() => {
      expect(fetchSpy).toHaveBeenCalledWith(true);
    });

    const callsBeforeAltR = fetchSpy.mock.calls.length;
    fireEvent.keyDown(window, { key: "r", altKey: true });
    expect(fetchSpy.mock.calls.length).toBe(callsBeforeAltR);

    fireEvent.keyDown(window, { key: "r" });
    await waitFor(() => {
      expect(fetchSpy.mock.calls.length).toBe(callsBeforeAltR + 1);
      expect(fetchSpy).toHaveBeenLastCalledWith(true);
    });
  });

  test("ignores older background snapshots while allowing explicit forced refresh past clock jump", async () => {
    const newerSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: 1_765_000_500,
      bottleneck: bridge.PREVIEW_SNAPSHOT.bottleneck
        ? { ...bridge.PREVIEW_SNAPSHOT.bottleneck, used_percent: 88 }
        : null,
    };
    const staleSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: 1_765_000_100,
      bottleneck: bridge.PREVIEW_SNAPSHOT.bottleneck
        ? { ...bridge.PREVIEW_SNAPSHOT.bottleneck, used_percent: 12 }
        : null,
    };
    const forcedSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: 1_765_000_200,
      bottleneck: bridge.PREVIEW_SNAPSHOT.bottleneck
        ? { ...bridge.PREVIEW_SNAPSHOT.bottleneck, used_percent: 55 }
        : null,
    };

    let resolveSlow!: (snap: typeof bridge.PREVIEW_SNAPSHOT) => void;
    const slowFocusPromise = new Promise<typeof bridge.PREVIEW_SNAPSHOT>((resolve) => {
      resolveSlow = resolve;
    });

    const fetchSpy = vi
      .spyOn(bridge, "fetchDashboardSnapshot")
      .mockResolvedValueOnce(newerSnapshot)
      .mockReturnValueOnce(slowFocusPromise)
      .mockResolvedValueOnce(forcedSnapshot);

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText(/Claude 88%/)).toBeTruthy();
    });

    fireEvent.focus(window);
    resolveSlow(staleSnapshot);
    await Promise.resolve();
    await Promise.resolve();
    expect(screen.getByText(/Claude 88%/)).toBeTruthy();
    expect(screen.queryByText(/Claude 12%/)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Refresh quota telemetry" }));
    await waitFor(() => {
      expect(screen.getByText(/Claude 55%/)).toBeTruthy();
    });
    expect(fetchSpy).toHaveBeenLastCalledWith(true);
  });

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
      ...bridge.PREVIEW_SNAPSHOT,
      degraded_count: 1,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) =>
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

  test("renders neutral update notice in Inspector only and not Popover", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue({
      current_version: "1.1.0",
      latest_version: "1.2.0",
      release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
      channel_hint: "Run `pace update`",
      restart_required: false,
      in_app_update_ready: false,
    });

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
    });
    expect(screen.queryByText(/v1\.1\.0 → v1\.2\.0/)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Inspector" }));
    await waitFor(() => {
      expect(screen.getByText("v1.1.0 → v1.2.0 · Run `pace update`")).toBeTruthy();
    });
  });

  test("renders restart notice in Inspector and applies live pace://update events", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    let pushUpdate: ((notice: bridge.UpdateNotice | null) => void) | undefined;
    vi.spyOn(bridge, "subscribeUpdateNotice").mockImplementation(async (handler) => {
      pushUpdate = handler;
      return () => {};
    });

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
      expect(pushUpdate).toBeDefined();
    });

    pushUpdate?.({
      current_version: "1.1.0",
      latest_version: "1.2.0",
      release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
      channel_hint:
        "Download the latest .rpm from https://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
      restart_required: true,
      in_app_update_ready: false,
    });
    expect(screen.queryByText(/Updated on disk/)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Inspector" }));
    await waitFor(() => {
      expect(screen.getByText("Updated on disk · Restart pace from tray")).toBeTruthy();
    });

    pushUpdate?.({
      current_version: "1.1.0",
      latest_version: "1.2.0",
      release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
      channel_hint: "Run `pace update`",
      restart_required: false,
      in_app_update_ready: false,
    });
    await waitFor(() => {
      expect(screen.getByText("v1.1.0 → v1.2.0 · Run `pace update`")).toBeTruthy();
    });

    pushUpdate?.(null);
    await waitFor(() => {
      expect(screen.queryByText(/v1\.1\.0 → v1\.2\.0/)).toBeNull();
    });
  });

  test("renders Install & Restart button only in Inspector when in-app updater is ready", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue({
      current_version: "1.1.0",
      latest_version: "1.2.0",
      release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
      channel_hint: "Signed update v1.2.0 ready to install",
      restart_required: false,
      in_app_update_ready: true,
    });
    let rejectInstall: ((reason?: unknown) => void) | undefined;
    const installSpy = vi.spyOn(bridge, "installInAppUpdate").mockImplementation(
      () =>
        new Promise<string>((_resolve, reject) => {
          rejectInstall = reject;
        }),
    );

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
    });

    expect(screen.queryByRole("button", { name: "Install & Restart" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Inspector" }));
    const installButton = await screen.findByRole("button", { name: "Install & Restart" });
    fireEvent.click(installButton);

    await waitFor(() => {
      const pendingButton = screen.getByRole("button", { name: "Installing…" });
      expect((pendingButton as HTMLButtonElement).disabled).toBe(true);
    });
    fireEvent.click(screen.getByRole("button", { name: "Installing…" }));
    expect(installSpy).toHaveBeenCalledTimes(1);

    rejectInstall?.(new Error("signature mismatch"));
    await waitFor(() => {
      expect(screen.getByText("signature mismatch")).toBeTruthy();
      expect(screen.getByRole("button", { name: "Install & Restart" })).toBeTruthy();
    });
  });
});
