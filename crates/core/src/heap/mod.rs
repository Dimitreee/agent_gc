//! What is in one Claude Code session's context right now, entry by entry,
//! in raw form. Read only: built from the transcript and configuration.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::Serialize;

pub mod base;
pub mod parse;
pub mod sizes;

/// What an entry is.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    // Base: loaded before the conversation.
    Unreadable,
    Instructions,
    Listing,
    McpServer,
    // Conversation.
    CompactSummary,
    User,
    Injected,
    Assistant,
    ToolCall,
    ToolResult,
    SubagentResult,
    Image,
}

/// One piece of the context.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Entry {
    /// 1-based, base first, then the conversation in order; 0 until assigned.
    pub id: usize,
    pub kind: Kind,
    /// One line, at most 100 characters.
    pub label: String,
    pub turn: Option<u32>,
    pub at: Option<DateTime<Utc>>,
    /// The text as it entered the context.
    pub raw: String,
    /// Tokens.
    pub size: u32,
    pub size_exact: bool,
    /// Where it came from: the call that produced a result, the file of a base entry.
    pub origin: Option<String>,
}

/// One API reply of the main thread.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Call {
    /// Conversation entries seen before this reply's own entries.
    pub after: usize,
    /// Conversation indices of this reply's own entries (text, tool calls),
    /// which may be interleaved with results of its earlier calls.
    pub own: Vec<usize>,
    pub at: DateTime<Utc>,
    /// Exact context of the request: input + cache creation + cache read.
    pub ctx: u32,
    pub output: u32,
}

/// One reply of the main thread, with what arrived before it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Turn {
    /// 1-based, after the last compaction.
    pub index: u32,
    pub at: DateTime<Utc>,
    pub ctx_exact: u32,
    /// Context added since the previous reply (minus its output); negative
    /// when the context shrank (rewind, model switch). `None` for the first.
    pub added: Option<i64>,
    /// Conversation entries of this turn (indices until ids are assigned).
    pub entries: Vec<usize>,
}

/// A transcript read once.
#[derive(Serialize, Clone, Debug, PartialEq, Default)]
pub struct Parsed {
    pub base: Vec<Entry>,
    pub conversation: Vec<Entry>,
    pub calls: Vec<Call>,
    pub compacted_at: Option<DateTime<Utc>>,
    pub cwd: Option<PathBuf>,
    /// Attachment type -> how many were not shown (not sent to the model).
    pub hidden_attachments: BTreeMap<String, u32>,
}

/// One session's context: the base, the conversation since the last
/// compaction, and per-reply turns.
#[derive(Serialize, Clone, Debug, PartialEq, Default)]
pub struct Heap {
    /// Exact context of the last reply, from its `usage`.
    pub ctx_exact: Option<u32>,
    pub compacted_at: Option<DateTime<Utc>>,
    pub cwd: Option<PathBuf>,
    pub base: Vec<Entry>,
    pub conversation: Vec<Entry>,
    pub turns: Vec<Turn>,
    pub not_loaded: Vec<base::NotLoaded>,
    pub hidden_attachments: BTreeMap<String, u32>,
}

/// Read `transcript` and add the configuration's base (MCP servers).
///
/// Instruction files from the configuration are left out: the transcript
/// carries the ones the session actually loaded.
pub fn analyze(transcript: &Path, config: Option<base::Config>) -> std::io::Result<Heap> {
    let p = parse::read(transcript)?;
    let mut conversation = p.conversation;
    let mut turns = sizes::assign(&mut conversation, &p.calls);
    let mut base = p.base;
    let mut not_loaded = vec![];
    if let Some(c) = config {
        base.extend(c.entries.into_iter().filter(|e| e.kind == Kind::McpServer));
        not_loaded = c.not_loaded;
    }
    if let Some(first) = p.calls.first() {
        let read: u64 = base.iter().map(|e| e.size as u64).sum::<u64>()
            + conversation[..first.after.min(conversation.len())]
                .iter()
                .map(|e| e.size as u64)
                .sum::<u64>();
        let size = (first.ctx as u64).saturating_sub(read) as u32;
        base.insert(
            0,
            Entry {
                id: 0,
                kind: Kind::Unreadable,
                label: "Claude Code system prompt and built-in tools (not readable)".into(),
                turn: None,
                at: None,
                raw: "Claude Code's own system prompt and built-in tool schemas are sent \
                      to the model but are not written to the transcript or to disk. \
                      Their size is the first request's exact context minus everything \
                      that could be read."
                    .into(),
                size,
                size_exact: false,
                origin: None,
            },
        );
    }
    for (i, e) in base.iter_mut().chain(conversation.iter_mut()).enumerate() {
        e.id = i + 1;
    }
    let offset = base.len() + 1;
    for t in &mut turns {
        for idx in &mut t.entries {
            *idx += offset;
        }
    }
    Ok(Heap {
        ctx_exact: p.calls.last().map(|c| c.ctx),
        compacted_at: p.compacted_at,
        cwd: p.cwd,
        base,
        conversation,
        turns,
        not_loaded,
        hidden_attachments: p.hidden_attachments,
    })
}

impl Heap {
    /// The entry with this id.
    pub fn entry(&self, id: usize) -> Option<&Entry> {
        let i = id.checked_sub(1)?;
        match i.checked_sub(self.base.len()) {
            None => self.base.get(i),
            Some(j) => self.conversation.get(j),
        }
    }

    /// The `n` turns that added the most, biggest first.
    pub fn jumps(&self, n: usize) -> Vec<&Turn> {
        let mut t: Vec<&Turn> = self
            .turns
            .iter()
            .filter(|t| t.added.is_some_and(|a| a > 0))
            .collect();
        t.sort_by_key(|t| std::cmp::Reverse(t.added));
        t.truncate(n);
        t
    }
}

/// Control characters other than `\n` and `\t` become U+FFFD, so raw text
/// cannot move the cursor or clear the screen.
pub fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                '\u{FFFD}'
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::heap::parse::tests::{assistant, tool_result, tool_use, user};
    use serde_json::json;
    use std::io::Write;

    fn transcript(lines: &[serde_json::Value]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        (dir, path)
    }

    fn usage(ctx: u32, output: u32) -> serde_json::Value {
        json!({"input_tokens":0,"cache_creation_input_tokens":0,
               "cache_read_input_tokens":ctx,"output_tokens":output})
    }

    fn attachment(a: serde_json::Value) -> serde_json::Value {
        json!({"type":"attachment","attachment":a})
    }

    fn mcp(label: &str, size: u32) -> Entry {
        Entry {
            id: 0,
            kind: Kind::McpServer,
            label: label.into(),
            turn: None,
            at: None,
            raw: "{}".into(),
            size,
            size_exact: false,
            origin: None,
        }
    }

    #[test]
    fn analyze_assigns_ids_base_first() {
        let (_d, path) = transcript(&[
            attachment(json!({"type":"skill_listing","skillCount":1,"content":"- a: x"})),
            user(json!("hi")),
            assistant(
                "m1",
                json!([{"type":"text","text":"yo"}]),
                Some(usage(1000, 5)),
            ),
        ]);
        let cfg = base::Config {
            entries: vec![mcp("gh", 10)],
            not_loaded: vec![],
        };
        let h = analyze(&path, Some(cfg)).unwrap();
        let ids: Vec<usize> = h.base.iter().chain(&h.conversation).map(|e| e.id).collect();
        assert_eq!(ids, (1..=ids.len()).collect::<Vec<_>>());
        assert_eq!(h.base[0].kind, Kind::Unreadable);
        assert!(h.base.iter().any(|e| e.label == "gh"));
        assert_eq!(h.ctx_exact, Some(1000));
        assert_eq!(h.entry(h.base.len() + 1).unwrap().label, "hi");
        // Turn entries are ids now.
        assert!(h.turns[0].entries.iter().all(|id| h.entry(*id).is_some()));
    }

    #[test]
    fn unreadable_is_the_remainder_of_the_first_total() {
        let (_d, path) = transcript(&[
            attachment(json!({"type":"skill_listing","skillCount":1,"content":"s".repeat(4000)})),
            user(json!("u".repeat(2000))),
            assistant(
                "m1",
                json!([{"type":"text","text":"yo"}]),
                Some(usage(10_000, 5)),
            ),
        ]);
        let h = analyze(&path, None).unwrap();
        // base 1_000 (4000 chars), pre-call 500 (2000 chars).
        assert_eq!(h.base[0].kind, Kind::Unreadable);
        assert_eq!(h.base[0].size, 8_500);
        assert!(!h.base[0].size_exact);
    }

    #[test]
    fn no_usage_means_estimates_only() {
        let (_d, path) = transcript(&[user(json!("hi"))]);
        let h = analyze(&path, None).unwrap();
        assert_eq!(h.ctx_exact, None);
        assert!(!h.base.iter().any(|e| e.kind == Kind::Unreadable));
        assert_eq!(h.conversation.len(), 1);
    }

    #[test]
    fn jumps_are_biggest_positive_added_first() {
        let (_d, path) = transcript(&[
            user(json!("hi")),
            tool_use("a", "Read", json!({"file_path":"/a"})),
            assistant("m1", json!([]), Some(usage(1000, 0))),
            tool_result("a", json!("x")),
            assistant(
                "m2",
                json!([{"type":"text","text":"1"}]),
                Some(usage(1300, 0)),
            ),
            user(json!("y")),
            assistant(
                "m3",
                json!([{"type":"text","text":"2"}]),
                Some(usage(5300, 0)),
            ),
            user(json!("z")),
            assistant(
                "m4",
                json!([{"type":"text","text":"3"}]),
                Some(usage(2000, 0)),
            ),
        ]);
        let h = analyze(&path, None).unwrap();
        let j: Vec<Option<i64>> = h.jumps(10).iter().map(|t| t.added).collect();
        assert_eq!(j, vec![Some(4000), Some(300)]);
        assert_eq!(h.jumps(1).len(), 1);
    }

    #[test]
    #[ignore]
    fn fifty_megabytes_under_a_second() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.jsonl");
        let mut f = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        let body = "r".repeat(20_000);
        let mut ctx = 10_000;
        let mut i = 0;
        while std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) < 50 << 20 || i == 0 {
            let id = format!("t{i}");
            writeln!(
                f,
                "{}",
                tool_use(&id, "Read", json!({"file_path": format!("/f{i}")}))
            )
            .unwrap();
            writeln!(f, "{}", tool_result(&id, json!(body))).unwrap();
            ctx += 5_000;
            writeln!(
                f,
                "{}",
                assistant(
                    &format!("m{i}"),
                    json!([{"type":"text","text":"ok"}]),
                    Some(usage(ctx, 10))
                )
            )
            .unwrap();
            i += 1;
            if i % 100 == 0 {
                f.flush().unwrap();
            }
        }
        f.flush().unwrap();
        let t = std::time::Instant::now();
        let h = analyze(&path, None).unwrap();
        let took = t.elapsed();
        eprintln!("50 MB, {} entries: {took:?}", h.conversation.len());
        assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    }

    #[test]
    fn sanitize_keeps_newlines_and_tabs() {
        assert_eq!(sanitize("a\x1b[2Jb\n\tc\r"), "a\u{FFFD}[2Jb\n\tc\u{FFFD}");
    }
}
