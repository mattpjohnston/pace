import { For, Show } from "solid-js";
import type { DashboardSnapshot, ProviderSnapshot } from "../generated";
import { formatDurationCompact } from "../lib/format";
import { BulletBar } from "./BulletBar";

export interface PopoverViewProps {
  snapshot: DashboardSnapshot;
  onOpenInspector: () => void;
}

function isActiveProvider(
  provider: ProviderSnapshot,
): provider is ProviderSnapshot & { state: { status: "active" } } {
  return provider.state.status === "active";
}

export function PopoverView(props: PopoverViewProps) {
  const activeProviders = () =>
    props.snapshot.providers.filter(isActiveProvider);
  const inactiveNames = () =>
    props.snapshot.providers
      .filter((p) => p.state.status !== "active")
      .map((p) => p.short_code);

  return (
    <div class="flex flex-col gap-3.5">
      <Show
        when={activeProviders().length > 0}
        fallback={
          <div class="py-6 text-xs" style={{ color: "var(--muted)" }}>
            <p class="font-medium" style={{ color: "var(--ink)" }}>
              No active provider telemetry found yet.
            </p>
            <p class="mt-1">
              Open Inspector to view detected local directories and setup hints.
            </p>
          </div>
        }
      >
        <For each={activeProviders()}>
          {(provider) => {
            const active = () => {
              if (provider.state.status !== "active") {
                return null;
              }
              return provider.state;
            };

            return (
              <section
                aria-label={provider.display_name}
                class="flex flex-col gap-1"
              >
                <div class="flex items-baseline justify-between gap-2">
                  <h2
                    class="text-[13px] font-semibold tracking-tight"
                    style={{ color: "var(--ink)" }}
                  >
                    {active()?.plan_label ?? provider.display_name}
                  </h2>
                  <Show when={active()?.windows[0]}>
                    {(firstWindow) => (
                      <span
                        class="tabular-nums text-[11px]"
                        style={{ color: "var(--muted)" }}
                      >
                        resets{" "}
                        {formatDurationCompact(firstWindow().resets_in_secs)}
                      </span>
                    )}
                  </Show>
                </div>

                <div class="flex flex-col">
                  <For each={active()?.windows ?? []}>
                    {(win) => (
                      <BulletBar
                        providerName={provider.display_name}
                        window={win}
                      />
                    )}
                  </For>
                </div>
              </section>
            );
          }}
        </For>
      </Show>

      <div
        class="flex items-center justify-between border-t pt-2.5 text-[11px]"
        style={{ "border-color": "var(--rule)", color: "var(--muted)" }}
      >
        <span class="truncate">
          {inactiveNames().length > 0
            ? `Idle: ${inactiveNames().join(", ")}`
            : `${props.snapshot.active_count}/${props.snapshot.total_providers} active`}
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
