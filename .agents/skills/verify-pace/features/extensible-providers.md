# Extensible providers (Tier A, B, and C)

Extensible providers keep `empty_home` at the 6 core always-present providers while letting users inspect and run opt-in Tier C local command plugins (`providers.toml`, `pace_provider_v1`, `pace providers <list|test>`). Tier A local adapters and Tier B opt-in credit-balance adapters will be appended here after rebasing onto those PRs.

## Sub-features

- `tier-c-empty-baseline` keeps `empty_home` at `total_providers == 6` when `providers.toml` is absent and reports zero configured custom plugins in `pace providers list`.
- `tier-c-list-and-test` parses non-group/world-writable `<config_dir>/pace/providers.toml` (recommended `0700` dir, `0600` file; enforces `mode & 0o022 == 0`), lists enabled and disabled entries (displaying sanitized `command[0]` only), runs an executable `0700` script directly via argv without a shell, validates strict UTF-8 object-only `pace_provider_v1` JSON (preserving `unknown` / `exhausted` when `resets_at_unix_secs` is absent), and integrates into `pace status --format json --fresh`.
- `tier-c-permission-reject` refuses group- or world-writable `providers.toml` (`chmod 0666`) with a non-zero exit in `pace providers list|test` and a sanitized `custom:plugins` degraded entry in `pace status` without executing the plugin script.
- `tier-a-b-placeholder` (pending rebase onto Tier A and Tier B PRs): placeholder for zero-secret Cursor/Kimi/Aider local adapters and opt-in OpenRouter/DeepSeek/Kimi credit-balance adapter checks.

## How to get to it (user POV)

- Run `pace providers list [--json] [--fixture-dir <dir>]`.
- Run `pace providers test <slug|custom:slug> [--json] [--fixture-dir <dir>] [--now <unix>]`.
- Run `pace status --format json --fresh` or `pace doctor` with `<config_dir>/pace/providers.toml` present (`0700` dir, `0600` file recommended).
- See [docs/custom-providers.md](../../../../docs/custom-providers.md) for the full TOML and `pace_provider_v1` specification.

## Driving it with verify-pace

Preconditions:

- Isolated instance launched with `--fixture empty_home --no-gui` and verified with `verify-pace doctor --run-dir "$RUN_DIR"` (before creating any `providers.toml` file).

- **Baseline `empty_home` remains 6 providers.** Verify no custom providers exist before creating `providers.toml`. Run:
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
  ```
  Both exit `0` with `total_providers == 6` and an empty `providers` array.
- **Create disposable plugin and `providers.toml`, then list and test.** After the baseline passes, define `$PLUGIN`, create the executable (`chmod 0700`) using shell-builtin `printf` emitting `pace_provider_v1` JSON with `used_percent: 35.0` and no `resets_at_unix_secs`, create `$RUN_DIR/fixture/.config/pace` (`mkdir -p` followed by `chmod 0700`), and write `providers.toml` (`chmod 0600`) enabling `id = "my-proxy"` with `command = ["$PLUGIN"]`:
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
- **Pending Tier A / Tier B checks (placeholder).** To be added and executed live after rebasing onto `feat/tier-a-local-adapters` (W3-2) and Tier B credit-balance PR (W3-3b).

## Gotchas

- `pace providers list` accepts `--fixture-dir` without `--now`; `verify-pace cli --with-fixture` omits `--now` for `providers list` even when `--now` is explicitly passed, while keeping `--now` for `providers test`.
- `pace status --fixture-dir <dir>` uses `NullCommandRunner` so fixture snapshots never invoke host CLIs. To exercise an enabled Tier C plugin through `pace status` end to end without invoking host CLIs, set isolated `HOME`/`XDG_CONFIG_HOME`/`XDG_CACHE_HOME` and `PATH=""` with an absolute path in `command[0]`.
- On Unix systems with umask `0o002`, `mkdir -p` may create group-writable `0o775` directories; always run `chmod 700` explicitly on `<config_dir>/pace` before creating `providers.toml`.
- **Not covered locally:** Tier A local adapters and Tier B opt-in credit-balance adapters are not yet merged onto this branch and will be verified after rebase.
