# pace

A modern, lightweight, research-backed AI quota pacing monitor for **macOS, Linux, and Windows** — built as a shared Rust core powering a **Ratatui TUI**, **status-bar CLI** (Waybar, tmux, Starship, JSON), and **Tauri v2 + SolidJS + Tailwind v4 tray popover GUI**.

## Why `pace` instead of CodexBar

- **Cross-platform first:** Single Rust workspace targeting Linux (Wayland/X11/CLI), macOS, and Windows instead of Mac-first UI with bolted-on ports.
- **Research-backed glanceability:**
  - **Cowan's ~4-chunk limit:** Layer 0 surfaces only your tightest active bottleneck; Layer 1 shows at most 4 chunks per provider on one un-scrolled screen; Layer 2 holds sparklines and project/model attribution.
  - **Stephen Few bullet graphs:** Every bar overlays a perpendicular **elapsed-time pace tick (`│`)** so you see in `<300ms` whether burn rate will exhaust before reset (`out in ~46m`) or is safely under pace.
  - **Exception-only color:** Healthy providers stay calm monochrome; amber and crimson appear strictly for pace warnings and outages.
- **Tier-1 focus without 100-provider bloat:** Built around **Claude Pro** (`~/.claude`), **Google Ultra** (`~/.gemini`), **ChatGPT Plus** (`~/.codex`), **OpenCode Go** (`~/.config/opencode` / `allowance.json`), and **Grok Ultra** (`~/.grok`), with zero secret reading/storage.

## Architecture: Why Tauri v2 + SolidJS alongside Ratatui (vs. GPUI)

We evaluated Zed's **GPUI** against **Tauri v2 + SolidJS + Tailwind CSS v4** over a shared Rust domain core (`pace-core`):

- **Shared Rust core (`crates/core`, `crates/providers`):** All pacing math, local log parsers, deterministic simulation, and state machines live in pure Rust—zero duplicated logic across TUI, CLI, and GUI.
- **Why Tauri v2 + SolidJS for the GUI shell:** Tauri v2 ships first-class cross-platform system tray + popover positioning (`tray-icon` + `tauri-plugin-positioner`), SolidJS + Tailwind v4 yields crisp OKLCH/system light-dark typography in a ~25 kB bundle, and Playwright tests the real UI headlessly in CI. Because `pace-core` has zero UI dependencies, a future native GPUI shell can plug straight into `pace-providers` without touching core logic.

## Quickstart

```bash
# Interactive TUI (Layer 1 Compact HUD, press Tab/i for Layer 2 Inspector)
cargo run -p pace-cli -- tui

# Preview against synthetic sanitized fixture home
cargo run -p pace-cli -- tui --fixture-dir crates/providers/tests/fixtures/full_active

# Layer 0 ambient status outputs
cargo run -p pace-cli -- status --format waybar
cargo run -p pace-cli -- status --format tmux
cargo run -p pace-cli -- status --format starship
cargo run -p pace-cli -- status --format json

# Inspect detected local directories & telemetry health
cargo run -p pace-cli -- doctor

# Run deterministic multi-provider simulation
cargo run -p pace-cli -- sim --seed 42 --ticks 240

# Desktop GUI dev (requires platform WebView dev headers; see CI workflow)
pnpm --dir apps/gui install && pnpm --dir apps/gui dev
```

## 7-Layer Deterministic Engineering Stack

Embedded directly in the repo so agents and contributors cannot drift:

1. **Codebase shape:** Refinement newtypes (`Ratio`, `WindowDuration`, `NonEmptyLabel`, `Redacted<T>`), closed `ProviderId` / `PaceStatus` ADTs, `#![forbid(unsafe_code)]`, `#[deny(dead_code)]`.
2. **Static analysis:** Strict Clippy (`pedantic`, `nursery`, `unwrap_used`, `expect_used`, `panic`, `float_cmp` denied), `rustfmt`, `deny.toml`, `oxlint` + `oxfmt` + TypeScript `strict`, and `cargo xtask arch` (crate DAG, pure-core nondeterminism ban, justified `allow`, zero Rust↔TS `ts-rs` binding drift).
3. **Testing:** `proptest`, exact `u128` rational differential oracle, `insta` TUI & CLI golden snapshots, provider fixture contracts, Vitest + Playwright E2E, `cargo-mutants` config.
4. **Formal methods:** Z3 SMT-LIB2 proofs (`formal/pacing_invariants.smt2`) verified via `cargo xtask prove`.
5. **Runtime:** Deterministic simulation engine (`crates/core/src/sim.rs`, `pace sim`), `Redacted<T>` compile-time secret guard, `pace doctor`.
6. **Feedback loop:** Single gate `cargo xtask check`, `.githooks/pre-commit` + `.githooks/pre-push`, pinned `rust-toolchain.toml` (`1.100.1`), multi-OS GitHub Actions CI.
7. **Agent judgment:** Lean [`AGENTS.md`](AGENTS.md) plus negative-control self-evals (`cargo xtask eval`).
