//! Live Claude Code sessions, read from `<config_dir>/sessions/<pid>.json`.
//! Only `^\d+\.json$` files are opened; the sibling `.key` files and the
//! `peerToken` field are never read.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use serde::Deserialize;
use serde_json::Value;

use crate::procs::{is_agent, Proc};

const PROC_START_FORMAT: &str = "%a %b %e %H:%M:%S %Y";
const START_TOLERANCE_SECS: i64 = 2;

#[derive(Clone, Debug, PartialEq)]
pub struct LiveSession {
    pub pid: u32,
    pub session_id: String,
    pub cwd: PathBuf,
    pub name: String,
    /// As written by Claude Code ("busy", "idle", or anything unknown).
    pub status: String,
    pub status_at: Option<DateTime<Utc>>,
    /// `entrypoint == "sdk-cli"`.
    pub service: bool,
    pub version: Option<String>,
}

#[derive(Deserialize)]
struct RawSession {
    pid: Option<Value>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    cwd: Option<String>,
    name: Option<String>,
    status: Option<String>,
    #[serde(rename = "statusUpdatedAt")]
    status_updated_at: Option<Value>,
    #[serde(rename = "procStart")]
    proc_start: Option<String>,
    entrypoint: Option<String>,
    version: Option<String>,
}

fn as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn parse_proc_start(s: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(s.trim(), PROC_START_FORMAT).ok()
}

/// Claude Code writes `procStart` in UTC. A reading in local time is accepted
/// too (`local_offset` = seconds east of UTC at that moment) as a safety net.
fn start_matches(written: NaiveDateTime, proc_start: i64, local_offset: i32) -> bool {
    let as_utc = written.and_utc().timestamp();
    let as_local = as_utc - i64::from(local_offset);
    [as_utc, as_local]
        .iter()
        .any(|t| (t - proc_start).abs() <= START_TOLERANCE_SECS)
}

fn local_offset_at(naive: NaiveDateTime) -> i32 {
    use chrono::Offset;
    Local
        .offset_from_local_datetime(&naive)
        .earliest()
        .map_or(0, |o| o.fix().local_minus_utc())
}

fn pid_from_file_name(name: &str) -> Option<u32> {
    let stem = name.strip_suffix(".json")?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

/// `None`: no `sessions/` directory (older Claude Code). `Some(vec![])`: no live sessions.
pub fn read_sessions(config_dir: &Path, procs: &[Proc]) -> Option<Vec<LiveSession>> {
    let entries = std::fs::read_dir(config_dir.join("sessions")).ok()?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_pid) = file_name.to_str().and_then(pid_from_file_name) else {
            continue;
        };
        let Some(proc) = procs.iter().find(|p| p.pid == file_pid) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(raw) = serde_json::from_str::<RawSession>(&text) else {
            continue;
        };
        match raw.proc_start.as_deref().and_then(parse_proc_start) {
            Some(written) => {
                if !start_matches(written, proc.start_time as i64, local_offset_at(written)) {
                    continue;
                }
            }
            // Without a start time a reused pid would pass: the process must
            // at least be Claude Code.
            None if !is_agent(proc) => continue,
            None => {}
        }
        // The pid that was checked against the process list is the file's.
        if raw
            .pid
            .as_ref()
            .and_then(as_u64)
            .is_some_and(|p| p != u64::from(file_pid))
        {
            continue;
        }
        let pid = file_pid;
        out.push(LiveSession {
            pid,
            session_id: raw.session_id.unwrap_or_default(),
            cwd: raw.cwd.map(PathBuf::from).unwrap_or_default(),
            name: raw.name.unwrap_or_default(),
            status: raw.status.unwrap_or_default(),
            status_at: raw
                .status_updated_at
                .as_ref()
                .and_then(as_u64)
                .and_then(|ms| DateTime::from_timestamp_millis(ms as i64)),
            service: raw.entrypoint.as_deref() == Some("sdk-cli"),
            version: raw.version,
        });
    }
    out.sort_by_key(|s| s.pid);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 1_795_000_000;

    fn proc(pid: u32, start_time: u64) -> Proc {
        Proc {
            pid,
            ppid: 1,
            name: "claude".into(),
            cmdline: "claude".into(),
            start_time,
            cwd: None,
            rss: 0,
            stopped: false,
        }
    }

    fn proc_start_str(secs: u64) -> String {
        Utc.timestamp_opt(secs as i64, 0)
            .unwrap()
            .format(PROC_START_FORMAT)
            .to_string()
    }

    fn write_session(dir: &Path, pid: u32, start: u64, entrypoint: &str) {
        let sessions = dir.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let json = serde_json::json!({
            "pid": pid.to_string(),
            "sessionId": "sid-1",
            "cwd": "/work/proj",
            "name": "my session",
            "status": "idle",
            "statusUpdatedAt": "1795000123000",
            "procStart": proc_start_str(start),
            "entrypoint": entrypoint,
            "version": "2.1.0",
            "peerToken": "SECRET",
            "messagingSocketPath": "/tmp/x.sock",
        });
        std::fs::write(sessions.join(format!("{pid}.json")), json.to_string()).unwrap();
    }

    #[test]
    fn reads_live_session_fields() {
        let d = tempfile::tempdir().unwrap();
        write_session(d.path(), 123, START, "cli");
        let got = read_sessions(d.path(), &[proc(123, START)]).unwrap();
        assert_eq!(got.len(), 1);
        let s = &got[0];
        assert_eq!(s.pid, 123);
        assert_eq!(s.session_id, "sid-1");
        assert_eq!(s.cwd, PathBuf::from("/work/proj"));
        assert_eq!(s.name, "my session");
        assert_eq!(s.status, "idle");
        assert!(!s.service);
        assert_eq!(s.version.as_deref(), Some("2.1.0"));
        assert_eq!(s.status_at.unwrap().timestamp_millis(), 1_795_000_123_000);
    }

    #[test]
    fn accepts_numeric_pid_and_timestamp() {
        let d = tempfile::tempdir().unwrap();
        let sessions = d.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("7.json"),
            r#"{"pid":7,"sessionId":"a","cwd":"/x","name":"n","status":"weird","statusUpdatedAt":1795000123000}"#,
        )
        .unwrap();
        let got = read_sessions(d.path(), &[proc(7, START)]).unwrap();
        assert_eq!(got[0].pid, 7);
        assert_eq!(got[0].status, "weird");
        assert!(got[0].status_at.is_some());
    }

    #[test]
    fn skips_dead_pid() {
        let d = tempfile::tempdir().unwrap();
        write_session(d.path(), 123, START, "cli");
        assert!(read_sessions(d.path(), &[proc(999, START)])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn skips_reused_pid() {
        let d = tempfile::tempdir().unwrap();
        write_session(d.path(), 123, START, "cli");
        assert!(read_sessions(d.path(), &[proc(123, START + 60)])
            .unwrap()
            .is_empty());
        assert_eq!(
            read_sessions(d.path(), &[proc(123, START + 2)])
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn mismatched_pid_field_is_skipped() {
        let d = tempfile::tempdir().unwrap();
        let sessions = d.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("7.json"), r#"{"pid":8,"sessionId":"a"}"#).unwrap();
        assert!(read_sessions(d.path(), &[proc(7, START), proc(8, START)])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn proc_start_in_utc_matches_regardless_of_local_offset() {
        let written = parse_proc_start("Tue Dec  1 17:37:54 2026").unwrap();
        let utc = written.and_utc().timestamp();
        for offset in [0, 3 * 3600, -5 * 3600] {
            assert!(start_matches(written, utc, offset), "offset {offset}");
            assert!(start_matches(written, utc + 2, offset));
            assert!(!start_matches(written, utc + 60, offset));
        }
        // a reading in local time (UTC+3) is still accepted
        assert!(start_matches(written, utc - 3 * 3600, 3 * 3600));
        assert!(!start_matches(written, utc - 3 * 3600, 0));
    }

    #[test]
    fn parses_space_padded_day() {
        assert!(parse_proc_start("Tue Dec  1 17:58:52 2026").is_some());
    }

    #[test]
    fn unparsable_proc_start_checks_pid_only() {
        let d = tempfile::tempdir().unwrap();
        let sessions = d.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("5.json"),
            r#"{"pid":"5","procStart":"garbage","status":"busy"}"#,
        )
        .unwrap();
        assert_eq!(read_sessions(d.path(), &[proc(5, 1)]).unwrap().len(), 1);
    }

    #[test]
    fn without_proc_start_the_pid_must_be_claude() {
        let d = tempfile::tempdir().unwrap();
        let sessions = d.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("5.json"), r#"{"pid":5,"status":"idle"}"#).unwrap();
        std::fs::write(
            sessions.join("6.json"),
            r#"{"pid":6,"procStart":"garbage","status":"idle"}"#,
        )
        .unwrap();
        let other = |pid| Proc {
            name: "vim".into(),
            cmdline: "/usr/bin/vim notes.txt".into(),
            ..proc(pid, 1)
        };
        assert!(read_sessions(d.path(), &[other(5), other(6)])
            .unwrap()
            .is_empty());
        let got = read_sessions(d.path(), &[proc(5, 1), proc(6, 1)]).unwrap();
        assert_eq!(got.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn never_opens_key_files() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        write_session(d.path(), 123, START, "cli");
        let key = d.path().join("sessions/123.abc.key");
        std::fs::write(&key, "secret").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o000)).unwrap();
        let got = read_sessions(d.path(), &[proc(123, START)]);
        assert_eq!(got.unwrap().len(), 1);
    }

    #[test]
    fn sdk_cli_is_service() {
        let d = tempfile::tempdir().unwrap();
        write_session(d.path(), 123, START, "sdk-cli");
        let got = read_sessions(d.path(), &[proc(123, START)]).unwrap();
        assert!(got[0].service);
    }

    #[test]
    fn missing_dir_is_none() {
        let d = tempfile::tempdir().unwrap();
        assert!(read_sessions(d.path(), &[]).is_none());
    }
}
