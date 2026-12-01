//! Incremental reader for a Claude Code transcript (JSONL): context size,
//! model, activity, compactions and unanswered tool calls.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::Value;

/// How much of the file's end the first frame reads.
pub const TAIL_BYTES: u64 = 256 * 1024;
/// The first frame stops widening its window here.
pub const MAX_TAIL_BYTES: u64 = 16 * 1024 * 1024;

/// History older than this (relative to the newest entry) is dropped.
const HISTORY_WINDOW_MINUTES: i64 = 60;

/// Entries of `usage_log` older than this (relative to the newest) are dropped.
pub const USAGE_KEEP: Duration = Duration::hours(7);
/// The first frame keeps widening until the parsed lines span this much.
const FIRST_OPEN_SPAN: Duration = Duration::hours(5);

/// Weighted token cost of one reply, from its `usage` object.
pub fn weight(u: &Value) -> f64 {
    let f = |k: &str| u[k].as_f64().unwrap_or(0.0);
    f("input_tokens")
        + 1.25 * f("cache_creation_input_tokens")
        + 0.1 * f("cache_read_input_tokens")
        + 5.0 * f("output_tokens")
}

/// A `tool_use` of the latest reply that has no result yet.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct PendingTool {
    pub name: String,
    pub summary: String,
    pub at: DateTime<Utc>,
    pub id: String,
}

fn tool_summary(name: &str, input: &Value) -> String {
    let key = match name {
        "Bash" => "command",
        "Edit" | "Write" | "Read" => "file_path",
        "WebFetch" => "url",
        "Agent" | "Task" => "description",
        _ => return String::new(),
    };
    input[key].as_str().unwrap_or("").chars().take(60).collect()
}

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
    /// (reply time, weighted tokens), one entry per assistant message id,
    /// the last `USAGE_KEEP` kept.
    pub usage_log: Vec<(DateTime<Utc>, f64)>,
    /// The open `tool_use` of the latest reply (the first one if several).
    pub pending_tool: Option<PendingTool>,
}

pub struct TranscriptReader {
    path: PathBuf,
    /// Bytes of the file consumed so far, including an unfinished last line.
    offset: u64,
    /// Bytes of a last line that has no newline yet.
    pending: Vec<u8>,
    /// `tool_use` calls of the latest model reply still without a result.
    open_tools: Vec<PendingTool>,
    /// `message.id` of the latest reply written to `usage_log`.
    last_logged_id: Option<String>,
    /// Oldest timestamp parsed since the last reset.
    oldest_ts: Option<DateTime<Utc>>,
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
    /// The first frame widens until the parsed lines span at least this.
    span: Duration,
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
        Self::open_spanning(path, TAIL_BYTES, MAX_TAIL_BYTES, FIRST_OPEN_SPAN)
    }

    /// Without a required time span: widens only until a reply with usage.
    #[cfg(test)]
    fn open_with(path: PathBuf, tail: u64, max_tail: u64) -> TranscriptReader {
        Self::open_spanning(path, tail, max_tail, Duration::zero())
    }

    fn open_spanning(path: PathBuf, tail: u64, max_tail: u64, span: Duration) -> TranscriptReader {
        let mut r = TranscriptReader {
            path,
            offset: 0,
            pending: Vec::new(),
            open_tools: Vec::new(),
            last_logged_id: None,
            oldest_ts: None,
            last_message_id: None,
            stats: TranscriptStats::default(),
            head_end: 0,
            head: None,
            incremental: 0,
            generation: 0,
            tail,
            max_tail,
            span,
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

    /// Weighted tokens of the replies at or after `t` (within the kept log).
    pub fn weight_since(&self, t: DateTime<Utc>) -> f64 {
        self.stats
            .usage_log
            .iter()
            .filter(|(at, _)| *at >= t)
            .map(|(_, w)| w)
            .sum()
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
            self.open_tools.clear();
            self.last_logged_id = None;
            self.oldest_ts = None;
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
            let spans = matches!(
                (self.oldest_ts, self.stats.last_activity),
                (Some(o), Some(n)) if n - o >= self.span
            );
            if (self.stats.ctx_tokens.is_some() && spans) || start == 0 || window >= self.max_tail {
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
            if self.oldest_ts.is_none_or(|o| t < o) {
                self.oldest_ts = Some(t);
            }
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
                            self.open_tools.retain(|p| p.id != id);
                        }
                    }
                }
            }
            _ => {}
        }
        self.stats.dangling_tool_use = !self.open_tools.is_empty();
        self.stats.pending_tool = self.open_tools.first().cloned();
    }

    fn apply_assistant(&mut self, v: &Value, ts: Option<DateTime<Utc>>) {
        let msg = &v["message"];
        let id = msg["id"].as_str().map(String::from);
        if id.is_none() || id != self.last_message_id {
            self.open_tools.clear();
        }
        self.last_message_id = id.clone();
        for block in msg["content"].as_array().into_iter().flatten() {
            if block["type"] != "tool_use" {
                continue;
            }
            let Some(id) = block["id"].as_str() else {
                continue;
            };
            let name = block["name"].as_str().unwrap_or("");
            if !self.open_tools.iter().any(|p| p.id == id) {
                self.open_tools.push(PendingTool {
                    name: name.to_string(),
                    summary: tool_summary(name, &block["input"]),
                    at: ts
                        .or(self.stats.last_activity)
                        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH),
                    id: id.to_string(),
                });
            }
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
            // One log entry per message id: split lines repeat the usage.
            if id.is_none() || id != self.last_logged_id {
                self.last_logged_id = id;
                self.stats.usage_log.push((t, weight(usage)));
                if let Some(newest) = self.stats.usage_log.iter().map(|(t, _)| *t).max() {
                    let cutoff = newest - USAGE_KEEP;
                    self.stats.usage_log.retain(|(t, _)| *t >= cutoff);
                }
            }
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
        let r = TranscriptReader::open_with(p.clone(), TAIL_BYTES, MAX_TAIL_BYTES);
        assert!(r.head_end() > 0);
        assert_eq!(count_compactions_until(&p, r.head_end()), 1);
        assert_eq!(r.stats.compactions, None);
    }

    #[test]
    fn compaction_appended_during_pending_count_is_counted_once() {
        let (_d, p) = big_fixture();
        let mut r = TranscriptReader::open_with(p.clone(), TAIL_BYTES, MAX_TAIL_BYTES);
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
        let mut r = TranscriptReader::open_with(p.clone(), TAIL_BYTES, MAX_TAIL_BYTES);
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

    fn reply(ts: &str, msg_id: Option<&str>, input: u32, out: u32) -> String {
        let id = msg_id.map_or(String::new(), |i| format!(r#""id":"{i}","#));
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","message":{{{id}"model":"m","content":[],"usage":{{"input_tokens":{input},"output_tokens":{out}}}}}}}"#
        )
    }

    fn at(ts: &str) -> DateTime<Utc> {
        ts.parse().unwrap()
    }

    #[test]
    fn weight_uses_price_ratios() {
        let u: Value = serde_json::from_str(
            r#"{"input_tokens":100,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":10}"#,
        )
        .unwrap();
        assert_eq!(weight(&u), 375.0);
    }

    #[test]
    fn split_reply_weighed_once() {
        let (_d, p) = fixture(&[
            reply("2026-12-01T10:00:00Z", Some("msg_1"), 10, 1),
            reply("2026-12-01T10:00:01Z", Some("msg_1"), 10, 1),
            reply("2026-12-01T10:00:02Z", None, 10, 1),
            reply("2026-12-01T10:00:03Z", None, 10, 1),
            assistant("<synthetic>", 0, 0, 0),
        ]);
        let r = TranscriptReader::open(p);
        assert_eq!(r.stats.usage_log.len(), 3);
        assert_eq!(r.stats.usage_log[0].1, 15.0);
    }

    #[test]
    fn weight_since_sums_window() {
        let (_d, p) = fixture(&[
            reply("2026-12-01T04:00:00Z", None, 1, 0),
            reply("2026-12-01T06:00:00Z", None, 10, 0),
            reply("2026-12-01T09:00:00Z", None, 100, 0),
            reply("2026-12-01T10:00:00Z", None, 0, 0),
        ]);
        let r = TranscriptReader::open(p);
        // now = 10:00; entries at now-6h, now-4h, now-1h
        assert_eq!(r.weight_since(at("2026-12-01T05:00:00Z")), 110.0);
        assert_eq!(r.weight_since(at("2026-12-01T03:00:00Z")), 111.0);
    }

    #[test]
    fn usage_log_prunes_beyond_keep() {
        let (_d, p) = fixture(&[
            reply("2026-12-01T01:00:00Z", None, 1, 0),
            reply("2026-12-01T10:00:00Z", None, 1, 0),
        ]);
        let r = TranscriptReader::open(p);
        assert_eq!(r.stats.usage_log.len(), 1);
    }

    #[test]
    fn first_open_reaches_back_five_hours() {
        let mut lines = vec![reply("2026-12-01T06:00:00Z", None, 42, 0)];
        let pad = "x".repeat(900);
        lines.extend((0..700).map(|_| {
            format!(r#"{{"type":"user","timestamp":"2026-12-01T09:30:00Z","message":{{"content":"{pad}"}}}}"#)
        }));
        lines.push(reply("2026-12-01T10:00:00Z", None, 1, 0));
        let (_d, p) = fixture(&lines);
        assert!(std::fs::metadata(&p).unwrap().len() > 2 * TAIL_BYTES);
        let r = TranscriptReader::open(p);
        assert_eq!(r.weight_since(at("2026-12-01T05:00:00Z")), 43.0);
    }

    fn tool_use_input(name: &str, id: &str, input: &str) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"2026-12-01T10:00:00.000Z","message":{{"id":"m_{id}","model":"m","content":[{{"type":"tool_use","id":"{id}","name":"{name}","input":{input}}}],"usage":{{"input_tokens":1}}}}}}"#
        )
    }

    #[test]
    fn pending_tool_summary_for_bash() {
        let (_d, p) = fixture(&[tool_use_input(
            "Bash",
            "t1",
            r#"{"command":"cargo test --workspace"}"#,
        )]);
        let mut r = TranscriptReader::open(p.clone());
        assert_eq!(
            r.stats.pending_tool,
            Some(PendingTool {
                name: "Bash".into(),
                summary: "cargo test --workspace".into(),
                at: at("2026-12-01T10:00:00Z"),
                id: "t1".into(),
            })
        );
        append(&p, &format!("{}\n", tool_result("t1")));
        assert_eq!(r.refresh().pending_tool, None);
    }

    #[test]
    fn pending_agent_tool_uses_description() {
        let long = "d".repeat(100);
        let (_d, p) = fixture(&[tool_use_input(
            "Agent",
            "a1",
            &format!(r#"{{"description":"{long}","prompt":"zzz"}}"#),
        )]);
        let r = TranscriptReader::open(p);
        let t = r.stats.pending_tool.unwrap();
        assert_eq!(t.summary, "d".repeat(60));
    }

    #[test]
    fn rewritten_smaller_file_is_reread() {
        let (_d, p) = fixture(&[assistant("m", 1, 1, 1), assistant("m", 2, 2, 2)]);
        let mut r = TranscriptReader::open(p.clone());
        write_lines(&p, &[assistant("m", 9, 0, 0)]);
        assert_eq!(r.refresh().ctx_tokens, Some(9));
    }
}
