//! What the user keeps on purpose among a watched session's processes:
//! never ended, reported as kept with the reason.
//!
//! The reasons are told from what the process table shows: the
//! `AGENT_GC_KEEP=1` variable (read with the marker, so only where the
//! environment can be read: on macOS not that of system binaries), a
//! terminal multiplexer the session started and what runs inside it, and
//! a GUI application. A multiplexer counts only when it is the session's
//! own (`ours`): Claude Code itself may run inside tmux or screen, and that
//! one is never a reason. More reasons are added as more arms of
//! `kept_reason`.

use std::collections::HashSet;

use super::boundary::Seen;

pub const KEEP_VARIABLE_REASON: &str = "started with AGENT_GC_KEEP=1";
pub const MULTIPLEXER_REASON: &str = "a terminal multiplexer the session started";
pub const INSIDE_MULTIPLEXER_REASON: &str =
    "runs inside a terminal multiplexer the session started";
pub const GUI_REASON: &str = "a GUI application";

/// Why a process is the user's on purpose, if it is. `ours` tells whether
/// a process is the session's; `table` is the current process table, whose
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

/// tmux or GNU screen, client or server, by name or by the first word of
/// the command line (a screen server shows itself as `SCREEN`, a tmux one
/// as `tmux: server` on some systems).
fn is_multiplexer(p: &Seen) -> bool {
    let first = p.proc.cmdline.split_whitespace().next().unwrap_or("");
    let first = first
        .rsplit('/')
        .next()
        .unwrap_or(first)
        .trim_end_matches(':');
    [p.proc.name.as_str(), first]
        .iter()
        .any(|w| w.eq_ignore_ascii_case("tmux") || w.eq_ignore_ascii_case("screen"))
}

/// `code` or `open`, or an executable inside a macOS application bundle.
/// The command line is the arguments joined by spaces, so the bundle path
/// must start it (an absolute path) and no other absolute path may come
/// before it: `ls /Applications/X.app/Contents/MacOS/` is not one.
fn is_gui(p: &Seen) -> bool {
    if p.proc.name == "code" || p.proc.name == "open" {
        return true;
    }
    const BUNDLE: &str = ".app/Contents/MacOS/";
    let cmdline = p.proc.cmdline.as_str();
    let Some(at) = cmdline.find(BUNDLE) else {
        return false;
    };
    let before = &cmdline[..at];
    let executable = cmdline[at + BUNDLE.len()..].split(' ').next().unwrap_or("");
    before.starts_with('/')
        && !before.contains(" /")
        && !executable.is_empty()
        && !executable.contains('/')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procs::Proc;
    use crate::run::boundary::{owns, EnvRead};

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
            row(32, 1, "open", "open -a Safari", Some("w-1/1")),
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
