//! Dual-channel terminal clipboard delivery (`pbcopy` / `wl-copy` / `xclip` / `xsel` / `clip.exe` + `OSC 52`).
//!
//! Aligned with `latte-lens`: mouse capture stays enabled permanently so tabs,
//! sidebars, dividers, and wheel scrolling work out of the box, while mouse
//! drag-selection inside transcript or reader panes copies directly to both the
//! native OS clipboard and terminal `OSC 52`.

use std::{
    io::{self, Write},
    process::{Command, Stdio},
};

const BASE64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Delivery mode for [`copy_text`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardMode {
    Auto,
    Native,
    Osc52,
}

/// Outcome of a clipboard write operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardDelivery {
    NativeConfirmed,
    TerminalSequenceSent,
}

/// Copies `text` to the system clipboard and/or terminal `OSC 52` sequence
/// according to `LATTE_CLIPBOARD` (`auto` default, `native`, or `osc52`).
pub fn copy_text(text: &str) -> io::Result<ClipboardDelivery> {
    let mode = parse_clipboard_mode(std::env::var_os("LATTE_CLIPBOARD").as_deref());
    let mut stdout = io::stdout().lock();
    copy_text_with_writer_and_native(text, mode, &mut stdout, copy_with_native_command)
}

#[must_use]
fn parse_clipboard_mode(raw: Option<&std::ffi::OsStr>) -> ClipboardMode {
    match raw {
        Some(v) if v.eq_ignore_ascii_case("native") => ClipboardMode::Native,
        Some(v) if v.eq_ignore_ascii_case("osc52") => ClipboardMode::Osc52,
        _ => ClipboardMode::Auto,
    }
}

fn copy_text_with_writer_and_native(
    text: &str,
    mode: ClipboardMode,
    writer: &mut impl Write,
    native_copy: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<ClipboardDelivery> {
    match mode {
        ClipboardMode::Native => native_copy(text).map(|()| ClipboardDelivery::NativeConfirmed),
        ClipboardMode::Osc52 => {
            write_osc52(text, writer).map(|()| ClipboardDelivery::TerminalSequenceSent)
        }
        ClipboardMode::Auto => {
            let native_res = native_copy(text);
            let osc_res = write_osc52(text, writer);
            match (native_res, osc_res) {
                (Ok(()), _) => Ok(ClipboardDelivery::NativeConfirmed),
                (Err(_), Ok(())) => Ok(ClipboardDelivery::TerminalSequenceSent),
                (Err(err), Err(_)) => Err(err),
            }
        }
    }
}

/// Formats an RFC-4648 base64 `OSC 52` clipboard escape sequence (`\x1b]52;c;<b64>\x07`).
#[must_use]
pub fn osc52_sequence(text: &str) -> String {
    let encoded = base64_encode(text.as_bytes());
    format!("\x1b]52;c;{encoded}\x07")
}

fn write_osc52(text: &str, writer: &mut impl Write) -> io::Result<()> {
    writer.write_all(osc52_sequence(text).as_bytes())?;
    writer.flush()
}

#[must_use]
fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(char::from(BASE64_TABLE[((triple >> 18) & 0x3F) as usize]));
        out.push(char::from(BASE64_TABLE[((triple >> 12) & 0x3F) as usize]));
        if chunk.len() >= 2 {
            out.push(char::from(BASE64_TABLE[((triple >> 6) & 0x3F) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() == 3 {
            out.push(char::from(BASE64_TABLE[(triple & 0x3F) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

fn run_copy_command(program: &str, args: &[&str], text: &str) -> io::Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{program} exited with status {status}"
        )))
    }
}

#[cfg(target_os = "macos")]
fn copy_with_native_command(text: &str) -> io::Result<()> {
    run_copy_command("pbcopy", &[], text)
}

#[cfg(target_os = "windows")]
fn copy_with_native_command(text: &str) -> io::Result<()> {
    run_copy_command("clip.exe", &[], text)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn copy_with_native_command(text: &str) -> io::Result<()> {
    let candidates: [(&str, &[&str]); 3] = [
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    let mut last_err = None;
    for (prog, args) in candidates {
        match run_copy_command(prog, args, text) {
            Ok(()) => return Ok(()),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("no clipboard command available")))
}

#[cfg(not(any(unix, target_os = "windows")))]
fn copy_with_native_command(_text: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no native clipboard command available",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingWriter;
    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("write failed"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("flush failed"))
        }
    }

    #[test]
    fn osc52_and_dual_delivery_handle_unicode_padding_and_fallbacks() {
        use std::ffi::OsStr;
        assert_eq!(parse_clipboard_mode(None), ClipboardMode::Auto);
        assert_eq!(
            parse_clipboard_mode(Some(OsStr::new("auto"))),
            ClipboardMode::Auto
        );
        assert_eq!(
            parse_clipboard_mode(Some(OsStr::new("NATIVE"))),
            ClipboardMode::Native
        );
        assert_eq!(
            parse_clipboard_mode(Some(OsStr::new("Osc52"))),
            ClipboardMode::Osc52
        );
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(
            osc52_sequence("Latte 拿铁"),
            "\x1b]52;c;TGF0dGUg5ou/6ZOB\x07"
        );

        let mut out = Vec::new();
        let mut captured = None;
        let res =
            copy_text_with_writer_and_native("Latte 拿铁", ClipboardMode::Auto, &mut out, |txt| {
                captured = Some(txt.to_owned());
                Ok(())
            })
            .unwrap();
        assert_eq!(res, ClipboardDelivery::NativeConfirmed);
        assert_eq!(captured.as_deref(), Some("Latte 拿铁"));
        assert_eq!(out, b"\x1b]52;c;TGF0dGUg5ou/6ZOB\x07");

        out.clear();
        let fb =
            copy_text_with_writer_and_native("fallback", ClipboardMode::Auto, &mut out, |_| {
                Err(io::Error::other("no native"))
            })
            .unwrap();
        assert_eq!(fb, ClipboardDelivery::TerminalSequenceSent);
        assert_eq!(out, b"\x1b]52;c;ZmFsbGJhY2s=\x07");

        out.clear();
        let nat =
            copy_text_with_writer_and_native("native", ClipboardMode::Native, &mut out, |_| Ok(()))
                .unwrap();
        assert_eq!(nat, ClipboardDelivery::NativeConfirmed);
        assert!(out.is_empty());

        let osc = copy_text_with_writer_and_native("osc", ClipboardMode::Osc52, &mut out, |_| {
            panic!("native must not run in Osc52 mode")
        })
        .unwrap();
        assert_eq!(osc, ClipboardDelivery::TerminalSequenceSent);
        assert!(!out.is_empty());

        let both_fail =
            copy_text_with_writer_and_native("x", ClipboardMode::Auto, &mut FailingWriter, |_| {
                Err(io::Error::other("native err"))
            });
        assert!(both_fail.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn command_runner_pipes_stdin_and_reports_nonzero_exit() {
        run_copy_command("cat", &[], "hello clipboard").unwrap();
        assert!(run_copy_command("false", &[], "ignored").is_err());
    }
}
