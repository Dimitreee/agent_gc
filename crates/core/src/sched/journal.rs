//! Per-agent journal of tool calls: hashes only, never command or output text.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::fp::{fp, norm_cmd, norm_text};
use crate::config_edit::write_atomic;

const MAX_LINES: usize = 50;
const STALE_AFTER: Duration = Duration::from_secs(24 * 3600);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct EditRec {
    pub file: String,
    pub old_fp: u64,
    pub new_fp: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Record {
    pub ts: DateTime<Utc>,
    pub tool: String,
    pub cmd_fp: u64,
    pub res_fp: u64,
    pub err: bool,
    pub err_fp: Option<u64>,
    pub edit: Option<EditRec>,
}

fn str_field<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn is_failure(resp: &Value) -> bool {
    if resp.get("is_error").and_then(Value::as_bool) == Some(true)
        || resp.get("interrupted").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    ["exit_code", "returncode"]
        .iter()
        .filter_map(|k| resp.get(*k).and_then(Value::as_i64))
        .any(|c| c != 0)
}

fn stringify(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn edit_rec(tool: &str, input: &Value) -> Option<EditRec> {
    let file = input.get("file_path")?.as_str()?.to_string();
    let (old, new) = match tool {
        "Edit" => (
            str_field(input, "old_string"),
            str_field(input, "new_string"),
        ),
        "MultiEdit" => {
            let first = input.get("edits")?.as_array()?.first()?;
            (
                str_field(first, "old_string"),
                str_field(first, "new_string"),
            )
        }
        "Write" => ("", str_field(input, "content")),
        _ => return None,
    };
    Some(EditRec {
        file,
        old_fp: fp(old),
        new_fp: fp(new),
    })
}

/// The journal line for a PostToolUse hook input; `None` without `tool_name`.
pub fn record_from_post(input: &Value, now: DateTime<Utc>) -> Option<Record> {
    let tool = input.get("tool_name")?.as_str()?;
    let tool_input = input.get("tool_input").unwrap_or(&Value::Null);
    let resp = input.get("tool_response").unwrap_or(&Value::Null);
    let err = is_failure(resp);
    let res_text = stringify(resp);
    let err_fp = err.then(|| {
        let stderr = str_field(resp, "stderr");
        let text = if stderr.is_empty() { &res_text } else { stderr };
        fp(&norm_text(text))
    });
    Some(Record {
        ts: now,
        tool: tool.to_string(),
        cmd_fp: fp(&norm_cmd(tool, tool_input)),
        res_fp: fp(&norm_text(&res_text)),
        err,
        err_fp,
        edit: edit_rec(tool, tool_input),
    })
}

/// `agent_id` inside a subagent, `main` otherwise.
pub fn agent_key(input: &Value) -> String {
    input
        .get("agent_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("main")
        .to_string()
}

pub fn journal_path(dir: &Path, session: &str, agent: &str) -> PathBuf {
    dir.join(session).join(format!("{agent}.jsonl"))
}

/// Append one line (a single `write` on an `O_APPEND` file), then keep the
/// last 50 lines. An append lost to a concurrent trim is acceptable.
pub fn append(path: &Path, rec: &Record) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut line = serde_json::to_vec(rec)?;
    line.push(b'\n');
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(&line)?;
    let text = std::fs::read_to_string(path)?;
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() > MAX_LINES {
        let mut kept = lines[lines.len() - MAX_LINES..].join("\n");
        kept.push('\n');
        write_atomic(path, kept.as_bytes())?;
    }
    Ok(())
}

/// The last `n` readable records, oldest first; broken lines are skipped.
pub fn tail(path: &Path, n: usize) -> Vec<Record> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let all: Vec<Record> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let skip = all.len().saturating_sub(n);
    all.into_iter().skip(skip).collect()
}

/// Remove session folders that are not live and untouched for over 24 h.
pub fn prune_stale(dir: &Path, live_sessions: &HashSet<String>, now: DateTime<Utc>) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = std::time::SystemTime::from(now);
    let mut removed = 0;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if live_sessions.contains(&name) {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        let Ok(mtime) = meta.modified() else { continue };
        let stale = now.duration_since(mtime).is_ok_and(|age| age > STALE_AFTER);
        if meta.is_dir() && stale && std::fs::remove_dir_all(e.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn rec(i: u64) -> Record {
        Record {
            ts: Utc::now(),
            tool: "Bash".into(),
            cmd_fp: i,
            res_fp: i,
            err: false,
            err_fp: None,
            edit: None,
        }
    }

    #[test]
    fn bash_nonzero_exit_is_error() {
        let input = json!({"tool_name":"Bash","tool_input":{"command":"false"},
            "tool_response":{"stdout":"","stderr":"boom 42","exit_code":1}});
        let r = record_from_post(&input, Utc::now()).unwrap();
        assert!(r.err);
        assert_eq!(r.err_fp, Some(fp(&norm_text("boom 42"))));
        assert_eq!(r.cmd_fp, fp(&norm_cmd("Bash", &json!({"command":"false"}))));
        let ok = json!({"tool_name":"Bash","tool_input":{"command":"true"},
            "tool_response":{"stdout":"hi","stderr":"","interrupted":false}});
        let r = record_from_post(&ok, Utc::now()).unwrap();
        assert!(!r.err && r.err_fp.is_none());
        let intr = json!({"tool_name":"Bash","tool_input":{"command":"sleep 9"},
            "tool_response":{"stdout":"","stderr":"","interrupted":true}});
        assert!(record_from_post(&intr, Utc::now()).unwrap().err);
        assert!(record_from_post(&json!({}), Utc::now()).is_none());
        let unk =
            json!({"tool_name":"Read","tool_input":{"file_path":"/a"},"tool_response":"text"});
        assert!(!record_from_post(&unk, Utc::now()).unwrap().err);
    }

    #[test]
    fn edit_record_has_old_and_new_fp() {
        let e = json!({"tool_name":"Edit","tool_input":{"file_path":"/a.rs","old_string":"x","new_string":"y"},"tool_response":{}});
        let r = record_from_post(&e, Utc::now()).unwrap();
        let ed = r.edit.unwrap();
        assert_eq!(
            (ed.file.as_str(), ed.old_fp, ed.new_fp),
            ("/a.rs", fp("x"), fp("y"))
        );
        let m = json!({"tool_name":"MultiEdit","tool_input":{"file_path":"/b","edits":[{"old_string":"1","new_string":"2"},{"old_string":"3","new_string":"4"}]},"tool_response":{}});
        let ed = record_from_post(&m, Utc::now()).unwrap().edit.unwrap();
        assert_eq!((ed.old_fp, ed.new_fp), (fp("1"), fp("2")));
        let w = json!({"tool_name":"Write","tool_input":{"file_path":"/c","content":"zz"},"tool_response":{}});
        let ed = record_from_post(&w, Utc::now()).unwrap().edit.unwrap();
        assert_eq!((ed.old_fp, ed.new_fp), (fp(""), fp("zz")));
        assert_eq!(agent_key(&json!({"agent_id":"a1"})), "a1");
        assert_eq!(agent_key(&json!({})), "main");
    }

    #[test]
    fn append_trims_to_50() {
        let d = tempfile::tempdir().unwrap();
        let p = journal_path(d.path(), "s", "main");
        for i in 0..60 {
            append(&p, &rec(i)).unwrap();
        }
        let all = tail(&p, 1000);
        assert_eq!(all.len(), 50);
        assert_eq!(all[0].cmd_fp, 10);
        assert_eq!(all[49].cmd_fp, 59);
        assert_eq!(tail(&p, 3).len(), 3);
        assert_eq!(tail(&p, 3)[2].cmd_fp, 59);
    }

    #[test]
    fn tail_skips_broken_lines() {
        let d = tempfile::tempdir().unwrap();
        let p = journal_path(d.path(), "s", "main");
        append(&p, &rec(1)).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"{garbage\n")
            .unwrap();
        append(&p, &rec(2)).unwrap();
        let t = tail(&p, 10);
        assert_eq!(t.iter().map(|r| r.cmd_fp).collect::<Vec<_>>(), vec![1, 2]);
        assert!(tail(&d.path().join("none.jsonl"), 5).is_empty());
    }

    #[test]
    fn concurrent_appends_never_corrupt() {
        let d = tempfile::tempdir().unwrap();
        let p = Arc::new(journal_path(d.path(), "s", "main"));
        let hs: Vec<_> = (0..8)
            .map(|t| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for i in 0..20 {
                        append(&p, &rec(t * 100 + i)).unwrap();
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        let text = std::fs::read_to_string(&*p).unwrap();
        let mut n = 0;
        for line in text.lines() {
            serde_json::from_str::<Record>(line).expect("every line parses");
            n += 1;
        }
        assert!(n <= 50 && n > 0);
    }

    #[test]
    fn prune_keeps_live_and_recent() {
        let d = tempfile::tempdir().unwrap();
        for s in ["live", "recent", "old"] {
            std::fs::create_dir_all(d.path().join(s)).unwrap();
        }
        let live: HashSet<String> = ["live".to_string()].into();
        let later = Utc::now() + chrono::Duration::hours(30);
        // All three are fresh now: nothing goes.
        assert_eq!(prune_stale(d.path(), &live, Utc::now()), 0);
        // 30 h on: only the non-live ones go.
        assert_eq!(prune_stale(d.path(), &live, later), 2);
        assert!(d.path().join("live").exists());
        assert!(!d.path().join("old").exists());
    }
}
