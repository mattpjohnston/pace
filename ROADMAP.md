# Roadmap

`pace` focuses on one daily job. It shows which AI allowance needs attention, when that allowance resets, and the local evidence behind that judgment.

This roadmap carries no release dates. Items move forward once their checks pass.

## Shipped in v1.6.0

- Anchored warning handoff across the tray, popover, TUI, and CLI, with retained local observations (`pace inspect`, `pace doctor --json`), `account_label` scoping, and self-hosted Paper Mono for quota and reset readings (`#8`).
- Frontend and dependency refresh to Solid 2.0, Vite 8, TypeScript 7, and updated Rust crates (`#12`).
- Token-first local daily spend ledger across core, CLI (`pace spend`), TUI (`[s]`), and GUI (`SpendPanel`), plus period switching, token splits, active burn rates, and an optional tray token readout (`#15`, `#17`).
- Separation of the retained snapshot `state` (with `source_health` and `observed_at_unix_secs`) from typed `last_attempt` refresh outcomes so timeouts keep the previous valid reading marked stale instead of clearing it (`#16`).
- GitHub Copilot quota adapter and local CLI/app telemetry scanner, including shutdown-rate proration and sessionless OTel reconciliation (`#18`, `#19`).
- Packaging updates targeting `ubuntu-24.04` for Linux releases, a hardened Windows `install.ps1`, the shared `homebrew-tap` updater script with concurrency control, and 1-day retention on transient release artifacts (`#20`, `#21`, `#24`, `#25`).
- Non-secret redeemable reset-token availability across Claude, ChatGPT/Codex, Google AI Ultra/Antigravity, and Grok, plus the renamed `Claude & GPT` Gemini pool label and Pango escaping for Waybar tooltips (`#23`).

## Next

### Daily-driver ergonomics and agent output (Issue `#26`)

- Add conditional menu-bar layout rules over tokens (`pace`, `resetCountdown`, `resetAbsolute`, `tokensSparkline`) so fields appear only when thresholds trigger or resets approach.
- Persist `LimitResetNotificationReceipt` so window resets emit at most one OS notification across sleep and wake cycles.
- Show multi-account fleet cards in the popover with clear active-account visibility (read-only, never auto-rotating accounts).
- Add `--format toon` alongside `--format json` on `pace status` for compact output consumed by coding agents.
- Add an orphan-probe watchdog so spawned local CLI probes cannot leak child processes on timeout, sleep, or crash.
- Keep macOS `pace.app` under 30 MB.

### Allowance readings for other tools (Issue `#13`)

Let another tool check an allowance before it chooses a subscription. Keep model selection and allowance reservations outside `pace`.

- Test the Antigravity timeout path on the current release and record the result.
- Document `pace status --format json` as a versioned contract covering account, window length, used share, reset time, observation age, and source.
- Distinguish a current reading, an older reading kept after a timeout, and no reading. Never let callers treat the last two as unused allowance.
- Test with one provider timing out while the remaining providers respond.

### Observation history and Settings polish

- Bound ambient CLI reads with a cache-first fast path and keep `--fresh` for blocking live probes.
- Replace relative token sparklines with a bounded local timestamped allowance history ring that records reset boundaries and offline gaps.
- Simplify Settings by retiring ornamental `Motion & Shaders` and OS-style override preferences, keeping reading surfaces opaque, and adding a live scrubbable preview inside Appearance.
- Honor `NO_COLOR=1` in both the CLI and TUI.

### Signing and distribution hygiene (Issues `#1` and `#22`)

- Configure Apple Developer ID signing and notarization so macOS installs do not require `xattr -cr` (`#1`).
- Configure Microsoft Trusted Signing for Windows installers and publish a WinGet manifest (`#22`).
- Complete `packaging/homebrew/pace.rb` `zap` paths and keep installer ownership aligned with each release artifact.

## Later

### Capability-driven providers and browser sync (Issues `#2`, `#3`, `#7`)

- Move provider configuration, neutral provider IDs (with backward-compatible serde aliases), and per-provider capabilities into a typed, account-scoped registry, and add `DailyBudget` pacing in `pace-core` (`#3`).
- Use a neutral fallback plan label when live local CLI output does not report the user's tier (such as `agy usage --json` on Google AI Pro or Free accounts).
- Require explicit opt-in security review before adding custom command adapters.
- Track upstream OpenCode Go allowance telemetry (`#2`).
- Gate any companion MV3 browser extension (`#7`) on the account-scoped observation contract, clear source precedence, revocation controls, and one proven browser and provider pair before generalizing.
- Keep isolated WebView sign-in expansion frozen while CLI and account-scoped observation contracts stabilize.

### Optional cross-machine continuity

- Consider optional cross-machine allowance and usage continuity only after event identity and cross-client deduplication rules are proven.
- Never add overlapping reports from multiple tools or machines as separate spend.
- Show stale age and actual gaps when a peer is offline.
- Do not require a mandatory daemon, hosted service, or account to use `pace`.
