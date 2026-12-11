import { createEffect, createSignal, For, Show } from "solid-js";
import type { DashboardSnapshot, UpdateNotice } from "../generated";
import { installInAppUpdate } from "../lib/bridge";
import { BulletBar } from "./BulletBar";
import { Sparkline } from "./Sparkline";

export interface InspectorViewProps {
  snapshot: DashboardSnapshot;
  updateNotice?: UpdateNotice | null;
  onBackToPopover: () => void;
}

export function InspectorView(props: InspectorViewProps) {
  const [installingUpdate, setInstallingUpdate] = createSignal(false);
  const [updateInstallError, setUpdateInstallError] = createSignal<string | null>(null);

  createEffect(() => {
    const notice = props.updateNotice;
    if (!notice || notice.restart_required || !notice.in_app_update_ready) {
      setUpdateInstallError(null);
    }
  });

  const handleInstallUpdate = async (): Promise<void> => {
    if (installingUpdate()) {
      return;
    }
    setInstallingUpdate(true);
    setUpdateInstallError(null);
    try {
      await installInAppUpdate();
    } catch (error) {
      const raw = error instanceof Error ? error.message : String(error);
      const trimmed = raw.trim();
      setUpdateInstallError(trimmed || "Failed to install update");
    } finally {
      setInstallingUpdate(false);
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

      <Show when={props.updateNotice}>
        {(notice) => (
          <div
            class="border-t pt-2 text-[11px] break-words [overflow-wrap:anywhere]"
            style={{ "border-color": "var(--rule)", color: "var(--muted)" }}
          >
            <div class="flex items-center justify-between gap-2">
              <span>
                {notice().restart_required
                  ? "Updated on disk · Restart pace from tray"
                  : `v${notice().current_version} → v${notice().latest_version} · ${notice().channel_hint}`}
              </span>
              <Show when={!notice().restart_required && notice().in_app_update_ready}>
                <button
                  type="button"
                  disabled={installingUpdate()}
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
                  {installingUpdate() ? "Installing…" : "Install & Restart"}
                </button>
              </Show>
            </div>
            <Show when={updateInstallError()}>
              {(error) => (
                <div class="mt-1 text-[10px]" style={{ color: "var(--muted)" }}>
                  {error()}
                </div>
              )}
            </Show>
          </div>
        )}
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
