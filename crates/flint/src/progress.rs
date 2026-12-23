//! One live line at the bottom of the terminal (stderr): a spinner, or a
//! progress bar with rate and time left. Permanent lines are printed above
//! it. Only for terminals: callers print plain lines everywhere else.

use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use flintvm_plugin::render::size;

use crate::ui::{FRAMES, Ui};

const BAR: usize = 24;
const TICK: Duration = Duration::from_millis(100);

struct Line {
    label: String,
    bytes: Option<Bytes>,
}

struct Bytes {
    done: u64,
    total: Option<u64>,
    /// Where counting began (a resumed download doesn't start at 0).
    first: u64,
    since: Instant,
}

#[derive(Default)]
struct State {
    line: Option<Line>,
    painted: bool,
    stop: bool,
}

impl State {
    fn clear(&mut self) {
        if std::mem::take(&mut self.painted) {
            eprint!("\r\x1b[2K");
            let _ = std::io::stderr().flush();
        }
    }
}

/// The live line. Dropping it clears the line and stops the painter.
pub struct Live {
    state: Arc<Mutex<State>>,
    join: Option<JoinHandle<()>>,
}

fn lock(s: &Mutex<State>) -> MutexGuard<'_, State> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

impl Live {
    pub fn new(ui: Ui) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let join = std::thread::spawn(move || {
            for frame in 0.. {
                let mut s = lock(&shared);
                if s.stop {
                    return;
                }
                if let Some(l) = &s.line {
                    let text = render(l, frame, crate::term::stderr_cols(), &ui, Instant::now());
                    eprint!("\r\x1b[2K{text}");
                    let _ = std::io::stderr().flush();
                    s.painted = true;
                }
                drop(s);
                std::thread::park_timeout(TICK);
            }
        });
        Self {
            state,
            join: Some(join),
        }
    }

    /// Show a spinner with `label`.
    pub fn spin(&self, label: impl Into<String>) {
        lock(&self.state).line = Some(Line {
            label: label.into(),
            bytes: None,
        });
    }

    /// Show `label` with a byte count; the same label keeps its rate.
    pub fn bytes(&self, label: &str, done: u64, total: Option<u64>) {
        let mut s = lock(&self.state);
        if let Some(Line {
            label: l,
            bytes: Some(b),
        }) = &mut s.line
            && l == label
            && done >= b.first
        {
            b.done = done;
            return;
        }
        s.line = Some(Line {
            label: label.into(),
            bytes: Some(Bytes {
                done,
                total,
                first: done,
                since: Instant::now(),
            }),
        });
    }

    /// Remove the live line.
    pub fn clear(&self) {
        let mut s = lock(&self.state);
        s.line = None;
        s.clear();
    }

    /// Print a permanent line above the live one.
    pub fn print(&self, text: &str) {
        let mut s = lock(&self.state);
        s.clear();
        eprintln!("{text}");
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        {
            let mut s = lock(&self.state);
            s.line = None;
            s.stop = true;
            s.clear();
        }
        if let Some(j) = self.join.take() {
            j.thread().unpark();
            let _ = j.join();
        }
    }
}

/// `45s`, `3m 20s`.
fn short_time(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

/// The line in at most `cols - 1` columns: a line that wrapped couldn't be
/// redrawn in place. Details go first when it doesn't fit.
fn render(l: &Line, frame: usize, cols: usize, ui: &Ui, now: Instant) -> String {
    let max = cols.saturating_sub(1);
    let mut tail: Vec<String> = Vec::new();
    let mut bar = None;
    if let Some(b) = &l.bytes {
        tail.push(match b.total {
            Some(t) => format!("{} / {}", size(b.done), size(t)),
            None => size(b.done),
        });
        let secs = now.saturating_duration_since(b.since).as_secs_f64();
        let rate = (b.done - b.first) as f64 / secs.max(0.001);
        // Too early, a rate is noise.
        if secs >= 1.0 && rate >= 1.0 {
            tail.push(format!("{}/s", size(rate as u64)));
            if let Some(left) = b.total.and_then(|t| t.checked_sub(b.done)) {
                tail.push(format!(
                    "{} left",
                    short_time((left as f64 / rate).ceil() as u64)
                ));
            }
        }
        if let Some(t) = b.total.filter(|t| *t > 0) {
            bar = Some(((b.done as f64 / t as f64).min(1.0) * BAR as f64) as usize);
        }
    }
    loop {
        let details = tail.join(" · ");
        let mut len = 4 + l.label.chars().count();
        if bar.is_some() {
            len += 2 + BAR;
        }
        if !tail.is_empty() {
            len += 2 + details.chars().count();
        }
        if len <= max {
            let mut out = format!("  {} {}", ui.cyan(FRAMES[frame % FRAMES.len()]), l.label);
            if let Some(full) = bar {
                out.push_str("  ");
                out.push_str(&ui.cyan(&"━".repeat(full)));
                out.push_str(&ui.dim(&"─".repeat(BAR - full)));
            }
            if !tail.is_empty() {
                out.push_str("  ");
                out.push_str(&ui.dim(&details));
            }
            return out;
        }
        if tail.len() > 1 {
            tail.pop();
        } else if bar.is_some() {
            bar = None;
        } else if !tail.is_empty() {
            tail.clear();
        } else {
            return format!("  {} {}", FRAMES[frame % FRAMES.len()], l.label)
                .chars()
                .take(max)
                .collect();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::visible_len;

    const MIB: u64 = 1024 * 1024;

    fn ui(color: bool) -> Ui {
        Ui {
            color,
            quiet: false,
        }
    }

    fn download(first: u64) -> (Line, Instant) {
        let since = Instant::now();
        let line = Line {
            label: "runner (5/6)".into(),
            bytes: Some(Bytes {
                done: 500 * MIB,
                total: Some(1000 * MIB),
                first,
                since,
            }),
        };
        (line, since + Duration::from_secs(10))
    }

    #[test]
    fn a_download_shows_bar_rate_and_time_left() {
        let (l, now) = download(0);
        let s = render(&l, 0, 120, &ui(false), now);
        assert_eq!(
            s,
            format!(
                "  ⠋ runner (5/6)  {}{}  500.0 MiB / 1000.0 MiB · 50.0 MiB/s · 10s left",
                "━".repeat(12),
                "─".repeat(12)
            )
        );
        // Resumed at 400 MiB: only what was fetched now counts.
        let (l, now) = download(400 * MIB);
        let s = render(&l, 0, 120, &ui(false), now);
        assert!(s.contains("10.0 MiB/s · 50s left"), "{s}");
    }

    #[test]
    fn the_line_never_wraps() {
        for color in [false, true] {
            for cols in 1..120 {
                let (l, now) = download(0);
                let s = render(&l, 3, cols, &ui(color), now);
                assert!(visible_len(&s) < cols.max(1), "{cols}: {s:?}");
            }
        }
    }
}
