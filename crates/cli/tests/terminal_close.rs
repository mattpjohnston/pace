#![cfg(unix)]

use std::process::Command;

// A single shared PTY driver covers both non-controlling-TTY sessions (where
// SIGHUP cannot mask a broken-read hang) and controlling-TTY sessions (matching
// interactive shells, including redirected stdin with SIGHUP ignored).
const DRIVER: &str = r"
import codecs, errno, fcntl, os, pty, re, resource, select, signal, struct, sys, termios, time

binary, home, case, fixture_dir = sys.argv[1:]
env = dict(HOME=home, PATH='', TERM='xterm-256color', PACE_NO_UPDATE_CHECK='1')
cmd = [binary, 'tui', '--fixture-dir', fixture_dir] if fixture_dir else [binary]

CSI_RE = re.compile(r'\x1b\[([0-9;?]*)([ -/]*[@-~])')

class Screen:
    def __init__(self, rows=32, cols=100):
        self.rows = rows
        self.cols = cols
        self.grid = [[' '] * cols for _ in range(rows)]
        self.r = 0
        self.c = 0
        self.dec = codecs.getincrementaldecoder('utf-8')('replace')
        self.pending = ''

    def feed(self, data):
        s = self.pending + self.dec.decode(data)
        self.pending = ''
        i = 0
        n = len(s)
        while i < n:
            ch = s[i]
            if ch == '\x1b':
                if i + 1 >= n:
                    self.pending = s[i:]
                    break
                if s[i + 1] != '[':
                    i += 2
                    continue
                m = CSI_RE.match(s, i)
                if not m:
                    self.pending = s[i:]
                    break
                params, final = m.group(1), m.group(2)
                if final in ('H', 'f'):
                    parts = params.split(';') if params else []
                    row = int(parts[0]) if parts and parts[0].isdigit() else 1
                    col = int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 1
                    self.r = max(0, min(self.rows - 1, row - 1))
                    self.c = max(0, min(self.cols - 1, col - 1))
                elif final == 'J' and params == '2':
                    self.grid = [[' '] * self.cols for _ in range(self.rows)]
                i = m.end()
            elif ch == '\r':
                self.c = 0
                i += 1
            elif ch == '\n':
                self.r = min(self.rows - 1, self.r + 1)
                i += 1
            else:
                if 0 <= self.r < self.rows and 0 <= self.c < self.cols:
                    self.grid[self.r][self.c] = ch
                    self.c += 1
                i += 1

    def text(self):
        return '\n'.join(''.join(row) for row in self.grid)

def write_all(fd, data):
    view = memoryview(data)
    while view:
        written = os.write(fd, view)
        if written <= 0:
            raise OSError(errno.EIO, 'short write to PTY')
        view = view[written:]

def read_chunk(master, timeout):
    if timeout <= 0 or not select.select([master], [], [], timeout)[0]:
        return None
    try:
        chunk = os.read(master, 8192)
    except OSError as exc:
        if exc.errno == errno.EIO:
            return b''
        raise
    return chunk

def spawn_pty(controlling_tty, redirect_stdin, ignore_hup, keep_slave, nofile=None):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 32, 100, 0, 0))
    pid = os.fork()
    if pid == 0:
        try:
            os.setsid()
            if controlling_tty:
                fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
            os.dup2(slave, 1)
            os.dup2(slave, 2)
            if redirect_stdin:
                null_fd = os.open(os.devnull, os.O_RDONLY)
                os.dup2(null_fd, 0)
                if null_fd != 0:
                    os.close(null_fd)
            else:
                os.dup2(slave, 0)
            if slave > 2:
                os.close(slave)
            if master > 2:
                os.close(master)
            if ignore_hup:
                signal.signal(signal.SIGHUP, signal.SIG_IGN)
            if nofile is not None:
                resource.setrlimit(resource.RLIMIT_NOFILE, (nofile, nofile))
            os.execve(binary, cmd, env)
        except BaseException:
            os._exit(127)
    if not keep_slave:
        os.close(slave)
        slave = None
    return pid, master, slave

def reap_child(pid, deadline):
    while True:
        done_pid, status = os.waitpid(pid, os.WNOHANG)
        if done_pid == pid:
            return os.waitstatus_to_exitcode(status)
        if time.monotonic() >= deadline:
            return None
        time.sleep(0.02)

def wait_and_drain(pid, master, raw, scr, deadline):
    master_open = master is not None
    rc = None
    while rc is None:
        done_pid, status = os.waitpid(pid, os.WNOHANG)
        if done_pid == pid:
            rc = os.waitstatus_to_exitcode(status)
            break
        left = deadline - time.monotonic()
        if left <= 0:
            break
        if master_open:
            chunk = read_chunk(master, min(0.05, left))
            if chunk == b'':
                master_open = False
            elif chunk:
                raw.extend(chunk)
                scr.feed(chunk)
        else:
            time.sleep(min(0.02, left))
    while master_open:
        chunk = read_chunk(master, 0.05)
        if not chunk:
            break
        raw.extend(chunk)
        scr.feed(chunk)
    return rc

def cleanup(pid, master, slave, reaped):
    if master is not None:
        os.close(master)
    if slave is not None:
        os.close(slave)
    if not reaped:
        try:
            done_pid, _ = os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            done_pid = pid
        if done_pid == 0:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)

def check_terminal_restored(label, raw, slave):
    if b'\x1b[?1049l' not in raw:
        sys.exit(f'{label}: missing alternate-screen exit sequence; tail={bytes(raw[-120:])!r}')
    attrs = termios.tcgetattr(slave)
    if not (attrs[3] & termios.ICANON) or not (attrs[3] & termios.ECHO):
        sys.exit(f'{label}: terminal mode not restored; lflag={attrs[3]:#x}')

def read_until(master, raw, scr, check, deadline):
    while not check(raw, scr):
        chunk = read_chunk(master, deadline - time.monotonic())
        if chunk is None:
            return 'timeout'
        if chunk == b'':
            return 'eof'
        raw.extend(chunk)
        scr.feed(chunk)
    return 'ok'

def run_interactive(label, controlling_tty, redirect_stdin, verify_spend, nofile=None):
    pid, master, slave = spawn_pty(
        controlling_tty=controlling_tty,
        redirect_stdin=redirect_stdin,
        ignore_hup=False,
        keep_slave=True,
        nofile=nofile,
    )
    raw = bytearray()
    scr = Screen()
    reaped = False
    try:
        ready = read_until(
            master,
            raw,
            scr,
            lambda r, _s: b'PACE' in r and b'Quit' in r,
            time.monotonic() + 9,
        )
        if b'\x1b[6n' in raw:
            sys.exit(f'{label}: emitted cursor query \\x1b[6n')
        if ready != 'ok':
            rc = wait_and_drain(pid, master, raw, scr, time.monotonic() + 5)
            reaped = rc is not None
            if nofile is not None:
                if rc is None:
                    sys.exit(f'{label}: hung during startup (nofile={nofile})')
                if b'\x1b[?1049h' in raw:
                    check_terminal_restored(label, raw, slave)
                return rc
            sys.exit(f'{label}: never rendered PACE ({ready}); rc={rc}; raw={bytes(raw[:160])!r}')
        if verify_spend:
            write_all(master, b's')
            spend = read_until(
                master,
                raw,
                scr,
                lambda _r, s: '[SPEND]' in s.text(),
                time.monotonic() + 5,
            )
            if spend != 'ok':
                sys.exit(f'{label}: [SPEND] never appeared ({spend}); top={scr.text()[:120]!r}')
        write_all(master, b'q')
        rc = wait_and_drain(pid, master, raw, scr, time.monotonic() + 5)
        reaped = rc is not None
        if rc is None:
            sys.exit(f'{label}: still running 5s after q')
        if b'\x1b[6n' in raw:
            sys.exit(f'{label}: emitted cursor query \\x1b[6n')
        if rc == 0:
            check_terminal_restored(label, raw, slave)
        elif nofile is not None and b'\x1b[?1049h' in raw:
            check_terminal_restored(label, raw, slave)
        else:
            sys.exit(f'{label}: unexpected exit {rc}; tail={bytes(raw[-160:])!r}')
        return rc
    finally:
        cleanup(pid, master, slave, reaped)

def run_disconnect(label, controlling_tty, redirect_stdin, ignore_hup, marker):
    pid, master, slave = spawn_pty(
        controlling_tty=controlling_tty,
        redirect_stdin=redirect_stdin,
        ignore_hup=ignore_hup,
        keep_slave=False,
    )
    raw = bytearray()
    scr = Screen()
    reaped = False
    try:
        ready = read_until(
            master,
            raw,
            scr,
            lambda r, _s: marker in r,
            time.monotonic() + 10,
        )
        if ready != 'ok':
            sys.exit(f'{label}: never reached {marker!r} ({ready}); raw={bytes(raw[:120])!r}')
        if b'\x1b[6n' in raw:
            sys.exit(f'{label}: emitted cursor query \\x1b[6n')
        os.close(master)
        master = None
        rc = reap_child(pid, time.monotonic() + 5)
        reaped = rc is not None
        if rc is None:
            sys.exit(f'{label}: still running 5s after disconnect')
        if rc != 0:
            sys.exit(f'{label}: unexpected exit {rc}')
    finally:
        cleanup(pid, master, slave, reaped)

def run_no_tty():
    pid, master, slave = spawn_pty(
        controlling_tty=False,
        redirect_stdin=True,
        ignore_hup=False,
        keep_slave=False,
    )
    raw = bytearray()
    scr = Screen()
    reaped = False
    try:
        rc = wait_and_drain(pid, master, raw, scr, time.monotonic() + 5)
        reaped = rc is not None
        if rc is None:
            sys.exit(f'no_tty: still running after 5s; output={bytes(raw)!r}')
        if rc != 1:
            sys.exit(f'no_tty: expected exit 1, got {rc}; output={bytes(raw)!r}')
        if b'\x1b[?1049h' in raw:
            sys.exit(f'no_tty: entered alternate screen; output={bytes(raw)!r}')
        expected = b'pace tui requires an interactive terminal on stdin or a controlling /dev/tty'
        if expected not in raw:
            sys.exit(f'no_tty: missing actionable message; output={bytes(raw)!r}')
        if b'panic' in raw.lower():
            sys.exit(f'no_tty: panicked; output={bytes(raw)!r}')
    finally:
        cleanup(pid, master, slave, reaped)

if case == 'quit':
    run_interactive('quit', controlling_tty=False, redirect_stdin=False, verify_spend=False)
elif case == 'startup':
    run_disconnect('startup', controlling_tty=False, redirect_stdin=False, ignore_hup=False, marker=b'\x1b[?1049h')
elif case == 'dashboard':
    run_disconnect('dashboard', controlling_tty=False, redirect_stdin=False, ignore_hup=False, marker=b'PACE')
elif case == 'attached':
    run_interactive('attached', controlling_tty=True, redirect_stdin=False, verify_spend=True)
elif case == 'redirected':
    run_interactive('redirected', controlling_tty=True, redirect_stdin=True, verify_spend=True)
elif case == 'redirected_startup':
    run_disconnect('redirected_startup', controlling_tty=True, redirect_stdin=True, ignore_hup=True, marker=b'\x1b[?1049h')
elif case == 'redirected_dashboard':
    run_disconnect('redirected_dashboard', controlling_tty=True, redirect_stdin=True, ignore_hup=True, marker=b'PACE')
elif case == 'tight_fd':
    saw_failure = False
    first_ok = None
    for nf in range(5, 33):
        rc = run_interactive(f'tight_fd({nf})', controlling_tty=True, redirect_stdin=True, verify_spend=False, nofile=nf)
        if rc != 0:
            saw_failure = True
        elif first_ok is None:
            first_ok = nf
            break
    if not saw_failure:
        sys.exit('tight_fd: never observed non-zero failure below working RLIMIT_NOFILE')
    if first_ok is None:
        sys.exit('tight_fd: never succeeded up to RLIMIT_NOFILE=32')
elif case == 'no_tty':
    run_no_tty()
else:
    sys.exit(f'unknown case: {case}')
";

fn check_terminal(case: &str, with_fixture: bool) -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let fixture = if with_fixture {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../providers/tests/fixtures/full_active")
            .to_string_lossy()
            .into_owned()
    } else {
        String::new()
    };
    let output = Command::new("python3")
        .args(["-c", DRIVER, env!("CARGO_BIN_EXE_pace")])
        .arg(home.path())
        .arg(case)
        .arg(fixture)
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
    check_terminal("quit", false)
}

#[test]
fn disconnect_during_terminal_setup() -> std::io::Result<()> {
    check_terminal("startup", false)
}

#[test]
fn disconnect_after_dashboard_appears() -> std::io::Result<()> {
    check_terminal("dashboard", false)
}

#[test]
fn redirected_stdin_with_controlling_tty_renders_and_quits() -> std::io::Result<()> {
    check_terminal("attached", true)?;
    check_terminal("redirected", true)
}

#[test]
fn redirected_stdin_disconnect_with_sighup_ignored() -> std::io::Result<()> {
    check_terminal("redirected_startup", true)?;
    check_terminal("redirected_dashboard", true)
}

#[test]
fn redirected_stdin_restores_terminal_under_tight_nofile() -> std::io::Result<()> {
    check_terminal("tight_fd", true)
}

#[test]
fn redirected_stdin_without_controlling_tty_exits_promptly() -> std::io::Result<()> {
    check_terminal("no_tty", true)
}
