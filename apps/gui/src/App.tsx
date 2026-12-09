import {
  createEffect,
  createResource,
  createSignal,
  onCleanup,
  Show,
} from "solid-js";
import { fetchDashboardSnapshot } from "./lib/bridge";
import { formatDurationCompact } from "./lib/format";
import { InspectorView } from "./components/InspectorView";
import { PopoverView } from "./components/PopoverView";

type ViewMode = "popover" | "inspector";

export function App() {
  const [mode, setMode] = createSignal<ViewMode>("popover");
  const [snapshot, { refetch }] = createResource(fetchDashboardSnapshot);

  createEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (
        (event.key === "i" &&
          (event.metaKey || event.ctrlKey || !event.altKey)) ||
        event.key === "Tab"
      ) {
        if (
          event.target instanceof HTMLElement &&
          event.target.tagName === "BUTTON" &&
          event.key === "Tab"
        ) {
          return;
        }
        event.preventDefault();
        setMode((m) => (m === "popover" ? "inspector" : "popover"));
      } else if (event.key === "Escape" && mode() === "inspector") {
        setMode("popover");
      } else if (event.key === "r" && !event.metaKey && !event.ctrlKey) {
        void refetch();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    onCleanup(() => window.removeEventListener("keydown", onKeyDown));
  });

  const widthClass = () => (mode() === "popover" ? "w-[360px]" : "w-[460px]");

  return (
    <div
      class={`${widthClass()} mx-auto flex min-h-[260px] flex-col p-3.5 text-sm transition-[width] duration-150`}
      style={{ "background-color": "var(--surface)", color: "var(--ink)" }}
    >
      <header
        class="flex items-center justify-between border-b pb-2.5"
        style={{ "border-color": "var(--rule)" }}
      >
        <div class="flex items-baseline gap-2.5">
          <h1 class="text-sm font-semibold tracking-tight">pace</h1>
          <Show when={snapshot()?.bottleneck}>
            {(bottleneck) => (
              <span
                class="tabular-nums text-[11px] font-medium"
                style={{
                  color:
                    bottleneck().pace.kind === "burning_hot"
                      ? "var(--warn)"
                      : bottleneck().pace.kind === "exhausted"
                        ? "var(--crit)"
                        : "var(--muted)",
                }}
              >
                {bottleneck().provider_short} {bottleneck().used_percent}% ·{" "}
                {formatDurationCompact(bottleneck().resets_in_secs)}
              </span>
            )}
          </Show>
        </div>

        <button
          type="button"
          onClick={() => void refetch()}
          aria-label="Refresh quota telemetry"
          class="min-h-6 min-w-6 cursor-pointer rounded px-1.5 text-xs transition-colors"
          style={{ color: "var(--muted)" }}
        >
          ↻
        </button>
      </header>

      <main class="mt-3 flex-1">
        <Show
          when={snapshot()}
          fallback={
            <p class="py-4 text-xs" style={{ color: "var(--muted)" }}>
              Loading telemetry…
            </p>
          }
        >
          {(data) => (
            <Show
              when={mode() === "popover"}
              fallback={
                <InspectorView
                  snapshot={data()}
                  onBackToPopover={() => setMode("popover")}
                />
              }
            >
              <PopoverView
                snapshot={data()}
                onOpenInspector={() => setMode("inspector")}
              />
            </Show>
          )}
        </Show>
      </main>
    </div>
  );
}

export default App;
