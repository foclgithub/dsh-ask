//! Clipboard text writer for the native display layer.
//!
//! Tries the platform's native clipboard utility (`pbcopy` on macOS,
//! `wl-copy`/`xclip`/`xsel` on Linux) without invoking a shell, and falls back
//! to the terminal OSC 52 escape sequence when no utility is available.

use std::io::{self, Write};
use std::process::{Command, Stdio};

/// Encode arbitrary bytes as standard unpadded/padded Base64 (RFC 4648).
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    if bytes.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Build an OSC 52 escape sequence for writing UTF-8 `text` to the clipboard.
pub fn osc52_sequence(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()))
}

fn try_command(cmd: &str, args: &[&str], text: &str) -> Result<(), String> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("{cmd}: {err}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|err| format!("{cmd} write: {err}"))?;
    }

    let status = child.wait().map_err(|err| format!("{cmd} wait: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{cmd} exited with {status}"))
    }
}

/// Write `text` to the system clipboard, falling back to OSC 52 on stdout.
pub fn copy_text(text: &str) -> Result<&'static str, String> {
    if text.is_empty() {
        return Err("nothing to copy".to_string());
    }

    if cfg!(target_os = "macos") {
        if try_command("pbcopy", &[], text).is_ok() {
            return Ok("pbcopy");
        }
    } else if cfg!(target_os = "linux") {
        for (cmd, args) in [
            ("wl-copy", &[][..]),
            ("xclip", &["-selection", "clipboard"][..]),
            ("xsel", &["--clipboard", "--input"][..]),
        ] {
            if try_command(cmd, args, text).is_ok() {
                return Ok(cmd);
            }
        }
    }

    let seq = osc52_sequence(text);
    let mut stdout = io::stdout();
    stdout
        .write_all(seq.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|err| format!("osc52 write failed: {err}"))?;
    Ok("osc52")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn base64_and_osc52_handle_utf8_cjk_and_emoji() {
        let sample = "你好 dsh-ask 😀";
        let expected_b64 = "5L2g5aW9IGRzaC1hc2sg8J+YgA==";
        assert_eq!(base64_encode(sample.as_bytes()), expected_b64);
        assert_eq!(osc52_sequence(sample), format!("\x1b]52;c;{expected_b64}\x07"));
    }
}
