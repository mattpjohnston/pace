# Security and threat model

Pace runs as an ordinary local user reading local allowance metadata, optional read-only provider CLI outputs, and optional isolated provider WebView sessions. It has no Pace-hosted cloud backend or telemetry upload.

## Outbound network requests

Pace only contacts upstream endpoints when the corresponding feature is enabled or invoked:

- **Signed-in provider web connectors** (`apps/desktop/src/web_connectors.rs`): Claude (`claude.ai`), ChatGPT (`chatgpt.com`), Grok (`grok.com`), Gemini (`gemini.google.com`), and OpenCode (`opencode.ai`), plus their allowlisted OAuth and challenge hosts.
- **Claude OAuth usage API** (`crates/providers/src/claude_pro.rs`): `GET https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1` via stdin-piped `curl --disable -K -`.
- **GitHub Copilot and provider CLIs:** read-only `gh api copilot_internal/user` (`crates/providers/src/github_copilot.rs`) and installed provider CLIs (`codex app-server`, `agy usage --json`, `grok usage --json`, `opencode stats`), which may contact their respective vendors using the user's existing CLI authentication.
- **Release update checks:** `https://github.com/mattpjohnston/pace/releases/latest/download/release-manifest.json` and tag-scoped release downloads over HTTPS with size caps on the `curl` path (`crates/providers/src/update.rs`), plus Tauri's in-app updater checking `releases/latest/download/latest.json` (`apps/desktop/tauri.conf.json`).

## In-scope threats and boundaries

1. **Minimal credential exposure (enforced by `cargo xtask arch` secret-file ban):**
   - Provider adapters may inspect local config directory presence, invoke read-only local quota commands (`agy usage --json`, `codex app-server` `account/rateLimits/read`, `opencode stats`, `grok usage --json`, `gh api copilot_internal/user`), and parse non-secret usage/session metadata (`*.jsonl`, `workspace.yaml`, `claude-statusline.json`, `usage.json`, `allowance.json`, `~/.cache/pace/web-telemetry/`, `~/.cache/pace/allowance-history.json`).
   - Sole audited local token exception: `crates/providers/src/claude_pro.rs` reads Claude Code's existing local OAuth access token (`~/.claude/.credentials.json` or macOS Keychain `Claude Code-credentials`) strictly read-only to query the Anthropic usage endpoint above via stdin-piped `curl --disable -K -`.
   - Never pass tokens in CLI arguments, never log or persist tokens, never read `~/.config/gh/hosts.yml`, `apps.json`, `auth.json`, `.env`, or external browser cookie databases.
2. **Isolated desktop web-account connectors (`apps/desktop/src/web_connectors.rs`):**
   - Five shipped providers (Claude, ChatGPT, Grok, Gemini, and OpenCode) use dedicated per-provider WebView profiles via `.data_directory(...)` and distinct `profile_identifier` values so session cookies stay isolated from each other and from the user's main browser.
   - Navigation is restricted by per-provider host allowlists (`on_navigation` checking `allowed_auth_hosts`, `allowed_popup_verification_hosts`, and `allowed_embedded_hosts`); popups and primary views deny unapproved origins.
   - Injected extractors perform same-origin credentialed `fetch` calls inside each signed-in provider WebView (including `/api/organizations` on `claude.ai`, `/api/auth/session` and `/backend-api/wham/rate-limit-reset-credits` using the returned session `accessToken` as a Bearer header in-memory on `chatgpt.com`, `/rest/rate-limits` on `grok.com`, and `https://opencode.ai/console/api/orgs` on `opencode.ai`). Only parsed, non-secret quota telemetry is written to `~/.cache/pace/web-telemetry/`.
   - Disconnecting a connector (`disconnect_provider`) destroys OAuth popups, queues `clear_all_browsing_data()`, and removes persisted session state, web telemetry, and persisted web allowance history entries from `~/.cache/pace/allowance-history.json` (tracking incomplete cleanups with attention markers rather than silently ignoring them).
3. **Signed desktop updates and packaging (`apps/desktop`):**
   - Tauri updater requires `requireSignedVersion = true` and a valid minisign `PACE_UPDATER_PUBKEY` (verified in CI overlay checks); release artifacts publish `SHA256SUMS.txt`.
4. **Architecture and supply-chain gates:**
   - Strict `pace-core` dependency allowlist and purity scan, reasoned lint suppressions (`cargo xtask arch` requires a reason of at least 6 characters), workspace `clippy::pedantic = "deny"`, `deny.toml` (`cargo deny check` on root and `apps/desktop`), `cargo machete`, `pnpm audit --audit-level=high`, `knip`, and `gitleaks`.
5. **Tier C custom local command plugins (`crates/providers/src/custom_plugins.rs`) and optional future browser extension:**
   - Custom plugins require explicit opt-in in `<config_dir>/pace/providers.toml` (`schema_version = 1`, `enabled = true`, default `false`). When `providers.toml` is missing, automatic custom-plugin execution runs zero external commands (built-in probes and explicit `pace providers test` operate separately).
   - Config loading rejects symlinks and non-regular files via `verify_real_subdirs_existing` and `open_regular_file_nofollow`, rejects Unix group- or world-writable `<config_dir>/pace` or `providers.toml` (`mode & 0o022 != 0`; `0700`/`0600` recommended), enforces `64 KiB` config and live-read stdout caps (`16 KiB` stderr cap), clamps unsigned `timeout_ms` to `100..=15_000`, caps enabled plugins at `16`, reserves the `plugins` slug, enforces strict UTF-8 and object-only `pace_provider_v1` JSON (no arrays, duplicate keys, or unknown fields), runs `command` strictly as an argv vector (no shell; rejects `.bat`/`.cmd` on Windows), scopes `--fixture-dir` runs of `pace providers test` to fixture `HOME`/`XDG_*`/watchdog dirs, never echoes raw TOML/JSON parser errors or raw stdout/stderr, and derives `plugins_fingerprint` from the same bounded read plus Unix mode bits. Note that config permission checks do not sandbox trusted plugin executables, which run with the current user's inherited permissions and network capability. See [docs/custom-providers.md](custom-providers.md).
   - An optional future MV3 browser extension (`#7`) requires explicit account scoping, source precedence, and revocation controls.

## Out of scope

- Compromised local OS user account with direct access to local credentials, Keychain, isolated WebView profile directories, or process memory.
- Security of upstream AI providers' billing, auth APIs, or web consoles beyond Pace's read-only queries and host allowlists.
- Enforcing hard spend caps or preventing clients from calling provider APIs (Pace is a monitor, not a proxy).

## Reporting

Report security issues privately to the repository owner without attaching tokens, raw session logs, WebView profile directories, or local credential files.
