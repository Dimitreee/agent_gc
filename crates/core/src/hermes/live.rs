//! Live Hermes sessions, from `runtime/active_sessions.json`.
//!
//! Hermes keeps one lease per running session there: the process that holds
//! it (`pid`, `process_start_time`), the session id and the surface (`cli`,
//! `gateway:<platform>`, ...). Gateway sessions all live in the one gateway
//! process, so their pid is shared: ending it would end all of them.
//! A lease whose process is gone, or is another process now (pid reused,
//! start time differs), is stale and skipped.

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

use crate::procs::Proc;

/// Seconds a lease's process start time may differ from the process table.
const START_TOLERANCE_SECS: f64 = 2.0;

#[derive(Clone, Debug, PartialEq)]
pub struct LiveSession {
    pub pid: u32,
    pub session_id: String,
    pub surface: String,
    /// Other live sessions run in the same process.
    pub shared_pid: bool,
}

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    pid: Option<u32>,
    process_start_time: Option<f64>,
    session_id: Option<String>,
    #[serde(default)]
    surface: String,
}

/// `None` when Hermes keeps no such file (not running, or an older build).
pub fn read(hermes_home: &Path, procs: &[Proc]) -> Option<Vec<LiveSession>> {
    let text = std::fs::read_to_string(hermes_home.join("runtime/active_sessions.json")).ok()?;
    let file: File = serde_json::from_str(&text).ok()?;
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let alive = |e: &Entry| -> bool {
        e.pid.and_then(|p| by_pid.get(&p)).is_some_and(|p| {
            e.process_start_time
                .is_none_or(|t| (t - p.start_time as f64).abs() <= START_TOLERANCE_SECS)
        })
    };
    let mut out: Vec<LiveSession> = file
        .entries
        .iter()
        .filter(|e| alive(e))
        .filter_map(|e| {
            Some(LiveSession {
                pid: e.pid?,
                session_id: e.session_id.clone().filter(|s| !s.is_empty())?,
                surface: e.surface.clone(),
                shared_pid: false,
            })
        })
        .collect();
    let mut per_pid: HashMap<u32, usize> = HashMap::new();
    for s in &out {
        *per_pid.entry(s.pid).or_default() += 1;
    }
    for s in &mut out {
        s.shared_pid = per_pid[&s.pid] > 1 || s.surface.starts_with("gateway");
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn proc(pid: u32, start: u64) -> Proc {
        Proc {
            pid,
            ppid: 1,
            name: "python3".into(),
            cmdline: "python3 -m hermes_cli.main".into(),
            start_time: start,
            cwd: Some(PathBuf::from("/")),
            rss: 0,
            stopped: false,
        }
    }

    #[test]
    fn live_leases_only_and_gateway_pids_are_shared() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("runtime")).unwrap();
        std::fs::write(
            d.path().join("runtime/active_sessions.json"),
            r#"{"entries": [
              {"pid": 10, "process_start_time": 1000.4, "session_id": "cli-1", "surface": "cli"},
              {"pid": 20, "process_start_time": 2000.0, "session_id": "gw-a", "surface": "gateway:local"},
              {"pid": 20, "process_start_time": 2000.0, "session_id": "gw-b", "surface": "gateway:local"},
              {"pid": 30, "process_start_time": 3000.0, "session_id": "reused", "surface": "cli"},
              {"pid": 40, "process_start_time": 4000.0, "session_id": "gone", "surface": "cli"},
              {"pid": 50, "session_id": "", "surface": "cli"}
            ]}"#,
        )
        .unwrap();
        let procs = [proc(10, 1000), proc(20, 2000), proc(30, 9999), proc(50, 1)];
        let got = read(d.path(), &procs).unwrap();
        let view: Vec<(&str, bool)> = got
            .iter()
            .map(|s| (s.session_id.as_str(), s.shared_pid))
            .collect();
        assert_eq!(view, [("cli-1", false), ("gw-a", true), ("gw-b", true)]);
    }

    #[test]
    fn no_file_is_none() {
        let d = tempfile::tempdir().unwrap();
        assert!(read(d.path(), &[]).is_none());
    }
}
