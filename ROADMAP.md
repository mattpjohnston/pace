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
- Completed Issue `#3` Phase 2: shipped zero-secret Tier A local adapters (`Cursor`, `Kimi`, `Aider`, `#83`), opt-in OS secret-store Tier B balance adapters (`auth-index.json`, `pace auth`, `OpenRouter`, `DeepSeek`, `Kimi` Moonshot API, `#82`, `#85`), and opt-in Tier C local command plugins (`<config_dir>/pace/providers.toml`, `pace_provider_v1`, `pace providers <list|test>`, `docs/custom-providers.md`, `#84`, closes `#3`).
- Closed Tier C follow-ups: mid-sweep config/timeout retention tests, explicit `hint` docs/tests, configured `short_code` in custom reset notifications, and symlink regression assertions (`#95`, closes `#87`).
- Completed pacing precision and Layer 0 ranking (`#96`, `#97`, closes `#89`): canonical `WindowUrgencyKey` ranking (`0%/0%` rollover, projected-lockout `BurningHot` order, `account_active == Some(false)` exclusion, hard vs `is_local_budget`, fresh vs `SnapshotCache`), unified Rust/TS ranking with a shared parity fixture, fixed early-window warm-up guards (`EarlyBurst`, `50%` override, no sticky reset-notification arming), honest `elapsed == 0` burst rendering, `BulletBar` `≥10×` overrun display, `OnPace` headroom (`on pace (+N%)`), conservative integer-ppm sustainable burn rates (`%/hr` or `%/d`), Z3 QF_NIA Theorems 9-14 (`17/17 unsat`), and expanded fleet simulation coverage.
- Hardened signal accuracy and local log deduplication (`#99`, Issue `#90`): Unix `(dev, ino)` hardlink deduplication with persisted ledger `file_id` across warm-cache unlink/prepend transitions, cross-root Kimi and pre-truncation Copilot OTel dedup, consistent `ts_inferred` propagation and explicit-over-inferred timestamp precedence across all 5 core scanners, Codex `parent_thread_id` / subagent prefix absorption, OpenCode mixed-provider `pricing_note` qualification, bounded `claude-statusline.json` reads with legacy `rex-quota/` fallback, `<synthetic>` attribution filtering, `cred_fingerprint` scoping for statusline-to-OAuth enrichment, Antigravity epoch-0 reset and unknown group-label guards, and optional Cursor export ID deduplication.
- Completed CLI-first agent ergonomics, handoff parity, and wake resilience (`#101`, `#102`, `#103`, `#104`, `#105`, `#106`, `#107`, closes `#91`): opt-in `--fail-on` and `--max-used-pct` preflight exit code `3` on `pace status`, decision-field parity in `pace status --format toon` plus compact `pace spend --format toon`, TUI Inspector OSC 52 `Copy ref` (`y`, `obs-<hex>`) handoff parity, prefix-safe `pace setup --systemd` launcher resolution and `ExecStart` quoting, deduplicated 48h banked-reset expiry alerts, and quiet post-wake offline retries (`2s`/`4s`/`8s`/`16s`/`32s`) in `pace-desktop` preserving retained active snapshots until a local network route returns or retries exhaust.

## Shipped in v1.6.0

- Anchored warning handoff across the tray, popover, TUI, and CLI, with retained local observations (`pace inspect`, `pace doctor --json`), `account_label` scoping, and self-hosted Paper Mono for quota and reset readings (`#8`).
- Frontend and dependency refresh to Solid 2.0, Vite 8, TypeScript 7, and updated Rust crates (`#12`).
- Token-first local daily spend ledger across core, CLI (`pace spend`), TUI (`[s]`), and GUI (`SpendPanel`), plus period switching, token splits, active burn rates, and an optional tray token readout (`#15`, `#17`).
- Separation of the retained snapshot `state` (with `source_health` and `observed_at_unix_secs`) from typed `last_attempt` refresh outcomes so timeouts keep the previous valid reading marked stale instead of clearing it (`#16`).
- GitHub Copilot quota adapter and local CLI/app telemetry scanner, including shutdown-rate proration and sessionless OTel reconciliation (`#18`, `#19`).
- Packaging updates targeting `ubuntu-24.04` for Linux releases, a hardened Windows `install.ps1`, the shared `homebrew-tap` updater script with concurrency control, and 1-day retention on transient release artifacts (`#20`, `#21`, `#24`, `#25`).
- Non-secret redeemable reset-token availability across Claude, ChatGPT/Codex, Google AI Ultra/Antigravity, and Grok, plus the renamed `Claude & GPT` Gemini pool label and Pango escaping for Waybar tooltips (`#23`).

## Next

### OpenCode Go live usage endpoint (Issue `#2`)

- Upstream `anomalyco/opencode#16017` and PR `#65455` expose `GET https://opencode.ai/inference/go/v1/usage` (`{ usage: { rolling, weekly, monthly } }`). Verify response shape and idle `rolling.resetsAt` behavior live, then add an opt-in Tier B OS-secret-store `opencode-go` slot (never reading `auth.json`).

### Multi-client quota visibility, probe resilience, and cross-family coverage (Issue `#111`)

- Harden `grok usage --json` timeout streaks (`crates/providers/src/grok_ultra.rs`) and concurrent OpenCode SQLite lock contention (`crates/providers/src/opencode_go.rs`, `spend.rs`) so periodic quota sweeps preserve stale snapshots cleanly and never stall active workers.
- Evaluate Amp allowance/credit visibility under `docs/PRODUCT.md` and `AGENTS.md` credential boundaries (Tier A/B/C feasibility without plaintext keys or cookie scraping).
- Evaluate surfacing a pure read-only cross-family review-deadlock / available-family-count signal in `pace status --format json|toon` so operators and orchestrators know when only one model family remains available (observation only; no auto-routing).

### Daily-driver ergonomics and agent output (Issue `#26`)

- Verify and keep macOS `pace.app` under 30 MB on a macOS release build (open until measured on native macOS).

### Hardware checks (Issue `#67`)

- Complete native macOS and Windows VM/hardware verification tracked in `#67` (Homebrew `--zap` smoke test, opaque macOS and Windows window chrome, and macOS quit-during-save for queued `menu_bar_rules`).

### Signing and distribution hygiene (Issues `#1` and `#22`)

- Configure Apple Developer ID signing and notarization so macOS installs do not require `xattr -cr` (`#1`).
- Configure Microsoft Azure Artifact Signing (formerly Trusted Signing) for Windows installers and publish a WinGet manifest (`#22`). Note that SmartScreen reputation builds separately via downloads and optional WDSI submission.
- Keep installer ownership aligned with each release artifact across Homebrew, Linux packages, and Windows installers.

## Later

### Layer 2 high-resolution history and guarded burn slope (Issue `#92`)

- Record optional `used_ppm: Option<u32>` on `AllowanceHistoryPoint` and compute Z3-verified (Theorem 13) Layer 2 recent burn slopes guarded by `min_dt`, `min_du`, and strict gap/reset breaks. Evaluate attaching `7d` history alongside the shortest window.

### Companion MV3 browser extension (Issue `#7`)

- Gate `apps/extension` on three verified contract prerequisites before starting implementation: account-scoped `web-telemetry` v2, explicit source precedence with partial-window downgrade guards, and `|ext|` allowance-history cleanup plus Native Messaging manifest revocation.
- Prove one browser and one provider pair first (Chrome/Chromium + Claude or ChatGPT) with minimal single-origin `host_permissions` and Firefox `data_collection_permissions` before generalizing.
- Keep isolated WebView sign-in expansion frozen while CLI and account-scoped observation contracts stabilize.

### Optional cross-machine continuity and declarative balance specs (Issue `#93`)

- Consider optional single-writer peer receipt files (`<host_id>.status.json`, `<host_id>.spend.ndjson`) only after event identity and cross-client deduplication rules are proven. Never sum overlapping reports as separate spend, tolerate sync conflict copies safely, and show stale age and actual gaps when a peer is offline without requiring a mandatory daemon, hosted service, or account.
- Evaluate declarative HTTPS GET JSON-pointer balance specs reusing the `pace-api-key` OS secret store and stdin-piped `curl --disable -K -` (zero plaintext keys in config files), optional Windows WSL non-secret telemetry discovery after `#67`, and optional stdio MCP only if real client demand warrants it beyond `--format toon` and `--fail-on` exit `3`.
