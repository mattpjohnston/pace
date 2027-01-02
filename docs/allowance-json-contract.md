# Allowance JSON contract

`pace status --format json` prints a `DashboardSnapshot` JSON object with `schema_version` equal to `2`. This reference documents the command modes, schema fields, freshness rules, three caller states, and scope boundary.

Source of truth files are `crates/core/src/domain.rs`, `crates/core/src/pacing.rs`, and `crates/providers/src/registry.rs`.

## Command modes

`pace` provides two JSON status paths that share the same `DashboardSnapshot` schema.

- `pace status --format json` (and all ambient `pace status` / non-TTY `pace` reads without `--fresh`) uses the cache-first ambient fast path (`probe_local_system_ambient` / `probe_local_system_ambient_with_refresh`):
  - **Warm cache (`<= 30` seconds):** When `~/.cache/pace/last-snapshot.json` was captured within `30` seconds and its schema, Claude OAuth, Claude statusline (`claude-statusline.json`), web-telemetry, `auth-index.json`, `budgets.json`, `plugins_fingerprint`, and active unauthorized-backoff checks pass, `pace` passes it through `advance_cached_snapshot` without spawning provider CLIs or triggering a background refresh. When `now_secs > eval_base` (where `eval_base` is `evaluated_at_unix_secs ?? captured_at_unix_secs`), `advance_cached_snapshot` advances cached window countdowns and pace verdicts to `now_secs` and sets `evaluated_at_unix_secs`. If called within the same UNIX second as capture (`now_secs <= eval_base`), `advance_cached_snapshot` returns the cached snapshot unchanged with `evaluated_at_unix_secs` omitted.
  - **Routine refresh hit (`31` seconds to `< 600` seconds):** When `last-snapshot.json` is older than `30` seconds, under `STALE_OBSERVATION_SECS` (`600` seconds), and passes schema, Claude OAuth, Claude statusline (`claude-statusline.json`), web-telemetry, `auth-index.json`, `budgets.json`, `plugins_fingerprint`, and active unauthorized-backoff validation, `pace` returns immediately via `advance_cached_snapshot`: it sets `evaluated_at_unix_secs` to `now_secs`, advances surviving window countdowns and pace verdicts, drops expired windows (never fabricating `0%` used; converting an all-expired active provider to `unconfigured` with `source_health: "detected_no_api"` and `last_attempt.kind: "stale"`, except when an expired local budget window sits alongside surviving provider `credit_balances`), keeps healthy readings unflagged unless a window expired or a failing `last_attempt` is already present (so 30s/60s statusbar polls stay monochrome), and triggers at most one deduplicated detached background refresh (`pace __refresh`) guarded by `~/.cache/pace/ambient-refresh.lock` with symlink/regular-file protection and a `30` second cooldown (disabled when `PACE_NO_BACKGROUND_REFRESH` is truthy).
  - **Aged cache hit (`>= 600` seconds and `<= 24` hours):** Using the same immediate `advance_cached_snapshot` path and background refresh trigger, any active observation aged at least `STALE_OBSERVATION_SECS` (`600` seconds) is demoted from `"live_local"`, `"live_api"`, `"web_session"`, or `"browser_extension"` to `"snapshot_cache"` and receives `last_attempt.kind: "stale"` (preserving any existing failing `last_attempt`), with observation age caps enforced (`> 24` hours for web telemetry, `> 7` days for cached/local telemetry). Aged active providers therefore fall into Caller State 2 rather than State 1.
  - **True cold miss (absent, corrupt, `> 24` hours, or failed validation):** `pace` runs a bounded parallel live probe (`force_live: false`) and writes `last-snapshot.json` atomically.
- `pace status --format json --fresh` forces a blocking live probe (`probe_local_system_fresh()`). It bypasses the ambient cache fast path and per-provider fresh caches, while still reading any valid `last-snapshot.json` up to `600` seconds old as `previous`. It probes all 11 registered built-in adapters (6 core, 3 optional zero-secret Tier A local adapters, and 2 optional opt-in Tier B balance adapters; `kimi` upgrades to Moonshot API when configured in `auth-index.json`) plus any enabled Tier C custom plugins in parallel, applies `preserve_recent_live_on_timeout`, writes `last-snapshot.json` atomically, and prints the snapshot.

## Scope boundary

`pace` reports allowances only. Model choice, routing, work dispatch, and allowance reservations live outside `pace`.

## Top-level `DashboardSnapshot` fields

Fields marked "omitted when absent" use `#[serde(default, skip_serializing_if = "Option::is_none")]` and do not appear as JSON keys when `None`. Fields marked "nullable" always appear in JSON with a value or `null`.

| Field | Type | Presence | Description |
| --- | --- | --- | --- |
| `schema_version` | integer (`u32`) | required | Contract version. Current value is `2` (`SNAPSHOT_SCHEMA_VERSION`). |
| `captured_at_unix_secs` | integer (`u64`) | required | UNIX timestamp in seconds when the snapshot was captured. |
| `evaluated_at_unix_secs` | integer (`u64`) | omitted when absent | UNIX timestamp in seconds when cached window countdowns and pace verdicts were evaluated. Defaults to `captured_at_unix_secs` when omitted. |
| `active_count` | integer (`u8`) | required | Count of provider account entries in `providers[]` whose `state.status` is `"active"`. |
| `degraded_count` | integer (`u8`) | required | Count of provider account entries in `providers[]` whose `state.status` is `"degraded"`. |
| `total_providers` | integer (`u8`) | required | Total provider account entries in `providers[]`. Equals `6` for single-account setups with no optional providers detected or configured, and exceeds `6` when optional built-in providers, enabled Tier C custom plugins, `custom:plugins`/`custom:budgets` config diagnostics, or read-only sibling accounts are present. |
| `bottleneck` | `BottleneckSummary` or `null` | nullable | Single highest-pressure eligible active percentage quota window across `providers[]`, or `null` when no eligible active quota window exists (including balance-only accounts or when every non-`account_active: false` provider entry is degraded/unconfigured). Inactive read-only siblings (`account_active: false`) are excluded whenever any provider entry has `account_active` unset or `true`. Eligible windows are ranked lexicographically by `WindowUrgencyKey`: severity tier (`exhausted` > `burning_hot` > active `on_pace`/`early_burst` > active `unknown` > idle `0%`), hard provider limits over `is_local_budget` caps, fresh over `snapshot_cache` or aged (`>= 600s`) observations, then primary metric (longest remaining lockout for `exhausted` with unreset `balance` at `0`, longest projected lockout `resets - eta` then smaller ETA for timed `burning_hot` with unprojected `elapsed == 0` bursts at `0`, highest `used_ppm` then smallest headroom for active `on_pace`/`early_burst`, highest `used_ppm` for active `unknown`). |
| `providers` | array of `ProviderSnapshot` | required | Ordered provider account entries in canonical provider order. Within a multi-account provider, entries are keyed uniquely by `(id, account_label)`. |

### `BottleneckSummary` fields

When `bottleneck` is non-null, it carries these fields.

| Field | Type | Presence | Description |
| --- | --- | --- | --- |
| `provider_id` | `ProviderId` string | required | Limiting provider identifier. |
| `provider_short` | string | required | Compact provider label (for example `"Claude"`). |
| `pool_label` | string or `null` | nullable | Sub-pool label when applicable (for example `"Gemini"`, `"Claude & GPT"`). |
| `window_kind` | `WindowKind` string | required | Limiting window cadence. |
| `used_percent` | integer (`u8`) | required | Rounded consumed percentage in `0..=100` (values below `1.0` cap at `99`). |
| `resets_in_secs` | integer (`u64`) or `null` | nullable | Remaining seconds until window reset when known. |
| `pace` | `PaceStatus` object | required | Pacing verdict for the limiting window. |
| `plan_label` | string | omitted when absent | Active subscription or plan label. |
| `account_label` | string | omitted when absent | Non-secret account or workspace scope label when known. |
| `source_health` | `SourceHealth` string | omitted when absent | Telemetry source health of the limiting window (for example `"live_local"` for an attached local budget window on a `"live_api"` provider). |
| `observed_at_unix_secs` | integer (`u64`) | omitted when absent | Observation timestamp of the limiting window when known. |
| `observation_id` | string | omitted when absent | Deterministic opaque local reference (`obs-<12 hex>`) free of secrets, paths, and emails. |
| `resets_at_unix_secs` | integer (`u64`) | omitted when absent | Immutable UNIX timestamp when the limiting window resets when known. |
| `used_ppm` | integer (`u32`) | omitted when absent | Exact consumed quota in parts per million (`0..=1_000_000`). |
| `window_secs` | integer (`u64`) | omitted when absent | Total duration of the limiting window in seconds. |

## `providers[]` (`ProviderSnapshot`) fields

Each element of `providers` describes one provider account entry, keyed uniquely by `(id, account_label)`. Single-account providers omit `account_active`. Multi-account providers place the active local account (`account_active: true`) alongside read-only cached siblings (`account_active: false`) in canonical provider order. When configured Tier B API-key slots (`auth-index.json`) exist alongside distinct `usage.json` siblings, one configured slot (preferring the first `active` configured slot) receives `account_active: true` and all other configured slots and `usage.json` siblings receive `account_active: false`; a named configured slot is never replaced by a cached sibling.

| Field | Type | Presence | Description |
| --- | --- | --- | --- |
| `id` | `ProviderId` string | required | Built-in or custom provider identifier (`custom:<slug>` for custom plugins, including `custom:plugins` when `providers.toml` fails validation and `custom:budgets` when `budgets.json` fails validation or has unmatched account-scoped budget rules). |
| `display_name` | string | required | Human-readable provider name (configured `display_name` for enabled custom plugins, or `<slug>` fallback). |
| `short_code` | string | required | Compact name used in status bars (for example `"Claude"`, `"Gemini"`, `"Codex"`, `"OpenCode"`, `"Grok"`, `"Copilot"`, `"OpenRouter"`, `"Kimi"`, `"DeepSeek"`, `"Cursor"`, `"Aider"`, or configured custom `short_code` / `<slug>`). |
| `account_label` | string | omitted when absent | Non-secret account or workspace scope label when known. |
| `account_active` | boolean | omitted when absent | Whether this entry is the active local account (`true`) or a read-only sibling (`false`) in a multi-account fleet. Omitted for single-account providers. |
| `source_health` | `SourceHealth` string | required | Underlying data source reliability. |
| `detected_path` | string or `null` | nullable | Local configuration directory detected on disk. Never points to secret files. |
| `state` | `ProviderState` object | required | Operational state tagged by `status`. |
| `last_attempt` | `RefreshAttempt` object | omitted when absent | Outcome metadata for the most recent refresh attempt when recorded. |
| `reset_tokens` | `ResetTokensSummary` object | omitted when absent | Non-secret summary of redeemable quota-reset tokens when `available_count >= 1`. |
| `quota_model` | `QuotaModel` string | omitted when absent | Optional billing or allowance model: `"subscription_window"`, `"credit_balance"`, or `"local_session_only"`. |
| `credit_balances` | array of `CreditBalanceEntry` | omitted when empty | Optional provider-reported monetary credit balance observations (`currency`, optional `remaining` omitted when absent, optional `cash_balance`, `voucher_balance`, `note`, `observed_at_unix_secs`), kept independent of percentage windows and local spend budgets. |

### `QuotaModel` values

- `"subscription_window"` means rolling or calendar subscription quota windows (such as `rolling_5h`, `weekly_7d`, or unbudgeted `monthly`).
- `"credit_balance"` means monetary spend, uncapped provider credit balances, verified-key observations, or spend compared against a budget cap (including providers promoted from local `budgets.json` rules or where every active window carries `budget_usd`).
- `"local_session_only"` means local session activity only without an upstream quota meter.

### `ProviderId` values

`ProviderId` serializes to its canonical `wire_id()` string so all six core `schema_version: 2` identifiers remain unchanged. Three core identifiers contain extra underscores compared with CLI slugs. Display names are tier-neutral across all plans.

The default `ProviderRegistry::default_builtin()` sweep registers 11 adapters: the 6 always-present core adapters below (`always_present: true`, `supports_local_budget: true`), 3 optional zero-secret Tier A local adapters (`kimi`, `cursor`, `aider`; `always_present: false`, `supports_local_budget: true`), and 2 optional opt-in Tier B balance adapters (`openrouter`, `deepseek`; `always_present: false`, `supports_multi_account: true`). When `auth-index.json` contains a region-scoped `kimi` slot (`key_scope == "region"`), the `kimi` adapter queries the Moonshot balance API (`.ai` USD or `.cn` CNY) while preserving local `~/.kimi` path detection; legacy pre-migration unscoped `kimi` entries (`key_scope` absent) fail closed with a reconfiguration hint and perform no network request until reconfigured via `pace auth set kimi`. When no `kimi` slot is configured, it uses zero-secret local Kimi CLI detection and spend logs. Arbitrary validated custom IDs are part of the `ProviderId` wire contract (`always_present: false`, `supports_web_connector: false`, `supports_multi_account: true`). Optional built-in entries are omitted while `state.status == "unconfigured"` unless a local install or configured key is detected (`source_health == "detected_no_api"`, non-null `detected_path`, and `last_attempt` omitted), keeping an empty home at `total_providers == 6`; enabled custom plugins reporting `source_health: "detected_no_api"` (and `custom:plugins` config diagnostics) are retained.

Note on `kimi`: the static descriptor default `quota_model` is `"credit_balance"`, while a locally detected Kimi CLI install without `usage.json` or a local budget emits `source_health: "detected_no_api"` with `quota_model: "local_session_only"` until promoted to `"credit_balance"` by a budget or balance source.

Zero-secret Tier A local spend inputs (all symlink-safe regular-file reads; undated records are excluded from 5-minute burn rates and withhold local budget promotion):

- **Kimi (`wire.jsonl`)**: scans `~/.kimi/sessions` and `~/.kimi-code/sessions` (`<hash>/<session-id>/agents/main/wire.jsonl` and `<hash>/<session-id>/wire.jsonl`) via `visit_lines_matching` solely to match `StatusUpdate` records (`timestamp`, `message_id`, `model`, `token_usage: { input_other, output, input_cache_read, input_cache_creation }`), deduplicating by `(session_id, message_id)` across files and retained cache entries. Reads only `work_dir`/`cwd` basename and `model` from bounded (`<= 64 KiB`) sibling `state.json` and `metadata.json`. Never extracts, retains, or logs prompt/turn text, and never reads `config.toml` or auth files.
- **Aider (`analytics.jsonl`)**: reads `~/.aider/analytics.jsonl` (canonical, preferred) or `~/.config/aider/analytics.jsonl` for `event == "message_send"` (`time`, `properties: { main_model, prompt_tokens, completion_tokens, cost? }`). Never reads `.aider.conf.yml` or `.env`.
- **Cursor (optional JSONL export)**: reads `~/.cache/pace/cursor-usage.jsonl` (canonical, preferred) or `~/.cursor-usage-tracker/logs/usage-tokens.jsonl` for `{ timestamp, model, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd? }`. Never reads `storage.json` or Cursor's credential-bearing local database.

For built-in identifiers, `ProviderId::from_cli_slug_or_alias` (used by deserialization and CLI provider arguments) trims surrounding whitespace and matches ASCII case-insensitively across wire IDs, CLI slugs, and neutral aliases. For custom identifiers, `raw` must start with the exact lowercase `"custom:"` prefix with no leading or trailing whitespace, and `<slug>` must strictly match ASCII `[a-z0-9][a-z0-9_-]{1,31}` (2 to 32 bytes, no leading `-` or `_`, no uppercase, whitespace, or path characters).

#### Core built-in providers (`always_present: true`)

| JSON `id` | CLI slug | Neutral aliases | `display_name` | `short_code` |
| --- | --- | --- | --- | --- |
| `"claude_pro"` | `claude-pro` | `claude`, `claude-pro` | `"Claude"` | `"Claude"` |
| `"google_ultra"` | `google-ultra` | `google`, `gemini`, `google-ultra` | `"Google AI"` | `"Gemini"` |
| `"chat_gpt_plus"` | `chatgpt-plus` | `chatgpt`, `codex`, `chatgpt-plus`, `chatgpt_plus` | `"ChatGPT"` | `"Codex"` |
| `"open_code_go"` | `opencode-go` | `opencode`, `opencode-go`, `opencode_go` | `"OpenCode"` | `"OpenCode"` |
| `"grok_ultra"` | `grok-ultra` | `grok`, `grok-ultra` | `"Grok"` | `"Grok"` |
| `"git_hub_copilot"` | `github-copilot` | `copilot`, `github-copilot`, `github_copilot` | `"GitHub Copilot"` | `"Copilot"` |

#### Optional built-in and custom providers (`always_present: false`)

| JSON `id` | CLI slug | Neutral aliases | `display_name` | `short_code` | Default `quota_model` |
| --- | --- | --- | --- | --- | --- |
| `"openrouter"` | `openrouter` | `openrouter`, `open-router` | `"OpenRouter"` | `"OpenRouter"` | `"credit_balance"` |
| `"kimi"` | `kimi` | `kimi`, `kimi-code`, `moonshot` | `"Kimi"` | `"Kimi"` | `"credit_balance"` |
| `"deepseek"` | `deepseek` | `deepseek`, `deep-seek` | `"DeepSeek"` | `"DeepSeek"` | `"credit_balance"` |
| `"cursor"` | `cursor` | `cursor` | `"Cursor"` | `"Cursor"` | `"local_session_only"` |
| `"aider"` | `aider` | `aider` | `"Aider"` | `"Aider"` | `"local_session_only"` |
| `"custom:<slug>"` | `custom:<slug>` | exact match only (no aliases, no trimming, lowercase only) | `"<slug>"` | `"<slug>"` | `"credit_balance"` |

See [docs/custom-providers.md](custom-providers.md) for the opt-in Tier C `providers.toml` configuration, Unix permission and symlink security model, `pace_provider_v1` plugin output schema, and `pace providers <list|test>` commands. Enabled custom plugins returning `"status": "detected_no_api"` (with `source_health: "detected_no_api"`) or failing validation/execution remain visible in `providers[]`; `providers.toml` load/permission errors surface as a sanitized degraded `custom:plugins` entry.

### `SourceHealth` values

- `"live_local"` means parsed directly from a live provider CLI, status-line hook, or session telemetry.
- `"live_api"` means fetched directly from an opt-in read-only provider HTTPS balance API (OpenRouter, Moonshot/Kimi, or DeepSeek) using an OS secret-store key.
- `"web_session"` means captured from `pace`'s isolated in-app web session telemetry sink.
- `"browser_extension"` means captured from the optional companion browser extension sink.
- `"snapshot_cache"` means loaded from a non-secret local cache file or retained across a transient timeout.
- `"detected_no_api"` means a local install or configuration directory exists, but no live quota snapshot is available yet.
- `"missing"` means no provider directory or CLI was detected locally.
- `"parse_error"` means local files or a CLI probe failed, timed out without a retained reading, or returned malformed output.

### `ProviderState` variants

`state` is a tagged object keyed on `status`.

- `status == "active"` includes `plan_label` (non-empty string), `windows` (array of `QuotaWindow`, which may be empty for connected uncapped monetary-balance or verified-key accounts reporting `credit_balances`), `sparkline` (array of integers in `0..=100`), optional `allowance_history` (array of `AllowanceHistoryPoint`, omitted when empty), and `top_attribution` (`AttributionSummary` with `top_project`, `top_model`, and nullable `cache_hit_ratio`, or `null`).
- `status == "unconfigured"` includes `hint` (short non-empty setup hint). No `windows` field exists.
- `status == "degraded"` includes `reason` (sanitized non-empty explanation free of secrets). No `windows` field exists.

### `AllowanceHistoryPoint` fields (`state.allowance_history[]`)

When present on an active provider (`status == "active"`), `allowance_history` carries the provider's bounded local timestamped allowance history ring persisted at `~/.cache/pace/allowance-history.json`, scoped by `(id, account_label, source_class, window_kind, normalized window_secs, pool_label, budget_tenth_cents)`, where `monthly` and `balance` windows normalize their duration key to 30 days (`2_592_000` seconds) so rings stay continuous across 28-, 29-, 30-, and 31-day calendar months (while `balance` never computes elapsed time), `budget_tenth_cents` isolates distinct budget caps or key limits (`budget_usd` quantized to `$0.0001`), and other non-monthly durations remain distinct. Attached local budget windows (`is_local_budget: true`) always record under `"local"`, while Tier B balance grace snapshots (`source_health == "snapshot_cache"` with `credit_balances`, or a `deepseek` exhausted `credit_balance` `Balance` window with `last_attempt.kind` in `transient_error` / `rate_limited`) stay in `"api"`. Each active window records into its own ring, and snapshots attach the ring matching the provider's shortest active quota window so different windows, pools, and unlabelled local/web sources never mix. Disconnecting a web connector removes its persisted web allowance history entries alongside web telemetry. Empty rings are omitted on the wire for `schema_version: 2` compatibility. Points are ordered oldest-first with strictly increasing `observed_at_unix_secs` and capped at `96` points per scope.

| Field | Type | Presence | Description |
| --- | --- | --- | --- |
| `observed_at_unix_secs` | integer (`u64`) | required | UNIX timestamp in seconds when the allowance reading was observed. |
| `used_percent` | integer (`u8`) | required | Rounded consumed quota percentage in `0..=100`. |
| `window_kind` | `WindowKind` string | omitted when absent | Window cadence tracked by this reading when known. |
| `reset_boundary` | boolean | required (defaults to `false`) | `true` when the tracked window reset between the previous sample and this sample (`resets_at_unix_secs` passed except on an idle `0%` to `0%` transition, `resets_at_unix_secs` advanced past `60s` jitter when the previous reading was `> 0%`, or `used_percent` dropped by `>= 15` percentage points on the same window). |
| `offline_gap` | boolean | required (defaults to `false`) | `true` when consecutive observations were separated by an unobserved offline gap (`> 1800` seconds / 30 minutes). |

### `RefreshAttempt` fields (`last_attempt`)

When present, `last_attempt` separates the latest refresh attempt outcome from any retained `state`.

| Field | Type | Presence | Description |
| --- | --- | --- | --- |
| `kind` | `RefreshAttemptKind` string | required | One of `"ok"`, `"auth_expired"`, `"needs_attention"`, `"keychain_denied"`, `"rate_limited"`, `"transient_error"`, `"stale"`, `"disconnect_incomplete"`. |
| `attempted_at_unix_secs` | integer (`u64`) | required | UNIX timestamp in seconds when the attempt occurred. |
| `detail` | string | omitted when absent | Sanitized secret-free explanation. |
| `retry_after_unix_secs` | integer (`u64`) | omitted when absent | UNIX timestamp in seconds when retry backoff lifts. |

### `ResetTokensSummary` fields (`reset_tokens`)

When present, `reset_tokens` reports redeemable usage-limit reset tokens on the provider account.

| Field | Type | Presence | Description |
| --- | --- | --- | --- |
| `available_count` | integer (`u16`) | required | Active, non-expired token count (`>= 1`). |
| `usable_now` | boolean | required | Whether at least one token can be redeemed immediately. |
| `requires_limit` | boolean | required | Whether redemption requires reaching a quota limit first. |
| `earliest_expires_at_unix_secs` | integer (`u64`) | omitted when absent | Earliest expiration UNIX timestamp among active tokens. |
| `scope_label` | string | omitted when absent | Concise scope or grant label (for example `"5h & 7d"`). |
| `redeem_hint` | string | omitted when absent | Secret-free instruction describing where to redeem the token. |

## `QuotaWindow` fields

Each item in `state.windows` represents one quota meter.

| Field | Type | Presence | Description |
| --- | --- | --- | --- |
| `kind` | `WindowKind` string | required | One of `"rolling_5h"`, `"weekly_7d"`, `"monthly"`, `"daily_api"`, `"balance"` (`"balance"` renders `"Balance"`, never `"30d"`, and `make_quota_window` / `advance_window_clock` always keep `elapsed` at `null` and `resets_in_secs` at `null` while still dropping expired `resets_at_unix_secs`). |
| `pool_label` | string or `null` | nullable | Optional sub-pool label (for example `"Gemini"`, `"Claude & GPT"`, `"Premium"`). |
| `used` | number (`f64`) | required | Fraction of quota consumed in `0.0..=1.0`, quantized internally to integer parts per million (`0..=1_000_000`). |
| `elapsed` | number (`f64`) or `null` | nullable | Fraction of window time elapsed in `0.0..=1.0` when reset timing is known, or `null` when unknown. |
| `window_secs` | integer (`u64`) | required | Strictly positive window duration in seconds (`18000` for `rolling_5h`, `604800` for `weekly_7d`, `86400` for `daily_api`, `2592000` for `monthly`, or a provider-supplied duration). |
| `resets_in_secs` | integer (`u64`) or `null` | nullable | Remaining seconds until reset when known. |
| `resets_at_unix_secs` | integer (`u64`) | omitted when absent | Immutable UNIX timestamp in seconds when this window resets when known. |
| `observed_at_unix_secs` | integer (`u64`) or `null` | nullable | UNIX timestamp in seconds when this window sample was observed. |
| `pace` | `PaceStatus` object | required | Actionable pacing verdict tagged by `kind`. |
| `cost_usd` | number (`f64`) or `null` | nullable | Optional estimated spend in USD for this window, quantized to `$0.0001`. |
| `budget_usd` | number (`f64`) or `null` | nullable | Optional USD budget cap for pooled plans, quantized to `$0.0001`. |
| `is_local_budget` | boolean | omitted when `false` | `true` solely when Pace synthesized this window from a local `budgets.json` rule rather than provider, web, or imported telemetry. |

### `PaceStatus` variants

`pace` is a tagged object keyed on `kind`.

- `kind == "on_pace"` includes `headroom` (number in `0.0..=1.0` equal to `elapsed - used`).
- `kind == "early_burst"` has no extra fields. `pace` returns `"early_burst"` when `used > elapsed` and `used < 0.5` during the fixed warm-up window (`15m` for `5h`/`Day`, `6h` for `7d`, `24h` for `>= 28d`, or `window_secs / 20` for shorter windows), including `elapsed == 0`.
- `kind == "burning_hot"` includes `overrun_ratio` (number in `(1.0, 99.99]`) and `projected_exhaustion_secs` (integer seconds until 100% exhaustion at the current rate) when `elapsed > 0`; both fields are omitted when `elapsed == 0` and `used >= 0.5` (and consumers must reject mixed payloads where only one field is present).
- `kind == "exhausted"` has no extra fields. `pace` returns `"exhausted"` when `used` reaches `1.0`, even when `elapsed` is `null`.
- `kind == "unknown"` has no extra fields. `pace` returns `"unknown"` when reset timing is unavailable and `used < 1.0`.

Compatibility note: `"early_burst"` and optional `BurningHot` projection fields (`overrun_ratio`, `projected_exhaustion_secs` omitted at `elapsed == 0`) are additive refinements within `schema_version: 2`. Legacy snapshots that include both `BurningHot` fields remain valid; consumers should accept unknown future `pace.kind` values gracefully and reject mixed `BurningHot` payloads with only one projection field.

## Observation age formula and freshness thresholds

Compute the reference time and observation age for any `QuotaWindow` with these formulas from `crates/core/src/pacing.rs`.

```text
ref_now = evaluated_at_unix_secs ?? captured_at_unix_secs
age_secs = max(0, ref_now - (window.observed_at_unix_secs ?? captured_at_unix_secs))
```

For an active provider with multiple windows or `credit_balances`, `provider_freshness_tag` computes provider age from the oldest (`min`) non-null `observed_at_unix_secs` across both `state.windows` and `credit_balances`, falling back to `captured_at_unix_secs`.

Two 600 second constants govern freshness and timeout retention in the codebase.

- `STALE_OBSERVATION_SECS = 600` (`crates/core/src/pacing.rs` and `apps/gui/src/lib/format.ts`). `provider_freshness_tag` evaluates in three steps. First, any failing `last_attempt` (`kind != "ok"`) takes precedence over `"stale"` and returns that failure slug. Second, any active provider with `source_health == "snapshot_cache"` is classified as `"stale"` regardless of age. Third, any other active provider whose oldest non-null `observed_at_unix_secs` across `state.windows` and `credit_balances` has `age_secs >= 600` is classified as `"stale"`.
- `RECENT_LIVE_GRACE_SECS = 600` (`crates/providers/src/registry.rs`). `preserve_recent_live_on_timeout` runs on `--fresh` and routine/background live refreshes (`probe_local_system_cached(0)`, both of which still read any valid `last-snapshot.json` up to `600` seconds old for `previous`). For multi-account providers, timeout retention matches prior entries strictly by `(id, account_label)`. Only when the fresh timed-out entry is unlabeled does it fall back to a unique non-read-only prior entry (`account_active != false`) whose `account_label` is not claimed by any fresh sibling. When a provider times out during a live probe and a matching prior active reading from `"live_local"`, `"live_api"`, or `"snapshot_cache"` is at most `600` seconds old, `advance_window_clock` retains windows whose reset time is still in the future as well as windows with unknown reset timing (`resets_at_unix_secs` omitted, `resets_in_secs == null`, and `elapsed == null`), while dropping windows whose known reset timestamp has passed. Each retained provider keeps its original `observed_at_unix_secs`, advances `resets_in_secs`, `elapsed`, and `pace` to the probe timestamp for windows with known reset timing, demotes `source_health` to `"snapshot_cache"`, and records `last_attempt.kind == "transient_error"`. Past `600` seconds, or once every retained window drops because its known reset timestamp passed, the provider degrades with zero windows. Separately, Tier B API balance adapters maintain a per-slot `1_800`-second grace cache (`TIER_B_GRACE_TTL_SECS`) rechecked against the post-HTTP clock for transient/rate-limit errors (never for `401`/`403` unauthorized responses).

## Three caller states

Callers reading `providers[]` must partition every entry into three mutually exclusive states aligned with `provider_freshness_tag` before acting on quota numbers.

| State | JSON conditions | Caller interpretation |
| --- | --- | --- |
| 1. Current reading | `state.status == "active"`, `source_health` is `"live_local"`, `"live_api"`, `"web_session"`, or `"browser_extension"` (never `"snapshot_cache"`), `age_secs < 600` using the oldest (`min`) non-null `observed_at_unix_secs` across `state.windows` and `credit_balances` (falling back to `captured_at_unix_secs`), and `last_attempt` is omitted or has `kind == "ok"`. Matches `provider_freshness_tag == None`. | Use `state.windows` and `credit_balances` directly as current allowance data (balance-only active accounts may have an empty `windows` array; unexpired fresh Tier B balance cache hits stay `"live_api"`). |
| 2. Retained, older, or degraded-attempt active reading | `state.status == "active"`, and at least one of these holds. First, `source_health == "snapshot_cache"` regardless of age (including timeout retention with `last_attempt.kind == "transient_error"` within the `600` second grace window, where original `observed_at_unix_secs` is kept and `resets_in_secs`, `elapsed`, and `pace` advance to the probe time). Second, `age_secs >= 600` on the oldest window or `credit_balances` observation even when `last_attempt` is omitted or has `kind == "ok"`. Third, `last_attempt` is present with any failing `kind` (`"transient_error"`, `"rate_limited"`, `"auth_expired"`, `"keychain_denied"`, `"needs_attention"`, `"stale"`, or `"disconnect_incomplete"`), which takes precedence over `"stale"` in `provider_freshness_tag`. | Never treat `used` or `credit_balances` as a fresh live reading. Treat it as an older or lower-confidence reading anchored at `observed_at_unix_secs`, inspect `source_health` and `age_secs`, and surface `last_attempt.kind` and `last_attempt.detail` in diagnostics when present. |
| 3. No reading | `state.status == "degraded"` or `state.status == "unconfigured"`. No `windows` field is present. | Allowance is unknown. Callers must never treat missing windows as `0%` used. |

## Example payload excerpt

This truncated `DashboardSnapshot` shows all three states side by side.

```json
{
	"schema_version": 2,
	"captured_at_unix_secs": 1765000180,
	"active_count": 2,
	"degraded_count": 1,
	"total_providers": 6,
	"bottleneck": {
		"provider_id": "claude_pro",
		"provider_short": "Claude",
		"pool_label": null,
		"window_kind": "rolling_5h",
		"used_percent": 42,
		"resets_in_secs": 10620,
		"pace": {
			"kind": "burning_hot",
			"overrun_ratio": 1.0244,
			"projected_exhaustion_secs": 10191
		},
		"plan_label": "Claude Pro",
		"source_health": "live_local",
		"observed_at_unix_secs": 1765000180,
		"observation_id": "obs-0123456789ab",
		"resets_at_unix_secs": 1765010800,
		"used_ppm": 420000,
		"window_secs": 18000
	},
	"providers": [
		{
			"id": "claude_pro",
			"display_name": "Claude",
			"short_code": "Claude",
			"source_health": "live_local",
			"detected_path": "/home/user/.claude",
			"state": {
				"status": "active",
				"plan_label": "Claude Pro",
				"windows": [
					{
						"kind": "rolling_5h",
						"pool_label": null,
						"used": 0.42,
						"elapsed": 0.41,
						"window_secs": 18000,
						"resets_in_secs": 10620,
						"pace": {
							"kind": "burning_hot",
							"overrun_ratio": 1.0244,
							"projected_exhaustion_secs": 10191
						},
						"observed_at_unix_secs": 1765000180,
						"cost_usd": null,
						"budget_usd": null,
						"resets_at_unix_secs": 1765010800
					}
				],
				"sparkline": [],
				"top_attribution": null
			}
		},
		{
			"id": "google_ultra",
			"display_name": "Google AI",
			"short_code": "Gemini",
			"source_health": "snapshot_cache",
			"detected_path": "/home/user/.gemini",
			"state": {
				"status": "active",
				"plan_label": "Google AI Ultra",
				"windows": [
					{
						"kind": "rolling_5h",
						"pool_label": "Gemini",
						"used": 0.26,
						"elapsed": 0.61,
						"window_secs": 18000,
						"resets_in_secs": 7020,
						"pace": {
							"kind": "on_pace",
							"headroom": 0.35
						},
						"observed_at_unix_secs": 1765000000,
						"cost_usd": null,
						"budget_usd": null,
						"resets_at_unix_secs": 1765007200
					}
				],
				"sparkline": [],
				"top_attribution": null
			},
			"last_attempt": {
				"kind": "transient_error",
				"attempted_at_unix_secs": 1765000180,
				"detail": "command `agy` timed out after 10000ms"
			}
		},
		{
			"id": "grok_ultra",
			"display_name": "Grok",
			"short_code": "Grok",
			"source_health": "parse_error",
			"detected_path": "/home/user/.grok",
			"state": {
				"status": "degraded",
				"reason": "command `grok` timed out after 15000ms"
			},
			"last_attempt": {
				"kind": "transient_error",
				"attempted_at_unix_secs": 1765000180,
				"detail": "command `grok` timed out after 15000ms"
			}
		}
	]
}
```

## Preflight exit codes

By default, `pace status` exits `0` whenever rendering succeeds. Callers that want scriptable preflight gating without parsing JSON or TOON bodies can pass opt-in flags:

- `--fail-on <exhausted|hot|degraded|stale>` (repeatable or comma-separated)
- `--max-used-pct <1..=100>` (inclusive rounded percentage threshold)

| Exit code | Meaning |
| --- | --- |
| `0` | Success (no preflight flag passed, or no configured gate tripped). |
| `1` | Runtime or serialization error (for example, JSON rendering failed). |
| `2` | CLI usage or validation error (for example, unknown `--fail-on` value, empty value, or `--max-used-pct` outside `1..=100`). |
| `3` | An opt-in preflight gate tripped. Formatted stdout is still emitted intact, and stderr stays empty by default unless diagnostics are enabled via `--verbose` or `PACE_LOG`. |

Condition semantics (combined with OR logic and evaluated in deterministic severity order):

- `exhausted`: trips if any eligible active quota window has `pace.kind == "exhausted"`.
- `hot`: trips if any eligible active quota window has `pace.kind == "burning_hot"` or `"exhausted"`. Never trips on `"early_burst"`, `"on_pace"`, or `"unknown"`.
- `degraded`: trips if any provider has `state.status == "degraded"` (`degraded_count > 0`).
- `stale`: trips if any non-degraded provider is flagged by `summarize_snapshot_freshness` (active Caller State 2 readings with `source_health == "snapshot_cache"`, aged `>= 600` seconds, or a failing `last_attempt`, as well as `unconfigured` providers with a failing `last_attempt`).
- `--max-used-pct <N>`: trips if any eligible active quota window has rounded `percent_rounded() >= N` (`99.6%` rounds to `99` and only `100%` reaches `100`, matching displayed readings).
- Damaged `budgets.json` (`custom:budgets` degraded) or unmatched account-scoped budget rules fail closed with exit code `3` whenever any preflight gate (`--fail-on` or `--max-used-pct`) is enabled.

For multi-account providers, pace and `--max-used-pct` checks skip read-only sibling accounts (`account_active == false`) whenever an active or single-account entry exists, matching bottleneck selection. If `providers` is empty, those checks fall back to `bottleneck`.

Scope reminder: `pace` reports allowances and exits only. It never switches models, proxies traffic, or throttles requests.

## Compact TOON contract

Token-Oriented Object Notation (`TOON`) provides compact structured output for CLI and agent consumers without repeating JSON keys across tabular rows. Both `pace status --format toon` and `pace spend --format toon` (or `pace usage --format toon`) quote only ambiguous or special strings (empty strings, leading `-` or `#`, surrounding whitespace, numeric or boolean/`null` lookalikes, and strings containing `,`, `:`, `"`, `\`, `[`, `]`, `{`, `}`, or control characters). Numeric USD values emit canonical integers or non-trailing-zero decimals (`10`, `4.2`, `0.0025`, `0`) with no scientific notation.

### `pace status --format toon`

Emits top-level scalars (`schema_version`, `captured_at`, optional `evaluated_at`, `active`, `degraded`, `total`), `bottleneck` (`null` or an indented object with `provider`, `pool`, `window`, `used_pct`, `resets_in`, `pace`, `health`, `obs_id`, `account`, and `observed_at`), and tabular sections:

- `providers[N]{id,status,health,plan,account,account_active,attempt,resets_avail,note,quota_model}`
- `windows[N]{provider,account,kind,pool,window_secs,used_pct,resets_in,resets_at,pace,observed_at,cost_usd,budget_usd,is_local_budget}`
- `credit_balances[N]{provider,account,currency,remaining,note,observed_at}` (omitted when no active credit balances exist)

To keep payloads small, status TOON projects out non-decision display fields (`display_name`, `short_code`, `detected_path`, `sparkline`, `allowance_history`, and `top_attribution`).

### `pace spend --format toon`

`pace spend` and its `pace usage` alias accept `--format <text|json|toon>` (default `text`). Passing `--json` is shorthand for `--format json`. Combining `--json` with `--format <any>` fails with exit code `2` and empty stdout. `--format json` emits the full `SpendSnapshot`, while `--format toon` emits a compact projection containing all breakdown groups regardless of `--by`.

Spend TOON emits top-level scalars (`schema_version`, `captured_at`, `today_date`, `window_days`, `has_unpriced_models`, `has_partial_coverage`, `has_estimated_daily`, `recent_tokens_per_min`, `pricing_note`) followed by tabular sections:

- `totals[3]{horizon,tokens,cost_usd,cache_savings_usd,cache_hit_pct,input,output,cache_read,cache_write,reasoning}` (`today`, `last_7d`, `period`)
- `daily[N]{date,tokens,cost_usd,input,output,cache_read,cache_write,reasoning,has_unpriced,has_estimated}`
- `by_provider[N]{provider,today_tokens,today_cost_usd,period_tokens,period_cost_usd,cache_savings_usd,cache_hit_pct,top_model,top_project,has_unpriced,today_has_unpriced,has_partial}`
- `by_model[N]{provider,model,tokens,cost_usd,cache_hit_pct,priced,has_unpriced}`
- `by_project[N]{project,tokens,cost_usd,providers,has_unpriced}` (`providers` joins `ProviderId::wire_id()` values with `|`, or `null` when empty)
- `partial_providers[N]{provider}` (omitted when `partial_providers` is empty)

Spend TOON omits nested per-day `daily[].by_provider[]` arrays, `by_provider[].display_name`, `by_provider[].short_code`, and per-category `tokens` objects on `by_provider[]` and `by_model[]`, and rounds `cache_hit_ratio` to whole-percentage `cache_hit_pct`. `totals` and `daily` keep full token category splits.

### Measured size and token-proxy deltas

Measured deterministically by `cargo test -p pace-cli --test toon_output -- --nocapture` against `full_active` (`--now 1765000000`) and a synthetic dense 30-day `SpendSnapshot` (30 active days, 5 providers, 8 models, 6 projects). Token-proxy counts split non-whitespace text into contiguous ASCII letter runs, contiguous ASCII digit runs, and single punctuation characters. The `status` JSON byte baseline includes the checkout's absolute fixture path in `detected_path` (measured in `/var/tmp/pace-worktrees/toon-parity-spend-91`).

| Payload | Pretty JSON | Compact JSON | TOON | Delta vs pretty JSON | Delta vs compact JSON | Primary TOON size limiter |
| --- | --- | --- | --- | --- | --- | --- |
| `status` (`full_active`, 6 providers, 10 windows) | `9,024 B` (`2,418` tok) | `5,531 B` (`2,418` tok) | `2,007 B` (`643` tok) | `-77.7%` B / `-73.4%` tok | `-63.7%` B / `-73.4%` tok | `windows` table (`1,110 B`, `55.3%` of TOON bytes) plus fixed table headers and `providers` (`612 B`) |
| `spend --days 30` (`full_active`, 1 active day, 29 zero days) | `12,770 B` (`3,881` tok) | `8,177 B` (`3,881` tok) | `2,427 B` (`1,118` tok) | `-80.9%` B / `-71.1%` tok | `-70.3%` B / `-71.1%` tok | `daily` table (`1,303 B`, `53.7%` of TOON bytes), dominated by 29 zero-usage calendar rows |
| `spend --days 30` (dense 30d, 30 active days, 5 providers, 8 models, 6 projects) | `43,682 B` (`11,634` tok) | `27,170 B` (`11,634` tok) | `4,669 B` (`1,544` tok) | `-89.3%` B / `-86.7%` tok | `-82.8%` B / `-86.7%` tok | `daily` table (`2,445 B`, `52.4%` of TOON bytes). JSON also includes 150 nested `daily[].by_provider[]` objects omitted in TOON. |

## Verified live v1.6.0 Antigravity timeout result

Measured on `2026-12-24` at `v1.6.0` commit `8a4a1a0` during an upstream `agy` CLI stall.

- `pace status --format json --fresh` timed out `agy` at `10000ms` and emitted `google_ultra` with `state.status` equal to `"degraded"`, `source_health` equal to `"parse_error"`, `last_attempt.kind` equal to `"transient_error"`, and zero fabricated windows.
- In the same run, `claude_pro` and `git_hub_copilot` completed and returned `"live_local"`, proving one timed-out CLI does not block or poison sibling providers.
- Direct `agy usage --json` timed out past `25s` during the stall compared with under `8s` when healthy.
