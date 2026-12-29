# Security and threat model

Pace runs as an ordinary local user reading local allowance metadata, optional read-only provider CLI outputs, and optional isolated provider WebView sessions. It has no Pace-hosted cloud backend or telemetry upload.

## Outbound network requests

Pace only contacts upstream endpoints when the corresponding feature is enabled or invoked:

- **Signed-in provider web connectors** (`apps/desktop/src/web_connectors.rs`): Claude (`claude.ai`), ChatGPT (`chatgpt.com`), Grok (`grok.com`), Gemini (`gemini.google.com`), and OpenCode (`opencode.ai`), plus their allowlisted OAuth and challenge hosts.
- **Claude OAuth usage API** (`crates/providers/src/claude_pro.rs`): `GET https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1` via shared stdin-piped `curl --disable -K -` (`crates/providers/src/http_curl.rs`).
- **Opt-in Tier B credit/balance APIs:** user-supplied API keys stored strictly in the OS secret store (`pace auth set|list|delete`, `crates/providers/src/secret_store.rs`) are queried by `crates/providers/src/openrouter.rs`, `crates/providers/src/moonshot_api.rs`, and `crates/providers/src/deepseek.rs` (shared helpers in `crates/providers/src/tier_b_balance.rs`) solely via read-only `GET` requests over stdin-piped `curl --disable -K -` to `https://openrouter.ai/api/v1/key`, `https://openrouter.ai/api/v1/credits`, `https://api.moonshot.ai/v1/users/me/balance`, `https://api.moonshot.cn/v1/users/me/balance`, and `https://api.deepseek.com/user/balance`.
- **GitHub Copilot and provider CLIs:** read-only `gh api copilot_internal/user` (`crates/providers/src/github_copilot.rs`) and installed provider CLIs (`codex app-server`, `agy usage --json`, `grok usage --json`, `opencode stats`), which may contact their respective vendors using the user's existing CLI authentication.
- **Release update checks:** `https://github.com/mattpjohnston/pace/releases/latest/download/release-manifest.json` and tag-scoped release downloads over HTTPS with size caps on the `curl` path (`crates/providers/src/update.rs`), plus Tauri's in-app updater checking `releases/latest/download/latest.json` (`apps/desktop/tauri.conf.json`).

## In-scope threats and boundaries

1. **Minimal credential exposure (`cargo xtask arch` scans source files for `.credentials.json`, `auth.json`, `oauth_creds.json`, `credentials.json`, `state.vscdb`, and `.env`):**
   - Provider adapters may inspect local config directory presence, invoke read-only local quota commands (`agy usage --json`, `codex app-server` `account/rateLimits/read`, `opencode stats`, `grok usage --json`, `gh api copilot_internal/user`), and parse non-secret usage/session metadata (`*.jsonl`, `workspace.yaml`, `claude-statusline.json`, `usage.json`, `allowance.json`, `~/.cache/pace/web-telemetry/`, `~/.cache/pace/allowance-history.json`).
   - Sole audited local token exception: `crates/providers/src/claude_pro.rs` reads Claude Code's existing local OAuth access token (`~/.claude/.credentials.json` or macOS Keychain `Claude Code-credentials`) strictly read-only to query the Anthropic usage endpoint above via stdin-piped `curl --disable -K -`.
   - Opt-in Tier B OS secret-store balance adapters (`crates/providers/src/secret_store.rs`, `crates/providers/src/http_curl.rs`, `crates/providers/src/tier_b_balance.rs`, `crates/providers/src/openrouter.rs`, `crates/providers/src/moonshot_api.rs`, `crates/providers/src/deepseek.rs`, `pace auth set|list|delete`): store user-provided API keys for `OpenRouter`, `Moonshot/Kimi`, and `DeepSeek` solely in the platform secret store under service `pace-api-key` (`secret-tool` stdin on Linux, `security -i` stdin on macOS, Win32 `CredWriteW`/`CredReadW`/`CredDeleteW` over PowerShell stdin on Windows). `pace auth set` reads keys only from piped stdin or a no-echo TTY prompt (never argv). `<config_dir>/pace/auth-index.json` stores only non-secret slot metadata (`provider_id`, lowercase `account_label`, optional Kimi `region`, `updated_at_unix_secs`, monotonic `revision`) under an advisory lock with symlink checks, Unix `0o600` file permissions, and default per-user ACLs / Windows Credential Manager isolation on Windows. Non-secret per-slot balance and backoff caches live under `<cache_dir>/pace/{openrouter,moonshot,deepseek}-{balance,backoff}.json` (keyed by SHA-256 credential-generation digests with zero key material, `0o600` on Unix, symlink-checked, `64 KiB` read cap).
   - Never pass tokens or keys in CLI arguments, never log tokens or keys, never persist tokens or keys outside the approved OS secret store, never read `~/.config/gh/hosts.yml`, `apps.json`, `auth.json`, `oauth_creds.json`, `credentials.json`, `.env`, `state.vscdb`, or external browser cookie databases.
2. **Isolated desktop web-account connectors (`apps/desktop/src/web_connectors.rs`):**
   - Five shipped providers (Claude, ChatGPT, Grok, Gemini, and OpenCode) use dedicated per-provider WebView profiles via `.data_directory(...)` and distinct `profile_identifier` values so session cookies stay isolated from each other and from the user's main browser.
   - Navigation is restricted by per-provider host allowlists (`on_navigation` checking `allowed_auth_hosts`, `allowed_popup_verification_hosts`, and `allowed_embedded_hosts`); popups and primary views deny unapproved origins.
   - Injected extractors perform same-origin credentialed `fetch` calls inside each signed-in provider WebView (including `/api/organizations` on `claude.ai`, `/api/auth/session` and `/backend-api/wham/rate-limit-reset-credits` using the returned session `accessToken` as a Bearer header in-memory on `chatgpt.com`, `/rest/rate-limits` on `grok.com`, and `https://opencode.ai/console/api/orgs` on `opencode.ai`). Only parsed, non-secret quota telemetry is written to `~/.cache/pace/web-telemetry/`.
   - Disconnecting a connector (`disconnect_provider`) destroys OAuth popups, queues `clear_all_browsing_data()`, and removes persisted session state, web telemetry, and persisted web allowance history entries from `~/.cache/pace/allowance-history.json` (tracking incomplete cleanups with attention markers rather than silently ignoring them).
3. **Signed desktop updates and packaging (`apps/desktop`):**
   - Tauri updater requires `requireSignedVersion = true` and a valid minisign `PACE_UPDATER_PUBKEY` (verified in CI overlay checks); release artifacts publish `SHA256SUMS.txt`.
4. **Architecture and supply-chain gates:**
   - Strict `pace-core` dependency allowlist and purity scan, reasoned lint suppressions (`cargo xtask arch` requires a reason of at least 6 characters), workspace `clippy::pedantic = "deny"`, `deny.toml` (`cargo deny check` on root and `apps/desktop`), `cargo machete`, `pnpm audit --audit-level=high`, `knip`, and `gitleaks`.
5. **Custom adapters and optional future browser extension:**
   - Custom command adapters require explicit opt-in security review before addition. An optional future MV3 browser extension (`#7`) requires explicit account scoping, source precedence, and revocation controls.

## Out of scope

- Compromised local OS user account with direct access to local credentials, Keychain, isolated WebView profile directories, or process memory.
- Security of upstream AI providers' billing, auth APIs, or web consoles beyond Pace's read-only queries and host allowlists.
- Enforcing hard spend caps or preventing clients from calling provider APIs (Pace is a monitor, not a proxy).

## Reporting

Report security issues privately to the repository owner without attaching tokens, raw session logs, WebView profile directories, or local credential files.
