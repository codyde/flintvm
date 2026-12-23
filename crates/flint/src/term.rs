//! Raw terminal handling for `flintvm shell`, `run` and `exec -t`.
//!
//! The upgraded stream is asymmetric: stdin/resize/close from the client are
//! length-prefixed frames, terminal output from the daemon is raw bytes.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use flint_client::ShellSession;

use crate::ui::Ui;

const TAG_STDIN: u8 = 0;
const TAG_RESIZE: u8 = 1;
const TAG_CLOSE: u8 = 2;

static WINCH: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: libc::c_int) {
    WINCH.store(true, Ordering::Relaxed);
}

/// Raw mode on stdin, restored on drop. No-op when stdin is not a terminal.
pub struct RawMode {
    original: Option<libc::termios>,
}

impl RawMode {
    pub fn enable() -> Self {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            return Self { original: None };
        }
        unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut term) != 0 {
                return Self { original: None };
            }
            let original = term;
            libc::cfmakeraw(&mut term);
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &term);
            libc::signal(libc::SIGWINCH, on_winch as *const () as libc::sighandler_t);
            Self {
                original: Some(original),
            }
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some(term) = self.original {
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &term);
                libc::signal(libc::SIGWINCH, libc::SIG_DFL);
            }
        }
    }
}

/// Terminal size as (rows, cols), defaulting to 24x80.
pub fn size() -> (u16, u16) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_row > 0 {
            (ws.ws_row, ws.ws_col)
        } else {
            (24, 80)
        }
    }
}

/// Columns of the terminal on stderr, defaulting to 80.
pub fn stderr_cols() -> usize {
    // SAFETY: an all-zero winsize is valid, and the ioctl only writes to it.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            usize::from(ws.ws_col)
        } else {
            80
        }
    }
}

fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(tag);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Bridge the local terminal to a shell session. Ctrl-] detaches; window resizes
/// are forwarded to the guest PTY.
pub fn attach(session: ShellSession, ui: &Ui) -> Result<(), crate::error::CliError> {
    let _raw = RawMode::enable();
    let mut out = std::io::stdout();
    let mut writer = session
        .try_clone()
        .map_err(|e| crate::error::CliError::new(format!("terminal: {e}")))?;
    let control = session
        .try_clone()
        .map_err(|e| crate::error::CliError::new(format!("terminal: {e}")))?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_writer = Arc::clone(&stop);
    WINCH.store(false, Ordering::Relaxed);

    let stdin_thread = std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 4096];
        loop {
            if stop_writer.load(Ordering::Relaxed) {
                return true;
            }
            if WINCH.swap(false, Ordering::Relaxed) {
                let (rows, cols) = size();
                let mut payload = [0u8; 4];
                payload[..2].copy_from_slice(&rows.to_be_bytes());
                payload[2..].copy_from_slice(&cols.to_be_bytes());
                if writer.write_all(&frame(TAG_RESIZE, &payload)).is_err() {
                    return true;
                }
                let _ = writer.flush();
            }
            // Poll so a resize or detach is seen while stdin is idle.
            let mut pfd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
            if rc < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return true;
            }
            if rc == 0 {
                continue;
            }
            match stdin.read(&mut buf) {
                Ok(0) => {
                    let _ = writer.write_all(&frame(TAG_CLOSE, &[]));
                    let _ = writer.flush();
                    return true;
                }
                Ok(n) => {
                    if let Some(pos) = buf[..n].iter().position(|b| *b == 0x1d) {
                        if pos > 0 {
                            let _ = writer.write_all(&frame(TAG_STDIN, &buf[..pos]));
                        }
                        let _ = writer.write_all(&frame(TAG_CLOSE, &[]));
                        let _ = writer.flush();
                        return false;
                    }
                    if writer.write_all(&frame(TAG_STDIN, &buf[..n])).is_err() {
                        return true;
                    }
                    let _ = writer.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return true,
            }
        }
    });

    let mut reader = session;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let _ = out.write_all(&buf[..n]);
                let _ = out.flush();
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    stop.store(true, Ordering::Relaxed);
    control.shutdown();
    let clean = stdin_thread.join().unwrap_or(true);
    if !clean {
        ui.status(&ui.dim("detached (VM keeps running)"));
    }
    Ok(())
}
