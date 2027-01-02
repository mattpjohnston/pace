use pace_core::{Clock, CommandError, CommandOutput, CommandRunner, FileSystem, FsError};
use std::collections::HashSet;
use std::collections::VecDeque;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_CMD_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_BOUNDED_STDERR_BYTES: usize = 16 * 1024;
const PIPE_CHUNK_BYTES: usize = 8 * 1024;
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(250);
pub(crate) const CLEANUP_HELPER_TIMEOUT: Duration = Duration::from_secs(2);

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

/// Returns the host system's current local UTC offset in seconds.
#[must_use]
pub fn local_utc_offset_secs() -> i32 {
    jiff::tz::TimeZone::system()
        .to_offset(jiff::Timestamp::now())
        .seconds()
}

#[cfg(target_os = "macos")]
fn is_macos_system_root_symlink(prefix: &Path) -> bool {
    matches!(prefix.to_str(), Some("/tmp" | "/var" | "/etc"))
}

#[cfg(not(target_os = "macos"))]
const fn is_macos_system_root_symlink(_prefix: &Path) -> bool {
    false
}

/// Checks normalized components of `path` and returns `true` if any existing component is a
/// symlink or non-directory (allowing macOS `/tmp`, `/var`, `/etc` system roots) or fails to stat
/// with a non-`NotFound` error.
pub(crate) fn path_has_symlink_component(path: &Path) -> bool {
    let norm: PathBuf = path.components().collect();
    let target = if norm.as_os_str().is_empty() {
        path
    } else {
        norm.as_path()
    };
    let mut cur = PathBuf::new();
    for comp in target.components() {
        match comp {
            std::path::Component::RootDir
            | std::path::Component::Prefix(_)
            | std::path::Component::CurDir => {
                cur.push(comp);
            }
            _ => {
                cur.push(comp);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_dir() => {}
                    Ok(meta)
                        if meta.file_type().is_symlink() && is_macos_system_root_symlink(&cur) => {}
                    Err(err) if err.kind() == ErrorKind::NotFound => break,
                    Ok(_) | Err(_) => return true,
                }
            }
        }
    }
    false
}

/// Checks that `path` and every existing ancestor component (allowing macOS `/tmp`, `/var`,
/// `/etc` system roots) is a real directory, returning `Ok(false)` on missing or symlinked paths
/// and preserving `Err` for permission or I/O failures.
pub(crate) fn check_real_dir_no_symlink_ancestors(path: &Path) -> std::io::Result<bool> {
    let norm: PathBuf = path.components().collect();
    let target = if norm.as_os_str().is_empty() {
        path
    } else {
        norm.as_path()
    };
    let mut cur = PathBuf::new();
    let mut saw_named = false;
    for comp in target.components() {
        match comp {
            std::path::Component::RootDir
            | std::path::Component::Prefix(_)
            | std::path::Component::CurDir => {
                cur.push(comp);
            }
            _ => {
                saw_named = true;
                cur.push(comp);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_dir() => {}
                    Ok(meta)
                        if meta.file_type().is_symlink() && is_macos_system_root_symlink(&cur) => {}
                    Ok(_) => return Ok(false),
                    Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
                    Err(err) => return Err(err),
                }
            }
        }
    }
    if !saw_named {
        return match fs::symlink_metadata(target) {
            Ok(meta) => Ok(meta.file_type().is_dir()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        };
    }
    Ok(true)
}

/// Opens an existing regular file without following symlinks or blocking on FIFOs/devices.
///
/// Checks `symlink_metadata` before `open()` so special files such as FIFOs are rejected
/// immediately, passes `O_NOFOLLOW | O_NONBLOCK` on verified Unix targets, and verifies post-open
/// `fstat` matches the checked `(dev, ino)` regular file.
pub(crate) fn open_regular_file_nofollow(path: &Path) -> std::io::Result<File> {
    let sym_meta = fs::symlink_metadata(path)?;
    if !sym_meta.file_type().is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[cfg(target_os = "macos")]
        const NOFOLLOW_NONBLOCK: i32 = 0x0100 | 0x0004;
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
        const NOFOLLOW_NONBLOCK: i32 = 0x20000 | 0x0800;
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        const NOFOLLOW_NONBLOCK: i32 = 0x8000 | 0x0800;
        #[cfg(any(
            target_os = "macos",
            all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
            )
        ))]
        opts.custom_flags(NOFOLLOW_NONBLOCK);
    }

    let file = opts.open(path)?;
    let opened_meta = file.metadata()?;
    if !opened_meta.file_type().is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (opened_meta.dev(), opened_meta.ino()) != (sym_meta.dev(), sym_meta.ino()) {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "file changed during open",
            ));
        }
    }
    Ok(file)
}

/// Opens or creates a regular lock file without following symlinks or blocking on FIFOs/devices.
pub(crate) fn open_lock_file_nofollow(path: &Path) -> std::io::Result<File> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "lock target is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[cfg(target_os = "macos")]
        const NOFOLLOW_NONBLOCK: i32 = 0x0100 | 0x0004;
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
        const NOFOLLOW_NONBLOCK: i32 = 0x20000 | 0x0800;
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        const NOFOLLOW_NONBLOCK: i32 = 0x8000 | 0x0800;
        opts.mode(0o600);
        #[cfg(any(
            target_os = "macos",
            all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
            )
        ))]
        opts.custom_flags(NOFOLLOW_NONBLOCK);
    }

    let file = opts.open(path)?;
    let opened_meta = file.metadata()?;
    if !opened_meta.file_type().is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "lock target is not a regular file",
        ));
    }
    Ok(file)
}

fn read_file_bounded(file: File, path: &str, max_bytes: usize) -> Result<(Vec<u8>, bool), FsError> {
    let limit = u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let mut buf = Vec::new();
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| map_io_err(path, &err))?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }
    Ok((buf, truncated))
}

/// Fast raw-byte substring prefilter avoiding `slice::windows` overhead on multi-gigabyte logs.
fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    let n = needle.len();
    if n == 0 || haystack.len() < n {
        return false;
    }
    if n == 1 {
        return haystack.contains(&needle[0]);
    }
    // Anchor on `needle[1]` (the first key character after `"` for JSON key needles) to skip
    // frequent quote delimiters before verifying full slice equality.
    let anchor = needle[1];
    let first = needle[0];
    let last = needle[n - 1];
    let limit = haystack.len() - n;
    let mut i = 0;
    while i <= limit {
        let Some(offset) = haystack[i + 1..=limit + 1]
            .iter()
            .position(|&b| b == anchor)
        else {
            return false;
        };
        let pos = i + offset;
        if haystack[pos] == first
            && haystack[pos + n - 1] == last
            && &haystack[pos..pos + n] == needle
        {
            return true;
        }
        i = pos + 1;
    }
    false
}

/// Real local filesystem boundary scoped to an explicit home and XDG directories.
#[derive(Debug, Clone)]
pub struct RealFileSystem {
    home: Option<String>,
    xdg_cache: Option<String>,
    xdg_config: Option<String>,
    xdg_data: Option<String>,
}

impl RealFileSystem {
    /// Reads `HOME`/`USERPROFILE` and XDG environment variables once at boundary initialization.
    #[must_use]
    pub fn from_env() -> Self {
        let non_empty_env = |key: &str| env::var(key).ok().filter(|v| !v.is_empty());
        let home = non_empty_env("HOME").or_else(|| non_empty_env("USERPROFILE"));
        Self {
            home,
            xdg_cache: non_empty_env("XDG_CACHE_HOME"),
            xdg_config: non_empty_env("XDG_CONFIG_HOME"),
            xdg_data: non_empty_env("XDG_DATA_HOME"),
        }
    }

    /// Creates a filesystem handle rooted at a specific directory (for `--fixture-dir` and tests).
    #[must_use]
    pub fn with_home(home_dir: impl Into<String>) -> Self {
        let home = home_dir.into();
        let cache = PathBuf::from(&home)
            .join(".cache")
            .to_string_lossy()
            .into_owned();
        let config = PathBuf::from(&home)
            .join(".config")
            .to_string_lossy()
            .into_owned();
        let data = PathBuf::from(&home)
            .join(".local")
            .join("share")
            .to_string_lossy()
            .into_owned();
        Self {
            home: Some(home),
            xdg_cache: Some(cache),
            xdg_config: Some(config),
            xdg_data: Some(data),
        }
    }
}

fn map_io_err(path: &str, err: &std::io::Error) -> FsError {
    if err.kind() == ErrorKind::NotFound {
        FsError::NotFound(path.to_owned())
    } else if err.kind() == ErrorKind::InvalidInput && err.to_string() == "not a regular file" {
        FsError::ReadFailed {
            path: path.to_owned(),
            reason: "not a regular file".to_owned(),
        }
    } else {
        FsError::ReadFailed {
            path: path.to_owned(),
            reason: err.kind().to_string(),
        }
    }
}

enum CompactStrState {
    Outside,
    Keeping { escaped: bool },
    Dropping { escaped: bool },
}

struct JsonStringCompactor {
    out: Vec<u8>,
    state: CompactStrState,
    str_open_pos: usize,
    str_bytes: usize,
    overflowed: bool,
}

impl JsonStringCompactor {
    const MAX_COMPACT_STR_BYTES: usize = 4096;
    const MAX_COMPACT_LINE_BYTES: usize = 16 * 1024 * 1024;

    fn from_initial(initial: &[u8]) -> Self {
        let mut compactor = Self {
            out: Vec::with_capacity(initial.len().min(64 * 1024)),
            state: CompactStrState::Outside,
            str_open_pos: 0,
            str_bytes: 0,
            overflowed: false,
        };
        compactor.push_bytes(initial);
        compactor
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if self.overflowed {
            return;
        }
        for &b in bytes {
            match self.state {
                CompactStrState::Outside => {
                    self.push_raw(b);
                    if b == b'"' {
                        self.state = CompactStrState::Keeping { escaped: false };
                        self.str_open_pos = self.out.len();
                        self.str_bytes = 0;
                    }
                }
                CompactStrState::Keeping { escaped: true } => {
                    self.state = CompactStrState::Keeping { escaped: false };
                    self.push_content_byte(b);
                }
                CompactStrState::Keeping { escaped: false } => {
                    if b == b'\\' {
                        self.state = CompactStrState::Keeping { escaped: true };
                        self.push_content_byte(b);
                    } else if b == b'"' {
                        self.state = CompactStrState::Outside;
                        self.push_raw(b'"');
                    } else {
                        self.push_content_byte(b);
                    }
                }
                CompactStrState::Dropping { escaped: true } => {
                    self.state = CompactStrState::Dropping { escaped: false };
                }
                CompactStrState::Dropping { escaped: false } => {
                    if b == b'\\' {
                        self.state = CompactStrState::Dropping { escaped: true };
                    } else if b == b'"' {
                        self.state = CompactStrState::Outside;
                        self.push_raw(b'"');
                    }
                }
            }
            if self.overflowed {
                return;
            }
        }
    }

    fn push_content_byte(&mut self, b: u8) {
        self.str_bytes = self.str_bytes.saturating_add(1);
        if self.str_bytes > Self::MAX_COMPACT_STR_BYTES {
            self.out.truncate(self.str_open_pos);
            self.state = CompactStrState::Dropping {
                escaped: matches!(self.state, CompactStrState::Keeping { escaped: true }),
            };
            return;
        }
        self.push_raw(b);
    }

    fn push_raw(&mut self, b: u8) {
        if self.out.len() >= Self::MAX_COMPACT_LINE_BYTES {
            self.overflowed = true;
            self.out.clear();
            return;
        }
        self.out.push(b);
    }
}

fn read_visit_line(
    reader: &mut BufReader<File>,
    path: &str,
    scratch: &mut Vec<u8>,
) -> Result<Option<JsonStringCompactor>, FsError> {
    const COMPACT_TRIGGER_BYTES: usize = 1024 * 1024;
    scratch.clear();
    let mut compactor: Option<JsonStringCompactor> = None;
    loop {
        let buf = reader.fill_buf().map_err(|err| map_io_err(path, &err))?;
        if buf.is_empty() {
            break;
        }
        let newline_pos = buf.iter().position(|&b| b == b'\n');
        let take_len = newline_pos.map_or(buf.len(), |pos| pos + 1);
        let chunk = &buf[..take_len];
        if let Some(ref mut comp) = compactor {
            comp.push_bytes(chunk);
        } else if scratch.len().saturating_add(take_len) <= COMPACT_TRIGGER_BYTES {
            scratch.extend_from_slice(chunk);
        } else {
            let mut comp = JsonStringCompactor::from_initial(scratch);
            scratch.clear();
            comp.push_bytes(chunk);
            compactor = Some(comp);
        }
        reader.consume(take_len);
        if newline_pos.is_some() {
            break;
        }
    }
    Ok(compactor)
}

impl FileSystem for RealFileSystem {
    fn home_dir(&self) -> Option<&str> {
        self.home.as_deref()
    }

    fn cache_dir(&self) -> Option<String> {
        self.xdg_cache.clone().or_else(|| {
            self.home
                .as_deref()
                .map(|h| Path::new(h).join(".cache").to_string_lossy().into_owned())
        })
    }

    fn config_dir(&self) -> Option<String> {
        self.xdg_config.clone().or_else(|| {
            self.home
                .as_deref()
                .map(|h| Path::new(h).join(".config").to_string_lossy().into_owned())
        })
    }

    fn data_dir(&self) -> Option<String> {
        self.xdg_data.clone().or_else(|| {
            self.home.as_deref().map(|h| {
                Path::new(h)
                    .join(".local")
                    .join("share")
                    .to_string_lossy()
                    .into_owned()
            })
        })
    }

    fn is_dir(&self, path: &str) -> bool {
        fs::metadata(path).is_ok_and(|meta| meta.is_dir())
    }

    fn file_identity(&self, path: &str) -> Option<(u64, u64)> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let target = Path::new(path);
            let parent = target.parent().unwrap_or(target);
            if path_has_symlink_component(parent) {
                return None;
            }
            let meta = fs::symlink_metadata(target).ok()?;
            meta.file_type()
                .is_file()
                .then_some((meta.dev(), meta.ino()))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None
        }
    }

    fn is_real_dir(&self, path: &str) -> bool {
        self.check_real_dir(path).unwrap_or(false)
    }

    fn check_real_dir(&self, path: &str) -> Result<bool, FsError> {
        check_real_dir_no_symlink_ancestors(Path::new(path)).map_err(|err| map_io_err(path, &err))
    }

    fn resolve_dir(&self, path: &str) -> Result<Option<String>, FsError> {
        let target = Path::new(path);
        if check_real_dir_no_symlink_ancestors(target).map_err(|err| map_io_err(path, &err))? {
            return Ok(Some(path.to_owned()));
        }
        match fs::symlink_metadata(target) {
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(map_io_err(path, &err)),
            Ok(meta) if !meta.file_type().is_dir() && !meta.file_type().is_symlink() => {
                return Ok(None);
            }
            Ok(_) => {}
        }
        let canon = fs::canonicalize(target).map_err(|err| FsError::ReadFailed {
            path: path.to_owned(),
            reason: err.kind().to_string(),
        })?;
        let meta = fs::metadata(&canon).map_err(|err| map_io_err(path, &err))?;
        if !meta.is_dir() {
            return Err(FsError::ReadFailed {
                path: path.to_owned(),
                reason: "not a directory".to_owned(),
            });
        }
        Ok(Some(canon.to_string_lossy().into_owned()))
    }

    fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError> {
        let meta = fs::metadata(path).map_err(|err| map_io_err(path, &err))?;
        let modified = meta.modified().map_err(|err| map_io_err(path, &err))?;
        let secs = modified
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Ok(secs)
    }

    fn file_mtime_nanos(&self, path: &str) -> Result<u128, FsError> {
        let meta = fs::symlink_metadata(path).map_err(|err| map_io_err(path, &err))?;
        if !meta.file_type().is_file() {
            return Err(FsError::ReadFailed {
                path: path.to_owned(),
                reason: "not a regular file".to_owned(),
            });
        }
        let modified = meta.modified().map_err(|err| map_io_err(path, &err))?;
        Ok(modified
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()))
    }

    fn file_size_bytes(&self, path: &str) -> Result<u64, FsError> {
        let meta = fs::symlink_metadata(path).map_err(|err| map_io_err(path, &err))?;
        if !meta.file_type().is_file() {
            return Err(FsError::ReadFailed {
                path: path.to_owned(),
                reason: "not a regular file".to_owned(),
            });
        }
        Ok(meta.len())
    }

    fn read_to_string(&self, path: &str) -> Result<String, FsError> {
        fs::read_to_string(path).map_err(|err| map_io_err(path, &err))
    }

    fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
        let (buf, truncated) = self.read_bytes_bounded(path, max_bytes)?;
        let text = String::from_utf8_lossy(&buf);
        if truncated && let Some((head, _)) = text.rsplit_once('\n') {
            return Ok(head.to_owned());
        }
        Ok(text.into_owned())
    }

    fn read_bytes_bounded(&self, path: &str, max_bytes: usize) -> Result<(Vec<u8>, bool), FsError> {
        let file = File::open(path).map_err(|err| map_io_err(path, &err))?;
        read_file_bounded(file, path, max_bytes)
    }

    fn read_regular_bytes_bounded(
        &self,
        path: &str,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, bool), FsError> {
        let file =
            open_regular_file_nofollow(Path::new(path)).map_err(|err| map_io_err(path, &err))?;
        read_file_bounded(file, path, max_bytes)
    }

    fn read_tail(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
        let mut file = File::open(path).map_err(|err| map_io_err(path, &err))?;
        let total_len = file.metadata().map_err(|err| map_io_err(path, &err))?.len();
        let max_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        let start = total_len.saturating_sub(max_u64);
        if start > 0 {
            file.seek(SeekFrom::Start(start))
                .map_err(|err| map_io_err(path, &err))?;
        }
        let mut buf = Vec::new();
        file.take(max_u64.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|err| map_io_err(path, &err))?;
        let text = String::from_utf8_lossy(&buf);
        if start > 0 {
            if let Some((_, rest)) = text.split_once('\n') {
                return Ok(rest.to_owned());
            }
            return Ok(String::new());
        }
        Ok(text.into_owned())
    }

    fn read_tail_filtered(
        &self,
        path: &str,
        max_scan_bytes: usize,
        needle: &str,
        max_out_bytes: usize,
    ) -> Result<Vec<String>, FsError> {
        let mut file =
            open_regular_file_nofollow(Path::new(path)).map_err(|err| map_io_err(path, &err))?;
        let total_len = file.metadata().map_err(|err| map_io_err(path, &err))?.len();
        let scan_u64 = u64::try_from(max_scan_bytes).unwrap_or(u64::MAX);
        let start = total_len.saturating_sub(scan_u64);
        if start > 0 {
            file.seek(SeekFrom::Start(start))
                .map_err(|err| map_io_err(path, &err))?;
        }

        let mut reader = BufReader::new(file);
        let mut scratch = Vec::new();
        if start > 0 {
            // Skip partial leading line after seeking into the middle of the file.
            let _ = reader.read_until(b'\n', &mut scratch);
        }

        let mut kept: VecDeque<String> = VecDeque::new();
        let mut kept_bytes = 0_usize;
        loop {
            scratch.clear();
            let n = reader
                .read_until(b'\n', &mut scratch)
                .map_err(|err| map_io_err(path, &err))?;
            if n == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&scratch);
            let trimmed = line.trim();
            if trimmed.is_empty() || !trimmed.contains(needle) || trimmed.len() > max_out_bytes {
                continue;
            }
            let owned = trimmed.to_owned();
            kept_bytes = kept_bytes.saturating_add(owned.len());
            kept.push_back(owned);
            while kept_bytes > max_out_bytes {
                if let Some(evicted) = kept.pop_front() {
                    kept_bytes = kept_bytes.saturating_sub(evicted.len());
                } else {
                    break;
                }
            }
        }
        Ok(Vec::from(kept))
    }

    fn visit_lines_matching(
        &self,
        path: &str,
        needles: &[&str],
        visit: &mut dyn FnMut(&str),
    ) -> Result<(), FsError> {
        let file =
            open_regular_file_nofollow(Path::new(path)).map_err(|err| map_io_err(path, &err))?;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut scratch = Vec::with_capacity(8 * 1024);
        let needle_bytes: Vec<&[u8]> = needles.iter().map(|n| n.as_bytes()).collect();

        loop {
            let compactor = read_visit_line(&mut reader, path, &mut scratch)?;
            let slice = if let Some(ref comp) = compactor {
                if comp.overflowed {
                    // The reader consumed this entire record. Keep valid records on either side.
                    continue;
                }
                comp.out.as_slice()
            } else {
                if scratch.is_empty() {
                    break;
                }
                scratch.as_slice()
            };
            if slice.is_empty() {
                continue;
            }
            // Fast raw-byte prefilter avoids UTF-8/JSON work on unrelated lines.
            let matched = needle_bytes
                .iter()
                .any(|needle| contains_subslice(slice, needle));
            if !matched {
                continue;
            }
            let line = String::from_utf8_lossy(slice);
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                visit(trimmed);
            }
        }
        Ok(())
    }

    fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError> {
        let entries = fs::read_dir(dir_path).map_err(|err| map_io_err(dir_path, &err))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| map_io_err(dir_path, &err))?;
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_owned());
            }
        }
        names.sort();
        Ok(names)
    }
}

pub(crate) fn wait_for_cleanup_helper(mut child: Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    if matches!(child.try_wait(), Ok(None)) {
                        // Never block the probe thread waiting on a stalled process; reap off-thread.
                        let _ =
                            thread::Builder::new()
                                .name("pace-reap".to_owned())
                                .spawn(move || {
                                    let _ = child.wait();
                                });
                    }
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

pub(crate) fn terminate_child(mut child: Child) {
    let pid = child.id();
    #[cfg(unix)]
    {
        if crate::watchdog::is_safe_kill_target(pid, pid) && pid != std::process::id() {
            let target_group = format!("-{pid}");
            let kill_bin = if Path::new("/bin/kill").exists() {
                "/bin/kill"
            } else {
                "kill"
            };
            if let Ok(helper) = Command::new(kill_bin)
                .args(["-s", "KILL", "--", &target_group])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                wait_for_cleanup_helper(helper, CLEANUP_HELPER_TIMEOUT);
            }
        }
    }
    #[cfg(windows)]
    {
        if crate::watchdog::is_safe_kill_target(pid, pid) && pid != std::process::id() {
            let pid_str = pid.to_string();
            if let Ok(helper) = Command::new("taskkill")
                .args(["/PID", &pid_str, "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                wait_for_cleanup_helper(helper, CLEANUP_HELPER_TIMEOUT);
            }
        }
    }
    let _ = child.kill();
    wait_for_cleanup_helper(child, Duration::from_millis(250));
}

enum BoundedPipeEvent {
    Chunk(Vec<u8>),
    Overflow,
}

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    max_bytes: usize,
    fail_on_overflow: bool,
    done: Arc<AtomicBool>,
) -> (
    mpsc::Receiver<BoundedPipeEvent>,
    Option<thread::JoinHandle<()>>,
) {
    let (tx, rx) = mpsc::channel();
    let Some(mut reader) = pipe else {
        return (rx, None);
    };
    let handle = thread::spawn(move || {
        let mut buf = vec![0_u8; PIPE_CHUNK_BYTES];
        let mut total = 0_usize;
        let mut discarding = false;
        loop {
            if done.load(Ordering::Acquire) {
                break;
            }
            let max_read = if discarding || !fail_on_overflow {
                buf.len()
            } else {
                (max_bytes.saturating_sub(total))
                    .saturating_add(1)
                    .min(buf.len())
            };
            match reader.read(&mut buf[..max_read]) {
                Ok(0) => break,
                Ok(n) => {
                    if discarding {
                        if done.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    }
                    if total.saturating_add(n) > max_bytes {
                        if fail_on_overflow {
                            let _ = tx.send(BoundedPipeEvent::Overflow);
                            break;
                        }
                        let keep = max_bytes.saturating_sub(total);
                        if keep > 0 {
                            let _ = tx.send(BoundedPipeEvent::Chunk(buf[..keep].to_vec()));
                        }
                        total = max_bytes;
                        discarding = true;
                        continue;
                    }
                    total += n;
                    if tx.send(BoundedPipeEvent::Chunk(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    (rx, Some(handle))
}

fn drain_bounded_pipe_nonblocking(
    rx: &mpsc::Receiver<BoundedPipeEvent>,
    out: &mut Vec<u8>,
) -> bool {
    loop {
        match rx.try_recv() {
            Ok(BoundedPipeEvent::Chunk(chunk)) => out.extend_from_slice(&chunk),
            Ok(BoundedPipeEvent::Overflow) => return true,
            Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => return false,
        }
    }
}

struct BoundedRunOutcome {
    result: Result<CommandOutput, CommandError>,
    #[cfg(all(test, unix))]
    out_handle: Option<thread::JoinHandle<()>>,
    #[cfg(all(test, unix))]
    err_handle: Option<thread::JoinHandle<()>>,
}

fn finish_bounded_child(
    program: &str,
    guarded: &mut crate::watchdog::GuardedChild<'_>,
    out_rx: &mpsc::Receiver<BoundedPipeEvent>,
    err_rx: &mpsc::Receiver<BoundedPipeEvent>,
    reader_done: Arc<AtomicBool>,
    max_stdout_bytes: usize,
    timeout_ms: u64,
) -> Result<CommandOutput, CommandError> {
    let _reader_done_guard = SetOnDrop(reader_done);
    let tracker = crate::watchdog::DeadlineTracker::new(timeout_ms.max(50));
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    let status = wait_for_bounded_exit(
        program,
        guarded,
        out_rx,
        err_rx,
        &mut stdout_bytes,
        &mut stderr_bytes,
        max_stdout_bytes,
        timeout_ms,
        &tracker,
    )?;
    let drain_deadline = Instant::now() + PIPE_DRAIN_GRACE;
    let out_outcome = drain_bounded_pipe_until(out_rx, &mut stdout_bytes, drain_deadline);
    if matches!(out_outcome, BoundedPipeDrain::Overflow) || stdout_bytes.len() > max_stdout_bytes {
        guarded.terminate_now();
        return Err(CommandError::ExecutionFailed {
            program: program.to_owned(),
            reason: format!("stdout exceeded {max_stdout_bytes} byte limit"),
        });
    }
    let err_outcome = drain_bounded_pipe_until(err_rx, &mut stderr_bytes, drain_deadline);
    // Terminate surviving same-group grandchildren holding pipes open past grace so reader threads see EOF.
    if matches!(out_outcome, BoundedPipeDrain::TimedOut)
        || matches!(err_outcome, BoundedPipeDrain::TimedOut)
    {
        guarded.terminate_now();
    } else {
        guarded.disarm_exited();
    }
    let stdout = String::from_utf8(stdout_bytes).map_err(|_| CommandError::ExecutionFailed {
        program: program.to_owned(),
        reason: "stdout is not valid UTF-8".to_owned(),
    })?;
    Ok(CommandOutput {
        exit_code: status.code().unwrap_or(-1),
        stdout,
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundedPipeDrain {
    Eof,
    Overflow,
    TimedOut,
}

fn drain_bounded_pipe_until(
    rx: &mpsc::Receiver<BoundedPipeEvent>,
    out: &mut Vec<u8>,
    deadline: Instant,
) -> BoundedPipeDrain {
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(BoundedPipeEvent::Chunk(chunk)) => out.extend_from_slice(&chunk),
            Ok(BoundedPipeEvent::Overflow) => return BoundedPipeDrain::Overflow,
            Err(mpsc::RecvTimeoutError::Disconnected) => return BoundedPipeDrain::Eof,
            Err(mpsc::RecvTimeoutError::Timeout) => return BoundedPipeDrain::TimedOut,
        }
    }
}

/// Returns `true` when `path` targets a Windows `.bat` or `.cmd` batch script
/// (ignoring trailing dots/spaces per Win32 path normalization rules).
#[must_use]
pub(crate) fn is_windows_batch_path(path: &str) -> bool {
    let trimmed = path.trim_end_matches([' ', '.']);
    let leaf = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    Path::new(leaf)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
}

fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    let Some(mut reader) = pipe else {
        return rx;
    };
    drop(thread::spawn(move || {
        let mut buf = vec![0_u8; PIPE_CHUNK_BYTES];
        let mut total = 0_usize;
        while total < MAX_CMD_OUTPUT_BYTES {
            let max_read = (MAX_CMD_OUTPUT_BYTES - total).min(buf.len());
            match reader.read(&mut buf[..max_read]) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }));
    rx
}

fn drain_pipe_chunks(rx: &mpsc::Receiver<Vec<u8>>, deadline: Instant) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < MAX_CMD_OUTPUT_BYTES {
        let wait = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(chunk) => {
                let remaining = MAX_CMD_OUTPUT_BYTES - out.len();
                let take_len = chunk.len().min(remaining);
                out.extend_from_slice(&chunk[..take_len]);
            }
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    out
}

fn spawn_line_reader<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    let Some(reader) = pipe else {
        return rx;
    };
    drop(thread::spawn(move || {
        // Allow enough headroom past MAX_CMD_OUTPUT_BYTES so a final matched line arriving
        // right near the cap still reaches `push_line_with_match`, which enforces the stdout cap.
        let cap = u64::try_from(MAX_CMD_OUTPUT_BYTES.saturating_mul(2)).unwrap_or(u64::MAX);
        let mut limited = BufReader::new(reader.take(cap));
        let mut buf = Vec::with_capacity(1024);
        loop {
            buf.clear();
            match limited.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }));
    rx
}

fn push_line_with_match(
    line: &str,
    stdout: &mut String,
    stop_predicate: &dyn Fn(&str) -> bool,
) -> bool {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let matched = stop_predicate(trimmed);
    if matched {
        if line.len() >= MAX_CMD_OUTPUT_BYTES {
            stdout.clear();
            let mut end = MAX_CMD_OUTPUT_BYTES.min(line.len());
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            if let Some(slice) = line.get(..end) {
                stdout.push_str(slice);
            }
            return true;
        }
        let max_prefix = MAX_CMD_OUTPUT_BYTES - line.len();
        if stdout.len() > max_prefix {
            let mut drop_len = stdout.len() - max_prefix;
            while drop_len < stdout.len() && !stdout.is_char_boundary(drop_len) {
                drop_len += 1;
            }
            stdout.drain(..drop_len);
        }
        stdout.push_str(line);
        return true;
    }

    if stdout.len() < MAX_CMD_OUTPUT_BYTES {
        let remaining = MAX_CMD_OUTPUT_BYTES - stdout.len();
        if line.len() <= remaining {
            stdout.push_str(line);
        }
    }
    false
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, candidate: PathBuf) {
    if !candidate.as_os_str().is_empty() && seen.insert(candidate.clone()) {
        dirs.push(candidate);
    }
}

/// Builds a `PATH` value appending common user and package-manager bin directories.
///
/// An explicitly empty `PATH=""` (`Some("")`) is preserved as empty so sandboxed or
/// hermetic callers can opt out of host binary discovery, while unset `PATH` (`None`)
/// or minimal non-empty paths (e.g. macOS Finder `/usr/bin:/bin`) still get augmented.
#[must_use]
pub fn augmented_search_path(
    existing_path: Option<&OsStr>,
    home: Option<&str>,
    os: &str,
) -> OsString {
    if existing_path.is_some_and(OsStr::is_empty) {
        return OsString::new();
    }

    let mut dirs = Vec::new();
    let mut seen = HashSet::new();

    if let Some(raw) = existing_path {
        for dir in env::split_paths(raw) {
            push_unique_dir(&mut dirs, &mut seen, dir);
        }
    }

    if os != "windows" {
        for fixed in [
            "/opt/homebrew/bin",
            "/opt/homebrew/sbin",
            "/usr/local/bin",
            "/home/linuxbrew/.linuxbrew/bin",
        ] {
            push_unique_dir(&mut dirs, &mut seen, PathBuf::from(fixed));
        }
    }

    if let Some(home_dir) = home.filter(|s| !s.is_empty()) {
        let home_path = Path::new(home_dir);
        let rels: &[&str] = if os == "windows" {
            &[".local/bin", ".cargo/bin", ".bun/bin"]
        } else {
            &[
                ".local/bin",
                ".cargo/bin",
                ".bun/bin",
                ".antigravity/bin",
                ".grok/bin",
                ".opencode/bin",
            ]
        };
        for rel in rels {
            push_unique_dir(&mut dirs, &mut seen, home_path.join(rel));
        }
    }

    env::join_paths(&dirs)
        .unwrap_or_else(|_| existing_path.map_or_else(OsString::new, OsStr::to_os_string))
}

fn push_unique_candidate(
    candidates: &mut Vec<OsString>,
    seen: &mut HashSet<OsString>,
    path: PathBuf,
) {
    let os = path.into_os_string();
    if seen.insert(os.clone()) {
        candidates.push(os);
    }
}

fn resolve_program_candidates_filtered(
    program: &str,
    existing_path: Option<&OsStr>,
    home: Option<&str>,
    os: &str,
    allow_windows_batch: bool,
) -> Vec<OsString> {
    if program.contains('/') || program.contains('\\') {
        return vec![OsString::from(program)];
    }

    if existing_path.is_some_and(OsStr::is_empty) {
        return Vec::new();
    }

    let search = augmented_search_path(existing_path, home, os);
    let has_ext = Path::new(program).extension().is_some();
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for dir in env::split_paths(&search) {
        let direct = dir.join(program);
        if is_executable_file(&direct)
            && (allow_windows_batch || os != "windows" || !is_windows_batch_path(program))
        {
            push_unique_candidate(&mut candidates, &mut seen, direct);
        }
        if os == "windows" && !has_ext {
            let exts: &[&str] = if allow_windows_batch {
                &["exe", "cmd", "bat"]
            } else {
                &["exe"]
            };
            for ext in exts {
                let candidate = dir.join(format!("{program}.{ext}"));
                if is_executable_file(&candidate) {
                    push_unique_candidate(&mut candidates, &mut seen, candidate);
                }
            }
        }
    }

    if candidates.is_empty() {
        candidates.push(OsString::from(program));
    }
    candidates
}

/// Resolves all deduplicated executable candidates across `PATH` and common bin directories.
#[must_use]
pub fn resolve_program_candidates(
    program: &str,
    existing_path: Option<&OsStr>,
    home: Option<&str>,
    os: &str,
) -> Vec<OsString> {
    resolve_program_candidates_filtered(program, existing_path, home, os, true)
}

/// Resolves a CLI program name across `PATH` and standard user/Homebrew bin directories.
#[must_use]
pub fn resolve_program_path(
    program: &str,
    path_var: Option<&OsStr>,
    home: Option<&str>,
    os: &str,
) -> PathBuf {
    resolve_program_candidates(program, path_var, home, os)
        .into_iter()
        .next()
        .map_or_else(|| PathBuf::from(program), PathBuf::from)
}

fn spawn_first_working_candidate(
    program: &str,
    args: &[&str],
    candidates: &[OsString],
    search_path: &OsStr,
    piped_stdin: bool,
    extra_env: &[(&str, &OsStr)],
    reject_windows_batch: bool,
) -> Result<Child, CommandError> {
    let mut permission_err: Option<std::io::Error> = None;

    for executable in candidates {
        if reject_windows_batch
            && cfg!(windows)
            && is_windows_batch_path(&executable.to_string_lossy())
        {
            return Err(CommandError::ExecutionFailed {
                program: program.to_owned(),
                reason: "batch scripts (.bat/.cmd) are not allowed for direct plugin execution"
                    .to_owned(),
            });
        }
        let mut cmd = Command::new(executable);
        cmd.args(args)
            .env("PATH", search_path)
            .stdin(if piped_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for &(key, val) in extra_env {
            cmd.env(key, val);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }

        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) => match err.kind() {
                ErrorKind::NotFound => {}
                ErrorKind::PermissionDenied => {
                    if permission_err.is_none() {
                        permission_err = Some(err);
                    }
                }
                _ => {
                    return Err(CommandError::ExecutionFailed {
                        program: program.to_owned(),
                        reason: err.kind().to_string(),
                    });
                }
            },
        }
    }

    permission_err.map_or_else(
        || Err(CommandError::NotFound(program.to_owned())),
        |err| {
            Err(CommandError::ExecutionFailed {
                program: program.to_owned(),
                reason: err.kind().to_string(),
            })
        },
    )
}

struct CommandEnv<'a> {
    path_var: Option<&'a OsStr>,
    home: Option<&'a str>,
    registry_root: Option<&'a Path>,
    extra_env: &'a [(&'a str, &'a OsStr)],
    reject_windows_batch: bool,
}

fn default_registry_root_for(fs: &RealFileSystem, path_var: Option<&OsStr>) -> Option<PathBuf> {
    if path_var.is_some_and(OsStr::is_empty) {
        return None;
    }
    fs.cache_dir().map(PathBuf::from)
}

fn default_registry_root(path_var: Option<&OsStr>) -> Option<PathBuf> {
    default_registry_root_for(&RealFileSystem::from_env(), path_var)
}

/// Real OS subprocess runner enforcing a strict wall-clock deadline per CLI call.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealCommandRunner;

impl RealCommandRunner {
    /// Runs `program` with watchdog lease tracking rooted at `registry_root`.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] if the binary is missing, fails to execute, or exceeds `timeout_ms`.
    pub fn run_with_registry(
        &self,
        program: &str,
        args: &[&str],
        timeout_ms: u64,
        registry_root: Option<&Path>,
    ) -> Result<CommandOutput, CommandError> {
        let path_var = env::var_os("PATH");
        let home = env_home();
        let env_cfg = CommandEnv {
            path_var: path_var.as_deref(),
            home: home.as_deref(),
            registry_root,
            extra_env: &[],
            reject_windows_batch: false,
        };
        Self::run_with_env_and_registry(program, args, None, timeout_ms, &env_cfg)
    }

    #[cfg(all(test, unix))]
    fn run_with_stdin_and_registry(
        program: &str,
        args: &[&str],
        stdin_payload: &str,
        timeout_ms: u64,
        registry_root: Option<&Path>,
    ) -> Result<CommandOutput, CommandError> {
        let path_var = env::var_os("PATH");
        let home = env_home();
        let env_cfg = CommandEnv {
            path_var: path_var.as_deref(),
            home: home.as_deref(),
            registry_root,
            extra_env: &[],
            reject_windows_batch: false,
        };
        Self::run_with_env_and_registry(program, args, Some(stdin_payload), timeout_ms, &env_cfg)
    }

    #[cfg(all(test, unix))]
    fn run_stdin_until_with_registry(
        program: &str,
        args: &[&str],
        stdin_payload: &str,
        stop_predicate: &dyn Fn(&str) -> bool,
        timeout_ms: u64,
        registry_root: Option<&Path>,
    ) -> Result<CommandOutput, CommandError> {
        let path_var = env::var_os("PATH");
        let home = env_home();
        let env_cfg = CommandEnv {
            path_var: path_var.as_deref(),
            home: home.as_deref(),
            registry_root,
            extra_env: &[],
            reject_windows_batch: false,
        };
        Self::run_stdin_until_with_env_and_registry(
            program,
            args,
            stdin_payload,
            stop_predicate,
            timeout_ms,
            &env_cfg,
        )
    }

    #[cfg(all(test, unix))]
    fn run_with_env(
        program: &str,
        args: &[&str],
        stdin_payload: Option<&str>,
        timeout_ms: u64,
        path_var: Option<&OsStr>,
        home: Option<&str>,
    ) -> Result<CommandOutput, CommandError> {
        let env_cfg = CommandEnv {
            path_var,
            home,
            registry_root: None,
            extra_env: &[],
            reject_windows_batch: false,
        };
        Self::run_with_env_and_registry(program, args, stdin_payload, timeout_ms, &env_cfg)
    }

    fn run_bounded_with_env(
        program: &str,
        args: &[&str],
        timeout_ms: u64,
        max_stdout_bytes: usize,
        env_cfg: &CommandEnv<'_>,
    ) -> Result<CommandOutput, CommandError> {
        Self::run_bounded_with_env_handles(program, args, timeout_ms, max_stdout_bytes, env_cfg)
            .result
    }

    fn run_bounded_with_env_handles(
        program: &str,
        args: &[&str],
        timeout_ms: u64,
        max_stdout_bytes: usize,
        env_cfg: &CommandEnv<'_>,
    ) -> BoundedRunOutcome {
        if env_cfg.reject_windows_batch && cfg!(windows) && is_windows_batch_path(program) {
            return BoundedRunOutcome {
                result: Err(CommandError::ExecutionFailed {
                    program: program.to_owned(),
                    reason: "batch scripts (.bat/.cmd) are not allowed for direct plugin execution"
                        .to_owned(),
                }),
                #[cfg(all(test, unix))]
                out_handle: None,
                #[cfg(all(test, unix))]
                err_handle: None,
            };
        }
        let search_path = augmented_search_path(env_cfg.path_var, env_cfg.home, env::consts::OS);
        let candidates = resolve_program_candidates_filtered(
            program,
            env_cfg.path_var,
            env_cfg.home,
            env::consts::OS,
            !env_cfg.reject_windows_batch,
        );
        let child = match spawn_first_working_candidate(
            program,
            args,
            &candidates,
            &search_path,
            false,
            env_cfg.extra_env,
            env_cfg.reject_windows_batch,
        ) {
            Ok(child) => child,
            Err(err) => {
                return BoundedRunOutcome {
                    result: Err(err),
                    #[cfg(all(test, unix))]
                    out_handle: None,
                    #[cfg(all(test, unix))]
                    err_handle: None,
                };
            }
        };
        let registry = env_cfg
            .registry_root
            .map(|root| crate::watchdog::ProbeRegistry::for_cache_root(root.to_path_buf()));
        let mut guarded = crate::watchdog::GuardedChild::new(
            child,
            program,
            timeout_ms,
            registry.as_ref(),
            SystemClock.now_unix_secs(),
        );
        let (stdout_pipe, stderr_pipe) = guarded
            .child_mut()
            .map_or((None, None), |c| (c.stdout.take(), c.stderr.take()));
        let reader_done = Arc::new(AtomicBool::new(false));
        let (out_rx, out_handle) = spawn_bounded_pipe_reader(
            stdout_pipe,
            max_stdout_bytes,
            true,
            Arc::clone(&reader_done),
        );
        let (err_rx, err_handle) = spawn_bounded_pipe_reader(
            stderr_pipe,
            MAX_BOUNDED_STDERR_BYTES,
            false,
            Arc::clone(&reader_done),
        );
        let result = finish_bounded_child(
            program,
            &mut guarded,
            &out_rx,
            &err_rx,
            reader_done,
            max_stdout_bytes,
            timeout_ms,
        );
        #[cfg(not(all(test, unix)))]
        let _ = (out_handle, err_handle);
        BoundedRunOutcome {
            result,
            #[cfg(all(test, unix))]
            out_handle,
            #[cfg(all(test, unix))]
            err_handle,
        }
    }

    fn run_with_env_and_registry(
        program: &str,
        args: &[&str],
        stdin_payload: Option<&str>,
        timeout_ms: u64,
        env_cfg: &CommandEnv<'_>,
    ) -> Result<CommandOutput, CommandError> {
        let search_path = augmented_search_path(env_cfg.path_var, env_cfg.home, env::consts::OS);
        let candidates = resolve_program_candidates_filtered(
            program,
            env_cfg.path_var,
            env_cfg.home,
            env::consts::OS,
            !env_cfg.reject_windows_batch,
        );
        let child = spawn_first_working_candidate(
            program,
            args,
            &candidates,
            &search_path,
            stdin_payload.is_some(),
            env_cfg.extra_env,
            env_cfg.reject_windows_batch,
        )?;

        let registry = env_cfg
            .registry_root
            .map(|root| crate::watchdog::ProbeRegistry::for_cache_root(root.to_path_buf()));
        let now_secs = SystemClock.now_unix_secs();
        let mut guarded = crate::watchdog::GuardedChild::new(
            child,
            program,
            timeout_ms,
            registry.as_ref(),
            now_secs,
        );
        let (stdout_pipe, stderr_pipe, stdin_pipe) =
            guarded.child_mut().map_or((None, None, None), |c| {
                (c.stdout.take(), c.stderr.take(), c.stdin.take())
            });
        let out_rx = spawn_pipe_reader(stdout_pipe);
        let err_rx = spawn_pipe_reader(stderr_pipe);
        let stdin_done_rx =
            stdin_payload.map(|payload| spawn_eof_stdin_writer(stdin_pipe, payload));
        let mut stdin_result: Option<Result<(), ErrorKind>> = None;

        let tracker = crate::watchdog::DeadlineTracker::new(timeout_ms.max(50));
        let status = wait_for_guarded_exit(
            program,
            &mut guarded,
            stdin_done_rx.as_ref(),
            &mut stdin_result,
            timeout_ms,
            &tracker,
        )?;
        let drain_deadline = Instant::now() + PIPE_DRAIN_GRACE;
        if let Some(ref rx) = stdin_done_rx
            && stdin_result.is_none()
        {
            let wait = drain_deadline.saturating_duration_since(Instant::now());
            stdin_result = rx.recv_timeout(wait).ok();
        }
        if status.success() && stdin_payload.is_some() && !matches!(stdin_result, Some(Ok(()))) {
            let reason = match stdin_result {
                Some(Err(kind)) => kind.to_string(),
                _ => "incomplete stdin delivery".to_owned(),
            };
            return Err(CommandError::ExecutionFailed {
                program: program.to_owned(),
                reason,
            });
        }
        let stdout_bytes = drain_pipe_chunks(&out_rx, drain_deadline);
        let stderr_bytes = drain_pipe_chunks(&err_rx, drain_deadline);

        Ok(CommandOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
    }

    fn run_stdin_until_with_env_and_registry(
        program: &str,
        args: &[&str],
        stdin_payload: &str,
        stop_predicate: &dyn Fn(&str) -> bool,
        timeout_ms: u64,
        env_cfg: &CommandEnv<'_>,
    ) -> Result<CommandOutput, CommandError> {
        let search_path = augmented_search_path(env_cfg.path_var, env_cfg.home, env::consts::OS);
        let candidates = resolve_program_candidates_filtered(
            program,
            env_cfg.path_var,
            env_cfg.home,
            env::consts::OS,
            !env_cfg.reject_windows_batch,
        );
        let child = spawn_first_working_candidate(
            program,
            args,
            &candidates,
            &search_path,
            true,
            env_cfg.extra_env,
            env_cfg.reject_windows_batch,
        )?;

        let registry = env_cfg
            .registry_root
            .map(|root| crate::watchdog::ProbeRegistry::for_cache_root(root.to_path_buf()));
        let now_secs = SystemClock.now_unix_secs();
        let mut guarded = crate::watchdog::GuardedChild::new(
            child,
            program,
            timeout_ms,
            registry.as_ref(),
            now_secs,
        );
        let (stdout_pipe, stderr_pipe, stdin_pipe) =
            guarded.child_mut().map_or((None, None, None), |c| {
                (c.stdout.take(), c.stderr.take(), c.stdin.take())
            });
        let out_rx = spawn_line_reader(stdout_pipe);
        let err_rx = spawn_pipe_reader(stderr_pipe);
        let mut stdin_writer = spawn_stdin_writer(stdin_pipe, stdin_payload);
        let tracker = crate::watchdog::DeadlineTracker::new(timeout_ms.max(50));
        let (exit_status, mut matched, mut stdout, stdout_eof) = wait_for_matching_line(
            program,
            &mut guarded,
            &mut stdin_writer,
            &out_rx,
            stop_predicate,
            timeout_ms,
            &tracker,
        )?;
        stdin_writer.close();

        if !matched && !stdout_eof {
            let flush_deadline = Instant::now() + Duration::from_millis(50);
            while !matched {
                let wait = flush_deadline.saturating_duration_since(Instant::now());
                match out_rx.recv_timeout(wait) {
                    Ok(line) => matched = push_line_with_match(&line, &mut stdout, stop_predicate),
                    Err(mpsc::RecvTimeoutError::Disconnected | mpsc::RecvTimeoutError::Timeout) => {
                        break;
                    }
                }
            }
        }

        let err_grace = if matched {
            Duration::from_millis(50)
        } else {
            PIPE_DRAIN_GRACE
        };
        let stderr_bytes = drain_pipe_chunks(&err_rx, Instant::now() + err_grace);
        let exit_code = if matched {
            0
        } else {
            exit_status.and_then(|s| s.code()).unwrap_or(-1)
        };
        Ok(CommandOutput {
            exit_code,
            stdout,
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
    }
}

struct StdinWriter {
    close_tx: Option<mpsc::SyncSender<()>>,
    err_rx: mpsc::Receiver<ErrorKind>,
}

impl StdinWriter {
    fn close(&mut self) {
        drop(self.close_tx.take());
    }

    fn take_error(&self) -> Option<ErrorKind> {
        self.err_rx.try_recv().ok()
    }
}

fn spawn_eof_stdin_writer(
    stdin: Option<std::process::ChildStdin>,
    payload: &str,
) -> mpsc::Receiver<Result<(), ErrorKind>> {
    let (done_tx, done_rx) = mpsc::channel();
    let Some(mut stdin) = stdin else {
        let _ = done_tx.send(Err(ErrorKind::BrokenPipe));
        return done_rx;
    };
    let bytes = payload.as_bytes().to_vec();
    drop(thread::spawn(move || {
        let res = stdin
            .write_all(&bytes)
            .and_then(|()| stdin.flush())
            .map_err(|err| err.kind());
        drop(stdin);
        let _ = done_tx.send(res);
    }));
    done_rx
}

fn spawn_stdin_writer(stdin: Option<std::process::ChildStdin>, payload: &str) -> StdinWriter {
    let (close_tx, close_rx) = mpsc::sync_channel(1);
    let (err_tx, err_rx) = mpsc::channel();
    let Some(mut stdin) = stdin else {
        return StdinWriter {
            close_tx: None,
            err_rx,
        };
    };
    let bytes = payload.as_bytes().to_vec();
    drop(thread::spawn(move || {
        if let Err(err) = stdin.write_all(&bytes).and_then(|()| stdin.flush())
            && err.kind() != ErrorKind::BrokenPipe
        {
            let _ = err_tx.send(err.kind());
        }
        // Hold stdin open until caller signals EOF/match/timeout by dropping `close_tx`.
        let _ = close_rx.recv();
        drop(stdin);
    }));
    StdinWriter {
        close_tx: Some(close_tx),
        err_rx,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "2026-12-29: internal bounded exit poll carries pipe receivers and buffers directly"
)]
fn wait_for_bounded_exit(
    program: &str,
    guarded: &mut crate::watchdog::GuardedChild<'_>,
    out_rx: &mpsc::Receiver<BoundedPipeEvent>,
    err_rx: &mpsc::Receiver<BoundedPipeEvent>,
    stdout_bytes: &mut Vec<u8>,
    stderr_bytes: &mut Vec<u8>,
    max_stdout_bytes: usize,
    timeout_ms: u64,
    tracker: &crate::watchdog::DeadlineTracker,
) -> Result<std::process::ExitStatus, CommandError> {
    loop {
        if drain_bounded_pipe_nonblocking(out_rx, stdout_bytes)
            || stdout_bytes.len() > max_stdout_bytes
        {
            guarded.terminate_now();
            return Err(CommandError::ExecutionFailed {
                program: program.to_owned(),
                reason: format!("stdout exceeded {max_stdout_bytes} byte limit"),
            });
        }
        let _ = drain_bounded_pipe_nonblocking(err_rx, stderr_bytes);
        let Some(child_handle) = guarded.child_mut() else {
            return Err(CommandError::ExecutionFailed {
                program: program.to_owned(),
                reason: "child handle unavailable".to_owned(),
            });
        };
        match child_handle.try_wait() {
            Ok(Some(status)) => {
                // Keep `guarded` armed until `run_bounded_with_env` drains pipes (or kills surviving grandchildren).
                return Ok(status);
            }
            Ok(None) => {
                if tracker.check().is_some() {
                    guarded.terminate_now();
                    return Err(CommandError::TimedOut {
                        program: program.to_owned(),
                        timeout_ms,
                    });
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                guarded.terminate_now();
                return Err(CommandError::ExecutionFailed {
                    program: program.to_owned(),
                    reason: err.kind().to_string(),
                });
            }
        }
    }
}

fn wait_for_guarded_exit(
    program: &str,
    guarded: &mut crate::watchdog::GuardedChild<'_>,
    stdin_done_rx: Option<&mpsc::Receiver<Result<(), ErrorKind>>>,
    stdin_result: &mut Option<Result<(), ErrorKind>>,
    timeout_ms: u64,
    tracker: &crate::watchdog::DeadlineTracker,
) -> Result<std::process::ExitStatus, CommandError> {
    loop {
        if let Some(rx) = stdin_done_rx
            && stdin_result.is_none()
            && let Ok(res) = rx.try_recv()
        {
            if let Err(kind) = res
                && kind != ErrorKind::BrokenPipe
            {
                guarded.terminate_now();
                return Err(CommandError::ExecutionFailed {
                    program: program.to_owned(),
                    reason: kind.to_string(),
                });
            }
            *stdin_result = Some(res);
        }
        let Some(child_handle) = guarded.child_mut() else {
            return Err(CommandError::ExecutionFailed {
                program: program.to_owned(),
                reason: "child handle unavailable".to_owned(),
            });
        };
        match child_handle.try_wait() {
            Ok(Some(status)) => {
                guarded.disarm_exited();
                return Ok(status);
            }
            Ok(None) => {
                if tracker.check().is_some() {
                    guarded.terminate_now();
                    return Err(CommandError::TimedOut {
                        program: program.to_owned(),
                        timeout_ms,
                    });
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                guarded.terminate_now();
                return Err(CommandError::ExecutionFailed {
                    program: program.to_owned(),
                    reason: err.kind().to_string(),
                });
            }
        }
    }
}

fn wait_for_matching_line(
    program: &str,
    guarded: &mut crate::watchdog::GuardedChild<'_>,
    stdin_writer: &mut StdinWriter,
    out_rx: &mpsc::Receiver<String>,
    stop_predicate: &dyn Fn(&str) -> bool,
    timeout_ms: u64,
    tracker: &crate::watchdog::DeadlineTracker,
) -> Result<(Option<std::process::ExitStatus>, bool, String, bool), CommandError> {
    let mut stdout = String::new();
    let mut stdout_eof = false;

    loop {
        if let Some(kind) = stdin_writer.take_error() {
            stdin_writer.close();
            guarded.terminate_now();
            return Err(CommandError::ExecutionFailed {
                program: program.to_owned(),
                reason: kind.to_string(),
            });
        }

        if tracker.check().is_some() {
            stdin_writer.close();
            guarded.terminate_now();
            return Err(CommandError::TimedOut {
                program: program.to_owned(),
                timeout_ms,
            });
        }

        if !stdout_eof {
            let step = tracker.remaining().min(Duration::from_millis(50));
            match out_rx.recv_timeout(step) {
                Ok(line) => {
                    if push_line_with_match(&line, &mut stdout, stop_predicate) {
                        stdin_writer.close();
                        guarded.terminate_now();
                        return Ok((None, true, stdout, stdout_eof));
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    stdout_eof = true;
                    stdin_writer.close();
                }
            }
        }

        let Some(child_handle) = guarded.child_mut() else {
            stdin_writer.close();
            return Err(CommandError::ExecutionFailed {
                program: program.to_owned(),
                reason: "child handle unavailable".to_owned(),
            });
        };
        match child_handle.try_wait() {
            Ok(Some(status)) => {
                guarded.disarm_exited();
                return Ok((Some(status), false, stdout, stdout_eof));
            }
            Ok(None) if stdout_eof => thread::sleep(Duration::from_millis(15)),
            Ok(None) => {}
            Err(err) => {
                stdin_writer.close();
                guarded.terminate_now();
                return Err(CommandError::ExecutionFailed {
                    program: program.to_owned(),
                    reason: err.kind().to_string(),
                });
            }
        }
    }
}

fn env_home() -> Option<String> {
    env::var("HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| env::var("USERPROFILE").ok().filter(|v| !v.is_empty()))
}

impl CommandRunner for RealCommandRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        let path_var = env::var_os("PATH");
        let home = env_home();
        let registry_root = default_registry_root(path_var.as_deref());
        let env_cfg = CommandEnv {
            path_var: path_var.as_deref(),
            home: home.as_deref(),
            registry_root: registry_root.as_deref(),
            extra_env: &[],
            reject_windows_batch: false,
        };
        Self::run_with_env_and_registry(program, args, None, timeout_ms, &env_cfg)
    }

    fn run_bounded(
        &self,
        program: &str,
        args: &[&str],
        timeout_ms: u64,
        max_stdout_bytes: usize,
    ) -> Result<CommandOutput, CommandError> {
        let path_var = env::var_os("PATH");
        let home = env_home();
        let registry_root = default_registry_root(path_var.as_deref());
        let env_cfg = CommandEnv {
            path_var: path_var.as_deref(),
            home: home.as_deref(),
            registry_root: registry_root.as_deref(),
            extra_env: &[],
            reject_windows_batch: true,
        };
        Self::run_bounded_with_env(program, args, timeout_ms, max_stdout_bytes, &env_cfg)
    }

    fn run_with_stdin(
        &self,
        program: &str,
        args: &[&str],
        stdin_payload: &str,
        timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        let path_var = env::var_os("PATH");
        let home = env_home();
        let registry_root = default_registry_root(path_var.as_deref());
        let env_cfg = CommandEnv {
            path_var: path_var.as_deref(),
            home: home.as_deref(),
            registry_root: registry_root.as_deref(),
            extra_env: &[],
            reject_windows_batch: false,
        };
        Self::run_with_env_and_registry(program, args, Some(stdin_payload), timeout_ms, &env_cfg)
    }

    fn run_stdin_until(
        &self,
        program: &str,
        args: &[&str],
        stdin_payload: &str,
        stop_predicate: &dyn Fn(&str) -> bool,
        timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        let path_var = env::var_os("PATH");
        let home = env_home();
        let registry_root = default_registry_root(path_var.as_deref());
        let env_cfg = CommandEnv {
            path_var: path_var.as_deref(),
            home: home.as_deref(),
            registry_root: registry_root.as_deref(),
            extra_env: &[],
            reject_windows_batch: false,
        };
        Self::run_stdin_until_with_env_and_registry(
            program,
            args,
            stdin_payload,
            stop_predicate,
            timeout_ms,
            &env_cfg,
        )
    }
}

/// Subprocess runner scoped to a synthetic fixture home, XDG directories, and watchdog cache root.
#[derive(Debug, Clone)]
pub struct ScopedCommandRunner {
    home: PathBuf,
    config_dir: PathBuf,
    cache_dir: PathBuf,
    data_dir: PathBuf,
    path_var: Option<OsString>,
}

impl ScopedCommandRunner {
    /// Creates a runner scoping `HOME`, `USERPROFILE`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`,
    /// `XDG_DATA_HOME`, and watchdog `registry_root` to `fixture_home`. `PATH` is inherited and
    /// augmented with standard CLI search directories; other environment variables and cwd remain
    /// inherited.
    #[must_use]
    pub fn for_fixture(fixture_home: &Path) -> Self {
        Self {
            home: fixture_home.to_path_buf(),
            config_dir: fixture_home.join(".config"),
            cache_dir: fixture_home.join(".cache"),
            data_dir: fixture_home.join(".local").join("share"),
            path_var: env::var_os("PATH"),
        }
    }

    fn scoped_env(&self) -> (String, Vec<(&str, &OsStr)>) {
        let home_str = self.home.to_string_lossy().into_owned();
        let vars = vec![
            ("HOME", self.home.as_os_str()),
            ("USERPROFILE", self.home.as_os_str()),
            ("XDG_CONFIG_HOME", self.config_dir.as_os_str()),
            ("XDG_CACHE_HOME", self.cache_dir.as_os_str()),
            ("XDG_DATA_HOME", self.data_dir.as_os_str()),
        ];
        (home_str, vars)
    }
}

impl CommandRunner for ScopedCommandRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        let (home_str, vars) = self.scoped_env();
        let env_cfg = CommandEnv {
            path_var: self.path_var.as_deref(),
            home: Some(&home_str),
            registry_root: Some(&self.cache_dir),
            extra_env: &vars,
            reject_windows_batch: false,
        };
        RealCommandRunner::run_with_env_and_registry(program, args, None, timeout_ms, &env_cfg)
    }

    fn run_bounded(
        &self,
        program: &str,
        args: &[&str],
        timeout_ms: u64,
        max_stdout_bytes: usize,
    ) -> Result<CommandOutput, CommandError> {
        let (home_str, vars) = self.scoped_env();
        let env_cfg = CommandEnv {
            path_var: self.path_var.as_deref(),
            home: Some(&home_str),
            registry_root: Some(&self.cache_dir),
            extra_env: &vars,
            reject_windows_batch: true,
        };
        RealCommandRunner::run_bounded_with_env(
            program,
            args,
            timeout_ms,
            max_stdout_bytes,
            &env_cfg,
        )
    }
}

/// Deterministic no-op command runner used for offline `--fixture-dir` runs.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullCommandRunner;

impl CommandRunner for NullCommandRunner {
    fn run(
        &self,
        program: &str,
        _args: &[&str],
        _timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        Err(CommandError::NotFound(program.to_owned()))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{RealCommandRunner, RealFileSystem, default_registry_root_for};
    use std::ffi::OsStr;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    #[test]
    fn default_registry_root_uses_xdg_cache_without_home_and_skips_empty_path() {
        let xdg_only_fs = RealFileSystem {
            home: None,
            xdg_cache: Some("/tmp/pace-xdg-cache".to_owned()),
            xdg_config: None,
            xdg_data: None,
        };
        assert_eq!(
            default_registry_root_for(&xdg_only_fs, Some(OsStr::new("/usr/bin:/bin"))),
            Some(PathBuf::from("/tmp/pace-xdg-cache"))
        );
        assert_eq!(
            default_registry_root_for(&xdg_only_fs, Some(OsStr::new(""))),
            None
        );

        let home_only_fs = RealFileSystem {
            home: Some("/tmp/pace-home".to_owned()),
            xdg_cache: None,
            xdg_config: None,
            xdg_data: None,
        };
        assert_eq!(
            default_registry_root_for(&home_only_fs, None),
            Some(PathBuf::from("/tmp/pace-home/.cache"))
        );
    }

    #[test]
    fn command_runner_does_not_hang_when_grandchild_keeps_stdout_open()
    -> Result<(), Box<dyn std::error::Error>> {
        let start = Instant::now();
        let res =
            RealCommandRunner.run_with_registry("sh", &["-c", "printf ok; sleep 3 &"], 2_000, None);
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_millis(1_500), "took {elapsed:?}");
        let Ok(out) = res else {
            return Err(format!("expected Ok command output, got {res:?}").into());
        };
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "ok");
        Ok(())
    }

    #[test]
    fn command_runner_times_out_and_terminates_process_group()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::Path;
        use std::process::{Command, Stdio};
        use std::thread;
        use std::time::{Duration, Instant};

        let tmp = tempfile::TempDir::new()?;
        let pid_path = tmp.path().join("grandchild.pid");
        let pid_str = pid_path.to_str().ok_or("non-utf8 temp dir path")?;

        let start = Instant::now();
        let res = RealCommandRunner.run_with_registry(
            "sh",
            &["-c", "sleep 30 & echo \"$!\" > \"$1\"; wait", "_", pid_str],
            400,
            None,
        );
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_millis(2_000), "took {elapsed:?}");
        assert!(matches!(res, Err(pace_core::CommandError::TimedOut { .. })));

        let pid = std::fs::read_to_string(&pid_path)?.trim().to_owned();
        assert_ne!(pid, "");
        let kill_bin = if Path::new("/bin/kill").exists() {
            "/bin/kill"
        } else {
            "kill"
        };
        let is_linux_zombie = |pid: &str| -> bool {
            #[cfg(target_os = "linux")]
            {
                std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(|stat| {
                        stat.rsplit_once(')')
                            .and_then(|(_, rest)| rest.split_whitespace().next())
                            .map(|state| matches!(state, "Z" | "X"))
                    })
                    .unwrap_or(false)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = pid;
                false
            }
        };
        let mut reaped = false;
        for _ in 0..100 {
            let alive = Command::new(kill_bin)
                .args(["-s", "0", "--", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?
                .success();
            if !alive || is_linux_zombie(&pid) {
                reaped = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(reaped, "grandchild pid {pid} survived process-group kill");
        Ok(())
    }

    #[test]
    fn augmented_path_and_resolve_program_find_user_bin_outside_minimal_path()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{augmented_search_path, resolve_program_path};
        use std::ffi::OsStr;
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::TempDir::new()?;
        let home_str = tmp.path().to_str().ok_or("non-utf8 temp home")?;
        let local_bin = tmp.path().join(".local").join("bin");
        std::fs::create_dir_all(&local_bin)?;
        let exe_path = local_bin.join("agy-test-cli");
        std::fs::write(&exe_path, b"#!/bin/sh\necho ok\n")?;
        std::fs::set_permissions(&exe_path, std::fs::Permissions::from_mode(0o755))?;

        let augmented =
            augmented_search_path(Some(OsStr::new("/usr/bin:/bin")), Some(home_str), "macos");
        let dirs: Vec<std::path::PathBuf> = std::env::split_paths(&augmented).collect();
        assert!(dirs.contains(&std::path::PathBuf::from("/opt/homebrew/bin")));
        assert!(dirs.contains(&local_bin));

        let resolved = resolve_program_path(
            "agy-test-cli",
            Some(OsStr::new("/usr/bin:/bin")),
            Some(home_str),
            "macos",
        );
        assert_eq!(resolved, exe_path);

        // Unset PATH (`None`) still augments Homebrew/user bin directories.
        let unset_augmented = augmented_search_path(None, Some(home_str), "macos");
        let unset_dirs: Vec<std::path::PathBuf> = std::env::split_paths(&unset_augmented).collect();
        assert!(unset_dirs.contains(&std::path::PathBuf::from("/opt/homebrew/bin")));
        assert!(unset_dirs.contains(&local_bin));

        // Explicit empty PATH (`""`) disables host/user binary discovery hermetically.
        assert!(augmented_search_path(Some(OsStr::new("")), Some(home_str), "macos").is_empty());
        assert_eq!(
            super::resolve_program_candidates(
                "agy-test-cli",
                Some(OsStr::new("")),
                Some(home_str),
                "macos"
            ),
            Vec::<std::ffi::OsString>::new()
        );
        let empty_path_err = RealCommandRunner::run_with_env(
            "sh",
            &["-c", "printf ok"],
            None,
            1_000,
            Some(OsStr::new("")),
            Some(home_str),
        );
        assert!(matches!(
            empty_path_err,
            Err(pace_core::CommandError::NotFound(_))
        ));
        Ok(())
    }

    #[test]
    fn augmented_search_path_preserves_trailing_space_in_home() {
        use super::augmented_search_path;
        use std::ffi::OsStr;

        let plain =
            augmented_search_path(Some(OsStr::new("/usr/bin:/bin")), Some("/tmp/b"), "linux");
        let spaced =
            augmented_search_path(Some(OsStr::new("/usr/bin:/bin")), Some("/tmp/b "), "linux");
        let plain_dirs: Vec<std::path::PathBuf> = std::env::split_paths(&plain).collect();
        let spaced_dirs: Vec<std::path::PathBuf> = std::env::split_paths(&spaced).collect();
        assert!(plain_dirs.contains(&std::path::PathBuf::from("/tmp/b/.opencode/bin")));
        assert!(!plain_dirs.contains(&std::path::PathBuf::from("/tmp/b /.opencode/bin")));
        assert!(spaced_dirs.contains(&std::path::PathBuf::from("/tmp/b /.opencode/bin")));
        assert!(!spaced_dirs.contains(&std::path::PathBuf::from("/tmp/b/.opencode/bin")));
    }

    #[cfg(unix)]
    fn write_executable_script(
        path: &std::path::Path,
        contents: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        // Write via an ephemeral child process into a unique sibling temp file, chmod, and
        // atomically rename so no sibling test thread's concurrent fork() in this test binary can
        // inherit a writable FD on the script inode and hit Linux ETXTBSY on exec.
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("tmp=\"$1.tmp.$$\" && cat > \"$tmp\" && chmod 0755 \"$tmp\" && mv -f \"$tmp\" \"$1\"")
            .arg("pace-test-write-exec")
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(contents.as_bytes())?;
        }
        let status = child.wait()?;
        assert!(status.success(), "write_executable_script failed: {status}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn real_command_runner_isolates_home_binary_with_trailing_space()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::RealCommandRunner;
        use std::ffi::OsStr;

        let tmp = tempfile::TempDir::new()?;
        let home_plain = tmp.path().join("b");
        let home_space = tmp.path().join("b ");
        for (home, label) in [(&home_plain, "plain"), (&home_space, "spaced")] {
            let bin_dir = home.join(".opencode/bin");
            std::fs::create_dir_all(&bin_dir)?;
            let exe = bin_dir.join("pace-test-home-space-cli");
            write_executable_script(&exe, &format!("#!/bin/sh\necho {label}\n"))?;
        }
        let plain_str = home_plain.to_str().ok_or("non-utf8 plain home")?;
        let space_str = home_space.to_str().ok_or("non-utf8 spaced home")?;
        let out_plain = RealCommandRunner::run_with_env(
            "pace-test-home-space-cli",
            &[],
            None,
            5_000,
            Some(OsStr::new("/usr/bin:/bin")),
            Some(plain_str),
        )?;
        let out_space = RealCommandRunner::run_with_env(
            "pace-test-home-space-cli",
            &[],
            None,
            5_000,
            Some(OsStr::new("/usr/bin:/bin")),
            Some(space_str),
        )?;
        assert_eq!(out_plain.stdout, "plain\n");
        assert_eq!(out_space.stdout, "spaced\n");
        Ok(())
    }

    #[test]
    fn visit_lines_matching_compacts_oversized_json_string_blobs()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::RealFileSystem;
        use pace_core::FileSystem as _;

        let tmp = tempfile::TempDir::new()?;
        let path = tmp.path().join("huge.jsonl");
        let chunk = r#"abc\"def\\ghi"#;
        let repeats = (16 * 1024 * 1024) / chunk.len() + 1;
        let huge_blob = chunk.repeat(repeats);
        let line = format!(
            r#"{{"type":"assistant","message":{{"id":"m1","model":"claude-sonnet-4-6","content":"{huge_blob}","usage":{{"input_tokens":1000,"output_tokens":50}}}}}}"#
        );
        assert!(line.len() > 16 * 1024 * 1024);
        let oversized_array = "0,".repeat(8 * 1024 * 1024);
        std::fs::write(&path, format!("{line}\n[{oversized_array}0]\n{line}\n"))?;

        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let mut seen = Vec::new();
        fs.visit_lines_matching(
            path.to_str().ok_or("non-utf8 path")?,
            &["\"usage\""],
            &mut |raw| {
                seen.push(raw.to_owned());
            },
        )?;
        assert_eq!(seen.len(), 2);
        let parsed: serde_json::Value = serde_json::from_str(&seen[0])?;
        assert_eq!(parsed["message"]["usage"]["input_tokens"], 1000);
        assert_eq!(parsed["message"]["content"], "");
        Ok(())
    }

    #[test]
    fn wait_for_cleanup_helper_bounds_stalled_process() -> Result<(), Box<dyn std::error::Error>> {
        use super::wait_for_cleanup_helper;
        use std::process::{Command, Stdio};

        let helper = Command::new("sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;

        let start = Instant::now();
        wait_for_cleanup_helper(helper, Duration::from_millis(100));
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "stalled helper waited {elapsed:?}"
        );
        Ok(())
    }

    #[test]
    fn real_command_runner_falls_through_permission_denied_candidate()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::TempDir::new()?;
        let bad_dir = tmp.path().join("bad-bin");
        let good_dir = tmp.path().join("good-bin");
        std::fs::create_dir_all(&bad_dir)?;
        std::fs::create_dir_all(&good_dir)?;

        let denied_exe = bad_dir.join("pace-fallback-test");
        std::fs::write(&denied_exe, b"#!/bin/sh\necho bad\n")?;
        // Sets other-execute only so is_executable_file passes while owner execve gets EACCES.
        std::fs::set_permissions(&denied_exe, std::fs::Permissions::from_mode(0o001))?;

        // Symlink /bin/sh rather than creating a freshly written executable to avoid
        // Linux parallel fork/exec ETXTBSY races across sibling test threads.
        let good_exe = good_dir.join("pace-fallback-test");
        std::os::unix::fs::symlink("/bin/sh", &good_exe)?;

        let joined_path = std::env::join_paths([&bad_dir, &good_dir])?;
        let out = RealCommandRunner::run_with_env(
            "pace-fallback-test",
            &["-c", "printf ok"],
            None,
            2_000,
            Some(joined_path.as_os_str()),
            None,
        )?;
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "ok");
        Ok(())
    }

    #[test]
    fn run_stdin_until_stops_promptly_on_matching_line_and_times_out_when_unmatched()
    -> Result<(), Box<dyn std::error::Error>> {
        let start = Instant::now();
        let out = RealCommandRunner::run_stdin_until_with_registry(
            "sh",
            &[
                "-c",
                "read -r l1; read -r l2; printf '%s\\n{\"id\":2,\"ok\":true}\\n' \"$l1\"; cat >/dev/null",
            ],
            "{\"id\":1}\n{\"id\":2}\n",
            &|line| line.contains("\"id\":2"),
            3_000,
            None,
        )?;
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(out.exit_code, 0);
        assert!(out.stdout.contains("\"id\":2"));

        let Err(err) = RealCommandRunner::run_stdin_until_with_registry(
            "sh",
            &["-c", "echo '{\"id\":1}'; cat >/dev/null"],
            "{\"id\":1}\n",
            &|line| line.contains("\"id\":2"),
            180,
            None,
        ) else {
            return Err("expected timeout when stop predicate never matches".into());
        };
        assert!(matches!(err, pace_core::CommandError::TimedOut { .. }));
        Ok(())
    }

    #[test]
    fn run_stdin_until_closes_stdin_on_stdout_eof_so_child_exits_promptly()
    -> Result<(), Box<dyn std::error::Error>> {
        let start = Instant::now();
        let out = RealCommandRunner::run_stdin_until_with_registry(
            "sh",
            &["-c", "printf 'ignored\\n'; exec 1>&-; cat >/dev/null"],
            "{\"id\":1}\n",
            &|line| line.contains("\"id\":2"),
            3_000,
            None,
        )?;
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "child waited for stdin EOF too long: {:?}",
            start.elapsed()
        );
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "ignored\n");
        Ok(())
    }

    #[test]
    fn run_stdin_until_retains_matched_line_near_output_cap()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{MAX_CMD_OUTPUT_BYTES, push_line_with_match};

        // 1. Direct UTF-8 cap boundary: prior lines consume almost the entire 2 MiB budget.
        let mut stdout = "x".repeat(MAX_CMD_OUTPUT_BYTES - 12);
        let matched_line = "{\"id\":2,\"rateLimits\":{\"primary\":{\"usedPercent\":42}}}\n";
        assert!(push_line_with_match(matched_line, &mut stdout, &|l| {
            l.contains("\"id\":2")
        }));
        assert!(stdout.len() <= MAX_CMD_OUTPUT_BYTES);
        assert!(stdout.ends_with(matched_line));

        // 2. End-to-end piped stream with invalid UTF-8 expansion filling near the cap first.
        let out = RealCommandRunner::run_stdin_until_with_registry(
            "sh",
            &[
                "-c",
                "LC_ALL=C awk 'BEGIN { for (i = 0; i < 698368; i++) printf \"%c\", 255; printf \"\\n{\\\"id\\\":2,\\\"pad\\\":\\\"\"; for (i = 0; i < 2100; i++) printf \"a\"; print \"\\\"}\" }'; cat >/dev/null",
            ],
            "{\"id\":1}\n",
            &|line| line.contains("\"id\":2"),
            5_000,
            None,
        )?;
        assert_eq!(out.exit_code, 0);
        assert!(out.stdout.len() <= MAX_CMD_OUTPUT_BYTES);
        assert!(out.stdout.contains("\"id\":2"));
        assert!(out.stdout.contains("\"pad\":\""));
        Ok(())
    }

    #[test]
    fn run_with_stdin_closes_stdin_handles_large_payloads_early_close_and_timeout()
    -> Result<(), Box<dyn std::error::Error>> {
        let start = Instant::now();
        let out = RealCommandRunner::run_with_stdin_and_registry(
            "sh",
            &["-c", "cat"],
            "header = \"Authorization: Bearer demo\"\n",
            3_000,
            None,
        )?;
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "header = \"Authorization: Bearer demo\"\n");

        // Large payload (> 128 KiB, exceeding typical OS pipe buffer) completes without deadlock.
        let large_payload = "a".repeat(200_000);
        let large_out = RealCommandRunner::run_with_stdin_and_registry(
            "sh",
            &["-c", "wc -c"],
            &large_payload,
            5_000,
            None,
        )?;
        assert_eq!(large_out.exit_code, 0);
        assert_eq!(large_out.stdout.trim(), "200000");

        // Early stdin closure on a child exiting 0 reports incomplete delivery as ExecutionFailed.
        let early_err = RealCommandRunner::run_with_stdin_and_registry(
            "sh",
            &["-c", "exec 0<&-; exit 0"],
            &large_payload,
            3_000,
            None,
        );
        assert!(matches!(
            early_err,
            Err(pace_core::CommandError::ExecutionFailed { .. })
        ));

        // Timeout terminates a stalled stdin-consuming child cleanly.
        let timeout_err = RealCommandRunner::run_with_stdin_and_registry(
            "sh",
            &["-c", "cat >/dev/null; sleep 5"],
            "small\n",
            150,
            None,
        );
        assert!(matches!(
            timeout_err,
            Err(pace_core::CommandError::TimedOut { .. })
        ));
        Ok(())
    }

    #[test]
    fn run_bounded_enforces_exact_stdout_cap_utf8_timeout_and_batch_detection()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{ScopedCommandRunner, is_windows_batch_path};
        use pace_core::CommandRunner as _;

        assert!(is_windows_batch_path("plugin.BAT"));
        assert!(is_windows_batch_path(r"C:\bin\plugin.cmd. "));
        assert!(!is_windows_batch_path(r"C:\bin\plugin.exe"));

        let runner = RealCommandRunner;
        let exact = runner.run_bounded(
            "sh",
            &[
                "-c",
                "awk 'BEGIN { for (i = 0; i < 65536; i++) printf \"a\" }'",
            ],
            3_000,
            65_536,
        )?;
        assert_eq!(exact.stdout.len(), 65_536);

        let started = Instant::now();
        let over = runner.run_bounded(
            "sh",
            &[
                "-c",
                "awk 'BEGIN { for (i = 0; i < 65537; i++) printf \"a\" }'; sleep 10",
            ],
            5_000,
            65_536,
        );
        assert!(matches!(
            over,
            Err(pace_core::CommandError::ExecutionFailed { ref reason, .. })
                if reason.contains("65536")
        ));
        assert!(started.elapsed() < Duration::from_secs(3));

        let bad_utf8 = runner.run_bounded("sh", &["-c", "printf '\\377\\376'"], 3_000, 65_536);
        assert!(matches!(
            bad_utf8,
            Err(pace_core::CommandError::ExecutionFailed { ref reason, .. })
                if reason.contains("UTF-8")
        ));

        let noisy_stderr = runner.run_bounded(
            "sh",
            &[
                "-c",
                "awk 'BEGIN { for (i = 0; i < 20000; i++) printf \"e\" }' >&2 && printf '%s' '{\"ok\":true}'",
            ],
            3_000,
            65_536,
        )?;
        assert_eq!(noisy_stderr.exit_code, 0);
        assert_eq!(noisy_stderr.stdout, "{\"ok\":true}");
        assert_eq!(noisy_stderr.stderr.len(), super::MAX_BOUNDED_STDERR_BYTES);

        let timed_out = runner.run_bounded("sh", &["-c", "sleep 10"], 150, 65_536);
        assert!(matches!(
            timed_out,
            Err(pace_core::CommandError::TimedOut { .. })
        ));

        let tmp = tempfile::TempDir::new()?;
        let scoped = ScopedCommandRunner::for_fixture(tmp.path());
        let env_out = scoped.run_bounded(
            "sh",
            &[
                "-c",
                "printf '%s|%s|%s' \"$HOME\" \"$XDG_CONFIG_HOME\" \"$XDG_CACHE_HOME\"",
            ],
            3_000,
            65_536,
        )?;
        assert_eq!(
            env_out.stdout,
            format!(
                "{}|{}|{}",
                tmp.path().display(),
                tmp.path().join(".config").display(),
                tmp.path().join(".cache").display()
            )
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_terminates_silent_stderr_grandchild_past_grace()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::watchdog::{OsProcessInspector, ProcessInspector as _};
        use std::path::Path;
        use std::process::Command;
        use std::thread;

        let tmp = tempfile::TempDir::new()?;
        let pidfile = tmp.path().join("grandchild.pid");
        let pidfile_str = pidfile.to_string_lossy();
        let path_var = std::env::var_os("PATH");
        let home = super::env_home();
        let env_cfg = super::CommandEnv {
            path_var: path_var.as_deref(),
            home: home.as_deref(),
            registry_root: None,
            extra_env: &[],
            reject_windows_batch: false,
        };
        let started = Instant::now();
        let super::BoundedRunOutcome {
            result,
            out_handle,
            err_handle,
        } = RealCommandRunner::run_bounded_with_env_handles(
            "sh",
            &[
                "-c",
                "awk 'BEGIN { for (i = 0; i < 20000; i++) printf \"e\" }' >&2 && { sleep 30 </dev/null >/dev/null & echo $! > \"$1\"; } && printf '%s' '{\"ok\":true}'",
                "_",
                pidfile_str.as_ref(),
            ],
            3_000,
            65_536,
            &env_cfg,
        );
        let out = result?;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= super::PIPE_DRAIN_GRACE,
            "expected at least PIPE_DRAIN_GRACE ({:?}), got {elapsed:?}",
            super::PIPE_DRAIN_GRACE
        );
        assert!(elapsed < Duration::from_secs(3));
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "{\"ok\":true}");
        assert_eq!(out.stderr.len(), super::MAX_BOUNDED_STDERR_BYTES);

        let pid_str = std::fs::read_to_string(&pidfile)?.trim().to_owned();
        let pid: u32 = pid_str.parse()?;
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut alive = true;
        while Instant::now() < deadline {
            if !OsProcessInspector.is_pid_alive(pid) {
                alive = false;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if alive {
            let kill_bin = if Path::new("/bin/kill").exists() {
                "/bin/kill"
            } else {
                "kill"
            };
            let _ = Command::new(kill_bin)
                .args(["-s", "KILL", pid_str.as_str()])
                .status();
        }
        assert!(
            !alive,
            "silent stderr grandchild pid {pid} survived past grace"
        );

        let reader_deadline = Instant::now() + Duration::from_millis(500);
        for (name, handle_opt) in [("stdout", out_handle), ("stderr", err_handle)] {
            let handle = handle_opt.ok_or_else(|| format!("missing {name} reader handle"))?;
            while !handle.is_finished() && Instant::now() < reader_deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(
                handle.is_finished(),
                "{name} reader thread did not exit within 500ms after child termination"
            );
            handle
                .join()
                .map_err(|_| format!("{name} reader thread panicked"))?;
        }
        Ok(())
    }
}
