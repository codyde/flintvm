//! Bounded, rotated, redacted plugin logs (`logs/<service>.log`,
//! `logs/auth.log`, `logs/launcher.log`).
//!
//! Each log is at most [`MAX_LOG`] bytes before it rotates to `.log.1`,
//! `.log.1` to `.log.2`, … keeping [`KEEP`] old files, so one service never
//! holds more than `MAX_LOG × (KEEP + 1)` on disk. Lines longer than
//! [`MAX_LINE`] are cut (a program that never prints a newline can't grow a
//! buffer without bound), and every line is redacted before it is written.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub const MAX_LOG: u64 = 1024 * 1024;
pub const KEEP: usize = 3;
pub const MAX_LINE: usize = 16 * 1024;

/// `x.log` → `x.log.N`.
pub fn rotated(path: &Path, n: usize) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

/// Shift `x.log.{KEEP-1}` … `x.log` up by one; the oldest falls off.
pub fn rotate(path: &Path) {
    let _ = std::fs::remove_file(rotated(path, KEEP));
    for n in (1..KEEP).rev() {
        let _ = std::fs::rename(rotated(path, n), rotated(path, n + 1));
    }
    let _ = std::fs::rename(path, rotated(path, 1));
}

/// Rotate `path` if it has grown past [`MAX_LOG`] (for files another
/// process appends to, such as launchd's `StandardErrorPath`).
pub fn rotate_if_large(path: &Path) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_LOG) {
        rotate(path);
    }
}

/// An append-only log that rotates itself.
pub struct Log {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl Log {
    pub fn open(path: &Path) -> Self {
        if let Some(dir) = path.parent() {
            let _ = crate::fsx::private_dir(dir);
        }
        let mut l = Self {
            path: path.to_path_buf(),
            file: None,
        };
        l.reopen();
        l
    }

    fn reopen(&mut self) {
        use std::os::unix::fs::OpenOptionsExt;
        self.file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)
            .ok();
    }

    pub fn write(&mut self, line: &[u8]) {
        if self
            .file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .is_some_and(|m| m.len() + line.len() as u64 > MAX_LOG)
        {
            rotate(&self.path);
            self.reopen();
        }
        if let Some(f) = &mut self.file {
            let _ = f.write_all(line);
        }
    }
}

/// Read one line of at most [`MAX_LINE`] bytes. A longer line is cut: the
/// rest up to its newline is skipped and counted. `Ok(None)` at end of input.
pub fn read_line(r: &mut impl BufRead, line: &mut Vec<u8>) -> std::io::Result<Option<usize>> {
    line.clear();
    let mut dropped = 0usize;
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return Ok(if line.is_empty() && dropped == 0 {
                None
            } else {
                Some(dropped)
            });
        }
        let (chunk, done) = match buf.iter().position(|b| *b == b'\n') {
            Some(i) => (&buf[..=i], true),
            None => (buf, false),
        };
        let n = chunk.len();
        let room = MAX_LINE.saturating_sub(line.len());
        if room >= n {
            line.extend_from_slice(chunk);
        } else {
            line.extend_from_slice(&chunk[..room]);
            dropped += n - room;
        }
        r.consume(n);
        if done {
            return Ok(Some(dropped));
        }
    }
}

/// Redact one line for the log. A cut line loses its last `longest secret`
/// bytes too, so a secret straddling the cut can't leave a readable prefix.
pub fn clean_line(line: &[u8], dropped: usize, secrets: &[Vec<u8>]) -> Vec<u8> {
    let mut out = crate::launcher::redact(line, secrets);
    if dropped > 0 {
        let longest = secrets.iter().map(Vec::len).max().unwrap_or(0);
        let keep = out.len().saturating_sub(longest);
        out.truncate(keep);
        out.extend_from_slice(format!(" [… {} bytes cut]\n", dropped + longest).as_bytes());
    }
    out
}

/// Copy `r` into the log line by line, redacting with the current secrets.
pub fn pump(
    r: impl std::io::Read,
    log: &std::sync::Mutex<Log>,
    secrets: &std::sync::Mutex<Vec<Vec<u8>>>,
) {
    let mut r = std::io::BufReader::new(r);
    let mut line = Vec::new();
    while let Ok(Some(dropped)) = read_line(&mut r, &mut line) {
        let known = secrets.lock().map(|s| s.clone()).unwrap_or_default();
        let clean = clean_line(&line, dropped, &known);
        log.lock().unwrap().write(&clean);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_rotate_and_stay_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("svc.log");
        let mut log = Log::open(&path);
        let line = vec![b'x'; 1023];
        let mut line = line.clone();
        line.push(b'\n');
        // Enough for more rotations than are kept.
        for _ in 0..(MAX_LOG as usize / 1024) * (KEEP + 3) {
            log.write(&line);
        }
        assert!(std::fs::metadata(&path).unwrap().len() <= MAX_LOG);
        for n in 1..=KEEP {
            let len = std::fs::metadata(rotated(&path, n)).unwrap().len();
            assert!(len <= MAX_LOG && len > MAX_LOG / 2, "{n}: {len}");
        }
        assert!(!rotated(&path, KEEP + 1).exists(), "older files fall off");
        let total: u64 = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.metadata().unwrap().len())
            .sum();
        assert!(total <= MAX_LOG * (KEEP as u64 + 1));
    }

    #[test]
    fn long_lines_are_cut_without_leaking_a_secret_prefix() {
        let secret = b"tok_0123456789abcdef".to_vec();
        let mut input = vec![b'a'; MAX_LINE - 10];
        input.extend_from_slice(&secret); // straddles the cut
        input.extend_from_slice(&vec![b'b'; 5000]);
        input.extend_from_slice(b"\nnext tok_0123456789abcdef line\n");
        let mut r = std::io::Cursor::new(input);
        let mut line = Vec::new();
        let dropped = read_line(&mut r, &mut line).unwrap().unwrap();
        assert_eq!(line.len(), MAX_LINE);
        assert!(dropped > 0);
        let out = clean_line(&line, dropped, std::slice::from_ref(&secret));
        let text = String::from_utf8_lossy(&out);
        assert!(!text.contains("tok_"), "no partial secret survives the cut");
        assert!(text.ends_with("bytes cut]\n"));
        let dropped = read_line(&mut r, &mut line).unwrap().unwrap();
        assert_eq!(dropped, 0);
        assert_eq!(clean_line(&line, 0, &[secret]), b"next [redacted] line\n");
        assert_eq!(read_line(&mut r, &mut line).unwrap(), None);
    }

    #[test]
    fn a_line_without_a_newline_is_bounded() {
        let mut r = std::io::Cursor::new(vec![b'z'; MAX_LINE * 4]);
        let mut line = Vec::new();
        assert_eq!(read_line(&mut r, &mut line).unwrap(), Some(MAX_LINE * 3));
        assert_eq!(line.len(), MAX_LINE);
    }
}
