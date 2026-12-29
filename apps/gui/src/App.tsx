import {
  createEffect,
  createMemo,
  createSignal,
  createStore,
  onSettled,
  reconcile,
  Show,
  snapshot,
} from "solid-js";
import type {
  DashboardSnapshot,
  MenuBarLayoutRule,
  ProviderId,
  ProviderSnapshot,
  SetupActionResult,
  SetupStatus,
  SpendSnapshot,
  WebConnectorStatus,
} from "./generated";
import {
  type FocusWarningTarget,
  type ProbeStateSnapshot,
  type SettingsTab,
  type SpendWindowDays,
  type UiAppearance,
  type UiPreferencesPatch,
  type UpdateInstallState,
  type UpdateNotice,
  checkForUpdatesNow,
  closeSettingsWindow,
  connectWebProvider,
  defaultPreviewUiAppearance,
  disconnectWebProvider,
  fetchDashboardSnapshot,
  fetchProbeInFlight,
  fetchSetupStatus,
  fetchSpendSnapshot,
  fetchUiAppearance,
  fetchUpdateInstallState,
  fetchUpdateNotice,
  finishAppQuit,
  hidePopoverWindow,
  installMacosCli,
  isTauriRuntime,
  manualResizePopoverWindow,
  openSettingsWindow,
  refreshWebProvider,
  resizePopoverWindow,
  sanitizeSettingsTab,
  setLaunchAtLogin,
  startPopoverBottomResize,
  subscribeFocusWarning,
  subscribePopoverAutoHeight,
  subscribePopoverManualResize,
  subscribeProbeState,
  subscribeSettingsCloseRequested,
  subscribeSettingsQuitRequested,
  subscribeSettingsTab,
  subscribeSetupUpdated,
  subscribeSnapshotUpdates,
  subscribeSpendUpdates,
  subscribeUiAppearance,
  subscribeUpdateInstallState,
  subscribeUpdateNotice,
  takePendingSettingsTab,
  updateUiPreferences,
} from "./lib/bridge";
import {
  effectiveResetsInSecs,
  formatDurationOpt,
  formatFreshness,
  formatWindowLabel,
  providerInstanceKey,
  summarizeSnapshotHealth,
} from "./lib/format";
import { GearIcon, RefreshIcon } from "./components/Icons";
import { PopoverView } from "./components/PopoverView";
import { SettingsWindow } from "./components/SettingsWindow";

const POPOVER_AUTO_MAX_HEIGHT = 540;

function isSpendWindowDays(days: number): days is SpendWindowDays {
  return days === 7 || days === 30 || days === 90;
}

function readInitialWindowRoute(): { isSettingsWindow: boolean; initialTab: SettingsTab } {
  if (typeof window === "undefined") {
    return { isSettingsWindow: false, initialTab: "appearance" };
  }
  const params = new URLSearchParams(window.location.search);
  return {
    isSettingsWindow: params.get("window") === "settings",
    initialTab: sanitizeSettingsTab(params.get("tab")),
  };
}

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
      return (
        before.state.reason !== item.state.reason ||
        before.state.attention_kind !== item.state.attention_kind
      );
    }
    return false;
  });
}

type ProviderRow = ProviderSnapshot & { rowKey: string };
type DashboardRows = Omit<DashboardSnapshot, "providers"> & { providers: ProviderRow[] };

function assignProviderRowKeys(
  previous: ReadonlyArray<ProviderRow>,
  nextProviders: ReadonlyArray<ProviderSnapshot>,
  rememberedRowKeys: Map<string, string>,
  keyOwner: Map<string, string>,
  allocId: () => number,
  openRowKeys: ReadonlySet<string> = new Set(),
  drawerOpenedLabel: ReadonlyMap<string, string | null> = new Map(),
): ProviderRow[] {
  const usedKeys = new Set<string>();
  const usedPrevIndices = new Set<number>();
  const recordedInstKeys = new Set<string>();
  const assigned: Array<string | undefined> = Array.from({ length: nextProviders.length });
  const nextLabeledInstKeys = new Set<string>();
  for (const provider of nextProviders) {
    if (provider.account_label != null) {
      nextLabeledInstKeys.add(providerInstanceKey(provider));
    }
  }
  // Keep synthetic duplicate keys in a namespace disjoint from `${providerId}::${accountLabel}`.
  const allocSyntheticKey = (): string => {
    let key: string;
    do {
      key = `row#${allocId()}`;
    } while (usedKeys.has(key) || keyOwner.has(key));
    return key;
  };
  const canUseFor = (candidate: string, instKey: string, isLabeled: boolean): boolean => {
    if (usedKeys.has(candidate)) return false;
    const owner = keyOwner.get(candidate);
    if (!owner) return true;
    return isLabeled && owner === instKey;
  };
  const recordKey = (instKey: string, key: string, isLabeled: boolean) => {
    if (recordedInstKeys.has(instKey)) return;
    recordedInstKeys.add(instKey);
    if (isLabeled) {
      const prevRemembered = rememberedRowKeys.get(instKey);
      if (prevRemembered && prevRemembered !== key && keyOwner.get(prevRemembered) === instKey) {
        keyOwner.delete(prevRemembered);
      }
      keyOwner.set(key, instKey);
      rememberedRowKeys.set(instKey, key);
    } else if (!keyOwner.has(key)) {
      // Never overwrite null's remembered key with a key borrowed from a labeled account.
      rememberedRowKeys.set(instKey, key);
    }
  };

  // Pass 1a: preserve exact live matches for labeled accounts first so an unlabeled row holding
  // a transiently borrowed key can never evict its labeled owner.
  // Pass 1b: preserve exact live matches for unlabeled accounts unless the key's labeled owner
  // is present in this snapshot (except when the drawer was opened directly on the null row).
  for (const matchLabeled of [true, false]) {
    for (let i = 0; i < nextProviders.length; i += 1) {
      if (assigned[i] !== undefined) continue;
      const provider = nextProviders[i];
      if (!provider) continue;
      const isLabeled = provider.account_label != null;
      if (isLabeled !== matchLabeled) continue;
      const instKey = providerInstanceKey(provider);
      const prevIdx = previous.findIndex(
        (p, idx) =>
          !usedPrevIndices.has(idx) &&
          p.id === provider.id &&
          (p.account_label ?? null) === (provider.account_label ?? null) &&
          (isLabeled ||
            !nextLabeledInstKeys.has(keyOwner.get(p.rowKey) ?? "") ||
            (openRowKeys.has(p.rowKey) && drawerOpenedLabel.get(p.rowKey) === null)),
      );
      if (prevIdx >= 0) {
        const exactPrev = previous[prevIdx];
        if (exactPrev && !usedKeys.has(exactPrev.rowKey)) {
          usedPrevIndices.add(prevIdx);
          usedKeys.add(exactPrev.rowKey);
          assigned[i] = exactPrev.rowKey;
          recordKey(instKey, exactPrev.rowKey, isLabeled);
        }
      }
    }
  }

  // Pass 2: prefer each labeled account's remembered key over unowned null aliases, keep lone
  // null <-> label continuity intact, and prevent one labeled account from claiming another's key.
  for (let i = 0; i < nextProviders.length; i += 1) {
    if (assigned[i] !== undefined) continue;
    const provider = nextProviders[i];
    if (!provider) continue;
    const instKey = providerInstanceKey(provider);
    const isLabeled = provider.account_label != null;
    const remembered = rememberedRowKeys.get(instKey);
    const before = previous.filter((p) => p.id === provider.id);
    const after = nextProviders.filter((p) => p.id === provider.id);
    const lonePrev = before.length === 1 && after.length === 1 ? before[0] : undefined;
    const lonePrevOwner = lonePrev ? keyOwner.get(lonePrev.rowKey) : undefined;
    const loneAlias =
      lonePrev &&
      (lonePrev.account_label == null || provider.account_label == null) &&
      !usedKeys.has(lonePrev.rowKey) &&
      (isLabeled
        ? lonePrevOwner === undefined || lonePrevOwner === instKey
        : !(
            remembered !== undefined &&
            canUseFor(remembered, instKey, false) &&
            openRowKeys.has(remembered)
          ))
        ? lonePrev.rowKey
        : undefined;

    const preferLoneAliasForOpenDrawer =
      loneAlias !== undefined &&
      openRowKeys.has(loneAlias) &&
      !(isLabeled && remembered !== undefined && openRowKeys.has(remembered));

    let key: string;
    if (preferLoneAliasForOpenDrawer) {
      key = loneAlias;
    } else if (isLabeled && remembered && canUseFor(remembered, instKey, true)) {
      key = remembered;
    } else if (loneAlias) {
      key = loneAlias;
    } else if (!isLabeled && remembered && canUseFor(remembered, instKey, false)) {
      key = remembered;
    } else if (canUseFor(instKey, instKey, isLabeled)) {
      key = instKey;
    } else {
      key = allocSyntheticKey();
    }

    usedKeys.add(key);
    assigned[i] = key;
    recordKey(instKey, key, isLabeled);
  }

  // After labeled accounts release any old keys in Pass 2, let unlabeled rows remember
  // their retained now-unowned key so a subsequent [Personal] -> [null, Personal] keeps it.
  const recordedUnlabeledPost = new Set<string>();
  for (let i = 0; i < nextProviders.length; i += 1) {
    const provider = nextProviders[i];
    const key = assigned[i];
    if (!provider || provider.account_label != null || !key) continue;
    const instKey = providerInstanceKey(provider);
    if (recordedUnlabeledPost.has(instKey)) continue;
    recordedUnlabeledPost.add(instKey);
    if (!keyOwner.has(key)) {
      rememberedRowKeys.set(instKey, key);
    }
  }

  return nextProviders.map((provider, i) => ({
    ...provider,
    rowKey: assigned[i] ?? allocSyntheticKey(),
  }));
}

function App() {
  const initialRoute = readInitialWindowRoute();
  const isDedicatedSettingsWindow = initialRoute.isSettingsWindow;
  const [inlineSettingsOpen, setInlineSettingsOpen] = createSignal(false);
  const [settingsTab, setSettingsTab] = createSignal<SettingsTab>(initialRoute.initialTab);
  const [externalSettingsNavNonce, setExternalSettingsNavNonce] = createSignal(0);
  let nextRowId = 0;
  const rememberedRowKeys = new Map<string, string>();
  const rowKeyOwners = new Map<string, string>();
  let expandedRowKeys: ReadonlySet<string> = new Set();
  const drawerOpenedLabel = new Map<string, string | null>();
  let currentRowLabels = new Map<string, string | null>();
  const [store, setStore] = createStore<{ snapshot: DashboardRows | null }>({
    snapshot: null,
  });
  const [errorMsg, setErrorMsg] = createSignal<string | null>(null);
  const [settingsOpenError, setSettingsOpenError] = createSignal<{
    tab: SettingsTab;
    message: string;
  } | null>(null);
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
  const [spendSnapshot, setSpendSnapshot] = createSignal<SpendSnapshot | null>(null);
  const [spendWindowDays, setSpendWindowDays] = createSignal<SpendWindowDays | undefined>(
    undefined,
  );
  const [spendRefreshing, setSpendRefreshing] = createSignal(false);
  const [spendError, setSpendError] = createSignal<string | null>(null);
  const [prefErrorMessage, setPrefErrorMessage] = createSignal<string | null>(null);
  const [activeRequests, setActiveRequests] = createSignal(0);
  const [backendProbing, setBackendProbing] = createSignal(false);
  const [uiAppearance, setUiAppearance] = createSignal<UiAppearance>(defaultPreviewUiAppearance());
  const [systemDark, setSystemDark] = createSignal<boolean>(
    typeof window !== "undefined" && typeof window.matchMedia === "function"
      ? window.matchMedia("(prefers-color-scheme: dark)").matches
      : false,
  );
  const [reducedMotion, setReducedMotion] = createSignal<boolean>(
    typeof window !== "undefined" && typeof window.matchMedia === "function"
      ? window.matchMedia("(prefers-reduced-motion: reduce)").matches
      : false,
  );
  const [nowUnix, setNowUnix] = createSignal<number>(Math.floor(Date.now() / 1000));
  const [focusTarget, setFocusTarget] = createSignal<FocusWarningTarget | null>(null);
  const [focusNonce, setFocusNonce] = createSignal(0);
  const triggerFocusWarning = (target: FocusWarningTarget) => {
    setFocusTarget(target);
    setFocusNonce((n) => n + 1);
  };
  const refreshing = () => activeRequests() > 0 || backendProbing();
  const showingSettings = () => isDedicatedSettingsWindow || inlineSettingsOpen();
  const snapshotHealth = createMemo(() => summarizeSnapshotHealth(store.snapshot, nowUnix()));
  const headerDotColor = () => {
    switch (snapshotHealth().kind) {
      case "exhausted":
        return "var(--crit-fill)";
      case "warning":
        return "var(--warn-fill)";
      case "healthy":
        return "var(--ok-dot)";
      case "neutral":
        return "var(--muted-soft)";
    }
  };

  let setupRequestSeq = 0;
  let setupBusyRef = false;
  let latestSetupStatus: SetupStatus | null = null;
  let checkingUpdatesRef = false;
  let lastAppliedCapturedAt: number | null = null;
  let pendingSetupRefresh = false;
  let livePushGeneration = 0;
  let spendPushGen = 0;
  let spendRequestSeq = 0;
  let currentSpendWindowDays: SpendWindowDays | null = null;
  let spendSubscribed = false;
  let spendSubscribeInFlight = false;
  let retrySpendSubscribe: (() => void) | null = null;
  let updateNoticePushGen = 0;
  let updateInstallPushGen = 0;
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
  let dragCleanup: (() => void) | undefined;
  let disposed = false;

  const beginManualHandleDrag = (event: PointerEvent) => {
    if (event.button !== 0 || isDedicatedSettingsWindow) {
      return;
    }
    event.preventDefault();
    dragCleanup?.();
    const target = event.currentTarget instanceof HTMLElement ? event.currentTarget : null;
    const pointerId = event.pointerId;
    const startScreenY = event.screenY;
    const startHeight = Math.round(window.innerHeight);
    let active = true;
    let fallbackEnabled = false;
    let dragRaf: number | undefined;
    let pendingTargetHeight: number | null = null;
    let lastFlushedHeight: number | null = null;

    const computeDraggedHeight = (screenY: number) =>
      Math.max(220, Math.min(860, Math.round(startHeight + (screenY - startScreenY))));

    const flushDragResize = () => {
      dragRaf = undefined;
      if (!active || disposed || pendingTargetHeight === null) {
        return;
      }
      const nextH = pendingTargetHeight;
      pendingTargetHeight = null;
      if (nextH === lastFlushedHeight) {
        return;
      }
      lastFlushedHeight = nextH;
      markManualHeight(nextH, true);
      void manualResizePopoverWindow(nextH);
    };

    const onMove = (ev: PointerEvent) => {
      if (!active || !fallbackEnabled || ev.pointerId !== pointerId) {
        return;
      }
      pendingTargetHeight = computeDraggedHeight(ev.screenY);
      if (dragRaf === undefined) {
        dragRaf = window.requestAnimationFrame(flushDragResize);
      }
    };

    const enableManualDragFallback = () => {
      fallbackEnabled = true;
      if (target && typeof target.setPointerCapture === "function") {
        try {
          target.setPointerCapture(pointerId);
        } catch {
          // Synthetic test events without active pointer id ignore capture cleanly.
        }
      }
    };

    const stop = (flushFinal: boolean) => {
      if (dragRaf !== undefined) {
        window.cancelAnimationFrame(dragRaf);
        dragRaf = undefined;
      }
      if (flushFinal && active && !disposed && fallbackEnabled && pendingTargetHeight !== null) {
        flushDragResize();
      }
      active = false;
      pendingTargetHeight = null;
      if (target && typeof target.releasePointerCapture === "function") {
        try {
          if (target.hasPointerCapture?.(pointerId)) {
            target.releasePointerCapture(pointerId);
          }
        } catch {
          // Ignore already-released or synthetic pointer ids.
        }
      }
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onPointerUp);
      window.removeEventListener("pointercancel", onPointerCancel);
      dragCleanup = undefined;
    };

    const onPointerUp = (ev: PointerEvent) => {
      if (ev.pointerId !== pointerId) {
        return;
      }
      if (
        active &&
        fallbackEnabled &&
        (pendingTargetHeight !== null || lastFlushedHeight !== null || ev.screenY !== startScreenY)
      ) {
        pendingTargetHeight = computeDraggedHeight(ev.screenY);
      }
      stop(true);
    };

    const onPointerCancel = (ev: PointerEvent) => {
      if (ev.pointerId !== pointerId) {
        return;
      }
      stop(false);
    };

    dragCleanup = () => stop(false);
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onPointerUp);
    window.addEventListener("pointercancel", onPointerCancel);

    const hostPlatform = uiAppearance().host_platform;
    if (hostPlatform === "macos") {
      // Tauri Runtime Wry 2.13.0 discards Tao's NotSupported error on macOS, so
      // `startResizeDragging("South")` resolves as a no-op; activate manual drag directly.
      enableManualDragFallback();
      return;
    }

    void startPopoverBottomResize(hostPlatform).then((nativeStarted) => {
      if (!active || disposed) {
        return;
      }
      if (nativeStarted) {
        stop(false);
        return;
      }
      enableManualDragFallback();
    });
  };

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
    if (resizeRaf !== undefined) {
      window.cancelAnimationFrame(resizeRaf);
      resizeRaf = undefined;
    }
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
    if (
      !isDedicatedSettingsWindow &&
      queuedAutoResize &&
      !autoResizeInFlight &&
      userManualHeight === null
    ) {
      queuedAutoResize = false;
      scheduleResize();
    }
  };

  const scheduleResize = () => {
    if (isDedicatedSettingsWindow || disposed || !isTauriRuntime() || !shellRef) {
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
      if (isDedicatedSettingsWindow || disposed || !shellRef || userManualHeight !== null) {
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
            const observedAppliedDuringInFlight =
              (pendingResizeDuringInFlight !== null &&
                Math.abs(pendingResizeDuringInFlight - appliedHeight) <= 1) ||
              (sawMatchingResizeDuringInFlight &&
                Math.abs(lastObservedViewportHeight - appliedHeight) <= 1);
            if (
              Math.abs(appliedHeight - heightBeforeResize) > 1 &&
              !observedAppliedDuringInFlight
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

  createEffect(
    () => {
      const appearance = uiAppearance();
      const dark =
        appearance.color_scheme === "dark" || (appearance.color_scheme === "auto" && systemDark());
      const speedMs = reducedMotion() ? 0 : 155;

      if (!isDedicatedSettingsWindow) {
        void store.snapshot;
        void store.snapshot?.captured_at_unix_secs;
        void spendSnapshot();
        void inlineSettingsOpen();
        void settingsTab();
        void setupStatus();
        void setupMessage();
        void errorMsg();
        void settingsOpenError();
        void updateNotice();
        void updateInstallState();
        void updateCheckMessage();
        void refreshing();
      }

      return { appearance, dark, speedMs };
    },
    ({ appearance, dark, speedMs }) => {
      if (typeof document !== "undefined") {
        const root = document.documentElement;
        root.dataset.window = isDedicatedSettingsWindow ? "settings" : "popover";
        root.dataset.theme = appearance.effective_theme;
        root.dataset.scheme = dark ? "dark" : "light";
        root.dataset.palette = appearance.palette;
        root.dataset.density = appearance.density;
        root.style.setProperty("--speed", `${speedMs}ms`);
      }

      if (!isDedicatedSettingsWindow) {
        scheduleResize();
      }
    },
  );

  const applySnapshot = (next: DashboardSnapshot, force = false) => {
    const prevCapturedAt = lastAppliedCapturedAt ?? store.snapshot?.captured_at_unix_secs ?? null;
    if (!force && prevCapturedAt !== null && next.captured_at_unix_secs < prevCapturedAt) {
      return;
    }
    lastAppliedCapturedAt = next.captured_at_unix_secs;
    const previous = store.snapshot?.providers ?? [];
    const dashboard = structuredClone(snapshot(next));
    const providers = assignProviderRowKeys(
      previous,
      dashboard.providers,
      rememberedRowKeys,
      rowKeyOwners,
      () => ++nextRowId,
      expandedRowKeys,
      drawerOpenedLabel,
    );
    currentRowLabels = new Map(providers.map((p) => [p.rowKey, p.account_label ?? null]));
    setStore(reconcile({ snapshot: { ...dashboard, providers } }, "rowKey"));
    setErrorMsg(null);
    setNowUnix(isTauriRuntime() ? Math.floor(Date.now() / 1000) : next.captured_at_unix_secs);
  };

  const refreshSetup = async (clearMessage = false) => {
    if (setupBusyRef) {
      return;
    }
    const seq = ++setupRequestSeq;
    try {
      const prev = latestSetupStatus;
      const next = await fetchSetupStatus();
      if (seq !== setupRequestSeq || setupBusyRef) {
        return;
      }
      latestSetupStatus = next;
      setSetupStatus(next);
      if (clearMessage || webConnectorStateChanged(prev?.web_connectors, next.web_connectors)) {
        setSetupMessage(null);
      }
    } catch {
      // Non-fatal: Settings and Popover hide unavailable controls cleanly when null.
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

  const refreshSpend = async (
    force = false,
    waitForFresh = false,
    windowDaysOverride?: SpendWindowDays,
  ) => {
    if (windowDaysOverride !== undefined) {
      currentSpendWindowDays = windowDaysOverride;
      setSpendWindowDays(windowDaysOverride);
    }
    const targetDays = currentSpendWindowDays;
    const effectiveWaitForFresh = waitForFresh || windowDaysOverride !== undefined;
    const seenGen = spendPushGen;
    const seq = ++spendRequestSeq;
    setSpendRefreshing(true);
    try {
      const next =
        windowDaysOverride !== undefined || targetDays !== null
          ? await fetchSpendSnapshot(force, effectiveWaitForFresh, targetDays ?? undefined)
          : await fetchSpendSnapshot(force, effectiveWaitForFresh);
      if (
        !disposed &&
        seq === spendRequestSeq &&
        spendPushGen === seenGen &&
        currentSpendWindowDays === targetDays &&
        (targetDays === null || next.window_days === targetDays)
      ) {
        setSpendSnapshot(next);
        setSpendError(null);
        if (
          showingSettings() &&
          currentSpendWindowDays === null &&
          isSpendWindowDays(next.window_days)
        ) {
          currentSpendWindowDays = next.window_days;
          setSpendWindowDays(next.window_days);
        }
      } else if (!disposed && seq === spendRequestSeq) {
        setSpendError(null);
      }
    } catch (err) {
      if (!disposed && seq === spendRequestSeq) {
        setSpendError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (!disposed && seq === spendRequestSeq) {
        setSpendRefreshing(false);
      }
    }
  };

  const refresh = async (force = false, clearSetupMessage = false) => {
    if (!spendSubscribed && !spendSubscribeInFlight) {
      retrySpendSubscribe?.();
    }
    const setupPromise = refreshSetup(clearSetupMessage);
    const snapPromise = refreshSnapshotOnly(force);
    const spendPromise =
      force || (!spendSubscribed && !spendSubscribeInFlight)
        ? refreshSpend(false, !spendSubscribed)
        : Promise.resolve();
    await Promise.all([snapPromise, setupPromise, spendPromise]);
  };

  const runSetupAction = async (action: () => Promise<SetupActionResult>) => {
    if (setupBusyRef) {
      return;
    }
    const seq = ++setupRequestSeq;
    setupBusyRef = true;
    setSetupBusy(true);
    setSetupMessage(null);
    try {
      const outcome = await action();
      if (seq !== setupRequestSeq) {
        return;
      }
      latestSetupStatus = outcome.status;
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
      setupBusyRef = false;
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
    if (checkingUpdatesRef) {
      return;
    }
    checkingUpdatesRef = true;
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
        checkingUpdatesRef = false;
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

  const prefKeySeq = new Map<string, number>();
  const prefKeyErrors = new Map<string, string>();
  let prefSaveCounter = 0;

  const syncPrefErrorBanner = () => {
    const first = prefKeyErrors.values().next();
    setPrefErrorMessage(first.done ? null : first.value);
  };

  const handleDismissPrefError = () => {
    prefKeyErrors.clear();
    setPrefErrorMessage(null);
  };

  const handleUpdatePreferences = (patch: UiPreferencesPatch): Promise<boolean> => {
    const rawKeys = Object.keys(patch);
    const trackedKeys = rawKeys.length > 0 ? rawKeys : ["__all__"];
    const seq = ++prefSaveCounter;
    for (const key of trackedKeys) {
      prefKeySeq.set(key, seq);
      prefKeyErrors.delete(key);
    }
    if (!disposed) {
      syncPrefErrorBanner();
    }
    return updateUiPreferences(patch)
      .then((next) => {
        applyAppearance(next);
        if (!disposed) {
          for (const key of trackedKeys) {
            if (prefKeySeq.get(key) === seq) {
              prefKeyErrors.delete(key);
            }
          }
          syncPrefErrorBanner();
        }
        return true;
      })
      .catch((err) => {
        if (!disposed) {
          const message = err instanceof Error ? err.message : String(err);
          for (const key of trackedKeys) {
            if (prefKeySeq.get(key) === seq) {
              prefKeyErrors.set(key, message);
            }
          }
          syncPrefErrorBanner();
        }
        return false;
      });
  };

  // Every menu bar rule edit goes through this one queue. The native side replaces the whole list
  // on each save and may apply overlapping saves out of order, so saves run one at a time and each
  // edit builds on the newest list. It lives here so it outlasts the Settings view that fed it.
  const [unsavedMenuBarRules, setUnsavedMenuBarRules] = createSignal<
    readonly MenuBarLayoutRule[] | null
  >(null);
  const effectiveUiAppearance = createMemo((): UiAppearance => {
    const unsaved = unsavedMenuBarRules();
    return unsaved ? { ...uiAppearance(), menu_bar_rules: [...unsaved] } : uiAppearance();
  });
  let queuedMenuBarRules: readonly MenuBarLayoutRule[] | null = null;
  let menuBarRulesDrainPromise: Promise<boolean> | null = null;
  let settingsClosePending = false;
  let appQuitPending = false;

  /** Resolves to whether the newest list was saved. */
  const drainMenuBarRules = async (): Promise<boolean> => {
    let lastOk = true;
    let sent: readonly MenuBarLayoutRule[] | null = null;
    try {
      while (queuedMenuBarRules !== null && queuedMenuBarRules !== sent) {
        sent = queuedMenuBarRules;
        lastOk = await handleUpdatePreferences({ menu_bar_rules: [...sent] });
      }
    } finally {
      // Saved, or failed with the error banner up: either way the stored rules are the truth again.
      menuBarRulesDrainPromise = null;
      queuedMenuBarRules = null;
      setUnsavedMenuBarRules(null);
    }
    return lastOk;
  };

  const handleEditMenuBarRules = (
    edit: (rules: readonly MenuBarLayoutRule[]) => readonly MenuBarLayoutRule[],
  ) => {
    // Signal writes are batched, so back-to-back edits read the queue rather than the signal.
    queuedMenuBarRules = edit(queuedMenuBarRules ?? uiAppearance().menu_bar_rules);
    setUnsavedMenuBarRules(queuedMenuBarRules);
    menuBarRulesDrainPromise ??= drainMenuBarRules();
  };

  const closeSettingsAfterDrain = async () => {
    settingsClosePending = true;
    let lastOk = true;
    try {
      while (menuBarRulesDrainPromise !== null) {
        lastOk = await menuBarRulesDrainPromise;
      }
    } finally {
      settingsClosePending = false;
    }
    // After a failed save the window stays open so the error is seen; closing again then works.
    if (!disposed && lastOk) {
      await closeSettingsWindow();
    }
  };

  /** Closing destroys the window and anything still queued in it, so queued rule edits go first. */
  const requestCloseSettingsWindow = () => {
    if (menuBarRulesDrainPromise === null) {
      void closeSettingsWindow();
    } else if (!settingsClosePending) {
      void closeSettingsAfterDrain();
    }
  };

  const quitAppAfterDrain = async () => {
    appQuitPending = true;
    try {
      while (menuBarRulesDrainPromise !== null) {
        await menuBarRulesDrainPromise;
      }
    } finally {
      appQuitPending = false;
    }
    // Explicit Quit always completes after attempting to flush queued rule edits.
    if (!disposed) {
      await finishAppQuit();
    }
  };

  const requestAppQuit = () => {
    if (menuBarRulesDrainPromise === null) {
      void finishAppQuit();
    } else if (!appQuitPending) {
      void quitAppAfterDrain();
    }
  };

  let settingsTabGen = 0;

  const selectSettingsTab = (tab: SettingsTab) => {
    settingsTabGen += 1;
    setSettingsTab(tab);
  };

  const handleOpenSettings = (tab?: SettingsTab) => {
    const target = tab ?? "appearance";
    selectSettingsTab(target);
    setExternalSettingsNavNonce((n) => n + 1);
    setSettingsOpenError(null);
    if (isTauriRuntime()) {
      void openSettingsWindow(target).catch((err) => {
        if (!disposed) {
          setSettingsOpenError({
            tab: target,
            message: err instanceof Error ? err.message : String(err),
          });
        }
      });
    } else {
      setInlineSettingsOpen(true);
    }
  };

  onSettled(() => {
    disposed = false;
    maxAppearanceRevision = -1;
    updateNoticePushGen = 0;
    updateInstallPushGen = 0;

    const darkQuery =
      typeof window.matchMedia === "function"
        ? window.matchMedia("(prefers-color-scheme: dark)")
        : null;
    const motionQuery =
      typeof window.matchMedia === "function"
        ? window.matchMedia("(prefers-reduced-motion: reduce)")
        : null;
    const onDarkChange = (e: MediaQueryListEvent) => {
      setSystemDark(e.matches);
      if (!isTauriRuntime()) {
        setUiAppearance((prev) =>
          prev.host_platform === "macos"
            ? prev
            : { ...prev, tray_color_mode: e.matches ? "light_bar" : "dark_bar" },
        );
      }
    };
    const onMotionChange = (e: MediaQueryListEvent) => setReducedMotion(e.matches);
    darkQuery?.addEventListener?.("change", onDarkChange);
    motionQuery?.addEventListener?.("change", onMotionChange);

    let unlisten: (() => void) | undefined;
    let unlistenSpend: (() => void) | undefined;
    let unlistenUpdate: (() => void) | undefined;
    let unlistenInstallState: (() => void) | undefined;
    let unlistenSettingsTab: (() => void) | undefined;
    let unlistenSettingsClose: (() => void) | undefined;
    let unlistenSettingsQuit: (() => void) | undefined;
    let unlistenSetupUpdated: (() => void) | undefined;
    let unlistenProbeState: (() => void) | undefined;
    let unlistenFocusWarning: (() => void) | undefined;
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

    const ensureSpendSubscription = () => {
      if (disposed || spendSubscribed || spendSubscribeInFlight) {
        return;
      }
      spendSubscribeInFlight = true;
      void subscribeSpendUpdates((next) => {
        if (disposed) {
          return;
        }
        if (
          showingSettings() &&
          currentSpendWindowDays !== null &&
          next.window_days !== currentSpendWindowDays
        ) {
          return;
        }
        spendPushGen += 1;
        setSpendSnapshot(next);
        setSpendError(null);
        if (
          showingSettings() &&
          currentSpendWindowDays === null &&
          isSpendWindowDays(next.window_days)
        ) {
          currentSpendWindowDays = next.window_days;
          setSpendWindowDays(next.window_days);
        } else if (
          !showingSettings() &&
          currentSpendWindowDays !== null &&
          isSpendWindowDays(next.window_days)
        ) {
          currentSpendWindowDays = next.window_days;
          setSpendWindowDays(next.window_days);
        }
      })
        .then((fn) => {
          spendSubscribeInFlight = false;
          if (disposed) {
            fn();
            return;
          }
          spendSubscribed = true;
          unlistenSpend = fn;
          void refreshSpend(false);
        })
        .catch(() => {
          spendSubscribeInFlight = false;
          spendSubscribed = false;
          if (!disposed) {
            void refreshSpend(false, true);
          }
        });
    };
    retrySpendSubscribe = ensureSpendSubscription;
    ensureSpendSubscription();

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
        updateInstallPushGen += 1;
        setUpdateInstallState(state);
      }
    })
      .then((fn) => {
        if (disposed) {
          fn();
          return;
        }
        unlistenInstallState = fn;
        const seenGen = updateInstallPushGen;
        return fetchUpdateInstallState().then((state) => {
          if (!disposed && updateInstallPushGen === seenGen) {
            setUpdateInstallState(state);
          }
        });
      })
      .catch(() => {
        const seenGen = updateInstallPushGen;
        void fetchUpdateInstallState()
          .then((state) => {
            if (!disposed && updateInstallPushGen === seenGen) {
              setUpdateInstallState(state);
            }
          })
          .catch(() => {});
      });

    if (isDedicatedSettingsWindow) {
      const seenTabGen = settingsTabGen;
      void subscribeSettingsTab((tab) => {
        if (!disposed) {
          selectSettingsTab(tab);
          setExternalSettingsNavNonce((n) => n + 1);
          void refreshSetup(true);
        }
      })
        .then((fn) => {
          if (disposed) {
            fn();
          } else {
            unlistenSettingsTab = fn;
            void takePendingSettingsTab()
              .then((pending) => {
                if (!disposed && pending && settingsTabGen === seenTabGen) {
                  selectSettingsTab(pending);
                  setExternalSettingsNavNonce((n) => n + 1);
                }
              })
              .catch(() => {});
          }
        })
        .catch(() => {});

      void subscribeSettingsCloseRequested(() => {
        if (!disposed) {
          requestCloseSettingsWindow();
        }
      })
        .then((fn) => {
          if (disposed) {
            fn();
          } else {
            unlistenSettingsClose = fn;
          }
        })
        .catch(() => {});

      void subscribeSettingsQuitRequested(() => {
        if (!disposed) {
          requestAppQuit();
        }
      })
        .then((fn) => {
          if (disposed) {
            fn();
          } else {
            unlistenSettingsQuit = fn;
          }
        })
        .catch(() => {});
    }

    void subscribeSetupUpdated(() => {
      if (disposed) return;
      if (setupBusyRef) {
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

    if (!isDedicatedSettingsWindow) {
      void subscribeFocusWarning((target) => {
        if (!disposed) {
          setInlineSettingsOpen(false);
          triggerFocusWarning(target);
        }
      })
        .then((fn) => {
          if (disposed) {
            fn();
          } else {
            unlistenFocusWarning = fn;
          }
        })
        .catch(() => {});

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
    }

    const onFocus = () => {
      if (!isDedicatedSettingsWindow && userManualHeight === null) {
        lastRequestedHeight = 0;
        scheduleResize();
      }
      void refresh(false, true);
    };

    const onWindowResize = () => {
      if (isDedicatedSettingsWindow || !isTauriRuntime()) {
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
      if (event.key === "Escape") {
        if (event.defaultPrevented || document.querySelector("dialog[open]") !== null) {
          return;
        }
        if (isDedicatedSettingsWindow) {
          event.preventDefault();
          requestCloseSettingsWindow();
        } else if (inlineSettingsOpen()) {
          event.preventDefault();
          setInlineSettingsOpen(false);
        } else {
          void hidePopoverWindow();
        }
        return;
      }
      if (isDedicatedSettingsWindow) {
        if (event.key.toLowerCase() === "w" && (event.metaKey || event.ctrlKey)) {
          event.preventDefault();
          requestCloseSettingsWindow();
        }
        return;
      }
      if (inlineSettingsOpen()) {
        return;
      }
      if (event.key === "," && (event.metaKey || event.ctrlKey) && !event.altKey) {
        event.preventDefault();
        handleOpenSettings("appearance");
      } else if (event.key.toLowerCase() === "r" && !event.altKey && !event.shiftKey) {
        if (event.metaKey || event.ctrlKey) {
          event.preventDefault();
        }
        void refresh(true, false);
      }
    };

    let resizeObserver: ResizeObserver | undefined;
    let mutationObserver: MutationObserver | undefined;
    if (!isDedicatedSettingsWindow && isTauriRuntime() && shellRef) {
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

    return () => {
      disposed = true;
      dragCleanup?.();
      darkQuery?.removeEventListener?.("change", onDarkChange);
      motionQuery?.removeEventListener?.("change", onMotionChange);
      resizeObserver?.disconnect();
      mutationObserver?.disconnect();
      if (resizeRaf !== undefined) {
        window.cancelAnimationFrame(resizeRaf);
      }
      window.clearInterval(freshnessInterval);
      window.removeEventListener("focus", onFocus);
      window.removeEventListener("resize", onWindowResize);
      window.removeEventListener("keydown", onKeyDown);
      unlisten?.();
      retrySpendSubscribe = null;
      spendSubscribed = false;
      spendSubscribeInFlight = false;
      unlistenSpend?.();
      unlistenUpdate?.();
      unlistenInstallState?.();
      unlistenSettingsTab?.();
      unlistenSettingsClose?.();
      unlistenSettingsQuit?.();
      unlistenSetupUpdated?.();
      unlistenProbeState?.();
      unlistenFocusWarning?.();
      unlistenUiAppearance?.();
      unlistenPopoverAutoHeight?.();
      unlistenPopoverManualResize?.();
    };
  });

  return (
    <>
      <p
        role="status"
        aria-live="polite"
        aria-atomic="true"
        aria-label="Update check status"
        class="sr-only"
      >
        {updateCheckMessage() ?? ""}
      </p>
      <Show
        when={!showingSettings()}
        fallback={
          <Show
            when={store.snapshot}
            fallback={
              <div
                class="flex h-screen flex-col items-center justify-center gap-3 px-6 text-center text-xs"
                style={{ color: "var(--muted)", background: "var(--pane)" }}
              >
                <Show when={errorMsg()} fallback={<p>Loading settings…</p>}>
                  {(err) => (
                    <div role="alert" class="flex flex-col items-center gap-2">
                      <p style={{ color: "var(--warn)" }}>Refresh error: {err()}</p>
                      <button
                        type="button"
                        onClick={() => void refresh(true, false)}
                        class="pace-btn cursor-pointer px-3 py-1 text-xs font-medium"
                      >
                        Retry
                      </button>
                    </div>
                  )}
                </Show>
              </div>
            }
          >
            {(data) => (
              <SettingsWindow
                snapshot={data()}
                spendSnapshot={spendSnapshot()}
                spendWindowDays={spendWindowDays()}
                spendRefreshing={spendRefreshing()}
                spendError={spendError()}
                onRefreshSpend={() => void refreshSpend(true)}
                onChangeSpendWindowDays={(days) => void refreshSpend(false, true, days)}
                activeTab={settingsTab()}
                externalNavNonce={externalSettingsNavNonce()}
                onChangeTab={selectSettingsTab}
                uiAppearance={effectiveUiAppearance()}
                updateNotice={updateNotice()}
                updateInstallState={updateInstallState()}
                checkingUpdates={checkingUpdates()}
                updateCheckMessage={updateCheckMessage()}
                onCheckUpdates={handleCheckUpdates}
                setupStatus={setupStatus()}
                setupBusy={setupBusy()}
                setupMessage={setupMessage()}
                prefErrorMessage={prefErrorMessage()}
                onDismissPrefError={handleDismissPrefError}
                onToggleLaunchAtLogin={handleToggleLaunchAtLogin}
                onInstallCli={handleInstallCli}
                onConnectWebProvider={handleConnectWebProvider}
                onRefreshWebProvider={handleRefreshWebProvider}
                onDisconnectWebProvider={handleDisconnectWebProvider}
                onUpdatePreferences={handleUpdatePreferences}
                onEditMenuBarRules={handleEditMenuBarRules}
                {...(!isDedicatedSettingsWindow
                  ? { onBack: () => setInlineSettingsOpen(false) }
                  : {})}
              />
            )}
          </Show>
        }
      >
        <div
          ref={(el) => {
            shellRef = el;
          }}
          class={`pace-shell mx-auto flex w-full max-w-[376px] flex-col overflow-hidden text-sm ${
            isTauriRuntime() ? "h-screen min-h-0" : "h-screen max-h-[540px] min-h-[260px]"
          }`}
        >
          <header class="flex shrink-0 items-center justify-between gap-2 px-3.5 pt-2.5 pb-2">
            <div class="flex min-w-0 items-center gap-2">
              <span
                role="img"
                aria-label={snapshotHealth().label}
                title={snapshotHealth().label}
                data-testid="popover-status-dot"
                data-status={snapshotHealth().kind}
                class="pace-header-dot"
                style={{
                  "background-color": headerDotColor(),
                }}
              />
              <div class="flex min-w-0 items-baseline gap-1.5">
                <h1 class="shrink-0 text-[13px] font-semibold tracking-tight">pace</h1>
                <Show when={snapshotHealth().bottleneck}>
                  {(bottleneck) => (
                    <button
                      type="button"
                      class="pace-header-warning-btn tabular-nums truncate text-[11.5px] font-medium cursor-pointer"
                      aria-label={`Follow ${bottleneck().provider_short} ${formatWindowLabel(bottleneck().window_kind, bottleneck().pool_label, bottleneck().window_secs)} ${bottleneck().used_percent}%${
                        effectiveResetsInSecs(
                          bottleneck().resets_in_secs,
                          bottleneck().resets_at_unix_secs,
                          nowUnix(),
                        ) !== null
                          ? `, resets ${formatDurationOpt(
                              effectiveResetsInSecs(
                                bottleneck().resets_in_secs,
                                bottleneck().resets_at_unix_secs,
                                nowUnix(),
                              ),
                            )}`
                          : ""
                      } ${
                        bottleneck().pace.kind === "burning_hot" ||
                        bottleneck().pace.kind === "exhausted"
                          ? "warning"
                          : "allowance"
                      }`}
                      onClick={() =>
                        triggerFocusWarning({
                          provider_id: bottleneck().provider_id,
                          account_label: bottleneck().account_label ?? null,
                          window_kind: bottleneck().window_kind,
                          pool_label: bottleneck().pool_label,
                          observation_id: bottleneck().observation_id ?? null,
                          used_percent: bottleneck().used_percent,
                          used_ppm: bottleneck().used_ppm ?? null,
                          window_secs: bottleneck().window_secs ?? null,
                          observed_at_unix_secs: bottleneck().observed_at_unix_secs ?? null,
                          resets_at_unix_secs: bottleneck().resets_at_unix_secs ?? null,
                          resets_in_secs: bottleneck().resets_in_secs,
                          pace_kind: bottleneck().pace.kind,
                        })
                      }
                      style={{
                        color:
                          bottleneck().pace.kind === "burning_hot"
                            ? "var(--warn)"
                            : bottleneck().pace.kind === "exhausted"
                              ? "var(--crit)"
                              : "var(--muted)",
                      }}
                    >
                      <span class="truncate">
                        <Show when={bottleneck().pace.kind === "burning_hot"}>
                          <span aria-hidden="true">▲ </span>
                        </Show>
                        <Show when={bottleneck().pace.kind === "exhausted"}>
                          <span aria-hidden="true">× </span>
                        </Show>
                        {bottleneck().provider_short} {bottleneck().used_percent}%
                        {effectiveResetsInSecs(
                          bottleneck().resets_in_secs,
                          bottleneck().resets_at_unix_secs,
                          nowUnix(),
                        ) !== null
                          ? ` · ${formatDurationOpt(
                              effectiveResetsInSecs(
                                bottleneck().resets_in_secs,
                                bottleneck().resets_at_unix_secs,
                                nowUnix(),
                              ),
                            )}`
                          : ""}
                      </span>
                    </button>
                  )}
                </Show>
              </div>
            </div>

            <div class="flex shrink-0 items-center gap-1">
              <Show when={store.snapshot}>
                {(snap) => (
                  <span
                    class="tabular-nums mr-0.5 text-[10.5px]"
                    style={{ color: "var(--muted-soft)" }}
                  >
                    {formatFreshness(snap().captured_at_unix_secs, nowUnix())}
                  </span>
                )}
              </Show>
              <button
                type="button"
                onClick={() => void refresh(true, false)}
                aria-label="Refresh quota telemetry"
                title="Refresh quotas (⌘R)"
                class="pace-icon-btn cursor-pointer"
                style={{ color: refreshing() ? "var(--ink)" : "var(--muted)" }}
              >
                <RefreshIcon spinning={refreshing()} />
              </button>
              <button
                type="button"
                onClick={() => handleOpenSettings("appearance")}
                aria-label="Open Pace Settings"
                title="Settings (⌘,)"
                class="pace-icon-btn cursor-pointer"
              >
                <GearIcon />
              </button>
            </div>
          </header>

          <main class="flex min-h-0 flex-1 flex-col">
            <Show when={settingsOpenError()}>
              {(err) => (
                <div
                  role="alert"
                  class="mx-3 mb-2 flex shrink-0 items-center justify-between gap-2 rounded-lg border px-2.5 py-1.5 text-xs"
                  style={{
                    "border-color": "var(--warn)",
                    color: "var(--warn)",
                    "background-color": "var(--surface-subtle)",
                  }}
                >
                  <span class="truncate">Settings error: {err().message}</span>
                  <div class="flex shrink-0 items-center gap-1">
                    <button
                      type="button"
                      onClick={() => handleOpenSettings(err().tab)}
                      class="min-h-6 shrink-0 cursor-pointer rounded px-1.5 text-[11px] font-medium"
                      style={{ color: "var(--ink)" }}
                    >
                      Retry
                    </button>
                    <button
                      type="button"
                      aria-label="Dismiss settings error"
                      onClick={() => setSettingsOpenError(null)}
                      class="min-h-6 shrink-0 cursor-pointer rounded px-1 text-[11px]"
                      style={{ color: "var(--muted)" }}
                    >
                      ×
                    </button>
                  </div>
                </div>
              )}
            </Show>

            <Show when={errorMsg()}>
              {(err) => (
                <div
                  role="alert"
                  class="mx-3 mb-2 flex shrink-0 items-center justify-between gap-2 rounded-lg border px-2.5 py-1.5 text-xs"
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
                    <p class="px-3.5 py-4 text-xs" style={{ color: "var(--muted)" }}>
                      Unable to load telemetry.
                    </p>
                  }
                >
                  <p class="px-3.5 py-4 text-xs" style={{ color: "var(--muted)" }}>
                    Loading telemetry…
                  </p>
                </Show>
              }
            >
              {(data) => (
                <PopoverView
                  snapshot={data()}
                  spendSnapshot={spendSnapshot()}
                  uiAppearance={effectiveUiAppearance()}
                  refreshing={refreshing()}
                  nowUnix={nowUnix()}
                  focusTarget={focusTarget()}
                  focusNonce={focusNonce()}
                  setupStatus={setupStatus()}
                  setupBusy={setupBusy()}
                  setupMessage={setupMessage()}
                  onToggleLaunchAtLogin={handleToggleLaunchAtLogin}
                  onInstallCli={handleInstallCli}
                  onConnectWebProvider={handleConnectWebProvider}
                  onRefreshWebProvider={handleRefreshWebProvider}
                  onExpandedRowKeysChange={(keys) => {
                    expandedRowKeys = keys;
                    for (const key of Array.from(drawerOpenedLabel.keys())) {
                      if (!keys.has(key)) {
                        drawerOpenedLabel.delete(key);
                      }
                    }
                    for (const key of keys) {
                      if (!drawerOpenedLabel.has(key) && currentRowLabels.has(key)) {
                        drawerOpenedLabel.set(key, currentRowLabels.get(key) ?? null);
                      }
                    }
                  }}
                  onOpenSettings={handleOpenSettings}
                />
              )}
            </Show>
          </main>

          <Show when={isTauriRuntime()}>
            <div
              aria-hidden="true"
              title="Drag down to expand popover height"
              class="pace-resize-handle"
              onPointerDown={beginManualHandleDrag}
            />
          </Show>
        </div>
      </Show>
    </>
  );
}

export default App;
