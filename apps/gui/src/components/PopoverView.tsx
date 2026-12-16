import { For, Show } from "solid-js";
import type {
  DashboardSnapshot,
  ProviderId,
  ProviderSnapshot,
  SetupStatus,
  WebConnectorState,
} from "../generated";
import { BulletBar } from "./BulletBar";

export interface PopoverViewProps {
  snapshot: DashboardSnapshot;
  refreshing?: boolean;
  setupStatus?: SetupStatus | null;
  setupBusy?: boolean;
  setupMessage?: string | null;
  onToggleLaunchAtLogin?: () => void;
  onConnectClaude?: (force: boolean, chain?: boolean) => void;
  onInstallCli?: () => void;
  onConnectWebProvider?: (provider: ProviderId) => void;
  onOpenInspector: () => void;
  onOpenSetup?: () => void;
}

function shortConnectorButtonLabel(provider: ProviderId): string {
  switch (provider) {
    case "claude_pro":
      return "Claude";
    case "chat_gpt_plus":
      return "ChatGPT";
    case "grok_ultra":
      return "Grok";
    case "google_ultra":
      return "Gemini";
    case "open_code_go":
      return "OpenCode";
  }
}

function connectorButtonText(provider: ProviderId, state: WebConnectorState): string {
  const short = shortConnectorButtonLabel(provider);
  switch (state.kind) {
    case "disconnected":
      return short;
    case "signing_in":
      return `${short}…`;
    case "connected":
      return `✓ ${short}`;
    case "needs_attention":
      return `▲ ${short}`;
  }
}

function connectorButtonAriaLabel(provider: ProviderId, state: WebConnectorState): string {
  const short = shortConnectorButtonLabel(provider);
  switch (state.kind) {
    case "disconnected":
      return `Sign in to ${short}`;
    case "signing_in":
      return `Focus ${short} sign-in`;
    case "connected":
      return `${short} connected`;
    case "needs_attention":
      return `Reconnect ${short}`;
  }
}

function isActiveProvider(
  provider: ProviderSnapshot,
): provider is ProviderSnapshot & { state: { status: "active" } } {
  return provider.state.status === "active";
}

function isDegradedProvider(
  provider: ProviderSnapshot,
): provider is ProviderSnapshot & { state: { status: "degraded" } } {
  return provider.state.status === "degraded";
}

export function PopoverView(props: PopoverViewProps) {
  const activeProviders = () => props.snapshot.providers.filter(isActiveProvider);
  const degradedProviders = () => props.snapshot.providers.filter(isDegradedProvider);
  const unconfiguredNames = () =>
    props.snapshot.providers
      .filter((p) => p.state.status === "unconfigured")
      .map((p) => p.short_code);

  const claudeHook = () => props.setupStatus?.claude_hook;
  const cliLink = () => props.setupStatus?.cli_link;
  const hasConnectableProviders = () =>
    (props.snapshot.active_count > 0 || props.snapshot.degraded_count > 0) &&
    props.snapshot.active_count < props.snapshot.total_providers &&
    ((props.setupStatus?.web_connectors ?? []).some(
      (c) => c.state.kind === "disconnected" || c.state.kind === "needs_attention",
    ) ||
      claudeHook()?.kind === "conflict" ||
      claudeHook()?.kind === "not_configured");

  const footerNote = () => {
    const parts: string[] = [];
    if (degradedProviders().length > 0) {
      parts.push(
        `Degraded: ${degradedProviders()
          .map((p) => p.short_code)
          .join(", ")}`,
      );
    }
    if (unconfiguredNames().length > 0) {
      parts.push(`Not connected: ${unconfiguredNames().join(", ")}`);
    }
    if (parts.length === 0) {
      return `${props.snapshot.active_count}/${props.snapshot.total_providers} active`;
    }
    return parts.join(" · ");
  };

  return (
    <div class="flex min-h-0 flex-1 flex-col gap-2">
      <div class="flex min-h-0 flex-1 flex-col gap-1.5 overflow-y-auto pr-0.5">
        <Show
          when={activeProviders().length > 0 || degradedProviders().length > 0}
          fallback={
            <div class="flex flex-col gap-2.5 py-2 text-xs" style={{ color: "var(--muted)" }}>
              <div>
                <p class="font-semibold" style={{ color: "var(--ink)" }}>
                  {props.refreshing ? "Checking local AI tools…" : "Get started"}
                </p>
                <p class="mt-0.5">
                  {props.refreshing
                    ? "Live quotas appear automatically as each CLI responds."
                    : "Connect a web account, local CLI tool, or Launch at login."}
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
                  <Show when={claudeHook()?.kind !== "configured"}>
                    <div
                      class="flex items-center justify-between gap-2 rounded border px-2.5 py-2"
                      style={{
                        "border-color": "var(--rule)",
                        "background-color": "var(--surface-subtle)",
                      }}
                    >
                      <div class="min-w-0">
                        <p class="font-medium" style={{ color: "var(--ink)" }}>
                          Claude Code
                        </p>
                        <p class="truncate text-[11px]">
                          {(() => {
                            const hook = claudeHook();
                            if (hook?.kind === "conflict") {
                              return `Existing hook: ${hook.existing_command}`;
                            }
                            if (hook?.kind === "error") {
                              return hook.reason;
                            }
                            return props.setupStatus?.claude_detected
                              ? "Detected locally · add statusLine hook"
                              : "Write ~/.claude/settings.json hook";
                          })()}
                        </p>
                      </div>
                      <Show
                        when={claudeHook()?.kind === "conflict"}
                        fallback={
                          <button
                            type="button"
                            disabled={props.setupBusy || !props.onConnectClaude}
                            onClick={() => props.onConnectClaude?.(false)}
                            class="min-h-6 shrink-0 cursor-pointer rounded border px-2 py-1 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                            style={{
                              "border-color": "var(--rule)",
                              color: "var(--ink)",
                              "background-color": "var(--surface)",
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
                            class="min-h-6 shrink-0 cursor-pointer rounded border px-2 py-1 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                            style={{
                              "border-color": "var(--rule)",
                              color: "var(--ink)",
                              "background-color": "var(--surface)",
                            }}
                          >
                            {props.setupBusy ? "Working…" : "Keep & connect"}
                          </button>
                          <button
                            type="button"
                            disabled={props.setupBusy || !props.onConnectClaude}
                            onClick={() => props.onConnectClaude?.(true, false)}
                            class="min-h-6 shrink-0 cursor-pointer rounded border px-1.5 py-1 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                            style={{
                              "border-color": "var(--warn)",
                              color: "var(--warn)",
                              "background-color": "var(--surface)",
                            }}
                          >
                            Replace
                          </button>
                        </div>
                      </Show>
                    </div>
                  </Show>

                  <Show when={cliLink()?.kind === "installable"}>
                    <div
                      class="flex items-center justify-between gap-2 rounded border px-2.5 py-2"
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
                        class="min-h-6 shrink-0 cursor-pointer rounded border px-2 py-1 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                        style={{
                          "border-color": "var(--rule)",
                          color: "var(--ink)",
                          "background-color": "var(--surface)",
                        }}
                      >
                        {props.setupBusy ? "Working…" : "Install pace CLI"}
                      </button>
                    </div>
                  </Show>

                  <Show when={(props.setupStatus?.web_connectors.length ?? 0) > 0}>
                    <div
                      class="flex flex-col gap-1.5 rounded border px-2.5 py-2"
                      style={{
                        "border-color": "var(--rule)",
                        "background-color": "var(--surface-subtle)",
                      }}
                    >
                      <div class="flex items-baseline justify-between gap-2">
                        <p class="font-medium" style={{ color: "var(--ink)" }}>
                          Connect web account
                        </p>
                        <span class="text-[10px]">No CLI required</span>
                      </div>
                      <div class="grid grid-cols-2 gap-1.5">
                        <For each={props.setupStatus?.web_connectors ?? []}>
                          {(connector) => (
                            <button
                              type="button"
                              aria-label={connectorButtonAriaLabel(
                                connector.provider,
                                connector.state,
                              )}
                              title={
                                connector.state.kind === "needs_attention"
                                  ? connector.state.reason
                                  : connector.state.kind === "connected"
                                    ? (connector.state.note ?? undefined)
                                    : undefined
                              }
                              disabled={props.setupBusy || !props.onConnectWebProvider}
                              onClick={() => props.onConnectWebProvider?.(connector.provider)}
                              class="min-h-6 cursor-pointer rounded border px-2 py-1 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                              style={{
                                "border-color":
                                  connector.state.kind === "needs_attention"
                                    ? "var(--warn)"
                                    : "var(--rule)",
                                color:
                                  connector.state.kind === "needs_attention"
                                    ? "var(--warn)"
                                    : "var(--ink)",
                                "background-color": "var(--surface)",
                              }}
                            >
                              {connectorButtonText(connector.provider, connector.state)}
                            </button>
                          )}
                        </For>
                      </div>
                    </div>
                  </Show>

                  <Show when={props.setupStatus?.launch_at_login_supported}>
                    <div class="pace-card flex items-center justify-between gap-2 px-2.5 py-1.5">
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
                Or use Codex, Gemini, OpenCode, or Grok CLI locally for automatic detection.
              </p>
            </div>
          }
        >
          <For each={activeProviders()}>
            {(provider) => (
              <section
                aria-label={provider.display_name}
                class="pace-card flex min-w-0 flex-col gap-1 px-2.5 py-1.5"
              >
                <h2
                  title={
                    provider.state.status === "active"
                      ? provider.state.plan_label
                      : provider.display_name
                  }
                  class="min-w-0 truncate text-[13px] font-semibold tracking-tight"
                  style={{ color: "var(--ink)" }}
                >
                  {provider.state.status === "active"
                    ? provider.state.plan_label
                    : provider.display_name}
                </h2>
                <div class="flex flex-col">
                  <For each={provider.state.status === "active" ? provider.state.windows : []}>
                    {(win) => <BulletBar providerName={provider.display_name} window={win} />}
                  </For>
                </div>
              </section>
            )}
          </For>

          <For each={degradedProviders()}>
            {(provider) => (
              <section
                aria-label={`${provider.display_name} degraded`}
                class="pace-card flex min-w-0 items-baseline justify-between gap-2 px-2.5 py-1.5 text-xs"
              >
                <span class="shrink-0 font-medium" style={{ color: "var(--warn)" }}>
                  ▲ {provider.display_name}
                </span>
                <span
                  title={provider.state.status === "degraded" ? provider.state.reason : ""}
                  class="min-w-0 truncate"
                  style={{ color: "var(--muted)" }}
                >
                  {provider.state.status === "degraded" ? provider.state.reason : ""}
                </span>
              </section>
            )}
          </For>
        </Show>
      </div>

      <div
        class="flex items-center justify-between gap-2 border-t pt-2 text-[11px]"
        style={{ "border-color": "var(--rule)", color: "var(--muted)" }}
      >
        <span
          class="min-w-0 truncate"
          style={{ color: degradedProviders().length > 0 ? "var(--warn)" : "var(--muted)" }}
        >
          {footerNote()}
        </span>
        <div class="flex shrink-0 items-center gap-1.5">
          <button
            type="button"
            onClick={() => props.onOpenInspector()}
            class="pace-btn-subtle min-h-6 shrink-0 cursor-pointer px-2 py-0.5 text-[11px] font-medium transition-colors"
          >
            Inspector
          </button>
          <Show when={props.onOpenSetup}>
            <button
              type="button"
              onClick={() => props.onOpenSetup?.()}
              class="pace-btn min-h-6 shrink-0 cursor-pointer px-2 py-0.5 text-[11px] font-medium transition-colors"
              style={{ color: "var(--muted)" }}
            >
              {hasConnectableProviders() ? "Connect" : "Settings"}
            </button>
          </Show>
        </div>
      </div>
    </div>
  );
}
