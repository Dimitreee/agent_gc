//! Incremental reader for a Claude Code transcript (JSONL): context size,
//! model, activity, compactions and unanswered tool calls.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

/// How much of the file's end the first frame reads.
pub const TAIL_BYTES: u64 = 256 * 1024;

/// History older than this (relative to the newest entry) is dropped.
const HISTORY_WINDOW_MINUTES: i64 = 60;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscriptStats {
    pub ctx_tokens: Option<u32>,
    pub model: Option<String>,
    pub last_activity: Option<DateTime<Utc>>,
    /// `None` until counted (see `TranscriptReader::count_compactions_full`).
    pub compactions: Option<u32>,
    /// The latest model reply has a `tool_use` with no `tool_result` after it.
    pub dangling_tool_use: bool,
    /// Ids of `tool_use` calls that spawn agents (tool `Agent`, older `Task`).
    pub spawned: HashSet<String>,
    /// (reply time, context tokens) for the last hour.
    pub history: Vec<(DateTime<Utc>, u32)>,
}

pub struct TranscriptReader {
    path: PathBuf,
    /// Bytes of the file consumed so far, including an unfinished last line.
    offset: u64,
    /// Bytes of a last line that has no newline yet.
    pending: Vec<u8>,
    /// `tool_use` ids of the latest model reply still without a result.
    open_tool_ids: HashSet<String>,
    /// `message.id` of the latest assistant line; one reply spans several lines.
    last_message_id: Option<String>,
    stats: TranscriptStats,
}

fn is_compaction(v: &Value) -> bool {
    // One /compact writes a compact_boundary line and an isCompactSummary line;
    // only the system line is counted.
    v["type"] == "system" && v["subtype"].as_str().is_some_and(|s| s.contains("compact"))
}

impl TranscriptReader {
    /// First frame: only the last `TAIL_BYTES` of the file are read.
    pub fn open(path: PathBuf) -> TranscriptReader {
        let mut r = TranscriptReader {
            path,
            offset: 0,
            pending: Vec::new(),
            open_tool_ids: HashSet::new(),
            last_message_id: None,
            stats: TranscriptStats::default(),
        };
        r.read_from_tail();
        r
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Reads only what was appended since the last call.
    pub fn refresh(&mut self) -> &TranscriptStats {
        let len = std::fs::metadata(&self.path).map(|m| m.len());
        match len {
            Ok(len) if len < self.offset => self.read_from_tail(),
            Ok(len) if len > self.offset => self.read_new(self.offset, false),
            _ => {}
        }
        &self.stats
    }

    /// Streams the whole file once and counts compaction markers.
    pub fn count_compactions_full(&self) -> u32 {
        let Ok(f) = File::open(&self.path) else {
            return 0;
        };
        BufReader::new(f)
            .split(b'\n')
            .map_while(|l| l.ok())
            .filter(|l| {
                let text = String::from_utf8_lossy(l);
                text.contains("compact")
                    && serde_json::from_str::<Value>(&text).is_ok_and(|v| is_compaction(&v))
            })
            .count() as u32
    }

    pub fn set_compactions(&mut self, n: u32) {
        self.stats.compactions = Some(n);
    }

    fn read_from_tail(&mut self) {
        self.stats = TranscriptStats::default();
        self.open_tool_ids.clear();
        self.last_message_id = None;
        self.pending.clear();
        let Ok(len) = std::fs::metadata(&self.path).map(|m| m.len()) else {
            self.offset = 0;
            return;
        };
        let start = len.saturating_sub(TAIL_BYTES);
        self.offset = start;
        // A read that starts mid-file begins inside a line: drop that line.
        self.read_new(start, start > 0);
    }

    fn read_new(&mut self, from: u64, drop_first_line: bool) {
        let Ok(mut f) = File::open(&self.path) else {
            return;
        };
        if f.seek(SeekFrom::Start(from)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() {
            return;
        }
        self.offset = from + buf.len() as u64;
        let mut data = std::mem::take(&mut self.pending);
        data.extend_from_slice(&buf);
        let mut rest: &[u8] = &data;
        if drop_first_line {
            match rest.iter().position(|&b| b == b'\n') {
                Some(i) => rest = &rest[i + 1..],
                None => rest = &[],
            }
        }
        while let Some(i) = rest.iter().position(|&b| b == b'\n') {
            self.apply_line(&rest[..i]);
            rest = &rest[i + 1..];
        }
        self.pending = rest.to_vec();
    }

    fn apply_line(&mut self, line: &[u8]) {
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let ts = v["timestamp"]
            .as_str()
            .and_then(|t| t.parse::<DateTime<Utc>>().ok());
        if let Some(t) = ts {
            if self.stats.last_activity.is_none_or(|l| t > l) {
                self.stats.last_activity = Some(t);
            }
        }
        if is_compaction(&v) {
            if let Some(n) = self.stats.compactions.as_mut() {
                *n += 1;
            }
        }
        match v["type"].as_str() {
            Some("assistant") => self.apply_assistant(&v, ts),
            Some("user") => {
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_result" {
                        if let Some(id) = block["tool_use_id"].as_str() {
                            self.open_tool_ids.remove(id);
                        }
                    }
                }
            }
            _ => {}
        }
        self.stats.dangling_tool_use = !self.open_tool_ids.is_empty();
    }

    fn apply_assistant(&mut self, v: &Value, ts: Option<DateTime<Utc>>) {
        let msg = &v["message"];
        let id = msg["id"].as_str().map(String::from);
        if id.is_none() || id != self.last_message_id {
            self.open_tool_ids.clear();
        }
        self.last_message_id = id;
        for block in msg["content"].as_array().into_iter().flatten() {
            if block["type"] != "tool_use" {
                continue;
            }
            let Some(id) = block["id"].as_str() else {
                continue;
            };
            self.open_tool_ids.insert(id.to_string());
            if matches!(block["name"].as_str(), Some("Agent" | "Task")) {
                self.stats.spawned.insert(id.to_string());
            }
        }
        let Some(model) = msg["model"].as_str().filter(|m| *m != "<synthetic>") else {
            return;
        };
        let usage = &msg["usage"];
        if !usage.is_object() {
            return;
        }
        let field = |k: &str| usage[k].as_u64().unwrap_or(0);
        let ctx = (field("input_tokens")
            + field("cache_read_input_tokens")
            + field("cache_creation_input_tokens"))
        .min(u32::MAX as u64) as u32;
        self.stats.model = Some(model.to_string());
        self.stats.ctx_tokens = Some(ctx);
        if let Some(t) = ts {
            self.stats.history.push((t, ctx));
            if let Some(newest) = self.stats.history.iter().map(|(t, _)| *t).max() {
                let cutoff = newest - Duration::minutes(HISTORY_WINDOW_MINUTES);
                self.stats.history.retain(|(t, _)| *t >= cutoff);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn assistant(model: &str, input: u32, cache_read: u32, cache_creation: u32) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"2026-12-01T10:00:00.000Z","message":{{"model":"{model}","content":[],"usage":{{"input_tokens":{input},"cache_read_input_tokens":{cache_read},"cache_creation_input_tokens":{cache_creation},"output_tokens":3}}}}}}"#
        )
    }

    fn tool_use(name: &str, id: &str) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"2026-12-01T10:00:00.000Z","message":{{"model":"claude-opus-5-5","content":[{{"type":"tool_use","id":"{id}","name":"{name}","input":{{}}}}],"usage":{{"input_tokens":1,"output_tokens":1}}}}}}"#
        )
    }

    fn tool_result(id: &str) -> String {
        format!(
            r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","content":"ok"}}]}}}}"#
        )
    }

    fn write_lines(path: &std::path::Path, lines: &[String]) {
        let mut s = lines.join("\n");
        s.push('\n');
        std::fs::write(path, s).unwrap();
    }

    fn append(path: &std::path::Path, text: &str) {
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    fn fixture(lines: &[String]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        write_lines(&p, lines);
        (dir, p)
    }

    #[test]
    fn ctx_is_sum_of_last_usage() {
        let (_d, p) = fixture(&[
            assistant("claude-opus-5-5", 1, 2, 3),
            assistant("claude-opus-5-5", 10, 1000, 5),
        ]);
        let mut r = TranscriptReader::open(p);
        let s = r.refresh();
        assert_eq!(s.ctx_tokens, Some(1015));
        assert_eq!(s.model.as_deref(), Some("claude-opus-5-5"));
        assert!(s.last_activity.is_some());
    }

    #[test]
    fn synthetic_model_is_ignored() {
        let (_d, p) = fixture(&[
            assistant("claude-opus-5-5", 10, 1000, 5),
            assistant("<synthetic>", 0, 0, 0),
        ]);
        let r = TranscriptReader::open(p);
        assert_eq!(r.stats.ctx_tokens, Some(1015));
        assert_eq!(r.stats.model.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn refresh_reads_only_appended() {
        let (_d, p) = fixture(&[assistant("m", 1, 1, 1)]);
        let mut r = TranscriptReader::open(p.clone());
        assert_eq!(r.stats.ctx_tokens, Some(3));
        let before = r.offset();
        let line = format!("{}\n", assistant("m", 100, 0, 0));
        append(&p, &line);
        assert_eq!(r.refresh().ctx_tokens, Some(100));
        assert_eq!(r.offset(), before + line.len() as u64);
    }

    #[test]
    fn partial_last_line_is_kept_for_next_refresh() {
        let (_d, p) = fixture(&[assistant("m", 1, 1, 1)]);
        let mut r = TranscriptReader::open(p.clone());
        let full = assistant("m", 100, 0, 0);
        let (a, b) = full.split_at(full.len() / 2);
        append(&p, a);
        assert_eq!(r.refresh().ctx_tokens, Some(3));
        append(&p, &format!("{b}\n"));
        assert_eq!(r.refresh().ctx_tokens, Some(100));
    }

    #[test]
    fn first_frame_reads_tail_only() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("big.jsonl");
        let mut f = File::create(&p).unwrap();
        let junk = format!("{{\"type\":\"user\",\"pad\":\"{}\"}}\n", "x".repeat(990));
        for _ in 0..5200 {
            f.write_all(junk.as_bytes()).unwrap();
        }
        writeln!(f, "{}", assistant("m", 7, 8, 9)).unwrap();
        drop(f);
        let r = TranscriptReader::open(p);
        assert_eq!(r.stats.ctx_tokens, Some(24));
        assert_eq!(r.stats.compactions, None);
    }

    #[test]
    fn dangling_tool_use_detected() {
        let (_d, p) = fixture(&[tool_use("Bash", "t1")]);
        let mut r = TranscriptReader::open(p.clone());
        assert!(r.stats.dangling_tool_use);
        append(&p, &format!("{}\n", tool_result("t1")));
        assert!(!r.refresh().dangling_tool_use);
    }

    #[test]
    fn spawned_collects_agent_tool_use_ids() {
        let (_d, p) = fixture(&[
            tool_use("Agent", "toolu_X"),
            tool_use("Task", "toolu_Y"),
            tool_use("Bash", "toolu_Z"),
        ]);
        let r = TranscriptReader::open(p);
        let expect: HashSet<String> = ["toolu_X", "toolu_Y"].map(String::from).into();
        assert_eq!(r.stats.spawned, expect);
    }

    #[test]
    fn full_pass_counts_compactions() {
        let boundary = r#"{"type":"system","subtype":"compact_boundary"}"#;
        let summary = r#"{"type":"user","isCompactSummary":true,"message":{"content":"s"}}"#;
        let (_d, p) = fixture(&[
            assistant("m", 1, 1, 1),
            boundary.into(),
            summary.into(),
            r#"{"type":"system","subtype":"info"}"#.into(),
            boundary.into(),
            summary.into(),
        ]);
        let mut r = TranscriptReader::open(p);
        assert_eq!(r.count_compactions_full(), 2);
        r.set_compactions(2);
        assert_eq!(r.stats.compactions, Some(2));
    }

    #[test]
    fn compact_summary_line_alone_is_not_counted() {
        let (_d, p) = fixture(&[
            r#"{"type":"user","isCompactSummary":true,"message":{"content":"s"}}"#.into(),
        ]);
        let mut r = TranscriptReader::open(p.clone());
        assert_eq!(r.count_compactions_full(), 0);
        r.set_compactions(0);
        append(&p, "{\"type\":\"user\",\"isCompactSummary\":true}\n");
        assert_eq!(r.refresh().compactions, Some(0));
    }

    #[test]
    fn parallel_tool_calls_split_across_lines() {
        let line = |id: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"id":"msg_1","model":"m","content":[{{"type":"tool_use","id":"{id}","name":"Bash","input":{{}}}}],"usage":{{"input_tokens":1}}}}}}"#
            )
        };
        let (_d, p) = fixture(&[line("t1"), line("t2"), tool_result("t2")]);
        let mut r = TranscriptReader::open(p.clone());
        assert!(r.stats.dangling_tool_use);
        append(&p, &format!("{}\n", tool_result("t1")));
        assert!(!r.refresh().dangling_tool_use);
    }

    #[test]
    fn history_is_bounded_to_last_hour() {
        let line = |ts: &str| {
            format!(
                r#"{{"type":"assistant","timestamp":"{ts}","message":{{"model":"m","content":[],"usage":{{"input_tokens":5}}}}}}"#
            )
        };
        let (_d, p) = fixture(&[
            line("2026-12-01T08:00:00Z"),
            line("2026-12-01T09:30:00Z"),
            line("2026-12-01T10:00:00Z"),
        ]);
        let r = TranscriptReader::open(p);
        assert_eq!(r.stats.history.len(), 2);
    }

    #[test]
    fn rewritten_smaller_file_is_reread() {
        let (_d, p) = fixture(&[assistant("m", 1, 1, 1), assistant("m", 2, 2, 2)]);
        let mut r = TranscriptReader::open(p.clone());
        write_lines(&p, &[assistant("m", 9, 0, 0)]);
        assert_eq!(r.refresh().ctx_tokens, Some(9));
    }
}
