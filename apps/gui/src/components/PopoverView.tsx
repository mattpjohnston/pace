import { For, Show } from "solid-js";
import type { DashboardSnapshot, ProviderSnapshot } from "../generated";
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
    <div class="flex flex-col gap-3">
      <div class="flex max-h-[348px] flex-col gap-3 overflow-y-auto pr-0.5">
        <Show
          when={activeProviders().length > 0 || degradedProviders().length > 0}
          fallback={
            <div class="py-6 text-xs" style={{ color: "var(--muted)" }}>
              <p class="font-medium" style={{ color: "var(--ink)" }}>
                No active provider telemetry found yet.
              </p>
              <p class="mt-1">Open Inspector to view detected local directories and setup hints.</p>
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
