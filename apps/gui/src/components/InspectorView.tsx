import { createEffect, createSignal, For, Show } from "solid-js";
import type { DashboardSnapshot, UpdateNotice } from "../generated";
import { installInAppUpdate, type UpdateInstallState } from "../lib/bridge";
import { BulletBar } from "./BulletBar";
import { Sparkline } from "./Sparkline";

export interface InspectorViewProps {
  snapshot: DashboardSnapshot;
  updateNotice?: UpdateNotice | null;
  updateInstallState?: UpdateInstallState;
  onBackToPopover: () => void;
}

export function InspectorView(props: InspectorViewProps) {
  const [localInstalling, setLocalInstalling] = createSignal(false);
  const [localStatus, setLocalStatus] = createSignal<string | null>(null);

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

  return (
    <div class="flex flex-col gap-3">
      <div class="flex max-h-[348px] flex-col gap-3 overflow-y-auto pr-0.5">
        <For each={props.snapshot.providers}>
          {(provider) => (
            <section
              aria-label={`${provider.display_name} details`}
              class="flex flex-col gap-1.5 border-b pb-3 last:border-b-0 last:pb-0"
              style={{ "border-color": "var(--rule)" }}
            >
              <div class="flex items-baseline justify-between gap-2">
                <h2 class="shrink-0 text-[13px] font-semibold" style={{ color: "var(--ink)" }}>
                  {provider.display_name}
                </h2>
                <span
                  class="max-w-[165px] truncate font-mono text-[11px]"
                  style={{ color: "var(--muted)" }}
                >
                  {provider.detected_path ?? "not detected"}
                </span>
              </div>

              {provider.state.status === "active" && (
                <>
                  <div class="flex flex-col">
                    <For each={provider.state.windows}>
                      {(win) => <BulletBar providerName={provider.display_name} window={win} />}
                    </For>
                  </div>
                  <div class="mt-0.5 flex items-center justify-between gap-2 text-[11px]">
                    <Sparkline
                      samples={provider.state.sparkline}
                      label={`${provider.display_name} burn trend`}
                    />
                    <Show when={provider.state.top_attribution}>
                      {(attr) => (
                        <span
                          class="tabular-nums truncate text-right"
                          style={{ color: "var(--muted)" }}
                        >
                          {attr().top_project} · {attr().top_model}
                          {attr().cache_hit_ratio !== null
                            ? ` · ${Math.round((attr().cache_hit_ratio ?? 0) * 100)}% cache`
                            : ""}
                        </span>
                      )}
                    </Show>
                  </div>
                </>
              )}

              {provider.state.status === "unconfigured" && (
                <p class="text-xs" style={{ color: "var(--muted)" }}>
                  {provider.state.hint}
                </p>
              )}

              {provider.state.status === "degraded" && (
                <p class="text-xs" style={{ color: "var(--warn)" }}>
                  ▲ Degraded: {provider.state.reason}
                </p>
              )}
            </section>
          )}
        </For>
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
          class="min-h-6 cursor-pointer rounded px-2 py-0.5 text-[11px] font-medium"
          style={{
            color: "var(--ink)",
            "background-color": "var(--surface-subtle)",
          }}
        >
          Compact HUD
        </button>
      </div>
    </div>
  );
}
