#[cfg(unix)]
#[test]
fn auth_set_tty_restores_exact_echo_state_on_ctrl_c_and_eof()
-> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;

    let bin = env!("CARGO_BIN_EXE_pace");
    let tmp = tempfile::tempdir()?;
    let script = r#"
import os, pty, select, subprocess, sys, termios, time

bin_path, home_dir = sys.argv[1], sys.argv[2]

def run_case(echo_on: bool, send_bytes: bytes, expected_code: int):
    master, slave = pty.openpty()
    attrs = termios.tcgetattr(slave)
    if echo_on:
        attrs[3] |= termios.ECHO
    else:
        attrs[3] &= ~termios.ECHO
    termios.tcsetattr(slave, termios.TCSANOW, attrs)
    env = dict(os.environ)
    env["HOME"] = home_dir
    env["XDG_CONFIG_HOME"] = os.path.join(home_dir, ".config")
    env["XDG_CACHE_HOME"] = os.path.join(home_dir, ".cache")
    proc = subprocess.Popen(
        [bin_path, "auth", "set", "openrouter"],
        stdin=slave,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        close_fds=True,
    )
    os.close(slave)
    try:
        # Wait until the prompt is written on stderr.
        deadline = time.monotonic() + 5.0
        buf = b""
        while time.monotonic() < deadline and b"Enter API key" not in buf:
            r, _, _ = select.select([proc.stderr], [], [], 0.05)
            if r:
                chunk = os.read(proc.stderr.fileno(), 4096)
                if not chunk:
                    break
                buf += chunk
        assert b"Enter API key" in buf, f"prompt not seen: {buf!r}"
        os.write(master, send_bytes)
        code = proc.wait(timeout=5.0)
        assert code == expected_code, f"expected exit {expected_code}, got {code}"
        after = termios.tcgetattr(master)
        after_echo = bool(after[3] & termios.ECHO)
        assert after_echo == echo_on, f"echo changed: before={echo_on} after={after_echo}"
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5.0)
        os.close(master)

run_case(True, b"\x03", 130)
run_case(False, b"\x04", 2)
run_case(True, b"\x04", 2)
"#;
    let out = Command::new("python3")
        .args(["-c", script, bin])
        .arg(tmp.path())
        .output()?;
    assert!(
        out.status.success(),
        "PTY test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}
