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
    /// Returns the user's home directory path (e.g. `/home/matt`) without reading secrets.
    fn home_dir(&self) -> Option<&str>;
    /// Returns the resolved XDG/platform cache root (e.g. `~/.cache` or `$XDG_CACHE_HOME`).
    fn cache_dir(&self) -> Option<String>;
    /// Returns the resolved XDG/platform config root (e.g. `~/.config` or `$XDG_CONFIG_HOME`).
    fn config_dir(&self) -> Option<String>;
    /// Returns the resolved XDG/platform data root (e.g. `~/.local/share` or `$XDG_DATA_HOME`).
    fn data_dir(&self) -> Option<String>;
    /// Returns true when `path` is an existing directory.
    fn is_dir(&self, path: &str) -> bool;
    /// Returns file modification time in whole UNIX seconds.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if metadata cannot be read.
    fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError>;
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
