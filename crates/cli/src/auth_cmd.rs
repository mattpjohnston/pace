use pace_core::{ProviderId, SecretStore};
use pace_providers::budgets::ensure_real_subdirs;
use pace_providers::secret_store::{
    AUTH_INDEX_FILE_NAME, AUTH_SUPPORTED_PROVIDERS, ApiRegion, AuthIndex, AuthIndexEntry,
    AuthIndexLoad, MAX_API_KEY_BYTES, MAX_AUTH_INDEX_FILE_BYTES, load_auth_index_from_dir,
    save_auth_index_to_dir, validate_account_label, validate_and_normalize_secret,
    validate_auth_provider, validate_region_for_provider, with_auth_index_lock,
};
use pace_tui::format::{display_width, fit_column};
use std::io::{IsTerminal as _, Read, Write as _};
use std::path::{Path, PathBuf};

const INVALID_ACCOUNT_MSG: &str =
    "invalid account label (expected 1..=64 chars matching [a-z0-9][a-z0-9._@-]*)";

fn invalid_api_key_msg() -> String {
    format!(
        "invalid API key (must be 1..={MAX_API_KEY_BYTES} printable non-whitespace ASCII chars)"
    )
}

/// Error returned while reading an API key from stdin or an interactive terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretInputError {
    /// User pressed Ctrl-C during interactive TTY entry (maps to exit code `130`).
    Cancelled,
    /// Input could not be read or failed validation (redacted message).
    Failed(String),
}

/// Returns the comma-separated list of provider slugs supporting OS-secret-store API keys.
#[must_use]
pub fn supported_auth_provider_slugs_help() -> String {
    AUTH_SUPPORTED_PROVIDERS
        .iter()
        .map(ProviderId::cli_slug)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parses and validates a provider slug for `pace auth`.
///
/// # Errors
///
/// Returns an error if `raw` is unknown or not in [`AUTH_SUPPORTED_PROVIDERS`].
pub fn parse_auth_provider(raw: &str) -> Result<ProviderId, String> {
    let provider = ProviderId::from_cli_slug_or_alias(raw).ok_or_else(|| {
        format!(
            "unknown provider `{raw}` (supported: {})",
            supported_auth_provider_slugs_help()
        )
    })?;
    validate_auth_provider(provider).map_err(|_| {
        format!(
            "provider `{}` does not support API key auth (supported: {})",
            provider.cli_slug(),
            supported_auth_provider_slugs_help()
        )
    })?;
    Ok(provider)
}

/// Normalizes and validates an account label for `pace auth`.
///
/// # Errors
///
/// Returns an error if `raw` is empty, oversized, starts with a non-alphanumeric, or has invalid chars.
pub fn parse_auth_account(raw: &str) -> Result<String, String> {
    validate_account_label(raw).map_err(|_| INVALID_ACCOUNT_MSG.to_owned())
}

/// Parses an optional `--region` flag and enforces that it is only used with `kimi`.
///
/// # Errors
///
/// Returns an error if the region token is unrecognized or supplied for a non-Kimi provider.
pub fn parse_auth_region(
    provider: ProviderId,
    raw: Option<&str>,
) -> Result<Option<ApiRegion>, String> {
    let region = match raw {
        Some(value) => Some(
            ApiRegion::parse_str(value)
                .ok_or_else(|| format!("invalid region `{value}` (expected `global` or `cn`)"))?,
        ),
        None => None,
    };
    validate_region_for_provider(provider, region)?;
    Ok(region)
}

/// Reads and validates an API key from any bounded reader (used for piped stdin and tests).
///
/// # Errors
///
/// Returns a redacted error if reading fails, payload exceeds [`MAX_API_KEY_BYTES`], UTF-8 is
/// invalid, or the key fails validation.
pub fn read_secret_from_reader<R: Read>(reader: R) -> Result<String, String> {
    let max_read = MAX_API_KEY_BYTES.saturating_add(2);
    let mut buf = Vec::new();
    reader
        .take(u64::try_from(max_read.saturating_add(1)).unwrap_or(u64::MAX))
        .read_to_end(&mut buf)
        .map_err(|_| "failed to read API key from input".to_owned())?;
    if buf.len() > max_read {
        return Err(format!("API key input exceeds {MAX_API_KEY_BYTES} bytes"));
    }
    let raw =
        std::str::from_utf8(&buf).map_err(|_| "API key input is not valid UTF-8".to_owned())?;
    validate_and_normalize_secret(raw).map_err(|_| invalid_api_key_msg())
}

#[cfg(unix)]
struct TermiosGuard<'a> {
    stdin: &'a std::io::Stdin,
    original: rustix::termios::Termios,
}

#[cfg(unix)]
impl Drop for TermiosGuard<'_> {
    fn drop(&mut self) {
        let _ = rustix::termios::tcsetattr(
            self.stdin,
            rustix::termios::OptionalActions::Now,
            &self.original,
        );
    }
}

#[cfg(unix)]
fn read_secret_from_tty(provider: ProviderId, account: &str) -> Result<String, SecretInputError> {
    use rustix::termios::{LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr};
    use std::os::fd::AsFd as _;

    let stdin = std::io::stdin();
    let original = tcgetattr(&stdin).map_err(|_| {
        SecretInputError::Failed(
            "unable to inspect terminal mode; pipe key via stdin instead".to_owned(),
        )
    })?;
    let mut raw_mode = original.clone();
    // Disable ECHO, ICANON, and ISIG so keys never echo, long lines are not truncated by canonical
    // tty limits, and Ctrl-C arrives as byte 0x03 for guaranteed exact Termios restoration.
    raw_mode.local_modes -= LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG;
    raw_mode.special_codes[SpecialCodeIndex::VMIN] = 1;
    raw_mode.special_codes[SpecialCodeIndex::VTIME] = 0;

    tcsetattr(&stdin, OptionalActions::Now, &raw_mode).map_err(|_| {
        SecretInputError::Failed(
            "unable to disable terminal echo; pipe key via stdin instead".to_owned(),
        )
    })?;
    let guard = TermiosGuard {
        stdin: &stdin,
        original,
    };

    eprint!("Enter API key for {} ({account}): ", provider.cli_slug());
    let _ = std::io::stderr().flush();

    let mut bytes = Vec::with_capacity(MAX_API_KEY_BYTES.min(128));
    let mut too_long = false;
    let mut one = [0_u8; 1];
    loop {
        match rustix::io::read(stdin.as_fd(), &mut one) {
            Ok(0) => break,
            Ok(_) => match one[0] {
                0x03 => {
                    eprintln!();
                    drop(guard);
                    return Err(SecretInputError::Cancelled);
                }
                0x04 | b'\r' | b'\n' => break,
                0x7f | 0x08 => {
                    if !too_long {
                        bytes.pop();
                    }
                }
                byte => {
                    if bytes.len() >= MAX_API_KEY_BYTES {
                        too_long = true;
                    } else {
                        bytes.push(byte);
                    }
                }
            },
            Err(rustix::io::Errno::INTR) => {}
            Err(_) => {
                eprintln!();
                drop(guard);
                return Err(SecretInputError::Failed(
                    "failed to read API key from terminal".to_owned(),
                ));
            }
        }
    }
    eprintln!();
    drop(guard);

    if too_long {
        return Err(SecretInputError::Failed(format!(
            "API key input exceeds {MAX_API_KEY_BYTES} bytes"
        )));
    }
    let raw = std::str::from_utf8(&bytes)
        .map_err(|_| SecretInputError::Failed("API key input is not valid UTF-8".to_owned()))?;
    validate_and_normalize_secret(raw).map_err(|_| SecretInputError::Failed(invalid_api_key_msg()))
}

#[cfg(windows)]
fn read_secret_from_tty(provider: ProviderId, account: &str) -> Result<String, SecretInputError> {
    const READ_KEY_SCRIPT: &str = r#"
$orig = [Console]::TreatControlCAsInput
[Console]::TreatControlCAsInput = $true
try {
    $chars = New-Object System.Collections.Generic.List[char]
    $tooLong = $false
    while ($true) {
        $k = [Console]::ReadKey($true)
        if ($k.KeyChar -eq [char]3 -or ($k.Key -eq [ConsoleKey]::C -and ($k.Modifiers -band [ConsoleModifiers]::Control))) { exit 130 }
        if ($k.Key -eq [ConsoleKey]::Enter) { break }
        if ($k.Key -eq [ConsoleKey]::Backspace) {
            if (-not $tooLong -and $chars.Count -gt 0) { $chars.RemoveAt($chars.Count - 1) }
            continue
        }
        if ($k.KeyChar -ne [char]0) {
            if ($chars.Count -ge 1024) { $tooLong = $true } else { $chars.Add($k.KeyChar) }
        }
    }
    if ($tooLong) { exit 3 }
    [Console]::Out.Write((-join $chars))
} finally {
    [Console]::TreatControlCAsInput = $orig
}
"#;
    eprint!("Enter API key for {} ({account}): ", provider.cli_slug());
    let _ = std::io::stderr().flush();
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", READ_KEY_SCRIPT])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|_| {
            SecretInputError::Failed(
                "unable to read hidden TTY input; pipe key via stdin instead".to_owned(),
            )
        })?;
    eprintln!();
    if out.status.code() == Some(130) {
        return Err(SecretInputError::Cancelled);
    }
    if out.status.code() == Some(3) {
        return Err(SecretInputError::Failed(format!(
            "API key input exceeds {MAX_API_KEY_BYTES} bytes"
        )));
    }
    if !out.status.success() {
        return Err(SecretInputError::Failed(
            "unable to read hidden TTY input; pipe key via stdin instead".to_owned(),
        ));
    }
    let raw = std::str::from_utf8(&out.stdout)
        .map_err(|_| SecretInputError::Failed("API key input is not valid UTF-8".to_owned()))?;
    validate_and_normalize_secret(raw).map_err(|_| SecretInputError::Failed(invalid_api_key_msg()))
}

#[cfg(not(any(unix, windows)))]
fn read_secret_from_tty(_provider: ProviderId, _account: &str) -> Result<String, SecretInputError> {
    Err(SecretInputError::Failed(
        "hidden TTY input is unavailable on this platform; pipe key via stdin instead".to_owned(),
    ))
}

/// Reads an API key from piped stdin or a no-echo TTY prompt. Never accepts CLI argument secrets.
///
/// # Errors
///
/// Returns [`SecretInputError::Cancelled`] on Ctrl-C or [`SecretInputError::Failed`] on read or
/// validation errors.
pub fn read_secret_interactive_or_stdin(
    provider: ProviderId,
    account: &str,
) -> Result<String, SecretInputError> {
    if std::io::stdin().is_terminal() {
        read_secret_from_tty(provider, account)
    } else {
        read_secret_from_reader(std::io::stdin().lock()).map_err(SecretInputError::Failed)
    }
}

fn load_editable_auth_index_in_dir(pace_dir: &Path) -> Result<AuthIndex, String> {
    match load_auth_index_from_dir(pace_dir) {
        AuthIndexLoad::Missing => Ok(AuthIndex::default()),
        AuthIndexLoad::Loaded(idx) => Ok(idx),
        AuthIndexLoad::Corrupt(err) => Err(format!(
            "cannot modify corrupt {}: {err}",
            pace_dir.join(AUTH_INDEX_FILE_NAME).display()
        )),
    }
}

struct CleanupReport {
    removed: Vec<&'static str>,
    failed: Vec<String>,
}

fn cleanup_provider_caches(
    cache_pace_dir: Option<&Path>,
    provider: ProviderId,
    account: &str,
) -> CleanupReport {
    let Some(dir) = cache_pace_dir else {
        return CleanupReport {
            removed: Vec::new(),
            failed: Vec::new(),
        };
    };
    let (removed, failed) = pace_providers::invalidate_tier_b_slot_caches(dir, provider, account);
    CleanupReport { removed, failed }
}

fn format_incomplete_cleanup(prefix: &str, report: &CleanupReport) -> String {
    let removed = if report.removed.is_empty() {
        "none".to_owned()
    } else {
        report.removed.join(", ")
    };
    format!(
        "{prefix}, but cache cleanup was incomplete (removed: {removed}; failed: {})",
        report.failed.join("; ")
    )
}

enum PriorSecret {
    Absent,
    Existing(String),
    Unknown,
}

fn format_save_failure_with_cleanup(msg: &str, report: &CleanupReport) -> String {
    if report.failed.is_empty() {
        msg.to_owned()
    } else {
        format_incomplete_cleanup(msg, report)
    }
}

fn recover_after_set_save_failure(
    store: &dyn SecretStore,
    cache_pace_dir: Option<&Path>,
    provider: ProviderId,
    account: &str,
    prior: PriorSecret,
    save_err: &str,
) -> String {
    let report = cleanup_provider_caches(cache_pace_dir, provider, account);
    let msg = match prior {
        PriorSecret::Absent => match store.delete(provider, account) {
            Ok(_) => format!(
                "failed to update {AUTH_INDEX_FILE_NAME} ({save_err}); rolled back new OS secret-store entry"
            ),
            Err(_) => format!(
                "failed to update {AUTH_INDEX_FILE_NAME} ({save_err}); rollback failed and OS secret-store entry may remain"
            ),
        },
        PriorSecret::Existing(prev) => match store.set(provider, account, &prev) {
            Ok(()) => format!(
                "failed to update {AUTH_INDEX_FILE_NAME} ({save_err}); restored previous OS secret-store entry"
            ),
            Err(_) => format!(
                "updated OS secret-store entry, failed to update {AUTH_INDEX_FILE_NAME} ({save_err}), and failed to restore previous entry"
            ),
        },
        PriorSecret::Unknown => format!(
            "updated OS secret-store entry, but failed to update {AUTH_INDEX_FILE_NAME} ({save_err}); prior keyring state was unreadable so existing entry was not deleted"
        ),
    };
    format_save_failure_with_cleanup(&msg, &report)
}

/// Validates and prepares the index, acquires `auth-index.lock` BEFORE mutating `store`, restores
/// or deletes keyring state if saving `auth-index.json` fails, and clears all provider caches.
///
/// # Errors
///
/// Returns an error if validation fails, `config_base`/`subdirs` is symlinked, `auth-index.json`
/// is corrupt, the secret store fails, saving fails, or cache cleanup is incomplete.
#[allow(
    clippy::too_many_arguments,
    reason = "2026-12-29: explicit DI boundaries for isolated CLI unit testing"
)]
pub fn execute_auth_set(
    store: &dyn SecretStore,
    config_base: &Path,
    config_subdirs: &[&str],
    cache_pace_dir: Option<&Path>,
    provider: ProviderId,
    account_raw: &str,
    region: Option<ApiRegion>,
    secret_raw: &str,
    now_secs: u64,
) -> Result<PathBuf, String> {
    validate_auth_provider(provider).map_err(|_| {
        format!(
            "provider `{}` does not support API key auth",
            provider.cli_slug()
        )
    })?;
    let account = parse_auth_account(account_raw)?;
    validate_region_for_provider(provider, region)?;
    let secret = validate_and_normalize_secret(secret_raw).map_err(|_| invalid_api_key_msg())?;

    let pace_dir = ensure_real_subdirs(config_base, config_subdirs)?;
    let config_root = pace_dir
        .parent()
        .ok_or_else(|| "invalid auth config directory".to_owned())?;
    with_auth_index_lock(&pace_dir, || {
        let mut index = load_editable_auth_index_in_dir(&pace_dir)?;
        let effective_region = if provider == ProviderId::Kimi && region.is_none() {
            index
                .entries
                .iter()
                .find(|e| e.provider_id == provider && e.account_label == account)
                .and_then(|e| e.region)
        } else {
            region
        };
        index.upsert(AuthIndexEntry {
            provider_id: provider,
            account_label: account.clone(),
            region: effective_region,
            updated_at_unix_secs: now_secs,
            revision: 0,
        })?;
        // Preflight serialized size before mutating the OS secret store.
        let encoded = serde_json::to_string_pretty(&index)
            .map_err(|err| format!("failed to serialize {AUTH_INDEX_FILE_NAME}: {err}"))?;
        if encoded.len() + 1 > MAX_AUTH_INDEX_FILE_BYTES {
            return Err(format!(
                "serialized {AUTH_INDEX_FILE_NAME} exceeds {MAX_AUTH_INDEX_FILE_BYTES} byte limit"
            ));
        }

        // Determine real prior keyring state strictly in memory (never logged or printed) so an
        // unindexed existing credential is restored rather than deleted if index saving fails.
        let prior = match store.get(provider, &account) {
            Ok(Some(existing)) => PriorSecret::Existing(existing),
            Ok(None) | Err(pace_core::SecretStoreError::NotFound) => PriorSecret::Absent,
            Err(_) => PriorSecret::Unknown,
        };

        store
            .set(provider, &account, &secret)
            .map_err(|err| err.to_string())?;
        let path = save_auth_index_to_dir(config_root, &index).map_err(|save_err| {
            recover_after_set_save_failure(
                store,
                cache_pace_dir,
                provider,
                &account,
                prior,
                &save_err,
            )
        })?;

        let report = cleanup_provider_caches(cache_pace_dir, provider, &account);
        if !report.failed.is_empty() {
            return Err(format_incomplete_cleanup(
                "stored API key and updated auth-index.json",
                &report,
            ));
        }
        Ok(path)
    })
}

/// Acquires `auth-index.lock` BEFORE deleting from `store`, validates `auth-index.json` first,
/// updates the index if present, and attempts all independent cache cleanup steps.
///
/// # Errors
///
/// Returns an error if validation fails, `auth-index.json` is corrupt or symlinked, the secret
/// store fails, saving fails, or cache cleanup is incomplete.
pub fn execute_auth_delete(
    store: &dyn SecretStore,
    config_base: &Path,
    config_subdirs: &[&str],
    cache_pace_dir: Option<&Path>,
    provider: ProviderId,
    account_raw: &str,
) -> Result<(bool, bool), String> {
    validate_auth_provider(provider).map_err(|_| {
        format!(
            "provider `{}` does not support API key auth",
            provider.cli_slug()
        )
    })?;
    let account = parse_auth_account(account_raw)?;

    let pace_dir = ensure_real_subdirs(config_base, config_subdirs)?;
    let config_root = pace_dir
        .parent()
        .ok_or_else(|| "invalid auth config directory".to_owned())?;
    with_auth_index_lock(&pace_dir, || {
        let mut index = load_editable_auth_index_in_dir(&pace_dir)?;
        let removed_entry = index.remove(provider, &account);
        let deleted_secret = store
            .delete(provider, &account)
            .map_err(|err| err.to_string())?;
        if removed_entry && let Err(save_err) = save_auth_index_to_dir(config_root, &index) {
            let report = cleanup_provider_caches(cache_pace_dir, provider, &account);
            let msg = format!(
                "deleted OS secret-store entry (existed: {deleted_secret}), but failed to update {AUTH_INDEX_FILE_NAME}: {save_err}"
            );
            return Err(format_save_failure_with_cleanup(&msg, &report));
        }
        let report = cleanup_provider_caches(cache_pace_dir, provider, &account);
        if !report.failed.is_empty() {
            return Err(format_incomplete_cleanup(
                &format!(
                    "removed API key slot (secret deleted: {deleted_secret}, index removed: {removed_entry})"
                ),
                &report,
            ));
        }
        Ok((deleted_secret, removed_entry))
    })
}

/// Renders configured non-secret API key slots as JSON or a compact human table.
///
/// # Errors
///
/// Returns [`serde_json::Error`] if JSON serialization fails.
pub fn render_auth_list(index: &AuthIndex, json: bool) -> Result<String, serde_json::Error> {
    if json {
        return serde_json::to_string_pretty(index);
    }
    if index.entries.is_empty() {
        return Ok(
            "No API key credentials configured. Add one with `pace auth set <openrouter|kimi|deepseek>`."
                .to_owned(),
        );
    }
    let rows: Vec<(&str, &str, &str, String)> = index
        .entries
        .iter()
        .map(|e| {
            (
                e.provider_id.cli_slug(),
                e.account_label.as_str(),
                e.region.map_or("-", ApiRegion::as_str),
                e.updated_at_unix_secs.to_string(),
            )
        })
        .collect();
    let (mut pw, mut aw, mut rw) = ("PROVIDER".len(), "ACCOUNT".len(), "REGION".len());
    for (prov, acct, region, _) in &rows {
        pw = pw.max(display_width(prov));
        aw = aw.max(display_width(acct));
        rw = rw.max(display_width(region));
    }
    let mut lines = vec![format!(
        "{}  {}  {}  UPDATED_AT",
        fit_column("PROVIDER", pw),
        fit_column("ACCOUNT", aw),
        fit_column("REGION", rw),
    )];
    for (prov, acct, region, updated) in rows {
        lines.push(format!(
            "{}  {}  {}  {updated}",
            fit_column(prov, pw),
            fit_column(acct, aw),
            fit_column(region, rw),
        ));
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::{
        execute_auth_delete, execute_auth_set, parse_auth_account, parse_auth_provider,
        parse_auth_region, read_secret_from_reader, render_auth_list,
    };
    use pace_core::{ProviderId, SecretStore, SecretStoreError};
    use pace_providers::secret_store::{
        ApiRegion, AuthIndex, AuthIndexLoad, MAX_API_KEY_BYTES, load_auth_index_from_dir,
    };
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::{Arc, Barrier, Mutex};
    use tempfile::TempDir;

    #[derive(Default)]
    struct FakeSecretStore {
        items: Mutex<BTreeMap<(ProviderId, String), String>>,
        fail_set: bool,
        fail_delete: bool,
    }

    impl SecretStore for FakeSecretStore {
        fn get(
            &self,
            provider: ProviderId,
            account: &str,
        ) -> Result<Option<String>, SecretStoreError> {
            Ok(self
                .items
                .lock()
                .map_err(|_| SecretStoreError::Io("poisoned".to_owned()))?
                .get(&(provider, account.to_owned()))
                .cloned())
        }

        fn set(
            &self,
            provider: ProviderId,
            account: &str,
            secret: &str,
        ) -> Result<(), SecretStoreError> {
            if self.fail_set {
                return Err(SecretStoreError::PermissionDenied("denied".to_owned()));
            }
            self.items
                .lock()
                .map_err(|_| SecretStoreError::Io("poisoned".to_owned()))?
                .insert((provider, account.to_owned()), secret.to_owned());
            Ok(())
        }

        fn delete(&self, provider: ProviderId, account: &str) -> Result<bool, SecretStoreError> {
            if self.fail_delete {
                return Err(SecretStoreError::PermissionDenied("denied".to_owned()));
            }
            Ok(self
                .items
                .lock()
                .map_err(|_| SecretStoreError::Io("poisoned".to_owned()))?
                .remove(&(provider, account.to_owned()))
                .is_some())
        }
    }

    #[test]
    fn read_secret_from_reader_validates_portable_1024_boundary()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            read_secret_from_reader(b"sk-test-123\r\n".as_slice())?,
            "sk-test-123"
        );
        assert_eq!(
            read_secret_from_reader(format!("{}\n", "k".repeat(MAX_API_KEY_BYTES)).as_bytes())?
                .len(),
            MAX_API_KEY_BYTES
        );
        assert!(
            read_secret_from_reader(format!("{}\n", "k".repeat(MAX_API_KEY_BYTES + 1)).as_bytes())
                .is_err()
        );
        assert!(read_secret_from_reader(b"".as_slice()).is_err());
        assert!(read_secret_from_reader(b"sk-bad\x00key\n".as_slice()).is_err());
        assert!(read_secret_from_reader(b"sk-bad space\n".as_slice()).is_err());
        assert_eq!(parse_auth_account(" Work ")?, "work");
        assert!(parse_auth_account("-work").is_err());
        Ok(())
    }

    fn seed_moonshot_caches(
        cache_pace: &std::path::Path,
        backoff_json: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        fs::write(cache_pace.join("last-snapshot.json"), "{}")?;
        fs::write(
            cache_pace.join("moonshot-balance.json"),
            r#"{"schema_version":1,"slots":{"work:cn":{"fetched_at_unix_secs":1800000000,"cred_fingerprint":"fpw","payload":{"x":1}},"default:global":{"fetched_at_unix_secs":1800000000,"cred_fingerprint":"fpd","payload":{"x":2}}}}"#,
        )?;
        fs::write(cache_pace.join("moonshot-backoff.json"), backoff_json)?;
        Ok(())
    }

    #[test]
    fn execute_auth_set_list_and_delete_manage_index_and_caches_without_leaking_secret()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_pace = tmp.path().join(".cache/pace");
        fs::create_dir_all(&cache_pace)?;
        seed_moonshot_caches(
            &cache_pace,
            r#"{"schema_version":1,"slots":{"work:cn":{"retry_after_unix":1800000300,"written_at_unix":1800000000,"cred_fingerprint":"fpw","reason":"rate_limited"},"default:global":{"retry_after_unix":1800000300,"written_at_unix":1800000000,"cred_fingerprint":"fpd","reason":"rate_limited"}}}"#,
        )?;
        fs::write(
            cache_pace.join("curl-missing-backoff.json"),
            r#"{"retry_after_unix":1800001800,"written_at_unix":1800000000,"cred_fingerprint":null,"reason":"curl_missing"}"#,
        )?;
        fs::write(cache_pace.join("deepseek-balance.json"), "{}")?;

        let store = FakeSecretStore::default();
        let secret = read_secret_from_reader(b"sk-kimi-SECRET-987\n".as_slice())?;
        assert!(parse_auth_provider("claude").is_err());
        assert!(parse_auth_region(ProviderId::OpenRouter, Some("cn")).is_err());
        let provider = parse_auth_provider("moonshot")?;
        let region = parse_auth_region(provider, Some("cn"))?;
        assert_eq!(region, Some(ApiRegion::Cn));

        let path = execute_auth_set(
            &store,
            tmp.path(),
            &[".config", "pace"],
            Some(&cache_pace),
            provider,
            "Work",
            region,
            &secret,
            1_800_000_001,
        )?;
        // `set` clears snapshot and only the rotated slot, preserving sibling accounts and host curl_missing backoff.
        assert!(!cache_pace.join("last-snapshot.json").exists());
        let bal_after_set = fs::read_to_string(cache_pace.join("moonshot-balance.json"))?;
        assert!(!bal_after_set.contains("work:cn") && bal_after_set.contains("default:global"));
        let bo_after_set = fs::read_to_string(cache_pace.join("moonshot-backoff.json"))?;
        assert!(!bo_after_set.contains("work:cn") && bo_after_set.contains("default:global"));
        assert!(cache_pace.join("curl-missing-backoff.json").exists());
        assert!(cache_pace.join("deepseek-balance.json").exists());

        // Rotating without explicit `--region` preserves the existing Kimi CN region.
        let _ = execute_auth_set(
            &store,
            tmp.path(),
            &[".config", "pace"],
            Some(&cache_pace),
            provider,
            "work",
            None,
            "sk-kimi-ROTATED-111",
            1_800_000_002,
        )?;
        let AuthIndexLoad::Loaded(idx) = load_auth_index_from_dir(&tmp.path().join(".config/pace"))
        else {
            return Err("expected loaded auth index after rotation".into());
        };
        assert_eq!(idx.entries[0].region, Some(ApiRegion::Cn));
        assert_eq!(idx.entries[0].account_label, "work");
        assert_eq!(idx.entries[0].revision, 2);
        assert_eq!(
            store.get(ProviderId::Kimi, "work")?.as_deref(),
            Some("sk-kimi-ROTATED-111")
        );
        let raw_idx = fs::read_to_string(&path)?;
        assert!(!raw_idx.contains("SECRET") && !raw_idx.contains("ROTATED"));
        assert!(!raw_idx.contains("sk-kimi"));

        let table = render_auth_list(&idx, false)?;
        let json = render_auth_list(&idx, true)?;
        assert!(table.contains("kimi") && table.contains("work") && table.contains("cn"));
        assert!(!table.contains("SECRET") && !json.contains("SECRET"));
        let roundtrip: AuthIndex = serde_json::from_str(&json)?;
        assert_eq!(roundtrip, idx);

        seed_moonshot_caches(
            &cache_pace,
            r#"{"schema_version":1,"slots":{"work:cn":{"retry_after_unix":1800000300,"written_at_unix":1800000000,"cred_fingerprint":"fpw","reason":"rate_limited"}}}"#,
        )?;
        let (deleted_secret, removed_entry) = execute_auth_delete(
            &store,
            tmp.path(),
            &[".config", "pace"],
            Some(&cache_pace),
            provider,
            "work",
        )?;
        assert!(deleted_secret && removed_entry);
        assert_eq!(store.get(ProviderId::Kimi, "work")?, None);
        assert!(!cache_pace.join("last-snapshot.json").exists());
        let bal_after_del = fs::read_to_string(cache_pace.join("moonshot-balance.json"))?;
        assert!(!bal_after_del.contains("work:cn") && bal_after_del.contains("default:global"));
        assert!(!cache_pace.join("moonshot-backoff.json").exists());
        assert!(cache_pace.join("curl-missing-backoff.json").exists());
        assert!(cache_pace.join("deepseek-balance.json").exists());
        Ok(())
    }

    #[test]
    fn auth_index_corrupt_backend_failure_and_partial_cleanup()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_pace = tmp.path().join(".cache/pace");
        let config_pace = tmp.path().join(".config/pace");
        fs::create_dir_all(&cache_pace)?;
        let store = FakeSecretStore::default();
        let secret = read_secret_from_reader(b"sk-kimi-SECRET-987\n".as_slice())?;
        let provider = ProviderId::Kimi;
        let region = Some(ApiRegion::Cn);
        let path = execute_auth_set(
            &store,
            tmp.path(),
            &[".config", "pace"],
            Some(&cache_pace),
            provider,
            "Work",
            region,
            &secret,
            1_800_000_001,
        )?;
        let raw_idx = fs::read_to_string(&path)?;

        // Corrupt index blocks keyring mutations on both set and delete.
        fs::write(config_pace.join("auth-index.json"), "{corrupt")?;
        let cfg = &[".config", "pace"];
        let c = Some(cache_pace.as_path());
        assert!(
            execute_auth_set(
                &store,
                tmp.path(),
                cfg,
                c,
                provider,
                "other",
                region,
                &secret,
                1_800_000_002
            )
            .is_err()
        );
        assert_eq!(store.get(ProviderId::Kimi, "other")?, None);
        assert!(execute_auth_delete(&store, tmp.path(), cfg, c, provider, "work").is_err());
        assert_eq!(
            store.get(ProviderId::Kimi, "work")?.as_deref(),
            Some("sk-kimi-SECRET-987")
        );

        // Failed keyring ops leave index intact.
        fs::write(&path, raw_idx)?;
        let fail_store = FakeSecretStore {
            fail_set: true,
            fail_delete: true,
            ..FakeSecretStore::default()
        };
        assert!(
            execute_auth_set(
                &fail_store,
                tmp.path(),
                cfg,
                c,
                provider,
                "newslot",
                region,
                &secret,
                1_800_000_003
            )
            .is_err()
        );
        assert!(execute_auth_delete(&fail_store, tmp.path(), cfg, c, provider, "work").is_err());
        let AuthIndexLoad::Loaded(still_there) = load_auth_index_from_dir(&config_pace) else {
            return Err("expected index preserved after backend error".into());
        };
        assert_eq!(still_there.entries.len(), 1);

        // Complete cleanup: failing unlink on one file still deletes sibling provider caches.
        fs::create_dir_all(cache_pace.join("last-snapshot.json"))?;
        fs::write(cache_pace.join("moonshot-balance.json"), "{}")?;
        fs::write(cache_pace.join("moonshot-backoff.json"), "{}")?;
        fs::write(cache_pace.join("deepseek-balance.json"), "{}")?;
        let err = execute_auth_delete(&store, tmp.path(), cfg, c, provider, "work")
            .err()
            .ok_or("expected partial cleanup error")?;
        assert!(err.contains("incomplete"));
        assert!(!cache_pace.join("moonshot-balance.json").exists());
        assert!(!cache_pace.join("moonshot-backoff.json").exists());
        assert!(cache_pace.join("deepseek-balance.json").exists());
        assert_eq!(store.get(ProviderId::Kimi, "work")?, None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn save_failure_restores_unindexed_keyring_entry_and_cleans_caches()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        struct RestoreMode(std::path::PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }

        let tmp = TempDir::new()?;
        let config_pace = tmp.path().join(".config/pace");
        let cache_pace = tmp.path().join(".cache/pace");
        fs::create_dir_all(&config_pace)?;
        fs::create_dir_all(&cache_pace)?;
        // Pre-create lock file so locking succeeds while temp creation in `config_pace` fails.
        fs::write(config_pace.join("auth-index.lock"), "")?;

        let store = FakeSecretStore::default();
        store.set(ProviderId::OpenRouter, "default", "sk-existing-KEY-1")?;
        fs::write(cache_pace.join("last-snapshot.json"), "{}")?;
        fs::write(cache_pace.join("openrouter-balance.json"), "{}")?;
        fs::write(cache_pace.join("openrouter-backoff.json"), "{}")?;

        fs::set_permissions(&config_pace, fs::Permissions::from_mode(0o555))?;
        let restore = RestoreMode(config_pace.clone());
        let err = execute_auth_set(
            &store,
            tmp.path(),
            &[".config", "pace"],
            Some(&cache_pace),
            ProviderId::OpenRouter,
            "default",
            None,
            "sk-replacement-KEY-2",
            1_800_000_010,
        )
        .err()
        .ok_or("expected save failure")?;
        assert!(err.contains("restored previous"));
        assert_eq!(
            store.get(ProviderId::OpenRouter, "default")?.as_deref(),
            Some("sk-existing-KEY-1")
        );
        assert!(!cache_pace.join("last-snapshot.json").exists());
        assert!(!cache_pace.join("openrouter-balance.json").exists());
        assert!(!cache_pace.join("openrouter-backoff.json").exists());
        drop(restore);

        // Delete save failure also cleans caches after deleting keyring entry.
        execute_auth_set(
            &store,
            tmp.path(),
            &[".config", "pace"],
            Some(&cache_pace),
            ProviderId::OpenRouter,
            "default",
            None,
            "sk-existing-KEY-1",
            1_800_000_011,
        )?;
        fs::write(cache_pace.join("last-snapshot.json"), "{}")?;
        fs::write(cache_pace.join("openrouter-balance.json"), "{}")?;
        fs::write(cache_pace.join("openrouter-backoff.json"), "{}")?;
        fs::set_permissions(&config_pace, fs::Permissions::from_mode(0o555))?;
        let _restore_del = RestoreMode(config_pace);
        let del_err = execute_auth_delete(
            &store,
            tmp.path(),
            &[".config", "pace"],
            Some(&cache_pace),
            ProviderId::OpenRouter,
            "default",
        )
        .err()
        .ok_or("expected delete save failure")?;
        assert!(del_err.contains("failed to update auth-index.json"));
        assert_eq!(store.get(ProviderId::OpenRouter, "default")?, None);
        assert!(!cache_pace.join("last-snapshot.json").exists());
        assert!(!cache_pace.join("openrouter-balance.json").exists());
        assert!(!cache_pace.join("openrouter-backoff.json").exists());
        Ok(())
    }

    #[test]
    fn concurrent_set_and_delete_stay_consistent_under_auth_index_lock()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let store = Arc::new(FakeSecretStore::default());
        let barrier = Arc::new(Barrier::new(2));
        let root = tmp.path().to_path_buf();

        let h_set = {
            let s = Arc::clone(&store);
            let b = Arc::clone(&barrier);
            let r = root.clone();
            std::thread::spawn(move || -> Result<(), String> {
                b.wait();
                for i in 0_u64..10 {
                    execute_auth_set(
                        s.as_ref(),
                        &r,
                        &[".config", "pace"],
                        None,
                        ProviderId::DeepSeek,
                        "shared",
                        None,
                        &format!("sk-val-{i}"),
                        1_800_000_000 + i,
                    )?;
                }
                Ok(())
            })
        };
        let h_del = {
            let s = Arc::clone(&store);
            let b = Arc::clone(&barrier);
            let r = root.clone();
            std::thread::spawn(move || -> Result<(), String> {
                b.wait();
                for _ in 0..10 {
                    let _ = execute_auth_delete(
                        s.as_ref(),
                        &r,
                        &[".config", "pace"],
                        None,
                        ProviderId::DeepSeek,
                        "shared",
                    )?;
                }
                Ok(())
            })
        };

        h_set.join().map_err(|_| "set thread panicked")??;
        h_del.join().map_err(|_| "del thread panicked")??;

        let idx_present = match load_auth_index_from_dir(&root.join(".config/pace")) {
            AuthIndexLoad::Missing => false,
            AuthIndexLoad::Loaded(idx) => !idx.entries.is_empty(),
            AuthIndexLoad::Corrupt(err) => return Err(err.into()),
        };
        let secret_present = store.get(ProviderId::DeepSeek, "shared")?.is_some();
        assert_eq!(idx_present, secret_present);
        Ok(())
    }
}
