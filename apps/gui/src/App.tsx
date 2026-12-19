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
  subscribePopoverAutoHeight,
  subscribePopoverManualResize,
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

const POPOVER_AUTO_MAX_HEIGHT = 520;

function webConnectorStateChanged(
  prev: ReadonlyArray<WebConnectorStatus> | undefined,
  next: ReadonlyArray<WebConnectorStatus>,
): boolean {
  if (!prev) {
    return false;
  }
  if (prev.length !== next.length) {
    return true;
  }
  const prevByProvider = new Map(prev.map((item) => [item.provider, item]));
  return next.some((item) => {
    const before = prevByProvider.get(item.provider);
    if (!before || before.syncing !== item.syncing || before.state.kind !== item.state.kind) {
      return true;
    }
    if (item.state.kind === "connected" && before.state.kind === "connected") {
      return (
        before.state.last_sync_unix !== item.state.last_sync_unix ||
        before.state.note !== item.state.note
      );
    }
    if (item.state.kind === "needs_attention" && before.state.kind === "needs_attention") {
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
  let lastObservedViewportHeight =
    typeof window !== "undefined" ? Math.round(window.innerHeight) : 0;
  let userManualHeight: number | null = null;
  let manualResizeAuthoritative = false;
  let heuristicManualAt = 0;
  // Timer-free FIFO queue of distinct expected automatic viewport heights (latest occurrence
  // wins on repeats) so delayed, duplicate, or coalesced native resize events never misclassify
  // automatic sizing as manual, while settled or obsolete heights never swallow manual drags.
  const pendingAutoQueue: number[] = [];
  let autoResizeInFlight = false;
  let queuedAutoResize = false;
  let pendingResizeDuringInFlight: number | null = null;
  let sawMatchingResizeDuringInFlight = false;
  let disposed = false;

  const enqueuePendingAutoTarget = (height: number) => {
    const rounded = Math.round(height);
    if (rounded <= 0) {
      return;
    }
    for (let i = pendingAutoQueue.length - 1; i >= 0; i -= 1) {
      const existing = pendingAutoQueue[i];
      if (existing !== undefined && Math.abs(existing - rounded) <= 4) {
        pendingAutoQueue.splice(i, 1);
      }
    }
    pendingAutoQueue.push(rounded);
    if (pendingAutoQueue.length > 8) {
      pendingAutoQueue.shift();
    }
  };

  const removeLastPendingTarget = (height: number) => {
    const idx = pendingAutoQueue.lastIndexOf(height);
    if (idx >= 0) {
      pendingAutoQueue.splice(idx, 1);
    }
  };

  const consumeMatchingAutoTarget = (height: number): boolean => {
    for (let i = pendingAutoQueue.length - 1; i >= 0; i -= 1) {
      const expected = pendingAutoQueue[i];
      if (expected !== undefined && Math.abs(height - expected) <= 4) {
        pendingAutoQueue.splice(0, i + 1);
        return true;
      }
    }
    return false;
  };

  const markManualHeight = (height: number, authoritative: boolean) => {
    const rounded = Math.round(height);
    if (rounded < 120) {
      return;
    }
    userManualHeight = rounded;
    lastRequestedHeight = rounded;
    lastObservedViewportHeight = rounded;
    if (authoritative) {
      manualResizeAuthoritative = true;
    } else if (!manualResizeAuthoritative) {
      heuristicManualAt = performance.now();
    }
    queuedAutoResize = false;
    pendingAutoQueue.length = 0;
    pendingResizeDuringInFlight = null;
    sawMatchingResizeDuringInFlight = false;
  };

  const measureDesiredHeight = (shell: HTMLElement): number => {
    const shellStyle = window.getComputedStyle(shell);
    const shellPadY =
      (Number.parseFloat(shellStyle.paddingTop) || 0) +
      (Number.parseFloat(shellStyle.paddingBottom) || 0);
    const scrollers = Array.from(shell.querySelectorAll<HTMLElement>(".overflow-y-auto"));
    if (scrollers.length === 0) {
      let total = shellPadY;
      for (const child of Array.from(shell.children)) {
        if (!(child instanceof HTMLElement) || child.classList.contains("sr-only")) {
          continue;
        }
        const childStyle = window.getComputedStyle(child);
        const marginY =
          (Number.parseFloat(childStyle.marginTop) || 0) +
          (Number.parseFloat(childStyle.marginBottom) || 0);
        if (child.tagName === "MAIN") {
          let mainContent = 0;
          for (const mc of Array.from(child.children)) {
            if (mc instanceof HTMLElement) {
              mainContent += mc.getBoundingClientRect().height;
            }
          }
          total += mainContent + marginY;
        } else {
          total += child.getBoundingClientRect().height + marginY;
        }
      }
      return Math.min(POPOVER_AUTO_MAX_HEIGHT, Math.ceil(total));
    }
    let allocatedScrollerHeight = 0;
    let naturalScrollerHeight = 0;
    for (const scroller of scrollers) {
      allocatedScrollerHeight += scroller.clientHeight;
      const children = Array.from(scroller.children).filter(
        (el): el is HTMLElement => el instanceof HTMLElement,
      );
      if (children.length > 0) {
        const firstRect = children[0]?.getBoundingClientRect();
        const lastRect = children[children.length - 1]?.getBoundingClientRect();
        const style = window.getComputedStyle(scroller);
        const padTop = Number.parseFloat(style.paddingTop) || 0;
        const padBottom = Number.parseFloat(style.paddingBottom) || 0;
        if (firstRect && lastRect) {
          naturalScrollerHeight += Math.max(
            0,
            lastRect.bottom - firstRect.top + padTop + padBottom,
          );
          continue;
        }
      }
      naturalScrollerHeight += scroller.scrollHeight;
    }
    const chromeHeight = Math.max(0, shell.clientHeight - allocatedScrollerHeight);
    return Math.min(POPOVER_AUTO_MAX_HEIGHT, Math.ceil(chromeHeight + naturalScrollerHeight));
  };

  const flushQueuedAutoResize = () => {
    if (queuedAutoResize && !autoResizeInFlight && userManualHeight === null) {
      queuedAutoResize = false;
      scheduleResize();
    }
  };

  const scheduleResize = () => {
    if (disposed || !isTauriRuntime() || !shellRef) {
      return;
    }
    if (userManualHeight !== null) {
      return;
    }
    if (autoResizeInFlight) {
      queuedAutoResize = true;
      return;
    }
    if (resizeRaf !== undefined) {
      window.cancelAnimationFrame(resizeRaf);
    }
    resizeRaf = window.requestAnimationFrame(() => {
      resizeRaf = undefined;
      if (disposed || !shellRef || userManualHeight !== null) {
        return;
      }
      if (autoResizeInFlight) {
        queuedAutoResize = true;
        return;
      }
      const nextHeight = measureDesiredHeight(shellRef);
      if (nextHeight <= 0 || Math.abs(nextHeight - lastRequestedHeight) < 2) {
        return;
      }
      const heightBeforeResize = Math.round(window.innerHeight);
      const queueLenBefore = pendingAutoQueue.length;
      sawMatchingResizeDuringInFlight = false;
      pendingResizeDuringInFlight = null;
      queuedAutoResize = false;
      lastRequestedHeight = nextHeight;
      if (Math.abs(nextHeight - heightBeforeResize) > 1) {
        enqueuePendingAutoTarget(nextHeight);
      }
      const pushedNextTarget = pendingAutoQueue.length > queueLenBefore;
      autoResizeInFlight = true;
      let appliedHeight: number | null = null;
      void resizePopoverWindow(nextHeight)
        .then((applied) => {
          if (disposed || userManualHeight !== null) {
            return;
          }
          if (typeof applied === "number" && Number.isFinite(applied)) {
            appliedHeight = Math.round(applied);
            lastRequestedHeight = appliedHeight;
            if (appliedHeight !== nextHeight && pushedNextTarget) {
              removeLastPendingTarget(nextHeight);
            }
            const viewportH = Math.round(window.innerHeight);
            if (
              Math.abs(appliedHeight - heightBeforeResize) > 1 &&
              Math.abs(viewportH - appliedHeight) > 1
            ) {
              enqueuePendingAutoTarget(appliedHeight);
            }
          }
        })
        .catch(() => {})
        .finally(() => {
          autoResizeInFlight = false;
          if (disposed) {
            return;
          }
          if (userManualHeight !== null) {
            pendingResizeDuringInFlight = null;
            sawMatchingResizeDuringInFlight = false;
            return;
          }
          const finalTarget = appliedHeight ?? nextHeight;
          if (pendingResizeDuringInFlight !== null) {
            const observed = pendingResizeDuringInFlight;
            pendingResizeDuringInFlight = null;
            sawMatchingResizeDuringInFlight = false;
            if (Math.abs(observed - finalTarget) <= 4 || consumeMatchingAutoTarget(observed)) {
              consumeMatchingAutoTarget(observed);
              lastRequestedHeight = observed;
            } else if (observed >= 120) {
              markManualHeight(observed, false);
              return;
            }
          } else if (
            !sawMatchingResizeDuringInFlight &&
            pushedNextTarget &&
            Math.abs(finalTarget - heightBeforeResize) <= 1
          ) {
            removeLastPendingTarget(nextHeight);
          }
          sawMatchingResizeDuringInFlight = false;
          flushQueuedAutoResize();
        });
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
      if (clearMessage || webConnectorStateChanged(prev?.web_connectors, next.web_connectors)) {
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
    let unlistenPopoverAutoHeight: (() => void) | undefined;
    let unlistenPopoverManualResize: (() => void) | undefined;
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

    void subscribePopoverAutoHeight((appliedHeight) => {
      if (disposed) {
        return;
      }
      const rounded = Math.round(appliedHeight);
      if (rounded <= 0) {
        return;
      }
      if (
        !manualResizeAuthoritative &&
        userManualHeight !== null &&
        Math.abs(userManualHeight - rounded) <= 4 &&
        performance.now() - heuristicManualAt <= 1000
      ) {
        // Recover auto mode if native `window.resize` beat Tauri's IPC event on a Rust clamp.
        userManualHeight = null;
        lastRequestedHeight = rounded;
      } else if (userManualHeight === null) {
        lastRequestedHeight = rounded;
      }
      const viewportH = Math.round(window.innerHeight);
      if (autoResizeInFlight || Math.abs(viewportH - rounded) > 1) {
        enqueuePendingAutoTarget(rounded);
      }
    })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlistenPopoverAutoHeight = fn;
        }
      })
      .catch(() => {});

    void subscribePopoverManualResize((manualHeight) => {
      if (!disposed) {
        markManualHeight(manualHeight, true);
      }
    })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlistenPopoverManualResize = fn;
        }
      })
      .catch(() => {});

    const onFocus = () => {
      if (userManualHeight === null) {
        lastRequestedHeight = 0;
        scheduleResize();
      }
      void refresh(false, true);
    };
    const onWindowResize = () => {
      if (!isTauriRuntime()) {
        return;
      }
      const viewportH = Math.round(window.innerHeight);
      if (viewportH < 120) {
        return;
      }
      const prevObserved = lastObservedViewportHeight;
      lastObservedViewportHeight = viewportH;
      if (consumeMatchingAutoTarget(viewportH)) {
        if (userManualHeight === null) {
          lastRequestedHeight = viewportH;
        }
        if (autoResizeInFlight) {
          sawMatchingResizeDuringInFlight = true;
          pendingResizeDuringInFlight = null;
        } else {
          flushQueuedAutoResize();
        }
        return;
      }
      // Duplicate resize events reporting the already-settled height are never manual drags,
      // even when they arrive while another automatic resize request is still in flight.
      if (prevObserved >= 120 && Math.abs(viewportH - prevObserved) <= 1) {
        return;
      }
      if (autoResizeInFlight) {
        pendingResizeDuringInFlight = viewportH;
        return;
      }
      markManualHeight(viewportH, false);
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
    window.addEventListener("resize", onWindowResize);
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
      window.removeEventListener("resize", onWindowResize);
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
      if (unlistenPopoverAutoHeight) {
        unlistenPopoverAutoHeight();
      }
      if (unlistenPopoverManualResize) {
        unlistenPopoverManualResize();
      }
    });
  });

  return (
    <div
      ref={(el) => {
        shellRef = el;
      }}
      class={`pace-shell mx-auto flex w-full max-w-[376px] flex-col overflow-hidden p-3 text-sm ${
        isTauriRuntime() ? "h-screen min-h-0" : "h-screen max-h-[460px] min-h-[260px]"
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
                onInstallCli={handleInstallCli}
                onConnectWebProvider={handleConnectWebProvider}
                onRefreshWebProvider={handleRefreshWebProvider}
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
