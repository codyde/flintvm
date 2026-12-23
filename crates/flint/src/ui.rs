//! Terminal output: colour (TTY + NO_COLOR aware), aligned tables, spinners.

use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use flint_api::VmState;

#[derive(Clone, Copy, Debug)]
pub struct Ui {
    pub color: bool,
    pub quiet: bool,
}

impl Ui {
    pub fn new(no_color: bool, quiet: bool) -> Self {
        let tty = std::io::stdout().is_terminal();
        let env_color = std::env::var_os("NO_COLOR").is_none()
            && std::env::var("TERM").map(|t| t != "dumb").unwrap_or(true);
        Self {
            color: tty && env_color && !no_color,
            quiet,
        }
    }

    pub fn painter(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    pub fn bold(&self, s: &str) -> String {
        self.painter("1", s)
    }
    pub fn dim(&self, s: &str) -> String {
        self.painter("2", s)
    }
    pub fn green(&self, s: &str) -> String {
        self.painter("32", s)
    }
    pub fn red(&self, s: &str) -> String {
        self.painter("31", s)
    }
    pub fn yellow(&self, s: &str) -> String {
        self.painter("33", s)
    }
    pub fn cyan(&self, s: &str) -> String {
        self.painter("36", s)
    }
    pub fn magenta(&self, s: &str) -> String {
        self.painter("35", s)
    }

    pub fn state(&self, state: VmState) -> String {
        match state {
            VmState::Running => self.green("running"),
            VmState::Starting | VmState::Creating => self.yellow(state.as_str()),
            VmState::Paused => self.yellow("paused"),
            VmState::Stopped => self.dim("stopped"),
            VmState::Error => self.red("error"),
        }
    }

    /// VM state label including the pause reason (`paused (idle)`).
    pub fn vm_state(&self, state: VmState, paused_reason: Option<&str>) -> String {
        if state == VmState::Paused && paused_reason == Some("idle") {
            return self.yellow("paused (idle)");
        }
        self.state(state)
    }

    /// One-line status on stderr (suppressed by --quiet).
    pub fn status(&self, msg: &str) {
        if !self.quiet {
            eprintln!("{msg}");
        }
    }

    pub fn ok(&self, msg: &str) {
        self.status(&format!("{} {msg}", self.green("✓")));
    }

    pub fn warn(&self, msg: &str) {
        self.status(&format!("{} {msg}", self.yellow("!")));
    }

    pub fn blank_line(&self) {
        if !self.quiet {
            eprintln!();
        }
    }

    /// A human confirmation on stdout (suppressed by --quiet).
    pub fn say(&self, msg: &str) {
        if !self.quiet {
            println!("{msg}");
        }
    }
}

/// Strip ANSI escapes so table widths are computed on visible text.
pub fn visible_len(s: &str) -> usize {
    let mut out = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out += 1;
    }
    out
}

pub fn pad(s: &str, width: usize, right: bool) -> String {
    let len = visible_len(s);
    let pad = width.saturating_sub(len);
    if right {
        format!("{}{}", " ".repeat(pad), s)
    } else {
        format!("{}{}", s, " ".repeat(pad))
    }
}

pub struct Table {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
    right: Vec<usize>,
}

impl Table {
    pub fn new(headers: &[&str]) -> Self {
        Self {
            headers: headers.iter().map(|h| h.to_string()).collect(),
            rows: Vec::new(),
            right: Vec::new(),
        }
    }

    pub fn right_align(mut self, columns: &[usize]) -> Self {
        self.right = columns.to_vec();
        self
    }

    pub fn row(&mut self, cells: Vec<String>) {
        self.rows.push(cells);
    }

    pub fn render(&self) -> String {
        let cols = self.headers.len();
        let mut widths: Vec<usize> = self.headers.iter().map(|h| visible_len(h)).collect();
        for row in &self.rows {
            for (i, cell) in row.iter().take(cols).enumerate() {
                widths[i] = widths[i].max(visible_len(cell));
            }
        }
        let mut out = String::new();
        // Headers stay left-aligned; numeric cells line up under them.
        let header = self
            .headers
            .iter()
            .enumerate()
            .map(|(i, h)| pad(h, widths[i], false))
            .collect::<Vec<_>>()
            .join("  ");
        out.push_str(header.trim_end());
        out.push('\n');
        for row in &self.rows {
            let line = row
                .iter()
                .enumerate()
                .map(|(i, c)| pad(c, widths[i], self.right.contains(&i)))
                .collect::<Vec<_>>()
                .join("  ");
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }
}

// ---------------------------------------------------------------------------
// spinner: only after 300 ms, only on a TTY
// ---------------------------------------------------------------------------

pub struct Spinner {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    tty: bool,
}

pub const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

impl Spinner {
    pub fn start(msg: &str, ui: &Ui) -> Self {
        let tty = std::io::stderr().is_terminal() && !ui.quiet;
        let stop = Arc::new(AtomicBool::new(false));
        if !tty {
            return Self {
                stop,
                join: None,
                tty,
            };
        }
        let stop_flag = Arc::clone(&stop);
        let msg = msg.to_string();
        let join = std::thread::spawn(move || {
            // Don't flash a spinner for fast operations.
            std::thread::sleep(Duration::from_millis(300));
            let mut i = 0;
            while !stop_flag.load(Ordering::Relaxed) {
                eprint!("\r\x1b[2K{} {}", FRAMES[i % FRAMES.len()], msg);
                let _ = std::io::stderr().flush();
                i += 1;
                std::thread::sleep(Duration::from_millis(80));
            }
        });
        Self {
            stop,
            join: Some(join),
            tty,
        }
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        if self.tty {
            eprint!("\r\x1b[2K");
            let _ = std::io::stderr().flush();
        }
    }

    pub fn stop(mut self) {
        self.halt();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_aligns_ignoring_colour() {
        let ui = Ui {
            color: true,
            quiet: false,
        };
        let mut t = Table::new(&["NAME", "STATE", "MEM"]).right_align(&[2]);
        t.row(vec![
            ui.green("brave-otter"),
            "running".into(),
            "512 MiB".into(),
        ]);
        t.row(vec!["owl".into(), "paused".into(), "1.5 GiB".into()]);
        let out = t.render();
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[0].starts_with("NAME"));
        // MEM column is right aligned: both lines end at the same column.
        let w = |s: &str| visible_len(s);
        assert_eq!(w(lines[1]), w(lines[2]));
    }

    #[test]
    fn idle_pause_reason_is_rendered() {
        let ui = Ui {
            color: false,
            quiet: false,
        };
        assert_eq!(ui.vm_state(VmState::Paused, Some("idle")), "paused (idle)");
        assert_eq!(ui.vm_state(VmState::Paused, None), "paused");
        assert_eq!(ui.vm_state(VmState::Running, None), "running");
    }
}
