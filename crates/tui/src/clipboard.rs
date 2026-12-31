use std::ffi::OsStr;
use std::io::{self, IsTerminal as _};

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Error returned when emitting an OSC 52 observation reference clipboard sequence fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyRefError {
    /// Payload did not match the strict `obs-<1..=32 hex>` format.
    InvalidPayload,
    /// Output stream is not an interactive terminal or `TERM=dumb` disables OSC 52.
    NotATty,
    /// Writing or flushing the escape sequence to the output stream failed.
    WriteFailed,
}

/// Returns `true` iff `value` is a strictly valid `obs-` reference followed by `1..=32` ASCII hex
/// characters.
#[must_use]
pub fn is_valid_observation_ref(value: &str) -> bool {
    value.strip_prefix("obs-").is_some_and(|hex| {
        !hex.is_empty() && hex.len() <= 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for &[b0, b1, b2] in chunks {
        out.push(char::from(BASE64_ALPHABET[usize::from(b0 >> 2)]));
        out.push(char::from(
            BASE64_ALPHABET[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
        ));
        out.push(char::from(
            BASE64_ALPHABET[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))],
        ));
        out.push(char::from(BASE64_ALPHABET[usize::from(b2 & 0x3f)]));
    }
    match rem {
        [b0] => {
            out.push(char::from(BASE64_ALPHABET[usize::from(*b0 >> 2)]));
            out.push(char::from(BASE64_ALPHABET[usize::from((*b0 & 0x03) << 4)]));
            out.push_str("==");
        }
        [b0, b1] => {
            out.push(char::from(BASE64_ALPHABET[usize::from(*b0 >> 2)]));
            out.push(char::from(
                BASE64_ALPHABET[usize::from(((*b0 & 0x03) << 4) | (*b1 >> 4))],
            ));
            out.push(char::from(BASE64_ALPHABET[usize::from((*b1 & 0x0f) << 2)]));
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Formats an OSC 52 clipboard write sequence (`\x1b]52;c;<base64>\x07`) iff `obs_ref` is valid.
#[must_use]
pub fn format_osc52_sequence(obs_ref: &str) -> Option<String> {
    if !is_valid_observation_ref(obs_ref) {
        return None;
    }
    let b64 = encode_base64(obs_ref.as_bytes());
    Some(format!("\x1b]52;c;{b64}\x07"))
}

/// Returns `true` when the target stream is a TTY and `TERM` is not `"dumb"`.
#[must_use]
pub fn is_osc52_capable(is_tty: bool, term: Option<&OsStr>) -> bool {
    is_tty && term != Some(OsStr::new("dumb"))
}

/// Validates `obs_ref`, verifies OSC 52 capability, and writes the OSC 52 sequence to `writer`.
///
/// # Errors
///
/// Returns [`CopyRefError::InvalidPayload`] if `obs_ref` fails strict validation,
/// [`CopyRefError::NotATty`] if the output stream is not an OSC 52-capable TTY (writing zero
/// bytes), or [`CopyRefError::WriteFailed`] if writing or flushing fails.
pub fn write_osc52_to<W: io::Write>(
    writer: &mut W,
    is_tty: bool,
    term: Option<&OsStr>,
    obs_ref: &str,
) -> Result<(), CopyRefError> {
    let seq = format_osc52_sequence(obs_ref).ok_or(CopyRefError::InvalidPayload)?;
    if !is_osc52_capable(is_tty, term) {
        return Err(CopyRefError::NotATty);
    }
    writer
        .write_all(seq.as_bytes())
        .and_then(|()| writer.flush())
        .map_err(|_| CopyRefError::WriteFailed)
}

/// Writes an OSC 52 clipboard sequence for `obs_ref` to standard output when attached to a
/// capable terminal.
///
/// # Errors
///
/// Returns [`CopyRefError`] when `obs_ref` is invalid, stdout is not an OSC 52-capable terminal,
/// or writing/flushing stdout fails.
pub fn write_osc52_stdout(obs_ref: &str) -> Result<(), CopyRefError> {
    let stdout = io::stdout();
    let is_tty = stdout.is_terminal();
    let term = std::env::var_os("TERM");
    let mut handle = stdout.lock();
    write_osc52_to(&mut handle, is_tty, term.as_deref(), obs_ref)
}

#[cfg(test)]
mod tests {
    use super::{
        CopyRefError, encode_base64, format_osc52_sequence, is_osc52_capable,
        is_valid_observation_ref, write_osc52_to,
    };
    use std::ffi::OsStr;
    use std::io;

    #[test]
    fn base64_matches_rfc4648_vectors_and_observation_ref() {
        let vectors = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
            ("obs-e891bc6acf74", "b2JzLWU4OTFiYzZhY2Y3NA=="),
        ];
        for (plain, expected) in vectors {
            assert_eq!(encode_base64(plain.as_bytes()), expected, "input={plain:?}");
        }
        assert_eq!(
            format_osc52_sequence("obs-e891bc6acf74").as_deref(),
            Some("\x1b]52;c;b2JzLWU4OTFiYzZhY2Y3NA==\x07")
        );
    }

    #[test]
    fn observation_ref_validation_accepts_only_strict_hex_ids() {
        assert!(is_valid_observation_ref("obs-0"));
        assert!(is_valid_observation_ref("obs-e891bc6acf74"));
        assert!(is_valid_observation_ref(
            "obs-0123456789abcdefABCDEF01234567"
        ));
        assert!(is_valid_observation_ref(
            "obs-0123456789abcdef0123456789abcdef"
        ));

        let invalid = [
            "",
            "obs-",
            "e891bc6acf74",
            "OBS-e891bc6acf74",
            "obs-0123456789abcdef0123456789abcdef0",
            "obs-abcd ",
            " obs-abcd",
            "obs-ab cd",
            "obs-ab\x1bcd",
            "obs-ab\x07cd",
            "obs-ab;cd",
            "obs-ab\ncd",
            "obs-ab\rcd",
            "obs-ab\0cd",
            "obs-ghij",
            "obs-é123",
        ];
        for bad in invalid {
            assert!(!is_valid_observation_ref(bad), "expected reject: {bad:?}");
            assert_eq!(
                format_osc52_sequence(bad),
                None,
                "expected None for {bad:?}"
            );
        }
    }

    #[test]
    fn write_osc52_to_respects_tty_term_and_validation() {
        assert!(is_osc52_capable(true, Some(OsStr::new("xterm-256color"))));
        assert!(is_osc52_capable(true, None));
        assert!(!is_osc52_capable(false, Some(OsStr::new("xterm-256color"))));
        assert!(!is_osc52_capable(true, Some(OsStr::new("dumb"))));

        let mut buf = Vec::new();
        assert_eq!(
            write_osc52_to(
                &mut buf,
                true,
                Some(OsStr::new("xterm-256color")),
                "obs-e891bc6acf74"
            ),
            Ok(())
        );
        assert_eq!(buf, b"\x1b]52;c;b2JzLWU4OTFiYzZhY2Y3NA==\x07");

        let mut non_tty = Vec::new();
        assert_eq!(
            write_osc52_to(
                &mut non_tty,
                false,
                Some(OsStr::new("xterm-256color")),
                "obs-e891bc6acf74"
            ),
            Err(CopyRefError::NotATty)
        );
        assert_eq!(non_tty, b"");

        let mut dumb = Vec::new();
        assert_eq!(
            write_osc52_to(
                &mut dumb,
                true,
                Some(OsStr::new("dumb")),
                "obs-e891bc6acf74"
            ),
            Err(CopyRefError::NotATty)
        );
        assert_eq!(dumb, b"");

        let mut bad = Vec::new();
        assert_eq!(
            write_osc52_to(&mut bad, false, None, "obs-bad;payload\x07"),
            Err(CopyRefError::InvalidPayload)
        );
        assert_eq!(bad, b"");
    }

    #[test]
    fn write_osc52_to_maps_write_and_flush_failures() {
        struct FailWriter {
            fail_on_flush: bool,
        }
        impl io::Write for FailWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.fail_on_flush {
                    Ok(buf.len())
                } else {
                    Err(io::Error::from(io::ErrorKind::BrokenPipe))
                }
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
        }

        let mut fail_write = FailWriter {
            fail_on_flush: false,
        };
        assert_eq!(
            write_osc52_to(
                &mut fail_write,
                true,
                Some(OsStr::new("xterm-256color")),
                "obs-e891bc6acf74"
            ),
            Err(CopyRefError::WriteFailed)
        );

        let mut fail_flush = FailWriter {
            fail_on_flush: true,
        };
        assert_eq!(
            write_osc52_to(
                &mut fail_flush,
                true,
                Some(OsStr::new("xterm-256color")),
                "obs-e891bc6acf74"
            ),
            Err(CopyRefError::WriteFailed)
        );
    }
}
