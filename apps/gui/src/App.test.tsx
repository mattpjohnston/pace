import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterEach, describe, expect, test, vi } from "vitest";
import App from "./App";
import { PopoverView } from "./components/PopoverView";
import * as bridge from "./lib/bridge";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  delete document.documentElement.dataset.theme;
  delete document.documentElement.dataset.vibrancy;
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

    expect(screen.getByText("Not connected: Grok")).toBeTruthy();
    expect(screen.queryByText(/grok login/)).toBeNull();

    const inspectorBtn = screen.getByRole("button", { name: "Inspector" });
    fireEvent.click(inspectorBtn);

    await waitFor(() => {
      const diagnostics = screen.getByText("CLI paths & diagnostics").closest("details");
      expect(diagnostics).toBeTruthy();
      expect(diagnostics?.open).toBe(false);
      expect(screen.getByText("grok login").tagName).toBe("CODE");
      expect(screen.queryByText(/`grok login`/)).toBeNull();
      expect(screen.getByRole("img", { name: "Claude Pro burn trend" })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Compact HUD" }));
    await waitFor(() => {
      expect(screen.queryByText("CLI paths & diagnostics")).toBeNull();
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
    expect(screen.queryByText(/Not connected:.*Grok/)).toBeNull();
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
      channel_hint:
        "Download the latest NSIS installer from https://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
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
    expect(screen.getByText("v1.1.0 → v1.2.0 · Signed update ready")).toBeTruthy();
    expect(screen.queryByText(/Download the latest NSIS installer/)).toBeNull();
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

  test("surfaces non-restarting outcomes, tray install state across mode switches, and clears stale errors", async () => {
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
    const installSpy = vi
      .spyOn(bridge, "installInAppUpdate")
      .mockResolvedValueOnce("Already up to date")
      .mockRejectedValueOnce(new Error("stale local error"));

    render(() => <App />);
    await waitFor(() => {
      expect(pushNotice).toBeDefined();
      expect(pushInstallState).toBeDefined();
    });

    fireEvent.click(await screen.findByRole("button", { name: "Inspector" }));
    fireEvent.click(await screen.findByRole("button", { name: "Install & Restart" }));

    await waitFor(() => {
      expect(screen.getByText("Already up to date")).toBeTruthy();
    });

    // Tray starts install, user switches back to Compact HUD and returns to Inspector.
    pushInstallState?.({ installing: true, message: null });
    await waitFor(() => {
      const pendingButton = screen.getByRole("button", { name: "Installing…" });
      expect((pendingButton as HTMLButtonElement).disabled).toBe(true);
    });
    expect(screen.queryByText("Already up to date")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Compact HUD" }));
    fireEvent.click(screen.getByRole("button", { name: "Inspector" }));
    await waitFor(() => {
      const pendingButton = screen.getByRole("button", { name: "Installing…" });
      expect((pendingButton as HTMLButtonElement).disabled).toBe(true);
    });

    // Tray finishes with error -> surfaced neutrally in Inspector.
    pushInstallState?.({ installing: false, message: "network timeout" });
    await waitFor(() => {
      expect(screen.getByText("network timeout")).toBeTruthy();
      expect(screen.getByRole("button", { name: "Install & Restart" })).toBeTruthy();
    });

    // Clear backend message, trigger local error, then have tray overwrite it while STILL mounted.
    pushInstallState?.({ installing: false, message: null });
    fireEvent.click(screen.getByRole("button", { name: "Install & Restart" }));
    await waitFor(() => {
      expect(installSpy).toHaveBeenCalledTimes(2);
      expect(screen.getByText("stale local error")).toBeTruthy();
    });

    pushInstallState?.({ installing: true, message: null });
    await waitFor(() => {
      expect(screen.queryByText("stale local error")).toBeNull();
    });
    pushInstallState?.({ installing: false, message: "tray error B" });
    await waitFor(() => {
      expect(screen.getByText("tray error B")).toBeTruthy();
      expect(screen.queryByText("stale local error")).toBeNull();
    });

    // Restarting state renders status message even while `installing: true`.
    pushInstallState?.({ installing: true, message: "Installed v1.2.0; restarting…" });
    await waitFor(() => {
      const pendingButton = screen.getByRole("button", { name: "Installing…" });
      expect((pendingButton as HTMLButtonElement).disabled).toBe(true);
      expect(screen.getByText("Installed v1.2.0; restarting…")).toBeTruthy();
    });

    // `restart_required: true` hides stale backend `updateInstallState.message`.
    pushInstallState?.({ installing: false, message: "stale backend message" });
    pushNotice?.({
      current_version: "1.1.0",
      latest_version: "1.2.0",
      release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
      channel_hint: "Download the latest .AppImage",
      restart_required: true,
      in_app_update_ready: false,
    });
    await waitFor(() => {
      expect(screen.getByText("Updated on disk · Restart pace from tray")).toBeTruthy();
      expect(screen.queryByText("stale backend message")).toBeNull();
    });
  });

  test("hides prior error during pending retry and clears local status on backend reset or newer release", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchUpdateNotice").mockResolvedValue({
      current_version: "1.1.0",
      latest_version: "1.2.0",
      release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
      channel_hint: "Signed update ready",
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
    vi.spyOn(bridge, "installInAppUpdate")
      .mockImplementationOnce(
        () =>
          new Promise<string>((resolve) => {
            resolveRetry = resolve;
          }),
      )
      .mockRejectedValueOnce(new Error("v1.2.0 install error"));

    render(() => <App />);
    await waitFor(() => {
      expect(pushNotice).toBeDefined();
      expect(pushInstallState).toBeDefined();
    });

    fireEvent.click(await screen.findByRole("button", { name: "Inspector" }));
    await screen.findByRole("button", { name: "Install & Restart" });

    // Stale backend error hides immediately when retry click enters pending state.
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

    // Backend emitting `{ installing: false, message: null }` clears localStatus cleanly.
    resolveRetry?.("Already up to date");
    await waitFor(() => {
      expect(screen.getByText("Already up to date")).toBeTruthy();
    });

    pushInstallState?.({ installing: false, message: null });
    await waitFor(() => {
      expect(screen.queryByText("Already up to date")).toBeNull();
    });

    // Transitioning to a newer eligible release version also clears localStatus without unmount.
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
        state: {
          status: "unconfigured" as const,
          hint: "Not configured yet",
        },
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

    const connectSpy = vi
      .spyOn(bridge, "connectClaudeCode")
      .mockResolvedValueOnce({
        ok: false,
        message: "Existing statusLine hook found (custom-bar). Click Replace hook to overwrite.",
        status: {
          ...installableSetup,
          claude_hook: { kind: "conflict", existing_command: "custom-bar" },
        },
      })
      .mockResolvedValueOnce({
        ok: true,
        message: "Connected Claude Code hook in ~/.claude/settings.json",
        status: {
          ...installableSetup,
          claude_hook: { kind: "configured" },
        },
      });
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
      expect(screen.getByRole("button", { name: "Connect Claude Code" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Install pace CLI" })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Connect Claude Code" }));
    await waitFor(() => {
      expect(connectSpy).toHaveBeenCalledWith(false, false);
      expect(screen.getByRole("button", { name: "Keep & connect" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Replace" })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Replace" }));
    await waitFor(() => {
      expect(connectSpy).toHaveBeenCalledWith(true, false);
      expect(
        screen.getByText("Connected Claude Code hook in ~/.claude/settings.json"),
      ).toBeTruthy();
    });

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

  test("opens Inspector Setup & Preferences on pace://open-setup and keeps active Popover uncluttered", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue({
      launch_at_login: true,
      launch_at_login_supported: true,
      claude_detected: true,
      claude_hook: { kind: "not_configured" },
      cli_link: { kind: "installed", path: "/opt/homebrew/bin/pace" },
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors,
    });
    let pushOpenSetup: (() => void) | undefined;
    vi.spyOn(bridge, "subscribeOpenSetup").mockImplementation(async (handler) => {
      pushOpenSetup = handler;
      return () => {};
    });

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Claude Pro")).toBeTruthy();
      expect(pushOpenSetup).toBeDefined();
    });

    // Active Popover keeps setup controls hidden so Layer 1 stays uncluttered.
    expect(screen.queryByText("Setup & Preferences")).toBeNull();
    expect(screen.queryByRole("switch", { name: "Launch at login" })).toBeNull();

    pushOpenSetup?.();
    await waitFor(() => {
      expect(screen.getByText("Setup & Preferences")).toBeTruthy();
      expect(
        screen.getByRole("switch", { name: "Launch at login" }).getAttribute("aria-checked"),
      ).toBe("true");
      expect(screen.getByRole("button", { name: "Connect Claude Code" })).toBeTruthy();
      expect(screen.getByText("/opt/homebrew/bin/pace")).toBeTruthy();
    });
  });

  test("prevents onboarding flash, ignores stale refreshSetup, scrolls on pending open-setup, and clears stale setupMessage on focus", async () => {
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
    const baseSetup: bridge.SetupStatus = {
      launch_at_login: false,
      launch_at_login_supported: true,
      claude_detected: true,
      claude_hook: { kind: "not_configured" },
      cli_link: { kind: "not_applicable" },
      web_connectors: bridge.PREVIEW_SETUP_STATUS.web_connectors,
    };

    let resolveInitialSetup!: (s: bridge.SetupStatus) => void;
    let resolveStaleFocusSetup!: (s: bridge.SetupStatus) => void;
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(emptySnapshot);
    let pushOpenSetup: (() => void) | undefined;
    vi.spyOn(bridge, "subscribeOpenSetup").mockImplementation(async (handler) => {
      pushOpenSetup = handler;
      return () => {};
    });
    vi.spyOn(bridge, "consumePendingOpenSetup").mockResolvedValue(true);
    const fetchSetupSpy = vi
      .spyOn(bridge, "fetchSetupStatus")
      .mockImplementationOnce(
        () =>
          new Promise<bridge.SetupStatus>((resolve) => {
            resolveInitialSetup = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise<bridge.SetupStatus>((resolve) => {
            resolveStaleFocusSetup = resolve;
          }),
      )
      .mockResolvedValue({
        ...baseSetup,
        launch_at_login: true,
        claude_hook: { kind: "configured" },
      });

    const scrollSpy = vi.fn();
    Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
      configurable: true,
      value: scrollSpy,
    });

    vi.spyOn(bridge, "setLaunchAtLogin")
      .mockResolvedValueOnce({
        ok: true,
        message: "Launch at login enabled",
        status: { ...baseSetup, launch_at_login: true },
      })
      .mockResolvedValueOnce({
        ok: false,
        message: "Temporary launchd failure",
        status: { ...baseSetup, launch_at_login: true, claude_hook: { kind: "configured" } },
      });
    vi.spyOn(bridge, "connectClaudeCode").mockResolvedValueOnce({
      ok: false,
      message: "Existing hook found (other). Click Replace hook to overwrite.",
      status: {
        ...baseSetup,
        launch_at_login: true,
        claude_hook: { kind: "conflict", existing_command: "other" },
      },
    });

    render(() => <App />);

    // While setupStatus is pending, Connect Claude Code button must not flash.
    await waitFor(() => {
      expect(fetchSetupSpy).toHaveBeenCalledTimes(1);
    });
    expect(screen.queryByRole("button", { name: "Connect Claude Code" })).toBeNull();

    // Resolving setupStatus triggers scrollIntoView for queued cold-start open-setup!
    resolveInitialSetup(baseSetup);
    await waitFor(() => {
      expect(screen.getByText("Setup & Preferences")).toBeTruthy();
      expect(scrollSpy).toHaveBeenCalledTimes(1);
    });

    // Focus triggers stale fetchSetupStatus (#2), then user enables Launch at login before it finishes.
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

    // Resolving the out-of-order fetchSetupStatus MUST NOT revert Launch at login back to false!
    resolveStaleFocusSetup({ ...baseSetup, launch_at_login: false });
    await Promise.resolve();
    await Promise.resolve();
    expect(
      screen.getByRole("switch", { name: "Launch at login" }).getAttribute("aria-checked"),
    ).toBe("true");

    // Conflict message is shown with live region semantics, then cleared on external fix + focus refresh.
    fireEvent.click(screen.getByRole("button", { name: "Connect Claude Code" }));
    const statusMsg = await screen.findByRole("status", { name: "Setup status" });
    expect(statusMsg.textContent).toContain("Existing hook found (other)");

    fireEvent.focus(window);
    await waitFor(() => {
      expect(screen.queryByRole("status", { name: "Setup status" })).toBeNull();
      expect(screen.getByText("Connected")).toBeTruthy();
    });

    // Returning to Compact HUD and reopening Inspector normally must NOT replay scrollIntoView.
    fireEvent.click(screen.getByRole("button", { name: "Compact HUD" }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Inspector" })).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Inspector" }));
    await waitFor(() => {
      expect(screen.getByRole("tab", { name: "Details" }).getAttribute("aria-selected")).toBe(
        "true",
      );
    });
    fireEvent.click(screen.getByRole("tab", { name: "Settings" }));
    await waitFor(() => {
      expect(screen.getByText("Setup & Preferences")).toBeTruthy();
    });
    expect(scrollSpy).toHaveBeenCalledTimes(1);

    // Tray Setup & Preferences (pace://open-setup) clears stale non-Claude setupMessage via refreshSetup(true).
    fireEvent.click(screen.getByRole("switch", { name: "Launch at login" }));
    expect((await screen.findByRole("status", { name: "Setup status" })).textContent).toContain(
      "Temporary launchd failure",
    );

    pushOpenSetup?.();
    await waitFor(() => {
      expect(screen.queryByRole("status", { name: "Setup status" })).toBeNull();
      expect(scrollSpy).toHaveBeenCalledTimes(2);
    });
  });

  test("connects, syncs, reconnects, and disconnects isolated web accounts and shows provenance badges", async () => {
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
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) => {
        if (p.id === "claude_pro") {
          return {
            ...p,
            source_health: "web_session" as const,
            detected_path: null,
          };
        }
        if (p.id === "chat_gpt_plus") {
          return {
            ...p,
            source_health: "browser_extension" as const,
            detected_path: null,
          };
        }
        return p;
      }),
    };

    const initialSetup: bridge.SetupStatus = {
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: [
        {
          provider: "claude_pro",
          display_name: "Claude Pro",
          site_label: "claude.ai",
          syncing: false,
          state: { kind: "disconnected" },
        },
        {
          provider: "chat_gpt_plus",
          display_name: "ChatGPT Plus",
          site_label: "chatgpt.com",
          syncing: false,
          state: { kind: "connected", last_sync_unix: 1_765_000_000, note: null },
        },
        {
          provider: "grok_ultra",
          display_name: "Grok Ultra",
          site_label: "grok.com",
          syncing: false,
          state: { kind: "needs_attention", reason: "Session expired" },
        },
        {
          provider: "google_ultra",
          display_name: "Google Ultra",
          site_label: "gemini.google.com",
          syncing: false,
          state: { kind: "disconnected" },
        },
      ],
    };

    const fetchSnapshotSpy = vi
      .spyOn(bridge, "fetchDashboardSnapshot")
      .mockResolvedValueOnce(emptySnapshot)
      .mockResolvedValue(webSnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(initialSetup);

    let pushSnapshot: ((next: typeof bridge.PREVIEW_SNAPSHOT) => void) | undefined;
    vi.spyOn(bridge, "subscribeSnapshotUpdates").mockImplementation(async (handler) => {
      pushSnapshot = handler;
      return () => {};
    });

    let pushSetupUpdated: (() => void) | undefined;
    vi.spyOn(bridge, "subscribeSetupUpdated").mockImplementation(async (handler) => {
      pushSetupUpdated = handler;
      return () => {};
    });

    const connectWebSpy = vi.spyOn(bridge, "connectWebProvider").mockResolvedValue({
      ok: true,
      message: "Sign in to Claude Pro in the opened window",
      status: {
        ...initialSetup,
        web_connectors: initialSetup.web_connectors.map((c) =>
          c.provider === "claude_pro" ? { ...c, state: { kind: "signing_in" as const } } : c,
        ),
      },
    });
    const refreshWebSpy = vi.spyOn(bridge, "refreshWebProvider").mockResolvedValue({
      ok: true,
      message: "Syncing ChatGPT Plus web usage…",
      status: initialSetup,
    });
    const disconnectWebSpy = vi.spyOn(bridge, "disconnectWebProvider").mockResolvedValue({
      ok: true,
      message: "Disconnected Grok Ultra and cleared its isolated session",
      status: {
        ...initialSetup,
        web_connectors: initialSetup.web_connectors.map((c) =>
          c.provider === "grok_ultra" ? { ...c, state: { kind: "disconnected" as const } } : c,
        ),
      },
    });

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Connect web account")).toBeTruthy();
    });

    // Empty-state Get started uses WCAG label-in-name labels aligned with visible button text.
    const geminiBtn = screen.getByRole("button", { name: "Sign in to Gemini" });
    expect(geminiBtn.textContent).toBe("Gemini");
    fireEvent.click(screen.getByRole("button", { name: "Sign in to Claude" }));
    await waitFor(() => {
      expect(connectWebSpy).toHaveBeenCalledWith("claude_pro");
      expect(screen.getByText("Sign in to Claude Pro in the opened window")).toBeTruthy();
    });

    // Backend drives snapshot refreshes via pace://snapshot alongside pace://setup-updated.
    pushSetupUpdated?.();
    await waitFor(() => {
      expect(fetchSnapshotSpy).toHaveBeenCalledTimes(2);
    });
    pushSnapshot?.(webSnapshot);
    await waitFor(() => {
      expect(screen.queryByText("Connect web account")).toBeNull();
    });

    // Open Inspector Details for provenance badges, then Settings tab for web account actions.
    fireEvent.click(screen.getByRole("button", { name: "Inspector" }));
    await waitFor(() => {
      expect(screen.getByText("Web")).toBeTruthy();
      expect(screen.getByText("Ext")).toBeTruthy();
      expect(screen.getAllByText("CLI").length).toBeGreaterThan(0);
      expect(screen.getByText("web session")).toBeTruthy();
      expect(screen.getByText("extension")).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("tab", { name: "Settings" }));
    await waitFor(() => {
      expect(screen.getByText("Web accounts (isolated sign-in)")).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Sync ChatGPT Plus" }));
    await waitFor(() => {
      expect(refreshWebSpy).toHaveBeenCalledWith("chat_gpt_plus");
    });

    fireEvent.click(screen.getByRole("button", { name: "Reconnect Grok Ultra" }));
    await waitFor(() => {
      expect(connectWebSpy).toHaveBeenCalledWith("grok_ultra");
    });

    fireEvent.click(screen.getByRole("button", { name: "Disconnect Grok Ultra" }));
    await waitFor(() => {
      expect(disconnectWebSpy).toHaveBeenCalledWith("grok_ultra");
    });
  });

  test("queues setup-updated while setupBusy, clears Syncing message on state change, and renders markers & errors", async () => {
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
    const initialSetup: bridge.SetupStatus = {
      ...bridge.PREVIEW_SETUP_STATUS,
      web_connectors: [
        {
          provider: "claude_pro",
          display_name: "Claude Pro",
          site_label: "claude.ai",
          syncing: false,
          state: { kind: "signing_in" },
        },
        {
          provider: "chat_gpt_plus",
          display_name: "ChatGPT Plus",
          site_label: "chatgpt.com",
          syncing: false,
          state: { kind: "connected", last_sync_unix: 1_765_000_000, note: "Plan synced" },
        },
        {
          provider: "grok_ultra",
          display_name: "Grok Ultra",
          site_label: "grok.com",
          syncing: false,
          state: { kind: "needs_attention", reason: "Session expired" },
        },
        {
          provider: "google_ultra",
          display_name: "Google Ultra",
          site_label: "gemini.google.com",
          syncing: false,
          state: { kind: "disconnected" },
        },
      ],
    };
    const syncedSetup: bridge.SetupStatus = {
      ...initialSetup,
      web_connectors: initialSetup.web_connectors.map((c) => {
        if (c.provider === "claude_pro") {
          return {
            ...c,
            state: { kind: "connected" as const, last_sync_unix: 1_765_000_100, note: "max" },
          };
        }
        if (c.provider === "chat_gpt_plus") {
          return {
            ...c,
            state: { kind: "connected" as const, last_sync_unix: 1_765_000_200, note: "plus" },
          };
        }
        return c;
      }),
    };
    const syncingSetup: bridge.SetupStatus = {
      ...syncedSetup,
      web_connectors: syncedSetup.web_connectors.map((c) =>
        c.provider === "chat_gpt_plus" ? { ...c, syncing: true } : c,
      ),
    };
    const updatedReasonSetup: bridge.SetupStatus = {
      ...syncedSetup,
      web_connectors: syncedSetup.web_connectors.map((c) =>
        c.provider === "grok_ultra"
          ? { ...c, state: { kind: "needs_attention" as const, reason: "Challenge required" } }
          : c,
      ),
    };

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(emptySnapshot);
    const fetchSetupSpy = vi
      .spyOn(bridge, "fetchSetupStatus")
      .mockResolvedValueOnce(initialSetup)
      .mockResolvedValueOnce(syncedSetup)
      .mockResolvedValueOnce(syncedSetup)
      .mockResolvedValue(updatedReasonSetup);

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
      .mockResolvedValueOnce({
        ok: false,
        message: "Sign-in already in progress",
        status: syncedSetup,
      })
      .mockRejectedValueOnce(new Error("WebView backend offline"));
    vi.spyOn(bridge, "refreshWebProvider").mockResolvedValue({
      ok: true,
      message: "Syncing ChatGPT Plus web usage…",
      status: syncingSetup,
    });

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Connect web account")).toBeTruthy();
    });

    // Popover shows explicit visual markers, connected tooltip note, and WCAG label-in-name labels.
    expect(screen.getByRole("button", { name: "Focus Claude sign-in" }).textContent).toBe(
      "Claude…",
    );
    const connectedChatGptBtn = screen.getByRole("button", { name: "ChatGPT connected" });
    expect(connectedChatGptBtn.textContent).toBe("✓ ChatGPT");
    expect(connectedChatGptBtn.getAttribute("title")).toBe("Plan synced");
    const reconnectGrokBtn = screen.getByRole("button", { name: "Reconnect Grok" });
    expect(reconnectGrokBtn.textContent).toBe("▲ Grok");
    expect(reconnectGrokBtn.getAttribute("title")).toBe("Session expired");
    expect(screen.getByRole("button", { name: "Sign in to Gemini" }).textContent).toBe("Gemini");

    // Inspector Settings shows Focus + Disconnect for signing_in and ▲ prefix for needs_attention.
    fireEvent.click(screen.getByRole("button", { name: "Inspector" }));
    fireEvent.click(await screen.findByRole("tab", { name: "Settings" }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Focus Claude Pro sign-in" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Disconnect Claude Pro" })).toBeTruthy();
      const grokSub = screen.getByText("▲ grok.com · Session expired");
      expect(grokSub.getAttribute("title")).toBe("▲ grok.com · Session expired");
    });

    // Start an in-flight setup action (setupBusy becomes true); queue pace://setup-updated mid-flight.
    fireEvent.click(screen.getByRole("button", { name: "Sign in to Google Ultra" }));
    expect(fetchSetupSpy).toHaveBeenCalledTimes(1);
    pushSetupUpdated?.();
    expect(fetchSetupSpy).toHaveBeenCalledTimes(1);

    // Resolving the action flushes pendingSetupRefresh in finally and clears the stale Syncing message.
    resolveConnect({
      ok: true,
      message: "Syncing Google Ultra web usage…",
      status: initialSetup,
    });
    await waitFor(() => {
      expect(fetchSetupSpy).toHaveBeenCalledTimes(2);
      expect(screen.queryByText("Syncing Google Ultra web usage…")).toBeNull();
    });

    // Trigger background Sync while keeping last_sync_unix unchanged on watchdog/429 completion:
    // syncing true -> false disables Sync during flight, then clears Syncing… & re-enables Sync.
    fireEvent.click(screen.getByRole("button", { name: "Sync ChatGPT Plus" }));
    await waitFor(() => {
      expect(screen.getByText("Syncing ChatGPT Plus web usage…")).toBeTruthy();
      expect(
        (screen.getByRole("button", { name: "Sync ChatGPT Plus" }) as HTMLButtonElement).disabled,
      ).toBe(true);
    });
    pushSetupUpdated?.();
    await waitFor(() => {
      expect(fetchSetupSpy).toHaveBeenCalledTimes(3);
      expect(screen.queryByText("Syncing ChatGPT Plus web usage…")).toBeNull();
      expect(
        (screen.getByRole("button", { name: "Sync ChatGPT Plus" }) as HTMLButtonElement).disabled,
      ).toBe(false);
    });

    // Verify { ok: false }, needs_attention reason changes clearing messages, and rejected errors.
    fireEvent.click(screen.getByRole("button", { name: "Sign in to Google Ultra" }));
    await waitFor(() => {
      expect(screen.getByText("Sign-in already in progress")).toBeTruthy();
    });
    pushSetupUpdated?.();
    await waitFor(() => {
      expect(fetchSetupSpy).toHaveBeenCalledTimes(4);
      expect(screen.queryByText("Sign-in already in progress")).toBeNull();
    });
    const signInBtn = screen.getByRole("button", {
      name: "Sign in to Google Ultra",
    }) as HTMLButtonElement;
    expect(signInBtn.disabled).toBe(false);

    fireEvent.click(signInBtn);
    await waitFor(() => {
      expect(screen.getByText("WebView backend offline")).toBeTruthy();
    });
    expect(signInBtn.disabled).toBe(false);
  });

  test("omits null resets, suppresses flat sparklines, prioritizes web setup, and surfaces Connect shortcut", async () => {
    const partialIdleSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 1,
      degraded_count: 0,
      bottleneck: {
        provider_id: "chat_gpt_plus" as const,
        provider_short: "Codex",
        pool_label: null,
        window_kind: "rolling_5h" as const,
        used_percent: 0,
        resets_in_secs: null,
        pace: { kind: "unknown" as const },
      },
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) => {
        if (p.id === "chat_gpt_plus") {
          return {
            ...p,
            detected_path: "/Users/matt/.codex",
            state: {
              status: "active" as const,
              plan_label: "CLI",
              windows: [
                {
                  kind: "rolling_5h" as const,
                  pool_label: null,
                  used: 0,
                  elapsed: null,
                  window_secs: 18_000,
                  resets_in_secs: null,
                  pace: { kind: "unknown" as const },
                  observed_at_unix_secs: 1_765_000_000,
                  cost_usd: null,
                  budget_usd: null,
                },
              ],
              sparkline: [0, 0, 0],
              top_attribution: {
                top_project: "matt",
                top_model: "gpt-6.2-sol",
                cache_hit_ratio: null,
              },
            },
          };
        }
        return {
          ...p,
          state: {
            status: "unconfigured" as const,
            hint:
              p.id === "claude_pro"
                ? "Claude Code detected; wire `pace hook claude-statusline`"
                : "Not configured",
          },
        };
      }),
    };

    const setupWithDisconnected = {
      ...bridge.PREVIEW_SETUP_STATUS,
      launch_at_login_supported: true,
    };
    const scrollSpy = vi.fn();
    Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
      configurable: true,
      value: scrollSpy,
    });

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(partialIdleSnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(setupWithDisconnected);

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("Codex 0%")).toBeTruthy();
    });

    expect(screen.queryByText(/Codex 0% ·/)).toBeNull();
    expect(screen.getByText("idle")).toBeTruthy();
    expect(screen.queryByText("pace ?")).toBeNull();

    const connectBtn = screen.getByRole("button", { name: "Connect" });
    fireEvent.click(connectBtn);

    await waitFor(() => {
      expect(screen.getByText("Web accounts (isolated sign-in)")).toBeTruthy();
      expect(scrollSpy).toHaveBeenCalledTimes(1);
    });
    expect(document.activeElement).toBe(
      screen.getByRole("region", { name: "Setup & Preferences" }),
    );

    expect(screen.getByText("chatgpt.com · CLI active")).toBeTruthy();

    const webHeading = screen.getByText("Web accounts (isolated sign-in)");
    const hookLabel = screen.getByText("Claude Code hook");
    expect(
      Boolean(webHeading.compareDocumentPosition(hookLabel) & Node.DOCUMENT_POSITION_FOLLOWING),
    ).toBe(true);

    fireEvent.click(screen.getByRole("tab", { name: "Details" }));
    await waitFor(() => {
      expect(screen.getByText("CLI paths & diagnostics")).toBeTruthy();
    });

    expect(screen.queryByRole("img", { name: "ChatGPT Plus burn trend" })).toBeNull();
    const attrEl = screen.getByText("matt · gpt-6.2-sol");
    expect(attrEl.getAttribute("title")).toBe("matt · gpt-6.2-sol");
    expect(attrEl.className).toContain("text-left");

    const diagnostics = screen.getByText("CLI paths & diagnostics").closest("details");
    expect(diagnostics).toBeTruthy();
    expect(diagnostics?.open).toBe(false);
    expect(diagnostics?.textContent).toContain("/Users/matt/.codex");
    const codexDiagPath = screen.getByText("/Users/matt/.codex");
    expect(codexDiagPath.getAttribute("title")).toBe("/Users/matt/.codex");
    expect(screen.queryByText("/Users/matt/.codex", { selector: "section span" })).toBeNull();
  });

  test("distinguishes cached telemetry from active CLI in disconnected web accounts", async () => {
    const cacheOnlySnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 1,
      degraded_count: 0,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) =>
        p.id === "google_ultra"
          ? {
              ...p,
              source_health: "snapshot_cache" as const,
              detected_path: "/Users/matt/.config/pace/usage.json",
            }
          : {
              ...p,
              source_health: "missing" as const,
              detected_path: null,
              state: { status: "unconfigured" as const, hint: "Not configured" },
            },
      ),
    };
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(cacheOnlySnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Inspector" })).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Inspector" }));
    fireEvent.click(await screen.findByRole("tab", { name: "Settings" }));
    await waitFor(() => {
      expect(screen.getByText("gemini.google.com · cached telemetry")).toBeTruthy();
    });
    expect(screen.queryByText("gemini.google.com · CLI active")).toBeNull();
  });

  test("keeps Connect shortcut visible when only degraded providers exist", () => {
    const degradedOnlySnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      active_count: 0,
      degraded_count: 1,
      bottleneck: null,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) =>
        p.id === "grok_ultra"
          ? {
              ...p,
              source_health: "parse_error" as const,
              state: { status: "degraded" as const, reason: "Session expired" },
            }
          : {
              ...p,
              source_health: "missing" as const,
              detected_path: null,
              state: { status: "unconfigured" as const, hint: "Not configured" },
            },
      ),
    };
    const onOpenSetup = vi.fn();

    render(() => (
      <PopoverView
        snapshot={degradedOnlySnapshot}
        setupStatus={bridge.PREVIEW_SETUP_STATUS}
        onOpenInspector={() => {}}
        onOpenSetup={onOpenSetup}
      />
    ));

    const connectBtn = screen.getByRole("button", { name: "Connect" });
    fireEvent.click(connectBtn);
    expect(onOpenSetup).toHaveBeenCalledTimes(1);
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
    await screen.findByRole("button", { name: "Inspector" });
    const refreshBtn = await screen.findByRole("button", { name: "Refresh quota telemetry" });
    const spinner = () => refreshBtn.querySelector("span");
    await waitFor(() => {
      expect(spinner()?.className).not.toContain("animate-spin");
    });

    // Start slow forced refresh, then trigger fast focus refresh that settles early.
    fireEvent.click(refreshBtn);
    expect(spinner()?.className).toContain("animate-spin");
    fireEvent.focus(window);
    await Promise.resolve();
    await Promise.resolve();
    expect(spinner()?.className).toContain("animate-spin");

    // Spinner stops only after the slow forced refresh completes.
    resolveManual(bridge.PREVIEW_SNAPSHOT);
    await waitFor(() => {
      expect(spinner()?.className).not.toContain("animate-spin");
    });

    // Backend live probe event keeps spinner synced independently of active IPC calls.
    pushProbing?.({ probing: true, seq: 1 });
    expect(spinner()?.className).toContain("animate-spin");
    pushProbing?.({ probing: false, seq: 2 });
    expect(spinner()?.className).not.toContain("animate-spin");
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
    const spinner = () => refreshBtn.querySelector("span");

    await waitFor(() => {
      expect(pushProbing).toBeDefined();
    });

    // Finish event (seq=2) lands before the in-flight query resolves with stale seq=1.
    pushProbing?.({ probing: false, seq: 2 });
    expect(spinner()?.className).not.toContain("animate-spin");

    resolveInitialProbe({ probing: true, seq: 1 });
    await Promise.resolve();
    await Promise.resolve();
    expect(spinner()?.className).not.toContain("animate-spin");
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

    // Live probe finishes and emits in the same second before initial fetch resolves.
    pushSnapshot?.(bridge.PREVIEW_SNAPSHOT);
    expect(await screen.findByText("Claude Pro")).toBeTruthy();

    resolveInitialFetch(seedSnapshot);
    await Promise.resolve();
    await Promise.resolve();

    expect(screen.getByText("Claude Pro")).toBeTruthy();
    expect(screen.queryByText("Get started")).toBeNull();
  });

  test("syncs data-theme and data-vibrancy from fetchUiAppearance and live pace://ui-appearance events", async () => {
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

    render(() => <App />);
    await waitFor(() => {
      expect(eventsOrder).toEqual(["subscribe", "fetch"]);
      expect(pushAppearance).toBeDefined();
    });

    // Live revision 2 arrives before delayed initial fetch (revision 1) resolves -> revision 2 wins.
    pushAppearance?.({
      host_platform: "macos",
      effective_theme: "macos",
      vibrancy: true,
      tray_title_supported: true,
      menu_bar_display: "icon_only",
      theme_override: "auto",
      tray_focus: "auto",
      revision: 2,
    });
    await waitFor(() => {
      expect(document.documentElement.dataset.theme).toBe("macos");
      expect(document.documentElement.dataset.vibrancy).toBe("true");
    });

    resolveInitial({
      host_platform: "linux",
      effective_theme: "linux",
      vibrancy: false,
      tray_title_supported: true,
      menu_bar_display: "icon_full",
      theme_override: "linux",
      tray_focus: "auto",
      revision: 1,
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(document.documentElement.dataset.theme).toBe("macos");
    expect(document.documentElement.dataset.vibrancy).toBe("true");

    pushAppearance?.({
      host_platform: "windows",
      effective_theme: "windows",
      vibrancy: false,
      tray_title_supported: false,
      menu_bar_display: "icon_percent",
      theme_override: "windows",
      tray_focus: "overall",
      revision: 3,
    });
    await waitFor(() => {
      expect(document.documentElement.dataset.theme).toBe("windows");
      expect(document.documentElement.dataset.vibrancy).toBe("false");
    });

    pushAppearance?.({
      host_platform: "linux",
      effective_theme: "linux",
      vibrancy: false,
      tray_title_supported: true,
      menu_bar_display: "icon_full",
      theme_override: "linux",
      tray_focus: "chat_gpt_plus",
      revision: 4,
    });
    await waitFor(() => {
      expect(document.documentElement.dataset.theme).toBe("linux");
      expect(document.documentElement.dataset.vibrancy).toBe("false");
    });
  });

  test("hides Menu bar display when tray_title_supported is false on Windows hosts", async () => {
    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(bridge.PREVIEW_SETUP_STATUS);
    vi.spyOn(bridge, "fetchUiAppearance").mockResolvedValue({
      host_platform: "windows",
      effective_theme: "windows",
      vibrancy: false,
      tray_title_supported: false,
      menu_bar_display: "icon_only",
      theme_override: "auto",
      tray_focus: "auto",
      revision: 1,
    });
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});

    render(() => <App />);
    fireEvent.click(await screen.findByRole("button", { name: "Inspector" }));
    fireEvent.click(await screen.findByRole("tab", { name: "Settings" }));
    await waitFor(() => {
      expect(screen.getByRole("radiogroup", { name: "OS appearance theme" })).toBeTruthy();
    });
    expect(screen.queryByRole("radiogroup", { name: "Menu bar display" })).toBeNull();
  });

  test("updates Menu bar display, Appearance theme, keyboard radiogroups, and Launch at login switch from Inspector", async () => {
    const setupBase = {
      ...bridge.PREVIEW_SETUP_STATUS,
      launch_at_login_supported: true,
      launch_at_login: false,
    };
    let currentAppearance: bridge.UiAppearance = {
      host_platform: "macos",
      effective_theme: "macos",
      vibrancy: true,
      tray_title_supported: true,
      menu_bar_display: "icon_only",
      theme_override: "auto",
      tray_focus: "auto",
      revision: 1,
    };

    vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(bridge.PREVIEW_SNAPSHOT);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(setupBase);
    vi.spyOn(bridge, "fetchUiAppearance").mockImplementation(async () => ({
      ...currentAppearance,
    }));
    vi.spyOn(bridge, "subscribeUiAppearance").mockResolvedValue(() => {});
    const menuSpy = vi.spyOn(bridge, "setMenuBarDisplay").mockImplementation(async (display) => {
      currentAppearance = {
        ...currentAppearance,
        menu_bar_display: display,
        revision: currentAppearance.revision + 1,
      };
      return { ...currentAppearance };
    });
    const themeSpy = vi.spyOn(bridge, "setPlatformTheme").mockImplementation(async (theme) => {
      const effective = theme === "auto" ? currentAppearance.host_platform : theme;
      currentAppearance = {
        ...currentAppearance,
        theme_override: theme,
        effective_theme: effective,
        vibrancy: effective === currentAppearance.host_platform,
        revision: currentAppearance.revision + 1,
      };
      return { ...currentAppearance };
    });
    const focusSpy = vi.spyOn(bridge, "setTrayFocus").mockImplementation(async (focus) => {
      currentAppearance = {
        ...currentAppearance,
        tray_focus: focus,
        revision: currentAppearance.revision + 1,
      };
      return { ...currentAppearance };
    });
    const autostartSpy = vi.spyOn(bridge, "setLaunchAtLogin").mockResolvedValue({
      ok: true,
      message: "Launch at login enabled",
      status: {
        ...setupBase,
        launch_at_login: true,
      },
    });

    render(() => <App />);
    await waitFor(() => {
      expect(document.documentElement.dataset.theme).toBe("macos");
      expect(document.documentElement.dataset.vibrancy).toBe("true");
    });

    fireEvent.click(await screen.findByRole("button", { name: "Inspector" }));
    fireEvent.click(await screen.findByRole("tab", { name: "Settings" }));
    expect(screen.getByRole("radiogroup", { name: "Menu bar display" })).toBeTruthy();
    expect(screen.getByRole("radiogroup", { name: "OS appearance theme" })).toBeTruthy();

    const iconRadio = screen.getByRole("radio", { name: "Icon" });
    const pctRadio = screen.getByRole("radio", { name: "%" });
    const fullRadio = screen.getByRole("radio", { name: "Full" });
    expect(iconRadio.getAttribute("aria-checked")).toBe("true");
    expect(iconRadio.getAttribute("tabindex")).toBe("0");
    expect(pctRadio.getAttribute("tabindex")).toBe("-1");

    // Rapid consecutive ArrowRight presses advance deterministically from DOM focus before async IPC resolves.
    iconRadio.focus();
    fireEvent.keyDown(iconRadio, { key: "ArrowRight" });
    expect(document.activeElement).toBe(pctRadio);
    fireEvent.keyDown(pctRadio, { key: "ArrowRight" });
    expect(document.activeElement).toBe(fullRadio);
    await waitFor(() => {
      expect(menuSpy).toHaveBeenNthCalledWith(1, "icon_percent");
      expect(menuSpy).toHaveBeenNthCalledWith(2, "icon_full");
      expect(fullRadio.getAttribute("aria-checked")).toBe("true");
      expect(fullRadio.getAttribute("tabindex")).toBe("0");
      expect(iconRadio.getAttribute("tabindex")).toBe("-1");
    });

    fireEvent.keyDown(fullRadio, { key: "ArrowLeft" });
    expect(document.activeElement).toBe(pctRadio);
    await waitFor(() => {
      expect(menuSpy).toHaveBeenLastCalledWith("icon_percent");
      expect(pctRadio.getAttribute("aria-checked")).toBe("true");
    });

    fireEvent.keyDown(pctRadio, { key: "Home" });
    expect(document.activeElement).toBe(iconRadio);
    await waitFor(() => {
      expect(menuSpy).toHaveBeenLastCalledWith("icon_only");
      expect(iconRadio.getAttribute("aria-checked")).toBe("true");
    });

    fireEvent.keyDown(iconRadio, { key: "End" });
    expect(document.activeElement).toBe(fullRadio);
    await waitFor(() => {
      expect(menuSpy).toHaveBeenLastCalledWith("icon_full");
      expect(fullRadio.getAttribute("aria-checked")).toBe("true");
    });

    const themeGroup = screen.getByRole("radiogroup", { name: "OS appearance theme" });
    const focusGroup = screen.getByRole("radiogroup", { name: "Tray icon focus" });
    const autoRadio = within(themeGroup).getByRole("radio", { name: "Auto" });
    const linuxRadio = within(themeGroup).getByRole("radio", { name: "Linux" });
    const macRadio = within(themeGroup).getByRole("radio", { name: "macOS" });
    const winRadio = within(themeGroup).getByRole("radio", { name: "Win" });
    expect(autoRadio.getAttribute("aria-checked")).toBe("true");
    expect(autoRadio.getAttribute("tabindex")).toBe("0");

    const focusAuto = within(focusGroup).getByRole("radio", { name: "Auto" });
    const focusAll = within(focusGroup).getByRole("radio", { name: "All" });
    const focusCodex = within(focusGroup).getByRole("radio", { name: "Codex" });
    const focusGrok = within(focusGroup).getByRole("radio", { name: "Grok" });
    expect(focusAuto.getAttribute("aria-checked")).toBe("true");
    expect(focusAuto.getAttribute("tabindex")).toBe("0");

    fireEvent.click(focusCodex);
    await waitFor(() => {
      expect(focusSpy).toHaveBeenCalledWith("chat_gpt_plus");
      expect(focusCodex.getAttribute("aria-checked")).toBe("true");
      expect(focusCodex.getAttribute("tabindex")).toBe("0");
    });

    focusAuto.focus();
    fireEvent.keyDown(focusAuto, { key: "ArrowRight" });
    expect(document.activeElement).toBe(focusAll);
    fireEvent.keyDown(focusAll, { key: "End" });
    expect(document.activeElement).toBe(focusGrok);
    fireEvent.keyDown(focusGrok, { key: "Home" });
    expect(document.activeElement).toBe(focusAuto);
    await waitFor(() => {
      expect(focusSpy).toHaveBeenCalledWith("overall");
      expect(focusSpy).toHaveBeenCalledWith("grok_ultra");
      expect(focusSpy).toHaveBeenLastCalledWith("auto");
      expect(focusAuto.getAttribute("aria-checked")).toBe("true");
    });

    fireEvent.click(winRadio);
    await waitFor(() => {
      expect(themeSpy).toHaveBeenCalledWith("windows");
      expect(winRadio.getAttribute("aria-checked")).toBe("true");
      expect(document.documentElement.dataset.theme).toBe("windows");
      expect(document.documentElement.dataset.vibrancy).toBe("false");
    });

    winRadio.focus();
    fireEvent.keyDown(winRadio, { key: "ArrowRight" });
    expect(document.activeElement).toBe(linuxRadio);
    await waitFor(() => {
      expect(themeSpy).toHaveBeenCalledWith("linux");
      expect(linuxRadio.getAttribute("aria-checked")).toBe("true");
      expect(document.documentElement.dataset.theme).toBe("linux");
    });

    fireEvent.keyDown(linuxRadio, { key: "Home" });
    expect(document.activeElement).toBe(autoRadio);
    await waitFor(() => {
      expect(themeSpy).toHaveBeenCalledWith("auto");
      expect(autoRadio.getAttribute("aria-checked")).toBe("true");
      expect(document.documentElement.dataset.theme).toBe("macos");
      expect(document.documentElement.dataset.vibrancy).toBe("true");
    });

    fireEvent.click(macRadio);
    await waitFor(() => {
      expect(themeSpy).toHaveBeenCalledWith("macos");
      expect(macRadio.getAttribute("aria-checked")).toBe("true");
      expect(document.documentElement.dataset.theme).toBe("macos");
      expect(document.documentElement.dataset.vibrancy).toBe("true");
    });

    const autostartSwitch = screen.getByRole("switch", { name: "Launch at login" });
    expect(autostartSwitch.getAttribute("aria-checked")).toBe("false");
    fireEvent.click(autostartSwitch);
    await waitFor(() => {
      expect(autostartSpy).toHaveBeenCalledWith(true);
      expect(
        screen.getByRole("switch", { name: "Launch at login" }).getAttribute("aria-checked"),
      ).toBe("true");
    });
  });

  test("supports Details/Settings tabs, Cmd+, shortcut, Keep & connect hook chaining, OpenCode web sign-in, and Check now updates", async () => {
    const proliteSnapshot = {
      ...bridge.PREVIEW_SNAPSHOT,
      providers: bridge.PREVIEW_SNAPSHOT.providers.map((p) =>
        p.id === "chat_gpt_plus" && p.state.status === "active"
          ? {
              ...p,
              state: {
                ...p.state,
                plan_label: "ChatGPT Pro Lite",
              },
            }
          : p,
      ),
    };
    const conflictSetup: bridge.SetupStatus = {
      ...bridge.PREVIEW_SETUP_STATUS,
      claude_hook: { kind: "conflict", existing_command: "~/.claude/statusline.py" },
    };

    const fetchSpy = vi.spyOn(bridge, "fetchDashboardSnapshot").mockResolvedValue(proliteSnapshot);
    vi.spyOn(bridge, "fetchSetupStatus").mockResolvedValue(conflictSetup);
    const connectClaudeSpy = vi.spyOn(bridge, "connectClaudeCode").mockResolvedValue({
      ok: true,
      message: "Chained pace with existing Claude Code statusLine hook in ~/.claude/settings.json",
      status: {
        ...conflictSetup,
        claude_hook: { kind: "configured" },
      },
    });
    const connectWebSpy = vi.spyOn(bridge, "connectWebProvider").mockResolvedValue({
      ok: true,
      message: "Sign in to OpenCode Go in the opened window",
      status: conflictSetup,
    });
    let resolveUpdateCheck!: (msg: string) => void;
    const checkUpdatesSpy = vi.spyOn(bridge, "checkForUpdatesNow").mockImplementation(
      () =>
        new Promise<string>((resolve) => {
          resolveUpdateCheck = resolve;
        }),
    );

    render(() => <App />);
    await waitFor(() => {
      expect(screen.getByText("ChatGPT Pro Lite")).toBeTruthy();
    });

    // Cmd+R triggers forced refresh cleanly.
    const callsBeforeMetaR = fetchSpy.mock.calls.length;
    fireEvent.keyDown(window, { key: "r", metaKey: true });
    await waitFor(() => {
      expect(fetchSpy.mock.calls.length).toBe(callsBeforeMetaR + 1);
      expect(fetchSpy).toHaveBeenLastCalledWith(true);
    });

    // Cmd+, jumps directly to Inspector Settings tab.
    fireEvent.keyDown(window, { key: ",", metaKey: true });
    await waitFor(() => {
      expect(screen.getByRole("tab", { name: "Settings" }).getAttribute("aria-selected")).toBe(
        "true",
      );
      expect(screen.getByText("Existing: ~/.claude/statusline.py")).toBeTruthy();
      expect(screen.getByRole("button", { name: "Sign in to OpenCode Go" })).toBeTruthy();
    });

    // Keep & connect chains existing Claude statusLine without replacing it.
    fireEvent.click(screen.getByRole("button", { name: "Keep & connect" }));
    await waitFor(() => {
      expect(connectClaudeSpy).toHaveBeenCalledWith(false, true);
      expect(screen.getByText("Connected")).toBeTruthy();
    });

    // OpenCode Go isolated web sign-in works from Settings.
    fireEvent.click(screen.getByRole("button", { name: "Sign in to OpenCode Go" }));
    await waitFor(() => {
      expect(connectWebSpy).toHaveBeenCalledWith("open_code_go");
    });

    // Manual update check keeps a persistent ARIA live region mounted even across tab switches.
    const updateLiveRegion = screen.getByRole("status", { name: "Update check status" });
    expect(updateLiveRegion.textContent).toBe("");
    fireEvent.click(screen.getByRole("button", { name: "Check now" }));
    expect(checkUpdatesSpy).toHaveBeenCalledTimes(1);

    // ArrowLeft switches tablist from Settings back to Details while check is still pending.
    const settingsTab = screen.getByRole("tab", { name: "Settings" });
    settingsTab.focus();
    fireEvent.keyDown(settingsTab, { key: "ArrowLeft" });
    await waitFor(() => {
      expect(screen.getByRole("tab", { name: "Details" }).getAttribute("aria-selected")).toBe(
        "true",
      );
      expect(screen.getByRole("heading", { name: "ChatGPT Pro Lite", level: 2 })).toBeTruthy();
    });

    // Resolving the check while on Details updates the same persistent mounted live region!
    resolveUpdateCheck("Up to date (v1.3.4)");
    await waitFor(() => {
      expect(updateLiveRegion.isConnected).toBe(true);
      expect(updateLiveRegion.textContent).toBe("Up to date (v1.3.4)");
    });
  });
});
