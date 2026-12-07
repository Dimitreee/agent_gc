//! What the user keeps on purpose among a watched session's processes:
//! never ended, reported as kept with the reason.
//!
//! The reasons are told from what the process table shows: the
//! `AGENT_GC_KEEP=1` variable (read with the marker, so only where the
//! environment can be read: on macOS not that of system binaries), a
//! terminal multiplexer the session started and what runs inside it, and
//! a GUI application and what runs below it. A multiplexer counts only when it is the session's
//! own (`ours`): Claude Code itself may run inside tmux or screen, and that
//! one is never a reason. More reasons are added as more arms of
//! `kept_reason`.

use std::collections::HashSet;

use super::boundary::{EnvRead, Seen};

pub const KEEP_VARIABLE_REASON: &str = "started with AGENT_GC_KEEP=1";
pub const MULTIPLEXER_REASON: &str = "a terminal multiplexer the session started";
pub const INSIDE_MULTIPLEXER_REASON: &str =
    "runs inside a terminal multiplexer the session started";
pub const GUI_REASON: &str = "a GUI application";
pub const PART_OF_GUI_REASON: &str = "part of a GUI application";

/// Why a process is the user's on purpose, if it is. `ours` tells whether
/// a process is the session's (for a multiplexer, the caller also counts
/// a `hidden_multiplexer`); `table` is the current process table, whose
/// parent links are followed.
pub fn kept_reason(p: &Seen, table: &[Seen], ours: &dyn Fn(&Seen) -> bool) -> Option<&'static str> {
    if p.keep {
        return Some(KEEP_VARIABLE_REASON);
    }
    if is_multiplexer(p) && ours(p) {
        return Some(MULTIPLEXER_REASON);
    }
    if ancestors(p, table).any(|a| is_multiplexer(a) && ours(a)) {
        return Some(INSIDE_MULTIPLEXER_REASON);
    }
    if is_gui(p) {
        return Some(GUI_REASON);
    }
    // Its helpers (`--type=renderer`, …) and what they start. The
    // application must be the session's: Claude Code itself may run in
    // VS Code's terminal, and that one is never a reason.
    if ancestors(p, table).any(|a| is_gui(a) && ours(a)) {
        return Some(PART_OF_GUI_REASON);
    }
    None
}

/// The processes above `p` in the table, nearest first. Stops at a parent
/// that is not in the table, at pid 0 or 1, and at a pid seen before (a
/// loop, from pids reused between two looks).
fn ancestors<'a>(p: &Seen, table: &'a [Seen]) -> impl Iterator<Item = &'a Seen> {
    let mut visited = HashSet::from([p.proc.pid]);
    let mut next = p.proc.ppid;
    std::iter::from_fn(move || {
        if next <= 1 || !visited.insert(next) {
            return None;
        }
        let parent = table.iter().find(|s| s.proc.pid == next)?;
        next = parent.proc.ppid;
        Some(parent)
    })
}

/// tmux or GNU screen, client or server: exact, case-sensitive names. The
/// name or the first word of the command line is `tmux` or `screen`, or
/// what their servers show: `SCREEN` (screen's server, on macOS both name
/// and first word) and `tmux: server` (a tmux server's command line on
/// Linux).
fn is_multiplexer(p: &Seen) -> bool {
    const NAMES: [&str; 3] = ["tmux", "screen", "SCREEN"];
    let first = p.proc.cmdline.split(' ').next().unwrap_or("");
    let first = first.rsplit('/').next().unwrap_or(first);
    NAMES.contains(&p.proc.name.as_str())
        || NAMES.contains(&first)
        || p.proc.cmdline.starts_with("tmux: ")
}

/// An unreadable multiplexer is the session's when it started during the
/// session (`started`, seconds as `Proc::start_time`), is not above the
/// Claude Code process (unknown `claude`: never), and a process `marked`
/// as the session's runs below it. macOS `/usr/bin/screen` hides its
/// environment and daemonises before it can be recorded.
pub fn hidden_multiplexer(
    m: &Seen,
    table: &[Seen],
    started: u64,
    claude: Option<u32>,
    marked: &dyn Fn(&Seen) -> bool,
) -> bool {
    let Some(claude) = claude else {
        return false;
    };
    let pid = m.proc.pid;
    if !is_multiplexer(m) || m.marker != EnvRead::Unreadable || m.proc.start_time < started {
        return false;
    }
    // Claude Code may have ended already: then nothing is above it.
    if claude == pid
        || table
            .iter()
            .find(|s| s.proc.pid == claude)
            .is_some_and(|c| ancestors(c, table).any(|a| a.proc.pid == pid))
    {
        return false;
    }
    table
        .iter()
        .any(|s| marked(s) && ancestors(s, table).any(|a| a.proc.pid == pid))
}

/// `code`, `/usr/bin/open`, or an executable inside a macOS application
/// bundle; never a browser driven by automation (headless, a remote
/// debugging port or pipe, a Chromium helper with `--type=`, or a bundle
/// under a `ms-playwright` or `puppeteer` cache directory). The command
/// line is the arguments joined by spaces, so the bundle path must start
/// it (an absolute path) and no other absolute path may come before it:
/// `ls /Applications/X.app/Contents/MacOS/` is not one.
fn is_gui(p: &Seen) -> bool {
    let cmdline = p.proc.cmdline.as_str();
    let automated = cmdline.split(' ').any(|w| {
        w == "--headless"
            || w.starts_with("--headless=")
            || w == "--remote-debugging-port"
            || w.starts_with("--remote-debugging-port=")
            || w == "--remote-debugging-pipe"
            || w.starts_with("--remote-debugging-pipe=")
            || w.starts_with("--type=")
    });
    if automated {
        return false;
    }
    if p.proc.name == "code" || cmdline.split(' ').next() == Some("/usr/bin/open") {
        return true;
    }
    const BUNDLE: &str = ".app/Contents/MacOS/";
    let Some(at) = cmdline.find(BUNDLE) else {
        return false;
    };
    let before = &cmdline[..at];
    let executable = cmdline[at + BUNDLE.len()..].split(' ').next().unwrap_or("");
    let cache = before
        .split('/')
        .any(|c| c == "ms-playwright" || c == "puppeteer");
    before.starts_with('/')
        && !before.contains(" /")
        && !executable.is_empty()
        && !executable.contains('/')
        && !cache
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procs::Proc;
    use crate::run::boundary::owns;

    fn row(pid: u32, ppid: u32, name: &str, cmdline: &str, marker: Option<&str>) -> Seen {
        Seen {
            proc: Proc {
                pid,
                ppid,
                name: name.into(),
                cmdline: cmdline.into(),
                start_time: 1000,
                cwd: None,
                rss: 0,
                stopped: false,
            },
            uid: Some(501),
            marker: marker.map_or(EnvRead::Absent, |m| EnvRead::Value(m.into())),
            keep: false,
        }
    }

    /// The watch's processes: marked `w-1`.
    fn ours(s: &Seen) -> bool {
        matches!(&s.marker, EnvRead::Value(v) if owns(v, "w-1"))
    }

    fn reason(pid: u32, table: &[Seen]) -> Option<&'static str> {
        let p = table.iter().find(|s| s.proc.pid == pid).unwrap();
        kept_reason(p, table, &ours)
    }

    #[test]
    fn keep_variable_is_a_reason() {
        let mut p = row(20, 1, "node", "node server.js", Some("w-1/1"));
        p.keep = true;
        let table = vec![p];
        assert_eq!(reason(20, &table), Some("started with AGENT_GC_KEEP=1"));
    }

    #[test]
    fn tmux_started_by_the_session_and_its_panes_are_kept() {
        let table = vec![
            row(50, 1, "claude", "claude", None),
            row(51, 50, "zsh", "/bin/zsh -c tmux new -d", Some("w-1/1")),
            // The client, below the agent's shell, and the server it
            // started, daemonised: both carry the marker.
            row(52, 51, "tmux", "tmux new -d", Some("w-1/1")),
            row(60, 1, "tmux", "tmux new -d", Some("w-1/1")),
            row(61, 60, "zsh", "-zsh", Some("w-1/1")),
            // Below the pane, with an environment that cannot be read.
            row(62, 61, "sleep", "sleep 100", None),
            // GNU screen too.
            row(70, 1, "screen", "SCREEN -dmS x", Some("w-1/2")),
            row(71, 70, "bash", "/bin/bash", Some("w-1/2")),
            // An agent's process outside any multiplexer.
            row(80, 51, "sleep", "sleep 100", Some("w-1/1")),
        ];
        let mux = Some("a terminal multiplexer the session started");
        let inside = Some("runs inside a terminal multiplexer the session started");
        assert_eq!(reason(52, &table), mux);
        assert_eq!(reason(60, &table), mux);
        assert_eq!(reason(61, &table), inside);
        assert_eq!(reason(62, &table), inside);
        assert_eq!(reason(70, &table), mux);
        assert_eq!(reason(71, &table), inside);
        assert_eq!(reason(80, &table), None);
        assert_eq!(reason(51, &table), None);
    }

    /// Review Focus 1: Claude Code itself runs inside tmux, which the
    /// session did not start: that is never a reason to keep.
    #[test]
    fn tmux_claude_runs_in_is_not_a_reason() {
        let table = vec![
            row(10, 1, "tmux", "tmux", None),
            row(11, 10, "zsh", "-zsh", None),
            row(12, 11, "claude", "claude", None),
            row(13, 12, "bash", "/bin/bash -c sleep 100", Some("w-1/1")),
            row(14, 13, "sleep", "sleep 100", Some("w-1/1")),
            row(20, 1, "screen", "SCREEN", None),
            row(21, 20, "claude", "claude", None),
            row(22, 21, "sleep", "sleep 100", Some("w-1/1")),
        ];
        assert_eq!(reason(13, &table), None);
        assert_eq!(reason(14, &table), None);
        assert_eq!(reason(22, &table), None);
    }

    #[test]
    fn gui_app_is_kept() {
        let gui = Some("a GUI application");
        let table = vec![
            row(
                30,
                1,
                "Electron",
                "/Applications/Visual Studio Code.app/Contents/MacOS/Electron --new-window",
                Some("w-1/1"),
            ),
            row(31, 1, "code", "code .", Some("w-1/1")),
            row(32, 1, "open", "/usr/bin/open -a Safari", Some("w-1/1")),
            // `open` counts only as /usr/bin/open, not by name.
            row(36, 1, "open", "./open --serve", Some("w-1/1")),
            // Merely naming a bundle in an argument is not one.
            row(
                33,
                1,
                "ls",
                "ls /Applications/Safari.app/Contents/MacOS/",
                Some("w-1/1"),
            ),
            row(
                34,
                1,
                "ls",
                "/bin/ls /Applications/Safari.app/Contents/MacOS/Safari",
                Some("w-1/1"),
            ),
            row(35, 1, "sleep", "sleep 100", Some("w-1/1")),
        ];
        assert_eq!(reason(30, &table), gui);
        assert_eq!(reason(31, &table), gui);
        assert_eq!(reason(32, &table), gui);
        assert_eq!(reason(33, &table), None);
        assert_eq!(reason(34, &table), None);
        assert_eq!(reason(35, &table), None);
        assert_eq!(reason(36, &table), None);
    }

    /// R12: a browser driven by automation is not a GUI application.
    #[test]
    fn headless_chrome_is_not_a_gui_app() {
        let chrome = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        let table = vec![
            row(
                30,
                1,
                "Google Chrome",
                &format!("{chrome} --headless --remote-debugging-port=9222"),
                Some("w-1/1"),
            ),
            row(31, 1, "Google Chrome", &format!("{chrome} --headless=new"), Some("w-1/1")),
            row(
                32,
                1,
                "Google Chrome",
                &format!("{chrome} --remote-debugging-port=9222"),
                Some("w-1/1"),
            ),
            row(
                33,
                1,
                "Google Chrome",
                &format!("{chrome} --remote-debugging-pipe"),
                Some("w-1/1"),
            ),
            row(
                34,
                1,
                "Google Chrome Helper",
                "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper --type=renderer",
                Some("w-1/1"),
            ),
            // Positive control: a plain launch of the same application.
            row(35, 1, "Google Chrome", chrome, Some("w-1/1")),
            row(36, 1, "Google Chrome", &format!("{chrome} https://example.com"), Some("w-1/1")),
        ];
        for pid in 30..=34 {
            assert_eq!(reason(pid, &table), None, "{pid}");
        }
        assert_eq!(reason(35, &table), Some("a GUI application"));
        assert_eq!(reason(36, &table), Some("a GUI application"));
    }

    #[test]
    fn playwright_chromium_is_not_a_gui_app() {
        let table = vec![
            row(
                30,
                1,
                "Chromium",
                "/Users/u/Library/Caches/ms-playwright/chromium-1/chrome-mac/Chromium.app/Contents/MacOS/Chromium",
                Some("w-1/1"),
            ),
            row(
                31,
                1,
                "Google Chrome for Testing",
                "/Users/u/.cache/puppeteer/chrome/mac-1/chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                Some("w-1/1"),
            ),
            // A component merely containing the word is no match.
            row(
                32,
                1,
                "Chromium",
                "/Users/u/my-puppeteer-notes/Chromium.app/Contents/MacOS/Chromium",
                Some("w-1/1"),
            ),
        ];
        assert_eq!(reason(30, &table), None);
        assert_eq!(reason(31, &table), None);
        assert_eq!(reason(32, &table), Some("a GUI application"));
    }

    /// R14: the helpers of a kept GUI application are part of it.
    #[test]
    fn helpers_of_a_kept_gui_app_are_kept() {
        let table = vec![
            row(30, 1, "X", "/Applications/X.app/Contents/MacOS/X", Some("w-1/1")),
            row(
                31,
                30,
                "X Helper (Renderer)",
                "/Applications/X.app/Contents/Frameworks/X Helper (Renderer).app/Contents/MacOS/X Helper (Renderer) --type=renderer",
                Some("w-1/1"),
            ),
            row(32, 31, "node", "node lsp.js", Some("w-1/1")),
        ];
        assert_eq!(reason(30, &table), Some("a GUI application"));
        assert_eq!(reason(31, &table), Some("part of a GUI application"));
        assert_eq!(reason(32, &table), Some("part of a GUI application"));
    }

    #[test]
    fn helpers_of_a_headless_browser_are_not_kept() {
        let table = vec![
            row(
                30,
                1,
                "Google Chrome",
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --headless",
                Some("w-1/1"),
            ),
            row(
                31,
                30,
                "Google Chrome Helper (Renderer)",
                "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Helper (Renderer).app/Contents/MacOS/Google Chrome Helper (Renderer) --type=renderer",
                Some("w-1/1"),
            ),
        ];
        assert_eq!(reason(30, &table), None);
        assert_eq!(reason(31, &table), None);
    }

    /// Like Review Focus 1: Claude Code itself runs in VS Code's terminal,
    /// which the session did not start: never a reason to keep.
    #[test]
    fn a_gui_app_claude_runs_in_is_not_a_reason() {
        let table = vec![
            row(
                10,
                1,
                "Electron",
                "/Applications/Visual Studio Code.app/Contents/MacOS/Electron",
                None,
            ),
            row(11, 10, "zsh", "-zsh", None),
            row(12, 11, "claude", "claude", None),
            row(13, 12, "sleep", "sleep 100", Some("w-1/1")),
        ];
        assert_eq!(reason(13, &table), None);
    }

    /// Exact, case-sensitive names: `tmux`, `screen`, and what their
    /// servers show (`SCREEN` on macOS, `tmux: server` on Linux).
    #[test]
    fn multiplexer_names_are_exact() {
        let mux = Some("a terminal multiplexer the session started");
        let table = vec![
            row(60, 1, "tmux", "tmux new -d", Some("w-1/1")),
            row(61, 1, "tmux", "tmux: server", Some("w-1/1")),
            row(62, 1, "SCREEN", "SCREEN -dmS x", Some("w-1/1")),
            row(63, 1, "screen", "screen -dmS x", Some("w-1/1")),
            row(64, 1, "tmuxinator", "tmuxinator start x", Some("w-1/1")),
            row(65, 1, "Screen", "Screen", Some("w-1/1")),
            row(
                66,
                1,
                "screencapture",
                "screencapture -x a.png",
                Some("w-1/1"),
            ),
        ];
        for pid in 60..=63 {
            assert_eq!(reason(pid, &table), mux, "{pid}");
        }
        for pid in 64..=66 {
            assert_eq!(reason(pid, &table), None, "{pid}");
        }
    }

    /// A parent chain that loops (pids reused between two looks) ends.
    #[test]
    fn a_looping_parent_chain_ends() {
        let table = vec![
            row(40, 41, "sh", "sh", Some("w-1/1")),
            row(41, 40, "sh", "sh", Some("w-1/1")),
        ];
        assert_eq!(reason(40, &table), None);
    }
}
