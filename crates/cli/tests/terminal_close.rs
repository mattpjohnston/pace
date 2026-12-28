#![cfg(unix)]

use std::process::Command;

// A fresh session keeps the PTY from becoming Pace's controlling terminal.
// Otherwise SIGHUP could stop the process before it observed a failed read.
const DRIVER: &str = r"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

binary, home, case = sys.argv[1:]
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 32, 100, 0, 0))
env = dict(HOME=home, PATH='', TERM='xterm-256color', PACE_NO_UPDATE_CHECK='1')
p = subprocess.Popen([binary], stdin=slave, stdout=slave, stderr=slave,
                     env=env, start_new_session=True)
os.close(slave)
try:
    marker = b'\x1b[?1049h' if case == 'startup' else b'PACE'
    screen = bytearray()
    deadline = time.monotonic() + 10
    while marker not in screen:
        left = deadline - time.monotonic()
        if left <= 0 or not select.select([master], [], [], left)[0]:
            sys.exit(f'never reached {marker!r}')
        chunk = os.read(master, 8192)
        if not chunk:
            sys.exit('terminal closed before readiness')
        screen.extend(chunk)
    if p.poll() is not None:
        sys.exit(f'early exit {p.returncode}')
    if case == 'quit':
        os.write(master, b'q')
    else:
        os.close(master)
        master = None
    try:
        status = p.wait(timeout=5)
    except subprocess.TimeoutExpired:
        sys.exit('still running after five seconds')
    if status != 0:
        sys.exit(f'unexpected exit {status}')
finally:
    if master is not None:
        os.close(master)
    if p.poll() is None:
        p.kill()
    p.wait(timeout=5)
";

fn check_terminal(case: &str) -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let output = Command::new("python3")
        .args(["-c", DRIVER, env!("CARGO_BIN_EXE_pace")])
        .arg(home.path())
        .arg(case)
        .output()?;
    assert!(
        output.status.success(),
        "{case}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn normal_quit() -> std::io::Result<()> {
    check_terminal("quit")
}

#[test]
fn disconnect_during_terminal_setup() -> std::io::Result<()> {
    check_terminal("startup")
}

#[test]
fn disconnect_after_dashboard_appears() -> std::io::Result<()> {
    check_terminal("dashboard")
}
