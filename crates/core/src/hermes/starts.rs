//! Measured start costs of Hermes sessions, kept by Agent GC.
//!
//! Hermes keeps no per-request token counts: a session's first request is
//! only visible in `state.db` while that session has made exactly one main
//! call (see [`super::db::first_calls`]). [`record`] catches those moments
//! (the background service calls it whenever `HERMES_HOME` changes, and
//! every scan calls it too) and appends them to `hermes-starts.jsonl` in
//! Agent GC's data dir, one line per session, so they outlive the session's
//! later calls. Sessions never caught at one call are simply not measured.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::db;
use crate::model::Measurement;

const FILE: &str = "hermes-starts.jsonl";
/// Older lines are dropped when the file is rewritten.
const KEEP_DAYS: i64 = 90;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Line {
    install: String,
    session: String,
    at: DateTime<Utc>,
    tokens: u32,
}

fn path(data: &Path) -> PathBuf {
    data.join(FILE)
}

fn read(data: &Path) -> Vec<Line> {
    let Ok(text) = fs::read_to_string(path(data)) else {
        return vec![];
    };
    let mut seen = HashSet::new();
    text.lines()
        .filter_map(|l| serde_json::from_str::<Line>(l).ok())
        // Two writers (the service and a scan) may both append a session.
        .filter(|l| seen.insert((l.install.clone(), l.session.clone())))
        .collect()
}

/// Appends the sessions of this install now at their first call and not yet
/// recorded. Returns how many were added.
pub fn record(data: &Path, install_id: &str, hermes_home: &Path) -> usize {
    let calls = db::first_calls(hermes_home);
    if calls.is_empty() {
        return 0;
    }
    let lines = read(data);
    let known: HashSet<&str> = lines
        .iter()
        .filter(|l| l.install == install_id)
        .map(|l| l.session.as_str())
        .collect();
    let new: Vec<Line> = calls
        .into_iter()
        .filter(|c| !known.contains(c.session_id.as_str()) && c.tokens > 0)
        .filter_map(|c| {
            Some(Line {
                install: install_id.to_string(),
                session: c.session_id,
                at: DateTime::<Utc>::from_timestamp(c.at as i64, 0)?,
                tokens: u32::try_from(c.tokens).unwrap_or(u32::MAX),
            })
        })
        .collect();
    if new.is_empty() {
        return 0;
    }
    let cutoff = Utc::now() - chrono::Duration::days(KEEP_DAYS);
    if lines.iter().any(|l| l.at < cutoff) {
        let kept: String = lines
            .iter()
            .filter(|l| l.at >= cutoff)
            .chain(&new)
            .filter_map(|l| serde_json::to_string(l).ok())
            .map(|s| s + "\n")
            .collect();
        if crate::config_edit::write_atomic(&path(data), kept.as_bytes()).is_err() {
            return 0;
        }
        return new.len();
    }
    let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path(data))
    else {
        return 0;
    };
    let body: String = new
        .iter()
        .filter_map(|l| serde_json::to_string(l).ok())
        .map(|s| s + "\n")
        .collect();
    // One write: concurrent appenders never interleave inside a line.
    if f.write_all(body.as_bytes()).is_err() {
        return 0;
    }
    new.len()
}

/// The recorded start costs of this install, oldest first.
pub fn measured(data: &Path, install_id: &str) -> Vec<Measurement> {
    let mut out: Vec<Measurement> = read(data)
        .into_iter()
        .filter(|l| l.install == install_id)
        .map(|l| Measurement {
            session_id: l.session,
            at: l.at,
            start_tokens: l.tokens,
        })
        .collect();
    out.sort_by_key(|m| m.at);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hermes::db::tests::make_db;

    #[test]
    fn records_each_first_call_once_and_keeps_it_after_more_calls() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let now = Utc::now().timestamp() as f64;
        make_db(
            home.path(),
            &format!(
                "INSERT INTO sessions(id) VALUES ('a'),('b');
                 INSERT INTO session_model_usage VALUES
                   ('a','m','',1,40,20000,3000,{now}),('b','m','',3,1,1,1,{now});"
            ),
        );
        assert_eq!(record(data.path(), "hermes:~/.hermes", home.path()), 1);
        // seen again while still at one call: not added twice
        assert_eq!(record(data.path(), "hermes:~/.hermes", home.path()), 0);
        // the session goes on: state.db no longer shows its first call
        rusqlite::Connection::open(home.path().join("state.db"))
            .unwrap()
            .execute_batch(
                "UPDATE session_model_usage SET api_call_count = 5 WHERE session_id = 'a'",
            )
            .unwrap();
        assert_eq!(record(data.path(), "hermes:~/.hermes", home.path()), 0);
        let m = measured(data.path(), "hermes:~/.hermes");
        assert_eq!(m.len(), 1);
        assert_eq!((m[0].session_id.as_str(), m[0].start_tokens), ("a", 23040));
        assert!(measured(data.path(), "hermes:/elsewhere").is_empty());
    }

    #[test]
    fn duplicate_lines_from_two_writers_count_once() {
        let data = tempfile::tempdir().unwrap();
        let l = r#"{"install":"i","session":"s","at":"2026-12-03T10:00:00Z","tokens":7}"#;
        fs::write(path(data.path()), format!("{l}\n{l}\nnot json\n")).unwrap();
        assert_eq!(measured(data.path(), "i").len(), 1);
    }
}
