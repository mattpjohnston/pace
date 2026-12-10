# pace

`pace` is a lightweight AI quota pacing monitor for macOS, Linux, and Windows. A shared Rust domain and provider workspace powers a Ratatui terminal UI, status-bar CLI (`waybar`, `tmux`, `starship`, `json`), and Tauri v2 + SolidJS + Tailwind v4 tray popover.

## Why `pace`

- **Cross-platform native stack:** One Rust core serves Linux Wayland/X11 bars, terminals, macOS, and Windows. On Linux Wayland, `pace status --format waybar` and `pace tui` run with zero WebView overhead, while Tauri v2 handles macOS menu bar and Windows taskbar popovers.
- **Glanceable research layout:**
  - **Cowan 4-chunk cap:** Layer 0 surfaces only the highest-pressure bottleneck. Layer 1 keeps each active provider to 4 chunks (`plan`, `bullet bar`, `% + reset`, `verdict`). Layer 2 holds sparklines and attribution.
  - **Stephen Few bullet graphs:** Each meter overlays consumed quota against a vertical elapsed-time pace tick (`│`) so you see in under a second whether burn rate will hit 100% before reset (`out in ~46m`) or stays on pace. When reset timing is missing, `pace` reports `PaceStatus::Unknown` instead of guessing.
  - **Exception-only color:** Healthy providers render monochrome. Amber and crimson appear only for `BurningHot`, `Exhausted`, and `Degraded` states, paired with symbols (`▲`, `!`, `×`).

## Tier-1 providers and live local sources

`pace` never reads `.credentials.json` or `auth.json`:

1. **Google Ultra (`google-ultra`):** Invokes `agy usage --json` (reporting separate `Gemini` and `3P` pools), falling back to `~/.gemini/usage_cache.json` or `usage.json`.
2. **ChatGPT Plus (`chatgpt-plus`):** Reads the tail of recent `~/.codex/sessions/**/rollout-*.jsonl` files for `token_count.rate_limits` (`primary` 5h and `secondary` 7d) and project/model metadata.
3. **Claude Pro (`claude-pro`):** Reads live `rate_limits` written by `pace hook claude-statusline` (`~/.cache/pace/claude-statusline.json` or `~/.cache/rex-quota/claude-statusline.json`), enriched by mtime-filtered (`<= 7d`), `message.id`-deduplicated attribution across `~/.claude/projects` and `subagents/*.jsonl`.
4. **OpenCode Go (`opencode-go`):** Combines `opencode stats --days 7 --json --models --cost` attribution with `~/.cache/opencode/allowance.json` or `usage.json`.
5. **Grok Ultra (`grok-ultra`):** Invokes `grok usage --json` when signed in, falling back to `usage.json`.

## Quickstart

```bash
# Interactive TUI (Layer 1 HUD, Tab/i for Layer 2 Inspector)
cargo run -p pace-cli -- tui

# Preview deterministic fixture home
cargo run -p pace-cli -- tui --fixture-dir crates/providers/tests/fixtures/full_active

# Layer 0 ambient status (30s cache for instant shell prompts; add --fresh to force probe)
cargo run -p pace-cli -- status --format waybar
cargo run -p pace-cli -- status --format tmux
cargo run -p pace-cli -- status --format starship
cargo run -p pace-cli -- status --format json

# Capture live Claude Code 5h/7d rate limits via statusLine hook
cargo run -p pace-cli -- hook claude-statusline

# Inspect detected local directories & telemetry health
cargo run -p pace-cli -- doctor

# Deterministic multi-provider simulation
cargo run -p pace-cli -- sim --seed 42 --ticks 240
```

## Verification gates

Enable repo-enforced pre-commit and pre-push git hooks once after cloning:

```bash
git config core.hooksPath .githooks
```

Run `cargo xtask check` to verify formatting across both Rust workspaces, crate DAG allowlist and `pace-core` purity, secret-file bans, lint-suppression reasons, Rust↔TypeScript `ts-rs` binding sync, Clippy (`pedantic`, `nursery`, `unwrap_used`, `expect_used`, `panic`, `float_cmp`), workspace unit/property/differential/simulation/snapshot tests, Z3 `QF_NIA` integer-ppm proofs ([pacing_invariants.smt2](formal/pacing_invariants.smt2)), 9 negative-control guardrail probes (`cargo xtask eval`), and SolidJS GUI checks (`oxfmt`, `oxlint`, `tsc`, `vitest`, `vite build`). Run `pnpm --dir apps/gui e2e` for Playwright browser tests and `pnpm --dir apps/gui audit --audit-level=high` for frontend supply-chain checks.
