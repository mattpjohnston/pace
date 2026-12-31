# Settings window and local integrations

Settings lets users configure appearance, live menu bar layouts, provider setup, and app preferences in a dedicated window, while `pace setup` and `pace hook claude-statusline` configure bar snippets and Claude Code's local status-line cache.

## Sub-features

- `settings-appearance-and-tabs` switches Color scheme and Palette live (`data-scheme`, `data-palette`), navigates Settings tabs, filters via `Search Settings`, and opens/closes `About Pace`.
- `settings-menubar-preview` updates `Menu bar display` (`Icon`, `%`, `Full`, `Custom`) and custom conditional layout rules in the live menu bar preview.
- `setup-claude-hook` writes `pace hook claude-statusline` to isolated `~/.claude/settings.json`, preserves idempotency and conflict guards, and caches piped `rate_limits` JSON in `~/.cache/pace/claude-statusline.json` while invalidating `last-snapshot.json`.
- `setup-snippets` prints Waybar, tmux, Starship, and systemd integration snippets via `pace setup`.

## How to get to it (user POV)

- Click `Settings…` in the popover footer, click the `Open Pace Settings` gear icon, or open `/?window=settings&tab=appearance` directly.
- Run `pace setup --waybar --tmux --starship --systemd` to print bar/shell/service snippets.
- Run `pace setup --claude [--chain|--force]` and pipe Claude status-line JSON into `pace hook claude-statusline`.

## Driving it with verify-pace

Preconditions:

- Isolated instance launched with GUI enabled and verified with `verify-pace doctor --run-dir "$RUN_DIR"`.

- **Settings tabs, live appearance, menu bar preview, search, and About.** Open `/?window=settings&tab=appearance` at `720x540`, switch to `Dark` + `Stone`, test `Menu Bar` (`Full` and `Custom`), filter via `Search Settings`, and open/close `About Pace`. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace browser \
    --run-dir "$RUN_DIR" \
    --route "/?window=settings&tab=appearance" \
    --viewport 720x540 \
    --evidence settings-walkthrough \
    --screenshot --aria \
    --expect-no-overflow \
    --actions-json '[
      {"op":"assert_visible","role":"heading","name":"Appearance","level":1},
      {"op":"assert_visible","testId":"appearance-live-preview"},
      {"op":"screenshot","name":"settings-appearance-before"},
      {"op":"click","within":{"role":"radiogroup","name":"Color scheme"},"role":"radio","name":"Dark"},
      {"op":"click","within":{"role":"radiogroup","name":"Palette"},"role":"radio","name":"Stone"},
      {"op":"assert_dataset","key":"scheme","value":"dark"},
      {"op":"assert_dataset","key":"palette","value":"stone"},
      {"op":"click","role":"tab","name":"Menu Bar"},
      {"op":"assert_visible","text":"Live menu bar preview"},
      {"op":"click","within":{"role":"radiogroup","name":"Menu bar display"},"role":"radio","name":"Full"},
      {"op":"assert_visible","text":"Claude 72% · 3h00m !"},
      {"op":"screenshot","name":"settings-menubar-full"},
      {"op":"click","within":{"role":"radiogroup","name":"Menu bar display"},"role":"radio","name":"Custom"},
      {"op":"assert_visible","testId":"menubar-rules-composer"},
      {"op":"assert_text","selector":".pace-menubar-preview","value":"72% ▲"},
      {"op":"fill","role":"searchbox","name":"Search Settings","value":"stone"},
      {"op":"assert_visible","role":"tab","name":"Appearance"},
      {"op":"assert_count","role":"tab","name":"General","count":0},
      {"op":"fill","role":"searchbox","name":"Search Settings","value":""},
      {"op":"click","role":"button","name":"About"},
      {"op":"assert_visible","role":"dialog","name":"About Pace"},
      {"op":"click","role":"button","name":"Close About"},
      {"op":"assert_hidden","role":"dialog","name":"About Pace"}
    ]'
  ```
  Exit code `0`; `settings-appearance-before.png`, `settings-menubar-full.png`, `settings-walkthrough.png`, and `settings-walkthrough.aria.txt` prove live updates with zero overflow.
- **Integration snippets (`pace setup`).** Print all four snippets. `pace setup --systemd` resolves the desktop launcher in order (`PACE_DESKTOP_BIN`, Pace `APPIMAGE`, executable sibling `pace-desktop` including symlink targets, executable `pace-desktop` in `PATH`, or `/usr/bin/pace-desktop` fallback), rejects candidates that violate `systemd.service(5)` executable rules, and quotes `ExecStart=` per `systemd.syntax(7)`. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --evidence setup-snippets \
    --expect-contains "pace status --format waybar" \
    --expect-contains "pace status --format tmux" \
    --expect-contains "pace status --format starship" \
    --expect-contains="ExecStart=" \
    --expect-contains="--autostart" \
    -- setup --waybar --tmux --starship --systemd
  ```
  Exit code `0` with all four configuration snippets emitted.
- **Claude status-line setup and hook round-trip (isolated `HOME`).** Install the hook into `$RUN_DIR/home/.claude/settings.json`, confirm idempotency, pipe synthetic `rate_limits` JSON with a future reset timestamp into `pace hook claude-statusline`, and confirm a read-only `pace status --format json` (against `$RUN_DIR/home`, no `--with-fixture`) reads the cached Claude allowance. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --evidence setup-claude \
    --expect-contains "Configured Claude Code statusLine hook" \
    -- setup --claude

  FUTURE_RESET=$(( $(date +%s) + 10800 ))
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --evidence hook-claude \
    --stdin "{\"rate_limits\":{\"five_hour\":{\"used_percentage\":41.5,\"resets_at\":${FUTURE_RESET}}}}" \
    -- hook claude-statusline

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --evidence hook-readback \
    --expect-json-eq bottleneck.provider_id=claude_pro \
    --expect-json-eq bottleneck.used_percent=42 \
    -- status --format json
  ```
  Verify side effects directly on disk: `$RUN_DIR/home/.claude/settings.json` contains `"pace hook claude-statusline"`, `$RUN_DIR/home/.cache/pace/claude-statusline.json` contains `"used_percentage":41.5`, and `hook-readback` reads `42%` from the cached hook without any credentials.

## Gotchas

- `pace hook claude-statusline` stamps `observed_at` with the real wall clock, so `resets_at` in synthetic hook payloads must be in the future relative to `date +%s` (not the fixed `1765000000` fixture timestamp).
- After `pace setup --claude --chain`, run the chained `hook claude-statusline` step with `--path-mode minimal-sh` so `sh` and `pace` are reachable. The helper rejects that mode for `setup` and every other command.
- **Not covered locally:** in-app web sign-in windows (`Sign in to Grok` / `Reconnect` / `Disconnect`), native OS `Launch at login` persistence, `Install pace CLI` macOS symlink creation, and `Check Now` live GitHub release checks require native Tauri APIs, live web accounts, or network access and are not covered.
