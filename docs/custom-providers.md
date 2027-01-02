# Custom local command plugins (`providers.toml`)

`pace` supports opt-in custom local command plugins (Tier C) configured in `<config_dir>/pace/providers.toml` (typically `~/.config/pace/providers.toml`). Each enabled plugin runs as a direct local subprocess (`argv` array, no shell) and prints a single strict UTF-8 `pace_provider_v1` JSON object to stdout.

Custom plugins do not use Pace's secret store or web connectors, but each enabled executable runs with the current OS user's inherited permissions, environment (unless scoped with `--fixture-dir`), and network capability. Treat every executable listed in `providers.toml` as trusted local code.

## Configuration (`providers.toml`)

Create the directory and config file with owner-only permissions on Unix (recommended `0700`/`0600`; Pace enforces non-group/world-writable `mode & 0o022 == 0`):

```sh
mkdir -p ~/.config/pace
chmod 700 ~/.config/pace
touch ~/.config/pace/providers.toml
chmod 600 ~/.config/pace/providers.toml
```

Schema (`schema_version = 1`, unknown fields rejected):

```toml
schema_version = 1

[[providers]]
id = "my-proxy"
display_name = "My Proxy"
short_code = "Proxy"
enabled = true
command = ["/absolute/path/to/my-pace-plugin", "--json"]
timeout_ms = 5000
```

Field reference:

| Field | Type | Required | Rules |
| --- | --- | --- | --- |
| `schema_version` | integer | yes | Must be `1`. |
| `providers[].id` | string | yes | Validated slug matching ASCII `[a-z0-9][a-z0-9_-]{1,31}`. Mapped to `custom:<slug>`. Must be unique across all entries (enabled and disabled). Do not include the `custom:` prefix in `providers.toml`. The slugs `plugins` and `budgets` are reserved for `custom:plugins` and `custom:budgets` configuration diagnostics and rejected even when `enabled = false`. |
| `providers[].display_name` | string | yes | Non-empty display name (`<= 64` chars, ANSI/control chars stripped). |
| `providers[].short_code` | string | no | Compact Layer 0 statusbar label (`<= 64` chars). Defaults to `id`. |
| `providers[].enabled` | boolean | no | Explicit opt-in flag. Defaults to `false`. Disabled entries are listed by `pace providers list` and never run during sweeps. |
| `providers[].command` | array of strings | yes | Direct `argv` vector (`command[0]` is executable, remaining items are arguments). Must be non-empty, `command[0]` must not be blank, and no element may contain NUL bytes. Never passed through `sh -c` or `cmd /C`. On Windows, `.bat` and `.cmd` batch scripts (including trailing dots/spaces) are rejected directly to avoid implicit `cmd.exe` dispatch. |
| `providers[].timeout_ms` | unsigned integer | no | Subprocess deadline in milliseconds (`u64`), clamped to `100..=15_000`. Defaults to `5000`. |

Limits:

- Maximum config file size: `64 KiB`.
- Maximum enabled plugins executed per sweep: `16`.
- Maximum plugin stdout size: `64 KiB` (enforced while reading in OS runners; exceeding `65_536` bytes terminates the child immediately and degrades that plugin).
- Maximum plugin stderr buffer: `16 KiB` (never dumped verbatim into diagnostics).

## Security model

- **Explicit opt-in:** Missing `providers.toml` runs zero custom-plugin commands (`empty_home` remains at 6 core providers). Every plugin defaults to `enabled = false`. (Built-in local probes and explicit `pace providers test` invocations operate separately.)
- **No symlink traversal:** `<config_dir>/pace` and `<config_dir>/pace/providers.toml` are verified without following symlinks (`verify_real_subdirs_existing` and `open_regular_file_nofollow`). If `<config_dir>`, any parent directory, or `<config_dir>/pace` is a symlink and no `providers.toml` is reachable at that path, custom plugins are treated as unconfigured with no error; if `providers.toml` exists there (or is itself a symlink or non-regular file such as a FIFO), loading is rejected without following the symlink.
- **Strict Unix config permissions:** When `providers.toml` exists on Unix, both `<config_dir>/pace` and `<config_dir>/pace/providers.toml` must NOT be group-writable or world-writable (`mode & 0o022 == 0`; `0700`/`0600` recommended). Insecure permissions block execution and surface a sanitized `Degraded` diagnostic on `custom:plugins` (and a non-zero exit in `pace providers list|test`).
- **Executable trust boundary:** Config permission checks guard `providers.toml` against tampering by other local users. Pace does not sandbox plugin executables: each enabled plugin runs as the current user with inherited permissions and network capability (with `HOME`/`XDG_*` and watchdog lease dir isolated under `--fixture-dir` when running `pace providers test --fixture-dir`).
- **Direct argv execution:** Commands execute directly via `Command::new(command[0]).args(&command[1..])` with no shell expansion and with `GuardedChild` watchdog deadline enforcement. On Windows, `.bat`/`.cmd` executables are rejected.
- **Sanitized diagnostics:** Raw TOML/JSON parser error text (which can echo source values) and raw stdout/stderr from failing commands are never interpolated into snapshots or error messages. TOML/JSON failures report only allowlisted categories plus line/column positions.
- **Cache invalidation:** `last-snapshot.json` records a SHA-256 `plugins_fingerprint` derived from the exact same bounded read as config loading (contents plus Unix directory/file mode bits). Mid-sweep config mutations skip snapshot persistence.

## Output contract (`pace_provider_v1`)

Every plugin must exit with status `0` and print a single strict UTF-8 JSON object (invalid UTF-8, positional arrays, duplicate JSON keys, and unknown fields are all rejected):

```json
{
  "contract": "pace_provider_v1",
  "status": "active",
  "plan_label": "Proxy Team",
  "account_label": "Work",
  "quota_model": "credit_balance",
  "windows": [
    {
      "label": "Monthly credits",
      "kind": "monthly",
      "used_percent": 42.5,
      "duration_secs": 2592000,
      "cost_usd": 4.25,
      "budget_usd": 10.0
    }
  ],
  "hint": "Optional note (<= 240 chars)"
}
```

If you include `resets_at_unix_secs`, emit a future UNIX timestamp in seconds (or pair a static fixture timestamp with `--now <unix>` when running `pace providers test`, since past timestamps are rejected).

Top-level fields:

| Field | Type | Required | Rules |
| --- | --- | --- | --- |
| `contract` | string | yes | Must equal `"pace_provider_v1"`. |
| `status` | string | yes | One of `"active"`, `"detected_no_api"`, or `"degraded"`. |
| `plan_label` | string | no | Optional plan label (`<= 64` chars) for `"active"` only (rejected on `"detected_no_api"` and `"degraded"`). Defaults to configured `display_name`. |
| `account_label` | string | no | Optional non-secret account label (`<= 64` chars). |
| `quota_model` | string | no | One of `"subscription_window"`, `"credit_balance"`, or `"local_session_only"`. Defaults to `"credit_balance"` when `"active"` and omitted when `"detected_no_api"` or `"degraded"`. |
| `windows` | array of objects | when `active` | Must contain `1..=8` window objects with unique normalized `(kind, duration, label, budget_usd)` identities when `status == "active"`; must be omitted (or empty) on `"detected_no_api"` and `"degraded"`. |
| `hint` | string | no | Optional note with ANSI/control chars stripped and secrets redacted. Applies to `"detected_no_api"` and `"degraded"` statuses (validated and ignored on `"active"`). Max `160` chars when `status == "degraded"` (matching `sanitize_cli_diagnostic`); max `240` chars otherwise. |

Window fields:

| Field | Type | Required | Rules |
| --- | --- | --- | --- |
| `label` | string | yes | Pool/window label (`<= 64` chars, non-empty). |
| `kind` | string | yes | One of `"rolling_5h"`, `"weekly_7d"`, `"monthly"`, or `"daily_api"`. |
| `used_percent` | number | yes | Finite number in `0.0..=100.0`. |
| `resets_at_unix_secs` | integer | no | Future UNIX timestamp in seconds (compared against the clock sampled *after* plugin execution). Past timestamps are rejected. When `remaining == duration_secs`, `elapsed` is `0.0`. When `remaining > duration_secs` (such as a 31-day calendar month with a 30-day default duration), `elapsed` stays `null` while preserving the reset anchor. When omitted, `pace` returns `"exhausted"` at `100%` and `"unknown"` below `100%` without fabricating elapsed time or ETAs. |
| `duration_secs` | integer | no | Strictly positive window duration in seconds. Defaults to the canonical duration for `kind`. |
| `cost_usd` | number | no | Finite non-negative spend in USD (`0.0..=1_000_000_000.0`, quantized to `$0.0001`). |
| `budget_usd` | number | no | Finite non-negative budget cap in USD (`0.0..=1_000_000_000.0`, quantized to `$0.0001`). |

## CLI commands

Inspect configured plugins (enabled and disabled; prints sanitized `command[0]` only in tables, never arguments):

```sh
pace providers list
pace providers list --json
pace providers list --fixture-dir /path/to/isolated-home
```

Run one plugin once and validate its `pace_provider_v1` output (accepts `<slug>` or `custom:<slug>`):

```sh
pace providers test my-proxy
pace providers test custom:my-proxy --json
pace providers test my-proxy --fixture-dir /path/to/isolated-home --now 1765000000
```

When `--fixture-dir` is supplied, `pace providers test` scopes `HOME`, `USERPROFILE`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME`, and the watchdog lease directory to `<dir>`. If the target entry has `enabled = false`, `pace providers test` prints a notice on stderr and still validates the command once.

## Minimal example plugin

Using shell-builtin `printf` avoids requiring external commands such as `cat` when tested under `PATH=""`:

```sh
#!/bin/sh
printf '%s\n' '{"contract":"pace_provider_v1","status":"active","plan_label":"Proxy Balance","quota_model":"credit_balance","windows":[{"label":"Monthly credits","kind":"monthly","used_percent":35.0,"cost_usd":3.5,"budget_usd":10.0}]}'
```

Save it with `chmod 700 /path/to/my-pace-plugin`, register it in `providers.toml` (`chmod 600`), and verify with `pace providers test my-proxy --json`.

## Starter template: LiteLLM Proxy (`GET /key/info`)

Never put API keys or bearer tokens inside `command` arguments in `providers.toml` (process arguments are visible via `ps`). Read credentials from your plugin's own runtime environment or OS keyring lookup instead. Using `/key/info` requires only the virtual key itself (no admin or master key).

```sh
#!/bin/sh
# Reads LITELLM_BASE_URL and LITELLM_API_KEY from the runtime environment
# (or replace the lookup with your OS secret-store command).
set -eu
: "${LITELLM_BASE_URL:?set LITELLM_BASE_URL}"
: "${LITELLM_API_KEY:?set LITELLM_API_KEY}"

# Reject characters that would break or inject curl -K header quoting.
case "$LITELLM_API_KEY" in
  *\"*|*\\*|*'
'*|*'	'*) printf '%s\n' '{"contract":"pace_provider_v1","status":"degraded","hint":"invalid characters in LITELLM_API_KEY"}'; exit 0 ;;
esac

# Pass the Authorization header over stdin and pipe JSON directly to python3
# so neither the key nor the response body appears in process argv.
printf 'header = "Authorization: Bearer %s"\n' "$LITELLM_API_KEY" \
  | curl --disable -fsS --max-time 4 -K - "${LITELLM_BASE_URL%/}/key/info" \
  | python3 -c '
import json, sys
data = json.load(sys.stdin)
info = data.get("info") if isinstance(data, dict) else None
if not isinstance(info, dict):
    print(json.dumps({
        "contract": "pace_provider_v1",
        "status": "degraded",
        "hint": "unexpected /key/info response shape",
    }))
    raise SystemExit(0)
spend = float(info.get("spend") or 0.0)
max_budget = info.get("max_budget")
if max_budget is None or float(max_budget) <= 0.0:
    print(json.dumps({
        "contract": "pace_provider_v1",
        "status": "detected_no_api",
        "hint": "LiteLLM key has no max_budget configured",
    }))
    raise SystemExit(0)
budget = float(max_budget)
pct = min(100.0, max(0.0, (spend / budget) * 100.0))
# Adjust "kind" (e.g. "daily_api", "weekly_7d", "monthly") to match budget_duration.
print(json.dumps({
    "contract": "pace_provider_v1",
    "status": "active",
    "plan_label": "LiteLLM Proxy",
    "quota_model": "credit_balance",
    "windows": [{
        "label": "Proxy budget",
        "kind": "monthly",
        "used_percent": round(pct, 2),
        "cost_usd": round(spend, 4),
        "budget_usd": round(budget, 4),
    }],
}))
'
```

Register with `timeout_ms = 5000` in `providers.toml` and test with `pace providers test litellm --json`.
