# Agent judgment rules for `pace`

Mechanical gates run through `cargo xtask check` and `.githooks/*`. Never bypass or weaken them.

Only human judgment rules that static tools cannot enforce belong here:

1. **Three-tier progressive disclosure:**
   - **Layer 0 (tray, Waybar, tmux, Starship):** Surface one bottleneck signal only (`provider + % + reset`), plus degraded anomaly counts when present.
   - **Layer 1 (popover, compact TUI):** Fit on one screen (`<= 376px` wide in GUI), showing `<= 4` chunks per active provider (`plan`, `bullet bar`, `% + reset`, `verdict`) in a continuous scrollable list. Display only connected providers in the popover and filter bar (unconfigured providers live in Settings → Providers), and surface `Degraded` anomalies explicitly with amber/crimson markers.
   - **Layer 2 (inline trace drawer & dedicated Settings window):** Interactive burn-rate scrubber, local project/model attribution, detected paths, setup hints, and appearance/motion/menu-bar preferences live here.
2. **Stephen Few bullet graph and exception-only color:** Always render consumed quota against an elapsed-time pace marker tick when reset timing is known, and use `PaceStatus::Unknown` when reset timing is unavailable instead of fabricating percentages. Keep healthy bars neutral monochrome; reserve amber and crimson for `BurningHot`, `Exhausted`, and `Degraded`, paired with explicit text or symbol markers.
3. **Minimal credential exposure:** Provider adapters may check local config directory presence, invoke read-only local quota commands (`agy usage --json`, `opencode stats`, `grok usage --json`), parse non-secret usage/session metadata (`*.jsonl`, `claude-statusline.json`, `usage.json`, `allowance.json`), and — solely in `crates/providers/src/claude_pro.rs` — read Claude Code's existing local OAuth access token (`~/.claude/.credentials.json` or macOS Keychain `Claude Code-credentials`) strictly read-only to query `GET https://api.anthropic.com/api/oauth/usage` over stdin-piped `curl -K -`. Never pass tokens in CLI arguments, never log or persist tokens, never read `auth.json` or `.env`, and never read browser cookie databases.
4. **Verification:** Run `cargo xtask check` and `pnpm --dir apps/gui e2e` after changes.
5. **Review-and-fix gate:** Run up to 4 review-and-fix loops (preferring a different model family when available; after fixing findings, always run a follow-up review and stop early only once a review returns clean) before offering to commit, push, or deploy—or stop after 4 loops and ask the user how to proceed.
