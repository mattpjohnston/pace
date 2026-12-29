# Roadmap

`pace` focuses on one daily job. It shows which AI allowance needs attention, when that allowance resets, and the local evidence behind that judgment.

This roadmap carries no release dates. Items move forward once their checks pass.

## Shipped on main (post-v1.6.0)

- Documented `pace status --format json` (`schema_version: 2`, `docs/allowance-json-contract.md`) distinguishing current readings, timeout-preserved stale readings (`RECENT_LIVE_GRACE_SECS`), and missing readings, with verified live `v1.6.0` Antigravity timeout results and deterministic partial-timeout, grace-expiry, and cached fast-path contract tests (`#28`, closes `#13`).
- Added spec-compliant `--format toon` output on `pace status` for compact agent consumption with tabular provider/window schemas and enum parity with `--format json` (`#29`).
- Added a zero-unsafe orphan-probe watchdog (`ProbeRegistry`, monotonic/wall-clock `DeadlineTracker`, `GuardedChild` RAII cleanup, cross-platform process verification, and startup orphan reaper) so spawned local CLI probes cannot leak child processes on timeout, sleep, or crash (`#30`).
- Added conditional `MenuBarLayoutRule` composition and rendering over `pace`, `resetCountdown`, `resetAbsolute`, and `tokensSparkline` tokens with `MenuBarDisplay::Custom` persistence and live Settings preview parity (`#31`).
- Added deduplicated `LimitResetNotificationReceipt` tracking with atomic `0o600` receipt persistence, zero-interpolation OS notification dispatch, and a Settings `notify_on_reset` toggle so window resets emit at most one notification across sleep and wake cycles (`#32`).
- Added read-only multi-account fleet cards in the popover with active-account visibility (`account_active`, `instance_key`), exact `(provider_id, account_label)` continuity, and deduplicated filter/Settings rows without auto-rotating accounts (`#33`).
- Switched provider display names to tier-neutral labels and added neutral fallback plan labels when live local CLI output does not report the user's tier (`#34`).
- Completed macOS Homebrew cask `zap trash:` paths and synced `packaging/homebrew/pace.rb` with `packaging/homebrew/render-tap.py` (`#43`).
- Honored `NO_COLOR=1` across CLI outputs and TUI rendering (`#44`).
- Added a cache-first ambient CLI fast path with deduplicated background refresh, keeping `--fresh` for blocking live probes (`#45`).
- Simplified Settings by retiring `Motion & Shaders` and OS-style override preferences, keeping reading surfaces opaque, and adding a live scrubbable Appearance preview (`#46`).
- Added a bounded local timestamped allowance history ring recording reset boundaries and offline gaps, scoped per account, source class, window, and pool with Disconnect cleanup (`#47`).
- Added the isolated `verify-pace` end-to-end verification skill and harness across CLI, PTY TUI, and Playwright GUI, keeping skill docs and tests aligned with the app (`#42`, `#51`, `#54`, `#60`, `#65`, `#66`).
- Added `SpendPanel` local-scope coverage denominators and partial provider names (`#50`).
- Closed Issue `#48` hardening follow-ups across allowance history, disconnect races, `NO_COLOR`, Homebrew cask sync, Appearance bottleneck preview, and flaky tests (`#52`, `#53`, `#59`, `#60`, `#66`).
- Improved popover non-color cues, dark contrast, account trace continuity, Settings layouts, rule saves, search, provider status, and Spend scrub layout stability across WebKit and narrow `376px` views (`#56`, `#58`, `#59`, `#63`, `#64`).
- Kept CLI and TUI layouts readable across narrow widths with consistent account labels, added connected-provider filtering (`f`/`a`), pinned fixture clock rendering, and protected narrow filter and alert header badges (`#57`, `#61`, `#65`).
- Exited the dashboard cleanly on Unix terminal disconnect before initialization and after render (`#70`, closes `#62`).
- Added Layer 2 shared-scale allowance history comparison in Settings -> Providers across accounts sharing the same known window cadence, preserving reset boundaries, offline gaps, and primary-pool status and labels with synchronized timestamp scrubbing (`#74`).
- Completed Issue `#3` Phase 1: typed provider registry (`ProviderRegistry`, neutral `ProviderId` aliases, `quota_model`), `DailyBudget` and `MonthlyBudget` bullet-graph pacing with Z3 8/8 integer-ppm theorems, local zero-secret `budgets.json` loading and invalidation, `pace budget <set|list|unset>` CLI, fractional USD budget formatting across CLI/TUI/GUI, `quota_model` in `pace doctor`, and Settings -> Providers local-budget hints (`#77`, `#78`, Issue `#3`).
- Completed Issue `#3` Phase 2 Tier C: opt-in custom local command plugins via `<config_dir>/pace/providers.toml` with symlink/Unix-mode (`0o022`) enforcement, direct argv execution without a shell, `64 KiB` config/stdout caps, `pace_provider_v1` strict JSON validation, `plugins_fingerprint` cache invalidation, `pace providers <list|test>`, and documentation (`docs/custom-providers.md`).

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

- Verify and keep macOS `pace.app` under 30 MB on a macOS release build (remains open until measured on native macOS).

### Hardware checks (Issue `#67`)

- Complete native macOS and Windows hardware verification tracked in `#67` (Homebrew `--zap` smoke test, opaque macOS and Windows window chrome, and macOS quit-during-save for queued `menu_bar_rules`).

### Signing and distribution hygiene (Issues `#1` and `#22`)

- Configure Apple Developer ID signing and notarization so macOS installs do not require `xattr -cr` (`#1`).
- Configure Microsoft Trusted Signing for Windows installers and publish a WinGet manifest (`#22`).
- Keep installer ownership aligned with each release artifact across Homebrew, Linux packages, and Windows installers.

## Later

### Capability-driven providers and browser sync (Issues `#2`, `#3`, `#7`)

- Issue `#3` Phase 2 remaining (planned): add zero-secret Tier A local adapters (Cursor, Kimi CLI, Aider) and evaluate opt-in Tier B credit-balance adapters under strict credential review. (Tier C `providers.toml` custom plugins shipped above.)
- Track upstream OpenCode Go allowance telemetry (`#2`).
- Gate any companion MV3 browser extension (`#7`) on the account-scoped observation contract, clear source precedence, revocation controls, and one proven browser and provider pair before generalizing.
- Keep isolated WebView sign-in expansion frozen while CLI and account-scoped observation contracts stabilize.

### Optional cross-machine continuity

- Consider optional cross-machine allowance and usage continuity only after event identity and cross-client deduplication rules are proven.
- Never add overlapping reports from multiple tools or machines as separate spend.
- Show stale age and actual gaps when a peer is offline.
- Do not require a mandatory daemon, hosted service, or account to use `pace`.
