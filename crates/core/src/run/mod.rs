//! `agent-gc run`: types, modes and decisions.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub mod boundary;
pub mod config;
pub mod exec;
pub mod files;

/// What the run does about what the agent left behind.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Clean,
    Strict,
    Report,
}

/// What happens when something could not be inspected or attributed.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OnUnknown {
    Fail,
    Warn,
}

/// How the run decides what belongs to the agent.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Boundary {
    Descendants,
    Marker,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Process,
    Temp,
    Worktree,
    Cache,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Removed,
    Left,
    Kept,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Clean,
    Cleaned,
    Left,
    Unknown,
}

/// How the agent's command ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Exited(i32),
    Signaled(i32),
    TimedOut,
    /// The command could not be run: 126 (not executable) or 127 (not found).
    NotStarted(i32),
}

/// One thing the run found.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Item {
    pub kind: Kind,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<u16>,
    /// "descendants", "marker" or "place".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The machine-readable result of a run.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Report {
    pub schema: u32,
    pub run: String,
    pub command: Vec<String>,
    pub started: DateTime<Utc>,
    pub seconds: f64,
    pub agent_status: Option<i32>,
    pub status: i32,
    pub mode: Mode,
    pub boundary: Boundary,
    pub verdict: Verdict,
    pub items: Vec<Item>,
    pub checked: Vec<String>,
    pub not_checked: Vec<String>,
    pub unattributed_processes: usize,
    /// Reasons something could not be inspected.
    pub unknown: Vec<String>,
}

/// Left beats unknown beats cleaned beats clean. Kept items never count.
pub fn verdict(items: &[Item], unattributed: usize, unknown: &[String]) -> Verdict {
    if items.iter().any(|i| i.outcome == Outcome::Left) {
        Verdict::Left
    } else if unattributed > 0 || !unknown.is_empty() {
        Verdict::Unknown
    } else if items.iter().any(|i| i.outcome == Outcome::Removed) {
        Verdict::Cleaned
    } else {
        Verdict::Clean
    }
}

/// The status `agent-gc run` exits with. The agent's own status always
/// wins; otherwise 90 (left) is decided before 91 (unknown).
pub fn exit_status(
    ended: &Ended,
    mode: Mode,
    on_unknown: OnUnknown,
    items: &[Item],
    verdict: Verdict,
) -> i32 {
    match *ended {
        Ended::Exited(status) if status != 0 => return status,
        Ended::Exited(_) => {}
        Ended::Signaled(signal) => return 128 + signal,
        Ended::TimedOut => return 124,
        Ended::NotStarted(status) => return status,
    }
    let failed = match mode {
        Mode::Report => return 0,
        Mode::Clean => items
            .iter()
            .any(|i| i.outcome == Outcome::Left && i.error.is_some()),
        Mode::Strict => items.iter().any(|i| i.outcome != Outcome::Kept),
    };
    if failed {
        90
    } else if verdict == Verdict::Unknown && on_unknown == OnUnknown::Fail {
        91
    } else {
        0
    }
}

/// `fail` when the `CI` environment variable is set and not empty.
pub fn default_on_unknown(ci: Option<&str>) -> OnUnknown {
    match ci {
        Some(value) if !value.is_empty() => OnUnknown::Fail,
        _ => OnUnknown::Warn,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(outcome: Outcome, error: Option<&str>) -> Item {
        Item {
            kind: Kind::Process,
            outcome,
            pid: None,
            command: None,
            ports: vec![],
            attributed_by: None,
            path: None,
            bytes: None,
            entries: None,
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn verdict_orders_left_unknown_cleaned_clean() {
        let removed = item(Outcome::Removed, None);
        let left = item(Outcome::Left, None);
        let kept = item(Outcome::Kept, None);
        assert_eq!(verdict(&[], 0, &[]), Verdict::Clean);
        assert_eq!(
            verdict(std::slice::from_ref(&removed), 0, &[]),
            Verdict::Cleaned
        );
        assert_eq!(
            verdict(std::slice::from_ref(&removed), 1, &[]),
            Verdict::Unknown
        );
        assert_eq!(
            verdict(
                std::slice::from_ref(&removed),
                0,
                &["no access".to_string()]
            ),
            Verdict::Unknown
        );
        assert_eq!(verdict(&[removed, left], 1, &[]), Verdict::Left);
        assert_eq!(verdict(&[kept], 0, &[]), Verdict::Clean);
    }

    #[test]
    fn exit_status_table() {
        use Mode::*;
        use OnUnknown::*;
        let removed = [item(Outcome::Removed, None)];
        let left = [item(Outcome::Left, None)];
        let left_error = [item(Outcome::Left, Some("denied"))];
        let kept = [item(Outcome::Kept, None)];
        let ok = Ended::Exited(0);
        let v = Verdict::Clean;
        assert_eq!(
            exit_status(&Ended::Exited(3), Strict, Fail, &left, Verdict::Left),
            3
        );
        assert_eq!(exit_status(&Ended::Signaled(15), Clean, Fail, &[], v), 143);
        assert_eq!(exit_status(&Ended::TimedOut, Clean, Fail, &[], v), 124);
        assert_eq!(
            exit_status(&Ended::NotStarted(127), Clean, Fail, &[], v),
            127
        );
        assert_eq!(
            exit_status(&Ended::NotStarted(126), Clean, Fail, &[], v),
            126
        );
        assert_eq!(exit_status(&ok, Report, Fail, &left, Verdict::Left), 0);
        assert_eq!(exit_status(&ok, Clean, Fail, &removed, Verdict::Cleaned), 0);
        assert_eq!(exit_status(&ok, Clean, Fail, &left, Verdict::Left), 0);
        assert_eq!(
            exit_status(&ok, Clean, Fail, &left_error, Verdict::Left),
            90
        );
        assert_eq!(
            exit_status(&ok, Strict, Fail, &removed, Verdict::Cleaned),
            90
        );
        assert_eq!(exit_status(&ok, Strict, Fail, &kept, v), 0);
        assert_eq!(exit_status(&ok, Clean, Fail, &[], Verdict::Unknown), 91);
        assert_eq!(exit_status(&ok, Clean, Warn, &[], Verdict::Unknown), 0);
        assert_eq!(exit_status(&ok, Report, Fail, &[], Verdict::Unknown), 0);
        assert_eq!(
            exit_status(&ok, Strict, Fail, &removed, Verdict::Unknown),
            90
        );
    }

    #[test]
    fn default_on_unknown_follows_ci() {
        assert_eq!(default_on_unknown(Some("true")), OnUnknown::Fail);
        assert_eq!(default_on_unknown(Some("")), OnUnknown::Warn);
        assert_eq!(default_on_unknown(None), OnUnknown::Warn);
    }

    #[test]
    fn report_serializes_with_spec_names() {
        let mut found = item(Outcome::Removed, None);
        found.pid = Some(7);
        let report = Report {
            schema: 1,
            run: "7f3a".into(),
            command: vec!["true".into()],
            started: chrono::Utc::now(),
            seconds: 1.5,
            agent_status: Some(0),
            status: 0,
            mode: Mode::Clean,
            boundary: Boundary::Marker,
            verdict: Verdict::Cleaned,
            items: vec![found],
            checked: vec![],
            not_checked: vec![],
            unattributed_processes: 0,
            unknown: vec!["x".into()],
        };
        let json = serde_json::to_string(&report).unwrap();
        for part in [
            "\"schema\":1",
            "\"boundary\":\"marker\"",
            "\"verdict\":\"cleaned\"",
            "\"outcome\":\"removed\"",
            "\"kind\":\"process\"",
            "\"agent_status\":0",
            "\"mode\":\"clean\"",
            "\"unknown\":[\"x\"]",
        ] {
            assert!(json.contains(part), "{part} missing in {json}");
        }
        assert!(!json.contains("ports"), "empty ports are skipped: {json}");
        assert!(!json.contains("bytes"), "None fields are skipped: {json}");
    }
}
