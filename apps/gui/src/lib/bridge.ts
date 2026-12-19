import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  DashboardSnapshot,
  ProviderId,
  SetupActionResult,
  SetupStatus,
  UpdateNotice,
  WebConnectorState,
  WebConnectorStatus,
} from "../generated";
export type {
  ProviderId,
  SetupActionResult,
  SetupStatus,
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
  },
  providers: [
    {
      id: "claude_pro",
      display_name: "Claude Pro",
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
        sparkline: [14, 22, 35, 48, 61, 72],
        top_attribution: {
          top_project: "pace",
          top_model: "claude-sonnet-4-6",
          cache_hit_ratio: 0.89,
        },
      },
    },
    {
      id: "google_ultra",
      display_name: "Google Ultra",
      short_code: "Gemini",
      source_health: "live_local",
      detected_path: "~/.gemini",
      state: {
        status: "active",
        plan_label: "Google AI Ultra",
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
        sparkline: [12, 18, 28, 34],
        top_attribution: {
          top_project: "pace",
          top_model: "gemini-4-neon",
          cache_hit_ratio: null,
        },
      },
    },
    {
      id: "chat_gpt_plus",
      display_name: "ChatGPT Plus",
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
        sparkline: [10, 12, 18, 22, 24],
        top_attribution: {
          top_project: "pace",
          top_model: "gpt-5-codex",
          cache_hit_ratio: null,
        },
      },
    },
    {
      id: "open_code_go",
      display_name: "OpenCode Go",
      short_code: "OpenCode",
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
        sparkline: [15, 22, 30, 42],
        top_attribution: null,
      },
    },
    {
      id: "grok_ultra",
      display_name: "Grok Ultra",
      short_code: "Grok",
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
      state: { kind: "disconnected" },
    },
    {
      provider: "open_code_go",
      display_name: "OpenCode Go",
      site_label: "opencode.ai",
      syncing: false,
      state: { kind: "disconnected" },
    },
    {
      provider: "grok_ultra",
      display_name: "Grok Ultra",
      site_label: "grok.com",
      syncing: false,
      state: { kind: "disconnected" },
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

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export async function fetchDashboardSnapshot(force = false): Promise<DashboardSnapshot> {
  if (isTauriRuntime()) {
    return invoke<DashboardSnapshot>("get_dashboard_snapshot", { force });
  }
  return PREVIEW_SNAPSHOT;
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

export async function consumePendingOpenSetup(): Promise<boolean> {
  if (isTauriRuntime()) {
    return invoke<boolean>("take_pending_open_setup");
  }
  return false;
}

export async function hidePopoverWindow(): Promise<void> {
  if (isTauriRuntime()) {
    await invoke("hide_popover");
  }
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

export async function subscribeOpenSetup(onOpenSetup: () => void): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen("pace://open-setup", () => {
    onOpenSetup();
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

export type MenuBarDisplay = "icon_only" | "icon_percent" | "icon_full";
export type PlatformTheme = "auto" | "macos" | "windows" | "linux";
export type EffectivePlatformTheme = "macos" | "windows" | "linux";
export type TrayFocus =
  | "auto"
  | "overall"
  | "claude_pro"
  | "google_ultra"
  | "chat_gpt_plus"
  | "open_code_go"
  | "grok_ultra";

export interface UiAppearance {
  host_platform: EffectivePlatformTheme;
  effective_theme: EffectivePlatformTheme;
  vibrancy: boolean;
  tray_title_supported: boolean;
  menu_bar_display: MenuBarDisplay;
  theme_override: PlatformTheme;
  tray_focus: TrayFocus;
  revision: number;
}

export function detectBrowserPlatform(): EffectivePlatformTheme {
  if (typeof navigator !== "undefined") {
    const ua = navigator.userAgent.toLowerCase();
    if (ua.includes("win")) {
      return "windows";
    }
    if (ua.includes("mac")) {
      return "macos";
    }
  }
  return "linux";
}

export function defaultPreviewUiAppearance(): UiAppearance {
  const host = detectBrowserPlatform();
  return {
    host_platform: host,
    effective_theme: host,
    vibrancy: false,
    tray_title_supported: host !== "windows",
    menu_bar_display: "icon_only",
    theme_override: "auto",
    tray_focus: "auto",
    revision: 0,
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
    return invoke<UiAppearance>("get_ui_appearance");
  }
  return { ...getPreviewAppearanceState() };
}

export async function setMenuBarDisplay(display: MenuBarDisplay): Promise<UiAppearance> {
  if (isTauriRuntime()) {
    return invoke<UiAppearance>("set_menu_bar_display", { display });
  }
  const current = getPreviewAppearanceState();
  previewAppearanceState = {
    ...current,
    menu_bar_display: display,
    revision: current.revision + 1,
  };
  return { ...previewAppearanceState };
}

export async function setPlatformTheme(theme: PlatformTheme): Promise<UiAppearance> {
  if (isTauriRuntime()) {
    return invoke<UiAppearance>("set_platform_theme", { theme });
  }
  const current = getPreviewAppearanceState();
  previewAppearanceState = {
    ...current,
    theme_override: theme,
    effective_theme: theme === "auto" ? current.host_platform : theme,
    revision: current.revision + 1,
  };
  return { ...previewAppearanceState };
}

export async function setTrayFocus(focus: TrayFocus): Promise<UiAppearance> {
  if (isTauriRuntime()) {
    return invoke<UiAppearance>("set_tray_focus", { focus });
  }
  const current = getPreviewAppearanceState();
  previewAppearanceState = {
    ...current,
    tray_focus: focus,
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
  return listen<UiAppearance>("pace://ui-appearance", (event) => {
    onAppearance(event.payload);
  });
}
