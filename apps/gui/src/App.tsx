import { createSignal, onCleanup, onMount, Show } from "solid-js";
import { createStore, reconcile } from "solid-js/store";
import type { DashboardSnapshot } from "./generated";
import {
  type UpdateInstallState,
  type UpdateNotice,
  fetchDashboardSnapshot,
  fetchUpdateInstallState,
  fetchUpdateNotice,
  hidePopoverWindow,
  isTauriRuntime,
  subscribeSnapshotUpdates,
  subscribeUpdateInstallState,
  subscribeUpdateNotice,
} from "./lib/bridge";
import { formatDurationOpt, formatFreshness } from "./lib/format";
import { InspectorView } from "./components/InspectorView";
import { PopoverView } from "./components/PopoverView";

type ViewMode = "popover" | "inspector";

export function App() {
  const [mode, setMode] = createSignal<ViewMode>("popover");
  const [store, setStore] = createStore<{ snapshot: DashboardSnapshot | null }>({
    snapshot: null,
  });
  const [errorMsg, setErrorMsg] = createSignal<string | null>(null);
  const [updateNotice, setUpdateNotice] = createSignal<UpdateNotice | null>(null);
  const [updateInstallState, setUpdateInstallState] = createSignal<UpdateInstallState>({
    installing: false,
    message: null,
  });
  const [nowUnix, setNowUnix] = createSignal<number>(Math.floor(Date.now() / 1000));

  const applySnapshot = (next: DashboardSnapshot, force = false) => {
    if (
      !force &&
      store.snapshot &&
      next.captured_at_unix_secs < store.snapshot.captured_at_unix_secs
    ) {
      return;
    }
    setStore("snapshot", reconcile(next));
    setErrorMsg(null);
    setNowUnix(isTauriRuntime() ? Math.floor(Date.now() / 1000) : next.captured_at_unix_secs);
  };

  const refresh = async (force = false) => {
    try {
      const next = await fetchDashboardSnapshot(force);
      applySnapshot(next, force);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setErrorMsg(msg);
    }
  };

  onMount(() => {
    let disposed = false;
    void refresh(false);
    void fetchUpdateNotice()
      .then((notice) => {
        if (!disposed) {
          setUpdateNotice(notice);
        }
      })
      .catch(() => {});
    void fetchUpdateInstallState()
      .then((state) => {
        if (!disposed) {
          setUpdateInstallState(state);
        }
      })
      .catch(() => {});
    let unlisten: (() => void) | undefined;
    let unlistenUpdate: (() => void) | undefined;
    let unlistenInstallState: (() => void) | undefined;
    void subscribeSnapshotUpdates((next) => {
      if (disposed) return;
      applySnapshot(next, false);
    })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlisten = fn;
        }
      })
      .catch((err) => {
        if (!disposed) {
          setErrorMsg(err instanceof Error ? err.message : String(err));
        }
      });

    void subscribeUpdateNotice((notice) => {
      if (!disposed) {
        setUpdateNotice(notice);
      }
    })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlistenUpdate = fn;
        }
      })
      .catch(() => {});

    void subscribeUpdateInstallState((state) => {
      if (!disposed) {
        setUpdateInstallState(state);
      }
    })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlistenInstallState = fn;
        }
      })
      .catch(() => {});

    const onFocus = () => {
      void refresh(false);
    };
    const freshnessInterval = window.setInterval(() => {
      if (isTauriRuntime()) {
        setNowUnix(Math.floor(Date.now() / 1000));
      }
    }, 15_000);

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "i" && !event.altKey && !event.ctrlKey && !event.metaKey) {
        event.preventDefault();
        setMode((m) => (m === "popover" ? "inspector" : "popover"));
      } else if (event.key === "Escape") {
        if (mode() === "inspector") {
          setMode("popover");
        } else {
          void hidePopoverWindow();
        }
      } else if (event.key === "r" && !event.altKey && !event.metaKey && !event.ctrlKey) {
        void refresh(true);
      }
    };

    window.addEventListener("focus", onFocus);
    window.addEventListener("keydown", onKeyDown);
    onCleanup(() => {
      disposed = true;
      window.clearInterval(freshnessInterval);
      window.removeEventListener("focus", onFocus);
      window.removeEventListener("keydown", onKeyDown);
      if (unlisten) {
        unlisten();
      }
      if (unlistenUpdate) {
        unlistenUpdate();
      }
      if (unlistenInstallState) {
        unlistenInstallState();
      }
    });
  });

  return (
    <div
      class="mx-auto flex min-h-[260px] w-full max-w-[376px] flex-col p-3.5 text-sm"
      style={{ "background-color": "var(--surface)", color: "var(--ink)" }}
    >
      <header
        class="flex items-center justify-between gap-2 border-b pb-2.5"
        style={{ "border-color": "var(--rule)" }}
      >
        <div class="flex min-w-0 items-baseline gap-2">
          <h1 class="shrink-0 text-sm font-semibold tracking-tight">pace</h1>
          <Show when={store.snapshot?.bottleneck}>
            {(bottleneck) => (
              <span
                class="tabular-nums truncate text-[11px] font-medium"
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
                {formatDurationOpt(bottleneck().resets_in_secs)}
              </span>
            )}
          </Show>
        </div>

        <div class="flex shrink-0 items-center gap-1.5">
          <Show when={store.snapshot}>
            {(snap) => (
              <span class="tabular-nums text-[10px]" style={{ color: "var(--muted)" }}>
                {formatFreshness(snap().captured_at_unix_secs, nowUnix())}
              </span>
            )}
          </Show>
          <button
            type="button"
            onClick={() => void refresh(true)}
            aria-label="Refresh quota telemetry"
            class="min-h-6 min-w-6 cursor-pointer rounded px-1.5 text-xs transition-colors"
            style={{ color: "var(--muted)" }}
          >
            ↻
          </button>
        </div>
      </header>

      <main class="mt-3 flex-1">
        <Show when={errorMsg()}>
          {(err) => (
            <div
              role="alert"
              class="mb-2 flex items-center justify-between gap-2 rounded border px-2.5 py-1.5 text-xs"
              style={{
                "border-color": "var(--warn)",
                color: "var(--warn)",
                "background-color": "var(--surface-subtle)",
              }}
            >
              <span class="truncate">Refresh error: {err()}</span>
              <button
                type="button"
                onClick={() => void refresh(true)}
                class="min-h-6 shrink-0 cursor-pointer rounded px-1.5 text-[11px] font-medium"
                style={{ color: "var(--ink)" }}
              >
                Retry
              </button>
            </div>
          )}
        </Show>

        <Show
          when={store.snapshot}
          fallback={
            <Show
              when={!errorMsg()}
              fallback={
                <p class="py-4 text-xs" style={{ color: "var(--muted)" }}>
                  Unable to load telemetry.
                </p>
              }
            >
              <p class="py-4 text-xs" style={{ color: "var(--muted)" }}>
                Loading telemetry…
              </p>
            </Show>
          }
        >
          {(data) => (
            <Show
              when={mode() === "popover"}
              fallback={
                <InspectorView
                  snapshot={data()}
                  updateNotice={updateNotice()}
                  updateInstallState={updateInstallState()}
                  onBackToPopover={() => setMode("popover")}
                />
              }
            >
              <PopoverView snapshot={data()} onOpenInspector={() => setMode("inspector")} />
            </Show>
          )}
        </Show>
      </main>
    </div>
  );
}

export default App;
