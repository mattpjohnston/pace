import { createSignal, onCleanup, onMount, Show } from "solid-js";
import { createStore, reconcile } from "solid-js/store";
import type {
  DashboardSnapshot,
  ProviderId,
  SetupActionResult,
  SetupStatus,
  WebConnectorStatus,
} from "./generated";
import {
  type UpdateInstallState,
  type UpdateNotice,
  connectClaudeCode,
  connectWebProvider,
  consumePendingOpenSetup,
  disconnectWebProvider,
  fetchDashboardSnapshot,
  fetchSetupStatus,
  fetchUpdateInstallState,
  fetchUpdateNotice,
  hidePopoverWindow,
  installMacosCli,
  isTauriRuntime,
  refreshWebProvider,
  setLaunchAtLogin,
  subscribeOpenSetup,
  subscribeSetupUpdated,
  subscribeSnapshotUpdates,
  subscribeUpdateInstallState,
  subscribeUpdateNotice,
} from "./lib/bridge";
import { formatDurationOpt, formatFreshness } from "./lib/format";
import { InspectorView } from "./components/InspectorView";
import { PopoverView } from "./components/PopoverView";

type ViewMode = "popover" | "inspector";

function webConnectorStateChanged(
  prev: readonly WebConnectorStatus[] | undefined,
  next: readonly WebConnectorStatus[],
): boolean {
  if (!prev) {
    return false;
  }
  const prevByProvider = new Map(prev.map((item) => [item.provider, item]));
  if (prevByProvider.size !== next.length) {
    return true;
  }
  return next.some((item) => {
    const before = prevByProvider.get(item.provider);
    if (!before || before.syncing !== item.syncing || before.state.kind !== item.state.kind) {
      return true;
    }
    if (before.state.kind === "connected" && item.state.kind === "connected") {
      return (
        before.state.last_sync_unix !== item.state.last_sync_unix ||
        before.state.note !== item.state.note
      );
    }
    if (before.state.kind === "needs_attention" && item.state.kind === "needs_attention") {
      return before.state.reason !== item.state.reason;
    }
    return false;
  });
}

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
  const [setupStatus, setSetupStatus] = createSignal<SetupStatus | null>(null);
  const [setupBusy, setSetupBusy] = createSignal(false);
  const [setupMessage, setSetupMessage] = createSignal<string | null>(null);
  const [focusSetupNonce, setFocusSetupNonce] = createSignal(0);
  const [nowUnix, setNowUnix] = createSignal<number>(Math.floor(Date.now() / 1000));

  let setupRequestSeq = 0;
  let pendingSetupRefresh = false;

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

  const refreshSetup = async (clearMessage = false) => {
    if (setupBusy()) {
      return;
    }
    const seq = ++setupRequestSeq;
    try {
      const prev = setupStatus();
      const next = await fetchSetupStatus();
      if (seq !== setupRequestSeq || setupBusy()) {
        return;
      }
      setSetupStatus(next);
      if (
        clearMessage ||
        (next.claude_hook.kind === "configured" && prev?.claude_hook.kind !== "configured") ||
        webConnectorStateChanged(prev?.web_connectors, next.web_connectors)
      ) {
        setSetupMessage(null);
      }
    } catch {
      // Non-fatal: Inspector and Popover hide unavailable controls cleanly when null.
    }
  };

  const refreshSnapshotOnly = async (force = false) => {
    try {
      const next = await fetchDashboardSnapshot(force);
      applySnapshot(next, force);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setErrorMsg(msg);
    }
  };

  const refresh = async (force = false, clearSetupMessage = false) => {
    const setupPromise = refreshSetup(clearSetupMessage);
    const snapPromise = refreshSnapshotOnly(force);
    await Promise.all([snapPromise, setupPromise]);
  };

  const runSetupAction = async (action: () => Promise<SetupActionResult>) => {
    if (setupBusy()) {
      return;
    }
    const seq = ++setupRequestSeq;
    setSetupBusy(true);
    setSetupMessage(null);
    try {
      const outcome = await action();
      if (seq !== setupRequestSeq) {
        return;
      }
      setSetupStatus(outcome.status);
      setSetupMessage(outcome.message);
      if (outcome.ok) {
        void refreshSnapshotOnly(true);
      }
    } catch (err) {
      if (seq === setupRequestSeq) {
        const msg = err instanceof Error ? err.message : String(err);
        setSetupMessage(msg);
      }
    } finally {
      setSetupBusy(false);
      if (pendingSetupRefresh) {
        pendingSetupRefresh = false;
        void refreshSetup(false);
      }
    }
  };

  const handleToggleLaunchAtLogin = () => {
    const current = setupStatus();
    if (!current || !current.launch_at_login_supported) {
      return;
    }
    void runSetupAction(() => setLaunchAtLogin(!current.launch_at_login));
  };

  const handleConnectClaude = (force: boolean) => {
    void runSetupAction(() => connectClaudeCode(force));
  };

  const handleInstallCli = () => {
    void runSetupAction(() => installMacosCli());
  };

  const handleConnectWebProvider = (provider: ProviderId) => {
    void runSetupAction(() => connectWebProvider(provider));
  };

  const handleRefreshWebProvider = (provider: ProviderId) => {
    void runSetupAction(() => refreshWebProvider(provider));
  };

  const handleDisconnectWebProvider = (provider: ProviderId) => {
    void runSetupAction(() => disconnectWebProvider(provider));
  };

  onMount(() => {
    let disposed = false;
    void refresh(false, false);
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
    let unlistenOpenSetup: (() => void) | undefined;
    let unlistenSetupUpdated: (() => void) | undefined;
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

    void subscribeOpenSetup(() => {
      if (disposed) return;
      void consumePendingOpenSetup();
      setMode("inspector");
      setFocusSetupNonce((n) => n + 1);
      void refreshSetup(true);
    })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlistenOpenSetup = fn;
          void consumePendingOpenSetup().then((pending) => {
            if (!disposed && pending) {
              setMode("inspector");
              setFocusSetupNonce((n) => n + 1);
            }
          });
        }
      })
      .catch(() => {});

    void subscribeSetupUpdated(() => {
      if (disposed) return;
      if (setupBusy()) {
        pendingSetupRefresh = true;
        return;
      }
      void refreshSetup(false);
    })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlistenSetupUpdated = fn;
        }
      })
      .catch(() => {});

    const onFocus = () => {
      void refresh(false, true);
    };
    const freshnessInterval = window.setInterval(() => {
      if (isTauriRuntime()) {
        setNowUnix(Math.floor(Date.now() / 1000));
      }
    }, 15_000);

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "i" && !event.altKey && !event.ctrlKey && !event.metaKey) {
        event.preventDefault();
        setMode((m) => {
          if (m === "inspector") {
            setFocusSetupNonce(0);
            return "popover";
          }
          return "inspector";
        });
      } else if (event.key === "Escape") {
        if (mode() === "inspector") {
          setFocusSetupNonce(0);
          setMode("popover");
        } else {
          void hidePopoverWindow();
        }
      } else if (event.key === "r" && !event.altKey && !event.metaKey && !event.ctrlKey) {
        void refresh(true, false);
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
      if (unlistenOpenSetup) {
        unlistenOpenSetup();
      }
      if (unlistenSetupUpdated) {
        unlistenSetupUpdated();
      }
    });
  });

  return (
    <div
      class="mx-auto flex h-screen max-h-[460px] min-h-[260px] w-full max-w-[376px] flex-col overflow-hidden p-3.5 text-sm"
      style={{ "background-color": "var(--surface)", color: "var(--ink)" }}
    >
      <header
        class="flex shrink-0 items-center justify-between gap-2 border-b pb-2.5"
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
                {bottleneck().provider_short} {bottleneck().used_percent}%
                {bottleneck().resets_in_secs !== null
                  ? ` · ${formatDurationOpt(bottleneck().resets_in_secs)}`
                  : ""}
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
            onClick={() => void refresh(true, false)}
            aria-label="Refresh quota telemetry"
            class="min-h-6 min-w-6 cursor-pointer rounded px-1.5 text-xs transition-colors"
            style={{ color: "var(--muted)" }}
          >
            ↻
          </button>
        </div>
      </header>

      <main class="mt-3 flex min-h-0 flex-1 flex-col">
        <Show when={errorMsg()}>
          {(err) => (
            <div
              role="alert"
              class="mb-2 flex shrink-0 items-center justify-between gap-2 rounded border px-2.5 py-1.5 text-xs"
              style={{
                "border-color": "var(--warn)",
                color: "var(--warn)",
                "background-color": "var(--surface-subtle)",
              }}
            >
              <span class="truncate">Refresh error: {err()}</span>
              <button
                type="button"
                onClick={() => void refresh(true, false)}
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
                  setupStatus={setupStatus()}
                  setupBusy={setupBusy()}
                  setupMessage={setupMessage()}
                  focusSetupNonce={focusSetupNonce()}
                  onSetupFocused={() => setFocusSetupNonce(0)}
                  onToggleLaunchAtLogin={handleToggleLaunchAtLogin}
                  onConnectClaude={handleConnectClaude}
                  onInstallCli={handleInstallCli}
                  onConnectWebProvider={handleConnectWebProvider}
                  onRefreshWebProvider={handleRefreshWebProvider}
                  onDisconnectWebProvider={handleDisconnectWebProvider}
                  onBackToPopover={() => {
                    setFocusSetupNonce(0);
                    setMode("popover");
                  }}
                />
              }
            >
              <PopoverView
                snapshot={data()}
                setupStatus={setupStatus()}
                setupBusy={setupBusy()}
                setupMessage={setupMessage()}
                onToggleLaunchAtLogin={handleToggleLaunchAtLogin}
                onConnectClaude={handleConnectClaude}
                onInstallCli={handleInstallCli}
                onConnectWebProvider={handleConnectWebProvider}
                onOpenInspector={() => setMode("inspector")}
                onOpenSetup={() => {
                  setMode("inspector");
                  setFocusSetupNonce((n) => n + 1);
                }}
              />
            </Show>
          )}
        </Show>
      </main>
    </div>
  );
}

export default App;
