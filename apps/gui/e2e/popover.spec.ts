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
  await expect(page.getByText("Idle: Grok")).toBeVisible();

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
  const diagnostics = page.locator("details", { hasText: "CLI paths & diagnostics" });
  await expect(diagnostics).toBeVisible();
  await expect(diagnostics).not.toHaveAttribute("open", "");
  await expect(page.locator("code", { hasText: "grok login" })).toBeHidden();
  await expect(page.getByRole("img", { name: "Claude Pro burn trend" })).toBeVisible();
  await expect(page.getByRole("heading", { name: "Setup & Preferences", level: 2 })).toBeVisible();
  await expect(page.getByRole("switch", { name: "Launch at login" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Connect Claude Code" })).toBeVisible();
  await expect(page.getByText("Web accounts (isolated sign-in)")).toBeVisible();
  await expect(page.getByRole("button", { name: "Sign in to Claude Pro" })).toBeVisible();

  await diagnostics.locator("summary").click();
  await expect(diagnostics).toHaveAttribute("open", "");
  await expect(page.locator("code", { hasText: "grok login" })).toBeVisible();
  await diagnostics.locator("summary").click();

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
  await expect(page.getByText("Idle: Grok")).toBeVisible();

  await connectBtn.focus();
  await page.keyboard.press("Enter");
  const setupRegion = page.getByRole("region", { name: "Setup & Preferences" });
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
        claude_hook: { kind: "missing" },
        cli_link: { kind: "not_applicable" },
        web_connectors: [
          {
            provider: "claude_pro",
            display_name: "Claude Pro",
            site_label: "claude.ai",
            syncing: false,
            state: { kind: "disconnected" },
          },
        ],
      };

      const tauriInternals = {
        transformCallback: () => 0,
        invoke: async (cmd: string) => {
          switch (cmd) {
            case "get_dashboard_snapshot":
              return snapshot;
            case "get_setup_status":
              return setupStatus;
            case "get_update_notice":
              return null;
            case "get_update_install_state":
              return { installing: false, message: null };
            case "take_pending_open_setup":
              return false;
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

  await page.getByRole("button", { name: "Inspector" }).click();
  await expect(page.getByText(`▲ Degraded: ${longDegradedUrl}`)).toBeVisible();

  const inspectorOverflow = await page.evaluate(() => {
    const els = Array.from(
      document.querySelectorAll<HTMLElement>(".overflow-y-auto, header, .border-t, section"),
    );
    return {
      doc: document.documentElement.scrollWidth,
      overflows: els.some((el) => el.scrollWidth > el.clientWidth),
    };
  });
  expect(inspectorOverflow.doc).toBeLessThanOrEqual(376);
  expect(inspectorOverflow.overflows).toBe(false);
});
