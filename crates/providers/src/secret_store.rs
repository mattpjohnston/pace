use crate::budgets::{
    config_state_fingerprint, load_json_from_dir_nofollow, save_json_to_dir_atomic, with_dir_lock,
};
use pace_core::{
    CommandError, CommandOutput, CommandRunner, FileSystem, ProviderId, SecretStore,
    SecretStoreError,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};

/// Providers currently permitted to store opt-in API keys in the OS secret store.
pub const AUTH_SUPPORTED_PROVIDERS: [ProviderId; 3] = [
    ProviderId::OpenRouter,
    ProviderId::Kimi,
    ProviderId::DeepSeek,
];

/// OS secret-store service identifier shared across Linux, macOS, and Windows.
pub const SECRET_STORE_SERVICE_NAME: &str = "pace-api-key";

/// Filename for the non-secret slot index persisted under `<config_dir>/pace/`.
pub const AUTH_INDEX_FILE_NAME: &str = "auth-index.json";

/// Filename for the advisory lock serializing `auth-index.json` updates.
pub const AUTH_INDEX_LOCK_FILE_NAME: &str = "auth-index.lock";

/// Schema version for `auth-index.json`.
pub const AUTH_INDEX_SCHEMA_VERSION: u32 = 1;

/// Maximum serialized byte size allowed for `auth-index.json` (`64 KiB`).
pub const MAX_AUTH_INDEX_FILE_BYTES: usize = 64 * 1024;

/// Maximum entries accepted in `auth-index.json`.
pub const MAX_AUTH_INDEX_ENTRIES: usize = 64;

/// Default account slot label when `--account` is omitted.
pub const DEFAULT_ACCOUNT_LABEL: &str = "default";

/// Maximum API key byte length accepted across Linux, macOS `security -i`, and Windows `CREDENTIALW`.
pub const MAX_API_KEY_BYTES: usize = 1024;

/// Maximum account label length in ASCII bytes.
pub const MAX_ACCOUNT_LEN: usize = 64;

const SECRET_STORE_TIMEOUT_MS: u64 = 10_000;

/// Static Win32 Credential Manager script invoked over stdin on Windows.
///
/// Reads line 1 = action (`get|set|delete`), line 2 = target name, line 3 (only for `set`) =
/// secret payload. Never interpolates secret or target values into command-line arguments.
const WINDOWS_CRED_PS_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$action = [Console]::In.ReadLine()
$target = [Console]::In.ReadLine()
if ([string]::IsNullOrEmpty($action) -or [string]::IsNullOrEmpty($target)) { exit 2 }
$secret = $null
if ($action -eq 'set') { $secret = [Console]::In.ReadLine() }
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class PaceCred {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct CREDENTIAL {
        public UInt32 Flags;
        public UInt32 Type;
        public string TargetName;
        public string Comment;
        public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;
        public UInt32 CredentialBlobSize;
        public IntPtr CredentialBlob;
        public UInt32 Persist;
        public UInt32 AttributeCount;
        public IntPtr Attributes;
        public string TargetAlias;
        public string UserName;
    }
    [DllImport("Advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool CredReadW(string target, UInt32 type, UInt32 flags, out IntPtr credPtr);
    [DllImport("Advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool CredWriteW([In] ref CREDENTIAL cred, UInt32 flags);
    [DllImport("Advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool CredDeleteW(string target, UInt32 type, UInt32 flags);
    [DllImport("Advapi32.dll")]
    public static extern void CredFree(IntPtr credPtr);
}
'@
switch ($action) {
    'get' {
        $ptr = [IntPtr]::Zero
        if (-not [PaceCred]::CredReadW($target, 1, 0, [ref]$ptr)) {
            $err = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
            if ($err -eq 1168) { exit 44 }
            if ($err -eq 5) { exit 5 }
            exit 1
        }
        try {
            $cred = [Runtime.InteropServices.Marshal]::PtrToStructure($ptr, [type][PaceCred+CREDENTIAL])
            if ($cred.CredentialBlobSize -eq 0 -or $cred.CredentialBlob -eq [IntPtr]::Zero) { exit 44 }
            $bytes = New-Object byte[] $cred.CredentialBlobSize
            [Runtime.InteropServices.Marshal]::Copy($cred.CredentialBlob, $bytes, 0, $bytes.Length)
            try { [Console]::Out.Write([Text.Encoding]::Unicode.GetString($bytes)) }
            finally { [Array]::Clear($bytes, 0, $bytes.Length) }
        } finally { [PaceCred]::CredFree($ptr) }
    }
    'set' {
        if ([string]::IsNullOrEmpty($secret) -or $secret.Length -gt 1024) { exit 2 }
        $bytes = [Text.Encoding]::Unicode.GetBytes($secret)
        $blob = [Runtime.InteropServices.Marshal]::AllocCoTaskMem($bytes.Length)
        try {
            [Runtime.InteropServices.Marshal]::Copy($bytes, 0, $blob, $bytes.Length)
            $cred = New-Object PaceCred+CREDENTIAL
            $cred.Type = 1
            $cred.TargetName = $target
            $cred.CredentialBlobSize = [UInt32]$bytes.Length
            $cred.CredentialBlob = $blob
            $cred.Persist = 2
            $cred.UserName = $target
            if (-not [PaceCred]::CredWriteW([ref]$cred, 0)) {
                $err = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
                if ($err -eq 5) { exit 5 }
                exit 1
            }
        } finally {
            [Array]::Clear($bytes, 0, $bytes.Length)
            if ($blob -ne [IntPtr]::Zero) {
                [Runtime.InteropServices.Marshal]::Copy($bytes, 0, $blob, $bytes.Length)
                [Runtime.InteropServices.Marshal]::FreeCoTaskMem($blob)
            }
        }
    }
    'delete' {
        if (-not [PaceCred]::CredDeleteW($target, 1, 0)) {
            $err = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
            if ($err -eq 1168) { exit 44 }
            if ($err -eq 5) { exit 5 }
            exit 1
        }
    }
    default { exit 2 }
}
"#;

/// Regional API endpoint selector for Moonshot/Kimi (`api.moonshot.ai` vs `api.moonshot.cn`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiRegion {
    /// Global Moonshot endpoint (`https://api.moonshot.ai`).
    Global,
    /// Mainland China Moonshot endpoint (`https://api.moonshot.cn`).
    Cn,
}

impl ApiRegion {
    /// Canonical lowercase wire slug (`"global"` or `"cn"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Cn => "cn",
        }
    }

    /// Parses a case-insensitive region slug.
    #[must_use]
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global" | "ai" => Some(Self::Global),
            "cn" | "china" => Some(Self::Cn),
            _ => None,
        }
    }
}

/// Distinguishes region-scoped Kimi keyring entries (`<account>:<region>`) from legacy
/// pre-migration bare `<account>` entries written by earlier versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKeyScope {
    /// Stored under `<account>:<region>` (`global` when `region` is omitted).
    Region,
}

/// Non-secret metadata entry describing one stored API key slot in `auth-index.json`.
///
/// Never stores key material, key prefixes, or key hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthIndexEntry {
    /// Provider owning this credential slot.
    pub provider_id: ProviderId,
    /// Validated canonical lowercase account slot label (e.g. `"default"`, `"work"`).
    pub account_label: String,
    /// Optional API region (only valid for [`ProviderId::Kimi`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<ApiRegion>,
    /// Keyring naming format for Kimi entries (`None` indicates a legacy bare-account entry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_scope: Option<AuthKeyScope>,
    /// UNIX timestamp (seconds) when this slot was last updated.
    pub updated_at_unix_secs: u64,
    /// Monotonic non-secret revision bumped on every replacement (including same-second updates).
    #[serde(default)]
    pub revision: u64,
}

/// Persisted zero-secret index of configured OS-secret-store provider slots.
#[derive(Debug, Clone, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthIndex {
    /// File schema version (must equal [`AUTH_INDEX_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Monotonic counter ensuring delete+recreate never repeats a prior slot revision.
    /// Deserializes as `0` when omitted from legacy files so load normalizes from `max + 1`.
    #[serde(default)]
    pub next_revision: u64,
    /// Deterministically sorted list of configured slots.
    #[serde(default)]
    pub entries: Vec<AuthIndexEntry>,
    /// Disk directory this index was loaded from (`None` for synthetic in-memory indexes).
    #[serde(skip)]
    pub(crate) loaded_from_dir: Option<PathBuf>,
}

impl PartialEq for AuthIndex {
    fn eq(&self, other: &Self) -> bool {
        self.schema_version == other.schema_version
            && self.next_revision == other.next_revision
            && self.entries == other.entries
    }
}

impl Default for AuthIndex {
    fn default() -> Self {
        Self {
            schema_version: AUTH_INDEX_SCHEMA_VERSION,
            next_revision: 1,
            entries: Vec::new(),
            loaded_from_dir: None,
        }
    }
}

impl AuthIndex {
    /// Inserts or updates a validated slot entry in deterministic sorted order.
    ///
    /// Normalizes `account_label` to lowercase ASCII and bumps `revision` monotonically even when
    /// replaced within the same second.
    ///
    /// # Errors
    ///
    /// Returns an error if the provider is unsupported, account label or region is invalid,
    /// or adding the entry exceeds [`MAX_AUTH_INDEX_ENTRIES`].
    pub fn upsert(&mut self, mut entry: AuthIndexEntry) -> Result<(), String> {
        validate_auth_provider(entry.provider_id).map_err(|_| {
            format!(
                "provider `{}` does not support OS secret-store API keys",
                entry.provider_id.cli_slug()
            )
        })?;
        entry.account_label = validate_account_label(&entry.account_label).map_err(|_| {
            "invalid account label (expected 1..=64 chars matching [a-z0-9][a-z0-9._@-]*)"
                .to_owned()
        })?;
        validate_region_for_provider(entry.provider_id, entry.region)?;
        if entry.key_scope.is_some() && entry.provider_id != ProviderId::Kimi {
            return Err("auth index key_scope is only supported for kimi".to_owned());
        }

        let max_entry_rev = self.entries.iter().map(|e| e.revision).max().unwrap_or(0);
        let min_next = max_entry_rev
            .checked_add(1)
            .ok_or_else(|| "auth index revision counter exhausted".to_owned())?;
        let assigned_rev = self.next_revision.max(min_next).max(1);
        let next_rev = assigned_rev
            .checked_add(1)
            .ok_or_else(|| "auth index revision counter exhausted".to_owned())?;
        entry.revision = assigned_rev;
        self.next_revision = next_rev;

        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.provider_id == entry.provider_id && e.account_label == entry.account_label)
        {
            *existing = entry;
        } else {
            if self.entries.len() >= MAX_AUTH_INDEX_ENTRIES {
                return Err(format!(
                    "auth index contains {MAX_AUTH_INDEX_ENTRIES} entries (limit reached)"
                ));
            }
            self.entries.push(entry);
        }
        self.entries.sort_by(|a, b| {
            a.provider_id
                .cli_slug()
                .cmp(b.provider_id.cli_slug())
                .then_with(|| a.account_label.cmp(&b.account_label))
        });
        Ok(())
    }

    /// Removes the entry matching `(provider_id, account_label)`, returning `true` if removed.
    pub fn remove(&mut self, provider_id: ProviderId, account_label: &str) -> bool {
        let max_entry_rev = self.entries.iter().map(|e| e.revision).max().unwrap_or(0);
        self.next_revision = self.next_revision.max(max_entry_rev.saturating_add(1));
        let canonical = account_label.trim().to_ascii_lowercase();
        let before = self.entries.len();
        self.entries
            .retain(|e| !(e.provider_id == provider_id && e.account_label == canonical));
        self.entries.len() != before
    }
}

/// Result of reading `auth-index.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthIndexLoad {
    /// No `auth-index.json` file exists yet.
    Missing,
    /// Validated index loaded from disk.
    Loaded(AuthIndex),
    /// File existed but was oversized, symlinked, unreadable, or invalid JSON.
    Corrupt(String),
}

/// Returns the cache filenames `(balance_file, backoff_file)` associated with a Tier B provider.
#[must_use]
pub const fn provider_balance_cache_files(provider: ProviderId) -> Option<[&'static str; 2]> {
    match provider {
        ProviderId::OpenRouter => Some(["openrouter-balance.json", "openrouter-backoff.json"]),
        ProviderId::Kimi => Some(["moonshot-balance.json", "moonshot-backoff.json"]),
        ProviderId::DeepSeek => Some(["deepseek-balance.json", "deepseek-backoff.json"]),
        _ => None,
    }
}

/// Rejects providers outside [`AUTH_SUPPORTED_PROVIDERS`].
///
/// # Errors
///
/// Returns [`SecretStoreError::InvalidKey`] when `provider` is unsupported.
pub fn validate_auth_provider(provider: ProviderId) -> Result<(), SecretStoreError> {
    if AUTH_SUPPORTED_PROVIDERS.contains(&provider) {
        Ok(())
    } else {
        Err(SecretStoreError::InvalidKey(
            "unsupported provider".to_owned(),
        ))
    }
}

/// Trims whitespace, lowercases ASCII, and validates an account label (`[a-z0-9][a-z0-9._@-]{0,63}`).
///
/// Lowercasing avoids case-insensitive slot collisions on Windows Credential Manager, and
/// requiring a leading alphanumeric avoids leading-hyphen option parsing across CLI tools.
///
/// # Errors
///
/// Returns [`SecretStoreError::InvalidKey`] when the normalized label is empty, too long, or
/// contains disallowed characters.
pub fn validate_account_label(raw: &str) -> Result<String, SecretStoreError> {
    let normalized = raw.trim().to_ascii_lowercase();
    let bytes = normalized.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= MAX_ACCOUNT_LEN
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'-'));
    if valid {
        Ok(normalized)
    } else {
        Err(SecretStoreError::InvalidKey(
            "invalid account label".to_owned(),
        ))
    }
}

/// Returns the canonical OS secret-store account key binding Kimi credentials to their region.
///
/// Kimi keys are stored as `<account>:global` or `<account>:cn` so an interrupted rotation or
/// second config root cannot send a CN key to `.ai` or vice versa.
///
/// # Errors
///
/// Returns [`SecretStoreError::InvalidKey`] when `account` fails validation.
pub fn secret_store_account_key(
    provider: ProviderId,
    account: &str,
    region: Option<ApiRegion>,
) -> Result<String, SecretStoreError> {
    let acct = validate_account_label(account)?;
    if provider == ProviderId::Kimi {
        Ok(format!(
            "{acct}:{}",
            region.unwrap_or(ApiRegion::Global).as_str()
        ))
    } else {
        Ok(acct)
    }
}

/// Resolves the OS secret-store key for an existing `auth-index.json` entry:
/// region-scoped Kimi entries use `<account>:<region>`, while legacy pre-migration
/// Kimi entries (`key_scope: None`) use bare `<account>`.
///
/// # Errors
///
/// Returns [`SecretStoreError::InvalidKey`] when `entry.account_label` fails validation.
pub fn secret_store_key_for_entry(entry: &AuthIndexEntry) -> Result<String, SecretStoreError> {
    if entry.provider_id == ProviderId::Kimi && entry.key_scope != Some(AuthKeyScope::Region) {
        return validate_account_label(&entry.account_label);
    }
    secret_store_account_key(entry.provider_id, &entry.account_label, entry.region)
}

fn validate_secret_store_account(
    provider: ProviderId,
    raw: &str,
) -> Result<String, SecretStoreError> {
    let normalized = raw.trim().to_ascii_lowercase();
    if provider == ProviderId::Kimi
        && let Some((acct, reg)) = normalized.split_once(':')
    {
        if !matches!(reg, "global" | "cn") {
            return Err(SecretStoreError::InvalidKey(
                "invalid account label".to_owned(),
            ));
        }
        let clean = validate_account_label(acct)?;
        return Ok(format!("{clean}:{reg}"));
    }
    validate_account_label(&normalized)
}

/// Trims trailing `\r`/`\n` and validates an API key payload.
///
/// Rejects empty values, payloads exceeding [`MAX_API_KEY_BYTES`] (`1024`), and any byte `< 0x21`
/// or `>= 0x7f` (blocking all whitespace, NUL, CR, LF, and control characters).
///
/// # Errors
///
/// Returns [`SecretStoreError::InvalidKey`] with redacted error semantics on rejection.
pub fn validate_and_normalize_secret(raw: &str) -> Result<String, SecretStoreError> {
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    let valid = !trimmed.is_empty()
        && trimmed.len() <= MAX_API_KEY_BYTES
        && trimmed.bytes().all(|b| (0x21..0x7f).contains(&b));
    if valid {
        Ok(trimmed.to_owned())
    } else {
        Err(SecretStoreError::InvalidKey(
            "invalid secret payload".to_owned(),
        ))
    }
}

/// Validates that `region` is only supplied for [`ProviderId::Kimi`].
///
/// # Errors
///
/// Returns an error message when `region` is `Some(_)` for a non-Kimi provider.
pub fn validate_region_for_provider(
    provider: ProviderId,
    region: Option<ApiRegion>,
) -> Result<(), String> {
    if region.is_some() && provider != ProviderId::Kimi {
        return Err(format!(
            "`--region` is only supported for `kimi`, not `{}`",
            provider.cli_slug()
        ));
    }
    Ok(())
}

/// Returns the canonical path `<config_root>/pace/auth-index.json`.
#[must_use]
pub fn auth_index_path(config_root: &Path) -> PathBuf {
    config_root.join("pace").join(AUTH_INDEX_FILE_NAME)
}

fn normalize_loaded_auth_index(mut index: AuthIndex) -> Result<AuthIndex, String> {
    let max_entry_rev = index.entries.iter().map(|e| e.revision).max().unwrap_or(0);
    if index.next_revision == 0 {
        index.next_revision = max_entry_rev
            .checked_add(1)
            .ok_or_else(|| "auth index revision counter exhausted".to_owned())?;
    }
    validate_auth_index(&index)?;
    Ok(index)
}

fn sanitize_auth_index_error(err: &str) -> String {
    if err.contains("byte limit") {
        format!("{AUTH_INDEX_FILE_NAME} exceeds {MAX_AUTH_INDEX_FILE_BYTES} byte limit")
    } else if err.contains("not valid UTF-8") {
        format!("{AUTH_INDEX_FILE_NAME} is not valid UTF-8")
    } else if err.starts_with("invalid ") {
        format!("invalid {AUTH_INDEX_FILE_NAME} format")
    } else {
        format!("{AUTH_INDEX_FILE_NAME} is unreadable or not a regular file")
    }
}

fn decode_auth_index_load(res: Result<Option<AuthIndex>, String>) -> AuthIndexLoad {
    match res {
        Ok(None) => AuthIndexLoad::Missing,
        Ok(Some(idx)) => match normalize_loaded_auth_index(idx) {
            Ok(valid) => AuthIndexLoad::Loaded(valid),
            Err(err) => AuthIndexLoad::Corrupt(err),
        },
        Err(err) => AuthIndexLoad::Corrupt(sanitize_auth_index_error(&err)),
    }
}

/// Validates schema version, entry count, canonical lowercase labels, slot uniqueness, monotonic
/// `next_revision`, supported providers, and Kimi-only regions. Shared by both load and save paths.
///
/// # Errors
///
/// Returns an error describing the first validation violation.
pub fn validate_auth_index(index: &AuthIndex) -> Result<(), String> {
    if index.schema_version != AUTH_INDEX_SCHEMA_VERSION {
        return Err("unsupported auth index schema version".to_owned());
    }
    if index.entries.len() > MAX_AUTH_INDEX_ENTRIES {
        return Err("auth index exceeds maximum entry count".to_owned());
    }
    let max_entry_rev = index.entries.iter().map(|e| e.revision).max().unwrap_or(0);
    if index.next_revision == 0 || index.next_revision <= max_entry_rev {
        return Err("auth index next_revision must exceed all entry revisions".to_owned());
    }
    let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();
    for entry in &index.entries {
        validate_auth_provider(entry.provider_id)
            .map_err(|_| "unsupported provider in auth index".to_owned())?;
        let canonical = validate_account_label(&entry.account_label)
            .map_err(|_| "invalid account label in auth index".to_owned())?;
        if canonical != entry.account_label {
            return Err("auth index account label must be canonical lowercase".to_owned());
        }
        if !seen.insert((entry.provider_id.cli_slug(), entry.account_label.as_str())) {
            return Err("duplicate slot in auth index".to_owned());
        }
        validate_region_for_provider(entry.provider_id, entry.region)?;
        if entry.key_scope.is_some() && entry.provider_id != ProviderId::Kimi {
            return Err("auth index key_scope is only supported for kimi".to_owned());
        }
    }
    Ok(())
}

/// Loads `auth-index.json` directly from a verified directory without following symlinks.
#[must_use]
pub fn load_auth_index_from_dir(pace_dir: &Path) -> AuthIndexLoad {
    let loaded = load_json_from_dir_nofollow::<AuthIndex>(
        pace_dir,
        AUTH_INDEX_FILE_NAME,
        MAX_AUTH_INDEX_FILE_BYTES,
    )
    .map(|opt| {
        opt.map(|mut idx| {
            idx.loaded_from_dir = Some(pace_dir.to_path_buf());
            idx
        })
    });
    decode_auth_index_load(loaded)
}

/// Holds an exclusive file lock on `<pace_dir>/auth-index.lock` (nofollow) for `op`.
///
/// # Errors
///
/// Returns an error if `pace_dir` is a symlink/non-directory or locking fails.
pub fn with_auth_index_lock<T, F>(pace_dir: &Path, op: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    with_dir_lock(pace_dir, AUTH_INDEX_LOCK_FILE_NAME, op)
}

/// Loads `auth-index.json` using bounded regular-file reads without following symlinks.
#[must_use]
pub fn load_auth_index(fs: &dyn FileSystem) -> AuthIndexLoad {
    let loaded = crate::budgets::load_json_config_with_dir::<AuthIndex>(
        fs,
        AUTH_INDEX_FILE_NAME,
        MAX_AUTH_INDEX_FILE_BYTES,
    )
    .map(|opt| {
        opt.map(|(dir, mut idx)| {
            idx.loaded_from_dir = Some(dir);
            idx
        })
    });
    decode_auth_index_load(loaded)
}

/// Computes a SHA-256 fingerprint of `auth-index.json` candidates (`None` when absent).
#[must_use]
pub fn auth_index_state_fingerprint(fs: &dyn FileSystem) -> Option<String> {
    config_state_fingerprint(fs, AUTH_INDEX_FILE_NAME, MAX_AUTH_INDEX_FILE_BYTES)
}

/// Atomically writes validated `index` to `<config_root>/pace/auth-index.json` rejecting symlinks.
///
/// # Errors
///
/// Returns an error if validation fails, the config directory or target is a symlink, the
/// serialized payload exceeds [`MAX_AUTH_INDEX_FILE_BYTES`], or disk persistence fails.
pub fn save_auth_index_to_dir(config_root: &Path, index: &AuthIndex) -> Result<PathBuf, String> {
    validate_auth_index(index)?;
    save_json_to_dir_atomic(
        config_root,
        AUTH_INDEX_FILE_NAME,
        MAX_AUTH_INDEX_FILE_BYTES,
        index,
    )
}

/// No-op [`SecretStore`] used for `--fixture-dir` isolation and tests so host keyrings are never touched.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullSecretStore;

impl SecretStore for NullSecretStore {
    fn is_disabled(&self) -> bool {
        true
    }

    fn get(
        &self,
        _provider: ProviderId,
        _account: &str,
    ) -> Result<Option<String>, SecretStoreError> {
        Ok(None)
    }

    fn set(
        &self,
        _provider: ProviderId,
        _account: &str,
        _secret: &str,
    ) -> Result<(), SecretStoreError> {
        Err(SecretStoreError::Unavailable(
            "secret store disabled in fixture mode".to_owned(),
        ))
    }

    fn delete(&self, _provider: ProviderId, _account: &str) -> Result<bool, SecretStoreError> {
        Err(SecretStoreError::Unavailable(
            "secret store disabled in fixture mode".to_owned(),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "2026-12-29: single active target OS per binary; tests exercise all 3 OS command builders"
    )
)]
enum SecretStorePlatform {
    Linux,
    MacOs,
    Windows,
}

impl SecretStorePlatform {
    const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::Linux
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct SecretCommandSpec {
    program: &'static str,
    args: Vec<String>,
    stdin: Option<String>,
}

impl fmt::Debug for SecretCommandSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretCommandSpec")
            .field("program", &self.program)
            .field("arg_count", &self.args.len())
            .field("has_stdin", &self.stdin.is_some())
            .finish()
    }
}

fn escape_security_interactive_arg(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

fn windows_cred_spec(stdin: String) -> SecretCommandSpec {
    SecretCommandSpec {
        program: "powershell.exe",
        args: vec![
            "-NoProfile".to_owned(),
            "-NonInteractive".to_owned(),
            "-Command".to_owned(),
            WINDOWS_CRED_PS_SCRIPT.to_owned(),
        ],
        stdin: Some(stdin),
    }
}

fn build_secret_get_spec(
    platform: SecretStorePlatform,
    provider: ProviderId,
    account: &str,
) -> SecretCommandSpec {
    let slug = provider.cli_slug();
    match platform {
        SecretStorePlatform::Linux => SecretCommandSpec {
            program: "secret-tool",
            args: vec![
                "lookup".to_owned(),
                "--".to_owned(),
                "service".to_owned(),
                SECRET_STORE_SERVICE_NAME.to_owned(),
                "provider".to_owned(),
                slug.to_owned(),
                "account".to_owned(),
                account.to_owned(),
            ],
            stdin: None,
        },
        SecretStorePlatform::MacOs => SecretCommandSpec {
            program: "security",
            args: vec![
                "find-generic-password".to_owned(),
                "-s".to_owned(),
                SECRET_STORE_SERVICE_NAME.to_owned(),
                "-a".to_owned(),
                format!("{slug}:{account}"),
                "-w".to_owned(),
            ],
            stdin: None,
        },
        SecretStorePlatform::Windows => windows_cred_spec(format!(
            "get\n{SECRET_STORE_SERVICE_NAME}:{slug}:{account}\n"
        )),
    }
}

fn build_secret_set_spec(
    platform: SecretStorePlatform,
    provider: ProviderId,
    account: &str,
    secret: &str,
) -> SecretCommandSpec {
    let slug = provider.cli_slug();
    match platform {
        SecretStorePlatform::Linux => SecretCommandSpec {
            program: "secret-tool",
            args: vec![
                "store".to_owned(),
                format!("--label=pace {slug} ({account})"),
                "--".to_owned(),
                "service".to_owned(),
                SECRET_STORE_SERVICE_NAME.to_owned(),
                "provider".to_owned(),
                slug.to_owned(),
                "account".to_owned(),
                account.to_owned(),
            ],
            stdin: Some(secret.to_owned()),
        },
        SecretStorePlatform::MacOs => {
            let escaped_secret = escape_security_interactive_arg(secret);
            SecretCommandSpec {
                program: "security",
                args: vec!["-i".to_owned()],
                stdin: Some(format!(
                    "add-generic-password -U -s \"{SECRET_STORE_SERVICE_NAME}\" -a \"{slug}:{account}\" -w \"{escaped_secret}\"\n"
                )),
            }
        }
        SecretStorePlatform::Windows => windows_cred_spec(format!(
            "set\n{SECRET_STORE_SERVICE_NAME}:{slug}:{account}\n{secret}\n"
        )),
    }
}

fn build_secret_delete_spec(
    platform: SecretStorePlatform,
    provider: ProviderId,
    account: &str,
) -> SecretCommandSpec {
    let slug = provider.cli_slug();
    match platform {
        SecretStorePlatform::Linux => SecretCommandSpec {
            program: "secret-tool",
            args: vec![
                "clear".to_owned(),
                "--".to_owned(),
                "service".to_owned(),
                SECRET_STORE_SERVICE_NAME.to_owned(),
                "provider".to_owned(),
                slug.to_owned(),
                "account".to_owned(),
                account.to_owned(),
            ],
            stdin: None,
        },
        SecretStorePlatform::MacOs => SecretCommandSpec {
            program: "security",
            args: vec![
                "delete-generic-password".to_owned(),
                "-s".to_owned(),
                SECRET_STORE_SERVICE_NAME.to_owned(),
                "-a".to_owned(),
                format!("{slug}:{account}"),
            ],
            stdin: None,
        },
        SecretStorePlatform::Windows => windows_cred_spec(format!(
            "delete\n{SECRET_STORE_SERVICE_NAME}:{slug}:{account}\n"
        )),
    }
}

fn run_secret_spec(
    cmd: &dyn CommandRunner,
    spec: &SecretCommandSpec,
) -> Result<CommandOutput, SecretStoreError> {
    let arg_refs: Vec<&str> = spec.args.iter().map(String::as_str).collect();
    let result = spec.stdin.as_deref().map_or_else(
        || cmd.run(spec.program, &arg_refs, SECRET_STORE_TIMEOUT_MS),
        |stdin| cmd.run_with_stdin(spec.program, &arg_refs, stdin, SECRET_STORE_TIMEOUT_MS),
    );
    result.map_err(|err| match err {
        CommandError::NotFound(_) | CommandError::TimedOut { .. } => {
            SecretStoreError::Unavailable("backend unavailable".to_owned())
        }
        CommandError::ExecutionFailed { .. } => {
            SecretStoreError::Io("backend execution failed".to_owned())
        }
    })
}

fn classify_backend_failure(
    platform: SecretStorePlatform,
    out: &CommandOutput,
) -> SecretStoreError {
    let lower = out.stderr.to_ascii_lowercase();
    match platform {
        SecretStorePlatform::MacOs => {
            if out.exit_code == 36
                || lower.contains("interaction is not allowed")
                || lower.contains("denied")
            {
                SecretStoreError::PermissionDenied("keychain denied".to_owned())
            } else {
                SecretStoreError::Io("keychain failure".to_owned())
            }
        }
        SecretStorePlatform::Windows => {
            if out.exit_code == 5 || lower.contains("access is denied") {
                SecretStoreError::PermissionDenied("credential manager denied".to_owned())
            } else {
                SecretStoreError::Io("credential manager failure".to_owned())
            }
        }
        SecretStorePlatform::Linux => {
            if lower.contains("denied") || lower.contains("locked") || lower.contains("permission")
            {
                SecretStoreError::PermissionDenied("secret-tool denied".to_owned())
            } else if lower.contains("cannot autolaunch")
                || lower.contains("dbus")
                || lower.contains("unavailable")
            {
                SecretStoreError::Unavailable("secret-tool unavailable".to_owned())
            } else {
                SecretStoreError::Io("secret-tool failure".to_owned())
            }
        }
    }
}

fn is_not_found_output(platform: SecretStorePlatform, out: &CommandOutput) -> bool {
    let lower = out.stderr.to_ascii_lowercase();
    match platform {
        SecretStorePlatform::Linux => out.exit_code == 1 && lower.trim().is_empty(),
        SecretStorePlatform::MacOs => out.exit_code == 44 || lower.contains("could not be found"),
        SecretStorePlatform::Windows => out.exit_code == 44,
    }
}

/// Cross-platform OS secret store backed by `secret-tool` (Linux), `security` (macOS), or
/// Win32 Credential Manager via `powershell.exe` (Windows).
pub struct OsSecretStore<'a> {
    cmd: &'a dyn CommandRunner,
    platform: SecretStorePlatform,
}

impl<'a> OsSecretStore<'a> {
    /// Creates a store targeting the current host OS keyring backend.
    #[must_use]
    pub const fn new(cmd: &'a dyn CommandRunner) -> Self {
        Self {
            cmd,
            platform: SecretStorePlatform::current(),
        }
    }

    #[cfg(test)]
    const fn with_platform(cmd: &'a dyn CommandRunner, platform: SecretStorePlatform) -> Self {
        Self { cmd, platform }
    }
}

impl SecretStore for OsSecretStore<'_> {
    fn get(&self, provider: ProviderId, account: &str) -> Result<Option<String>, SecretStoreError> {
        validate_auth_provider(provider)?;
        let acct = validate_secret_store_account(provider, account)?;
        let spec = build_secret_get_spec(self.platform, provider, &acct);
        let out = run_secret_spec(self.cmd, &spec)?;
        if out.exit_code == 0 {
            let trimmed = out.stdout.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                return Ok(None);
            }
            return validate_and_normalize_secret(trimmed).map(Some);
        }
        if is_not_found_output(self.platform, &out) {
            return Ok(None);
        }
        Err(classify_backend_failure(self.platform, &out))
    }

    fn set(
        &self,
        provider: ProviderId,
        account: &str,
        secret: &str,
    ) -> Result<(), SecretStoreError> {
        validate_auth_provider(provider)?;
        let acct = validate_secret_store_account(provider, account)?;
        let clean = validate_and_normalize_secret(secret)?;
        let spec = build_secret_set_spec(self.platform, provider, &acct, &clean);
        let out = run_secret_spec(self.cmd, &spec)?;
        if out.exit_code == 0 {
            Ok(())
        } else {
            Err(classify_backend_failure(self.platform, &out))
        }
    }

    fn delete(&self, provider: ProviderId, account: &str) -> Result<bool, SecretStoreError> {
        validate_auth_provider(provider)?;
        let acct = validate_secret_store_account(provider, account)?;
        let spec = build_secret_delete_spec(self.platform, provider, &acct);
        let out = run_secret_spec(self.cmd, &spec)?;
        if out.exit_code == 0 {
            return Ok(true);
        }
        if is_not_found_output(self.platform, &out) {
            return Ok(false);
        }
        Err(classify_backend_failure(self.platform, &out))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AUTH_INDEX_SCHEMA_VERSION, ApiRegion, AuthIndex, AuthIndexEntry, AuthIndexLoad,
        MAX_API_KEY_BYTES, NullSecretStore, OsSecretStore, SecretStorePlatform,
        auth_index_state_fingerprint, build_secret_delete_spec, build_secret_get_spec,
        build_secret_set_spec, load_auth_index, load_auth_index_from_dir, save_auth_index_to_dir,
        validate_account_label, validate_and_normalize_secret, validate_auth_index,
        validate_auth_provider, with_auth_index_lock,
    };
    use crate::fs_adapter::RealFileSystem;
    use pace_core::{
        CommandError, CommandOutput, CommandRunner, ProviderId, SecretStore, SecretStoreError,
    };
    use std::fs;
    use std::sync::Mutex;
    use tempfile::TempDir;

    struct CaptureRunner {
        stdout: String,
        stderr: String,
        exit_code: i32,
        last_args: Mutex<Vec<String>>,
        last_stdin: Mutex<Option<String>>,
    }

    impl CaptureRunner {
        fn new(exit_code: i32, stdout: &str, stderr: &str) -> Self {
            Self {
                stdout: stdout.to_owned(),
                stderr: stderr.to_owned(),
                exit_code,
                last_args: Mutex::new(Vec::new()),
                last_stdin: Mutex::new(None),
            }
        }

        fn record(&self, args: &[&str], stdin: Option<&str>) {
            if let Ok(mut guard) = self.last_args.lock() {
                *guard = args.iter().map(|s| (*s).to_owned()).collect();
            }
            if let Ok(mut guard) = self.last_stdin.lock() {
                *guard = stdin.map(str::to_owned);
            }
        }
    }

    impl CommandRunner for CaptureRunner {
        fn run(
            &self,
            _program: &str,
            args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            self.record(args, None);
            Ok(CommandOutput {
                exit_code: self.exit_code,
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
            })
        }

        fn run_with_stdin(
            &self,
            _program: &str,
            args: &[&str],
            stdin_payload: &str,
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            self.record(args, Some(stdin_payload));
            Ok(CommandOutput {
                exit_code: self.exit_code,
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
            })
        }
    }

    #[test]
    fn command_builders_never_place_secret_in_argv_and_redact_debug() {
        let secret = r#"sk-or-v1-SECRET"$'\`999"#;
        for platform in [
            SecretStorePlatform::Linux,
            SecretStorePlatform::MacOs,
            SecretStorePlatform::Windows,
        ] {
            let set_spec = build_secret_set_spec(platform, ProviderId::OpenRouter, "work", secret);
            assert!(
                !set_spec
                    .args
                    .iter()
                    .any(|a| a.contains(secret) || a.contains("SECRET")),
                "secret leaked in args for {platform:?}"
            );
            assert!(!format!("{set_spec:?}").contains("SECRET"));
            if platform == SecretStorePlatform::Linux {
                assert!(set_spec.args.iter().any(|a| a == "--"));
            }
            let stdin = set_spec.stdin.as_deref().unwrap_or("");
            if platform == SecretStorePlatform::MacOs {
                assert!(stdin.contains(r#"sk-or-v1-SECRET\"$'\\`999"#));
            } else {
                assert!(stdin.contains(secret));
            }
            let get_spec = build_secret_get_spec(platform, ProviderId::OpenRouter, "work");
            assert!(!get_spec.args.iter().any(|a| a.contains(secret)));
            let del_spec = build_secret_delete_spec(platform, ProviderId::OpenRouter, "work");
            assert!(!del_spec.args.iter().any(|a| a.contains(secret)));
        }
    }

    #[test]
    fn validation_rejects_bad_providers_accounts_and_secrets_with_redaction() {
        assert!(validate_auth_provider(ProviderId::OpenRouter).is_ok());
        assert!(validate_auth_provider(ProviderId::Kimi).is_ok());
        assert!(validate_auth_provider(ProviderId::DeepSeek).is_ok());
        assert!(validate_auth_provider(ProviderId::ClaudePro).is_err());

        assert_eq!(
            validate_account_label(" Work@CO._-1 ").ok().as_deref(),
            Some("work@co._-1")
        );
        assert!(validate_account_label("").is_err());
        assert!(validate_account_label("-work").is_err());
        assert!(validate_account_label(".work").is_err());
        assert!(validate_account_label("bad space").is_err());
        assert!(validate_account_label("a/b").is_err());
        assert!(validate_account_label(&"a".repeat(65)).is_err());

        let err_val = "sk-bad SECRET\nvalue";
        let err = validate_and_normalize_secret(err_val);
        assert!(matches!(err, Err(SecretStoreError::InvalidKey(_))));
        if let Err(e) = err {
            assert!(!format!("{e}").contains("SECRET"));
            assert!(!format!("{e:?}").contains("SECRET"));
        }
        assert!(validate_and_normalize_secret("").is_err());
        assert!(validate_and_normalize_secret("\r\n").is_err());
        assert!(validate_and_normalize_secret("sk-bad\0nul").is_err());
        assert!(validate_and_normalize_secret("sk-bad\x1fctl").is_err());
        assert!(validate_and_normalize_secret("sk-bad\x7fdel").is_err());
        assert!(validate_and_normalize_secret(&"x".repeat(MAX_API_KEY_BYTES)).is_ok());
        assert!(validate_and_normalize_secret(&"x".repeat(MAX_API_KEY_BYTES + 1)).is_err());
        assert_eq!(
            validate_and_normalize_secret("sk-valid-123\r\n")
                .ok()
                .as_deref(),
            Some("sk-valid-123")
        );
    }

    #[test]
    fn os_secret_store_handles_all_platforms_invalid_reads_and_null_store()
    -> Result<(), Box<dyn std::error::Error>> {
        let null = NullSecretStore;
        assert_eq!(null.get(ProviderId::OpenRouter, "default")?, None);
        assert!(null.set(ProviderId::OpenRouter, "default", "sk-1").is_err());
        assert!(null.delete(ProviderId::OpenRouter, "default").is_err());

        let secret = "sk-secret-value-42";
        let runner = CaptureRunner::new(0, &format!("{secret}\n"), "");
        for platform in [
            SecretStorePlatform::Linux,
            SecretStorePlatform::MacOs,
            SecretStorePlatform::Windows,
        ] {
            let store = OsSecretStore::with_platform(&runner, platform);
            store.set(ProviderId::DeepSeek, "Acct1", secret)?;
            let args = runner.last_args.lock().map_err(|_| "lock poisoned")?;
            assert!(!args.iter().any(|a| a.contains(secret)));
            drop(args);
            assert_eq!(
                store.get(ProviderId::DeepSeek, "acct1")?.as_deref(),
                Some(secret)
            );
            assert!(store.delete(ProviderId::DeepSeek, "acct1")?);
        }

        // Backend returning control characters or oversized payload is rejected.
        let bad_read = CaptureRunner::new(0, "sk-bad\x07bell\n", "");
        assert!(matches!(
            OsSecretStore::with_platform(&bad_read, SecretStorePlatform::Linux)
                .get(ProviderId::Kimi, "default"),
            Err(SecretStoreError::InvalidKey(_))
        ));
        let huge_read = CaptureRunner::new(0, &"x".repeat(MAX_API_KEY_BYTES + 1), "");
        assert!(matches!(
            OsSecretStore::with_platform(&huge_read, SecretStorePlatform::Linux)
                .get(ProviderId::Kimi, "default"),
            Err(SecretStoreError::InvalidKey(_))
        ));

        let missing_linux = CaptureRunner::new(1, "", "");
        assert_eq!(
            OsSecretStore::with_platform(&missing_linux, SecretStorePlatform::Linux)
                .get(ProviderId::Kimi, "default")?,
            None
        );
        let missing_macos = CaptureRunner::new(44, "", "could not be found");
        assert!(
            !OsSecretStore::with_platform(&missing_macos, SecretStorePlatform::MacOs)
                .delete(ProviderId::Kimi, "default")?
        );
        let denied_win = CaptureRunner::new(5, "", "access is denied");
        assert!(matches!(
            OsSecretStore::with_platform(&denied_win, SecretStorePlatform::Windows)
                .get(ProviderId::Kimi, "default"),
            Err(SecretStoreError::PermissionDenied(_))
        ));
        Ok(())
    }

    #[test]
    fn auth_index_revision_uniqueness_permissions_and_symlink_rejection()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let config_root = tmp.path().join(".config");
        let pace_dir = config_root.join("pace");
        fs::create_dir_all(&pace_dir)?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        assert_eq!(auth_index_state_fingerprint(&fs_handle), None);
        assert_eq!(load_auth_index(&fs_handle), AuthIndexLoad::Missing);

        // 6 concurrent writers must preserve every slot without lost updates.
        std::thread::scope(|s| {
            let handles: Vec<_> = (0_u64..6)
                .map(|i| {
                    let root_ref = &config_root;
                    let dir_ref = &pace_dir;
                    s.spawn(move || -> Result<(), String> {
                        with_auth_index_lock(dir_ref, || {
                            let mut idx = match load_auth_index_from_dir(dir_ref) {
                                AuthIndexLoad::Missing => AuthIndex::default(),
                                AuthIndexLoad::Loaded(loaded) => loaded,
                                AuthIndexLoad::Corrupt(err) => return Err(err),
                            };
                            idx.upsert(AuthIndexEntry {
                                provider_id: ProviderId::Kimi,
                                account_label: format!("Acct-{i}"),
                                region: Some(if i % 2 == 0 {
                                    ApiRegion::Global
                                } else {
                                    ApiRegion::Cn
                                }),
                                key_scope: None,
                                updated_at_unix_secs: 1_800_000_000 + i,
                                revision: 0,
                            })?;
                            let _ = save_auth_index_to_dir(root_ref, &idx)?;
                            Ok(())
                        })
                    })
                })
                .collect();
            for h in handles {
                let res = h.join().map_err(|_| "thread panicked".to_owned())?;
                res?;
            }
            Ok::<(), String>(())
        })?;

        let raw = fs::read_to_string(pace_dir.join("auth-index.json"))?;
        let parsed: AuthIndex = serde_json::from_str(&raw)?;
        assert_eq!(parsed.schema_version, AUTH_INDEX_SCHEMA_VERSION);
        assert_eq!(parsed.entries.len(), 6);
        assert!(
            parsed
                .entries
                .iter()
                .all(|e| e.account_label.starts_with("acct-"))
        );
        for forbidden in ["secret", "token", "api_key", "hash", "prefix"] {
            assert!(!raw.to_ascii_lowercase().contains(forbidden));
        }
        Ok(())
    }

    #[test]
    fn auth_index_revision_uniqueness_permissions_and_symlinks()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let config_root = tmp.path().join(".config");
        let pace_dir = config_root.join("pace");
        fs::create_dir_all(&pace_dir)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        // Case-insensitive `Work` / `work` collapse to one slot and bump revision even at same timestamp.
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::DeepSeek,
            account_label: "Work".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_800_000_100,
            revision: 0,
        })?;
        save_auth_index_to_dir(&config_root, &idx)?;
        let fp1 = auth_index_state_fingerprint(&fs_handle);
        assert_eq!(idx.entries[0].account_label, "work");
        assert_eq!(idx.entries[0].revision, 1);

        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::DeepSeek,
            account_label: "work".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_800_000_100,
            revision: 0,
        })?;
        assert_eq!(idx.entries.len(), 1);
        assert_eq!(idx.entries[0].revision, 2);
        save_auth_index_to_dir(&config_root, &idx)?;
        let fp2 = auth_index_state_fingerprint(&fs_handle);
        assert_ne!(fp2, fp1);

        // Delete + recreate within the same second still gets a strictly higher revision.
        assert!(idx.remove(ProviderId::DeepSeek, "work"));
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::DeepSeek,
            account_label: "work".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_800_000_100,
            revision: 0,
        })?;
        assert_eq!(idx.entries[0].revision, 3);
        save_auth_index_to_dir(&config_root, &idx)?;
        assert_ne!(auth_index_state_fingerprint(&fs_handle), fp2);

        // Duplicate slots, uppercase labels, unknown fields, and region on non-Kimi are rejected.
        let dup_idx = AuthIndex {
            schema_version: AUTH_INDEX_SCHEMA_VERSION,
            next_revision: 3,
            entries: vec![
                AuthIndexEntry {
                    provider_id: ProviderId::DeepSeek,
                    account_label: "work".to_owned(),
                    region: None,
                    key_scope: None,
                    updated_at_unix_secs: 1,
                    revision: 1,
                },
                AuthIndexEntry {
                    provider_id: ProviderId::DeepSeek,
                    account_label: "work".to_owned(),
                    region: None,
                    key_scope: None,
                    updated_at_unix_secs: 2,
                    revision: 2,
                },
            ],
            loaded_from_dir: None,
        };
        assert!(validate_auth_index(&dup_idx).is_err());
        assert!(save_auth_index_to_dir(&config_root, &dup_idx).is_err());

        let upper_idx = AuthIndex {
            schema_version: AUTH_INDEX_SCHEMA_VERSION,
            next_revision: 2,
            entries: vec![AuthIndexEntry {
                provider_id: ProviderId::DeepSeek,
                account_label: "Work".to_owned(),
                region: None,
                key_scope: None,
                updated_at_unix_secs: 1,
                revision: 1,
            }],
            loaded_from_dir: None,
        };
        assert!(validate_auth_index(&upper_idx).is_err());
        assert!(
            idx.upsert(AuthIndexEntry {
                provider_id: ProviderId::OpenRouter,
                account_label: "default".to_owned(),
                region: Some(ApiRegion::Cn),
                key_scope: None,
                updated_at_unix_secs: 1,
                revision: 0,
            })
            .is_err()
        );
        let unknown_json = r#"{"schema_version":1,"entries":[],"api_key":"sk-nope"}"#;
        assert!(serde_json::from_str::<AuthIndex>(unknown_json).is_err());
        Ok(())
    }

    #[test]
    fn auth_index_normalizes_legacy_revision_and_rejects_lagging_or_exhausted()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let pace_dir = tmp.path().join(".config/pace");
        fs::create_dir_all(&pace_dir)?;
        let idx_path = pace_dir.join("auth-index.json");

        // (a) Legacy JSON omitting `next_revision` with entry at revision 7 normalizes to 8.
        fs::write(
            &idx_path,
            r#"{"schema_version":1,"entries":[{"provider_id":"deepseek","account_label":"work","updated_at_unix_secs":1800000000,"revision":7}]}"#,
        )?;
        let AuthIndexLoad::Loaded(mut legacy) = load_auth_index_from_dir(&pace_dir) else {
            return Err("expected legacy index loaded".into());
        };
        assert_eq!(legacy.next_revision, 8);
        assert!(legacy.remove(ProviderId::DeepSeek, "work"));
        assert_eq!(legacy.next_revision, 8);
        legacy.upsert(AuthIndexEntry {
            provider_id: ProviderId::DeepSeek,
            account_label: "work".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_800_000_000,
            revision: 0,
        })?;
        assert_eq!(legacy.entries[0].revision, 8);
        assert_eq!(legacy.next_revision, 9);

        // (b) Explicit lagging `next_revision: 1` with entry at revision 7 is rejected as corrupt.
        fs::write(
            &idx_path,
            r#"{"schema_version":1,"next_revision":1,"entries":[{"provider_id":"deepseek","account_label":"work","updated_at_unix_secs":1800000000,"revision":7}]}"#,
        )?;
        assert!(matches!(
            load_auth_index_from_dir(&pace_dir),
            AuthIndexLoad::Corrupt(_)
        ));

        // (c) `u64::MAX` revision counter is rejected on both load and upsert.
        fs::write(
            &idx_path,
            format!(
                r#"{{"schema_version":1,"entries":[{{"provider_id":"deepseek","account_label":"work","updated_at_unix_secs":1800000000,"revision":{}}}]}}"#,
                u64::MAX
            ),
        )?;
        assert!(matches!(
            load_auth_index_from_dir(&pace_dir),
            AuthIndexLoad::Corrupt(_)
        ));
        let mut exhausted = AuthIndex {
            schema_version: AUTH_INDEX_SCHEMA_VERSION,
            next_revision: u64::MAX,
            entries: Vec::new(),
            loaded_from_dir: None,
        };
        let err = exhausted
            .upsert(AuthIndexEntry {
                provider_id: ProviderId::DeepSeek,
                account_label: "work".to_owned(),
                region: None,
                key_scope: None,
                updated_at_unix_secs: 1_800_000_000,
                revision: 0,
            })
            .err()
            .ok_or("expected revision exhaustion error")?;
        assert!(err.contains("exhausted"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn auth_index_permissions_and_symlinks() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let config_root = tmp.path().join(".config");
        let pace_dir = config_root.join("pace");
        fs::create_dir_all(&pace_dir)?;
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::DeepSeek,
            account_label: "work".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_800_000_100,
            revision: 0,
        })?;
        save_auth_index_to_dir(&config_root, &idx)?;
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(pace_dir.join("auth-index.json"))?
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);

            let sym_tmp = TempDir::new()?;
            let real_dir = sym_tmp.path().join("real");
            fs::create_dir_all(&real_dir)?;
            let sym_cfg = sym_tmp.path().join("sym-config");
            std::os::unix::fs::symlink(&real_dir, &sym_cfg)?;
            assert!(save_auth_index_to_dir(&sym_cfg, &idx).is_err());

            let target = sym_tmp.path().join("target.json");
            fs::write(&target, "{}")?;
            let pace_sub = real_dir.join("pace");
            fs::create_dir_all(&pace_sub)?;
            std::os::unix::fs::symlink(&target, pace_sub.join("auth-index.json"))?;
            assert!(matches!(
                load_auth_index_from_dir(&pace_sub),
                AuthIndexLoad::Corrupt(_)
            ));
            assert!(save_auth_index_to_dir(&real_dir, &idx).is_err());
        }
        Ok(())
    }
}
