use pace_core::{Clock, FileSystem, FsError};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Wall-clock boundary backed by `std::time::SystemTime`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
}

/// Real local filesystem boundary scoped to an explicit home or fixture directory.
#[derive(Debug, Clone)]
pub struct RealFileSystem {
    home: Option<String>,
}

impl RealFileSystem {
    /// Reads `HOME` (or `USERPROFILE` on Windows) once at boundary initialization.
    #[must_use]
    pub fn from_env() -> Self {
        let home = std::env::var("HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("USERPROFILE")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        Self { home }
    }

    /// Creates a filesystem handle rooted at a specific directory (used for `--fixture-dir` and tests).
    #[must_use]
    pub fn with_home(home_dir: impl Into<String>) -> Self {
        Self {
            home: Some(home_dir.into()),
        }
    }
}

impl FileSystem for RealFileSystem {
    fn home_dir(&self) -> Option<&str> {
        self.home.as_deref()
    }

    fn exists(&self, path: &str) -> bool {
        PathBuf::from(path).exists()
    }

    fn read_to_string(&self, path: &str) -> Result<String, FsError> {
        let pb = PathBuf::from(path);
        if !pb.exists() {
            return Err(FsError::NotFound(path.to_owned()));
        }
        std::fs::read_to_string(&pb).map_err(|err| FsError::ReadFailed {
            path: path.to_owned(),
            reason: err.kind().to_string(),
        })
    }

    fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError> {
        let pb = PathBuf::from(dir_path);
        if !pb.exists() {
            return Err(FsError::NotFound(dir_path.to_owned()));
        }
        let entries = std::fs::read_dir(&pb).map_err(|err| FsError::ReadFailed {
            path: dir_path.to_owned(),
            reason: err.kind().to_string(),
        })?;
        let mut names = Vec::new();
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_owned());
            }
        }
        names.sort();
        Ok(names)
    }
}
