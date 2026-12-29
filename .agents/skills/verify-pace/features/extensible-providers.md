# Extensible providers (Tier A, B, and C)

Extensible providers keep `empty_home` at the 6 core always-present providers while supporting zero-secret Tier A local adapters (Cursor, Kimi CLI, Aider), opt-in OS secret-store Tier B balance adapters (`auth-index.json`, `pace auth`, OpenRouter, DeepSeek, Kimi Moonshot API), and opt-in Tier C local command plugins (`providers.toml`, `pace_provider_v1`, `pace providers <list|test>`).

## Sub-features

- `tier-a-local-adapters` detects local zero-secret Kimi (`wire.jsonl`) and Aider (`analytics.jsonl`) telemetry directories without touching auth files or cookies, surfaces them with `source_health: "detected_no_api"`, and includes their token totals in `pace spend --json`.
- `tier-b-auth-index` lists non-secret metadata from `<config_dir>/pace/auth-index.json` via `pace auth list --json` (empty on `empty_home`, zero secret fields) and fails closed under `--fixture-dir` via `NullSecretStore` (`last_attempt.kind: "auth_expired"`).
- `tier-c-empty-baseline` keeps `empty_home` at `total_providers == 6` when `providers.toml` and optional provider fixtures are absent, and reports zero configured custom plugins in `pace providers list` and zero API-key slots in `pace auth list`.
- `tier-c-list-and-test` parses non-group/world-writable `<config_dir>/pace/providers.toml` (recommended `0700` dir, `0600` file; enforces `mode & 0o022 == 0`), lists enabled and disabled entries (displaying sanitized `command[0]` only), runs an executable `0700` script directly via argv without a shell, validates strict UTF-8 object-only `pace_provider_v1` JSON (preserving `unknown` / `exhausted` when `resets_at_unix_secs` is absent), and integrates into `pace status --format json --fresh`.
- `tier-c-permission-reject` refuses group- or world-writable `providers.toml` (`chmod 0666`) with a non-zero exit in `pace providers list|test` and a sanitized `custom:plugins` degraded entry in `pace status` without executing the plugin script.

## How to get to it (user POV)

- Run `pace status --format json` and `pace spend --json --days 1` when local `~/.kimi` or `~/.aider` telemetry exists.
- Run `pace auth list [--json] [--fixture-dir <dir>]` (live key entry uses `pace auth set|delete`).
- Run `pace providers list [--json] [--fixture-dir <dir>]`.
- Run `pace providers test <slug|custom:slug> [--json] [--fixture-dir <dir>] [--now <unix>]`.
- Run `pace status --format json --fresh` or `pace doctor` with `<config_dir>/pace/providers.toml` present (`0700` dir, `0600` file recommended).
- See [docs/custom-providers.md](../../../../docs/custom-providers.md) for the full TOML and `pace_provider_v1` specification.

## Driving it with verify-pace

Preconditions:

- Isolated instance launched with `--fixture empty_home --no-gui` and verified with `verify-pace doctor --run-dir "$RUN_DIR"` (before adding any optional provider fixtures, `auth-index.json`, or `providers.toml`).

- **Baseline `empty_home` remains 6 providers.** Verify no optional, Tier B, or custom providers exist before creating fixture files. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-empty-status \
    --expect-json-eq total_providers=6 \
    --expect-json-eq active_count=0 \
    -- status --format json

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-empty-list \
    --expect-json-eq 'providers=[]' \
    -- providers list --json

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-empty-auth \
    --expect-json-eq 'entries=[]' \
    -- auth list --json
  ```
  All three exit `0` with `total_providers == 6`, empty `providers`, and empty `entries`.

- **Tier A zero-secret local adapters (`kimi`, `aider`).** Seed minimal local session logs inside `$RUN_DIR/fixture`:
  ```sh
  mkdir -p "$RUN_DIR/fixture/.kimi/sessions/h1/s1/agents/main" "$RUN_DIR/fixture/.aider"
  printf '%s\n' '{"timestamp":1765000000,"message":{"type":"StatusUpdate","payload":{"message_id":"m1","model":"kimi-k2","token_usage":{"input_other":1000,"output":200,"input_cache_read":0,"input_cache_creation":0}}}}' \
    > "$RUN_DIR/fixture/.kimi/sessions/h1/s1/agents/main/wire.jsonl"
  printf '%s\n' '{"event":"message_send","time":1765000000,"properties":{"main_model":"claude-sonnet-4","prompt_tokens":500,"completion_tokens":150,"cost":0.005}}' \
    > "$RUN_DIR/fixture/.aider/analytics.jsonl"
  ```
  Verify detection in `status` and token aggregation in `spend`:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-tier-a-status \
    --expect-json-eq total_providers=8 \
    --expect-json-eq providers.6.id=kimi \
    --expect-json-eq providers.6.source_health=detected_no_api \
    --expect-json-eq providers.7.id=aider \
    --expect-json-eq providers.7.source_health=detected_no_api \
    -- status --format json

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-tier-a-spend \
    --expect-json-eq by_provider.0.provider_id=kimi \
    --expect-json-eq by_provider.0.today_tokens=1200 \
    --expect-json-eq by_provider.1.provider_id=aider \
    --expect-json-eq by_provider.1.today_tokens=650 \
    -- spend --json --days 1
  ```
  Then remove the temporary Tier A directories before running Tier B checks:
  ```sh
  rm -rf "$RUN_DIR/fixture/.kimi" "$RUN_DIR/fixture/.aider"
  ```

- **Tier B non-secret `auth-index.json` inspection and fail-closed fixture isolation.** Create `$RUN_DIR/fixture/.config/pace/auth-index.json` with `chmod 0700` dir and `chmod 0600` file:
  ```sh
  mkdir -p "$RUN_DIR/fixture/.config/pace"
  chmod 0700 "$RUN_DIR/fixture/.config/pace"
  cat > "$RUN_DIR/fixture/.config/pace/auth-index.json" <<'EOF'
  {"schema_version":1,"next_revision":1,"entries":[{"provider_id":"openrouter","account_label":"work","updated_at_unix_secs":1765000000,"revision":0}]}
  EOF
  chmod 0600 "$RUN_DIR/fixture/.config/pace/auth-index.json"
  ```
  Verify `auth list --json` returns non-secret metadata only and `status` fails closed through `NullSecretStore`:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-tier-b-auth-list \
    --expect-json-eq entries.0.provider_id=openrouter \
    --expect-json-eq entries.0.account_label=work \
    --expect-json-eq entries.0.revision=0 \
    --expect-absent api_key \
    --expect-absent secret \
    -- auth list --json

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-tier-b-status \
    --expect-json-eq total_providers=7 \
    --expect-json-eq degraded_count=1 \
    --expect-json-eq providers.6.id=openrouter \
    --expect-json-eq providers.6.last_attempt.kind=auth_expired \
    -- status --format json
  ```
  Then remove `auth-index.json` before running Tier C checks:
  ```sh
  rm -f "$RUN_DIR/fixture/.config/pace/auth-index.json"
  ```

- **Tier C disposable plugin and `providers.toml`, then list and test.** Define `$PLUGIN`, create the executable (`chmod 0700`) using shell-builtin `printf` emitting `pace_provider_v1` JSON with `used_percent: 35.0` and no `resets_at_unix_secs`, ensure `$RUN_DIR/fixture/.config/pace` is `0700`, and write `providers.toml` (`chmod 0600`) enabling `id = "my-proxy"` with `command = ["$PLUGIN"]`:
  ```sh
  PLUGIN="$RUN_DIR/my-pace-plugin"
  cat > "$PLUGIN" <<'EOF'
  #!/bin/sh
  printf '%s\n' '{"contract":"pace_provider_v1","status":"active","plan_label":"Proxy Plan","quota_model":"credit_balance","windows":[{"label":"Monthly credits","kind":"monthly","used_percent":35.0,"cost_usd":3.5,"budget_usd":10.0}]}'
  EOF
  chmod 0700 "$PLUGIN"
  mkdir -p "$RUN_DIR/fixture/.config/pace"
  chmod 0700 "$RUN_DIR/fixture/.config/pace"
  cat > "$RUN_DIR/fixture/.config/pace/providers.toml" <<EOF
  schema_version = 1

  [[providers]]
  id = "my-proxy"
  display_name = "My Proxy"
  short_code = "Proxy"
  enabled = true
  command = ["$PLUGIN"]
  timeout_ms = 5000
  EOF
  chmod 0600 "$RUN_DIR/fixture/.config/pace/providers.toml"
  ```
  Then run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-tier-c-list \
    --expect-json-eq providers.0.id=custom:my-proxy \
    --expect-json-eq providers.0.enabled=true \
    --expect-json-eq "providers.0.command_program=$PLUGIN" \
    --expect-json-eq providers.0.status=ok \
    -- providers list --json

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-tier-c-test \
    --expect-json-eq id=custom:my-proxy \
    --expect-json-eq 'display_name=My Proxy' \
    --expect-json-eq state.status=active \
    --expect-json-eq state.windows.0.used=0.35 \
    --expect-json-eq state.windows.0.pace.kind=unknown \
    -- providers test my-proxy --json
  ```
  Both exit `0`, confirming `custom:my-proxy` reports `command_program` (without arguments), runs directly without a shell, reports `used == 0.35`, and maps missing `resets_at_unix_secs` to `pace.kind = "unknown"`.

- **Verify `pace status` integration with isolated env (`PATH=""`).** Run the built `pace` binary against `$RUN_DIR/fixture` with `PATH=""` so zero host CLIs execute while the absolute-path custom plugin executes:
  ```sh
  HOME="$RUN_DIR/fixture" \
  XDG_CONFIG_HOME="$RUN_DIR/fixture/.config" \
  XDG_CACHE_HOME="$RUN_DIR/fixture/.cache" \
  PATH="" \
  target/debug/pace status --format json --fresh
  ```
  Exit code `0`, `total_providers == 7`, `active_count == 1`, `degraded_count == 0`, and `custom:my-proxy` appears in `providers[]` with `state.status == "active"`.

- **Reject group/world-writable `providers.toml` (`chmod 0666`).** Run `chmod 0666 "$RUN_DIR/fixture/.config/pace/providers.toml"`, then verify refusal:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-tier-c-chmod-list \
    --expect-exit 1 \
    --expect-stderr-contains "writable" \
    -- providers list

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-tier-c-chmod-test \
    --expect-exit 1 \
    --expect-stderr-contains "writable" \
    -- providers test my-proxy
  ```
  Both exit `1` and refuse to execute the plugin script; running `pace status --format json --fresh` with isolated env and `PATH=""` reports `total_providers == 7`, `degraded_count == 1`, and `custom:plugins` with `state.status == "degraded"`.

## Gotchas

- `pace providers list` and `pace auth list` accept `--fixture-dir` without `--now`; `verify-pace cli --with-fixture` omits `--now` for both even when `--now` is explicitly passed, while keeping `--now` for `providers test`.
- `pace status --fixture-dir <dir>` uses `NullCommandRunner` and `NullSecretStore` so fixture snapshots never invoke host CLIs or read OS keyrings. To exercise an enabled Tier C plugin through `pace status` end to end without invoking host CLIs, set isolated `HOME`/`XDG_CONFIG_HOME`/`XDG_CACHE_HOME` and `PATH=""` with an absolute path in `command[0]`.
- On Unix systems with umask `0o002`, `mkdir -p` may create group-writable `0o775` directories; always run `chmod 700` explicitly on `<config_dir>/pace` before creating `auth-index.json` or `providers.toml`.
- **Not covered locally:** live OS secret-store writes (`pace auth set|delete`), live Tier B HTTPS calls (OpenRouter, DeepSeek, Moonshot API), and live host Cursor/CLI scans.
