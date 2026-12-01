//! Incremental reader for a Claude Code transcript (JSONL): context size,
//! model, activity, compactions and unanswered tool calls.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

/// How much of the file's end the first frame reads.
pub const TAIL_BYTES: u64 = 256 * 1024;
/// The first frame stops widening its window here.
pub const MAX_TAIL_BYTES: u64 = 16 * 1024 * 1024;

/// History older than this (relative to the newest entry) is dropped.
const HISTORY_WINDOW_MINUTES: i64 = 60;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscriptStats {
    pub ctx_tokens: Option<u32>,
    pub model: Option<String>,
    pub last_activity: Option<DateTime<Utc>>,
    /// `None` until counted (see `count_compactions_until`).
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
    /// Byte offset where this reader's own reading began; the bytes before it
    /// are counted by `count_compactions_until` in the background.
    head_end: u64,
    /// Compactions in the bytes before `head_end`, once counted.
    head: Option<u32>,
    /// Compactions read by this reader itself since `head_end`.
    incremental: u32,
    /// Bumped every time the reader starts over (open, shrunk file).
    generation: u64,
    /// First window and widening cap of the first frame.
    tail: u64,
    max_tail: u64,
}

fn is_compaction(v: &Value) -> bool {
    // One /compact writes a compact_boundary line and an isCompactSummary line;
    // only the system line is counted.
    v["type"] == "system" && v["subtype"].as_str().is_some_and(|s| s.contains("compact"))
}

impl TranscriptReader {
    /// First frame: the end of the file is read in growing windows (256 KB,
    /// 512 KB, ...) until one holds a model reply with usage, at most
    /// `MAX_TAIL_BYTES`.
    pub fn open(path: PathBuf) -> TranscriptReader {
        Self::open_with(path, TAIL_BYTES, MAX_TAIL_BYTES)
    }

    fn open_with(path: PathBuf, tail: u64, max_tail: u64) -> TranscriptReader {
        let mut r = TranscriptReader {
            path,
            offset: 0,
            pending: Vec::new(),
            open_tool_ids: HashSet::new(),
            last_message_id: None,
            stats: TranscriptStats::default(),
            head_end: 0,
            head: None,
            incremental: 0,
            generation: 0,
            tail,
            max_tail,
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

    pub fn head_end(&self) -> u64 {
        self.head_end
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Applies the count of `[0, head_end)` made for `generation`; a result
    /// from before a reset is dropped (returns false).
    pub fn set_head_compactions(&mut self, generation: u64, n: u32) -> bool {
        if generation != self.generation {
            return false;
        }
        self.head = Some(n);
        self.stats.compactions = Some(n + self.incremental);
        true
    }

    fn read_from_tail(&mut self) {
        self.generation += 1;
        let len = std::fs::metadata(&self.path).map(|m| m.len()).ok();
        let mut window = self.tail;
        loop {
            self.stats = TranscriptStats::default();
            self.head = None;
            self.incremental = 0;
            self.head_end = 0;
            self.open_tool_ids.clear();
            self.last_message_id = None;
            self.pending.clear();
            let Some(len) = len else {
                self.offset = 0;
                return;
            };
            let start = len.saturating_sub(window);
            self.offset = start;
            self.head_end = start;
            // A read that starts mid-file begins inside a line: drop that line.
            self.read_new(start, start > 0);
            if self.stats.ctx_tokens.is_some() || start == 0 || window >= self.max_tail {
                return;
            }
            window = (window * 2).min(self.max_tail);
        }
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
            let skip = rest
                .iter()
                .position(|&b| b == b'\n')
                .map_or(rest.len(), |i| i + 1);
            rest = &rest[skip..];
            // The head count stops where the first line parsed here begins.
            self.head_end = from + skip as u64;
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
            self.incremental += 1;
            if let Some(head) = self.head {
                self.stats.compactions = Some(head + self.incremental);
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

/// Counts compaction markers in the first `end` bytes of the file.
pub fn count_compactions_until(path: &Path, end: u64) -> u32 {
    let Ok(f) = File::open(path) else {
        return 0;
    };
    BufReader::new(f.take(end))
        .split(b'\n')
        .map_while(|l| l.ok())
        .filter(|l| {
            let text = String::from_utf8_lossy(l);
            text.contains("compact")
                && serde_json::from_str::<Value>(&text).is_ok_and(|v| is_compaction(&v))
        })
        .count() as u32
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

    const BOUNDARY: &str = r#"{"type":"system","subtype":"compact_boundary"}"#;
    const SUMMARY: &str = r#"{"type":"user","isCompactSummary":true,"message":{"content":"s"}}"#;

    /// A file whose first compaction lies before the tail window.
    fn big_fixture() -> (tempfile::TempDir, PathBuf) {
        let mut lines = vec![BOUNDARY.to_string(), SUMMARY.to_string()];
        let pad = assistant("m", 1, 1, 1);
        lines.extend(std::iter::repeat_n(
            pad,
            (TAIL_BYTES as usize * 2) / 200 + 10,
        ));
        lines.push(BOUNDARY.to_string());
        fixture(&lines)
    }

    fn user_lines(n: usize) -> Vec<String> {
        let pad = "x".repeat(900);
        (0..n)
            .map(|_| format!(r#"{{"type":"user","message":{{"content":"{pad}"}}}}"#))
            .collect()
    }

    #[test]
    fn first_frame_finds_usage_far_before_eof() {
        let mut lines = vec![assistant("m", 777, 0, 0)];
        lines.extend(user_lines(450)); // about 400 KB
        let (_d, p) = fixture(&lines);
        assert!(std::fs::metadata(&p).unwrap().len() > 2 * TAIL_BYTES / 2 + 100_000);
        let r = TranscriptReader::open(p);
        assert_eq!(r.stats.ctx_tokens, Some(777));
    }

    #[test]
    fn first_frame_gives_up_at_cap() {
        let (_d, p) = fixture(&user_lines(300)); // about 270 KB, no usage
        let len = std::fs::metadata(&p).unwrap().len();
        let (tail, max) = (20_000, 80_000);
        assert!(len > max);
        let r = TranscriptReader::open_with(p, tail, max);
        assert_eq!(r.stats.ctx_tokens, None);
        assert!(r.head_end() >= len - max);
        assert!(r.head_end() < len);
    }

    #[test]
    fn head_count_stops_where_the_reader_begins() {
        let (_d, p) = big_fixture();
        let r = TranscriptReader::open(p.clone());
        assert!(r.head_end() > 0);
        assert_eq!(count_compactions_until(&p, r.head_end()), 1);
        assert_eq!(r.stats.compactions, None);
    }

    #[test]
    fn compaction_appended_during_pending_count_is_counted_once() {
        let (_d, p) = big_fixture();
        let mut r = TranscriptReader::open(p.clone());
        let g = r.generation();
        let head = count_compactions_until(&p, r.head_end());
        // appended after the background count started, read before it lands
        append(&p, &format!("{BOUNDARY}\n"));
        assert_eq!(r.refresh().compactions, None);
        assert!(r.set_head_compactions(g, head));
        // 1 in the head, 1 in the tail, 1 appended
        assert_eq!(r.refresh().compactions, Some(3));
        append(&p, &format!("{BOUNDARY}\n"));
        assert_eq!(r.refresh().compactions, Some(4));
    }

    #[test]
    fn result_from_before_a_shrink_is_discarded() {
        let (_d, p) = big_fixture();
        let mut r = TranscriptReader::open(p.clone());
        let g = r.generation();
        write_lines(&p, &[assistant("m", 1, 1, 1)]);
        assert_eq!(r.refresh().compactions, None);
        assert_ne!(r.generation(), g);
        assert!(!r.set_head_compactions(g, 1));
        assert_eq!(r.refresh().compactions, None);
        assert!(r.set_head_compactions(r.generation(), 0));
        assert_eq!(r.refresh().compactions, Some(0));
    }

    #[test]
    fn compact_summary_line_alone_is_not_counted() {
        let (_d, p) = fixture(&[SUMMARY.into()]);
        let mut r = TranscriptReader::open(p.clone());
        assert_eq!(count_compactions_until(&p, r.head_end()), 0);
        let g = r.generation();
        r.set_head_compactions(g, 0);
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
