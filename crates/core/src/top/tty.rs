//! Controlling terminal of processes, via a single `ps` call.

use std::collections::HashMap;
use std::process::Command;

/// Parse `ps -axo pid=,tty=` output into pid -> tty name.
/// Processes without a terminal (`??` on macOS, `?` on Linux) are skipped.
pub fn parse_ps_tty(out: &str) -> HashMap<u32, String> {
    out.lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            let pid = it.next()?.parse::<u32>().ok()?;
            let tty = it.next()?;
            if tty.chars().all(|c| c == '?') {
                return None;
            }
            Some((pid, tty.to_string()))
        })
        .collect()
}

/// pid -> tty for all processes that have one; empty if `ps` cannot be run.
pub fn ttys() -> HashMap<u32, String> {
    match Command::new("ps").args(["-axo", "pid=,tty="]).output() {
        Ok(o) if o.status.success() => parse_ps_tty(&String::from_utf8_lossy(&o.stdout)),
        _ => HashMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ps_tty_skips_processes_without_terminal() {
        let m = parse_ps_tty("  8936 ttys000\n  401 ??\n 77 pts/3\n 5 ?\n");
        assert_eq!(m.len(), 2);
        assert_eq!(m[&8936], "ttys000");
        assert_eq!(m[&77], "pts/3");
    }
}
