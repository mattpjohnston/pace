import { createEffect, createMemo, createSignal, For, Show } from "solid-js";
import type {
  DashboardSnapshot,
  ProviderId,
  ProviderSnapshot,
  SetupStatus,
  SourceHealth,
  UpdateNotice,
  WebConnectorState,
} from "../generated";
import {
  installInAppUpdate,
  type MenuBarDisplay,
  type PlatformTheme,
  type TrayFocus,
  type UiAppearance,
  type UpdateInstallState,
} from "../lib/bridge";
import { BulletBar } from "./BulletBar";
import { Sparkline } from "./Sparkline";

export type InspectorTab = "details" | "settings";

export interface InspectorViewProps {
  snapshot: DashboardSnapshot;
  activeTab?: InspectorTab;
  onChangeTab?: (tab: InspectorTab) => void;
  updateNotice?: UpdateNotice | null;
  updateInstallState?: UpdateInstallState;
  checkingUpdates?: boolean;
  updateCheckMessage?: string | null;
  onCheckUpdates?: () => void;
  setupStatus?: SetupStatus | null;
  setupBusy?: boolean;
  setupMessage?: string | null;
  uiAppearance?: UiAppearance | null;
  focusSetupNonce?: number;
  onSetupFocused?: () => void;
  onToggleLaunchAtLogin?: () => void;
  onConnectClaude?: (force: boolean, chain?: boolean) => void;
  onInstallCli?: () => void;
  onConnectWebProvider?: (provider: ProviderId) => void;
  onRefreshWebProvider?: (provider: ProviderId) => void;
  onDisconnectWebProvider?: (provider: ProviderId) => void;
  onSetMenuBarDisplay?: (display: MenuBarDisplay) => void;
  onSetPlatformTheme?: (theme: PlatformTheme) => void;
  onSetTrayFocus?: (focus: TrayFocus) => void;
  onBackToPopover: () => void;
}

const MENU_BAR_OPTIONS: ReadonlyArray<{ value: MenuBarDisplay; label: string }> = [
  { value: "icon_only", label: "Icon" },
  { value: "icon_percent", label: "%" },
  { value: "icon_full", label: "Full" },
];

const THEME_OPTIONS: ReadonlyArray<{ value: PlatformTheme; label: string }> = [
  { value: "auto", label: "Auto" },
  { value: "macos", label: "macOS" },
  { value: "windows", label: "Win" },
  { value: "linux", label: "Linux" },
];

const TRAY_FOCUS_OPTIONS: ReadonlyArray<{ value: TrayFocus; label: string }> = [
  { value: "auto", label: "Auto" },
  { value: "overall", label: "All" },
  { value: "claude_pro", label: "Claude" },
  { value: "google_ultra", label: "Gemini" },
  { value: "chat_gpt_plus", label: "Codex" },
  { value: "open_code_go", label: "OpenCode" },
  { value: "grok_ultra", label: "Grok" },
];

function handleRadioGroupKeyDown<T>(
  event: KeyboardEvent,
  options: ReadonlyArray<{ value: T; label: string }>,
  activeIndex: number,
  onSelect: (value: T) => void,
) {
  const { key } = event;
  const boundedIndex = activeIndex >= 0 && activeIndex < options.length ? activeIndex : 0;
  let nextIndex = -1;
  if (key === "ArrowRight" || key === "ArrowDown") {
    nextIndex = (boundedIndex + 1) % options.length;
  } else if (key === "ArrowLeft" || key === "ArrowUp") {
    nextIndex = (boundedIndex - 1 + options.length) % options.length;
  } else if (key === "Home") {
    nextIndex = 0;
  } else if (key === "End") {
    nextIndex = options.length - 1;
  } else {
    return;
  }
  event.preventDefault();
  const targetOption = options[nextIndex];
  if (!targetOption) {
    return;
  }
  onSelect(targetOption.value);
  const currentTarget = event.currentTarget;
  if (currentTarget instanceof HTMLElement) {
    const group = currentTarget.closest('[role="radiogroup"]');
    const radios = group?.querySelectorAll<HTMLElement>('[role="radio"]');
    radios?.item(nextIndex)?.focus();
  }
}

function sourceBadgeLabel(health: SourceHealth): string | null {
  switch (health) {
    case "live_local":
      return "CLI";
    case "web_session":
      return "Web";
    case "browser_extension":
      return "Ext";
    case "snapshot_cache":
      return "Cache";
    case "detected_no_api":
    case "missing":
    case "parse_error":
      return null;
  }
}

function pathOrOriginLabel(provider: ProviderSnapshot): string {
  if (provider.detected_path) {
    return provider.detected_path;
  }
  if (provider.source_health === "web_session") {
    return "web session";
  }
  if (provider.source_health === "browser_extension") {
    return "extension";
  }
  return "not detected";
}

type LocalOriginHint = "CLI active" | "cached telemetry";

function webConnectorSubtitle(
  siteLabel: string,
  state: WebConnectorState,
  localHint?: LocalOriginHint,
): string {
  switch (state.kind) {
    case "disconnected":
      return localHint ? `${siteLabel} · ${localHint}` : siteLabel;
    case "signing_in":
      return `${siteLabel} · signing in…`;
    case "connected":
      return state.note ? `${siteLabel} · ${state.note}` : `${siteLabel} · connected`;
    case "needs_attention":
      return `▲ ${siteLabel} · ${state.reason}`;
  }
}

export function InspectorView(props: InspectorViewProps) {
  const [localTab, setLocalTab] = createSignal<InspectorTab>(props.activeTab ?? "details");
  const [localInstalling, setLocalInstalling] = createSignal(false);
  const [localStatus, setLocalStatus] = createSignal<string | null>(null);
  let setupSectionRef: HTMLElement | undefined;

  const currentTab = (): InspectorTab => props.activeTab ?? localTab();
  const selectTab = (next: InspectorTab) => {
    setLocalTab(next);
    props.onChangeTab?.(next);
  };

  const isInstalling = () => localInstalling() || (props.updateInstallState?.installing ?? false);
  const installStatusMessage = () => {
    if (props.updateNotice?.restart_required) {
      return null;
    }
    if (
      localInstalling() &&
      !(props.updateInstallState?.installing && props.updateInstallState?.message)
    ) {
      return null;
    }
    return localStatus() ?? props.updateInstallState?.message ?? null;
  };

  createEffect(() => {
    if (props.updateInstallState) {
      setLocalStatus(null);
    }
  });

  const noticeStatusResetKey = () => {
    const notice = props.updateNotice;
    return notice
      ? `${notice.latest_version}|${String(notice.restart_required)}|${String(notice.in_app_update_ready)}`
      : "";
  };

  createEffect(() => {
    noticeStatusResetKey();
    setLocalStatus(null);
  });

  createEffect(() => {
    if ((props.focusSetupNonce ?? 0) > 0 && showSetupSection()) {
      if (currentTab() !== "settings") {
        selectTab("settings");
        return;
      }
      if (setupSectionRef?.isConnected) {
        setupSectionRef.scrollIntoView?.({ block: "start" });
        setupSectionRef.focus?.({ preventScroll: true });
        props.onSetupFocused?.();
      }
    }
  });

  const claudeHook = () => props.setupStatus?.claude_hook;
  const cliLink = () => props.setupStatus?.cli_link;
  const showSetupSection = () => Boolean(props.setupStatus);
  const visibleProviders = createMemo(() =>
    props.snapshot.providers.filter((p) => p.state.status !== "unconfigured"),
  );
  const diagnosticProviders = createMemo(() =>
    props.snapshot.providers.filter(
      (p) => p.detected_path !== null || p.state.status === "unconfigured",
    ),
  );
  const localOriginByProvider = createMemo(() => {
    const map = new Map<ProviderId, LocalOriginHint>();
    for (const p of props.snapshot.providers) {
      if (p.state.status !== "active") continue;
      if (p.source_health === "live_local") {
        map.set(p.id, "CLI active");
      } else if (p.source_health === "snapshot_cache") {
        map.set(p.id, "cached telemetry");
      }
    }
    return map;
  });

  const handleInstallUpdate = async (): Promise<void> => {
    if (isInstalling()) {
      return;
    }
    setLocalInstalling(true);
    setLocalStatus(null);
    try {
      const outcome = await installInAppUpdate();
      const trimmed = outcome.trim();
      if (trimmed) {
        setLocalStatus(trimmed);
      }
    } catch (error) {
      const raw = error instanceof Error ? error.message : String(error);
      const trimmed = raw.trim();
      setLocalStatus(trimmed || "Failed to install update");
    } finally {
      setLocalInstalling(false);
    }
  };

  const handleTabKeyDown = (event: KeyboardEvent) => {
    let next: InspectorTab | null = null;
    if (event.key === "ArrowRight" || event.key === "ArrowLeft") {
      next = currentTab() === "details" ? "settings" : "details";
    } else if (event.key === "Home") {
      next = "details";
    } else if (event.key === "End") {
      next = "settings";
    }
    if (!next) {
      return;
    }
    event.preventDefault();
    selectTab(next);
    const currentTarget = event.currentTarget;
    if (currentTarget instanceof HTMLElement) {
      const list = currentTarget.closest('[role="tablist"]');
      const targetTab = list?.querySelector<HTMLElement>(`#inspector-tab-${next}`);
      targetTab?.focus();
    }
  };

  return (
    <div class="flex min-h-0 flex-1 flex-col gap-2">
      <Show when={showSetupSection()}>
        <div
          role="tablist"
          aria-label="Inspector sections"
          class="pace-segmented grid w-full shrink-0 grid-cols-2"
        >
          <button
            id="inspector-tab-details"
            type="button"
            role="tab"
            aria-selected={currentTab() === "details"}
            aria-controls="inspector-panel-details"
            tabIndex={currentTab() === "details" ? 0 : -1}
            onClick={() => selectTab("details")}
            onKeyDown={handleTabKeyDown}
            class="pace-seg-btn min-h-6 cursor-pointer"
          >
            Details
          </button>
          <button
            id="inspector-tab-settings"
            type="button"
            role="tab"
            aria-selected={currentTab() === "settings"}
            aria-controls="inspector-panel-settings"
            tabIndex={currentTab() === "settings" ? 0 : -1}
            onClick={() => selectTab("settings")}
            onKeyDown={handleTabKeyDown}
            class="pace-seg-btn min-h-6 cursor-pointer"
          >
            Settings
          </button>
        </div>
      </Show>

      <div class="flex min-h-0 flex-1 flex-col gap-2.5 overflow-y-auto py-0.5 pr-0.5">
        <Show when={currentTab() === "details" || !showSetupSection()}>
          <div
            id="inspector-panel-details"
            role={showSetupSection() ? "tabpanel" : undefined}
            aria-labelledby={showSetupSection() ? "inspector-tab-details" : undefined}
            class="flex flex-col gap-2.5"
          >
            <For each={visibleProviders()}>
              {(provider) => (
                <section
                  aria-label={`${provider.display_name} details`}
                  class="pace-card flex flex-col gap-1.5 px-2.5 py-2"
                >
                  <div class="flex items-baseline justify-between gap-2">
                    <div class="flex min-w-0 items-baseline gap-1.5">
                      <h2
                        title={
                          provider.state.status === "active"
                            ? provider.state.plan_label
                            : provider.display_name
                        }
                        class="min-w-0 truncate text-[13px] font-semibold"
                        style={{ color: "var(--ink)" }}
                      >
                        {provider.state.status === "active"
                          ? provider.state.plan_label
                          : provider.display_name}
                      </h2>
                      <Show
                        when={
                          provider.state.status === "active"
                            ? sourceBadgeLabel(provider.source_health)
                            : null
                        }
                      >
                        {(badge) => (
                          <span
                            class="rounded border px-1 py-0 text-[9px] font-medium uppercase"
                            style={{ "border-color": "var(--rule)", color: "var(--muted)" }}
                          >
                            {badge()}
                          </span>
                        )}
                      </Show>
                      <Show
                        when={provider.id === "claude_pro" && claudeHook()?.kind === "configured"}
                      >
                        <span class="text-[10px]" style={{ color: "var(--muted)" }}>
                          · Hook connected
                        </span>
                      </Show>
                    </div>
                    <Show
                      when={
                        provider.source_health === "web_session"
                          ? "web session"
                          : provider.source_health === "browser_extension"
                            ? "extension"
                            : null
                      }
                    >
                      {(origin) => (
                        <span
                          class="max-w-[165px] truncate font-mono text-[11px]"
                          style={{ color: "var(--muted)" }}
                        >
                          {origin()}
                        </span>
                      )}
                    </Show>
                  </div>

                  <Show when={provider.state.status === "active" ? provider.state : null}>
                    {(active) => {
                      const hasTrend = createMemo(() => {
                        const samples = active().sparkline;
                        return (
                          samples.length >= 2 &&
                          samples.some((v, idx) => idx > 0 && v !== samples[idx - 1])
                        );
                      });
                      return (
                        <>
                          <div class="flex flex-col">
                            <For each={active().windows}>
                              {(win) => (
                                <BulletBar providerName={provider.display_name} window={win} />
                              )}
                            </For>
                          </div>
                          <Show when={hasTrend() || active().top_attribution !== null}>
                            <div class="mt-0.5 flex items-center justify-between gap-2 text-[11px]">
                              <Show when={hasTrend()}>
                                <Sparkline
                                  samples={active().sparkline}
                                  label={`${provider.display_name} burn trend`}
                                />
                              </Show>
                              <Show when={active().top_attribution}>
                                {(attr) => {
                                  const summary = () =>
                                    `${attr().top_project} · ${attr().top_model}${
                                      attr().cache_hit_ratio !== null
                                        ? ` · ${Math.round((attr().cache_hit_ratio ?? 0) * 100)}% cache`
                                        : ""
                                    }`;
                                  return (
                                    <span
                                      title={summary()}
                                      class={`tabular-nums min-w-0 flex-1 truncate ${
                                        hasTrend() ? "text-right" : "text-left"
                                      }`}
                                      style={{ color: "var(--muted)" }}
                                    >
                                      {summary()}
                                    </span>
                                  );
                                }}
                              </Show>
                            </div>
                          </Show>
                        </>
                      );
                    }}
                  </Show>

                  {provider.state.status === "degraded" && (
                    <p
                      class="text-xs break-words [overflow-wrap:anywhere]"
                      style={{ color: "var(--warn)" }}
                    >
                      ▲ Degraded: {provider.state.reason}
                    </p>
                  )}
                </section>
              )}
            </For>

            <Show when={diagnosticProviders().length > 0}>
              <details
                open={visibleProviders().length === 0}
                class="rounded-lg border px-2.5 py-2 text-[11px]"
                style={{
                  "border-color": "var(--rule)",
                  "background-color": "var(--surface-subtle)",
                  color: "var(--muted)",
                }}
              >
                <summary
                  class="cursor-pointer font-medium select-none"
                  style={{ color: "var(--ink)" }}
                >
                  CLI paths &amp; diagnostics
                </summary>
                <div class="mt-2 flex flex-col gap-2">
                  <For each={diagnosticProviders()}>
                    {(provider) => (
                      <div class="flex flex-col gap-0.5">
                        <div class="flex items-baseline justify-between gap-2">
                          <span class="font-medium" style={{ color: "var(--ink)" }}>
                            {provider.display_name}
                          </span>
                          <Show when={pathOrOriginLabel(provider)}>
                            {(origin) => (
                              <span
                                title={origin()}
                                class="max-w-[180px] truncate font-mono text-[10px]"
                              >
                                {origin()}
                              </span>
                            )}
                          </Show>
                        </div>
                        {provider.state.status === "unconfigured" && (
                          <p class="text-[11px] leading-snug break-words [overflow-wrap:anywhere]">
                            <For each={provider.state.hint.split(/(`[^`]+`)/g)}>
                              {(part) =>
                                part.startsWith("`") && part.endsWith("`") && part.length > 2 ? (
                                  <code
                                    class="rounded px-1 py-0.5 font-mono text-[10px]"
                                    style={{
                                      "background-color": "var(--surface-subtle)",
                                      color: "var(--ink)",
                                    }}
                                  >
                                    {part.slice(1, -1)}
                                  </code>
                                ) : (
                                  part
                                )
                              }
                            </For>
                          </p>
                        )}
                      </div>
                    )}
                  </For>
                </div>
              </details>
            </Show>
          </div>
        </Show>

        <Show when={showSetupSection() && currentTab() === "settings"}>
          <div
            id="inspector-panel-settings"
            role="tabpanel"
            aria-labelledby="inspector-tab-settings"
            class="flex flex-col gap-2.5"
          >
            <section
              ref={(el) => {
                setupSectionRef = el;
              }}
              tabIndex={-1}
              aria-label="Setup & Preferences"
              class="pace-card flex flex-col gap-2 px-2.5 py-2.5"
            >
              <h2 class="text-[12px] font-semibold tracking-tight" style={{ color: "var(--ink)" }}>
                Setup & Preferences
              </h2>

              <Show when={(props.setupStatus?.web_connectors.length ?? 0) > 0}>
                <div class="flex flex-col gap-1.5">
                  <p class="text-[11px] font-medium" style={{ color: "var(--ink)" }}>
                    Web accounts (isolated sign-in)
                  </p>
                  <For each={props.setupStatus?.web_connectors ?? []}>
                    {(connector) => {
                      const subtitle = () =>
                        webConnectorSubtitle(
                          connector.site_label,
                          connector.state,
                          localOriginByProvider().get(connector.provider),
                        );
                      return (
                        <div class="flex items-center justify-between gap-2 text-xs">
                          <div class="min-w-0">
                            <span style={{ color: "var(--ink)" }}>{connector.display_name}</span>
                            <p
                              title={subtitle()}
                              class="text-[10px] break-words [overflow-wrap:anywhere]"
                              style={{
                                color:
                                  connector.state.kind === "needs_attention"
                                    ? "var(--warn)"
                                    : "var(--muted)",
                              }}
                            >
                              {subtitle()}
                            </p>
                          </div>
                          <div class="flex shrink-0 items-center gap-1">
                            {connector.state.kind === "disconnected" && (
                              <button
                                type="button"
                                aria-label={`Sign in to ${connector.display_name}`}
                                disabled={props.setupBusy || !props.onConnectWebProvider}
                                onClick={() => props.onConnectWebProvider?.(connector.provider)}
                                class="min-h-6 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                                style={{
                                  "border-color": "var(--rule)",
                                  color: "var(--ink)",
                                  "background-color": "var(--surface-subtle)",
                                }}
                              >
                                Sign in
                              </button>
                            )}
                            {connector.state.kind === "signing_in" && (
                              <>
                                <button
                                  type="button"
                                  aria-label={`Focus ${connector.display_name} sign-in`}
                                  disabled={props.setupBusy || !props.onConnectWebProvider}
                                  onClick={() => props.onConnectWebProvider?.(connector.provider)}
                                  class="min-h-6 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                                  style={{
                                    "border-color": "var(--rule)",
                                    color: "var(--ink)",
                                    "background-color": "var(--surface-subtle)",
                                  }}
                                >
                                  Focus
                                </button>
                                <button
                                  type="button"
                                  aria-label={`Disconnect ${connector.display_name}`}
                                  disabled={props.setupBusy || !props.onDisconnectWebProvider}
                                  onClick={() =>
                                    props.onDisconnectWebProvider?.(connector.provider)
                                  }
                                  class="min-h-6 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                                  style={{
                                    "border-color": "var(--rule)",
                                    color: "var(--muted)",
                                    "background-color": "var(--surface)",
                                  }}
                                >
                                  Disconnect
                                </button>
                              </>
                            )}
                            {connector.state.kind === "connected" && (
                              <>
                                <button
                                  type="button"
                                  aria-label={`Sync ${connector.display_name}`}
                                  disabled={
                                    props.setupBusy ||
                                    connector.syncing ||
                                    !props.onRefreshWebProvider
                                  }
                                  onClick={() => props.onRefreshWebProvider?.(connector.provider)}
                                  class="min-h-6 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                                  style={{
                                    "border-color": "var(--rule)",
                                    color: "var(--ink)",
                                    "background-color": "var(--surface-subtle)",
                                  }}
                                >
                                  Sync
                                </button>
                                <button
                                  type="button"
                                  aria-label={`Disconnect ${connector.display_name}`}
                                  disabled={props.setupBusy || !props.onDisconnectWebProvider}
                                  onClick={() =>
                                    props.onDisconnectWebProvider?.(connector.provider)
                                  }
                                  class="min-h-6 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                                  style={{
                                    "border-color": "var(--rule)",
                                    color: "var(--muted)",
                                    "background-color": "var(--surface)",
                                  }}
                                >
                                  Disconnect
                                </button>
                              </>
                            )}
                            {connector.state.kind === "needs_attention" && (
                              <>
                                <button
                                  type="button"
                                  aria-label={`Reconnect ${connector.display_name}`}
                                  disabled={props.setupBusy || !props.onConnectWebProvider}
                                  onClick={() => props.onConnectWebProvider?.(connector.provider)}
                                  class="min-h-6 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                                  style={{
                                    "border-color": "var(--warn)",
                                    color: "var(--warn)",
                                    "background-color": "var(--surface-subtle)",
                                  }}
                                >
                                  Reconnect
                                </button>
                                <button
                                  type="button"
                                  aria-label={`Disconnect ${connector.display_name}`}
                                  disabled={props.setupBusy || !props.onDisconnectWebProvider}
                                  onClick={() =>
                                    props.onDisconnectWebProvider?.(connector.provider)
                                  }
                                  class="min-h-6 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                                  style={{
                                    "border-color": "var(--rule)",
                                    color: "var(--muted)",
                                    "background-color": "var(--surface)",
                                  }}
                                >
                                  Disconnect
                                </button>
                              </>
                            )}
                          </div>
                        </div>
                      );
                    }}
                  </For>
                </div>
              </Show>

              <div
                class={`flex flex-col gap-2 ${
                  (props.setupStatus?.web_connectors.length ?? 0) > 0 ? "border-t pt-2" : ""
                }`}
                style={{ "border-color": "var(--rule)" }}
              >
                <div class="flex items-center justify-between gap-2 text-xs">
                  <div class="min-w-0">
                    <span style={{ color: "var(--muted)" }}>Claude Code hook</span>
                    <Show when={claudeHook()?.kind === "conflict"}>
                      <p class="truncate text-[10px]" style={{ color: "var(--warn)" }}>
                        {(() => {
                          const hook = claudeHook();
                          return hook?.kind === "conflict"
                            ? `Existing: ${hook.existing_command}`
                            : "";
                        })()}
                      </p>
                    </Show>
                    <Show when={claudeHook()?.kind === "error"}>
                      <p class="truncate text-[10px]" style={{ color: "var(--warn)" }}>
                        {(() => {
                          const hook = claudeHook();
                          return hook?.kind === "error" ? hook.reason : "";
                        })()}
                      </p>
                    </Show>
                  </div>
                  <Show
                    when={claudeHook()?.kind !== "configured"}
                    fallback={
                      <span class="shrink-0 text-[11px]" style={{ color: "var(--muted)" }}>
                        Connected
                      </span>
                    }
                  >
                    <Show
                      when={claudeHook()?.kind === "conflict"}
                      fallback={
                        <button
                          type="button"
                          disabled={props.setupBusy || !props.onConnectClaude}
                          onClick={() => props.onConnectClaude?.(false)}
                          class="min-h-6 shrink-0 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                          style={{
                            "border-color": "var(--rule)",
                            color: "var(--ink)",
                            "background-color": "var(--surface-subtle)",
                          }}
                        >
                          {props.setupBusy ? "Working…" : "Connect Claude Code"}
                        </button>
                      }
                    >
                      <div class="flex shrink-0 items-center gap-1">
                        <button
                          type="button"
                          disabled={props.setupBusy || !props.onConnectClaude}
                          onClick={() => props.onConnectClaude?.(false, true)}
                          class="min-h-6 shrink-0 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                          style={{
                            "border-color": "var(--rule)",
                            color: "var(--ink)",
                            "background-color": "var(--surface-subtle)",
                          }}
                        >
                          {props.setupBusy ? "Working…" : "Keep & connect"}
                        </button>
                        <button
                          type="button"
                          disabled={props.setupBusy || !props.onConnectClaude}
                          onClick={() => props.onConnectClaude?.(true, false)}
                          class="min-h-6 shrink-0 cursor-pointer rounded border px-1.5 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                          style={{
                            "border-color": "var(--warn)",
                            color: "var(--warn)",
                            "background-color": "var(--surface-subtle)",
                          }}
                        >
                          Replace
                        </button>
                      </div>
                    </Show>
                  </Show>
                </div>

                <Show when={props.setupStatus?.launch_at_login_supported}>
                  <div class="flex items-center justify-between gap-2 text-xs">
                    <span style={{ color: "var(--muted)" }}>Launch at login</span>
                    <button
                      type="button"
                      role="switch"
                      aria-label="Launch at login"
                      aria-checked={props.setupStatus?.launch_at_login ?? false}
                      disabled={props.setupBusy || !props.onToggleLaunchAtLogin}
                      onClick={() => props.onToggleLaunchAtLogin?.()}
                      class="pace-switch shrink-0 cursor-pointer disabled:cursor-default disabled:opacity-60"
                    >
                      <span class="pace-switch-thumb" aria-hidden="true" />
                    </button>
                  </div>
                </Show>

                <Show
                  when={
                    props.onSetMenuBarDisplay && props.uiAppearance?.tray_title_supported
                      ? props.uiAppearance
                      : null
                  }
                >
                  {(appearance) => (
                    <div class="flex items-center justify-between gap-2 text-xs">
                      <span style={{ color: "var(--muted)" }}>Menu bar</span>
                      <div role="radiogroup" aria-label="Menu bar display" class="pace-segmented">
                        <For each={MENU_BAR_OPTIONS}>
                          {(option, index) => {
                            const checked = () => appearance().menu_bar_display === option.value;
                            const rovingTabIndex = () => {
                              const selectedIdx = MENU_BAR_OPTIONS.findIndex(
                                (o) => o.value === appearance().menu_bar_display,
                              );
                              const activeIdx = selectedIdx >= 0 ? selectedIdx : 0;
                              return index() === activeIdx ? 0 : -1;
                            };
                            return (
                              <button
                                type="button"
                                role="radio"
                                aria-checked={checked()}
                                tabIndex={rovingTabIndex()}
                                onClick={() => props.onSetMenuBarDisplay?.(option.value)}
                                onKeyDown={(event) => {
                                  handleRadioGroupKeyDown(
                                    event,
                                    MENU_BAR_OPTIONS,
                                    index(),
                                    (next) => props.onSetMenuBarDisplay?.(next),
                                  );
                                }}
                                class="pace-seg-btn min-h-5 cursor-pointer"
                              >
                                {option.label}
                              </button>
                            );
                          }}
                        </For>
                      </div>
                    </div>
                  )}
                </Show>

                <Show when={props.onSetPlatformTheme ? props.uiAppearance : null}>
                  {(appearance) => (
                    <div class="flex items-center justify-between gap-2 text-xs">
                      <span style={{ color: "var(--muted)" }}>Appearance</span>
                      <div
                        role="radiogroup"
                        aria-label="OS appearance theme"
                        class="pace-segmented"
                      >
                        <For each={THEME_OPTIONS}>
                          {(option, index) => {
                            const checked = () => appearance().theme_override === option.value;
                            const rovingTabIndex = () => {
                              const selectedIdx = THEME_OPTIONS.findIndex(
                                (o) => o.value === appearance().theme_override,
                              );
                              const activeIdx = selectedIdx >= 0 ? selectedIdx : 0;
                              return index() === activeIdx ? 0 : -1;
                            };
                            return (
                              <button
                                type="button"
                                role="radio"
                                aria-checked={checked()}
                                tabIndex={rovingTabIndex()}
                                onClick={() => props.onSetPlatformTheme?.(option.value)}
                                onKeyDown={(event) => {
                                  handleRadioGroupKeyDown(event, THEME_OPTIONS, index(), (next) =>
                                    props.onSetPlatformTheme?.(next),
                                  );
                                }}
                                class="pace-seg-btn min-h-5 cursor-pointer"
                              >
                                {option.label}
                              </button>
                            );
                          }}
                        </For>
                      </div>
                    </div>
                  )}
                </Show>

                <Show when={props.onSetTrayFocus ? props.uiAppearance : null}>
                  {(appearance) => (
                    <div class="flex flex-col gap-1 text-xs">
                      <span style={{ color: "var(--muted)" }}>Tray focus</span>
                      <div
                        role="radiogroup"
                        aria-label="Tray icon focus"
                        class="pace-segmented w-full flex-wrap"
                      >
                        <For each={TRAY_FOCUS_OPTIONS}>
                          {(option, index) => {
                            const checked = () => appearance().tray_focus === option.value;
                            const rovingTabIndex = () => {
                              const selectedIdx = TRAY_FOCUS_OPTIONS.findIndex(
                                (o) => o.value === appearance().tray_focus,
                              );
                              const activeIdx = selectedIdx >= 0 ? selectedIdx : 0;
                              return index() === activeIdx ? 0 : -1;
                            };
                            return (
                              <button
                                type="button"
                                role="radio"
                                aria-checked={checked()}
                                tabIndex={rovingTabIndex()}
                                onClick={() => props.onSetTrayFocus?.(option.value)}
                                onKeyDown={(event) => {
                                  handleRadioGroupKeyDown(
                                    event,
                                    TRAY_FOCUS_OPTIONS,
                                    index(),
                                    (next) => props.onSetTrayFocus?.(next),
                                  );
                                }}
                                class="pace-seg-btn min-h-5 cursor-pointer"
                              >
                                {option.label}
                              </button>
                            );
                          }}
                        </For>
                      </div>
                    </div>
                  )}
                </Show>

                <Show when={cliLink()?.kind !== undefined && cliLink()?.kind !== "not_applicable"}>
                  <div class="flex items-center justify-between gap-2 text-xs">
                    <div class="min-w-0">
                      <span style={{ color: "var(--muted)" }}>pace CLI</span>
                      <p class="truncate font-mono text-[10px]" style={{ color: "var(--muted)" }}>
                        {(() => {
                          const link = cliLink();
                          if (link?.kind === "installed") {
                            return link.path;
                          }
                          if (link?.kind === "installable") {
                            return link.target_path;
                          }
                          return "";
                        })()}
                      </p>
                    </div>
                    <Show
                      when={cliLink()?.kind === "installable"}
                      fallback={
                        <span class="shrink-0 text-[11px]" style={{ color: "var(--muted)" }}>
                          Installed
                        </span>
                      }
                    >
                      <button
                        type="button"
                        disabled={props.setupBusy || !props.onInstallCli}
                        onClick={() => props.onInstallCli?.()}
                        class="min-h-6 shrink-0 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                        style={{
                          "border-color": "var(--rule)",
                          color: "var(--ink)",
                          "background-color": "var(--surface-subtle)",
                        }}
                      >
                        {props.setupBusy ? "Working…" : "Install pace CLI"}
                      </button>
                    </Show>
                  </div>
                </Show>

                <Show when={props.onCheckUpdates}>
                  <div class="flex items-center justify-between gap-2 text-xs">
                    <div class="min-w-0">
                      <span style={{ color: "var(--muted)" }}>Updates</span>
                      <Show when={props.updateCheckMessage}>
                        {(msg) => (
                          <p
                            aria-hidden="true"
                            title={msg()}
                            class="truncate text-[10px]"
                            style={{ color: "var(--muted)" }}
                          >
                            {msg()}
                          </p>
                        )}
                      </Show>
                    </div>
                    <button
                      type="button"
                      disabled={props.checkingUpdates}
                      onClick={() => props.onCheckUpdates?.()}
                      class="min-h-6 shrink-0 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                      style={{
                        "border-color": "var(--rule)",
                        color: "var(--ink)",
                        "background-color": "var(--surface-subtle)",
                      }}
                    >
                      {props.checkingUpdates ? "Checking…" : "Check now"}
                    </button>
                  </div>
                </Show>
              </div>

              <Show when={props.setupMessage}>
                {(msg) => (
                  <p
                    role="status"
                    aria-live="polite"
                    aria-label="Setup status"
                    class="text-[11px] break-words [overflow-wrap:anywhere]"
                    style={{ color: "var(--ink)" }}
                  >
                    {msg()}
                  </p>
                )}
              </Show>
            </section>
          </div>
        </Show>
      </div>

      <Show when={Boolean(props.updateNotice) || Boolean(installStatusMessage())}>
        <div
          class="border-t pt-2 text-[11px] break-words [overflow-wrap:anywhere]"
          style={{ "border-color": "var(--rule)", color: "var(--muted)" }}
        >
          <Show when={props.updateNotice}>
            {(notice) => (
              <div class="flex items-center justify-between gap-2">
                <span>
                  {notice().restart_required
                    ? "Updated on disk · Restart pace from tray"
                    : notice().in_app_update_ready
                      ? `v${notice().current_version} → v${notice().latest_version} · Signed update ready`
                      : `v${notice().current_version} → v${notice().latest_version} · ${notice().channel_hint}`}
                </span>
                <Show when={!notice().restart_required && notice().in_app_update_ready}>
                  <button
                    type="button"
                    disabled={isInstalling()}
                    onClick={() => {
                      void handleInstallUpdate();
                    }}
                    class="shrink-0 cursor-pointer border px-2 py-0.5 text-[10px] font-medium tracking-wider uppercase transition-opacity disabled:cursor-default disabled:opacity-60"
                    style={{
                      "border-color": "var(--rule)",
                      color: "var(--ink)",
                      "background-color": "var(--surface-subtle)",
                    }}
                  >
                    {isInstalling() ? "Installing…" : "Install & Restart"}
                  </button>
                </Show>
              </div>
            )}
          </Show>
          <Show when={installStatusMessage()}>
            {(msg) => (
              <div
                class={props.updateNotice ? "mt-1 text-[10px]" : "text-[10px]"}
                style={{ color: "var(--muted)" }}
              >
                {msg()}
              </div>
            )}
          </Show>
        </div>
      </Show>

      <div
        class="flex items-center justify-between border-t pt-2.5 text-[11px]"
        style={{ "border-color": "var(--rule)", color: "var(--muted)" }}
      >
        <span>
          {props.snapshot.active_count}/{props.snapshot.total_providers} active
          {props.snapshot.degraded_count > 0 ? ` · ${props.snapshot.degraded_count} degraded` : ""}
        </span>
        <button
          type="button"
          onClick={() => props.onBackToPopover()}
          class="pace-btn-subtle min-h-6 cursor-pointer px-2 py-0.5 text-[11px] font-medium"
        >
          Compact HUD
        </button>
      </div>
    </div>
  );
}
