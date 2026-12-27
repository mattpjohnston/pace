---
name: verify-pace
description: "Verify pace (CLI, interactive Ratatui TUI, and Solid 2.0 popover + Settings GUI) end to end against copied local fixtures and isolated temporary directories. Use after changing pace CLI formats, pacing logic, TUI interactions, GUI popover/Settings layout, spend analytics, or Claude hook/setup workflows to launch an isolated instance, check health, drive mapped user journeys, capture proof artifacts, and clean up."
---

# Verify `pace`

This skill drives the real `pace` CLI, interactive TUI, and Solid 2.0 GUI against copied local fixtures and temporary directories. It never reads real user credentials, host provider CLIs, production accounts, or remote hosts.

Read [`features/README.md`](./features/README.md) first, then follow the matching feature recipe before claiming a change works.

## Surfaces and isolation

- **Primary surfaces:**
  - **CLI (`target/debug/pace`):** Layer 0 status formats (`text`, `json`, `toon`, `waybar`, `tmux`, `starship`), `doctor`, `inspect`, `spend`/`usage`, `setup`, `hook claude-statusline`, and `sim`.
  - **Interactive TUI (`pace tui`):** Layer 1 Compact HUD and Layer 2 Inspector and Spend screens driven in an isolated PTY.
  - **Desktop frontend GUI (`apps/gui`):** Layer 1 `376px` popover sheet with filter rail and inline trace scrubber, plus Layer 2 Settings window (`/?window=settings&tab=<tab>`) served by Vite on a per-run ephemeral `127.0.0.1` port and driven with Playwright headless Chromium.
- **Isolation:** Each run gets its own `--run-dir` containing a disposable copy of `crates/providers/tests/fixtures/<fixture>`, an empty isolated `HOME` (`XDG_CACHE_HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`), `PATH=""`, `TZ=UTC`, `PACE_NO_UPDATE_CHECK=1`, and a free localhost port for Vite. Concurrent runs do not share ports, caches, or state.
- **Exception for full Playwright spec suite:** `pnpm --dir apps/gui e2e` (`apps/gui/playwright.config.ts`) binds `127.0.0.1:1420`. `verify-pace suite --target gui-e2e` refuses to run if port `1420` is already occupied and sets `PACE_E2E_PREVIEW=1` so Playwright rebuilds `dist/` and never silently reuses a server from another checkout. Do not run two `gui-e2e` suites concurrently.
- **Shared-host build discipline:** On shared or memory-constrained hosts, run heavy Cargo/pnpm builds through `bg-compute`, one at a time. The helper wraps `--build` and `suite` invocations with `bg-compute` automatically when `bg-compute` is on `PATH`.

## Launch

Install GUI dependencies once and rebuild the CLI binary after Rust edits (or pass `--build` to `launch`; `launch` and `doctor` reject a stale `target/debug/pace` or stale `--gui-mode preview` `dist/`):

```sh
bg-compute pnpm --dir apps/gui install --frozen-lockfile
bg-compute cargo build -p pace-cli --bin pace
```

Launch an isolated verification instance with a missing/empty `--run-dir` and a separate `--evidence-dir`:

```sh
RUN_DIR="/tmp/pace-verify-$(date -u +%Y%m%dT%H%M%SZ)-$$"
EVIDENCE_DIR="${RUN_DIR}-evidence"

.agents/skills/verify-pace/scripts/verify-pace launch \
  --run-dir "$RUN_DIR" \
  --evidence-dir "$EVIDENCE_DIR" \
  --fixture full_active
```

- **Fixtures:** `full_active` (default, 5 active / 6 total providers with Claude 5h at `72%` burning hot), `corrupt_home` (all 6 providers degraded with `parse-error`), or `empty_home` (0 active, idle).
- **GUI modes:** Defaults to `--gui-mode dev` (Vite dev server against live working tree). Use `--gui-mode preview` after `pnpm --dir apps/gui build` to serve `apps/gui/dist`, or `--no-gui` for CLI/TUI-only runs.
- **Ready condition:** `launch` waits until `GET http://127.0.0.1:<port>/` returns HTTP `200` with `<title>pace</title>` and `<div id="root">`, writes `$RUN_DIR/state.json`, and prints JSON with `"ok": true`, `gui_url`, `gui_pid`, `fixture_dir`, `isolated_home`, and `evidence_dir`. If startup fails, `launch` terminates its spawned server process group and deletes the partial `$RUN_DIR`.

## Doctor

Run this read-only health check immediately after `launch` and whenever anything looks off:

```sh
.agents/skills/verify-pace/scripts/verify-pace doctor \
  --run-dir "$RUN_DIR" \
  --evidence doctor
```

`doctor` exits `0` with `"ok": true` only when all checks pass:

1. `isolation`: copied fixture and isolated `HOME` live inside `$RUN_DIR`, and `$EVIDENCE_DIR` is outside `$RUN_DIR`.
2. `pace_binary`: `target/debug/pace --version` succeeds, its mtime is newer than every Rust source/manifest under `crates/` and unchanged since launch, and `git HEAD` still matches launch.
3. `cli_fixture_probe`: `pace doctor --json --fixture-dir <copy> --now <now>` returns `schema_version == 2`, `total_providers == 6`, and expected active/degraded counts for the chosen fixture.
4. `gui_process`, `gui_port_owned`, `gui_http`, `gui_preview_fresh` (in `--gui-mode preview`), and `playwright_ready` (when GUI is enabled): the exact PID started by this run is alive, a process from this run is the one listening on the port, `GET <gui_url>/` returns `200` with the `pace` app shell, `apps/gui/dist/index.html` is fresh when in preview mode, and `@playwright/test` plus its Chromium binary resolve inside `apps/gui`.

Never drive an instance that fails `doctor` or was not started by your run.

## Drive

Use `.agents/skills/verify-pace/scripts/verify-pace` to drive each surface with stable handles (CLI flags, JSON fields, TUI keys, and ARIA roles/accessible names).

### CLI (`verify-pace cli`)

```sh
.agents/skills/verify-pace/scripts/verify-pace cli \
  --run-dir "$RUN_DIR" \
  --with-fixture \
  --evidence status-json \
  --expect-json-eq schema_version=2 \
  --expect-json-eq active_count=5 \
  --expect-json-eq bottleneck.provider_id=claude_pro \
  --expect-json-eq bottleneck.used_percent=72 \
  -- status --format json
```

- Omit `--with-fixture` when exercising stateful local workflows (`setup --claude`, `hook claude-statusline`, retained `inspect obs-...`) against `$RUN_DIR/home`.
- `--path-mode minimal-sh` is enforced strictly for `pace hook` commands (because `pace-providers` augments non-empty `PATH` with system/Homebrew directories on provider probes); all other CLI commands run with `PATH=""`, empty stdin by default, and a `30s` timeout.

### Interactive TUI (`verify-pace tui`)

```sh
.agents/skills/verify-pace/scripts/verify-pace tui \
  --run-dir "$RUN_DIR" \
  --keys "Tab,j,w,s,w,q" \
  --cols 100 --rows 32 \
  --evidence tui-walkthrough \
  --expect-contains "[HUD]" \
  --expect-contains "[INSPECTOR]" \
  --expect-contains "[SPEND]"
```

Runs `pace tui --fixture-dir <copy> --now <now>` inside a dedicated PTY, sends each key with settle delays, renders each frame through a VT100 grid buffer, writes the plain-text transcript to `$EVIDENCE_DIR/<name>.txt`, and reaps the child cleanly.

### GUI popover and Settings (`verify-pace browser`)

```sh
.agents/skills/verify-pace/scripts/verify-pace browser \
  --run-dir "$RUN_DIR" \
  --route "/" \
  --viewport 376x540 \
  --evidence popover-trace \
  --screenshot --aria \
  --expect-no-overflow \
  --actions-json '[
    {"op":"assert_visible","role":"heading","name":"pace","level":1},
    {"op":"assert_attr","role":"meter","name":"Claude 5h quota","attr":"aria-valuenow","value":"72"},
    {"op":"screenshot","name":"popover-before-trace"},
    {"op":"click","role":"button","name":"Show Claude trace"},
    {"op":"assert_visible","text":"Allowance history"},
    {"op":"fill","role":"slider","name":"Scrub Claude allowance history","value":"4"},
    {"op":"assert_visible","text":"6% · Reset"}
  ]'
```

Supported action `op` values: `goto`, `resize`, `click`, `fill`, `select`, `focus`, `press`, `assert_visible`, `assert_hidden`, `assert_count`, `assert_text`, `assert_attr`, `assert_dataset`, `assert_no_overflow`, `screenshot`, `aria`. Locator fields: `role` (+ optional `name`, `exact`, `level`), `label`, `text`, `testId`, `selector`, and optional scoping via `within`. Any console error or uncaught page error fails the step.

### Existing end-to-end suites (`verify-pace suite`)

Extend and run the repository's existing CLI and Playwright suites directly:

```sh
.agents/skills/verify-pace/scripts/verify-pace suite \
  --run-dir "$RUN_DIR" \
  --target cli-e2e \
  --evidence suite-cli

.agents/skills/verify-pace/scripts/verify-pace suite \
  --run-dir "$RUN_DIR" \
  --target gui-e2e \
  --evidence suite-gui
```

Pass `--filter <pattern>` to run a single test case while iterating.

## Evidence

- **Location:** `$EVIDENCE_DIR` (created outside `$RUN_DIR`, e.g. `/tmp/pace-verify-<id>-evidence`).
- **Proof standards:**
  - Exercise the real user path (CLI invocation, PTY keystrokes, or role-based UI controls), not internal setters or private helpers.
  - Capture the action and the resulting state, not only the final screen (for example, `popover-before-trace.png` plus final `popover-trace.png` and `popover-trace.aria.txt`; multi-frame TUI transcripts; CLI command + stdout + stderr + exit code).
  - Verify side effects alongside visible output (for example, read back `~/.claude/settings.json` and `~/.cache/pace/claude-statusline.json` after `setup --claude` and `hook claude-statusline`, or re-run `pace inspect <obs-id> --json` after a subsequent refresh).
  - Record the feature ID and user entry point alongside artifacts. Do not claim an unrun entry point was verified through another path.
  - Understand preview boundaries: the Vite browser surface runs against deterministic `PREVIEW_SNAPSHOT` / `PREVIEW_SETUP_STATUS` / `PREVIEW_SPEND_*` data (not Tauri native IPC), and CLI `--fixture-dir` runs `NullCommandRunner` with a virtual clock. Never claim those prove live provider APIs or native Tauri OS integration.

## Cleanup

Always run cleanup after every verification run, including failed runs:

```sh
.agents/skills/verify-pace/scripts/verify-pace cleanup --run-dir "$RUN_DIR"
```

- Sends `SIGTERM` (then `SIGKILL` after 3s) **only** to the exact `gui_pgid` recorded in `$RUN_DIR/state.json` after verifying the process start timestamp on Linux. Never kills processes by name.
- Removes `$RUN_DIR` (copied fixtures, isolated `HOME`, server logs, `state.json`).
- **Never removes `$EVIDENCE_DIR`.** Check `"evidence_preserved": true` and `"evidence_files"` in the JSON response to confirm proof artifacts survived teardown. If `$EVIDENCE_DIR` is missing after teardown, `cleanup` exits with code `1`, `"ok": false`, and `"evidence_preserved": false`.

## Helpers

| Helper | Path | Purpose |
| --- | --- | --- |
| `verify-pace` | `.agents/skills/verify-pace/scripts/verify-pace` | Executable Python 3 (stdlib only) harness with `--help`, JSON stdout, clear errors, and subcommands `launch`, `doctor`, `cli`, `tui`, `browser`, `suite`, and `cleanup`. |

Run `.agents/skills/verify-pace/scripts/verify-pace --help` or `<subcommand> --help` for full flags.

## Not covered by local synthetic verification

The following capabilities require real credentials, external provider endpoints, or a native OS desktop session and are explicitly out of scope for local synthetic verification (also noted per feature in `features/*.md`):

- Live provider CLI/API probes (`agy usage --json`, `codex app-server`, `gh api copilot_internal/user`, `opencode stats`, `grok usage --json`, and Claude OAuth `GET https://api.anthropic.com/api/oauth/usage` with `~/.claude/.credentials.json` or macOS Keychain).
- Isolated in-app WebView sign-in against live portals (`claude.ai`, `chatgpt.com`, `gemini.google.com`, `opencode.ai`, `grok.com`).
- Native `pace-desktop` OS tray icon rendering, OS vibrancy/blur, login-item registration, and signed Tauri/GitHub Release updates (`pace update`).
