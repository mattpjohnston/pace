import { For, Show } from "solid-js";
import type { DashboardSnapshot, ProviderSnapshot, SetupStatus } from "../generated";
import { BulletBar } from "./BulletBar";

export interface PopoverViewProps {
  snapshot: DashboardSnapshot;
  setupStatus?: SetupStatus | null;
  setupBusy?: boolean;
  setupMessage?: string | null;
  onToggleLaunchAtLogin?: () => void;
  onConnectClaude?: (force: boolean) => void;
  onInstallCli?: () => void;
  onOpenInspector: () => void;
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
  const idleNames = () =>
    props.snapshot.providers
      .filter((p) => p.state.status === "unconfigured")
      .map((p) => p.short_code);

  const claudeHook = () => props.setupStatus?.claude_hook;
  const cliLink = () => props.setupStatus?.cli_link;

  const footerNote = () => {
    const parts: string[] = [];
    if (degradedProviders().length > 0) {
      parts.push(
        `Degraded: ${degradedProviders()
          .map((p) => p.short_code)
          .join(", ")}`,
      );
    }
    if (idleNames().length > 0) {
      parts.push(`Idle: ${idleNames().join(", ")}`);
    }
    if (parts.length === 0) {
      return `${props.snapshot.active_count}/${props.snapshot.total_providers} active`;
    }
    return parts.join(" · ");
  };

  return (
    <div class="flex min-h-0 flex-1 flex-col gap-3">
      <div class="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto pr-0.5">
        <Show
          when={activeProviders().length > 0 || degradedProviders().length > 0}
          fallback={
            <div class="flex flex-col gap-2.5 py-2 text-xs" style={{ color: "var(--muted)" }}>
              <div>
                <p class="font-semibold" style={{ color: "var(--ink)" }}>
                  Get started
                </p>
                <p class="mt-0.5">Connect a local tool or enable Launch at login.</p>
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
                        <button
                          type="button"
                          disabled={props.setupBusy || !props.onConnectClaude}
                          onClick={() => props.onConnectClaude?.(true)}
                          class="min-h-6 shrink-0 cursor-pointer rounded border px-2 py-1 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                          style={{
                            "border-color": "var(--warn)",
                            color: "var(--warn)",
                            "background-color": "var(--surface)",
                          }}
                        >
                          {props.setupBusy ? "Working…" : "Replace hook"}
                        </button>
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

                  <Show when={props.setupStatus?.launch_at_login_supported}>
                    <div
                      class="flex items-center justify-between gap-2 rounded border px-2.5 py-1.5"
                      style={{ "border-color": "var(--rule)" }}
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
                        class="min-h-6 cursor-pointer rounded border px-2 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                        style={{
                          "border-color": "var(--rule)",
                          color: "var(--ink)",
                          "background-color": "var(--surface-subtle)",
                        }}
                      >
                        {props.setupStatus?.launch_at_login ? "On" : "Off"}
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
                Codex, Gemini, OpenCode, and Grok auto-detect automatically once used locally.
              </p>
            </div>
          }
        >
          <For each={activeProviders()}>
            {(provider) => (
              <section aria-label={provider.display_name} class="flex flex-col gap-1">
                <h2
                  class="text-[13px] font-semibold tracking-tight"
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
                class="flex items-baseline justify-between gap-2 text-xs"
              >
                <span class="font-medium" style={{ color: "var(--warn)" }}>
                  ▲ {provider.display_name}
                </span>
                <span class="truncate" style={{ color: "var(--muted)" }}>
                  {provider.state.status === "degraded" ? provider.state.reason : ""}
                </span>
              </section>
            )}
          </For>
        </Show>
      </div>

      <div
        class="flex items-center justify-between gap-2 border-t pt-2.5 text-[11px]"
        style={{ "border-color": "var(--rule)", color: "var(--muted)" }}
      >
        <span
          class="truncate"
          style={{ color: degradedProviders().length > 0 ? "var(--warn)" : "var(--muted)" }}
        >
          {footerNote()}
        </span>
        <button
          type="button"
          onClick={() => props.onOpenInspector()}
          class="min-h-6 shrink-0 cursor-pointer rounded px-2 py-0.5 text-[11px] font-medium transition-colors"
          style={{
            color: "var(--ink)",
            "background-color": "var(--surface-subtle)",
          }}
        >
          Inspector
        </button>
      </div>
    </div>
  );
}
