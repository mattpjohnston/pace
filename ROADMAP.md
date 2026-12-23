# Roadmap

`pace` focuses on one daily job. It shows which AI allowance needs attention, when that allowance resets, and the local evidence behind that judgment.

This roadmap carries no release dates. Items move forward once their checks pass.

## Round 1 (in progress on `feat/follow-the-warning`)

Round 1 links a warning to its exact provider, account scope, window, and retained observation across desktop, TUI, and CLI.

- Add optional `account_label` on `ProviderSnapshot` and provenance fields (`plan_label`, `account_label`, `source_health`, `observed_at_unix_secs`, `observation_id`) on `BottleneckSummary`.
- Guard local telemetry merging so attribution and sparkline samples do not cross distinct known accounts.
- Retain a bounded local observation ring at `<cache_dir>/pace/observations.json` (`32` entries, `0o600` on Unix) so copied references survive subsequent refreshes.
- Ship `pace inspect [OBSERVATION_ID] [--json]` and `pace doctor --json`, and lower the default log level to `error` unless `--verbose` or `PACE_LOG` is set.
- Jump from the popover header warning and tray event to the exact provider drawer and window while keeping the connected-only continuous list.
- Anchor TUI selection and `[w]` Inspector evidence across background refreshes.
- Bundle self-hosted Paper Mono (`apps/gui/public/fonts/paper.woff2` and `OFL.txt`) for quota and reset readings while keeping names, filters, and verdicts in native sans with fixed `376px` columns.

## Next

### Observation freshness and allowance history

- Separate `last_observation` from typed `last_attempt` refresh outcomes so timeouts keep the previous valid reading marked stale instead of replacing it with an empty error state.
- Bound ambient CLI reads with a cache-first fast path and keep `--fresh` for blocking live probes.
- Replace relative token sparklines with a bounded local timestamped allowance history ring that records reset boundaries and offline gaps.
- Simplify Settings by retiring ornamental `Motion & Shaders` and OS-style override preferences, keeping reading surfaces opaque, and adding a live scrubbable preview inside Appearance.
- Honor `NO_COLOR=1` in both the CLI and TUI.

### Allowance readings for other tools (Issue `#13`)

Let a tool such as OAP check an allowance before it chooses a subscription. Build on the observation freshness work above and keep the choice itself outside `pace`.

- Document `pace status --format json` as a versioned contract. Give each account and window its used share, reset time, observation age, and source.
- Distinguish a current reading, an older reading kept after a timeout, and no reading. Never let a caller mistake the last two for unused allowance.
- Do not choose a model, start work, or reserve allowance in `pace`.

### Token-first local usage and spend (Issue `#4`, pending on local `main`)

The uncommitted `#4` work remains paused in the separate local `main` checkout while Round 1 finishes. When work resumes on `#4`, narrow it to these rules.

- Put token counts first and keep API-equivalent dollar estimates secondary with explicit labels.
- Keep subscription allowances separate from estimated usage cost.
- Make the compact popover usage strip opt-in and off by default.
- Remove counterfactual cache-savings dollar figures from compact views.
- Fix duplicate `7d` CLI output and rename mislabeled `last_30d` fields.
- Keep durable daemon storage and cross-machine peer sync out of `#4`.

### Signing and distribution hygiene (Issue `#1`)

- Configure Apple Developer ID signing and notarization so macOS installs do not require `xattr -cr` (`#1`).
- Configure Microsoft Trusted Signing for Windows installers and publish a WinGet manifest alongside the existing `ubuntu-24.04` Linux release build target.
- Complete `packaging/homebrew/pace.rb` `zap` paths and keep installer ownership aligned with each release artifact.

## Later

### Capability-driven providers and browser sync (Issues `#2`, `#3`, `#7`)

- Move provider configuration and per-provider capabilities into a typed, account-scoped registry, and add `DailyBudget` pacing in `pace-core` (`#3`).
- Require explicit opt-in security review before adding custom command adapters.
- Track upstream OpenCode Go allowance telemetry (`#2`).
- Gate any companion MV3 browser extension (`#7`) on the account-scoped observation contract, clear source precedence, revocation controls, and one proven browser and provider pair before generalizing.
- Keep isolated WebView sign-in expansion frozen while CLI and account-scoped observation contracts stabilize.

### Optional cross-machine continuity

- Consider optional cross-machine allowance and usage continuity only after event identity and cross-client deduplication rules are proven.
- Never add overlapping reports from multiple tools or machines as separate spend.
- Show stale age and actual gaps when a peer is offline.
- Do not require a mandatory daemon, hosted service, or account to use `pace`.
