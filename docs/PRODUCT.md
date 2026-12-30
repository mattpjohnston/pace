# Pace

Pace is a local-first, lightweight AI quota pacing monitor across desktop tray/popover (`apps/desktop`, `apps/gui`), terminal UI (`crates/tui`), CLI (`crates/cli`), and JSON output (`docs/allowance-json-contract.md`).

## What Pace is for

Answer which provider allowance needs attention right now, how fast it is burning against elapsed window time, and what local evidence backs the reading. One domain core (`crates/core`) feeds every surface with matching account scope, provider, window, observation timestamp, source, and `observation_id`.

## Non-goals

- **No auto-failover or routing:** Pace observes and reports quota pacing; it never switches models, retries across accounts, or triggers paid API fallbacks.
- **No cloud account sync by default:** observations stay local on the machine without an account or hosted backend.
- **No conflating allowance with spend:** remaining quota percentages stay distinct from estimated token usage and monetary cost; overlapping reports are never summed as separate spend.
- **No fabricated ETAs or elapsed bands:** when reset timing is unavailable, `crates/core/src/pacing.rs` returns `Exhausted` at `100%` and `Unknown` below `100%`.

## Quality and honesty bar

- Keep `pace-core` pure and deterministic (enforced by `cargo xtask arch` and Z3 proofs in `formal/pacing_invariants.smt2`).
- Keep Pace CLI-first over durable plain-file contracts (`--format json`, `--format toon`, and explicit exit codes) rather than mandatory daemons, hosted backends, or default MCP servers.
- Ranking and pacing contract (`#89` shipped in `crates/core/src/pacing.rs`): keep inactive account siblings, soft local spend budgets, stale/cached readings, and idle `0%` rollovers distinct from active hard provider lockouts when surfacing the primary Layer 0 bottleneck; suppress warm-up burst alarms below `50%` usage (`EarlyBurst`), omit synthetic multipliers or ETAs at `elapsed == 0`, and surface rounded `OnPace` headroom plus conservative integer-ppm sustainable burn rates (`%/hr` or `%/d`) without fabricating for `Balance`, `Unknown`, or `Exhausted`.
- Distinguish stale data, degraded anomalies, unknown resets, and missing plan tiers explicitly (use neutral fallback labels when local CLIs omit tier info).
- Verify GUI, TUI, CLI, and JSON continuity across `cargo xtask check` and Playwright popover E2E before shipping.
