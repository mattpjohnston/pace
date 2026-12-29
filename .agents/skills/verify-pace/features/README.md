# `pace` verification map

This directory is the maintained source for verifying the user-facing behavior of `pace`. Read this index before driving the app, then follow the matching feature file.

## Baseline preconditions

- Build the CLI binary once (`bg-compute cargo build -p pace-cli --bin pace`) and install GUI dependencies (`bg-compute pnpm --dir apps/gui install --frozen-lockfile`).
- Launch an isolated instance with `.agents/skills/verify-pace/scripts/verify-pace launch --run-dir "$RUN_DIR" --evidence-dir "$EVIDENCE_DIR" --fixture full_active` (use `--fixture corrupt_home` or `--fixture empty_home` for anomaly/empty recipes).
- Keep `$EVIDENCE_DIR` outside `$RUN_DIR` so teardown preserves proof artifacts.
- Run `.agents/skills/verify-pace/scripts/verify-pace doctor --run-dir "$RUN_DIR"` and require `"ok": true` before driving any feature.
- Never point commands at real `$HOME`, real provider credentials, or a dev server started outside this run.

## Driving conventions

- Start each recipe from a clean `verify-pace launch` baseline unless its preconditions specify a different fixture (`corrupt_home` or `empty_home`) or isolated home seed.
- Prefer ARIA roles, accessible names, CLI flags, and documented JSON fields over CSS classes, DOM order, or screen coordinates.
- Treat every command as literal. Keep quoted labels and flags unchanged.
- Run CLI checks through `verify-pace cli --run-dir "$RUN_DIR" ... -- <pace args>`.
- Run TUI checks through `verify-pace tui --run-dir "$RUN_DIR" ...`.
- Run browser checks through `verify-pace browser --run-dir "$RUN_DIR" ...`.
- Run `verify-pace cleanup --run-dir "$RUN_DIR"` after every run, including failed runs. Never delete `$EVIDENCE_DIR` during cleanup.

## Proof and skip reporting

- Capture both the user action and the resulting state, not only a final static screenshot.
- UI proof includes at least one before/after screenshot (`*.png`), an ARIA snapshot (`*.aria.txt`), zero console/page errors, and horizontal overflow checks at `376px` (popover) or `720px` (Settings).
- CLI proof includes the command, stdout, stderr, exit code, and parsed JSON assertions.
- TUI proof includes the rendered multi-frame terminal transcript (`*.txt`) covering each mode transition and a clean exit code `0`.
- Mutation proof (`setup --claude`, `hook claude-statusline`, retained `inspect`) reads back the persisted file or retained observation in a second command.
- Record the feature ID and exact entry point used alongside every artifact.
- Report any unreachable or out-of-scope path (such as live OAuth or native tray rendering) with its unmet precondition rather than claiming it passed through a preview or fixture.

## Feature entry contract

Each feature file starts with an H1 title and one paragraph describing the user-visible behavior, followed by exactly four H2 sections in order:

1. `Sub-features` lists short IDs with one line for each user-visible behavior.
2. `How to get to it (user POV)` lists every user entry point.
3. `Driving it with verify-pace` starts with `Preconditions:` and pairs each user action with an exact command and observable result.
4. `Gotchas` lists traps and explicit not-covered boundaries that require real credentials, external services, or native OS APIs.

## Features

- [Allowance status, diagnostics, and warning inspection](./status-and-formats.md) covers Layer 0 CLI formats (`text`, `json`, `toon`, `waybar`, `tmux`, `starship`), `doctor`, retained `inspect obs-...`, and degraded/empty states.
- [Desktop popover sheet, filtering, and inline trace](./popover-and-trace.md) covers the `376px` connected-only popover, rectilinear quota meters, provider filtering, header warning jump, and interactive burn scrubber.
- [Interactive terminal dashboard](./tui-dashboard.md) covers the Ratatui Layer 1 Compact HUD, Layer 2 Inspector, `[w]` warning focus, `[s]` Spend mode with period cycling, and clean PTY teardown.
- [Local usage and spend analytics](./spend-and-usage.md) covers `pace spend` / `pace usage` groupings and JSON output, the GUI `Usage & Spend` chart/periods/breakdowns, and the opt-in popover spend strip.
- [Local spend budgets](./local-budgets.md) covers `pace budget <set|list|unset>`, isolated `--fixture-dir` persistence, `credit_balance` promotion, `quota_model` diagnostics, and Settings -> Providers budget hints.
- [Extensible providers (Tier A, B, and C)](./extensible-providers.md) covers the `empty_home` 6-provider baseline, zero-secret Tier A local adapters (Kimi `wire.jsonl` and Aider `analytics.jsonl`), Tier B non-secret `auth-index.json` inspection (`pace auth list --json` and fixture `NullSecretStore` fail-closed isolation), and opt-in Tier C `providers.toml` plugins (`pace providers list|test`, recommended `0600`/`0700` and enforced `mode & 0o022 == 0`, `chmod 0666` rejection).
- [Settings window and local integrations](./settings-and-integrations.md) covers Settings tabs, live Appearance and Menu Bar previews, About dialog, `pace setup` snippets, and `pace setup --claude` / `pace hook claude-statusline` persistence.
