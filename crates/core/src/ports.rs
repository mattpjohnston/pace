use crate::domain::ProviderId;
use core::fmt;
use thiserror::Error;

/// Errors produced by filesystem boundary implementations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FsError {
    /// Target path does not exist.
    #[error("path not found: {0}")]
    NotFound(String),
    /// Target path could not be read as UTF-8 text or accessed due to permissions.
    #[error("unable to read {path}: {reason}")]
    ReadFailed {
        /// Path attempted.
        path: String,
        /// Sanitized error string.
        reason: String,
    },
}

/// Captured stdout/stderr and exit code from a bounded-timeout external CLI invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// Process exit status (`0` on success).
    pub exit_code: i32,
    /// Captured UTF-8 stdout.
    pub stdout: String,
    /// Captured UTF-8 stderr.
    pub stderr: String,
}

/// Errors produced when executing a bounded external CLI probe.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CommandError {
    /// Command binary was not found on `$PATH`.
    #[error("command not found: {0}")]
    NotFound(String),
    /// Command exceeded its timeout budget and was terminated.
    #[error("command `{program}` timed out after {timeout_ms}ms")]
    TimedOut {
        /// Binary name.
        program: String,
        /// Timeout ceiling in milliseconds.
        timeout_ms: u64,
    },
    /// Command failed to spawn or capture output.
    #[error("command `{program}` failed: {reason}")]
    ExecutionFailed {
        /// Binary name.
        program: String,
        /// Sanitized reason.
        reason: String,
    },
}

/// Pure clock boundary allowing deterministic simulation and testing.
pub trait Clock: Send + Sync {
    /// Current UNIX timestamp in whole seconds.
    fn now_unix_secs(&self) -> u64;
}

/// Pure filesystem boundary isolating `pace-core` and provider parsers from OS IO.
pub trait FileSystem: Send + Sync {
    /// Returns the user's home directory path (e.g. `/home/user`) without reading secrets.
    fn home_dir(&self) -> Option<&str>;
    /// Returns the resolved XDG/platform cache root (e.g. `~/.cache` or `$XDG_CACHE_HOME`).
    fn cache_dir(&self) -> Option<String>;
    /// Returns the resolved XDG/platform config root (e.g. `~/.config` or `$XDG_CONFIG_HOME`).
    fn config_dir(&self) -> Option<String>;
    /// Returns the resolved XDG/platform data root (e.g. `~/.local/share` or `$XDG_DATA_HOME`).
    fn data_dir(&self) -> Option<String>;
    /// Returns true when `path` is an existing directory.
    fn is_dir(&self, path: &str) -> bool;
    /// Returns true when `path` is a real directory and not a symbolic link.
    fn is_real_dir(&self, path: &str) -> bool {
        self.is_dir(path)
    }
    /// Checks whether `path` is a real (non-symlink) directory while preserving permission/IO errors.
    ///
    /// Returns `Ok(false)` when `path` is missing or is not a real directory (such as a symlink
    /// or regular file), and `Err(FsError)` when metadata inspection fails due to read errors.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if directory metadata cannot be inspected due to permission or IO errors.
    fn check_real_dir(&self, path: &str) -> Result<bool, FsError> {
        Ok(self.is_real_dir(path))
    }
    /// Resolves `path` to an existing directory path, following symlinks on the directory path
    /// itself while returning `Err` for dangling or unreadable symlink targets.
    ///
    /// Returns `Ok(None)` when `path` does not exist or is a non-directory regular file,
    /// `Ok(Some(resolved))` when `path` resolves to an existing directory, and `Err(FsError)`
    /// when `path` is a dangling/non-directory symlink or cannot be inspected due to I/O errors.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if directory resolution fails due to broken symlinks or I/O errors.
    fn resolve_dir(&self, path: &str) -> Result<Option<String>, FsError> {
        if self.check_real_dir(path)? {
            Ok(Some(path.to_owned()))
        } else {
            Ok(None)
        }
    }
    /// Returns file modification time in whole UNIX seconds.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if metadata cannot be read.
    fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError>;
    /// Returns file modification time in UNIX nanoseconds (used for fine-grained cache invalidation).
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if metadata cannot be read.
    fn file_mtime_nanos(&self, path: &str) -> Result<u128, FsError> {
        Ok(u128::from(self.mtime_unix_secs(path)?).saturating_mul(1_000_000_000))
    }
    /// Returns file size in bytes (used for incremental session-log caching).
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if metadata cannot be read.
    fn file_size_bytes(&self, path: &str) -> Result<u64, FsError> {
        let _ = path;
        Ok(0)
    }
    /// Returns an optional platform file identity `(device_id, inode)` for regular files so
    /// hardlinked copies of the same log are scanned only once.
    fn file_identity(&self, path: &str) -> Option<(u64, u64)> {
        let _ = path;
        None
    }
    /// Reads a UTF-8 file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the path is missing or unreadable.
    fn read_to_string(&self, path: &str) -> Result<String, FsError>;
    /// Reads up to `max_bytes` from the start of `path`, discarding any trailing partial line when truncated.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the path is missing or unreadable.
    fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, FsError>;
    /// Reads at most `max_bytes` raw bytes from the start of `path`, returning `(bytes, truncated)` where `truncated` is `true` iff the file exceeds `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the path is missing or unreadable.
    fn read_bytes_bounded(&self, path: &str, max_bytes: usize) -> Result<(Vec<u8>, bool), FsError>;
    /// Reads at most `max_bytes` raw bytes from a regular file without following symlinks or
    /// blocking on FIFOs/devices.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the path is missing, not a regular file, or unreadable.
    fn read_regular_bytes_bounded(
        &self,
        path: &str,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, bool), FsError> {
        self.read_bytes_bounded(path, max_bytes)
    }
    /// Reads up to `max_bytes` from the end of `path`, discarding any partial leading line.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the path is missing or unreadable.
    fn read_tail(&self, path: &str, max_bytes: usize) -> Result<String, FsError>;
    /// Streams up to the last `max_scan_bytes` of `path` line-by-line, keeping trimmed lines containing `needle` up to `max_out_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the path is missing or unreadable.
    fn read_tail_filtered(
        &self,
        path: &str,
        max_scan_bytes: usize,
        needle: &str,
        max_out_bytes: usize,
    ) -> Result<Vec<String>, FsError>;
    /// Streams a regular file line-by-line without total-file truncation, invoking `visit` on
    /// each trimmed non-empty line matching `needles`. Records exceeding the reader’s
    /// size limit after compaction are skipped without discarding the rest of the file.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the path is missing, not a regular file, or fails during reading.
    fn visit_lines_matching(
        &self,
        path: &str,
        needles: &[&str],
        visit: &mut dyn FnMut(&str),
    ) -> Result<(), FsError> {
        let raw = self.read_to_string(path)?;
        for line in raw.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && needles.iter().any(|n| trimmed.contains(n)) {
                visit(trimmed);
            }
        }
        Ok(())
    }
    /// Lists child entry names (filenames only) under `dir_path`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if `dir_path` is missing or unreadable.
    fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError>;
}

/// Pure command-execution boundary isolating CLI calls (e.g. `agy usage --json`) for tests.
pub trait CommandRunner: Send + Sync {
    /// Executes `program` with `args` under a strict `timeout_ms` deadline.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] if the binary is absent, fails to spawn, or exceeds `timeout_ms`.
    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError>;

    /// Executes `program` with `args` under `timeout_ms`, rejecting stdout beyond
    /// `max_stdout_bytes` and (in OS runners) invalid UTF-8 or Windows batch scripts.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] if execution fails, times out, or exceeds `max_stdout_bytes`.
    fn run_bounded(
        &self,
        program: &str,
        args: &[&str],
        timeout_ms: u64,
        max_stdout_bytes: usize,
    ) -> Result<CommandOutput, CommandError> {
        let out = self.run(program, args, timeout_ms)?;
        if out.stdout.len() > max_stdout_bytes {
            return Err(CommandError::ExecutionFailed {
                program: program.to_owned(),
                reason: format!("stdout exceeded {max_stdout_bytes} byte limit"),
            });
        }
        Ok(out)
    }

    /// Executes `program` with `args`, writes `stdin_payload` then closes stdin (EOF),
    /// and waits for process exit under a strict `timeout_ms` deadline.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] if the binary is absent, fails to spawn, fails I/O, or times out.
    fn run_with_stdin(
        &self,
        program: &str,
        args: &[&str],
        stdin_payload: &str,
        timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        let _ = (args, stdin_payload, timeout_ms);
        Err(CommandError::NotFound(program.to_owned()))
    }

    /// Executes `program` with `args`, writes `stdin_payload` while keeping stdin open, and stops
    /// as soon as an output line satisfies `stop_predicate` or `timeout_ms` expires.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] if the binary is absent, fails to spawn, fails I/O, or times out.
    fn run_stdin_until(
        &self,
        program: &str,
        args: &[&str],
        stdin_payload: &str,
        stop_predicate: &dyn Fn(&str) -> bool,
        timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        let _ = (args, stdin_payload, stop_predicate, timeout_ms);
        Err(CommandError::NotFound(program.to_owned()))
    }
}

/// Errors produced by OS keychain or platform secret-store operations.
///
/// Inner backend detail strings are redacted in both [`fmt::Display`] and [`fmt::Debug`] so
/// upstream credential material can never leak into logs or diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub enum SecretStoreError {
    /// Requested secret entry does not exist.
    NotFound,
    /// Secret store backend is unavailable on this host or session.
    Unavailable(String),
    /// Access to the secret store was denied by OS permissions or policy.
    PermissionDenied(String),
    /// Provider or account lookup key failed validation.
    InvalidKey(String),
    /// Underlying secret store I/O failure.
    Io(String),
}

impl SecretStoreError {
    const fn label(&self) -> &'static str {
        match self {
            Self::NotFound => "NotFound",
            Self::Unavailable(_) => "Unavailable",
            Self::PermissionDenied(_) => "PermissionDenied",
            Self::InvalidKey(_) => "InvalidKey",
            Self::Io(_) => "Io",
        }
    }

    const fn message(&self) -> &'static str {
        match self {
            Self::NotFound => "secret not found",
            Self::Unavailable(_) => "secret store unavailable (<redacted>)",
            Self::PermissionDenied(_) => "secret store permission denied (<redacted>)",
            Self::InvalidKey(_) => "invalid secret store key (<redacted>)",
            Self::Io(_) => "secret store I/O error (<redacted>)",
        }
    }
}

impl fmt::Debug for SecretStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("SecretStoreError::NotFound"),
            _ => write!(f, "SecretStoreError::{}(<redacted>)", self.label()),
        }
    }
}

impl fmt::Display for SecretStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for SecretStoreError {}

/// Pure boundary for reading and writing provider credentials in a platform secret store.
pub trait SecretStore: Send + Sync {
    /// Returns `true` when this store is a disabled fixture/no-op implementation.
    fn is_disabled(&self) -> bool {
        false
    }

    /// Reads the secret stored for `(provider, account)`, returning `Ok(None)` when absent.
    ///
    /// # Errors
    ///
    /// Returns [`SecretStoreError`] if the backend is unavailable, denied, rejects the key, or fails I/O.
    fn get(&self, provider: ProviderId, account: &str) -> Result<Option<String>, SecretStoreError>;

    /// Stores or replaces the secret for `(provider, account)`.
    ///
    /// # Errors
    ///
    /// Returns [`SecretStoreError`] if the backend is unavailable, denied, rejects the key, or fails I/O.
    fn set(
        &self,
        provider: ProviderId,
        account: &str,
        secret: &str,
    ) -> Result<(), SecretStoreError>;

    /// Deletes the secret for `(provider, account)`, returning `Ok(true)` if an entry existed.
    ///
    /// # Errors
    ///
    /// Returns [`SecretStoreError`] if the backend is unavailable, denied, rejects the key, or fails I/O.
    fn delete(&self, provider: ProviderId, account: &str) -> Result<bool, SecretStoreError>;
}

#[cfg(test)]
mod tests {
    use super::SecretStoreError;

    #[test]
    fn secret_store_error_redacts_payloads_in_display_and_debug() {
        let sentinel = "sk-sentinel-SECRET-value-999";
        let errors = [
            SecretStoreError::NotFound,
            SecretStoreError::Unavailable(sentinel.to_owned()),
            SecretStoreError::PermissionDenied(sentinel.to_owned()),
            SecretStoreError::InvalidKey(sentinel.to_owned()),
            SecretStoreError::Io(sentinel.to_owned()),
        ];
        for err in errors {
            let disp = format!("{err}");
            let dbg = format!("{err:?}");
            assert!(!disp.contains(sentinel), "Display leaked secret: {disp}");
            assert!(!dbg.contains(sentinel), "Debug leaked secret: {dbg}");
        }
    }
}
