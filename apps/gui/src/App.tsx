import { createEffect, createSignal, onCleanup, onMount, Show } from "solid-js";
import { createStore, reconcile } from "solid-js/store";
import type {
  DashboardSnapshot,
  ProviderId,
  SetupActionResult,
  SetupStatus,
  WebConnectorStatus,
} from "./generated";
import {
  type MenuBarDisplay,
  type PlatformTheme,
  type ProbeStateSnapshot,
  type TrayFocus,
  type UiAppearance,
  type UpdateInstallState,
  type UpdateNotice,
  checkForUpdatesNow,
  connectClaudeCode,
  connectWebProvider,
  consumePendingOpenSetup,
  defaultPreviewUiAppearance,
  disconnectWebProvider,
  fetchDashboardSnapshot,
  fetchProbeInFlight,
  fetchSetupStatus,
  fetchUiAppearance,
  fetchUpdateInstallState,
  fetchUpdateNotice,
  hidePopoverWindow,
  installMacosCli,
  isTauriRuntime,
  refreshWebProvider,
  resizePopoverWindow,
  setLaunchAtLogin,
  setMenuBarDisplay,
  setPlatformTheme,
  setTrayFocus,
  subscribeOpenSetup,
  subscribeProbeState,
  subscribeSetupUpdated,
  subscribeSnapshotUpdates,
  subscribeUiAppearance,
  subscribeUpdateInstallState,
  subscribeUpdateNotice,
} from "./lib/bridge";
import { formatDurationOpt, formatFreshness } from "./lib/format";
import { type InspectorTab, InspectorView } from "./components/InspectorView";
import { PopoverView } from "./components/PopoverView";

type ViewMode = "popover" | "inspector";

const POPOVER_MAX_HEIGHT = 520;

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
  const [inspectorTab, setInspectorTab] = createSignal<InspectorTab>("details");
  const [store, setStore] = createStore<{ snapshot: DashboardSnapshot | null }>({
    snapshot: null,
  });
  const [errorMsg, setErrorMsg] = createSignal<string | null>(null);
  const [updateNotice, setUpdateNotice] = createSignal<UpdateNotice | null>(null);
  const [checkingUpdates, setCheckingUpdates] = createSignal(false);
  const [updateCheckMessage, setUpdateCheckMessage] = createSignal<string | null>(null);
  const [updateInstallState, setUpdateInstallState] = createSignal<UpdateInstallState>({
    installing: false,
    message: null,
  });
  const [setupStatus, setSetupStatus] = createSignal<SetupStatus | null>(null);
  const [setupBusy, setSetupBusy] = createSignal(false);
  const [setupMessage, setSetupMessage] = createSignal<string | null>(null);
  const [focusSetupNonce, setFocusSetupNonce] = createSignal(0);
  const [activeRequests, setActiveRequests] = createSignal(0);
  const [backendProbing, setBackendProbing] = createSignal(false);
  const [uiAppearance, setUiAppearance] = createSignal<UiAppearance>(defaultPreviewUiAppearance());
  const [nowUnix, setNowUnix] = createSignal<number>(Math.floor(Date.now() / 1000));
  const refreshing = () => activeRequests() > 0 || backendProbing();

  let setupRequestSeq = 0;
  let pendingSetupRefresh = false;
  let livePushGeneration = 0;
  let updateNoticePushGen = 0;
  let maxAppearanceRevision = -1;
  let shellRef: HTMLDivElement | undefined;
  let resizeRaf: number | undefined;
  let lastRequestedHeight = 0;
  let disposed = false;

  const measureDesiredHeight = (shell: HTMLElement): number => {
    const shellRect = shell.getBoundingClientRect();
    let extraOverflow = Math.max(0, shell.scrollHeight - shell.clientHeight);
    for (const scroller of shell.querySelectorAll<HTMLElement>(".overflow-y-auto")) {
      extraOverflow += Math.max(0, scroller.scrollHeight - scroller.clientHeight);
    }
    return Math.min(POPOVER_MAX_HEIGHT, Math.ceil(shellRect.height + extraOverflow));
  };

  const scheduleResize = () => {
    if (disposed || !isTauriRuntime() || !shellRef) {
      return;
    }
    if (resizeRaf !== undefined) {
      window.cancelAnimationFrame(resizeRaf);
    }
    resizeRaf = window.requestAnimationFrame(() => {
      resizeRaf = undefined;
      if (disposed || !shellRef) {
        return;
      }
      const nextHeight = measureDesiredHeight(shellRef);
      if (nextHeight <= 0 || Math.abs(nextHeight - lastRequestedHeight) < 2) {
        return;
      }
      lastRequestedHeight = nextHeight;
      void resizePopoverWindow(nextHeight);
    });
  };

  createEffect(() => {
    const appearance = uiAppearance();
    if (typeof document !== "undefined") {
      document.documentElement.dataset.theme = appearance.effective_theme;
      document.documentElement.dataset.vibrancy = appearance.vibrancy ? "true" : "false";
    }
    void store.snapshot;
    void mode();
    void inspectorTab();
    void setupStatus();
    void setupMessage();
    void errorMsg();
    void updateNotice();
    void updateInstallState();
    void updateCheckMessage();
    void refreshing();
    scheduleResize();
  });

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
    const seenPushGen = livePushGeneration;
    setActiveRequests((n) => n + 1);
    try {
      const next = await fetchDashboardSnapshot(force);
      if (!force && livePushGeneration > seenPushGen) {
        return;
      }
      applySnapshot(next, force);
    } catch (err) {
      if (!force && livePushGeneration > seenPushGen) {
        return;
      }
      const msg = err instanceof Error ? err.message : String(err);
      setErrorMsg(msg);
    } finally {
      setActiveRequests((n) => Math.max(0, n - 1));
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

  const handleConnectClaude = (force: boolean, chain = false) => {
    void runSetupAction(() => connectClaudeCode(force, chain));
  };

  const handleCheckUpdates = () => {
    if (checkingUpdates()) {
      return;
    }
    setCheckingUpdates(true);
    setUpdateCheckMessage(null);
    void checkForUpdatesNow()
      .then((msg) => {
        if (!disposed) {
          setUpdateCheckMessage(msg);
          const seenGen = updateNoticePushGen;
          void fetchUpdateNotice()
            .then((notice) => {
              if (!disposed && updateNoticePushGen === seenGen) {
                setUpdateNotice(notice);
              }
            })
            .catch(() => {});
        }
      })
      .catch((err) => {
        if (!disposed) {
          setUpdateCheckMessage(err instanceof Error ? err.message : String(err));
        }
      })
      .finally(() => {
        if (!disposed) {
          setCheckingUpdates(false);
        }
      });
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

  const applyAppearance = (next: UiAppearance) => {
    if (disposed || next.revision <= maxAppearanceRevision) {
      return;
    }
    maxAppearanceRevision = next.revision;
    setUiAppearance(next);
  };

  const handleSetMenuBarDisplay = (display: MenuBarDisplay) => {
    void setMenuBarDisplay(display)
      .then((next) => {
        applyAppearance(next);
      })
      .catch((err) => {
        if (!disposed) {
          setSetupMessage(err instanceof Error ? err.message : String(err));
        }
      });
  };

  const handleSetPlatformTheme = (theme: PlatformTheme) => {
    void setPlatformTheme(theme)
      .then((next) => {
        applyAppearance(next);
      })
      .catch((err) => {
        if (!disposed) {
          setSetupMessage(err instanceof Error ? err.message : String(err));
        }
      });
  };

  const handleSetTrayFocus = (focus: TrayFocus) => {
    void setTrayFocus(focus)
      .then((next) => {
        applyAppearance(next);
      })
      .catch((err) => {
        if (!disposed) {
          setSetupMessage(err instanceof Error ? err.message : String(err));
        }
      });
  };

  onMount(() => {
    disposed = false;
    maxAppearanceRevision = -1;
    updateNoticePushGen = 0;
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
    let unlistenProbeState: (() => void) | undefined;
    let unlistenUiAppearance: (() => void) | undefined;
    let maxProbeSeq = -1;
    const applyProbeState = (state: ProbeStateSnapshot) => {
      if (disposed || state.seq <= maxProbeSeq) {
        return;
      }
      maxProbeSeq = state.seq;
      setBackendProbing(state.probing);
    };
    // Subscribe to live snapshot pushes before running the initial fetch so fast updates aren't missed.
    void subscribeSnapshotUpdates((next) => {
      if (disposed) return;
      livePushGeneration += 1;
      applySnapshot(next, false);
    })
      .then((fn) => {
        if (disposed) {
          fn();
          return;
        }
        unlisten = fn;
        void refresh(false, false);
      })
      .catch((err) => {
        if (!disposed) {
          setErrorMsg(err instanceof Error ? err.message : String(err));
          void refresh(false, false);
        }
      });

    void subscribeUpdateNotice((notice) => {
      if (!disposed) {
        updateNoticePushGen += 1;
        setUpdateNotice(notice);
      }
    })
      .then((fn) => {
        if (disposed) {
          fn();
          return;
        }
        unlistenUpdate = fn;
        const seenGen = updateNoticePushGen;
        return fetchUpdateNotice().then((notice) => {
          if (!disposed && updateNoticePushGen === seenGen) {
            setUpdateNotice(notice);
          }
        });
      })
      .catch(() => {
        const seenGen = updateNoticePushGen;
        void fetchUpdateNotice()
          .then((notice) => {
            if (!disposed && updateNoticePushGen === seenGen) {
              setUpdateNotice(notice);
            }
          })
          .catch(() => {});
      });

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
      setInspectorTab("settings");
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
              setInspectorTab("settings");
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

    // Register appearance listener before querying initial state so live pushes win monotonically.
    void subscribeUiAppearance(applyAppearance)
      .then((fn) => {
        if (disposed) {
          fn();
          return;
        }
        unlistenUiAppearance = fn;
        return fetchUiAppearance().then(applyAppearance);
      })
      .catch(() => {
        void fetchUiAppearance()
          .then(applyAppearance)
          .catch(() => {});
      });

    // Register event listener before querying current state and ignore stale sequence numbers.
    void subscribeProbeState(applyProbeState)
      .then((fn) => {
        if (disposed) {
          fn();
          return;
        }
        unlistenProbeState = fn;
        return fetchProbeInFlight().then(applyProbeState);
      })
      .catch(() => {
        void fetchProbeInFlight()
          .then(applyProbeState)
          .catch(() => {});
      });

    const onFocus = () => {
      lastRequestedHeight = 0;
      scheduleResize();
      void refresh(false, true);
    };
    const freshnessInterval = window.setInterval(() => {
      if (isTauriRuntime()) {
        setNowUnix(Math.floor(Date.now() / 1000));
      }
    }, 15_000);

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "," && (event.metaKey || event.ctrlKey) && !event.altKey) {
        event.preventDefault();
        setInspectorTab("settings");
        setMode("inspector");
        setFocusSetupNonce((n) => n + 1);
      } else if (event.key.toLowerCase() === "r" && !event.altKey && !event.shiftKey) {
        if (event.metaKey || event.ctrlKey) {
          event.preventDefault();
        }
        void refresh(true, false);
      } else if (event.key === "i" && !event.altKey && !event.ctrlKey && !event.metaKey) {
        event.preventDefault();
        setMode((m) => {
          if (m === "inspector" && inspectorTab() === "details") {
            setFocusSetupNonce(0);
            return "popover";
          }
          setInspectorTab("details");
          return "inspector";
        });
      } else if (event.key === "Escape") {
        if (mode() === "inspector") {
          setFocusSetupNonce(0);
          setMode("popover");
        } else {
          void hidePopoverWindow();
        }
      }
    };

    let resizeObserver: ResizeObserver | undefined;
    let mutationObserver: MutationObserver | undefined;
    if (isTauriRuntime() && shellRef) {
      if (typeof ResizeObserver !== "undefined") {
        resizeObserver = new ResizeObserver(() => {
          scheduleResize();
        });
        resizeObserver.observe(shellRef);
      }
      if (typeof MutationObserver !== "undefined") {
        mutationObserver = new MutationObserver(() => {
          scheduleResize();
        });
        mutationObserver.observe(shellRef, {
          childList: true,
          subtree: true,
          attributes: true,
          attributeFilter: ["open", "class"],
        });
      }
      scheduleResize();
    }

    window.addEventListener("focus", onFocus);
    window.addEventListener("keydown", onKeyDown);
    onCleanup(() => {
      disposed = true;
      resizeObserver?.disconnect();
      mutationObserver?.disconnect();
      if (resizeRaf !== undefined) {
        window.cancelAnimationFrame(resizeRaf);
      }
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
      if (unlistenProbeState) {
        unlistenProbeState();
      }
      if (unlistenUiAppearance) {
        unlistenUiAppearance();
      }
    });
  });

  return (
    <div
      ref={(el) => {
        shellRef = el;
      }}
      class={`pace-shell mx-auto flex w-full max-w-[376px] flex-col overflow-hidden p-3 text-sm ${
        isTauriRuntime()
          ? "h-auto max-h-[min(100vh,520px)]"
          : "h-screen max-h-[460px] min-h-[260px]"
      }`}
    >
      <header
        class="flex shrink-0 items-center justify-between gap-2 border-b pb-2"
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
            style={{ color: refreshing() ? "var(--ink)" : "var(--muted)" }}
          >
            <span class={refreshing() ? "inline-block animate-spin" : "inline-block"}>↻</span>
          </button>
        </div>
      </header>

      <p
        role="status"
        aria-live="polite"
        aria-atomic="true"
        aria-label="Update check status"
        class="sr-only"
      >
        {updateCheckMessage() ?? ""}
      </p>
      <main class="mt-2 flex min-h-0 flex-1 flex-col">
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
                  activeTab={inspectorTab()}
                  onChangeTab={(next) => {
                    setFocusSetupNonce(0);
                    setInspectorTab(next);
                  }}
                  updateNotice={updateNotice()}
                  updateInstallState={updateInstallState()}
                  checkingUpdates={checkingUpdates()}
                  updateCheckMessage={updateCheckMessage()}
                  onCheckUpdates={handleCheckUpdates}
                  setupStatus={setupStatus()}
                  setupBusy={setupBusy()}
                  setupMessage={setupMessage()}
                  uiAppearance={uiAppearance()}
                  focusSetupNonce={focusSetupNonce()}
                  onSetupFocused={() => setFocusSetupNonce(0)}
                  onToggleLaunchAtLogin={handleToggleLaunchAtLogin}
                  onConnectClaude={handleConnectClaude}
                  onInstallCli={handleInstallCli}
                  onConnectWebProvider={handleConnectWebProvider}
                  onRefreshWebProvider={handleRefreshWebProvider}
                  onDisconnectWebProvider={handleDisconnectWebProvider}
                  onSetMenuBarDisplay={handleSetMenuBarDisplay}
                  onSetPlatformTheme={handleSetPlatformTheme}
                  onSetTrayFocus={handleSetTrayFocus}
                  onBackToPopover={() => {
                    setFocusSetupNonce(0);
                    setMode("popover");
                  }}
                />
              }
            >
              <PopoverView
                snapshot={data()}
                refreshing={refreshing()}
                setupStatus={setupStatus()}
                setupBusy={setupBusy()}
                setupMessage={setupMessage()}
                onToggleLaunchAtLogin={handleToggleLaunchAtLogin}
                onConnectClaude={handleConnectClaude}
                onInstallCli={handleInstallCli}
                onConnectWebProvider={handleConnectWebProvider}
                onOpenInspector={() => {
                  setInspectorTab("details");
                  setMode("inspector");
                }}
                onOpenSetup={() => {
                  setInspectorTab("settings");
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
