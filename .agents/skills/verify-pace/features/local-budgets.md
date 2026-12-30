# Local spend budgets

Local spend budgets let users track daily or monthly USD caps against local session logs with `pace budget set`, `pace budget list`, and `pace budget unset`, surfacing bullet-graph pacing windows, `credit_balance` promotion, `quota_model` diagnostics, and Settings -> Providers hints without adding credentials.

## Sub-features

- `budget-set-and-list` validates canonical slugs and neutral aliases (`opencode`, `claude`, `codex`) plus `<amount>/<day|month>` specs, locks and writes `<config_dir>/pace/budgets.json` atomically without following symlinks, invalidates `last-snapshot.json`, distinguishes unscoped rules (`(all)` / `(all accounts)`) from literal `--account default`, and renders trimmed tables or `BudgetConfig` JSON.
- `budget-status-and-doctor` attaches `DailyApi` / `Monthly` budget windows with elapsed ticks, `cost_usd`, `budget_usd`, and `pace`, promotes unconfigured providers to `quota_model: "credit_balance"`, keeps active subscription providers as `subscription_window`, and prints `model=...` in `pace doctor`.
- `budget-unset-and-validation` removes matching rules by provider, optional `--period`, and optional `--account`, reports no-match outcomes cleanly, and exits with code `2` on invalid provider, spec, period, or empty account inputs.

## How to get to it (user POV)

- Run `pace budget set <provider> <amount>/<day|month> [--account <label>] [--fixture-dir <dir>]`.
- Run `pace budget list [--json] [--fixture-dir <dir>]`.
- Run `pace budget unset <provider> [--period <day|month>] [--account <label>] [--fixture-dir <dir>]`.
- Run `pace status --format json` and `pace doctor` to inspect attached budget windows and `quota_model`.
- Open Settings -> Providers (`/?window=settings&tab=providers`) to see the Layer 2 `Local budget` badge (with `pace budget set` / `pace budget unset`) or `Credit balance` badge (provider-reported budget window hint) without altering the Layer 1 popover.

## Driving it with verify-pace

Preconditions:

- Isolated instance launched with `--fixture empty_home --no-gui` for the promotion recipe, and a separate isolated instance launched with `--fixture full_active --no-gui` for the active-attachment recipe, each verified with `verify-pace doctor --run-dir "$RUN_DIR"`.

- **Configure and list budgets (`empty_home`).** Set a whole-dollar daily rule via neutral alias `opencode` and a fractional scoped monthly rule via `claude`, then read both back in text and JSON. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence budget-set-opencode \
    --expect-contains 'Set opencode-go (all accounts) day budget to $10' \
    -- budget set opencode 10/day

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence budget-set-claude \
    --expect-contains 'Set claude-pro (Work) month budget to $2.50' \
    -- budget set claude 2.50/month --account Work

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence budget-list-text \
    --expect-contains "opencode-go" \
    --expect-contains "(all)" \
    --expect-contains '$10' \
    --expect-contains '$2.50' \
    -- budget list

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence budget-list-json \
    --expect-json-eq rules.0.provider_id=open_code_go \
    --expect-json-eq rules.0.period=daily \
    --expect-json-eq rules.0.limit_usd=10 \
    -- budget list --json
  ```
  Each exits `0`; `$RUN_DIR/fixture/.config/pace/budgets.json` holds both rules and real `$HOME` stays untouched.
- **Verify budget coverage (`empty_home`).** Add a Codex budget to the same fixture. Codex can report zero spend. OpenCode has no spend data, so Pace must withhold its budget.
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence budget-set-codex \
    --expect-contains 'Set chatgpt-plus (all accounts) day budget to $10' \
    -- budget set codex 10/day

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence budget-status-json \
    --expect-json-eq active_count=1 \
    --expect-json-eq providers.2.id=chat_gpt_plus \
    --expect-json-eq providers.2.quota_model=credit_balance \
    --expect-json-eq providers.2.state.windows.0.kind=daily_api \
    --expect-json-eq 'providers.2.state.windows.0.pool_label=Daily budget' \
    --expect-json-eq providers.2.state.windows.0.cost_usd=0 \
    --expect-json-eq providers.2.state.windows.0.budget_usd=10 \
    --expect-json-eq providers.2.state.windows.0.pace.kind=on_pace \
    --expect-json-eq providers.3.id=open_code_go \
    --expect-json-eq providers.3.state.status=degraded \
    --expect-contains 'local budget withheld' \
    -- status --format json

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence budget-doctor \
    --expect-contains "model=credit_balance" \
    --expect-contains 'local budget withheld' \
    -- doctor
  ```
- **Verify active subscriptions (`full_active`).** Codex gains a daily window after its two subscription windows. OpenCode keeps its three windows and reports the missing spend data.
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$FULL_RUN" --with-fixture --evidence full-budget-set \
    --expect-contains 'Set opencode-go (all accounts) day budget to $10' \
    -- budget set opencode 10/day

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$FULL_RUN" --with-fixture --evidence full-budget-set-codex \
    --expect-contains 'Set chatgpt-plus (all accounts) day budget to $10' \
    -- budget set codex 10/day

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$FULL_RUN" --with-fixture --evidence full-budget-status \
    --expect-json-eq active_count=5 \
    --expect-json-eq providers.2.id=chat_gpt_plus \
    --expect-json-eq providers.2.quota_model=subscription_window \
    --expect-json-eq providers.2.state.windows.0.kind=rolling_5h \
    --expect-json-eq providers.2.state.windows.1.kind=weekly_7d \
    --expect-json-eq providers.2.state.windows.2.kind=daily_api \
    --expect-json-eq 'providers.2.state.windows.2.pool_label=Daily budget' \
    --expect-json-eq providers.2.state.windows.2.cost_usd=0 \
    --expect-json-eq providers.2.state.windows.2.budget_usd=10 \
    --expect-json-eq providers.2.state.windows.2.pace.kind=on_pace \
    --expect-json-eq providers.3.id=open_code_go \
    --expect-json-eq providers.3.quota_model=subscription_window \
    --expect-json-eq providers.3.state.windows.2.kind=monthly \
    --expect-json-eq providers.3.last_attempt.kind=transient_error \
    --expect-contains 'local budget withheld' \
    -- status --format json

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$FULL_RUN" --with-fixture --evidence full-budget-doctor \
    --expect-contains "model=subscription_window" \
    --expect-contains "OpenCode Go (3 windows" \
    -- doctor
  ```
- **Unset and reject invalid inputs (`empty_home`).** Reject an unknown provider and malformed spec with exit code `2`, then remove `opencode` and verify the repeat unset reports no matching rule. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence budget-bad-provider \
    --expect-exit 2 \
    --expect-stderr-contains "opencode-go" \
    -- budget set unknown-ai 10/day

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence budget-bad-spec \
    --expect-exit 2 \
    -- budget set opencode 0/day

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence budget-unset \
    --expect-contains "Removed 1 budget rule for opencode-go (all accounts)." \
    -- budget unset opencode

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence budget-unset-miss \
    --expect-contains "No matching budget rule found for opencode-go (all accounts)." \
    -- budget unset opencode
  ```
  All four match expected exit codes and messages.

## Gotchas

- `pace budget` subcommands accept `--fixture-dir` but not `--now`; `verify-pace cli --with-fixture` omits `--now` automatically for `budget` so the rule is written into `$RUN_DIR/fixture/.config/pace/budgets.json`.
- Real host `$HOME`, `$XDG_CONFIG_HOME`, and `$XDG_CACHE_HOME` are bypassed when `--fixture-dir` is supplied. Symlinked `.config` or `pace` directory segments are rejected on `list`, `set`, and `unset`, and symlinked `.cache` segments are also rejected on `set` and `unset` before mutating `budgets.json` or invalidating `last-snapshot.json`.
- Unscoped rules display as `(all)` in `pace budget list` and `(all accounts)` in confirmations, distinct from a literal `--account default` scope.
- **Not covered locally:** Tier B credentialed balance adapters and Tier C `providers.toml` custom commands are out of scope for Phase 1; GUI preview data does not run Tauri IPC against a user's live `budgets.json`.
