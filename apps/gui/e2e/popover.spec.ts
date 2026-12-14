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
  await expect(page.getByRole("button", { name: "Inspector" })).toBeFocused();

  await page.getByRole("button", { name: "Inspector" }).click();
  await expect(page.getByText("Run `grok login` or add grok_ultra to usage.json")).toBeVisible();
  await expect(page.getByRole("img", { name: "Claude Pro burn trend" })).toBeVisible();
  await expect(page.getByRole("heading", { name: "Setup & Preferences", level: 2 })).toBeVisible();
  await expect(page.getByRole("switch", { name: "Launch at login" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Connect Claude Code" })).toBeVisible();
  await expect(page.getByText("Web accounts (isolated sign-in)")).toBeVisible();
  await expect(page.getByRole("button", { name: "Sign in to Claude Pro" })).toBeVisible();

  const compactBtn = page.getByRole("button", { name: "Compact HUD" });
  const footerBox = await compactBtn.boundingBox();
  expect(footerBox).not.toBeNull();
  expect((footerBox?.y ?? 0) + (footerBox?.height ?? 0)).toBeLessThanOrEqual(460);

  await compactBtn.click();
  await expect(page.getByText("Idle: Grok")).toBeVisible();
});
