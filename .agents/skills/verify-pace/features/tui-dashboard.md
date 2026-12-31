# Interactive terminal dashboard

The Ratatui terminal UI (`pace` in a TTY or `pace tui`) provides a Layer 1 Compact HUD, a Layer 2 Inspector with sparklines and diagnostics, direct jump to the limiting warning (`w`), and a local Spend view (`s`) with `7d`/`30d`/`90d` period cycling.

## Sub-features

- `tui-compact-hud` renders the `[HUD]` header, single limiting bottleneck summary, rectilinear bullet bars, and active provider rows.
- `tui-inspector` toggles to `[INSPECTOR]` via `Tab` or `i`, navigates providers with `j`/`k` (or `Down`/`Up`), and shows sparkline, attribution, and source health details.
- `tui-warning-jump` presses `w` from HUD to jump straight into `[INSPECTOR]` anchored on the bottleneck warning observation (clearing any active provider filter).
- `tui-copy-ref` presses `y` in `[INSPECTOR]` when the selected provider has an active observation reference (`obs-...`) to copy it to the host clipboard via OSC 52 and confirm `Copied obs-...` in the footer (or `Clipboard unavailable` when `TERM=dumb` or stdout is not a capable TTY).
- `tui-provider-filter` presses `f` in HUD or Inspector to cycle connected providers (`All -> <provider> -> All`) and `a` to reset to `All`.
- `tui-spend-view` presses `s` to open `[SPEND]`, cycles lookback periods (`30d -> 90d -> 7d`) with `w`, and exits cleanly to code `0` on `q`.

## How to get to it (user POV)

- Run `pace` inside an interactive terminal (TTY).
- Run `pace tui` (or `pace tui --fixture-dir <dir> --now <unix>` for deterministic preview).
- Press `Tab` / `i` for Inspector, `f` to cycle connected-provider filters (`a` for All), `j` / `k` or `Down` / `Up` to select providers, `w` to jump to the active warning (or cycle spend periods in Spend mode), `y` in Inspector to copy the selected observation reference (`obs-...`) via OSC 52, `s` to toggle Spend, `r` to refresh, and `q` or `Esc` to quit.

## Driving it with verify-pace

Preconditions:

- Isolated instance launched with `--fixture full_active` (`--no-gui` is sufficient for TUI-only runs) and verified with `verify-pace doctor --run-dir "$RUN_DIR"`.

- **Compact HUD to Inspector navigation.** Open `pace tui` in an isolated `100x32` PTY, capture the initial `[HUD]` frame, press `Tab` to enter `[INSPECTOR]`, press `j` to move selection to the next provider, and quit with `q`. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace tui \
    --run-dir "$RUN_DIR" \
    --keys "Tab,j,q" \
    --cols 100 --rows 32 \
    --evidence tui-hud-inspector \
    --expect-contains "PACE" \
    --expect-contains "[HUD]" \
    --expect-contains "[INSPECTOR]" \
    --expect-contains "Claude" \
    --expect-contains "Google AI Ultra"
  ```
  Exit code `0`, and `$EVIDENCE_DIR/tui-hud-inspector.txt` shows each rendered terminal frame in sequence.
- **Direct warning focus (`w`).** From `[HUD]`, press `w` to jump to `[INSPECTOR]` anchored on the active bottleneck warning (`Claude`, `obs-e891bc6acf74`). Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace tui \
    --run-dir "$RUN_DIR" \
    --keys "w,q" \
    --cols 100 --rows 32 \
    --evidence tui-warning-focus \
    --expect-contains "[HUD]" \
    --expect-contains "[INSPECTOR]" \
    --expect-contains "obs-e891bc6acf74"
  ```
  Exit code `0`, and the frame after `key:w` renders `[INSPECTOR]` with the bottleneck warning reference.
- **Copy observation reference (`w`, `y`).** From `[HUD]`, press `w` to jump to `[INSPECTOR]` anchored on `obs-e891bc6acf74`, then press `y` to emit the OSC 52 clipboard sequence and confirm the copied reference in the footer before quitting with `q`. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace tui \
    --run-dir "$RUN_DIR" \
    --keys "w,y,q" \
    --cols 100 --rows 32 \
    --evidence tui-copy-ref \
    --expect-frame-contains "1:obs-e891bc6acf74" \
    --expect-frame-contains "1:[y] Copy ref" \
    --expect-frame-contains "2:Copied obs-e891bc6acf74"
  ```
  Exit code `0`, confirming `[y] Copy ref` appears on the Inspector frame after `w` and `Copied obs-e891bc6acf74` appears on the footer after `y`.
- **Connected-provider filter (`f`, `a`).** From `[HUD]`, press `f` to filter to the first connected provider (`Claude`), `f` again to advance to the next connected provider (`Google AI`), and `a` to clear back to all providers. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace tui \
    --run-dir "$RUN_DIR" \
    --keys "f,f,a,q" \
    --cols 100 --rows 32 \
    --evidence tui-provider-filter \
    --expect-frame-contains "1:filter: Claude" \
    --expect-frame-absent "1:OpenCode Go" \
    --expect-frame-contains "2:filter: Gemini" \
    --expect-frame-absent "2:out in ~46m" \
    --expect-frame-absent "2:OpenCode Go" \
    --expect-frame-contains "3:ChatGPT Plus" \
    --expect-frame-contains "3:Grok Ultra" \
    --expect-frame-contains "3:OpenCode Go" \
    --expect-frame-absent "3:filter:"
  ```
  Exit code `0`, confirming deduplicated connected-provider filtering hides other providers on frames `1` and `2` (including Claude's body row on frame `2`, while keeping Claude in the bottleneck header) and `a` restores all providers on frame `3`.
- **Spend view and lookback cycling (`s`, `w`).** Toggle into `[SPEND]` (`30d` default), press `w` twice to cycle `30d -> 90d -> 7d`, and quit cleanly. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace tui \
    --run-dir "$RUN_DIR" \
    --keys "s,w,w,q" \
    --cols 100 --rows 32 \
    --evidence tui-spend-cycle \
    --expect-contains "[SPEND]" \
    --expect-contains "2025-11-07 .. 2025-12-06" \
    --expect-contains "90d 222K" \
    --expect-contains "2025-11-30 .. 2025-12-06" \
    --expect-contains "222K"
  ```
  Exit code `0`, and `$EVIDENCE_DIR/tui-spend-cycle.txt` records the rendered `[SPEND]` view across all three lookback periods.

## Gotchas

- Running `pace` without a TTY (piped stdout/stdin) falls back to single-line `pace status --format text` instead of launching the TUI. Always drive the TUI inside a real PTY (`verify-pace tui`).
- With `--fixture-dir`, automatic 30-second background polling is disabled and observation-age labels use the fixture's pinned clock (`--now`); pressing `r` re-reads the fixture rather than running live host CLIs.
- Terminals narrower than `20` columns or shorter than `6` rows skip rendering intentionally. Keep `--cols >= 80` and `--rows >= 24` for full readable frames.
- **Not covered locally:** live background auto-refresh (`r` and 30s ticker) probing real host provider CLIs or live user session directories is excluded.
