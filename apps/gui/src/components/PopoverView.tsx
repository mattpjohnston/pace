import { createEffect, createMemo, createSignal, For, Show } from "solid-js";
import type {
  DashboardSnapshot,
  ProviderId,
  ProviderSnapshot,
  SetupStatus,
  SourceHealth,
} from "../generated";
import type { PopoverLayout, SettingsTab, UiAppearance } from "../lib/bridge";
import { BulletBar } from "./BulletBar";
import { BurnScrubber, type BurnSeverity } from "./BurnScrubber";
import { ProviderGlyph } from "./Icons";

export interface PopoverViewProps {
  snapshot: DashboardSnapshot;
  uiAppearance: UiAppearance;
  refreshing?: boolean;
  setupStatus?: SetupStatus | null;
  setupBusy?: boolean;
  setupMessage?: string | null;
  onToggleLaunchAtLogin?: () => void;
  onInstallCli?: () => void;
  onConnectWebProvider?: (provider: ProviderId) => void;
  onRefreshWebProvider?: (provider: ProviderId) => void;
  onOpenSettings: (tab?: SettingsTab) => void;
}

function isConnectedProvider(provider: ProviderSnapshot): boolean {
  return provider.state.status === "active" || provider.state.status === "degraded";
}

function providerSeverity(provider: ProviderSnapshot): BurnSeverity {
  if (provider.state.status === "degraded") {
    return "warn";
  }
  if (provider.state.status !== "active") {
    return "ok";
  }
  if (provider.state.windows.some((w) => w.pace.kind === "exhausted")) {
    return "crit";
  }
  if (provider.state.windows.some((w) => w.pace.kind === "burning_hot")) {
    return "warn";
  }
  return "ok";
}

function sourceNoteLabel(health: SourceHealth): string {
  switch (health) {
    case "live_local":
      return "Live via local CLI";
    case "browser_extension":
      return "Synced from browser";
    case "web_session":
      return "Synced from web";
    case "snapshot_cache":
      return "Cached local telemetry";
    case "detected_no_api":
    case "missing":
    case "parse_error":
      return "Local telemetry";
  }
}

function hasUsableTrace(samples: readonly number[]): boolean {
  return samples.length >= 2 && samples.some((v, idx) => idx > 0 && v !== samples[idx - 1]);
}

function formatActivityReadout(samples: readonly number[], index: number | null): string {
  const total = samples.length;
  if (total === 0) {
    return "No samples";
  }
  const resolvedIdx = index === null ? total - 1 : Math.max(0, Math.min(total - 1, index));
  const val = Math.round(samples[resolvedIdx] ?? 0);
  const stamp = resolvedIdx >= total - 1 ? "Latest" : `Bucket ${resolvedIdx + 1}/${total}`;
  return `${stamp} · ${val}% of peak`;
}

function ProviderTraceDrawer(props: {
  displayName: string;
  samples: readonly number[];
  severity: BurnSeverity;
  attribution: string | null;
  detectedPath: string | null;
  sourceHealth: SourceHealth;
  uiAppearance: UiAppearance;
}) {
  const [scrubIndex, setScrubIndex] = createSignal<number | null>(null);
  const showTrace = createMemo(() => hasUsableTrace(props.samples));

  // Reset scrubbed bucket index whenever underlying samples change.
  createEffect(() => {
    void props.samples.join(",");
    setScrubIndex(null);
  });

  const readout = () => formatActivityReadout(props.samples, scrubIndex());

  return (
    <div class="pace-scrub-drawer">
      <Show when={showTrace()}>
        <div class="mb-1.5 flex items-baseline justify-between gap-2 text-[11px]">
          <strong class="font-semibold" style={{ color: "var(--ink)" }}>
            Activity trend
          </strong>
          <span class="tabular-nums truncate" style={{ color: "var(--muted)" }}>
            {readout()}
          </span>
        </div>
        <BurnScrubber
          samples={props.samples}
          severity={props.severity}
          label={`Scrub ${props.displayName} activity history`}
          motionSpeed={props.uiAppearance.motion_speed}
          cursorTrail={props.uiAppearance.cursor_trail}
          cursorEffect={props.uiAppearance.cursor_effect}
          onIndexChange={(idx) => setScrubIndex(idx)}
        />
      </Show>

      <div
        class={`flex items-center justify-between gap-2 text-[10.5px] ${
          showTrace() ? "mt-1.5" : ""
        }`}
        style={{ color: "var(--muted)" }}
      >
        <Show
          when={props.attribution}
          fallback={<span class="truncate">{props.detectedPath ?? "Local session"}</span>}
        >
          {(summary) => (
            <code
              title={summary()}
              class="min-w-0 truncate font-mono text-[10px]"
              style={{ color: "var(--ink)" }}
            >
              {summary()}
            </code>
          )}
        </Show>
        <span class="shrink-0 whitespace-nowrap">{sourceNoteLabel(props.sourceHealth)}</span>
      </div>
    </div>
  );
}

export function PopoverView(props: PopoverViewProps) {
  const [selectedFilter, setSelectedFilter] = createSignal<"all" | ProviderId>("all");
  const [expandedIds, setExpandedIds] = createSignal<ReadonlySet<ProviderId>>(new Set());
  let lastAppliedDefaultLayout: PopoverLayout | null = null;

  const connectedProviders = createMemo(() => props.snapshot.providers.filter(isConnectedProvider));
  const activeProviders = createMemo(() =>
    props.snapshot.providers.filter((p) => p.state.status === "active"),
  );
  const degradedProviders = createMemo(() =>
    props.snapshot.providers.filter((p) => p.state.status === "degraded"),
  );

  // Apply persisted default layout on first populated render and on preference changes.
  createEffect(() => {
    const connected = connectedProviders();
    const layoutPref = props.uiAppearance.default_layout;
    if (layoutPref !== lastAppliedDefaultLayout) {
      if (layoutPref === "single") {
        if (connected.length > 1) {
          const first = connected[0];
          if (first) {
            setSelectedFilter(first.id);
          }
          lastAppliedDefaultLayout = layoutPref;
          return;
        }
        if (connected.length === 1) {
          setSelectedFilter("all");
          lastAppliedDefaultLayout = layoutPref;
          return;
        }
        // Wait for connected providers to populate before locking initial single-tab layout.
        return;
      }
      setSelectedFilter("all");
      lastAppliedDefaultLayout = layoutPref;
      return;
    }

    const current = selectedFilter();
    if (connected.length <= 1) {
      if (current !== "all") {
        setSelectedFilter("all");
      }
      return;
    }
    if (current !== "all" && !connected.some((p) => p.id === current)) {
      setSelectedFilter("all");
    }
  });

  const visibleProviders = createMemo(() => {
    const connected = connectedProviders();
    const filter = selectedFilter();
    if (filter === "all" || connected.length <= 1) {
      return connected;
    }
    return connected.filter((p) => p.id === filter);
  });

  const toggleExpanded = (id: ProviderId) => {
    const wasImplicitlyExpanded = selectedFilter() !== "all" && connectedProviders().length > 1;
    if (wasImplicitlyExpanded) {
      setSelectedFilter("all");
      setExpandedIds((prev) => {
        if (!prev.has(id)) {
          return prev;
        }
        const next = new Set(prev);
        next.delete(id);
        return next;
      });
      return;
    }
    setExpandedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) {
        next.delete(id);
      } else {
        next.add(id);
      }
      return next;
    });
  };

  const footerSummary = createMemo(() => {
    const active = activeProviders();
    const degraded = degradedProviders();
    if (degraded.length > 0) {
      const degradedNames = degraded.map((p) => p.short_code).join(", ");
      return active.length > 0
        ? `${active.length} active · Degraded: ${degradedNames}`
        : `Degraded: ${degradedNames}`;
    }
    if (active.length === 0) {
      return "No active providers";
    }
    const overPaceCount = active.filter((p) => providerSeverity(p) !== "ok").length;
    if (overPaceCount > 0) {
      return `${active.length} active · ${overPaceCount} over pace`;
    }
    const allKnownOnPace = active.every(
      (p) =>
        p.state.status === "active" &&
        p.state.windows.length > 0 &&
        p.state.windows.every((w) => w.pace.kind === "on_pace"),
    );
    return allKnownOnPace ? `${active.length} active · all on pace` : `${active.length} active`;
  });

  const cliLink = () => props.setupStatus?.cli_link;
  const webConnectors = () => props.setupStatus?.web_connectors ?? [];

  return (
    <div class="flex min-h-0 flex-1 flex-col">
      <Show when={connectedProviders().length > 1}>
        <nav
          aria-label="Filter providers"
          class="pace-filter-strip"
          style={{ "--filter-cols": String(connectedProviders().length + 1) }}
        >
          <button
            type="button"
            class="pace-f-pill cursor-pointer"
            aria-pressed={selectedFilter() === "all"}
            onClick={() => setSelectedFilter("all")}
          >
            <ProviderGlyph id="all" class="h-3.5 w-3.5" />
            <span class="truncate">All</span>
          </button>
          <For each={connectedProviders()}>
            {(provider) => {
              const sev = () => providerSeverity(provider);
              return (
                <button
                  type="button"
                  class="pace-f-pill cursor-pointer"
                  aria-pressed={selectedFilter() === provider.id}
                  onClick={() => {
                    setSelectedFilter(provider.id);
                    setExpandedIds((prev) => {
                      const next = new Set(prev);
                      next.add(provider.id);
                      return next;
                    });
                  }}
                >
                  <ProviderGlyph id={provider.id} class="h-3.5 w-3.5" />
                  <span class="max-w-full truncate">{provider.short_code}</span>
                  <Show when={sev() !== "ok"}>
                    <i aria-hidden="true" class="pace-f-dot" data-severity={sev()} />
                  </Show>
                </button>
              );
            }}
          </For>
        </nav>
      </Show>

      <div class="flex min-h-0 flex-1 flex-col overflow-y-auto py-0.5">
        <Show
          when={connectedProviders().length > 0}
          fallback={
            <div
              class="flex flex-col gap-2.5 px-3.5 py-3 text-xs"
              style={{ color: "var(--muted)" }}
            >
              <div>
                <p class="font-semibold" style={{ color: "var(--ink)" }}>
                  {props.refreshing ? "Checking local AI tools…" : "Get started"}
                </p>
                <p class="mt-0.5">
                  {props.refreshing
                    ? "Live quotas appear automatically as each CLI responds."
                    : "Sign in to a web account or use a local AI CLI."}
                </p>
              </div>

              <Show
                when={props.setupStatus}
                fallback={
                  <p class="text-[11px]" style={{ color: "var(--muted)" }}>
                    Checking local tools…
                  </p>
                }
              >
                <div class="flex flex-col gap-2">
                  <Show when={cliLink()?.kind === "installable"}>
                    <div
                      class="flex items-center justify-between gap-2 rounded-lg border px-2.5 py-2"
                      style={{
                        "border-color": "var(--rule)",
                        "background-color": "var(--surface-subtle)",
                      }}
                    >
                      <div class="min-w-0">
                        <p class="font-medium" style={{ color: "var(--ink)" }}>
                          pace CLI
                        </p>
                        <p class="truncate font-mono text-[10px]">
                          {(() => {
                            const link = cliLink();
                            return link?.kind === "installable" ? link.target_path : "";
                          })()}
                        </p>
                      </div>
                      <button
                        type="button"
                        disabled={props.setupBusy || !props.onInstallCli}
                        onClick={() => props.onInstallCli?.()}
                        class="pace-btn min-h-6 shrink-0 cursor-pointer px-2 py-1 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                      >
                        {props.setupBusy ? "Working…" : "Install pace CLI"}
                      </button>
                    </div>
                  </Show>

                  <Show when={webConnectors().length > 0}>
                    <div
                      class="flex flex-col gap-1.5 rounded-lg border px-2.5 py-2"
                      style={{
                        "border-color": "var(--rule)",
                        "background-color": "var(--surface-subtle)",
                      }}
                    >
                      <div class="flex items-baseline justify-between gap-2">
                        <p class="font-medium" style={{ color: "var(--ink)" }}>
                          Web accounts
                        </p>
                        <span class="text-[10px]">Isolated sign-in</span>
                      </div>
                      <div class="flex flex-col gap-1.5">
                        <For each={webConnectors()}>
                          {(connector) => {
                            const kind = () => connector.state.kind;
                            const detail = () => {
                              if (connector.state.kind === "signing_in") {
                                return {
                                  text: `Signing in at ${connector.site_label}…`,
                                  warn: false,
                                };
                              }
                              if (connector.state.kind === "needs_attention") {
                                return { text: connector.state.reason, warn: true };
                              }
                              if (connector.state.kind === "connected") {
                                if (connector.syncing) {
                                  return { text: "Syncing…", warn: false };
                                }
                                if (connector.state.note) {
                                  return { text: connector.state.note, warn: false };
                                }
                                return { text: `Connected · ${connector.site_label}`, warn: false };
                              }
                              return { text: connector.site_label, warn: false };
                            };
                            return (
                              <div class="flex items-center justify-between gap-2 text-[11px]">
                                <div class="min-w-0">
                                  <p class="truncate font-medium" style={{ color: "var(--ink)" }}>
                                    {connector.display_name}
                                  </p>
                                  <p
                                    title={detail().text}
                                    class="truncate text-[10px]"
                                    style={{
                                      color: detail().warn ? "var(--warn)" : "var(--muted)",
                                    }}
                                  >
                                    {detail().text}
                                  </p>
                                </div>
                                <Show
                                  when={kind() === "connected"}
                                  fallback={
                                    <button
                                      type="button"
                                      aria-label={
                                        kind() === "signing_in"
                                          ? `Focus ${connector.display_name} sign-in`
                                          : kind() === "needs_attention"
                                            ? `Reconnect ${connector.display_name}`
                                            : `Sign in to ${connector.display_name}`
                                      }
                                      disabled={props.setupBusy || !props.onConnectWebProvider}
                                      onClick={() =>
                                        props.onConnectWebProvider?.(connector.provider)
                                      }
                                      class="pace-btn min-h-6 shrink-0 cursor-pointer px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                                      style={{
                                        "border-color":
                                          kind() === "needs_attention"
                                            ? "var(--warn)"
                                            : "var(--rule)",
                                        color:
                                          kind() === "needs_attention"
                                            ? "var(--warn)"
                                            : "var(--ink)",
                                      }}
                                    >
                                      {kind() === "signing_in"
                                        ? "Focus"
                                        : kind() === "needs_attention"
                                          ? "Reconnect"
                                          : "Sign in"}
                                    </button>
                                  }
                                >
                                  <button
                                    type="button"
                                    aria-label={`Sync ${connector.display_name}`}
                                    disabled={
                                      props.setupBusy ||
                                      connector.syncing ||
                                      !props.onRefreshWebProvider
                                    }
                                    onClick={() => props.onRefreshWebProvider?.(connector.provider)}
                                    class="pace-btn min-h-6 shrink-0 cursor-pointer px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                                  >
                                    {connector.syncing ? "Syncing…" : "Sync"}
                                  </button>
                                </Show>
                              </div>
                            );
                          }}
                        </For>
                      </div>
                    </div>
                  </Show>

                  <Show when={props.setupStatus?.launch_at_login_supported}>
                    <div
                      class="flex items-center justify-between gap-2 rounded-lg border px-2.5 py-1.5"
                      style={{
                        "border-color": "var(--rule)",
                        "background-color": "var(--surface-subtle)",
                      }}
                    >
                      <span class="font-medium" style={{ color: "var(--ink)" }}>
                        Launch at login
                      </span>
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
                </div>
              </Show>

              <Show when={props.setupMessage}>
                {(msg) => (
                  <p
                    role="status"
                    aria-live="polite"
                    class="text-[11px] break-words [overflow-wrap:anywhere]"
                    style={{ color: "var(--ink)" }}
                  >
                    {msg()}
                  </p>
                )}
              </Show>

              <p class="text-[11px]">
                Or use Claude Code, Codex, Gemini, OpenCode, or Grok CLI locally for automatic
                detection.
              </p>
            </div>
          }
        >
          <For each={visibleProviders()}>
            {(provider) => {
              const isExpanded = () =>
                expandedIds().has(provider.id) ||
                (selectedFilter() !== "all" && connectedProviders().length > 1);
              const sev = () => providerSeverity(provider);

              return (
                <Show
                  when={provider.state.status === "active" ? provider.state : null}
                  fallback={
                    <section
                      aria-label={`${provider.display_name} degraded`}
                      class="pace-prov-section flex min-w-0 flex-col gap-1 text-xs"
                    >
                      <div class="flex min-w-0 items-center justify-between gap-2">
                        <span
                          class="inline-flex min-w-0 items-center gap-1.5 font-semibold"
                          style={{ color: "var(--warn)" }}
                        >
                          <ProviderGlyph id={provider.id} class="h-3.5 w-3.5 shrink-0" />
                          <span class="truncate">▲ {provider.display_name}</span>
                        </span>
                        <button
                          type="button"
                          onClick={() => props.onOpenSettings("providers")}
                          class="pace-expand-cue shrink-0 cursor-pointer"
                        >
                          Fix
                        </button>
                      </div>
                      <p
                        title={provider.state.status === "degraded" ? provider.state.reason : ""}
                        class="text-[11px] leading-snug break-words [overflow-wrap:anywhere]"
                        style={{ color: "var(--muted)" }}
                      >
                        {provider.state.status === "degraded" ? provider.state.reason : ""}
                      </p>
                    </section>
                  }
                >
                  {(active) => {
                    const attributionText = createMemo(() => {
                      const attr = active().top_attribution;
                      if (!attr) return null;
                      const cache =
                        attr.cache_hit_ratio !== null
                          ? ` · ${Math.round(attr.cache_hit_ratio * 100)}% cache`
                          : "";
                      return `${attr.top_project} · ${attr.top_model}${cache}`;
                    });

                    return (
                      <section
                        aria-label={provider.display_name}
                        class="pace-prov-section flex min-w-0 flex-col"
                      >
                        <div class="mb-1.5 flex min-w-0 items-center justify-between gap-2">
                          <button
                            type="button"
                            aria-expanded={isExpanded()}
                            onClick={() => toggleExpanded(provider.id)}
                            class="pace-prov-btn cursor-pointer"
                          >
                            <span style={{ color: "var(--muted)" }}>
                              <ProviderGlyph id={provider.id} class="h-[15px] w-[15px]" />
                            </span>
                            <h2
                              title={active().plan_label}
                              class="pace-prov-name min-w-0 truncate text-[13px] font-semibold tracking-tight"
                            >
                              {active().plan_label}
                            </h2>
                          </button>
                          <button
                            type="button"
                            onClick={() => toggleExpanded(provider.id)}
                            aria-label={
                              isExpanded()
                                ? `Hide ${provider.display_name} trace`
                                : `Show ${provider.display_name} trace`
                            }
                            class="pace-expand-cue shrink-0 cursor-pointer"
                          >
                            {isExpanded() ? "Hide trace" : "Trace"}
                          </button>
                        </div>

                        <div class="flex flex-col gap-1">
                          <For each={active().windows}>
                            {(win) => (
                              <BulletBar providerName={provider.display_name} window={win} />
                            )}
                          </For>
                        </div>

                        <Show when={isExpanded()}>
                          <ProviderTraceDrawer
                            displayName={provider.display_name}
                            samples={active().sparkline}
                            severity={sev()}
                            attribution={attributionText()}
                            detectedPath={provider.detected_path}
                            sourceHealth={provider.source_health}
                            uiAppearance={props.uiAppearance}
                          />
                        </Show>
                      </section>
                    );
                  }}
                </Show>
              );
            }}
          </For>
        </Show>
      </div>

      <footer
        class="flex shrink-0 items-center justify-between gap-2 border-t px-3 py-2 text-[11px]"
        style={{ "border-color": "var(--rule)", color: "var(--muted)" }}
      >
        <span
          class="min-w-0 truncate"
          style={{ color: degradedProviders().length > 0 ? "var(--warn)" : "var(--muted)" }}
        >
          {footerSummary()}
        </span>
        <button
          type="button"
          onClick={() => props.onOpenSettings("appearance")}
          class="pace-foot-link shrink-0 cursor-pointer"
        >
          Settings…
        </button>
      </footer>
    </div>
  );
}
