# Custom local command plugins (`providers.toml`)

`pace` supports opt-in custom local command plugins (Tier C) configured in `<config_dir>/pace/providers.toml` (typically `~/.config/pace/providers.toml`). Each enabled plugin runs as a direct local subprocess (`argv` array, no shell) and prints a single `pace_provider_v1` JSON object to stdout.

Custom plugins never grant `pace` new credentials or network access on their own: the executable runs as the current user using whatever non-secret or local configuration it already owns.

## Configuration (`providers.toml`)

Create the directory and config file with owner-only permissions on Unix:

```sh
mkdir -m 0700 -p ~/.config/pace
touch ~/.config/pace/providers.toml
chmod 0600 ~/.config/pace/providers.toml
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
| `providers[].id` | string | yes | Validated slug matching ASCII `[a-z0-9][a-z0-9_-]{1,31}`. Mapped to `custom:<slug>`. Must be unique across all entries (enabled and disabled). Do not include the `custom:` prefix in `providers.toml`. |
| `providers[].display_name` | string | yes | Non-empty display name (`<= 64` chars, ANSI/control chars stripped). |
| `providers[].short_code` | string | no | Compact Layer 0 statusbar label (`<= 64` chars). Defaults to `id`. |
| `providers[].enabled` | boolean | no | Explicit opt-in flag. Defaults to `false`. Disabled entries are listed by `pace providers list` and never run during sweeps. |
| `providers[].command` | array of strings | yes | Direct `argv` vector (`command[0]` is executable, remaining items are arguments). Must be non-empty, `command[0]` must not be blank, and no element may contain NUL bytes. Never passed through `sh -c` or `cmd /C`. |
| `providers[].timeout_ms` | integer | no | Subprocess deadline in milliseconds, clamped to `100..=15_000`. Defaults to `5000`. |

Limits:

- Maximum config file size: `64 KiB`.
- Maximum enabled plugins executed per sweep: `16`.
- Maximum plugin stdout size: `64 KiB` (exceeding the cap degrades that plugin instead of buffering unbounded output).

## Security model

- **Explicit opt-in:** Missing `providers.toml` is ignored (`empty_home` remains at 6 core providers). Every plugin defaults to `enabled = false`.
- **No symlink traversal:** `<config_dir>/pace` and `<config_dir>/pace/providers.toml` are verified without following symlinks (`verify_real_subdirs_existing` and `open_regular_file_nofollow`). Symlinks and non-regular files (such as FIFOs) are rejected.
- **Strict Unix permissions:** When `providers.toml` exists on Unix, both `<config_dir>/pace` and `<config_dir>/pace/providers.toml` must NOT be group-writable or world-writable (`mode & 0o022 == 0`). Insecure permissions block execution and surface a sanitized `Degraded` diagnostic on `custom:plugins` (and a non-zero exit in `pace providers list|test`).
- **Direct argv execution:** Commands execute via `Command::new(command[0]).args(&command[1..])` with no shell expansion and with `GuardedChild` watchdog deadline enforcement.
- **Sanitized diagnostics:** Raw stderr/stdout from failing commands is never dumped into snapshots or error messages. Control characters and ANSI escapes are stripped, known credential prefixes are redacted, and messages are length-bounded.
- **Cache invalidation:** `last-snapshot.json` records a SHA-256 `plugins_fingerprint` covering `providers.toml` contents plus Unix directory/file mode bits, so editing, deleting, or running `chmod` on `providers.toml` invalidates warm caches immediately.

## Output contract (`pace_provider_v1`)

Every plugin must exit with status `0` and print a single UTF-8 JSON object matching this schema (unknown fields are rejected):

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
      "resets_at_unix_secs": 1767225600,
      "duration_secs": 2592000,
      "cost_usd": 4.25,
      "budget_usd": 10.0
    }
  ],
  "hint": "Optional sanitized note (<= 240 chars)"
}
```

Top-level fields:

| Field | Type | Required | Rules |
| --- | --- | --- | --- |
| `contract` | string | yes | Must equal `"pace_provider_v1"`. |
| `status` | string | yes | One of `"active"`, `"detected_no_api"`, or `"degraded"`. |
| `plan_label` | string | no | Optional plan label (`<= 64` chars). Defaults to configured `display_name` when `status == "active"`. |
| `account_label` | string | no | Optional non-secret account label (`<= 64` chars). |
| `quota_model` | string | no | One of `"subscription_window"`, `"credit_balance"`, or `"local_session_only"`. Defaults to `"credit_balance"` for custom providers. |
| `windows` | array | when `active` | Must contain `1..=8` window objects when `status == "active"`. |
| `hint` | string | no | Optional note (`<= 240` chars, ANSI/control chars stripped). Used as the `unconfigured` hint for `"detected_no_api"` or the `reason` for `"degraded"`. |

Window fields:

| Field | Type | Required | Rules |
| --- | --- | --- | --- |
| `label` | string | yes | Pool/window label (`<= 64` chars, non-empty). |
| `kind` | string | yes | One of `"rolling_5h"`, `"weekly_7d"`, `"monthly"`, or `"daily_api"`. |
| `used_percent` | number | yes | Finite number in `0.0..=100.0`. |
| `resets_at_unix_secs` | integer | no | Future UNIX timestamp in seconds. Past timestamps are rejected. When omitted, `pace` returns `"exhausted"` at `100%` and `"unknown"` below `100%` without fabricating elapsed time or ETAs. |
| `duration_secs` | integer | no | Strictly positive window duration in seconds. Defaults to the canonical duration for `kind`. |
| `cost_usd` | number | no | Finite non-negative spend in USD (quantized to `$0.0001`). |
| `budget_usd` | number | no | Finite non-negative budget cap in USD (quantized to `$0.0001`). |

## CLI commands

Inspect configured plugins (enabled and disabled; prints `command[0]` only, never arguments):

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

If the target entry has `enabled = false`, `pace providers test` prints a notice on stderr and still validates the command once.

## Minimal example plugin

```sh
#!/bin/sh
cat <<'EOF'
{
  "contract": "pace_provider_v1",
  "status": "active",
  "plan_label": "Proxy Balance",
  "quota_model": "credit_balance",
  "windows": [
    {
      "label": "Monthly credits",
      "kind": "monthly",
      "used_percent": 35.0,
      "cost_usd": 3.5,
      "budget_usd": 10.0
    }
  ]
}
EOF
```

Save it with `chmod 0700 /path/to/my-pace-plugin`, register it in `providers.toml` (`chmod 0600`), and verify with `pace providers test my-proxy --json`.
