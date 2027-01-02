# Extensible providers (Tier A and B)

Extensible providers keep `empty_home` at the 6 core always-present providers while supporting zero-secret Tier A local adapters (Cursor, Kimi CLI, Aider) and opt-in OS secret-store Tier B balance adapters (`auth-index.json`, `pace auth`, OpenRouter, DeepSeek, Kimi Moonshot API).

## Sub-features

- `tier-a-local-adapters` detects local zero-secret Kimi (`wire.jsonl`) and Aider (`analytics.jsonl`) telemetry directories without touching auth files or cookies, surfaces them with `source_health: "detected_no_api"`, and includes their token totals in `pace spend --json`.
- `tier-b-auth-index` lists non-secret metadata from `<config_dir>/pace/auth-index.json` via `pace auth list --json` (empty on `empty_home`, zero secret fields) and fails closed under `--fixture-dir` via `NullSecretStore` (`last_attempt.kind: "auth_expired"`).
- `empty-baseline` keeps `empty_home` at `total_providers == 6` when optional provider fixtures and `auth-index.json` are absent, and reports zero API-key slots in `pace auth list`.

## How to get to it (user POV)

- Run `pace status --format json` and `pace spend --json --days 1` when local `~/.kimi` or `~/.aider` telemetry exists.
- Run `pace auth list [--json] [--fixture-dir <dir>]` (live key entry uses `pace auth set|delete`).

## Driving it with verify-pace

Preconditions:

- Isolated instance launched with `--fixture empty_home --no-gui` and verified with `verify-pace doctor --run-dir "$RUN_DIR"` (before adding any optional provider fixtures or `auth-index.json`).

- **Baseline `empty_home` remains 6 providers.** Verify no optional or Tier B providers exist before creating fixture files. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-empty-status \
    --expect-json-eq total_providers=6 \
    --expect-json-eq active_count=0 \
    -- status --format json

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence ext-empty-auth \
    --expect-json-eq 'entries=[]' \
    -- auth list --json
  ```
  Both exit `0` with `total_providers == 6` and empty `entries`.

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
  Then remove `auth-index.json`:
  ```sh
  rm -f "$RUN_DIR/fixture/.config/pace/auth-index.json"
  ```

## Gotchas

- `pace auth list` accepts `--fixture-dir` without `--now`; `verify-pace cli --with-fixture` omits `--now` even when `--now` is explicitly passed.
- `pace status --fixture-dir <dir>` uses `NullCommandRunner` and `NullSecretStore` so fixture snapshots never invoke host CLIs or read OS keyrings.
- On Unix systems with umask `0o002`, `mkdir -p` may create group-writable `0o775` directories; always run `chmod 700` explicitly on `<config_dir>/pace` before creating `auth-index.json`.
- **Not covered locally:** live OS secret-store writes (`pace auth set|delete`), live Tier B HTTPS calls (OpenRouter, DeepSeek, Moonshot API), and live host Cursor/CLI scans.
