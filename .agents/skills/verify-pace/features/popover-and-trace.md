# Desktop popover sheet, filtering, and inline trace

The desktop popover renders connected providers in a continuous `<= 376px` sheet with rectilinear quota bars, a single-row provider filter rail, a header bottleneck warning jump, and an expandable inline trace drawer with interactive activity scrubbing.

## Sub-features

- `popover-sheet` renders connected active providers within `376px` width with zero horizontal overflow and keeps unconfigured providers (`Grok`) out of the list and filter rail.
- `popover-filter` narrows the visible sheet via the `Filter providers` rail (`All`, `Claude`, `Gemini`, `Codex`, `OpenCode`) and automatically opens the selected provider's drawer.
- `popover-trace-scrubber` opens a provider's inline trace drawer, displays attribution (`pace · claude-sonnet-4-6 · 89% cache`) and `Copy ref`, scrubs historical buckets via the range slider, and resets to `Latest` on reopen.
- `popover-warning-focus` follows the header bottleneck button (`Follow Claude 5h 72%, resets 3h 00m warning`) to focus and highlight the limiting window.

## How to get to it (user POV)

- Open the `pace` tray popover from the OS menu bar / system tray (or load `http://127.0.0.1:<port>/` at `376x540` in the Vite verification server).
- Use the `Filter providers` pill buttons at the top of the popover.
- Click a provider's `Show <Provider> trace` toggle button or the header bottleneck button.

## Driving it with verify-pace

Preconditions:

- Isolated instance launched with GUI enabled (`verify-pace launch --run-dir "$RUN_DIR" --evidence-dir "$EVIDENCE_DIR"`) and verified healthy with `verify-pace doctor --run-dir "$RUN_DIR"`.

- **Sheet layout, connected-only rail, and trace scrubber.** Load `/` at `376x540`, capture the initial sheet, open Claude's trace drawer, scrub bucket `4` (`6% · Reset`), collapse and reopen to confirm it returns to the latest reading (`72%`), and assert zero horizontal overflow and zero console errors. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace browser \
    --run-dir "$RUN_DIR" \
    --route "/" \
    --viewport 376x540 \
    --evidence popover-trace \
    --screenshot --aria \
    --expect-no-overflow \
    --expect-absent "Not connected" \
    --actions-json '[
      {"op":"assert_visible","role":"heading","name":"pace","level":1},
      {"op":"assert_attr","role":"meter","name":"Claude 5h quota","attr":"aria-valuenow","value":"72"},
      {"op":"assert_visible","text":"4 active · 1 over pace"},
      {"op":"assert_count","within":{"role":"navigation","name":"Filter providers"},"role":"button","name":"Grok","count":0},
      {"op":"screenshot","name":"popover-trace-before"},
      {"op":"click","role":"button","name":"Show Claude trace"},
      {"op":"assert_visible","text":"Allowance history"},
      {"op":"assert_visible","text":"pace · claude-sonnet-4-6 · 89% cache"},
      {"op":"fill","role":"slider","name":"Scrub Claude allowance history","value":"4"},
      {"op":"assert_visible","text":"6% · Reset"},
      {"op":"screenshot","name":"popover-trace-scrubbed"},
      {"op":"aria","name":"popover-trace-scrubbed"},
      {"op":"click","role":"button","name":"Hide Claude trace"},
      {"op":"assert_count","text":"Allowance history","count":0},
      {"op":"click","role":"button","name":"Show Claude trace"},
      {"op":"assert_count","text":"6% · Reset","count":0},
      {"op":"assert_visible","text":"· 72%"}
    ]'
  ```
  Exit code `0`; `popover-trace-before.png`, `popover-trace-scrubbed.png`, `popover-trace-scrubbed.aria.txt`, `popover-trace.png`, and `popover-trace.aria.txt` prove both the action and resulting state.
- **Provider filter rail and header warning jump.** Filter down to `Gemini`, confirm Claude hides and Gemini's drawer opens, then click the header warning button to jump straight back to Claude's highlighted `5h` window. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace browser \
    --run-dir "$RUN_DIR" \
    --route "/" \
    --viewport 376x540 \
    --evidence popover-filter-and-focus \
    --screenshot --aria \
    --expect-no-overflow \
    --actions-json '[
      {"op":"click","within":{"role":"navigation","name":"Filter providers"},"role":"button","name":"Gemini"},
      {"op":"assert_attr","within":{"role":"navigation","name":"Filter providers"},"role":"button","name":"Gemini","attr":"aria-pressed","value":"true"},
      {"op":"assert_visible","text":"Google AI"},
      {"op":"screenshot","name":"popover-filter-gemini"},
      {"op":"click","role":"button","name":"Follow Claude 5h 72%, resets 3h 00m warning"},
      {"op":"assert_visible","role":"slider","name":"Scrub Claude allowance history"},
      {"op":"assert_visible","role":"button","name":"Copy Claude observation reference"}
    ]'
  ```
  Exit code `0` and artifacts show the transition from filtered `Gemini` back to focused `Claude` with its allowance history slider and `Copy ref` visible.
- **Existing Playwright popover suite.** Run `.agents/skills/verify-pace/scripts/verify-pace suite --run-dir "$RUN_DIR" --target gui-e2e --filter "popover renders connected-only" --evidence suite-popover` (or omit `--filter` for the full Playwright suite including multi-account fleet cards, reset tokens, and long-label overflow).

## Gotchas

- Outside the native Tauri runtime, the Vite browser surface loads deterministic `PREVIEW_SNAPSHOT` data from `apps/gui/src/lib/bridge.ts` (`4` active providers, `Grok` unconfigured), not live `pace` CLI state from `$RUN_DIR/fixture`.
- Clicking a provider in the filter rail opens that provider's drawer, and clicking the header warning button restores `All` while keeping previously opened drawers expanded. Target provider-specific controls (such as `Scrub Claude allowance history`) rather than generic `"Allowance history"` text when multiple drawers may be open.
- In headless browser preview, `navigator.clipboard.writeText` may reject without clipboard permissions, showing `Unavailable` instead of `Copied` when clicking `Copy ref`.
- `pnpm --dir apps/gui e2e` (`verify-pace suite --target gui-e2e`) uses port `1420` via `apps/gui/playwright.config.ts`; `verify-pace suite` refuses to run if port `1420` is occupied and sets `PACE_E2E_PREVIEW=1` so it never reuses another checkout's dev server.
- **Not covered locally:** native OS tray click anchoring, OS vibrancy/blur surfaces, native window auto-hide/drag resizing in `pace-desktop`, and live Tauri event push from background Rust probes require a real graphical desktop session and are not covered by headless browser preview.
