#![cfg(unix)]

use std::process::Command;

const DRIVER: &str = r"
import codecs, errno, fcntl, os, pty, re, select, signal, struct, sys, termios, time

binary, home, fixture_dir, case, term_val = sys.argv[1:]
env = dict(
    HOME=home,
    PATH='',
    TERM=term_val,
    PACE_NO_UPDATE_CHECK='1',
)
cmd = [binary, 'tui', '--fixture-dir', fixture_dir, '--now', '1765000000']

CSI_RE = re.compile(r'\x1b\[([0-9;?]*)([ -/]*[@-~])')
PARTIAL_RE = re.compile(r'\x1b(\[[0-9;?]*|\][^\x07\x1b]*\x1b?)?\Z')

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
        m_tail = PARTIAL_RE.search(s)
        if m_tail:
            self.pending = m_tail.group()
            s = s[:m_tail.start()]
        i = 0
        n = len(s)
        while i < n:
            ch = s[i]
            if ch == '\x1b':
                if i + 1 >= n:
                    break
                nxt = s[i + 1]
                if nxt == '[':
                    m = CSI_RE.match(s, i)
                    if m:
                        params, final = m.group(1), m.group(2)
                        if final in ('H', 'f'):
                            parts = params.split(';') if params else []
                            row = int(parts[0]) if parts and parts[0].isdigit() else 1
                            col = int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 1
                            self.r = max(0, min(self.rows - 1, row - 1))
                            self.c = max(0, min(self.cols - 1, col - 1))
                        elif final == 'J' and params in ('2', '3'):
                            self.grid = [[' '] * self.cols for _ in range(self.rows)]
                        elif final == 'K':
                            mode = int(params) if params.isdigit() else 0
                            if mode == 0:
                                for col in range(self.c, self.cols):
                                    self.grid[self.r][col] = ' '
                            elif mode == 2:
                                self.grid[self.r] = [' '] * self.cols
                        i = m.end()
                        continue
                elif nxt == ']':
                    bel = s.find('\x07', i + 2)
                    st = s.find('\x1b\\', i + 2)
                    if bel != -1 and (st == -1 or bel < st):
                        i = bel + 1
                        continue
                    if st != -1:
                        i = st + 2
                        continue
                i += 2
                continue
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
        return '\n'.join(''.join(row).rstrip() for row in self.grid)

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
        return os.read(master, 8192)
    except OSError as exc:
        if exc.errno == errno.EIO:
            return b''
        raise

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

def wait_and_drain(pid, master, raw, scr, deadline):
    rc = None
    master_open = True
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
    drain_deadline = min(deadline, time.monotonic() + 1.0)
    while master_open and time.monotonic() < drain_deadline:
        chunk = read_chunk(master, min(0.05, drain_deadline - time.monotonic()))
        if not chunk:
            break
        raw.extend(chunk)
        scr.feed(chunk)
    return rc

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 32, 100, 0, 0))
pid = os.fork()
if pid == 0:
    try:
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
        os.dup2(slave, 0)
        os.dup2(slave, 1)
        os.dup2(slave, 2)
        if slave > 2:
            os.close(slave)
        if master > 2:
            os.close(master)
        os.execve(binary, cmd, env)
    except BaseException:
        os._exit(127)
os.close(slave)

raw = bytearray()
scr = Screen()
reaped = False
try:
    ready = read_until(
        master,
        raw,
        scr,
        lambda _r, s: 'PACE' in s.text() and 'Quit' in s.text(),
        time.monotonic() + 9,
    )
    if ready != 'ok':
        sys.exit(f'{case}: initial HUD never appeared ({ready}); screen={scr.text()!r}')

    if case == 'copy_osc52':
        write_all(master, b'w')
        obs = read_until(
            master,
            raw,
            scr,
            lambda _r, s: '[INSPECTOR]' in s.text() and 'obs-e891bc6acf74' in s.text(),
            time.monotonic() + 5,
        )
        if obs != 'ok':
            sys.exit(f'{case}: obs-e891bc6acf74 never appeared ({obs}); screen={scr.text()!r}')

        write_all(master, b'y')
        expected_seq = b'\x1b]52;c;b2JzLWU4OTFiYzZhY2Y3NA==\x07'
        copied = read_until(
            master,
            raw,
            scr,
            lambda r, s: expected_seq in r and 'Copied obs-e891bc6acf74' in s.text(),
            time.monotonic() + 5,
        )
        if copied != 'ok':
            sys.exit(
                f'{case}: missing OSC 52 or confirmation ({copied}); '
                f'has_seq={expected_seq in raw}; screen={scr.text()!r}'
            )
    elif case == 'non_bottleneck':
        write_all(master, b'\t')
        insp = read_until(
            master,
            raw,
            scr,
            lambda _r, s: '[INSPECTOR]' in s.text() and '[y] Copy ref' in s.text(),
            time.monotonic() + 5,
        )
        if insp != 'ok':
            sys.exit(f'{case}: Inspector with Copy ref never appeared ({insp}); screen={scr.text()!r}')

        write_all(master, b'j')
        moved = read_until(
            master,
            raw,
            scr,
            lambda _r, s: '[y] Copy' not in s.text(),
            time.monotonic() + 5,
        )
        if moved != 'ok':
            sys.exit(f'{case}: Copy ref hint remained after j ({moved}); screen={scr.text()!r}')

        write_all(master, b'y')
    elif case == 'term_dumb':
        write_all(master, b'w')
        obs = read_until(
            master,
            raw,
            scr,
            lambda _r, s: '[INSPECTOR]' in s.text() and 'obs-e891bc6acf74' in s.text(),
            time.monotonic() + 5,
        )
        if obs != 'ok':
            sys.exit(f'{case}: obs-e891bc6acf74 never appeared ({obs}); screen={scr.text()!r}')

        write_all(master, b'y')
        unavail = read_until(
            master,
            raw,
            scr,
            lambda _r, s: 'Clipboard unavailable' in s.text(),
            time.monotonic() + 5,
        )
        if unavail != 'ok':
            sys.exit(f'{case}: Clipboard unavailable never appeared ({unavail}); screen={scr.text()!r}')
    else:
        sys.exit(f'unknown case: {case}')

    write_all(master, b'q')
    rc = wait_and_drain(pid, master, raw, scr, time.monotonic() + 5)
    reaped = rc is not None
    if rc is None:
        sys.exit(f'{case}: still running 5s after q')
    if rc != 0:
        sys.exit(f'{case}: expected exit 0, got {rc}')

    if case == 'copy_osc52':
        osc52_seq = b'\x1b]52;c;b2JzLWU4OTFiYzZhY2Y3NA==\x07'
        seq_count = raw.count(osc52_seq)
        if seq_count != 1:
            sys.exit(f'{case}: expected exactly one OSC 52 sequence, got {seq_count}')
    if case in ('non_bottleneck', 'term_dumb') and b'\x1b]52;' in raw:
        sys.exit(f'{case}: unexpected OSC 52 sequence emitted in raw PTY bytes')
finally:
    os.close(master)
    if not reaped:
        try:
            done_pid, _ = os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            done_pid = pid
        if done_pid == 0:
            try:
                os.killpg(pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            os.waitpid(pid, 0)
";

fn run_copy_ref_pty_case(case: &str, term: &str) -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../providers/tests/fixtures/full_active");
    let output = Command::new("python3")
        .args(["-c", DRIVER, env!("CARGO_BIN_EXE_pace")])
        .arg(home.path())
        .arg(&fixture)
        .arg(case)
        .arg(term)
        .output()?;
    assert!(
        output.status.success(),
        "{case} (TERM={term}): {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn tui_copy_ref_emits_osc52_and_shows_confirmation() -> std::io::Result<()> {
    run_copy_ref_pty_case("copy_osc52", "xterm-256color")
}

#[test]
fn tui_copy_ref_ignores_non_bottleneck_provider() -> std::io::Result<()> {
    run_copy_ref_pty_case("non_bottleneck", "xterm-256color")
}

#[test]
fn tui_copy_ref_reports_unavailable_under_term_dumb() -> std::io::Result<()> {
    run_copy_ref_pty_case("term_dumb", "dumb")
}
