import { defineConfig } from "@playwright/test";

declare const process: { readonly env: Record<string, string | undefined> };

const isCi = Boolean(process.env.CI);
const usePrebuiltPreview = process.env.PACE_E2E_PREBUILT === "1";
const usePreviewServer = usePrebuiltPreview || process.env.PACE_E2E_PREVIEW === "1" || isCi;
const previewCommand = "pnpm exec vite preview --host 127.0.0.1 --port 1420 --strictPort";

export default defineConfig({
  testDir: "./e2e",
  fullyParallel: true,
  forbidOnly: isCi,
  retries: isCi ? 1 : 0,
  use: {
    baseURL: "http://127.0.0.1:1420",
    trace: "on-first-retry",
  },
  webServer: {
    // Only skip rebuilding when explicitly told `dist/` was just built (e.g. CI after `cargo xtask check`).
    // Any standalone `CI=true` or `PACE_E2E_PREVIEW=1` invocation rebuilds first so stale `dist/` is never tested.
    command: usePrebuiltPreview
      ? previewCommand
      : usePreviewServer
        ? `pnpm build && ${previewCommand}`
        : "pnpm exec vite --host 127.0.0.1 --port 1420 --strictPort",
    url: "http://127.0.0.1:1420",
    reuseExistingServer: !usePreviewServer,
    timeout: 60_000,
  },
});
