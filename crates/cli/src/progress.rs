//! A one-line spinner on stderr while a slow command works: what it is doing
//! (the engine's current step) and for how long. Only on a terminal; it
//! appears after a moment, so fast runs never flicker, and the line is
//! erased before the command prints its results.

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use agent_gc_core::progress;

pub const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
/// Nothing is drawn for runs shorter than this.
const DELAY: Duration = Duration::from_millis(300);
const TICK: Duration = Duration::from_millis(100);

/// The line for one frame, cut to `width` columns.
pub fn frame(
    tick: usize,
    label: &str,
    step: Option<&str>,
    elapsed: Duration,
    width: usize,
) -> String {
    let mut text = format!("{} {label}", FRAMES[tick % FRAMES.len()]);
    if let Some(s) = step {
        text.push_str(" · ");
        text.push_str(s);
    }
    let secs = format!(" · {:.1}s", elapsed.as_secs_f32());
    let room = width.saturating_sub(secs.chars().count() + 1);
    if text.chars().count() > room {
        text = text
            .chars()
            .take(room.saturating_sub(1))
            .collect::<String>()
            + "…";
    }
    text + &secs
}

/// Runs `f`, showing `label` and the current step on stderr meanwhile.
pub fn while_running<T>(label: &str, f: impl FnOnce() -> T) -> T {
    if !std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        return f();
    }
    progress::clear();
    let done = AtomicBool::new(false);
    let out = std::thread::scope(|scope| {
        let spinner = scope.spawn(|| {
            let start = Instant::now();
            let mut drawn = false;
            let mut tick = 0;
            while !done.load(Ordering::Relaxed) {
                std::thread::sleep(TICK);
                if start.elapsed() < DELAY || done.load(Ordering::Relaxed) {
                    continue;
                }
                // A terminal that does not know its size says 0: assume 80.
                let width = ratatui::crossterm::terminal::size()
                    .ok()
                    .map(|(w, _)| usize::from(w))
                    .filter(|&w| w > 0)
                    .unwrap_or(80);
                let line = frame(
                    tick,
                    label,
                    progress::current().as_deref(),
                    start.elapsed(),
                    width,
                );
                let mut err = std::io::stderr().lock();
                let _ = write!(err, "\r\x1b[2K{line}");
                let _ = err.flush();
                drawn = true;
                tick += 1;
            }
            if drawn {
                let mut err = std::io::stderr().lock();
                let _ = write!(err, "\r\x1b[2K");
                let _ = err.flush();
            }
        });
        let out = f();
        done.store(true, Ordering::Relaxed);
        let _ = spinner.join();
        out
    });
    progress::clear();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_shows_step_and_time_within_the_width() {
        let l = frame(
            0,
            "scanning",
            Some("reading ~/.claude sessions"),
            Duration::from_millis(2300),
            80,
        );
        assert_eq!(l, "⠋ scanning · reading ~/.claude sessions · 2.3s");
        let l = frame(1, "scanning", None, Duration::from_secs(1), 80);
        assert_eq!(l, "⠙ scanning · 1.0s");
        let long = "x".repeat(200);
        let l = frame(0, "scanning", Some(&long), Duration::from_secs(3), 40);
        assert!(l.chars().count() <= 40, "{l}");
        assert!(l.ends_with("… · 3.0s"), "{l}");
    }

    #[test]
    fn off_a_terminal_it_only_runs() {
        // Tests run with stderr captured, not a terminal: just the result.
        assert_eq!(while_running("x", || 42), 42);
    }
}
