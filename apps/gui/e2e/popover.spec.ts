import { expect, test } from "@playwright/test";

test("popover renders bullet meters, preserves Tab focus, and switches to inspector", async ({
  page,
}) => {
  await page.goto("/");

  await expect(page.getByRole("heading", { name: "pace", level: 1 })).toBeVisible();
  await expect(page.getByRole("meter", { name: "Claude Pro 5h quota" })).toHaveAttribute(
    "aria-valuenow",
    "72",
  );
  await expect(page.getByText("Idle: Grok")).toBeVisible();

  // Tab moves keyboard focus natively across controls instead of toggling Inspector unexpectedly.
  await page.keyboard.press("Tab");
  await page.keyboard.press("Tab");
  await expect(page.getByRole("button", { name: "Inspector" })).toBeFocused();

  await page.getByRole("button", { name: "Inspector" }).click();
  await expect(page.getByText("Run `grok login` or add grok_ultra to usage.json")).toBeVisible();
  await expect(page.getByRole("img", { name: "Claude Pro burn trend" })).toBeVisible();

  await page.getByRole("button", { name: "Compact HUD" }).click();
  await expect(page.getByText("Idle: Grok")).toBeVisible();
});
