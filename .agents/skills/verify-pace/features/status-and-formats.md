# Allowance status, diagnostics, and warning inspection

Allowance status surfaces the single limiting AI coding quota across shell bars and scripts (`pace status`), reports every provider's health and detection path (`pace doctor`), and resolves opaque warning references without leaking secrets (`pace inspect`).

## Sub-features

- `status-formats` emits consistent Layer 0 readings across `text`, `json`, `toon`, `waybar`, `tmux`, and `starship` formats.
- `status-doctor` lists all 6 providers with source health, paths, and counts in human text and `pace doctor --json`.
- `status-inspect` renders the current bottleneck warning and retains opaque `obs-...` references readable by ID without live probing.
- `status-degraded-and-empty` reports corrupt cache errors (`degraded`) and unconfigured homes (`idle`) without fabricating percentages or ETAs.

## How to get to it (user POV)

- Run `pace status --format <text|json|toon|waybar|tmux|starship>` in a terminal or status bar config.
- Run `pace` with non-TTY piped stdout to emit the default single-line text summary.
- Run `pace doctor` or `pace doctor --json` to inspect provider health and detected paths.
- Run `pace inspect` for the current warning, or `pace inspect <obs-id> [--json]` to inspect a retained warning reference.

## Driving it with verify-pace

Preconditions:

- Isolated instance launched with `--fixture full_active` (`--now 1765000000`) and verified with `verify-pace doctor --run-dir "$RUN_DIR"`.

- **Text and bar formats.** Check human text, Waybar JSON, tmux, Starship, and TOON from the same copied fixture. Run `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --evidence status-text --expect-contains "Claude 5h 72% · resets 3h 00m [HOT] (+4 stale)" -- status --format text`, `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --evidence status-waybar --expect-json-eq class=burning-hot --expect-json-eq percentage=72 -- status --format waybar`, `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --evidence status-tmux --expect-contains "#[fg=colour214,bold]Claude 72% · 3h 00m ! +4~#[default]" -- status --format tmux`, `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --evidence status-starship --expect-contains "Claude 72% 3h 00m!+4~" -- status --format starship`, and `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --evidence status-toon --expect-contains "obs_id: obs-e891bc6acf74" --expect-contains "observed_at: 1764999900" --expect-contains "subscription_window" --expect-contains "4.2,10,false" -- status --format toon`. Each exits `0` with matching bottleneck readings.
- **Structured JSON contract.** Verify `schema_version == 2` and bottleneck continuity fields. Run `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --evidence status-json --expect-json-eq schema_version=2 --expect-json-eq active_count=5 --expect-json-eq degraded_count=0 --expect-json-eq total_providers=6 --expect-json-eq bottleneck.provider_id=claude_pro --expect-json-eq bottleneck.used_percent=72 --expect-json-eq bottleneck.observation_id=obs-e891bc6acf74 -- status --format json`. Exit code `0` and all JSON field assertions pass.
- **Provider health diagnostics.** Inspect all six providers in text and JSON. Run `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --evidence doctor-text --expect-contains "pace doctor — schema v2 (5/6 active, 0 degraded)" --expect-contains "claude-pro" --expect-contains "google-ultra" --expect-contains "chatgpt-plus" --expect-contains "opencode-go" --expect-contains "grok-ultra" --expect-contains "github-copilot" -- doctor`. Exit code `0` and stdout lists all six providers.
- **Inspect and retain warning reference.** Capture the current warning (which records it in the copied fixture's cache) and then read it back by opaque ID. Run `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --evidence inspect-current --expect-contains "obs-e891bc6acf74 — Claude" --expect-contains "72% used" -- inspect` and then `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --evidence inspect-retained --expect-json-eq observation_id=obs-e891bc6acf74 --expect-json-eq provider_id=claude_pro -- inspect obs-e891bc6acf74 --json`. Both exit `0` and preserve the identical `obs-e891bc6acf74` identity.
- **Degraded and empty states.** Launch separate disposable runs with `--fixture corrupt_home --no-gui` and `--fixture empty_home --no-gui`. On `corrupt_home`, run `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$CORRUPT_RUN" --with-fixture --evidence corrupt-doctor --expect-json-eq active_count=0 --expect-json-eq degraded_count=6 --expect-json-eq bottleneck=null -- doctor --json`. On `empty_home`, run `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$EMPTY_RUN" --with-fixture --evidence empty-status --expect-contains "pace: idle (0/6 active)" -- status --format text`. Clean up both runs afterward.
- **Preflight exit codes.** Check opt-in preflight gating on `full_active` with intact stdout and exit `3` when tripped: run `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --expect-exit 3 --evidence status-fail-on-hot --expect-json-eq bottleneck.used_percent=72 -- status --format json --fail-on hot`, `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --expect-exit 3 --evidence status-max-used-72 -- status --format text --max-used-pct 72`, `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --expect-exit 0 --evidence status-fail-on-exhausted -- status --format text --fail-on exhausted`, and `.agents/skills/verify-pace/scripts/verify-pace cli --run-dir "$RUN_DIR" --with-fixture --expect-exit 0 --evidence status-max-used-73 -- status --format text --max-used-pct 73`.
- **Existing CLI E2E suite.** Run `.agents/skills/verify-pace/scripts/verify-pace suite --run-dir "$RUN_DIR" --target cli-e2e --evidence suite-cli-e2e`. Exit code `0` proves snapshot goldens, warning continuity across refreshes, and Copilot/hook regressions pass.

## Gotchas

- `pace inspect --fixture-dir <dir>` writes `<dir>/.cache/pace/observations.json` when called without an observation ID. Always run against the copied fixture inside `$RUN_DIR` (via `verify-pace launch`), never directly against `crates/providers/tests/fixtures/`.
- `ProviderId` JSON values use serde `snake_case` (`claude_pro`, `google_ultra`, `chat_gpt_plus`, `open_code_go`, `grok_ultra`, `git_hub_copilot`), whereas CLI doctor rows use hyphenated slugs (`chatgpt-plus`, `opencode-go`, `github-copilot`).
- **Not covered locally:** live external provider CLI/OAuth probes (`agy`, `codex app-server`, `gh api copilot_internal/user`, `opencode stats`, `grok usage`, and Claude OAuth `GET https://api.anthropic.com/api/oauth/usage` using `~/.claude/.credentials.json` or macOS Keychain) and remote GitHub Release checks (`pace update --check`) require real credentials or network access and are excluded.
