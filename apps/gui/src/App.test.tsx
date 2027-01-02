import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { createSignal, flush } from "solid-js";
import { afterEach, describe, expect, test, vi } from "vitest";
import App from "./App";
import { AllowanceCompareCard } from "./components/AllowanceCompareCard";
import { BurnScrubber } from "./components/BurnScrubber";
import { PopoverView } from "./components/PopoverView";
import { computeTrayPreview, SettingsWindow } from "./components/SettingsWindow";
import { SpendPanel } from "./components/SpendPanel";
import type { AllowanceHistoryPoint, DashboardSnapshot, ProviderSnapshot } from "./generated";
import * as bridge from "./lib/bridge";
import {
  buildSharedAllowanceComparison,
  formatDurationCompact,
  formatHistoryTimestamp,
  formatUsdCompact,
  resolveComparisonSampleAtTimestamp,
  spanRequiresHistoryDate,
  summarizeSnapshotHealth,
} from "./lib/format";

function makeAppearance(overrides: Partial<bridge.UiAppearance> = {}): bridge.UiAppearance {
  const host = overrides.host_platform ?? "macos";
  return {
    ...bridge.defaultPreviewUiAppearance(),
    host_platform: host,
    effective_theme: host,
    tray_title_supported: host !== "windows",
    tray_color_mode: host === "macos" ? "template" : "dark_bar",
    revision: 1,
    ...overrides,
  };
}

const INITIAL_CLIPBOARD_DESC = Object.getOwnPropertyDescriptor(navigator, "clipboard");
const INITIAL_INNER_HEIGHT_DESC = Object.getOwnPropertyDescriptor(window, "innerHeight");

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.useRealTimers();
  if (INITIAL_CLIPBOARD_DESC) {
    Object.defineProperty(navigator, "clipboard", INITIAL_CLIPBOARD_DESC);
  } else {
    Reflect.deleteProperty(navigator, "clipboard");
  }
  if (INITIAL_INNER_HEIGHT_DESC) {
    Object.defineProperty(window, "innerHeight", INITIAL_INNER_HEIGHT_DESC);
  }
  window.history.replaceState({}, "", "/");
  delete document.documentElement.dataset.window;
  delete document.documentElement.dataset.theme;
  delete document.documentElement.dataset.scheme;
  delete document.documentElement.dataset.palette;
  delete document.documentElement.dataset.density;
});

describe("App progressive disclosure & native settings", () => {
  test("compact resets drop hours at 100 days to keep the reading column fixed", () => {
    expect(formatDurationCompact(99 * 86_400 + 23 * 3_600)).toBe("99d 23h");
    expect(formatDurationCompact(100 * 86_400 + 23 * 3_600)).toBe("100d");
    expect(formatDurationCompact(365 * 86_400)).toBe("365d");
  });

  test.each([
    ["warn", "warning", "▲", "polygon"],
    ["crit", "exhausted", "×", "path"],
  ])(
    "identifies %s in the header and filter rail without color",
    async (severity, label, symbol, shape) => {
      const snapshot = structuredClone(bridge.PREVIEW_SNAPSHOT);
      const claude = snapshot.providers.find((p) => p.id === "claude_pro")!;
      if (severity === "crit" && claude.state.status === "active") {
        const win = claude.state.windows[0]!;
        win.used = 1;
        win.pace = { kind: "exhausted" };
        snapshot.bottleneck = { ...snapshot.bottleneck!, used_percent: 100, pace: win.pace };
      }
      vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(snapshot);
      render(() => <App />);
      const follow = await screen.findByRole("button", { name: /^Follow Claude .* warning$/ });
      expect(follow.textContent?.trim().startsWith(`${symbol} Claude`)).toBe(true);
      expect(within(follow).getByText(symbol).getAttribute("aria-hidden")).toBe("true");
      const rail = screen.getByRole("navigation", { name: "Filter providers" });
      const pill = within(rail).getByRole("button", { name: `Claude, ${label}` });
      const marker = pill.querySelector(`svg.pace-f-dot[data-severity="${severity}"]`);
      expect(marker?.getAttribute("aria-hidden")).toBe("true");
      expect(marker?.querySelector(shape)).toBeTruthy();
    },
  );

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

  test("displays only connected providers in popover, omits Not connected clutter, and expands inline burn trace", async () => {
    render(() => <App />);

    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
    });

    // Unconfigured Grok never clutters the popover list, filter bar, or footer.
    expect(screen.queryByText(/Not connected/i)).toBeNull();
    expect(screen.queryByText("Grok")).toBeNull();
    const filterNav = screen.getByRole("navigation", { name: "Filter providers" });
    expect(
      within(filterNav).getByRole("button", { name: "All" }).getAttribute("aria-pressed"),
    ).toBe("true");
    expect(within(filterNav).queryByRole("button", { name: "Grok" })).toBeNull();
    expect(screen.getByText("4 active · 1 over pace")).toBeTruthy();

    // Expanding a provider reveals inline allowance history scrubber + markers + local attribution.
    fireEvent.click(screen.getByRole("button", { name: "Show Claude trace" }));
    await waitFor(() => {
      expect(screen.getByText("Allowance history")).toBeTruthy();
      expect(screen.getByRole("slider", { name: "Scrub Claude allowance history" })).toBeTruthy();
      expect(screen.getByText("pace · claude-sonnet-4-6 · 89% cache")).toBeTruthy();
      expect(screen.getByText("↻ 1 reset")).toBeTruthy();
      expect(screen.getByText("⋯ 1 gap")).toBeTruthy();
    });
    expect(document.querySelector('[data-reset-boundary-marker="4"]')).not.toBeNull();
    expect(document.querySelector('[data-offline-gap-marker="7"]')).not.toBeNull();
    expect(document.querySelectorAll("[data-history-segment]").length).toBe(3);

    // Scrubbing updates exact timestamped readout & aria-valuetext; closing and reopening resets to Latest.
    const slider = screen.getByRole("slider", { name: "Scrub Claude allowance history" });
    expect(slider.getAttribute("aria-valuetext")).toMatch(/^Latest, .*, 72% used$/);
    fireEvent.input(slider, { target: { value: "4" } });
    await waitFor(() => {
      expect(screen.getByText(/6% · Reset/)).toBeTruthy();
      expect(slider.getAttribute("aria-valuetext")).toMatch(/, 6% used, reset boundary$/);
    });
    fireEvent.input(slider, { target: { value: "7" } });
    await waitFor(() => {
      expect(screen.getByText(/41% · Offline gap/)).toBeTruthy();
      expect(slider.getAttribute("aria-valuetext")).toMatch(/, 41% used, after offline gap$/);
    });
    fireEvent.click(screen.getByRole("button", { name: "Hide Claude trace" }));
    flush();
    fireEvent.click(screen.getByRole("button", { name: "Show Claude trace" }));
    await waitFor(() => {
      expect(screen.getByText(/Latest · .* · 72%/)).toBeTruthy();
    });

    // Filtering to one provider shows only that provider; clicking All restores the continuous list.
    fireEvent.click(within(filterNav).getByRole("button", { name: "Codex" }));
    await waitFor(() => {
      expect(screen.queryByText("Claude Pro")).toBeNull();
      expect(screen.getByText("ChatGPT Plus")).toBeTruthy();
    });

    fireEvent.click(within(filterNav).getByRole("button", { name: "All" }));
    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
      expect(screen.getByText("ChatGPT Plus")).toBeTruthy();
    });
  });

  test("hides filter strip automatically when only 1 provider is connected", () => {
    const soloSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 1,
      degraded_count: 0,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) =>
        p.id === "claude_pro"
          ? p
          : {
              ...p,
              source_health: "missing" as const,
              detected_path: null,
              state: { status: "unconfigured" as const, hint: "Not configured" },
            },
      ),
    };

    render(() => (
      <PopoverView
        snapshot={soloSnapshot}
        uiAppearance={makeAppearance()}
        onOpenSettings={() => {}}
      />
    ));

    expect(screen.getByText("Claude Pro")).toBeTruthy();
    expect(screen.queryByRole("navigation", { name: "Filter providers" })).toBeNull();
    expect(screen.getByText("1 active · 1 over pace")).toBeTruthy();
  });

  test("honors persisted single-tab layout on initial load and avoids claiming all on pace for unknown pace", () => {
    const unknownOnlySnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 2,
      degraded_count: 0,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) => {
        if ((p.id === "claude_pro" || p.id === "chat_gpt_plus") && p.state.status === "active") {
          return {
            ...p,
            state: {
              ...p.state,
              windows: [
                {
                  kind: "rolling_5h" as const,
                  pool_label: null,
                  used: 0.25,
                  elapsed: null,
                  window_secs: 18_000,
                  resets_in_secs: null,
                  pace: { kind: "unknown" as const },
                  observed_at_unix_secs: 1_765_000_000,
                  cost_usd: null,
                  budget_usd: null,
                },
              ],
            },
          };
        }
        return {
          ...p,
          source_health: "missing" as const,
          detected_path: null,
          state: { status: "unconfigured" as const, hint: "Not configured" },
        };
      }),
    };

    render(() => (
      <PopoverView
        snapshot={unknownOnlySnapshot}
        uiAppearance={makeAppearance({ default_layout: "single" })}
        onOpenSettings={() => {}}
      />
    ));

    // Persisted single-tab layout selects first connected provider immediately on initial render,
    // and clicking Hide trace or the provider name collapses trace in-place without leaving the tab.
    expect(screen.getByText("Claude Pro")).toBeTruthy();
    expect(screen.queryByText("ChatGPT Plus")).toBeNull();
    expect(screen.getByRole("button", { name: "Hide Claude trace" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Hide Claude trace" }));
    flush();
    expect(screen.queryByText("ChatGPT Plus")).toBeNull();
    expect(screen.getByRole("button", { name: "Show Claude trace" })).toBeTruthy();
    // Clicking provider name re-expands trace in-place while staying on Claude's tab.
    fireEvent.click(screen.getByRole("button", { name: "Claude Pro" }));
    flush();
    expect(screen.queryByText("ChatGPT Plus")).toBeNull();
    expect(screen.getByRole("button", { name: "Hide Claude trace" })).toBeTruthy();
    // Clicking All restores the continuous list.
    fireEvent.click(screen.getByRole("button", { name: "All" }));
    flush();
    expect(screen.getByText("ChatGPT Plus")).toBeTruthy();
    // Unknown pace never fabricates "all on pace".
    expect(screen.getByText("2 active")).toBeTruthy();
    expect(screen.queryByText(/all on pace/i)).toBeNull();
  });

  test("surfaces degraded providers with amber warning and Fix link to Settings Providers", () => {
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
    const onOpenSettings = vi.fn();

    render(() => (
      <PopoverView
        snapshot={withDegraded}
        uiAppearance={makeAppearance()}
        onOpenSettings={onOpenSettings}
      />
    ));
    expect(screen.getByText("▲ Grok")).toBeTruthy();
    expect(screen.getByText("4 active · 1 over pace · Degraded: Grok")).toBeTruthy();
    expect(screen.queryByText(/Not connected/i)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Fix" }));
    expect(onOpenSettings).toHaveBeenCalledWith("providers");
  });

  test("renders neutral update notice in Settings General only and not Popover", async () => {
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

    fireEvent.click(screen.getByRole("button", { name: "Settings…" }));
    fireEvent.click(await screen.findByRole("tab", { name: "General" }));
    await waitFor(() => {
      expect(screen.getByText("v1.1.0 → v1.2.0 · Run `pace update`")).toBeTruthy();
    });
  });

  test("renders restart notice in Settings General and applies live pace://update events", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    let pushUpdate: ((notice: bridge.UpdateNotice | null) => void) | undefined;
    vi.spyOn(bridge, "subscribeUpdateNotice").mockImplementation(async (handler) => {
      pushUpdate = handler;
      return () => {};
    });

    window.history.replaceState({}, "", "/?window=settings&tab=general");
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "General", level: 1 })).toBeTruthy();
      expect(pushUpdate).toBeDefined();
    });

    pushUpdate?.({
      current_version: "1.1.0",
      latest_version: "1.2.0",
      release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
      channel_hint: "Download the latest .rpm",
      restart_required: true,
      in_app_update_ready: false,
    });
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

  test("renders Install & Restart button in Settings General and handles live install state transitions", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue({
      current_version: "1.1.0",
      latest_version: "1.2.0",
      release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
      channel_hint: "Download the latest .AppImage",
      restart_required: false,
      in_app_update_ready: true,
    });
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    let pushNotice: ((notice: bridge.UpdateNotice | null) => void) | undefined;
    vi.spyOn(bridge, "subscribeUpdateNotice").mockImplementation(async (handler) => {
      pushNotice = handler;
      return () => {};
    });
    let pushInstallState: ((state: bridge.UpdateInstallState) => void) | undefined;
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockImplementation(async (handler) => {
      pushInstallState = handler;
      return () => {};
    });
    let resolveRetry: ((value: string) => void) | undefined;
    const installSpy = vi
      .spyOn(bridge, "installInAppUpdate")
      .mockImplementationOnce(
        () =>
          new Promise<string>((resolve) => {
            resolveRetry = resolve;
          }),
      )
      .mockRejectedValueOnce(new Error("v1.2.0 install error"));

    window.history.replaceState({}, "", "/?window=settings&tab=general");
    render(() => <App />);
    await waitFor(() => {
      expect(pushNotice).toBeDefined();
      expect(pushInstallState).toBeDefined();
    });

    await screen.findByRole("button", { name: "Install & Restart" });
    pushInstallState?.({ installing: false, message: "network timeout" });
    await waitFor(() => {
      expect(screen.getByText("network timeout")).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Install & Restart" }));
    await waitFor(() => {
      expect(
        (screen.getByRole("button", { name: "Installing…" }) as HTMLButtonElement).disabled,
      ).toBe(true);
      expect(screen.queryByText("network timeout")).toBeNull();
    });
    expect(installSpy).toHaveBeenCalledTimes(1);

    resolveRetry?.("Already up to date");
    await waitFor(() => {
      expect(screen.getByText("Already up to date")).toBeTruthy();
    });

    pushInstallState?.({ installing: false, message: null });
    await waitFor(() => {
      expect(screen.queryByText("Already up to date")).toBeNull();
    });

    fireEvent.click(screen.getByRole("button", { name: "Install & Restart" }));
    await waitFor(() => {
      expect(screen.getByText("v1.2.0 install error")).toBeTruthy();
    });

    pushNotice?.({
      current_version: "1.1.0",
      latest_version: "1.3.0",
      release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.3.0",
      channel_hint: "Signed update ready",
      restart_required: false,
      in_app_update_ready: true,
    });
    await waitFor(() => {
      expect(screen.getByText("v1.1.0 → v1.3.0 · Signed update ready")).toBeTruthy();
      expect(screen.queryByText("v1.2.0 install error")).toBeNull();
    });
  });

  test("renders actionable Get started onboarding when no providers have data yet", async () => {
    const emptySnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 0,
      degraded_count: 0,
      bottleneck: null,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) => ({
        ...p,
        source_health: "missing" as const,
        detected_path: null,
        state: { status: "unconfigured" as const, hint: "Not configured yet" },
      })),
    };
    const installableSetup: bridge.SetupStatus = {
      launch_at_login: false,
      launch_at_login_supported: true,
      claude_detected: true,
      claude_hook: { kind: "not_configured" },
      cli_link: { kind: "installable", target_path: "/opt/homebrew/bin/pace" },
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors,
    };

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(emptySnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(installableSetup);

    const cliSpy = vi.spyOn(bridge, "installMacosCli").mockResolvedValue({
      ok: true,
      message: "Installed pace CLI at /opt/homebrew/bin/pace",
      status: {
        ...installableSetup,
        cli_link: { kind: "installed", path: "/opt/homebrew/bin/pace" },
      },
    });
    const autostartSpy = vi.spyOn(bridge, "setLaunchAtLogin").mockResolvedValue({
      ok: true,
      message: "Launch at login enabled",
      status: {
        ...installableSetup,
        launch_at_login: true,
      },
    });

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Get started")).toBeTruthy();
      expect(screen.getByRole("button", { name: "Install pace CLI" })).toBeTruthy();
    });
    expect(screen.getByText(/Or use .*GitHub Copilot/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Connect Claude Code" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Install pace CLI" }));
    await waitFor(() => {
      expect(cliSpy).toHaveBeenCalledTimes(1);
      expect(screen.getByText("Installed pace CLI at /opt/homebrew/bin/pace")).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("switch", { name: "Launch at login" }));
    await waitFor(() => {
      expect(autostartSpy).toHaveBeenCalledWith(true);
    });
  });

  test("dedicated settings window syncs pending tab, live pace://settings-tab events, and ignores stale refreshSetup", async () => {
    const baseSetup: bridge.SetupStatus = {
      launch_at_login: false,
      launch_at_login_supported: true,
      claude_detected: true,
      claude_hook: { kind: "not_configured" },
      cli_link: { kind: "installed", path: "/opt/homebrew/bin/pace" },
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors,
    };

    let resolveStaleFocusSetup!: (s: bridge.SetupStatus) => void;
    let pushSettingsTab: ((tab: bridge.SettingsTab) => void) | undefined;

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "subscribeSettingsTab").mockImplementation(async (handler) => {
      pushSettingsTab = handler;
      return () => {};
    });
    vi.spyOn(bridge, "takePendingSettingsTab").mockResolvedValue("general");
    const fetchSetupSpy = vi
      .spyOn(bridge, "fetchSetupStatus")
      .mockResolvedValueOnce(baseSetup)
      .mockImplementationOnce(
        () =>
          new Promise<bridge.SetupStatus>((resolve) => {
            resolveStaleFocusSetup = resolve;
          }),
      )
      .mockResolvedValue({ ...baseSetup, launch_at_login: true });

    vi.spyOn(bridge, "setLaunchAtLogin").mockResolvedValue({
      ok: true,
      message: "Launch at login enabled",
      status: { ...baseSetup, launch_at_login: true },
    });

    window.history.replaceState({}, "", "/?window=settings");
    render(() => <App />);

    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "General", level: 1 })).toBeTruthy();
      expect(screen.getByText("/opt/homebrew/bin/pace")).toBeTruthy();
      expect(pushSettingsTab).toBeDefined();
    });

    fireEvent.focus(window);
    await waitFor(() => {
      expect(fetchSetupSpy).toHaveBeenCalledTimes(2);
    });
    fireEvent.click(screen.getByRole("switch", { name: "Launch at login" }));
    await waitFor(() => {
      expect(
        screen.getByRole("switch", { name: "Launch at login" }).getAttribute("aria-checked"),
      ).toBe("true");
    });

    // Out-of-order focus refresh must never clobber newer toggle state.
    resolveStaleFocusSetup({ ...baseSetup, launch_at_login: false });
    await Promise.resolve();
    await Promise.resolve();
    expect(
      screen.getByRole("switch", { name: "Launch at login" }).getAttribute("aria-checked"),
    ).toBe("true");

    // Active search is cleared when external pace://settings-tab routes to another category.
    fireEvent.input(screen.getByRole("searchbox", { name: "Search Settings" }), {
      target: { value: "tray" },
    });
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Menu Bar", level: 1 })).toBeTruthy();
    });

    pushSettingsTab?.("providers");
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Providers", level: 1 })).toBeTruthy();
      expect(screen.queryByText(/Claude Code hook/i)).toBeNull();
    });
  });

  test("connects, syncs, reconnects, and disconnects isolated web accounts in Settings Providers", async () => {
    const emptySnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 0,
      degraded_count: 0,
      bottleneck: null,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) => ({
        ...p,
        source_health: "missing" as const,
        detected_path: null,
        state: { status: "unconfigured" as const, hint: "Not configured" },
      })),
    };
    const webSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 2,
      degraded_count: 0,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) =>
        p.id === "open_code_go"
          ? { ...p, source_health: "web_session" as const, detected_path: null }
          : p,
      ),
    };
    const initialSetup: bridge.SetupStatus = {
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors.map((c) => {
        if (c.provider === "chat_gpt_plus") {
          return { ...c, state: { kind: "signing_in" as const } };
        }
        if (c.provider === "grok_ultra") {
          return { ...c, state: { kind: "needs_attention" as const, reason: "Session expired" } };
        }
        return c;
      }),
    };
    const connectedSetup: bridge.SetupStatus = {
      ...initialSetup,
      web_connectors: initialSetup.web_connectors.map((c) =>
        c.provider === "open_code_go"
          ? {
              ...c,
              state: { kind: "connected" as const, last_sync_unix: 1_765_000_000, note: null },
            }
          : c,
      ),
    };

    vi.spyOn(bridge, "fetchDashboardSnapshot")
      .mockResolvedValueOnce(emptySnapshot)
      .mockResolvedValue(webSnapshot);
    vi.spyOn(bridge, "fetchSetupStatus")
      .mockResolvedValueOnce(initialSetup)
      .mockResolvedValue(connectedSetup);
    const connectSpy = vi.spyOn(bridge, "connectWebProvider").mockResolvedValue({
      ok: true,
      message: "Connected OpenCode Go",
      status: connectedSetup,
    });
    const refreshSpy = vi.spyOn(bridge, "refreshWebProvider").mockResolvedValue({
      ok: true,
      message: "Syncing OpenCode Go…",
      status: connectedSetup,
    });
    const disconnectSpy = vi.spyOn(bridge, "disconnectWebProvider").mockResolvedValue({
      ok: true,
      message: "Disconnected OpenCode Go",
      status: initialSetup,
    });

    window.history.replaceState({}, "", "/?window=settings&tab=providers");
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Focus ChatGPT sign-in" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Cancel ChatGPT sign-in" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Reconnect Grok" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Sign in to OpenCode" })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Sign in to OpenCode" }));
    await waitFor(() => {
      expect(connectSpy).toHaveBeenCalledWith("open_code_go");
      expect(screen.getByRole("button", { name: "Sync OpenCode" })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Sync OpenCode" }));
    await waitFor(() => {
      expect(refreshSpy).toHaveBeenCalledWith("open_code_go");
      expect(screen.getByText("Syncing OpenCode Go…")).toBeTruthy();
      expect(
        (screen.getByRole("button", { name: "Disconnect OpenCode" }) as HTMLButtonElement).disabled,
      ).toBe(false);
    });

    fireEvent.click(screen.getByRole("button", { name: "Disconnect OpenCode" }));
    await waitFor(() => {
      expect(disconnectSpy).toHaveBeenCalledWith("open_code_go");
    });
  });

  test("queues setup-updated while setupBusy and clears stale setupMessage when web connector state changes", async () => {
    const emptySnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 0,
      degraded_count: 0,
      bottleneck: null,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) => ({
        ...p,
        source_health: "missing" as const,
        detected_path: null,
        state: { status: "unconfigured" as const, hint: "Not configured" },
      })),
    };
    const initialSetup: bridge.SetupStatus = { ...bridge.PREVIEW_SETUP_STATUS };
    const connectedSetup: bridge.SetupStatus = {
      ...initialSetup,
      web_connectors: initialSetup.web_connectors.map((c) =>
        c.provider === "open_code_go"
          ? {
              ...c,
              state: { kind: "connected" as const, last_sync_unix: 1_765_000_000, note: null },
            }
          : c,
      ),
    };

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(emptySnapshot);
    const fetchSetupSpy = vi
      .spyOn(bridge, "fetchSetupStatus")
      .mockResolvedValueOnce(initialSetup)
      .mockResolvedValue(connectedSetup);
    let pushSetupUpdated: (() => void) | undefined;
    vi.spyOn(bridge, "subscribeSetupUpdated").mockImplementation(async (handler) => {
      pushSetupUpdated = handler;
      return () => {};
    });

    let resolveConnect!: (res: bridge.SetupActionResult) => void;
    const deferredConnect = new Promise<bridge.SetupActionResult>((resolve) => {
      resolveConnect = resolve;
    });
    vi.spyOn(bridge, "connectWebProvider")
      .mockReturnValueOnce(deferredConnect)
      .mockRejectedValueOnce(new Error("WebView window failed"));

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Sign in to OpenCode" })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Sign in to OpenCode" }));
    expect(fetchSetupSpy).toHaveBeenCalledTimes(1);
    pushSetupUpdated?.();
    expect(fetchSetupSpy).toHaveBeenCalledTimes(1);

    resolveConnect({
      ok: true,
      message: "Opened OpenCode Go sign-in window…",
      status: initialSetup,
    });
    await waitFor(() => {
      expect(fetchSetupSpy).toHaveBeenCalledTimes(2);
      expect(screen.queryByText("Opened OpenCode Go sign-in window…")).toBeNull();
    });

    fireEvent.click(screen.getByRole("button", { name: "Sign in to Grok" }));
    await waitFor(() => {
      expect(screen.getByText("WebView window failed")).toBeTruthy();
    });
  });

  test("distinguishes cached telemetry from active CLI and omits flat sparklines in trace drawer", async () => {
    const cacheOnlySnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 1,
      degraded_count: 0,
      bottleneck: {
        provider_id: "google_ultra" as const,
        provider_short: "Gemini",
        pool_label: "Gemini",
        window_kind: "rolling_5h" as const,
        used_percent: 34,
        resets_in_secs: 7_200,
        pace: { kind: "on_pace" as const, headroom: 0.26 },
        plan_label: "Google AI Ultra",
        account_label: null,
        source_health: "snapshot_cache" as const,
        observed_at_unix_secs: 1_765_000_000,
        observation_id: "obs-gem000000001",
      },
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) =>
        p.id === "google_ultra" && p.state.status === "active"
          ? {
              ...p,
              source_health: "snapshot_cache" as const,
              detected_path: "/Users/user/.config/pace/usage.json",
              state: {
                ...p.state,
                sparkline: [0, 0, 0],
                allowance_history: [],
              },
            }
          : {
              ...p,
              source_health: "missing" as const,
              detected_path: null,
              state: { status: "unconfigured" as const, hint: "Run `grok login`" },
            },
      ),
    };
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(cacheOnlySnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Google AI")).toBeTruthy();
    });

    // Flat sparkline uses honest Details/Hide labeling and both controls expose aria-expanded +
    // valid aria-controls pointing at the persistent drawer wrapper even while collapsed.
    const detailsBtn = screen.getByRole("button", { name: "Show Google AI details" });
    const nameBtn = screen.getByRole("button", { name: "Google AI" });
    expect(detailsBtn.textContent).toBe("Details");
    expect(detailsBtn.getAttribute("aria-expanded")).toBe("false");
    expect(nameBtn.getAttribute("aria-expanded")).toBe("false");
    expect(detailsBtn.getAttribute("aria-controls")).toBe("provider-drawer-google_ultra");
    expect(nameBtn.getAttribute("aria-controls")).toBe("provider-drawer-google_ultra");
    const drawerHost = document.getElementById("provider-drawer-google_ultra");
    expect(drawerHost).not.toBeNull();
    expect(drawerHost?.hidden).toBe(true);
    fireEvent.click(detailsBtn);
    await waitFor(() => {
      const hideBtn = screen.getByRole("button", { name: "Hide Google AI details" });
      expect(hideBtn.textContent).toBe("Hide");
      expect(hideBtn.getAttribute("aria-expanded")).toBe("true");
      expect(nameBtn.getAttribute("aria-expanded")).toBe("true");
      expect(document.getElementById("provider-drawer-google_ultra")?.hidden).toBe(false);
      expect(screen.getByText("pace · gemini-4-neon")).toBeTruthy();
      expect(screen.getByText("Cached local telemetry")).toBeTruthy();
      expect(screen.queryByRole("slider", { name: "Scrub Google AI activity history" })).toBeNull();
    });
    const statusDot = screen.getByTestId("popover-status-dot");
    expect(statusDot.getAttribute("data-status")).toBe("warning");
    expect(statusDot.getAttribute("aria-label")).toBe("Telemetry stale or refresh needs attention");
    expect(screen.getByText("1 active · 1 stale")).toBeTruthy();

    // Settings -> Providers shows Cached local telemetry and Sign in button + diagnostics.
    fireEvent.click(screen.getByRole("button", { name: "Settings…" }));
    fireEvent.click(await screen.findByRole("tab", { name: "Providers" }));
    await waitFor(() => {
      expect(screen.getByText("Cached local telemetry")).toBeTruthy();
      expect(screen.getByRole("button", { name: "Sign in to Google AI" })).toBeTruthy();
      expect(screen.getByText("CLI paths & diagnostics")).toBeTruthy();
    });
  });

  test("keeps refresh spinner active across overlapping requests and backend probing", async () => {
    let resolveManual!: (snap: typeof bridge.PREVIEW_SNAPSHOT) => void;
    const manualPromise = new Promise<typeof bridge.PREVIEW_SNAPSHOT>((resolve) => {
      resolveManual = resolve;
    });

    vi.spyOn(bridge, "fetchDashboardSnapshot")
      .mockResolvedValueOnce(bridge.PREVIEW_SNAPSHOT)
      .mockReturnValueOnce(manualPromise)
      .mockResolvedValueOnce(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });

    let pushProbing: ((state: bridge.ProbeStateSnapshot) => void) | undefined;
    vi.spyOn(bridge, "subscribeProbeState").mockImplementation(async (handler) => {
      pushProbing = handler;
      return () => {};
    });

    render(() => <App />);
    const refreshBtn = await screen.findByRole("button", { name: "Refresh quota telemetry" });
    const spinner = () => refreshBtn.querySelector("svg");
    await waitFor(() => {
      expect(spinner()?.getAttribute("class") ?? "").not.toContain("animate-spin");
    });

    fireEvent.click(refreshBtn);
    flush();
    expect(spinner()?.getAttribute("class") ?? "").toContain("animate-spin");
    fireEvent.focus(window);
    await Promise.resolve();
    await Promise.resolve();
    expect(spinner()?.getAttribute("class") ?? "").toContain("animate-spin");

    resolveManual(bridge.PREVIEW_SNAPSHOT);
    await waitFor(() => {
      expect(spinner()?.getAttribute("class") ?? "").not.toContain("animate-spin");
    });

    pushProbing?.({ probing: true, seq: 1 });
    flush();
    expect(spinner()?.getAttribute("class") ?? "").toContain("animate-spin");
    pushProbing?.({ probing: false, seq: 2 });
    flush();
    expect(spinner()?.getAttribute("class") ?? "").not.toContain("animate-spin");
  });

  test("ignores stale is_probe_in_flight responses after a newer probe-state event", async () => {
    let resolveInitialProbe!: (state: bridge.ProbeStateSnapshot) => void;
    const initialProbePromise = new Promise<bridge.ProbeStateSnapshot>((resolve) => {
      resolveInitialProbe = resolve;
    });

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchProbeInFlight").mockReturnValueOnce(initialProbePromise);

    let pushProbing: ((state: bridge.ProbeStateSnapshot) => void) | undefined;
    vi.spyOn(bridge, "subscribeProbeState").mockImplementation(async (handler) => {
      pushProbing = handler;
      return () => {};
    });

    render(() => <App />);
    const refreshBtn = await screen.findByRole("button", { name: "Refresh quota telemetry" });
    const spinner = () => refreshBtn.querySelector("svg");

    await waitFor(() => {
      expect(pushProbing).toBeDefined();
      expect(spinner()?.getAttribute("class") ?? "").not.toContain("animate-spin");
    });

    pushProbing?.({ probing: false, seq: 2 });
    flush();
    expect(spinner()?.getAttribute("class") ?? "").not.toContain("animate-spin");

    resolveInitialProbe({ probing: true, seq: 1 });
    await Promise.resolve();
    await Promise.resolve();
    expect(spinner()?.getAttribute("class") ?? "").not.toContain("animate-spin");
  });

  test("registers snapshot listener before initial fetch and keeps same-second live push over seed reply", async () => {
    const eventsOrder: string[] = [];
    let resolveInitialFetch!: (snap: typeof bridge.PREVIEW_SNAPSHOT) => void;
    const initialFetchPromise = new Promise<typeof bridge.PREVIEW_SNAPSHOT>((resolve) => {
      resolveInitialFetch = resolve;
    });

    const seedSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 0,
      degraded_count: 0,
      bottleneck: null,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) => ({
        ...p,
        source_health: "detected_no_api" as const,
        state: { status: "unconfigured" as const, hint: "Checking local telemetry…" },
      })),
    };

    let pushSnapshot: ((next: typeof bridge.PREVIEW_SNAPSHOT) => void) | undefined;
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (handler) => {
      eventsOrder.push("subscribe");
      pushSnapshot = handler;
      return () => {};
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockImplementation(() => {
      eventsOrder.push("fetch");
      return initialFetchPromise;
    });
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);

    render(() => <App />);
    await waitFor(() => {
      expect(eventsOrder).toEqual(["subscribe", "fetch"]);
    });

    pushSnapshot?.(bridge.PREVIEW_SNAPSHOT);
    expect(await screen.findByText("Claude Pro")).toBeTruthy();

    resolveInitialFetch(seedSnapshot);
    await Promise.resolve();
    await Promise.resolve();

    expect(screen.getByText("Claude Pro")).toBeTruthy();
    expect(screen.queryByText("Get started")).toBeNull();
  });

  test("syncs data-theme, data-palette, data-density, and data-scheme monotonically without vibrancy attributes", async () => {
    const eventsOrder: string[] = [];
    let pushAppearance: ((appearance: bridge.UiAppearance) => void) | undefined;
    let resolveInitial!: (appearance: bridge.UiAppearance) => void;
    const initialPromise = new Promise<bridge.UiAppearance>((resolve) => {
      resolveInitial = resolve;
    });

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockImplementation(() => {
      eventsOrder.push("fetch");
      return initialPromise;
    });
    vi.spyOn(bridge, "subscribeUiAppearance").mockImplementation(async (handler) => {
      eventsOrder.push("subscribe");
      pushAppearance = handler;
      return () => {};
    });

    // Legacy payloads with retired keys ignore retired settings and keep effective_theme == host_platform.
    const normalizedLegacy = bridge.normalizeUiAppearance({
      host_platform: "linux",
      effective_theme: "macos",
      palette: "stone",
      color_scheme: "dark",
      density: "compact",
      default_layout: "single",
      ...({
        theme_override: "macos",
        surface_material: "glass",
        vibrancy: true,
        motion_speed: "natural",
        cursor_trail: false,
        cursor_effect: "ripple",
      } as Record<string, unknown>),
    } as Partial<bridge.UiAppearance>);
    expect(normalizedLegacy.host_platform).toBe("linux");
    expect(normalizedLegacy.effective_theme).toBe("linux");
    expect(normalizedLegacy.palette).toBe("stone");
    expect(normalizedLegacy.color_scheme).toBe("dark");
    expect(normalizedLegacy.density).toBe("compact");
    expect(normalizedLegacy.default_layout).toBe("single");
    expect("vibrancy" in normalizedLegacy).toBe(false);
    expect("surface_material" in normalizedLegacy).toBe(false);
    expect("theme_override" in normalizedLegacy).toBe(false);
    expect("motion_speed" in normalizedLegacy).toBe(false);
    expect(bridge.sanitizeSettingsTab("motion")).toBe("appearance");

    render(() => <App />);
    await waitFor(() => {
      expect(eventsOrder).toEqual(["subscribe", "fetch"]);
      expect(pushAppearance).toBeDefined();
    });

    // Revision 2 wins over delayed initial revision 1.
    pushAppearance?.(
      makeAppearance({
        host_platform: "macos",
        effective_theme: "macos",
        palette: "stone",
        color_scheme: "dark",
        revision: 2,
      }),
    );
    await waitFor(() => {
      expect(document.documentElement.dataset.theme).toBe("macos");
      expect(document.documentElement.dataset.palette).toBe("stone");
      expect(document.documentElement.dataset.scheme).toBe("dark");
      expect(document.documentElement.dataset.vibrancy).toBeUndefined();
      expect(document.documentElement.dataset.material).toBeUndefined();
    });

    resolveInitial(
      makeAppearance({
        host_platform: "linux",
        effective_theme: "linux",
        palette: "slate",
        revision: 1,
      }),
    );
    await Promise.resolve();
    await Promise.resolve();
    expect(document.documentElement.dataset.theme).toBe("macos");
    expect(document.documentElement.dataset.palette).toBe("stone");

    pushAppearance?.(
      makeAppearance({
        host_platform: "macos",
        effective_theme: "macos",
        density: "compact",
        revision: 3,
      }),
    );
    await waitFor(() => {
      expect(document.documentElement.dataset.density).toBe("compact");
      expect(document.documentElement.dataset.vibrancy).toBeUndefined();
      expect(document.documentElement.dataset.material).toBeUndefined();
    });
  });

  test("hides Menu bar display and forces icon-only preview when tray_title_supported is false on Windows hosts", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue({
      ...bridge.PREVIEW_SNAPSHOT,
      degraded_count: 1,
      providers: bridge.PREVIEW_SNAPSHOT.providers
        .filter((p) => p.id !== "chat_gpt_plus")
        .map((p) =>
          p.id === "grok_ultra"
            ? {
                ...p,
                source_health: "parse_error" as const,
                state: { status: "degraded" as const, reason: "timeout" },
              }
            : p,
        ),
    });
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({
        host_platform: "windows",
        effective_theme: "windows",
        tray_title_supported: false,
        menu_bar_display: "icon_full",
        tray_focus: "chat_gpt_plus",
        revision: 1,
      }),
    );
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);
    const focusGroup = await screen.findByRole("radiogroup", { name: "Tray icon focus" });
    expect(screen.queryByRole("radiogroup", { name: "Menu bar display" })).toBeNull();
    // Preview stays icon-only when tray titles are unsupported, and absent pinned provider uses canonical short_code.
    expect(screen.getByText("(icon only)")).toBeTruthy();
    expect(within(focusGroup).getByRole("radio", { name: "Codex" })).toBeTruthy();

    // Switching back to Auto with active live meters keeps bars unobstructed (no diagonal slash
    // over live bars even when another provider is degraded) and applies Windows amber warn tint.
    vi.spyOn(bridge, "updateUiPreferences").mockResolvedValueOnce(
      makeAppearance({
        host_platform: "windows",
        effective_theme: "windows",
        tray_title_supported: false,
        menu_bar_display: "icon_full",
        tray_focus: "auto",
        revision: 2,
      }),
    );
    fireEvent.click(within(focusGroup).getByRole("radio", { name: "Auto" }));
    await waitFor(() => {
      expect(screen.queryByTestId("tray-alert-slash")).toBeNull();
      expect(screen.getByTestId("tray-pill-top").style.background).toBe("rgb(158, 92, 4)");
      expect(screen.getByTestId("tray-degraded-pip").style.background).toBe("rgb(209, 56, 52)");
    });
  });

  test("Settings Menu Bar preserves absent custom tray_focus while another provider is active", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({
        tray_focus: "custom:my-tool",
        revision: 1,
      }),
    );
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);
    const focusGroup = await screen.findByRole("radiogroup", { name: "Tray icon focus" });
    expect(
      within(focusGroup).getByRole("radio", { name: "my-tool" }).getAttribute("aria-checked"),
    ).toBe("true");
    expect(within(focusGroup).getByRole("radio", { name: "Claude" })).toBeTruthy();
  });

  test("Popover uses collision-free drawer IDs for custom:acme account 0 and custom:acme-0", async () => {
    const mkCustom = (
      id: ProviderSnapshot["id"],
      account_label: string | null,
      account_active: boolean | null,
    ): ProviderSnapshot => ({
      id,
      display_name: id.slice("custom:".length),
      short_code: id.slice("custom:".length),
      account_label,
      account_active,
      source_health: "live_local",
      detected_path: null,
      state: {
        status: "active",
        plan_label: id.slice("custom:".length),
        windows: [
          {
            kind: "monthly",
            pool_label: null,
            used: 0.3,
            elapsed: 0.5,
            window_secs: 2_592_000,
            resets_in_secs: 1_296_000,
            pace: { kind: "on_pace", headroom: 0.2 },
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [10, 30],
        allowance_history: [],
        top_attribution: null,
      },
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue({
      schema_version: 2,
      captured_at_unix_secs: 1_765_000_000,
      active_count: 3,
      degraded_count: 0,
      total_providers: 3,
      bottleneck: null,
      providers: [
        mkCustom("custom:acme", "Personal", true),
        mkCustom("custom:acme", "Work", false),
        mkCustom("custom:acme-0", null, null),
      ],
    });
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance());
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});

    window.history.replaceState({}, "", "/");
    render(() => <App />);
    const acme0 = await waitFor(() => {
      const btn = document.querySelector<HTMLButtonElement>(
        '[data-provider-account-disclosure="custom:acme::Personal"]',
      );
      expect(btn).not.toBeNull();
      return btn as HTMLButtonElement;
    });
    const acmeHyphen = document.querySelector<HTMLButtonElement>(
      '[data-provider-account-disclosure="custom:acme-0::"]',
    );
    expect(acmeHyphen).not.toBeNull();
    expect(acme0.getAttribute("aria-controls")).toBe("provider-drawer-custom:acme::account:0");
    expect(acmeHyphen?.getAttribute("aria-controls")).toBe("provider-drawer-custom:acme-0");
    expect(document.getElementById("provider-drawer-custom:acme::account:0")).not.toBeNull();
    expect(document.getElementById("provider-drawer-custom:acme-0")).not.toBeNull();
  });

  test("renders offline diagonal slash in Menu Bar preview only when no live meters exist", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue({
      ...bridge.PREVIEW_SNAPSHOT,
      bottleneck: null,
      degraded_count: 1,
      providers: [
        {
          id: "grok_ultra",
          display_name: "Grok Ultra",
          short_code: "Grok",
          source_health: "parse_error",
          detected_path: null,
          state: { status: "degraded", reason: "timeout" },
        },
      ],
    });
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({
        host_platform: "windows",
        effective_theme: "windows",
        tray_title_supported: false,
        menu_bar_display: "icon_only",
        tray_focus: "auto",
        revision: 1,
      }),
    );
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);
    await waitFor(() => {
      const slash = screen.getByTestId("tray-alert-slash");
      const lines = slash.querySelectorAll("line");
      expect(lines[1]?.getAttribute("stroke")).toBe("#d13834");
    });
  });

  test("tints empty burning-hot track amber at 99% usage on Windows/Linux Menu Bar preview", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue({
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: 1_765_000_000,
      degraded_count: 0,
      active_count: 1,
      total_providers: 1,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 99,
        resets_in_secs: 3600,
        pace: { kind: "burning_hot", overrun_ratio: 2.0, projected_exhaustion_secs: 600 },
        plan_label: "Claude Pro",
        account_label: null,
        source_health: "live_local",
        observed_at_unix_secs: 1_765_000_000,
        observation_id: null,
      },
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude Pro",
          short_code: "Claude",
          account_label: null,
          source_health: "live_local",
          detected_path: "~/.claude",
          state: {
            status: "active",
            plan_label: "Claude Pro",
            windows: [
              {
                kind: "rolling_5h",
                pool_label: null,
                used: 0.99,
                elapsed: 0.5,
                window_secs: 18_000,
                resets_in_secs: 3600,
                pace: { kind: "burning_hot", overrun_ratio: 2.0, projected_exhaustion_secs: 600 },
                observed_at_unix_secs: 1_765_000_000,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
        },
      ],
    });
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({
        host_platform: "windows",
        effective_theme: "windows",
        tray_title_supported: false,
        menu_bar_display: "icon_only",
        tray_focus: "auto",
        revision: 1,
      }),
    );
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);
    await waitFor(() => {
      const topFill = screen.getByTestId("tray-pill-top");
      expect(topFill.style.width).toBe("0%");
      expect(topFill.parentElement?.style.background).toContain("rgb(158, 92, 4)");
    });
  });

  test("renders simplified 5-tab Settings, Appearance live scrubbable preview, Menu bar focus, Search, Updates live region, and About dialog", async () => {
    let currentAppearance = makeAppearance({ revision: 1 });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockImplementation(async () => ({
      ...currentAppearance,
    }));
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    const updatePrefSpy = vi
      .spyOn(bridge, "updateUiPreferences")
      .mockImplementation(async (patch) => {
        currentAppearance = {
          ...currentAppearance,
          ...patch,
          effective_theme: currentAppearance.host_platform,
          revision: currentAppearance.revision + 1,
        };
        return { ...currentAppearance };
      });
    let resolveUpdateCheck!: (msg: string) => void;
    const checkUpdatesSpy = vi.spyOn(bridge, "checkForUpdatesNow").mockImplementation(
      () =>
        new Promise<string>((resolve) => {
          resolveUpdateCheck = resolve;
        }),
    );

    window.history.replaceState({}, "", "/?window=settings&tab=appearance");
    render(() => <App />);

    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Appearance", level: 1 })).toBeTruthy();
    });

    // Simplified Settings sidebar exposes 5 categories with Motion & Shaders, Surface material, and OS style retired.
    const tabs = screen.getAllByRole("tab").map((el) => el.textContent?.trim());
    expect(tabs).toEqual(["Appearance", "Menu Bar", "Providers", "Usage & Spend", "General"]);
    expect(screen.queryByRole("tab", { name: "Motion & Shaders" })).toBeNull();
    expect(screen.queryByRole("radiogroup", { name: "Surface material" })).toBeNull();
    expect(screen.queryByRole("radiogroup", { name: "OS appearance theme" })).toBeNull();

    // Live scrubbable preview inside Appearance renders both the quota bullet bar and interactive BurnScrubber.
    const livePreview = screen.getByTestId("appearance-live-preview");
    expect(within(livePreview).getByText("Live preview")).toBeTruthy();
    expect(within(livePreview).getByText("Activity trend")).toBeTruthy();
    expect(within(livePreview).queryByText("Sample activity trend")).toBeNull();
    expect(within(livePreview).getByRole("meter", { name: "Claude 5h quota" })).toBeTruthy();
    const previewSlider = within(livePreview).getByRole("slider", {
      name: "Appearance preview trace",
    });
    expect(within(livePreview).getByText("Latest · 72% of peak")).toBeTruthy();
    fireEvent.input(previewSlider, { target: { value: "2" } });
    await waitFor(() => {
      expect(within(livePreview).getByText("Bucket 3/12 · 16% of peak")).toBeTruthy();
    });
    // Crisp scrubbing emits no ornamental trail particles inside the scrubber graph.
    const scrubGraph = previewSlider.closest(".pace-scrub-graph");
    expect(scrubGraph?.querySelectorAll("i").length).toBe(2);
    expect(scrubGraph?.querySelectorAll("svg").length).toBe(1);

    // Switch Color scheme to Dark, Palette to Stone, and Row density to Compact.
    const schemeGroup = screen.getByRole("radiogroup", { name: "Color scheme" });
    fireEvent.click(within(schemeGroup).getByRole("radio", { name: "Dark" }));
    const paletteGroup = screen.getByRole("radiogroup", { name: "Palette" });
    fireEvent.click(within(paletteGroup).getByRole("radio", { name: "Stone" }));
    const densityGroup = screen.getByRole("radiogroup", { name: "Row density" });
    fireEvent.click(within(densityGroup).getByRole("radio", { name: "Compact" }));
    await waitFor(() => {
      expect(updatePrefSpy).toHaveBeenCalledWith({ color_scheme: "dark" });
      expect(updatePrefSpy).toHaveBeenCalledWith({ palette: "stone" });
      expect(updatePrefSpy).toHaveBeenCalledWith({ density: "compact" });
      expect(document.documentElement.dataset.scheme).toBe("dark");
      expect(document.documentElement.dataset.palette).toBe("stone");
      expect(document.documentElement.dataset.density).toBe("compact");
      expect(document.documentElement.dataset.vibrancy).toBeUndefined();
      expect(document.documentElement.dataset.material).toBeUndefined();
    });

    // Menu Bar tab shows only connected providers in Allowance focus, mirrors Rust formatting,
    // and preserves keyboard focus across consecutive arrow presses.
    fireEvent.click(screen.getByRole("tab", { name: "Menu Bar" }));
    const focusGroup = await screen.findByRole("radiogroup", { name: "Tray icon focus" });
    expect(within(focusGroup).getByRole("radio", { name: "Claude" })).toBeTruthy();
    expect(within(focusGroup).queryByRole("radio", { name: "Grok" })).toBeNull();
    const focusAuto = within(focusGroup).getByRole("radio", { name: "Auto" });
    const focusAll = within(focusGroup).getByRole("radio", { name: "All" });
    const focusClaude = within(focusGroup).getByRole("radio", { name: "Claude" });
    focusAuto.focus();
    fireEvent.keyDown(focusAuto, { key: "ArrowRight" });
    await waitFor(() => {
      expect(updatePrefSpy).toHaveBeenCalledWith({ tray_focus: "overall" });
      expect(document.activeElement).toBe(focusAll);
    });
    fireEvent.keyDown(focusAll, { key: "ArrowRight" });
    await waitFor(() => {
      expect(updatePrefSpy).toHaveBeenCalledWith({ tray_focus: "claude_pro" });
      expect(document.activeElement).toBe(focusClaude);
    });

    const menuGroup = screen.getByRole("radiogroup", { name: "Menu bar display" });
    const iconRadio = within(menuGroup).getByRole("radio", { name: "Icon" });
    iconRadio.focus();
    fireEvent.keyDown(iconRadio, { key: "ArrowRight" });
    await waitFor(() => {
      expect(updatePrefSpy).toHaveBeenCalledWith({ menu_bar_display: "icon_percent" });
      expect(screen.getByText("72% !")).toBeTruthy();
    });
    fireEvent.click(within(menuGroup).getByRole("radio", { name: "Full" }));
    await waitFor(() => {
      expect(screen.getByText("Claude 72% · 3h00m !")).toBeTruthy();
      expect(screen.queryByTestId("tray-alert-slash")).toBeNull();
      expect(screen.queryByTestId("tray-degraded-pip")).toBeNull();
      expect(screen.getByTestId("tray-pill-top").style.background).toBe("currentcolor");
    });

    // Returning to Appearance after leaving it resets the scrubbed preview bucket back to Latest.
    fireEvent.click(screen.getByRole("tab", { name: "Appearance" }));
    await waitFor(() => {
      expect(screen.getByText("Latest · 72% of peak")).toBeTruthy();
    });

    // Search filters sidebar categories by keyword ("scrubber" -> Appearance).
    const searchInput = screen.getByRole("searchbox", { name: "Search Settings" });
    fireEvent.input(searchInput, { target: { value: "scrubber" } });
    await waitFor(() => {
      expect(screen.getByRole("tab", { name: "Appearance" })).toBeTruthy();
      expect(screen.queryByRole("tab", { name: "General" })).toBeNull();
    });
    fireEvent.input(searchInput, { target: { value: "" } });
    flush();

    // General tab update check updates persistent mounted live region across category switch.
    fireEvent.click(screen.getByRole("tab", { name: "General" }));
    const updateLiveRegion = screen.getByRole("status", { name: "Update check status" });
    fireEvent.click(await screen.findByRole("button", { name: "Check Now" }));
    expect(checkUpdatesSpy).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("tab", { name: "Appearance" }));
    resolveUpdateCheck("Up to date (v1.3.6)");
    await waitFor(() => {
      expect(updateLiveRegion.isConnected).toBe(true);
      expect(updateLiveRegion.textContent).toBe("Up to date (v1.3.6)");
    });

    // About dialog opens, Escape does not close native Settings while modal is open,
    // and missing clipboard reports unavailable honestly.
    const closeSettingsSpy = vi.spyOn(bridge, "closeSettingsWindow").mockResolvedValue();
    fireEvent.click(screen.getByRole("button", { name: "About" }));
    await waitFor(() => {
      expect(screen.getByText("Local AI quota pacing instrument")).toBeTruthy();
      expect(screen.getByRole("button", { name: "Copy Version Info" })).toBeTruthy();
    });
    fireEvent.keyDown(window, { key: "Escape" });
    expect(closeSettingsSpy).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Copy Version Info" }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Copy unavailable" })).toBeTruthy();
    });
  });

  test("opens native Settings window via IPC in Tauri runtime on Settings click and Cmd+,", async () => {
    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance());
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverAutoHeight").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverManualResize").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    const openSettingsSpy = vi
      .spyOn(bridge, "openSettingsWindow")
      .mockRejectedValueOnce(new Error("window creation failed"))
      .mockResolvedValue();

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
    });

    // Settings open error displays its own retryable banner that survives telemetry refresh.
    fireEvent.click(screen.getByRole("button", { name: "Settings…" }));
    await waitFor(() => {
      expect(screen.getByText("Settings error: window creation failed")).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Refresh quota telemetry" }));
    await waitFor(() => {
      expect(screen.getByText("Settings error: window creation failed")).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => {
      expect(openSettingsSpy).toHaveBeenCalledTimes(2);
      expect(openSettingsSpy).toHaveBeenNthCalledWith(2, "appearance");
      expect(screen.queryByText("Settings error: window creation failed")).toBeNull();
    });

    fireEvent.keyDown(window, { key: ",", metaKey: true });
    expect(openSettingsSpy).toHaveBeenCalledTimes(3);
  });

  test("dedicated settings window shows retryable error on initial fetch failure, clears preference errors on retry, and matches tray pill 99%/5% thresholds", async () => {
    const thresholdSnapshot: typeof bridge.PREVIEW_SNAPSHOT = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 1,
      degraded_count: 0,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 99,
        resets_in_secs: 3600,
        pace: { kind: "burning_hot", overrun_ratio: 2.0, projected_exhaustion_secs: 600 },
        plan_label: "Claude Pro",
        account_label: null,
        source_health: "live_local",
        observed_at_unix_secs: 1_765_000_000,
        observation_id: null,
      },
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude Pro",
          short_code: "Claude",
          account_label: null,
          source_health: "live_local",
          detected_path: "~/.claude",
          state: {
            status: "active",
            plan_label: "Claude Pro",
            windows: [
              {
                kind: "rolling_5h",
                pool_label: null,
                used: 0.99,
                elapsed: 0.5,
                window_secs: 18_000,
                resets_in_secs: 3600,
                pace: { kind: "burning_hot", overrun_ratio: 2.0, projected_exhaustion_secs: 600 },
                observed_at_unix_secs: 1_765_000_000,
                cost_usd: null,
                budget_usd: null,
              },
              {
                kind: "weekly_7d",
                pool_label: null,
                used: 0.05,
                elapsed: 0.1,
                window_secs: 604_800,
                resets_in_secs: 540_000,
                pace: { kind: "on_pace", headroom: 0.05 },
                observed_at_unix_secs: 1_765_000_000,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
        },
      ],
    };
    const fetchSpy = vi
      .spyOn(bridge, "fetchDashboardSnapshot")
      .mockRejectedValueOnce(new Error("probe offline"))
      .mockResolvedValue(thresholdSnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));
    vi.spyOn(bridge, "updateUiPreferences")
      .mockRejectedValueOnce(new Error("disk full"))
      .mockResolvedValueOnce(makeAppearance({ palette: "stone", revision: 2 }));

    window.history.replaceState({}, "", "/?window=settings&tab=appearance");
    render(() => <App />);

    await waitFor(() => {
      expect(screen.getByText("Refresh error: probe offline")).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => {
      expect(fetchSpy).toHaveBeenCalledTimes(2);
      expect(screen.getByRole("heading", { name: "Appearance", level: 1 })).toBeTruthy();
    });

    // Preference error banner is visible on Appearance, then clears when a retry succeeds.
    const stoneRadio = within(screen.getByRole("radiogroup", { name: "Palette" })).getByRole(
      "radio",
      { name: "Stone" },
    );
    fireEvent.click(stoneRadio);
    await waitFor(() => {
      expect(screen.getByRole("alert", { name: "Preference save error" }).textContent).toContain(
        "disk full",
      );
    });
    fireEvent.click(stoneRadio);
    await waitFor(() => {
      expect(screen.queryByRole("alert", { name: "Preference save error" })).toBeNull();
    });

    // Menu Bar preview suppresses fill at 99% used (0.01 remaining) and fills 100% at 5% used (0.95 remaining).
    fireEvent.click(screen.getByRole("tab", { name: "Menu Bar" }));
    await waitFor(() => {
      expect(screen.getByText("Live menu bar preview")).toBeTruthy();
    });
    expect(screen.getByTestId("tray-pill-top").style.width).toBe("0%");
    expect(screen.getByTestId("tray-pill-bottom").style.width).toBe("100%");

    // Preference errors live independently of setup status: a preference failure never overwrites
    // a setup-action status message, AND clearing an existing setup banner on background refresh
    // while a preference save is in flight still surfaces the subsequent preference save failure.
    vi.spyOn(bridge, "setLaunchAtLogin").mockResolvedValueOnce({
      ok: true,
      message: "Launch at login enabled",
      status: { ...bridge.PREVIEW_SETUP_STATUS, launch_at_login: true },
    });
    fireEvent.click(screen.getByRole("tab", { name: "General" }));
    fireEvent.click(await screen.findByRole("switch", { name: "Launch at login" }));
    await waitFor(() => {
      expect(screen.getByRole("status", { name: "Setup status" }).textContent).toBe(
        "Launch at login enabled",
      );
    });

    let rejectInFlightPref!: (err: Error) => void;
    vi.spyOn(bridge, "updateUiPreferences").mockImplementationOnce(
      () =>
        new Promise((_, reject) => {
          rejectInFlightPref = reject;
        }),
    );
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValueOnce({
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors.map((c, idx) =>
        idx === 0 ? { ...c, syncing: true } : c,
      ),
    });
    fireEvent.click(screen.getByRole("tab", { name: "Appearance" }));
    flush();
    fireEvent.click(
      within(screen.getByRole("radiogroup", { name: "Palette" })).getByRole("radio", {
        name: "Slate",
      }),
    );
    // Focus refresh clears the non-empty "Launch at login enabled" setup banner while pref save is in flight.
    window.dispatchEvent(new Event("focus"));
    await waitFor(() => {
      expect(screen.queryByRole("status", { name: "Setup status" })).toBeNull();
    });
    rejectInFlightPref(new Error("in-flight save error"));
    await waitFor(() => {
      expect(screen.getByRole("alert", { name: "Preference save error" }).textContent).toContain(
        "in-flight save error",
      );
    });

    // Delayed focus-triggered refreshSetup(true) AND background connector state transitions
    // must not wipe an active preference error.
    let resolveDelayedSetup!: (status: bridge.SetupStatus) => void;
    vi.spyOn(bridge, "fetchSetupStatus").mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveDelayedSetup = resolve;
        }),
    );
    window.dispatchEvent(new Event("focus"));
    resolveDelayedSetup({
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors.map((c, idx) =>
        idx === 0 ? { ...c, syncing: false } : c,
      ),
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(screen.getByRole("alert", { name: "Preference save error" }).textContent).toContain(
      "in-flight save error",
    );
    fireEvent.click(screen.getByRole("button", { name: "Dismiss preference error" }));
    flush();
    expect(screen.queryByRole("alert", { name: "Preference save error" })).toBeNull();

    // Rapidly saving two different preferences must NOT let the second key's success
    // suppress an error from the earlier unrelated in-flight key.
    let rejectPalette!: (err: Error) => void;
    vi.spyOn(bridge, "updateUiPreferences")
      .mockImplementationOnce(
        () =>
          new Promise((_, reject) => {
            rejectPalette = reject;
          }),
      )
      .mockResolvedValueOnce(makeAppearance({ density: "compact", revision: 3 }));
    fireEvent.click(
      within(screen.getByRole("radiogroup", { name: "Palette" })).getByRole("radio", {
        name: "Stone",
      }),
    );
    fireEvent.click(
      within(screen.getByRole("radiogroup", { name: "Row density" })).getByRole("radio", {
        name: "Compact",
      }),
    );
    await waitFor(() => {
      expect(document.documentElement.dataset.density).toBe("compact");
    });
    rejectPalette(new Error("palette save failed"));
    await waitFor(() => {
      expect(screen.getByRole("alert", { name: "Preference save error" }).textContent).toContain(
        "palette save failed",
      );
    });
  });

  test("delayed takePendingSettingsTab does not overwrite user tab, and live same-tab push clears no-match search", async () => {
    let resolvePendingTab!: (tab: bridge.SettingsTab | null) => void;
    let pushSettingsTab: ((tab: bridge.SettingsTab) => void) | undefined;
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));
    vi.spyOn(bridge, "subscribeSettingsTab").mockImplementation(async (handler) => {
      pushSettingsTab = handler;
      return () => {};
    });
    vi.spyOn(bridge, "takePendingSettingsTab").mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolvePendingTab = resolve;
        }),
    );

    window.history.replaceState({}, "", "/?window=settings&tab=appearance");
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Appearance", level: 1 })).toBeTruthy();
      expect(pushSettingsTab).toBeDefined();
    });

    fireEvent.click(screen.getByRole("tab", { name: "General" }));
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "General", level: 1 })).toBeTruthy();
    });
    resolvePendingTab("appearance");
    await Promise.resolve();
    await Promise.resolve();
    expect(screen.getByRole("heading", { name: "General", level: 1 })).toBeTruthy();

    // External navigation to the already-active tab clears a no-match search hiding that tab.
    const search = screen.getByRole("searchbox", { name: "Search Settings" }) as HTMLInputElement;
    fireEvent.input(search, { target: { value: "zzzz-no-match" } });
    await waitFor(() => {
      expect(screen.queryByRole("tab", { name: "General" })).toBeNull();
    });
    pushSettingsTab?.("general");
    await waitFor(() => {
      expect(search.value).toBe("");
      expect(screen.getByRole("tab", { name: "General" })).toBeTruthy();
    });
  });

  test("macOS bottom resize handle bypasses no-op native drag and flushes quick pointerUp before next rAF", async () => {
    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({ host_platform: "macos", effective_theme: "macos", revision: 1 }),
    );
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverAutoHeight").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverManualResize").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    const nativeResizeSpy = vi.spyOn(bridge, "startPopoverBottomResize").mockResolvedValue(true);
    const manualResizeSpy = vi.spyOn(bridge, "manualResizePopoverWindow").mockResolvedValue(500);

    Object.defineProperty(window, "innerHeight", { value: 420, configurable: true });
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
      expect(document.documentElement.dataset.theme).toBe("macos");
    });

    const handle = document.querySelector<HTMLElement>(".pace-resize-handle");
    expect(handle).not.toBeNull();
    // Quick drag released synchronously before the queued animation frame still flushes final height.
    fireEvent.pointerDown(handle as HTMLElement, { button: 0, pointerId: 1, screenY: 400 });
    fireEvent.pointerMove(window, { pointerId: 1, screenY: 460 });
    fireEvent.pointerUp(window, { pointerId: 1, screenY: 480 });
    expect(manualResizeSpy).toHaveBeenCalledTimes(1);
    expect(manualResizeSpy).toHaveBeenCalledWith(500);
    expect(nativeResizeSpy).not.toHaveBeenCalled();

    // Dragging down, letting rAF flush, then releasing back at the starting screenY restores start height.
    manualResizeSpy.mockClear();
    fireEvent.pointerDown(handle as HTMLElement, { button: 0, pointerId: 2, screenY: 400 });
    fireEvent.pointerMove(window, { pointerId: 2, screenY: 460 });
    await waitFor(() => {
      expect(manualResizeSpy).toHaveBeenCalledWith(480);
    });
    fireEvent.pointerUp(window, { pointerId: 2, screenY: 400 });
    expect(manualResizeSpy).toHaveBeenCalledTimes(2);
    expect(manualResizeSpy).toHaveBeenLastCalledWith(420);
  });

  test("header status dot tracks unknown, idle, healthy, warning, exhausted+degraded, and live drawer trace transitions", async () => {
    let pushSnapshot: ((snap: typeof bridge.PREVIEW_SNAPSHOT) => void) | undefined;
    const baseGoogle = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "google_ultra");
    if (!baseGoogle || baseGoogle.state.status !== "active") {
      throw new Error("Expected active google_ultra provider in PREVIEW_SNAPSHOT");
    }

    const makeSingleProviderSnap = (
      capturedAt: number,
      used: number,
      elapsed: number | null,
      pace: (typeof baseGoogle.state.windows)[number]["pace"],
      sparkline: number[],
      extraDegraded = false,
    ): typeof bridge.PREVIEW_SNAPSHOT => ({
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: capturedAt,
      active_count: 1,
      degraded_count: extraDegraded ? 1 : 0,
      bottleneck: {
        provider_id: "google_ultra",
        provider_short: "Gemini",
        pool_label: "Gemini",
        window_kind: "rolling_5h",
        used_percent: Math.round(used * 100),
        resets_in_secs: elapsed === null ? null : 3600,
        pace,
        plan_label: "Google AI Ultra",
        account_label: null,
        source_health: "live_local",
        observed_at_unix_secs: capturedAt,
        observation_id: null,
      },
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) => {
        if (p.id === "google_ultra" && p.state.status === "active") {
          return {
            ...p,
            state: {
              ...p.state,
              sparkline,
              allowance_history: [],
              windows: [
                {
                  ...p.state.windows[0]!,
                  used,
                  elapsed,
                  resets_in_secs: elapsed === null ? null : 3600,
                  observed_at_unix_secs: capturedAt,
                  pace,
                },
              ],
            },
          };
        }
        if (extraDegraded && p.id === "claude_pro") {
          return {
            ...p,
            source_health: "parse_error" as const,
            state: { status: "degraded" as const, reason: "CLI timed out" },
          };
        }
        return {
          ...p,
          state: { status: "unconfigured" as const, hint: "Sign in" },
        };
      }),
    });

    const baseNow = Math.floor(Date.now() / 1000);
    // 1. Unknown active telemetry (nonzero usage, no elapsed) -> neutral dot, NOT green.
    const unknownSnap = makeSingleProviderSnap(
      baseNow - 20,
      0.25,
      null,
      { kind: "unknown" },
      [0, 0, 0],
    );
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(unknownSnap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (handler) => {
      pushSnapshot = handler;
      return () => {};
    });

    render(() => <App />);
    await waitFor(() => {
      const dot = screen.getByTestId("popover-status-dot");
      expect(dot.getAttribute("data-status")).toBe("neutral");
      expect(dot.getAttribute("aria-label")).toBe("Pace unknown or idle");
    });

    // Expand via cue while flat, then transition flat -> usable -> flat live while keeping aria-expanded=true.
    fireEvent.click(screen.getByRole("button", { name: "Show Google AI details" }));
    await waitFor(() => {
      const cue = screen.getByRole("button", { name: "Hide Google AI details" });
      expect(cue.getAttribute("aria-expanded")).toBe("true");
    });

    // 2. Idle (0% unknown) -> still neutral dot.
    pushSnapshot?.(makeSingleProviderSnap(baseNow - 15, 0, null, { kind: "unknown" }, [0, 0, 0]));
    await waitFor(() => {
      expect(screen.getByTestId("popover-status-dot").getAttribute("data-status")).toBe("neutral");
    });

    // 3. Confirmed on_pace with usable sparkline -> healthy green dot + drawer upgrades to Trace!
    pushSnapshot?.(
      makeSingleProviderSnap(
        baseNow - 10,
        0.3,
        0.5,
        { kind: "on_pace", headroom: 0.2 },
        [5, 12, 20, 30],
      ),
    );
    await waitFor(() => {
      const dot = screen.getByTestId("popover-status-dot");
      expect(dot.getAttribute("data-status")).toBe("healthy");
      expect(dot.getAttribute("aria-label")).toBe("All active quotas on pace");
      const cue = screen.getByRole("button", { name: "Hide Google AI trace" });
      expect(cue.textContent).toBe("Hide trace");
      expect(cue.getAttribute("aria-expanded")).toBe("true");
      expect(screen.getByRole("slider", { name: "Scrub Google AI activity history" })).toBeTruthy();
    });

    // 4. Exhausted + degraded preserves exhausted priority in BOTH header dot AND footer, and flat sparkline downgrades cue back to Hide.
    pushSnapshot?.(
      makeSingleProviderSnap(baseNow - 5, 1.0, 0.8, { kind: "exhausted" }, [0, 0, 0], true),
    );
    await waitFor(() => {
      const dot = screen.getByTestId("popover-status-dot");
      expect(dot.getAttribute("data-status")).toBe("exhausted");
      expect(dot.getAttribute("aria-label")).toBe("Quota exhausted and provider degraded");
      expect(screen.getByText("1 exhausted · Degraded: Claude")).toBeTruthy();
      const cue = screen.getByRole("button", { name: "Hide Google AI details" });
      expect(cue.textContent).toBe("Hide");
      expect(cue.getAttribute("aria-expanded")).toBe("true");
    });

    // Toggle closed from provider-name button syncs cue aria-expanded back to false and hides drawer host.
    fireEvent.click(screen.getByRole("button", { name: "Google AI" }));
    await waitFor(() => {
      expect(
        screen
          .getByRole("button", { name: "Show Google AI details" })
          .getAttribute("aria-expanded"),
      ).toBe("false");
      expect(document.getElementById("provider-drawer-google_ultra")?.hidden).toBe(true);
    });

    // 5. Stale exhausted bottleneck with exclusively on_pace windows must stay healthy (never false exhausted).
    pushSnapshot?.({
      ...makeSingleProviderSnap(
        baseNow - 2,
        0.3,
        0.5,
        { kind: "on_pace", headroom: 0.2 },
        [5, 12, 20, 30],
      ),
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 100,
        resets_in_secs: 3600,
        pace: { kind: "exhausted" },
        plan_label: "Claude Pro",
        account_label: null,
        source_health: "live_local",
        observed_at_unix_secs: baseNow - 2,
        observation_id: null,
      },
    });
    await waitFor(() => {
      const dot = screen.getByTestId("popover-status-dot");
      expect(dot.getAttribute("data-status")).toBe("healthy");
      expect(dot.getAttribute("aria-label")).toBe("All active quotas on pace");
      expect(screen.queryByText(/Claude 100%/)).toBeNull();
    });

    // 6. Stale exhausted bottleneck with zero active providers stays neutral AND suppresses stale header bottleneck text.
    pushSnapshot?.({
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: baseNow - 1,
      active_count: 0,
      degraded_count: 0,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 100,
        resets_in_secs: 3600,
        pace: { kind: "exhausted" },
        plan_label: "Claude Pro",
        account_label: null,
        source_health: "live_local",
        observed_at_unix_secs: 1_765_000_000,
        observation_id: null,
      },
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) => ({
        ...p,
        state: { status: "unconfigured" as const, hint: "Sign in" },
      })),
    });
    await waitFor(() => {
      const dot = screen.getByTestId("popover-status-dot");
      expect(dot.getAttribute("data-status")).toBe("neutral");
      expect(dot.getAttribute("aria-label")).toBe("No active providers");
      expect(screen.queryByText(/Claude 100%/)).toBeNull();
    });

    // 7. Empty providers array with degraded_count: 1 surfaces degraded status in BOTH header and footer.
    pushSnapshot?.({
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: baseNow,
      active_count: 0,
      degraded_count: 1,
      bottleneck: null,
      providers: [],
    });
    await waitFor(() => {
      const dot = screen.getByTestId("popover-status-dot");
      expect(dot.getAttribute("data-status")).toBe("warning");
      expect(dot.getAttribute("aria-label")).toBe("Provider degraded");
      expect(screen.getByText("1 degraded")).toBeTruthy();
    });

    // 8. Burning-hot-only snapshot uses warning amber color on the footer summary (not muted).
    pushSnapshot?.(
      makeSingleProviderSnap(
        baseNow + 1,
        0.8,
        0.4,
        { kind: "burning_hot", overrun_ratio: 2.0, projected_exhaustion_secs: 1800 },
        [10, 30, 60, 80],
      ),
    );
    await waitFor(() => {
      const footerSpan = screen.getByText("1 active · 1 over pace");
      expect(footerSpan.style.color).toBe("var(--warn)");
    });

    // 9. Multi-degraded combined summaries stay compact (`4 degraded`) and expose full provider list in title and sr-only text.
    const hotPlusFourDegraded = {
      ...makeSingleProviderSnap(
        baseNow + 2,
        0.8,
        0.4,
        { kind: "burning_hot", overrun_ratio: 2.0, projected_exhaustion_secs: 1800 },
        [10, 30, 60, 80],
      ),
      degraded_count: 4,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) => {
        if (p.id === "google_ultra" && p.state.status === "active") {
          return {
            ...p,
            state: {
              ...p.state,
              windows: [
                {
                  ...p.state.windows[0]!,
                  used: 0.8,
                  elapsed: 0.4,
                  resets_in_secs: 3600,
                  observed_at_unix_secs: baseNow + 2,
                  pace: {
                    kind: "burning_hot" as const,
                    overrun_ratio: 2.0,
                    projected_exhaustion_secs: 1800,
                  },
                },
              ],
            },
          };
        }
        return {
          ...p,
          source_health: "parse_error" as const,
          state: { status: "degraded" as const, reason: "timeout" },
        };
      }),
    };
    pushSnapshot?.(hotPlusFourDegraded);
    await waitFor(() => {
      const footerSpan = screen.getByText(/1 active · 1 over pace · 4 degraded/);
      expect(footerSpan.style.color).toBe("var(--warn)");
      expect(footerSpan.getAttribute("aria-label")).toBeNull();
      expect(footerSpan.getAttribute("title")).toBe(
        "1 active · 1 over pace · 4 degraded (Claude, ChatGPT, OpenCode, Grok)",
      );
      expect(footerSpan.textContent).toBe(
        "1 active · 1 over pace · 4 degraded (Claude, ChatGPT, OpenCode, Grok)",
      );
      expect(footerSpan.querySelector(".sr-only")?.textContent).toBe(
        " (Claude, ChatGPT, OpenCode, Grok)",
      );
    });
  });

  test("Settings Menu Bar preview follows native tray_color_mode independently of app color scheme override", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    // Windows host with LIGHT system taskbar (`dark_bar`) while Pace app scheme is forced DARK.
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({
        host_platform: "windows",
        effective_theme: "windows",
        color_scheme: "dark",
        palette: "stone",
        tray_color_mode: "dark_bar",
        revision: 2,
      }),
    );

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Live menu bar preview")).toBeTruthy();
      expect(document.documentElement.dataset.scheme).toBe("dark");
      expect(document.documentElement.dataset.palette).toBe("stone");
    });

    const preview = document.querySelector<HTMLElement>(".pace-menubar-preview");
    const topFill = screen.getByTestId("tray-pill-top");
    const bottomFill = screen.getByTestId("tray-pill-bottom");
    expect(preview?.getAttribute("data-tray-mode")).toBe("dark_bar");
    // Top is burning_hot -> light-taskbar calibrated amber `#9e5c04` (`rgb(158, 92, 4)`), NOT dark `#e5a23c`.
    expect(topFill.style.background).toBe("rgb(158, 92, 4)");
    // Bottom is normal -> light-taskbar dark ink `#1d1d1f` (`rgb(29, 29, 31)`), NOT Stone/dark `currentColor`.
    expect(bottomFill.style.background).toBe("rgb(29, 29, 31)");

    // Appearance tab swatches reflect Stone + Windows tokens and split Auto preview.
    fireEvent.click(screen.getByRole("tab", { name: "Appearance" }));
    await waitFor(() => {
      const autoBox = document.querySelector<HTMLElement>('[data-swatch="auto"]');
      const darkBox = document.querySelector<HTMLElement>('[data-swatch="dark"]');
      expect(autoBox?.style.background).toBe("rgb(250, 249, 246)");
      expect(autoBox?.querySelector(".pace-swatch-auto-dark")).not.toBeNull();
      expect(darkBox?.style.background).toBe("rgb(31, 30, 28)");
    });
  });

  test("follow-the-warning jumps from header warning to exact account/window drawer and preserves selection under refresh", async () => {
    let pushSnapshot: ((snap: typeof bridge.PREVIEW_SNAPSHOT) => void) | undefined;
    let pushFocus: ((target: bridge.FocusWarningTarget) => void) | undefined;
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (cb) => {
      pushSnapshot = cb;
      return () => {};
    });
    vi.spyOn(bridge, "subscribeFocusWarning").mockImplementation(async (cb) => {
      pushFocus = cb;
      return () => {};
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);

    render(() => <App />);
    const warningBtn = await screen.findByRole("button", {
      name: "Follow Claude 5h 72%, resets 3h 00m warning",
    });
    fireEvent.click(warningBtn);

    // Account, observed reading, source, Copy ref, and highlighted 5h window appear in-place.
    await waitFor(() => {
      const claudeSection = document.querySelector<HTMLElement>(
        '[data-provider-section="claude_pro"]',
      );
      expect(claudeSection).not.toBeNull();
      const highlighted = claudeSection?.querySelector('[data-highlighted="true"]');
      expect(highlighted?.textContent).toContain("5h");
      expect(screen.getByText("Personal")).toBeTruthy();
      expect(screen.getByText(/72% · observed/)).toBeTruthy();
      expect(
        screen.getByRole("button", { name: "Copy Claude observation reference" }),
      ).toBeTruthy();
    });

    // Scrub earlier reset point in Claude's allowance history.
    const slider = screen.getByRole("slider", { name: "Scrub Claude allowance history" });
    fireEvent.input(slider, { target: { value: "4" } });
    await waitFor(() => {
      expect(screen.getByText(/6% · Reset/)).toBeTruthy();
    });

    // Background refresh shifts bottleneck to Google Ultra and updates Claude's samples.
    const refreshed: typeof bridge.PREVIEW_SNAPSHOT = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: 1_765_000_060,
      bottleneck: {
        provider_id: "google_ultra",
        provider_short: "Gemini",
        pool_label: "Gemini",
        window_kind: "rolling_5h",
        used_percent: 96,
        resets_in_secs: 3_600,
        pace: { kind: "burning_hot", overrun_ratio: 2.5, projected_exhaustion_secs: 600 },
        plan_label: "Google AI Ultra",
        account_label: null,
        source_health: "live_local",
        observed_at_unix_secs: 1_765_000_060,
        observation_id: "obs-gem96new0002",
      },
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) =>
        p.id === "claude_pro" && p.state.status === "active"
          ? {
              ...p,
              state: {
                ...p.state,
                sparkline: [8, 12, 16, 22, 29, 35, 42, 48, 54, 61, 67, 74],
                allowance_history: (p.state.allowance_history ?? []).map((pt, idx, arr) =>
                  idx === arr.length - 1 ? { ...pt, used_percent: 74 } : pt,
                ),
              },
            }
          : p.id === "google_ultra" && p.state.status === "active"
            ? {
                ...p,
                state: {
                  ...p.state,
                  windows: [
                    {
                      ...p.state.windows[0]!,
                      used: 0.96,
                      elapsed: 0.4,
                      resets_in_secs: 3_600,
                      pace: {
                        kind: "burning_hot",
                        overrun_ratio: 2.5,
                        projected_exhaustion_secs: 600,
                      },
                    },
                  ],
                },
              }
            : p,
      ),
    };
    pushSnapshot?.(refreshed);

    // Claude's drawer, highlighted 5h window, retained Copy ref, and scrubbed sample MUST stay anchored!
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: "Follow Gemini 5h·Gemini 96%, resets 1h 00m warning" }),
      ).toBeTruthy();
      expect(screen.getByText(/6% · Reset/)).toBeTruthy();
      const claudeSection = document.querySelector<HTMLElement>(
        '[data-provider-section="claude_pro"]',
      );
      expect(claudeSection?.querySelector('[data-highlighted="true"]')?.textContent).toContain(
        "5h",
      );
      expect(
        screen.getByRole("button", { name: "Copy Claude observation reference" }),
      ).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Copy Claude observation reference" }));
    await waitFor(() => {
      expect(writeText).toHaveBeenCalledWith("obs-claude5h0001");
    });

    // Changing Claude's account scope from Personal to Work must NOT keep Personal's observation ref.
    pushSnapshot?.({
      ...refreshed,
      captured_at_unix_secs: 1_765_000_120,
      providers: refreshed.providers.map((p) =>
        p.id === "claude_pro" ? { ...p, account_label: "Work" } : p,
      ),
    });
    const workTrace = await screen.findByRole("button", { name: "Show Claude trace" });
    fireEvent.click(workTrace);
    await waitFor(() => {
      const claudeSection = document.querySelector<HTMLElement>(
        '[data-provider-section="claude_pro"]',
      );
      expect(claudeSection?.textContent).toContain("Work");
      expect(claudeSection?.querySelector('[data-highlighted="true"]')).toBeNull();
      expect(
        screen.queryByRole("button", { name: "Copy Claude observation reference" }),
      ).toBeNull();
    });

    // Clicking / receiving pace://focus-warning switches focus to the new warning.
    pushFocus?.({
      provider_id: "google_ultra",
      account_label: null,
      window_kind: "rolling_5h",
      pool_label: "Gemini",
      observation_id: "obs-gem96new0002",
      used_percent: 96,
      used_ppm: 960_000,
      observed_at_unix_secs: 1_765_000_060,
      resets_at_unix_secs: 1_765_003_660,
      resets_in_secs: 3_600,
      pace_kind: "burning_hot",
    });
    await waitFor(() => {
      const gemSection = document.querySelector<HTMLElement>(
        '[data-provider-section="google_ultra"]',
      );
      expect(gemSection?.querySelector('[data-highlighted="true"]')?.textContent).toContain(
        "Gemini",
      );
      expect(screen.getByText("Account unknown")).toBeTruthy();
    });
  });

  test("duplicate burning_hot windows highlight earliest projected exhaustion matching Rust ranking", async () => {
    const dupSnapshot: typeof bridge.PREVIEW_SNAPSHOT = {
      schema_version: 2,
      captured_at_unix_secs: 1_765_000_000,
      active_count: 1,
      degraded_count: 0,
      total_providers: 1,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 70,
        resets_in_secs: 16_200,
        pace: { kind: "burning_hot", overrun_ratio: 7, projected_exhaustion_secs: 771 },
        plan_label: "Claude Pro",
        account_label: "Personal",
        source_health: "live_local",
        observed_at_unix_secs: 1_765_000_000,
        observation_id: "obs-eta771000001",
      },
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude Pro",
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
                used: 0.8,
                elapsed: 0.6,
                window_secs: 18_000,
                resets_in_secs: 7_200,
                pace: {
                  kind: "burning_hot",
                  overrun_ratio: 1.33,
                  projected_exhaustion_secs: 2_700,
                },
                observed_at_unix_secs: 1_765_000_000,
                cost_usd: null,
                budget_usd: null,
              },
              {
                kind: "rolling_5h",
                pool_label: null,
                used: 0.7,
                elapsed: 0.1,
                window_secs: 18_000,
                resets_in_secs: 16_200,
                pace: { kind: "burning_hot", overrun_ratio: 7, projected_exhaustion_secs: 771 },
                observed_at_unix_secs: 1_765_000_000,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
        },
      ],
    };
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(dupSnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);

    render(() => <App />);
    const warningBtn = await screen.findByRole("button", {
      name: "Follow Claude 5h 70%, resets 4h 30m warning",
    });
    fireEvent.click(warningBtn);

    await waitFor(() => {
      const highlighted = document.querySelector<HTMLElement>(
        '[data-provider-section="claude_pro"] [data-highlighted="true"]',
      );
      expect(highlighted?.textContent).toContain("70%");
      expect(screen.getByText(/70% · observed/)).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Copy Claude Pro observation reference" }));
    await waitFor(() => {
      expect(writeText).toHaveBeenCalledWith("obs-eta771000001");
    });
  });

  test("copy ref drops on replaced exhausted lockout and activity readout follows appended latest sample", async () => {
    let pushSnapshot: ((snap: typeof bridge.PREVIEW_SNAPSHOT) => void) | undefined;
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (cb) => {
      pushSnapshot = cb;
      return () => {};
    });
    const initial: typeof bridge.PREVIEW_SNAPSHOT = {
      schema_version: 2,
      captured_at_unix_secs: 1_765_000_000,
      active_count: 1,
      degraded_count: 0,
      total_providers: 1,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 100,
        resets_in_secs: 14_400,
        pace: { kind: "exhausted" },
        plan_label: "Claude Pro",
        account_label: "Personal",
        source_health: "live_local",
        observed_at_unix_secs: 1_765_000_000,
        observation_id: "obs-long14400001",
      },
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude Pro",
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
                used: 1,
                elapsed: 0.2,
                window_secs: 18_000,
                resets_in_secs: 14_400,
                pace: { kind: "exhausted" },
                observed_at_unix_secs: 1_765_000_000,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [10, 40, 80],
            top_attribution: null,
          },
        },
      ],
    };
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(initial);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);

    render(() => <App />);
    const warningBtn = await screen.findByRole("button", {
      name: "Follow Claude 5h 100%, resets 4h 00m warning",
    });
    fireEvent.click(warningBtn);
    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: "Copy Claude Pro observation reference" }),
      ).toBeTruthy();
      expect(screen.getByText("Latest · 80% of peak")).toBeTruthy();
    });

    // Scrub earlier then back to latest so followingLatest is explicitly re-armed.
    const slider = screen.getByRole("slider", { name: "Scrub Claude Pro activity history" });
    fireEvent.input(slider, { target: { value: "0" } });
    fireEvent.input(slider, { target: { value: "2" } });
    await waitFor(() => {
      expect(screen.getByText("Latest · 80% of peak")).toBeTruthy();
    });

    // Replace the exhausted lockout with a different reset (1h) while keeping kind/pool/used/obs_ts identical,
    // and append a new sparkline sample (95). Copy ref must drop the old ID and readout must show 95%.
    pushSnapshot?.({
      ...initial,
      bottleneck: {
        ...initial.bottleneck!,
        resets_in_secs: 3_600,
        observation_id: null,
      },
      providers: initial.providers.map((p) =>
        p.state.status === "active"
          ? {
              ...p,
              state: {
                ...p.state,
                windows: [{ ...p.state.windows[0]!, resets_in_secs: 3_600 }],
                sparkline: [10, 40, 80, 95],
              },
            }
          : p,
      ),
    });

    await waitFor(() => {
      expect(
        screen.queryByRole("button", { name: "Copy Claude Pro observation reference" }),
      ).toBeNull();
      expect(screen.getByText("Latest · 95% of peak")).toBeTruthy();
    });
  });

  test("stale focus event cannot copy old ID onto replacement reading and flat refresh resets readout", async () => {
    let pushSnapshot: ((snap: typeof bridge.PREVIEW_SNAPSHOT) => void) | undefined;
    let pushFocus: ((target: bridge.FocusWarningTarget) => void) | undefined;
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (cb) => {
      pushSnapshot = cb;
      return () => {};
    });
    vi.spyOn(bridge, "subscribeFocusWarning").mockImplementation(async (cb) => {
      pushFocus = cb;
      return () => {};
    });
    const currentSnap: typeof bridge.PREVIEW_SNAPSHOT = {
      schema_version: 2,
      captured_at_unix_secs: 1_765_000_120,
      active_count: 1,
      degraded_count: 0,
      total_providers: 1,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 82,
        resets_in_secs: 9_000,
        resets_at_unix_secs: 1_765_009_120,
        pace: { kind: "burning_hot", overrun_ratio: 1.6, projected_exhaustion_secs: 1_500 },
        plan_label: "Claude Pro",
        account_label: "Personal",
        source_health: "live_local",
        observed_at_unix_secs: 1_765_000_120,
        used_ppm: 824_000,
        observation_id: "obs-111111111111",
      },
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude Pro",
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
                used: 0.824,
                elapsed: 0.5,
                window_secs: 18_000,
                resets_in_secs: 9_000,
                resets_at_unix_secs: 1_765_009_120,
                pace: {
                  kind: "burning_hot",
                  overrun_ratio: 1.6,
                  projected_exhaustion_secs: 1_500,
                },
                observed_at_unix_secs: 1_765_000_120,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [10, 40, 82],
            top_attribution: null,
          },
        },
      ],
    };
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(currentSnap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);

    render(() => <App />);
    await screen.findByRole("button", { name: "Follow Claude 5h 82%, resets 2h 30m warning" });

    // Deliver a stale focus event at 82.0% (820_000 ppm) sharing the same rounded %, timestamp,
    // reset anchor, and pace kind as the live 82.4% (824_000 ppm) observation.
    pushFocus?.({
      provider_id: "claude_pro",
      account_label: "Personal",
      window_kind: "rolling_5h",
      pool_label: null,
      observation_id: "obs-222222222222",
      used_percent: 82,
      used_ppm: 820_000,
      observed_at_unix_secs: 1_765_000_120,
      resets_at_unix_secs: 1_765_009_120,
      resets_in_secs: 9_000,
      pace_kind: "burning_hot",
    });

    await waitFor(() => {
      expect(screen.getByText(/82% · observed/)).toBeTruthy();
      expect(
        screen.getByRole("button", { name: "Copy Claude Pro observation reference" }),
      ).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Copy Claude Pro observation reference" }));
    await waitFor(() => {
      expect(writeText).toHaveBeenCalledWith("obs-111111111111");
    });

    // Even once the global bottleneck shifts elsewhere, the stale 82.0% focus event must not attach to 82.4%.
    pushSnapshot?.({
      ...currentSnap,
      bottleneck: null,
    });
    await waitFor(() => {
      expect(
        screen.queryByRole("button", { name: "Copy Claude Pro observation reference" }),
      ).toBeNull();
    });
    pushSnapshot?.(currentSnap);

    // Scrub earlier, refresh to a flat series (unmounts BurnScrubber), then restore varying samples.
    const slider = screen.getByRole("slider", { name: "Scrub Claude Pro activity history" });
    fireEvent.input(slider, { target: { value: "0" } });
    await waitFor(() => {
      expect(screen.getByText("Bucket 1/3 · 10% of peak")).toBeTruthy();
    });
    pushSnapshot?.({
      ...currentSnap,
      providers: currentSnap.providers.map((p) =>
        p.state.status === "active" ? { ...p, state: { ...p.state, sparkline: [50, 50, 50] } } : p,
      ),
    });
    await waitFor(() => {
      expect(
        screen.queryByRole("slider", { name: "Scrub Claude Pro activity history" }),
      ).toBeNull();
    });
    pushSnapshot?.({
      ...currentSnap,
      providers: currentSnap.providers.map((p) =>
        p.state.status === "active" ? { ...p, state: { ...p.state, sparkline: [12, 48, 88] } } : p,
      ),
    });
    await waitFor(() => {
      expect(screen.getByText("Latest · 88% of peak")).toBeTruthy();
    });

    // Healthy on-pace header button must announce "allowance", not "warning".
    pushSnapshot?.({
      ...currentSnap,
      bottleneck: {
        ...currentSnap.bottleneck!,
        used_percent: 25,
        used_ppm: 250_000,
        pace: { kind: "on_pace", headroom: 0.25 },
      },
      providers: currentSnap.providers.map((p) =>
        p.state.status === "active"
          ? {
              ...p,
              state: {
                ...p.state,
                windows: [
                  {
                    ...p.state.windows[0]!,
                    used: 0.25,
                    pace: { kind: "on_pace", headroom: 0.25 },
                  },
                ],
              },
            }
          : p,
      ),
    });
    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: "Follow Claude 5h 25%, resets 2h 30m allowance" }),
      ).toBeTruthy();
    });
  });

  test("duplicate windows keep exact anchor highlight after sibling becomes more urgent and keyboard handoff moves focus once", async () => {
    let pushSnapshot: ((snap: typeof bridge.PREVIEW_SNAPSHOT) => void) | undefined;
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (cb) => {
      pushSnapshot = cb;
      return () => {};
    });
    const baseTs = 1_765_000_120;
    const winA = {
      kind: "rolling_5h" as const,
      pool_label: null,
      used: 0.82,
      elapsed: 0.45,
      window_secs: 18_000,
      resets_in_secs: 9_000,
      resets_at_unix_secs: baseTs + 9_000,
      pace: {
        kind: "burning_hot" as const,
        overrun_ratio: 1.8,
        projected_exhaustion_secs: 1_200,
      },
      observed_at_unix_secs: baseTs,
      cost_usd: null,
      budget_usd: null,
    };
    const winB = {
      kind: "rolling_5h" as const,
      pool_label: null,
      used: 0.7,
      elapsed: 0.45,
      window_secs: 18_000,
      resets_in_secs: 6_000,
      resets_at_unix_secs: baseTs + 6_000,
      pace: {
        kind: "burning_hot" as const,
        overrun_ratio: 1.5,
        projected_exhaustion_secs: 2_000,
      },
      observed_at_unix_secs: baseTs,
      cost_usd: null,
      budget_usd: null,
    };
    const initialSnap: typeof bridge.PREVIEW_SNAPSHOT = {
      schema_version: 2,
      captured_at_unix_secs: baseTs,
      active_count: 1,
      degraded_count: 0,
      total_providers: 1,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 82,
        used_ppm: 820_000,
        resets_in_secs: 9_000,
        resets_at_unix_secs: baseTs + 9_000,
        pace: {
          kind: "burning_hot",
          overrun_ratio: 1.8,
          projected_exhaustion_secs: 1_200,
        },
        plan_label: "Claude Pro",
        account_label: "Personal",
        source_health: "live_local",
        observed_at_unix_secs: baseTs,
        observation_id: "obs-aaaaaaaaaaaa",
      },
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude Pro",
          short_code: "Claude",
          account_label: "Personal",
          source_health: "live_local",
          detected_path: "~/.claude",
          state: {
            status: "active",
            plan_label: "Claude Pro",
            windows: [winA, winB],
            sparkline: [10, 40, 82],
            top_attribution: null,
          },
        },
      ],
    };
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(initialSnap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);

    render(() => <App />);
    const warningBtn = await screen.findByRole("button", {
      name: "Follow Claude 5h 82%, resets 2h 30m warning",
    });
    warningBtn.focus();
    fireEvent.keyDown(warningBtn, { key: "Enter" });
    fireEvent.click(warningBtn);

    // Keyboard handoff moves focus to the target provider disclosure button.
    await waitFor(() => {
      const disclosure = document.querySelector<HTMLButtonElement>(
        '[data-provider-disclosure="claude_pro"]',
      );
      expect(disclosure).not.toBeNull();
      expect(disclosure?.getAttribute("aria-expanded")).toBe("true");
      expect(document.activeElement).toBe(disclosure);
    });

    const copyBtn = screen.getByRole("button", { name: "Copy Claude Pro observation reference" });
    copyBtn.focus();
    expect(document.activeElement).toBe(copyBtn);

    // Refresh makes sibling duplicate window B exhausted (more urgent), while window A stays intact.
    pushSnapshot?.({
      ...initialSnap,
      captured_at_unix_secs: baseTs + 30,
      bottleneck: {
        ...initialSnap.bottleneck!,
        used_percent: 100,
        used_ppm: 1_000_000,
        resets_in_secs: 5_970,
        resets_at_unix_secs: baseTs + 6_000,
        pace: { kind: "exhausted" },
        observation_id: "obs-bbbbbbbbbbbb",
      },
      providers: [
        {
          ...initialSnap.providers[0]!,
          state: {
            status: "active",
            plan_label: "Claude Pro",
            windows: [
              winA,
              {
                ...winB,
                used: 1.0,
                resets_in_secs: 5_970,
                pace: { kind: "exhausted" },
              },
            ],
            sparkline: [10, 40, 82],
            top_attribution: null,
          },
        },
      ],
    });

    await waitFor(() => {
      const highlighted = document.querySelectorAll('[data-highlighted="true"]');
      expect(highlighted).toHaveLength(1);
      expect(highlighted[0]?.textContent).toContain("82%");
      expect(screen.getByText(/82% · observed/)).toBeTruthy();
      expect(document.activeElement).toBe(copyBtn);
    });
    fireEvent.click(copyBtn);
    await waitFor(() => {
      expect(writeText).toHaveBeenCalledWith("obs-aaaaaaaaaaaa");
    });

    // Cached pace transition (window A turns on_pace while keeping exact usage/observed_at/resets_at)
    // must keep window A highlighted instead of redirecting to burning_hot sibling B.
    pushSnapshot?.({
      ...initialSnap,
      captured_at_unix_secs: baseTs + 60,
      bottleneck: {
        ...initialSnap.bottleneck!,
        used_percent: 70,
        used_ppm: 700_000,
        resets_in_secs: 5_940,
        resets_at_unix_secs: baseTs + 6_000,
        pace: { kind: "burning_hot", overrun_ratio: 1.4, projected_exhaustion_secs: 2_500 },
        observation_id: "obs-bbbbbbbbbbbb",
      },
      providers: [
        {
          ...initialSnap.providers[0]!,
          state: {
            status: "active",
            plan_label: "Claude Pro",
            windows: [
              {
                ...winA,
                elapsed: 0.85,
                resets_in_secs: 8_940,
                pace: { kind: "on_pace", headroom: 0.03 },
              },
              {
                ...winB,
                resets_in_secs: 5_940,
              },
            ],
            sparkline: [10, 40, 82],
            top_attribution: null,
          },
        },
      ],
    });

    await waitFor(() => {
      const highlighted = document.querySelectorAll('[data-highlighted="true"]');
      expect(highlighted).toHaveLength(1);
      expect(highlighted[0]?.textContent).toContain("82%");
      expect(screen.getByText(/82% · observed/)).toBeTruthy();
    });
    writeText.mockClear();
    fireEvent.click(copyBtn);
    await waitFor(() => {
      expect(writeText).toHaveBeenCalledWith("obs-aaaaaaaaaaaa");
    });
  });

  test("duplicate windows differing only in window_secs highlight and copy the burning-hot duration window", async () => {
    let pushSnapshot: ((snap: typeof bridge.PREVIEW_SNAPSHOT) => void) | undefined;
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (cb) => {
      pushSnapshot = cb;
      return () => {};
    });
    const baseTs = 1_765_000_200;
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
    const longOnPace = {
      kind: "rolling_5h" as const,
      pool_label: null,
      used: 0.7,
      elapsed: 0.9,
      window_secs: 18_000,
      resets_in_secs: 1_800,
      resets_at_unix_secs: baseTs + 1_800,
      pace: { kind: "on_pace" as const, headroom: 0.2 },
      observed_at_unix_secs: baseTs,
      cost_usd: null,
      budget_usd: null,
    };
    const shortHot = {
      kind: "rolling_5h" as const,
      pool_label: null,
      used: 0.7,
      elapsed: 0.5,
      window_secs: 3_600,
      resets_in_secs: 1_800,
      resets_at_unix_secs: baseTs + 1_800,
      pace: {
        kind: "burning_hot" as const,
        overrun_ratio: 1.4,
        projected_exhaustion_secs: 1_542,
      },
      observed_at_unix_secs: baseTs,
      cost_usd: null,
      budget_usd: null,
    };
    const snap: typeof bridge.PREVIEW_SNAPSHOT = {
      schema_version: 2,
      captured_at_unix_secs: baseTs,
      active_count: 1,
      degraded_count: 0,
      total_providers: 1,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 70,
        used_ppm: 700_000,
        window_secs: 3_600,
        resets_in_secs: 1_800,
        resets_at_unix_secs: baseTs + 1_800,
        pace: shortHot.pace,
        plan_label: "Claude Pro",
        account_label: "Personal",
        source_health: "live_local",
        observed_at_unix_secs: baseTs,
        observation_id: "obs-short1h00001",
      },
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude Pro",
          short_code: "Claude",
          account_label: "Personal",
          source_health: "live_local",
          detected_path: "~/.claude",
          state: {
            status: "active",
            plan_label: "Claude Pro",
            windows: [longOnPace, shortHot],
            sparkline: [10, 40, 70],
            top_attribution: null,
          },
        },
      ],
    };
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(snap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);

    render(() => <App />);
    const warningBtn = await screen.findByRole("button", {
      name: "Follow Claude 1h 70%, resets 30m warning",
    });
    fireEvent.click(warningBtn);

    await waitFor(() => {
      const highlighted = document.querySelectorAll('[data-highlighted="true"]');
      expect(highlighted).toHaveLength(1);
      expect(highlighted[0]?.textContent).toContain("1h");
      expect(highlighted[0]?.textContent).toContain("out in");
      expect(screen.getByText("5h")).toBeTruthy();
      expect(
        screen.getByRole("button", { name: "Copy Claude Pro observation reference" }),
      ).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Copy Claude Pro observation reference" }));
    await waitFor(() => {
      expect(writeText).toHaveBeenCalledWith("obs-short1h00001");
    });

    // Removing the 3,600s window while keeping the 18,000s sibling clears highlight and Copy ref.
    pushSnapshot?.({
      ...snap,
      captured_at_unix_secs: baseTs + 30,
      bottleneck: null,
      providers: [
        {
          ...snap.providers[0]!,
          state: {
            status: "active",
            plan_label: "Claude Pro",
            windows: [longOnPace],
            sparkline: [10, 40, 70],
            top_attribution: null,
          },
        },
      ],
    });
    await waitFor(() => {
      expect(document.querySelectorAll('[data-highlighted="true"]')).toHaveLength(0);
      expect(
        screen.queryByRole("button", { name: "Copy Claude Pro observation reference" }),
      ).toBeNull();
    });
  });

  test("clamped auto-resize whose native resize event fires after IPC resolve preserves auto-sizing", async () => {
    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    let resolveInitial: ((snap: typeof bridge.PREVIEW_SNAPSHOT) => void) | undefined;
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveInitial = resolve;
        }),
    );
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({ host_platform: "macos", effective_theme: "macos", revision: 1 }),
    );
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverAutoHeight").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverManualResize").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: true, seq: 1 });

    let currentHeight = 720;
    Object.defineProperty(window, "innerHeight", {
      get: () => currentHeight,
      configurable: true,
    });
    const origRect = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.tagName === "HEADER") {
        return {
          ...origRect.call(this),
          top: 0,
          bottom: 40,
          height: 40,
        };
      }
      if (this.parentElement?.classList.contains("overflow-y-auto")) {
        return {
          ...origRect.call(this),
          top: 40,
          bottom: 420,
          height: 380,
        };
      }
      if (this.parentElement?.tagName === "MAIN") {
        return {
          ...origRect.call(this),
          top: 40,
          bottom: 160,
          height: 120,
        };
      }
      return origRect.call(this);
    });
    // Simulate a native clamped resize where window.innerHeight updates before the IPC
    // promise settles, while the browser dispatches the corresponding `resize` event afterward.
    const resizeSpy = vi.spyOn(bridge, "resizePopoverWindow").mockImplementation(async (height) => {
      const clamped = Math.max(220, Math.min(540, Math.round(height)));
      currentHeight = clamped;
      return clamped;
    });

    render(() => <App />);
    await waitFor(() => {
      expect(resizeSpy).toHaveBeenCalledTimes(1);
    });
    // Allow .then/.finally on the first resizePopoverWindow promise to settle before
    // the browser delivers the next-frame `resize` event for the clamped 220px height.
    await Promise.resolve();
    await Promise.resolve();
    window.dispatchEvent(new Event("resize"));

    // Resolve snapshot with taller content; auto-sizing must still grow back past 220px.
    resolveInitial?.(bridge.PREVIEW_SNAPSHOT);
    await waitFor(() => {
      expect(resizeSpy).toHaveBeenCalledTimes(2);
    });
    expect(resizeSpy.mock.calls[1]?.[0]).toBeGreaterThanOrEqual(360);
  });

  test("pending tray warning before first snapshot takes precedence over initial single-tab layout", async () => {
    let resolveInitialSnapshot!: (snap: typeof bridge.PREVIEW_SNAPSHOT) => void;
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockReturnValueOnce(
      new Promise((resolve) => {
        resolveInitialSnapshot = resolve;
      }),
    );
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({ default_layout: "single" }),
    );
    let pushFocusWarning: ((target: bridge.FocusWarningTarget) => void) | undefined;
    vi.spyOn(bridge, "subscribeFocusWarning").mockImplementation(async (handler) => {
      pushFocusWarning = handler;
      return () => {};
    });

    render(() => <App />);
    await waitFor(() => {
      expect(pushFocusWarning).toBeDefined();
    });

    pushFocusWarning?.({
      provider_id: "google_ultra",
      account_label: null,
      window_kind: "rolling_5h",
      pool_label: "Gemini",
      observation_id: "obs-google-1",
      used_percent: 34,
      used_ppm: 340_000,
      window_secs: 18_000,
      observed_at_unix_secs: 1_765_000_000,
      resets_at_unix_secs: null,
      resets_in_secs: 7_200,
      pace_kind: "on_pace",
    });

    resolveInitialSnapshot(bridge.PREVIEW_SNAPSHOT);
    await waitFor(() => {
      expect(screen.getByText("Google AI")).toBeTruthy();
      expect(screen.queryByText("Claude Pro")).toBeNull();
      expect(screen.getByRole("button", { name: "Hide Google AI trace" })).toBeTruthy();
    });
    const disclosure = document.querySelector<HTMLButtonElement>(
      '[data-provider-disclosure="google_ultra"]',
    );
    expect(document.activeElement).toBe(disclosure);
  });

  test("delayed single-tab appearance load preserves already-focused tray warning and keyboard focus", async () => {
    let resolveAppearance!: (appearance: bridge.UiAppearance) => void;
    vi.spyOn(bridge, "fetchUiAppearance").mockReturnValueOnce(
      new Promise((resolve) => {
        resolveAppearance = resolve;
      }),
    );
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    let pushFocusWarning: ((target: bridge.FocusWarningTarget) => void) | undefined;
    vi.spyOn(bridge, "subscribeFocusWarning").mockImplementation(async (handler) => {
      pushFocusWarning = handler;
      return () => {};
    });

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Google AI")).toBeTruthy();
      expect(pushFocusWarning).toBeDefined();
    });

    pushFocusWarning?.({
      provider_id: "google_ultra",
      account_label: null,
      window_kind: "rolling_5h",
      pool_label: "Gemini",
      observation_id: "obs-google-late-pref",
      used_percent: 34,
      used_ppm: 340_000,
      window_secs: 18_000,
      observed_at_unix_secs: 1_765_000_000,
      resets_at_unix_secs: null,
      resets_in_secs: 7_200,
      pace_kind: "on_pace",
    });

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Hide Google AI trace" })).toBeTruthy();
    });
    const disclosureBefore = document.querySelector<HTMLButtonElement>(
      '[data-provider-disclosure="google_ultra"]',
    );
    expect(document.activeElement).toBe(disclosureBefore);

    resolveAppearance(makeAppearance({ default_layout: "single", revision: 2 }));
    await waitFor(() => {
      expect(screen.queryByText("Claude Pro")).toBeNull();
    });
    expect(screen.getByText("Google AI")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Hide Google AI trace" })).toBeTruthy();
    expect(document.activeElement).toBe(disclosureBefore);
  });

  test("queued setup-updated refresh with identical post-action connector state preserves setupMessage", async () => {
    const emptySnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 0,
      degraded_count: 0,
      bottleneck: null,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) => ({
        ...p,
        source_health: "missing" as const,
        detected_path: null,
        state: { status: "unconfigured" as const, hint: "Not configured" },
      })),
    };
    const initialSetup: bridge.SetupStatus = { ...bridge.PREVIEW_SETUP_STATUS };
    const connectedSetup: bridge.SetupStatus = {
      ...initialSetup,
      web_connectors: initialSetup.web_connectors.map((c) =>
        c.provider === "open_code_go"
          ? {
              ...c,
              state: { kind: "connected" as const, last_sync_unix: 1_765_000_000, note: null },
            }
          : c,
      ),
    };

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(emptySnapshot);
    let resolveQueuedSetup!: (status: bridge.SetupStatus) => void;
    const fetchSetupSpy = vi
      .spyOn(bridge, "fetchSetupStatus")
      .mockResolvedValueOnce(initialSetup)
      .mockImplementationOnce(
        () =>
          new Promise<bridge.SetupStatus>((resolve) => {
            resolveQueuedSetup = resolve;
          }),
      );
    let pushSetupUpdated: (() => void) | undefined;
    vi.spyOn(bridge, "subscribeSetupUpdated").mockImplementation(async (handler) => {
      pushSetupUpdated = handler;
      return () => {};
    });

    let resolveConnect!: (res: bridge.SetupActionResult) => void;
    vi.spyOn(bridge, "connectWebProvider").mockReturnValueOnce(
      new Promise<bridge.SetupActionResult>((resolve) => {
        resolveConnect = resolve;
      }),
    );

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Sign in to OpenCode" })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Sign in to OpenCode" }));
    pushSetupUpdated?.();
    resolveConnect({
      ok: true,
      message: "Connected OpenCode Go",
      status: connectedSetup,
    });

    await waitFor(() => {
      expect(fetchSetupSpy).toHaveBeenCalledTimes(2);
    });
    resolveQueuedSetup(connectedSetup);
    await Promise.resolve();
    await Promise.resolve();
    flush();
    expect(screen.getByText("Connected OpenCode Go")).toBeTruthy();
  });

  test("Appearance live preview preserves scrubbed bucket across live refreshes and clamps on trace shrink", async () => {
    let pushSnapshot: ((snap: typeof bridge.PREVIEW_SNAPSHOT) => void) | undefined;
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (handler) => {
      pushSnapshot = handler;
      return () => {};
    });
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance());

    // Legacy `tab=motion` deep link routes cleanly to Appearance where the live preview lives.
    window.history.replaceState({}, "", "/?window=settings&tab=motion");
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Appearance", level: 1 })).toBeTruthy();
      expect(pushSnapshot).toBeDefined();
    });

    const slider = screen.getByRole("slider", {
      name: "Appearance preview trace",
    }) as HTMLInputElement;
    expect(slider.value).toBe("11");

    // Scrub to bucket 4/12 (index 3).
    fireEvent.input(slider, { target: { value: "3" } });
    flush();
    expect(slider.value).toBe("3");
    expect(screen.getByText("Bucket 4/12 · 22% of peak")).toBeTruthy();
    expect(slider.getAttribute("aria-valuetext")).toBe("Bucket 4 of 12, 22% of peak");

    // Live snapshot refresh updating samples must preserve scrubbed bucket without desyncing readout.
    const updated = structuredClone(bridge.PREVIEW_SNAPSHOT);
    updated.captured_at_unix_secs += 5;
    const claude = updated.providers[0];
    if (claude && claude.state.status === "active") {
      claude.state.sparkline[11] = 75;
    }
    pushSnapshot?.(updated);
    flush();

    expect(slider.value).toBe("3");
    expect(screen.getByText("Bucket 4/12 · 22% of peak")).toBeTruthy();
    expect(slider.getAttribute("aria-valuetext")).toBe("Bucket 4 of 12, 22% of peak");

    // Scrubbing to index 7, shrinking the trace to length 4, then growing to length 10
    // must persist the clamped bucket 3 instead of jumping back to 7.
    fireEvent.input(slider, { target: { value: "7" } });
    flush();
    expect(slider.value).toBe("7");

    const shrunk = structuredClone(updated);
    shrunk.captured_at_unix_secs += 5;
    if (shrunk.providers[0]?.state.status === "active") {
      shrunk.providers[0].state.sparkline = shrunk.providers[0].state.sparkline.slice(0, 4);
    }
    pushSnapshot?.(shrunk);
    flush();
    expect(slider.value).toBe("3");

    const regrown = structuredClone(shrunk);
    regrown.captured_at_unix_secs += 5;
    if (regrown.providers[0]?.state.status === "active") {
      regrown.providers[0].state.sparkline =
        bridge.PREVIEW_SNAPSHOT.providers[0]?.state.status === "active"
          ? bridge.PREVIEW_SNAPSHOT.providers[0].state.sparkline.slice(0, 10)
          : [8, 12, 16, 22, 29, 35, 42, 48, 54, 61];
    }
    pushSnapshot?.(regrown);
    flush();
    expect(slider.value).toBe("3");
    expect(screen.getByText("Bucket 4/10 · 22% of peak")).toBeTruthy();
    expect(slider.getAttribute("aria-valuetext")).toBe("Bucket 4 of 10, 22% of peak");
  });

  test("surfaces stale web NeedsAttention and AuthExpired actions without cluttering fresh live providers", async () => {
    const nowSecs = Math.floor(Date.now() / 1000);
    const staleObs = nowSecs - 7_200;
    const baseClaude = bridge.PREVIEW_SNAPSHOT.providers[0];
    const baseGemini = bridge.PREVIEW_SNAPSHOT.providers[1];
    if (
      !baseClaude ||
      baseClaude.state.status !== "active" ||
      !baseGemini ||
      baseGemini.state.status !== "active"
    ) {
      throw new Error("Expected active preview providers");
    }
    const claudeWeekly = baseClaude.state.windows[1];
    if (!claudeWeekly) {
      throw new Error("Expected Claude weekly window");
    }

    const freshSnapshot: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: nowSecs,
      active_count: 1,
      degraded_count: 0,
      bottleneck: null,
      providers: [
        {
          ...baseGemini,
          source_health: "live_local",
          last_attempt: null,
          state: {
            ...baseGemini.state,
            windows: baseGemini.state.windows.map((w) => ({
              ...w,
              observed_at_unix_secs: nowSecs - 10,
            })),
          },
        },
      ],
    };

    const connectSpy = vi.spyOn(bridge, "connectWebProvider").mockResolvedValue({
      ok: true,
      message: "Reconnecting Claude",
      status: bridge.PREVIEW_SETUP_STATUS,
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(freshSnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue({
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors.map((c) =>
        c.provider === "claude_pro"
          ? {
              ...c,
              state: {
                kind: "needs_attention",
                reason: "Session expired — sign in again",
              },
            }
          : c,
      ),
    });

    const { unmount } = render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Google AI")).toBeTruthy();
    });
    expect(screen.getByTestId("popover-status-dot").getAttribute("data-status")).toBe("healthy");
    expect(document.querySelector('[data-provider-freshness-warn="google_ultra"]')).toBeNull();
    unmount();

    const staleAndAuthSnapshot: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: nowSecs,
      active_count: 2,
      degraded_count: 0,
      bottleneck: null,
      providers: [
        {
          ...baseClaude,
          source_health: "web_session",
          last_attempt: {
            kind: "needs_attention",
            attempted_at_unix_secs: nowSecs - 120,
            detail: "Session expired — sign in again",
            retry_after_unix_secs: null,
          },
          state: {
            ...baseClaude.state,
            windows: [
              {
                ...claudeWeekly,
                observed_at_unix_secs: staleObs,
              },
            ],
          },
        },
        {
          ...baseGemini,
          source_health: "snapshot_cache",
          last_attempt: {
            kind: "auth_expired",
            attempted_at_unix_secs: nowSecs - 60,
            detail: "OAuth token expired — sign in again",
            retry_after_unix_secs: nowSecs + 300,
          },
          state: {
            ...baseGemini.state,
            windows: baseGemini.state.windows.map((w) => ({
              ...w,
              observed_at_unix_secs: nowSecs - 600,
            })),
          },
        },
      ],
    };
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(staleAndAuthSnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue({
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors.map((c) => {
        if (c.provider === "claude_pro") {
          return {
            ...c,
            state: {
              kind: "needs_attention",
              reason: "Session expired — sign in again",
            },
          };
        }
        if (c.provider === "google_ultra") {
          return {
            ...c,
            state: { kind: "disconnected" },
          };
        }
        return c;
      }),
    });

    render(() => <App />);
    await waitFor(() => {
      expect(document.querySelector('[data-provider-freshness-warn="claude_pro"]')).not.toBeNull();
      expect(
        document.querySelector('[data-provider-freshness-warn="google_ultra"]'),
      ).not.toBeNull();
    });
    expect(screen.getByTestId("popover-status-dot").getAttribute("data-status")).toBe("warning");
    expect(screen.getByText(/Observed 2h 00m ago · Session expired/)).toBeTruthy();
    expect(screen.getByText(/Observed 10m ago · Auth expired/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Sign in to Google AI" })).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Show Claude trace" }));
    await waitFor(() => {
      expect(screen.getByText("Session expired — sign in again")).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Reconnect Claude" }));
    await waitFor(() => {
      expect(connectSpy).toHaveBeenCalledWith("claude_pro");
    });
  });

  test("ignores obsolete connector needs_attention on fresh LiveLocal and surfaces failed unconfigured provider in health", async () => {
    const nowSecs = Math.floor(Date.now() / 1000);
    const baseClaude = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "claude_pro");
    const baseGemini = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "google_ultra");
    if (
      !baseClaude ||
      baseClaude.state.status !== "active" ||
      !baseGemini ||
      baseGemini.state.status !== "active"
    ) {
      throw new Error("Expected active preview providers");
    }

    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverAutoHeight").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverManualResize").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));

    const liveClaudeWithStaleConnector: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: nowSecs,
      active_count: 1,
      degraded_count: 0,
      bottleneck: null,
      providers: [
        {
          ...baseClaude,
          source_health: "live_local",
          last_attempt: null,
          state: {
            ...baseClaude.state,
            windows: [
              {
                ...baseClaude.state.windows[1]!,
                observed_at_unix_secs: nowSecs - 10,
              },
            ],
          },
        },
      ],
    };
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(liveClaudeWithStaleConnector);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue({
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors.map((c) =>
        c.provider === "claude_pro"
          ? {
              ...c,
              state: { kind: "needs_attention", reason: "Old web session expired" },
            }
          : c,
      ),
    });
    const { unmount } = render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
    });
    expect(screen.getByTestId("popover-status-dot").getAttribute("data-status")).toBe("healthy");
    expect(document.querySelector('[data-provider-freshness-warn="claude_pro"]')).toBeNull();
    expect(screen.queryByRole("button", { name: "Reconnect Claude Pro" })).toBeNull();
    unmount();

    const healthyGeminiAndAuthExpiredClaude: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: nowSecs,
      active_count: 1,
      degraded_count: 0,
      bottleneck: null,
      providers: [
        {
          ...baseGemini,
          source_health: "live_local",
          last_attempt: null,
          state: {
            ...baseGemini.state,
            windows: [
              {
                ...baseGemini.state.windows[0]!,
                used: 0.2,
                elapsed: 0.5,
                pace: { kind: "on_pace", headroom: 0.3 },
                observed_at_unix_secs: nowSecs - 10,
              },
            ],
          },
        },
        {
          ...baseClaude,
          source_health: "detected_no_api",
          state: { status: "unconfigured", hint: "Claude OAuth token expired" },
          last_attempt: {
            kind: "auth_expired",
            attempted_at_unix_secs: nowSecs - 60,
            detail: "Claude OAuth token expired",
            retry_after_unix_secs: null,
          },
        },
      ],
    };
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(healthyGeminiAndAuthExpiredClaude);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue({
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors.map((c) =>
        c.provider === "claude_pro" ? { ...c, state: { kind: "disconnected" } } : c,
      ),
    });
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText(/1 active · 1 needs attention/)).toBeTruthy();
    });
    expect(screen.getByTestId("popover-status-dot").getAttribute("data-status")).toBe("warning");
    expect(screen.getByRole("button", { name: "Sign in to Claude" })).toBeTruthy();
  });

  test("disconnect_incomplete routes to Settings without Reconnect and recovery failures show in shared status strip", async () => {
    const nowSecs = Math.floor(Date.now() / 1000);
    const baseClaude = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "claude_pro");
    if (!baseClaude || baseClaude.state.status !== "active") {
      throw new Error("Expected active preview claude provider");
    }

    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeFocusWarning").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverAutoHeight").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverManualResize").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));
    const connectSpy = vi.spyOn(bridge, "connectWebProvider").mockResolvedValue({
      ok: false,
      message: "Sign-in window blocked",
      status: bridge.PREVIEW_SETUP_STATUS,
    });

    const disconnectSnapshot: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: nowSecs,
      active_count: 1,
      degraded_count: 0,
      bottleneck: null,
      providers: [
        {
          ...baseClaude,
          source_health: "web_session",
          last_attempt: {
            kind: "disconnect_incomplete",
            attempted_at_unix_secs: nowSecs - 60,
            detail: "Session cleanup incomplete — click Disconnect to retry",
            retry_after_unix_secs: null,
          },
          state: {
            ...baseClaude.state,
            windows: [
              {
                ...baseClaude.state.windows[1]!,
                observed_at_unix_secs: nowSecs - 600,
              },
            ],
          },
        },
      ],
    };
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(disconnectSnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue({
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors.map((c) =>
        c.provider === "claude_pro"
          ? {
              ...c,
              state: {
                kind: "needs_attention",
                reason: "Session cleanup incomplete — click Disconnect to retry",
              },
            }
          : c,
      ),
    });

    const { unmount } = render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText(/Disconnect incomplete/)).toBeTruthy();
    });
    expect(screen.queryByRole("button", { name: "Reconnect Claude" })).toBeNull();
    expect(screen.getByRole("button", { name: "Manage Claude" })).toBeTruthy();
    unmount();

    const authExpiredSnapshot: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: nowSecs,
      active_count: 1,
      degraded_count: 0,
      bottleneck: null,
      providers: [
        {
          ...baseClaude,
          source_health: "snapshot_cache",
          last_attempt: {
            kind: "auth_expired",
            attempted_at_unix_secs: nowSecs - 60,
            detail: "OAuth token expired",
            retry_after_unix_secs: null,
          },
          state: {
            ...baseClaude.state,
            windows: [
              {
                ...baseClaude.state.windows[1]!,
                observed_at_unix_secs: nowSecs - 600,
              },
            ],
          },
        },
      ],
    };
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(authExpiredSnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue({
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors.map((c) =>
        c.provider === "claude_pro" ? { ...c, state: { kind: "disconnected" } } : c,
      ),
    });

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Sign in to Claude" })).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Sign in to Claude" }));
    await waitFor(() => {
      expect(connectSpy).toHaveBeenCalledWith("claude_pro");
      expect(
        screen
          .getAllByRole("status")
          .some((el) => el.textContent?.includes("Sign-in window blocked")),
      ).toBe(true);
    });
  });

  test("Settings hides Reconnect and keeps Disconnect for disconnect_incomplete", async () => {
    window.history.replaceState({}, "", "/?window=settings&tab=providers");
    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    const unconfDisconnectSnap: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 0,
      degraded_count: 0,
      bottleneck: null,
      providers: [
        {
          ...bridge.PREVIEW_SNAPSHOT.providers[0]!,
          id: "claude_pro",
          display_name: "Claude Pro",
          short_code: "Claude",
          source_health: "detected_no_api",
          state: {
            status: "unconfigured",
            hint: "Install Claude Code (`claude`) or sign in via Settings",
          },
          last_attempt: {
            kind: "disconnect_incomplete",
            attempted_at_unix_secs: 1_765_000_000,
            detail: "Session cleanup incomplete — click Disconnect to retry",
            retry_after_unix_secs: null,
          },
        },
      ],
    };
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(unconfDisconnectSnap);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance());
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue({
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors.map((c) =>
        c.provider === "claude_pro"
          ? {
              ...c,
              state: {
                kind: "needs_attention",
                reason: "Session cleanup incomplete — click Disconnect to retry",
                attention_kind: "disconnect_incomplete",
              },
            }
          : c,
      ),
    });

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Disconnect Claude Pro" })).toBeTruthy();
    });
    expect(screen.queryByRole("button", { name: "Reconnect Claude Pro" })).toBeNull();
    fireEvent.click(screen.getByText("CLI paths & diagnostics"));
    await waitFor(() => {
      expect(screen.queryByText(/sign in via Settings/)).toBeNull();
      expect(
        screen.getAllByText(/Session cleanup incomplete — click Disconnect to retry/).length,
      ).toBeGreaterThanOrEqual(2);
    });
  });

  test("computeTrayPreview matches native freshness rules for auto and pinned focus", () => {
    const nowSecs = 1_765_001_000;
    const baseClaude = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "claude_pro");
    if (!baseClaude || baseClaude.state.status !== "active") {
      throw new Error("missing active claude_pro in PREVIEW_SNAPSHOT");
    }
    const staleClaude = {
      ...baseClaude,
      source_health: "snapshot_cache" as const,
      state: {
        ...baseClaude.state,
        windows: [
          {
            ...baseClaude.state.windows[0]!,
            observed_at_unix_secs: nowSecs - 600,
          },
        ],
      },
    };
    const failedCodex = {
      ...bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "chat_gpt_plus")!,
      source_health: "detected_no_api" as const,
      state: { status: "unconfigured" as const, hint: "OAuth expired" },
      last_attempt: {
        kind: "auth_expired" as const,
        attempted_at_unix_secs: nowSecs - 60,
        detail: "OAuth token expired",
        retry_after_unix_secs: null,
      },
    };
    const snapshot: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: nowSecs,
      evaluated_at_unix_secs: nowSecs,
      active_count: 1,
      degraded_count: 0,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        window_kind: staleClaude.state.windows[0]!.kind,
        pool_label: staleClaude.state.windows[0]!.pool_label,
        window_secs: staleClaude.state.windows[0]!.window_secs,
        used_percent: 62,
        resets_in_secs: 3_600,
        resets_at_unix_secs: nowSecs + 3_600,
        observed_at_unix_secs: nowSecs - 600,
        source_health: "snapshot_cache",
        pace: staleClaude.state.windows[0]!.pace,
        observation_id: "obs-test-stale",
      },
      providers: [staleClaude, failedCodex],
    };

    const pinnedStale = computeTrayPreview(snapshot, "icon_full", "claude_pro", nowSecs);
    expect(pinnedStale.degradedCount).toBe(1);
    expect(pinnedStale.text).toContain(" ~");
    expect(pinnedStale.explain).toContain("stale");

    const pinnedFailed = computeTrayPreview(snapshot, "icon_full", "chat_gpt_plus", nowSecs);
    expect(pinnedFailed.degradedCount).toBe(1);
    expect(pinnedFailed.text).toBe("Codex ~");
    expect(pinnedFailed.explain).toContain("auth expired");

    const pinnedFailedPct = computeTrayPreview(snapshot, "icon_percent", "chat_gpt_plus", nowSecs);
    expect(pinnedFailedPct.text).toBe("~1");

    const autoPreview = computeTrayPreview(snapshot, "icon_full", "auto", nowSecs);
    expect(autoPreview.degradedCount).toBe(2);
    expect(autoPreview.text).toContain(" ~ ~1");
    expect(autoPreview.explain).toContain("stale");
    expect(autoPreview.explain).toContain("1 needing attention");

    const idleAttnSnapshot: DashboardSnapshot = {
      ...snapshot,
      active_count: 0,
      bottleneck: null,
      providers: [failedCodex],
    };
    const autoIdleAttn = computeTrayPreview(idleAttnSnapshot, "icon_full", "auto", nowSecs);
    expect(autoIdleAttn.degradedCount).toBe(1);
    expect(autoIdleAttn.text).toBe("! 1 attn");
    expect(autoIdleAttn.explain).toContain("needing attention");

    // Fresh bottleneck with a typed non-stale failure reports its actual classification, not "stale".
    const freshClaude = {
      ...baseClaude,
      source_health: "web_session" as const,
      state: {
        ...baseClaude.state,
        windows: [
          {
            ...baseClaude.state.windows[0]!,
            observed_at_unix_secs: nowSecs - 30,
          },
        ],
      },
    };
    const cases: ReadonlyArray<{
      kind: "needs_attention" | "auth_expired" | "disconnect_incomplete";
      expected: string;
    }> = [
      { kind: "needs_attention", expected: "session expired" },
      { kind: "auth_expired", expected: "auth expired" },
      { kind: "disconnect_incomplete", expected: "disconnect incomplete" },
    ];
    for (const tc of cases) {
      const freshFailSnap: DashboardSnapshot = {
        ...snapshot,
        bottleneck: {
          ...snapshot.bottleneck!,
          observed_at_unix_secs: nowSecs - 30,
          source_health: "web_session",
        },
        providers: [
          {
            ...freshClaude,
            last_attempt: {
              kind: tc.kind,
              attempted_at_unix_secs: nowSecs - 15,
              detail: null,
              retry_after_unix_secs: null,
            },
          },
        ],
      };
      const preview = computeTrayPreview(freshFailSnap, "icon_full", "auto", nowSecs);
      expect(preview.explain).toContain(tc.expected);
      expect(preview.explain).not.toContain("· stale");
    }

    // Fresh needs_attention bottleneck paired with a stale sibling labels each accurately.
    const mixedSiblingSnap: DashboardSnapshot = {
      ...snapshot,
      active_count: 2,
      bottleneck: {
        ...snapshot.bottleneck!,
        observed_at_unix_secs: nowSecs - 30,
        source_health: "web_session",
      },
      providers: [
        {
          ...freshClaude,
          last_attempt: {
            kind: "needs_attention",
            attempted_at_unix_secs: nowSecs - 15,
            detail: null,
            retry_after_unix_secs: null,
          },
        },
        {
          ...baseClaude,
          id: "chat_gpt_plus",
          display_name: "ChatGPT Plus",
          short_code: "Codex",
          source_health: "snapshot_cache",
          state: {
            ...baseClaude.state,
            windows: [
              {
                ...baseClaude.state.windows[0]!,
                observed_at_unix_secs: nowSecs - 600,
              },
            ],
          },
        },
      ],
    };
    const mixedPreview = computeTrayPreview(mixedSiblingSnap, "icon_full", "auto", nowSecs);
    expect(mixedPreview.explain).toContain("· session expired");
    expect(mixedPreview.explain).toContain("· 1 stale");
    expect(mixedPreview.explain).not.toContain("needing attention");
  });

  test("summarizeSnapshotHealth counts fresh active disconnect_incomplete as attention, not stale", () => {
    const nowSecs = 1_765_001_000;
    const baseClaude = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "claude_pro");
    if (!baseClaude || baseClaude.state.status !== "active") {
      throw new Error("missing active claude_pro in PREVIEW_SNAPSHOT");
    }
    const freshDisconnectSnap: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: nowSecs,
      evaluated_at_unix_secs: nowSecs,
      active_count: 1,
      degraded_count: 0,
      bottleneck: null,
      providers: [
        {
          ...baseClaude,
          source_health: "web_session",
          last_attempt: {
            kind: "disconnect_incomplete",
            attempted_at_unix_secs: nowSecs - 15,
            detail: "Session cleanup incomplete — click Disconnect to retry",
            retry_after_unix_secs: null,
          },
          state: {
            ...baseClaude.state,
            windows: [
              {
                ...baseClaude.state.windows[0]!,
                observed_at_unix_secs: nowSecs - 30,
                pace: { kind: "on_pace", headroom: 0.3 },
              },
            ],
          },
        },
      ],
    };
    const health = summarizeSnapshotHealth(freshDisconnectSnap, nowSecs);
    expect(health.kind).toBe("warning");
    expect(health.footerSummary).toBe("1 active · 1 needs attention");
    expect(health.footerSummary).not.toContain("stale");

    const staleUnconfiguredSnap: DashboardSnapshot = {
      ...freshDisconnectSnap,
      active_count: 0,
      providers: [
        {
          ...baseClaude,
          source_health: "detected_no_api",
          state: { status: "unconfigured", hint: "Cached rollout reset" },
          last_attempt: {
            kind: "stale",
            attempted_at_unix_secs: nowSecs - 60,
            detail: "Quota window reset since last observation",
            retry_after_unix_secs: null,
          },
        },
      ],
    };
    const staleHealth = summarizeSnapshotHealth(staleUnconfiguredSnap, nowSecs);
    expect(staleHealth.kind).toBe("warning");
    expect(staleHealth.footerSummary).toBe("1 stale");
    expect(staleHealth.footerSummary).not.toContain("needs attention");
  });

  test("PopoverView gives connector disconnect_incomplete precedence over stale dashboard needs_attention", () => {
    const nowSecs = 1_765_001_000;
    const baseClaude = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "claude_pro");
    if (!baseClaude || baseClaude.state.status !== "active") {
      throw new Error("missing active claude_pro in PREVIEW_SNAPSHOT");
    }
    const onOpenSettings = vi.fn();
    const setupStatus = {
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors.map((c) =>
        c.provider === "claude_pro"
          ? {
              ...c,
              state: {
                kind: "needs_attention" as const,
                reason: "Session cleanup incomplete — click Disconnect to retry",
                attention_kind: "disconnect_incomplete" as const,
              },
            }
          : c,
      ),
    };

    const activeSnapshot: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: nowSecs,
      evaluated_at_unix_secs: nowSecs,
      active_count: 1,
      degraded_count: 0,
      bottleneck: null,
      providers: [
        {
          ...baseClaude,
          source_health: "web_session",
          last_attempt: {
            kind: "needs_attention",
            attempted_at_unix_secs: nowSecs - 120,
            detail: "Old session expired",
            retry_after_unix_secs: null,
          },
          state: {
            ...baseClaude.state,
            windows: [
              {
                ...baseClaude.state.windows[0]!,
                observed_at_unix_secs: nowSecs - 30,
              },
            ],
          },
        },
      ],
    };

    const { unmount } = render(() => (
      <PopoverView
        snapshot={activeSnapshot}
        uiAppearance={makeAppearance()}
        nowUnix={nowSecs}
        setupStatus={setupStatus}
        onConnectWebProvider={vi.fn()}
        onRefreshWebProvider={vi.fn()}
        onOpenSettings={onOpenSettings}
      />
    ));
    expect(screen.queryByRole("button", { name: "Reconnect Claude" })).toBeNull();
    expect(screen.getByText(/Disconnect incomplete/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Manage Claude" }));
    expect(onOpenSettings).toHaveBeenCalledWith("providers");
    unmount();

    onOpenSettings.mockClear();
    const fallbackSnapshot: DashboardSnapshot = {
      ...activeSnapshot,
      active_count: 0,
      providers: [
        {
          ...baseClaude,
          source_health: "detected_no_api",
          state: { status: "unconfigured", hint: "Session expired" },
          last_attempt: {
            kind: "needs_attention",
            attempted_at_unix_secs: nowSecs - 120,
            detail: "Old session expired",
            retry_after_unix_secs: null,
          },
        },
      ],
    };

    render(() => (
      <PopoverView
        snapshot={fallbackSnapshot}
        uiAppearance={makeAppearance()}
        nowUnix={nowSecs}
        setupStatus={setupStatus}
        onConnectWebProvider={vi.fn()}
        onRefreshWebProvider={vi.fn()}
        onOpenSettings={onOpenSettings}
      />
    ));
    expect(screen.queryByRole("button", { name: "Reconnect Claude" })).toBeNull();
    expect(screen.getByText("Session cleanup incomplete — click Disconnect to retry")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Manage Claude" }));
    expect(onOpenSettings).toHaveBeenCalledWith("providers");
  });

  test("popover Today usage strip is opt-in off by default, token-first when enabled, and links to Usage & Spend", async () => {
    let pref = makeAppearance({ show_popover_spend: false });
    vi.spyOn(bridge, "fetchUiAppearance").mockImplementation(async () => ({ ...pref }));
    vi.spyOn(bridge, "updateUiPreferences").mockImplementation(async (patch) => {
      pref = { ...pref, ...patch, revision: pref.revision + 1 };
      return { ...pref };
    });
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});

    render(() => <App />);

    // Compact popover usage strip is opt-in and OFF by default.
    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
    });
    expect(screen.queryByTestId("popover-spend-strip")).toBeNull();

    // Expanding Claude drawer surfaces local all-account usage clearly separate from account evidence.
    fireEvent.click(screen.getByRole("button", { name: "Show Claude trace" }));
    flush();
    await waitFor(() => {
      const drawer = document.getElementById("provider-drawer-claude_pro");
      expect(drawer?.textContent).toContain("Local usage (all accounts)");
      expect(drawer?.textContent).toContain("Today 10.6M tok");
      expect(drawer?.textContent).toContain("30d 156M · est. $118.60");
    });

    // Clicking drawer `Usage ›` opens Settings directly on the Usage & Spend tab (token-first, no counterfactual cache-savings $).
    fireEvent.click(screen.getByRole("button", { name: "Usage ›" }));
    flush();
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Usage & Spend", level: 1 })).toBeTruthy();
      const kpis = screen.getByTestId("spend-kpi-grid").textContent ?? "";
      expect(kpis).toContain("306M tok");
      expect(kpis).toContain("est. $218.40");
      expect(kpis).toContain("90%");
      expect(kpis).toContain("268M cached");
      expect(kpis).not.toContain("Cache saved");
      expect(kpis).not.toContain("$684.50");
    });

    // Keyboard scrubbing updates the daily chart readout cleanly.
    const chart = screen.getByTestId("spend-daily-chart");
    fireEvent.focus(chart);
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Dec 6");
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("18.4M tok");
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("est. $14.20");
    });
    fireEvent.keyDown(chart, { key: "ArrowLeft" });
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Dec 5");
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("est. $9.40");
    });

    // Breakdown radio group switches between Providers, Models, and Projects.
    const breakdownGroup = screen.getByRole("radiogroup", { name: "Spend breakdown grouping" });
    fireEvent.click(within(breakdownGroup).getByRole("radio", { name: "Models" }));
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-breakdown-list").textContent).toContain("claude-sonnet-4-6");
      expect(screen.getByTestId("spend-breakdown-list").textContent).toContain("gemini-4-neon");
    });
    fireEvent.click(within(breakdownGroup).getByRole("radio", { name: "Projects" }));
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-breakdown-list").textContent).toContain("dotfiles");
    });

    // Opting into "Show today's spend in popover" reveals the token-first strip on Popover.
    const toggle = screen.getByRole("switch", { name: "Show today's spend in popover" });
    expect(toggle.getAttribute("aria-checked")).toBe("false");
    fireEvent.click(toggle);
    await waitFor(() => {
      expect(toggle.getAttribute("aria-checked")).toBe("true");
    });
    fireEvent.click(screen.getByRole("button", { name: "← Back to Popover" }));
    flush();
    await waitFor(() => {
      const strip = screen.getByTestId("popover-spend-strip");
      expect(strip.textContent).toContain("Today 18.4M tok");
      expect(strip.textContent).toContain("est. $14.20");
      expect(strip.textContent).toContain("30d 306M");
    });
  });

  test("Usage & Spend panel handles empty logs, unpriced models, and mixed priced+unpriced models honestly", async () => {
    vi.spyOn(bridge, "fetchSpendSnapshot").mockResolvedValue({
      ...bridge.PREVIEW_SPEND_SNAPSHOT,
      today: {
        tokens: { input: 0, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
        total_tokens: 0,
        cost_usd: 0,
        cache_savings_usd: 0,
        cache_hit_ratio: null,
      },
      last_7d: {
        tokens: { input: 1000, output: 500, cache_read: 0, cache_write: 0, reasoning: 0 },
        total_tokens: 1500,
        cost_usd: 0,
        cache_savings_usd: 0,
        cache_hit_ratio: 0,
      },
      period: {
        tokens: { input: 1000, output: 500, cache_read: 0, cache_write: 0, reasoning: 0 },
        total_tokens: 1500,
        cost_usd: 0,
        cache_savings_usd: 0,
        cache_hit_ratio: 0,
      },
      daily: [
        {
          date: "2026-12-19",
          cost_usd: 0,
          tokens: { input: 1000, output: 500, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 1500,
          has_unpriced: true,
          has_estimated_allocation: false,
          by_provider: [
            {
              provider_id: "open_code_go",
              cost_usd: 0,
              total_tokens: 1500,
              has_unpriced: true,
            },
          ],
        },
        {
          date: "2026-12-20",
          cost_usd: 0,
          tokens: { input: 0, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 0,
          has_unpriced: false,
          has_estimated_allocation: false,
          by_provider: [],
        },
      ],
      by_provider: [
        {
          provider_id: "open_code_go",
          display_name: "OpenCode Go",
          short_code: "OpenCode",
          today_cost_usd: 0,
          today_tokens: 0,
          period_cost_usd: 0,
          period_tokens: 1500,
          tokens: { input: 1000, output: 500, cache_read: 0, cache_write: 0, reasoning: 0 },
          cache_savings_usd: 0,
          cache_hit_ratio: 0,
          top_model: "local-custom-7b",
          top_project: "sandbox",
          has_unpriced: true,
          today_has_unpriced: false,
          has_partial_coverage: false,
        },
      ],
      by_model: [
        {
          provider_id: "open_code_go",
          model: "local-custom-7b",
          tokens: { input: 1000, output: 500, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 1500,
          cost_usd: 0,
          cache_hit_ratio: 0,
          priced: false,
          has_unpriced: true,
        },
        {
          provider_id: "open_code_go",
          model: "mixed-local-7b",
          tokens: { input: 2_000_000, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 2_000_000,
          cost_usd: 2.5,
          cache_hit_ratio: 0,
          priced: true,
          has_unpriced: true,
        },
      ],
      by_project: [],
      has_unpriced_models: true,
      has_partial_coverage: false,
      partial_providers: [],
    });

    window.history.replaceState({}, "", "/?window=settings&tab=spend");
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Usage & Spend", level: 1 })).toBeTruthy();
      expect(screen.getByText(/Models without known API pricing/)).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("radio", { name: "Models" }));
    flush();
    await waitFor(() => {
      const list = screen.getByTestId("spend-breakdown-list");
      expect(list.textContent).toContain("Unpriced");
      expect(list.textContent).toContain("local-custom-7b");
      expect(list.textContent).toContain("mixed-local-7b");
      expect(list.textContent).toContain("est. $2.50+");
      expect(list.textContent).toContain("(excludes unpriced models)");
      expect(screen.getByTestId("spend-kpi-grid").textContent).toContain("Unpriced");
    });
  });

  test("Usage & Spend error state shows retry alert instead of stuck loading, and chart Escape stays local", async () => {
    const fetchSpy = vi
      .spyOn(bridge, "fetchSpendSnapshot")
      .mockRejectedValueOnce(new Error("Ledger disk busy"))
      .mockResolvedValueOnce(bridge.PREVIEW_SPEND_SNAPSHOT);

    window.history.replaceState({}, "", "/?window=settings&tab=spend");
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText(/Unable to load spend telemetry: Ledger disk busy/)).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => {
      expect(fetchSpy).toHaveBeenCalledTimes(2);
      expect(screen.getByTestId("spend-kpi-grid")).toBeTruthy();
    });

    // Escape inside focused chart clears selection without closing inline/dedicated Settings.
    const chart = screen.getByTestId("spend-daily-chart");
    fireEvent.focus(chart);
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Dec 6");
    });
    fireEvent.keyDown(chart, { key: "Escape" });
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Last 30 days");
      expect(screen.getByRole("heading", { name: "Usage & Spend", level: 1 })).toBeTruthy();
    });
  });

  test("Spend chart keyboard navigation steps from hovered day and preview fixture conserves totals", async () => {
    // Verify mathematical conservation across daily, 7d, 30d, provider, model, and project totals.
    const snap = bridge.PREVIEW_SPEND_SNAPSHOT;
    expect(snap.daily).toHaveLength(30);
    const sumCost = (xs: ReadonlyArray<{ cost_usd: number }>) =>
      Number(xs.reduce((acc, x) => acc + x.cost_usd, 0).toFixed(2));
    const sumTok = (xs: ReadonlyArray<{ total_tokens: number }>) =>
      xs.reduce((acc, x) => acc + x.total_tokens, 0);

    const lastDay = snap.daily.at(-1);
    expect(lastDay?.cost_usd).toBe(snap.today.cost_usd);
    expect(lastDay?.total_tokens).toBe(snap.today.total_tokens);
    expect(sumCost(snap.daily.slice(-7))).toBe(snap.last_7d.cost_usd);
    expect(sumTok(snap.daily.slice(-7))).toBe(snap.last_7d.total_tokens);
    expect(sumCost(snap.daily)).toBe(snap.period.cost_usd);
    expect(sumTok(snap.daily)).toBe(snap.period.total_tokens);
    expect(sumCost(snap.by_model)).toBe(snap.period.cost_usd);
    expect(sumTok(snap.by_model)).toBe(snap.period.total_tokens);
    expect(sumCost(snap.by_project)).toBe(snap.period.cost_usd);
    expect(sumTok(snap.by_project)).toBe(snap.period.total_tokens);

    for (const day of snap.daily) {
      expect(sumCost(day.by_provider)).toBe(Number(day.cost_usd.toFixed(2)));
      expect(sumTok(day.by_provider)).toBe(day.total_tokens);
      expect(
        day.tokens.input +
          day.tokens.output +
          day.tokens.cache_read +
          day.tokens.cache_write +
          day.tokens.reasoning,
      ).toBe(day.total_tokens);
    }
    const sumTokenField = (
      xs: ReadonlyArray<{ tokens: bridge.TokenCounts }>,
      key: keyof bridge.TokenCounts,
    ) => xs.reduce((acc, x) => acc + x.tokens[key], 0);
    for (const key of ["input", "output", "cache_read", "cache_write", "reasoning"] as const) {
      expect(lastDay?.tokens[key]).toBe(snap.today.tokens[key]);
      expect(sumTokenField(snap.daily.slice(-7), key)).toBe(snap.last_7d.tokens[key]);
      expect(sumTokenField(snap.daily, key)).toBe(snap.period.tokens[key]);
    }
    for (const prov of snap.by_provider) {
      const dailyEntries = snap.daily.flatMap((d) =>
        d.by_provider.filter((p) => p.provider_id === prov.provider_id),
      );
      expect(sumCost(dailyEntries)).toBe(Number(prov.period_cost_usd.toFixed(2)));
      expect(sumTok(dailyEntries)).toBe(prov.period_tokens);
    }

    // Focusing today, hovering an earlier day (Nov 20 = index 13), then pressing ArrowLeft
    // must move to Nov 19 (index 12) instead of jumping back to Dec 5.
    window.history.replaceState({}, "", "/?window=settings&tab=spend");
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByTestId("spend-daily-chart")).toBeTruthy();
    });
    const chart = screen.getByTestId("spend-daily-chart");
    vi.spyOn(chart, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      right: 300,
      bottom: 100,
      width: 300,
      height: 100,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    fireEvent.focus(chart);
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Dec 6");
    });
    fireEvent.pointerMove(chart, { clientX: 135 }); // floor((135/300)*30) = index 13 = 2025-11-20
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Nov 20");
    });
    fireEvent.keyDown(chart, { key: "ArrowLeft" });
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Nov 19");
    });
  });

  test("failed initial pace://spend subscription refreshes spend on focus and retries subscribing", async () => {
    const snapA: bridge.SpendSnapshot = {
      ...bridge.PREVIEW_SPEND_SNAPSHOT,
      today: { ...bridge.PREVIEW_SPEND_SNAPSHOT.today, cost_usd: 1.25 },
    };
    const snapB: bridge.SpendSnapshot = {
      ...bridge.PREVIEW_SPEND_SNAPSHOT,
      today: { ...bridge.PREVIEW_SPEND_SNAPSHOT.today, cost_usd: 9.75 },
    };
    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({ show_popover_spend: true, revision: 1 }),
    );
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeFocusWarning").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverAutoHeight").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverManualResize").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);

    const subSpendSpy = vi
      .spyOn(bridge, "subscribeSpendUpdates")
      .mockRejectedValueOnce(new Error("listener unavailable"))
      .mockResolvedValueOnce(() => {});
    const fetchSpendSpy = vi
      .spyOn(bridge, "fetchSpendSnapshot")
      .mockResolvedValueOnce(snapA)
      .mockResolvedValue(snapB);

    window.history.replaceState({}, "", "/");
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByTestId("popover-spend-strip").textContent).toContain("$1.25");
    });
    window.dispatchEvent(new Event("focus"));
    await waitFor(() => {
      expect(subSpendSpy).toHaveBeenCalledTimes(2);
      expect(fetchSpendSpy.mock.calls.length).toBeGreaterThanOrEqual(2);
      expect(fetchSpendSpy).toHaveBeenCalledWith(false, true);
      expect(screen.getByTestId("popover-spend-strip").textContent).toContain("$9.75");
    });
  });

  test("SpendPanel distinguishes priced rounded-zero days from unpriced days", () => {
    const snap: bridge.SpendSnapshot = {
      ...bridge.PREVIEW_SPEND_SNAPSHOT,
      today_date: "2026-12-20",
      window_days: 3,
      daily: [
        {
          date: "2026-12-18",
          cost_usd: 5,
          tokens: { input: 1_000, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 1_000,
          by_provider: [],
          has_unpriced: false,
          has_estimated_allocation: false,
        },
        {
          date: "2026-12-19",
          cost_usd: 0,
          tokens: { input: 1, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 1,
          by_provider: [],
          has_unpriced: false,
          has_estimated_allocation: false,
        },
        {
          date: "2026-12-20",
          cost_usd: 0,
          tokens: { input: 1_000, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 1_000,
          by_provider: [],
          has_unpriced: true,
          has_estimated_allocation: false,
        },
      ],
    };
    render(() => (
      <SpendPanel
        spendSnapshot={snap}
        showPopoverSpend={false}
        onToggleShowPopoverSpend={() => {}}
      />
    ));
    const bars = Array.from(
      screen.getByTestId("spend-daily-chart").querySelectorAll(".pace-spend-bar-col"),
    );
    expect(bars[1]?.getAttribute("data-unpriced")).toBe("false");
    expect((bars[1]?.querySelector(".pace-spend-bar-fill") as HTMLElement)?.style.height).toBe(
      "4%",
    );
    expect(bars[2]?.getAttribute("data-unpriced")).toBe("true");
    expect((bars[2]?.querySelector(".pace-spend-bar-fill") as HTMLElement)?.style.height).toBe(
      "100%",
    );
  });

  test("App passes waitForFresh=true on focus while spend subscription keeps failing", async () => {
    const snapA: bridge.SpendSnapshot = {
      ...bridge.PREVIEW_SPEND_SNAPSHOT,
      today: { ...bridge.PREVIEW_SPEND_SNAPSHOT.today, cost_usd: 1.5, total_tokens: 100 },
    };
    const snapB: bridge.SpendSnapshot = {
      ...bridge.PREVIEW_SPEND_SNAPSHOT,
      today: { ...bridge.PREVIEW_SPEND_SNAPSHOT.today, cost_usd: 8.25, total_tokens: 200 },
    };
    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({ show_popover_spend: true, revision: 1 }),
    );
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSettingsTab").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeFocusWarning").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverAutoHeight").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverManualResize").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "subscribeSpendUpdates").mockRejectedValue(new Error("unavailable"));
    const fetchSpendSpy = vi
      .spyOn(bridge, "fetchSpendSnapshot")
      .mockResolvedValueOnce(snapA)
      .mockResolvedValue(snapB);

    window.history.replaceState({}, "", "/");
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByTestId("popover-spend-strip").textContent).toContain("$1.50");
    });
    window.dispatchEvent(new Event("focus"));
    await waitFor(() => {
      expect(fetchSpendSpy).toHaveBeenLastCalledWith(false, true);
      expect(screen.getByTestId("popover-spend-strip").textContent).toContain("$8.25");
    });
  });

  test("SpendPanel keeps selected date across midnight window rollover and clears when aged out", async () => {
    const makeWindow = (endDayIso: string): bridge.SpendSnapshot => {
      const endMs = Date.parse(`${endDayIso}T00:00:00Z`);
      const daily = Array.from({ length: 30 }, (_, idx) => {
        const dt = new Date(endMs - (29 - idx) * 86_400_000);
        const date = dt.toISOString().slice(0, 10);
        return {
          date,
          cost_usd: 1,
          tokens: { input: 1_000, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 1_000,
          by_provider: [],
          has_unpriced: false,
          has_estimated_allocation: false,
        };
      });
      return {
        ...bridge.PREVIEW_SPEND_SNAPSHOT,
        today_date: endDayIso,
        window_days: 30,
        daily,
      };
    };

    const [snap, setSnap] = createSignal<bridge.SpendSnapshot>(makeWindow("2026-12-20"));
    render(() => (
      <SpendPanel
        spendSnapshot={snap()}
        showPopoverSpend={false}
        onToggleShowPopoverSpend={() => {}}
      />
    ));

    const chart = screen.getByTestId("spend-daily-chart");
    fireEvent.focus(chart);
    flush();
    for (let i = 0; i < 5; i += 1) {
      fireEvent.keyDown(chart, { key: "ArrowLeft" });
      flush();
    }
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Dec 15");
    });

    setSnap(makeWindow("2026-12-21"));
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Dec 15");
    });

    setSnap(makeWindow("2027-01-20"));
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Last 30 days");
    });
  });

  test("formatUsdCompact matches CLI/TUI half-up rounding boundaries", () => {
    expect(formatUsdCompact(0)).toBe("$0.00");
    expect(formatUsdCompact(0.004999)).toBe("<$0.01");
    expect(formatUsdCompact(0.005)).toBe("$0.01");
    expect(formatUsdCompact(0.015)).toBe("$0.02");
    expect(formatUsdCompact(0.125)).toBe("$0.13");
    expect(formatUsdCompact(0.135)).toBe("$0.14");
    expect(formatUsdCompact(999.994)).toBe("$999.99");
    expect(formatUsdCompact(999.995)).toBe("$1,000");
    expect(formatUsdCompact(1240.5)).toBe("$1,241");
  });

  test("SpendPanel first pointer click on unfocused chart selects clicked day and ArrowUp/ArrowDown scrub", async () => {
    render(() => (
      <SpendPanel
        spendSnapshot={bridge.PREVIEW_SPEND_SNAPSHOT}
        showPopoverSpend={true}
        onToggleShowPopoverSpend={() => {}}
      />
    ));

    const chart = screen.getByTestId("spend-daily-chart");
    vi.spyOn(chart, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      right: 300,
      bottom: 100,
      width: 300,
      height: 100,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });

    // Click index 5 (2025-11-12) while chart is unfocused: onFocus must NOT clobber with Dec 6.
    fireEvent.pointerDown(chart, { clientX: 55 });
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Nov 12");
      expect(screen.getByTestId("spend-chart-readout").textContent).not.toContain("Dec 6");
    });

    fireEvent.keyDown(chart, { key: "ArrowDown" });
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Nov 11");
    });

    fireEvent.keyDown(chart, { key: "ArrowUp" });
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Nov 12");
    });
  });

  test("Popover spend strip, drawers, and SpendPanel scope partial coverage per provider and format unpriced usage honestly", async () => {
    const unpricedOnly: bridge.SpendSnapshot = {
      ...bridge.PREVIEW_SPEND_SNAPSHOT,
      today_date: "2026-12-20",
      window_days: 7,
      today: {
        tokens: { input: 1000, output: 500, cache_read: 0, cache_write: 0, reasoning: 0 },
        total_tokens: 1500,
        cost_usd: 0,
        cache_savings_usd: 0,
        cache_hit_ratio: 0,
      },
      last_7d: {
        tokens: { input: 3000, output: 1000, cache_read: 0, cache_write: 0, reasoning: 0 },
        total_tokens: 4000,
        cost_usd: 0,
        cache_savings_usd: 0,
        cache_hit_ratio: 0,
      },
      period: {
        tokens: { input: 3000, output: 1000, cache_read: 0, cache_write: 0, reasoning: 0 },
        total_tokens: 4000,
        cost_usd: 0,
        cache_savings_usd: 0,
        cache_hit_ratio: 0,
      },
      daily: [
        {
          date: "2026-12-19",
          cost_usd: 0,
          tokens: { input: 2000, output: 500, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 2500,
          by_provider: [
            { provider_id: "open_code_go", cost_usd: 0, total_tokens: 2500, has_unpriced: true },
          ],
          has_unpriced: true,
          has_estimated_allocation: true,
        },
        {
          date: "2026-12-20",
          cost_usd: 0,
          tokens: { input: 1000, output: 500, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 1500,
          by_provider: [
            { provider_id: "open_code_go", cost_usd: 0, total_tokens: 1500, has_unpriced: true },
          ],
          has_unpriced: true,
          has_estimated_allocation: false,
        },
      ],
      by_provider: [
        {
          provider_id: "claude_pro",
          display_name: "Claude Pro",
          short_code: "Claude",
          today_cost_usd: 0,
          today_tokens: 0,
          period_cost_usd: 10,
          period_tokens: 1_000_000,
          tokens: { input: 1_000_000, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          cache_savings_usd: 0,
          cache_hit_ratio: 0,
          top_model: "claude-sonnet-4-6",
          top_project: "pace",
          has_unpriced: false,
          today_has_unpriced: false,
          has_partial_coverage: false,
        },
        {
          provider_id: "open_code_go",
          display_name: "OpenCode Go",
          short_code: "OpenCode",
          today_cost_usd: 0,
          today_tokens: 1500,
          period_cost_usd: 0,
          period_tokens: 4000,
          tokens: { input: 3000, output: 1000, cache_read: 0, cache_write: 0, reasoning: 0 },
          cache_savings_usd: 0,
          cache_hit_ratio: 0,
          top_model: "local-custom-7b",
          top_project: "sandbox",
          has_unpriced: true,
          today_has_unpriced: true,
          has_partial_coverage: true,
        },
      ],
      by_model: [
        {
          provider_id: "open_code_go",
          model: "local-custom-7b",
          tokens: { input: 3000, output: 1000, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 4000,
          cost_usd: 0,
          cache_hit_ratio: 0,
          priced: false,
          has_unpriced: true,
        },
      ],
      by_project: [],
      has_unpriced_models: true,
      has_partial_coverage: true,
      partial_providers: ["open_code_go"],
      has_estimated_daily: true,
      pricing_note:
        "API-equivalent estimate from local session logs (some unrecognized models counted at $0; incomplete provider coverage due to failed spend probe; historical OpenCode daily split is step-weighted)",
    };

    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({ show_popover_spend: true }),
    );
    const fetchSpy = vi.spyOn(bridge, "fetchSpendSnapshot").mockResolvedValue(unpricedOnly);
    const { unmount } = render(() => <App />);
    await waitFor(() => {
      const strip = screen.getByTestId("popover-spend-strip");
      expect(strip.textContent).toContain("Today 1.5K tok");
      expect(strip.textContent).toContain("unpriced");
      expect(strip.textContent).toContain("7d 4.0K (partial)");
      expect(strip.textContent).not.toContain("$0.00");
      expect(strip.getAttribute("aria-label")).toContain("Today 1.5K tokens, unpriced");
      expect(strip.getAttribute("aria-label")).toContain("incomplete provider coverage");
    });

    // Global OpenCode partial coverage must NOT leak `(partial)` into unrelated Claude drawer.
    fireEvent.click(screen.getByRole("button", { name: "Show Claude trace" }));
    fireEvent.click(screen.getByRole("button", { name: "Show OpenCode trace" }));
    flush();
    await waitFor(() => {
      const claudeDrawer = document.getElementById("provider-drawer-claude_pro");
      const openCodeDrawer = document.getElementById("provider-drawer-open_code_go");
      expect(claudeDrawer?.textContent).not.toContain("(partial)");
      expect(openCodeDrawer?.textContent).toContain("(partial)");
    });

    fireEvent.click(screen.getByTestId("popover-spend-strip"));
    flush();
    await waitFor(() => {
      const partialNotice = screen.getByTestId("spend-partial-notice").textContent ?? "";
      expect(partialNotice).toContain("Incomplete spend coverage");
      expect(partialNotice).toContain("OpenCode");
      const coverage = screen.getByTestId("spend-coverage-summary").textContent ?? "";
      expect(coverage).toContain("Local CLI logs only");
      expect(coverage).toContain("OpenCode");
      expect(screen.getByTestId("spend-estimated-note")).toBeTruthy();
      expect(screen.getByTestId("spend-kpi-grid").textContent).toContain("Unpriced");
    });
    const chart = screen.getByTestId("spend-daily-chart");
    fireEvent.focus(chart);
    flush();
    fireEvent.keyDown(chart, { key: "ArrowLeft" });
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("Dec 19");
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("unpriced");
      expect(screen.getByTestId("spend-chart-readout").textContent).toContain("est.");
      expect(chart.getAttribute("aria-valuetext")).toContain("estimated daily split");
    });
    unmount();

    // Mixed priced + unpriced qualifies USD sums with `+` and accessible partial wording.
    const mixed: bridge.SpendSnapshot = {
      ...bridge.PREVIEW_SPEND_SNAPSHOT,
      has_unpriced_models: true,
      daily: bridge.PREVIEW_SPEND_SNAPSHOT.daily.map((d) =>
        d.date === bridge.PREVIEW_SPEND_SNAPSHOT.today_date ? { ...d, has_unpriced: true } : d,
      ),
    };
    fetchSpy.mockResolvedValue(mixed);
    const { unmount: unmountMixed } = render(() => <App />);
    await waitFor(() => {
      const strip = screen.getByTestId("popover-spend-strip");
      expect(strip.textContent).toContain("Today 18.4M tok");
      expect(strip.textContent).toContain("est. $14.20+");
      expect(strip.getAttribute("aria-label")).toContain(
        "API-equivalent estimate $14.20 plus unpriced models",
      );
    });
    unmountMixed();

    // Short 3d window with priced recent days and an unpriced model 5d ago qualifies 7d with `+`
    // while keeping the 3d period KPI and popover 3d strip free of spurious `+`.
    const shortScoped: bridge.SpendSnapshot = {
      ...bridge.PREVIEW_SPEND_SNAPSHOT,
      window_days: 3,
      today_date: "2026-12-20",
      today: {
        tokens: { input: 0, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
        total_tokens: 0,
        cost_usd: 0,
        cache_savings_usd: 0,
        cache_hit_ratio: null,
      },
      last_7d: {
        tokens: { input: 1_500_000, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
        total_tokens: 1_500_000,
        cost_usd: 1.25,
        cache_savings_usd: 0,
        cache_hit_ratio: 0,
      },
      period: {
        tokens: { input: 1_000_000, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
        total_tokens: 1_000_000,
        cost_usd: 1.25,
        cache_savings_usd: 0,
        cache_hit_ratio: 0,
      },
      daily: [
        {
          date: "2026-12-18",
          cost_usd: 1.25,
          tokens: { input: 1_000_000, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 1_000_000,
          has_unpriced: false,
          has_estimated_allocation: false,
          by_provider: [
            {
              provider_id: "chat_gpt_plus",
              cost_usd: 1.25,
              total_tokens: 1_000_000,
              has_unpriced: false,
            },
          ],
        },
        {
          date: "2026-12-19",
          cost_usd: 0,
          tokens: { input: 0, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 0,
          has_unpriced: false,
          has_estimated_allocation: false,
          by_provider: [],
        },
        {
          date: "2026-12-20",
          cost_usd: 0,
          tokens: { input: 0, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 0,
          has_unpriced: false,
          has_estimated_allocation: false,
          by_provider: [],
        },
      ],
      by_provider: [
        {
          provider_id: "chat_gpt_plus",
          display_name: "ChatGPT Plus",
          short_code: "Codex",
          today_cost_usd: 0,
          today_tokens: 0,
          period_cost_usd: 1.25,
          period_tokens: 1_000_000,
          tokens: { input: 1_000_000, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          cache_savings_usd: 0,
          cache_hit_ratio: 0,
          top_model: "gpt-5",
          top_project: "pace",
          has_unpriced: false,
          today_has_unpriced: false,
          has_partial_coverage: false,
        },
      ],
      by_model: [
        {
          provider_id: "chat_gpt_plus",
          model: "gpt-5",
          tokens: { input: 1_000_000, output: 0, cache_read: 0, cache_write: 0, reasoning: 0 },
          total_tokens: 1_000_000,
          cost_usd: 1.25,
          cache_hit_ratio: 0,
          priced: true,
          has_unpriced: false,
        },
      ],
      by_project: [],
      has_unpriced_models: true,
      has_partial_coverage: false,
      partial_providers: [],
      has_estimated_daily: false,
    };
    fetchSpy.mockResolvedValue(shortScoped);
    render(() => <App />);
    await waitFor(() => {
      const strip = screen.getByTestId("popover-spend-strip");
      expect(strip.textContent).toContain("3d 1.0M tok");
      expect(strip.textContent).toContain("est. $1.25");
      expect(strip.textContent).not.toContain("est. $1.25+");
    });
    fireEvent.click(screen.getByTestId("popover-spend-strip"));
    flush();
    await waitFor(() => {
      const kpis = screen.getByTestId("spend-kpi-grid").textContent ?? "";
      expect(kpis).toContain("7 days1.5M tokest. $1.25+");
      expect(kpis).toContain("3 days1.0M tokest. $1.25");
      expect(kpis).not.toContain("3 days1.0M tokest. $1.25+");
    });
  });

  test("unmounting App before subscribeSpendUpdates rejects does not trigger post-unmount spend fetch", async () => {
    let rejectSub!: (err: Error) => void;
    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeFocusWarning").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverAutoHeight").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverManualResize").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "subscribeSpendUpdates").mockImplementation(
      () =>
        new Promise((_, reject) => {
          rejectSub = reject;
        }),
    );
    const fetchSpendSpy = vi
      .spyOn(bridge, "fetchSpendSnapshot")
      .mockResolvedValue(bridge.PREVIEW_SPEND_SNAPSHOT);

    const { unmount } = render(() => <App />);
    unmount();
    rejectSub(new Error("disposed before listener ready"));
    await Promise.resolve();
    await Promise.resolve();
    expect(fetchSpendSpy).not.toHaveBeenCalled();
  });

  test("renders GitHub Copilot in PopoverView, SettingsWindow tray focus, and SpendPanel", async () => {
    const copilotSnapshot: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: 1_798_048_800,
      active_count: 1,
      degraded_count: 0,
      total_providers: 6,
      bottleneck: {
        provider_id: "git_hub_copilot",
        provider_short: "Copilot",
        pool_label: "Premium",
        window_kind: "monthly",
        used_percent: 25,
        resets_in_secs: 712_800,
        pace: { kind: "on_pace", headroom: 0.48 },
        plan_label: "Copilot Student",
        account_label: null,
        source_health: "live_local",
        observed_at_unix_secs: 1_798_048_800,
        observation_id: "obs-copilot00001",
      },
      providers: [
        {
          id: "git_hub_copilot",
          display_name: "GitHub Copilot",
          short_code: "Copilot",
          account_label: null,
          source_health: "live_local",
          detected_path: "~/.copilot",
          state: {
            status: "active",
            plan_label: "Copilot Student",
            windows: [
              {
                kind: "monthly",
                pool_label: "Premium",
                used: 0.25,
                elapsed: 0.73,
                window_secs: 2_678_400,
                resets_in_secs: 712_800,
                pace: { kind: "on_pace", headroom: 0.48 },
                observed_at_unix_secs: 1_798_048_800,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
        },
      ],
    };

    const copilotSpend: bridge.SpendSnapshot = {
      ...bridge.PREVIEW_SPEND_SNAPSHOT,
      today: {
        ...bridge.PREVIEW_SPEND_SNAPSHOT.today,
        total_tokens: 18_200,
        cost_usd: 0.04,
      },
      by_provider: [
        {
          provider_id: "git_hub_copilot",
          display_name: "GitHub Copilot",
          short_code: "Copilot",
          today_tokens: 18_200,
          today_cost_usd: 0.04,
          period_tokens: 18_200,
          period_cost_usd: 0.04,
          tokens: {
            input: 7_500,
            output: 1_200,
            cache_read: 9_500,
            cache_write: 0,
            reasoning: 0,
          },
          cache_savings_usd: 0.01,
          cache_hit_ratio: 0.5,
          top_model: "gpt-6.2-sol",
          top_project: "pace",
          has_unpriced: false,
          today_has_unpriced: false,
          has_partial_coverage: false,
        },
      ],
      daily: [
        {
          date: "2026-12-23",
          tokens: {
            input: 7_500,
            output: 1_200,
            cache_read: 9_500,
            cache_write: 0,
            reasoning: 0,
          },
          total_tokens: 18_200,
          cost_usd: 0.04,
          by_provider: [
            {
              provider_id: "git_hub_copilot",
              total_tokens: 18_200,
              cost_usd: 0.04,
              has_unpriced: false,
            },
          ],
          has_unpriced: false,
          has_estimated_allocation: false,
        },
      ],
    };

    const { unmount } = render(() => (
      <PopoverView
        snapshot={copilotSnapshot}
        spendSnapshot={copilotSpend}
        uiAppearance={makeAppearance({ tray_focus: "git_hub_copilot" })}
        onOpenSettings={vi.fn()}
      />
    ));
    expect(screen.getByText("Copilot Student")).toBeTruthy();
    expect(screen.getByRole("meter", { name: "GitHub Copilot 31d·Premium quota" })).toBeTruthy();
    unmount();

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(copilotSnapshot);
    vi.spyOn(bridge, "fetchSpendSnapshot").mockResolvedValue(copilotSpend);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(
      makeAppearance({
        tray_focus: "git_hub_copilot",
        menu_bar_display: "icon_full",
        revision: 1,
      }),
    );
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);
    const focusGroup = await screen.findByRole("radiogroup", { name: "Tray icon focus" });
    expect(within(focusGroup).getByRole("radio", { name: "Copilot" })).toBeTruthy();
    expect(screen.getByText(/Copilot 25%/)).toBeTruthy();

    fireEvent.click(screen.getByRole("tab", { name: "Usage & Spend" }));
    await waitFor(() => {
      expect(screen.getByText("GitHub Copilot")).toBeTruthy();
    });
  });

  test("SpendPanel switches 7d/30d/90d via get_spend_snapshot, shows scrubbed token split, and hides idle tok/min", async () => {
    const fetchSpy = vi
      .spyOn(bridge, "fetchSpendSnapshot")
      .mockImplementation(async (_force, _wait, windowDays) =>
        bridge.buildPreviewSpendSnapshot(windowDays ?? 30),
      );

    window.history.replaceState({}, "", "/?window=settings&tab=spend");
    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByTestId("spend-active-rate").textContent).toContain("14.2K tok/min");
      expect(screen.getByTestId("spend-token-split").textContent).toContain("30d split");
      expect(screen.getByTestId("spend-token-split").textContent).toContain("Reasoning");
    });

    const periodGroup = screen.getByRole("radiogroup", { name: "Spend lookback period" });
    fireEvent.click(within(periodGroup).getByRole("radio", { name: "7d" }));
    flush();
    await waitFor(() => {
      expect(fetchSpy).toHaveBeenCalledWith(false, true, 7);
      expect(
        screen.getByTestId("spend-daily-chart").querySelectorAll(".pace-spend-bar-col").length,
      ).toBe(7);
      expect(screen.getByTestId("spend-kpi-grid").getAttribute("data-cols")).toBe("3");
    });

    fireEvent.click(within(periodGroup).getByRole("radio", { name: "90d" }));
    flush();
    await waitFor(() => {
      expect(fetchSpy).toHaveBeenCalledWith(false, true, 90);
      expect(
        screen.getByTestId("spend-daily-chart").querySelectorAll(".pace-spend-bar-col").length,
      ).toBe(90);
    });

    // Focus Dec 6 (has reasoning 80K) -> ArrowLeft to Dec 5 (reasoning = 0 -> omitted).
    const chart = screen.getByTestId("spend-daily-chart");
    fireEvent.focus(chart);
    flush();
    await waitFor(() => {
      const split = screen.getByTestId("spend-token-split").textContent ?? "";
      expect(split).toContain("Dec 6");
      expect(split).toContain("In");
      expect(split).toContain("1.4M");
      expect(split).toContain("Cache write");
      expect(split).toContain("Reasoning");
      expect(split).toContain("80.0K");
    });
    fireEvent.keyDown(chart, { key: "ArrowLeft" });
    flush();
    await waitFor(() => {
      const split = screen.getByTestId("spend-token-split").textContent ?? "";
      expect(split).toContain("Dec 5");
      expect(split).not.toContain("Reasoning");
    });

    // Idle spend (recent_tokens_per_min: null) hides active rate readout completely.
    cleanup();
    render(() => (
      <SpendPanel
        spendSnapshot={{ ...bridge.PREVIEW_SPEND_SNAPSHOT, recent_tokens_per_min: null }}
        showPopoverSpend={false}
        onToggleShowPopoverSpend={() => {}}
      />
    ));
    expect(screen.queryByTestId("spend-active-rate")).toBeNull();
  });

  test("show_tray_tokens defaults off and matches Rust tray preview parity across modes and focus pins", async () => {
    const baseOff = computeTrayPreview(
      bridge.PREVIEW_SNAPSHOT,
      "icon_percent",
      "auto",
      bridge.PREVIEW_SNAPSHOT.captured_at_unix_secs,
      false,
      bridge.PREVIEW_SPEND_SNAPSHOT,
    );
    expect(baseOff.text).toBe("72% !");

    const iconOn = computeTrayPreview(
      bridge.PREVIEW_SNAPSHOT,
      "icon_only",
      "auto",
      bridge.PREVIEW_SNAPSHOT.captured_at_unix_secs,
      true,
      bridge.PREVIEW_SPEND_SNAPSHOT,
    );
    expect(iconOn.text).toBe("18.4M tok");

    const pctOn = computeTrayPreview(
      bridge.PREVIEW_SNAPSHOT,
      "icon_percent",
      "auto",
      bridge.PREVIEW_SNAPSHOT.captured_at_unix_secs,
      true,
      bridge.PREVIEW_SPEND_SNAPSHOT,
    );
    expect(pctOn.text).toBe("72% ! · 18.4M tok");

    const pinnedFullOn = computeTrayPreview(
      bridge.PREVIEW_SNAPSHOT,
      "icon_full",
      "claude_pro",
      bridge.PREVIEW_SNAPSHOT.captured_at_unix_secs,
      true,
      bridge.PREVIEW_SPEND_SNAPSHOT,
    );
    expect(pinnedFullOn.text).toBe("Claude 72% · 3h00m ! · 10.6M tok");

    const noSpendOn = computeTrayPreview(
      bridge.PREVIEW_SNAPSHOT,
      "icon_percent",
      "auto",
      bridge.PREVIEW_SNAPSHOT.captured_at_unix_secs,
      true,
      null,
    );
    expect(noSpendOn.text).toBe("72% !");

    // Isolate Settings Menu Bar preview from the runner OS (macOS supports menu bar titles).
    let macPref = makeAppearance({
      host_platform: "macos",
      effective_theme: "macos",
      tray_title_supported: true,
      menu_bar_display: "icon_only",
      show_tray_tokens: false,
    });
    const fetchAppearanceSpy = vi
      .spyOn(bridge, "fetchUiAppearance")
      .mockImplementation(async () => ({ ...macPref }));
    const updatePrefSpy = vi
      .spyOn(bridge, "updateUiPreferences")
      .mockImplementation(async (patch) => {
        macPref = { ...macPref, ...patch, revision: macPref.revision + 1 };
        return { ...macPref };
      });
    const fetchSpendSpy = vi
      .spyOn(bridge, "fetchSpendSnapshot")
      .mockResolvedValue(bridge.PREVIEW_SPEND_SNAPSHOT);
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);
    const toggle = await screen.findByRole("switch", {
      name: "Show today's tokens in menu bar",
    });
    expect(toggle.getAttribute("aria-checked")).toBe("false");
    fireEvent.click(toggle);
    flush();
    await waitFor(() => {
      expect(toggle.getAttribute("aria-checked")).toBe("true");
      expect(screen.getByText("18.4M tok")).toBeTruthy();
    });
    expect(updatePrefSpy).toHaveBeenCalledWith({ show_tray_tokens: true });

    // Windows keeps menu bar preview icon-only and uses tooltip copy.
    cleanup();
    fetchSpendSpy.mockClear();
    let winPref = makeAppearance({
      host_platform: "windows",
      effective_theme: "windows",
      tray_title_supported: false,
      menu_bar_display: "icon_only",
      show_tray_tokens: false,
    });
    fetchAppearanceSpy.mockImplementation(async () => ({ ...winPref }));
    updatePrefSpy.mockClear().mockImplementation(async (patch) => {
      winPref = { ...winPref, ...patch, revision: winPref.revision + 1 };
      return { ...winPref };
    });

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);
    const winToggle = await screen.findByRole("switch", {
      name: "Show today's tokens in menu bar",
    });
    expect(
      screen.getByText("Include today's compact token count in the tray tooltip (off by default)"),
    ).toBeTruthy();
    expect(winToggle.getAttribute("aria-checked")).toBe("false");
    fireEvent.click(winToggle);
    flush();
    await waitFor(() => {
      expect(fetchSpendSpy).toHaveBeenCalled();
      expect(winToggle.getAttribute("aria-checked")).toBe("true");
      expect(updatePrefSpy).toHaveBeenCalledWith({ show_tray_tokens: true });
      expect(screen.getByText("(icon only)")).toBeTruthy();
    });
    expect(screen.queryByText("18.4M tok")).toBeNull();
  });

  test("detectBrowserPlatform classifies darwin, macOS, Windows, and Linux user agents cleanly", () => {
    const uaSpy = vi.spyOn(window.navigator, "userAgent", "get");
    try {
      const uaCases: Array<[string, bridge.EffectivePlatformTheme]> = [
        ["Mozilla/5.0 (darwin) AppleWebKit/537.36 (KHTML, like Gecko) jsdom/25.0.0", "macos"],
        ["Mozilla/5.0 (Macintosh; Intel Mac OS X 14_5) AppleWebKit/537.36", "macos"],
        ["Mozilla/5.0 (win32) AppleWebKit/537.36 (KHTML, like Gecko) jsdom/25.0.0", "windows"],
        ["Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36", "windows"],
        ["Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36", "linux"],
      ];
      for (const [ua, expected] of uaCases) {
        uaSpy.mockReturnValue(ua);
        expect(bridge.detectBrowserPlatform()).toBe(expected);
      }
    } finally {
      uaSpy.mockRestore();
    }
  });

  test("reopened dedicated Settings restores coordinator active 90d period, accepts live 90d pushes, and syncs explicit 30d switch", async () => {
    const snap90Init = bridge.buildPreviewSpendSnapshot(90);
    const snap90Live: bridge.SpendSnapshot = {
      ...snap90Init,
      today: { ...snap90Init.today, cost_usd: 42.75 },
    };
    const snap30 = bridge.buildPreviewSpendSnapshot(30);

    let pushSpend: ((spend: bridge.SpendSnapshot) => void) | undefined;
    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSettingsTab").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "takePendingSettingsTab").mockResolvedValue(null);
    vi.spyOn(bridge, "subscribeSpendUpdates").mockImplementation(async (handler) => {
      pushSpend = handler;
      return () => {};
    });
    const fetchSpendSpy = vi
      .spyOn(bridge, "fetchSpendSnapshot")
      .mockImplementation(async (_force, _wait, windowDays) =>
        windowDays === undefined ? snap90Init : bridge.buildPreviewSpendSnapshot(windowDays),
      );

    window.history.replaceState({}, "", "/?window=settings&tab=spend");
    render(() => <App />);

    const periodGroup = await screen.findByRole("radiogroup", { name: "Spend lookback period" });
    await waitFor(() => {
      expect(fetchSpendSpy).toHaveBeenCalledWith(false, false);
      expect(
        within(periodGroup).getByRole("radio", { name: "90d" }).getAttribute("aria-checked"),
      ).toBe("true");
      expect(
        screen.getByTestId("spend-daily-chart").querySelectorAll(".pace-spend-bar-col").length,
      ).toBe(90);
      expect(pushSpend).toBeDefined();
    });

    // Live 90d pushes are accepted after reopening dedicated Settings.
    pushSpend?.(snap90Live);
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("spend-kpi-grid").textContent).toContain("$42.75");
    });

    // Mismatched 30d push while on 90d is rejected.
    pushSpend?.(snap30);
    flush();
    await Promise.resolve();
    expect(
      screen.getByTestId("spend-daily-chart").querySelectorAll(".pace-spend-bar-col").length,
    ).toBe(90);

    // Explicitly switching back to 30d registers windowDays=30 with waitForFresh=true, and Refresh keeps 30.
    fireEvent.click(within(periodGroup).getByRole("radio", { name: "30d" }));
    flush();
    await waitFor(() => {
      expect(fetchSpendSpy).toHaveBeenCalledWith(false, true, 30);
      expect(
        within(periodGroup).getByRole("radio", { name: "30d" }).getAttribute("aria-checked"),
      ).toBe("true");
      expect(
        screen.getByTestId("spend-daily-chart").querySelectorAll(".pace-spend-bar-col").length,
      ).toBe(30);
    });

    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    flush();
    await waitFor(() => {
      expect(fetchSpendSpy).toHaveBeenLastCalledWith(true, false, 30);
    });
  });

  test("switching 30d -> 90d -> 30d ignores late 90d responses and mismatched pushes", async () => {
    const snap30 = bridge.buildPreviewSpendSnapshot(30);
    const snap90 = bridge.buildPreviewSpendSnapshot(90);
    let resolveSlow90!: (snap: bridge.SpendSnapshot) => void;
    const slow90 = new Promise<bridge.SpendSnapshot>((resolve) => {
      resolveSlow90 = resolve;
    });
    let pushSpend: ((spend: bridge.SpendSnapshot) => void) | undefined;

    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSettingsTab").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "takePendingSettingsTab").mockResolvedValue(null);
    vi.spyOn(bridge, "subscribeSpendUpdates").mockImplementation(async (handler) => {
      pushSpend = handler;
      return () => {};
    });
    vi.spyOn(bridge, "fetchSpendSnapshot").mockImplementation(async (_force, _wait, windowDays) => {
      if (windowDays === 90) {
        return slow90;
      }
      return snap30;
    });

    window.history.replaceState({}, "", "/?window=settings&tab=spend");
    render(() => <App />);

    const periodGroup = await screen.findByRole("radiogroup", { name: "Spend lookback period" });
    await waitFor(() => {
      expect(
        screen.getByTestId("spend-daily-chart").querySelectorAll(".pace-spend-bar-col").length,
      ).toBe(30);
    });

    fireEvent.click(within(periodGroup).getByRole("radio", { name: "90d" }));
    flush();
    fireEvent.click(within(periodGroup).getByRole("radio", { name: "30d" }));
    flush();

    resolveSlow90(snap90);
    pushSpend?.(snap90);
    await Promise.resolve();
    await Promise.resolve();

    await waitFor(() => {
      expect(
        within(periodGroup).getByRole("radio", { name: "30d" }).getAttribute("aria-checked"),
      ).toBe("true");
      expect(
        screen.getByTestId("spend-daily-chart").querySelectorAll(".pace-spend-bar-col").length,
      ).toBe(30);
    });
  });

  test("switching back to an expired period requests waitForFresh=true and stays refreshing until fresh scan resolves", async () => {
    const snap90Current: bridge.SpendSnapshot = {
      ...bridge.buildPreviewSpendSnapshot(90),
      today_date: "2026-12-21",
      today: { ...bridge.PREVIEW_SPEND_SNAPSHOT.today, cost_usd: 42.5 },
      recent_tokens_per_min: null,
    };
    const snap30Fresh: bridge.SpendSnapshot = {
      ...bridge.buildPreviewSpendSnapshot(30),
      today_date: "2026-12-21",
      today: { ...bridge.PREVIEW_SPEND_SNAPSHOT.today, cost_usd: 42.5 },
      recent_tokens_per_min: null,
    };
    let resolveFresh30!: (snap: bridge.SpendSnapshot) => void;
    const pendingFresh30 = new Promise<bridge.SpendSnapshot>((resolve) => {
      resolveFresh30 = resolve;
    });

    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSettingsTab").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "takePendingSettingsTab").mockResolvedValue(null);
    vi.spyOn(bridge, "subscribeSpendUpdates").mockResolvedValue(() => {});
    const fetchSpendSpy = vi
      .spyOn(bridge, "fetchSpendSnapshot")
      .mockImplementation(async (_force, _waitForFresh, windowDays) => {
        if (windowDays === 30) {
          return pendingFresh30;
        }
        return snap90Current;
      });

    window.history.replaceState({}, "", "/?window=settings&tab=spend");
    render(() => <App />);

    const periodGroup = await screen.findByRole("radiogroup", { name: "Spend lookback period" });
    await waitFor(() => {
      expect(screen.getByTestId("spend-kpi-grid").textContent).toContain("$42.50");
      expect(screen.queryByTestId("spend-active-rate")).toBeNull();
    });

    fireEvent.click(within(periodGroup).getByRole("radio", { name: "30d" }));
    flush();

    // Must request waitForFresh=true and stay refreshing until fresh 30d scan arrives.
    await waitFor(() => {
      expect(fetchSpendSpy).toHaveBeenCalledWith(false, true, 30);
      expect(
        within(periodGroup).getByRole("radio", { name: "30d" }).getAttribute("aria-checked"),
      ).toBe("true");
      const scanningBtn = screen.getByRole("button", { name: "Scanning…" });
      expect((scanningBtn as HTMLButtonElement).disabled).toBe(true);
    });
    // Still shows current Today ($42.50) and idle rate — never flashes stale cached 30d values.
    expect(screen.getByTestId("spend-kpi-grid").textContent).toContain("$42.50");
    expect(screen.queryByTestId("spend-active-rate")).toBeNull();

    resolveFresh30(snap30Fresh);
    await waitFor(() => {
      expect(
        screen.getByTestId("spend-daily-chart").querySelectorAll(".pace-spend-bar-col").length,
      ).toBe(30);
      expect(screen.getByTestId("spend-kpi-grid").textContent).toContain("$42.50");
      expect(screen.queryByTestId("spend-active-rate")).toBeNull();
      const refreshBtn = screen.getByRole("button", { name: "Refresh" });
      expect((refreshBtn as HTMLButtonElement).disabled).toBe(false);
    });
  });

  test("Popover surfaces active and banked reset tokens, hides expired tokens, and shows redeem hint in drawer", async () => {
    const nowSecs = Math.floor(Date.now() / 1000);
    const baseClaude = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "claude_pro");
    const baseCodex = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "chat_gpt_plus");
    const baseGemini = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "google_ultra");
    if (
      !baseClaude ||
      baseClaude.state.status !== "active" ||
      !baseCodex ||
      baseCodex.state.status !== "active" ||
      !baseGemini ||
      baseGemini.state.status !== "active"
    ) {
      throw new Error("Expected active preview providers");
    }

    const snap: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      captured_at_unix_secs: nowSecs,
      active_count: 3,
      degraded_count: 0,
      total_providers: 3,
      bottleneck: null,
      providers: [
        {
          ...baseClaude,
          reset_tokens: {
            available_count: 1,
            usable_now: true,
            requires_limit: false,
            earliest_expires_at_unix_secs: nowSecs + 7_200,
            scope_label: "5h & 7d",
            redeem_hint: "Redeem in Claude Settings → Usage or /limit-reset",
          },
        },
        {
          ...baseCodex,
          reset_tokens: {
            available_count: 2,
            usable_now: false,
            requires_limit: true,
            earliest_expires_at_unix_secs: null,
            scope_label: "Codex limits",
            redeem_hint: "Redeem in ChatGPT Settings → Usage or /usage",
          },
        },
        {
          ...baseGemini,
          reset_tokens: {
            available_count: 1,
            usable_now: true,
            requires_limit: false,
            earliest_expires_at_unix_secs: nowSecs - 5,
            scope_label: "Expired",
            redeem_hint: "Should be hidden",
          },
        },
      ],
    };

    vi.spyOn(bridge, "isTauriRuntime").mockReturnValue(true);
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateNotice").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUpdateInstallState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeSetupUpdated").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeProbeState").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribeFocusWarning").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverAutoHeight").mockResolvedValue(() => {});
    vi.spyOn(bridge, "subscribePopoverManualResize").mockResolvedValue(() => {});
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(snap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));

    render(() => <App />);

    await waitFor(() => {
      const claudeRow = document.querySelector('[data-provider-reset-tokens="claude_pro"]');
      expect(claudeRow?.textContent).toContain("1 reset available");
      expect(claudeRow?.textContent).toContain("5h & 7d");
      expect(claudeRow?.textContent).toContain("exp ");
    });
    const codexRow = document.querySelector('[data-provider-reset-tokens="chat_gpt_plus"]');
    expect(codexRow?.textContent).toContain("2 resets banked");
    expect(codexRow?.textContent).toContain("at limit");
    expect(document.querySelector('[data-provider-reset-tokens="google_ultra"]')).toBeNull();

    const disclosure = document.querySelector(
      '[data-provider-disclosure="claude_pro"]',
    ) as HTMLButtonElement;
    fireEvent.click(disclosure);
    await waitFor(() => {
      const drawerBlock = document.querySelector('[data-drawer-reset-tokens="true"]');
      expect(drawerBlock?.textContent).toContain("Ready to redeem");
      expect(drawerBlock?.textContent).toContain(
        "Redeem in Claude Settings → Usage or /limit-reset",
      );
    });
  });

  test("custom menu bar rules composer adds, edits, removes rules and matches Rust preview parity", async () => {
    const customRules: bridge.MenuBarLayoutRule[] = [
      { token: "pace", when: { kind: "when_pace_at_least", min_severity: "burning_hot" } },
      { token: "resetCountdown", when: { kind: "when_reset_within_secs", max_secs: 14_400 } },
      { token: "resetAbsolute", when: { kind: "always" } },
      { token: "tokensSparkline", when: { kind: "always" } },
    ];
    // PREVIEW_SNAPSHOT captured_at = 1_765_000_000 (2025-12-06 05:46:40 UTC), resets_in_secs = 10_800 (3h 00m) -> 08:46 UTC;
    // at UTC-5 (-18_000s) -> 03:46. Without spend, Claude sparkline [8,12,16,22,29,35,42,48,54,61,67,72] tail 8 = [29,35,42,48,54,61,67,72].
    const previewNoSpend = computeTrayPreview(
      bridge.PREVIEW_SNAPSHOT,
      "custom",
      "auto",
      bridge.PREVIEW_SNAPSHOT.captured_at_unix_secs,
      false,
      null,
      customRules,
      -18_000,
    );
    expect(previewNoSpend.text).toBe("72% ▲ · 3h 00m · 03:46 · ▄▄▅▆▆▇██");

    // When no rule matches and no anomalies exist, custom text is empty.
    const quietPreview = computeTrayPreview(
      bridge.PREVIEW_SNAPSHOT,
      "custom",
      "auto",
      bridge.PREVIEW_SNAPSHOT.captured_at_unix_secs,
      false,
      null,
      [{ token: "pace", when: { kind: "when_used_at_least", min_used_percent: 90 } }],
      0,
    );
    expect(quietPreview.text).toBe("");

    // Sanitizer clamps min_used_percent to 0..=100 and caps rule count at MAX_MENU_BAR_RULES.
    const sanitized = bridge.sanitizeMenuBarRules(
      Array.from({ length: 10 }, () => ({
        token: "pace",
        when: { kind: "when_used_at_least", min_used_percent: 180 },
      })),
    );
    expect(sanitized).toHaveLength(bridge.MAX_MENU_BAR_RULES);
    expect(sanitized[0]?.when).toEqual({ kind: "when_used_at_least", min_used_percent: 100 });

    // Interactive composer test in Settings -> Menu Bar.
    let pref = makeAppearance({
      host_platform: "macos",
      effective_theme: "macos",
      tray_title_supported: true,
      menu_bar_display: "icon_only",
      menu_bar_rules: bridge.defaultMenuBarRules(),
    });
    vi.spyOn(bridge, "fetchUiAppearance").mockImplementation(async () => ({ ...pref }));
    const updatePrefSpy = vi
      .spyOn(bridge, "updateUiPreferences")
      .mockImplementation(async (patch) => {
        pref = {
          ...pref,
          ...patch,
          menu_bar_rules:
            patch.menu_bar_rules !== undefined
              ? bridge.sanitizeMenuBarRules(patch.menu_bar_rules)
              : pref.menu_bar_rules,
          revision: pref.revision + 1,
        };
        return { ...pref };
      });
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);

    const displayGroup = await screen.findByRole("radiogroup", { name: "Menu bar display" });
    fireEvent.click(within(displayGroup).getByRole("radio", { name: "Custom" }));
    flush();

    const composer = await screen.findByTestId("menubar-rules-composer");
    expect(updatePrefSpy).toHaveBeenCalledWith({ menu_bar_display: "custom" });
    // Default rule 1 (Pace >= 70%) matches Claude at 72% burning_hot -> "72% ▲".
    await waitFor(() => {
      expect(document.querySelector(".pace-menubar-preview")?.textContent).toContain("72% ▲");
    });

    // Add a 3rd rule (defaults to unused token resetAbsolute with Always).
    fireEvent.click(within(composer).getByRole("button", { name: "Add rule" }));
    flush();
    await waitFor(() => {
      expect(screen.getByTestId("menubar-rule-2")).toBeTruthy();
    });

    // Switch rule 3 token to tokensSparkline and confirm sparkline appears in live preview.
    const rule3Token = screen.getByLabelText("Rule 3 token") as HTMLSelectElement;
    fireEvent.change(rule3Token, { target: { value: "tokensSparkline" } });
    flush();
    await waitFor(() => {
      const previewSpan = document.querySelector<HTMLElement>(".pace-menubar-preview .truncate");
      const text = previewSpan?.textContent ?? "";
      expect(text).toContain("72% ▲ · ");
      expect(/[▁▂▃▄▅▆▇█]{3,8}/.test(text)).toBe(true);
      expect(previewSpan?.getAttribute("title")).toBe(text);
    });

    // Raise rule 1 threshold above 72% so Pace drops out of live preview.
    const rule1Pct = screen.getByLabelText("Rule 1 minimum percent") as HTMLInputElement;
    fireEvent.change(rule1Pct, { target: { value: "100" } });
    flush();
    await waitFor(() => {
      expect(document.querySelector(".pace-menubar-preview")?.textContent).not.toContain("72% ▲");
    });

    // Out-of-range input that clamps to the already-stored value (100) still syncs visual input.
    fireEvent.change(rule1Pct, { target: { value: "180" } });
    flush();
    expect(rule1Pct.value).toBe("100");

    // Cleared reset-minutes input that clamps to the already-stored default (60) syncs visual input.
    const rule2Mins = screen.getByLabelText("Rule 2 reset minutes") as HTMLInputElement;
    expect(rule2Mins.value).toBe("60");
    fireEvent.change(rule2Mins, { target: { value: "" } });
    flush();
    expect(rule2Mins.value).toBe("60");

    // Removing the last rule (rule 3) restores focus to the previous rule's Remove button (rule 2).
    const removeRule3 = screen.getByRole("button", { name: "Remove rule 3" });
    removeRule3.focus();
    fireEvent.click(removeRule3);
    flush();
    await waitFor(() => {
      expect(screen.queryByTestId("menubar-rule-2")).toBeNull();
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "Remove rule 2" }));
    });

    // Remove remaining rules down to empty and verify focus lands on Add rule with no preview title.
    const removeRule2 = screen.getByRole("button", { name: "Remove rule 2" });
    removeRule2.focus();
    fireEvent.click(removeRule2);
    flush();
    await waitFor(() => {
      expect(screen.queryByTestId("menubar-rule-1")).toBeNull();
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "Remove rule 1" }));
    });

    const removeRule1 = screen.getByRole("button", { name: "Remove rule 1" });
    removeRule1.focus();
    fireEvent.click(removeRule1);
    flush();
    await waitFor(() => {
      expect(screen.queryByTestId("menubar-rule-0")).toBeNull();
      expect(document.activeElement).toBe(
        within(composer).getByRole("button", { name: "Add rule" }),
      );
      const previewSpan = document.querySelector<HTMLElement>(".pace-menubar-preview .truncate");
      expect(previewSpan?.textContent).toBe("(icon only)");
      expect(previewSpan?.getAttribute("title")).toBeNull();
    });
  });

  test("notify_on_reset switch defaults checked and toggles notify_on_reset preference", async () => {
    let pref = makeAppearance({
      host_platform: "macos",
      effective_theme: "macos",
      tray_title_supported: true,
      notify_on_reset: true,
    });
    vi.spyOn(bridge, "fetchUiAppearance").mockImplementation(async () => ({ ...pref }));
    const updatePrefSpy = vi
      .spyOn(bridge, "updateUiPreferences")
      .mockImplementation(async (patch) => {
        pref = { ...pref, ...patch, revision: pref.revision + 1 };
        return { ...pref };
      });
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});

    expect(bridge.defaultPreviewUiAppearance().notify_on_reset).toBe(true);
    expect(bridge.normalizeUiAppearance({}).notify_on_reset).toBe(true);
    expect(bridge.normalizeUiAppearance({ notify_on_reset: false }).notify_on_reset).toBe(false);

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);
    await screen.findByRole("heading", { name: "Menu Bar", level: 1 });
    expect(screen.queryByRole("switch", { name: "Reset and expiry notifications" })).toBeNull();

    // Searching for notifications lands on General, where the switch lives.
    const searchbox = screen.getByRole("searchbox", { name: "Search Settings" });
    fireEvent.input(searchbox, {
      target: { value: "reset notifications" },
    });
    const toggle = await screen.findByRole("switch", {
      name: "Reset and expiry notifications",
    });
    expect(screen.getByRole("heading", { name: "General", level: 1 })).toBeTruthy();
    expect(screen.getByText("Notifications")).toBeTruthy();
    expect(
      screen.getByText(
        "Send a desktop notification when a constrained quota window resets or banked reset tokens expire within 48 hours",
      ),
    ).toBeTruthy();
    expect(toggle.getAttribute("aria-checked")).toBe("true");

    fireEvent.click(toggle);
    flush();
    await waitFor(() => {
      expect(updatePrefSpy).toHaveBeenCalledWith({ notify_on_reset: false });
      expect(toggle.getAttribute("aria-checked")).toBe("false");
    });

    fireEvent.click(toggle);
    flush();
    await waitFor(() => {
      expect(updatePrefSpy).toHaveBeenCalledWith({ notify_on_reset: true });
      expect(toggle.getAttribute("aria-checked")).toBe("true");
    });

    fireEvent.input(searchbox, { target: { value: "" } });
    flush();
    fireEvent.click(await screen.findByRole("tab", { name: "Menu Bar" }));
    flush();
    await screen.findByRole("heading", { name: "Menu Bar", level: 1 });
    fireEvent.input(searchbox, { target: { value: "expiry" } });
    flush();
    await screen.findByRole("switch", { name: "Reset and expiry notifications" });
    expect(screen.getByRole("heading", { name: "General", level: 1 })).toBeTruthy();
  });

  test("multi-account fleet cards render Active vs Read-only, deduplicate filter rail with worst severity, isolate trace drawers, hand off exact-account warning, and deduplicate Settings Providers", async () => {
    const now = 1_765_000_000;
    const claudePersonal: ProviderSnapshot = {
      id: "claude_pro",
      display_name: "Claude Pro",
      short_code: "Claude",
      account_label: "Personal",
      account_active: true,
      source_health: "live_local",
      detected_path: "/home/dev/.claude",
      state: {
        status: "active",
        plan_label: "Claude Pro",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.25,
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            resets_at_unix_secs: now + 9_000,
            pace: { kind: "on_pace", headroom: 0.25 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [5, 10, 15, 25],
        top_attribution: {
          top_project: "personal-app",
          top_model: "claude-sonnet-4-6",
          cache_hit_ratio: 0.6,
        },
      },
      last_attempt: null,
      reset_tokens: null,
    };
    const claudeWork: ProviderSnapshot = {
      id: "claude_pro",
      display_name: "Claude Pro",
      short_code: "Claude",
      account_label: "Work",
      account_active: false,
      source_health: "snapshot_cache",
      detected_path: "/home/dev/.claude",
      state: {
        status: "active",
        plan_label: "Claude Max",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 1.0,
            elapsed: 0.4,
            window_secs: 18_000,
            resets_in_secs: 10_800,
            resets_at_unix_secs: now + 10_800,
            pace: { kind: "exhausted" },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [20, 50, 80, 100],
        top_attribution: {
          top_project: "work-monorepo",
          top_model: "claude-opus-4-6",
          cache_hit_ratio: 0.72,
        },
      },
      last_attempt: null,
      reset_tokens: null,
    };
    const googleSingle = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "google_ultra")!;
    const multiSnap: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: now,
      evaluated_at_unix_secs: null,
      active_count: 3,
      degraded_count: 0,
      total_providers: 3,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 100,
        resets_in_secs: 10_800,
        pace: { kind: "exhausted" },
        plan_label: "Claude Max",
        account_label: "Work",
        source_health: "snapshot_cache",
        observed_at_unix_secs: now,
        observation_id: "obs-workdeadbeef",
        resets_at_unix_secs: now + 10_800,
        used_ppm: 1_000_000,
        window_secs: 18_000,
      },
      providers: [claudePersonal, claudeWork, googleSingle],
    };

    let focusCb: ((target: bridge.FocusWarningTarget) => void) | null = null;
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(multiSnap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));
    vi.spyOn(bridge, "subscribeFocusWarning").mockImplementation(async (cb) => {
      focusCb = cb;
      return () => {};
    });

    const { unmount } = render(() => <App />);

    // Deduplicated filter rail has All, Claude (with worst severity crit dot), Gemini.
    await waitFor(() => {
      const filterNav = screen.getByRole("navigation", { name: "Filter providers" });
      const pills = within(filterNav).getAllByRole("button");
      expect(pills.map((btn) => btn.textContent?.trim())).toEqual(["All", "Claude", "Gemini"]);
      const claudeDot = pills[1]?.querySelector(".pace-f-dot");
      expect(claudeDot?.getAttribute("data-severity")).toBe("crit");
    });

    // Fleet card group shows header count, Active vs Read-only badges, and zero rotation buttons.
    const fleet = document.querySelector('[data-provider-fleet="claude_pro"]');
    expect(fleet).not.toBeNull();
    expect(fleet?.textContent).toContain("2 accounts");
    expect(fleet?.textContent).toContain("Personal");
    expect(fleet?.textContent).toContain("Work");
    expect(fleet?.querySelector('[data-account-state="active"]')?.textContent).toBe("Active");
    expect(fleet?.querySelector('[data-account-state="readonly"]')?.textContent).toBe("Read-only");
    expect(fleet?.textContent?.toLowerCase()).not.toContain("switch account");
    expect(fleet?.textContent?.toLowerCase()).not.toContain("rotate");

    // Single-account Google Ultra keeps its exact existing single-account layout & DOM attributes.
    expect(document.querySelector('[data-provider-fleet="google_ultra"]')).toBeNull();
    expect(document.querySelector('[data-provider-section="google_ultra"]')).not.toBeNull();
    expect(document.querySelector('[data-provider-disclosure="google_ultra"]')).not.toBeNull();

    // Independent trace drawers: expanding Personal does NOT expand Work.
    const personalBtn = document.querySelector(
      '[data-provider-account-disclosure="claude_pro::Personal"]',
    ) as HTMLButtonElement;
    const workBtn = document.querySelector(
      '[data-provider-account-disclosure="claude_pro::Work"]',
    ) as HTMLButtonElement;
    expect(personalBtn).not.toBeNull();
    expect(workBtn).not.toBeNull();
    expect(personalBtn.textContent).not.toContain("· Claude Pro");
    expect(workBtn.textContent).toContain("· Claude Max");
    fireEvent.click(personalBtn);
    await waitFor(() => {
      expect(personalBtn.getAttribute("aria-expanded")).toBe("true");
      expect(workBtn.getAttribute("aria-expanded")).toBe("false");
    });

    // Collapse Personal, then trigger exact-account focus handoff for Work.
    fireEvent.click(personalBtn);
    await waitFor(() => {
      expect(personalBtn.getAttribute("aria-expanded")).toBe("false");
    });
    expect(focusCb).not.toBeNull();
    focusCb!({
      provider_id: "claude_pro",
      account_label: "Work",
      window_kind: "rolling_5h",
      pool_label: null,
      observation_id: "obs-workdeadbeef",
      used_percent: 100,
      used_ppm: 1_000_000,
      window_secs: 18_000,
      observed_at_unix_secs: now,
      resets_at_unix_secs: now + 10_800,
      resets_in_secs: 10_800,
      pace_kind: "exhausted",
    });
    await waitFor(() => {
      expect(workBtn.getAttribute("aria-expanded")).toBe("true");
      expect(personalBtn.getAttribute("aria-expanded")).toBe("false");
      const workSection = document.querySelector(
        '[data-provider-account-section="claude_pro::Work"]',
      );
      expect(workSection?.querySelector('[data-highlighted="true"]')).not.toBeNull();
      const personalSection = document.querySelector(
        '[data-provider-account-section="claude_pro::Personal"]',
      );
      expect(personalSection?.querySelector('[data-highlighted="true"]')).toBeNull();
    });

    // Live Settings tray preview pinned to Claude excludes inactive Work sibling from Layer 0 bottleneck
    // (picks active Personal 25% OnPace while surfacing Work's stale count as ~1).
    const pinnedPreview = computeTrayPreview(multiSnap, "icon_percent", "claude_pro", now);
    expect(pinnedPreview.text).toBe("25% ~1");
    expect(pinnedPreview.top.severity).toBe("ok");

    unmount();

    // Settings -> Providers deduplicates Claude Pro into a single row showing "2 accounts".
    window.history.replaceState({}, "", "/?window=settings&tab=providers");
    render(() => <App />);
    await waitFor(() => {
      const claudeRows = document.querySelectorAll('[data-settings-provider-row="claude_pro"]');
      expect(claudeRows).toHaveLength(1);
      expect(claudeRows[0]?.textContent).toContain("2 accounts");
    });
  });

  async function openScrubbedClaudeTrace(initial: DashboardSnapshot) {
    let pushSnapshot!: (next: DashboardSnapshot) => void;
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (handler) => {
      pushSnapshot = handler;
      return () => {};
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(initial);
    render(() => <App />);
    fireEvent.click(await screen.findByRole("button", { name: /^Follow Claude/ }));
    await waitFor(() =>
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "Claude Pro" })),
    );
    const slider = screen.getByRole("slider", { name: "Scrub Claude allowance history" });
    slider.focus();
    fireEvent.input(slider, { target: { value: "7" } });
    flush();
    const reading = screen.getByText(/41% · Offline gap/).textContent!;
    const timestamp = slider.getAttribute("aria-valuetext");
    expect(timestamp).toBeTruthy();
    return { pushSnapshot, slider, timestamp, reading };
  }

  test.each([
    [null, "Personal"],
    ["Personal", null],
  ])(
    "keeps the focused trace and scrubbed timestamp when a lone label changes from %s to %s",
    async (before, after) => {
      const initial = structuredClone(bridge.PREVIEW_SNAPSHOT);
      const account = initial.providers.find((p) => p.id === "claude_pro")!;
      account.account_label = before;
      initial.bottleneck!.account_label = before;
      const { pushSnapshot, slider, timestamp, reading } = await openScrubbedClaudeTrace(initial);

      const next = structuredClone(initial);
      const refreshed = next.providers.find((p) => p.id === "claude_pro")!;
      if (refreshed.state.status !== "active") throw new Error("Expected active Claude fixture");
      next.bottleneck = null;
      refreshed.account_label = after;
      refreshed.state.allowance_history!.shift();
      pushSnapshot(next);
      flush();

      expect(screen.queryByRole("button", { name: "Hide Claude trace" })).toBeTruthy();
      expect(screen.getByText(after ?? "Account unknown")).toBeTruthy();
      expect(document.querySelector('[data-highlighted="true"]')?.textContent).toContain("5h");
      expect(
        screen.queryByRole("button", { name: "Copy Claude observation reference" }),
      ).toBeNull();
      expect(screen.getByRole("slider", { name: "Scrub Claude allowance history" })).toBe(slider);
      expect(document.activeElement).toBe(slider);
      expect((slider as HTMLInputElement).value).toBe("6");
      expect(slider.getAttribute("aria-valuetext")).toBe(timestamp);
      expect(screen.getByText(reading)).toBeTruthy();
    },
  );

  test("keeps the focused trace and scrubbed timestamp when a sibling account appears and disappears", async () => {
    const initial = bridge.PREVIEW_SNAPSHOT;
    const personal = initial.providers.find((p) => p.id === "claude_pro")!;
    const work = { ...personal, account_label: "Work", account_active: false };
    const { pushSnapshot, slider, timestamp, reading } = await openScrubbedClaudeTrace(initial);
    for (const fleet of [true, false]) {
      const next = structuredClone(initial);
      const account = next.providers.find((p) => p.id === "claude_pro")!;
      if (account.state.status !== "active") throw new Error("Expected active Claude fixture");
      account.state.allowance_history!.splice(0, fleet ? 1 : 2);
      if (fleet) {
        next.providers.unshift(work);
        next.active_count++;
        next.total_providers++;
      }
      pushSnapshot(next);
      flush();
      const scope = fleet ? "Claude Personal" : "Claude";
      expect(screen.getByRole("button", { name: `Hide ${scope} trace` })).toBeTruthy();
      expect(screen.getByRole("slider", { name: `Scrub ${scope} allowance history` })).toBe(slider);
      expect(document.activeElement).toBe(slider);
      expect((slider as HTMLInputElement).value).toBe(fleet ? "6" : "5");
      expect(
        document
          .querySelector('[data-highlighted="true"] [role="meter"]')
          ?.getAttribute("aria-label"),
      ).toBe(`${scope} 5h quota`);
      expect(slider.getAttribute("aria-valuetext")).toBe(timestamp);
      expect(screen.getByText(reading)).toBeTruthy();
    }
  });

  test("keeps a sibling drawer open when that account drops out for one refresh and returns", async () => {
    const initial = structuredClone(bridge.PREVIEW_SNAPSHOT);
    const personal = initial.providers.find((p) => p.id === "claude_pro")!;
    const work = structuredClone(personal);
    work.account_label = "Work";
    work.account_active = false;
    initial.providers.unshift(work);
    initial.active_count++;
    initial.total_providers++;

    let pushSnapshot: ((next: DashboardSnapshot) => void) | undefined;
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (handler) => {
      pushSnapshot = handler;
      return () => {};
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(initial);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);

    render(() => <App />);
    fireEvent.click(await screen.findByRole("button", { name: "Show Claude Work trace" }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Hide Claude Work trace" })).toBeTruthy();
      expect(pushSnapshot).toBeDefined();
    });

    // Drop Work for one poll (2 -> 1), then restore it (1 -> 2).
    const onlyPersonal = structuredClone(initial);
    onlyPersonal.providers = onlyPersonal.providers.filter(
      (p) => !(p.id === "claude_pro" && p.account_label === "Work"),
    );
    onlyPersonal.active_count--;
    onlyPersonal.total_providers--;
    pushSnapshot?.(onlyPersonal);
    flush();
    expect(screen.queryByRole("button", { name: "Hide Claude Work trace" })).toBeNull();

    pushSnapshot?.(structuredClone(initial));
    flush();
    expect(screen.getByRole("button", { name: "Hide Claude Work trace" })).toBeTruthy();
  });

  test("keeps an unlabelled sibling drawer open across [null, Work] -> [Work] -> [null, Work]", async () => {
    const initial = structuredClone(bridge.PREVIEW_SNAPSHOT);
    const unlabelled = initial.providers.find((p) => p.id === "claude_pro")!;
    unlabelled.account_label = null;
    initial.bottleneck!.account_label = null;
    const work = structuredClone(unlabelled);
    work.account_label = "Work";
    work.account_active = false;
    initial.providers.push(work);
    initial.active_count++;
    initial.total_providers++;

    let pushSnapshot: ((next: DashboardSnapshot) => void) | undefined;
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (handler) => {
      pushSnapshot = handler;
      return () => {};
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(initial);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);

    render(() => <App />);
    fireEvent.click(await screen.findByRole("button", { name: "Show Claude Account trace" }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Hide Claude Account trace" })).toBeTruthy();
      expect(pushSnapshot).toBeDefined();
    });

    const onlyWork = structuredClone(initial);
    onlyWork.providers = onlyWork.providers.filter(
      (p) => !(p.id === "claude_pro" && p.account_label == null),
    );
    onlyWork.active_count--;
    onlyWork.total_providers--;
    pushSnapshot?.(onlyWork);
    flush();
    expect(screen.queryByRole("button", { name: "Hide Claude Account trace" })).toBeNull();

    pushSnapshot?.(structuredClone(initial));
    flush();
    expect(screen.getByRole("button", { name: "Hide Claude Account trace" })).toBeTruthy();
  });

  test("keeps distinct rows when [null] aliases to [Personal] and later coexists with [null, Personal]", async () => {
    const initial = structuredClone(bridge.PREVIEW_SNAPSHOT);
    const lone = initial.providers.find((p) => p.id === "claude_pro")!;
    lone.account_label = null;
    initial.bottleneck!.account_label = null;
    const { pushSnapshot, slider, timestamp, reading } = await openScrubbedClaudeTrace(initial);

    const labelled = structuredClone(initial);
    const labelledClaude = labelled.providers.find((p) => p.id === "claude_pro")!;
    if (labelledClaude.state.status !== "active") throw new Error("Expected active Claude");
    labelledClaude.account_label = "Personal";
    labelled.bottleneck!.account_label = "Personal";
    labelledClaude.state.allowance_history!.shift();
    pushSnapshot(labelled);
    flush();

    expect(screen.getByRole("slider", { name: "Scrub Claude allowance history" })).toBe(slider);
    expect(document.activeElement).toBe(slider);

    // Coexistence: both null and Personal appear together with distinct row keys; Personal keeps focus.
    const both = structuredClone(labelled);
    const unlabelledSibling = structuredClone(labelledClaude);
    unlabelledSibling.account_label = null;
    unlabelledSibling.account_active = false;
    both.providers.push(unlabelledSibling);
    both.active_count++;
    both.total_providers++;
    pushSnapshot(both);
    flush();

    expect(screen.getByRole("button", { name: "Hide Claude Personal trace" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Show Claude Account trace" })).toBeTruthy();
    expect(screen.getByRole("slider", { name: "Scrub Claude Personal allowance history" })).toBe(
      slider,
    );
    expect(document.activeElement).toBe(slider);
    expect(slider.getAttribute("aria-valuetext")).toBe(timestamp);
    expect(screen.getByText(reading)).toBeTruthy();
  });

  test("open fleet trace drawer scrubIndex and focus survive background refresh when an unrelated provider connects, and Settings Providers row preserves focus", async () => {
    const now = 1_765_000_000;
    const claudePersonal: ProviderSnapshot = {
      id: "claude_pro",
      display_name: "Claude Pro",
      short_code: "Claude",
      account_label: "Personal",
      account_active: true,
      source_health: "live_local",
      detected_path: "/home/dev/.claude",
      state: {
        status: "active",
        plan_label: "Claude Pro",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.25,
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            resets_at_unix_secs: now + 9_000,
            pace: { kind: "on_pace", headroom: 0.25 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [5, 10, 15, 25],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    };
    const claudeWork: ProviderSnapshot = {
      ...claudePersonal,
      account_label: "Work",
      account_active: false,
      source_health: "snapshot_cache",
      state: {
        status: "active",
        plan_label: "Claude Max",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.65,
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            resets_at_unix_secs: now + 9_000,
            pace: { kind: "burning_hot", overrun_ratio: 1.3, projected_exhaustion_secs: 4_800 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [20, 40, 60, 65],
        top_attribution: null,
      },
    };
    const grokUnconfigured: ProviderSnapshot = {
      id: "grok_ultra",
      display_name: "Grok Ultra",
      short_code: "Grok",
      account_label: null,
      account_active: null,
      source_health: "missing",
      detected_path: null,
      state: { status: "unconfigured", hint: "Not configured" },
      last_attempt: null,
      reset_tokens: null,
    };
    const grokActive: ProviderSnapshot = {
      ...grokUnconfigured,
      source_health: "live_local",
      state: {
        status: "active",
        plan_label: "Grok Ultra",
        windows: [
          {
            kind: "weekly_7d",
            pool_label: null,
            used: 0.15,
            elapsed: 0.4,
            window_secs: 604_800,
            resets_in_secs: 362_880,
            resets_at_unix_secs: now + 362_880,
            pace: { kind: "on_pace", headroom: 0.25 },
            observed_at_unix_secs: now + 30,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [5, 15],
        top_attribution: null,
      },
    };
    const initialSnap: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: now,
      evaluated_at_unix_secs: null,
      active_count: 2,
      degraded_count: 0,
      total_providers: 3,
      bottleneck: null,
      providers: [claudePersonal, claudeWork, grokUnconfigured],
    };
    const claudePersonalRefreshed = structuredClone(claudePersonal);
    if (claudePersonalRefreshed.state.status === "active") {
      const win = claudePersonalRefreshed.state.windows[0];
      if (win) {
        win.used = 0.28;
        win.observed_at_unix_secs = now + 30;
      }
    }
    const claudeWorkRefreshed = structuredClone(claudeWork);
    if (claudeWorkRefreshed.state.status === "active") {
      const win = claudeWorkRefreshed.state.windows[0];
      if (win) {
        win.used = 0.68;
        win.observed_at_unix_secs = now + 30;
      }
    }
    const refreshedSnap: DashboardSnapshot = {
      ...initialSnap,
      captured_at_unix_secs: now + 30,
      active_count: 3,
      providers: [claudePersonalRefreshed, claudeWorkRefreshed, grokActive],
    };

    let pushSnapshot: ((next: DashboardSnapshot) => void) | null = null;
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(initialSnap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue({
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: [
        {
          provider: "claude_pro",
          display_name: "Claude Pro",
          site_label: "claude.ai",
          syncing: false,
          state: { kind: "connected", last_sync_unix: now, note: null },
        },
      ],
    });
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (cb) => {
      pushSnapshot = cb;
      return () => {};
    });

    const { unmount } = render(() => <App />);

    const personalBtn = await waitFor(() => {
      const btn = document.querySelector<HTMLButtonElement>(
        '[data-provider-account-disclosure="claude_pro::Personal"]',
      );
      expect(btn).not.toBeNull();
      return btn!;
    });
    fireEvent.click(personalBtn);

    const sliderBefore = await screen.findByRole("slider", {
      name: "Scrub Claude Pro Personal activity history",
    });
    fireEvent.input(sliderBefore, { target: { value: "1" } });
    sliderBefore.focus();
    await waitFor(() => {
      expect(screen.getByText("Bucket 2/4 · 10% of peak")).toBeTruthy();
      expect(document.activeElement).toBe(sliderBefore);
    });

    expect(pushSnapshot).not.toBeNull();
    pushSnapshot!(refreshedSnap);

    await waitFor(() => {
      expect(document.querySelector('[data-provider-section="grok_ultra"]')).not.toBeNull();
      const personalSection = document.querySelector(
        '[data-provider-account-section="claude_pro::Personal"]',
      );
      expect(personalSection?.textContent).toContain("28%");
    });
    const personalBtnAfter = document.querySelector<HTMLButtonElement>(
      '[data-provider-account-disclosure="claude_pro::Personal"]',
    );
    const sliderAfter = screen.getByRole("slider", {
      name: "Scrub Claude Pro Personal activity history",
    });
    expect(personalBtnAfter).toBe(personalBtn);
    expect(sliderAfter).toBe(sliderBefore);
    expect(screen.getByText("Bucket 2/4 · 10% of peak")).toBeTruthy();
    expect(document.activeElement).toBe(sliderBefore);

    unmount();

    // Settings -> Providers row button must also keep identity & focus across background refresh.
    window.history.replaceState({}, "", "/?window=settings&tab=providers");
    pushSnapshot = null;
    render(() => <App />);
    const syncBtnBefore = await screen.findByRole("button", { name: "Sync Claude Pro" });
    syncBtnBefore.focus();
    expect(document.activeElement).toBe(syncBtnBefore);

    expect(pushSnapshot).not.toBeNull();
    pushSnapshot!(refreshedSnap);

    await waitFor(() => {
      const grokRow = document.querySelector('[data-settings-provider-row="grok_ultra"]');
      expect(grokRow?.textContent).toContain("Live via local CLI");
    });
    const syncBtnAfter = screen.getByRole("button", { name: "Sync Claude Pro" });
    expect(syncBtnAfter).toBe(syncBtnBefore);
    expect(document.activeElement).toBe(syncBtnBefore);

    // Direct PopoverView check without store reconciliation: freshly cloned ProviderSnapshot
    // objects must still preserve exact account <button>/<input> DOM identity, scrubIndex, and focus.
    cleanup();
    const [directSnap, setDirectSnap] = createSignal<DashboardSnapshot>(
      structuredClone(initialSnap),
    );
    render(() => (
      <PopoverView
        snapshot={directSnap()}
        uiAppearance={makeAppearance({ revision: 1 })}
        nowUnix={now}
        onOpenSettings={() => {}}
      />
    ));
    const directPersonalBtn = document.querySelector<HTMLButtonElement>(
      '[data-provider-account-disclosure="claude_pro::Personal"]',
    );
    expect(directPersonalBtn).not.toBeNull();
    fireEvent.click(directPersonalBtn!);
    flush();
    const directSliderBefore = screen.getByRole("slider", {
      name: "Scrub Claude Pro Personal activity history",
    });
    fireEvent.input(directSliderBefore, { target: { value: "1" } });
    flush();
    directSliderBefore.focus();
    expect(screen.getByText("Bucket 2/4 · 10% of peak")).toBeTruthy();
    expect(document.activeElement).toBe(directSliderBefore);

    setDirectSnap(structuredClone(refreshedSnap));
    flush();

    const directPersonalSection = document.querySelector(
      '[data-provider-account-section="claude_pro::Personal"]',
    );
    expect(directPersonalSection?.textContent).toContain("28%");
    const directPersonalBtnAfter = document.querySelector<HTMLButtonElement>(
      '[data-provider-account-disclosure="claude_pro::Personal"]',
    );
    const directSliderAfter = screen.getByRole("slider", {
      name: "Scrub Claude Pro Personal activity history",
    });
    expect(directPersonalBtnAfter).toBe(directPersonalBtn);
    expect(directSliderAfter).toBe(directSliderBefore);
    expect(screen.getByText("Bucket 2/4 · 10% of peak")).toBeTruthy();
    expect(document.activeElement).toBe(directSliderBefore);
  });

  test("computeTrayPreview Auto explanation distinguishes sibling non-stale failure from same-provider bottleneck", () => {
    const now = 1_765_000_000;
    const claudePersonalFailed: ProviderSnapshot = {
      id: "claude_pro",
      display_name: "Claude Pro",
      short_code: "Claude",
      account_label: "Personal",
      account_active: true,
      source_health: "live_local",
      detected_path: "/home/dev/.claude",
      state: {
        status: "active",
        plan_label: "Claude Pro",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.2,
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            resets_at_unix_secs: now + 9_000,
            pace: { kind: "on_pace", headroom: 0.3 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [10, 20],
        top_attribution: null,
      },
      last_attempt: {
        kind: "auth_expired",
        attempted_at_unix_secs: now,
        detail: "OAuth token expired",
        retry_after_unix_secs: null,
      },
      reset_tokens: null,
    };
    const claudeWorkBottleneck: ProviderSnapshot = {
      id: "claude_pro",
      display_name: "Claude Pro",
      short_code: "Claude",
      account_label: "Work",
      account_active: false,
      source_health: "live_local",
      detected_path: "/home/dev/.claude",
      state: {
        status: "active",
        plan_label: "Claude Max",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.92,
            elapsed: 0.3,
            window_secs: 18_000,
            resets_in_secs: 12_600,
            resets_at_unix_secs: now + 12_600,
            pace: { kind: "burning_hot", overrun_ratio: 3.0, projected_exhaustion_secs: 600 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [50, 92],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    };
    const snap: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: now,
      evaluated_at_unix_secs: null,
      active_count: 2,
      degraded_count: 0,
      total_providers: 2,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 92,
        resets_in_secs: 12_600,
        pace: { kind: "burning_hot", overrun_ratio: 3.0, projected_exhaustion_secs: 600 },
        plan_label: "Claude Max",
        account_label: "Work",
        source_health: "live_local",
        observed_at_unix_secs: now,
        observation_id: "obs-work92000001",
        resets_at_unix_secs: now + 12_600,
        used_ppm: 920_000,
        window_secs: 18_000,
      },
      providers: [claudePersonalFailed, claudeWorkBottleneck],
    };

    const preview = computeTrayPreview(snap, "icon_full", "auto", now);
    expect(preview.explain).toContain("1 needing attention");
    expect(preview.explain).not.toContain("1 stale");
  });

  test("PopoverView isolates parent web-connector disconnect_incomplete to active account row, not read-only siblings", async () => {
    const now = 1_765_000_000;
    const claudePersonal: ProviderSnapshot = {
      id: "claude_pro",
      display_name: "Claude Pro",
      short_code: "Claude",
      account_label: "Personal",
      account_active: true,
      source_health: "web_session",
      detected_path: null,
      state: {
        status: "active",
        plan_label: "Claude Pro",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.3,
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            resets_at_unix_secs: now + 9_000,
            pace: { kind: "on_pace", headroom: 0.2 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [10, 30],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    };
    const claudeWorkReadOnly: ProviderSnapshot = {
      ...claudePersonal,
      account_label: "Work",
      account_active: false,
      source_health: "snapshot_cache",
      state: {
        status: "active",
        plan_label: "Claude Max",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.45,
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            resets_at_unix_secs: now + 9_000,
            pace: { kind: "on_pace", headroom: 0.05 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [20, 45],
        top_attribution: null,
      },
    };
    const snap: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: now,
      evaluated_at_unix_secs: null,
      active_count: 2,
      degraded_count: 0,
      total_providers: 2,
      bottleneck: null,
      providers: [claudePersonal, claudeWorkReadOnly],
    };

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(snap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue({
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: [
        {
          provider: "claude_pro",
          display_name: "Claude Pro",
          site_label: "claude.ai",
          syncing: false,
          state: {
            kind: "needs_attention",
            attention_kind: "disconnect_incomplete",
            reason: "Failed to clear browser session cookies",
          },
        },
      ],
    });
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));

    render(() => <App />);

    await waitFor(() => {
      const personalSection = document.querySelector(
        '[data-provider-account-section="claude_pro::Personal"]',
      );
      const workSection = document.querySelector(
        '[data-provider-account-section="claude_pro::Work"]',
      );
      expect(personalSection).not.toBeNull();
      expect(workSection).not.toBeNull();
      expect(personalSection?.textContent).toContain("Disconnect incomplete");
      expect(
        within(personalSection as HTMLElement).getByRole("button", { name: "Manage Claude Pro" }),
      ).toBeTruthy();
      expect(workSection?.textContent).not.toContain("Disconnect incomplete");
      expect(
        within(workSection as HTMLElement).queryByRole("button", { name: "Manage Claude Pro" }),
      ).toBeNull();
      expect(workSection?.textContent).toContain("Stale");
    });
  });

  test("labels fallback demo trace as sample when connected provider has empty sparkline", async () => {
    window.history.replaceState({}, "", "/?window=settings&tab=appearance");
    const now = Math.floor(Date.now() / 1000);
    const googleOnly: ProviderSnapshot = {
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
            elapsed: 0.4,
            window_secs: 18_000,
            resets_in_secs: 10_800,
            pace: { kind: "on_pace", headroom: 0.06 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        top_attribution: null,
      },
    };
    const snap: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: now,
      evaluated_at_unix_secs: null,
      active_count: 1,
      degraded_count: 0,
      total_providers: 1,
      bottleneck: null,
      providers: [googleOnly],
    };

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(snap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));

    render(() => <App />);

    const livePreview = await screen.findByTestId("appearance-live-preview");
    expect(within(livePreview).getByText("Live preview")).toBeTruthy();
    expect(
      within(livePreview).getByRole("meter", { name: "Google AI 5h·Gemini quota" }),
    ).toBeTruthy();
    expect(within(livePreview).getByText("Sample activity trend")).toBeTruthy();
    expect(within(livePreview).queryByText("Activity trend")).toBeNull();

    const previewSlider = within(livePreview).getByRole("slider", {
      name: "Appearance preview trace",
    });
    fireEvent.input(previewSlider, { target: { value: "2" } });
    await waitFor(() => {
      expect(within(livePreview).getByText("Bucket 3/16 · 12% of peak")).toBeTruthy();
    });
  });

  test("Appearance preview renders Sample preview and Sample activity trend when 0 providers are connected", async () => {
    window.history.replaceState({}, "", "/?window=settings&tab=appearance");
    const now = 1_765_000_000;
    const snap: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: now,
      evaluated_at_unix_secs: null,
      active_count: 0,
      degraded_count: 0,
      total_providers: 2,
      bottleneck: null,
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude",
          short_code: "Claude",
          source_health: "missing",
          detected_path: null,
          state: { status: "unconfigured", hint: "Sign in to Claude" },
        },
        {
          id: "google_ultra",
          display_name: "Google AI",
          short_code: "Gemini",
          source_health: "missing",
          detected_path: null,
          state: { status: "unconfigured", hint: "Sign in to Gemini" },
        },
      ],
    };

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(snap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));

    render(() => <App />);

    const livePreview = await screen.findByTestId("appearance-live-preview");
    expect(within(livePreview).getByText("Sample preview")).toBeTruthy();
    expect(within(livePreview).getByText("Sample allowance")).toBeTruthy();
    expect(within(livePreview).getByText("Sample activity trend")).toBeTruthy();
    expect(within(livePreview).queryByText("Live preview")).toBeNull();
    expect(within(livePreview).queryByText("Activity trend")).toBeNull();
    expect(within(livePreview).getByRole("meter", { name: "Claude 5h quota" })).toBeTruthy();

    const previewSlider = within(livePreview).getByRole("slider", {
      name: "Appearance preview trace",
    });
    expect(within(livePreview).getByText("Latest · 72% of peak")).toBeTruthy();
    fireEvent.input(previewSlider, { target: { value: "0" } });
    await waitFor(() => {
      expect(within(livePreview).getByText("Bucket 1/16 · 8% of peak")).toBeTruthy();
    });
  });

  test("Appearance preview prefers snapshot.bottleneck provider over an earlier non-bottleneck provider", async () => {
    window.history.replaceState({}, "", "/?window=settings&tab=appearance");
    const now = 1_765_000_000;
    const claudeHealthy: ProviderSnapshot = {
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
            used: 0.24,
            elapsed: 0.4,
            window_secs: 18_000,
            resets_in_secs: 10_800,
            pace: { kind: "on_pace", headroom: 0.16 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [5, 7, 9, 11, 13, 15, 17, 19, 20, 21, 23, 24],
        top_attribution: null,
      },
    };
    const codexPersonal: ProviderSnapshot = {
      id: "chat_gpt_plus",
      display_name: "ChatGPT",
      short_code: "Codex",
      account_label: "Personal",
      source_health: "live_local",
      detected_path: "~/.codex",
      state: {
        status: "active",
        plan_label: "ChatGPT Plus",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.3,
            elapsed: 0.45,
            window_secs: 18_000,
            resets_in_secs: 9_900,
            pace: { kind: "on_pace", headroom: 0.15 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [6, 10, 14, 18, 22, 26, 30],
        top_attribution: null,
      },
    };
    const codexWorkBottleneck: ProviderSnapshot = {
      id: "chat_gpt_plus",
      display_name: "ChatGPT",
      short_code: "Codex",
      account_label: "Work",
      source_health: "live_local",
      detected_path: "~/.codex-work",
      state: {
        status: "active",
        plan_label: "ChatGPT Team",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.86,
            elapsed: 0.4,
            window_secs: 18_000,
            resets_in_secs: 10_800,
            pace: {
              kind: "burning_hot",
              overrun_ratio: 2.15,
              projected_exhaustion_secs: 1_200,
            },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [32, 48, 61, 74, 86],
        top_attribution: null,
      },
    };
    const snap: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: now,
      evaluated_at_unix_secs: null,
      active_count: 3,
      degraded_count: 0,
      total_providers: 3,
      bottleneck: {
        provider_id: "chat_gpt_plus",
        provider_short: "Codex",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 86,
        resets_in_secs: 10_800,
        pace: {
          kind: "burning_hot",
          overrun_ratio: 2.15,
          projected_exhaustion_secs: 1_200,
        },
        plan_label: "ChatGPT Team",
        account_label: "Work",
        source_health: "live_local",
        observed_at_unix_secs: now,
        observation_id: "obs-codex-work-5h",
      },
      providers: [claudeHealthy, codexPersonal, codexWorkBottleneck],
    };

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(snap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));

    render(() => <App />);

    const livePreview = await screen.findByTestId("appearance-live-preview");
    expect(within(livePreview).getByText("Live preview")).toBeTruthy();
    expect(within(livePreview).getByText("ChatGPT Team")).toBeTruthy();
    expect(within(livePreview).queryByText("Claude Pro")).toBeNull();
    expect(within(livePreview).queryByText("ChatGPT Plus")).toBeNull();
    expect(within(livePreview).getByText("Activity trend")).toBeTruthy();
    expect(within(livePreview).getByRole("meter", { name: "ChatGPT 5h quota" })).toBeTruthy();
    expect(within(livePreview).getByText("Latest · 86% of peak")).toBeTruthy();
  });

  test("reserves a single row under Allowance history for the full offline gap readout", () => {
    const snapshot = structuredClone(bridge.PREVIEW_SNAPSHOT);
    const claude = snapshot.providers.find((p) => p.id === "claude_pro")!;
    if (claude.state.status !== "active") throw new Error("Expected active Claude fixture");
    const history = claude.state.allowance_history!;
    for (const sample of history) sample.observed_at_unix_secs -= 86_400;
    const latest = history.at(-1)!;
    latest.used_percent = 100;
    latest.offline_gap = true;
    render(() => (
      <PopoverView snapshot={snapshot} uiAppearance={makeAppearance()} onOpenSettings={() => {}} />
    ));
    fireEvent.click(screen.getByRole("button", { name: "Show Claude trace" }));
    flush();
    const title = screen.getByText("Allowance history");
    const time = formatHistoryTimestamp(
      latest.observed_at_unix_secs,
      snapshot.captured_at_unix_secs,
    );
    const reading = screen.getByText(`Latest · ${time} · 100% · Offline gap`);
    expect(title.nextElementSibling).toBe(reading);
    expect(title.parentElement?.classList.contains("flex-col")).toBe(true);
    expect(reading.classList.contains("whitespace-nowrap")).toBe(true);
  });

  test("prefers allowance_history over relative sparklines, renders isolated single-point segments, and falls back cleanly", async () => {
    window.history.replaceState({}, "", "/");
    const now = 1_765_000_000;
    const withHistoryOnly: ProviderSnapshot = {
      id: "google_ultra",
      display_name: "Google AI",
      short_code: "Gemini",
      source_health: "live_local",
      detected_path: "~/.gemini",
      state: {
        status: "active",
        plan_label: "Google AI",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: "Gemini",
            used: 0.14,
            elapsed: 0.25,
            window_secs: 18_000,
            resets_in_secs: 13_500,
            pace: { kind: "on_pace", headroom: 0.11 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        allowance_history: [
          {
            observed_at_unix_secs: now - 7_200,
            used_percent: 65,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: now - 3_600,
            used_percent: 82,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: true,
          },
          {
            observed_at_unix_secs: now,
            used_percent: 14,
            window_kind: "rolling_5h",
            reset_boundary: true,
            offline_gap: true,
          },
        ],
        top_attribution: null,
      },
    };

    const withSparklineOnly: ProviderSnapshot = {
      id: "chat_gpt_plus",
      display_name: "ChatGPT",
      short_code: "Codex",
      source_health: "live_local",
      detected_path: "~/.codex",
      state: {
        status: "active",
        plan_label: "ChatGPT Plus",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.5,
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            pace: { kind: "on_pace", headroom: 0 },
            observed_at_unix_secs: now,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [10, 30, 50],
        top_attribution: null,
      },
    };

    const snap: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: now,
      evaluated_at_unix_secs: null,
      active_count: 2,
      degraded_count: 0,
      total_providers: 2,
      bottleneck: null,
      providers: [withHistoryOnly, withSparklineOnly],
    };

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(snap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));

    render(() => <App />);

    // Google AI has empty sparkline but rich allowance_history -> Trace button + Allowance history with both Reset & Gap on latest sample.
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Show Google AI trace" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Show ChatGPT trace" })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Show Google AI trace" }));
    await waitFor(() => {
      expect(screen.getByText("Allowance history")).toBeTruthy();
      expect(screen.getByText(/14% · Reset · Gap/)).toBeTruthy();
      expect(screen.getByText("↻ 1 reset")).toBeTruthy();
      expect(screen.getByText("⋯ 2 gaps")).toBeTruthy();
    });
    const googleSlider = screen.getByRole("slider", { name: "Scrub Google AI allowance history" });
    expect(googleSlider.getAttribute("aria-valuetext")).toMatch(
      /14% used, reset boundary, after offline gap$/,
    );
    // All 3 points are isolated single-point segments due to gaps/resets -> each renders a circle.
    const googleSection = document.querySelector('[data-provider-section="google_ultra"]');
    expect(googleSection?.querySelectorAll("[data-history-segment]").length).toBe(3);
    expect(googleSection?.querySelectorAll("[data-history-segment] circle").length).toBe(3);

    // ChatGPT has no allowance_history -> falls back cleanly to legacy Activity trend sparkline.
    fireEvent.click(screen.getByRole("button", { name: "Show ChatGPT trace" }));
    await waitFor(() => {
      expect(screen.getByText("Activity trend")).toBeTruthy();
      expect(screen.getByText("Latest · 50% of peak")).toBeTruthy();
    });
  });

  test("anchors scrubbed allowance_history sample by timestamp across full 96-point ring eviction", async () => {
    window.history.replaceState({}, "", "/");
    const t0 = 1_765_000_000;
    const refNow = t0 + 98 * 60;
    const makeWindowSnap = (startIdx: number): DashboardSnapshot => ({
      schema_version: 2,
      captured_at_unix_secs: refNow,
      evaluated_at_unix_secs: null,
      active_count: 1,
      degraded_count: 0,
      total_providers: 1,
      bottleneck: null,
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude",
          short_code: "Claude",
          source_health: "live_local",
          detected_path: "~/.claude",
          state: {
            status: "active",
            plan_label: "Claude Pro",
            windows: [
              {
                kind: "rolling_5h",
                pool_label: null,
                used: 0.5,
                elapsed: 0.5,
                window_secs: 18_000,
                resets_in_secs: 9_000,
                pace: { kind: "on_pace", headroom: 0 },
                observed_at_unix_secs: refNow,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [],
            allowance_history: Array.from({ length: 96 }, (_, offset) => {
              const sampleIdx = startIdx + offset;
              return {
                observed_at_unix_secs: t0 + sampleIdx * 60,
                used_percent: sampleIdx,
                window_kind: "rolling_5h" as const,
                reset_boundary: false,
                offline_gap: false,
              };
            }),
            top_attribution: null,
          },
        },
      ],
    });

    let pushSnapshot: ((next: DashboardSnapshot) => void) | undefined;
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (handler) => {
      pushSnapshot = handler;
      return () => {};
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(makeWindowSnap(0));
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUpdateInstallState").mockResolvedValue({
      installing: false,
      message: null,
    });
    vi.spyOn(bridge, "fetchProbeInFlight").mockResolvedValue({ probing: false, seq: 0 });
    vi.spyOn(bridge, "resizePopoverWindow").mockResolvedValue(null);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance({ revision: 1 }));

    render(() => <App />);
    fireEvent.click(await screen.findByRole("button", { name: "Show Claude trace" }));
    const slider = (await screen.findByRole("slider", {
      name: "Scrub Claude allowance history",
    })) as HTMLInputElement;
    await waitFor(() => {
      expect(pushSnapshot).toBeDefined();
    });

    // Pin sample 40 (t40, 40%) and evict index 0 via background refresh -> stays on t40, 40% at index 39.
    const ts40 = formatHistoryTimestamp(t0 + 40 * 60, refNow);
    fireEvent.input(slider, { target: { value: "40" } });
    await waitFor(() => {
      expect(slider.value).toBe("40");
      expect(slider.getAttribute("aria-valuetext")).toContain(`${ts40}, 40% used`);
      expect(screen.getByText(`${ts40} · 40%`)).toBeTruthy();
    });

    pushSnapshot?.(makeWindowSnap(1));
    await waitFor(() => {
      expect(slider.value).toBe("39");
      expect(slider.getAttribute("aria-valuetext")).toContain(`${ts40}, 40% used`);
      expect(screen.getByText(`${ts40} · 40%`)).toBeTruthy();
    });

    // Pin oldest sample (index 0, t1, 1%), then evict it -> clamps cleanly to new index 0 (t2, 2%).
    const ts1 = formatHistoryTimestamp(t0 + 60, refNow);
    const ts2 = formatHistoryTimestamp(t0 + 2 * 60, refNow);
    fireEvent.input(slider, { target: { value: "0" } });
    await waitFor(() => {
      expect(screen.getByText(`${ts1} · 1%`)).toBeTruthy();
    });
    pushSnapshot?.(makeWindowSnap(2));
    await waitFor(() => {
      expect(slider.value).toBe("0");
      expect(slider.getAttribute("aria-valuetext")).toContain(`${ts2}, 2% used`);
      expect(screen.getByText(`${ts2} · 2%`)).toBeTruthy();
    });

    // Follow Latest (index 95, t97, 97%) -> background refresh advances to t98, 98%.
    const ts98 = formatHistoryTimestamp(t0 + 98 * 60, refNow);
    fireEvent.input(slider, { target: { value: "95" } });
    await waitFor(() => {
      expect(screen.getByText(/Latest · .* · 97%/)).toBeTruthy();
    });
    pushSnapshot?.(makeWindowSnap(3));
    await waitFor(() => {
      expect(slider.value).toBe("95");
      expect(slider.getAttribute("aria-valuetext")).toContain(`${ts98}, 98% used`);
      expect(screen.getByText(`Latest · ${ts98} · 98%`)).toBeTruthy();
    });
  });

  test("Allowance focus uses the wrapping full-width group and keeps all eight labels", async () => {
    const claude = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "claude_pro");
    if (!claude) throw new Error("missing claude_pro in PREVIEW_SNAPSHOT");
    const accounts: ReadonlyArray<[ProviderSnapshot["id"], string]> = [
      ["claude_pro", "Claude"],
      ["chat_gpt_plus", "Codex"],
      ["google_ultra", "Gemini"],
      ["open_code_go", "OpenCode"],
      ["grok_ultra", "Grok"],
      ["git_hub_copilot", "Copilot"],
    ];
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue({
      ...bridge.PREVIEW_SNAPSHOT,
      providers: accounts.map(([id, short_code]) => ({ ...claude, id, short_code })),
    });
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance());

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);
    const group = await screen.findByRole("radiogroup", { name: "Tray icon focus" });
    await waitFor(() => {
      expect(
        within(group)
          .getAllByRole("radio")
          .map((r) => r.textContent),
      ).toEqual(["Auto", "All", "Claude", "Codex", "Gemini", "OpenCode", "Grok", "Copilot"]);
    });
    expect(group.classList.contains("pace-segmented-full")).toBe(true);
    // An inline column template would pin every option to one row again.
    expect(group.style.gridTemplateColumns).toBe("");
  });

  test("custom rules reorder with focus following, and thresholds commit while typing", async () => {
    let pref = makeAppearance({
      menu_bar_display: "custom",
      menu_bar_rules: [
        { token: "pace", when: { kind: "when_used_at_least", min_used_percent: 70 } },
        { token: "resetCountdown", when: { kind: "when_reset_within_secs", max_secs: 3_600 } },
        { token: "tokensSparkline", when: { kind: "always" } },
      ],
    });
    const release: Array<() => void> = [];
    let holdSaves = false;
    vi.spyOn(bridge, "fetchUiAppearance").mockImplementation(async () => ({ ...pref }));
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    const updateSpy = vi.spyOn(bridge, "updateUiPreferences").mockImplementation(async (patch) => {
      if (holdSaves) await new Promise<void>((resolve) => release.push(resolve));
      pref = { ...pref, ...patch, revision: pref.revision + 1 };
      return { ...pref };
    });

    window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    render(() => <App />);
    await screen.findByTestId("menubar-rule-2");
    const button = (name: string) => screen.getByRole<HTMLButtonElement>("button", { name });
    const tokens = () =>
      [1, 2, 3].map((n) => screen.getByLabelText<HTMLSelectElement>(`Rule ${n} token`).value);

    expect(button("Move rule 1 up").disabled).toBe(true);
    expect(button("Move rule 3 down").disabled).toBe(true);

    fireEvent.click(button("Move rule 3 up"));
    await waitFor(() => {
      expect(tokens()).toEqual(["pace", "tokensSparkline", "resetCountdown"]);
      expect(document.activeElement).toBe(button("Move rule 2 up"));
    });
    // At the top "up" is disabled, so focus falls to the button that still works.
    fireEvent.click(button("Move rule 2 up"));
    await waitFor(() => {
      expect(tokens()).toEqual(["tokensSparkline", "pace", "resetCountdown"]);
      expect(document.activeElement).toBe(button("Move rule 1 down"));
    });

    const preview = () => document.querySelector(".pace-menubar-preview")?.textContent ?? "";
    expect(preview()).toContain("72% ▲");
    const percent = screen.getByLabelText<HTMLInputElement>("Rule 2 minimum percent");
    percent.focus();
    fireEvent.input(percent, { target: { value: "90" } });
    await waitFor(() => {
      expect(preview()).not.toContain("72% ▲");
      expect(pref.menu_bar_rules[1]?.when).toMatchObject({ min_used_percent: 90 });
    });
    await new Promise((resolve) => setTimeout(resolve, 0));

    // Empty and out-of-range drafts wait for blur or Enter instead of saving.
    updateSpy.mockClear();
    fireEvent.input(percent, { target: { value: "" } });
    fireEvent.input(percent, { target: { value: "900" } });
    expect(updateSpy).not.toHaveBeenCalled();
    expect(percent.value).toBe("900");

    // A slow save neither overwrites newer keystrokes nor overlaps the next save.
    holdSaves = true;
    fireEvent.input(percent, { target: { value: "1" } });
    fireEvent.input(percent, { target: { value: "10" } });
    fireEvent.input(percent, { target: { value: "100" } });
    expect(updateSpy).toHaveBeenCalledTimes(1);
    release.shift()?.();
    await waitFor(() => {
      expect(updateSpy).toHaveBeenCalledTimes(2);
    });
    expect(percent.value).toBe("100");
    release.shift()?.();
    await waitFor(() => {
      expect(pref.menu_bar_rules[1]?.when).toEqual({
        kind: "when_used_at_least",
        min_used_percent: 100,
      });
    });
    holdSaves = false;

    // After blur the field follows saved state again.
    percent.blur();
    fireEvent.click(button("Defaults"));
    await waitFor(() => {
      expect(screen.getByLabelText<HTMLInputElement>("Rule 1 minimum percent").value).toBe("70");
      expect(screen.queryByTestId("menubar-rule-2")).toBeNull();
    });
  });

  /** Opens Settings > Menu Bar with a backend whose saves land only when released. */
  const renderDelayedRuleSettings = async (view: "dedicated" | "inline" = "dedicated") => {
    let pref = makeAppearance({
      menu_bar_display: "custom",
      menu_bar_rules: [
        { token: "pace", when: { kind: "when_used_at_least", min_used_percent: 70 } },
        { token: "resetCountdown", when: { kind: "when_reset_within_secs", max_secs: 3_600 } },
      ],
    });
    const held: Array<{ apply: () => void; fail: () => void }> = [];
    vi.spyOn(bridge, "fetchUiAppearance").mockImplementation(async () => ({ ...pref }));
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    vi.spyOn(bridge, "updateUiPreferences").mockImplementation(
      (patch) =>
        new Promise((resolve, reject) => {
          held.push({
            apply: () => {
              pref = { ...pref, ...patch, revision: pref.revision + 1 };
              resolve({ ...pref });
            },
            fail: () => reject(new Error("disk full")),
          });
        }),
    );
    if (view === "dedicated") {
      window.history.replaceState({}, "", "/?window=settings&tab=menubar");
    }
    render(() => <App />);
    if (view === "inline") {
      await openInlineMenuBarSettings();
    }
    await screen.findByTestId("menubar-rule-1");
    return {
      held,
      savedRules: () => pref.menu_bar_rules,
      /** Releases saves newest first, the worst order overlapping native writes could land in. */
      drain: async () => {
        while (held.length > 0) {
          held.pop()?.apply();
          await new Promise((resolve) => setTimeout(resolve, 0));
        }
      },
    };
  };
  const openInlineMenuBarSettings = async () => {
    fireEvent.click(await screen.findByRole("button", { name: "Open Pace Settings" }));
    fireEvent.click(await screen.findByRole("tab", { name: "Menu Bar" }));
  };
  /** Leaves a two-rule save in flight with a third rule queued behind it. */
  const queueThirdRule = async (held: readonly unknown[]) => {
    fireEvent.input(percentInput(1), { target: { value: "95" } });
    fireEvent.click(screen.getByRole("button", { name: "Add rule" }));
    await screen.findByTestId("menubar-rule-2");
    expect(held).toHaveLength(1);
  };
  const percentInput = (rule: number) =>
    screen.getByLabelText<HTMLInputElement>(`Rule ${rule} minimum percent`);

  test("a threshold typed during a slow save survives leaving the Menu Bar tab", async () => {
    const { held, savedRules, drain } = await renderDelayedRuleSettings();
    fireEvent.input(percentInput(1), { target: { value: "9" } });
    fireEvent.input(percentInput(1), { target: { value: "95" } });
    expect(held).toHaveLength(1);

    fireEvent.click(screen.getByRole("tab", { name: "General" }));
    await waitFor(() => {
      expect(screen.queryByTestId("menubar-rule-0")).toBeNull();
    });
    await drain();
    expect(savedRules()[0]?.when).toEqual({ kind: "when_used_at_least", min_used_percent: 95 });

    fireEvent.click(screen.getByRole("tab", { name: "Menu Bar" }));
    await waitFor(() => {
      expect(percentInput(1).value).toBe("95");
    });
  });

  test("rule edits made during a slow save keep both the threshold and the new order", async () => {
    const { held, savedRules, drain } = await renderDelayedRuleSettings();
    fireEvent.input(percentInput(1), { target: { value: "9" } });
    fireEvent.input(percentInput(1), { target: { value: "95" } });
    fireEvent.click(screen.getByRole("button", { name: "Move rule 1 down" }));
    // The new order shows at once and only one write is ever in flight.
    await waitFor(() => {
      expect(percentInput(2).value).toBe("95");
    });
    expect(held).toHaveLength(1);

    fireEvent.click(screen.getByRole("button", { name: "Add rule" }));
    fireEvent.change(screen.getByLabelText("Rule 1 token"), { target: { value: "resetAbsolute" } });
    expect(held).toHaveLength(1);
    await drain();
    const expected = [
      { token: "resetAbsolute", when: { kind: "when_reset_within_secs", max_secs: 3_600 } },
      { token: "pace", when: { kind: "when_used_at_least", min_used_percent: 95 } },
      { token: "resetAbsolute", when: { kind: "always" } },
    ];
    expect(savedRules()).toEqual(expected);

    // A failed save falls back to the stored rules, and the queue still accepts the next edit.
    fireEvent.click(screen.getByRole("button", { name: "Remove rule 3" }));
    await waitFor(() => {
      expect(screen.queryByTestId("menubar-rule-2")).toBeNull();
    });
    held.pop()?.fail();
    await waitFor(() => {
      expect(screen.getByTestId("menubar-rule-2")).toBeTruthy();
      expect(screen.getByText(/disk full/)).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Defaults" }));
    await drain();
    expect(savedRules()).toEqual(bridge.defaultMenuBarRules());
  });

  test.each(["Escape", "Cmd+W", "native close"])(
    "closing Settings with %s waits for queued rule edits to save",
    async (trigger) => {
      let requestNativeClose: (() => void) | undefined;
      vi.spyOn(bridge, "subscribeSettingsCloseRequested").mockImplementation(async (handler) => {
        requestNativeClose = handler;
        return () => {};
      });
      const { held, savedRules } = await renderDelayedRuleSettings();
      const rulesSavedAtClose: number[] = [];
      vi.spyOn(bridge, "closeSettingsWindow").mockImplementation(async () => {
        rulesSavedAtClose.push(savedRules().length);
      });
      const close = () => {
        if (trigger === "Escape") fireEvent.keyDown(window, { key: "Escape" });
        else if (trigger === "Cmd+W") fireEvent.keyDown(window, { key: "w", metaKey: true });
        else requestNativeClose?.();
      };
      await queueThirdRule(held);

      close();
      close();
      held.shift()?.apply();
      await waitFor(() => {
        expect(held).toHaveLength(1);
      });
      expect(savedRules()).toHaveLength(2);
      expect(rulesSavedAtClose).toEqual([]);

      held.shift()?.apply();
      await waitFor(() => {
        expect(rulesSavedAtClose).toEqual([3]);
      });
      expect(savedRules()[0]?.when).toEqual({ kind: "when_used_at_least", min_used_percent: 95 });

      // With nothing queued, closing is immediate again.
      close();
      expect(rulesSavedAtClose).toEqual([3, 3]);
    },
  );

  test("the native close subscription targets this window so Tauri holds the close", async () => {
    const invoke = vi.fn(async (_command: string, _args: unknown) => 1);
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      configurable: true,
      value: {
        metadata: { currentWindow: { label: "settings" }, currentWebview: { label: "settings" } },
        invoke,
        transformCallback: () => 1,
      },
    });
    try {
      await bridge.subscribeSettingsCloseRequested(() => {});
    } finally {
      Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
    }
    // A plain `listen` targets "Any", which Tauri ignores when deciding to hold a close.
    expect(invoke.mock.calls[0]?.slice(0, 2)).toEqual([
      "plugin:event|listen",
      expect.objectContaining({
        event: "tauri://close-requested",
        target: { kind: "Window", label: "settings" },
      }),
    ]);
  });

  test("a failed save keeps Settings open with the error until closed again", async () => {
    const closeSpy = vi.spyOn(bridge, "closeSettingsWindow").mockResolvedValue();
    const { held } = await renderDelayedRuleSettings();
    await queueThirdRule(held);

    fireEvent.keyDown(window, { key: "Escape" });
    held.shift()?.apply();
    await waitFor(() => {
      expect(held).toHaveLength(1);
    });
    held.shift()?.fail();
    await waitFor(() => {
      expect(screen.getByText(/disk full/)).toBeTruthy();
      expect(screen.queryByTestId("menubar-rule-2")).toBeNull();
    });
    expect(percentInput(1).value).toBe("95");
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(closeSpy).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: "Escape" });
    expect(closeSpy).toHaveBeenCalledTimes(1);
  });

  test("leaving inline Settings keeps queued rule edits visible on return and saves them", async () => {
    const { held, savedRules, drain } = await renderDelayedRuleSettings("inline");
    await queueThirdRule(held);

    fireEvent.click(screen.getByRole("button", { name: "← Back to Popover" }));
    await openInlineMenuBarSettings();
    await screen.findByTestId("menubar-rule-2");
    expect(percentInput(1).value).toBe("95");
    expect(held).toHaveLength(1);

    // An edit after reopening joins the same queue instead of overlapping the held save.
    fireEvent.input(percentInput(1), { target: { value: "96" } });
    expect(held).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "← Back to Popover" }));
    await drain();
    expect(savedRules()).toHaveLength(3);
    expect(savedRules()[0]?.when).toEqual({ kind: "when_used_at_least", min_used_percent: 96 });
  });

  test("Search Settings finds Copilot, shows an empty state, and Escape clears before closing", async () => {
    const closeSpy = vi.spyOn(bridge, "closeSettingsWindow").mockResolvedValue();
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance());
    window.history.replaceState({}, "", "/?window=settings&tab=appearance");
    render(() => <App />);
    const search = await screen.findByRole<HTMLInputElement>("searchbox", {
      name: "Search Settings",
    });

    for (const query of ["copilot", "GitHub Copilot"]) {
      fireEvent.input(search, { target: { value: query } });
      await waitFor(() => {
        expect(screen.getAllByRole("tab").map((tab) => tab.textContent)).toEqual(["Providers"]);
        expect(screen.getByRole("heading", { name: "Providers", level: 1 })).toBeTruthy();
      });
    }

    fireEvent.input(search, { target: { value: "zzzz" } });
    await waitFor(() => {
      expect(screen.getByText("No settings match “zzzz”")).toBeTruthy();
    });
    expect(screen.queryByRole("tabpanel")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Clear search" }));
    await waitFor(() => {
      expect(screen.getAllByRole("tab")).toHaveLength(5);
      expect(screen.getByRole("heading", { name: "Providers", level: 1 })).toBeTruthy();
    });
    expect(document.activeElement).toBe(search);

    fireEvent.input(search, { target: { value: "zzzz" } });
    flush();
    fireEvent.keyDown(search, { key: "Escape" });
    await waitFor(() => {
      expect(search.value).toBe("");
      expect(screen.getAllByRole("tab")).toHaveLength(5);
    });
    expect(closeSpy).not.toHaveBeenCalled();
    fireEvent.keyDown(search, { key: "Escape" });
    expect(closeSpy).toHaveBeenCalledTimes(1);
  });

  test("Settings Providers flags degraded accounts and lists every sibling in diagnostics", async () => {
    const claude = bridge.PREVIEW_SNAPSHOT.providers.find((p) => p.id === "claude_pro");
    if (!claude) throw new Error("missing claude_pro in PREVIEW_SNAPSHOT");
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue({
      ...bridge.PREVIEW_SNAPSHOT,
      providers: [
        {
          ...claude,
          account_label: "Personal",
          account_active: true,
          source_health: "live_local",
          detected_path: "/home/u/.claude",
        },
        {
          ...claude,
          account_label: "Work",
          account_active: false,
          detected_path: "/home/u/.claude-work",
          state: { status: "degraded", reason: "Token expired; run `claude login`" },
        },
        {
          ...claude,
          id: "git_hub_copilot",
          display_name: "GitHub Copilot",
          short_code: "Copilot",
          account_label: null,
          account_active: null,
          detected_path: null,
          state: { status: "degraded", reason: "Quota query failed; run `gh auth login`" },
        },
      ],
    });
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance());
    window.history.replaceState({}, "", "/?window=settings&tab=providers");
    render(() => <App />);

    const row = (id: string) =>
      document.querySelector<HTMLElement>(`[data-settings-provider-row="${id}"]`);
    await waitFor(() => {
      expect(row("git_hub_copilot")).toBeTruthy();
    });
    const copilotRow = row("git_hub_copilot")!;
    expect(within(copilotRow).getByText("▲ Degraded")).toBeTruthy();
    expect(within(copilotRow).getByText("gh auth login").tagName).toBe("CODE");
    expect(copilotRow.textContent).not.toContain("`");

    const claudeRow = row("claude_pro")!;
    expect(within(claudeRow).getByText("▲ Degraded")).toBeTruthy();
    expect(claudeRow.textContent).toContain("2 accounts");
    expect(claudeRow.textContent).toContain("1 degraded");

    const diagnostics = screen.getByText("CLI paths & diagnostics").closest("details")!;
    const text = diagnostics.textContent ?? "";
    expect(text).toContain("Claude · Personal");
    expect(text).toContain("/home/u/.claude-work");
    expect(text).toContain("Claude · Work");
    expect(text).toContain("▲ Degraded: Token expired; run claude login");
    expect(text).toContain("▲ Degraded: Quota query failed; run gh auth login");
    expect(within(diagnostics).getByText("claude login").tagName).toBe("CODE");
    // `opencode stats` alone never yields limits, so OpenCode must not be promised auto-sync.
    const note = screen.getByText(/sync automatically once/).textContent ?? "";
    expect(note).toMatch(/OpenCode.*needs web sign-in or an allowance file/);
    expect(note.split("sync automatically")[0]).not.toContain("OpenCode");
  });

  test("settings providers tab distinguishes local budget caps from provider credit balances", async () => {
    const snap = structuredClone(bridge.PREVIEW_SNAPSHOT);
    const opencode = snap.providers.find((p) => p.id === "open_code_go");
    const grok = snap.providers.find((p) => p.id === "grok_ultra");
    if (opencode && opencode.state.status === "active") {
      opencode.state.windows.push({
        kind: "daily_api",
        pool_label: "Daily budget",
        used: 0.5,
        elapsed: 0.5,
        window_secs: 86_400,
        resets_in_secs: 43_200,
        pace: { kind: "on_pace", headroom: 0 },
        observed_at_unix_secs: 1_765_000_000,
        cost_usd: 1.25,
        budget_usd: 2.5,
        is_local_budget: true,
      });
    }
    if (grok) {
      grok.source_health = "live_local";
      grok.quota_model = "credit_balance";
      grok.state = {
        status: "active",
        plan_label: "Provider plan",
        windows: [
          {
            kind: "monthly",
            pool_label: null,
            used: 0.2,
            elapsed: 0.5,
            window_secs: 2_592_000,
            resets_in_secs: 1_296_000,
            pace: { kind: "on_pace", headroom: 0.3 },
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: 2,
            budget_usd: 10,
          },
        ],
        sparkline: [],
        top_attribution: null,
      };
    }

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(snap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance());
    window.history.replaceState({}, "", "/?window=settings&tab=providers");
    render(() => <App />);

    const row = (id: string) =>
      document.querySelector<HTMLElement>(`[data-settings-provider-row="${id}"]`);
    await waitFor(() => {
      expect(row("open_code_go")).toBeTruthy();
      expect(row("grok_ultra")).toBeTruthy();
    });
    const opencodeRow = row("open_code_go")!;
    const grokRow = row("grok_ultra")!;
    const claudeRow = row("claude_pro")!;

    expect(within(opencodeRow).getByText("Local budget")).toBeTruthy();
    expect(within(opencodeRow).getByText("pace budget set").tagName).toBe("CODE");
    expect(within(opencodeRow).getByText("pace budget unset").tagName).toBe("CODE");
    expect(opencodeRow.querySelector("[data-credit-balance-indicator]")).toBeNull();

    expect(within(grokRow).getByText("Credit balance")).toBeTruthy();
    expect(within(grokRow).getByText(/Provider-reported budget window\./)).toBeTruthy();
    expect(within(grokRow).getByText("pace budget set").tagName).toBe("CODE");
    expect(grokRow.querySelector("[data-local-budget-indicator]")).toBeNull();

    expect(claudeRow.querySelector("[data-local-budget-indicator]")).toBeNull();
    expect(claudeRow.querySelector("[data-credit-balance-indicator]")).toBeNull();
  });

  test("settings does not show local budget badge or pace budget set for custom plugins", async () => {
    const snap = structuredClone(bridge.PREVIEW_SNAPSHOT);
    snap.providers.push({
      id: "custom:my-proxy",
      display_name: "My Proxy",
      short_code: "Proxy",
      source_health: "live_local",
      detected_path: "/cfg/providers.toml",
      quota_model: "credit_balance",
      state: {
        status: "active",
        plan_label: "Proxy Plan",
        sparkline: [],
        top_attribution: null,
        windows: [
          {
            kind: "daily_api",
            pool_label: "Daily budget",
            used: 0.3,
            elapsed: 0.5,
            window_secs: 86_400,
            resets_in_secs: 43_200,
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: 3,
            budget_usd: 10,
            pace: { kind: "on_pace", headroom: 0.2 },
          },
        ],
      },
    });
    snap.total_providers = snap.providers.length;
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(snap);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue(makeAppearance());
    window.history.replaceState({}, "", "/?window=settings&tab=providers");
    render(() => <App />);

    await waitFor(() => {
      expect(document.querySelector('[data-settings-provider-row="custom:my-proxy"]')).toBeTruthy();
    });
    const customRow = document.querySelector<HTMLElement>(
      '[data-settings-provider-row="custom:my-proxy"]',
    )!;
    expect(customRow.querySelector("[data-local-budget-indicator]")).toBeNull();
    expect(within(customRow).getByText("Credit balance")).toBeTruthy();
    expect(within(customRow).queryByText(/pace budget set/)).toBeNull();
    expect(within(customRow).getByText(/Custom plugin-reported credit balance\./)).toBeTruthy();
  });

  test("app quit waits for queued menu bar rule edits and still quits on save failure", async () => {
    let triggerQuit: (() => void) | undefined;
    vi.spyOn(bridge, "subscribeSettingsQuitRequested").mockImplementation(async (handler) => {
      triggerQuit = handler;
      return () => {};
    });
    const quitSpy = vi.spyOn(bridge, "finishAppQuit").mockResolvedValue();
    const { held, savedRules, drain } = await renderDelayedRuleSettings();
    await queueThirdRule(held);

    expect(triggerQuit).toBeDefined();
    triggerQuit?.();
    triggerQuit?.();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(quitSpy).not.toHaveBeenCalled();

    await drain();
    await waitFor(() => {
      expect(quitSpy).toHaveBeenCalledTimes(1);
    });
    expect(savedRules()).toHaveLength(3);
    expect(savedRules()[0]?.when).toEqual({ kind: "when_used_at_least", min_used_percent: 95 });

    // On a failed save, explicit Quit still finishes after the attempt completes.
    quitSpy.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "Remove rule 3" }));
    await waitFor(() => {
      expect(held).toHaveLength(1);
    });
    triggerQuit?.();
    expect(quitSpy).not.toHaveBeenCalled();
    held.shift()?.fail();
    await waitFor(() => {
      expect(quitSpy).toHaveBeenCalledTimes(1);
    });
  });

  test("compact inline Settings orders Back, About, Search, Tabs in DOM while wide keeps About last", async () => {
    const originalMatchMedia = window.matchMedia;
    const listeners = new Set<(event: MediaQueryListEvent) => void>();
    let compact = true;
    const mql = {
      get matches() {
        return compact;
      },
      media: "(max-width: 560px)",
      addEventListener: (_type: string, fn: (event: MediaQueryListEvent) => void) =>
        listeners.add(fn),
      removeEventListener: (_type: string, fn: (event: MediaQueryListEvent) => void) =>
        listeners.delete(fn),
    } as unknown as MediaQueryList;
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: () => mql,
    });
    try {
      window.history.replaceState({}, "", "/");
      render(() => <App />);
      fireEvent.click(await screen.findByRole("button", { name: "Settings…" }));
      await screen.findByRole("heading", { name: "Appearance", level: 1 });

      const sidebar = document.querySelector<HTMLElement>(".pace-s-sidebar")!;
      const controls = () =>
        Array.from(sidebar.querySelectorAll<HTMLElement>("button, input")).map(
          (el) => el.getAttribute("aria-label") ?? el.textContent?.trim() ?? "",
        );
      expect(screen.getAllByRole("button", { name: "About" })).toHaveLength(1);
      expect(controls().slice(0, 4)).toEqual([
        "← Back to Popover",
        "About",
        "Search Settings",
        "Appearance",
      ]);

      const aboutBtn = screen.getByRole("button", { name: "About" });
      aboutBtn.focus();
      expect(document.activeElement).toBe(aboutBtn);

      compact = false;
      for (const fn of listeners) {
        fn({ matches: false } as MediaQueryListEvent);
      }
      await waitFor(() => {
        const order = controls();
        expect(order.indexOf("Search Settings")).toBeLessThan(order.indexOf("Appearance"));
        expect(order[order.length - 1]).toBe("About");
      });
      expect(screen.getAllByRole("button", { name: "About" })).toHaveLength(1);
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "About" }));

      compact = true;
      for (const fn of listeners) {
        fn({ matches: true } as MediaQueryListEvent);
      }
      await waitFor(() => {
        expect(controls().slice(0, 4)).toEqual([
          "← Back to Popover",
          "About",
          "Search Settings",
          "Appearance",
        ]);
      });
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "About" }));
    } finally {
      Object.defineProperty(window, "matchMedia", {
        configurable: true,
        value: originalMatchMedia,
      });
    }
  });

  test("BurnScrubber positions history points proportionally by timestamp and snaps pointer scrubs", () => {
    const history = [
      {
        observed_at_unix_secs: 1_000,
        used_percent: 20,
        reset_boundary: false,
        offline_gap: false,
      },
      {
        observed_at_unix_secs: 1_010,
        used_percent: 40,
        reset_boundary: false,
        offline_gap: false,
      },
      {
        observed_at_unix_secs: 1_100,
        used_percent: 80,
        reset_boundary: false,
        offline_gap: true,
      },
    ];
    let latestIdx = -1;
    render(() => (
      <BurnScrubber
        samples={[]}
        historyPoints={history}
        referenceNowUnix={1_100}
        severity="ok"
        label="Scrub uneven history"
        onIndexChange={(idx) => {
          latestIdx = idx;
        }}
      />
    ));

    const slider = screen.getByRole<HTMLInputElement>("slider", { name: "Scrub uneven history" });
    const dot = document.querySelector<HTMLElement>(".pace-scrub-dot")!;
    expect(dot.style.left).toBe("100%");

    fireEvent.input(slider, { target: { value: "1" } });
    flush();
    expect(dot.style.left).toBe("10%");
    expect(latestIdx).toBe(1);

    const graph = document.querySelector<HTMLElement>(".pace-scrub-graph")!;
    vi.spyOn(graph, "getBoundingClientRect").mockReturnValue({
      left: 0,
      width: 100,
      top: 0,
      right: 100,
      bottom: 54,
      height: 54,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    // Pointer at 35% is closer to 10% (idx 1) than 100% (idx 2).
    fireEvent.pointerDown(graph, { button: 0, pointerId: 1, clientX: 35 });
    flush();
    expect(dot.style.left).toBe("10%");
    expect(latestIdx).toBe(1);
    // Pointer at 60% snaps to 100% (idx 2).
    fireEvent.pointerDown(graph, { button: 0, pointerId: 2, clientX: 60 });
    flush();
    expect(dot.style.left).toBe("100%");
    expect(latestIdx).toBe(2);
  });

  test("assignProviderRowKeys isolates literal #1 labels and prevents cross-account alias theft", async () => {
    let pushSnapshot: ((snap: DashboardSnapshot) => void) | undefined;
    const makeClaude = (account_label: string | null, tag: string): ProviderSnapshot => ({
      id: "claude_pro",
      display_name: "Claude Pro",
      short_code: "Claude",
      account_label,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${tag}`,
      state: {
        status: "active",
        plan_label: `Plan ${tag}`,
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.4,
            elapsed: 0.3,
            window_secs: 18_000,
            resets_in_secs: 12_600,
            resets_at_unix_secs: 1_765_012_600,
            pace: { kind: "on_pace", headroom: 0.1 },
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [10, 20, 40],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });
    const emit = (providers: ProviderSnapshot[], capturedAt: number) => {
      pushSnapshot?.({
        schema_version: 2,
        captured_at_unix_secs: capturedAt,
        evaluated_at_unix_secs: capturedAt,
        active_count: providers.length,
        degraded_count: 0,
        total_providers: providers.length,
        bottleneck: null,
        providers,
      });
    };

    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (cb) => {
      pushSnapshot = cb;
      return () => {};
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue({
      schema_version: 2,
      captured_at_unix_secs: 100,
      evaluated_at_unix_secs: 100,
      active_count: 2,
      degraded_count: 0,
      total_providers: 2,
      bottleneck: null,
      providers: [makeClaude("Personal", "p"), makeClaude("Work", "w")],
    });
    window.history.replaceState({}, "", "/");
    render(() => <App />);

    // (d) [Personal, Work] -> [Personal] -> [Personal, Work] keeps Work's open drawer.
    const workBtn = () =>
      within(
        document.querySelector('[data-provider-account-section="claude_pro::Work"]')!,
      ).getByRole("button", { name: /trace$/ });
    await waitFor(() => expect(workBtn()).toBeTruthy());
    fireEvent.click(workBtn());
    await waitFor(() => expect(workBtn().getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude("Personal", "p")], 101);
    await waitFor(() =>
      expect(
        document.querySelector('[data-provider-account-section="claude_pro::Work"]'),
      ).toBeNull(),
    );
    emit([makeClaude("Personal", "p"), makeClaude("Work", "w")], 102);
    await waitFor(() => expect(workBtn().getAttribute("aria-expanded")).toBe("true"));

    // Close Work so (c) cleanly verifies Work cannot inherit Personal's key.
    fireEvent.click(workBtn());
    await waitFor(() => expect(workBtn().getAttribute("aria-expanded")).toBe("false"));

    // (b) [Personal, Work] -> [null] -> [Personal] preserves Personal's own open drawer
    // across repeated cycles without collapsing or drifting keys.
    const personalBtn = () =>
      within(
        document.querySelector('[data-provider-account-section="claude_pro::Personal"]')!,
      ).getByRole("button", { name: /trace$/ });
    fireEvent.click(personalBtn());
    await waitFor(() => expect(personalBtn().getAttribute("aria-expanded")).toBe("true"));
    let ts = 103;
    for (let cycle = 0; cycle < 10; cycle += 1) {
      emit([makeClaude(null, "u")], ts++);
      await waitFor(() =>
        expect(
          document.querySelector('[data-provider-account-section="claude_pro::"]'),
        ).toBeTruthy(),
      );
      emit([makeClaude("Personal", "p")], ts++);
      await waitFor(() => expect(personalBtn().getAttribute("aria-expanded")).toBe("true"));
    }

    const hideNull = () =>
      within(document.querySelector('[data-provider-account-section="claude_pro::"]')!).getByRole(
        "button",
        { name: /trace$/ },
      );

    // (e) [Personal] -> [null] -> [Personal] keeps Personal's drawer open.
    emit([makeClaude(null, "u")], ts++);
    await waitFor(() => expect(hideNull().getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude("Personal", "p")], ts++);
    await waitFor(() => expect(personalBtn().getAttribute("aria-expanded")).toBe("true"));

    // (c) [Personal] -> [null] -> [Work] -> [Personal] does not steal Personal's key for Work.
    emit([makeClaude(null, "u")], ts++);
    await waitFor(() => expect(hideNull().getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude("Work", "w")], ts++);
    await waitFor(() => {
      const wSection = document.querySelector('[data-provider-account-section="claude_pro::Work"]');
      expect(wSection).toBeTruthy();
      expect(
        within(wSection as HTMLElement)
          .getByRole("button", { name: /trace$/ })
          .getAttribute("aria-expanded"),
      ).toBe("false");
    });
    emit([makeClaude("Personal", "p")], ts++);
    await waitFor(() => expect(personalBtn().getAttribute("aria-expanded")).toBe("true"));

    // (a) Opening the 2nd drawer in [null, null] -> [null] -> [null, "#1"] must not let "#1" inherit it.
    emit([makeClaude(null, "u1"), makeClaude(null, "u2")], ts++);
    await waitFor(() =>
      expect(
        document.querySelectorAll('[data-provider-account-section="claude_pro::"]'),
      ).toHaveLength(2),
    );
    const secondNullBtn = within(
      document.querySelectorAll('[data-provider-account-section="claude_pro::"]')[1] as HTMLElement,
    ).getByRole("button", { name: /trace$/ });
    fireEvent.click(secondNullBtn);
    await waitFor(() => expect(secondNullBtn.getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude(null, "u1")], ts++);
    await waitFor(() =>
      expect(
        document.querySelectorAll('[data-provider-account-section="claude_pro::"]'),
      ).toHaveLength(1),
    );
    emit([makeClaude(null, "u1"), makeClaude("#1", "h1")], ts++);
    await waitFor(() => {
      const hashSection = document.querySelector(
        '[data-provider-account-section="claude_pro::#1"]',
      );
      expect(hashSection).toBeTruthy();
      expect(
        within(hashSection as HTMLElement)
          .getByRole("button", { name: /trace$/ })
          .getAttribute("aria-expanded"),
      ).toBe("false");
    });
  });

  test("assignProviderRowKeys preserves Case B drawer opened on null while keeping cross-account isolation", async () => {
    let pushSnapshot: ((snap: DashboardSnapshot) => void) | undefined;
    const makeClaude = (account_label: string | null, tag: string): ProviderSnapshot => ({
      id: "claude_pro",
      display_name: "Claude Pro",
      short_code: "Claude",
      account_label,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${tag}`,
      state: {
        status: "active",
        plan_label: `Plan ${tag}`,
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.4,
            elapsed: 0.3,
            window_secs: 18_000,
            resets_in_secs: 12_600,
            resets_at_unix_secs: 1_765_012_600,
            pace: { kind: "on_pace", headroom: 0.1 },
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [10, 20, 40],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });
    const emit = (providers: ProviderSnapshot[], capturedAt: number) => {
      pushSnapshot?.({
        schema_version: 2,
        captured_at_unix_secs: capturedAt,
        evaluated_at_unix_secs: capturedAt,
        active_count: providers.length,
        degraded_count: 0,
        total_providers: providers.length,
        bottleneck: null,
        providers,
      });
    };

    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (cb) => {
      pushSnapshot = cb;
      return () => {};
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue({
      schema_version: 2,
      captured_at_unix_secs: 200,
      evaluated_at_unix_secs: 200,
      active_count: 2,
      degraded_count: 0,
      total_providers: 2,
      bottleneck: null,
      providers: [makeClaude("Personal", "p"), makeClaude("Work", "w")],
    });
    window.history.replaceState({}, "", "/");
    render(() => <App />);

    const btnFor = (sel: string) =>
      within(document.querySelector(sel) as HTMLElement).getByRole("button", { name: /trace$/ });

    // Case B: [Personal(closed), Work] -> [null(open)] -> [Personal] keeps the open drawer.
    await waitFor(() =>
      expect(
        btnFor('[data-provider-account-section="claude_pro::Personal"]').getAttribute(
          "aria-expanded",
        ),
      ).toBe("false"),
    );
    emit([makeClaude(null, "u")], 201);
    await waitFor(() =>
      expect(btnFor('[data-provider-account-section="claude_pro::"]')).toBeTruthy(),
    );
    fireEvent.click(btnFor('[data-provider-account-section="claude_pro::"]'));
    await waitFor(() =>
      expect(
        btnFor('[data-provider-account-section="claude_pro::"]').getAttribute("aria-expanded"),
      ).toBe("true"),
    );
    emit([makeClaude("Personal", "p")], 202);
    await waitFor(() =>
      expect(
        btnFor('[data-provider-account-section="claude_pro::Personal"]').getAttribute(
          "aria-expanded",
        ),
      ).toBe("true"),
    );

    // Cross-account isolation still holds after Case B: [null] -> [Work] -> [Personal].
    emit([makeClaude(null, "u")], 203);
    await waitFor(() =>
      expect(
        btnFor('[data-provider-account-section="claude_pro::"]').getAttribute("aria-expanded"),
      ).toBe("true"),
    );
    emit([makeClaude("Work", "w")], 204);
    await waitFor(() =>
      expect(
        btnFor('[data-provider-account-section="claude_pro::Work"]').getAttribute("aria-expanded"),
      ).toBe("false"),
    );
    emit([makeClaude("Personal", "p")], 205);
    await waitFor(() =>
      expect(
        btnFor('[data-provider-account-section="claude_pro::Personal"]').getAttribute(
          "aria-expanded",
        ),
      ).toBe("true"),
    );

    // Case A: [Personal(open), Work] -> [null] -> [Personal] keeps Personal's open drawer.
    emit([makeClaude("Personal", "p"), makeClaude("Work", "w")], 206);
    await waitFor(() =>
      expect(
        btnFor('[data-provider-account-section="claude_pro::Personal"]').getAttribute(
          "aria-expanded",
        ),
      ).toBe("true"),
    );
    emit([makeClaude(null, "u")], 207);
    await waitFor(() =>
      expect(
        btnFor('[data-provider-account-section="claude_pro::"]').getAttribute("aria-expanded"),
      ).toBe("false"),
    );
    emit([makeClaude("Personal", "p")], 208);
    await waitFor(() =>
      expect(
        btnFor('[data-provider-account-section="claude_pro::Personal"]').getAttribute(
          "aria-expanded",
        ),
      ).toBe("true"),
    );
  });

  test("assignProviderRowKeys keeps open drawers attached across mixed unlabeled and labeled rows", async () => {
    let pushSnapshot: ((snap: DashboardSnapshot) => void) | undefined;
    const makeClaude = (account_label: string | null, tag: string): ProviderSnapshot => ({
      id: "claude_pro",
      display_name: "Claude Pro",
      short_code: "Claude",
      account_label,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${tag}`,
      state: {
        status: "active",
        plan_label: `Plan ${tag}`,
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.4,
            elapsed: 0.3,
            window_secs: 18_000,
            resets_in_secs: 12_600,
            resets_at_unix_secs: 1_765_012_600,
            pace: { kind: "on_pace", headroom: 0.1 },
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [10, 20, 40],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });
    const emit = (providers: ProviderSnapshot[], capturedAt: number) => {
      pushSnapshot?.({
        schema_version: 2,
        captured_at_unix_secs: capturedAt,
        evaluated_at_unix_secs: capturedAt,
        active_count: providers.length,
        degraded_count: 0,
        total_providers: providers.length,
        bottleneck: null,
        providers,
      });
    };

    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (cb) => {
      pushSnapshot = cb;
      return () => {};
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue({
      schema_version: 2,
      captured_at_unix_secs: 300,
      evaluated_at_unix_secs: 300,
      active_count: 1,
      degraded_count: 0,
      total_providers: 1,
      bottleneck: null,
      providers: [makeClaude("Personal", "p")],
    });
    window.history.replaceState({}, "", "/");
    render(() => <App />);

    const btnFor = (sel: string) =>
      within(document.querySelector(sel) as HTMLElement).getByRole("button", { name: /trace$/ });
    const nullSel = '[data-provider-account-section="claude_pro::"]';
    const personalSel = '[data-provider-account-section="claude_pro::Personal"]';
    const workSel = '[data-provider-account-section="claude_pro::Work"]';

    // [Personal(open)] -> [null] -> [null, Personal] keeps drawer on Personal, not null.
    await waitFor(() => expect(btnFor(personalSel)).toBeTruthy());
    fireEvent.click(btnFor(personalSel));
    await waitFor(() => expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true"));
    let ts = 301;
    emit([makeClaude(null, "u")], ts++);
    await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude(null, "u"), makeClaude("Personal", "p")], ts++);
    await waitFor(() => {
      expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true");
      expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("false");
    });

    // [null(closed), Personal(open)] -> [null] -> [null, Personal] keeps null closed and Personal open.
    emit([makeClaude(null, "u")], ts++);
    await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("false"));
    emit([makeClaude(null, "u"), makeClaude("Personal", "p")], ts++);
    await waitFor(() => {
      expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true");
      expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("false");
    });

    // Reversed order: [Personal(open)] -> [null] -> [Personal, null] keeps drawer on Personal.
    emit([makeClaude("Personal", "p")], ts++);
    await waitFor(() => expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude(null, "u")], ts++);
    await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude("Personal", "p"), makeClaude(null, "u")], ts++);
    await waitFor(() => {
      expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true");
      expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("false");
    });

    // [Personal(open)] -> [null] -> [null, Work] -> [null, Personal, Work] yields key back to Personal.
    emit([makeClaude("Personal", "p")], ts++);
    await waitFor(() => expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude(null, "u")], ts++);
    await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude(null, "u"), makeClaude("Work", "w")], ts++);
    await waitFor(() => expect(btnFor(workSel).getAttribute("aria-expanded")).toBe("false"));
    emit([makeClaude(null, "u"), makeClaude("Personal", "p"), makeClaude("Work", "w")], ts++);
    await waitFor(() => {
      expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true");
      expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("false");
      expect(btnFor(workSel).getAttribute("aria-expanded")).toBe("false");
    });

    // [null(open), Personal(open)] -> [Personal] -> [null] -> [null, Personal] keeps both open.
    fireEvent.click(btnFor(nullSel));
    await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude("Personal", "p")], ts++);
    await waitFor(() => expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude(null, "u")], ts++);
    await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude(null, "u"), makeClaude("Personal", "p")], ts++);
    await waitFor(() => {
      expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true");
      expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true");
    });

    // Repeated mixed <-> single cycles keep each row's drawer state isolated without drifting.
    fireEvent.click(btnFor(nullSel));
    await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("false"));
    for (let cycle = 0; cycle < 8; cycle += 1) {
      emit([makeClaude("Personal", "p")], ts++);
      await waitFor(() => expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true"));
      emit([makeClaude(null, "u")], ts++);
      await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true"));
      emit([makeClaude(null, "u"), makeClaude("Personal", "p")], ts++);
      await waitFor(() => {
        expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true");
        expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("false");
      });
    }

    // [Personal(closed)] -> [null] -> open null -> [null, Personal] keeps drawer on null, not Personal.
    emit([makeClaude("Personal", "p")], ts++);
    await waitFor(() => expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("true"));
    fireEvent.click(btnFor(personalSel));
    await waitFor(() => expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("false"));
    emit([makeClaude(null, "u")], ts++);
    await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("false"));
    fireEvent.click(btnFor(nullSel));
    await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude(null, "u"), makeClaude("Personal", "p")], ts++);
    await waitFor(() => {
      expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true");
      expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("false");
    });
  });

  test("assignProviderRowKeys preserves closed-row focus and warning highlight across label flips", async () => {
    let pushSnapshot: ((snap: DashboardSnapshot) => void) | undefined;
    let pushFocus: ((target: bridge.FocusWarningTarget) => void) | undefined;
    const makeClaude = (account_label: string | null, tag: string): ProviderSnapshot => ({
      id: "claude_pro",
      display_name: "Claude Pro",
      short_code: "Claude",
      account_label,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${tag}`,
      state: {
        status: "active",
        plan_label: `Plan ${tag}`,
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.4,
            elapsed: 0.3,
            window_secs: 18_000,
            resets_in_secs: 12_600,
            resets_at_unix_secs: 1_765_012_600,
            pace: { kind: "on_pace", headroom: 0.1 },
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [10, 20, 40],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });
    const emit = (providers: ProviderSnapshot[], capturedAt: number) => {
      pushSnapshot?.({
        schema_version: 2,
        captured_at_unix_secs: capturedAt,
        evaluated_at_unix_secs: capturedAt,
        active_count: providers.length,
        degraded_count: 0,
        total_providers: providers.length,
        bottleneck: null,
        providers,
      });
    };

    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (cb) => {
      pushSnapshot = cb;
      return () => {};
    });
    vi.spyOn(bridge, "subscribeFocusWarning").mockImplementation(async (cb) => {
      pushFocus = cb;
      return () => {};
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue({
      schema_version: 2,
      captured_at_unix_secs: 400,
      evaluated_at_unix_secs: 400,
      active_count: 1,
      degraded_count: 0,
      total_providers: 1,
      bottleneck: null,
      providers: [makeClaude("Personal", "p")],
    });
    window.history.replaceState({}, "", "/");
    render(() => <App />);

    const nullSel = '[data-provider-account-section="claude_pro::"]';
    const personalSel = '[data-provider-account-section="claude_pro::Personal"]';
    const btnFor = (sel: string) =>
      within(document.querySelector(sel) as HTMLElement).getByRole("button", { name: /trace$/ });

    // (1) Closed-row focus on labeled Personal survives Personal -> null -> Personal -> null -> Personal.
    await waitFor(() => expect(btnFor(personalSel)).toBeTruthy());
    const personalBtn = btnFor(personalSel);
    personalBtn.focus();
    expect(document.activeElement).toBe(personalBtn);
    let ts = 401;
    for (const [label, expectedSel] of [
      [null, nullSel],
      ["Personal", personalSel],
      [null, nullSel],
      ["Personal", personalSel],
    ] as const) {
      emit([makeClaude(label, label === null ? "u" : "p")], ts++);
      await waitFor(() => {
        expect(document.querySelector(expectedSel)).toBeTruthy();
        expect(personalBtn.isConnected).toBe(true);
        expect(document.activeElement).toBe(personalBtn);
      });
    }

    // (2) Closed-row focus on unlabeled row survives null -> Personal -> null -> Personal.
    emit([makeClaude(null, "u")], ts++);
    await waitFor(() => expect(btnFor(nullSel)).toBeTruthy());
    const nullBtn = btnFor(nullSel);
    nullBtn.focus();
    for (const [label, expectedSel] of [
      ["Personal", personalSel],
      [null, nullSel],
      ["Personal", personalSel],
    ] as const) {
      emit([makeClaude(label, label === null ? "u" : "p")], ts++);
      await waitFor(() => {
        expect(document.querySelector(expectedSel)).toBeTruthy();
        expect(nullBtn.isConnected).toBe(true);
        expect(document.activeElement).toBe(nullBtn);
      });
    }

    // (3) Warning highlight with closed drawer survives Personal -> null -> Personal.
    pushFocus?.({
      provider_id: "claude_pro",
      account_label: "Personal",
      window_kind: "rolling_5h",
      pool_label: null,
      observation_id: "obs-p",
      used_percent: 40,
      used_ppm: 400_000,
      window_secs: 18_000,
      observed_at_unix_secs: 1_765_000_000,
      resets_at_unix_secs: 1_765_012_600,
      resets_in_secs: 12_600,
      pace_kind: "on_pace",
    });
    await waitFor(() =>
      expect(document.querySelectorAll(`${personalSel} [data-highlighted="true"]`)).toHaveLength(1),
    );
    fireEvent.click(btnFor(personalSel));
    await waitFor(() => expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("false"));
    emit([makeClaude(null, "u")], ts++);
    await waitFor(() =>
      expect(document.querySelectorAll(`${nullSel} [data-highlighted="true"]`)).toHaveLength(1),
    );
    emit([makeClaude("Personal", "p")], ts++);
    await waitFor(() =>
      expect(document.querySelectorAll(`${personalSel} [data-highlighted="true"]`)).toHaveLength(1),
    );

    // (4) Mixed [Personal, null] reorder keeps the same Personal button node (and focus when not moved by insertBefore).
    emit([makeClaude("Personal", "p"), makeClaude(null, "u")], ts++);
    await waitFor(() => {
      expect(document.querySelector(personalSel)).toBeTruthy();
      expect(document.querySelector(nullSel)).toBeTruthy();
    });
    const mixedPersonalBtn = btnFor(personalSel);
    mixedPersonalBtn.focus();
    emit([makeClaude(null, "u"), makeClaude("Personal", "p")], ts++);
    await waitFor(() => {
      const sections = Array.from(document.querySelectorAll("[data-provider-account-section]"));
      expect(sections.map((el) => el.getAttribute("data-provider-account-section"))).toEqual([
        "claude_pro::",
        "claude_pro::Personal",
      ]);
      expect(btnFor(personalSel)).toBe(mixedPersonalBtn);
      expect(mixedPersonalBtn.isConnected).toBe(true);
      expect(document.activeElement).toBe(mixedPersonalBtn);
    });
    emit([makeClaude("Personal", "p"), makeClaude(null, "u"), makeClaude("Work", "w")], ts++);
    await waitFor(() => {
      expect(document.querySelectorAll("[data-provider-account-section]")).toHaveLength(3);
      // Same row node is preserved across [null, Personal] -> [Personal, null, Work].
      // DOM insertBefore can blur moved focused nodes in browsers (including Chromium and jsdom).
      expect(btnFor(personalSel)).toBe(mixedPersonalBtn);
      expect(mixedPersonalBtn.isConnected).toBe(true);
    });
    mixedPersonalBtn.focus();
    emit([makeClaude("Personal", "p")], ts++);
    await waitFor(() => {
      expect(document.querySelectorAll("[data-provider-account-section]")).toHaveLength(1);
      expect(btnFor(personalSel)).toBe(mixedPersonalBtn);
      expect(mixedPersonalBtn.isConnected).toBe(true);
      expect(document.activeElement).toBe(mixedPersonalBtn);
    });
  });

  test("assignProviderRowKeys remembers released key for null across [Personal(closed)] -> [null(open)] -> [null, Personal] -> [Personal] -> [null, Personal]", async () => {
    let pushSnapshot: ((snap: DashboardSnapshot) => void) | undefined;
    const makeClaude = (account_label: string | null, tag: string): ProviderSnapshot => ({
      id: "claude_pro",
      display_name: "Claude Pro",
      short_code: "Claude",
      account_label,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${tag}`,
      state: {
        status: "active",
        plan_label: `Plan ${tag}`,
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.4,
            elapsed: 0.3,
            window_secs: 18_000,
            resets_in_secs: 12_600,
            resets_at_unix_secs: 1_765_012_600,
            pace: { kind: "on_pace", headroom: 0.1 },
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [10, 20, 40],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });
    const emit = (providers: ProviderSnapshot[], capturedAt: number) => {
      pushSnapshot?.({
        schema_version: 2,
        captured_at_unix_secs: capturedAt,
        evaluated_at_unix_secs: capturedAt,
        active_count: providers.length,
        degraded_count: 0,
        total_providers: providers.length,
        bottleneck: null,
        providers,
      });
    };

    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (cb) => {
      pushSnapshot = cb;
      return () => {};
    });
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue({
      schema_version: 2,
      captured_at_unix_secs: 500,
      evaluated_at_unix_secs: 500,
      active_count: 1,
      degraded_count: 0,
      total_providers: 1,
      bottleneck: null,
      providers: [makeClaude("Personal", "p")],
    });
    window.history.replaceState({}, "", "/");
    render(() => <App />);

    const nullSel = '[data-provider-account-section="claude_pro::"]';
    const personalSel = '[data-provider-account-section="claude_pro::Personal"]';
    const btnFor = (sel: string) =>
      within(document.querySelector(sel) as HTMLElement).getByRole("button", { name: /trace$/ });

    let ts = 501;
    await waitFor(() => expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("false"));
    emit([makeClaude(null, "u")], ts++);
    await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("false"));
    fireEvent.click(btnFor(nullSel));
    await waitFor(() => expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true"));
    emit([makeClaude(null, "u"), makeClaude("Personal", "p")], ts++);
    await waitFor(() => {
      expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true");
      expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("false");
    });
    emit([makeClaude("Personal", "p")], ts++);
    await waitFor(() => {
      expect(document.querySelector(nullSel)).toBeNull();
      expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("false");
    });
    emit([makeClaude(null, "u"), makeClaude("Personal", "p")], ts++);
    await waitFor(() => {
      expect(btnFor(nullSel).getAttribute("aria-expanded")).toBe("true");
      expect(btnFor(personalSel).getAttribute("aria-expanded")).toBe("false");
    });
  });

  test("buildSharedAllowanceComparison groups by known window_kind, isolates null/single-point series, and preserves markers", () => {
    const baseNow = 1_765_000_000;
    const makeProvider = (
      id: ProviderSnapshot["id"],
      display_name: string,
      account_label: string | null,
      history: AllowanceHistoryPoint[],
      windowKind: "rolling_5h" | "weekly_7d" | "monthly" | "daily_api" = "rolling_5h",
      pace:
        | { kind: "on_pace"; headroom: number }
        | { kind: "burning_hot"; overrun_ratio: number; projected_exhaustion_secs: number }
        | { kind: "exhausted" } = { kind: "on_pace", headroom: 0.2 },
    ): ProviderSnapshot => ({
      id,
      display_name,
      short_code: display_name,
      account_label,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${id}`,
      state: {
        status: "active",
        plan_label: `${display_name} Plan`,
        windows: [
          {
            kind: windowKind,
            pool_label: null,
            used: pace.kind === "exhausted" ? 1 : 0.4,
            elapsed: 0.4,
            window_secs:
              windowKind === "weekly_7d"
                ? 604_800
                : windowKind === "monthly"
                  ? 2_592_000
                  : windowKind === "daily_api"
                    ? 86_400
                    : 18_000,
            resets_in_secs: 10_800,
            pace,
            observed_at_unix_secs: baseNow,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        allowance_history: history,
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });

    const snapshot: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: baseNow,
      evaluated_at_unix_secs: baseNow,
      active_count: 6,
      degraded_count: 1,
      total_providers: 7,
      bottleneck: null,
      providers: [
        // Qualifies for rolling_5h; also has an unrelated weekly_7d warning that must NOT color 5h.
        {
          ...makeProvider(
            "claude_pro",
            "Claude",
            "Personal",
            [
              {
                observed_at_unix_secs: baseNow - 6_000,
                used_percent: 40,
                window_kind: "rolling_5h",
                reset_boundary: false,
                offline_gap: false,
              },
              {
                observed_at_unix_secs: baseNow - 4_800,
                used_percent: 10,
                window_kind: "rolling_5h",
                reset_boundary: true,
                offline_gap: false,
              },
              {
                observed_at_unix_secs: baseNow - 1_200,
                used_percent: 35,
                window_kind: "rolling_5h",
                reset_boundary: false,
                offline_gap: true,
              },
              // Unknown window_kind point must be excluded from comparison.
              {
                observed_at_unix_secs: baseNow - 600,
                used_percent: 99,
                window_kind: null,
                reset_boundary: false,
                offline_gap: false,
              },
            ],
            "rolling_5h",
            { kind: "on_pace", headroom: 0.2 },
          ),
          state: {
            ...makeProvider(
              "claude_pro",
              "Claude",
              "Personal",
              [
                {
                  observed_at_unix_secs: baseNow - 6_000,
                  used_percent: 40,
                  window_kind: "rolling_5h",
                  reset_boundary: false,
                  offline_gap: false,
                },
                {
                  observed_at_unix_secs: baseNow - 4_800,
                  used_percent: 10,
                  window_kind: "rolling_5h",
                  reset_boundary: true,
                  offline_gap: false,
                },
                {
                  observed_at_unix_secs: baseNow - 1_200,
                  used_percent: 35,
                  window_kind: "rolling_5h",
                  reset_boundary: false,
                  offline_gap: true,
                },
                {
                  observed_at_unix_secs: baseNow - 600,
                  used_percent: 99,
                  window_kind: null,
                  reset_boundary: false,
                  offline_gap: false,
                },
              ],
              "rolling_5h",
              { kind: "on_pace", headroom: 0.2 },
            ).state,
            status: "active",
            plan_label: "Claude Plan",
            sparkline: [],
            allowance_history: [
              {
                observed_at_unix_secs: baseNow - 6_000,
                used_percent: 40,
                window_kind: "rolling_5h",
                reset_boundary: false,
                offline_gap: false,
              },
              {
                observed_at_unix_secs: baseNow - 4_800,
                used_percent: 10,
                window_kind: "rolling_5h",
                reset_boundary: true,
                offline_gap: false,
              },
              {
                observed_at_unix_secs: baseNow - 1_200,
                used_percent: 35,
                window_kind: "rolling_5h",
                reset_boundary: false,
                offline_gap: true,
              },
              {
                observed_at_unix_secs: baseNow - 600,
                used_percent: 99,
                window_kind: null,
                reset_boundary: false,
                offline_gap: false,
              },
            ],
            top_attribution: null,
            windows: [
              {
                kind: "rolling_5h",
                pool_label: null,
                used: 0.35,
                elapsed: 0.4,
                window_secs: 18_000,
                resets_in_secs: 10_800,
                pace: { kind: "on_pace", headroom: 0.05 },
                observed_at_unix_secs: baseNow,
                cost_usd: null,
                budget_usd: null,
              },
              {
                kind: "weekly_7d",
                pool_label: null,
                used: 1,
                elapsed: 0.5,
                window_secs: 604_800,
                resets_in_secs: 302_400,
                pace: { kind: "exhausted" },
                observed_at_unix_secs: baseNow,
                cost_usd: null,
                budget_usd: null,
              },
            ],
          },
        },
        // Qualifies for rolling_5h (exhausted on 5h).
        makeProvider(
          "google_ultra",
          "Google AI",
          null,
          [
            {
              observed_at_unix_secs: baseNow - 3_000,
              used_percent: 80,
              window_kind: "rolling_5h",
              reset_boundary: false,
              offline_gap: false,
            },
            {
              observed_at_unix_secs: baseNow,
              used_percent: 100,
              window_kind: "rolling_5h",
              reset_boundary: false,
              offline_gap: false,
            },
          ],
          "rolling_5h",
          { kind: "exhausted" },
        ),
        // Only 1 rolling_5h point + 1 null point -> must be excluded.
        makeProvider("chat_gpt_plus", "ChatGPT", null, [
          {
            observed_at_unix_secs: baseNow - 300,
            used_percent: 15,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: baseNow,
            used_percent: 25,
            window_kind: null,
            reset_boundary: false,
            offline_gap: false,
          },
        ]),
        // Only 1 account with monthly history -> monthly group must be omitted.
        makeProvider(
          "open_code_go",
          "OpenCode",
          null,
          [
            {
              observed_at_unix_secs: baseNow - 3_600,
              used_percent: 20,
              window_kind: "monthly",
              reset_boundary: false,
              offline_gap: false,
            },
            {
              observed_at_unix_secs: baseNow,
              used_percent: 40,
              window_kind: "monthly",
              reset_boundary: false,
              offline_gap: false,
            },
          ],
          "monthly",
        ),
        // Degraded provider must be excluded.
        {
          id: "grok_ultra",
          display_name: "Grok",
          short_code: "Grok",
          source_health: "parse_error",
          detected_path: null,
          state: { status: "degraded", reason: "Bad payload" },
        },
        // Two weekly_7d peers (duplicate unlabeled key test).
        makeProvider(
          "git_hub_copilot",
          "Copilot",
          null,
          [
            {
              observed_at_unix_secs: baseNow - 7_200,
              used_percent: 12,
              window_kind: "weekly_7d",
              reset_boundary: false,
              offline_gap: false,
            },
            {
              observed_at_unix_secs: baseNow - 3_600,
              used_percent: 18,
              window_kind: "weekly_7d",
              reset_boundary: false,
              offline_gap: false,
            },
          ],
          "weekly_7d",
        ),
        makeProvider(
          "git_hub_copilot",
          "Copilot",
          null,
          [
            {
              observed_at_unix_secs: baseNow - 5_400,
              used_percent: 30,
              window_kind: "weekly_7d",
              reset_boundary: false,
              offline_gap: false,
            },
            {
              observed_at_unix_secs: baseNow - 1_800,
              used_percent: 50,
              window_kind: "weekly_7d",
              reset_boundary: false,
              offline_gap: false,
            },
          ],
          "weekly_7d",
        ),
      ],
    };

    const groups = buildSharedAllowanceComparison(snapshot, baseNow);
    expect(groups.map((g) => g.windowKind)).toEqual(["rolling_5h", "weekly_7d"]);

    const fiveHour = groups[0]!;
    expect(fiveHour.label).toBe("5h");
    expect(fiveHour.minTs).toBe(baseNow - 6_000);
    expect(fiveHour.maxTs).toBe(baseNow);
    expect(fiveHour.timestamps).toEqual([
      baseNow - 6_000,
      baseNow - 4_800,
      baseNow - 3_000,
      baseNow - 1_200,
      baseNow,
    ]);
    expect(fiveHour.series).toHaveLength(2);
    expect(fiveHour.series[0]?.points).toHaveLength(3);
    expect(fiveHour.series[0]?.resetCount).toBe(1);
    expect(fiveHour.series[0]?.gapCount).toBe(1);
    // weekly_7d exhaustion does not leak onto rolling_5h comparison.
    expect(fiveHour.series[0]?.severity).toBe("ok");
    expect(fiveHour.series[0]?.statusMarkers).toEqual([]);
    expect(fiveHour.series[1]?.severity).toBe("crit");
    expect(fiveHour.series[1]?.statusMarkers).toEqual([{ kind: "exhausted", label: "Exhausted" }]);

    const weekly = groups[1]!;
    expect(weekly.label).toBe("7d");
    expect(weekly.series.map((s) => s.key)).toEqual(["git_hub_copilot::", "git_hub_copilot::#2"]);
  });

  test("resolveComparisonSampleAtTimestamp returns No reading before first sample, inside offline gaps, and when stale beyond 30m", () => {
    const pts: AllowanceHistoryPoint[] = [
      {
        observed_at_unix_secs: 1_000,
        used_percent: 20,
        window_kind: "rolling_5h",
        reset_boundary: false,
        offline_gap: false,
      },
      {
        observed_at_unix_secs: 1_600,
        used_percent: 45,
        window_kind: "rolling_5h",
        reset_boundary: false,
        offline_gap: false,
      },
      {
        observed_at_unix_secs: 4_300,
        used_percent: 60,
        window_kind: "rolling_5h",
        reset_boundary: false,
        offline_gap: true,
      },
    ];

    expect(resolveComparisonSampleAtTimestamp([], 1_000)).toEqual({
      kind: "no_reading",
      reason: "empty",
    });
    expect(resolveComparisonSampleAtTimestamp(pts, 900)).toEqual({
      kind: "no_reading",
      reason: "before_first",
    });
    expect(resolveComparisonSampleAtTimestamp(pts, 1_000)).toEqual({
      kind: "sample",
      index: 0,
      point: pts[0],
      exact: true,
    });
    // Midpoint tie resolves to earlier observation without interpolation.
    expect(resolveComparisonSampleAtTimestamp(pts, 1_300)).toEqual({
      kind: "sample",
      index: 0,
      point: pts[0],
      exact: false,
    });
    expect(resolveComparisonSampleAtTimestamp(pts, 1_400)).toEqual({
      kind: "sample",
      index: 1,
      point: pts[1],
      exact: false,
    });
    // Strictly inside offline gap -> No reading.
    expect(resolveComparisonSampleAtTimestamp(pts, 2_500)).toEqual({
      kind: "no_reading",
      reason: "offline_gap",
    });
    // Exact post-gap observation is retained with its offline_gap marker.
    expect(resolveComparisonSampleAtTimestamp(pts, 4_300)).toEqual({
      kind: "sample",
      index: 2,
      point: pts[2],
      exact: true,
    });
    // Within 30m after last sample -> nearest latest reading marked non-exact.
    expect(resolveComparisonSampleAtTimestamp(pts, 4_600)).toEqual({
      kind: "sample",
      index: 2,
      point: pts[2],
      exact: false,
    });
    // More than 30m after last sample -> No reading.
    expect(resolveComparisonSampleAtTimestamp(pts, 6_500)).toEqual({
      kind: "no_reading",
      reason: "after_last",
    });

    // Flat-compressed plateau endpoints > 30m apart with offline_gap: false remain observed readings.
    const flatPts: AllowanceHistoryPoint[] = [
      {
        observed_at_unix_secs: 1_000,
        used_percent: 40,
        window_kind: "rolling_5h",
        reset_boundary: false,
        offline_gap: false,
      },
      {
        observed_at_unix_secs: 8_200,
        used_percent: 40,
        window_kind: "rolling_5h",
        reset_boundary: false,
        offline_gap: false,
      },
    ];
    expect(resolveComparisonSampleAtTimestamp(flatPts, 4_000)).toEqual({
      kind: "sample",
      index: 0,
      point: flatPts[0],
      exact: false,
    });
    expect(resolveComparisonSampleAtTimestamp(flatPts, 6_000)).toEqual({
      kind: "sample",
      index: 1,
      point: flatPts[1],
      exact: false,
    });
  });

  test("BurnScrubber aligns series on shared timeBounds, hides dot on No reading, and forwards pointer scrubs", () => {
    const history: AllowanceHistoryPoint[] = [
      {
        observed_at_unix_secs: 1_500,
        used_percent: 25,
        window_kind: "rolling_5h",
        reset_boundary: false,
        offline_gap: false,
      },
      {
        observed_at_unix_secs: 2_000,
        used_percent: 75,
        window_kind: "rolling_5h",
        reset_boundary: false,
        offline_gap: false,
      },
    ];
    const onScrub = vi.fn();
    render(() => (
      <BurnScrubber
        samples={[]}
        historyPoints={history}
        timeBounds={{ minTs: 1_000, maxTs: 2_000 }}
        highlightTimestamp={1_200}
        onHighlightTimestamp={onScrub}
        hideInput
        neutralStroke
        severity="ok"
        label="Shared peer curve"
      />
    ));

    // Shared 100% guide exists and healthy neutral curve uses --bar-neutral.
    expect(document.querySelector('line[stroke-dasharray="2 3"]')).not.toBeNull();
    const polyline = document.querySelector("polyline");
    expect(polyline?.getAttribute("stroke")).toBe("var(--bar-neutral)");
    // First point sits halfway across SVG_W=300 (150.0) because 1500 is midpoint of [1000, 2000].
    expect(polyline?.getAttribute("points")).toContain("150.0,");
    // Highlight at 1200 is before first sample -> hairline at 20%, gap flag, no dot, no range input.
    const cursor = document.querySelector<HTMLElement>(".pace-scrub-cursor")!;
    expect(cursor.style.left).toBe("20%");
    expect(cursor.getAttribute("data-gap")).toBe("true");
    expect(document.querySelector(".pace-scrub-dot")).toBeNull();
    expect(document.querySelector('input[type="range"]')).toBeNull();

    const graph = document.querySelector<HTMLElement>(".pace-scrub-graph")!;
    Object.defineProperty(graph, "getBoundingClientRect", {
      value: () => ({ left: 0, width: 200, top: 0, height: 54, right: 200, bottom: 54 }),
    });
    fireEvent.pointerDown(graph, { button: 0, clientX: 150 });
    expect(onScrub).toHaveBeenCalledWith(1_750);

    cleanup();
    render(() => (
      <BurnScrubber
        samples={[]}
        historyPoints={history}
        timeBounds={{ minTs: 1_000, maxTs: 2_000 }}
        highlightTimestamp={2_000}
        hideInput
        neutralStroke
        severity="ok"
        label="Shared peer curve"
      />
    ));
    expect(
      document.querySelector<HTMLElement>(".pace-scrub-cursor")?.getAttribute("data-gap"),
    ).toBeNull();
    expect(document.querySelector(".pace-scrub-dot")).not.toBeNull();
  });

  test("AllowanceCompareCard hides when no cadence has >= 2 peers, switches cadences, and scrubs peers in sync across refreshes", async () => {
    const soloSnapshot: DashboardSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      providers: bridge.PREVIEW_SNAPSHOT.providers.filter((p) => p.id === "claude_pro"),
    };
    const { unmount } = render(() => <AllowanceCompareCard snapshot={soloSnapshot} />);
    expect(screen.queryByTestId("allowance-compare-card")).toBeNull();
    unmount();

    const baseNow = 1_765_000_000;
    const makeMultiCadenceSnap = (extraTs?: number): DashboardSnapshot => {
      const snap = structuredClone(bridge.PREVIEW_SNAPSHOT);
      snap.evaluated_at_unix_secs = extraTs ?? baseNow;
      snap.captured_at_unix_secs = extraTs ?? baseNow;
      const claude = snap.providers.find((p) => p.id === "claude_pro")!;
      if (extraTs && claude.state.status === "active") {
        claude.state.allowance_history = [
          ...(claude.state.allowance_history ?? []),
          {
            observed_at_unix_secs: extraTs,
            used_percent: 78,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
        ];
      }
      // Add a second monthly peer so both 5h and 30d qualify.
      snap.providers.push({
        id: "git_hub_copilot",
        display_name: "Copilot",
        short_code: "Copilot",
        account_label: null,
        account_active: null,
        source_health: "live_local",
        detected_path: "~/.copilot",
        state: {
          status: "active",
          plan_label: "Copilot Pro",
          windows: [
            {
              kind: "monthly",
              pool_label: null,
              used: 0.55,
              elapsed: 0.5,
              window_secs: 2_592_000,
              resets_in_secs: 1_296_000,
              pace: { kind: "on_pace", headroom: 0.05 },
              observed_at_unix_secs: baseNow,
              cost_usd: null,
              budget_usd: null,
            },
          ],
          sparkline: [],
          allowance_history: [
            {
              observed_at_unix_secs: baseNow - 3_600,
              used_percent: 40,
              window_kind: "monthly",
              reset_boundary: false,
              offline_gap: false,
            },
            {
              observed_at_unix_secs: baseNow,
              used_percent: 55,
              window_kind: "monthly",
              reset_boundary: false,
              offline_gap: false,
            },
          ],
          top_attribution: null,
        },
        last_attempt: null,
        reset_tokens: null,
      });
      return snap;
    };

    const [snap, setSnap] = createSignal(makeMultiCadenceSnap());
    render(() => <AllowanceCompareCard snapshot={snap()} />);

    const card = screen.getByTestId("allowance-compare-card");
    expect(card).toBeTruthy();
    // Cadence switcher appears because both 5h and 30d have >= 2 peers.
    const switcher = within(card).getByRole("group", { name: "Comparison window cadence" });
    expect(within(switcher).getByRole("button", { name: "5h" }).getAttribute("aria-pressed")).toBe(
      "true",
    );
    expect(within(switcher).getByRole("button", { name: "30d" }).getAttribute("aria-pressed")).toBe(
      "false",
    );
    expect(screen.getByTestId("compare-reading-claude_pro::Personal").textContent).toContain("72%");
    expect(screen.getByTestId("compare-reading-google_ultra::").textContent).toContain("34%");
    expect(screen.getByTestId("compare-reading-chat_gpt_plus::").textContent).toContain("24%");

    // Scrub to index 0 (Claude's earliest sample, before Google AI and ChatGPT started).
    const initialGroup = buildSharedAllowanceComparison(snap(), baseNow).find(
      (g) => g.windowKind === "rolling_5h",
    )!;
    const slider = screen.getByRole("slider", {
      name: "Compare 5h allowance history",
    }) as HTMLInputElement;
    expect(slider.min).toBe(String(initialGroup.minTs));
    expect(slider.max).toBe(String(initialGroup.maxTs));
    fireEvent.input(slider, { target: { value: String(initialGroup.minTs) } });
    await waitFor(() => {
      expect(screen.getByTestId("compare-reading-claude_pro::Personal").textContent).toContain(
        "42%",
      );
      expect(screen.getByTestId("compare-reading-google_ultra::").textContent).toBe("No reading");
      expect(screen.getByTestId("compare-reading-chat_gpt_plus::").textContent).toBe("No reading");
    });

    // Scrub to Google AI's first sample (1_764_996_400), which lies inside Claude's offline gap.
    fireEvent.input(slider, { target: { value: "1764996400" } });
    await waitFor(() => {
      expect(screen.getByTestId("compare-reading-claude_pro::Personal").textContent).toBe(
        "No reading",
      );
      expect(screen.getByTestId("compare-reading-google_ultra::").textContent).toContain("12%");
      expect(screen.getByTestId("compare-reading-chat_gpt_plus::").textContent).toBe("No reading");
      expect(screen.getByTestId("compare-peer-claude_pro::Personal").textContent).toContain(
        "Offline gap",
      );
    });

    // Background snapshot refresh preserves the pinned scrub timestamp.
    setSnap(makeMultiCadenceSnap(baseNow + 300));
    await waitFor(() => {
      expect(screen.getByTestId("compare-reading-claude_pro::Personal").textContent).toBe(
        "No reading",
      );
      expect(screen.getByTestId("compare-reading-google_ultra::").textContent).toContain("12%");
    });

    // Switching cadence to 30d shows OpenCode + Copilot and resets scrub position to Latest.
    fireEvent.click(within(switcher).getByRole("button", { name: "30d" }));
    await waitFor(() => {
      expect(screen.getByTestId("allowance-compare-timestamp").textContent).toContain("Latest");
      expect(screen.getByTestId("compare-reading-open_code_go::").textContent).toContain("42%");
      expect(screen.getByTestId("compare-reading-git_hub_copilot::").textContent).toContain("55%");
    });
  });

  test("AllowanceCompareCard slider aligns proportionally on uneven timestamps and steps by union timestamp on keyboard input", async () => {
    const makePeer = (
      id: ProviderSnapshot["id"],
      display_name: string,
      points: AllowanceHistoryPoint[],
    ): ProviderSnapshot => ({
      id,
      display_name,
      short_code: display_name,
      account_label: null,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${id}`,
      state: {
        status: "active",
        plan_label: `${display_name} Plan`,
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.5,
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            pace: { kind: "on_pace", headroom: 0.1 },
            observed_at_unix_secs: 1_100,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        allowance_history: points,
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });

    const unevenSnapshot: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: 1_100,
      evaluated_at_unix_secs: 1_100,
      active_count: 2,
      degraded_count: 0,
      total_providers: 2,
      bottleneck: null,
      providers: [
        makePeer("claude_pro", "Claude", [
          {
            observed_at_unix_secs: 1_000,
            used_percent: 10,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_010,
            used_percent: 30,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_100,
            used_percent: 60,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
        ]),
        makePeer("google_ultra", "Google AI", [
          {
            observed_at_unix_secs: 1_000,
            used_percent: 20,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: 1_100,
            used_percent: 50,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
        ]),
      ],
    };

    render(() => <AllowanceCompareCard snapshot={unevenSnapshot} />);
    const slider = screen.getByRole("slider", {
      name: "Compare 5h allowance history",
    }) as HTMLInputElement;
    expect(slider.min).toBe("1000");
    expect(slider.max).toBe("1100");
    expect(slider.value).toBe("1100");

    // ArrowLeft steps from 1100 to union timestamp 1010 (10% elapsed), matching the chart hairline.
    fireEvent.keyDown(slider, { key: "ArrowLeft" });
    await waitFor(() => {
      expect(slider.value).toBe("1010");
      const cursor = document.querySelector<HTMLElement>(
        '[data-testid="compare-peer-claude_pro::"] .pace-scrub-cursor',
      );
      expect(cursor?.style.left).toBe("10%");
    });

    // Pointer/input at 1025 snaps to nearest union timestamp 1010.
    fireEvent.input(slider, { target: { value: "1025" } });
    await waitFor(() => {
      expect(slider.value).toBe("1010");
      const sliderFrac =
        (Number(slider.value) - Number(slider.min)) / (Number(slider.max) - Number(slider.min));
      expect(sliderFrac).toBeCloseTo(0.1, 5);
    });

    // Home jumps to 1000, ArrowRight steps to 1010, End returns to Latest (1100).
    fireEvent.keyDown(slider, { key: "Home" });
    await waitFor(() => expect(slider.value).toBe("1000"));
    fireEvent.keyDown(slider, { key: "ArrowRight" });
    await waitFor(() => expect(slider.value).toBe("1010"));
    fireEvent.keyDown(slider, { key: "End" });
    await waitFor(() => {
      expect(slider.value).toBe("1100");
      expect(screen.getByTestId("allowance-compare-timestamp").textContent).toContain("Latest");
    });
  });

  test("buildSharedAllowanceComparison matches status and pool_label strictly to the primary history window", () => {
    const baseNow = 1_765_000_000;
    const googleTwoPools: ProviderSnapshot = {
      id: "google_ultra",
      display_name: "Google AI",
      short_code: "Gemini",
      account_label: null,
      account_active: null,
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
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            pace: { kind: "on_pace", headroom: 0.16 },
            observed_at_unix_secs: baseNow,
            cost_usd: null,
            budget_usd: null,
          },
          {
            kind: "rolling_5h",
            pool_label: "Claude & GPT",
            used: 1,
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            pace: { kind: "exhausted" },
            observed_at_unix_secs: baseNow,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        allowance_history: [
          {
            observed_at_unix_secs: baseNow - 600,
            used_percent: 20,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: baseNow,
            used_percent: 34,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
        ],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    };

    const claudePeer: ProviderSnapshot = {
      id: "claude_pro",
      display_name: "Claude",
      short_code: "Claude",
      account_label: "Personal",
      account_active: null,
      source_health: "live_local",
      detected_path: "~/.claude",
      state: {
        status: "active",
        plan_label: "Claude Pro",
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.2,
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            pace: { kind: "on_pace", headroom: 0.3 },
            observed_at_unix_secs: baseNow,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        allowance_history: [
          {
            observed_at_unix_secs: baseNow - 600,
            used_percent: 10,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: baseNow,
            used_percent: 20,
            window_kind: "rolling_5h",
            reset_boundary: false,
            offline_gap: false,
          },
        ],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    };

    const snapshot: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: baseNow,
      evaluated_at_unix_secs: baseNow,
      active_count: 2,
      degraded_count: 0,
      total_providers: 2,
      bottleneck: null,
      providers: [googleTwoPools, claudePeer],
    };

    const groups = buildSharedAllowanceComparison(snapshot, baseNow);
    expect(groups).toHaveLength(1);
    const googleSeries = groups[0]!.series.find((s) => s.providerId === "google_ultra")!;
    // Primary history window is the first min-duration window (`Gemini`), not exhausted `Claude & GPT`.
    expect(googleSeries.poolLabel).toBe("Gemini");
    expect(googleSeries.severity).toBe("ok");
    expect(googleSeries.statusMarkers).toEqual([]);

    render(() => <AllowanceCompareCard snapshot={snapshot} />);
    const googleRow = screen.getByTestId("compare-peer-google_ultra::");
    expect(googleRow.textContent).toContain("Google AI · Gemini");
    expect(googleRow.textContent).not.toContain("Exhausted");
  });

  test("AllowanceCompareCard pins the displayed cadence once scrubbed so newly arriving cadences do not yank the user", async () => {
    const baseNow = 1_765_000_000;
    const makeWeeklyPeer = (
      id: ProviderSnapshot["id"],
      display_name: string,
    ): ProviderSnapshot => ({
      id,
      display_name,
      short_code: display_name,
      account_label: null,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${id}`,
      state: {
        status: "active",
        plan_label: `${display_name} Plan`,
        windows: [
          {
            kind: "weekly_7d",
            pool_label: null,
            used: 0.3,
            elapsed: 0.4,
            window_secs: 604_800,
            resets_in_secs: 300_000,
            pace: { kind: "on_pace", headroom: 0.1 },
            observed_at_unix_secs: baseNow,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        allowance_history: [
          {
            observed_at_unix_secs: baseNow - 3_600,
            used_percent: 20,
            window_kind: "weekly_7d",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: baseNow,
            used_percent: 30,
            window_kind: "weekly_7d",
            reset_boundary: false,
            offline_gap: false,
          },
        ],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });

    const initial: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: baseNow,
      evaluated_at_unix_secs: baseNow,
      active_count: 2,
      degraded_count: 0,
      total_providers: 2,
      bottleneck: null,
      providers: [
        makeWeeklyPeer("claude_pro", "Claude"),
        makeWeeklyPeer("google_ultra", "Google AI"),
      ],
    };
    const [snap, setSnap] = createSignal(initial);
    render(() => <AllowanceCompareCard snapshot={snap()} />);

    const slider = screen.getByRole("slider", { name: "Compare 7d allowance history" });
    fireEvent.keyDown(slider, { key: "ArrowLeft" });
    await waitFor(() => {
      expect(screen.getByTestId("allowance-compare-card").textContent).toContain("7d window");
    });

    // Background refresh introduces a qualifying 5h cadence group; user stays on 7d.
    const withFiveHour: DashboardSnapshot = {
      ...structuredClone(bridge.PREVIEW_SNAPSHOT),
      providers: [...initial.providers, ...structuredClone(bridge.PREVIEW_SNAPSHOT.providers)],
    };
    setSnap(withFiveHour);
    await waitFor(() => {
      expect(screen.getByTestId("allowance-compare-card").textContent).toContain("7d window");
      expect(screen.getByRole("button", { name: "7d" }).getAttribute("aria-pressed")).toBe("true");
    });
  });

  test("buildSharedAllowanceComparison separates 1h vs 5h durations, groups 30d/31d monthly windows, and emits both pacing and freshness markers", () => {
    const baseNow = 1_765_000_000;
    const makeDurationPeer = (
      id: ProviderSnapshot["id"],
      display_name: string,
      kind: "rolling_5h" | "weekly_7d" | "monthly" | "daily_api",
      windowSecs: number,
      pace:
        | { kind: "on_pace"; headroom: number }
        | { kind: "burning_hot"; overrun_ratio: number; projected_exhaustion_secs: number }
        | { kind: "exhausted" } = { kind: "on_pace", headroom: 0.2 },
      extra?: Partial<ProviderSnapshot>,
    ): ProviderSnapshot => ({
      id,
      display_name,
      short_code: display_name,
      account_label: null,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${id}`,
      state: {
        status: "active",
        plan_label: `${display_name} Plan`,
        windows: [
          {
            kind,
            pool_label: null,
            used: pace.kind === "exhausted" ? 1 : 0.4,
            elapsed: 0.4,
            window_secs: windowSecs,
            resets_in_secs: Math.floor(windowSecs / 2),
            pace,
            observed_at_unix_secs: baseNow,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        allowance_history: [
          {
            observed_at_unix_secs: baseNow - 600,
            used_percent: 25,
            window_kind: kind,
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: baseNow,
            used_percent: pace.kind === "exhausted" ? 100 : 40,
            window_kind: kind,
            reset_boundary: false,
            offline_gap: false,
          },
        ],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
      ...extra,
    });

    const snapshot: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: baseNow,
      evaluated_at_unix_secs: baseNow,
      active_count: 6,
      degraded_count: 0,
      total_providers: 6,
      bottleneck: null,
      providers: [
        // Two 1h peers (exhausted+stale, burning_hot+refresh failed).
        makeDurationPeer(
          "chat_gpt_plus",
          "Codex",
          "rolling_5h",
          3_600,
          { kind: "exhausted" },
          {
            source_health: "snapshot_cache",
          },
        ),
        makeDurationPeer(
          "grok_ultra",
          "Grok",
          "rolling_5h",
          3_600,
          { kind: "burning_hot", overrun_ratio: 1.5, projected_exhaustion_secs: 600 },
          {
            last_attempt: {
              kind: "transient_error",
              attempted_at_unix_secs: baseNow,
              detail: "timeout",
            },
          },
        ),
        // Two 5h peers (must stay separate from 1h).
        makeDurationPeer("claude_pro", "Claude", "rolling_5h", 18_000),
        makeDurationPeer("google_ultra", "Google AI", "rolling_5h", 18_000),
        // 30-day and 31-day monthly peers normalize together under monthly:2592000.
        makeDurationPeer("open_code_go", "OpenCode", "monthly", 30 * 86_400),
        makeDurationPeer("git_hub_copilot", "Copilot", "monthly", 31 * 86_400),
      ],
    };

    const groups = buildSharedAllowanceComparison(snapshot, baseNow);
    expect(groups.map((g) => ({ key: g.key, label: g.label }))).toEqual([
      { key: "rolling_5h:3600", label: "1h" },
      { key: "rolling_5h:18000", label: "5h" },
      { key: "monthly:2592000", label: "30d" },
    ]);

    const oneHour = groups[0]!;
    expect(oneHour.series[0]?.severity).toBe("crit");
    expect(oneHour.series[0]?.statusMarkers).toEqual([
      { kind: "exhausted", label: "Exhausted" },
      { kind: "degraded", label: "Stale" },
    ]);
    expect(oneHour.series[1]?.severity).toBe("warn");
    expect(oneHour.series[1]?.statusMarkers).toEqual([
      { kind: "burning_hot", label: "Burning hot" },
      { kind: "degraded", label: "Refresh failed" },
    ]);

    render(() => <AllowanceCompareCard snapshot={snapshot} />);
    const codexRow = screen.getByTestId("compare-peer-chat_gpt_plus::");
    expect(codexRow.textContent).toContain("Exhausted");
    expect(codexRow.textContent).toContain("Stale");
    const grokRow = screen.getByTestId("compare-peer-grok_ultra::");
    expect(grokRow.textContent).toContain("Burning hot");
    expect(grokRow.textContent).toContain("Refresh failed");

    // 1h and 5h both appear as distinct buttons even though they share window_kind rolling_5h.
    expect(screen.getByRole("button", { name: "1h" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "5h" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "30d" })).toBeTruthy();
  });

  test("AllowanceCompareCard scopes scrub pins per group key across fallback and return transitions", async () => {
    const baseNow = 1_765_000_000;
    const makePeer = (
      id: ProviderSnapshot["id"],
      display_name: string,
      kind: "rolling_5h" | "weekly_7d",
      windowSecs: number,
      t0: number,
      t1: number,
    ): ProviderSnapshot => ({
      id,
      display_name,
      short_code: display_name,
      account_label: null,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${id}`,
      state: {
        status: "active",
        plan_label: `${display_name} Plan`,
        windows: [
          {
            kind,
            pool_label: null,
            used: 0.4,
            elapsed: 0.4,
            window_secs: windowSecs,
            resets_in_secs: Math.floor(windowSecs / 2),
            pace: { kind: "on_pace", headroom: 0.1 },
            observed_at_unix_secs: t1,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        allowance_history: [
          {
            observed_at_unix_secs: t0,
            used_percent: 20,
            window_kind: kind,
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: t1,
            used_percent: 40,
            window_kind: kind,
            reset_boundary: false,
            offline_gap: false,
          },
        ],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });

    const fiveHourPeers = [
      makePeer("claude_pro", "Claude", "rolling_5h", 18_000, baseNow - 1_200, baseNow),
      makePeer("google_ultra", "Google AI", "rolling_5h", 18_000, baseNow - 1_200, baseNow),
    ];
    const weeklyPeers = [
      makePeer("open_code_go", "OpenCode", "weekly_7d", 604_800, baseNow - 7_200, baseNow),
      makePeer("git_hub_copilot", "Copilot", "weekly_7d", 604_800, baseNow - 7_200, baseNow),
    ];
    const snapWith = (providers: ProviderSnapshot[]): DashboardSnapshot => ({
      schema_version: 2,
      captured_at_unix_secs: baseNow,
      evaluated_at_unix_secs: baseNow,
      active_count: providers.length,
      degraded_count: 0,
      total_providers: providers.length,
      bottleneck: null,
      providers,
    });

    const [snap, setSnap] = createSignal(snapWith([...fiveHourPeers, ...weeklyPeers]));
    render(() => <AllowanceCompareCard snapshot={snap()} />);

    // Select 7d and pin to its earliest timestamp (baseNow - 7_200).
    fireEvent.click(screen.getByRole("button", { name: "7d" }));
    const sevenDaySlider = (await screen.findByRole("slider", {
      name: "Compare 7d allowance history",
    })) as HTMLInputElement;
    fireEvent.keyDown(sevenDaySlider, { key: "Home" });
    await waitFor(() => expect(sevenDaySlider.value).toBe(String(baseNow - 7_200)));

    // Drop 7d below 2 peers -> fallback 5h opens cleanly at Latest (not 7d's timestamp).
    setSnap(snapWith([...fiveHourPeers, weeklyPeers[0]!]));
    const fiveHourSlider = (await screen.findByRole("slider", {
      name: "Compare 5h allowance history",
    })) as HTMLInputElement;
    expect(fiveHourSlider.value).toBe(String(baseNow));
    expect(screen.getByTestId("allowance-compare-timestamp").textContent).toContain("Latest");

    // 7d returns untouched -> restores 7d at its pinned timestamp (baseNow - 7_200).
    setSnap(snapWith([...fiveHourPeers, ...weeklyPeers]));
    const restoredSevenDay = (await screen.findByRole("slider", {
      name: "Compare 7d allowance history",
    })) as HTMLInputElement;
    expect(restoredSevenDay.value).toBe(String(baseNow - 7_200));

    // Drop 7d again, scrub fallback 5h to baseNow - 1_200, then restore 7d -> stays on 5h at its pin.
    setSnap(snapWith([...fiveHourPeers, weeklyPeers[0]!]));
    const fallbackFiveHour = (await screen.findByRole("slider", {
      name: "Compare 5h allowance history",
    })) as HTMLInputElement;
    fireEvent.keyDown(fallbackFiveHour, { key: "Home" });
    await waitFor(() => expect(fallbackFiveHour.value).toBe(String(baseNow - 1_200)));
    setSnap(snapWith([...fiveHourPeers, ...weeklyPeers]));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "5h" }).getAttribute("aria-pressed")).toBe("true");
      expect(
        (screen.getByRole("slider", { name: "Compare 5h allowance history" }) as HTMLInputElement)
          .value,
      ).toBe(String(baseNow - 1_200));
    });
  });

  test("AllowanceCompareCard clears prior pin on explicit cadence switch and opens fallback at Latest", async () => {
    const baseNow = 1_765_000_000;
    const makePeer = (
      id: ProviderSnapshot["id"],
      display_name: string,
      kind: "rolling_5h" | "weekly_7d",
      windowSecs: number,
      t0: number,
      t1: number,
    ): ProviderSnapshot => ({
      id,
      display_name,
      short_code: display_name,
      account_label: null,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${id}`,
      state: {
        status: "active",
        plan_label: `${display_name} Plan`,
        windows: [
          {
            kind,
            pool_label: null,
            used: 0.4,
            elapsed: 0.4,
            window_secs: windowSecs,
            resets_in_secs: Math.floor(windowSecs / 2),
            pace: { kind: "on_pace", headroom: 0.1 },
            observed_at_unix_secs: t1,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        allowance_history: [
          {
            observed_at_unix_secs: t0,
            used_percent: 20,
            window_kind: kind,
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: t1,
            used_percent: 40,
            window_kind: kind,
            reset_boundary: false,
            offline_gap: false,
          },
        ],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });

    const fiveHourPeers = [
      makePeer("claude_pro", "Claude", "rolling_5h", 18_000, baseNow - 1_200, baseNow),
      makePeer("google_ultra", "Google AI", "rolling_5h", 18_000, baseNow - 1_200, baseNow),
    ];
    const weeklyPeers = [
      makePeer("open_code_go", "OpenCode", "weekly_7d", 604_800, baseNow - 7_200, baseNow),
      makePeer("git_hub_copilot", "Copilot", "weekly_7d", 604_800, baseNow - 7_200, baseNow),
    ];
    const snapWith = (providers: ProviderSnapshot[]): DashboardSnapshot => ({
      schema_version: 2,
      captured_at_unix_secs: baseNow,
      evaluated_at_unix_secs: baseNow,
      active_count: providers.length,
      degraded_count: 0,
      total_providers: providers.length,
      bottleneck: null,
      providers,
    });

    const [snap, setSnap] = createSignal(snapWith([...fiveHourPeers, ...weeklyPeers]));
    render(() => <AllowanceCompareCard snapshot={snap()} />);

    // Scrub 5h to its earlier timestamp, then explicitly switch to 7d.
    const initialFiveHour = screen.getByRole("slider", {
      name: "Compare 5h allowance history",
    }) as HTMLInputElement;
    fireEvent.keyDown(initialFiveHour, { key: "Home" });
    await waitFor(() => expect(initialFiveHour.value).toBe(String(baseNow - 1_200)));

    fireEvent.click(screen.getByRole("button", { name: "7d" }));
    const sevenDaySlider = (await screen.findByRole("slider", {
      name: "Compare 7d allowance history",
    })) as HTMLInputElement;
    expect(sevenDaySlider.value).toBe(String(baseNow));

    // Drop 7d below 2 peers -> fallback 5h opens at Latest instead of its old saved pin.
    setSnap(snapWith([...fiveHourPeers, weeklyPeers[0]!]));
    const fallbackFiveHour = (await screen.findByRole("slider", {
      name: "Compare 5h allowance history",
    })) as HTMLInputElement;
    expect(fallbackFiveHour.value).toBe(String(baseNow));
    expect(screen.getByTestId("allowance-compare-timestamp").textContent).toContain("Latest");

    // Restore 7d, pin 7d to its earliest timestamp, drop 7d, then restore 7d untouched -> restores 7d's pin.
    setSnap(snapWith([...fiveHourPeers, ...weeklyPeers]));
    const restoredSevenDay = (await screen.findByRole("slider", {
      name: "Compare 7d allowance history",
    })) as HTMLInputElement;
    fireEvent.keyDown(restoredSevenDay, { key: "Home" });
    await waitFor(() => expect(restoredSevenDay.value).toBe(String(baseNow - 7_200)));

    setSnap(snapWith([...fiveHourPeers, weeklyPeers[0]!]));
    const secondFallback = (await screen.findByRole("slider", {
      name: "Compare 5h allowance history",
    })) as HTMLInputElement;
    expect(secondFallback.value).toBe(String(baseNow));
    expect(screen.getByTestId("allowance-compare-timestamp").textContent).toContain("Latest");

    setSnap(snapWith([...fiveHourPeers, ...weeklyPeers]));
    const repinnedSevenDay = (await screen.findByRole("slider", {
      name: "Compare 7d allowance history",
    })) as HTMLInputElement;
    expect(repinnedSevenDay.value).toBe(String(baseNow - 7_200));

    // Explicitly clicking 5h clears 5h's prior pin and opens at Latest even across a refresh.
    fireEvent.click(screen.getByRole("button", { name: "5h" }));
    const explicitFiveHour = (await screen.findByRole("slider", {
      name: "Compare 5h allowance history",
    })) as HTMLInputElement;
    expect(explicitFiveHour.value).toBe(String(baseNow));
    expect(screen.getByTestId("allowance-compare-timestamp").textContent).toContain("Latest");

    setSnap({
      ...snapWith([...fiveHourPeers, ...weeklyPeers]),
      captured_at_unix_secs: baseNow + 60,
      evaluated_at_unix_secs: baseNow + 60,
    });
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "5h" }).getAttribute("aria-pressed")).toBe("true");
      expect(
        (screen.getByRole("slider", { name: "Compare 5h allowance history" }) as HTMLInputElement)
          .value,
      ).toBe(String(baseNow));
      expect(screen.getByTestId("allowance-compare-timestamp").textContent).toContain("Latest");
    });
  });

  test("AllowanceCompareCard steps across sparse timestamps with PageUp and PageDown", async () => {
    const claudeTimestamps = [1_000, 1_020, 1_250, 1_900, 3_000];
    const googleTimestamps = [1_000, 1_005, 1_200, 1_600, 2_400, 3_000];
    // Union timestamps (9 entries, lastIdx = 8 -> pageStep = round(8 / 4) = 2):
    // [1000, 1005, 1020, 1200, 1250, 1600, 1900, 2400, 3000]
    const makePeer = (
      id: ProviderSnapshot["id"],
      display_name: string,
      timestamps: number[],
    ): ProviderSnapshot => ({
      id,
      display_name,
      short_code: display_name,
      account_label: null,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${id}`,
      state: {
        status: "active",
        plan_label: `${display_name} Plan`,
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used: 0.5,
            elapsed: 0.5,
            window_secs: 18_000,
            resets_in_secs: 9_000,
            pace: { kind: "on_pace", headroom: 0.1 },
            observed_at_unix_secs: 3_000,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        allowance_history: timestamps.map((ts, idx) => ({
          observed_at_unix_secs: ts,
          used_percent: (idx + 1) * 10,
          window_kind: "rolling_5h" as const,
          reset_boundary: false,
          offline_gap: false,
        })),
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });

    render(() => (
      <AllowanceCompareCard
        snapshot={{
          schema_version: 2,
          captured_at_unix_secs: 3_000,
          evaluated_at_unix_secs: 3_000,
          active_count: 2,
          degraded_count: 0,
          total_providers: 2,
          bottleneck: null,
          providers: [
            makePeer("claude_pro", "Claude", claudeTimestamps),
            makePeer("google_ultra", "Google AI", googleTimestamps),
          ],
        }}
      />
    ));

    const slider = screen.getByRole("slider", {
      name: "Compare 5h allowance history",
    }) as HTMLInputElement;
    expect(slider.value).toBe("3000");

    const pageDown1 = new KeyboardEvent("keydown", {
      key: "PageDown",
      bubbles: true,
      cancelable: true,
    });
    slider.dispatchEvent(pageDown1);
    expect(pageDown1.defaultPrevented).toBe(true);
    await waitFor(() => expect(slider.value).toBe("1900"));
    expect(screen.getByTestId("allowance-compare-timestamp").textContent).not.toContain("Latest");

    fireEvent.keyDown(slider, { key: "PageDown" });
    await waitFor(() => expect(slider.value).toBe("1250"));

    const pageUp1 = new KeyboardEvent("keydown", {
      key: "PageUp",
      bubbles: true,
      cancelable: true,
    });
    slider.dispatchEvent(pageUp1);
    expect(pageUp1.defaultPrevented).toBe(true);
    await waitFor(() => expect(slider.value).toBe("1900"));

    fireEvent.keyDown(slider, { key: "PageUp" });
    await waitFor(() => {
      expect(slider.value).toBe("3000");
      expect(screen.getByTestId("allowance-compare-timestamp").textContent).toContain("Latest");
    });

    // Clamps cleanly at both bounds (PageDown from index 1 clamps to index 0).
    fireEvent.keyDown(slider, { key: "PageUp" });
    await waitFor(() => expect(slider.value).toBe("3000"));
    fireEvent.keyDown(slider, { key: "Home" });
    await waitFor(() => expect(slider.value).toBe("1000"));
    fireEvent.keyDown(slider, { key: "ArrowRight" });
    await waitFor(() => expect(slider.value).toBe("1005"));
    fireEvent.keyDown(slider, { key: "PageDown" });
    await waitFor(() => expect(slider.value).toBe("1000"));
    fireEvent.keyDown(slider, { key: "PageUp" });
    await waitFor(() => expect(slider.value).toBe("1020"));
  });

  test("formatHistoryTimestamp includes dates when comparison spans >= 7 calendar days", () => {
    // 2025-12-01 09:00 UTC (Monday) and 2025-12-08 09:00 UTC (next Monday)
    const mon1 = Date.UTC(2025, 11, 1, 9, 0, 0) / 1_000;
    const mon2 = Date.UTC(2025, 11, 8, 9, 0, 0) / 1_000;
    expect(spanRequiresHistoryDate(mon1, mon2, mon2, 0)).toBe(true);
    expect(formatHistoryTimestamp(mon1, mon2, 0, true)).toBe("Dec 1 09:00");
    expect(formatHistoryTimestamp(mon2, mon2, 0, true)).toBe("Dec 8 09:00");
    // Cross-year date includes year cleanly.
    const decPrev = Date.UTC(2024, 11, 30, 9, 0, 0) / 1_000;
    expect(formatHistoryTimestamp(decPrev, mon2, 0, true)).toBe("Dec 30 2024 09:00");

    // 7-day comparison card uses date-qualified span bounds, active readout, and aria-valuetext.
    const makeWeeklyPeer = (
      id: ProviderSnapshot["id"],
      display_name: string,
    ): ProviderSnapshot => ({
      id,
      display_name,
      short_code: display_name,
      account_label: null,
      account_active: null,
      source_health: "live_local",
      detected_path: `/tmp/${id}`,
      state: {
        status: "active",
        plan_label: `${display_name} Plan`,
        windows: [
          {
            kind: "weekly_7d",
            pool_label: null,
            used: 0.5,
            elapsed: 0.5,
            window_secs: 604_800,
            resets_in_secs: 302_400,
            pace: { kind: "on_pace", headroom: 0.1 },
            observed_at_unix_secs: mon2,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [],
        allowance_history: [
          {
            observed_at_unix_secs: mon1,
            used_percent: 10,
            window_kind: "weekly_7d",
            reset_boundary: false,
            offline_gap: false,
          },
          {
            observed_at_unix_secs: mon2,
            used_percent: 50,
            window_kind: "weekly_7d",
            reset_boundary: false,
            offline_gap: false,
          },
        ],
        top_attribution: null,
      },
      last_attempt: null,
      reset_tokens: null,
    });

    render(() => (
      <AllowanceCompareCard
        snapshot={{
          schema_version: 2,
          captured_at_unix_secs: mon2,
          evaluated_at_unix_secs: mon2,
          active_count: 2,
          degraded_count: 0,
          total_providers: 2,
          bottleneck: null,
          providers: [
            makeWeeklyPeer("claude_pro", "Claude"),
            makeWeeklyPeer("google_ultra", "Google AI"),
          ],
        }}
      />
    ));

    const expectedStart = formatHistoryTimestamp(mon1, mon2, undefined, true);
    const expectedEnd = formatHistoryTimestamp(mon2, mon2, undefined, true);
    expect(expectedStart).not.toBe(expectedEnd);
    const card = screen.getByTestId("allowance-compare-card");
    expect(card.textContent).toContain(`${expectedStart}–${expectedEnd}`);
    expect(screen.getByTestId("allowance-compare-timestamp").textContent).toBe(
      `Latest · ${expectedEnd}`,
    );
    const slider = screen.getByRole("slider", { name: "Compare 7d allowance history" });
    expect(slider.getAttribute("aria-valuetext")).toContain(`Latest, ${expectedEnd}`);
  });

  test("renders connected zero and positive credit balances, Live via API, Balance label, and gates budget hints", async () => {
    const now = 1_765_000_000;
    const balanceSnap: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: now,
      evaluated_at_unix_secs: now,
      active_count: 2,
      degraded_count: 0,
      total_providers: 2,
      bottleneck: null,
      providers: [
        {
          id: "deepseek",
          display_name: "DeepSeek",
          short_code: "DeepSeek",
          account_label: "default",
          account_active: null,
          source_health: "live_api",
          detected_path: null,
          state: {
            status: "active",
            plan_label: "DeepSeek",
            windows: [
              {
                kind: "balance",
                pool_label: "Credit balance",
                used: 1,
                elapsed: null,
                window_secs: 2_592_000,
                resets_in_secs: null,
                pace: { kind: "exhausted" },
                observed_at_unix_secs: now,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
          last_attempt: null,
          reset_tokens: null,
          quota_model: "credit_balance",
          credit_balances: [
            { currency: "USD", remaining: 0, observed_at_unix_secs: now },
            { currency: "CNY", remaining: 50, observed_at_unix_secs: now },
          ],
        },
        {
          id: "kimi",
          display_name: "Kimi",
          short_code: "Kimi",
          account_label: "default",
          account_active: null,
          source_health: "live_api",
          detected_path: null,
          state: {
            status: "active",
            plan_label: "Moonshot (USD)",
            windows: [],
            sparkline: [],
            top_attribution: null,
          },
          last_attempt: null,
          reset_tokens: null,
          quota_model: "credit_balance",
          credit_balances: [{ currency: "USD", remaining: 14.2, observed_at_unix_secs: now }],
        },
      ],
    };

    const [liveSnap, setLiveSnap] = createSignal<DashboardSnapshot>(balanceSnap);
    const { unmount } = render(() => (
      <PopoverView
        snapshot={liveSnap()}
        uiAppearance={makeAppearance()}
        refreshing={false}
        onOpenSettings={() => {}}
      />
    ));
    expect(screen.getByText("$0.00 USD")).toBeTruthy();
    expect(screen.getByText("¥50.00 CNY")).toBeTruthy();
    expect(screen.getByText("$14.20 USD")).toBeTruthy();
    expect(screen.getByText(/Credit balance/)).toBeTruthy();
    expect(screen.queryByText(/30d/)).toBeNull();

    // Open Kimi's balance-only Details drawer and verify account, provenance, and observation age.
    fireEvent.click(screen.getByRole("button", { name: "Show Kimi details" }));
    await waitFor(() => {
      expect(screen.getByText("Live via API")).toBeTruthy();
      expect(screen.getByText("default")).toBeTruthy();
      expect(screen.getByText(/observed/i)).toBeTruthy();
      expect(
        screen.getByRole("button", { name: "Hide Kimi details" }).getAttribute("aria-expanded"),
      ).toBe("true");
    });

    // Keep drawer open across sub-cent, tiny positive, degraded, and recovery refreshes.
    const kimiWith = (
      state: DashboardSnapshot["providers"][number]["state"],
      credit_balances: NonNullable<DashboardSnapshot["providers"][number]["credit_balances"]>,
      source_health: DashboardSnapshot["providers"][number]["source_health"] = "live_api",
    ): DashboardSnapshot => ({
      ...balanceSnap,
      providers: [
        balanceSnap.providers[0]!,
        { ...balanceSnap.providers[1]!, state, credit_balances, source_health },
      ],
    });
    setLiveSnap(
      kimiWith(balanceSnap.providers[1]!.state, [
        { currency: "USD", remaining: 0.001, observed_at_unix_secs: now },
      ]),
    );
    await waitFor(() => expect(screen.getByText("$0.0010 USD")).toBeTruthy());
    setLiveSnap(
      kimiWith(balanceSnap.providers[1]!.state, [
        { currency: "USD", remaining: 0.00001, observed_at_unix_secs: now },
      ]),
    );
    await waitFor(() => expect(screen.getByText("<$0.0001 USD")).toBeTruthy());
    setLiveSnap(kimiWith({ status: "degraded", reason: "temporary outage" }, [], "parse_error"));
    await waitFor(() => expect(screen.getByText(/temporary outage/)).toBeTruthy());
    setLiveSnap(
      kimiWith(balanceSnap.providers[1]!.state, [
        { currency: "USD", remaining: 9.5, observed_at_unix_secs: now },
      ]),
    );
    await waitFor(() => {
      expect(screen.getByText("$9.50 USD")).toBeTruthy();
      expect(screen.getByText("Live via API")).toBeTruthy();
    });
    unmount();

    // Unsupported provider with a cached "Daily budget" window must NOT recommend `pace budget set`.
    const unsupportedBudgetSnap: DashboardSnapshot = {
      ...balanceSnap,
      providers: [
        {
          id: "deepseek",
          display_name: "DeepSeek",
          short_code: "DeepSeek",
          account_label: "default",
          account_active: null,
          source_health: "snapshot_cache",
          detected_path: null,
          state: {
            status: "active",
            plan_label: "DeepSeek",
            windows: [
              {
                kind: "daily_api",
                pool_label: "Daily budget",
                used: 0.4,
                elapsed: 0.5,
                window_secs: 86_400,
                resets_in_secs: 43_200,
                pace: { kind: "on_pace", headroom: 0.1 },
                observed_at_unix_secs: now,
                cost_usd: 4,
                budget_usd: 10,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
          last_attempt: null,
          reset_tokens: null,
          quota_model: "credit_balance",
          credit_balances: [{ currency: "USD", remaining: 0.00001, observed_at_unix_secs: now }],
        },
        balanceSnap.providers[1]!,
      ],
    };
    render(() => (
      <SettingsWindow
        snapshot={unsupportedBudgetSnap}
        activeTab="providers"
        onChangeTab={() => {}}
        uiAppearance={makeAppearance()}
        onUpdatePreferences={async () => true}
        onEditMenuBarRules={() => {}}
      />
    ));
    const dsRow = screen.getByText("DeepSeek").closest("[data-settings-provider-row]");
    const kimiRow = screen.getByText("Kimi").closest("[data-settings-provider-row]");
    expect(dsRow?.textContent).not.toContain("pace budget set");
    expect(kimiRow?.textContent).toContain("Live via API");
    expect(kimiRow?.textContent).toContain("Provider-reported credit balance.");
    expect(kimiRow?.textContent).toContain("pace budget set");
  });

  test("covers half-cent rounding parity, stale/local-budget drawers, timestamp-only balance reset, and Settings previews", async () => {
    const { formatCurrencyBalance } = await import("./lib/format");
    expect(formatCurrencyBalance("USD", 0.125)).toBe("$0.13 USD");
    expect(formatCurrencyBalance("USD", -0.125)).toBe("-$0.13 USD");

    const now = 1_765_000_000;
    const staleKimiSnap: DashboardSnapshot = {
      schema_version: 2,
      captured_at_unix_secs: now,
      active_count: 2,
      degraded_count: 0,
      total_providers: 2,
      bottleneck: null,
      providers: [
        {
          id: "deepseek",
          display_name: "DeepSeek",
          short_code: "DeepSeek",
          account_label: "default",
          account_active: null,
          source_health: "live_api",
          detected_path: null,
          state: {
            status: "active",
            plan_label: "DeepSeek",
            windows: [],
            sparkline: [],
            top_attribution: null,
          },
          last_attempt: null,
          reset_tokens: null,
          quota_model: "credit_balance",
          credit_balances: [
            { currency: "USD", remaining: 0, observed_at_unix_secs: now },
            { currency: "CNY", remaining: 50, observed_at_unix_secs: now },
          ],
        },
        {
          id: "kimi",
          display_name: "Kimi",
          short_code: "Kimi",
          account_label: "default",
          account_active: null,
          source_health: "live_api",
          detected_path: null,
          state: {
            status: "active",
            plan_label: "Moonshot",
            windows: [
              {
                kind: "balance",
                pool_label: "Key limit",
                used: 0.25,
                elapsed: null,
                window_secs: 2_592_000,
                resets_in_secs: null,
                resets_at_unix_secs: now + 7200,
                pace: { kind: "unknown" },
                observed_at_unix_secs: now - 900,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
          last_attempt: null,
          reset_tokens: null,
          quota_model: "credit_balance",
          credit_balances: [{ currency: "USD", remaining: 5, observed_at_unix_secs: now - 900 }],
        },
      ],
    };

    const pop = render(() => (
      <PopoverView
        snapshot={staleKimiSnap}
        nowUnix={now}
        refreshing={false}
        uiAppearance={makeAppearance()}
        onOpenSettings={() => {}}
      />
    ));
    expect(screen.getByText(/pace unknown/)).toBeTruthy();
    expect(screen.getByText(/2h/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Show Kimi details" }));
    await waitFor(() => {
      expect(screen.getAllByText(/Stale/).length).toBeGreaterThan(0);
    });
    pop.unmount();

    // Local budget window on a live_api provider shows "Live via local CLI" in drawer.
    const localBudgetSnap: DashboardSnapshot = {
      ...staleKimiSnap,
      providers: [
        {
          ...staleKimiSnap.providers[1]!,
          state: {
            status: "active",
            plan_label: "Moonshot",
            windows: [
              {
                kind: "monthly",
                pool_label: "Monthly budget",
                used: 0.3,
                elapsed: 0.5,
                window_secs: 2_592_000,
                resets_in_secs: 86_400,
                pace: { kind: "on_pace", headroom: 0.2 },
                observed_at_unix_secs: now,
                cost_usd: 3,
                budget_usd: 10,
                is_local_budget: true,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
        },
      ],
    };
    const lb = render(() => (
      <PopoverView
        snapshot={localBudgetSnap}
        nowUnix={now}
        refreshing={false}
        uiAppearance={makeAppearance()}
        onOpenSettings={() => {}}
      />
    ));
    fireEvent.click(screen.getByRole("button", { name: "Show Kimi details" }));
    await waitFor(() => expect(screen.getByText("Live via local CLI")).toBeTruthy());
    lb.unmount();

    // Settings menu bar preview shows positive-first balance across providers (skipping verified-only OpenRouter)
    // and pinned preview matches.
    const verifiedFirstSnap: DashboardSnapshot = {
      ...staleKimiSnap,
      providers: [
        {
          id: "openrouter",
          display_name: "OpenRouter",
          short_code: "OpenRouter",
          account_label: "default",
          account_active: null,
          source_health: "live_api",
          detected_path: null,
          state: {
            status: "active",
            plan_label: "OpenRouter",
            windows: [],
            sparkline: [],
            top_attribution: null,
          },
          last_attempt: null,
          reset_tokens: null,
          quota_model: "credit_balance",
          credit_balances: [
            {
              currency: "USD",
              remaining: null,
              note: "Key verified; set a key limit for a quota meter",
              observed_at_unix_secs: now,
            },
          ],
        },
        staleKimiSnap.providers[0]!,
      ],
    };
    const setAuto = render(() => (
      <SettingsWindow
        snapshot={verifiedFirstSnap}
        activeTab="menubar"
        onChangeTab={() => {}}
        uiAppearance={makeAppearance({ menu_bar_display: "icon_full", tray_focus: "auto" })}
        onUpdatePreferences={async () => true}
        onEditMenuBarRules={() => {}}
      />
    ));
    expect(screen.getByText("DeepSeek ¥50.00 CNY")).toBeTruthy();
    expect(screen.getByText(/Auto showing DeepSeek ¥50.00 CNY credit balance/)).toBeTruthy();
    setAuto.unmount();

    const setPinned = render(() => (
      <SettingsWindow
        snapshot={verifiedFirstSnap}
        activeTab="menubar"
        onChangeTab={() => {}}
        uiAppearance={makeAppearance({ menu_bar_display: "icon_full", tray_focus: "deepseek" })}
        onUpdatePreferences={async () => true}
        onEditMenuBarRules={() => {}}
      />
    ));
    expect(screen.getByText("DeepSeek ¥50.00 CNY")).toBeTruthy();
    expect(screen.getByText(/Pinned to DeepSeek: tracking DeepSeek ¥50.00 CNY/)).toBeTruthy();
    setPinned.unmount();

    // Settings Auto explanation shows "Pace unknown" when bottleneck has an absolute reset anchor.
    const absResetAutoSnap: DashboardSnapshot = {
      ...staleKimiSnap,
      bottleneck: {
        provider_id: "openrouter",
        provider_short: "OpenRouter",
        pool_label: "Key limit",
        window_kind: "balance",
        used_percent: 25,
        resets_in_secs: null,
        resets_at_unix_secs: now + 7200,
        pace: { kind: "unknown" },
      },
      providers: [verifiedFirstSnap.providers[0]!],
    };
    const setAbs = render(() => (
      <SettingsWindow
        snapshot={absResetAutoSnap}
        activeTab="menubar"
        onChangeTab={() => {}}
        uiAppearance={makeAppearance({ menu_bar_display: "icon_full", tray_focus: "auto" })}
        onUpdatePreferences={async () => true}
        onEditMenuBarRules={() => {}}
      />
    ));
    expect(screen.getByText(/2h00m/)).toBeTruthy();
    expect(screen.getByText(/Pace unknown/)).toBeTruthy();
    expect(screen.queryByText(/Reset unknown/)).toBeNull();
    setAbs.unmount();

    // Settings Appearance live preview passes nowUnix into BulletBar for absolute-only resets.
    const appAbsSnap: DashboardSnapshot = {
      ...staleKimiSnap,
      bottleneck: null,
      providers: [
        {
          ...verifiedFirstSnap.providers[0]!,
          state: {
            status: "active",
            plan_label: "OpenRouter",
            windows: [
              {
                kind: "balance",
                pool_label: "Key limit",
                used: 0.25,
                elapsed: null,
                window_secs: 2_592_000,
                resets_in_secs: null,
                resets_at_unix_secs: now + 7200,
                pace: { kind: "unknown" },
                observed_at_unix_secs: now,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
        },
      ],
    };
    const setAppear = render(() => (
      <SettingsWindow
        snapshot={appAbsSnap}
        activeTab="appearance"
        onChangeTab={() => {}}
        uiAppearance={makeAppearance()}
        onUpdatePreferences={async () => true}
        onEditMenuBarRules={() => {}}
      />
    ));
    expect(screen.getByText(/· 2h/)).toBeTruthy();
    expect(screen.getByText("pace unknown")).toBeTruthy();
    expect(screen.getByRole("meter").getAttribute("aria-valuetext")).toContain("resets 2h");
    setAppear.unmount();

    // Exhausted Kimi (Balance window), verified-only OpenRouter, and rejected/empty hints in Settings.
    const hintSnap: DashboardSnapshot = {
      ...staleKimiSnap,
      providers: [
        verifiedFirstSnap.providers[0]!,
        {
          ...staleKimiSnap.providers[1]!,
          state: {
            status: "active",
            plan_label: "Moonshot",
            windows: [
              {
                kind: "balance",
                pool_label: "Credit balance",
                used: 1,
                elapsed: null,
                window_secs: 2_592_000,
                resets_in_secs: null,
                pace: { kind: "exhausted" },
                observed_at_unix_secs: now,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
          credit_balances: [{ currency: "USD", remaining: 0, observed_at_unix_secs: now }],
        },
        {
          id: "deepseek",
          display_name: "DeepSeek",
          short_code: "DeepSeek",
          account_label: "default",
          account_active: null,
          source_health: "parse_error",
          detected_path: null,
          state: { status: "degraded", reason: "rejected key" },
          last_attempt: null,
          reset_tokens: null,
          quota_model: "credit_balance",
          credit_balances: [],
        },
      ],
    };
    const setHints = render(() => (
      <SettingsWindow
        snapshot={hintSnap}
        activeTab="providers"
        onChangeTab={() => {}}
        uiAppearance={makeAppearance()}
        onUpdatePreferences={async () => true}
        onEditMenuBarRules={() => {}}
      />
    ));
    const orRow = document.querySelector('[data-settings-provider-row="openrouter"]');
    const kimiRow = document.querySelector('[data-settings-provider-row="kimi"]');
    const dsRow = document.querySelector('[data-settings-provider-row="deepseek"]');
    expect(orRow?.textContent).toContain("API key verified");
    expect(orRow?.textContent).not.toContain("Provider-reported credit balance.");
    expect(kimiRow?.textContent).toContain("Provider-reported credit balance.");
    expect(kimiRow?.textContent).not.toContain("Provider-reported budget window.");
    expect(dsRow?.textContent).not.toContain("API key verified");
    setHints.unmount();

    // Exhausted empty-balance DeepSeek shows credit balance hint (not "Connect an API key").
    const dsEmptySnap: DashboardSnapshot = {
      ...staleKimiSnap,
      bottleneck: null,
      providers: [
        {
          id: "deepseek",
          display_name: "DeepSeek",
          short_code: "DeepSeek",
          account_label: "default",
          account_active: null,
          source_health: "live_api",
          detected_path: null,
          state: {
            status: "active",
            plan_label: "DeepSeek",
            windows: [
              {
                kind: "balance",
                pool_label: "Credit balance",
                used: 1,
                elapsed: null,
                window_secs: 2_592_000,
                resets_in_secs: null,
                pace: { kind: "exhausted" },
                observed_at_unix_secs: now,
                cost_usd: null,
                budget_usd: null,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
          last_attempt: null,
          reset_tokens: null,
          quota_model: "credit_balance",
          credit_balances: [],
        },
      ],
    };
    const setDsEmpty = render(() => (
      <SettingsWindow
        snapshot={dsEmptySnap}
        activeTab="providers"
        onChangeTab={() => {}}
        uiAppearance={makeAppearance()}
        onUpdatePreferences={async () => true}
        onEditMenuBarRules={() => {}}
      />
    ));
    const dsEmptyRow = document.querySelector('[data-settings-provider-row="deepseek"]');
    expect(dsEmptyRow?.textContent).toContain("Provider-reported credit balance.");
    expect(dsEmptyRow?.textContent).not.toContain("Connect an API key");
    setDsEmpty.unmount();

    // Multi-account balance-only DeepSeek keeps account identity in Settings Auto and Pinned previews.
    const dsMultiSnap: DashboardSnapshot = {
      ...staleKimiSnap,
      bottleneck: null,
      providers: [
        {
          id: "deepseek",
          display_name: "DeepSeek",
          short_code: "DeepSeek",
          account_label: "personal",
          account_active: true,
          source_health: "live_api",
          detected_path: null,
          state: {
            status: "active",
            plan_label: "DeepSeek",
            windows: [],
            sparkline: [],
            top_attribution: null,
          },
          last_attempt: null,
          reset_tokens: null,
          quota_model: "credit_balance",
          credit_balances: [{ currency: "USD", remaining: 5, observed_at_unix_secs: now }],
        },
        {
          id: "deepseek",
          display_name: "DeepSeek",
          short_code: "DeepSeek",
          account_label: "work",
          account_active: false,
          source_health: "live_api",
          detected_path: null,
          state: {
            status: "active",
            plan_label: "DeepSeek",
            windows: [],
            sparkline: [],
            top_attribution: null,
          },
          last_attempt: null,
          reset_tokens: null,
          quota_model: "credit_balance",
          credit_balances: [{ currency: "USD", remaining: 10, observed_at_unix_secs: now }],
        },
      ],
    };
    const setDsAuto = render(() => (
      <SettingsWindow
        snapshot={dsMultiSnap}
        activeTab="menubar"
        onChangeTab={() => {}}
        uiAppearance={makeAppearance({ tray_focus: "auto" })}
        onUpdatePreferences={async () => true}
        onEditMenuBarRules={() => {}}
      />
    ));
    expect(screen.getAllByText(/DeepSeek \(personal\) \$5\.00 USD/).length).toBeGreaterThan(0);
    setDsAuto.unmount();

    const setDsPin = render(() => (
      <SettingsWindow
        snapshot={dsMultiSnap}
        activeTab="menubar"
        onChangeTab={() => {}}
        uiAppearance={makeAppearance({ tray_focus: "deepseek" })}
        onUpdatePreferences={async () => true}
        onEditMenuBarRules={() => {}}
      />
    ));
    expect(screen.getAllByText(/DeepSeek \(personal\) \$5\.00 USD/).length).toBeGreaterThan(0);
    setDsPin.unmount();

    // Imported Kimi "Daily budget" without is_local_budget is not misclassified as a local budget.
    const importedKimiSnap: DashboardSnapshot = {
      ...staleKimiSnap,
      bottleneck: null,
      providers: [
        {
          id: "kimi",
          display_name: "Kimi",
          short_code: "Kimi",
          account_label: "default",
          account_active: null,
          source_health: "snapshot_cache",
          detected_path: null,
          state: {
            status: "active",
            plan_label: "Kimi",
            windows: [
              {
                kind: "daily_api",
                pool_label: "Daily budget",
                used: 1,
                elapsed: null,
                window_secs: 86_400,
                resets_in_secs: null,
                pace: { kind: "exhausted" },
                observed_at_unix_secs: now,
                cost_usd: null,
                budget_usd: 10,
              },
            ],
            sparkline: [],
            top_attribution: null,
          },
          last_attempt: null,
          reset_tokens: null,
          quota_model: "credit_balance",
          credit_balances: [],
        },
      ],
    };
    const setImpKimi = render(() => (
      <SettingsWindow
        snapshot={importedKimiSnap}
        activeTab="providers"
        onChangeTab={() => {}}
        uiAppearance={makeAppearance()}
        onUpdatePreferences={async () => true}
        onEditMenuBarRules={() => {}}
      />
    ));
    const impKimiRow = document.querySelector('[data-settings-provider-row="kimi"]');
    expect(impKimiRow?.textContent).toContain("Credit balance");
    expect(impKimiRow?.textContent).not.toContain("Local budget");
    expect(impKimiRow?.textContent).not.toContain("pace budget unset");
    setImpKimi.unmount();

    // Verified-only OpenRouter retained in snapshot_cache during grace keeps verified-key guidance.
    const verifiedGraceSnap: DashboardSnapshot = {
      ...staleKimiSnap,
      bottleneck: null,
      providers: [
        {
          ...verifiedFirstSnap.providers[0]!,
          source_health: "snapshot_cache",
        },
      ],
    };
    const setOrGrace = render(() => (
      <SettingsWindow
        snapshot={verifiedGraceSnap}
        activeTab="providers"
        onChangeTab={() => {}}
        uiAppearance={makeAppearance()}
        onUpdatePreferences={async () => true}
        onEditMenuBarRules={() => {}}
      />
    ));
    const orGraceRow = document.querySelector('[data-settings-provider-row="openrouter"]');
    expect(orGraceRow?.textContent).toContain(
      "API key verified; set a key limit on the provider for a quota meter.",
    );
    expect(orGraceRow?.textContent).not.toContain("Connect an API key");
    setOrGrace.unmount();

    // Fresh local budgets report "Live via local CLI" even on snapshot_cache grace providers,
    // while timeout-carried, aged ambient-cache, and legacy snapshots show "Cached local telemetry".
    for (const [sourceHealth, localLive, aged, expectedLabel] of [
      ["web_session", true, false, "Live via local CLI"],
      ["browser_extension", true, false, "Live via local CLI"],
      ["snapshot_cache", true, false, "Live via local CLI"],
      ["snapshot_cache", false, false, "Cached local telemetry"],
      ["snapshot_cache", undefined, false, "Cached local telemetry"],
      ["snapshot_cache", false, true, "Cached local telemetry"],
    ] as const) {
      const webLocalSnap: DashboardSnapshot = {
        ...staleKimiSnap,
        bottleneck: null,
        providers: [
          {
            id: "claude_pro",
            display_name: "Claude",
            short_code: "Claude",
            account_label: "default",
            account_active: null,
            source_health: sourceHealth,
            detected_path: null,
            state: {
              status: "active",
              plan_label: "Claude",
              windows: [
                {
                  kind: "daily_api",
                  pool_label: "Daily budget",
                  used: 0.4,
                  elapsed: 0.5,
                  window_secs: 86_400,
                  resets_in_secs: 43_200,
                  pace: { kind: "on_pace", headroom: 0.1 },
                  observed_at_unix_secs: aged ? now - 660 : localLive === true ? now : now - 120,
                  cost_usd: 4,
                  budget_usd: 10,
                  is_local_budget: true,
                  ...(localLive === undefined ? {} : { local_budget_live: localLive }),
                },
              ],
              sparkline: [],
              top_attribution: null,
            },
            last_attempt:
              localLive === true
                ? null
                : aged
                  ? {
                      kind: "stale",
                      attempted_at_unix_secs: now,
                      detail: "Cached observation is older than 10m",
                      retry_after_unix_secs: null,
                    }
                  : {
                      kind: "transient_error",
                      attempted_at_unix_secs: now,
                      detail: "Command timed out",
                      retry_after_unix_secs: null,
                    },
            reset_tokens: null,
            quota_model: "subscription_window",
            credit_balances: [],
          },
        ],
      };
      const wView = render(() => (
        <PopoverView
          snapshot={webLocalSnap}
          nowUnix={now}
          refreshing={false}
          uiAppearance={makeAppearance()}
          onOpenSettings={() => {}}
        />
      ));
      fireEvent.click(screen.getByRole("button", { name: "Show Claude details" }));
      await waitFor(() => expect(screen.getByText(expectedLabel)).toBeTruthy());
      if (expectedLabel === "Cached local telemetry") {
        expect(screen.queryByText("Live via local CLI")).toBeNull();
      }
      wView.unmount();
    }
  });
});
