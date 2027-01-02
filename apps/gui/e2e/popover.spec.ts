import { expect, test } from "@playwright/test";

function rgbContrastRatio(
  a: readonly [number, number, number],
  b: readonly [number, number, number],
): number {
  const lum = ([r, g, bl]: readonly [number, number, number]) => {
    const ch = (v: number) => {
      const s = v / 255;
      return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
    };
    return 0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(bl);
  };
  const l1 = lum(a);
  const l2 = lum(b);
  return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
}

test.use({ viewport: { width: 376, height: 540 } });

test("popover renders connected-only continuous sheet, inline scrubber, and opens Settings", async ({
  page,
}) => {
  await page.goto("/");

  await expect(page.getByRole("heading", { name: "pace", level: 1 })).toBeVisible();
  await expect(page.getByRole("meter", { name: "Claude 5h quota" })).toHaveAttribute(
    "aria-valuenow",
    "72",
  );
  await expect(page.getByText("· Gemini")).toBeVisible();
  // Unconfigured providers never clutter the popover list, filter bar, or footer.
  await expect(page.getByText(/Not connected/i)).toHaveCount(0);
  await expect(page.getByText("4 active · 1 over pace")).toBeVisible();

  const filterNav = page.getByRole("navigation", { name: "Filter providers" });
  await expect(filterNav.getByRole("button", { name: "All" })).toHaveAttribute(
    "aria-pressed",
    "true",
  );
  await expect(filterNav.getByRole("button", { name: "Grok" })).toHaveCount(0);

  const meters = page.getByRole("meter");
  const count = await meters.count();
  expect(count).toBeGreaterThanOrEqual(4);
  for (let i = 0; i < count; i += 1) {
    const box = await meters.nth(i).boundingBox();
    expect(box).not.toBeNull();
    expect(box?.width ?? 0).toBeGreaterThanOrEqual(200);
  }

  // Expand inline allowance history scrubber and verify markers, scrubbing readout, and reset on reopen.
  await page.getByRole("button", { name: "Show Claude trace" }).click();
  await expect(page.getByText("Allowance history")).toBeVisible();
  await expect(page.getByText("pace · claude-sonnet-4-6 · 89% cache")).toBeVisible();
  await expect(page.getByText("↻ 1 reset")).toBeVisible();
  await expect(page.getByText("⋯ 1 gap")).toBeVisible();
  await expect(page.locator('[data-reset-boundary-marker="4"]')).toHaveCount(1);
  await expect(page.locator('[data-offline-gap-marker="7"]')).toHaveCount(1);
  const slider = page.getByRole("slider", { name: "Scrub Claude allowance history" });
  await expect(slider).toBeVisible();
  await slider.fill("4");
  await expect(page.getByText(/6% · Reset/)).toBeVisible();
  await slider.fill("7");
  await expect(page.getByText(/41% · Offline gap/)).toBeVisible();
  await page.getByRole("button", { name: "Hide Claude trace" }).click();
  await expect(page.getByText("Allowance history")).toHaveCount(0);
  await page.getByRole("button", { name: "Show Claude trace" }).click();
  await expect(page.getByText(/Latest · .* · 72%/)).toBeVisible();
  await page.getByRole("button", { name: "Hide Claude trace" }).click();

  // Zero horizontal overflow inside 376px sheet.
  const popoverOverflow = await page.evaluate(() => {
    const panels = Array.from(
      document.querySelectorAll<HTMLElement>(".overflow-y-auto, header, footer, nav"),
    );
    return {
      doc: document.documentElement.scrollWidth,
      overflows: panels.some((el) => el.scrollWidth > el.clientWidth),
    };
  });
  expect(popoverOverflow.doc).toBeLessThanOrEqual(376);
  expect(popoverOverflow.overflows).toBe(false);

  const settingsBtn = page.getByRole("button", { name: "Settings…" });
  const settingsBox = await settingsBtn.boundingBox();
  expect(settingsBox).not.toBeNull();
  expect((settingsBox?.x ?? 0) + (settingsBox?.width ?? 0)).toBeLessThanOrEqual(376);
  expect((settingsBox?.y ?? 0) + (settingsBox?.height ?? 0)).toBeLessThanOrEqual(540);

  // Opening About inside inline Settings and pressing Escape closes About without closing Settings.
  await page.setViewportSize({ width: 640, height: 460 });
  await settingsBtn.click();
  await expect(page.getByRole("heading", { name: "Appearance", level: 1 })).toBeVisible();
  await page.getByRole("button", { name: "About" }).click();
  await expect(page.getByRole("dialog", { name: "About Pace" })).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog", { name: "About Pace" })).toBeHidden();
  await expect(page.getByRole("heading", { name: "Appearance", level: 1 })).toBeVisible();
});

test("dedicated native Settings window renders 5 simplified tabs, Appearance live scrubbable preview, search, and About dialog", async ({
  page,
}) => {
  await page.setViewportSize({ width: 720, height: 540 });
  // Legacy `tab=motion` deep link lands cleanly on Appearance.
  await page.goto("/?window=settings&tab=motion");

  await expect(page.getByRole("heading", { name: "Appearance", level: 1 })).toBeVisible();
  await expect(page.getByRole("tab")).toHaveText([
    "Appearance",
    "Menu Bar",
    "Providers",
    "Usage & Spend",
    "General",
  ]);
  await expect(page.getByRole("tab", { name: "Motion & Shaders" })).toHaveCount(0);
  await expect(page.getByRole("radiogroup", { name: "Surface material" })).toHaveCount(0);
  await expect(page.getByRole("radiogroup", { name: "OS appearance theme" })).toHaveCount(0);

  // Live scrubbable preview renders quota bullet bar + interactive BurnScrubber inside Appearance.
  const livePreview = page.getByTestId("appearance-live-preview");
  await expect(livePreview).toBeVisible();
  await expect(livePreview.getByRole("meter", { name: "Claude 5h quota" })).toHaveAttribute(
    "aria-valuenow",
    "72",
  );
  const previewSlider = livePreview.getByRole("slider", { name: "Appearance preview trace" });
  await expect(livePreview.getByText("Latest · 72% of peak")).toBeVisible();
  await previewSlider.fill("3");
  await expect(livePreview.getByText("Bucket 4/12 · 22% of peak")).toBeVisible();
  const initialBarHeight = await livePreview
    .locator(".pace-meter-track")
    .evaluate((el) => getComputedStyle(el).height);
  expect(initialBarHeight).toBe("6px");

  // Switch to Stone + Dark + Compact and verify root data attributes and live preview styles update.
  await page
    .getByRole("radiogroup", { name: "Color scheme" })
    .getByRole("radio", { name: "Dark" })
    .click();
  await page
    .getByRole("radiogroup", { name: "Palette" })
    .getByRole("radio", { name: "Stone" })
    .click();
  await page
    .getByRole("radiogroup", { name: "Row density" })
    .getByRole("radio", { name: "Compact" })
    .click();
  await expect
    .poll(() =>
      page.evaluate(() => ({
        window: document.documentElement.dataset.window,
        scheme: document.documentElement.dataset.scheme,
        palette: document.documentElement.dataset.palette,
        density: document.documentElement.dataset.density,
        material: document.documentElement.dataset.material ?? null,
        vibrancy: document.documentElement.dataset.vibrancy ?? null,
      })),
    )
    .toEqual({
      window: "settings",
      scheme: "dark",
      palette: "stone",
      density: "compact",
      material: null,
      vibrancy: null,
    });
  await expect
    .poll(() =>
      livePreview.locator(".pace-meter-track").evaluate((el) => getComputedStyle(el).height),
    )
    .toBe("5px");

  // Switching away from a scrolled Settings category resets scrollTop so the new heading is in view.
  await page.setViewportSize({ width: 640, height: 460 });
  await page.locator("main.pace-s-body").evaluate((el) => {
    el.scrollTop = 999;
  });
  expect(await page.locator("main.pace-s-body").evaluate((el) => el.scrollTop)).toBeGreaterThan(0);

  // Menu Bar live preview + connected-only focus (no unconfigured Grok) + keyboard focus retention.
  await page.getByRole("tab", { name: "Menu Bar" }).click();
  await expect(page.getByRole("heading", { name: "Menu Bar", level: 1 })).toBeVisible();
  expect(await page.locator("main.pace-s-body").evaluate((el) => el.scrollTop)).toBe(0);
  await page.setViewportSize({ width: 720, height: 540 });
  await expect(page.getByText("Live menu bar preview")).toBeVisible();
  const focusGroup = page.getByRole("radiogroup", { name: "Tray icon focus" });
  await expect(focusGroup.getByRole("radio", { name: "Claude" })).toBeVisible();
  await expect(focusGroup.getByRole("radio", { name: "Grok" })).toHaveCount(0);
  await focusGroup.getByRole("radio", { name: "Auto" }).focus();
  await page.keyboard.press("ArrowRight");
  await expect(focusGroup.getByRole("radio", { name: "All" })).toBeFocused();
  await page.keyboard.press("ArrowRight");
  await expect(focusGroup.getByRole("radio", { name: "Claude" })).toBeFocused();
  await page
    .getByRole("radiogroup", { name: "Menu bar display" })
    .getByRole("radio", { name: "Full" })
    .click();
  await expect(page.getByText("Claude 72% · 3h00m !")).toBeVisible();

  // Returning to Appearance resets the scrubbed preview bucket back to Latest.
  await page.getByRole("tab", { name: "Appearance" }).click();
  await expect(livePreview.getByText("Latest · 72% of peak")).toBeVisible();

  // Providers shows connected status, sign-in for Grok, diagnostics, and zero Claude hook UI.
  await page.getByRole("tab", { name: "Providers" }).click();
  await expect(page.getByRole("button", { name: "Sign in to Grok" })).toBeVisible();
  await expect(page.getByText(/Claude Code hook/i)).toHaveCount(0);
  const diagnostics = page.locator("details", { hasText: "CLI paths & diagnostics" });
  await expect(diagnostics).toBeVisible();
  await diagnostics.locator("summary").click();
  await expect(page.locator("code", { hasText: "grok login" })).toBeVisible();

  // General shows Launch at login, Check Now, and App Icon picker.
  await page.getByRole("tab", { name: "General" }).click();
  await expect(page.getByRole("switch", { name: "Launch at login" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Check Now" })).toBeVisible();
  await page
    .getByRole("radiogroup", { name: "App icon" })
    .getByRole("radio", { name: "Twilight" })
    .click();

  // Search filters categories cleanly.
  const search = page.getByRole("searchbox", { name: "Search Settings" });
  await search.fill("stone");
  await expect(page.getByRole("tab", { name: "Appearance" })).toBeVisible();
  await expect(page.getByRole("tab", { name: "General" })).toHaveCount(0);
  await search.fill("");

  // About modal opens & closes cleanly.
  await page.getByRole("button", { name: "About" }).click();
  await expect(page.getByRole("dialog", { name: "About Pace" })).toBeVisible();
  await expect(page.getByText("Local AI quota pacing instrument")).toBeVisible();
  await page.getByRole("button", { name: "Close About" }).click();
  await expect(page.getByRole("dialog", { name: "About Pace" })).toBeHidden();

  // Zero horizontal overflow at 720x540.
  const overflow = await page.evaluate(() => ({
    doc: document.documentElement.scrollWidth,
    client: document.documentElement.clientWidth,
  }));
  expect(overflow.doc).toBeLessThanOrEqual(overflow.client);
});

test("long plan labels and unbreakable degraded reasons stay within 376px", async ({ page }) => {
  const longPlan = "Enterprise_Ultra_Subscription_Plan_Without_Any_Breaks_Whatsoever_1234567890";
  const longDegradedUrl =
    "https://accounts.example.invalid/oauth2/authorize?client_id=very_long_unbreakable_identifier_12345678901234567890&redirect_uri=https://localhost:1420/callback";

  await page.addInitScript(
    ({ planLabel, degradedReason }) => {
      const snapshot = {
        schema_version: 2,
        captured_at_unix_secs: 1_765_000_000,
        active_count: 1,
        degraded_count: 1,
        total_providers: 5,
        bottleneck: {
          provider_id: "claude_pro",
          provider_short: "Claude",
          pool_label: null,
          window_kind: "rolling_5h",
          used_percent: 45,
          resets_in_secs: 7_200,
          pace: { kind: "on_pace", headroom: 0.1 },
        },
        providers: [
          {
            id: "claude_pro",
            display_name: "Claude Pro",
            short_code: "Claude",
            source_health: "live_local",
            detected_path: "/Users/user/.claude",
            state: {
              status: "active",
              plan_label: planLabel,
              windows: [
                {
                  kind: "rolling_5h",
                  pool_label: null,
                  used: 0.45,
                  elapsed: 0.6,
                  window_secs: 18_000,
                  resets_in_secs: 7_200,
                  pace: { kind: "on_pace", headroom: 0.15 },
                  observed_at_unix_secs: 1_765_000_000,
                  cost_usd: null,
                  budget_usd: null,
                },
              ],
              sparkline: [20, 35, 45],
              top_attribution: null,
            },
          },
          {
            id: "grok_ultra",
            display_name: "Grok Ultra",
            short_code: "Grok",
            source_health: "parse_error",
            detected_path: null,
            state: { status: "degraded", reason: degradedReason },
          },
        ],
      };

      const setupStatus = {
        launch_at_login: false,
        launch_at_login_supported: true,
        claude_detected: false,
        claude_hook: { kind: "not_configured" },
        cli_link: { kind: "not_applicable" },
        web_connectors: [],
      };

      const resizeHeights: number[] = [];
      Object.defineProperty(window, "__PACE_RESIZES__", {
        value: resizeHeights,
        configurable: true,
      });

      const tauriInternals = {
        transformCallback: () => 0,
        invoke: async (cmd: string, args?: { height?: number }) => {
          switch (cmd) {
            case "get_dashboard_snapshot":
              return snapshot;
            case "is_probe_in_flight":
              return { probing: false, seq: 0 };
            case "resize_popover":
              if (typeof args?.height === "number") {
                resizeHeights.push(args.height);
              }
              return null;
            case "get_setup_status":
              return setupStatus;
            case "get_update_notice":
              return null;
            case "get_update_install_state":
              return { installing: false, message: null };
            case "get_ui_appearance":
              return {
                app_version: "1.3.6",
                host_platform: "macos",
                effective_theme: "macos",
                tray_title_supported: true,
                menu_bar_display: "icon_only",
                tray_focus: "auto",
                color_scheme: "auto",
                palette: "slate",
                density: "comfortable",
                default_layout: "all",
                app_icon: "bright",
                revision: 0,
              };
            case "plugin:event|listen":
              return 0;
            default:
              return null;
          }
        },
      };

      Object.defineProperty(window, "__TAURI_INTERNALS__", {
        value: tauriInternals,
        configurable: true,
      });
    },
    { planLabel: longPlan, degradedReason: longDegradedUrl },
  );

  await page.goto("/");
  await expect(page.getByRole("heading", { name: longPlan })).toBeVisible();
  await expect(page.getByText("▲ Grok Ultra")).toBeVisible();
  await expect(page.getByText(longDegradedUrl)).toBeVisible();
  await page.waitForFunction(() => {
    const recorded = (window as unknown as { __PACE_RESIZES__?: number[] }).__PACE_RESIZES__;
    return recorded && recorded.length > 0;
  });

  const popoverOverflow = await page.evaluate(() => {
    const els = Array.from(
      document.querySelectorAll<HTMLElement>(".overflow-y-auto, header, footer, section"),
    );
    return {
      doc: document.documentElement.scrollWidth,
      overflows: els.some((el) => el.scrollWidth > el.clientWidth),
      resizes: (window as unknown as { __PACE_RESIZES__?: number[] }).__PACE_RESIZES__ ?? [],
    };
  });
  expect(popoverOverflow.doc).toBeLessThanOrEqual(376);
  expect(popoverOverflow.overflows).toBe(false);
  expect(popoverOverflow.resizes.length).toBeGreaterThan(0);
  for (const h of popoverOverflow.resizes) {
    expect(h).toBeGreaterThan(0);
    expect(h).toBeLessThanOrEqual(540);
  }
});

test("shrunken loading popover grows back, expands on manual drag past 540px, and handles tiny 188px work area", async ({
  page,
}) => {
  const resizeLog: number[] = [];
  await page.exposeFunction("__paceTestResize", async (height: number) => {
    const clamped = Math.max(220, Math.min(540, Math.round(height)));
    resizeLog.push(clamped);
    await page.setViewportSize({ width: 376, height: clamped });
    return clamped;
  });

  await page.addInitScript(() => {
    const callbacks = new Map<number, (event: unknown) => void>();
    const listeners = new Map<string, number[]>();
    let nextCbId = 0;
    let resolveInitialSnapshot: ((snap: unknown) => void) | undefined;

    const uiAppearance = {
      app_version: "1.3.6",
      host_platform: "macos",
      effective_theme: "macos",
      tray_title_supported: true,
      menu_bar_display: "icon_only",
      tray_focus: "auto",
      color_scheme: "auto",
      palette: "slate",
      density: "comfortable",
      default_layout: "all",
      app_icon: "bright",
      revision: 0,
    };

    const setupStatus = {
      launch_at_login: false,
      launch_at_login_supported: true,
      claude_detected: false,
      claude_hook: { kind: "not_configured" },
      cli_link: { kind: "not_applicable" },
      web_connectors: [],
    };

    Object.defineProperty(window, "__PACE_EMIT__", {
      value: (eventName: string, payload: unknown) => {
        for (const id of listeners.get(eventName) ?? []) {
          callbacks.get(id)?.({ event: eventName, id, payload });
        }
      },
      configurable: true,
    });

    Object.defineProperty(window, "__PACE_RESOLVE_INITIAL__", {
      value: (snapshot: unknown) => {
        resolveInitialSnapshot?.(snapshot);
      },
      configurable: true,
    });

    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      value: {
        transformCallback: (fn: (event: unknown) => void) => {
          const id = ++nextCbId;
          callbacks.set(id, fn);
          return id;
        },
        invoke: async (
          cmd: string,
          args?: { height?: number; event?: string; handler?: number },
        ) => {
          switch (cmd) {
            case "get_dashboard_snapshot":
              return new Promise((resolve) => {
                resolveInitialSnapshot = resolve;
              });
            case "is_probe_in_flight":
              return { probing: true, seq: 1 };
            case "resize_popover":
              if (typeof args?.height === "number") {
                return (
                  (await (
                    window as unknown as {
                      __paceTestResize?: (h: number) => Promise<number>;
                    }
                  ).__paceTestResize?.(args.height)) ?? null
                );
              }
              return null;
            case "get_setup_status":
              return setupStatus;
            case "get_update_notice":
              return null;
            case "get_update_install_state":
              return { installing: false, message: null };
            case "get_ui_appearance":
              return { ...uiAppearance };
            case "plugin:event|listen":
              if (typeof args?.event === "string" && typeof args?.handler === "number") {
                const list = listeners.get(args.event) ?? [];
                list.push(args.handler);
                listeners.set(args.event, list);
                return args.handler;
              }
              return 0;
            default:
              return null;
          }
        },
      },
      configurable: true,
    });
  });

  await page.goto("/");
  await expect(page.getByText("Loading telemetry…")).toBeVisible();
  await expect.poll(() => page.viewportSize()?.height ?? 999).toBe(220);

  await page.evaluate(() => {
    const emit = (window as unknown as { __PACE_EMIT__?: (e: string, p: unknown) => void })
      .__PACE_EMIT__;
    const resolveInitial = (
      window as unknown as { __PACE_RESOLVE_INITIAL__?: (snap: unknown) => void }
    ).__PACE_RESOLVE_INITIAL__;
    resolveInitial?.({
      schema_version: 2,
      captured_at_unix_secs: 1_765_000_005,
      total_providers: 5,
      active_count: 3,
      degraded_count: 1,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "Claude",
        pool_label: null,
        window_kind: "rolling_5h",
        used_percent: 42,
        resets_in_secs: 7_200,
        pace: { kind: "on_pace", headroom: 0.12 },
      },
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude Pro",
          short_code: "Claude",
          source_health: "live_local",
          detected_path: "/Users/user/.claude",
          state: {
            status: "active",
            plan_label: "Claude Pro",
            sparkline: [30, 36, 42],
            top_attribution: {
              top_project: "pace",
              top_model: "claude-sonnet-4-6",
              cache_hit_ratio: null,
            },
            windows: [
              {
                kind: "rolling_5h",
                pool_label: null,
                used: 0.42,
                elapsed: 0.54,
                window_secs: 18_000,
                resets_in_secs: 7_200,
                pace: { kind: "on_pace", headroom: 0.12 },
                observed_at_unix_secs: 1_765_000_005,
                cost_usd: null,
                budget_usd: null,
              },
            ],
          },
        },
        {
          id: "google_ultra",
          display_name: "Google Ultra",
          short_code: "Gemini",
          source_health: "live_local",
          detected_path: "/Users/user/.gemini",
          state: {
            status: "active",
            plan_label: "Google AI Ultra",
            sparkline: [12, 16, 18],
            top_attribution: null,
            windows: [
              {
                kind: "weekly_7d",
                pool_label: null,
                used: 0.18,
                elapsed: 0.3,
                window_secs: 604_800,
                resets_in_secs: 423_360,
                pace: { kind: "on_pace", headroom: 0.12 },
                observed_at_unix_secs: 1_765_000_005,
                cost_usd: null,
                budget_usd: null,
              },
            ],
          },
        },
        {
          id: "chat_gpt_plus",
          display_name: "ChatGPT Plus",
          short_code: "Codex",
          source_health: "live_local",
          detected_path: "/Users/user/.codex",
          state: {
            status: "active",
            plan_label: "ChatGPT Plus",
            sparkline: [20, 24, 29],
            top_attribution: null,
            windows: [
              {
                kind: "weekly_7d",
                pool_label: null,
                used: 0.29,
                elapsed: 0.35,
                window_secs: 604_800,
                resets_in_secs: 393_120,
                pace: { kind: "on_pace", headroom: 0.06 },
                observed_at_unix_secs: 1_765_000_005,
                cost_usd: null,
                budget_usd: null,
              },
            ],
          },
        },
        {
          id: "grok_ultra",
          display_name: "Grok Ultra",
          short_code: "Grok",
          source_health: "parse_error",
          detected_path: "/Users/user/.grok",
          state: { status: "degraded", reason: "Run `grok login`" },
        },
      ],
    });
    emit?.("pace://probe-state", { probing: false, seq: 2 });
  });

  await expect(page.getByText("Google AI Ultra")).toBeVisible();
  await expect(page.getByText("ChatGPT Plus")).toBeVisible();
  await expect.poll(() => page.viewportSize()?.height ?? 0).toBeGreaterThanOrEqual(360);
  await expect.poll(() => page.viewportSize()?.height ?? 999).toBeLessThanOrEqual(540);

  // Manual drag expansion past 540px locks manual height and expands the scrollable list.
  const resizesBeforeDrag = resizeLog.length;
  const scrollerBeforeDrag = await page.evaluate(
    () => document.querySelector<HTMLElement>(".overflow-y-auto")?.clientHeight ?? 0,
  );
  await page.setViewportSize({ width: 376, height: 740 });
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await page.getByRole("button", { name: "Show Claude Pro trace" }).click();
  await page.evaluate(
    () => new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r()))),
  );
  const expandedLayout = await page.evaluate(() => {
    const shell = document.querySelector<HTMLElement>(".pace-shell");
    const scroller = document.querySelector<HTMLElement>(".overflow-y-auto");
    return {
      shellHeight: shell ? Math.round(shell.getBoundingClientRect().height) : 0,
      scrollerHeight: scroller ? scroller.clientHeight : 0,
    };
  });
  expect(expandedLayout.shellHeight).toBe(740);
  expect(expandedLayout.scrollerHeight).toBeGreaterThan(scrollerBeforeDrag + 160);
  expect(resizeLog.length).toBe(resizesBeforeDrag);

  // Tiny 188px work-area clamp keeps footer inside viewport cleanly.
  await page.setViewportSize({ width: 376, height: 188 });
  const settingsTiny = await page.getByRole("button", { name: "Settings…" }).boundingBox();
  expect(settingsTiny).not.toBeNull();
  expect((settingsTiny?.y ?? 0) + (settingsTiny?.height ?? 0)).toBeLessThanOrEqual(188);
});

test("delayed native resize (>10 frames after resolve) preserves auto-sizing until manual resize", async ({
  page,
}) => {
  const resizeLog: number[] = [];
  let pendingDelayedApply: Promise<void> = Promise.resolve();
  let delayedApplyError: unknown = null;
  let disposed = false;

  const waitDelayedResizes = async (checkError = true): Promise<void> => {
    while (true) {
      const current = pendingDelayedApply;
      await current;
      if (current === pendingDelayedApply) {
        break;
      }
    }
    if (checkError && delayedApplyError !== null) {
      throw delayedApplyError;
    }
  };

  await page.exposeFunction("__paceTestDelayedResize", (height: number) => {
    const clamped = Math.max(220, Math.min(540, Math.round(height)));
    resizeLog.push(clamped);
    pendingDelayedApply = pendingDelayedApply
      .catch(() => {})
      .then(async () => {
        if (disposed || page.isClosed()) {
          return;
        }
        try {
          await page.evaluate(
            () =>
              new Promise<void>((resolve) => {
                let frames = 0;
                const tick = () => {
                  frames += 1;
                  if (frames >= 11) {
                    resolve();
                  } else {
                    requestAnimationFrame(tick);
                  }
                };
                requestAnimationFrame(tick);
              }),
          );
          if (disposed || page.isClosed()) {
            return;
          }
          await page.setViewportSize({ width: 376, height: clamped });
          if (disposed || page.isClosed()) {
            return;
          }
          // Let Chromium dispatch the native `resize` event and run observers for this viewport
          // change before the delayed apply is considered settled.
          await page.evaluate(
            () =>
              new Promise<void>((resolve) => {
                requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
              }),
          );
        } catch (err) {
          if (!disposed && !page.isClosed()) {
            delayedApplyError = err;
          }
          return;
        }
      });
    return clamped;
  });

  await page.addInitScript(() => {
    const callbacks = new Map<number, (event: unknown) => void>();
    const listeners = new Map<string, number[]>();
    let nextCbId = 0;
    const now = Math.floor(Date.now() / 1000);
    const snapshot = {
      schema_version: 2,
      captured_at_unix_secs: now,
      active_count: 1,
      degraded_count: 0,
      total_providers: 5,
      bottleneck: null,
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude Pro",
          short_code: "Claude",
          source_health: "live_local",
          detected_path: "/Users/user/.claude",
          state: {
            status: "active",
            plan_label: "Claude Pro",
            sparkline: [20, 30, 40],
            top_attribution: {
              top_project: "pace",
              top_model: "claude-sonnet-4-6",
              cache_hit_ratio: 0.9,
            },
            windows: [
              {
                kind: "rolling_5h",
                pool_label: null,
                used: 0.4,
                elapsed: 0.5,
                window_secs: 18_000,
                resets_in_secs: 9_000,
                pace: { kind: "on_pace", headroom: 0.1 },
                observed_at_unix_secs: now,
                cost_usd: null,
                budget_usd: null,
              },
            ],
          },
        },
      ],
    };
    const setupStatus = {
      launch_at_login: false,
      launch_at_login_supported: true,
      claude_detected: true,
      claude_hook: { kind: "not_configured" },
      cli_link: { kind: "not_applicable" },
      web_connectors: [],
    };
    Object.defineProperty(window, "__PACE_EMIT__", {
      value: (eventName: string, payload: unknown) => {
        for (const id of listeners.get(eventName) ?? []) {
          callbacks.get(id)?.({ event: eventName, id, payload });
        }
      },
      configurable: true,
    });
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      value: {
        transformCallback: (fn: (event: unknown) => void) => {
          const id = ++nextCbId;
          callbacks.set(id, fn);
          return id;
        },
        invoke: async (
          cmd: string,
          args?: { event?: string; handler?: number; height?: number },
        ) => {
          switch (cmd) {
            case "get_dashboard_snapshot":
              return snapshot;
            case "is_probe_in_flight":
              return { probing: false, seq: 0 };
            case "resize_popover":
              if (typeof args?.height === "number") {
                return (
                  (await (
                    window as unknown as {
                      __paceTestDelayedResize?: (h: number) => Promise<number>;
                    }
                  ).__paceTestDelayedResize?.(args.height)) ?? null
                );
              }
              return null;
            case "get_setup_status":
              return setupStatus;
            case "get_update_notice":
              return null;
            case "get_update_install_state":
              return { installing: false, message: null };
            case "get_ui_appearance":
              return {
                app_version: "1.3.6",
                host_platform: "macos",
                effective_theme: "macos",
                tray_title_supported: true,
                menu_bar_display: "icon_only",
                tray_focus: "auto",
                color_scheme: "auto",
                palette: "slate",
                density: "comfortable",
                default_layout: "all",
                app_icon: "bright",
                revision: 0,
              };
            case "plugin:event|listen":
              if (typeof args?.event === "string" && typeof args?.handler === "number") {
                const list = listeners.get(args.event) ?? [];
                list.push(args.handler);
                listeners.set(args.event, list);
                return args.handler;
              }
              return 0;
            default:
              return null;
          }
        },
      },
      configurable: true,
    });
  });

  const fastPoll = { intervals: [25, 50, 100] };

  const waitForSettledAutoResize = async (): Promise<number> => {
    await expect.poll(() => resizeLog.length, fastPoll).toBeGreaterThan(0);
    while (true) {
      const beforeLen = resizeLog.length;
      await waitDelayedResizes();
      await page.evaluate(
        () =>
          new Promise<void>((resolve) => {
            requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
          }),
      );
      if (resizeLog.length === beforeLen) {
        break;
      }
    }
    return resizeLog[resizeLog.length - 1] ?? 0;
  };

  try {
    await page.goto("/");
    await expect(page.getByText("Claude Pro")).toBeVisible();
    await page.evaluate(() => document.fonts.ready);
    const initialTarget = await waitForSettledAutoResize();
    expect(page.viewportSize()?.height).toBe(initialTarget);
    expect(await page.evaluate(() => Math.round(window.innerHeight))).toBe(initialTarget);
    expect(initialTarget).toBeLessThan(360);

    // Expanding the inline burn trace drawer must STILL auto-resize taller after delayed native resize.
    const resizesBeforeExpand = resizeLog.length;
    await page.getByRole("button", { name: "Show Claude Pro trace" }).click();
    await page.evaluate(() => window.dispatchEvent(new Event("resize")));
    await expect.poll(() => resizeLog.length, fastPoll).toBeGreaterThan(resizesBeforeExpand);
    const expandedTarget = await waitForSettledAutoResize();
    expect(expandedTarget).toBeGreaterThan(initialTarget + 50);
    expect(page.viewportSize()?.height).toBe(expandedTarget);
    expect(await page.evaluate(() => Math.round(window.innerHeight))).toBe(expandedTarget);

    // Duplicate native resize at already-settled height must NOT disable auto-sizing.
    await page.evaluate(() => window.dispatchEvent(new Event("resize")));
    const resizesBeforeCollapse = resizeLog.length;
    await page.getByRole("button", { name: "Hide Claude Pro trace" }).click();
    await expect.poll(() => resizeLog.length, fastPoll).toBeGreaterThan(resizesBeforeCollapse);
    const collapsedTarget = await waitForSettledAutoResize();
    expect(collapsedTarget).toBeLessThan(expandedTarget - 50);
    expect(page.viewportSize()?.height).toBe(collapsedTarget);
    expect(await page.evaluate(() => Math.round(window.innerHeight))).toBe(collapsedTarget);

    // Authoritative backend `pace://popover-manual-resize` locks manual height cleanly.
    await page.evaluate(() => {
      const emit = (window as unknown as { __PACE_EMIT__?: (e: string, p: unknown) => void })
        .__PACE_EMIT__;
      emit?.("pace://popover-manual-resize", 680);
    });
    await page.setViewportSize({ width: 376, height: 680 });
    const resizesBeforeManual = resizeLog.length;
    await page.getByRole("button", { name: "Show Claude Pro trace" }).click();
    await page.evaluate(
      () => new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r()))),
    );
    expect(page.viewportSize()?.height).toBe(680);
    expect(resizeLog.length).toBe(resizesBeforeManual);
  } finally {
    disposed = true;
    await waitDelayedResizes(false);
  }
});

test("macOS native Settings overlay drag bar never obscures scrolled controls", async ({
  page,
}) => {
  await page.setViewportSize({ width: 640, height: 460 });
  await page.addInitScript(() => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      value: {
        transformCallback: () => 0,
        invoke: async (cmd: string) => {
          switch (cmd) {
            case "get_dashboard_snapshot":
              return {
                schema_version: 2,
                captured_at_unix_secs: 1_765_000_000,
                active_count: 1,
                degraded_count: 0,
                total_providers: 5,
                bottleneck: null,
                providers: [
                  {
                    id: "claude_pro",
                    display_name: "Claude Pro",
                    short_code: "Claude",
                    source_health: "live_local",
                    detected_path: "~/.claude",
                    state: {
                      status: "active",
                      plan_label: "Claude Pro",
                      windows: [],
                      sparkline: [],
                      top_attribution: null,
                    },
                  },
                  {
                    id: "google_ultra",
                    display_name: "Google Ultra",
                    short_code: "Gemini",
                    source_health: "unconfigured",
                    detected_path: null,
                    state: { status: "unconfigured", hint: "Sign in" },
                  },
                  {
                    id: "chat_gpt_plus",
                    display_name: "ChatGPT Plus",
                    short_code: "Codex",
                    source_health: "unconfigured",
                    detected_path: null,
                    state: { status: "unconfigured", hint: "Sign in" },
                  },
                  {
                    id: "open_code_go",
                    display_name: "OpenCode Go",
                    short_code: "OpenCode",
                    source_health: "unconfigured",
                    detected_path: null,
                    state: { status: "unconfigured", hint: "Sign in" },
                  },
                  {
                    id: "grok_ultra",
                    display_name: "Grok Ultra",
                    short_code: "Grok",
                    source_health: "unconfigured",
                    detected_path: null,
                    state: { status: "unconfigured", hint: "Sign in" },
                  },
                ],
              };
            case "get_setup_status":
              return {
                launch_at_login: false,
                launch_at_login_supported: true,
                claude_detected: true,
                claude_hook: { kind: "not_configured" },
                cli_link: { kind: "not_applicable" },
                web_connectors: [
                  {
                    provider: "google_ultra",
                    display_name: "Google Ultra",
                    site_label: "gemini.google.com",
                    syncing: false,
                    state: { kind: "disconnected" },
                  },
                  {
                    provider: "grok_ultra",
                    display_name: "Grok Ultra",
                    site_label: "grok.com",
                    syncing: false,
                    state: { kind: "disconnected" },
                  },
                ],
              };
            case "get_ui_appearance":
              return {
                app_version: "1.3.6",
                host_platform: "macos",
                effective_theme: "macos",
                tray_title_supported: true,
                menu_bar_display: "icon_only",
                tray_focus: "auto",
                color_scheme: "auto",
                palette: "slate",
                density: "comfortable",
                default_layout: "all",
                app_icon: "bright",
                revision: 1,
              };
            case "get_update_notice":
              return null;
            case "get_update_install_state":
              return { installing: false, message: null };
            case "is_probe_in_flight":
              return { probing: false, seq: 0 };
            case "take_pending_settings_tab":
              return null;
            case "plugin:event|listen":
              return 0;
            default:
              return null;
          }
        },
      },
      configurable: true,
    });
  });

  await page.goto("/?window=settings&tab=providers");
  await expect(page.getByRole("heading", { name: "Providers", level: 1 })).toBeVisible();

  const hitCheck = await page.evaluate(() => {
    const body = document.querySelector<HTMLElement>(".pace-s-body");
    const btn = body?.querySelector<HTMLButtonElement>("button");
    if (!body || !btn) {
      return null;
    }
    const bodyRect = body.getBoundingClientRect();
    body.scrollTop += btn.getBoundingClientRect().top - bodyRect.top;
    const rect = btn.getBoundingClientRect();
    const hit = document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2);
    const sidebarLogo = document.querySelector<HTMLElement>(".pace-s-sidebar .pace-mark");
    const sidebarSearch = document.querySelector<HTMLElement>(".pace-s-search");
    return {
      bodyTop: bodyRect.top,
      btnTop: rect.top,
      logoTop: sidebarLogo?.getBoundingClientRect().top ?? 0,
      searchTop: sidebarSearch?.getBoundingClientRect().top ?? 0,
      hitIsButton: hit === btn || btn.contains(hit),
      hitHasDragRegion: hit?.hasAttribute("data-tauri-drag-region") ?? false,
    };
  });

  expect(hitCheck).not.toBeNull();
  expect(hitCheck?.bodyTop).toBeGreaterThanOrEqual(32);
  expect(hitCheck?.btnTop).toBeGreaterThanOrEqual(32);
  expect(hitCheck?.logoTop).toBeGreaterThanOrEqual(32);
  expect(hitCheck?.searchTop).toBeGreaterThanOrEqual(32);
  expect(hitCheck?.hitIsButton).toBe(true);
  expect(hitCheck?.hitHasDragRegion).toBe(false);
});

test("5-provider filter rail avoids label truncation and pace ticks stay flush inside tracks at 0% and 100%", async ({
  page,
}) => {
  await page.setViewportSize({ width: 376, height: 540 });
  await page.addInitScript(() => {
    const mkProvider = (
      id: string,
      displayName: string,
      shortCode: string,
      used: number,
      elapsed: number,
      pace: unknown,
    ) => ({
      id,
      display_name: displayName,
      short_code: shortCode,
      source_health: "live_local",
      detected_path: `~/.${shortCode.toLowerCase()}`,
      state: {
        status: "active",
        plan_label: displayName,
        windows: [
          {
            kind: "rolling_5h",
            pool_label: null,
            used,
            elapsed,
            window_secs: 18_000,
            resets_in_secs: Math.round((1 - elapsed) * 18_000),
            pace,
            observed_at_unix_secs: 1_765_000_000,
            cost_usd: null,
            budget_usd: null,
          },
        ],
        sparkline: [10, 20, 35, 50],
        top_attribution: null,
      },
    });
    const hot = { kind: "burning_hot", overrun_ratio: 1.5, projected_exhaustion_secs: 1800 };
    const exh = { kind: "exhausted" };
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      value: {
        transformCallback: () => 0,
        invoke: async (cmd: string) => {
          switch (cmd) {
            case "get_dashboard_snapshot":
              return {
                schema_version: 2,
                captured_at_unix_secs: 1_765_000_000,
                active_count: 5,
                degraded_count: 0,
                total_providers: 5,
                bottleneck: {
                  provider_id: "grok_ultra",
                  provider_short: "Grok",
                  pool_label: null,
                  window_kind: "rolling_5h",
                  used_percent: 100,
                  resets_in_secs: 0,
                  pace: exh,
                },
                providers: [
                  mkProvider("claude_pro", "Claude Pro", "Claude", 0.25, 0.0, hot),
                  mkProvider("google_ultra", "Google Ultra", "Gemini", 0.5, 0.5, hot),
                  mkProvider("chat_gpt_plus", "ChatGPT Plus", "Codex", 0.72, 0.4, hot),
                  mkProvider("open_code_go", "OpenCode Go", "OpenCode", 0.85, 0.6, hot),
                  mkProvider("grok_ultra", "Grok Ultra", "Grok", 1.0, 1.0, exh),
                ],
              };
            case "get_setup_status":
              return {
                launch_at_login: false,
                launch_at_login_supported: true,
                claude_detected: true,
                claude_hook: { kind: "not_configured" },
                cli_link: { kind: "not_applicable" },
                web_connectors: [],
              };
            case "get_ui_appearance":
              return {
                app_version: "1.4.0",
                host_platform: "linux",
                effective_theme: "linux",
                tray_title_supported: true,
                tray_color_mode: "dark_bar",
                menu_bar_display: "icon_only",
                tray_focus: "auto",
                color_scheme: "light",
                palette: "slate",
                density: "comfortable",
                default_layout: "all",
                app_icon: "bright",
                revision: 1,
              };
            case "get_update_notice":
              return null;
            case "get_update_install_state":
              return { installing: false, message: null };
            case "is_probe_in_flight":
              return { probing: false, seq: 0 };
            case "plugin:event|listen":
              return 0;
            default:
              return null;
          }
        },
      },
      configurable: true,
    });
  });

  await page.goto("/");
  await expect(
    page
      .getByRole("navigation", { name: "Filter providers" })
      .getByRole("button", { name: "OpenCode" }),
  ).toBeVisible();

  const geometry = await page.evaluate(() => {
    const nav = document.querySelector<HTMLElement>(".pace-filter-strip");
    const pills = Array.from(document.querySelectorAll<HTMLButtonElement>(".pace-f-pill"));
    const pillReports = pills.map((pill) => {
      const label = pill.querySelector<HTMLElement>("span");
      return {
        text: pill.textContent?.trim() ?? "",
        hasGlyph: pill.querySelector("svg") !== null,
        truncated: label ? label.scrollWidth > label.clientWidth + 0.5 : false,
      };
    });
    const ticks = Array.from(document.querySelectorAll<HTMLElement>(".pace-bullet-tick-track")).map(
      (tick) => {
        const track = tick.closest<HTMLElement>(".pace-meter-track");
        const tRect = tick.getBoundingClientRect();
        const trRect = track?.getBoundingClientRect();
        return {
          title: tick.title,
          width: tRect.width,
          inside:
            trRect !== undefined &&
            tRect.left >= trRect.left - 0.1 &&
            tRect.right <= trRect.right + 0.1,
        };
      },
    );
    return {
      navOverflow: nav ? nav.scrollWidth > nav.clientWidth + 0.5 : true,
      pillReports,
      ticks,
    };
  });

  expect(geometry.navOverflow).toBe(false);
  expect(geometry.pillReports.length).toBe(6);
  for (const pill of geometry.pillReports) {
    expect(pill.hasGlyph, `Filter pill "${pill.text}" missing provider glyph`).toBe(true);
    expect(pill.truncated, `Filter pill "${pill.text}" truncated`).toBe(false);
  }
  expect(geometry.ticks.length).toBe(5);
  for (const tick of geometry.ticks) {
    expect(tick.width, `Tick "${tick.title}" width`).toBeGreaterThanOrEqual(2);
    expect(tick.inside, `Tick "${tick.title}" escaped track`).toBe(true);
  }
});

test.describe("forced-colors mode legibility", () => {
  for (const scheme of ["dark", "light"] as const) {
    test(`keeps popover meters, Appearance swatches, and Menu Bar previews legible under ${scheme} forced colors`, async ({
      page,
    }) => {
      await page.emulateMedia({ colorScheme: scheme, forcedColors: "active" });

      for (const palette of ["slate", "stone"] as const) {
        await page.goto("/");
        await expect(page.getByRole("navigation", { name: "Filter providers" })).toBeVisible();
        await page.evaluate(
          ({ sch, pal }) => {
            document.documentElement.dataset.scheme = sch;
            document.documentElement.dataset.palette = pal;
          },
          { sch: scheme, pal: palette },
        );

        const claudeTab = page
          .getByRole("navigation", { name: "Filter providers" })
          .getByRole("button", { name: "Claude" });
        await claudeTab.click();
        await expect(claudeTab).toHaveAttribute("aria-pressed", "true");

        const styles = await page.evaluate(() => {
          const selected = document.querySelector<HTMLElement>('.pace-f-pill[aria-pressed="true"]');
          const dot = selected?.querySelector<HTMLElement>(".pace-f-dot");
          const fill = document.querySelector<HTMLElement>('[data-testid="bullet-fill"]');
          const track = document.querySelector<HTMLElement>(".pace-meter-track");
          const tickTrack = document.querySelector<HTMLElement>(".pace-bullet-tick-track");
          const tickFill = document.querySelector<HTMLElement>(".pace-bullet-tick-fill");
          const headerDot = document.querySelector<HTMLElement>(
            '[data-testid="popover-status-dot"]',
          );
          const scrubberLine = document.querySelector<SVGPolylineElement>(
            ".pace-scrub-graph polyline",
          );
          if (
            !selected ||
            !dot ||
            !fill ||
            !track ||
            !tickTrack ||
            !tickFill ||
            !headerDot ||
            !scrubberLine
          ) {
            return null;
          }
          const selStyle = getComputedStyle(selected);
          const dotStyle = getComputedStyle(dot);
          const fillStyle = getComputedStyle(fill);
          const trackStyle = getComputedStyle(track);
          return {
            selBg: selStyle.backgroundColor,
            selFg: selStyle.color,
            dotBg: dotStyle.backgroundColor,
            fillBg: fillStyle.backgroundColor,
            trackBg: trackStyle.backgroundColor,
            tickTrackBg: getComputedStyle(tickTrack).backgroundColor,
            tickFillBg: getComputedStyle(tickFill).backgroundColor,
            headerDotBg: getComputedStyle(headerDot).backgroundColor,
            scrubberStroke: getComputedStyle(scrubberLine).stroke,
          };
        });

        expect(styles).not.toBeNull();
        // Selected pill text & dot must contrast against selected pill background (never same color).
        expect(styles?.selFg).not.toBe(styles?.selBg);
        expect(styles?.dotBg).not.toBe(styles?.selBg);
        // Meter fill must contrast against track background, and both tick layers must contrast against their host surfaces.
        expect(styles?.fillBg).not.toBe(styles?.trackBg);
        expect(styles?.tickTrackBg).not.toBe(styles?.trackBg);
        expect(styles?.tickFillBg).not.toBe(styles?.fillBg);
        expect(styles?.headerDotBg).not.toBe(styles?.trackBg);
        expect(styles?.scrubberStroke).not.toBe(styles?.trackBg);
      }

      // Settings Appearance swatches must stay visible (tracks & fills contrast against Canvas) under forced colors.
      await page.goto("/?window=settings&tab=appearance");
      await expect(page.getByRole("radiogroup", { name: "Color scheme" })).toBeVisible();
      const swatchStyles = await page.evaluate(() => {
        const box = document.querySelector<HTMLElement>('[data-swatch="auto"]');
        const darkOverlay = box?.querySelector<HTMLElement>(".pace-swatch-auto-dark");
        const track = box?.querySelector<HTMLElement>(".pace-swatch-track");
        const fill = box?.querySelector<HTMLElement>(".pace-swatch-fill");
        if (!box || !darkOverlay || !track || !fill) {
          return null;
        }
        return {
          boxBg: getComputedStyle(box).backgroundColor,
          boxBorderColor: getComputedStyle(box).borderTopColor,
          darkOverlayDisplay: getComputedStyle(darkOverlay).display,
          trackBg: getComputedStyle(track).backgroundColor,
          fillBg: getComputedStyle(fill).backgroundColor,
        };
      });
      expect(swatchStyles).not.toBeNull();
      expect(swatchStyles?.darkOverlayDisplay).toBe("none");
      expect(swatchStyles?.boxBorderColor).not.toBe(swatchStyles?.boxBg);
      expect(swatchStyles?.fillBg).not.toBe(swatchStyles?.trackBg);

      // Settings Menu Bar preview tracks and fills must also remain legible under forced colors.
      await page.goto("/?window=settings&tab=menubar");
      await expect(page.getByText("Live menu bar preview")).toBeVisible();
      const trayPreviewStyles = await page.evaluate(() => {
        const fill = document.querySelector<HTMLElement>('[data-testid="tray-pill-bottom"]');
        const track = fill?.parentElement;
        if (!fill || !track) {
          return null;
        }
        const trackStyle = getComputedStyle(track);
        return {
          fillBg: getComputedStyle(fill).backgroundColor,
          trackBg: trackStyle.backgroundColor,
          trackOutlineColor: trackStyle.outlineColor,
          trackOutlineStyle: trackStyle.outlineStyle,
          trackOutlineWidth: Number.parseFloat(trackStyle.outlineWidth),
        };
      });
      expect(trayPreviewStyles).not.toBeNull();
      expect(trayPreviewStyles?.fillBg).not.toBe(trayPreviewStyles?.trackBg);
      expect(trayPreviewStyles?.trackOutlineStyle).toBe("solid");
      expect(trayPreviewStyles?.trackOutlineWidth).toBeGreaterThanOrEqual(1);
      expect(trayPreviewStyles?.trackOutlineColor).not.toBe(trayPreviewStyles?.trackBg);
    });
  }
});

const BOUNDARY_TICK_CASES = [
  {
    name: "0.2% at 0%",
    used: 0.002,
    elapsed: 0.0,
    pace: { kind: "burning_hot", overrun_ratio: 2.0, projected_exhaustion_secs: 600 },
  },
  {
    name: "40.4% at 40.5%",
    used: 0.404,
    elapsed: 0.405,
    pace: { kind: "on_pace", headroom: 0.001 },
  },
  { name: "50% at 50%", used: 0.5, elapsed: 0.5, pace: { kind: "on_pace", headroom: 0 } },
  {
    name: "99.8% at 100%",
    used: 0.998,
    elapsed: 1.0,
    pace: { kind: "on_pace", headroom: 0.002 },
  },
  {
    name: "99.95% at 100%",
    used: 0.9995,
    elapsed: 1.0,
    pace: { kind: "on_pace", headroom: 0.0005 },
  },
] as const;

test.describe("rasterized pace tick contrast, opaque surface contrast, and tray preview persistence", () => {
  for (const dpr of [1, 2] as const) {
    test(`dual-clipped pace tick keeps >= 3:1 rasterized contrast at fractional boundaries (${dpr}x)`, async ({
      browser,
    }) => {
      const context = await browser.newContext({
        viewport: { width: 376, height: 540 },
        deviceScaleFactor: dpr,
      });
      try {
        const page = await context.newPage();
        await page.addInitScript((boundaryCases) => {
          Object.defineProperty(window, "__TAURI_INTERNALS__", {
            value: {
              transformCallback: () => 0,
              invoke: async (cmd: string) => {
                switch (cmd) {
                  case "get_dashboard_snapshot":
                    return {
                      schema_version: 2,
                      captured_at_unix_secs: 1_765_000_000,
                      active_count: 1,
                      degraded_count: 0,
                      total_providers: 1,
                      bottleneck: null,
                      providers: [
                        {
                          id: "claude_pro",
                          display_name: "Claude Pro",
                          short_code: "Claude",
                          source_health: "live_local",
                          detected_path: "~/.claude",
                          state: {
                            status: "active",
                            plan_label: "Claude Pro",
                            windows: boundaryCases.map(
                              (c: {
                                name: string;
                                used: number;
                                elapsed: number;
                                pace: unknown;
                              }) => ({
                                kind: "rolling_5h",
                                pool_label: c.name,
                                used: c.used,
                                elapsed: c.elapsed,
                                window_secs: 18_000,
                                resets_in_secs: Math.round((1 - c.elapsed) * 18_000),
                                pace: c.pace,
                                observed_at_unix_secs: 1_765_000_000,
                                cost_usd: null,
                                budget_usd: null,
                              }),
                            ),
                            sparkline: [],
                            top_attribution: null,
                          },
                        },
                      ],
                    };
                  case "get_setup_status":
                    return {
                      launch_at_login: false,
                      launch_at_login_supported: true,
                      claude_detected: true,
                      claude_hook: { kind: "not_configured" },
                      cli_link: { kind: "not_applicable" },
                      web_connectors: [],
                    };
                  case "get_ui_appearance":
                    return {
                      app_version: "1.4.0",
                      host_platform: "linux",
                      effective_theme: "linux",
                      tray_title_supported: true,
                      tray_color_mode: "dark_bar",
                      menu_bar_display: "icon_only",
                      tray_focus: "auto",
                      color_scheme: "light",
                      palette: "slate",
                      density: "comfortable",
                      default_layout: "all",
                      app_icon: "bright",
                      revision: 1,
                    };
                  case "get_update_notice":
                    return null;
                  case "get_update_install_state":
                    return { installing: false, message: null };
                  case "is_probe_in_flight":
                    return { probing: false, seq: 0 };
                  case "plugin:event|listen":
                    return 0;
                  default:
                    return null;
                }
              },
            },
            configurable: true,
          });
        }, BOUNDARY_TICK_CASES);

        await page.goto("/");
        const meters = page.getByRole("meter");
        await expect(meters).toHaveCount(BOUNDARY_TICK_CASES.length);

        for (let idx = 0; idx < BOUNDARY_TICK_CASES.length; idx += 1) {
          const meter = meters.nth(idx);
          const pngBytes: number[] = Array.from(new Uint8Array(await meter.screenshot()));
          const png = await page.evaluate(async (bytes: number[]) => {
            const blob = new Blob([new Uint8Array(bytes)], { type: "image/png" });
            const bmp = await createImageBitmap(blob);
            const width = bmp.width;
            const height = bmp.height;
            const canvas = document.createElement("canvas");
            canvas.width = width;
            canvas.height = height;
            const ctx = canvas.getContext("2d");
            if (!ctx) {
              bmp.close();
              throw new Error("2D canvas context unavailable");
            }
            ctx.drawImage(bmp, 0, 0);
            const midY = Math.floor(height / 2);
            const row = Array.from(ctx.getImageData(0, midY, width, 1).data);
            bmp.close();
            return { width, height, row };
          }, pngBytes);
          const px = (x: number): [number, number, number] => {
            const clamped = Math.max(0, Math.min(png.width - 1, x));
            const off = clamped * 4;
            return [png.row[off] ?? 0, png.row[off + 1] ?? 0, png.row[off + 2] ?? 0];
          };
          const usedPx = BOUNDARY_TICK_CASES[idx]!.used * png.width;
          const rawTickLeft = BOUNDARY_TICK_CASES[idx]!.elapsed * png.width - dpr;
          const tickLeftPx = Math.max(0, Math.min(png.width - 2 * dpr, rawTickLeft));
          const tickStart = Math.floor(tickLeftPx);
          const tickEnd = Math.min(png.width - 1, Math.ceil(tickLeftPx + 2 * dpr) - 1);
          // Reference samples well away from the 2px tick footprint.
          const fillRef = usedPx >= 8 * dpr ? px(Math.floor(usedPx / 2)) : null;
          const trackRef =
            png.width - usedPx >= 8 * dpr ? px(Math.floor((usedPx + png.width) / 2)) : null;
          let bestContrast = 1;
          for (let x = tickStart; x <= tickEnd; x += 1) {
            const p = px(x);
            const bg = x + 0.5 < usedPx ? (fillRef ?? trackRef) : (trackRef ?? fillRef);
            if (bg) {
              bestContrast = Math.max(bestContrast, rgbContrastRatio(p, bg));
            }
          }
          expect(
            bestContrast,
            `Tick "${BOUNDARY_TICK_CASES[idx]!.name}" at ${dpr}x rasterized contrast`,
          ).toBeGreaterThanOrEqual(3.0);
        }

        // Verify reading surfaces stay strictly opaque (alpha === 1, backdrop-filter: none)
        // with frameless rounded corners and accessible token contrast across light/dark and slate/stone.
        const surfaceAudit = await page.evaluate(() => {
          type Rgba = [number, number, number, number];
          const rgbRe =
            /^rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)(?:\s*,\s*([\d.]+))?\s*\)$/;
          const canvas = document.createElement("canvas");
          canvas.width = 1;
          canvas.height = 1;
          const ctx = canvas.getContext("2d", { willReadFrequently: true, colorSpace: "srgb" });

          const parseCssColorToSrgb = (cssColor: string): Rgba | null => {
            const trimmed = cssColor.trim();
            if (!trimmed) return null;
            const rgbMatch = rgbRe.exec(trimmed);
            if (rgbMatch) {
              return [
                Number(rgbMatch[1]),
                Number(rgbMatch[2]),
                Number(rgbMatch[3]),
                rgbMatch[4] === undefined ? 1 : Number(rgbMatch[4]),
              ];
            }
            if (!ctx) return null;
            // Dual-sentinel check rejects invalid CSS color strings that Canvas 2D silently ignores.
            ctx.fillStyle = "#010203";
            const sentinelA = ctx.fillStyle;
            ctx.fillStyle = trimmed;
            const appliedA = ctx.fillStyle;
            ctx.fillStyle = "#040506";
            const sentinelB = ctx.fillStyle;
            ctx.fillStyle = trimmed;
            const appliedB = ctx.fillStyle;
            if (appliedA === sentinelA && appliedB === sentinelB) {
              return null;
            }
            ctx.clearRect(0, 0, 1, 1);
            ctx.fillRect(0, 0, 1, 1);
            const [r, g, b, a] = ctx.getImageData(0, 0, 1, 1).data;
            return [r!, g!, b!, a! / 255];
          };

          const resolveCssVar = (
            varName: string,
          ): { declared: string; resolved: string; rgba: Rgba | null } => {
            const declared = getComputedStyle(document.documentElement)
              .getPropertyValue(varName)
              .trim();
            const probe = document.createElement("span");
            probe.style.backgroundColor = `var(${varName})`;
            document.body.appendChild(probe);
            const resolved = getComputedStyle(probe).backgroundColor;
            probe.remove();
            return { declared, resolved, rgba: parseCssColorToSrgb(resolved) };
          };

          const shell = document.querySelector<HTMLElement>(".pace-shell");
          const tokens: Array<{
            mode: string;
            shellBg: Rgba | null;
            backdropFilter: string;
            borderRadius: string;
            bg: { declared: string; resolved: string; rgba: Rgba | null };
            ink: { declared: string; resolved: string; rgba: Rgba | null };
            muted: { declared: string; resolved: string; rgba: Rgba | null };
            warn: { declared: string; resolved: string; rgba: Rgba | null };
            crit: { declared: string; resolved: string; rgba: Rgba | null };
            accent: { declared: string; resolved: string; rgba: Rgba | null };
            focus: { declared: string; resolved: string; rgba: Rgba | null };
          }> = [];
          for (const scheme of ["light", "dark"] as const) {
            for (const palette of ["slate", "stone"] as const) {
              document.documentElement.dataset.scheme = scheme;
              document.documentElement.dataset.palette = palette;
              const shellStyle = shell ? getComputedStyle(shell) : null;
              tokens.push({
                mode: `${scheme}-${palette}`,
                shellBg: shellStyle ? parseCssColorToSrgb(shellStyle.backgroundColor) : null,
                backdropFilter: shellStyle?.backdropFilter ?? "",
                borderRadius: shellStyle?.borderRadius ?? "",
                bg: resolveCssVar("--surface"),
                ink: resolveCssVar("--ink"),
                muted: resolveCssVar("--muted"),
                warn: resolveCssVar("--warn"),
                crit: resolveCssVar("--crit"),
                accent: resolveCssVar("--accent"),
                focus: resolveCssVar("--focus"),
              });
            }
          }
          return {
            bodyBg: parseCssColorToSrgb(getComputedStyle(document.body).backgroundColor),
            tokens,
            colorEquivalence: {
              rgbWhite: parseCssColorToSrgb("rgb(255, 255, 255)"),
              hexWhite: parseCssColorToSrgb("#ffffffff"),
              srgbWhite: parseCssColorToSrgb("color(srgb 1 1 1)"),
              oklchWhite: parseCssColorToSrgb("oklch(1 0 0)"),
              oklchHalfBlack: parseCssColorToSrgb("oklch(0 0 0 / 0.5)"),
              invalid: parseCssColorToSrgb("not-a-color"),
            },
          };
        });
        // Regression: CSS Color 4 equivalents must produce identical sRGB values and never false-pass.
        expect(surfaceAudit.colorEquivalence.rgbWhite).toEqual([255, 255, 255, 1]);
        expect(surfaceAudit.colorEquivalence.hexWhite).toEqual([255, 255, 255, 1]);
        expect(surfaceAudit.colorEquivalence.srgbWhite).toEqual([255, 255, 255, 1]);
        expect(surfaceAudit.colorEquivalence.oklchWhite).toEqual([255, 255, 255, 1]);
        expect(surfaceAudit.colorEquivalence.oklchHalfBlack?.[0]).toBe(0);
        expect(surfaceAudit.colorEquivalence.oklchHalfBlack?.[1]).toBe(0);
        expect(surfaceAudit.colorEquivalence.oklchHalfBlack?.[2]).toBe(0);
        expect(surfaceAudit.colorEquivalence.oklchHalfBlack?.[3]).toBeCloseTo(0.5, 1);
        expect(surfaceAudit.colorEquivalence.invalid).toBeNull();
        // Frameless popover body stays transparent behind rounded opaque .pace-shell.
        expect(surfaceAudit.bodyBg?.[3]).toBe(0);
        for (const row of surfaceAudit.tokens) {
          expect(row.shellBg?.[3], `Opaque .pace-shell alpha ${row.mode}`).toBe(1);
          expect(row.backdropFilter, `No backdrop blur ${row.mode}`).toBe("none");
          expect(
            Number.parseFloat(row.borderRadius),
            `Rounded popover ${row.mode}`,
          ).toBeGreaterThan(0);
          expect(row.bg.declared, `Opaque --surface ${row.mode}`).not.toBe("");
          expect(row.bg.rgba?.[3], `Opaque --surface alpha ${row.mode}`).toBe(1);
          const bgRgb: [number, number, number] = [
            row.bg.rgba![0],
            row.bg.rgba![1],
            row.bg.rgba![2],
          ];
          const toRgb = (
            rgba: readonly [number, number, number, number],
          ): [number, number, number] => [rgba[0], rgba[1], rgba[2]];
          expect(
            rgbContrastRatio(toRgb(row.ink.rgba!), bgRgb),
            `Opaque ink ${row.mode} at ${dpr}x`,
          ).toBeGreaterThanOrEqual(7.0);
          expect(
            rgbContrastRatio(toRgb(row.muted.rgba!), bgRgb),
            `Opaque muted ${row.mode} at ${dpr}x`,
          ).toBeGreaterThanOrEqual(4.5);
          expect(
            rgbContrastRatio(toRgb(row.warn.rgba!), bgRgb),
            `Opaque warn ${row.mode} at ${dpr}x`,
          ).toBeGreaterThanOrEqual(4.5);
          expect(
            rgbContrastRatio(toRgb(row.crit.rgba!), bgRgb),
            `Opaque crit ${row.mode} at ${dpr}x`,
          ).toBeGreaterThanOrEqual(4.5);
          expect(
            rgbContrastRatio(toRgb(row.accent.rgba!), bgRgb),
            `Opaque accent ${row.mode} at ${dpr}x`,
          ).toBeGreaterThanOrEqual(3.0);
          expect(
            rgbContrastRatio(toRgb(row.focus.rgba!), bgRgb),
            `Opaque focus ${row.mode} at ${dpr}x`,
          ).toBeGreaterThanOrEqual(3.0);
        }
      } finally {
        await context.close();
      }
    });
  }

  test("browser tray preview persists across system light/dark theme flips after saving preferences", async ({
    browser,
  }) => {
    for (const [userAgent, lightMode, darkMode] of [
      ["Mozilla/5.0 (X11; Linux x86_64)", "dark_bar", "light_bar"],
      ["Mozilla/5.0 (Macintosh; Intel Mac OS X)", "template", "template"],
    ] as const) {
      const previewCtx = await browser.newContext({
        userAgent,
        viewport: { width: 720, height: 540 },
        colorScheme: "light",
      });
      try {
        const previewPage = await previewCtx.newPage();
        await previewPage.goto("/?window=settings&tab=menubar");
        const previewBar = previewPage.locator(".pace-menubar-preview");
        await expect(previewBar).toHaveAttribute("data-tray-mode", lightMode);
        await previewPage.emulateMedia({ colorScheme: "dark" });
        await expect(previewBar).toHaveAttribute("data-tray-mode", darkMode);
        // Save a preference (Menu bar format -> %) and confirm tray preview stays consistent.
        await previewPage
          .getByRole("radiogroup", { name: "Menu bar display" })
          .getByRole("radio", { name: "%" })
          .click();
        await expect(previewBar).toHaveAttribute("data-tray-mode", darkMode);
      } finally {
        await previewCtx.close();
      }
    }
  });
});

const WARNING_HANDOFF_MATRIX: ReadonlyArray<{
  name: string;
  deviceScaleFactor: number;
  colorScheme: "light" | "dark";
  forcedColors: "none" | "active";
}> = [
  { name: "1x light", deviceScaleFactor: 1, colorScheme: "light", forcedColors: "none" },
  { name: "2x light", deviceScaleFactor: 2, colorScheme: "light", forcedColors: "none" },
  { name: "1x dark", deviceScaleFactor: 1, colorScheme: "dark", forcedColors: "none" },
  { name: "2x dark", deviceScaleFactor: 2, colorScheme: "dark", forcedColors: "none" },
  {
    name: "1x forced-colors",
    deviceScaleFactor: 1,
    colorScheme: "dark",
    forcedColors: "active",
  },
];

test.describe("header warning handoff and Paper Mono column alignment", () => {
  for (const cfg of WARNING_HANDOFF_MATRIX) {
    test(`opens exact account drawer and holds Paper Mono columns (${cfg.name})`, async ({
      browser,
    }) => {
      const context = await browser.newContext({
        viewport: { width: 376, height: 540 },
        deviceScaleFactor: cfg.deviceScaleFactor,
        colorScheme: cfg.colorScheme,
        forcedColors: cfg.forcedColors,
      });
      try {
        const page = await context.newPage();

        await page.addInitScript(
          ({ scheme }) => {
            const now = 1_765_000_000;
            const snapshot = {
              schema_version: 2,
              captured_at_unix_secs: now,
              active_count: 2,
              degraded_count: 0,
              total_providers: 2,
              bottleneck: {
                provider_id: "google_ultra",
                provider_short: "Gemini",
                pool_label: "Claude & GPT",
                window_kind: "weekly_7d",
                used_percent: 100,
                resets_in_secs: 568_800,
                pace: { kind: "exhausted" },
                plan_label: "Google AI Ultra",
                account_label: "Personal",
                source_health: "live_local",
                observed_at_unix_secs: now - 120,
                observation_id: "obs-gem3p0000042",
              },
              providers: [
                {
                  id: "claude_pro",
                  display_name: "Claude Pro",
                  short_code: "Claude",
                  account_label: "Work",
                  source_health: "live_local",
                  detected_path: "/Users/user/.claude",
                  state: {
                    status: "active",
                    plan_label: "Claude Pro",
                    windows: [
                      {
                        kind: "rolling_5h",
                        pool_label: null,
                        used: 0.42,
                        elapsed: 0.5,
                        window_secs: 18_000,
                        resets_in_secs: 9_000,
                        pace: { kind: "on_pace", headroom: 0.08 },
                        observed_at_unix_secs: now - 60,
                        cost_usd: null,
                        budget_usd: null,
                      },
                    ],
                    sparkline: [],
                    top_attribution: null,
                  },
                },
                {
                  id: "google_ultra",
                  display_name: "Google Ultra",
                  short_code: "Gemini",
                  account_label: "Personal",
                  source_health: "live_local",
                  detected_path: "/Users/user/.gemini",
                  state: {
                    status: "active",
                    plan_label: "Google AI Ultra",
                    windows: [
                      {
                        kind: "rolling_5h",
                        pool_label: "Gemini",
                        used: 0.09,
                        elapsed: 0.4,
                        window_secs: 18_000,
                        resets_in_secs: 10_800,
                        pace: { kind: "on_pace", headroom: 0.31 },
                        observed_at_unix_secs: now - 120,
                        cost_usd: null,
                        budget_usd: null,
                      },
                      {
                        kind: "rolling_5h",
                        pool_label: "Claude & GPT",
                        used: 0,
                        elapsed: null,
                        window_secs: 18_000,
                        resets_in_secs: null,
                        pace: { kind: "unknown" },
                        observed_at_unix_secs: now - 120,
                        cost_usd: null,
                        budget_usd: null,
                      },
                      {
                        kind: "weekly_7d",
                        pool_label: "Claude & GPT",
                        used: 1,
                        elapsed: 0.2,
                        window_secs: 604_800,
                        resets_in_secs: 568_800,
                        pace: { kind: "exhausted" },
                        observed_at_unix_secs: now - 120,
                        cost_usd: null,
                        budget_usd: null,
                      },
                    ],
                    sparkline: [],
                    top_attribution: null,
                  },
                },
              ],
            };
            const w = window as unknown as Record<string, unknown>;
            w.__TAURI_INTERNALS__ = {
              invoke: async (cmd: string) => {
                if (cmd === "get_dashboard_snapshot") return snapshot;
                if (cmd === "is_probe_in_flight") return { probing: false, seq: 1 };
                if (cmd === "get_update_notice") return null;
                if (cmd === "get_update_install_state") return { installing: false, message: null };
                if (cmd === "get_setup_status") {
                  return {
                    launch_at_login: false,
                    launch_at_login_supported: false,
                    claude_detected: false,
                    claude_hook: { kind: "not_configured" },
                    cli_link: { kind: "not_applicable" },
                    web_connectors: [],
                  };
                }
                if (cmd === "get_ui_appearance") {
                  return {
                    host_platform: "linux",
                    effective_theme: "linux",
                    tray_title_supported: true,
                    tray_color_mode: scheme === "dark" ? "light_bar" : "dark_bar",
                    app_version: "1.5.0",
                    revision: 1,
                    menu_bar_display: "icon_only",
                    tray_focus: "auto",
                    color_scheme: scheme,
                    palette: "slate",
                    density: "comfortable",
                    default_layout: "all",
                    app_icon: "bright",
                  };
                }
                return null;
              },
              transformCallback: () => 1,
              unregisterCallback: () => {},
              convertFileSrc: (p: string) => p,
              metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
            };
          },
          { scheme: cfg.colorScheme },
        );

        await page.goto("/");

        const fontStatus = await page.evaluate(async () => {
          await document.fonts.ready;
          const loaded = new Set(
            Array.from(document.fonts)
              .filter((face) => face.status === "loaded")
              .map((face) => face.family.replace(/['"]/g, "")),
          );
          return {
            geist: loaded.has("Geist"),
            paperMono: loaded.has("Paper Mono"),
          };
        });
        expect(fontStatus.geist, `${cfg.name}: Geist loaded`).toBe(true);
        expect(fontStatus.paperMono, `${cfg.name}: Paper Mono loaded`).toBe(true);

        const section = page.locator('[data-provider-section="google_ultra"]');
        await expect(section).toBeVisible();

        const typography = await section.evaluate((el) => {
          const pct = el.querySelector<HTMLElement>(".pace-reading-pct");
          const reset = el.querySelector<HTMLElement>(".pace-reading-reset");
          const heading = el.querySelector<HTMLElement>("h2.pace-prov-name");
          const filterPill = document.querySelector<HTMLElement>(".pace-f-pill");
          const verdict = el.querySelector<HTMLElement>(".pace-window-row > div:last-child span");
          return {
            pctFamily: pct ? getComputedStyle(pct).fontFamily : "",
            pctWeight: pct ? getComputedStyle(pct).fontWeight : "",
            resetFamily: reset ? getComputedStyle(reset).fontFamily : "",
            resetWeight: reset ? getComputedStyle(reset).fontWeight : "",
            headingFamily: heading ? getComputedStyle(heading).fontFamily : "",
            filterFamily: filterPill ? getComputedStyle(filterPill).fontFamily : "",
            verdictFamily: verdict ? getComputedStyle(verdict).fontFamily : "",
          };
        });
        expect(typography.pctFamily, `${cfg.name}: pct font`).toContain("Paper Mono");
        expect(typography.pctWeight, `${cfg.name}: pct weight`).toBe("500");
        expect(typography.resetFamily, `${cfg.name}: reset font`).toContain("Paper Mono");
        expect(typography.resetWeight, `${cfg.name}: reset weight`).toBe("400");
        expect(typography.headingFamily, `${cfg.name}: heading Geist`).toContain("Geist");
        expect(typography.headingFamily, `${cfg.name}: heading sans`).not.toContain("Paper Mono");
        expect(typography.filterFamily, `${cfg.name}: filter Geist`).toContain("Geist");
        expect(typography.filterFamily, `${cfg.name}: filter sans`).not.toContain("Paper Mono");
        expect(typography.verdictFamily, `${cfg.name}: verdict Geist`).toContain("Geist");
        expect(typography.verdictFamily, `${cfg.name}: verdict sans`).not.toContain("Paper Mono");

        const checkGeometry = async (phase: string) => {
          const geom = await section.evaluate((el) => {
            const pctRights = Array.from(el.querySelectorAll<HTMLElement>(".pace-reading-pct")).map(
              (node) => node.getBoundingClientRect().right,
            );
            const meters = Array.from(el.querySelectorAll<HTMLElement>('[role="meter"]')).map(
              (node) => {
                const rect = node.getBoundingClientRect();
                return { left: rect.left, width: rect.width };
              },
            );
            return {
              pctRights,
              meters,
              scrollWidth: document.documentElement.scrollWidth,
            };
          });
          expect(geom.pctRights, `${cfg.name} ${phase}: pct count`).toHaveLength(3);
          expect(
            Math.max(...geom.pctRights) - Math.min(...geom.pctRights),
            `${cfg.name} ${phase}: pct right alignment`,
          ).toBeLessThanOrEqual(1);
          const lefts = geom.meters.map((m) => m.left);
          const widths = geom.meters.map((m) => m.width);
          expect(
            Math.max(...lefts) - Math.min(...lefts),
            `${cfg.name} ${phase}: meter left`,
          ).toBeLessThanOrEqual(1);
          expect(
            Math.max(...widths) - Math.min(...widths),
            `${cfg.name} ${phase}: meter width`,
          ).toBeLessThanOrEqual(1);
          expect(geom.scrollWidth, `${cfg.name} ${phase}: overflow`).toBeLessThanOrEqual(376);
        };

        await checkGeometry("before highlight");

        const warningBtn = page.getByRole("button", {
          name: "Follow Gemini 7d·Claude & GPT 100%, resets 6d 14h warning",
        });
        await expect(warningBtn).toBeVisible();
        await warningBtn.click();

        const highlighted = section.locator('[data-highlighted="true"]');
        await expect(highlighted).toContainText("100%");
        await expect(section.getByText("Personal")).toBeVisible();
        await expect(
          section.getByRole("button", { name: "Copy Google Ultra observation reference" }),
        ).toBeVisible();

        if (cfg.forcedColors === "active") {
          const borderLeft = await highlighted.evaluate(
            (el) => getComputedStyle(el).borderLeftWidth,
          );
          expect(borderLeft, `${cfg.name}: forced-colors highlight border`).toBe("2px");
        }

        await checkGeometry("after highlight");
      } finally {
        await context.close();
      }
    });
  }
});

test("64-character account and 32-character pool truncate without hiding observation age, Stale, or Copy ref at 376px", async ({
  page,
}) => {
  const longAccount = "A".repeat(64);
  const longPool = "P".repeat(32);
  await page.addInitScript(
    ({ accountLabel, poolLabel }) => {
      const now = 1_765_000_000;
      const snapshot = {
        schema_version: 2,
        captured_at_unix_secs: now,
        active_count: 1,
        degraded_count: 0,
        total_providers: 1,
        bottleneck: {
          provider_id: "google_ultra",
          provider_short: "Gemini",
          pool_label: poolLabel,
          window_kind: "weekly_7d",
          used_percent: 100,
          used_ppm: 1_000_000,
          resets_in_secs: 568_800,
          resets_at_unix_secs: now + 568_800,
          pace: { kind: "exhausted" },
          plan_label: "Google AI Ultra",
          account_label: accountLabel,
          source_health: "snapshot_cache",
          observed_at_unix_secs: now - 600,
          observation_id: "obs-longacct0042",
        },
        providers: [
          {
            id: "google_ultra",
            display_name: "Google Ultra",
            short_code: "Gemini",
            account_label: accountLabel,
            source_health: "snapshot_cache",
            detected_path: "/Users/user/.gemini",
            state: {
              status: "active",
              plan_label: "Google AI Ultra",
              windows: [
                {
                  kind: "weekly_7d",
                  pool_label: poolLabel,
                  used: 1,
                  elapsed: 0.2,
                  window_secs: 604_800,
                  resets_in_secs: 568_800,
                  resets_at_unix_secs: now + 568_800,
                  pace: { kind: "exhausted" },
                  observed_at_unix_secs: now - 600,
                  cost_usd: null,
                  budget_usd: null,
                },
              ],
              sparkline: [],
              top_attribution: null,
            },
          },
        ],
      };
      const w = window as unknown as Record<string, unknown>;
      w.__TAURI_INTERNALS__ = {
        invoke: async (cmd: string) => {
          if (cmd === "get_dashboard_snapshot") return snapshot;
          if (cmd === "is_probe_in_flight") return { probing: false, seq: 1 };
          if (cmd === "get_update_notice") return null;
          if (cmd === "get_update_install_state") return { installing: false, message: null };
          if (cmd === "get_setup_status") {
            return {
              launch_at_login: false,
              launch_at_login_supported: false,
              claude_detected: false,
              claude_hook: { kind: "not_configured" },
              cli_link: { kind: "not_applicable" },
              web_connectors: [],
            };
          }
          if (cmd === "get_ui_appearance") {
            return {
              host_platform: "linux",
              effective_theme: "linux",
              tray_title_supported: true,
              tray_color_mode: "dark_bar",
              app_version: "1.5.0",
              revision: 1,
              menu_bar_display: "icon_only",
              tray_focus: "auto",
              color_scheme: "light",
              palette: "slate",
              density: "comfortable",
              default_layout: "all",
              app_icon: "bright",
            };
          }
          return null;
        },
        transformCallback: () => 1,
        unregisterCallback: () => {},
        convertFileSrc: (p: string) => p,
        metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
      };
    },
    { accountLabel: longAccount, poolLabel: longPool },
  );

  await page.setViewportSize({ width: 376, height: 540 });
  await page.goto("/");
  await page
    .getByRole("button", { name: `Follow Gemini 7d·${longPool} 100%, resets 6d 14h warning` })
    .click();

  const staleEl = page.getByText("· Stale", { exact: true });
  const ageEl = page.getByText(/100% · observed/);
  const copyBtn = page.getByRole("button", { name: "Copy Google Ultra observation reference" });
  await expect(staleEl).toBeVisible();
  await expect(ageEl).toBeVisible();
  await expect(copyBtn).toBeVisible();

  for (const [name, locator] of [
    ["age", ageEl],
    ["stale", staleEl],
    ["copyBtn", copyBtn],
  ] as const) {
    const box = await locator.boundingBox();
    expect(box, `${name} box`).not.toBeNull();
    expect((box?.width ?? 0) > 0, `${name} visible width`).toBe(true);
    expect((box?.x ?? 0) + (box?.width ?? 0), `${name} fits 376px`).toBeLessThanOrEqual(376);
  }
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth);
  expect(overflow).toBeLessThanOrEqual(376);
});

test("Usage & Spend tab, popover Today spend strip, chart scrubbing, Paper Mono numerals, and forced-colors legibility work end-to-end", async ({
  browser,
}) => {
  const ctx = await browser.newContext({ viewport: { width: 376, height: 540 } });
  try {
    const page = await ctx.newPage();
    const consoleErrors: string[] = [];
    page.on("pageerror", (err) => consoleErrors.push(err.message));
    page.on("console", (msg) => {
      if (msg.type() === "error" || msg.type() === "warning") {
        consoleErrors.push(msg.text());
      }
    });
    await page.goto("/");

    // Popover Today usage strip is opt-in and OFF by default.
    await expect(page.getByText("Claude Pro")).toBeVisible();
    await expect(page.getByTestId("popover-spend-strip")).toHaveCount(0);

    // Expanding Claude drawer clearly labels local all-account usage separately from account evidence.
    await page.getByRole("button", { name: "Show Claude trace" }).click();
    await expect(page.getByText("Local usage (all accounts)")).toBeVisible();
    await expect(page.getByText("Today 10.6M tok")).toBeVisible();

    // Click drawer `Usage ›` -> opens Settings directly on Usage & Spend tab.
    await page.setViewportSize({ width: 720, height: 560 });
    await page.getByRole("button", { name: "Usage ›" }).click();
    await expect(page.getByRole("heading", { name: "Usage & Spend", level: 1 })).toBeVisible();
    await expect(page.getByTestId("spend-active-rate")).toContainText("14.2K tok/min");
    await expect(page.getByTestId("spend-kpi-grid")).toContainText("306M tok");
    await expect(page.getByTestId("spend-kpi-grid")).toContainText("est. $218.40");
    await expect(page.getByTestId("spend-kpi-grid")).not.toContainText("Cache saved");
    await expect(page.getByTestId("spend-token-split")).toContainText("30d split");
    await expect(page.getByTestId("spend-token-split")).toContainText("Reasoning");

    // Verify bundled Paper Mono applies to spend numerals while KPI labels use Geist Sans.
    const spendTypography = await page.evaluate(async () => {
      await document.fonts.ready;
      const kpiVal = document.querySelector<HTMLElement>(".pace-spend-kpi-val");
      const kpiLabel = document.querySelector<HTMLElement>(".pace-spend-kpi-label");
      return {
        valFamily: kpiVal ? getComputedStyle(kpiVal).fontFamily : "",
        labelFamily: kpiLabel ? getComputedStyle(kpiLabel).fontFamily : "",
      };
    });
    expect(spendTypography.valFamily).toContain("Paper Mono");
    expect(spendTypography.labelFamily).toContain("Geist");
    expect(spendTypography.labelFamily).not.toContain("Paper Mono");

    // First pointer click on unfocused chart selects the clicked earlier day (not today) without layout shift.
    const chart = page.getByTestId("spend-daily-chart");
    const chartBox = await chart.boundingBox();
    expect(chartBox).not.toBeNull();
    const chartTopBefore = chartBox?.y ?? 0;
    await page.mouse.click(
      (chartBox?.x ?? 0) + (chartBox?.width ?? 0) * 0.18,
      (chartBox?.y ?? 0) + (chartBox?.height ?? 0) * 0.5,
    );
    await expect(page.getByTestId("spend-chart-readout")).toContainText("Nov 12");
    await expect(page.getByTestId("spend-chart-readout")).not.toContainText("Dec 6");
    await expect(page.getByTestId("spend-token-split")).toContainText("Nov 12");
    await expect(page.getByTestId("spend-token-split")).not.toContainText("Reasoning");

    // Scrub via ArrowDown / ArrowUp / End / ArrowLeft without layout shift.
    await page.keyboard.press("ArrowDown");
    await expect(page.getByTestId("spend-chart-readout")).toContainText("Nov 11");
    await page.keyboard.press("ArrowUp");
    await expect(page.getByTestId("spend-chart-readout")).toContainText("Nov 12");
    await page.keyboard.press("End");
    await expect(page.getByTestId("spend-chart-readout")).toContainText("Dec 6");
    await expect(page.getByTestId("spend-token-split")).toContainText("Dec 6");
    await expect(page.getByTestId("spend-token-split")).toContainText("Reasoning");
    await expect(page.getByTestId("spend-token-split")).toContainText("80.0K");
    await page.keyboard.press("ArrowLeft");
    await expect(page.getByTestId("spend-chart-readout")).toContainText("Dec 5");
    await expect(page.getByTestId("spend-token-split")).not.toContainText("Reasoning");
    const chartTopAfter = (await chart.boundingBox())?.y ?? 0;
    expect(Math.abs(chartTopAfter - chartTopBefore)).toBeLessThanOrEqual(1);

    // Switch lookback periods: 30d -> 7d -> 90d -> 30d.
    const periodGroup = page.getByRole("radiogroup", { name: "Spend lookback period" });
    await periodGroup.getByRole("radio", { name: "7d" }).click();
    await expect(chart.locator(".pace-spend-bar-col")).toHaveCount(7);
    await expect(page.getByTestId("spend-kpi-grid")).toContainText("112M tok");
    await periodGroup.getByRole("radio", { name: "90d" }).click();
    await expect(chart.locator(".pace-spend-bar-col")).toHaveCount(90);
    await periodGroup.getByRole("radio", { name: "30d" }).click();
    await expect(chart.locator(".pace-spend-bar-col")).toHaveCount(30);

    // Switch breakdown tabs: Providers -> Models -> Projects.
    const breakdownGroup = page.getByRole("radiogroup", { name: "Spend breakdown grouping" });
    await breakdownGroup.getByRole("radio", { name: "Models" }).click();
    await expect(page.getByTestId("spend-breakdown-list")).toContainText("claude-sonnet-4-6");
    await breakdownGroup.getByRole("radio", { name: "Projects" }).click();
    await expect(page.getByTestId("spend-breakdown-list")).toContainText("dotfiles");

    // Verify Menu Bar optional tray tokens toggle stays off by default and updates live preview.
    await page.getByRole("tab", { name: "Menu Bar" }).click();
    const trayTokensToggle = page.getByRole("switch", {
      name: "Show today's tokens in menu bar",
    });
    await expect(trayTokensToggle).toHaveAttribute("aria-checked", "false");
    await trayTokensToggle.click();
    await expect(trayTokensToggle).toHaveAttribute("aria-checked", "true");
    await expect(page.locator(".pace-menubar-preview")).toContainText("18.4M tok");
    await trayTokensToggle.click();
    await expect(trayTokensToggle).toHaveAttribute("aria-checked", "false");
    await page.getByRole("tab", { name: "Usage & Spend" }).click();

    // Verify zero horizontal overflow at 720x560.
    const overflow = await page.evaluate(() => ({
      doc: document.documentElement.scrollWidth,
      client: document.documentElement.clientWidth,
    }));
    expect(overflow.doc).toBeLessThanOrEqual(overflow.client);

    // Opt into popover Today usage strip and confirm token-first strip appears cleanly on Popover.
    const stripToggle = page.getByRole("switch", { name: "Show today's spend in popover" });
    await expect(stripToggle).toHaveAttribute("aria-checked", "false");
    await stripToggle.click();
    await expect(stripToggle).toHaveAttribute("aria-checked", "true");
    await page.getByRole("button", { name: "← Back to Popover" }).click();
    await page.setViewportSize({ width: 376, height: 540 });
    const strip = page.getByTestId("popover-spend-strip");
    await expect(strip).toBeVisible();
    await expect(strip).toContainText("Today 18.4M tok");
    await expect(strip).toContainText("est. $14.20");
    await expect(strip).toContainText("30d 306M");
    expect(consoleErrors).toEqual([]);
  } finally {
    await ctx.close();
  }

  // Forced-colors accessibility check on Usage & Spend chart and breakdown meters.
  const hcCtx = await browser.newContext({
    viewport: { width: 720, height: 560 },
    forcedColors: "active",
    colorScheme: "dark",
  });
  try {
    const hcPage = await hcCtx.newPage();
    await hcPage.goto("/?window=settings&tab=spend");
    await expect(hcPage.getByTestId("spend-daily-chart")).toBeVisible();
    await hcPage.getByTestId("spend-daily-chart").focus();
    const hcCheck = await hcPage.evaluate(() => {
      const activeFill = document.querySelector<HTMLElement>(
        '.pace-spend-bar-col[data-active="true"] .pace-spend-bar-fill',
      );
      const idleFill = document.querySelector<HTMLElement>(
        '.pace-spend-bar-col[data-active="false"] .pace-spend-bar-fill',
      );
      const meter = document.querySelector<HTMLElement>(".pace-spend-bar-meter");
      return {
        activeBg: activeFill ? getComputedStyle(activeFill).backgroundColor : "",
        idleBg: idleFill ? getComputedStyle(idleFill).backgroundColor : "",
        meterBg: meter ? getComputedStyle(meter).backgroundColor : "",
        barHeight: activeFill ? activeFill.getBoundingClientRect().height : 0,
      };
    });
    expect(hcCheck.barHeight).toBeGreaterThan(4);
    expect(hcCheck.activeBg).not.toBe("");
    expect(hcCheck.activeBg).not.toBe(hcCheck.idleBg);
    expect(hcCheck.meterBg).not.toBe("");
  } finally {
    await hcCtx.close();
  }
});

test("popover displays active reset tokens without horizontal overflow at 376px", async ({
  browser,
}) => {
  const ctx = await browser.newContext({ viewport: { width: 376, height: 540 } });
  try {
    const page = await ctx.newPage();
    await page.addInitScript(() => {
      const now = 1_765_000_000;
      const snapshot = {
        schema_version: 2,
        captured_at_unix_secs: now,
        active_count: 1,
        degraded_count: 0,
        total_providers: 1,
        bottleneck: null,
        providers: [
          {
            id: "claude_pro",
            display_name: "Claude Pro",
            short_code: "Claude",
            account_label: "Work",
            source_health: "live_local",
            detected_path: "/Users/user/.claude",
            reset_tokens: {
              available_count: 1,
              usable_now: true,
              requires_limit: false,
              earliest_expires_at_unix_secs: now + 259_200,
              scope_label: "5h & 7d",
              redeem_hint: "Redeem in Claude Settings → Usage or /limit-reset",
            },
            state: {
              status: "active",
              plan_label: "Claude Pro",
              windows: [
                {
                  kind: "rolling_5h",
                  pool_label: null,
                  used: 0.35,
                  elapsed: 0.5,
                  window_secs: 18_000,
                  resets_in_secs: 9_000,
                  pace: { kind: "on_pace", headroom: 0.15 },
                  observed_at_unix_secs: now - 30,
                  cost_usd: null,
                  budget_usd: null,
                },
              ],
              sparkline: [],
              top_attribution: null,
            },
          },
        ],
      };
      const w = window as unknown as Record<string, unknown>;
      w.__TAURI_INTERNALS__ = {
        invoke: async (cmd: string) => {
          if (cmd === "get_dashboard_snapshot") return snapshot;
          if (cmd === "is_probe_in_flight") return { probing: false, seq: 1 };
          if (cmd === "get_update_notice") return null;
          if (cmd === "get_update_install_state") return { installing: false, message: null };
          if (cmd === "get_setup_status") {
            return {
              launch_at_login: false,
              launch_at_login_supported: false,
              claude_detected: false,
              claude_hook: { kind: "not_configured" },
              cli_link: { kind: "not_applicable" },
              web_connectors: [],
            };
          }
          if (cmd === "get_ui_appearance") {
            return {
              host_platform: "linux",
              effective_theme: "linux",
              tray_title_supported: true,
              tray_color_mode: "dark_bar",
              app_version: "1.5.0",
              revision: 1,
              menu_bar_display: "icon_only",
              tray_focus: "auto",
              color_scheme: "light",
              palette: "slate",
              density: "comfortable",
              default_layout: "all",
              app_icon: "bright",
            };
          }
          return null;
        },
        transformCallback: () => 1,
        unregisterCallback: () => {},
        convertFileSrc: (p: string) => p,
        metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
      };
    });
    // Anchor Date.now() to the exact snapshot timestamp while keeping timers live so
    // page-load latency never pushes the exact 3-day expiry boundary down to `exp 2d 23h`.
    await page.clock.setFixedTime(1_765_000_000_000);
    await page.goto("/");
    const row = page.locator('[data-provider-reset-tokens="claude_pro"]');
    await expect(row).toBeVisible();
    await expect(row).toContainText("1 reset available");
    await expect(row).toContainText("5h & 7d");
    await expect(row).toContainText("exp 3d 0h");
    const overflow = await page.evaluate(() => ({
      scrollWidth: document.documentElement.scrollWidth,
      clientWidth: document.documentElement.clientWidth,
    }));
    expect(overflow.scrollWidth).toBeLessThanOrEqual(376);
    expect(overflow.scrollWidth).toBeLessThanOrEqual(overflow.clientWidth);
  } finally {
    await ctx.close();
  }
});

test("Menu Bar Custom conditional rules composer updates live preview cleanly", async ({
  browser,
}) => {
  const ctx = await browser.newContext({ viewport: { width: 720, height: 560 } });
  const consoleErrors: string[] = [];
  try {
    const page = await ctx.newPage();
    page.on("console", (msg) => {
      if (msg.type() === "error") {
        consoleErrors.push(msg.text());
      }
    });
    page.on("pageerror", (err) => consoleErrors.push(String(err)));

    await page.goto("/?window=settings&tab=menubar");
    await expect(page.getByText("Live menu bar preview")).toBeVisible();

    const displayGroup = page.getByRole("radiogroup", { name: "Menu bar display" });
    await displayGroup.getByRole("radio", { name: "Custom" }).click();

    const composer = page.getByTestId("menubar-rules-composer");
    await expect(composer).toBeVisible();
    await expect(page.locator(".pace-menubar-preview")).toContainText("72% ▲");

    // Add a 3rd rule and switch it to Token sparkline.
    await composer.getByRole("button", { name: "Add rule" }).click();
    await expect(page.getByTestId("menubar-rule-2")).toBeVisible();
    await page.getByLabel("Rule 3 token").selectOption("tokensSparkline");
    await expect(page.locator(".pace-menubar-preview")).toContainText("72% ▲ · ");
    const previewText = (await page.locator(".pace-menubar-preview").textContent()) ?? "";
    expect(/[▁▂▃▄▅▆▇█]{3,8}/.test(previewText)).toBe(true);

    // Adjust rule 2 reset window from 60 min to 240 min so 3h 00m countdown joins the preview.
    await page.getByLabel("Rule 2 reset minutes").fill("240");
    await page.getByLabel("Rule 2 reset minutes").press("Enter");
    await page.getByLabel("Rule 2 reset minutes").blur();
    await expect(page.locator(".pace-menubar-preview")).toContainText("3h 00m");

    // Zero horizontal overflow and zero console errors.
    const overflow = await page.evaluate(() => ({
      scrollWidth: document.documentElement.scrollWidth,
      clientWidth: document.documentElement.clientWidth,
    }));
    expect(overflow.scrollWidth).toBeLessThanOrEqual(overflow.clientWidth);
    expect(consoleErrors).toEqual([]);
  } finally {
    await ctx.close();
  }
});

test("multi-account fleet card fits 376px in light & dark with deduplicated rail, independent drawers, and exact-account focus", async ({
  browser,
}) => {
  for (const scheme of ["light", "dark"] as const) {
    const ctx = await browser.newContext({ viewport: { width: 376, height: 540 } });
    const consoleErrors: string[] = [];
    try {
      const page = await ctx.newPage();
      page.on("console", (msg) => {
        if (msg.type() === "error") {
          consoleErrors.push(msg.text());
        }
      });
      page.on("pageerror", (err) => consoleErrors.push(String(err)));

      await page.addInitScript((colorScheme) => {
        const now = 1_765_000_000;
        const snapshot = {
          schema_version: 2,
          captured_at_unix_secs: now,
          evaluated_at_unix_secs: null,
          active_count: 3,
          degraded_count: 0,
          total_providers: 3,
          bottleneck: {
            provider_id: "claude_pro",
            provider_short: "Claude",
            pool_label: null,
            window_kind: "rolling_5h",
            used_percent: 100,
            resets_in_secs: 10_800,
            pace: { kind: "exhausted" },
            plan_label: "Claude Max",
            account_label: "Work",
            source_health: "snapshot_cache",
            observed_at_unix_secs: now,
            observation_id: "obs-worke2efocus",
            resets_at_unix_secs: now + 10_800,
            used_ppm: 1_000_000,
            window_secs: 18_000,
          },
          providers: [
            {
              id: "claude_pro",
              display_name: "Claude Pro",
              short_code: "Claude",
              account_label: "Personal",
              account_active: true,
              source_health: "live_local",
              detected_path: "/home/dev/.claude",
              state: {
                status: "active",
                plan_label: "Claude Pro",
                windows: [
                  {
                    kind: "rolling_5h",
                    pool_label: null,
                    used: 0.25,
                    elapsed: 0.5,
                    window_secs: 18_000,
                    resets_in_secs: 9_000,
                    resets_at_unix_secs: now + 9_000,
                    pace: { kind: "on_pace", headroom: 0.25 },
                    observed_at_unix_secs: now,
                    cost_usd: null,
                    budget_usd: null,
                  },
                ],
                sparkline: [5, 10, 15, 25],
                top_attribution: {
                  top_project: "personal-repo",
                  top_model: "claude-sonnet-4-6",
                  cache_hit_ratio: 0.6,
                },
              },
              last_attempt: null,
              reset_tokens: null,
            },
            {
              id: "claude_pro",
              display_name: "Claude Pro",
              short_code: "Claude",
              account_label: "Work",
              account_active: false,
              source_health: "snapshot_cache",
              detected_path: "/home/dev/.claude",
              state: {
                status: "active",
                plan_label: "Claude Max",
                windows: [
                  {
                    kind: "rolling_5h",
                    pool_label: null,
                    used: 1.0,
                    elapsed: 0.4,
                    window_secs: 18_000,
                    resets_in_secs: 10_800,
                    resets_at_unix_secs: now + 10_800,
                    pace: { kind: "exhausted" },
                    observed_at_unix_secs: now,
                    cost_usd: null,
                    budget_usd: null,
                  },
                ],
                sparkline: [25, 60, 85, 100],
                top_attribution: {
                  top_project: "work-repo",
                  top_model: "claude-opus-4-6",
                  cache_hit_ratio: 0.72,
                },
              },
              last_attempt: null,
              reset_tokens: null,
            },
            {
              id: "google_ultra",
              display_name: "Google Ultra",
              short_code: "Gemini",
              account_label: null,
              account_active: null,
              source_health: "live_local",
              detected_path: "/home/dev/.gemini",
              state: {
                status: "active",
                plan_label: "Google AI Ultra",
                windows: [
                  {
                    kind: "rolling_5h",
                    pool_label: "Gemini",
                    used: 0.15,
                    elapsed: 0.4,
                    window_secs: 18_000,
                    resets_in_secs: 10_800,
                    resets_at_unix_secs: now + 10_800,
                    pace: { kind: "on_pace", headroom: 0.25 },
                    observed_at_unix_secs: now,
                    cost_usd: null,
                    budget_usd: null,
                  },
                ],
                sparkline: [],
                top_attribution: null,
              },
              last_attempt: null,
              reset_tokens: null,
            },
          ],
        };
        (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {
          invoke: async (cmd: string) => {
            if (cmd === "get_dashboard_snapshot") return snapshot;
            if (cmd === "get_probe_in_flight") return { probing: false, seq: 0 };
            if (cmd === "get_setup_status") {
              return {
                launch_at_login_supported: false,
                launch_at_login: false,
                cli_link: { kind: "not_applicable" },
                web_connectors: [],
              };
            }
            if (cmd === "get_ui_appearance") {
              // Legacy payload with retired keys still normalizes cleanly to opaque host theme.
              return {
                revision: 1,
                app_version: "1.6.0",
                host_platform: "linux",
                theme_override: "macos",
                effective_theme: "macos",
                vibrancy: true,
                tray_title_supported: false,
                tray_color_mode: "light_bar",
                menu_bar_display: "icon_only",
                menu_bar_rules: [],
                show_tray_tokens: false,
                notify_on_reset: true,
                show_popover_spend: false,
                tray_focus: "auto",
                color_scheme: colorScheme,
                surface_material: "glass",
                palette: "slate",
                density: "comfortable",
                default_layout: "all",
                motion_speed: "natural",
                cursor_trail: true,
                cursor_effect: "warp",
                app_icon: "bright",
              };
            }
            return null;
          },
          transformCallback: () => 1,
          unregisterCallback: () => {},
          convertFileSrc: (p: string) => p,
          metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
        };
      }, scheme);

      await page.clock.install({ time: 1_765_000_000_000 });
      await page.goto("/");

      // Deduplicated filter rail shows 3 pills: All, Claude (crit dot), Gemini.
      const pills = page.getByRole("navigation", { name: "Filter providers" }).getByRole("button");
      await expect(pills).toHaveCount(3);
      await expect(pills.nth(1).locator(".pace-f-dot")).toHaveAttribute("data-severity", "crit");

      // Multi-account fleet card shows Active vs Read-only badges and count.
      const fleet = page.locator('[data-provider-fleet="claude_pro"]');
      await expect(fleet).toBeVisible();
      await expect(fleet).toContainText("2 accounts");
      await expect(fleet.locator('[data-account-state="active"]')).toHaveText("Active");
      await expect(fleet.locator('[data-account-state="readonly"]')).toHaveText("Read-only");

      // Independent drawers: opening Personal keeps Work collapsed.
      const personalBtn = page.locator('[data-provider-account-disclosure="claude_pro::Personal"]');
      const workBtn = page.locator('[data-provider-account-disclosure="claude_pro::Work"]');
      await personalBtn.click();
      await expect(personalBtn).toHaveAttribute("aria-expanded", "true");
      await expect(workBtn).toHaveAttribute("aria-expanded", "false");
      await personalBtn.click();
      await expect(personalBtn).toHaveAttribute("aria-expanded", "false");

      // Clicking header warning jumps to exact Work account and highlights only Work.
      await page.locator(".pace-header-warning-btn").click();
      await expect(workBtn).toHaveAttribute("aria-expanded", "true");
      await expect(personalBtn).toHaveAttribute("aria-expanded", "false");
      await expect(
        page.locator(
          '[data-provider-account-section="claude_pro::Work"] [data-highlighted="true"]',
        ),
      ).toHaveCount(1);
      await expect(
        page.locator(
          '[data-provider-account-section="claude_pro::Personal"] [data-highlighted="true"]',
        ),
      ).toHaveCount(0);

      // Legacy appearance keys ignore retired theme_override/glass and keep opaque host theme.
      await expect
        .poll(() =>
          page.evaluate(() => ({
            theme: document.documentElement.dataset.theme,
            scheme: document.documentElement.dataset.scheme,
            material: document.documentElement.dataset.material ?? null,
            vibrancy: document.documentElement.dataset.vibrancy ?? null,
            shellBackdrop: getComputedStyle(document.querySelector(".pace-shell")!).backdropFilter,
          })),
        )
        .toEqual({
          theme: "linux",
          scheme,
          material: null,
          vibrancy: null,
          shellBackdrop: "none",
        });

      // Zero horizontal overflow at 376px and zero console errors.
      const overflow = await page.evaluate(() => ({
        scrollWidth: document.documentElement.scrollWidth,
        clientWidth: document.documentElement.clientWidth,
      }));
      expect(overflow.scrollWidth).toBeLessThanOrEqual(376);
      expect(overflow.scrollWidth).toBeLessThanOrEqual(overflow.clientWidth);
      expect(consoleErrors).toEqual([]);
    } finally {
      await ctx.close();
    }
  }
});

test("Settings layouts wrap cleanly across 720x540, 640x460, 600x540, and 376x540", async ({
  page,
}) => {
  const consoleErrors: string[] = [];
  page.on("console", (msg) => {
    if (msg.type() === "error" || msg.type() === "warning") consoleErrors.push(msg.text());
  });
  page.on("pageerror", (err) => consoleErrors.push(String(err)));

  await page.setViewportSize({ width: 720, height: 540 });
  await page.goto("/?window=settings&tab=menubar");
  await expect(page.getByRole("heading", { name: "Menu Bar", level: 1 })).toBeVisible();
  await page
    .getByRole("radiogroup", { name: "Menu bar display" })
    .getByRole("radio", { name: "Custom" })
    .click();
  await expect(page.getByTestId("menubar-rules-composer")).toBeVisible();

  for (const vp of [
    { width: 720, height: 540 },
    { width: 640, height: 460 },
    { width: 600, height: 540 },
    { width: 376, height: 540 },
  ]) {
    await page.setViewportSize(vp);
    const metrics = await page.evaluate(() => {
      const overflow = document.documentElement.scrollWidth <= document.documentElement.clientWidth;
      const focusGroup = document.querySelector<HTMLElement>('[aria-label="Tray icon focus"]');
      const groupRect = focusGroup?.getBoundingClientRect();
      const buttonsInside = focusGroup
        ? Array.from(focusGroup.querySelectorAll("button")).every((btn) => {
            const r = btn.getBoundingClientRect();
            return (
              groupRect !== undefined &&
              r.left >= groupRect.left - 1 &&
              r.right <= groupRect.right + 1 &&
              r.bottom <= groupRect.bottom + 1
            );
          })
        : false;
      const tokenSelect = document.querySelector<HTMLSelectElement>('[aria-label="Rule 2 token"]');
      let selectFits = false;
      if (tokenSelect) {
        const style = getComputedStyle(tokenSelect);
        const canvas = document.createElement("canvas");
        const ctx = canvas.getContext("2d");
        const textWidth = ctx
          ? ((ctx.font = `${style.fontWeight} ${style.fontSize} ${style.fontFamily}`),
            ctx.measureText("Reset countdown").width)
          : 0;
        const padding =
          Number.parseFloat(style.paddingLeft) + Number.parseFloat(style.paddingRight);
        selectFits = tokenSelect.getBoundingClientRect().width >= textWidth + padding + 14;
      }
      return { overflow, buttonsInside, selectFits };
    });
    expect(metrics.overflow, `overflow at ${vp.width}x${vp.height}`).toBe(true);
    expect(metrics.buttonsInside, `Allowance focus bounds at ${vp.width}x${vp.height}`).toBe(true);
    expect(metrics.selectFits, `Reset countdown width at ${vp.width}x${vp.height}`).toBe(true);
  }

  // Inline Settings at 376x540 keeps tabs on one row and KPI grid switches to 2 columns.
  await page.goto("/");
  await page.setViewportSize({ width: 376, height: 540 });
  await page.getByRole("button", { name: "Settings…" }).click();
  await expect(page.getByRole("heading", { name: "Appearance", level: 1 })).toBeVisible();
  const compactMetrics = await page.evaluate(() => {
    const tablist = document.querySelector<HTMLElement>('[role="tablist"]');
    const tabs = tablist ? Array.from(tablist.querySelectorAll<HTMLElement>('[role="tab"]')) : [];
    const tabTops = new Set(tabs.map((t) => Math.round(t.getBoundingClientRect().top)));
    const back = document.querySelector<HTMLElement>(".pace-s-back");
    const about = document.querySelector<HTMLElement>(".pace-s-foot button");
    const sameHeaderRow =
      back !== null &&
      about !== null &&
      Math.abs(back.getBoundingClientRect().top - about.getBoundingClientRect().top) <= 6;
    const sidebar = document.querySelector<HTMLElement>(".pace-s-sidebar");
    const domOrder = sidebar
      ? Array.from(sidebar.querySelectorAll<HTMLElement>("button, input")).map(
          (el) => el.getAttribute("aria-label") ?? el.textContent?.trim() ?? "",
        )
      : [];
    return {
      singleTabRow: tabTops.size === 1,
      sameHeaderRow,
      domOrderPrefix: domOrder.slice(0, 4),
    };
  });
  expect(compactMetrics.singleTabRow).toBe(true);
  expect(compactMetrics.sameHeaderRow).toBe(true);
  expect(compactMetrics.domOrderPrefix).toEqual([
    "← Back to Popover",
    "About",
    "Search Settings",
    "Appearance",
  ]);

  await page.getByRole("tab", { name: "Usage & Spend" }).click();
  await expect(page.getByRole("heading", { name: "Usage & Spend", level: 1 })).toBeVisible();
  await page
    .getByRole("radiogroup", { name: "Spend lookback period" })
    .getByRole("radio", { name: "90d" })
    .click();
  const spendMetrics = await page.evaluate(() => {
    const grid = document.querySelector<HTMLElement>('[data-testid="spend-kpi-grid"]');
    const cols = grid ? getComputedStyle(grid).gridTemplateColumns.split(" ").length : 0;
    const readout = document.querySelector<HTMLElement>('[data-testid="spend-chart-readout"]');
    const peakSpan = readout?.querySelector<HTMLElement>(".pace-spend-num");
    const unclipped =
      readout !== null &&
      peakSpan != null &&
      peakSpan.scrollWidth <= peakSpan.clientWidth + 1 &&
      getComputedStyle(peakSpan).textOverflow !== "ellipsis";
    return { cols, text: readout?.textContent ?? "", unclipped };
  });
  expect(spendMetrics.cols).toBe(2);
  expect(spendMetrics.text).toContain("Nov 18");
  expect(spendMetrics.unclipped).toBe(true);
  const compactChart = page.getByRole("slider", { name: "Daily spend activity chart" });
  const measureCompactReadout = () =>
    page.evaluate(() => {
      const readout = document.querySelector<HTMLElement>('[data-testid="spend-chart-readout"]');
      const chart = document.querySelector<HTMLElement>('[data-testid="spend-daily-chart"]');
      if (!readout || !chart) return null;
      const rr = readout.getBoundingClientRect();
      const cr = chart.getBoundingClientRect();
      return { readoutH: rr.height, deltaY: cr.top - rr.bottom, chartY: cr.top };
    });
  const compactBefore = await measureCompactReadout();
  expect(compactBefore).not.toBeNull();
  await compactChart.focus();
  await page.keyboard.press("End");
  await expect(page.getByTestId("spend-chart-readout")).toContainText("Dec 6");
  const compactAfterEnd = await measureCompactReadout();
  expect(compactAfterEnd).not.toBeNull();
  expect(
    Math.abs((compactAfterEnd?.readoutH ?? 0) - (compactBefore?.readoutH ?? 0)),
  ).toBeLessThanOrEqual(1);
  expect(
    Math.abs((compactAfterEnd?.deltaY ?? 0) - (compactBefore?.deltaY ?? 0)),
  ).toBeLessThanOrEqual(1);
  await page.keyboard.press("ArrowLeft");
  await expect(page.getByTestId("spend-chart-readout")).toContainText("Dec 5");
  const compactAfterLeft = await measureCompactReadout();
  expect(
    Math.abs((compactAfterLeft?.chartY ?? 0) - (compactAfterEnd?.chartY ?? 0)),
  ).toBeLessThanOrEqual(1);
  const compactOverflow = await page.evaluate(() => ({
    doc: document.documentElement.scrollWidth,
    client: document.documentElement.clientWidth,
  }));
  expect(compactOverflow.doc).toBeLessThanOrEqual(compactOverflow.client);

  // Dedicated Settings Spend readout height stays locked (<= 1px shift) across container breakpoints.
  await page.goto("/?window=settings&tab=spend");
  await expect(page.getByRole("heading", { name: "Usage & Spend", level: 1 })).toBeVisible();
  for (const period of ["30d", "90d"]) {
    await page
      .getByRole("radiogroup", { name: "Spend lookback period" })
      .getByRole("radio", { name: period })
      .click();
    for (const width of [376, 560, 561, 580, 600, 640, 720]) {
      await page.setViewportSize({ width, height: 760 });
      await page.evaluate(
        () => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))),
      );
      const before = await page.evaluate(() => {
        const readout = document.querySelector<HTMLElement>('[data-testid="spend-chart-readout"]');
        const chart = document.querySelector<HTMLElement>('[data-testid="spend-daily-chart"]');
        if (!readout || !chart) return null;
        const rr = readout.getBoundingClientRect();
        const cr = chart.getBoundingClientRect();
        return {
          readoutH: rr.height,
          deltaY: cr.top - rr.bottom,
          chartY: cr.top,
          overflow: document.documentElement.scrollWidth <= document.documentElement.clientWidth,
        };
      });
      expect(before, `before metrics at ${period} ${width}px`).not.toBeNull();
      expect(before?.overflow, `overflow at ${period} ${width}px`).toBe(true);
      await page.getByTestId("spend-daily-chart").focus();
      await page.keyboard.press("End");
      await expect(page.getByTestId("spend-chart-readout")).toContainText("Dec 6");
      await page.evaluate(
        () => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))),
      );
      const after = await page.evaluate(() => {
        const readout = document.querySelector<HTMLElement>('[data-testid="spend-chart-readout"]');
        const chart = document.querySelector<HTMLElement>('[data-testid="spend-daily-chart"]');
        if (!readout || !chart) return null;
        const rr = readout.getBoundingClientRect();
        const cr = chart.getBoundingClientRect();
        return { readoutH: rr.height, deltaY: cr.top - rr.bottom, chartY: cr.top };
      });
      expect(after, `after metrics at ${period} ${width}px`).not.toBeNull();
      expect(
        Math.abs((after?.readoutH ?? 0) - (before?.readoutH ?? 0)),
        `readoutH delta at ${period} ${width}px`,
      ).toBeLessThanOrEqual(1);
      expect(
        Math.abs((after?.deltaY ?? 0) - (before?.deltaY ?? 0)),
        `gap delta at ${period} ${width}px`,
      ).toBeLessThanOrEqual(1);
      expect(
        Math.abs((after?.chartY ?? 0) - (before?.chartY ?? 0)),
        `chartY delta at ${period} ${width}px`,
      ).toBeLessThanOrEqual(1);
      await page.keyboard.press("Escape");
      await page.evaluate(() => {
        if (document.activeElement instanceof HTMLElement) {
          document.activeElement.blur();
        }
      });
    }
  }
  expect(consoleErrors).toEqual([]);
});

test("Settings Providers renders shared-scale allowance history comparison cleanly at 720x540 and 376x540", async ({
  page,
}) => {
  const consoleErrors: string[] = [];
  page.on("console", (msg) => {
    if (msg.type() === "error") consoleErrors.push(msg.text());
  });
  page.on("pageerror", (err) => consoleErrors.push(String(err)));

  // Never rendered in Layer 1 Popover.
  await page.setViewportSize({ width: 376, height: 540 });
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "pace", level: 1 })).toBeVisible();
  await expect(page.getByTestId("allowance-compare-card")).toHaveCount(0);

  // Never rendered inside Usage & Spend (never mix tokens/USD with quota %).
  await page.setViewportSize({ width: 720, height: 540 });
  await page.goto("/?window=settings&tab=spend");
  await expect(page.getByRole("heading", { name: "Usage & Spend", level: 1 })).toBeVisible();
  await expect(page.getByTestId("allowance-compare-card")).toHaveCount(0);

  // Rendered in Settings -> Providers with aligned bounds and synchronized scrubbing.
  await page.goto("/?window=settings&tab=providers");
  await expect(page.getByRole("heading", { name: "Providers", level: 1 })).toBeVisible();
  const card = page.getByTestId("allowance-compare-card");
  await card.scrollIntoViewIfNeeded();
  await expect(card).toBeVisible();
  await expect(card).toContainText("5h window · 3 accounts");
  await expect(card.getByTestId("compare-peer-claude_pro::Personal")).toContainText(
    "▲ Burning hot",
  );
  await expect(card.getByTestId("compare-peer-google_ultra::")).toContainText("Google AI · Gemini");
  // Healthy peers stay neutral monochrome; warning peer uses amber.
  await expect(
    card
      .locator('[data-testid="compare-peer-claude_pro::Personal"] .pace-scrub-graph polyline')
      .first(),
  ).toHaveAttribute("stroke", "var(--warn-fill)");
  await expect(
    card.locator('[data-testid="compare-peer-google_ultra::"] .pace-scrub-graph polyline').first(),
  ).toHaveAttribute("stroke", "var(--bar-neutral)");
  await expect(
    card.locator('[data-testid="compare-peer-chat_gpt_plus::"] .pace-scrub-graph polyline').first(),
  ).toHaveAttribute("stroke", "var(--bar-neutral)");

  // Default Latest position shows all three peers on the shared scale.
  await expect(card.getByTestId("compare-reading-claude_pro::Personal")).toContainText("72%");
  await expect(card.getByTestId("compare-reading-google_ultra::")).toContainText("34%");
  await expect(card.getByTestId("compare-reading-chat_gpt_plus::")).toContainText("24%");

  // Shared x-axis width matches across every peer plot.
  const plotWidths720 = await card.evaluate(() =>
    Array.from(
      document.querySelectorAll<HTMLElement>(".pace-compare-plot-wrap .pace-scrub-graph"),
    ).map((el) => Math.round(el.getBoundingClientRect().width)),
  );
  expect(plotWidths720.length).toBe(3);
  expect(new Set(plotWidths720).size).toBe(1);

  // Scrubbing to Claude's earliest reading (1_764_989_100): peers without data show No reading & dashed cursor without dot.
  const slider = card.getByRole("slider", { name: "Compare 5h allowance history" });
  await expect(slider).toHaveAttribute("min", "1764989100");
  await expect(slider).toHaveAttribute("max", "1765000000");
  await slider.fill("1764989100");
  await expect(card.getByTestId("compare-reading-claude_pro::Personal")).toContainText("42%");
  await expect(card.getByTestId("compare-reading-google_ultra::")).toHaveAttribute(
    "data-no-reading",
    "true",
  );
  await expect(card.getByTestId("compare-reading-chat_gpt_plus::")).toHaveAttribute(
    "data-no-reading",
    "true",
  );
  await expect(
    card.locator('[data-testid="compare-peer-google_ultra::"] .pace-scrub-cursor'),
  ).toHaveAttribute("data-gap", "true");
  await expect(
    card.locator('[data-testid="compare-peer-google_ultra::"] .pace-scrub-dot'),
  ).toHaveCount(0);

  // Scrubbing to Claude's reset boundary (1_764_993_000).
  await slider.fill("1764993000");
  await expect(card.getByTestId("compare-reading-claude_pro::Personal")).toContainText("6%");
  await expect(card.getByTestId("compare-reading-claude_pro::Personal")).toContainText("Reset");

  // Scrubbing to Google AI's first reading (1_764_996_400, inside Claude's offline gap):
  // slider fraction matches chart hairline elapsed position (~67.0%) on uneven timestamps.
  await slider.fill("1764996400");
  await expect(card.getByTestId("compare-reading-claude_pro::Personal")).toHaveAttribute(
    "data-no-reading",
    "true",
  );
  await expect(card.getByTestId("compare-peer-claude_pro::Personal")).toContainText("Offline gap");
  await expect(card.getByTestId("compare-reading-google_ultra::")).toContainText("12%");
  await expect(card.getByTestId("compare-reading-chat_gpt_plus::")).toHaveAttribute(
    "data-no-reading",
    "true",
  );
  const alignment = await card.evaluate(() => {
    const input = document.querySelector<HTMLInputElement>(
      '[aria-label="Compare 5h allowance history"]',
    );
    const cursor = document.querySelector<HTMLElement>(
      '[data-testid="compare-peer-google_ultra::"] .pace-scrub-cursor',
    );
    if (!input || !cursor) return null;
    const min = Number(input.min);
    const max = Number(input.max);
    const val = Number(input.value);
    const sliderPct = ((val - min) / (max - min)) * 100;
    const cursorPct = Number.parseFloat(cursor.style.left);
    return { val, sliderPct, cursorPct };
  });
  expect(alignment).not.toBeNull();
  expect(alignment?.val).toBe(1_764_996_400);
  expect(Math.abs((alignment?.sliderPct ?? 0) - (alignment?.cursorPct ?? 0))).toBeLessThanOrEqual(
    0.5,
  );
  // Keyboard stepping moves cleanly between union timestamps.
  await slider.focus();
  await page.keyboard.press("ArrowRight");
  await expect(slider).toHaveValue("1764997300");
  await page.keyboard.press("ArrowLeft");
  await expect(slider).toHaveValue("1764996400");

  // Zero horizontal overflow at 720x540 and 376x540.
  for (const vp of [
    { width: 720, height: 540 },
    { width: 376, height: 540 },
  ]) {
    await page.setViewportSize(vp);
    await card.scrollIntoViewIfNeeded();
    const overflow = await page.evaluate(() => {
      const main = document.querySelector<HTMLElement>("main.pace-s-body");
      return {
        doc: document.documentElement.scrollWidth,
        client: document.documentElement.clientWidth,
        mainScroll: main?.scrollWidth ?? 0,
        mainClient: main?.clientWidth ?? 0,
      };
    });
    expect(overflow.doc, `doc overflow at ${vp.width}x${vp.height}`).toBeLessThanOrEqual(
      overflow.client,
    );
    expect(overflow.mainScroll, `main overflow at ${vp.width}x${vp.height}`).toBeLessThanOrEqual(
      overflow.mainClient,
    );
  }
  // Warning text cue remains visible at 376x540 (never color-only).
  await expect(card.getByTestId("compare-peer-claude_pro::Personal")).toContainText(
    "▲ Burning hot",
  );
  await expect(card.getByTestId("compare-peer-google_ultra::")).toContainText("Google AI · Gemini");

  expect(consoleErrors).toEqual([]);
});
