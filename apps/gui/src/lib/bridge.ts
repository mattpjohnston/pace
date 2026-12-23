import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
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
    plan_label: "Claude Pro",
    account_label: "Personal",
    source_health: "live_local",
    observed_at_unix_secs: 1_764_999_900,
    observation_id: "obs-claude5h0001",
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
      account_label: null,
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
        sparkline: [12, 16, 18, 23, 28, 31, 34],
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
        top_attribution: null,
      },
    },
    {
      id: "grok_ultra",
      display_name: "Grok Ultra",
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

export type MenuBarDisplay = "icon_only" | "icon_percent" | "icon_full";
export type TrayColorMode = "template" | "dark_bar" | "light_bar";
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
export type ColorScheme = "auto" | "light" | "dark";
export type SurfaceMaterial = "glass" | "classic";
export type UiPalette = "slate" | "stone";
export type RowDensity = "comfortable" | "compact";
export type PopoverLayout = "all" | "single";
export type MotionSpeed = "snappy" | "natural" | "off";
export type CursorEffect = "wake" | "ripple" | "warp";
export type AppIconVariant = "bright" | "twilight" | "mono";
export type SettingsTab = "appearance" | "motion" | "menubar" | "providers" | "general";

export interface UiAppearance {
  app_version: string;
  host_platform: EffectivePlatformTheme;
  effective_theme: EffectivePlatformTheme;
  vibrancy: boolean;
  tray_title_supported: boolean;
  tray_color_mode: TrayColorMode;
  menu_bar_display: MenuBarDisplay;
  theme_override: PlatformTheme;
  tray_focus: TrayFocus;
  color_scheme: ColorScheme;
  surface_material: SurfaceMaterial;
  palette: UiPalette;
  density: RowDensity;
  default_layout: PopoverLayout;
  motion_speed: MotionSpeed;
  cursor_trail: boolean;
  cursor_effect: CursorEffect;
  app_icon: AppIconVariant;
  revision: number;
}

export interface UiPreferencesPatch {
  menu_bar_display?: MenuBarDisplay;
  theme_override?: PlatformTheme;
  tray_focus?: TrayFocus;
  color_scheme?: ColorScheme;
  surface_material?: SurfaceMaterial;
  palette?: UiPalette;
  density?: RowDensity;
  default_layout?: PopoverLayout;
  motion_speed?: MotionSpeed;
  cursor_trail?: boolean;
  cursor_effect?: CursorEffect;
  app_icon?: AppIconVariant;
}

export function sanitizeSettingsTab(raw: string | null | undefined): SettingsTab {
  switch (raw?.trim()) {
    case "motion":
      return "motion";
    case "menubar":
      return "menubar";
    case "providers":
      return "providers";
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
    if (ua.includes("win")) {
      return "windows";
    }
    if (ua.includes("mac")) {
      return "macos";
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

export function defaultPreviewUiAppearance(): UiAppearance {
  const host = detectBrowserPlatform();
  return {
    app_version: "1.5.0",
    host_platform: host,
    effective_theme: host,
    vibrancy: false,
    tray_title_supported: host !== "windows",
    tray_color_mode: defaultPreviewTrayColorMode(host),
    menu_bar_display: "icon_only",
    theme_override: "auto",
    tray_focus: "auto",
    color_scheme: "auto",
    surface_material: "classic",
    palette: "slate",
    density: "comfortable",
    default_layout: "all",
    motion_speed: "snappy",
    cursor_trail: true,
    cursor_effect: "warp",
    app_icon: "bright",
    revision: 0,
  };
}

export function normalizeUiAppearance(raw: Partial<UiAppearance>): UiAppearance {
  const base = defaultPreviewUiAppearance();
  const host = raw.host_platform ?? base.host_platform;
  const fallbackTrayMode = defaultPreviewTrayColorMode(host);
  return {
    ...base,
    ...raw,
    tray_color_mode: sanitizeTrayColorMode(raw.tray_color_mode, fallbackTrayMode),
    cursor_trail: typeof raw.cursor_trail === "boolean" ? raw.cursor_trail : base.cursor_trail,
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
  const nextThemeOverride = patch.theme_override ?? current.theme_override;
  const nextEffectiveTheme =
    nextThemeOverride === "auto" ? current.host_platform : nextThemeOverride;
  const nextMaterial = patch.surface_material ?? current.surface_material;
  previewAppearanceState = {
    ...current,
    ...patch,
    tray_color_mode: defaultPreviewTrayColorMode(current.host_platform),
    theme_override: nextThemeOverride,
    effective_theme: nextEffectiveTheme,
    surface_material: nextMaterial,
    vibrancy:
      current.vibrancy && nextEffectiveTheme === current.host_platform && nextMaterial === "glass",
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
