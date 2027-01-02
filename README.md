# pace

`pace` tracks AI coding allowances across macOS, Linux, and Windows. It shows which allowance is running out, when it resets, and the local evidence behind that judgment. One installer bundles the `pace-desktop` tray popover with the `pace` CLI and terminal UI.

## Install

### Desktop and CLI

Each native installer bundles `pace-desktop` and `pace`.

- **macOS (Apple Silicon and Intel).** Install with Homebrew or download `pace_<version>_aarch64.dmg` or `x64.dmg` from [Releases](https://github.com/mattpjohnston/pace/releases). Until Apple Developer ID signing lands (Issue `#1`), clear the quarantine attribute before opening.
  ```sh
  brew install --cask mattpjohnston/tap/pace
  xattr -cr /Applications/pace.app
  open -a pace
  ```
- **Fedora and RHEL (`.rpm`).**
  ```sh
  sudo dnf install ./pace-<version>-1.x86_64.rpm
  systemctl --user enable --now pace
  ```
- **Ubuntu and Debian (`.deb`).**
  ```sh
  sudo apt install ./pace_<version>_amd64.deb
  systemctl --user enable --now pace
  ```
- **Linux AppImage.** Mark the `.AppImage` file executable and run it. If your distro lacks FUSE2 (`dlopen(): error loading libfuse.so.2`), install `libfuse2t64` (Ubuntu/Debian) or `fuse-libs` (Fedora), or run `./pace_<version>_amd64.AppImage --appimage-extract` and launch `./squashfs-root/AppRun`.
- **Windows.** Run `pace_<version>_x64-setup.exe` (adds `pace` to your User `PATH`) or `pace_<version>_x64_en-US.msi`.

### Headless CLI only

For machines without WebKit or GTK dependencies (about `3ms` on warm cached `pace status` runs), install the standalone CLI (prebuilt Linux archives currently target `x86_64`).

```sh
curl -fsSL https://raw.githubusercontent.com/mattpjohnston/pace/main/install.sh | sh
```

On Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/mattpjohnston/pace/main/install.ps1 | iex
```

You can also build from source with Cargo.

```sh
cargo install --git https://github.com/mattpjohnston/pace pace-cli --locked
```

## Quickstart

Launch `pace` from your Applications menu or tray. Signed-in local CLIs (Claude Code, Codex, Gemini `agy`, GitHub Copilot via `gh`, OpenCode, and Grok) detect automatically. When no providers return telemetry yet, the popover shows setup actions.

- **Install `pace` CLI.** Add a `pace` symlink in `/opt/homebrew/bin`, `/usr/local/bin`, or `~/.local/bin` on macOS `.dmg` installs.
- **Launch at login.** Toggle startup behavior during onboarding or later in **Settings**.

From a terminal, use these commands to inspect allowances, follow a warning reference, and diagnose local tools.

```sh
# Launch the interactive TUI (prints a single-line summary when not in a TTY)
pace

# Force a blocking live probe instead of serving cached status
pace status --fresh

# Emit structured health diagnostics
pace doctor --json

# Inspect a retained warning reference without probing live
pace inspect obs-0123456789ab
pace inspect obs-0123456789ab --json

# Inspect detected local tools and integration snippets
pace setup

# Launch the tray and popover desktop app
pace gui
```

Pass `--verbose` or set `PACE_LOG` when you want warning or debug logs. Default CLI runs keep stderr quiet unless an error occurs.

For scripts and external callers consuming structured output, see the [allowance JSON contract](docs/allowance-json-contract.md) for the versioned `pace status --format json` schema.

## Bar, prompt, and systemd integrations

Print copy-paste snippets with `pace setup`.

```sh
pace setup --waybar     # ~/.config/waybar/config.jsonc ("custom/pace")
pace setup --tmux       # ~/.tmux.conf status-right + 30s refresh
pace setup --starship   # ~/.config/starship.toml ([custom.pace])
pace setup --systemd    # ~/.config/systemd/user/pace.service
```

Supported `pace status --format <FMT>` outputs are `text`, `waybar`, `tmux`, `starship`, and `json`.

For local token usage and API-equivalent spend, `pace spend` (and its `pace usage` alias) accepts `--format <text|json>` (with `--json` as shorthand for `--format json`).

For scriptable preflight checks, `pace status` also accepts optional `--fail-on <exhausted|hot|degraded|stale>` and `--max-used-pct <1..=100>`, returning exit code `3` when tripped while still printing stdout intact (see [docs/allowance-json-contract.md](docs/allowance-json-contract.md#preflight-exit-codes)).

### Environment variables

- **`NO_COLOR=1`** — Follows [no-color.org](https://no-color.org/): any non-empty value disables ANSI colors in `pace tui`, CLI help and errors, verbose/`PACE_LOG` stderr logs, and tmux `#[fg=...]` directives in `pace status --format tmux` while keeping all text and warning markers (`!`, `x`, `~`, `?`). An unset or empty `NO_COLOR=""` preserves color. Because `tmux` evaluates `#(pace status --format tmux)` in the tmux server environment rather than your shell's environment, set `NO_COLOR` on the tmux server (`tmux set-environment -g NO_COLOR 1` or `set-environment -g NO_COLOR 1` in `~/.tmux.conf`) or inline in `status-right` (`#(NO_COLOR=1 pace status --format tmux)`).
- **`PACE_NO_BACKGROUND_REFRESH=1`** — Disables detached background refreshes (`pace __refresh`) triggered on stale ambient `pace status` cache hits (useful in ephemeral scripts, CI, or restricted shells).
- **`PACE_LOG`** - Controls stderr diagnostic log filtering (for example `PACE_LOG=info`); `--verbose` enables `info` logs without modifying the environment.

## Updating

Updates are owned by your install method so the CLI and desktop binaries stay aligned:

- **macOS Homebrew:** `brew upgrade --cask mattpjohnston/tap/pace`
- **Linux packages:** install the newer `.rpm`, `.deb`, or `.AppImage` from [Releases](https://github.com/mattpjohnston/pace/releases)
- **Windows:** run the newer `.exe` or `.msi` installer from [Releases](https://github.com/mattpjohnston/pace/releases)
- **Standalone CLI:** re-run `install.sh` / `install.ps1` or `cargo install --git https://github.com/mattpjohnston/pace pace-cli --locked`

## Design and progressive disclosure

- **Rectilinear quota bars.** Each window renders consumed quota against an elapsed-time band and a vertical pace tick (`│`). When reset timing is unavailable and usage is under 100%, `pace` reports `PaceStatus::Unknown` instead of guessing. At 100% usage, `pace` reports `PaceStatus::Exhausted` even without reset timing.
- **Three layers of detail.** Layer 0 shows the single limiting allowance (`pace status`, tray, Waybar, tmux, Starship). Layer 1 fits connected providers in a continuous `376px` list (`plan`, `quota bar`, `% + reset`, `verdict`). Layer 2 opens the inline trace drawer (`Tab` or `i` in TUI, `[w]` to jump to the active warning, click a row or the header warning in GUI) and **Settings**.
- **Typography and color.** Names, filters, controls, and verdicts use self-hosted Geist Sans (`apps/gui/public/fonts/geist.woff2`, licensed under `OFL-geist.txt`). Quota and reset readings use self-hosted Paper Mono (`apps/gui/public/fonts/paper.woff2`, licensed under `OFL.txt`) with reserved right-aligned columns. Healthy bars stay monochrome. Amber (`▲`) and crimson (`×`) mark only `BurningHot`, `Exhausted`, and `Degraded` states.

## Provider capabilities and privacy

`pace` limits credential access and enforces a source-level secret-file ban in `xtask`. It never reads `auth.json`, `.env`, or browser cookie databases, and it never writes tokens to CLI arguments, logs, or persisted caches.

| Provider | Primary source | Reset timing | Local attribution | Known limits |
| --- | --- | --- | --- | --- |
| Claude (`claude-pro`) | Fresh local status-line cache (`~/.cache/pace/claude-statusline.json`) for quota meters, plus read-only OAuth usage query using Claude Code's existing local token via stdin-piped `curl --disable --config -` (every 5 minutes for meters when status-line is stale, or every 15 minutes even when status-line is fresh to check reset tokens) | `5h` and `7d` when returned | `~/.claude/projects` (mtime-filtered, `message.id` deduplicated) | OAuth endpoint rate limits apply; non-secret cache is held for 5-15 minutes |
| Google AI (`google-ultra`) | `agy usage --json`, fallback `~/.gemini/usage_cache.json` or `usage.json` | `5h` and `7d` when returned (`Gemini` and `Claude & GPT` pools; surfaces `banked_resets` when returned) | None in CLI output | `Claude & GPT` pools can report `resets_in_secs: null` (`PaceStatus::Unknown`) |
| ChatGPT (`chatgpt-plus`) | `codex app-server` (`account/rateLimits/read`), fallback `~/.codex/sessions/**/rollout-*.jsonl` | `5h` and `7d` when returned (surfaces `rateLimitResetCredits` when returned) | Rollout model attribution | Slow app-server calls fall back to recent rollout logs |
| OpenCode (`opencode-go`) | `opencode stats --days 7 --json --models --cost` with `~/.cache/opencode/allowance.json` or `usage.json` | Only when supplied by local file | Yes (7-day stats) | Upstream CLI quota endpoint tracked in Issue `#2` |
| Grok (`grok-ultra`) | `grok usage --json`, fallback `usage.json` | Only when returned (surfaces optional reset-token fields when present in local responses) | None in CLI output | CLI timeouts can delay `--fresh` probes |
| GitHub Copilot (`github-copilot`) | Read-only `gh api copilot_internal/user`, fallback `usage.json` | Calendar monthly reset when returned (`Premium`, plus `Chat`/`Completions`/`AI Credits` when metered) | `~/.copilot/session-state/*/events.jsonl` and optional `~/.copilot/otel/**/*.jsonl` | Cached non-secret for 5 minutes; never reads `hosts.yml` or token files |
| Kimi (`kimi`, optional) | Zero-secret local session logs (`~/.kimi/sessions`, `~/.kimi-code/sessions`), fallback `usage.json` or local budget; opt-in Moonshot balance API (`.ai` USD or `.cn` CNY) via `pace auth set kimi` | Local budget window when configured; non-recurring credit balance when API key is stored | `wire.jsonl` (`StatusUpdate` lines only; no prompt text retained) plus bounded `state.json`/`metadata.json` (`work_dir`/`cwd` basename, `model`) | Omitted when absent; never reads `config.toml` or auth files |
| OpenRouter (`openrouter`, optional) | Opt-in read-only HTTPS balance API (`/api/v1/key`, `/api/v1/credits`) via `pace auth set openrouter` (key stored strictly in OS secret store) | Key limit reset cadence when returned; non-recurring balance otherwise | None | Omitted when absent; stdin-piped `curl --disable --config -`; non-management `/credits` 403/404 falls back to verified key note |
| DeepSeek (`deepseek`, optional) | Opt-in read-only HTTPS balance API (`api.deepseek.com/user/balance`) via `pace auth set deepseek` (key stored strictly in OS secret store) | Non-recurring credit balance (`USD` and `CNY` reported independently, never summed) | None | Omitted when absent; stdin-piped `curl --disable --config -` |
| Aider (`aider`, optional) | Zero-secret `~/.aider/analytics.jsonl` (preferred) or `~/.config/aider/analytics.jsonl`, fallback `usage.json` or local budget | Local budget window when configured | `message_send` events (`time`, `main_model`, `prompt_tokens`, `completion_tokens`, optional `cost`) | Enable with `--analytics-log ~/.aider/analytics.jsonl`; never reads `.aider.conf.yml` or `.env` |
| Cursor (`cursor`, optional) | Zero-secret presence (`~/.cursor`, `~/.config/Cursor`, `Library/Application Support/Cursor`) plus optional JSONL export (`~/.cache/pace/cursor-usage.jsonl` preferred or `~/.cursor-usage-tracker/logs/usage-tokens.jsonl`) | Local budget window when configured | Optional JSONL export (`timestamp`, `model`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_creation_tokens`, optional `cost_usd`) | Intentionally never reads Cursor's credential-bearing local database or `storage.json` |

## Roadmap

Planned work and pending scope decisions live in [ROADMAP.md](ROADMAP.md).

## Development

Enable the repository Git hooks once after cloning.

```sh
git config core.hooksPath .githooks
```

The pre-push hook runs `cargo xtask check`. Before review, run the full suite, including browser tests, and the online audit:

```sh
./scripts/check
pnpm --dir apps/gui audit --audit-level=high
```
