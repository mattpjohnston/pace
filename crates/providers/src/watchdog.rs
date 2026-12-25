use crate::fs_adapter::{
    CLEANUP_HELPER_TIMEOUT, open_lock_file_nofollow, open_regular_file_nofollow, terminate_child,
    wait_for_cleanup_helper,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;

/// Wall-clock forward-jump allowance beyond `timeout_ms` before declaring sleep/wake expiry.
pub const SLEEP_JUMP_SLACK_MS: u64 = 5_000;

/// Maximum number of active probe leases retained in `active-probes.json`.
pub const MAX_PROBE_LEASES: usize = 64;

const PROBE_REGISTRY_FILE: &str = "active-probes.json";
const PROBE_REGISTRY_LOCK_FILE: &str = "active-probes.lock";
const MAX_REGISTRY_FILE_BYTES: usize = 256 * 1024;

static SWEPT_CACHE_ROOTS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

/// Active probe subprocess lease persisted in `<cache_root>/pace/active-probes.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeLease {
    pub pid: u32,
    pub pgid: u32,
    pub parent_pid: u32,
    pub program: String,
    pub started_at_unix_secs: u64,
    pub timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_fingerprint: Option<String>,
}

/// Reason a probe deadline was exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadlineExceeded {
    MonotonicTimeout,
    WallClockJump,
}

/// Dual-clock deadline tracker combining monotonic elapsed time with wall-clock sleep/wake jumps.
#[derive(Debug, Clone, Copy)]
pub struct DeadlineTracker {
    deadline_instant: Instant,
    start_wall: SystemTime,
    timeout_ms: u64,
}

impl DeadlineTracker {
    /// Creates a tracker anchored at `Instant::now()` and `SystemTime::now()`.
    #[must_use]
    pub fn new(timeout_ms: u64) -> Self {
        Self::with_starts(timeout_ms, Instant::now(), SystemTime::now())
    }

    /// Creates a tracker with explicit start timestamps for deterministic testing.
    #[must_use]
    pub fn with_starts(timeout_ms: u64, start_instant: Instant, start_wall: SystemTime) -> Self {
        let duration = Duration::from_millis(timeout_ms);
        let deadline_instant = start_instant
            .checked_add(duration)
            .or_else(|| start_instant.checked_add(Duration::from_hours(8_760)))
            .unwrap_or(start_instant);
        Self {
            deadline_instant,
            start_wall,
            timeout_ms,
        }
    }

    /// Evaluates deadline expiry against caller-supplied monotonic and wall clocks.
    #[must_use]
    pub fn check_at(&self, now_instant: Instant, now_wall: SystemTime) -> Option<DeadlineExceeded> {
        if now_instant >= self.deadline_instant {
            return Some(DeadlineExceeded::MonotonicTimeout);
        }
        if let Ok(wall_elapsed) = now_wall.duration_since(self.start_wall) {
            let max_wall =
                Duration::from_millis(self.timeout_ms.saturating_add(SLEEP_JUMP_SLACK_MS));
            if wall_elapsed > max_wall {
                return Some(DeadlineExceeded::WallClockJump);
            }
        }
        None
    }

    /// Evaluates deadline expiry against the live monotonic and wall clocks.
    #[must_use]
    pub fn check(&self) -> Option<DeadlineExceeded> {
        self.check_at(Instant::now(), SystemTime::now())
    }

    /// Returns the monotonic deadline instant.
    #[must_use]
    pub const fn deadline(&self) -> Instant {
        self.deadline_instant
    }

    /// Returns the remaining monotonic time until the deadline.
    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.deadline_instant
            .saturating_duration_since(Instant::now())
    }
}

/// Guards process-group termination against targeting PID/PGID `0`, `1`, or values exceeding `i32::MAX`.
#[must_use]
pub const fn is_safe_kill_target(pid: u32, group_id: u32) -> bool {
    let max_pid = i32::MAX.cast_unsigned();
    pid > 1 && group_id > 1 && pid <= max_pid && group_id <= max_pid
}

/// OS process inspection and process-group termination boundary for orphan sweeps.
pub trait ProcessInspector {
    /// Returns `true` when `pid` refers to a live (non-zombie) process.
    fn is_pid_alive(&self, pid: u32) -> bool;

    /// Captures a reuse-resistant process identity fingerprint for `pid`.
    fn capture_fingerprint(&self, pid: u32) -> Option<String>;

    /// Returns `true` when `lease` is a safe own-group target whose live process matches its fingerprint.
    fn matches_live_lease(&self, lease: &ProbeLease) -> bool {
        if !is_safe_kill_target(lease.pid, lease.pgid) || lease.pgid != lease.pid {
            return false;
        }
        let Some(expected) = lease.process_fingerprint.as_deref() else {
            return false;
        };
        self.capture_fingerprint(lease.pid).as_deref() == Some(expected)
    }

    /// Terminates the process group or process tree identified by `(pid, group_id)`.
    fn terminate_process_group(&self, pid: u32, group_id: u32);
}

#[cfg(any(all(unix, not(target_os = "linux")), windows))]
const INSPECT_HELPER_TIMEOUT: Duration = Duration::from_secs(1);

#[cfg(any(all(unix, not(target_os = "linux")), windows, test))]
fn run_bounded_command_stdout(cmd: &mut Command, timeout: Duration) -> Option<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    drop(std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(64 * 1024).read_to_end(&mut buf);
        let _ = tx.send(buf);
    }));

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let bytes = rx.recv_timeout(Duration::from_millis(100)).ok()?;
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    wait_for_cleanup_helper(child, Duration::from_millis(200));
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                wait_for_cleanup_helper(child, Duration::from_millis(200));
                return None;
            }
        }
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinuxProcStat {
    comm: String,
    state: char,
    pgrp: u32,
    starttime: u64,
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_proc_stat(raw: &str) -> Option<LinuxProcStat> {
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = raw.get(open + 1..close)?.to_owned();
    let rest = raw.get(close + 1..)?;
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse::<u32>().ok()?;
    // Fields 3..=5 (`state`, `ppid`, `pgrp`) are consumed above. Field 22 (`starttime`) is 17 fields later (`nth(16)`).
    let starttime = fields.nth(16)?.parse::<u64>().ok()?;
    Some(LinuxProcStat {
        comm,
        state,
        pgrp,
        starttime,
    })
}

#[cfg(any(target_os = "linux", test))]
const fn is_linux_live_state(state: char) -> bool {
    !matches!(state, 'Z' | 'X' | 'x')
}

#[cfg(any(target_os = "linux", test))]
fn format_linux_fingerprint(stat: &LinuxProcStat) -> Option<String> {
    is_linux_live_state(stat.state).then(|| format!("linux:{}:{}", stat.starttime, stat.comm))
}

#[cfg(any(target_os = "linux", test))]
fn matches_linux_proc_lease(stat: &LinuxProcStat, lease: &ProbeLease) -> bool {
    if !is_safe_kill_target(lease.pid, lease.pgid) || lease.pgid != lease.pid {
        return false;
    }
    let Some(expected) = lease.process_fingerprint.as_deref() else {
        return false;
    };
    stat.pgrp == lease.pgid && format_linux_fingerprint(stat).as_deref() == Some(expected)
}

#[cfg(target_os = "linux")]
fn read_linux_proc_stat(pid: u32) -> Option<LinuxProcStat> {
    if pid == 0 {
        return None;
    }
    let path = format!("/proc/{pid}/stat");
    let raw = fs::read_to_string(path).ok()?;
    parse_linux_proc_stat(&raw)
}

#[cfg(target_os = "linux")]
fn read_own_pgrp() -> Option<u32> {
    let raw = fs::read_to_string("/proc/self/stat").ok()?;
    parse_linux_proc_stat(&raw).map(|stat| stat.pgrp)
}

#[cfg(any(all(unix, not(target_os = "linux")), test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct UnixPsInfo {
    state: char,
    pgid: u32,
    lstart: String,
    comm: String,
}

#[cfg(any(all(unix, not(target_os = "linux")), test))]
fn split_next_token(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    Some(trimmed.split_at(end))
}

#[cfg(any(all(unix, not(target_os = "linux")), test))]
fn parse_unix_ps_output(raw: &str) -> Option<UnixPsInfo> {
    let line = raw.trim();
    if line.is_empty() || line.contains('\n') {
        return None;
    }
    let (state_tok, rest) = split_next_token(line)?;
    let state = state_tok.chars().next()?;
    let (pgid_tok, rest) = split_next_token(rest)?;
    let pgid = pgid_tok.parse::<u32>().ok()?;

    // With `LC_ALL=C TZ=UTC`, `lstart=` always emits 5 tokens: `<Day> <Mon> <DD> <HH:MM:SS> <YYYY>`.
    let mut lstart_parts = [""; 5];
    let mut tail = rest;
    for slot in &mut lstart_parts {
        let (tok, next) = split_next_token(tail)?;
        *slot = tok;
        tail = next;
    }
    let comm = tail.trim();
    if comm.is_empty() {
        return None;
    }
    Some(UnixPsInfo {
        state,
        pgid,
        lstart: lstart_parts.join(" "),
        comm: comm.to_owned(),
    })
}

#[cfg(any(all(unix, not(target_os = "linux")), test))]
const fn is_unix_live_state(state: char) -> bool {
    !matches!(state, 'Z' | 'X' | 'x')
}

#[cfg(any(all(unix, not(target_os = "linux")), test))]
fn format_unix_ps_fingerprint(info: &UnixPsInfo) -> Option<String> {
    is_unix_live_state(info.state).then(|| format!("unix:{}:{}", info.lstart, info.comm))
}

#[cfg(any(all(unix, not(target_os = "linux")), test))]
fn matches_unix_ps_lease(info: &UnixPsInfo, lease: &ProbeLease) -> bool {
    if !is_safe_kill_target(lease.pid, lease.pgid) || lease.pgid != lease.pid {
        return false;
    }
    let Some(expected) = lease.process_fingerprint.as_deref() else {
        return false;
    };
    info.pgid == lease.pgid && format_unix_ps_fingerprint(info).as_deref() == Some(expected)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn ps_bin() -> &'static str {
    if Path::new("/bin/ps").exists() {
        "/bin/ps"
    } else {
        "ps"
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn read_unix_ps_info(pid: u32) -> Option<UnixPsInfo> {
    if pid == 0 {
        return None;
    }
    let pid_arg = pid.to_string();
    let mut cmd = Command::new(ps_bin());
    cmd.env("LC_ALL", "C").env("TZ", "UTC").args([
        "-p", &pid_arg, "-o", "state=", "-o", "pgid=", "-o", "lstart=", "-o", "comm=",
    ]);
    let raw = run_bounded_command_stdout(&mut cmd, INSPECT_HELPER_TIMEOUT)?;
    parse_unix_ps_output(&raw)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn read_own_pgrp() -> Option<u32> {
    let pid_arg = std::process::id().to_string();
    let mut cmd = Command::new(ps_bin());
    cmd.env("LC_ALL", "C").args(["-p", &pid_arg, "-o", "pgid="]);
    let raw = run_bounded_command_stdout(&mut cmd, INSPECT_HELPER_TIMEOUT)?;
    raw.trim().parse::<u32>().ok()
}

#[cfg(any(windows, test))]
fn parse_windows_tasklist_csv(raw: &str, pid: u32) -> bool {
    let pid_text = pid.to_string();
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('"') {
            continue;
        }
        let mut cols = trimmed.split("\",\"").map(|col| col.trim_matches('"'));
        let Some(image) = cols.next() else {
            continue;
        };
        let Some(row_pid) = cols.next() else {
            continue;
        };
        if row_pid == pid_text && !image.is_empty() {
            return true;
        }
    }
    false
}

/// Real OS process inspector backed by `/proc` (Linux), `ps`/`kill` (macOS/Unix), or `tasklist`/`taskkill` (Windows).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsProcessInspector;

impl ProcessInspector for OsProcessInspector {
    fn is_pid_alive(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            read_linux_proc_stat(pid).is_some_and(|stat| is_linux_live_state(stat.state))
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            read_unix_ps_info(pid).is_some_and(|info| is_unix_live_state(info.state))
        }
        #[cfg(windows)]
        {
            let filter = format!("PID eq {pid}");
            let mut cmd = Command::new("tasklist");
            cmd.args(["/FI", &filter, "/FO", "CSV", "/NH"]);
            run_bounded_command_stdout(&mut cmd, INSPECT_HELPER_TIMEOUT)
                .is_some_and(|text| parse_windows_tasklist_csv(&text, pid))
        }
    }

    fn capture_fingerprint(&self, pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        #[cfg(target_os = "linux")]
        {
            let stat = read_linux_proc_stat(pid)?;
            format_linux_fingerprint(&stat)
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let info = read_unix_ps_info(pid)?;
            format_unix_ps_fingerprint(&info)
        }
        #[cfg(windows)]
        {
            // `tasklist` lacks a process start timestamp and Windows recycles PIDs aggressively,
            // so fail closed and let orphan sweeps prune stale leases without calling `taskkill`.
            None
        }
    }

    fn matches_live_lease(&self, lease: &ProbeLease) -> bool {
        if !is_safe_kill_target(lease.pid, lease.pgid)
            || lease.pgid != lease.pid
            || lease.process_fingerprint.is_none()
        {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            read_linux_proc_stat(lease.pid)
                .is_some_and(|stat| matches_linux_proc_lease(&stat, lease))
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            read_unix_ps_info(lease.pid).is_some_and(|info| matches_unix_ps_lease(&info, lease))
        }
        #[cfg(windows)]
        {
            false
        }
    }

    fn terminate_process_group(&self, pid: u32, group_id: u32) {
        if !is_safe_kill_target(pid, group_id)
            || pid == std::process::id()
            || group_id == std::process::id()
        {
            return;
        }
        #[cfg(unix)]
        {
            let Some(own_pgrp) = read_own_pgrp() else {
                return;
            };
            if group_id == own_pgrp {
                return;
            }
            let target_group = format!("-{group_id}");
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
        #[cfg(windows)]
        {
            let pid_arg = pid.to_string();
            if let Ok(helper) = Command::new("taskkill")
                .args(["/PID", &pid_arg, "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                wait_for_cleanup_helper(helper, CLEANUP_HELPER_TIMEOUT);
            }
        }
    }
}

/// File-backed registry of active probe subprocess leases under `<cache_root>/pace/`.
#[derive(Debug, Clone)]
pub struct ProbeRegistry {
    cache_root: PathBuf,
}

impl ProbeRegistry {
    /// Creates a registry backed by `<cache_root>/pace/active-probes.json`.
    #[must_use]
    pub const fn for_cache_root(cache_root: PathBuf) -> Self {
        Self { cache_root }
    }

    fn pace_dir(&self) -> PathBuf {
        self.cache_root.join("pace")
    }

    /// Returns the path to `active-probes.json`.
    #[must_use]
    pub fn registry_path(&self) -> PathBuf {
        self.pace_dir().join(PROBE_REGISTRY_FILE)
    }

    /// Returns the path to `active-probes.lock`.
    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.pace_dir().join(PROBE_REGISTRY_LOCK_FILE)
    }

    fn ensure_pace_dir(&self) -> Option<PathBuf> {
        let dir = self.pace_dir();
        if let Ok(meta) = fs::symlink_metadata(&dir)
            && !meta.file_type().is_dir()
        {
            return None;
        }
        fs::create_dir_all(&dir).ok()?;
        let meta = fs::symlink_metadata(&dir).ok()?;
        meta.file_type().is_dir().then_some(dir)
    }

    fn acquire_lock(&self) -> Option<(PathBuf, fs::File)> {
        let dir = self.ensure_pace_dir()?;
        let lock_path = dir.join(PROBE_REGISTRY_LOCK_FILE);
        let file = open_lock_file_nofollow(&lock_path).ok()?;
        file.lock().ok()?;
        Some((dir, file))
    }

    fn write_leases_locked(dir: &Path, leases: &[ProbeLease]) -> bool {
        let path = dir.join(PROBE_REGISTRY_FILE);
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !meta.file_type().is_file()
        {
            return false;
        }
        if leases.is_empty() {
            return match fs::remove_file(&path) {
                Ok(()) => true,
                Err(err) => err.kind() == ErrorKind::NotFound,
            };
        }
        let Ok(json) = serde_json::to_vec(leases) else {
            return false;
        };
        let Ok(mut tmp) = NamedTempFile::new_in(dir) else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = tmp
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600));
        }
        if tmp.write_all(&json).is_err() {
            return false;
        }
        tmp.persist(&path).is_ok()
    }

    fn load_leases_from_path(path: &Path) -> Vec<ProbeLease> {
        let Ok(file) = open_regular_file_nofollow(path) else {
            return Vec::new();
        };
        let limit = u64::try_from(MAX_REGISTRY_FILE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
        let mut raw = Vec::new();
        if file.take(limit).read_to_end(&mut raw).is_err() {
            return Vec::new();
        }
        if raw.is_empty() || raw.len() > MAX_REGISTRY_FILE_BYTES {
            return Vec::new();
        }
        serde_json::from_slice::<Vec<ProbeLease>>(&raw).unwrap_or_default()
    }

    fn load_leases_locked(dir: &Path) -> Vec<ProbeLease> {
        Self::load_leases_from_path(&dir.join(PROBE_REGISTRY_FILE))
    }

    /// Loads active probe leases safely, returning an empty list on missing, oversized, or corrupt files.
    #[must_use]
    pub fn load(&self) -> Vec<ProbeLease> {
        Self::load_leases_from_path(&self.registry_path())
    }

    /// Registers or replaces a lease deduplicated by `(pid, parent_pid)`, bounded to `MAX_PROBE_LEASES`.
    #[must_use]
    pub fn register(&self, lease: ProbeLease) -> bool {
        let Some((dir, lock_file)) = self.acquire_lock() else {
            return false;
        };
        let mut leases = Self::load_leases_locked(&dir);
        leases.retain(|entry| !(entry.pid == lease.pid && entry.parent_pid == lease.parent_pid));
        leases.push(lease);
        if leases.len() > MAX_PROBE_LEASES {
            let excess = leases.len() - MAX_PROBE_LEASES;
            leases.drain(0..excess);
        }
        let ok = Self::write_leases_locked(&dir, &leases);
        drop(lock_file);
        ok
    }

    /// Removes the lease matching `(pid, parent_pid)` if present.
    pub fn deregister(&self, pid: u32, parent_pid: u32) {
        let path = self.registry_path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return;
        };
        if !meta.file_type().is_file() {
            return;
        }
        let Some((dir, lock_file)) = self.acquire_lock() else {
            return;
        };
        let mut leases = Self::load_leases_locked(&dir);
        let before = leases.len();
        leases.retain(|entry| !(entry.pid == pid && entry.parent_pid == parent_pid));
        if leases.len() != before {
            let _ = Self::write_leases_locked(&dir, &leases);
        }
        drop(lock_file);
    }

    fn prune_exact_leases(&self, to_remove: &[ProbeLease]) {
        if to_remove.is_empty() {
            return;
        }
        let Some((dir, lock_file)) = self.acquire_lock() else {
            return;
        };
        let mut current = Self::load_leases_locked(&dir);
        let before = current.len();
        current.retain(|entry| !to_remove.iter().any(|target| target == entry));
        if current.len() != before {
            let _ = Self::write_leases_locked(&dir, &current);
        }
        drop(lock_file);
    }
}

/// Summary of an orphan-probe sweep pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SweepReport {
    pub inspected: usize,
    pub terminated: usize,
    pub pruned_stale: usize,
    pub kept_live_parent: usize,
}

/// Inspects persisted probe leases and terminates verified orphans whose parent exited.
///
/// Concurrent registrations made while inspection/termination is running are preserved
/// because only exact decided leases are pruned under the registry lock.
#[must_use]
pub fn sweep_orphaned_probes(
    registry: &ProbeRegistry,
    inspector: &dyn ProcessInspector,
    _now_secs: u64,
) -> SweepReport {
    let path = registry.registry_path();
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return SweepReport::default();
    };
    if !meta.file_type().is_file() || meta.len() == 0 {
        return SweepReport::default();
    }

    let snapshot = {
        let Some((dir, lock_file)) = registry.acquire_lock() else {
            return SweepReport::default();
        };
        let leases = ProbeRegistry::load_leases_locked(&dir);
        drop(lock_file);
        leases
    };
    if snapshot.is_empty() {
        return SweepReport::default();
    }

    let mut report = SweepReport::default();
    let mut to_remove = Vec::new();
    for lease in snapshot {
        report.inspected += 1;
        if inspector.is_pid_alive(lease.parent_pid) {
            report.kept_live_parent += 1;
            continue;
        }
        if is_safe_kill_target(lease.pid, lease.pgid)
            && lease.pgid == lease.pid
            && lease.process_fingerprint.is_some()
            && inspector.matches_live_lease(&lease)
        {
            inspector.terminate_process_group(lease.pid, lease.pgid);
            report.terminated += 1;
        } else {
            report.pruned_stale += 1;
        }
        to_remove.push(lease);
    }

    registry.prune_exact_leases(&to_remove);
    report
}

/// Sweeps orphaned probe leases at most once per `cache_root` in the current process.
pub fn maybe_sweep_once_for_cache_root(cache_root: &Path) {
    let seen = SWEPT_CACHE_ROOTS.get_or_init(|| Mutex::new(HashSet::new()));
    let key = cache_root.to_path_buf();
    let should_sweep = {
        let mut guard = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(key)
    };
    if !should_sweep {
        return;
    }
    let registry = ProbeRegistry::for_cache_root(cache_root.to_path_buf());
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let report = sweep_orphaned_probes(&registry, &OsProcessInspector, now_secs);
    if report.terminated > 0 || report.pruned_stale > 0 {
        tracing::debug!(
            inspected = report.inspected,
            terminated = report.terminated,
            pruned_stale = report.pruned_stale,
            kept_live_parent = report.kept_live_parent,
            "swept orphaned probe leases"
        );
    }
}

/// RAII guard for a spawned probe subprocess and its optional persisted lease.
#[derive(Debug)]
pub struct GuardedChild<'a> {
    child: Option<Child>,
    pid: u32,
    pgid: u32,
    registry: Option<(&'a ProbeRegistry, u32)>,
    disarmed: bool,
}

impl<'a> GuardedChild<'a> {
    /// Wraps `child`, captures its fingerprint, and registers a lease when `registry` is `Some`.
    #[must_use]
    pub fn new(
        child: Child,
        program: &str,
        timeout_ms: u64,
        registry: Option<&'a ProbeRegistry>,
        now_secs: u64,
    ) -> Self {
        let pid = child.id();
        let group_id = pid;
        let parent_pid = std::process::id();
        if let Some(reg) = registry {
            let fingerprint = OsProcessInspector.capture_fingerprint(pid);
            let lease = ProbeLease {
                pid,
                pgid: group_id,
                parent_pid,
                program: program.to_owned(),
                started_at_unix_secs: now_secs,
                timeout_ms,
                process_fingerprint: fingerprint,
            };
            let _ = reg.register(lease);
        }
        Self {
            child: Some(child),
            pid,
            pgid: group_id,
            registry: registry.map(|reg| (reg, parent_pid)),
            disarmed: false,
        }
    }

    /// Returns the child process ID.
    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    /// Returns the child process group ID.
    #[must_use]
    pub const fn pgid(&self) -> u32 {
        self.pgid
    }

    /// Returns a mutable reference to the owned [`Child`] if it has not been disarmed or terminated.
    pub const fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    /// Marks the child as exited cleanly and removes its lease without signaling the process group.
    pub fn disarm_exited(&mut self) {
        self.disarmed = true;
        self.child = None;
        if let Some((reg, parent_pid)) = self.registry.take() {
            reg.deregister(self.pid, parent_pid);
        }
    }

    /// Immediately terminates the owned child process group/tree, marks disarmed, and removes its lease.
    pub fn terminate_now(&mut self) {
        let was_disarmed = self.disarmed;
        self.disarmed = true;
        if !was_disarmed && let Some(child) = self.child.take() {
            terminate_child(child);
        } else {
            self.child = None;
        }
        if let Some((reg, parent_pid)) = self.registry.take() {
            reg.deregister(self.pid, parent_pid);
        }
    }
}

impl Drop for GuardedChild<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.terminate_now();
        } else if let Some((reg, parent_pid)) = self.registry.take() {
            reg.deregister(self.pid, parent_pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DeadlineExceeded, DeadlineTracker, MAX_PROBE_LEASES, ProbeLease, ProbeRegistry,
        ProcessInspector, SLEEP_JUMP_SLACK_MS, SweepReport, format_linux_fingerprint,
        format_unix_ps_fingerprint, is_safe_kill_target, is_unix_live_state,
        matches_linux_proc_lease, matches_unix_ps_lease, parse_linux_proc_stat,
        parse_unix_ps_output, parse_windows_tasklist_csv, sweep_orphaned_probes,
    };
    #[cfg(unix)]
    use super::{GuardedChild, OsProcessInspector, run_bounded_command_stdout};
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    #[cfg(unix)]
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    type InspectHook = Box<dyn FnMut(u32)>;

    #[derive(Default)]
    struct MockInspector {
        alive: HashSet<u32>,
        fingerprints: HashMap<u32, String>,
        inspect_calls: RefCell<usize>,
        kills: RefCell<Vec<(u32, u32)>>,
        on_inspect: RefCell<Option<InspectHook>>,
    }

    impl MockInspector {
        fn inspect_call_count(&self) -> usize {
            *self.inspect_calls.borrow()
        }

        fn kills(&self) -> Vec<(u32, u32)> {
            self.kills.borrow().clone()
        }
    }

    impl ProcessInspector for MockInspector {
        fn is_pid_alive(&self, pid: u32) -> bool {
            *self.inspect_calls.borrow_mut() += 1;
            if let Some(cb) = self.on_inspect.borrow_mut().as_mut() {
                cb(pid);
            }
            self.alive.contains(&pid)
        }

        fn capture_fingerprint(&self, pid: u32) -> Option<String> {
            *self.inspect_calls.borrow_mut() += 1;
            self.fingerprints.get(&pid).cloned()
        }

        fn terminate_process_group(&self, pid: u32, group_id: u32) {
            self.kills.borrow_mut().push((pid, group_id));
        }
    }

    fn sample_lease(pid: u32, parent_pid: u32, fingerprint: Option<&str>) -> ProbeLease {
        ProbeLease {
            pid,
            pgid: pid,
            parent_pid,
            program: "codex".to_owned(),
            started_at_unix_secs: 1_700_000_000,
            timeout_ms: 4_000,
            process_fingerprint: fingerprint.map(str::to_owned),
        }
    }

    #[test]
    fn safe_kill_target_rejects_zero_one_and_overflow() {
        let max_safe = i32::MAX.cast_unsigned();
        assert!(!is_safe_kill_target(0, 0));
        assert!(!is_safe_kill_target(0, 42));
        assert!(!is_safe_kill_target(42, 0));
        assert!(!is_safe_kill_target(1, 1));
        assert!(!is_safe_kill_target(1, 42));
        assert!(!is_safe_kill_target(42, 1));
        assert!(!is_safe_kill_target(max_safe + 1, 42));
        assert!(!is_safe_kill_target(42, max_safe + 1));
        assert!(!is_safe_kill_target(u32::MAX, u32::MAX));
        assert!(is_safe_kill_target(2, 2));
        assert!(is_safe_kill_target(1234, 1234));
        assert!(is_safe_kill_target(max_safe, max_safe));
    }

    #[test]
    fn deadline_tracker_detects_monotonic_timeout_and_wall_clock_jump() {
        let t0 = Instant::now();
        let w0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let tracker = DeadlineTracker::with_starts(1_000, t0, w0);

        // Within monotonic budget and within wall-clock slack.
        assert_eq!(
            tracker.check_at(
                t0 + Duration::from_millis(500),
                w0 + Duration::from_millis(1_000 + SLEEP_JUMP_SLACK_MS),
            ),
            None
        );

        // Backward wall-clock jump (NTP step) never falsely trips.
        assert_eq!(
            tracker.check_at(
                t0 + Duration::from_millis(500),
                w0 - Duration::from_secs(60),
            ),
            None
        );

        // Forward wall-clock jump beyond `timeout_ms + SLEEP_JUMP_SLACK_MS` trips WallClockJump.
        assert_eq!(
            tracker.check_at(
                t0 + Duration::from_millis(200),
                w0 + Duration::from_millis(1_000 + SLEEP_JUMP_SLACK_MS + 1),
            ),
            Some(DeadlineExceeded::WallClockJump)
        );

        // Reaching monotonic deadline trips MonotonicTimeout.
        assert_eq!(
            tracker.check_at(
                t0 + Duration::from_millis(1_000),
                w0 + Duration::from_millis(1_000),
            ),
            Some(DeadlineExceeded::MonotonicTimeout)
        );
    }

    #[test]
    fn sweep_fast_paths_when_registry_missing_or_empty() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let registry = ProbeRegistry::for_cache_root(tmp.path().to_path_buf());
        let inspector = MockInspector::default();

        // Missing file: zero inspector calls.
        let report_missing = sweep_orphaned_probes(&registry, &inspector, 1_700_000_100);
        assert_eq!(report_missing, SweepReport::default());
        assert_eq!(inspector.inspect_call_count(), 0);
        assert!(!registry.registry_path().exists());

        // Empty file: zero inspector calls.
        std::fs::create_dir_all(tmp.path().join("pace"))?;
        std::fs::write(registry.registry_path(), b"")?;
        let report_empty = sweep_orphaned_probes(&registry, &inspector, 1_700_000_100);
        assert_eq!(report_empty, SweepReport::default());
        assert_eq!(inspector.inspect_call_count(), 0);

        // Empty JSON array: zero inspector calls.
        std::fs::write(registry.registry_path(), b"[]")?;
        let report_empty_arr = sweep_orphaned_probes(&registry, &inspector, 1_700_000_100);
        assert_eq!(report_empty_arr, SweepReport::default());
        assert_eq!(inspector.inspect_call_count(), 0);
        Ok(())
    }

    #[test]
    fn sweep_handles_live_parent_orphan_pid_reuse_and_missing_fingerprint()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let registry = ProbeRegistry::for_cache_root(tmp.path().to_path_buf());

        let live_parent_lease = sample_lease(2001, 1001, Some("linux:10:codex"));
        let orphan_matching = sample_lease(2002, 1002, Some("linux:20:codex"));
        let orphan_reused_pid = sample_lease(2003, 1003, Some("linux:30:codex"));
        let orphan_no_fp = sample_lease(2004, 1004, None);

        assert!(registry.register(live_parent_lease.clone()));
        assert!(registry.register(orphan_matching));
        assert!(registry.register(orphan_reused_pid));
        assert!(registry.register(orphan_no_fp));

        let mut inspector = MockInspector::default();
        inspector.alive.insert(1001);
        inspector
            .fingerprints
            .insert(2002, "linux:20:codex".to_owned());
        inspector
            .fingerprints
            .insert(2003, "linux:9999:unrelated-proc".to_owned());
        inspector
            .fingerprints
            .insert(2004, "linux:40:codex".to_owned());

        let report = sweep_orphaned_probes(&registry, &inspector, 1_700_000_200);
        assert_eq!(
            report,
            SweepReport {
                inspected: 4,
                terminated: 1,
                pruned_stale: 2,
                kept_live_parent: 1,
            }
        );
        assert_eq!(inspector.kills(), vec![(2002, 2002)]);
        assert_eq!(registry.load(), vec![live_parent_lease]);
        Ok(())
    }

    #[test]
    fn sweep_preserves_concurrent_registration_added_mid_sweep()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let registry = ProbeRegistry::for_cache_root(tmp.path().to_path_buf());

        let stale_orphan = sample_lease(3001, 9001, Some("linux:11:agy"));
        assert!(registry.register(stale_orphan));

        let concurrent_lease = sample_lease(4001, 8001, Some("linux:55:codex"));
        let reg_for_cb = registry.clone();
        let lease_for_cb = concurrent_lease.clone();

        let mut inspector = MockInspector::default();
        inspector
            .fingerprints
            .insert(3001, "linux:11:agy".to_owned());
        let mut injected = false;
        *inspector.on_inspect.borrow_mut() = Some(Box::new(move |_pid| {
            if !injected {
                injected = true;
                let _ = reg_for_cb.register(lease_for_cb.clone());
            }
        }));

        let report = sweep_orphaned_probes(&registry, &inspector, 1_700_000_300);
        assert_eq!(report.inspected, 1);
        assert_eq!(report.terminated, 1);
        assert_eq!(inspector.kills(), vec![(3001, 3001)]);
        // The lease added while the sweep was inspecting must survive intact.
        assert_eq!(registry.load(), vec![concurrent_lease]);
        Ok(())
    }

    #[test]
    fn registry_bounds_entries_and_handles_corrupt_json() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmp = tempfile::TempDir::new()?;
        let registry = ProbeRegistry::for_cache_root(tmp.path().to_path_buf());

        std::fs::create_dir_all(tmp.path().join("pace"))?;
        std::fs::write(registry.registry_path(), b"{not valid json")?;
        assert_eq!(registry.load(), Vec::new());

        for idx in 0..u32::try_from(MAX_PROBE_LEASES + 5)? {
            assert!(registry.register(sample_lease(5000 + idx, 100, Some("fp"))));
        }
        let loaded = registry.load();
        assert_eq!(loaded.len(), MAX_PROBE_LEASES);
        assert_eq!(loaded.first().map(|l| l.pid), Some(5005));
        assert_eq!(
            loaded.last().map(|l| l.pid),
            Some(5000 + u32::try_from(MAX_PROBE_LEASES + 4)?)
        );
        Ok(())
    }

    #[test]
    fn sweep_prunes_unsafe_or_mismatched_pgid_leases_without_killing()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let registry = ProbeRegistry::for_cache_root(tmp.path().to_path_buf());
        let max_safe = i32::MAX.cast_unsigned();

        let mut pgid_zero = sample_lease(2101, 1101, Some("linux:10:codex"));
        pgid_zero.pgid = 0;
        let mut pgid_one = sample_lease(2102, 1102, Some("linux:11:codex"));
        pgid_one.pgid = 1;
        let mut pgid_mismatched = sample_lease(2103, 1103, Some("linux:12:codex"));
        pgid_mismatched.pgid = 2199;
        let pgid_overflow = ProbeLease {
            pid: max_safe + 1,
            pgid: max_safe + 1,
            parent_pid: 1104,
            program: "codex".to_owned(),
            started_at_unix_secs: 1_700_000_000,
            timeout_ms: 4_000,
            process_fingerprint: Some("linux:13:codex".to_owned()),
        };

        assert!(registry.register(pgid_zero.clone()));
        assert!(registry.register(pgid_one.clone()));
        assert!(registry.register(pgid_mismatched.clone()));
        assert!(registry.register(pgid_overflow.clone()));

        let mut inspector = MockInspector::default();
        inspector
            .fingerprints
            .insert(2101, "linux:10:codex".to_owned());
        inspector
            .fingerprints
            .insert(2102, "linux:11:codex".to_owned());
        inspector
            .fingerprints
            .insert(2103, "linux:12:codex".to_owned());
        inspector
            .fingerprints
            .insert(max_safe + 1, "linux:13:codex".to_owned());

        assert!(!inspector.matches_live_lease(&pgid_zero));
        assert!(!inspector.matches_live_lease(&pgid_one));
        assert!(!inspector.matches_live_lease(&pgid_mismatched));
        assert!(!inspector.matches_live_lease(&pgid_overflow));

        let report = sweep_orphaned_probes(&registry, &inspector, 1_700_000_250);
        assert_eq!(
            report,
            SweepReport {
                inspected: 4,
                terminated: 0,
                pruned_stale: 4,
                kept_live_parent: 0,
            }
        );
        assert_eq!(inspector.kills(), Vec::new());
        assert_eq!(registry.load(), Vec::new());
        Ok(())
    }

    #[test]
    fn parse_linux_proc_stat_handles_spaces_parens_pgrp_and_zombies() {
        let raw = "1234 (my (prog) 1) S 1 1234 1234 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 1 0 98765432 1000 10\n";
        let stat = parse_linux_proc_stat(raw);
        assert!(stat.is_some());
        if let Some(parsed) = stat {
            assert_eq!(parsed.comm, "my (prog) 1");
            assert_eq!(parsed.state, 'S');
            assert_eq!(parsed.pgrp, 1234);
            assert_eq!(parsed.starttime, 98_765_432);
            assert_eq!(
                format_linux_fingerprint(&parsed).as_deref(),
                Some("linux:98765432:my (prog) 1")
            );
            let matching_lease = sample_lease(1234, 99, Some("linux:98765432:my (prog) 1"));
            assert!(matches_linux_proc_lease(&parsed, &matching_lease));
        }

        // Different live pgrp (field 5 = 5678, session = 5678) must reject the lease even if fingerprint matches.
        let shifted_pgrp_raw = "1234 (my (prog) 1) S 1 5678 5678 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 1 0 98765432 1000 10\n";
        let shifted = parse_linux_proc_stat(shifted_pgrp_raw);
        assert!(shifted.is_some());
        if let Some(parsed) = shifted {
            assert_eq!(parsed.pgrp, 5678);
            let lease = sample_lease(1234, 99, Some("linux:98765432:my (prog) 1"));
            assert!(!matches_linux_proc_lease(&parsed, &lease));
        }

        let zombie_raw = "1235 (defunct (child)) Z 1 1235 1235 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 1 0 11223344 0 0\n";
        let zombie = parse_linux_proc_stat(zombie_raw);
        assert!(zombie.is_some());
        if let Some(parsed) = zombie {
            assert_eq!(parsed.comm, "defunct (child)");
            assert_eq!(parsed.state, 'Z');
            assert_eq!(parsed.pgrp, 1235);
            assert_eq!(parsed.starttime, 11_223_344);
            assert_eq!(format_linux_fingerprint(&parsed), None);
        }
    }

    #[test]
    fn parse_unix_ps_output_handles_spaces_mutable_state_pgrp_and_zombies() {
        let macos_line = "  Ss+  4242 Thu Dec  4 19:30:01 2026 /Applications/Visual Studio Code.app/Contents/MacOS/Electron  \n";
        let parsed = parse_unix_ps_output(macos_line);
        assert!(parsed.is_some());
        if let Some(info) = parsed {
            assert_eq!(info.state, 'S');
            assert_eq!(info.pgid, 4242);
            assert_eq!(info.lstart, "Thu Dec 4 19:30:01 2026");
            assert_eq!(
                info.comm,
                "/Applications/Visual Studio Code.app/Contents/MacOS/Electron"
            );
            assert!(is_unix_live_state(info.state));
            let fp = format_unix_ps_fingerprint(&info);
            assert_eq!(
                fp.as_deref(),
                Some(
                    "unix:Thu Dec 4 19:30:01 2026:/Applications/Visual Studio Code.app/Contents/MacOS/Electron"
                )
            );
            let lease = sample_lease(4242, 99, fp.as_deref());
            assert!(matches_unix_ps_lease(&info, &lease));

            // Mutable state change (`Ss+` -> `R+`) must keep the same fingerprint.
            let running_line = "R+ 4242 Thu Dec  4 19:30:01 2026 /Applications/Visual Studio Code.app/Contents/MacOS/Electron\n";
            let running = parse_unix_ps_output(running_line);
            assert!(running.is_some());
            if let Some(running_info) = running {
                assert_eq!(format_unix_ps_fingerprint(&running_info), fp);
                assert!(matches_unix_ps_lease(&running_info, &lease));
            }

            // Mismatched live pgid must be rejected even with identical fingerprint.
            let wrong_pgid_line = "S 9999 Thu Dec  4 19:30:01 2026 /Applications/Visual Studio Code.app/Contents/MacOS/Electron\n";
            let wrong_pgid = parse_unix_ps_output(wrong_pgid_line);
            assert!(wrong_pgid.is_some());
            if let Some(wrong_info) = wrong_pgid {
                assert_eq!(wrong_info.pgid, 9999);
                assert!(!matches_unix_ps_lease(&wrong_info, &lease));
            }
        }

        let zombie_line = "ZN 4243 Thu Dec 24 19:30:01 2026 my helper prog\n";
        let zombie = parse_unix_ps_output(zombie_line);
        assert!(zombie.is_some());
        if let Some(info) = zombie {
            assert_eq!(info.state, 'Z');
            assert_eq!(info.pgid, 4243);
            assert_eq!(info.comm, "my helper prog");
            assert!(!is_unix_live_state(info.state));
            assert_eq!(format_unix_ps_fingerprint(&info), None);
        }

        let dead_line = "X 4244 Thu Dec 24 19:30:01 2026 codex\n";
        let dead = parse_unix_ps_output(dead_line);
        assert!(dead.is_some());
        if let Some(info) = dead {
            assert!(!is_unix_live_state(info.state));
            assert_eq!(format_unix_ps_fingerprint(&info), None);
        }

        assert_eq!(parse_unix_ps_output(""), None);
        assert_eq!(
            parse_unix_ps_output("S 4242 Thu Dec 24 19:30:01 2026\n"),
            None
        );
    }

    #[test]
    fn parse_windows_tasklist_csv_matches_exact_pid() {
        let output = "\"codex.exe\",\"4242\",\"Console\",\"1\",\"12,340 K\"\r\n";
        assert!(parse_windows_tasklist_csv(output, 4242));
        assert!(!parse_windows_tasklist_csv(output, 424));
        assert!(!parse_windows_tasklist_csv(
            "INFO: No tasks are running which match the specified criteria.\r\n",
            4242
        ));
    }

    #[cfg(unix)]
    #[test]
    fn os_inspector_rejects_live_child_with_mismatched_pgrp()
    -> Result<(), Box<dyn std::error::Error>> {
        // Spawn WITHOUT `.process_group(0)` so child inherits our pgrp (`pgrp != child.id()`).
        let mut child = Command::new("sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let child_pid = child.id();
        let fp = OsProcessInspector.capture_fingerprint(child_pid);
        assert!(fp.is_some());
        let lease = sample_lease(child_pid, 999_999, fp.as_deref());
        let matched = OsProcessInspector.matches_live_lease(&lease);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            !matched,
            "child inheriting parent pgrp must not match own-group lease"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_command_stdout_captures_output_and_times_out_stalled_helper() {
        let mut ok_cmd = Command::new("sh");
        ok_cmd.args(["-c", "printf 'hello world'"]);
        assert_eq!(
            run_bounded_command_stdout(&mut ok_cmd, Duration::from_secs(1)).as_deref(),
            Some("hello world")
        );

        let start = Instant::now();
        let mut hung_cmd = Command::new("sh");
        hung_cmd.args(["-c", "sleep 30"]);
        assert_eq!(
            run_bounded_command_stdout(&mut hung_cmd, Duration::from_millis(100)),
            None
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "bounded helper exceeded timeout budget: {:?}",
            start.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn guarded_child_normal_exit_and_idempotent_terminate_clean_lease()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::process::CommandExt as _;

        let tmp = tempfile::TempDir::new()?;
        let registry = ProbeRegistry::for_cache_root(tmp.path().to_path_buf());
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let child = cmd.spawn()?;
        let mut guarded = GuardedChild::new(child, "sh", 2_000, Some(&registry), 1_700_000_000);
        assert_eq!(registry.load().len(), 1);

        let status = guarded.child_mut().ok_or("missing child")?.wait()?;
        assert!(status.success());
        guarded.disarm_exited();
        assert!(guarded.child_mut().is_none());
        assert_eq!(registry.load(), Vec::new());
        // Calling terminate_now after disarm_exited or repeatedly must be a safe no-op.
        guarded.terminate_now();
        guarded.terminate_now();
        drop(guarded);
        assert_eq!(registry.load(), Vec::new());
        Ok(())
    }

    #[test]
    fn deadline_tracker_live_check_is_non_panicking() {
        let before = Instant::now();
        let tracker = DeadlineTracker::new(60_000);
        assert_eq!(tracker.check(), None);
        assert!(tracker.remaining() <= Duration::from_secs(60));
        assert!(tracker.deadline() >= before);
        let now_wall = SystemTime::now();
        assert_eq!(
            tracker.check_at(tracker.deadline(), now_wall),
            Some(DeadlineExceeded::MonotonicTimeout)
        );
    }
}
