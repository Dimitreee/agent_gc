//! What is in one Claude Code session's context right now, entry by entry,
//! in raw form. Read only: built from the transcript and configuration.

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::Serialize;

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

    #[test]
    fn sanitize_keeps_newlines_and_tabs() {
        assert_eq!(sanitize("a\x1b[2Jb\n\tc\r"), "a\u{FFFD}[2Jb\n\tc\u{FFFD}");
    }
}
