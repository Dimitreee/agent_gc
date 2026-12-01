//! Stuck-agent ("brainlag") detector. A false stop interrupts the user's
//! session, so every rule favours precision over recall.

use std::path::Path;

use serde_json::Value;

use super::fp::{fp, norm_cmd};
use super::journal::{edit_rec, EditRec, Record};
use super::{SchedSettings, Status, Verdict};

/// Tools that poll or read; they never count towards a streak and never
/// break one.
const TRANSPARENT: [&str; 4] = ["TaskOutput", "BashOutput", "Monitor", "Read"];
const PING_PONG_WINDOW: usize = 20;

/// The incoming tool call, fingerprinted the same way as journal records.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub tool: String,
    pub cmd_fp: u64,
    pub is_sleep: bool,
    pub edit: Option<EditRec>,
}

pub fn call_from_pre(input: &Value) -> Call {
    let tool = input
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let tool_input = input.get("tool_input").unwrap_or(&Value::Null);
    let cmd = norm_cmd(&tool, tool_input);
    Call {
        is_sleep: tool == "Bash" && cmd.trim_start().starts_with("sleep "),
        cmd_fp: fp(&cmd),
        edit: edit_rec(&tool, tool_input),
        tool,
    }
}

fn transparent(r: &Record) -> bool {
    TRANSPARENT.contains(&r.tool.as_str())
}

fn rank(s: Status) -> u8 {
    match s {
        Status::Stopped => 2,
        Status::Warned => 1,
        _ => 0,
    }
}

fn status_for(n: u32, (warn, stop): (u32, u32)) -> Option<Status> {
    if n >= stop {
        Some(Status::Stopped)
    } else if n >= warn {
        Some(Status::Warned)
    } else {
        None
    }
}

fn same_error(journal: &[Record], s: &SchedSettings) -> Option<(Status, String)> {
    let mut it = journal.iter().rev().filter(|r| !transparent(r));
    let first = it.next().filter(|r| r.err)?;
    let mut n = 1u32;
    for r in it {
        if r.err && r.err_fp == first.err_fp {
            n += 1;
        } else {
            break;
        }
    }
    let st = status_for(n, s.same_err)?;
    Some((st, format!("same error {n} times in a row")))
}

fn same_command(journal: &[Record], next: &Call, s: &SchedSettings) -> Option<(Status, String)> {
    if next.is_sleep || TRANSPARENT.contains(&next.tool.as_str()) {
        return None;
    }
    let mut it = journal.iter().rev().filter(|r| !transparent(r));
    let first = it.next().filter(|r| r.cmd_fp == next.cmd_fp)?;
    let mut n = 1u32;
    for r in it {
        if r.cmd_fp != next.cmd_fp {
            break;
        }
        if r.res_fp != first.res_fp {
            // Results differ: the agent is making progress.
            return None;
        }
        n += 1;
    }
    let n = n + 1;
    let st = status_for(n, s.same_cmd)?;
    Some((st, format!("same command {n} times in a row")))
}

fn ping_pong(journal: &[Record], next: &Call, s: &SchedSettings) -> Option<(Status, String)> {
    let start = journal.len().saturating_sub(PING_PONG_WINDOW);
    // A failed edit changed nothing, so it can neither undo nor be undone.
    let edits: Vec<&EditRec> = journal[start..]
        .iter()
        .filter(|r| !r.err)
        .filter_map(|r| r.edit.as_ref())
        .collect();
    let reverts = |i: usize, e: &EditRec| {
        // fp("") is the old side of every Write and the new side of every
        // deletion, so it must never count as a revert.
        let empty = fp("");
        e.new_fp != empty
            && edits[..i]
                .iter()
                .any(|p| p.file == e.file && p.old_fp != empty && p.old_fp == e.new_fp)
    };
    let mut per_file: Vec<(String, u32)> = Vec::new();
    let mut add = |file: &str| match per_file.iter_mut().find(|(f, _)| f == file) {
        Some((_, c)) => *c += 1,
        None => per_file.push((file.to_string(), 1)),
    };
    for (i, e) in edits.iter().enumerate() {
        if reverts(i, e) {
            add(&e.file);
        }
    }
    if let Some(e) = &next.edit {
        if reverts(edits.len(), e) {
            add(&e.file);
        }
    }
    let (file, n) = per_file.into_iter().max_by_key(|(_, c)| *c)?;
    let st = status_for(n, s.ping_pong)?;
    let base = Path::new(&file)
        .file_name()
        .map(|b| b.to_string_lossy().into_owned())
        .unwrap_or(file);
    Some((st, format!("edit of {base} undone {n} times")))
}

/// The harshest verdict across the three rules; `None` when nothing fires.
pub fn detect(journal: &[Record], next: &Call, s: &SchedSettings) -> Option<Verdict> {
    let mut best: Option<(Status, String)> = None;
    for hit in [
        same_error(journal, s),
        same_command(journal, next, s),
        ping_pong(journal, next, s),
    ]
    .into_iter()
    .flatten()
    {
        if best.as_ref().is_none_or(|(b, _)| rank(hit.0) > rank(*b)) {
            best = Some(hit);
        }
    }
    best.map(|(status, reason)| Verdict { status, reason })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;

    fn rec(tool: &str, cmd: &str, res: u64) -> Record {
        Record {
            ts: Utc::now(),
            tool: tool.into(),
            cmd_fp: fp(cmd),
            res_fp: res,
            err: false,
            err_fp: None,
            edit: None,
        }
    }

    fn err_rec(tool: &str, cmd: &str, e: u64) -> Record {
        Record {
            err: true,
            err_fp: Some(e),
            ..rec(tool, cmd, e)
        }
    }

    fn edit(file: &str, old: &str, new: &str) -> Record {
        Record {
            edit: Some(EditRec {
                file: file.into(),
                old_fp: fp(old),
                new_fp: fp(new),
            }),
            ..rec("Edit", &format!("{file}{old}{new}"), 1)
        }
    }

    fn bash(cmd: &str) -> Call {
        call_from_pre(&json!({"tool_name":"Bash","tool_input":{"command":cmd}}))
    }

    fn edit_call(file: &str, old: &str, new: &str) -> Call {
        call_from_pre(&json!({"tool_name":"Edit","tool_input":
            {"file_path":file,"old_string":old,"new_string":new}}))
    }

    fn st(v: Option<Verdict>) -> Option<(Status, String)> {
        v.map(|v| (v.status, v.reason))
    }

    #[test]
    fn same_command_warns_at_3_stops_at_5() {
        let s = SchedSettings::default();
        let j = |n: usize| vec![rec("Bash", "cargo test", 7); n];
        let c = bash("cargo test");
        assert_eq!(detect(&j(1), &c, &s), None);
        assert_eq!(
            st(detect(&j(2), &c, &s)),
            Some((Status::Warned, "same command 3 times in a row".into()))
        );
        assert_eq!(
            st(detect(&j(4), &c, &s)),
            Some((Status::Stopped, "same command 5 times in a row".into()))
        );
    }

    #[test]
    fn same_command_with_changing_result_never_triggers() {
        let s = SchedSettings::default();
        let j: Vec<Record> = (0..5).map(|i| rec("Bash", "cargo test", i)).collect();
        assert_eq!(detect(&j, &bash("cargo test"), &s), None);
    }

    #[test]
    fn read_and_polling_are_ignored() {
        let s = SchedSettings::default();
        let j = vec![rec("Read", "x", 1); 6];
        let c = call_from_pre(&json!({"tool_name":"Read","tool_input":{"file_path":"x"}}));
        let mut j2 = j.clone();
        j2.push(rec("Bash", "sleep 5", 1));
        j2.push(rec("Bash", "sleep 5", 1));
        assert_eq!(detect(&j, &c, &s), None);
        let sleep = bash("sleep 5");
        assert!(sleep.is_sleep);
        let same = vec![
            Record {
                cmd_fp: sleep.cmd_fp,
                ..rec("Bash", "", 1)
            };
            6
        ];
        assert_eq!(detect(&same, &sleep, &s), None);
    }

    #[test]
    fn same_error_warns_at_3_stops_at_4() {
        let s = SchedSettings::default();
        let j = |n: usize| -> Vec<Record> {
            (0..n)
                .map(|i| err_rec("Bash", &format!("c{i}"), 9))
                .collect()
        };
        let c = bash("other");
        assert_eq!(detect(&j(2), &c, &s), None);
        assert_eq!(
            st(detect(&j(3), &c, &s)),
            Some((Status::Warned, "same error 3 times in a row".into()))
        );
        assert_eq!(
            st(detect(&j(4), &c, &s)),
            Some((Status::Stopped, "same error 4 times in a row".into()))
        );
    }

    #[test]
    fn different_errors_reset_the_count() {
        let s = SchedSettings::default();
        let j = vec![
            err_rec("Bash", "a", 1),
            err_rec("Bash", "b", 1),
            err_rec("Bash", "c", 2),
            err_rec("Bash", "d", 1),
            err_rec("Bash", "e", 1),
        ];
        assert_eq!(detect(&j, &bash("z"), &s), None);
    }

    #[test]
    fn transparent_read_does_not_break_error_streak() {
        let s = SchedSettings::default();
        let j = vec![
            err_rec("Bash", "make", 5),
            rec("Read", "f", 1),
            err_rec("Bash", "make", 5),
            rec("Read", "g", 2),
            err_rec("Bash", "make", 5),
        ];
        assert_eq!(
            st(detect(&j, &bash("other"), &s)),
            Some((Status::Warned, "same error 3 times in a row".into()))
        );
    }

    #[test]
    fn ping_pong_warns_at_2_stops_at_3() {
        let s = SchedSettings::default();
        let j = vec![edit("/a/b/lib.rs", "x", "y"), edit("/a/b/lib.rs", "y", "x")];
        assert_eq!(detect(&j, &edit_call("/a/b/lib.rs", "z", "q"), &s), None);
        assert_eq!(
            st(detect(&j, &edit_call("/a/b/lib.rs", "x", "y"), &s)),
            Some((Status::Warned, "edit of lib.rs undone 2 times".into()))
        );
        let mut j3 = j.clone();
        j3.push(edit("/a/b/lib.rs", "x", "y"));
        assert_eq!(
            st(detect(&j3, &edit_call("/a/b/lib.rs", "y", "x"), &s)),
            Some((Status::Stopped, "edit of lib.rs undone 3 times".into()))
        );
        // Other file does not count.
        assert_eq!(detect(&j, &edit_call("/a/other.rs", "x", "y"), &s), None);
    }

    #[test]
    fn write_then_deletions_is_not_ping_pong() {
        let s = SchedSettings::default();
        let j = vec![
            edit("/a/f.rs", "", "contents"),
            edit("/a/f.rs", "block1", ""),
            edit("/a/f.rs", "block2", ""),
        ];
        assert_eq!(detect(&j, &edit_call("/a/f.rs", "block3", ""), &s), None);
        let mut j4 = j.clone();
        j4.push(edit("/a/f.rs", "block3", ""));
        assert_eq!(detect(&j4, &edit_call("/a/f.rs", "block4", ""), &s), None);
    }

    #[test]
    fn failed_edits_are_not_reverts() {
        let s = SchedSettings::default();
        let failed = |file: &str, old: &str, new: &str| Record {
            err: true,
            err_fp: Some(3),
            ..edit(file, old, new)
        };
        // Edit fails, the agent retries the inverse/same edits: no revert.
        let j = vec![
            failed("/a/f.rs", "x", "y"),
            edit("/a/f.rs", "y", "x"),
            failed("/a/f.rs", "x", "y"),
        ];
        assert_eq!(detect(&j, &edit_call("/a/f.rs", "y", "x"), &s), None);
    }

    #[test]
    fn worst_rule_wins() {
        let s = SchedSettings::default();
        // 3 same errors (warned) + same command x5 (stopped).
        let mut j = vec![rec("Bash", "make", 5); 2];
        j.extend((0..2).map(|_| Record {
            err: true,
            err_fp: Some(5),
            ..rec("Bash", "make", 5)
        }));
        let v = detect(&j, &bash("make"), &s).unwrap();
        assert_eq!(v.status, Status::Stopped);
        assert_eq!(v.reason, "same command 5 times in a row");
        // Tie keeps the first rule: error 3 vs command 3 -> error.
        let t = vec![
            err_rec("Bash", "make", 5),
            err_rec("Bash", "make", 5),
            err_rec("Bash", "make", 5),
        ];
        let v = detect(&t, &bash("make"), &s).unwrap();
        assert_eq!(v.reason, "same error 3 times in a row");
    }
}
