//! Progress lines on stderr: one line updated in place on a terminal, else a line at every 10% once a step has
//! taken a second.

use std::io::{IsTerminal, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub enum Unit {
    Count,
    Bytes,
}

pub struct Progress {
    label: String,
    total: u64,
    unit: Unit,
    done: AtomicU64,
    start: Instant,
    tty: bool,
    /// last time (tty) or 10% step (otherwise) printed
    printed: Mutex<(Instant, u64)>,
}

impl Progress {
    pub fn new(label: impl Into<String>, total: u64, unit: Unit) -> Progress {
        let now = Instant::now();
        let p = Progress {
            label: label.into(),
            total,
            unit,
            done: AtomicU64::new(0),
            start: now,
            tty: std::io::stderr().is_terminal(),
            printed: Mutex::new((now, 0)),
        };
        if p.tty {
            p.print(0);
        }
        p
    }

    pub fn add(&self, n: u64) {
        let done = self.done.fetch_add(n, Ordering::Relaxed) + n;
        let Ok(mut last) = self.printed.try_lock() else { return };
        if self.tty {
            if last.0.elapsed() >= Duration::from_millis(250) {
                *last = (Instant::now(), 0);
                self.print(done);
            }
        } else if self.start.elapsed() >= Duration::from_secs(1) {
            let step = (done * 10).checked_div(self.total).unwrap_or(10).min(10);
            if step > last.1 && step < 10 {
                last.1 = step;
                self.print(done);
            }
        }
    }

    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    /// Clears the terminal line; the caller logs the result.
    pub fn finish(&self) {
        if self.tty {
            eprint!("\r\x1b[2K");
            let _ = std::io::stderr().flush();
        }
    }

    fn print(&self, done: u64) {
        let fmt = |v: u64| match self.unit {
            Unit::Count => v.to_string(),
            Unit::Bytes => format!("{:.1} MB", v as f64 / 1e6),
        };
        let secs = self.start.elapsed().as_secs_f64();
        let mut line = format!("{}: {} of {}", self.label, fmt(done), fmt(self.total));
        if self.total > 0 {
            line.push_str(&format!(" ({:.0}%)", 100.0 * done as f64 / self.total as f64));
        }
        if let Unit::Bytes = self.unit {
            if secs > 1.0 {
                line.push_str(&format!(", {:.1} MB/s", done as f64 / 1e6 / secs));
            }
        }
        if done > 0 && done < self.total && secs > 3.0 {
            line.push_str(&format!(", {:.0}s left", secs * (self.total - done) as f64 / done as f64));
        }
        if self.tty {
            eprint!("\r\x1b[2K{line}");
            let _ = std::io::stderr().flush();
        } else {
            eprintln!("  {line}");
        }
    }
}
