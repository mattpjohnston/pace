use pace_core::{ProviderId, SecretStore};
use pace_providers::budgets::ensure_real_subdirs;
use pace_providers::secret_store::{
    AUTH_INDEX_FILE_NAME, AUTH_SUPPORTED_PROVIDERS, ApiRegion, AuthIndex, AuthIndexEntry,
    AuthIndexLoad, MAX_SECRET_BYTES, load_auth_index_from_dir, provider_balance_cache_files,
    save_auth_index_to_dir, validate_account_label, validate_and_normalize_secret,
    validate_auth_provider, validate_region_for_provider, with_auth_index_lock,
};
use pace_tui::format::{display_width, fit_column};
use std::fs;
use std::io::{IsTerminal as _, Read, Write as _};
use std::path::{Path, PathBuf};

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
/// Returns a redacted error if reading fails, payload exceeds the size limit, UTF-8 is invalid,
/// or the key fails validation.
pub fn read_secret_from_reader<R: Read>(reader: R) -> Result<String, String> {
    let max_read = MAX_SECRET_BYTES.saturating_add(16);
    let mut buf = Vec::new();
    reader
        .take(u64::try_from(max_read.saturating_add(1)).unwrap_or(u64::MAX))
        .read_to_end(&mut buf)
        .map_err(|_| "failed to read API key from input".to_owned())?;
    if buf.len() > max_read {
        return Err(format!("API key input exceeds {MAX_SECRET_BYTES} bytes"));
    }
    let raw =
        std::str::from_utf8(&buf).map_err(|_| "API key input is not valid UTF-8".to_owned())?;
    validate_and_normalize_secret(raw).map_err(|_| {
        format!(
            "invalid API key (must be 1..={MAX_SECRET_BYTES} printable non-whitespace ASCII chars)"
        )
    })
}

#[cfg(unix)]
struct SttyEchoGuard {
    active: bool,
}

#[cfg(unix)]
impl Drop for SttyEchoGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::process::Command::new("stty")
                .arg("echo")
                .stdin(std::process::Stdio::inherit())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

#[cfg(unix)]
fn read_secret_from_tty(provider: ProviderId, account: &str) -> Result<String, String> {
    eprint!("Enter API key for {} ({account}): ", provider.cli_slug());
    let _ = std::io::stderr().flush();
    let status = std::process::Command::new("stty")
        .arg("-echo")
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|_| "unable to disable terminal echo; pipe key via stdin instead".to_owned())?;
    if !status.success() {
        return Err("unable to disable terminal echo; pipe key via stdin instead".to_owned());
    }
    let _guard = SttyEchoGuard { active: true };
    let max_read = MAX_SECRET_BYTES.saturating_add(16);
    let mut line = String::new();
    let read_res = {
        use std::io::BufRead as _;
        std::io::stdin()
            .lock()
            .take(u64::try_from(max_read.saturating_add(1)).unwrap_or(u64::MAX))
            .read_line(&mut line)
    };
    eprintln!();
    read_res.map_err(|_| "failed to read API key from terminal".to_owned())?;
    if line.len() > max_read {
        return Err(format!("API key input exceeds {MAX_SECRET_BYTES} bytes"));
    }
    validate_and_normalize_secret(&line).map_err(|_| {
        format!(
            "invalid API key (must be 1..={MAX_SECRET_BYTES} printable non-whitespace ASCII chars)"
        )
    })
}

#[cfg(windows)]
fn read_secret_from_tty(provider: ProviderId, account: &str) -> Result<String, String> {
    const READ_KEY_SCRIPT: &str = r"
$chars = New-Object System.Collections.Generic.List[char]
while ($true) {
    $k = [Console]::ReadKey($true)
    if ($k.Key -eq [ConsoleKey]::Enter) { break }
    if ($k.Key -eq [ConsoleKey]::Backspace) {
        if ($chars.Count -gt 0) { $chars.RemoveAt($chars.Count - 1) }
        continue
    }
    if ($k.KeyChar -ne [char]0) { $chars.Add($k.KeyChar) }
}
[Console]::Out.Write((-join $chars))
";
    eprint!("Enter API key for {} ({account}): ", provider.cli_slug());
    let _ = std::io::stderr().flush();
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", READ_KEY_SCRIPT])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|_| "unable to read hidden TTY input; pipe key via stdin instead".to_owned())?;
    eprintln!();
    if !out.status.success() {
        return Err("unable to read hidden TTY input; pipe key via stdin instead".to_owned());
    }
    let raw = std::str::from_utf8(&out.stdout)
        .map_err(|_| "API key input is not valid UTF-8".to_owned())?;
    validate_and_normalize_secret(raw).map_err(|_| {
        format!(
            "invalid API key (must be 1..={MAX_SECRET_BYTES} printable non-whitespace ASCII chars)"
        )
    })
}

#[cfg(not(any(unix, windows)))]
fn read_secret_from_tty(_provider: ProviderId, _account: &str) -> Result<String, String> {
    Err("hidden TTY input is unavailable on this platform; pipe key via stdin instead".to_owned())
}

/// Reads an API key from piped stdin or a no-echo TTY prompt. Never accepts CLI argument secrets.
///
/// # Errors
///
/// Returns a redacted error if reading fails or validation rejects the secret.
pub fn read_secret_interactive_or_stdin(
    provider: ProviderId,
    account: &str,
) -> Result<String, String> {
    if std::io::stdin().is_terminal() {
        read_secret_from_tty(provider, account)
    } else {
        read_secret_from_reader(std::io::stdin().lock())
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

fn remove_files_in_dir(dir: &Path, filenames: &[&str]) -> Result<(), String> {
    for name in filenames {
        let path = dir.join(name);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("failed to remove {}: {err}", path.display())),
        }
    }
    Ok(())
}

/// Stores a validated API key in `store`, updates `auth-index.json` under lock, and invalidates
/// `last-snapshot.json`.
///
/// # Errors
///
/// Returns an error if validation fails, `config_base`/`subdirs` is symlinked, `auth-index.json`
/// is corrupt, the secret store fails, or disk persistence fails.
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
    let account = validate_account_label(account_raw).map_err(|_| {
        "invalid account label (expected 1..=64 chars of [a-zA-Z0-9._@-])".to_owned()
    })?;
    validate_region_for_provider(provider, region)?;
    let secret = validate_and_normalize_secret(secret_raw).map_err(|_| {
        format!(
            "invalid API key (must be 1..={MAX_SECRET_BYTES} printable non-whitespace ASCII chars)"
        )
    })?;

    let pace_dir = ensure_real_subdirs(config_base, config_subdirs)?;
    let config_root = pace_dir
        .parent()
        .ok_or_else(|| "invalid auth config directory".to_owned())?;
    with_auth_index_lock(&pace_dir, || {
        let mut index = load_editable_auth_index_in_dir(&pace_dir)?;
        index.upsert(AuthIndexEntry {
            provider_id: provider,
            account_label: account.clone(),
            region,
            updated_at_unix_secs: now_secs,
        })?;
        store
            .set(provider, &account, &secret)
            .map_err(|err| err.to_string())?;
        let path = save_auth_index_to_dir(config_root, &index)?;
        if let Some(cache_dir) = cache_pace_dir {
            remove_files_in_dir(cache_dir, &["last-snapshot.json"])?;
        }
        Ok(path)
    })
}

/// Deletes an API key from `store`, removes its slot from `auth-index.json`, removes provider
/// balance/backoff caches, and invalidates `last-snapshot.json`.
///
/// # Errors
///
/// Returns an error if validation fails, `auth-index.json` is corrupt or symlinked, the secret
/// store fails, or cache cleanup fails.
pub fn execute_auth_delete(
    store: &dyn SecretStore,
    config_pace_dir: Option<&Path>,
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
    let account = validate_account_label(account_raw).map_err(|_| {
        "invalid account label (expected 1..=64 chars of [a-zA-Z0-9._@-])".to_owned()
    })?;

    let deleted_secret = store
        .delete(provider, &account)
        .map_err(|err| err.to_string())?;
    let removed_entry = if let Some(pace_dir) = config_pace_dir {
        let config_root = pace_dir
            .parent()
            .ok_or_else(|| "invalid auth config directory".to_owned())?;
        with_auth_index_lock(pace_dir, || {
            let mut index = load_editable_auth_index_in_dir(pace_dir)?;
            let removed = index.remove(provider, &account);
            if removed {
                save_auth_index_to_dir(config_root, &index)?;
            }
            Ok(removed)
        })?
    } else {
        false
    };

    if let Some(cache_dir) = cache_pace_dir {
        let mut files: Vec<&str> = vec!["last-snapshot.json"];
        if let Some(pair) = provider_balance_cache_files(provider) {
            files.extend_from_slice(&pair);
        }
        remove_files_in_dir(cache_dir, &files)?;
    }
    Ok((deleted_secret, removed_entry))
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
        execute_auth_delete, execute_auth_set, parse_auth_provider, parse_auth_region,
        read_secret_from_reader, render_auth_list,
    };
    use pace_core::{ProviderId, SecretStore, SecretStoreError};
    use pace_providers::secret_store::{
        ApiRegion, AuthIndex, AuthIndexLoad, load_auth_index_from_dir,
    };
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::Mutex;
    use tempfile::TempDir;

    #[derive(Default)]
    struct FakeSecretStore {
        items: Mutex<BTreeMap<(ProviderId, String), String>>,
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
            self.items
                .lock()
                .map_err(|_| SecretStoreError::Io("poisoned".to_owned()))?
                .insert((provider, account.to_owned()), secret.to_owned());
            Ok(())
        }

        fn delete(&self, provider: ProviderId, account: &str) -> Result<bool, SecretStoreError> {
            Ok(self
                .items
                .lock()
                .map_err(|_| SecretStoreError::Io("poisoned".to_owned()))?
                .remove(&(provider, account.to_owned()))
                .is_some())
        }
    }

    #[test]
    fn read_secret_from_reader_validates_and_strips_trailing_crlf()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            read_secret_from_reader(b"sk-test-123\r\n".as_slice())?,
            "sk-test-123"
        );
        assert!(read_secret_from_reader(b"".as_slice()).is_err());
        assert!(read_secret_from_reader(b"sk-bad\x00key\n".as_slice()).is_err());
        assert!(read_secret_from_reader(b"sk-bad space\n".as_slice()).is_err());
        assert!(read_secret_from_reader(vec![b'a'; 4100].as_slice()).is_err());
        Ok(())
    }

    #[test]
    fn execute_auth_set_list_and_delete_manage_index_and_caches_without_leaking_secret()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_pace = tmp.path().join(".cache/pace");
        fs::create_dir_all(&cache_pace)?;
        fs::write(cache_pace.join("last-snapshot.json"), "{}")?;
        fs::write(cache_pace.join("moonshot-balance.json"), "{}")?;
        fs::write(cache_pace.join("moonshot-backoff.json"), "{}")?;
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
            "work",
            region,
            &secret,
            1_800_000_001,
        )?;
        assert!(!cache_pace.join("last-snapshot.json").exists());
        assert_eq!(
            store.get(ProviderId::Kimi, "work")?.as_deref(),
            Some("sk-kimi-SECRET-987")
        );
        let raw_idx = fs::read_to_string(&path)?;
        assert!(!raw_idx.contains("SECRET"));
        assert!(!raw_idx.contains("sk-kimi"));

        let config_pace = tmp.path().join(".config/pace");
        let AuthIndexLoad::Loaded(idx) = load_auth_index_from_dir(&config_pace) else {
            return Err("expected loaded auth index".into());
        };
        let table = render_auth_list(&idx, false)?;
        let json = render_auth_list(&idx, true)?;
        assert!(table.contains("kimi") && table.contains("work") && table.contains("cn"));
        assert!(!table.contains("SECRET") && !json.contains("SECRET"));
        let roundtrip: AuthIndex = serde_json::from_str(&json)?;
        assert_eq!(roundtrip, idx);

        fs::write(cache_pace.join("last-snapshot.json"), "{}")?;
        let (deleted_secret, removed_entry) = execute_auth_delete(
            &store,
            Some(&config_pace),
            Some(&cache_pace),
            ProviderId::Kimi,
            "work",
        )?;
        assert!(deleted_secret && removed_entry);
        assert_eq!(store.get(ProviderId::Kimi, "work")?, None);
        assert!(!cache_pace.join("moonshot-balance.json").exists());
        assert!(!cache_pace.join("moonshot-backoff.json").exists());
        assert!(!cache_pace.join("last-snapshot.json").exists());
        // Unrelated provider cache stays intact.
        assert!(cache_pace.join("deepseek-balance.json").exists());
        Ok(())
    }
}
