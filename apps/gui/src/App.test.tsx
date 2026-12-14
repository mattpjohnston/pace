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

    fireEvent.click(screen.getByRole("button", { name: "Inspector" }));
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

    fireEvent.click(screen.getByRole("button", { name: "Inspector" }));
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
      expect(connectSpy).toHaveBeenCalledWith(false);
      expect(screen.getByRole("button", { name: "Replace hook" })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Replace hook" }));
    await waitFor(() => {
      expect(connectSpy).toHaveBeenCalledWith(true);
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
    const statusMsg = await screen.findByRole("status");
    expect(statusMsg.textContent).toContain("Existing hook found (other)");

    fireEvent.focus(window);
    await waitFor(() => {
      expect(screen.queryByRole("status")).toBeNull();
      expect(screen.getByText("Connected")).toBeTruthy();
    });

    // Returning to Compact HUD and reopening Inspector normally must NOT replay scrollIntoView.
    fireEvent.click(screen.getByRole("button", { name: "Compact HUD" }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Inspector" })).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Inspector" }));
    await waitFor(() => {
      expect(screen.getByText("Setup & Preferences")).toBeTruthy();
    });
    expect(scrollSpy).toHaveBeenCalledTimes(1);

    // Tray Setup & Preferences (pace://open-setup) clears stale non-Claude setupMessage via refreshSetup(true).
    fireEvent.click(screen.getByRole("switch", { name: "Launch at login" }));
    expect((await screen.findByRole("status")).textContent).toContain("Temporary launchd failure");

    pushOpenSetup?.();
    await waitFor(() => {
      expect(screen.queryByRole("status")).toBeNull();
      expect(scrollSpy).toHaveBeenCalledTimes(2);
    });
  });
});
