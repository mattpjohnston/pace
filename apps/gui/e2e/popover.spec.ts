import { expect, test } from "@playwright/test";

test.use({ viewport: { width: 376, height: 460 } });

test("popover renders bullet meters, preserves Tab focus, and switches to inspector", async ({
  page,
}) => {
  await page.goto("/");

  await expect(page.getByRole("heading", { name: "pace", level: 1 })).toBeVisible();
  await expect(page.getByRole("meter", { name: "Claude Pro 5h quota" })).toHaveAttribute(
    "aria-valuenow",
    "72",
  );
  await expect(page.getByText("5h·Gemini")).toBeVisible();
  await expect(page.getByText("Not connected: Grok")).toBeVisible();

  const meters = page.getByRole("meter");
  const count = await meters.count();
  for (let i = 0; i < count; i += 1) {
    const box = await meters.nth(i).boundingBox();
    expect(box).not.toBeNull();
    expect(box?.width ?? 0).toBeGreaterThanOrEqual(80);
  }

  // Tab moves keyboard focus natively across controls instead of toggling Inspector unexpectedly.
  await page.keyboard.press("Tab");
  await page.keyboard.press("Tab");
  const inspectorBtn = page.getByRole("button", { name: "Inspector" });
  const connectBtn = page.getByRole("button", { name: "Connect", exact: true });
  await expect(inspectorBtn).toBeFocused();
  await expect(connectBtn).toBeVisible();

  const popoverOverflow = await page.evaluate(() => {
    const panels = Array.from(
      document.querySelectorAll<HTMLElement>(".overflow-y-auto, header, .border-t"),
    );
    return {
      doc: document.documentElement.scrollWidth,
      overflows: panels.some((el) => el.scrollWidth > el.clientWidth),
    };
  });
  expect(popoverOverflow.doc).toBeLessThanOrEqual(376);
  expect(popoverOverflow.overflows).toBe(false);

  const inspectorBox = await inspectorBtn.boundingBox();
  const connectBox = await connectBtn.boundingBox();
  expect(inspectorBox).not.toBeNull();
  expect(connectBox).not.toBeNull();
  expect((inspectorBox?.x ?? 0) + (inspectorBox?.width ?? 0)).toBeLessThanOrEqual(376);
  expect((connectBox?.x ?? 0) + (connectBox?.width ?? 0)).toBeLessThanOrEqual(376);

  await page.getByRole("button", { name: "Inspector" }).click();
  await expect(page.getByRole("tab", { name: "Details" })).toHaveAttribute("aria-selected", "true");
  const diagnostics = page.locator("details", { hasText: "CLI paths & diagnostics" });
  await expect(diagnostics).toBeVisible();
  await expect(diagnostics).not.toHaveAttribute("open", "");
  await expect(page.locator("code", { hasText: "grok login" })).toBeHidden();
  await expect(page.getByRole("img", { name: "Claude Pro burn trend" })).toBeVisible();

  await diagnostics.locator("summary").click();
  await expect(diagnostics).toHaveAttribute("open", "");
  await expect(page.locator("code", { hasText: "grok login" })).toBeVisible();
  await diagnostics.locator("summary").click();

  await page.getByRole("tab", { name: "Settings" }).click();
  await expect(page.getByRole("tab", { name: "Settings" })).toHaveAttribute(
    "aria-selected",
    "true",
  );
  await expect(page.getByRole("heading", { name: "Providers", level: 2 })).toBeVisible();
  await expect(page.getByRole("heading", { name: "Preferences", level: 2 })).toBeVisible();
  await expect(page.getByRole("switch", { name: "Launch at login" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Sign in to Grok Ultra" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Check now" })).toBeVisible();
  await expect(page.getByText(/Claude Code hook/i)).toHaveCount(0);

  const compactBtn = page.getByRole("button", { name: "Compact HUD" });
  const footerBox = await compactBtn.boundingBox();
  expect(footerBox).not.toBeNull();
  expect((footerBox?.y ?? 0) + (footerBox?.height ?? 0)).toBeLessThanOrEqual(460);
  const inspectorOverflow = await page.evaluate(() => {
    const panels = Array.from(
      document.querySelectorAll<HTMLElement>(".overflow-y-auto, header, .border-t"),
    );
    return {
      doc: document.documentElement.scrollWidth,
      overflows: panels.some((el) => el.scrollWidth > el.clientWidth),
    };
  });
  expect(inspectorOverflow.doc).toBeLessThanOrEqual(376);
  expect(inspectorOverflow.overflows).toBe(false);

  await compactBtn.click();
  await expect(page.getByText("Not connected: Grok")).toBeVisible();

  await connectBtn.focus();
  await page.keyboard.press("Enter");
  const setupRegion = page.getByRole("region", { name: "Providers" });
  await expect(setupRegion).toBeVisible();
  await expect(setupRegion).toBeFocused();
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
            detected_path: "/Users/matt/.claude",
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
            case "take_pending_open_setup":
              return false;
            case "get_ui_appearance":
              return {
                host_platform: "macos",
                effective_theme: "macos",
                vibrancy: true,
                tray_title_supported: true,
                menu_bar_display: "icon_only",
                theme_override: "auto",
                tray_focus: "auto",
                revision: 0,
              };
            case "set_menu_bar_display":
            case "set_platform_theme":
            case "set_tray_focus":
              return {
                host_platform: "macos",
                effective_theme: "macos",
                vibrancy: true,
                tray_title_supported: true,
                menu_bar_display: "icon_only",
                theme_override: "auto",
                tray_focus: "auto",
                revision: 1,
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
  await expect(page.getByText(`▲ Grok Ultra`)).toBeVisible();

  const popoverOverflow = await page.evaluate(() => {
    const els = Array.from(
      document.querySelectorAll<HTMLElement>(".overflow-y-auto, header, .border-t, section"),
    );
    return {
      doc: document.documentElement.scrollWidth,
      overflows: els.some((el) => el.scrollWidth > el.clientWidth),
    };
  });
  expect(popoverOverflow.doc).toBeLessThanOrEqual(376);
  expect(popoverOverflow.overflows).toBe(false);

  const popoverInspectorBtn = page.getByRole("button", { name: "Inspector" });
  const popoverFooterBox = await popoverInspectorBtn.boundingBox();
  expect(popoverFooterBox).not.toBeNull();
  expect((popoverFooterBox?.y ?? 0) + (popoverFooterBox?.height ?? 0)).toBeLessThanOrEqual(460);

  await popoverInspectorBtn.click();
  await expect(page.getByText(`▲ Degraded: ${longDegradedUrl}`)).toBeVisible();

  const compactBtn = page.getByRole("button", { name: "Compact HUD" });
  const inspectorFooterBox = await compactBtn.boundingBox();
  expect(inspectorFooterBox).not.toBeNull();
  expect((inspectorFooterBox?.y ?? 0) + (inspectorFooterBox?.height ?? 0)).toBeLessThanOrEqual(460);

  const inspectorOverflow = await page.evaluate(() => {
    const els = Array.from(
      document.querySelectorAll<HTMLElement>(".overflow-y-auto, header, .border-t, section"),
    );
    return {
      doc: document.documentElement.scrollWidth,
      overflows: els.some((el) => el.scrollWidth > el.clientWidth),
      resizes: (window as unknown as { __PACE_RESIZES__?: number[] }).__PACE_RESIZES__ ?? [],
    };
  });
  expect(inspectorOverflow.doc).toBeLessThanOrEqual(376);
  expect(inspectorOverflow.overflows).toBe(false);
  expect(inspectorOverflow.resizes.length).toBeGreaterThan(0);
  for (const h of inspectorOverflow.resizes) {
    expect(h).toBeGreaterThan(0);
    expect(h).toBeLessThanOrEqual(520);
  }
});

test("shrunken loading popover grows back to fit populated cards and inspector", async ({
  page,
}) => {
  const resizeLog: number[] = [];
  await page.exposeFunction("__paceTestResize", async (height: number) => {
    const clamped = Math.max(220, Math.min(520, Math.round(height)));
    resizeLog.push(clamped);
    await page.setViewportSize({ width: 376, height: clamped });
    return clamped;
  });

  await page.addInitScript(() => {
    const callbacks = new Map<number, (event: unknown) => void>();
    const listeners = new Map<string, number[]>();
    let nextCbId = 0;
    let resolveInitialSnapshot: ((snap: unknown) => void) | undefined;

    let uiAppearance = {
      host_platform: "macos",
      effective_theme: "macos",
      vibrancy: true,
      tray_title_supported: true,
      menu_bar_display: "icon_only",
      theme_override: "auto",
      tray_focus: "auto",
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
          args?: {
            height?: number;
            event?: string;
            handler?: number;
            display?: string;
            theme?: string;
            focus?: string;
          },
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
            case "take_pending_open_setup":
              return false;
            case "get_ui_appearance":
              return { ...uiAppearance };
            case "set_menu_bar_display":
              if (typeof args?.display === "string") {
                uiAppearance = {
                  ...uiAppearance,
                  menu_bar_display: args.display,
                  revision: uiAppearance.revision + 1,
                };
              }
              return { ...uiAppearance };
            case "set_platform_theme":
              if (typeof args?.theme === "string") {
                const effective = args.theme === "auto" ? uiAppearance.host_platform : args.theme;
                uiAppearance = {
                  ...uiAppearance,
                  theme_override: args.theme,
                  effective_theme: effective,
                  vibrancy: effective === uiAppearance.host_platform,
                  revision: uiAppearance.revision + 1,
                };
              }
              return { ...uiAppearance };
            case "set_tray_focus":
              if (typeof args?.focus === "string") {
                uiAppearance = {
                  ...uiAppearance,
                  tray_focus: args.focus,
                  revision: uiAppearance.revision + 1,
                };
              }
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
    const populated = {
      schema_version: 1,
      captured_at_unix_secs: 1_765_000_005,
      total_providers: 5,
      active_count: 3,
      degraded_count: 1,
      bottleneck: {
        provider_id: "claude_pro",
        provider_short: "3P",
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
          short_code: "3P",
          source_health: "live_local",
          detected_path: "/Users/matt/.claude",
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
          detected_path: "/Users/matt/.gemini",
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
          id: "chatgpt_plus",
          display_name: "ChatGPT Plus",
          short_code: "Codex",
          source_health: "live_local",
          detected_path: "/Users/matt/.codex",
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
          detected_path: "/Users/matt/.grok",
          state: { status: "degraded", reason: "Run `grok login`" },
        },
        {
          id: "opencode_go",
          display_name: "OpenCode Go",
          short_code: "OpenCode",
          source_health: "missing",
          detected_path: null,
          state: { status: "unconfigured", hint: "Not detected" },
        },
      ],
    };
    resolveInitial?.(populated);
    emit?.("pace://probe-state", { probing: false, seq: 2 });
  });

  await expect(page.getByText("Google AI Ultra")).toBeVisible();
  await expect(page.getByText("ChatGPT Plus")).toBeVisible();
  await expect.poll(() => page.viewportSize()?.height ?? 0).toBeGreaterThanOrEqual(340);
  await expect.poll(() => page.viewportSize()?.height ?? 999).toBeLessThanOrEqual(520);
  await expect
    .poll(() =>
      page.evaluate(() => {
        const scroller = document.querySelector<HTMLElement>(".overflow-y-auto");
        return scroller ? scroller.scrollHeight - scroller.clientHeight : -1;
      }),
    )
    .toBeLessThanOrEqual(0);

  const inspectorBtn = page.getByRole("button", { name: "Inspector" });
  const inspectorBox = await inspectorBtn.boundingBox();
  expect(inspectorBox).not.toBeNull();
  expect((inspectorBox?.y ?? 0) + (inspectorBox?.height ?? 0)).toBeLessThanOrEqual(
    page.viewportSize()?.height ?? 0,
  );

  await inspectorBtn.click();
  await expect(page.getByText("pace · claude-sonnet-4-6")).toBeVisible();
  await expect(page.getByText(/undefined/)).toHaveCount(0);
  await page.getByRole("tab", { name: "Settings" }).click();
  await expect(page.getByRole("heading", { name: "Providers", level: 2 })).toBeVisible();
  await expect
    .poll(() =>
      page.evaluate(() => ({
        theme: document.documentElement.dataset.theme,
        vibrancy: document.documentElement.dataset.vibrancy,
      })),
    )
    .toEqual({ theme: "macos", vibrancy: "true" });

  const menuGroup = page.getByRole("radiogroup", { name: "Menu bar display" });
  const themeGroup = page.getByRole("radiogroup", { name: "OS appearance theme" });
  const focusGroup = page.getByRole("radiogroup", { name: "Tray icon focus" });

  await menuGroup.getByRole("radio", { name: "Icon" }).focus();
  await page.keyboard.press("ArrowRight");
  await expect(menuGroup.getByRole("radio", { name: "%" })).toHaveAttribute("aria-checked", "true");
  await page.keyboard.press("ArrowRight");
  await expect(menuGroup.getByRole("radio", { name: "Full" })).toHaveAttribute(
    "aria-checked",
    "true",
  );

  await focusGroup.getByRole("radio", { name: "All" }).click();
  await expect(focusGroup.getByRole("radio", { name: "All" })).toHaveAttribute(
    "aria-checked",
    "true",
  );
  await focusGroup.getByRole("radio", { name: "Codex" }).click();
  await expect(focusGroup.getByRole("radio", { name: "Codex" })).toHaveAttribute(
    "aria-checked",
    "true",
  );
  await page.keyboard.press("Home");
  await expect(focusGroup.getByRole("radio", { name: "Auto" })).toHaveAttribute(
    "aria-checked",
    "true",
  );

  for (const [label, expectedTheme, expectedVibrancy] of [
    ["Win", "windows", "false"],
    ["Linux", "linux", "false"],
    ["macOS", "macos", "true"],
  ] as const) {
    const resizesBefore = resizeLog.length;
    await themeGroup.getByRole("radio", { name: label }).click();
    await expect
      .poll(() =>
        page.evaluate(() => ({
          theme: document.documentElement.dataset.theme,
          vibrancy: document.documentElement.dataset.vibrancy,
        })),
      )
      .toEqual({ theme: expectedTheme, vibrancy: expectedVibrancy });
    await expect
      .poll(() =>
        page.evaluate(() => {
          const doc = document.documentElement;
          const shell = document.querySelector<HTMLElement>(".pace-shell");
          const scroller = document.querySelector<HTMLElement>(".overflow-y-auto");
          return {
            docOverflow: doc.scrollWidth - doc.clientWidth,
            shellOverflow: shell ? shell.scrollWidth - shell.clientWidth : 999,
            scrollerHOverflow: scroller ? scroller.scrollWidth - scroller.clientWidth : 999,
          };
        }),
      )
      .toEqual({ docOverflow: 0, shellOverflow: 0, scrollerHOverflow: 0 });
    await page.evaluate(
      () => new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r()))),
    );
    if (resizeLog.length > resizesBefore) {
      expect(resizeLog[resizeLog.length - 1] ?? 999).toBeLessThanOrEqual(520);
    }
    await expect.poll(() => page.viewportSize()?.height ?? 999).toBeLessThanOrEqual(520);

    const switchControl = page.getByRole("switch", { name: "Launch at login" });
    await expect(switchControl).toBeVisible();
    const switchBox = await switchControl.boundingBox();
    expect(switchBox).not.toBeNull();
    expect(switchBox?.width ?? 0).toBeGreaterThanOrEqual(30);
    expect((switchBox?.x ?? 0) + (switchBox?.width ?? 0)).toBeLessThanOrEqual(376);
  }

  await themeGroup.getByRole("radio", { name: "macOS" }).focus();
  await page.keyboard.press("ArrowRight");
  await expect(themeGroup.getByRole("radio", { name: "Win" })).toHaveAttribute(
    "aria-checked",
    "true",
  );
  await page.keyboard.press("ArrowLeft");
  await expect(themeGroup.getByRole("radio", { name: "macOS" })).toHaveAttribute(
    "aria-checked",
    "true",
  );

  await expect.poll(() => page.viewportSize()?.height ?? 999).toBeLessThanOrEqual(520);
  expect(resizeLog.some((h) => h === 220)).toBe(true);
  expect(resizeLog.some((h) => h >= 340)).toBe(true);

  // A backend-emitted monitor work-area clamp (even delayed) must NOT lock manual height.
  await page.evaluate(() => {
    const emit = (window as unknown as { __PACE_EMIT__?: (e: string, p: unknown) => void })
      .__PACE_EMIT__;
    emit?.("pace://popover-auto-height", 430);
  });
  await page.setViewportSize({ width: 376, height: 430 });
  const resizesBeforeTab = resizeLog.length;
  await page.getByRole("button", { name: "Compact HUD" }).click();
  await expect.poll(() => resizeLog.length).toBeGreaterThan(resizesBeforeTab);
  await page.getByRole("button", { name: "Inspector" }).click();
  await page.getByRole("tab", { name: "Settings" }).click();
  await page.evaluate(
    () => new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r()))),
  );

  // Manual resize back to a previously automatic height (430px) MUST lock manual height
  // (settled historical automatic heights must never swallow later manual drags).
  const resizesBeforeHistoricalManual = resizeLog.length;
  await page.setViewportSize({ width: 376, height: 430 });
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await page.getByRole("tab", { name: "Details" }).click();
  await page.getByRole("tab", { name: "Settings" }).click();
  await page.evaluate(
    () => new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r()))),
  );
  expect(page.viewportSize()?.height).toBe(430);
  expect(resizeLog.length).toBe(resizesBeforeHistoricalManual);
});

test("immediate manual drag from auto mode expands past 520px and tiny 188px work-area clamp fits cleanly", async ({
  page,
}) => {
  const resizeLog: number[] = [];
  await page.exposeFunction("__paceTestResizeDrag", async (height: number) => {
    const clamped = Math.max(188, Math.min(520, Math.round(height)));
    resizeLog.push(clamped);
    await page.setViewportSize({ width: 376, height: clamped });
    return clamped;
  });

  await page.addInitScript(() => {
    const snapshot = {
      schema_version: 2,
      captured_at_unix_secs: 1_765_000_000,
      active_count: 3,
      degraded_count: 0,
      total_providers: 5,
      bottleneck: null,
      providers: [
        {
          id: "claude_pro",
          display_name: "Claude Pro",
          short_code: "Claude",
          source_health: "live_local",
          detected_path: "/Users/matt/.claude",
          state: {
            status: "active",
            plan_label: "Claude Pro",
            sparkline: [20, 40],
            top_attribution: null,
            windows: [
              {
                kind: "rolling_5h",
                pool_label: null,
                used: 0.4,
                elapsed: 0.5,
                window_secs: 18_000,
                resets_in_secs: 9_000,
                pace: { kind: "on_pace", headroom: 0.1 },
                observed_at_unix_secs: 1_765_000_000,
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
          detected_path: "/Users/matt/.gemini",
          state: {
            status: "active",
            plan_label: "Google AI Ultra",
            sparkline: [],
            top_attribution: null,
            windows: [
              {
                kind: "weekly_7d",
                pool_label: null,
                used: 0.2,
                elapsed: 0.3,
                window_secs: 604_800,
                resets_in_secs: 400_000,
                pace: { kind: "on_pace", headroom: 0.1 },
                observed_at_unix_secs: 1_765_000_000,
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
          detected_path: "/Users/matt/.codex",
          state: {
            status: "active",
            plan_label: "ChatGPT Plus",
            sparkline: [],
            top_attribution: null,
            windows: [
              {
                kind: "weekly_7d",
                pool_label: null,
                used: 0.3,
                elapsed: 0.35,
                window_secs: 604_800,
                resets_in_secs: 380_000,
                pace: { kind: "on_pace", headroom: 0.05 },
                observed_at_unix_secs: 1_765_000_000,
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
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      value: {
        transformCallback: () => 0,
        invoke: async (cmd: string, args?: { height?: number }) => {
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
                      __paceTestResizeDrag?: (h: number) => Promise<number>;
                    }
                  ).__paceTestResizeDrag?.(args.height)) ?? null
                );
              }
              return null;
            case "get_setup_status":
              return setupStatus;
            case "get_update_notice":
              return null;
            case "get_update_install_state":
              return { installing: false, message: null };
            case "take_pending_open_setup":
              return false;
            case "get_ui_appearance":
              return {
                host_platform: "macos",
                effective_theme: "macos",
                vibrancy: true,
                tray_title_supported: true,
                menu_bar_display: "icon_only",
                theme_override: "auto",
                tray_focus: "auto",
                revision: 0,
              };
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
  await expect(page.getByText("Google AI Ultra")).toBeVisible();
  await page.getByRole("button", { name: "Inspector" }).click();
  await page.getByRole("tab", { name: "Settings" }).click();
  await expect(page.getByRole("heading", { name: "Providers", level: 2 })).toBeVisible();
  await page.evaluate(
    () => new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r()))),
  );

  // Independently exercise immediate auto -> manual transition directly from automatic mode.
  const resizesBeforeDrag = resizeLog.length;
  const scrollerBeforeDrag = await page.evaluate(
    () => document.querySelector<HTMLElement>(".overflow-y-auto")?.clientHeight ?? 0,
  );
  await page.setViewportSize({ width: 376, height: 740 });
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await page.getByRole("tab", { name: "Details" }).click();
  await page.getByRole("tab", { name: "Settings" }).click();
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
  const compactAfterDrag = await page.getByRole("button", { name: "Compact HUD" }).boundingBox();
  expect(expandedLayout.shellHeight).toBe(740);
  expect(expandedLayout.scrollerHeight).toBeGreaterThan(scrollerBeforeDrag + 180);
  expect((compactAfterDrag?.y ?? 0) + (compactAfterDrag?.height ?? 0)).toBeGreaterThan(700);
  expect(resizeLog.length).toBe(resizesBeforeDrag);

  // Tiny 188px monitor work-area clamp keeps shell and footer inside viewport without overflow.
  await page.setViewportSize({ width: 376, height: 188 });
  const tinyLayout = await page.evaluate(() => {
    const shell = document.querySelector<HTMLElement>(".pace-shell");
    return shell ? Math.round(shell.getBoundingClientRect().height) : 0;
  });
  const compactTiny = await page.getByRole("button", { name: "Compact HUD" }).boundingBox();
  expect(tinyLayout).toBe(188);
  expect((compactTiny?.y ?? 0) + (compactTiny?.height ?? 0)).toBeLessThanOrEqual(188);
});

test("delayed native resize (>10 frames after resolve) preserves auto-sizing until manual resize", async ({
  page,
}) => {
  const resizeLog: number[] = [];
  let pendingDelayedApply: Promise<void> = Promise.resolve();
  await page.exposeFunction("__paceTestDelayedResize", (height: number) => {
    const clamped = Math.max(220, Math.min(520, Math.round(height)));
    resizeLog.push(clamped);
    // Simulate a compositor/AppKit window resize arriving ~250ms AFTER `resize_popover` resolves.
    pendingDelayedApply = pendingDelayedApply.then(async () => {
      await new Promise((r) => setTimeout(r, 250));
      if (!page.isClosed()) {
        await page.setViewportSize({ width: 376, height: clamped });
      }
    });
    return clamped;
  });

  await page.addInitScript(() => {
    const callbacks = new Map<number, (event: unknown) => void>();
    const listeners = new Map<string, number[]>();
    let nextCbId = 0;
    const snapshot = {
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
          detected_path: "/Users/matt/.claude",
          state: {
            status: "active",
            plan_label: "Claude Pro",
            sparkline: [20, 40],
            top_attribution: null,
            windows: [
              {
                kind: "rolling_5h",
                pool_label: null,
                used: 0.4,
                elapsed: 0.5,
                window_secs: 18_000,
                resets_in_secs: 9_000,
                pace: { kind: "on_pace", headroom: 0.1 },
                observed_at_unix_secs: 1_765_000_000,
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
            case "take_pending_open_setup":
              return false;
            case "get_ui_appearance":
              return {
                host_platform: "macos",
                effective_theme: "macos",
                vibrancy: true,
                tray_title_supported: true,
                menu_bar_display: "icon_only",
                theme_override: "auto",
                tray_focus: "auto",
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

  await page.goto("/");
  await expect(page.getByText("Claude Pro")).toBeVisible();
  await expect.poll(() => resizeLog.length).toBeGreaterThan(0);
  // Wait for the delayed 250ms viewport resize to arrive (well past 2 animation frames).
  const initialTarget = resizeLog[resizeLog.length - 1] ?? 0;
  await expect.poll(() => page.viewportSize()?.height ?? 0).toBe(initialTarget);
  expect(initialTarget).toBeLessThan(360);

  // Opening Settings must STILL auto-resize taller (delayed native resize did NOT disable auto-sizing).
  // Also fire a duplicate resize event at the old height while the request is in flight.
  await page.getByRole("button", { name: "Inspector" }).click();
  await page.getByRole("tab", { name: "Settings" }).click();
  await page.evaluate(() => window.dispatchEvent(new Event("resize")));
  await expect
    .poll(() => resizeLog[resizeLog.length - 1] ?? 0)
    .toBeGreaterThan(initialTarget + 100);
  const settingsTarget = resizeLog[resizeLog.length - 1] ?? 0;
  await expect.poll(() => page.viewportSize()?.height ?? 0).toBe(settingsTarget);
  await pendingDelayedApply;

  // Duplicate native `resize` notification at the already-settled height must NOT disable auto-sizing.
  await page.evaluate(() => window.dispatchEvent(new Event("resize")));
  const resizesBeforeReturnCompact = resizeLog.length;
  await page.getByRole("button", { name: "Compact HUD" }).click();
  await expect.poll(() => resizeLog.length).toBeGreaterThan(resizesBeforeReturnCompact);
  const compactTarget = resizeLog[resizeLog.length - 1] ?? 0;
  await expect.poll(() => page.viewportSize()?.height ?? 0).toBe(compactTarget);
  await pendingDelayedApply;

  // Coalesced repeated auto heights [420, 520, 420] -> 420 must retire obsolete 520 so manual drag to 520 locks.
  await page.evaluate(() => {
    const emit = (window as unknown as { __PACE_EMIT__?: (e: string, p: unknown) => void })
      .__PACE_EMIT__;
    emit?.("pace://popover-auto-height", 420);
    emit?.("pace://popover-auto-height", 520);
    emit?.("pace://popover-auto-height", 420);
  });
  await page.setViewportSize({ width: 376, height: 420 });
  const resizesBeforeCoalescedManual = resizeLog.length;
  await page.setViewportSize({ width: 376, height: 520 });
  await page.getByRole("button", { name: "Inspector" }).click();
  await page.evaluate(
    () => new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r()))),
  );
  expect(page.viewportSize()?.height).toBe(520);
  expect(resizeLog.length).toBe(resizesBeforeCoalescedManual);

  // Authoritative backend `pace://popover-manual-resize` updates/locks manual height cleanly.
  const resizesBeforeAuthoritativeManual = resizeLog.length;
  await page.evaluate(() => {
    const emit = (window as unknown as { __PACE_EMIT__?: (e: string, p: unknown) => void })
      .__PACE_EMIT__;
    emit?.("pace://popover-manual-resize", 680);
  });
  await page.setViewportSize({ width: 376, height: 680 });
  await page.getByRole("button", { name: "Compact HUD" }).click();
  await page.evaluate(
    () => new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r()))),
  );
  expect(page.viewportSize()?.height).toBe(680);
  expect(resizeLog.length).toBe(resizesBeforeAuthoritativeManual);
});
