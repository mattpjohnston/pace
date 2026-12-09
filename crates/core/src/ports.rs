use crate::domain::{ProviderId, ProviderSnapshot};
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

/// Pure clock boundary allowing deterministic simulation and testing.
pub trait Clock: Send + Sync {
    /// Current UNIX timestamp in whole seconds.
    fn now_unix_secs(&self) -> u64;
}

/// Pure filesystem boundary isolating `pace-core` and provider parsers from `std::fs`.
pub trait FileSystem: Send + Sync {
    /// Returns the user's home directory path (e.g. `/home/matt`) without reading secrets.
    fn home_dir(&self) -> Option<&str>;
    /// Returns true when the path exists on disk (file or directory).
    fn exists(&self, path: &str) -> bool;
    /// Reads a UTF-8 file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the path is missing or unreadable.
    fn read_to_string(&self, path: &str) -> Result<String, FsError>;
    /// Lists child entry names (filenames only) under `dir_path`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if `dir_path` is missing or unreadable.
    fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError>;
}

/// Provider telemetry adapter contract implemented by each Tier-1 provider in `pace-providers`.
pub trait ProviderAdapter: Send + Sync {
    /// Canonical provider identifier.
    fn id(&self) -> ProviderId;
    /// Probes local state/snapshots using injected `fs` and `clock` without touching secrets.
    fn probe(&self, fs: &dyn FileSystem, clock: &dyn Clock) -> ProviderSnapshot;
}
