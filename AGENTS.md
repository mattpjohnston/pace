# Agent Judgment Rules (`pace`)

Mechanical rules (types, formatting, crate DAG, core purity, `allow` justification, formal Z3 pacing laws, Rust↔TypeScript binding drift, and test gates) are enforced automatically by `cargo xtask check` and `.githooks/*`. Never bypass or weaken them.

Only judgment that static tools cannot check belongs here:

1. **Three-tier progressive disclosure:**
   - **Layer 0 (Tray / Waybar / tmux / Starship):** Surface **one** signal only—the tightest active bottleneck (`provider + % + reset`). Never cram multi-provider grids into statusbars.
   - **Layer 1 (Popover / Compact HUD):** Fit on a single un-scrolled viewport (`~360px` wide in GUI), strictly `<= 4` chunks per active provider (`name`, `reset ETA`, `bullet bar`, `pace verdict`). Auto-collapse unconfigured/idle providers into one footer line.
   - **Layer 2 (Inspector):** Sparklines, local project/model attribution, detected directories, and setup hints live here—never in Layer 0 or Layer 1.
2. **Stephen Few bullet graph & exception-only color:** Always encode consumed quota against elapsed window time with a perpendicular pace marker tick. Keep healthy states neutral monochrome; reserve amber/crimson exclusively for `BurningHot` / `Exhausted` / `Degraded` anomalies, always paired with text/symbol indicators.
3. **Zero credential leakage:** Provider adapters may check local config directory presence and parse non-secret usage/session metadata (`*.jsonl`, `usage.json`, `allowance.json`). Never read, log, store, or serialize API keys, OAuth bearer tokens, or cookies into snapshots or test fixtures.
4. **Verification command:** Before concluding any change, run `cargo xtask check` (and `pnpm --dir apps/gui e2e` when GUI behavior changes).
