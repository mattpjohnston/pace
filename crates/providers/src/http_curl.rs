use crate::budgets::{ensure_real_subdirs, verify_real_subdirs_existing};
use crate::cache::{join_path, push_unique_path};
use crate::fs_adapter::open_regular_file_nofollow;
use pace_core::{CommandError, CommandRunner, FileSystem};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::fmt::Write as _;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::Path;
use tempfile::NamedTempFile;

/// Marker appended by `curl --write-out` to separate HTTP body from numeric status code.
pub const CURL_HTTP_STATUS_MARKER: &str = "__PACE_HTTP_STATUS__:";

/// Default maximum HTTP response body size accepted from `curl` (`64 KiB`).
pub const DEFAULT_CURL_MAX_BYTES: usize = 65_536;

const MAX_CURL_HEADER_NAME_BYTES: usize = 128;
// Fits a 4096-byte Bearer OAuth token (`"Bearer "` + 4096 bytes) without relaxing per-adapter caps.
const MAX_CURL_HEADER_VALUE_BYTES: usize = 4096 + "Bearer ".len();
const MAX_BACKOFF_FILE_BYTES: usize = 16 * 1024;

/// Sanitized error returned by [`curl_get_json_with_headers`] and [`build_curl_get_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurlHttpError {
    /// Target URL failed HTTPS or control-character validation.
    InvalidUrl,
    /// A request header name or value failed validation.
    InvalidHeader,
    /// `curl` was not found on `$PATH`.
    CurlNotFound,
    /// `curl` failed, timed out, or returned a non-zero exit code.
    NetworkError,
    /// `curl` output lacked a valid status marker or exceeded `max_bytes`.
    InvalidOutput,
}

/// Persisted per-adapter API backoff state shared across HTTP quota probes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiBackoffState {
    /// Earliest UNIX timestamp (seconds) when another network call may run.
    pub retry_after_unix: u64,
    /// UNIX timestamp (seconds) when this backoff record was persisted.
    #[serde(default)]
    pub written_at_unix: u64,
    /// Optional opaque credential-generation digest for invalidation on credential swap.
    #[serde(default)]
    pub cred_fingerprint: Option<String>,
    /// Short non-secret reason code (e.g. `rate_limited`, `unauthorized`, `network_error`).
    #[serde(default)]
    pub reason: String,
}

/// Computes a SHA-256 hex digest identifying a credential generation without storing secret bytes.
#[must_use]
pub fn hash_cred_generation(tag: &str, material: &[u8]) -> String {
    let mut hasher = Sha256::new();
    // Retain existing domain prefix so warm `claude-oauth-usage.json` caches stay valid.
    hasher.update(b"pace-claude-cred-gen-v1:");
    hasher.update(tag.as_bytes());
    hasher.update(b"\0");
    hasher.update(material);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Validates and escapes a `curl --config` header value for double-quoted transport.
///
/// Rejects empty strings, values exceeding `4103` bytes (`"Bearer "` + 4096-byte token),
/// NUL/CR/LF, and ASCII control bytes (`< 0x20` or `0x7f`). Escapes `\` and `"`.
#[must_use]
pub fn validate_and_escape_curl_header_value(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > MAX_CURL_HEADER_VALUE_BYTES {
        return None;
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            other => escaped.push(other),
        }
    }
    Some(escaped)
}

fn validate_curl_https_url(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    if rest.is_empty() || rest.starts_with(['/', '?', '#']) {
        return None;
    }
    if url
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f || b == b'"' || b == b'\\')
    {
        return None;
    }
    Some(url)
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CURL_HEADER_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Builds a stdin config payload for `curl --disable --config -`.
///
/// # Errors
///
/// Returns [`CurlHttpError::InvalidUrl`] when `url` is not a clean `https://` URL, or
/// [`CurlHttpError::InvalidHeader`] when any header name or value fails validation.
pub fn build_curl_get_config(url: &str, headers: &[(&str, &str)]) -> Result<String, CurlHttpError> {
    let valid_url = validate_curl_https_url(url).ok_or(CurlHttpError::InvalidUrl)?;
    let mut cfg = format!("url = \"{valid_url}\"\n");
    for &(name, value) in headers {
        if !is_valid_header_name(name) {
            return Err(CurlHttpError::InvalidHeader);
        }
        let escaped =
            validate_and_escape_curl_header_value(value).ok_or(CurlHttpError::InvalidHeader)?;
        let _ = writeln!(cfg, "header = \"{name}: {escaped}\"");
    }
    Ok(cfg)
}

/// Splits `curl --write-out` stdout into `(body, http_status)`.
///
/// Requires an exact trailing marker line `\n__PACE_HTTP_STATUS__:<3-digit status>` terminated by
/// `\n` or `\r\n`, and a numeric HTTP status in `100..=599`.
#[must_use]
pub fn parse_curl_http_output(stdout: &str) -> Option<(&str, u16)> {
    let idx = stdout.rfind(CURL_HTTP_STATUS_MARKER)?;
    // Require exact `\n` before the marker and `\n` or `\r\n` after the 3-digit status.
    let body = stdout[..idx].strip_suffix('\n')?;
    let status_tail = &stdout[idx + CURL_HTTP_STATUS_MARKER.len()..];
    let code_str = status_tail
        .strip_suffix("\r\n")
        .or_else(|| status_tail.strip_suffix('\n'))?;
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let code = code_str.parse::<u16>().ok()?;
    if !(100..=599).contains(&code) {
        return None;
    }
    Some((body, code))
}

/// Performs an HTTPS GET via `curl --disable -K -`, passing URL and headers strictly over stdin.
///
/// # Errors
///
/// Returns [`CurlHttpError`] if URL or header validation fails, `curl` is missing or fails,
/// or the response lacks a valid status marker or exceeds `max_bytes`.
pub fn curl_get_json_with_headers(
    cmd: &dyn CommandRunner,
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
    max_bytes: usize,
) -> Result<(u16, String), CurlHttpError> {
    let curl_cfg = build_curl_get_config(url, headers)?;
    let max_time_secs = if timeout_ms > 1_000 {
        (timeout_ms - 1_000) / 1_000
    } else {
        1
    }
    .max(1);
    let max_time_str = max_time_secs.to_string();
    let max_filesize_str = max_bytes.max(1).to_string();
    let write_out = format!("\n{CURL_HTTP_STATUS_MARKER}%{{http_code}}\n");

    let out = match cmd.run_with_stdin(
        "curl",
        &[
            // `--disable` MUST be the first argument so curl never loads user `~/.curlrc`.
            "--disable",
            "--silent",
            "--show-error",
            "--max-time",
            &max_time_str,
            "--max-filesize",
            &max_filesize_str,
            "--write-out",
            &write_out,
            "--config",
            "-",
        ],
        &curl_cfg,
        timeout_ms,
    ) {
        Ok(out) if out.exit_code == 0 => out,
        Err(CommandError::NotFound(_)) => return Err(CurlHttpError::CurlNotFound),
        Ok(_) | Err(CommandError::TimedOut { .. } | CommandError::ExecutionFailed { .. }) => {
            return Err(CurlHttpError::NetworkError);
        }
    };

    let (raw_body, status) =
        parse_curl_http_output(&out.stdout).ok_or(CurlHttpError::InvalidOutput)?;
    // Enforce cap against the raw body before trimming trailing whitespace.
    if raw_body.len() > max_bytes {
        return Err(CurlHttpError::InvalidOutput);
    }
    Ok((status, raw_body.trim_end().to_owned()))
}

pub(crate) fn pace_cache_candidates(
    fs: &dyn FileSystem,
    home: &str,
    filename: &str,
) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(cache) = fs.cache_dir() {
        push_unique_path(&mut paths, join_path(&cache, &["pace", filename]));
    }
    push_unique_path(&mut paths, join_path(home, &[".cache", "pace", filename]));
    paths
}

/// Atomically writes JSON under `<cache_root>/pace/<filename>`, rejecting symlinks and applying
/// `0o600` permissions on Unix.
pub fn persist_pace_cache_json<T: Serialize>(cache_root: &Path, filename: &str, value: &T) {
    let Ok(dir) = ensure_real_subdirs(cache_root, &["pace"]) else {
        return;
    };
    let target = dir.join(filename);
    if let Ok(meta) = fs::symlink_metadata(&target)
        && !meta.file_type().is_file()
    {
        return;
    }
    let Ok(encoded) = serde_json::to_string(value) else {
        return;
    };
    let Ok(mut tmp) = NamedTempFile::new_in(&dir) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = tmp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    if tmp.write_all(encoded.as_bytes()).is_ok() && tmp.flush().is_ok() {
        let _ = tmp.persist(target);
    }
}

/// Loads an active (unexpired) backoff entry from `<cache>/pace/<filename>`.
///
/// Entries whose reason satisfies `is_credential_sensitive` are ignored unless their stored
/// `cred_fingerprint` matches `current_fingerprint` (both `Some` and equal).
pub fn load_active_backoff(
    fs: &dyn FileSystem,
    home: &str,
    filename: &str,
    now_secs: u64,
    current_fingerprint: Option<&str>,
    is_credential_sensitive: impl Fn(&str) -> bool,
) -> Option<ApiBackoffState> {
    for path in pace_cache_candidates(fs, home, filename) {
        let Ok((bytes, false)) = fs.read_regular_bytes_bounded(&path, MAX_BACKOFF_FILE_BYTES)
        else {
            continue;
        };
        let Ok(raw) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<ApiBackoffState>(raw) else {
            continue;
        };
        if parsed.retry_after_unix <= now_secs {
            continue;
        }
        if is_credential_sensitive(&parsed.reason) {
            let matches_current = matches!(
                (parsed.cred_fingerprint.as_deref(), current_fingerprint),
                (Some(prev), Some(curr)) if prev == curr
            );
            if !matches_current {
                continue;
            }
        }
        return Some(parsed);
    }
    None
}

/// Removes `<cache_root>/pace/<filename>` unless it holds a live backoff written strictly after
/// `fetch_started_at`. Refuses to traverse symlinked cache directories or targets.
pub fn clear_backoff_if_older(
    cache_root: &Path,
    filename: &str,
    fetch_started_at: u64,
    now_secs: u64,
) {
    let Ok(Some(dir)) = verify_real_subdirs_existing(cache_root, &["pace"]) else {
        return;
    };
    let path = dir.join(filename);
    if let Ok(meta) = fs::symlink_metadata(&path)
        && !meta.file_type().is_file()
    {
        return;
    }
    if let Ok(file) = open_regular_file_nofollow(&path) {
        let mut raw = String::new();
        let limit = u64::try_from(MAX_BACKOFF_FILE_BYTES).unwrap_or(u64::MAX);
        if file.take(limit).read_to_string(&mut raw).is_ok()
            && let Ok(existing) = serde_json::from_str::<ApiBackoffState>(&raw)
            && existing.retry_after_unix > now_secs
            && existing.written_at_unix > fetch_started_at
        {
            return;
        }
    }
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::{
        ApiBackoffState, CURL_HTTP_STATUS_MARKER, CurlHttpError, DEFAULT_CURL_MAX_BYTES,
        build_curl_get_config, clear_backoff_if_older, curl_get_json_with_headers,
        hash_cred_generation, load_active_backoff, parse_curl_http_output, persist_pace_cache_json,
        validate_and_escape_curl_header_value,
    };
    use crate::fs_adapter::RealFileSystem;
    use pace_core::{CommandError, CommandOutput, CommandRunner};
    #[cfg(unix)]
    use std::fs;
    use std::sync::Mutex;
    use tempfile::TempDir;

    struct RecordedCall {
        args: Vec<String>,
        stdin: Option<String>,
    }

    struct StubCurlRunner {
        response: Result<CommandOutput, CommandError>,
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl StubCurlRunner {
        fn ok(body: &str, status: u16) -> Self {
            Self {
                response: Ok(CommandOutput {
                    exit_code: 0,
                    stdout: format!("{body}\n{CURL_HTTP_STATUS_MARKER}{status}\n"),
                    stderr: String::new(),
                }),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl CommandRunner for StubCurlRunner {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            Err(CommandError::NotFound(program.to_owned()))
        }

        fn run_with_stdin(
            &self,
            _program: &str,
            args: &[&str],
            stdin_payload: &str,
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push(RecordedCall {
                    args: args.iter().map(|s| (*s).to_owned()).collect(),
                    stdin: Some(stdin_payload.to_owned()),
                });
            }
            self.response.clone()
        }
    }

    #[test]
    fn header_value_validation_escapes_and_rejects_control_chars() {
        assert_eq!(
            validate_and_escape_curl_header_value(r#"Bearer a"b\c"#).as_deref(),
            Some(r#"Bearer a\"b\\c"#)
        );
        assert!(validate_and_escape_curl_header_value("").is_none());
        assert!(validate_and_escape_curl_header_value("bad\nval").is_none());
        assert!(validate_and_escape_curl_header_value("bad\rval").is_none());
        assert!(validate_and_escape_curl_header_value("bad\0val").is_none());
        assert!(validate_and_escape_curl_header_value("bad\x1fval").is_none());
        assert!(validate_and_escape_curl_header_value("bad\x7fval").is_none());
        assert!(validate_and_escape_curl_header_value(&"a".repeat(4104)).is_none());
        assert!(validate_and_escape_curl_header_value(&"a".repeat(4103)).is_some());
    }

    #[test]
    fn url_and_header_name_validation_enforce_https_and_no_injection() {
        assert_eq!(
            build_curl_get_config("http://api.example.com/v1", &[]),
            Err(CurlHttpError::InvalidUrl)
        );
        assert_eq!(
            build_curl_get_config("https://", &[]),
            Err(CurlHttpError::InvalidUrl)
        );
        assert_eq!(
            build_curl_get_config("https:///path", &[]),
            Err(CurlHttpError::InvalidUrl)
        );
        assert_eq!(
            build_curl_get_config("https://api.example.com/\"bad", &[]),
            Err(CurlHttpError::InvalidUrl)
        );
        assert_eq!(
            build_curl_get_config("https://api.example.com/a b", &[]),
            Err(CurlHttpError::InvalidUrl)
        );
        assert_eq!(
            build_curl_get_config("https://api.example.com/v1", &[("Bad:Name", "val")]),
            Err(CurlHttpError::InvalidHeader)
        );
        assert!(build_curl_get_config("https://api.example.com/v1", &[("X-Test", "ok")]).is_ok());
    }

    #[test]
    fn curl_get_puts_disable_first_secrets_only_on_stdin_and_caps_body()
    -> Result<(), Box<dyn std::error::Error>> {
        let secret = "sk-test-SECRET-only-stdin-123";
        let runner = StubCurlRunner::ok(r#"{"balance":12.5}"#, 200);
        let auth = format!("Bearer {secret}");
        let (status, body) = curl_get_json_with_headers(
            &runner,
            "https://openrouter.ai/api/v1/credits",
            &[("Authorization", &auth), ("Accept", "application/json")],
            6_000,
            DEFAULT_CURL_MAX_BYTES,
        )
        .map_err(|e| format!("{e:?}"))?;
        assert_eq!(status, 200);
        assert_eq!(body, r#"{"balance":12.5}"#);

        let calls = runner.calls.lock().map_err(|_| "lock poisoned")?;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args.first().map(String::as_str), Some("--disable"));
        assert!(!calls[0].args.iter().any(|a| a.contains(secret)));
        assert!(
            calls[0]
                .stdin
                .as_deref()
                .is_some_and(|s| s.contains(secret) && s.contains("openrouter.ai"))
        );
        drop(calls);

        let huge = StubCurlRunner::ok(&"x".repeat(100), 200);
        assert_eq!(
            curl_get_json_with_headers(&huge, "https://api.example.com/v1", &[], 2_000, 64),
            Err(CurlHttpError::InvalidOutput)
        );
        // Trailing whitespace counts toward the raw byte limit before trimming.
        let padded = StubCurlRunner::ok(&format!("ok{}", " ".repeat(70)), 200);
        assert_eq!(
            curl_get_json_with_headers(&padded, "https://api.example.com/v1", &[], 2_000, 64),
            Err(CurlHttpError::InvalidOutput)
        );
        assert!(parse_curl_http_output("no marker here").is_none());
        assert!(parse_curl_http_output(&format!("ok{CURL_HTTP_STATUS_MARKER}200\n")).is_none());
        assert!(parse_curl_http_output(&format!("ok\n{CURL_HTTP_STATUS_MARKER}200")).is_none());
        assert!(parse_curl_http_output(&format!("ok\n{CURL_HTTP_STATUS_MARKER}200\r")).is_none());
        assert!(parse_curl_http_output(&format!("ok\n{CURL_HTTP_STATUS_MARKER}99\n")).is_none());
        assert!(parse_curl_http_output(&format!("ok\n{CURL_HTTP_STATUS_MARKER}600\n")).is_none());
        assert!(
            parse_curl_http_output(&format!("ok\n{CURL_HTTP_STATUS_MARKER}200\nextra\n")).is_none()
        );
        assert_eq!(
            parse_curl_http_output(&format!("ok\n{CURL_HTTP_STATUS_MARKER}200\r\n")),
            Some(("ok", 200))
        );
        assert_eq!(
            parse_curl_http_output(&format!("ok\n{CURL_HTTP_STATUS_MARKER}429\n")),
            Some(("ok", 429))
        );
        Ok(())
    }

    #[test]
    fn backoff_respects_expiry_credential_fingerprint_and_newer_writes()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_dir = tmp.path().join(".cache");
        let now = 1_800_000_000_u64;
        let fp_a = hash_cred_generation("api", b"gen-a");
        let fp_b = hash_cred_generation("api", b"gen-b");
        assert_ne!(fp_a, fp_b);
        assert_eq!(fp_a.len(), 64);

        let backoff = ApiBackoffState {
            retry_after_unix: now + 300,
            written_at_unix: now + 5,
            cred_fingerprint: Some(fp_a.clone()),
            reason: "unauthorized".to_owned(),
        };
        persist_pace_cache_json(&cache_dir, "test-backoff.json", &backoff);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(cache_dir.join("pace/test-backoff.json"))?
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let home = tmp.path().to_string_lossy();
        let is_cred = |r: &str| r == "unauthorized";
        assert!(
            load_active_backoff(
                &fs_handle,
                &home,
                "test-backoff.json",
                now + 10,
                Some(&fp_a),
                is_cred
            )
            .is_some()
        );
        assert!(
            load_active_backoff(
                &fs_handle,
                &home,
                "test-backoff.json",
                now + 10,
                Some(&fp_b),
                is_cred
            )
            .is_none()
        );
        assert!(
            load_active_backoff(
                &fs_handle,
                &home,
                "test-backoff.json",
                now + 10,
                None,
                is_cred
            )
            .is_none()
        );
        // Non-credential-sensitive reason stays active even with a different fingerprint.
        assert!(
            load_active_backoff(
                &fs_handle,
                &home,
                "test-backoff.json",
                now + 10,
                Some(&fp_b),
                |_| false
            )
            .is_some()
        );

        clear_backoff_if_older(&cache_dir, "test-backoff.json", now, now + 6);
        assert!(cache_dir.join("pace/test-backoff.json").exists());
        clear_backoff_if_older(&cache_dir, "test-backoff.json", now + 10, now + 11);
        assert!(!cache_dir.join("pace/test-backoff.json").exists());

        #[cfg(unix)]
        {
            let target = tmp.path().join("outside.json");
            fs::write(&target, "untouched")?;
            fs::create_dir_all(cache_dir.join("pace"))?;
            std::os::unix::fs::symlink(&target, cache_dir.join("pace/link.json"))?;
            persist_pace_cache_json(&cache_dir, "link.json", &backoff);
            assert_eq!(fs::read_to_string(&target)?, "untouched");
        }
        Ok(())
    }
}
