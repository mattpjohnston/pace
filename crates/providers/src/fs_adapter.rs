use pace_core::{Clock, CommandError, CommandOutput, CommandRunner, FileSystem, FsError};
use std::collections::VecDeque;
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_CMD_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const PIPE_CHUNK_BYTES: usize = 8 * 1024;
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(250);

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
        let non_empty_env = |key: &str| {
            env::var(key)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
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
    } else {
        FsError::ReadFailed {
            path: path.to_owned(),
            reason: err.kind().to_string(),
        }
    }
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

    fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError> {
        let meta = fs::metadata(path).map_err(|err| map_io_err(path, &err))?;
        let modified = meta.modified().map_err(|err| map_io_err(path, &err))?;
        let secs = modified
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Ok(secs)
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
        let mut file = File::open(path).map_err(|err| map_io_err(path, &err))?;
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

    fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError> {
        let entries = fs::read_dir(dir_path).map_err(|err| map_io_err(dir_path, &err))?;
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

fn terminate_child(child: &mut Child) {
    #[cfg(unix)]
    {
        let pgid = format!("-{}", child.id());
        let kill_bin = if Path::new("/bin/kill").exists() {
            "/bin/kill"
        } else {
            "kill"
        };
        let _ = Command::new(kill_bin)
            .args(["-s", "KILL", "--", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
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

/// Real OS subprocess runner enforcing a strict wall-clock deadline per CLI call.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealCommandRunner;

impl CommandRunner for RealCommandRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }

        let mut child = cmd.spawn().map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                CommandError::NotFound(program.to_owned())
            } else {
                CommandError::ExecutionFailed {
                    program: program.to_owned(),
                    reason: err.kind().to_string(),
                }
            }
        })?;

        let out_rx = spawn_pipe_reader(child.stdout.take());
        let err_rx = spawn_pipe_reader(child.stderr.take());

        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(50));
        let exit_status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        terminate_child(&mut child);
                        break Err(CommandError::TimedOut {
                            program: program.to_owned(),
                            timeout_ms,
                        });
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(err) => {
                    terminate_child(&mut child);
                    break Err(CommandError::ExecutionFailed {
                        program: program.to_owned(),
                        reason: err.kind().to_string(),
                    });
                }
            }
        };

        let status = exit_status?;
        let drain_deadline = Instant::now() + PIPE_DRAIN_GRACE;
        let stdout_bytes = drain_pipe_chunks(&out_rx, drain_deadline);
        let stderr_bytes = drain_pipe_chunks(&err_rx, drain_deadline);

        Ok(CommandOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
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
    use super::RealCommandRunner;
    use pace_core::CommandRunner;
    use std::time::{Duration, Instant};

    #[test]
    fn command_runner_does_not_hang_when_grandchild_keeps_stdout_open()
    -> Result<(), Box<dyn std::error::Error>> {
        let start = Instant::now();
        let res = RealCommandRunner.run("sh", &["-c", "printf ok; sleep 3 &"], 2_000);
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
        let res = RealCommandRunner.run(
            "sh",
            &["-c", "sleep 30 & echo \"$!\" > \"$1\"; wait", "_", pid_str],
            400,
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
        let mut reaped = false;
        for _ in 0..15 {
            let alive = Command::new(kill_bin)
                .args(["-s", "0", "--", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?
                .success();
            if !alive {
                reaped = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(reaped, "grandchild pid {pid} survived process-group kill");
        Ok(())
    }
}
