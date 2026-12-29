import { createEffect, createMemo, createSignal, flush, For, onCleanup, Show } from "solid-js";
import type {
  BottleneckSummary,
  DashboardSnapshot,
  MenuBarLayoutRule,
  MenuBarPredicate,
  MenuBarSeverity,
  MenuBarToken,
  PaceStatus,
  ProviderId,
  ProviderSnapshot,
  QuotaWindow,
  SetupStatus,
  SpendSnapshot,
  UpdateNotice,
  WebConnectorStatus,
} from "../generated";
import {
  type AppIconVariant,
  type ColorScheme,
  defaultMenuBarRules,
  type EffectivePlatformTheme,
  installInAppUpdate,
  isTauriRuntime,
  MAX_MENU_BAR_RULES,
  type MenuBarDisplay,
  type PopoverLayout,
  type RowDensity,
  type SettingsTab,
  type SpendWindowDays,
  type TrayFocus,
  type UiAppearance,
  type UiPalette,
  type UiPreferencesPatch,
  type UpdateInstallState,
} from "../lib/bridge";
import {
  effectiveResetsInSecs,
  findBottleneckProviderIndex,
  formatCurrencyBalance,
  formatPaceVerdict,
  formatRefreshAttemptShort,
  formatTokensCompact,
  formatWindowLabel,
  isLocalBudgetWindow,
  providerFreshnessTag,
  providerSupportsLocalBudget,
  providerShortName,
  ratioToPercentRounded,
  ratioToPpm,
  renderMenuBarRules,
  summarizeTrayFreshness,
} from "../lib/format";
import { AboutDialog } from "./AboutDialog";
import { AllowanceCompareCard } from "./AllowanceCompareCard";
import { BulletBar } from "./BulletBar";
import { BurnScrubber, type BurnSeverity } from "./BurnScrubber";
import { PaceMark, ProviderGlyph, SettingsCategoryIcon } from "./Icons";
import { SpendPanel } from "./SpendPanel";

export interface SettingsWindowProps {
  snapshot: DashboardSnapshot;
  spendSnapshot?: SpendSnapshot | null;
  spendWindowDays?: SpendWindowDays | undefined;
  spendRefreshing?: boolean;
  spendError?: string | null;
  onRefreshSpend?: () => void;
  onChangeSpendWindowDays?: (days: SpendWindowDays) => void;
  activeTab: SettingsTab;
  externalNavNonce?: number;
  onChangeTab: (tab: SettingsTab) => void;
  uiAppearance: UiAppearance;
  updateNotice?: UpdateNotice | null;
  updateInstallState?: UpdateInstallState;
  checkingUpdates?: boolean;
  updateCheckMessage?: string | null;
  onCheckUpdates?: () => void;
  setupStatus?: SetupStatus | null;
  setupBusy?: boolean;
  setupMessage?: string | null;
  prefErrorMessage?: string | null;
  onDismissPrefError?: () => void;
  onToggleLaunchAtLogin?: () => void;
  onInstallCli?: () => void;
  onConnectWebProvider?: (provider: ProviderId) => void;
  onRefreshWebProvider?: (provider: ProviderId) => void;
  onDisconnectWebProvider?: (provider: ProviderId) => void;
  onUpdatePreferences: (patch: UiPreferencesPatch) => Promise<boolean>;
  /** Rule edits are functions of the newest list, so none can overwrite another still saving. */
  onEditMenuBarRules: (
    edit: (rules: readonly MenuBarLayoutRule[]) => readonly MenuBarLayoutRule[],
  ) => void;
  onBack?: () => void;
}

interface NavItem {
  id: SettingsTab;
  label: string;
  keywords: string;
}

const NAV_ITEMS: ReadonlyArray<NavItem> = [
  {
    id: "appearance",
    label: "Appearance",
    keywords:
      "theme light dark auto slate stone palette density compact comfortable layout scroll single tab preview scrubber",
  },
  {
    id: "menubar",
    label: "Menu Bar",
    keywords:
      "tray taskbar icon percent full custom rules conditional sparkline countdown reset focus auto bottleneck pinned allowance tokens spend",
  },
  {
    id: "providers",
    label: "Providers",
    keywords:
      "claude codex chatgpt gemini google grok opencode copilot github sign in connect sync disconnect cli path diagnostics extension compare comparison history overlay",
  },
  {
    id: "spend",
    label: "Usage & Spend",
    keywords:
      "usage spend tokens cost usd cache savings daily chart models projects history billing analytics api equivalent",
  },
  {
    id: "general",
    label: "General",
    keywords:
      "launch login startup cli updates check version reset notifications notify alerts icon bright twilight mono about",
  },
];

function navItemsMatching(rawQuery: string): ReadonlyArray<NavItem> {
  const terms = rawQuery.toLowerCase().split(/\s+/).filter(Boolean);
  return NAV_ITEMS.filter((item) => {
    const haystack = `${item.label.toLowerCase()} ${item.keywords}`;
    return terms.every((term) => haystack.includes(term));
  });
}

const SCHEME_OPTIONS: ReadonlyArray<{ value: ColorScheme; label: string }> = [
  { value: "auto", label: "Auto" },
  { value: "light", label: "Light" },
  { value: "dark", label: "Dark" },
];

interface SwatchTokens {
  bg: string;
  track: string;
  bar: string;
  accent: string;
}

/**
 * Mirrors the per-OS and Slate/Stone light/dark tokens in `apps/gui/src/index.css`
 * so Appearance scheme previews always match the active platform and palette.
 */
function swatchTokensFor(
  theme: EffectivePlatformTheme,
  palette: UiPalette,
  scheme: "light" | "dark",
): SwatchTokens {
  const accent =
    scheme === "dark"
      ? theme === "windows"
        ? "#60cdff"
        : theme === "linux"
          ? "#78aeed"
          : "#0a84ff"
      : theme === "windows"
        ? "#0067c0"
        : theme === "linux"
          ? "#3584e4"
          : "#007aff";

  if (palette === "stone") {
    return scheme === "dark"
      ? { bg: "#1f1e1c", track: "#373430", bar: "#d4cec4", accent }
      : { bg: "#faf9f6", track: "#e6e3dc", bar: "#3d3933", accent };
  }

  if (scheme === "dark") {
    if (theme === "windows") {
      return { bg: "#202020", track: "#383838", bar: "#c7ccd6", accent };
    }
    if (theme === "linux") {
      return { bg: "#1e1e22", track: "#36363e", bar: "#c7ccd6", accent };
    }
    return { bg: "#1e1e1e", track: "#343438", bar: "#c7ccd6", accent };
  }

  if (theme === "windows") {
    return { bg: "#f9f9f9", track: "#e5e5e5", bar: "#2e333d", accent };
  }
  if (theme === "linux") {
    return { bg: "#fafafa", track: "#dfdfe6", bar: "#2e333d", accent };
  }
  return { bg: "#ffffff", track: "#e9e9ee", bar: "#2e333d", accent };
}

const PALETTE_OPTIONS: ReadonlyArray<{ value: UiPalette; label: string }> = [
  { value: "slate", label: "Slate" },
  { value: "stone", label: "Stone" },
];

const DENSITY_OPTIONS: ReadonlyArray<{ value: RowDensity; label: string }> = [
  { value: "comfortable", label: "Comfortable" },
  { value: "compact", label: "Compact" },
];

const LAYOUT_OPTIONS: ReadonlyArray<{ value: PopoverLayout; label: string }> = [
  { value: "all", label: "All (scroll)" },
  { value: "single", label: "Single tab" },
];

const MENU_BAR_OPTIONS: ReadonlyArray<{ value: MenuBarDisplay; label: string }> = [
  { value: "icon_only", label: "Icon" },
  { value: "icon_percent", label: "%" },
  { value: "icon_full", label: "Full" },
  { value: "custom", label: "Custom" },
];

const MENU_BAR_TOKEN_OPTIONS: ReadonlyArray<{ value: MenuBarToken; label: string }> = [
  { value: "pace", label: "Pace (%)" },
  { value: "resetCountdown", label: "Reset countdown" },
  { value: "resetAbsolute", label: "Reset time" },
  { value: "tokensSparkline", label: "Token sparkline" },
];

const MENU_BAR_PREDICATE_OPTIONS: ReadonlyArray<{
  value: MenuBarPredicate["kind"];
  label: string;
}> = [
  { value: "always", label: "Always" },
  { value: "when_used_at_least", label: "Used >=" },
  { value: "when_pace_at_least", label: "Pace >=" },
  { value: "when_reset_within_secs", label: "Reset within" },
];

const MENU_BAR_SEVERITY_OPTIONS: ReadonlyArray<{ value: MenuBarSeverity; label: string }> = [
  { value: "burning_hot", label: "Burning hot" },
  { value: "exhausted", label: "Exhausted" },
];

const usedPercentPredicate = (when: MenuBarPredicate) =>
  when.kind === "when_used_at_least" ? when : undefined;
const pacePredicate = (when: MenuBarPredicate) =>
  when.kind === "when_pace_at_least" ? when : undefined;
const resetPredicate = (when: MenuBarPredicate) =>
  when.kind === "when_reset_within_secs" ? when : undefined;

function defaultPredicateForKind(kind: MenuBarPredicate["kind"]): MenuBarPredicate {
  switch (kind) {
    case "always":
      return { kind: "always" };
    case "when_pace_at_least":
      return { kind: "when_pace_at_least", min_severity: "burning_hot" };
    case "when_used_at_least":
      return { kind: "when_used_at_least", min_used_percent: 70 };
    case "when_reset_within_secs":
      return { kind: "when_reset_within_secs", max_secs: 3_600 };
  }
}

function nextDefaultRule(existing: readonly MenuBarLayoutRule[]): MenuBarLayoutRule {
  const usedTokens = new Set(existing.map((r) => r.token));
  const candidate =
    MENU_BAR_TOKEN_OPTIONS.find((opt) => !usedTokens.has(opt.value))?.value ?? "pace";
  return { token: candidate, when: { kind: "always" } };
}

const APP_ICON_OPTIONS: ReadonlyArray<{ value: AppIconVariant; label: string }> = [
  { value: "bright", label: "Bright" },
  { value: "twilight", label: "Twilight" },
  { value: "mono", label: "Mono" },
];

const DEMO_TRACE: readonly number[] = [
  8, 10, 12, 14, 15, 19, 24, 31, 35, 42, 48, 53, 58, 63, 68, 72,
];

const DEMO_PREVIEW_WINDOW: QuotaWindow = {
  kind: "rolling_5h",
  pool_label: null,
  used: 0.72,
  elapsed: 0.4,
  window_secs: 18_000,
  resets_in_secs: 10_800,
  pace: {
    kind: "burning_hot",
    overrun_ratio: 1.8,
    projected_exhaustion_secs: 2_800,
  },
  observed_at_unix_secs: null,
  cost_usd: null,
  budget_usd: null,
};

function handleRadioGroupKeyDown<T>(
  event: KeyboardEvent,
  values: ReadonlyArray<T>,
  activeIndex: number,
  onSelect: (value: T) => void,
) {
  const { key } = event;
  const boundedIndex = activeIndex >= 0 && activeIndex < values.length ? activeIndex : 0;
  let nextIndex = -1;
  if (key === "ArrowRight" || key === "ArrowDown") {
    nextIndex = (boundedIndex + 1) % values.length;
  } else if (key === "ArrowLeft" || key === "ArrowUp") {
    nextIndex = (boundedIndex - 1 + values.length) % values.length;
  } else if (key === "Home") {
    nextIndex = 0;
  } else if (key === "End") {
    nextIndex = values.length - 1;
  } else {
    return;
  }
  event.preventDefault();
  const targetVal = values[nextIndex];
  if (targetVal === undefined) {
    return;
  }
  onSelect(targetVal);
  const currentTarget = event.currentTarget;
  if (currentTarget instanceof HTMLElement) {
    const group = currentTarget.closest('[role="radiogroup"]');
    const radios = group?.querySelectorAll<HTMLElement>('[role="radio"]');
    radios?.item(nextIndex)?.focus();
  }
}

function SegmentedRadioGroup<T extends string>(props: {
  ariaLabel: string;
  options: ReadonlyArray<{ value: T; label: string }>;
  value: T;
  onChange: (next: T) => void;
  fullWidth?: boolean;
}) {
  // Key `<For>` over primitive value strings so rebuilding option metadata never tears down
  // existing `<button role="radio">` nodes or drops keyboard focus to `document.body`.
  const optionValues = createMemo(() => props.options.map((o) => o.value));
  const labelByValue = createMemo(() => {
    const map = new Map<T, string>();
    for (const opt of props.options) {
      map.set(opt.value, opt.label);
    }
    return map;
  });

  return (
    <div
      role="radiogroup"
      aria-label={props.ariaLabel}
      class={props.fullWidth ? "pace-segmented pace-segmented-full" : "pace-segmented"}
    >
      <For each={optionValues()}>
        {(optValue, index) => {
          const checked = () => props.value === optValue;
          const rovingTabIndex = () => {
            const values = optionValues();
            const selectedIdx = values.indexOf(props.value);
            const activeIdx = selectedIdx >= 0 ? selectedIdx : 0;
            return index() === activeIdx ? 0 : -1;
          };
          return (
            <button
              type="button"
              role="radio"
              aria-checked={checked() ? "true" : "false"}
              tabindex={rovingTabIndex()}
              onClick={() => props.onChange(optValue)}
              onKeyDown={(event) =>
                handleRadioGroupKeyDown(event, optionValues(), index(), props.onChange)
              }
              class="pace-seg-btn cursor-pointer truncate text-center"
            >
              {labelByValue().get(optValue) ?? optValue}
            </button>
          );
        }}
      </For>
    </div>
  );
}

/**
 * Commits in-range edits while typing so the live preview follows, and clamps on change.
 * The draft only holds text that is not a valid value yet; everything else shows `value`.
 */
function RuleNumberInput(props: {
  label: string;
  unit: string;
  value: number;
  min: number;
  max: number;
  fallback: number;
  onCommit: (next: number) => void;
}) {
  const [draft, setDraft] = createSignal<string | null>(null);

  return (
    <label class="inline-flex items-center gap-1 text-[11px]">
      <input
        type="number"
        min={props.min}
        max={props.max}
        aria-label={props.label}
        class="pace-s-num-input"
        value={draft() ?? String(props.value)}
        onInput={(event) => {
          const raw = event.currentTarget.value;
          const parsed = Number(raw);
          const valid =
            raw.trim() !== "" &&
            Number.isInteger(parsed) &&
            parsed >= props.min &&
            parsed <= props.max;
          setDraft(valid ? null : raw);
          if (valid) props.onCommit(parsed);
        }}
        onChange={(event) => {
          const parsed = Number.parseInt(event.currentTarget.value, 10);
          const clamped = Number.isFinite(parsed)
            ? Math.max(props.min, Math.min(props.max, parsed))
            : props.fallback;
          event.currentTarget.value = String(clamped);
          setDraft(null);
          props.onCommit(clamped);
        }}
        onBlur={() => setDraft(null)}
      />
      <span style={{ color: "var(--muted)" }}>{props.unit}</span>
    </label>
  );
}

/** Renders `command` spans from provider hints and errors as code instead of literal backticks. */
function InlineCodeText(props: { text: string }) {
  return (
    <For each={props.text.split(/(`[^`]+`)/g)}>
      {(part) =>
        part.startsWith("`") && part.endsWith("`") && part.length > 2 ? (
          <code
            class="rounded px-1 py-0.5 font-mono text-[10px]"
            style={{ "background-color": "var(--surface)", color: "var(--ink)" }}
          >
            {part.slice(1, -1)}
          </code>
        ) : (
          part
        )
      }
    </For>
  );
}

// --- Canonical Rust tray preview mirror (pacing.rs + tray_icon.rs + lib.rs) ---

interface PreviewPill {
  remaining: number | null;
  severity: BurnSeverity;
}

const EMPTY_PILL: PreviewPill = { remaining: null, severity: "ok" };

function providerShortCode(id: ProviderId): string {
  return providerShortName(id);
}

function paceSeverityRank(pace: PaceStatus): number {
  switch (pace.kind) {
    case "exhausted":
      return 2;
    case "burning_hot":
      return 1;
    case "on_pace":
    case "unknown":
      return 0;
  }
}

function paceBurnSeverity(pace: PaceStatus): BurnSeverity {
  if (pace.kind === "exhausted") return "crit";
  if (pace.kind === "burning_hot") return "warn";
  return "ok";
}

function usedPercentRounded(used: number): number {
  return ratioToPercentRounded(used);
}

function bottleneckSortKey(w: QuotaWindow, refNow: number): readonly [number, number, number] {
  const usedPpm = ratioToPpm(w.used);
  switch (w.pace.kind) {
    case "exhausted":
      return [
        3,
        effectiveResetsInSecs(w.resets_in_secs, w.resets_at_unix_secs, refNow) ?? 0,
        usedPpm,
      ];
    case "burning_hot":
      return [2, Number.MAX_SAFE_INTEGER - w.pace.projected_exhaustion_secs, usedPpm];
    case "on_pace":
      return [1, 1_000_000 - ratioToPpm(w.pace.headroom), usedPpm];
    case "unknown":
      return [0, usedPpm, 0];
  }
}

function compareSortKeys(
  a: readonly [number, number, number],
  b: readonly [number, number, number],
): number {
  if (a[0] !== b[0]) return a[0] - b[0];
  if (a[1] !== b[1]) return a[1] - b[1];
  return a[2] - b[2];
}

function selectProvidersBottleneck(
  providers: readonly ProviderSnapshot[],
  refNow: number,
): { bottleneck: BottleneckSummary; provider: ProviderSnapshot } | null {
  let bestKey: readonly [number, number, number] | null = null;
  let bestProvider: ProviderSnapshot | null = null;
  let bestWin: QuotaWindow | null = null;
  for (const provider of providers) {
    if (provider.state.status !== "active") {
      continue;
    }
    for (const w of provider.state.windows) {
      const key = bottleneckSortKey(w, refNow);
      if (!bestKey || compareSortKeys(key, bestKey) > 0) {
        bestKey = key;
        bestProvider = provider;
        bestWin = w;
      }
    }
  }
  if (!bestWin || !bestProvider || bestProvider.state.status !== "active") {
    return null;
  }
  return {
    provider: bestProvider,
    bottleneck: {
      provider_id: bestProvider.id,
      provider_short: bestProvider.short_code,
      pool_label: bestWin.pool_label,
      window_kind: bestWin.kind,
      used_percent: usedPercentRounded(bestWin.used),
      resets_in_secs: bestWin.resets_in_secs,
      pace: bestWin.pace,
      plan_label: bestProvider.state.plan_label,
      account_label: bestProvider.account_label ?? null,
      source_health: bestProvider.source_health,
      observed_at_unix_secs: bestWin.observed_at_unix_secs,
      observation_id: null,
      resets_at_unix_secs: bestWin.resets_at_unix_secs ?? null,
      used_ppm: ratioToPpm(bestWin.used),
      window_secs: bestWin.window_secs,
    },
  };
}

function aggregatePinnedPreview(
  snapshot: DashboardSnapshot,
  pinnedId: ProviderId,
  refNow: number,
): {
  matching: ProviderSnapshot[];
  bottleneck: BottleneckSummary | null;
  bottleneckProvider: ProviderSnapshot | null;
  bottleneckStale: boolean;
  degradedCount: number;
  attentionCount: number;
  otherAttention: number;
  representative: ProviderSnapshot;
} | null {
  const matching = snapshot.providers.filter((p) => p.id === pinnedId);
  if (matching.length === 0) {
    return null;
  }
  const picked = selectProvidersBottleneck(matching, refNow);
  const bottleneck = picked?.bottleneck ?? null;
  const bottleneckProvider = picked?.provider ?? null;
  let degradedCount = 0;
  let attentionCount = 0;
  let bottleneckStale = false;
  for (const p of matching) {
    if (p.state.status === "degraded") {
      degradedCount += 1;
      continue;
    }
    const hasTag = providerFreshnessTag(p, snapshot.captured_at_unix_secs, refNow) !== null;
    if (hasTag) {
      attentionCount += 1;
    }
    if (p === bottleneckProvider) {
      bottleneckStale = hasTag;
    }
  }
  const otherAttention = bottleneckStale ? Math.max(0, attentionCount - 1) : attentionCount;
  const pickPreferred = (pred: (p: ProviderSnapshot) => boolean): ProviderSnapshot | undefined =>
    matching.find((p) => p.account_active === true && pred(p)) ?? matching.find(pred);
  const representative =
    bottleneckProvider ??
    pickPreferred((p) => p.state.status === "active") ??
    pickPreferred((p) => p.state.status === "degraded") ??
    pickPreferred(() => true) ??
    matching[0];
  if (!representative) {
    return null;
  }
  return {
    matching,
    bottleneck,
    bottleneckProvider,
    bottleneckStale,
    degradedCount,
    attentionCount,
    otherAttention,
    representative,
  };
}

function ratioRemainingFromUsed(used: number): number {
  const usedPpm = ratioToPpm(used);
  const remPer10k = Math.floor((1_000_000 - usedPpm) / 100);
  return Math.max(0, Math.min(10_000, remPer10k)) / 10_000;
}

function windowPill(w: QuotaWindow): PreviewPill {
  return {
    remaining: ratioRemainingFromUsed(w.used),
    severity: paceBurnSeverity(w.pace),
  };
}

function severityOrder(sev: BurnSeverity): number {
  if (sev === "crit") return 2;
  if (sev === "warn") return 1;
  return 0;
}

function tighterPill(current: PreviewPill | null, candidate: PreviewPill): PreviewPill {
  if (!current) return candidate;
  const candSev = severityOrder(candidate.severity);
  const prevSev = severityOrder(current.severity);
  const candRem = candidate.remaining ?? 1;
  const prevRem = current.remaining ?? 1;
  if (candSev > prevSev || (candSev === prevSev && candRem < prevRem)) {
    return candidate;
  }
  return current;
}

function bucketWindows(windows: readonly QuotaWindow[]): {
  short: PreviewPill | null;
  long: PreviewPill | null;
} {
  let short: PreviewPill | null = null;
  let long: PreviewPill | null = null;
  for (const win of windows) {
    const cand = windowPill(win);
    if (win.kind === "rolling_5h" || win.kind === "daily_api") {
      short = tighterPill(short, cand);
    } else {
      long = tighterPill(long, cand);
    }
  }
  return { short, long };
}

function formatTrayCompactSecs(total: number): string {
  if (total < 60) {
    return "<1m";
  }
  const days = Math.floor(total / 86_400);
  const hours = Math.floor((total % 86_400) / 3_600);
  const mins = Math.floor((total % 3_600) / 60);
  if (days > 0) {
    return `${days}d${hours}h`;
  }
  if (hours > 0) {
    return `${hours}h${String(mins).padStart(2, "0")}m`;
  }
  return `${mins}m`;
}

function paceMarker(pace: PaceStatus): string {
  const rank = paceSeverityRank(pace);
  if (rank === 2) return " x";
  if (rank === 1) return " !";
  return "";
}

function formatBottleneckTitle(
  b: BottleneckSummary,
  refNow: number,
  degradedCount: number,
  bottleneckStale: boolean,
  otherAttention: number,
): string {
  const marker = paceMarker(b.pace);
  const stale = bottleneckStale ? " ~" : "";
  const degraded = degradedCount > 0 ? ` !${degradedCount}` : "";
  const other = otherAttention > 0 ? ` ~${otherAttention}` : "";
  const rem = effectiveResetsInSecs(b.resets_in_secs, b.resets_at_unix_secs, refNow);
  const resetSuffix = rem !== null ? ` · ${formatTrayCompactSecs(rem)}` : "";
  return `${b.provider_short} ${b.used_percent}%${resetSuffix}${marker}${stale}${degraded}${other}`;
}

function formatPercentTitle(
  b: BottleneckSummary,
  degradedCount: number,
  bottleneckStale: boolean,
  otherAttention: number,
): string {
  const marker = paceMarker(b.pace);
  const stale = bottleneckStale ? " ~" : "";
  const degraded = degradedCount > 0 ? ` !${degradedCount}` : "";
  const other = otherAttention > 0 ? ` ~${otherAttention}` : "";
  return `${b.used_percent}%${marker}${stale}${degraded}${other}`;
}

function showsOfflineSlash(top: PreviewPill, bottom: PreviewPill, degradedCount: number): boolean {
  return degradedCount > 0 && top.remaining === null && bottom.remaining === null;
}

function showsDegradedPip(top: PreviewPill, bottom: PreviewPill, degradedCount: number): boolean {
  return degradedCount > 0 && (top.remaining !== null || bottom.remaining !== null);
}

function pinnedProviderId(focus: TrayFocus): ProviderId | null {
  if (focus === "auto" || focus === "overall") return null;
  return focus;
}

function providerIdToTrayFocus(id: ProviderId): TrayFocus {
  return id;
}

function formatFreshnessTagLabel(tag: string | null, provider?: ProviderSnapshot): string | null {
  if (tag === null) {
    return null;
  }
  if (provider?.last_attempt && provider.last_attempt.kind !== "ok") {
    return formatRefreshAttemptShort(provider.last_attempt).toLowerCase();
  }
  switch (tag) {
    case "stale":
      return "stale";
    case "needs-attention":
      return "session expired";
    case "auth-expired":
      return "auth expired";
    case "disconnect-incomplete":
      return "disconnect incomplete";
    case "keychain-denied":
      return "keychain blocked";
    case "rate-limited":
      return "rate limited";
    case "transient-error":
      return "refresh failed";
    default:
      return tag.replaceAll("-", " ");
  }
}

function trayTodayTokens(spend: SpendSnapshot, focus: TrayFocus): number {
  const pinnedId = pinnedProviderId(focus);
  if (pinnedId !== null) {
    return spend.by_provider.find((p) => p.provider_id === pinnedId)?.today_tokens ?? 0;
  }
  return spend.today.total_tokens;
}

function extractCustomSparklineSamples(
  snapshot: DashboardSnapshot,
  focus: TrayFocus,
  providerId: ProviderId | null,
  accountLabel: string | null,
  spendSnapshot: SpendSnapshot | null | undefined,
): number[] {
  if (spendSnapshot && spendSnapshot.daily.length > 0) {
    if (focus === "overall") {
      return spendSnapshot.daily.map((d) => d.total_tokens);
    }
    if (providerId !== null) {
      const hasProviderSpend = spendSnapshot.daily.some((d) =>
        d.by_provider.some((p) => p.provider_id === providerId),
      );
      if (hasProviderSpend) {
        return spendSnapshot.daily.map(
          (d) => d.by_provider.find((p) => p.provider_id === providerId)?.total_tokens ?? 0,
        );
      }
    }
  }
  if (providerId !== null) {
    const prov =
      snapshot.providers.find(
        (p) =>
          p.id === providerId &&
          (p.account_label ?? null) === accountLabel &&
          p.state.status === "active",
      ) ??
      snapshot.providers.find(
        (p) => p.id === providerId && p.account_active === true && p.state.status === "active",
      ) ??
      snapshot.providers.find((p) => p.id === providerId && p.state.status === "active");
    if (prov?.state.status === "active") {
      return [...prov.state.sparkline];
    }
  }
  return [];
}

export function computeTrayPreview(
  snapshot: DashboardSnapshot,
  display: MenuBarDisplay,
  focus: TrayFocus,
  nowUnix?: number,
  showTrayTokens = false,
  spendSnapshot?: SpendSnapshot | null,
  menuBarRules?: readonly MenuBarLayoutRule[],
  utcOffsetSecs?: number,
): {
  top: PreviewPill;
  bottom: PreviewPill;
  degradedCount: number;
  text: string;
  explain: string;
} {
  const pinnedId = pinnedProviderId(focus);
  const refNow = nowUnix ?? snapshot.evaluated_at_unix_secs ?? snapshot.captured_at_unix_secs;
  const fresh = summarizeTrayFreshness(snapshot, refNow);
  const extraAttn =
    fresh.attentionCount > 0 ? fresh.attentionCount : fresh.bottleneckTag !== null ? 1 : 0;
  const pinnedAgg = pinnedId !== null ? aggregatePinnedPreview(snapshot, pinnedId, refNow) : null;

  // 1. Meter pills matching apps/desktop/src/tray_icon.rs::extract_tray_meter_state.
  let top: PreviewPill = EMPTY_PILL;
  let bottom: PreviewPill = EMPTY_PILL;
  let degradedCount = snapshot.degraded_count + extraAttn;

  if (pinnedId !== null) {
    if (!pinnedAgg) {
      degradedCount = 0;
    } else {
      let short: PreviewPill | null = null;
      let long: PreviewPill | null = null;
      for (const provider of pinnedAgg.matching) {
        if (provider.state.status !== "active") continue;
        const b = bucketWindows(provider.state.windows);
        if (b.short) short = tighterPill(short, b.short);
        if (b.long) long = tighterPill(long, b.long);
      }
      if (short && long) {
        top = short;
        bottom = long;
      } else if (short || long) {
        top = short ?? long ?? EMPTY_PILL;
        bottom = EMPTY_PILL;
      }
      degradedCount = pinnedAgg.degradedCount + pinnedAgg.attentionCount;
    }
  } else if (focus === "overall") {
    let short: PreviewPill | null = null;
    let long: PreviewPill | null = null;
    for (const p of snapshot.providers) {
      if (p.state.status !== "active") continue;
      const b = bucketWindows(p.state.windows);
      if (b.short) short = tighterPill(short, b.short);
      if (b.long) long = tighterPill(long, b.long);
    }
    top = short ?? EMPTY_PILL;
    bottom = long ?? EMPTY_PILL;
  } else if (snapshot.bottleneck) {
    const b = snapshot.bottleneck;
    const bottleneckIdx = findBottleneckProviderIndex(snapshot.providers, b);
    let short: PreviewPill | null = null;
    let long: PreviewPill | null = null;
    let other: PreviewPill | null = null;
    for (let idx = 0; idx < snapshot.providers.length; idx += 1) {
      const p = snapshot.providers[idx];
      if (!p || p.state.status !== "active") continue;
      if (idx === bottleneckIdx) {
        const bw = bucketWindows(p.state.windows);
        short = bw.short;
        long = bw.long;
      } else {
        for (const w of p.state.windows) {
          other = tighterPill(other, windowPill(w));
        }
      }
    }
    if (short && long) {
      top = short;
      bottom = long;
    } else if (short || long) {
      top = short ?? long ?? EMPTY_PILL;
      bottom = other ?? EMPTY_PILL;
    } else {
      top = {
        remaining: Math.max(0, Math.min(1, (100 - b.used_percent) / 100)),
        severity: paceBurnSeverity(b.pace),
      };
      bottom = other ?? EMPTY_PILL;
    }
  }

  // 2. Title text matching apps/desktop/src/lib.rs::format_tray_title.
  let text = "";
  if (display === "icon_percent") {
    if (pinnedId !== null) {
      if (pinnedAgg?.bottleneck) {
        text = formatPercentTitle(
          pinnedAgg.bottleneck,
          pinnedAgg.degradedCount,
          pinnedAgg.bottleneckStale,
          pinnedAgg.otherAttention,
        );
      } else if (pinnedAgg && pinnedAgg.degradedCount > 0 && pinnedAgg.attentionCount > 0) {
        text = `!${pinnedAgg.degradedCount} ~${pinnedAgg.attentionCount}`;
      } else if (pinnedAgg && pinnedAgg.degradedCount > 0) {
        text = `!${pinnedAgg.degradedCount}`;
      } else if (pinnedAgg && pinnedAgg.attentionCount > 0) {
        text = `~${pinnedAgg.attentionCount}`;
      }
    } else if (snapshot.bottleneck) {
      text = formatPercentTitle(
        snapshot.bottleneck,
        snapshot.degraded_count,
        fresh.bottleneckTag !== null,
        fresh.otherAttentionCount,
      );
    } else if (snapshot.degraded_count > 0 && fresh.attentionCount > 0) {
      text = `!${snapshot.degraded_count} ~${fresh.attentionCount}`;
    } else if (snapshot.degraded_count > 0) {
      text = `!${snapshot.degraded_count}`;
    } else if (fresh.attentionCount > 0) {
      text = `~${fresh.attentionCount}`;
    }
  } else if (display === "icon_full") {
    if (pinnedId !== null) {
      if (!pinnedAgg) {
        text = providerShortCode(pinnedId);
      } else if (pinnedAgg.bottleneck) {
        text = formatBottleneckTitle(
          pinnedAgg.bottleneck,
          refNow,
          pinnedAgg.degradedCount,
          pinnedAgg.bottleneckStale,
          pinnedAgg.otherAttention,
        );
      } else if (pinnedAgg.degradedCount > 0) {
        text = `${pinnedAgg.representative.short_code} !`;
      } else if (pinnedAgg.attentionCount > 0) {
        text = `${pinnedAgg.representative.short_code} ~`;
      } else {
        text =
          summarizeProviderBalance(snapshot, pinnedAgg.representative) ??
          pinnedAgg.representative.short_code;
      }
    } else if (snapshot.bottleneck) {
      text = formatBottleneckTitle(
        snapshot.bottleneck,
        refNow,
        snapshot.degraded_count,
        fresh.bottleneckTag !== null,
        fresh.otherAttentionCount,
      );
    } else if (snapshot.degraded_count > 0) {
      const extra = fresh.attentionCount > 0 ? ` ~${fresh.attentionCount}` : "";
      text = `! ${snapshot.degraded_count} deg${extra}`;
    } else if (fresh.attentionCount > 0) {
      text = `! ${fresh.attentionCount} ${fresh.hasNonStaleFailure ? "attn" : "stale"}`;
    } else {
      text = summarizeTrayBalanceTitle(snapshot) ?? "pace";
    }
  } else if (display === "custom") {
    const activeRules = menuBarRules ?? defaultMenuBarRules();
    const effectiveOffset = utcOffsetSecs ?? -new Date().getTimezoneOffset() * 60;
    if (pinnedId !== null) {
      if (pinnedAgg?.bottleneck) {
        const pb = pinnedAgg.bottleneck;
        const samples = extractCustomSparklineSamples(
          snapshot,
          focus,
          pinnedId,
          pb.account_label ?? null,
          spendSnapshot,
        );
        text = renderMenuBarRules(
          {
            used_percent: pb.used_percent,
            pace: pb.pace,
            resets_in_secs: pb.resets_in_secs,
            resets_at_unix_secs: pb.resets_at_unix_secs ?? null,
            ref_now_unix_secs: refNow,
            utc_offset_secs: effectiveOffset,
            sparkline_samples: samples,
            degraded_count: pinnedAgg.degradedCount,
            bottleneck_stale: pinnedAgg.bottleneckStale,
            other_attention: pinnedAgg.otherAttention,
          },
          activeRules,
        );
      } else if (pinnedAgg && pinnedAgg.degradedCount > 0 && pinnedAgg.attentionCount > 0) {
        text = `!${pinnedAgg.degradedCount} ~${pinnedAgg.attentionCount}`;
      } else if (pinnedAgg && pinnedAgg.degradedCount > 0) {
        text = `!${pinnedAgg.degradedCount}`;
      } else if (pinnedAgg && pinnedAgg.attentionCount > 0) {
        text = `~${pinnedAgg.attentionCount}`;
      }
    } else if (snapshot.bottleneck) {
      const b = snapshot.bottleneck;
      const samples = extractCustomSparklineSamples(
        snapshot,
        focus,
        b.provider_id,
        b.account_label ?? null,
        spendSnapshot,
      );
      text = renderMenuBarRules(
        {
          used_percent: b.used_percent,
          pace: b.pace,
          resets_in_secs: b.resets_in_secs,
          resets_at_unix_secs: b.resets_at_unix_secs ?? null,
          ref_now_unix_secs: refNow,
          utc_offset_secs: effectiveOffset,
          sparkline_samples: samples,
          degraded_count: snapshot.degraded_count,
          bottleneck_stale: fresh.bottleneckTag !== null,
          other_attention: fresh.otherAttentionCount,
        },
        activeRules,
      );
    } else if (snapshot.degraded_count > 0 && fresh.attentionCount > 0) {
      text = `!${snapshot.degraded_count} ~${fresh.attentionCount}`;
    } else if (snapshot.degraded_count > 0) {
      text = `!${snapshot.degraded_count}`;
    } else if (fresh.attentionCount > 0) {
      text = `~${fresh.attentionCount}`;
    }
  }

  let trayTokenChunk: string | null = null;
  if (showTrayTokens && spendSnapshot) {
    trayTokenChunk = `${formatTokensCompact(trayTodayTokens(spendSnapshot, focus))} tok`;
    text = text ? `${text} · ${trayTokenChunk}` : trayTokenChunk;
  }

  // 3. Human explanation.
  const attnPhrase = fresh.hasNonStaleFailure ? "needing attention" : "stale";
  let explain: string;
  if (pinnedId !== null) {
    const p = pinnedAgg?.representative;
    if (!p || !pinnedAgg) {
      explain = "Pinned provider is not currently connected.";
    } else if (p.state.status === "unconfigured") {
      if (p.last_attempt && p.last_attempt.kind !== "ok") {
        const detail = p.last_attempt.detail ? ` (${p.last_attempt.detail})` : "";
        explain = `Pinned to ${p.display_name}: ${formatRefreshAttemptShort(p.last_attempt).toLowerCase()}${detail}.`;
      } else {
        explain = "Pinned provider is not currently connected.";
      }
    } else if (p.state.status === "degraded") {
      if (p.last_attempt?.kind === "disconnect_incomplete") {
        const detail = p.last_attempt.detail ? ` (${p.last_attempt.detail})` : "";
        explain = `Pinned to ${p.display_name}: disconnect incomplete${detail}.`;
      } else {
        explain = `Pinned to ${p.display_name}: currently degraded (${p.state.reason}).`;
      }
    } else {
      const pinnedTag = providerFreshnessTag(p, snapshot.captured_at_unix_secs, refNow);
      const pinnedLabel = formatFreshnessTagLabel(pinnedTag, p);
      const staleNote = pinnedLabel ? ` · ${pinnedLabel}` : "";
      const pb = pinnedAgg.bottleneck;
      const bal = summarizeProviderBalance(snapshot, p);
      explain = pb
        ? `Pinned to ${p.display_name}: tracking ${p.short_code} ${formatWindowLabel(pb.window_kind, pb.pool_label, pb.window_secs)} (${pb.used_percent}%)${staleNote}.`
        : bal
          ? `Pinned to ${p.display_name}: tracking ${bal}${staleNote}.`
          : `Pinned to ${p.display_name}: waiting for quota windows${staleNote}.`;
    }
  } else if (focus === "overall") {
    const notes: string[] = [];
    if (snapshot.degraded_count > 0) {
      notes.push(`${snapshot.degraded_count} degraded`);
    }
    if (fresh.attentionCount > 0) {
      notes.push(`${fresh.attentionCount} ${attnPhrase}`);
    }
    explain =
      notes.length > 0
        ? `All aggregates tightest short window (top) and long window (bottom), plus ${notes.join(", ")}.`
        : "All aggregates tightest short window on top pill and tightest long window on bottom pill.";
  } else if (snapshot.bottleneck) {
    const b = snapshot.bottleneck;
    const lbl = formatWindowLabel(b.window_kind, b.pool_label, b.window_secs);
    const tier =
      b.pace.kind === "exhausted"
        ? `Exhausted (${b.provider_short} ${lbl})`
        : b.pace.kind === "burning_hot"
          ? `Burning hot (${b.provider_short} ${lbl}, ${formatPaceVerdict(b.pace, b.used_percent / 100)})`
          : b.pace.kind === "on_pace"
            ? `On pace (${b.provider_short} ${lbl}, ${b.used_percent}% used)`
            : b.resets_in_secs !== null ||
                (b.resets_at_unix_secs !== null && b.resets_at_unix_secs !== undefined)
              ? `Pace unknown (${b.provider_short} ${lbl}, ${b.used_percent}% used)`
              : `Reset unknown (${b.provider_short} ${lbl}, ${b.used_percent}% used)`;
    const bottleneckIdx = findBottleneckProviderIndex(snapshot.providers, b);
    const bottleneckProvider = bottleneckIdx >= 0 ? snapshot.providers[bottleneckIdx] : undefined;
    const bottleneckFreshLabel = formatFreshnessTagLabel(fresh.bottleneckTag, bottleneckProvider);
    const staleNote = bottleneckFreshLabel ? ` · ${bottleneckFreshLabel}` : "";
    const degNote = snapshot.degraded_count > 0 ? ` · ${snapshot.degraded_count} degraded` : "";
    const otherHasNonStaleFailure = snapshot.providers.some(
      (p, idx) =>
        idx !== bottleneckIdx &&
        p.state.status !== "degraded" &&
        providerFreshnessTag(p, snapshot.captured_at_unix_secs, refNow) !== null &&
        p.last_attempt !== null &&
        p.last_attempt !== undefined &&
        p.last_attempt.kind !== "ok" &&
        p.last_attempt.kind !== "stale",
    );
    const otherAttnPhrase = otherHasNonStaleFailure ? "needing attention" : "stale";
    const otherNote =
      fresh.otherAttentionCount > 0 ? ` · ${fresh.otherAttentionCount} ${otherAttnPhrase}` : "";
    explain = `Auto selected ${tier}${staleNote}${degNote}${otherNote}.`;
  } else if (snapshot.degraded_count > 0) {
    const otherNote = fresh.attentionCount > 0 ? ` and ${fresh.attentionCount} ${attnPhrase}` : "";
    explain = `${snapshot.degraded_count} provider(s) degraded${otherNote}; tray surfaces anomaly count.`;
  } else if (fresh.attentionCount > 0) {
    explain = `${fresh.attentionCount} provider(s) ${attnPhrase}; tray surfaces anomaly count.`;
  } else {
    const bal = summarizeTrayBalanceTitle(snapshot);
    explain = bal
      ? `Auto showing ${bal} credit balance.`
      : "Connect a provider or use a local CLI to populate live menu bar telemetry.";
  }

  if (showTrayTokens) {
    explain =
      trayTokenChunk !== null
        ? `${explain} Today's tokens (${trayTokenChunk}) shown alongside quota.`
        : `${explain} Today's tokens appear once local usage finishes scanning.`;
  }

  return { top, bottom, degradedCount, text, explain };
}

function unifiedProviderSubtitle(
  provider: ProviderSnapshot,
  connector: WebConnectorStatus | undefined,
): { text: string; warn: boolean } {
  if (connector?.state.kind === "signing_in") {
    return { text: `Signing in at ${connector.site_label}…`, warn: false };
  }
  if (connector?.state.kind === "needs_attention") {
    return { text: connector.state.reason, warn: true };
  }
  if (provider.last_attempt?.kind === "disconnect_incomplete") {
    return { text: provider.last_attempt.detail ?? "Disconnect incomplete", warn: true };
  }
  if (provider.state.status === "degraded") {
    return { text: provider.state.reason, warn: true };
  }
  if (connector?.state.kind === "connected") {
    if (connector.syncing) {
      return { text: "Syncing…", warn: false };
    }
    if (connector.state.note) {
      return { text: `${connector.site_label} · ${connector.state.note}`, warn: false };
    }
    if (provider.state.status === "active" && provider.source_health === "live_api") {
      return { text: "Live via API", warn: false };
    }
    if (provider.state.status === "active" && provider.source_health === "live_local") {
      return { text: "Live via local CLI", warn: false };
    }
    return { text: `Synced from ${connector.site_label}`, warn: false };
  }
  if (provider.state.status === "active") {
    if (provider.source_health === "snapshot_cache") {
      return { text: "Cached local telemetry", warn: false };
    }
    if (provider.source_health === "web_session") {
      return { text: "Synced from web session", warn: false };
    }
    if (provider.source_health === "browser_extension") {
      return { text: "Synced from browser", warn: false };
    }
    if (provider.source_health === "live_api") {
      return { text: "Live via API", warn: false };
    }
    return { text: "Live via local CLI", warn: false };
  }
  return {
    text: connector ? `Not connected · ${connector.site_label}` : "Not connected",
    warn: false,
  };
}

type ProviderBudgetKind = "local_budget" | "credit_balance" | "custom_credit_balance" | null;

function providerBudgetKind(
  providerId: ProviderId,
  accounts: readonly ProviderSnapshot[],
): ProviderBudgetKind {
  const isCustom = providerId.startsWith("custom:");
  if (!isCustom) {
    const hasLocalBudgetWindow = accounts.some(
      (provider) =>
        provider.state.status === "active" &&
        provider.state.windows.some((w) => isLocalBudgetWindow(provider.id, w)),
    );
    if (hasLocalBudgetWindow) {
      return "local_budget";
    }
  }
  if (accounts.some((provider) => provider.quota_model === "credit_balance")) {
    return isCustom ? "custom_credit_balance" : "credit_balance";
  }
  return null;
}

function summarizeProviderBalance(
  snapshot: DashboardSnapshot,
  provider: ProviderSnapshot,
): string | null {
  if (provider.state.status !== "active" || !provider.credit_balances?.length) {
    return null;
  }
  const positive = provider.credit_balances.find(
    (b) => b.remaining !== null && b.remaining !== undefined && b.remaining > 0,
  );
  const firstNumeric = provider.credit_balances.find(
    (b) => b.remaining !== null && b.remaining !== undefined,
  );
  const chosen = positive ?? firstNumeric;
  const val =
    chosen?.remaining !== null && chosen?.remaining !== undefined
      ? formatCurrencyBalance(chosen.currency, chosen.remaining)
      : "verified";
  const multiAccount = snapshot.providers.filter((other) => other.id === provider.id).length > 1;
  const label =
    multiAccount && provider.account_label
      ? `${provider.short_code} (${provider.account_label})`
      : provider.short_code;
  return `${label} ${val}`;
}

function summarizeTrayBalanceTitle(snapshot: DashboardSnapshot): string | null {
  const positive = snapshot.providers.find(
    (p) =>
      p.state.status === "active" &&
      p.credit_balances?.some(
        (b) => b.remaining !== null && b.remaining !== undefined && b.remaining > 0,
      ),
  );
  if (positive) {
    return summarizeProviderBalance(snapshot, positive);
  }
  const numeric = snapshot.providers.find(
    (p) =>
      p.state.status === "active" &&
      p.credit_balances?.some((b) => b.remaining !== null && b.remaining !== undefined),
  );
  if (numeric) {
    return summarizeProviderBalance(snapshot, numeric);
  }
  const verified = snapshot.providers.find(
    (p) => p.state.status === "active" && (p.credit_balances?.length ?? 0) > 0,
  );
  return verified ? summarizeProviderBalance(snapshot, verified) : null;
}

function providerCreditHint(providerId: ProviderId, accounts: readonly ProviderSnapshot[]): string {
  const hasMonetaryBalance = accounts.some((provider) =>
    provider.credit_balances?.some((b) => b.remaining !== null && b.remaining !== undefined),
  );
  const hasActiveBalanceWindow = accounts.some(
    (provider) =>
      provider.state.status === "active" &&
      provider.state.windows.some((w) => w.kind === "balance"),
  );
  const hasNonBalanceWindow = accounts.some(
    (provider) =>
      provider.state.status === "active" &&
      provider.state.windows.some((w) => w.kind !== "balance"),
  );
  const isVerifiedOnly = accounts.some(
    (provider) =>
      provider.state.status === "active" &&
      (provider.source_health === "live_api" || provider.source_health === "snapshot_cache") &&
      provider.credit_balances?.some(
        (b) => (b.remaining === null || b.remaining === undefined) && Boolean(b.note),
      ),
  );
  const suffix = providerSupportsLocalBudget(providerId)
    ? " Use `pace budget set` to track an extra local daily or monthly cap."
    : "";
  if (hasNonBalanceWindow) {
    return `Provider-reported budget window.${suffix}`;
  }
  if (hasMonetaryBalance || hasActiveBalanceWindow) {
    return `Provider-reported credit balance.${suffix}`;
  }
  if (isVerifiedOnly) {
    return `API key verified; set a key limit on the provider for a quota meter.${suffix}`;
  }
  return `Connect an API key or wait for a balance check.${suffix}`;
}

/** Why an account is not reporting, or `null` when it is active. */
function accountProblem(provider: ProviderSnapshot): string | null {
  if (provider.state.status === "active") {
    return null;
  }
  if (provider.last_attempt?.kind === "disconnect_incomplete") {
    return provider.last_attempt.detail ?? "Disconnect incomplete — click Disconnect to retry";
  }
  return provider.state.status === "degraded" ? provider.state.reason : provider.state.hint;
}

function pathOrOriginLabel(provider: ProviderSnapshot): string {
  if (provider.detected_path) {
    return provider.detected_path;
  }
  if (provider.source_health === "browser_extension") {
    return "browser extension";
  }
  if (provider.source_health === "web_session") {
    return "web session";
  }
  return "not detected";
}

function formatDemoActivityReadout(samples: readonly number[], index: number | null): string {
  const total = samples.length;
  if (total === 0) return "No samples";
  const resolved = index === null ? total - 1 : Math.max(0, Math.min(total - 1, index));
  const val = Math.round(samples[resolved] ?? 0);
  const stamp = resolved >= total - 1 ? "Latest" : `Bucket ${resolved + 1}/${total}`;
  return `${stamp} · ${val}% of peak`;
}

export function SettingsWindow(props: SettingsWindowProps) {
  const [searchQuery, setSearchQuery] = createSignal("");
  let currentSearchQuery = "";
  const [aboutOpen, setAboutOpen] = createSignal(false);
  const [demoIndex, setDemoIndex] = createSignal<number | null>(null);
  const [localInstalling, setLocalInstalling] = createSignal(false);
  const [localStatus, setLocalStatus] = createSignal<string | null>(null);
  let aboutBtnRef: HTMLButtonElement | undefined;
  const compactQuery =
    typeof window !== "undefined" && typeof window.matchMedia === "function"
      ? window.matchMedia("(max-width: 560px)")
      : null;
  const [compactSettings, setCompactSettings] = createSignal<boolean>(
    compactQuery ? compactQuery.matches : Boolean(props.onBack),
  );
  if (compactQuery) {
    const onCompactChange = (event: MediaQueryListEvent) => {
      const restoreAboutFocus =
        typeof document !== "undefined" &&
        aboutBtnRef !== undefined &&
        document.activeElement === aboutBtnRef;
      setCompactSettings(event.matches);
      if (restoreAboutFocus) {
        flush();
        aboutBtnRef?.focus();
      }
    };
    compactQuery.addEventListener?.("change", onCompactChange);
    onCleanup(() => {
      compactQuery.removeEventListener?.("change", onCompactChange);
    });
  }
  let localInstallingRef = false;
  let mainRef: HTMLElement | undefined;
  let tablistRef: HTMLElement | undefined;
  let searchRef: HTMLInputElement | undefined;
  let addRuleBtnRef: HTMLButtonElement | undefined;

  const isMacosNativeOverlay = () =>
    isTauriRuntime() && props.uiAppearance.host_platform === "macos";

  const filteredNavItems = createMemo(() => navItemsMatching(searchQuery()));
  const visibleTab = () => (filteredNavItems().length > 0 ? props.activeTab : null);

  // If external navigation (e.g. `pace://settings-tab`) targets a category hidden by an active
  // search query — including the already-active category — clear the search to reveal it.
  createEffect(
    () => [props.activeTab, props.externalNavNonce ?? 0] as const,
    ([tab]) => {
      if (!navItemsMatching(currentSearchQuery).some((item) => item.id === tab)) {
        currentSearchQuery = "";
        setSearchQuery("");
      }
    },
    { defer: true },
  );

  const handleSearchInput = (raw: string) => {
    currentSearchQuery = raw;
    setSearchQuery(raw);
    const matches = navItemsMatching(raw);
    const first = matches[0];
    if (first && !matches.some((m) => m.id === props.activeTab)) {
      props.onChangeTab(first.id);
    }
  };

  const activeProviders = createMemo(() =>
    props.snapshot.providers.filter(
      (p): p is ProviderSnapshot & { state: { status: "active" } } => p.state.status === "active",
    ),
  );

  const providerGroups = createMemo(() => {
    const groups = new Map<
      ProviderId,
      { id: ProviderId; primary: ProviderSnapshot; accounts: ProviderSnapshot[] }
    >();
    const order: Array<{
      id: ProviderId;
      primary: ProviderSnapshot;
      accounts: ProviderSnapshot[];
    }> = [];
    for (const provider of props.snapshot.providers) {
      const existing = groups.get(provider.id);
      if (existing) {
        existing.accounts.push(provider);
      } else {
        const entry = { id: provider.id, primary: provider, accounts: [provider] };
        groups.set(provider.id, entry);
        order.push(entry);
      }
    }
    for (const entry of order) {
      const preferred =
        entry.accounts.find((p) => p.account_active === true && p.state.status === "active") ??
        entry.accounts.find((p) => p.state.status === "active") ??
        entry.accounts.find((p) => p.account_active === true && p.state.status === "degraded") ??
        entry.accounts.find((p) => p.state.status === "degraded") ??
        entry.accounts.find((p) => p.account_active === true) ??
        entry.accounts[0];
      if (preferred) {
        entry.primary = preferred;
      }
    }
    return order;
  });
  const providerGroupById = createMemo(() => {
    const map = new Map<
      ProviderId,
      { id: ProviderId; primary: ProviderSnapshot; accounts: ProviderSnapshot[] }
    >();
    for (const g of providerGroups()) {
      map.set(g.id, g);
    }
    return map;
  });
  const providerGroupIds = createMemo<ReadonlyArray<ProviderId>>(() =>
    providerGroups().map((g) => g.id),
  );

  const webConnectors = () => props.setupStatus?.web_connectors ?? [];
  const connectorByProvider = createMemo(() => {
    const map = new Map<ProviderId, WebConnectorStatus>();
    for (const item of webConnectors()) {
      map.set(item.provider, item);
    }
    return map;
  });

  const diagnosticAccounts = createMemo(() =>
    providerGroups().flatMap((g) =>
      g.accounts.filter(
        (p) => g.accounts.length > 1 || p.detected_path !== null || p.state.status !== "active",
      ),
    ),
  );
  const diagnosticName = (provider: ProviderSnapshot) =>
    (providerGroupById().get(provider.id)?.accounts.length ?? 0) > 1
      ? `${provider.display_name} · ${provider.account_label ?? "Account"}`
      : provider.display_name;

  // Connected-only Allowance Focus options (deduplicated by ProviderId; plus current pinned value if offline).
  const trayFocusOptions = createMemo((): ReadonlyArray<{ value: TrayFocus; label: string }> => {
    const opts: Array<{ value: TrayFocus; label: string }> = [
      { value: "auto", label: "Auto" },
      { value: "overall", label: "All" },
    ];
    const seen = new Set<ProviderId>();
    for (const p of activeProviders()) {
      if (seen.has(p.id)) {
        continue;
      }
      seen.add(p.id);
      opts.push({ value: providerIdToTrayFocus(p.id), label: p.short_code });
    }
    const current = props.uiAppearance.tray_focus;
    if (current !== "auto" && current !== "overall" && !opts.some((opt) => opt.value === current)) {
      const fallbackProv = props.snapshot.providers.find(
        (p) => providerIdToTrayFocus(p.id) === current,
      );
      opts.push({
        value: current,
        label: fallbackProv ? fallbackProv.short_code : providerShortCode(current),
      });
    }
    return opts;
  });

  const menuBarRules = () => props.uiAppearance.menu_bar_rules;

  const menuBarPreview = createMemo(() =>
    computeTrayPreview(
      props.snapshot,
      props.uiAppearance.tray_title_supported ? props.uiAppearance.menu_bar_display : "icon_only",
      props.uiAppearance.tray_focus,
      props.snapshot.evaluated_at_unix_secs ?? props.snapshot.captured_at_unix_secs,
      props.uiAppearance.tray_title_supported && props.uiAppearance.show_tray_tokens,
      props.spendSnapshot ?? null,
      menuBarRules(),
    ),
  );

  const customRuleIndices = createMemo(() =>
    Array.from({ length: menuBarRules().length }, (_, idx) => idx),
  );

  const updateMenuBarRule = (index: number, change: Partial<MenuBarLayoutRule>) => {
    props.onEditMenuBarRules((rules) =>
      rules.map((rule, i) => (i === index ? { ...rule, ...change } : rule)),
    );
  };

  const moveMenuBarRule = (index: number, direction: "up" | "down") => {
    const target = direction === "up" ? index - 1 : index + 1;
    props.onEditMenuBarRules((rules) => {
      const next = [...rules];
      const moved = next[index];
      const displaced = next[target];
      if (!moved || !displaced) return rules;
      next[target] = moved;
      next[index] = displaced;
      return next;
    });
    // Rows are keyed by position, so focus has to follow the rule to its new row.
    queueMicrotask(() => {
      const row = document.querySelector(`[data-testid="menubar-rule-${target}"]`);
      const button =
        row?.querySelector<HTMLButtonElement>(`button[data-move="${direction}"]:enabled`) ??
        row?.querySelector<HTMLButtonElement>("button[data-move]:enabled");
      button?.focus({ preventScroll: true });
    });
  };

  const addMenuBarRule = () => {
    props.onEditMenuBarRules((rules) =>
      rules.length >= MAX_MENU_BAR_RULES ? rules : [...rules, nextDefaultRule(rules)],
    );
  };

  const removeMenuBarRule = (index: number) => {
    props.onEditMenuBarRules((rules) => rules.filter((_, i) => i !== index));
    queueMicrotask(() => {
      const remaining = menuBarRules().length;
      if (index < remaining) return;
      const target =
        remaining > 0
          ? document.querySelector<HTMLButtonElement>(
              `[data-testid="menubar-rule-${remaining - 1}"] button[aria-label="Remove rule ${remaining}"]`,
            )
          : addRuleBtnRef;
      if (target?.isConnected) {
        target.focus({ preventScroll: true });
      }
    });
  };

  const resetMenuBarRules = () => {
    props.onEditMenuBarRules(defaultMenuBarRules);
  };

  const appearancePreviewSource = createMemo(() => {
    const active = activeProviders();
    const bottleneckIdx = props.snapshot.bottleneck
      ? findBottleneckProviderIndex(active, props.snapshot.bottleneck)
      : -1;
    const bottleneckProvider = bottleneckIdx >= 0 ? active[bottleneckIdx] : undefined;
    const live =
      (bottleneckProvider && bottleneckProvider.state.windows.length > 0
        ? bottleneckProvider
        : undefined) ??
      active.find((p) => p.state.windows.length > 0 && p.state.sparkline.length >= 4) ??
      active.find((p) => p.state.windows.length > 0);
    if (live) {
      const refNow = props.snapshot.evaluated_at_unix_secs ?? props.snapshot.captured_at_unix_secs;
      let bestWin = live.state.windows[0] ?? DEMO_PREVIEW_WINDOW;
      let bestKey = bottleneckSortKey(bestWin, refNow);
      for (const win of live.state.windows.slice(1)) {
        const key = bottleneckSortKey(win, refNow);
        if (compareSortKeys(key, bestKey) > 0) {
          bestWin = win;
          bestKey = key;
        }
      }
      const hasLiveTrace = live.state.sparkline.length >= 2;
      return {
        providerId: live.id as ProviderId | null,
        providerName: live.display_name,
        planLabel: live.state.plan_label,
        window: bestWin,
        refNow,
        samples: hasLiveTrace ? live.state.sparkline : DEMO_TRACE,
        isSampleProvider: false,
        isSampleTrace: !hasLiveTrace,
        severity: paceBurnSeverity(bestWin.pace),
      };
    }
    return {
      providerId: null as ProviderId | null,
      providerName: "Claude",
      planLabel: "Sample allowance",
      window: DEMO_PREVIEW_WINDOW,
      refNow: undefined as number | undefined,
      samples: DEMO_TRACE,
      isSampleProvider: true,
      isSampleTrace: true,
      severity: "warn" as BurnSeverity,
    };
  });

  createEffect(
    () => appearancePreviewSource().samples.length,
    (len) => {
      setDemoIndex((cur) => {
        if (cur === null || len === 0) {
          return null;
        }
        return Math.max(0, Math.min(len - 1, cur));
      });
    },
  );

  // Reset scrubbed preview bucket and scroll position whenever switching Settings categories.
  createEffect(
    () => props.activeTab,
    (tab) => {
      if (tab !== "appearance") {
        setDemoIndex(null);
      }
      if (mainRef) {
        mainRef.scrollTop = 0;
      }
      // In the narrow layout the categories are a horizontal strip, so keep the active one in view.
      tablistRef
        ?.querySelector<HTMLElement>(`#settings-tab-${tab}`)
        ?.scrollIntoView?.({ block: "nearest", inline: "nearest" });
    },
  );

  // Scroll the settings pane to the top when a new status or preference-error banner appears so it is never offscreen.
  createEffect(
    () => [props.setupMessage, props.prefErrorMessage] as const,
    ([setupMsg, prefErr]) => {
      if ((setupMsg || prefErr) && mainRef) {
        mainRef.scrollTop = 0;
      }
    },
  );

  const demoReadout = () =>
    formatDemoActivityReadout(appearancePreviewSource().samples, demoIndex());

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

  createEffect(
    () => props.updateInstallState,
    (state) => {
      if (state) {
        setLocalStatus(null);
      }
    },
  );

  const noticeResetKey = createMemo(() => {
    const notice = props.updateNotice;
    return notice
      ? `${notice.latest_version}|${String(notice.restart_required)}|${String(notice.in_app_update_ready)}`
      : "";
  });

  createEffect(
    () => noticeResetKey(),
    () => {
      setLocalStatus(null);
    },
  );

  const handleInstallUpdate = async (): Promise<void> => {
    if (localInstallingRef || (props.updateInstallState?.installing ?? false)) return;
    localInstallingRef = true;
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
      setLocalStatus(raw.trim() || "Failed to install update");
    } finally {
      localInstallingRef = false;
      setLocalInstalling(false);
    }
  };

  const cliLink = () => props.setupStatus?.cli_link;

  const lightSwatch = createMemo(() =>
    swatchTokensFor(props.uiAppearance.effective_theme, props.uiAppearance.palette, "light"),
  );
  const darkSwatch = createMemo(() =>
    swatchTokensFor(props.uiAppearance.effective_theme, props.uiAppearance.palette, "dark"),
  );

  // Resolve menu bar preview colors from the actual native tray color mode (system taskbar
  // appearance on Windows/Linux, pure AppKit template monochrome on macOS), matching
  // `apps/desktop/src/tray_icon.rs::monochrome_pixel` independent of Pace's app theme override.
  const trayColorMode = () => props.uiAppearance.tray_color_mode;
  const isTemplateTrayPreview = () => trayColorMode() === "template";
  const trayPreviewPalette = createMemo(() => {
    const mode = trayColorMode();
    if (mode === "template") {
      return {
        barBg: "var(--menubar-bg)",
        textColor: "var(--ink)",
        slashBackdrop: "var(--menubar-bg)",
        neutral: "currentColor",
        warn: "currentColor",
        crit: "currentColor",
      };
    }
    if (mode === "dark_bar") {
      return {
        barBg: "rgba(248, 248, 251, 0.92)",
        textColor: "#1d1d1f",
        slashBackdrop: "#f8f8fb",
        neutral: "#1d1d1f",
        warn: "#9e5c04",
        crit: "#d13834",
      };
    }
    return {
      barBg: "rgba(24, 24, 27, 0.92)",
      textColor: "#f5f5f7",
      slashBackdrop: "#18181b",
      neutral: "#f5f5f7",
      warn: "#e5a23c",
      crit: "#f4726c",
    };
  });

  // Match apps/desktop/src/tray_icon.rs borderless dual-track (`<= 0.01` suppresses fill and tints
  // amber/crimson empty tracks on non-macOS hosts; `>= 0.95` fills full track; `null` renders an idle
  // hairline capsule; macOS renders pure AppKit template monochrome).
  const pillTrackStyle = (pill: PreviewPill) => {
    const pal = trayPreviewPalette();
    if (pill.remaining === null) {
      return {
        background: "transparent",
        border: `1px solid color-mix(in srgb, ${pal.neutral} 50%, transparent)`,
      };
    }
    if (!isTemplateTrayPreview() && pill.severity === "crit") {
      return {
        background: `color-mix(in srgb, ${pal.crit} 55%, transparent)`,
      };
    }
    if (!isTemplateTrayPreview() && pill.severity === "warn" && pill.remaining <= 0.01) {
      return {
        background: `color-mix(in srgb, ${pal.warn} 55%, transparent)`,
      };
    }
    return {
      background: `color-mix(in srgb, ${pal.neutral} 30%, transparent)`,
    };
  };

  const pillFillStyle = (pill: PreviewPill) => {
    if (pill.remaining === null || pill.remaining <= 0.01) {
      return { width: "0%", background: "transparent" };
    }
    const pal = trayPreviewPalette();
    const widthPct = pill.remaining >= 0.95 ? 100 : Math.max(6, Math.round(pill.remaining * 100));
    return {
      width: `${widthPct}%`,
      background: isTemplateTrayPreview()
        ? pal.neutral
        : pill.severity === "crit"
          ? pal.crit
          : pill.severity === "warn"
            ? pal.warn
            : pal.neutral,
    };
  };

  const previewOfflineSlash = createMemo(() => {
    const p = menuBarPreview();
    return showsOfflineSlash(p.top, p.bottom, p.degradedCount);
  });

  const previewDegradedPip = createMemo(() => {
    const p = menuBarPreview();
    return showsDegradedPip(p.top, p.bottom, p.degradedCount);
  });

  const renderSidebarFoot = () => (
    <div
      class="pace-s-foot mt-auto flex items-center justify-between border-t px-1.5 pt-2 text-[11px]"
      style={{ "border-color": "var(--rule)", color: "var(--muted)" }}
    >
      <span>Pace {props.uiAppearance.app_version}</span>
      <button
        ref={(el) => {
          aboutBtnRef = el;
        }}
        type="button"
        onClick={() => setAboutOpen(true)}
        class="pace-foot-link cursor-pointer px-1.5 py-0.5 text-[11px]"
      >
        About
      </button>
    </div>
  );

  return (
    <div class="pace-settings-win" data-macos-overlay={isMacosNativeOverlay() ? "true" : "false"}>
      <Show when={isMacosNativeOverlay()}>
        <div data-tauri-drag-region="" class="pace-s-drag-sidebar" aria-hidden="true" />
        <div data-tauri-drag-region="" class="pace-s-drag-pane" aria-hidden="true" />
      </Show>

      <aside class="pace-s-sidebar" aria-label="Settings navigation">
        <div class="pace-s-brand mb-2 flex items-center gap-2 px-1">
          <PaceMark variant={props.uiAppearance.app_icon} size="sm" />
          <span class="text-[13px] font-semibold tracking-tight">pace</span>
        </div>

        <Show when={props.onBack}>
          <button
            type="button"
            onClick={() => props.onBack?.()}
            class="pace-foot-link pace-s-back mb-1.5 self-start cursor-pointer text-left"
          >
            ← Back to Popover
          </button>
        </Show>

        <Show when={compactSettings()}>{renderSidebarFoot()}</Show>

        <input
          ref={(el) => {
            searchRef = el;
          }}
          type="search"
          value={searchQuery()}
          onInput={(e) => handleSearchInput(e.currentTarget.value)}
          onKeyDown={(e) => {
            // First Escape clears the query; with nothing to clear it reaches App and closes Settings.
            if (e.key !== "Escape" || e.currentTarget.value === "") return;
            e.preventDefault();
            e.stopPropagation();
            handleSearchInput("");
          }}
          placeholder="Search Settings"
          aria-label="Search Settings"
          class="pace-s-search"
        />

        <div
          ref={(el) => {
            tablistRef = el;
          }}
          role="tablist"
          aria-orientation="vertical"
          aria-label="Settings categories"
          class="flex flex-col gap-0.5"
        >
          <For each={filteredNavItems()}>
            {(item, index) => (
              <button
                type="button"
                role="tab"
                id={`settings-tab-${item.id}`}
                aria-selected={props.activeTab === item.id ? "true" : "false"}
                aria-controls={`settings-panel-${item.id}`}
                tabindex={props.activeTab === item.id ? 0 : -1}
                onClick={() => {
                  props.onChangeTab(item.id);
                }}
                onKeyDown={(event) => {
                  const items = filteredNavItems();
                  if (items.length === 0) return;
                  let nextIdx = -1;
                  if (event.key === "ArrowDown" || event.key === "ArrowRight") {
                    nextIdx = (index() + 1) % items.length;
                  } else if (event.key === "ArrowUp" || event.key === "ArrowLeft") {
                    nextIdx = (index() - 1 + items.length) % items.length;
                  } else if (event.key === "Home") {
                    nextIdx = 0;
                  } else if (event.key === "End") {
                    nextIdx = items.length - 1;
                  } else {
                    return;
                  }
                  event.preventDefault();
                  const nextItem = items[nextIdx];
                  if (!nextItem) return;
                  props.onChangeTab(nextItem.id);
                  const list = event.currentTarget.closest('[role="tablist"]');
                  list?.querySelectorAll<HTMLElement>('[role="tab"]').item(nextIdx)?.focus();
                }}
                class="pace-s-nav-btn cursor-pointer"
              >
                <SettingsCategoryIcon tab={item.id} />
                <span class="truncate">{item.label}</span>
              </button>
            )}
          </For>
        </div>

        <Show when={!compactSettings()}>{renderSidebarFoot()}</Show>
      </aside>

      <main
        ref={(el) => {
          mainRef = el;
        }}
        class="pace-s-body"
        aria-label="Settings content"
      >
        <Show when={props.prefErrorMessage}>
          {(msg) => (
            <div
              role="alert"
              aria-label="Preference save error"
              class="mb-3 flex items-start justify-between gap-2 rounded-lg border px-2.5 py-1.5 text-xs break-words [overflow-wrap:anywhere]"
              style={{
                "border-color": "var(--warn)",
                "background-color": "var(--group)",
                color: "var(--warn)",
              }}
            >
              <span>{msg()}</span>
              <Show when={props.onDismissPrefError}>
                <button
                  type="button"
                  aria-label="Dismiss preference error"
                  onClick={() => props.onDismissPrefError?.()}
                  class="min-h-5 shrink-0 cursor-pointer rounded px-1 text-[11px]"
                  style={{ color: "var(--muted)" }}
                >
                  ×
                </button>
              </Show>
            </div>
          )}
        </Show>

        <Show when={props.setupMessage}>
          {(msg) => (
            <p
              role="status"
              aria-live="polite"
              aria-label="Setup status"
              class="mb-3 rounded-lg border px-2.5 py-1.5 text-xs break-words [overflow-wrap:anywhere]"
              style={{
                "border-color": "var(--rule)",
                "background-color": "var(--group)",
                color: "var(--ink)",
              }}
            >
              {msg()}
            </p>
          )}
        </Show>

        <Show when={visibleTab() === null}>
          <div
            data-testid="settings-search-empty"
            class="flex flex-col items-center gap-1.5 px-4 py-14 text-center text-xs"
            style={{ color: "var(--muted)" }}
          >
            <p
              role="status"
              class="max-w-full text-[13px] font-medium break-words [overflow-wrap:anywhere]"
              style={{ color: "var(--ink)" }}
            >
              No settings match “{searchQuery().trim()}”
            </p>
            <p>Try a provider name, “theme” or “notifications”.</p>
            <button
              type="button"
              onClick={() => {
                handleSearchInput("");
                searchRef?.focus();
              }}
              class="pace-btn mt-1.5 min-h-6 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium"
            >
              Clear search
            </button>
          </div>
        </Show>

        {/* APPEARANCE */}
        <Show when={visibleTab() === "appearance"}>
          <div
            id="settings-panel-appearance"
            role="tabpanel"
            aria-labelledby="settings-tab-appearance"
          >
            <h1 class="mb-3.5 text-[15px] font-semibold tracking-tight">Appearance</h1>

            <div
              class="pace-live-well pace-appearance-preview mt-0 mb-3.5"
              data-testid="appearance-live-preview"
            >
              <div class="mb-1.5 flex items-center justify-between gap-2">
                <div class="flex min-w-0 items-center gap-1.5 text-xs font-semibold">
                  <Show when={appearancePreviewSource().providerId}>
                    {(id) => (
                      <span style={{ color: "var(--muted)" }}>
                        <ProviderGlyph id={id()} class="h-3.5 w-3.5" />
                      </span>
                    )}
                  </Show>
                  <span class="truncate" style={{ color: "var(--ink)" }}>
                    {appearancePreviewSource().planLabel}
                  </span>
                </div>
                <span class="shrink-0 text-[10.5px]" style={{ color: "var(--muted)" }}>
                  {appearancePreviewSource().isSampleProvider ? "Sample preview" : "Live preview"}
                </span>
              </div>

              <BulletBar
                providerName={appearancePreviewSource().providerName}
                window={appearancePreviewSource().window}
                nowUnix={appearancePreviewSource().refNow}
              />

              <div class="mt-2 border-t pt-2" style={{ "border-color": "var(--rule)" }}>
                <div class="mb-1 flex items-baseline justify-between gap-2 text-[11px]">
                  <strong class="font-semibold" style={{ color: "var(--ink)" }}>
                    {appearancePreviewSource().isSampleTrace
                      ? "Sample activity trend"
                      : "Activity trend"}
                  </strong>
                  <span class="tabular-nums" style={{ color: "var(--muted)" }}>
                    {demoReadout()}
                  </span>
                </div>
                <BurnScrubber
                  samples={appearancePreviewSource().samples}
                  severity={appearancePreviewSource().severity}
                  label="Appearance preview trace"
                  heightPx={46}
                  onIndexChange={(idx) => setDemoIndex(idx)}
                />
              </div>
            </div>

            <div class="pace-s-group-label">Theme &amp; Palette</div>
            <div class="pace-s-group">
              <div role="radiogroup" aria-label="Color scheme" class="pace-swatch-grid">
                <For each={SCHEME_OPTIONS}>
                  {(opt, index) => {
                    const checked = () => props.uiAppearance.color_scheme === opt.value;
                    const rovingTabIndex = () => {
                      const sel = SCHEME_OPTIONS.findIndex(
                        (o) => o.value === props.uiAppearance.color_scheme,
                      );
                      return index() === (sel >= 0 ? sel : 0) ? 0 : -1;
                    };
                    const baseTokens = () => (opt.value === "dark" ? darkSwatch() : lightSwatch());
                    return (
                      <button
                        type="button"
                        role="radio"
                        aria-checked={checked() ? "true" : "false"}
                        tabindex={rovingTabIndex()}
                        onClick={() => void props.onUpdatePreferences({ color_scheme: opt.value })}
                        onKeyDown={(e) =>
                          handleRadioGroupKeyDown(
                            e,
                            SCHEME_OPTIONS.map((o) => o.value),
                            index(),
                            (next) => void props.onUpdatePreferences({ color_scheme: next }),
                          )
                        }
                        class="pace-swatch-btn cursor-pointer"
                      >
                        <span
                          class="pace-swatch-box"
                          data-swatch={opt.value}
                          style={{ background: baseTokens().bg }}
                        >
                          <span class="pace-swatch-layer">
                            <span
                              class="pace-swatch-track"
                              style={{ background: baseTokens().track }}
                            >
                              <i
                                class="pace-swatch-fill"
                                style={{ width: "66%", background: baseTokens().bar }}
                              />
                            </span>
                            <span
                              class="pace-swatch-track"
                              style={{ background: baseTokens().track }}
                            >
                              <i
                                class="pace-swatch-fill pace-swatch-fill-accent"
                                style={{ width: "42%", background: baseTokens().accent }}
                              />
                            </span>
                          </span>
                          <Show when={opt.value === "auto"}>
                            <span
                              aria-hidden="true"
                              class="pace-swatch-layer pace-swatch-auto-dark"
                              style={{ background: darkSwatch().bg }}
                            >
                              <span
                                class="pace-swatch-track"
                                style={{ background: darkSwatch().track }}
                              >
                                <i
                                  class="pace-swatch-fill"
                                  style={{ width: "66%", background: darkSwatch().bar }}
                                />
                              </span>
                              <span
                                class="pace-swatch-track"
                                style={{ background: darkSwatch().track }}
                              >
                                <i
                                  class="pace-swatch-fill pace-swatch-fill-accent"
                                  style={{ width: "42%", background: darkSwatch().accent }}
                                />
                              </span>
                            </span>
                          </Show>
                        </span>
                        <span>{opt.label}</span>
                      </button>
                    );
                  }}
                </For>
              </div>

              <div class="pace-s-row">
                <div>
                  Palette
                  <span class="pace-s-sub">Cool Slate neutral or warm Stone tint</span>
                </div>
                <SegmentedRadioGroup
                  ariaLabel="Palette"
                  options={PALETTE_OPTIONS}
                  value={props.uiAppearance.palette}
                  onChange={(palette) => void props.onUpdatePreferences({ palette })}
                />
              </div>
            </div>

            <div class="pace-s-group-label">Popover Layout</div>
            <div class="pace-s-group">
              <div class="pace-s-row">
                <div>
                  Row density
                  <span class="pace-s-sub">Fit more allowances above the fold</span>
                </div>
                <SegmentedRadioGroup
                  ariaLabel="Row density"
                  options={DENSITY_OPTIONS}
                  value={props.uiAppearance.density}
                  onChange={(density) => void props.onUpdatePreferences({ density })}
                />
              </div>

              <div class="pace-s-row">
                <div>
                  Default view
                  <span class="pace-s-sub">Keep all providers in one scrollable list</span>
                </div>
                <SegmentedRadioGroup
                  ariaLabel="Default popover layout"
                  options={LAYOUT_OPTIONS}
                  value={props.uiAppearance.default_layout}
                  onChange={(default_layout) => void props.onUpdatePreferences({ default_layout })}
                />
              </div>

              <div class="pace-s-row">
                <div>
                  Today&apos;s usage strip
                  <span class="pace-s-sub">
                    Opt-in daily tokens &amp; API-estimate line in the popover (off by default)
                  </span>
                </div>
                <button
                  type="button"
                  role="switch"
                  aria-label="Show today's spend in popover"
                  aria-checked={props.uiAppearance.show_popover_spend ? "true" : "false"}
                  onClick={() =>
                    void props.onUpdatePreferences({
                      show_popover_spend: !props.uiAppearance.show_popover_spend,
                    })
                  }
                  class="pace-switch shrink-0 cursor-pointer"
                >
                  <span class="pace-switch-thumb" aria-hidden="true" />
                </button>
              </div>
            </div>

            <p class="pace-s-note">
              Healthy bars stay calm monochrome. Amber and crimson appear only when a window burns
              ahead of elapsed time or hits 100%.
            </p>
          </div>
        </Show>

        {/* MENU BAR */}
        <Show when={visibleTab() === "menubar"}>
          <div id="settings-panel-menubar" role="tabpanel" aria-labelledby="settings-tab-menubar">
            <h1 class="mb-3.5 text-[15px] font-semibold tracking-tight">Menu Bar</h1>

            <div class="pace-live-well mt-0">
              <div class="mb-1.5 text-[11px]" style={{ color: "var(--muted)" }}>
                Live menu bar preview
              </div>
              <div
                class="pace-menubar-preview"
                data-tray-mode={trayColorMode()}
                style={{
                  "background-color": trayPreviewPalette().barBg,
                  color: trayPreviewPalette().textColor,
                }}
              >
                <span class="shrink-0 opacity-75">Pace</span>
                <span class="inline-flex min-w-0 items-center gap-1.5 font-medium">
                  <span
                    class="relative inline-flex w-[18px] shrink-0 flex-col gap-[3.5px] py-[2px]"
                    aria-hidden="true"
                  >
                    <span
                      class="pace-tray-track block h-[4.5px] overflow-hidden rounded-full"
                      style={pillTrackStyle(menuBarPreview().top)}
                    >
                      <i
                        data-testid="tray-pill-top"
                        class="pace-tray-fill block h-full rounded-full"
                        style={pillFillStyle(menuBarPreview().top)}
                      />
                    </span>
                    <span class="flex items-center gap-[1.5px]">
                      <span
                        class="pace-tray-track block h-[2.5px] min-w-0 flex-1 overflow-hidden rounded-full"
                        style={pillTrackStyle(menuBarPreview().bottom)}
                      >
                        <i
                          data-testid="tray-pill-bottom"
                          class="pace-tray-fill block h-full rounded-full"
                          style={pillFillStyle(menuBarPreview().bottom)}
                        />
                      </span>
                      <Show when={previewDegradedPip()}>
                        <i
                          data-testid="tray-degraded-pip"
                          class="pace-tray-pip block h-[2.5px] w-[2.5px] shrink-0 rounded-full"
                          style={{
                            background: isTemplateTrayPreview()
                              ? trayPreviewPalette().neutral
                              : trayPreviewPalette().crit,
                          }}
                        />
                      </Show>
                    </span>
                    <Show when={previewOfflineSlash()}>
                      <svg
                        data-testid="tray-alert-slash"
                        viewBox="0 0 22 18"
                        class="pointer-events-none absolute top-1/2 left-0 h-[15px] w-[18px] -translate-y-1/2"
                      >
                        <line
                          class="pace-tray-slash-bg"
                          x1="6"
                          y1="15.5"
                          x2="16"
                          y2="2.5"
                          stroke={trayPreviewPalette().slashBackdrop}
                          stroke-width="3.2"
                          stroke-linecap="round"
                        />
                        <line
                          class="pace-tray-slash-fg"
                          x1="6"
                          y1="15.5"
                          x2="16"
                          y2="2.5"
                          stroke={
                            isTemplateTrayPreview()
                              ? trayPreviewPalette().neutral
                              : trayPreviewPalette().crit
                          }
                          stroke-width="1.6"
                          stroke-linecap="round"
                        />
                      </svg>
                    </Show>
                  </span>
                  <span class="truncate tabular-nums" title={menuBarPreview().text || undefined}>
                    {menuBarPreview().text || "(icon only)"}
                  </span>
                </span>
              </div>
              <p
                class="mt-2 mb-0 text-[11px] break-words [overflow-wrap:anywhere]"
                style={{ color: "var(--muted)" }}
              >
                {menuBarPreview().explain}
              </p>
            </div>

            <div class="pace-s-group-label">Taskbar display</div>
            <div class="pace-s-group">
              <Show when={props.uiAppearance.tray_title_supported}>
                <div class="pace-s-row">
                  <div>Menu bar format</div>
                  <SegmentedRadioGroup
                    ariaLabel="Menu bar display"
                    options={MENU_BAR_OPTIONS}
                    value={props.uiAppearance.menu_bar_display}
                    onChange={(menu_bar_display) =>
                      void props.onUpdatePreferences({ menu_bar_display })
                    }
                  />
                </div>

                <Show when={props.uiAppearance.menu_bar_display === "custom"}>
                  <div class="pace-s-row-stacked" data-testid="menubar-rules-composer">
                    <div class="flex items-center justify-between gap-2">
                      <div>
                        Conditional rules
                        <span class="pace-s-sub">
                          Evaluate up to {MAX_MENU_BAR_RULES} rules in order; matching tokens join
                          with ·
                        </span>
                      </div>
                      <div class="flex shrink-0 items-center gap-1.5">
                        <button
                          type="button"
                          onClick={resetMenuBarRules}
                          class="pace-btn-subtle cursor-pointer px-2 py-1 text-[11px]"
                        >
                          Defaults
                        </button>
                        <button
                          ref={(el) => {
                            addRuleBtnRef = el;
                          }}
                          type="button"
                          onClick={addMenuBarRule}
                          disabled={menuBarRules().length >= MAX_MENU_BAR_RULES}
                          class="pace-btn cursor-pointer px-2.5 py-1 text-[11px] font-medium disabled:cursor-not-allowed disabled:opacity-45"
                        >
                          Add rule
                        </button>
                      </div>
                    </div>

                    <Show
                      when={menuBarRules().length > 0}
                      fallback={
                        <div class="text-[11px]" style={{ color: "var(--muted)" }}>
                          No conditional rules configured. Menu bar shows icon only until a rule is
                          added.
                        </div>
                      }
                    >
                      <div class="flex flex-col gap-1.5">
                        <For each={customRuleIndices()}>
                          {(ruleIdx) => {
                            const rule = () => menuBarRules()[ruleIdx];
                            return (
                              <Show when={rule()}>
                                {(currentRule) => (
                                  <div
                                    class="pace-rule-row"
                                    data-testid={`menubar-rule-${ruleIdx}`}
                                  >
                                    <select
                                      aria-label={`Rule ${ruleIdx + 1} token`}
                                      class="pace-s-select flex-1"
                                      value={currentRule().token}
                                      onChange={(event) => {
                                        const token = event.currentTarget.value as MenuBarToken;
                                        updateMenuBarRule(ruleIdx, {
                                          token,
                                        });
                                      }}
                                    >
                                      <For each={MENU_BAR_TOKEN_OPTIONS}>
                                        {(opt) => <option value={opt.value}>{opt.label}</option>}
                                      </For>
                                    </select>

                                    <select
                                      aria-label={`Rule ${ruleIdx + 1} condition`}
                                      class="pace-s-select flex-1"
                                      value={currentRule().when.kind}
                                      onChange={(event) => {
                                        const kind = event.currentTarget
                                          .value as MenuBarPredicate["kind"];
                                        updateMenuBarRule(ruleIdx, {
                                          when: defaultPredicateForKind(kind),
                                        });
                                      }}
                                    >
                                      <For each={MENU_BAR_PREDICATE_OPTIONS}>
                                        {(opt) => <option value={opt.value}>{opt.label}</option>}
                                      </For>
                                    </select>

                                    <div class="ml-auto flex items-center gap-1.5">
                                      <Show when={usedPercentPredicate(currentRule().when)}>
                                        {(when) => (
                                          <RuleNumberInput
                                            label={`Rule ${ruleIdx + 1} minimum percent`}
                                            unit="%"
                                            value={when().min_used_percent}
                                            min={0}
                                            max={100}
                                            fallback={0}
                                            onCommit={(min_used_percent) =>
                                              updateMenuBarRule(ruleIdx, {
                                                when: {
                                                  kind: "when_used_at_least",
                                                  min_used_percent,
                                                },
                                              })
                                            }
                                          />
                                        )}
                                      </Show>

                                      <Show when={pacePredicate(currentRule().when)}>
                                        {(when) => (
                                          <select
                                            aria-label={`Rule ${ruleIdx + 1} minimum severity`}
                                            class="pace-s-select"
                                            value={when().min_severity}
                                            onChange={(event) => {
                                              const min_severity = event.currentTarget
                                                .value as MenuBarSeverity;
                                              updateMenuBarRule(ruleIdx, {
                                                when: { kind: "when_pace_at_least", min_severity },
                                              });
                                            }}
                                          >
                                            <For each={MENU_BAR_SEVERITY_OPTIONS}>
                                              {(opt) => (
                                                <option value={opt.value}>{opt.label}</option>
                                              )}
                                            </For>
                                          </select>
                                        )}
                                      </Show>

                                      <Show when={resetPredicate(currentRule().when)}>
                                        {(when) => (
                                          <RuleNumberInput
                                            label={`Rule ${ruleIdx + 1} reset minutes`}
                                            unit="min"
                                            value={Math.max(1, Math.round(when().max_secs / 60))}
                                            min={1}
                                            max={10_080}
                                            fallback={60}
                                            onCommit={(mins) =>
                                              updateMenuBarRule(ruleIdx, {
                                                when: {
                                                  kind: "when_reset_within_secs",
                                                  max_secs: mins * 60,
                                                },
                                              })
                                            }
                                          />
                                        )}
                                      </Show>

                                      <button
                                        type="button"
                                        data-move="up"
                                        aria-label={`Move rule ${ruleIdx + 1} up`}
                                        disabled={ruleIdx === 0}
                                        onClick={() => moveMenuBarRule(ruleIdx, "up")}
                                        class="pace-btn-subtle shrink-0 cursor-pointer px-2 py-1 text-[11px] disabled:cursor-not-allowed disabled:opacity-45"
                                      >
                                        ↑
                                      </button>
                                      <button
                                        type="button"
                                        data-move="down"
                                        aria-label={`Move rule ${ruleIdx + 1} down`}
                                        disabled={ruleIdx >= menuBarRules().length - 1}
                                        onClick={() => moveMenuBarRule(ruleIdx, "down")}
                                        class="pace-btn-subtle shrink-0 cursor-pointer px-2 py-1 text-[11px] disabled:cursor-not-allowed disabled:opacity-45"
                                      >
                                        ↓
                                      </button>
                                      <button
                                        type="button"
                                        aria-label={`Remove rule ${ruleIdx + 1}`}
                                        onClick={() => removeMenuBarRule(ruleIdx)}
                                        class="pace-btn-subtle shrink-0 cursor-pointer px-2 py-1 text-[11px]"
                                      >
                                        ×
                                      </button>
                                    </div>
                                  </div>
                                )}
                              </Show>
                            );
                          }}
                        </For>
                      </div>
                    </Show>
                  </div>
                </Show>
              </Show>

              <div class="pace-s-row">
                <div>
                  Today&apos;s tokens
                  <span class="pace-s-sub">
                    {props.uiAppearance.tray_title_supported
                      ? "Append today's compact token count to the menu bar (off by default)"
                      : "Include today's compact token count in the tray tooltip (off by default)"}
                  </span>
                </div>
                <button
                  type="button"
                  role="switch"
                  aria-label="Show today's tokens in menu bar"
                  aria-checked={props.uiAppearance.show_tray_tokens ? "true" : "false"}
                  onClick={() =>
                    void props.onUpdatePreferences({
                      show_tray_tokens: !props.uiAppearance.show_tray_tokens,
                    })
                  }
                  class="pace-switch shrink-0 cursor-pointer"
                >
                  <span class="pace-switch-thumb" aria-hidden="true" />
                </button>
              </div>

              <div class="pace-s-row-stacked">
                <div>
                  Allowance focus
                  <span class="pace-s-sub">
                    Auto picks longest lockout, then soonest burn-out ETA
                  </span>
                </div>
                <SegmentedRadioGroup
                  ariaLabel="Tray icon focus"
                  options={trayFocusOptions()}
                  value={props.uiAppearance.tray_focus}
                  onChange={(tray_focus) => void props.onUpdatePreferences({ tray_focus })}
                  fullWidth
                />
              </div>
            </div>
          </div>
        </Show>

        {/* PROVIDERS */}
        <Show when={visibleTab() === "providers"}>
          <div
            id="settings-panel-providers"
            role="tabpanel"
            aria-labelledby="settings-tab-providers"
          >
            <h1 class="mb-3.5 text-[15px] font-semibold tracking-tight">Providers</h1>

            <div class="pace-s-group-label">Connected &amp; available</div>
            <section aria-label="Providers" class="pace-s-group">
              <For each={providerGroupIds()}>
                {(providerId) => {
                  const group = createMemo(() => providerGroupById().get(providerId));
                  return (
                    <Show when={group()}>
                      {(g) => {
                        const provider = () => g().primary;
                        const connector = () => connectorByProvider().get(providerId);
                        const subtitle = () => {
                          const p = provider();
                          const base = unifiedProviderSubtitle(p, connector());
                          const accounts = g().accounts;
                          if (accounts.length >= 2) {
                            const degradedSiblings = accounts.filter(
                              (a) => a !== p && a.state.status === "degraded",
                            ).length;
                            const degSuffix =
                              degradedSiblings > 0 ? ` · ${degradedSiblings} degraded` : "";
                            return {
                              text: `${accounts.length} accounts · ${base.text}${degSuffix}`,
                              warn: base.warn || degradedSiblings > 0,
                            };
                          }
                          return base;
                        };
                        const connKind = () => connector()?.state.kind ?? "disconnected";
                        const budgetKind = () => providerBudgetKind(providerId, g().accounts);
                        const isActiveLocalCli = () => {
                          const p = provider();
                          return (
                            p.state.status === "active" &&
                            (p.source_health === "live_local" || p.source_health === "live_api")
                          );
                        };
                        return (
                          <div class="pace-s-row" data-settings-provider-row={providerId}>
                            <div class="flex min-w-0 items-center gap-2.5">
                              <span style={{ color: "var(--muted)" }}>
                                <ProviderGlyph id={providerId} class="h-4 w-4" />
                              </span>
                              <div class="min-w-0">
                                <div class="flex min-w-0 items-center gap-1.5">
                                  <span
                                    class="truncate font-medium"
                                    style={{ color: "var(--ink)" }}
                                  >
                                    {provider().display_name}
                                  </span>
                                  <Show when={subtitle().warn}>
                                    <span
                                      class="shrink-0 text-[10.5px] font-medium whitespace-nowrap"
                                      style={{ color: "var(--warn)" }}
                                    >
                                      ▲ Degraded
                                    </span>
                                  </Show>
                                  <Show when={budgetKind() === "local_budget"}>
                                    <span
                                      data-local-budget-indicator="true"
                                      class="shrink-0 rounded px-1.5 py-0.5 text-[10px] font-medium whitespace-nowrap"
                                      style={{
                                        "background-color": "var(--surface)",
                                        color: "var(--muted)",
                                      }}
                                    >
                                      Local budget
                                    </span>
                                  </Show>
                                  <Show
                                    when={
                                      budgetKind() === "credit_balance" ||
                                      budgetKind() === "custom_credit_balance"
                                    }
                                  >
                                    <span
                                      data-credit-balance-indicator="true"
                                      class="shrink-0 rounded px-1.5 py-0.5 text-[10px] font-medium whitespace-nowrap"
                                      style={{
                                        "background-color": "var(--surface)",
                                        color: "var(--muted)",
                                      }}
                                    >
                                      Credit balance
                                    </span>
                                  </Show>
                                </div>
                                <span
                                  title={subtitle().text.replaceAll("`", "")}
                                  class="pace-s-sub line-clamp-2 break-words [overflow-wrap:anywhere]"
                                  style={{
                                    color: subtitle().warn ? "var(--warn)" : "var(--muted)",
                                  }}
                                >
                                  <InlineCodeText text={subtitle().text} />
                                </span>
                                <Show when={budgetKind() === "local_budget"}>
                                  <span
                                    class="pace-s-sub block"
                                    style={{ color: "var(--muted-soft)" }}
                                  >
                                    <InlineCodeText text="Manage local cap with `pace budget set` or `pace budget unset`" />
                                  </span>
                                </Show>
                                <Show when={budgetKind() === "credit_balance"}>
                                  <span
                                    class="pace-s-sub block"
                                    style={{ color: "var(--muted-soft)" }}
                                  >
                                    <InlineCodeText
                                      text={providerCreditHint(providerId, g().accounts)}
                                    />
                                  </span>
                                </Show>
                                <Show when={budgetKind() === "custom_credit_balance"}>
                                  <span
                                    class="pace-s-sub block"
                                    style={{ color: "var(--muted-soft)" }}
                                  >
                                    <InlineCodeText text="Custom plugin-reported credit balance." />
                                  </span>
                                </Show>
                              </div>
                            </div>

                            <div class="flex shrink-0 items-center gap-1.5">
                              <Show when={connKind() === "signing_in"}>
                                <button
                                  type="button"
                                  aria-label={`Focus ${provider().display_name} sign-in`}
                                  disabled={props.setupBusy || !props.onConnectWebProvider}
                                  onClick={() => props.onConnectWebProvider?.(providerId)}
                                  class="pace-btn min-h-6 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium disabled:cursor-default disabled:opacity-60"
                                >
                                  Focus
                                </button>
                                <button
                                  type="button"
                                  aria-label={`Cancel ${provider().display_name} sign-in`}
                                  disabled={props.setupBusy || !props.onDisconnectWebProvider}
                                  onClick={() => props.onDisconnectWebProvider?.(providerId)}
                                  class="pace-btn min-h-6 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium disabled:cursor-default disabled:opacity-60"
                                  style={{ color: "var(--muted)" }}
                                >
                                  Cancel
                                </button>
                              </Show>

                              <Show when={connKind() === "needs_attention"}>
                                {(() => {
                                  const isDisconnectIncomplete = () => {
                                    const state = connector()?.state;
                                    return (
                                      state?.kind === "needs_attention" &&
                                      state.attention_kind === "disconnect_incomplete"
                                    );
                                  };
                                  return (
                                    <>
                                      <Show when={!isDisconnectIncomplete()}>
                                        <button
                                          type="button"
                                          aria-label={`Reconnect ${provider().display_name}`}
                                          disabled={props.setupBusy || !props.onConnectWebProvider}
                                          onClick={() => props.onConnectWebProvider?.(providerId)}
                                          class="pace-btn min-h-6 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium disabled:cursor-default disabled:opacity-60"
                                          style={{
                                            "border-color": "var(--warn)",
                                            color: "var(--warn)",
                                          }}
                                        >
                                          Reconnect
                                        </button>
                                      </Show>
                                      <button
                                        type="button"
                                        aria-label={`Disconnect ${provider().display_name}`}
                                        disabled={props.setupBusy || !props.onDisconnectWebProvider}
                                        onClick={() => props.onDisconnectWebProvider?.(providerId)}
                                        class="pace-btn min-h-6 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium disabled:cursor-default disabled:opacity-60"
                                        style={
                                          isDisconnectIncomplete()
                                            ? {
                                                "border-color": "var(--warn)",
                                                color: "var(--warn)",
                                              }
                                            : { color: "var(--muted)" }
                                        }
                                      >
                                        Disconnect
                                      </button>
                                    </>
                                  );
                                })()}
                              </Show>

                              <Show when={connKind() === "connected"}>
                                <button
                                  type="button"
                                  aria-label={`Sync ${provider().display_name}`}
                                  disabled={
                                    props.setupBusy ||
                                    Boolean(connector()?.syncing) ||
                                    !props.onRefreshWebProvider
                                  }
                                  onClick={() => props.onRefreshWebProvider?.(providerId)}
                                  class="pace-btn min-h-6 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium disabled:cursor-default disabled:opacity-60"
                                >
                                  {connector()?.syncing ? "Syncing…" : "Sync"}
                                </button>
                                <button
                                  type="button"
                                  aria-label={`Disconnect ${provider().display_name}`}
                                  disabled={props.setupBusy || !props.onDisconnectWebProvider}
                                  onClick={() => props.onDisconnectWebProvider?.(providerId)}
                                  class="pace-btn min-h-6 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium disabled:cursor-default disabled:opacity-60"
                                  style={{ color: "var(--muted)" }}
                                >
                                  Disconnect
                                </button>
                              </Show>

                              <Show when={connKind() === "disconnected"}>
                                <Show
                                  when={!isActiveLocalCli() && Boolean(connector())}
                                  fallback={
                                    <Show when={provider().state.status === "active"}>
                                      <span
                                        class="inline-flex items-center gap-1.5 text-[11.5px] font-medium"
                                        style={{ color: "var(--muted)" }}
                                      >
                                        <i aria-hidden="true" class="pace-status-dot" />
                                        Connected
                                      </span>
                                    </Show>
                                  }
                                >
                                  <button
                                    type="button"
                                    aria-label={`Sign in to ${provider().display_name}`}
                                    disabled={props.setupBusy || !props.onConnectWebProvider}
                                    onClick={() => props.onConnectWebProvider?.(providerId)}
                                    class="pace-btn min-h-6 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium disabled:cursor-default disabled:opacity-60"
                                  >
                                    Sign in
                                  </button>
                                </Show>
                              </Show>
                            </div>
                          </div>
                        );
                      }}
                    </Show>
                  );
                }}
              </For>
            </section>

            <p class="pace-s-note">
              Claude Code, Codex, Gemini, GitHub Copilot, and Grok sync automatically once their
              CLIs are signed in (Copilot through GitHub CLI). OpenCode’s CLI reports usage but not
              limits, so it needs web sign-in or an allowance file. Only connected providers appear
              in your popover and menu bar selector.
            </p>

            <AllowanceCompareCard snapshot={props.snapshot} />

            <Show when={diagnosticAccounts().length > 0}>
              <details
                open={activeProviders().length === 0}
                class="rounded-xl px-3 py-2.5 text-xs"
                style={{
                  "background-color": "var(--group)",
                  color: "var(--muted)",
                }}
              >
                <summary
                  class="cursor-pointer font-medium select-none"
                  style={{ color: "var(--ink)" }}
                >
                  CLI paths &amp; diagnostics
                </summary>
                <div class="mt-2.5 flex flex-col gap-2">
                  <For each={diagnosticAccounts()}>
                    {(provider) => (
                      <div class="flex flex-col gap-0.5">
                        <div class="flex items-baseline justify-between gap-2">
                          <span
                            class="min-w-0 font-medium break-words [overflow-wrap:anywhere]"
                            style={{ color: "var(--ink)" }}
                          >
                            {diagnosticName(provider)}
                          </span>
                          <span
                            title={pathOrOriginLabel(provider)}
                            class="max-w-[240px] shrink-0 truncate font-mono text-[10.5px]"
                          >
                            {pathOrOriginLabel(provider)}
                          </span>
                        </div>
                        <Show when={accountProblem(provider)}>
                          {(problem) => (
                            <p class="m-0 text-[11px] leading-snug break-words [overflow-wrap:anywhere]">
                              <Show when={provider.state.status === "degraded"}>
                                <span style={{ color: "var(--warn)" }}>▲ Degraded: </span>
                              </Show>
                              <InlineCodeText text={problem()} />
                            </p>
                          )}
                        </Show>
                      </div>
                    )}
                  </For>
                </div>
              </details>
            </Show>
          </div>
        </Show>

        {/* USAGE & SPEND */}
        <Show when={visibleTab() === "spend"}>
          <SpendPanel
            spendSnapshot={props.spendSnapshot ?? null}
            windowDays={props.spendWindowDays}
            refreshing={props.spendRefreshing}
            errorMessage={props.spendError ?? null}
            onRefreshSpend={props.onRefreshSpend}
            onChangeWindowDays={props.onChangeSpendWindowDays}
            showPopoverSpend={props.uiAppearance.show_popover_spend}
            onToggleShowPopoverSpend={(show_popover_spend) =>
              void props.onUpdatePreferences({ show_popover_spend })
            }
          />
        </Show>

        {/* GENERAL */}
        <Show when={visibleTab() === "general"}>
          <div id="settings-panel-general" role="tabpanel" aria-labelledby="settings-tab-general">
            <h1 class="mb-3.5 text-[15px] font-semibold tracking-tight">General</h1>

            <div class="pace-s-group-label">Startup &amp; Updates</div>
            <div class="pace-s-group">
              <Show when={props.setupStatus?.launch_at_login_supported}>
                <div class="pace-s-row">
                  <div>Launch Pace at login</div>
                  <button
                    type="button"
                    role="switch"
                    aria-label="Launch at login"
                    aria-checked={props.setupStatus?.launch_at_login ? "true" : "false"}
                    disabled={props.setupBusy || !props.onToggleLaunchAtLogin}
                    onClick={() => props.onToggleLaunchAtLogin?.()}
                    class="pace-switch shrink-0 cursor-pointer disabled:cursor-default disabled:opacity-60"
                  >
                    <span class="pace-switch-thumb" aria-hidden="true" />
                  </button>
                </div>
              </Show>

              <Show when={cliLink()?.kind !== undefined && cliLink()?.kind !== "not_applicable"}>
                <div class="pace-s-row">
                  <div class="min-w-0">
                    Command-line tool
                    <span class="pace-s-sub truncate font-mono text-[10.5px]">
                      {(() => {
                        const link = cliLink();
                        if (link?.kind === "installed") return link.path;
                        if (link?.kind === "installable") return link.target_path;
                        return "";
                      })()}
                    </span>
                  </div>
                  <Show
                    when={cliLink()?.kind === "installable"}
                    fallback={
                      <span
                        class="inline-flex shrink-0 items-center gap-1.5 text-[11.5px] font-medium"
                        style={{ color: "var(--muted)" }}
                      >
                        <i aria-hidden="true" class="pace-status-dot" />
                        Installed
                      </span>
                    }
                  >
                    <button
                      type="button"
                      disabled={props.setupBusy || !props.onInstallCli}
                      onClick={() => props.onInstallCli?.()}
                      class="pace-btn min-h-6 shrink-0 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium disabled:cursor-default disabled:opacity-60"
                    >
                      {props.setupBusy ? "Working…" : "Install pace CLI"}
                    </button>
                  </Show>
                </div>
              </Show>

              <Show when={props.onCheckUpdates}>
                <div class="pace-s-row">
                  <div class="min-w-0">
                    Updates
                    <span
                      class="pace-s-sub break-words [overflow-wrap:anywhere]"
                      title={
                        props.updateCheckMessage
                          ? `Pace ${props.uiAppearance.app_version} · ${props.updateCheckMessage}`
                          : undefined
                      }
                    >
                      {props.updateCheckMessage
                        ? `Pace ${props.uiAppearance.app_version} · ${props.updateCheckMessage}`
                        : `Pace ${props.uiAppearance.app_version}`}
                    </span>
                  </div>
                  <button
                    type="button"
                    disabled={props.checkingUpdates}
                    onClick={() => props.onCheckUpdates?.()}
                    class="pace-btn min-h-6 shrink-0 cursor-pointer px-2.5 py-0.5 text-[11.5px] font-medium disabled:cursor-default disabled:opacity-60"
                  >
                    {props.checkingUpdates ? "Checking…" : "Check Now"}
                  </button>
                </div>
              </Show>

              <Show when={Boolean(props.updateNotice) || Boolean(installStatusMessage())}>
                <div class="pace-s-row">
                  <div class="min-w-0 text-[11.5px] break-words [overflow-wrap:anywhere]">
                    <Show when={props.updateNotice}>
                      {(notice) => (
                        <div>
                          {notice().restart_required
                            ? "Updated on disk · Restart pace from tray"
                            : notice().in_app_update_ready
                              ? `v${notice().current_version} → v${notice().latest_version} · Signed update ready`
                              : `v${notice().current_version} → v${notice().latest_version} · ${notice().channel_hint}`}
                        </div>
                      )}
                    </Show>
                    <Show when={installStatusMessage()}>
                      {(msg) => (
                        <span class="pace-s-sub" style={{ color: "var(--muted)" }}>
                          {msg()}
                        </span>
                      )}
                    </Show>
                  </div>
                  <Show
                    when={
                      props.updateNotice &&
                      !props.updateNotice.restart_required &&
                      props.updateNotice.in_app_update_ready
                    }
                  >
                    <button
                      type="button"
                      disabled={isInstalling()}
                      onClick={() => {
                        void handleInstallUpdate();
                      }}
                      class="pace-btn min-h-6 shrink-0 cursor-pointer px-2.5 py-0.5 text-[11px] font-medium disabled:cursor-default disabled:opacity-60"
                    >
                      {isInstalling() ? "Installing…" : "Install & Restart"}
                    </button>
                  </Show>
                </div>
              </Show>
            </div>

            <div class="pace-s-group-label">Notifications</div>
            <div class="pace-s-group">
              <div class="pace-s-row">
                <div>
                  Notify when limits reset
                  <span class="pace-s-sub">
                    Send a desktop notification when a constrained quota window resets
                  </span>
                </div>
                <button
                  type="button"
                  role="switch"
                  aria-label="Notify when limits reset"
                  aria-checked={props.uiAppearance.notify_on_reset ? "true" : "false"}
                  onClick={() =>
                    void props.onUpdatePreferences({
                      notify_on_reset: !props.uiAppearance.notify_on_reset,
                    })
                  }
                  class="pace-switch shrink-0 cursor-pointer"
                >
                  <span class="pace-switch-thumb" aria-hidden="true" />
                </button>
              </div>
            </div>

            <div class="pace-s-group-label">App Icon</div>
            <div class="pace-s-group">
              <div
                role="radiogroup"
                aria-label="App icon"
                class="flex flex-wrap items-center gap-3 py-3"
              >
                <For each={APP_ICON_OPTIONS}>
                  {(opt, index) => {
                    const checked = () => props.uiAppearance.app_icon === opt.value;
                    const rovingTabIndex = () => {
                      const sel = APP_ICON_OPTIONS.findIndex(
                        (o) => o.value === props.uiAppearance.app_icon,
                      );
                      return index() === (sel >= 0 ? sel : 0) ? 0 : -1;
                    };
                    return (
                      <button
                        type="button"
                        role="radio"
                        aria-checked={checked() ? "true" : "false"}
                        tabindex={rovingTabIndex()}
                        onClick={() => void props.onUpdatePreferences({ app_icon: opt.value })}
                        onKeyDown={(e) =>
                          handleRadioGroupKeyDown(
                            e,
                            APP_ICON_OPTIONS.map((o) => o.value),
                            index(),
                            (next) => void props.onUpdatePreferences({ app_icon: next }),
                          )
                        }
                        class="pace-app-icon-choice cursor-pointer"
                      >
                        <PaceMark variant={opt.value} size="md" />
                        <span>{opt.label}</span>
                      </button>
                    );
                  }}
                </For>
              </div>
            </div>
          </div>
        </Show>
      </main>

      <AboutDialog
        open={aboutOpen()}
        version={props.uiAppearance.app_version}
        hostPlatform={props.uiAppearance.host_platform}
        appIcon={props.uiAppearance.app_icon}
        onClose={() => setAboutOpen(false)}
      />
    </div>
  );
}
