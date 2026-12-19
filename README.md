# pace

`pace` is a fast AI quota pacing monitor for macOS, Linux, and Windows. One unified app bundles the `pace-desktop` menu-bar/tray popover with the lightweight `pace` CLI and terminal UI, tracking **Claude Pro**, **Google Ultra**, **ChatGPT Plus**, **OpenCode Go**, and **Grok Ultra** from local, non-secret telemetry.

## Install

### Desktop + CLI (recommended)

Every native installer bundles both `pace-desktop` (system tray & popover) and `pace` (CLI, TUI, and status-bar helpers):

- **macOS (Apple Silicon & Intel):**
  ```sh
  brew install --cask mattpjohnston/tap/pace
  xattr -cr /Applications/pace.app
  open -a pace
  ```
  *(Or download `pace_<version>_aarch64.dmg` / `x64.dmg` from [Releases](https://github.com/mattpjohnston/pace/releases), drag `pace.app` into **Applications**, run `xattr -cr /Applications/pace.app`, and open `pace`.)*
- **Fedora / RHEL (`.rpm`):**
  ```sh
  sudo dnf install ./pace-<version>-1.x86_64.rpm
  systemctl --user enable --now pace
  ```
- **Ubuntu / Debian (`.deb`):**
  ```sh
  sudo apt install ./pace_<version>_amd64.deb
  systemctl --user enable --now pace
  ```
- **Linux AppImage:** Make the `.AppImage` executable and run it directly.
- **Windows:** Run `pace_<version>_x64-setup.exe` (adds `pace` to your User `PATH` automatically) or `pace_<version>_x64_en-US.msi`.

### Headless Linux / macOS CLI-only

Zero WebKit/GTK dependencies (`~3ms` cached shell-prompt runs):

```sh
curl -fsSL https://raw.githubusercontent.com/mattpjohnston/pace/main/install.sh | sh
```

Or build from source with Cargo:

```sh
cargo install --git https://github.com/mattpjohnston/pace pace-cli --locked
```

## Quickstart

Launch `pace` from your Applications menu / tray — local CLIs (Claude Code, Codex, Gemini `agy`, OpenCode, and Grok) auto-detect automatically once signed in locally. When no providers have telemetry yet, the popover opens with **1-click setup** for:

- **Sign in to web accounts** (for Claude, ChatGPT, OpenCode Go, Grok, and Gemini desktop/web users without CLI installs — opens an isolated in-app sign-in window that stores only non-secret quota telemetry in `~/.cache/pace/web-telemetry/` with 1-click **Disconnect** to clear its isolated browsing session)
- **Install `pace` CLI** (adds a `pace` symlink to `/opt/homebrew/bin`, `/usr/local/bin`, or `~/.local/bin` on macOS `.dmg` installs)
- **Launch at login** (also configurable anytime from **Setup & Preferences** in the tray menu or Inspector)

Prefer the terminal or headless setup? Use the CLI directly:

```sh
# 1. Inspect detected local AI tools and recommended integrations
pace setup

# 2. Wire Claude Code's statusLine hook cleanly into ~/.claude/settings.json
pace setup --claude

# 3. Launch the interactive TUI (or run `pace` in any terminal)
pace

# 4. Launch the tray & popover desktop GUI
pace gui

# 5. Diagnose provider paths and health
pace doctor
```

In a non-TTY context (scripts, bars, prompts), running `pace` with no arguments prints the single-line bottleneck summary automatically. Pass `--fresh` to `pace status` to bypass the 30-second local cache.

## Bar, Prompt & Systemd Integrations

Print copy-paste snippets with `pace setup`:

```sh
pace setup --waybar     # ~/.config/waybar/config.jsonc ("custom/pace")
pace setup --tmux       # ~/.tmux.conf status-right + 30s refresh
pace setup --starship   # ~/.config/starship.toml ([custom.pace])
pace setup --systemd    # ~/.config/systemd/user/pace.service
```

Supported `pace status --format <FMT>` outputs: `text`, `waybar`, `tmux`, `starship`, `json`.

## Updating

`pace` uses a single update owner per install method so CLI and desktop binaries stay in sync.

```sh
# Check whether a newer GitHub Release exists
pace update --check

# Update a standalone CLI binary installed with install.sh (verifies SHA-256)
pace update
```

When `pace` is owned by Cargo, Homebrew, `.rpm`, `.deb`, `.dmg`, or Windows installers, `pace update` leaves the files untouched and prints the matching upgrade command or release link. `pace doctor`, the tray menu, and the desktop Inspector surface neutral update notices on a 24-hour cache (`pace status` skips remote update checks). Set `PACE_NO_UPDATE_CHECK=1` to disable update checks.

On **Windows NSIS** and **Linux AppImage** desktop installs, releases signed with Tauri's updater key enable an explicit **"Install vX.Y.Z & Restart"** tray item and **"Install & Restart"** Inspector action that verify `latest.json` signatures inside the Rust backend before applying the update (macOS `.dmg`, `.deb`, `.rpm`, Windows `.msi`, and Homebrew Cask remain owned by their installer/package manager). Releases built without `PACE_UPDATER_PUBKEY` / `TAURI_SIGNING_PRIVATE_KEY` default cleanly to neutral update links.

To enable signed in-app desktop updates on future GitHub releases:

```sh
cargo tauri signer generate -w ~/.tauri/pace-updater.key
# Store ~/.tauri/pace-updater.key as GitHub Actions secret TAURI_SIGNING_PRIVATE_KEY
# (and TAURI_SIGNING_PRIVATE_KEY_PASSWORD if passphrase-protected), and store the
# printed public key string as GitHub Actions repository variable PACE_UPDATER_PUBKEY.
```

## Why `pace`

- **At-a-glance pacing:** Uses Stephen Few bullet graphs to mark elapsed window time with a vertical pace tick (`│`), showing immediately whether current burn stays on pace or will exhaust before reset (`out in ~46m`). Missing reset timestamps report `PaceStatus::Unknown` rather than guessing.
- **Calm visual hierarchy:** Layer 0 surfaces only the highest-pressure bottleneck (`pace status`); Layer 1 caps each provider at 4 chunks (`plan`, `bullet bar`, `% + reset`, `verdict`); Layer 2 holds sparklines and project/model attribution (`Tab` or `i` in TUI, click row in GUI).
- **Exception-only color:** Healthy providers render monochrome. Amber (`!`) and crimson (`×`) appear only for `BurningHot`, `Exhausted`, and `Degraded` states.

## Tier-1 providers & privacy

`pace` minimizes credential exposure and enforces a source-level secret-file ban in `xtask` (never reading `auth.json`, `.env`, or browser cookie databases, and never passing tokens in CLI arguments, logs, or persisted caches):

1. **Claude Pro (`claude-pro`):** Prefers fresh local `rate_limits` captured by the optional `pace hook claude-statusline` (`~/.cache/pace/claude-statusline.json` or `~/.cache/rex-quota/claude-statusline.json`), and otherwise reuses Claude Code's existing local OAuth access token (`~/.claude/.credentials.json` or macOS Keychain `Claude Code-credentials`) strictly read-only to query `GET https://api.anthropic.com/api/oauth/usage` via stdin-piped `curl --disable --config -` (cached non-secret for 5 minutes), enriched with mtime-filtered, `message.id`-deduplicated attribution from `~/.claude/projects`.
2. **Google Ultra (`google-ultra`):** Queries `agy usage --json` (reporting `Gemini` and `3P` pools), falling back to `~/.gemini/usage_cache.json` or `usage.json`.
3. **ChatGPT Plus (`chatgpt-plus`):** Queries `codex app-server` (`account/rateLimits/read`), falling back to recent `~/.codex/sessions/**/rollout-*.jsonl` files for `token_count.rate_limits` (`5h` and `7d`) and model attribution.
4. **OpenCode Go (`opencode-go`):** Combines `opencode stats --days 7 --json --models --cost` attribution with `~/.cache/opencode/allowance.json`, `usage.json`, or an optional isolated in-app web sign-in.
5. **Grok Ultra (`grok-ultra`):** Queries `grok usage --json` when signed in, falling back to `usage.json` or an optional isolated in-app web sign-in.

## Development

Enable the repository hooks once after cloning:

```sh
git config core.hooksPath .githooks
```

Run the full verification suite:

```sh
cargo xtask check                 # fmt, arch/DAG, secret ban, ts-rs sync, clippy, tests, Z3 proofs (5 theorems), 23 eval probes, SolidJS checks
pnpm --dir apps/gui e2e           # Playwright E2E tests
pnpm --dir apps/gui audit --audit-level=high
```
