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

const REDIRECT_DRIVER: &str = r"
import errno, fcntl, os, pty, select, signal, struct, subprocess, sys, termios, time

binary, fixture_dir, home, case = sys.argv[1:]
env = dict(HOME=home, PATH='', TERM='xterm-256color', PACE_NO_UPDATE_CHECK='1')

def read_until_eof(master, deadline):
    data = bytearray()
    while True:
        left = deadline - time.monotonic()
        if left <= 0 or not select.select([master], [], [], left)[0]:
            break
        try:
            chunk = os.read(master, 8192)
        except OSError as exc:
            if exc.errno == errno.EIO:
                break
            raise
        if not chunk:
            break
        data.extend(chunk)
    return bytes(data)

if case == 'no_tty':
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 32, 100, 0, 0))
    p = subprocess.Popen([binary, 'tui', '--fixture-dir', fixture_dir],
                         stdin=subprocess.DEVNULL, stdout=slave, stderr=slave,
                         env=env, start_new_session=True)
    os.close(slave)
    try:
        deadline = time.monotonic() + 5
        output = read_until_eof(master, deadline)
        try:
            status = p.wait(timeout=max(0.1, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            sys.exit(f'no_tty: still running after 5s; output={output!r}')
        if status == 0:
            sys.exit(f'no_tty: expected non-zero exit, got 0; output={output!r}')
        if b'\x1b[?1049h' in output:
            sys.exit(f'no_tty: entered alternate screen; output={output!r}')
        if b'/dev/tty' not in output:
            sys.exit(f'no_tty: missing /dev/tty diagnostic; output={output!r}')
    finally:
        os.close(master)
        if p.poll() is None:
            p.kill()
        p.wait(timeout=5)
else:
    redirect = case == 'redirected'
    pid, master = pty.fork()
    if pid == 0:
        try:
            fcntl.ioctl(1, termios.TIOCSWINSZ, struct.pack('HHHH', 32, 100, 0, 0))
            if redirect:
                null_fd = os.open(os.devnull, os.O_RDONLY)
                os.dup2(null_fd, 0)
                if null_fd != 0:
                    os.close(null_fd)
            os.execve(binary, [binary, 'tui', '--fixture-dir', fixture_dir], env)
        except BaseException:
            os._exit(127)
    screen = bytearray()
    answered = 0
    reaped = False
    master_open = True
    try:
        deadline = time.monotonic() + 9
        while b'PACE' not in screen:
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([master], [], [], left)[0]:
                sys.exit(f'{case}: never rendered PACE; prefix={bytes(screen[:32])!r}')
            try:
                chunk = os.read(master, 8192)
            except OSError as exc:
                if exc.errno == errno.EIO:
                    sys.exit(f'{case}: terminal closed before PACE; screen={bytes(screen)!r}')
                raise
            if not chunk:
                sys.exit(f'{case}: terminal closed before PACE; screen={bytes(screen)!r}')
            screen.extend(chunk)
            queries = screen.count(b'\x1b[6n')
            while answered < queries:
                os.write(master, b'\x1b[1;1R')
                answered += 1
        os.write(master, b'q')
        quit_deadline = time.monotonic() + 5
        while True:
            done_pid, status = os.waitpid(pid, os.WNOHANG)
            if done_pid == pid:
                reaped = True
                if not os.WIFEXITED(status) or os.WEXITSTATUS(status) != 0:
                    sys.exit(f'{case}: unexpected wait status {status}')
                break
            left = quit_deadline - time.monotonic()
            if left <= 0:
                sys.exit(f'{case}: still running 5s after q')
            if master_open and select.select([master], [], [], min(0.05, left))[0]:
                try:
                    if not os.read(master, 8192):
                        master_open = False
                except OSError as exc:
                    if exc.errno == errno.EIO:
                        master_open = False
                    else:
                        raise
            elif not master_open:
                time.sleep(min(0.02, left))
    finally:
        os.close(master)
        if not reaped:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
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

fn check_redirect_case(case: &str) -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../providers/tests/fixtures/full_active");
    let output = Command::new("python3")
        .args(["-c", REDIRECT_DRIVER, env!("CARGO_BIN_EXE_pace")])
        .arg(fixture)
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

#[test]
fn redirected_stdin_with_controlling_tty_renders_and_quits() -> std::io::Result<()> {
    check_redirect_case("attached")?;
    check_redirect_case("redirected")
}

#[test]
fn redirected_stdin_without_controlling_tty_exits_promptly() -> std::io::Result<()> {
    check_redirect_case("no_tty")
}
