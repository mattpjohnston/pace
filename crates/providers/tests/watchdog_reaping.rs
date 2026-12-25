#![cfg(unix)]

use pace_core::CommandError;
use pace_providers::RealCommandRunner;
use pace_providers::watchdog::{
    GuardedChild, OsProcessInspector, ProbeLease, ProbeRegistry, ProcessInspector as _,
    SweepReport, sweep_orphaned_probes,
};
use std::io::{BufRead as _, BufReader};
use std::os::unix::process::CommandExt as _;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn wait_until_pid_exits(pid: u32, timeout: Duration) -> bool {
    let inspector = OsProcessInspector;
    let deadline = Instant::now() + timeout;
    loop {
        if !inspector.is_pid_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

fn spawn_child_with_grandchild() -> Result<(Child, u32), Box<dyn std::error::Error>> {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "sleep 30 & echo \"$!\"; wait"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().ok_or("missing child stdout pipe")?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let grandchild_pid: u32 = line.trim().parse()?;
    Ok((child, grandchild_pid))
}

#[test]
fn timeout_reaps_child_and_grandchild_and_clears_lease() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::TempDir::new()?;
    let pid_file = tmp.path().join("pids.txt");
    let pid_tmp = tmp.path().join("pids.txt.tmp");
    let pid_file_str = pid_file.to_str().ok_or("non-utf8 temp path")?;
    let pid_tmp_str = pid_tmp.to_str().ok_or("non-utf8 temp path")?;
    let registry_root = tmp.path().join("cache");

    let start = Instant::now();
    let res = RealCommandRunner.run_with_registry(
        "sh",
        &[
            "-c",
            "sleep 30 & printf '%s %s\\n' \"$$\" \"$!\" > \"$1\" && mv \"$1\" \"$2\"; wait",
            "_",
            pid_tmp_str,
            pid_file_str,
        ],
        600,
        Some(&registry_root),
    );
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(3), "timeout took {elapsed:?}");
    assert!(matches!(res, Err(CommandError::TimedOut { .. })));

    let raw = std::fs::read_to_string(&pid_file)?;
    let mut parts = raw.split_whitespace();
    let child_pid: u32 = parts.next().ok_or("missing child pid")?.parse()?;
    let grandchild_pid: u32 = parts.next().ok_or("missing grandchild pid")?.parse()?;

    assert!(
        wait_until_pid_exits(child_pid, Duration::from_secs(2)),
        "child pid {child_pid} survived timeout"
    );
    assert!(
        wait_until_pid_exits(grandchild_pid, Duration::from_secs(2)),
        "grandchild pid {grandchild_pid} survived timeout"
    );

    let registry = ProbeRegistry::for_cache_root(registry_root);
    assert_eq!(registry.load(), Vec::new());
    Ok(())
}

#[test]
fn early_drop_of_guarded_child_reaps_child_and_grandchild_and_clears_lease()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::TempDir::new()?;
    let registry = ProbeRegistry::for_cache_root(tmp.path().to_path_buf());
    let (child, grandchild_pid) = spawn_child_with_grandchild()?;
    let child_pid = child.id();

    let guarded = GuardedChild::new(child, "sh", 10_000, Some(&registry), 1_700_000_000);
    assert_eq!(guarded.pid(), child_pid);
    assert_eq!(guarded.pgid(), child_pid);
    assert_eq!(registry.load().len(), 1);
    assert!(OsProcessInspector.is_pid_alive(child_pid));
    assert!(OsProcessInspector.is_pid_alive(grandchild_pid));

    drop(guarded);

    assert!(
        wait_until_pid_exits(child_pid, Duration::from_secs(2)),
        "child pid {child_pid} survived early drop"
    );
    assert!(
        wait_until_pid_exits(grandchild_pid, Duration::from_secs(2)),
        "grandchild pid {grandchild_pid} survived early drop"
    );
    assert_eq!(registry.load(), Vec::new());
    Ok(())
}

#[test]
fn panic_unwind_holding_guarded_child_reaps_child_and_grandchild_and_clears_lease()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::TempDir::new()?;
    let registry = ProbeRegistry::for_cache_root(tmp.path().to_path_buf());
    let (tx, rx) = mpsc::channel::<(u32, u32)>();

    let unwind_res = catch_unwind(AssertUnwindSafe(|| {
        let Ok((child, grandchild_pid)) = spawn_child_with_grandchild() else {
            return;
        };
        let child_pid = child.id();
        let _guarded = GuardedChild::new(child, "sh", 10_000, Some(&registry), 1_700_000_000);
        let _ = tx.send((child_pid, grandchild_pid));
        resume_unwind(Box::new("simulated probe panic"));
    }));
    assert!(unwind_res.is_err());

    let (child_pid, grandchild_pid) = rx.recv_timeout(Duration::from_secs(1))?;
    assert!(
        wait_until_pid_exits(child_pid, Duration::from_secs(2)),
        "child pid {child_pid} survived panic unwind"
    );
    assert!(
        wait_until_pid_exits(grandchild_pid, Duration::from_secs(2)),
        "grandchild pid {grandchild_pid} survived panic unwind"
    );
    assert_eq!(registry.load(), Vec::new());
    Ok(())
}

#[test]
fn os_sweep_terminates_live_orphan_process_group_for_dead_parent()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::TempDir::new()?;
    let registry = ProbeRegistry::for_cache_root(tmp.path().to_path_buf());

    // Obtain a genuinely dead parent PID by running a trivial child to completion.
    let mut short_lived = Command::new("sh")
        .args(["-c", "exit 0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let dead_parent_pid = short_lived.id();
    let _ = short_lived.wait()?;
    assert!(wait_until_pid_exits(
        dead_parent_pid,
        Duration::from_secs(2)
    ));

    let (mut child, grandchild_pid) = spawn_child_with_grandchild()?;
    let child_pid = child.id();
    let fp = OsProcessInspector
        .capture_fingerprint(child_pid)
        .ok_or("failed to capture live child fingerprint")?;

    assert!(registry.register(ProbeLease {
        pid: child_pid,
        pgid: child_pid,
        parent_pid: dead_parent_pid,
        program: "sh".to_owned(),
        started_at_unix_secs: 1_700_000_000,
        timeout_ms: 5_000,
        process_fingerprint: Some(fp),
    }));

    let report = sweep_orphaned_probes(&registry, &OsProcessInspector, 1_700_000_010);
    let _ = child.wait();

    assert_eq!(
        report,
        SweepReport {
            inspected: 1,
            terminated: 1,
            pruned_stale: 0,
            kept_live_parent: 0,
        }
    );
    assert!(
        wait_until_pid_exits(child_pid, Duration::from_secs(2)),
        "orphan child pid {child_pid} survived sweep"
    );
    assert!(
        wait_until_pid_exits(grandchild_pid, Duration::from_secs(2)),
        "orphan grandchild pid {grandchild_pid} survived sweep"
    );
    assert_eq!(registry.load(), Vec::new());
    Ok(())
}
