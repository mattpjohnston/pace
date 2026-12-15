# Agent judgment rules for `pace`

Mechanical gates run through `cargo xtask check` and `.githooks/*`. Never bypass or weaken them.

Only human judgment rules that static tools cannot enforce belong here:

1. **Three-tier progressive disclosure:**
   - **Layer 0 (tray, Waybar, tmux, Starship):** Surface one bottleneck signal only (`provider + % + reset`), plus degraded anomaly counts when present.
   - **Layer 1 (popover, compact TUI):** Fit on one screen (`<= 376px` wide in GUI), showing `<= 4` chunks per active provider (`plan`, `bullet bar`, `% + reset`, `verdict`). Surface `Degraded` anomalies explicitly with amber/crimson markers and collapse `Unconfigured` providers into the footer.
   - **Layer 2 (inspector):** Sparklines, local project/model attribution, detected paths, and setup hints live here.
2. **Stephen Few bullet graph and exception-only color:** Always render consumed quota against an elapsed-time pace marker tick when reset timing is known, and use `PaceStatus::Unknown` when reset timing is unavailable instead of fabricating percentages. Keep healthy bars neutral monochrome; reserve amber and crimson for `BurningHot`, `Exhausted`, and `Degraded`, paired with explicit text or symbol markers.
3. **Zero credential leakage:** Provider adapters may check local config directory presence, invoke read-only local quota commands (`agy usage --json`, `opencode stats`, `grok usage --json`), and parse non-secret usage/session metadata (`*.jsonl`, `claude-statusline.json`, `usage.json`, `allowance.json`). Never read `.credentials.json` or `auth.json`.
4. **Verification:** Run `cargo xtask check` and `pnpm --dir apps/gui e2e` after changes.
5. **Review-and-fix gate:** Run up to 4 review-and-fix loops (preferring a different model family when available; after fixing findings, always run a follow-up review and stop early only once a review returns clean) before offering to commit, push, or deploy—or stop after 4 loops and ask the user how to proceed.
