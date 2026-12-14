//! Raw terminal handling for `flint shell` / `flint exec -t`.

use std::io::{Read, Write};

use flint_client::ShellSession;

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
            Self { original: Some(original) }
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some(term) = self.original {
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &term);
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

/// Bridge the local terminal to a shell session: local stdin becomes guest
/// stdin, guest output goes straight to stdout. Ctrl-] (0x1d) detaches.
pub fn attach(session: ShellSession, ui: &crate::ui::Ui) -> Result<(), crate::error::CliError> {
    let _raw = RawMode::enable();
    let mut out = std::io::stdout();
    let writer = session
        .try_clone()
        .map_err(|e| crate::error::CliError::new(format!("terminal: {e}")))?;
    let control = session
        .try_clone()
        .map_err(|e| crate::error::CliError::new(format!("terminal: {e}")))?;

    let stdin_thread = std::thread::spawn(move || {
        let mut writer = writer;
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => return true,
                Ok(n) => {
                    // Detach key: Ctrl-] (docker-ish escape, but one byte).
                    if let Some(pos) = buf[..n].iter().position(|b| *b == 0x1d) {
                        let _ = writer.write_all(&buf[..pos]);
                        let _ = writer.flush();
                        return false;
                    }
                    if writer.write_all(&buf[..n]).is_err() {
                        return true;
                    }
                    let _ = writer.flush();
                }
                Err(_) => return true,
            }
        }
    });

    let mut session_reader = session;
    let mut buf = [0u8; 8192];
    loop {
        match session_reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let _ = out.write_all(&buf[..n]);
                let _ = out.flush();
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    // Unblock the stdin thread if the guest closed first.
    control.shutdown();
    let clean = stdin_thread.join().unwrap_or(true);
    if !clean {
        ui.status(&ui.dim("detached (VM keeps running)"));
    }
    Ok(())
}
