//! Incremental token accounting from Claude Code transcripts (JSONL).
//!
//! Hooks run on every tool call, so only the bytes appended since the last
//! call are read; the position is kept in a [`Cursor`].

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How much of the tail of a big file is read on the first call.
const TAIL_BYTES: u64 = 256 * 1024;

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Cursor {
    /// Start of the first line not yet consumed.
    pub offset: u64,
    /// File length seen at the last call (to detect rewrites).
    pub len_seen: u64,
    /// `message.id` of the last counted response (subagent dedupe).
    pub last_msg_id: Option<String>,
    /// Tokens already added to the accumulator for `last_msg_id`.
    pub last_msg_tokens: u64,
    /// Newest main-session context size seen so far.
    pub last_context: Option<u64>,
}

struct Usage {
    id: Option<String>,
    input: u64,
    cache_creation: u64,
    cache_read: u64,
    output: u64,
}

fn parse_usage(line: &[u8], skip_sidechain: bool) -> Option<Usage> {
    let v: Value = serde_json::from_slice(line).ok()?;
    if v.get("type")?.as_str()? != "assistant" {
        return None;
    }
    if skip_sidechain && v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let msg = v.get("message")?;
    let u = msg.get("usage")?;
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let usage = Usage {
        id: msg.get("id").and_then(Value::as_str).map(str::to_owned),
        input: n("input_tokens"),
        cache_creation: n("cache_creation_input_tokens"),
        cache_read: n("cache_read_input_tokens"),
        output: n("output_tokens"),
    };
    if usage.input + usage.cache_creation + usage.cache_read + usage.output == 0 {
        return None;
    }
    Some(usage)
}

/// Newly appended complete lines (each ending in `\n`) and whether the
/// cursor was reset because the file shrank.
struct Chunk {
    reset: bool,
    data: Vec<u8>,
}

impl Chunk {
    fn lines(&self) -> impl Iterator<Item = &[u8]> {
        self.data.split(|&b| b == b'\n').filter(|l| !l.is_empty())
    }
}

/// Reads what was appended since the cursor and advances it past complete
/// lines only. `None` if the file cannot be read.
fn read_chunk(path: &Path, cur: &mut Cursor) -> Option<Chunk> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let reset = len < cur.len_seen || len < cur.offset;
    if reset {
        *cur = Cursor::default();
    }
    let first_call = cur.offset == 0 && cur.len_seen == 0;
    let mut start = cur.offset;
    let mut skip_partial = false;
    if first_call && len > TAIL_BYTES {
        // Start one byte early so a start exactly on a line boundary is detected.
        start = len - TAIL_BYTES - 1;
        skip_partial = true;
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    cur.len_seen = start + buf.len() as u64;
    let skipped = if skip_partial {
        match buf.iter().position(|&b| b == b'\n') {
            Some(i) => i + 1,
            None => {
                return Some(Chunk {
                    reset,
                    data: Vec::new(),
                });
            }
        }
    } else {
        0
    };
    let end = buf
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(skipped, |i| (i + 1).max(skipped));
    cur.offset = start + end as u64;
    Some(Chunk {
        reset,
        data: buf[skipped..end].to_vec(),
    })
}

/// Current context size of the main session: input + cache read + cache
/// creation of the newest assistant response. Falls back to the previously
/// known value when nothing new was appended.
pub fn main_context(path: &Path, cur: &mut Cursor) -> Option<u64> {
    let chunk = read_chunk(path, cur)?;
    if let Some(u) = chunk.lines().filter_map(|l| parse_usage(l, true)).last() {
        cur.last_context = Some(u.input + u.cache_read + u.cache_creation);
    }
    cur.last_context
}

/// Adds the "new" tokens (input + cache creation + output) of each new
/// response to `acc`. Consecutive lines with the same `message.id` replace
/// the previous contribution instead of adding.
pub fn subagent_new_tokens(path: &Path, cur: &mut Cursor, acc: &mut u64) {
    let Some(chunk) = read_chunk(path, cur) else {
        return;
    };
    if chunk.reset {
        *acc = 0;
    }
    for u in chunk.lines().filter_map(|l| parse_usage(l, false)) {
        let tokens = u.input + u.cache_creation + u.output;
        if u.id.is_some() && u.id == cur.last_msg_id {
            *acc = acc.saturating_sub(cur.last_msg_tokens) + tokens;
        } else {
            *acc += tokens;
            cur.last_msg_id = u.id;
        }
        cur.last_msg_tokens = tokens;
    }
}

pub fn subagent_transcript(
    transcript_path: &Path,
    session_id: &str,
    agent_id: &str,
) -> Option<PathBuf> {
    let p = transcript_path
        .parent()?
        .join(session_id)
        .join("subagents")
        .join(format!("agent-{agent_id}.jsonl"));
    p.is_file().then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;

    fn line(id: &str, i: u64, cc: u64, cr: u64, o: u64) -> String {
        format!(
            "{{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{{\"id\":\"{id}\",\"usage\":{{\"input_tokens\":{i},\"cache_creation_input_tokens\":{cc},\"cache_read_input_tokens\":{cr},\"output_tokens\":{o}}}}}}}\n"
        )
    }

    fn append(p: &Path, s: &str) {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .unwrap();
        f.write_all(s.as_bytes()).unwrap();
    }

    fn tmp() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t.jsonl");
        (d, p)
    }

    #[test]
    fn main_context_is_last_usage() {
        let (_d, p) = tmp();
        append(&p, &line("msg_1", 1, 10, 100, 5));
        append(&p, &line("msg_2", 2, 20, 200, 5));
        let mut c = Cursor::default();
        assert_eq!(main_context(&p, &mut c), Some(222));
    }

    #[test]
    fn main_context_reads_only_appended_tail() {
        let (_d, p) = tmp();
        append(&p, &line("msg_1", 1, 10, 100, 5));
        let mut c = Cursor::default();
        assert_eq!(main_context(&p, &mut c), Some(111));
        let off = c.offset;
        assert!(off > 0);
        append(&p, &line("msg_2", 3, 30, 300, 5));
        assert_eq!(main_context(&p, &mut c), Some(333));
        assert!(c.offset > off);
    }

    #[test]
    fn big_file_starts_from_last_256k() {
        let (_d, p) = tmp();
        // Old marker first, then padding, then a recent line.
        append(&p, &line("msg_old", 1, 0, 0, 0));
        let filler = format!("{{\"type\":\"user\",\"c\":\"{}\"}}\n", "a".repeat(1000));
        for _ in 0..400 {
            append(&p, &filler);
        }
        append(&p, &line("msg_new", 7, 0, 0, 0));
        let mut c = Cursor::default();
        assert_eq!(main_context(&p, &mut c), Some(7));
        let len = std::fs::metadata(&p).unwrap().len();
        assert_eq!(c.offset, len);
        // An old-only big file yields nothing: the tail does not include it.
        let (_d2, p2) = tmp();
        append(&p2, &line("msg_old", 9, 0, 0, 0));
        for _ in 0..400 {
            append(&p2, &filler);
        }
        let mut c2 = Cursor::default();
        assert_eq!(main_context(&p2, &mut c2), None);
    }

    #[test]
    fn subagent_sum_excludes_cache_read() {
        let (_d, p) = tmp();
        append(&p, &line("msg_1", 1, 10, 1000, 5));
        append(&p, &line("msg_2", 2, 20, 2000, 6));
        let (mut c, mut acc) = (Cursor::default(), 0);
        subagent_new_tokens(&p, &mut c, &mut acc);
        assert_eq!(acc, 16 + 28);
    }

    #[test]
    fn subagent_counts_streamed_message_once() {
        let (_d, p) = tmp();
        append(&p, &line("msg_1", 2, 10, 0, 5));
        append(&p, &line("msg_1", 2, 10, 0, 50));
        let (mut c, mut acc) = (Cursor::default(), 0);
        subagent_new_tokens(&p, &mut c, &mut acc);
        assert_eq!(acc, 62);
        // Same response continues in a later call; a new id then adds.
        append(&p, &line("msg_1", 2, 10, 0, 70));
        subagent_new_tokens(&p, &mut c, &mut acc);
        assert_eq!(acc, 82);
        append(&p, &line("msg_2", 1, 0, 0, 1));
        subagent_new_tokens(&p, &mut c, &mut acc);
        assert_eq!(acc, 84);
    }

    #[test]
    fn truncated_file_resets_cursor() {
        let (_d, p) = tmp();
        append(&p, &line("msg_1", 1, 10, 100, 5));
        append(&p, &line("msg_2", 1, 10, 100, 5));
        let (mut c, mut acc) = (Cursor::default(), 0);
        subagent_new_tokens(&p, &mut c, &mut acc);
        assert_eq!(acc, 32);
        std::fs::write(&p, line("msg_3", 4, 0, 0, 1)).unwrap();
        subagent_new_tokens(&p, &mut c, &mut acc);
        assert_eq!(acc, 5);
        let mut m = Cursor {
            offset: 99999,
            len_seen: 99999,
            ..Default::default()
        };
        assert_eq!(main_context(&p, &mut m), Some(4));
    }

    #[test]
    fn partial_trailing_line_is_reread() {
        let (_d, p) = tmp();
        let full = line("msg_1", 1, 10, 100, 5);
        let (a, b) = full.trim_end().split_at(20);
        append(&p, a);
        let mut c = Cursor::default();
        assert_eq!(main_context(&p, &mut c), None);
        assert_eq!(c.offset, 0);
        append(&p, &format!("{b}\n"));
        assert_eq!(main_context(&p, &mut c), Some(111));
    }

    #[test]
    fn zero_usage_lines_are_ignored() {
        let (_d, p) = tmp();
        append(&p, &line("msg_1", 1, 10, 100, 5));
        append(&p, &line("synthetic", 0, 0, 0, 0));
        append(&p, "not json\n");
        let mut c = Cursor::default();
        assert_eq!(main_context(&p, &mut c), Some(111));
        let (mut c2, mut acc) = (Cursor::default(), 0);
        subagent_new_tokens(&p, &mut c2, &mut acc);
        assert_eq!(acc, 16);
    }

    #[test]
    fn no_new_lines_returns_last_context() {
        let (_d, p) = tmp();
        append(&p, &line("msg_1", 1, 10, 100, 5));
        let mut c = Cursor::default();
        assert_eq!(main_context(&p, &mut c), Some(111));
        assert_eq!(main_context(&p, &mut c), Some(111));
    }

    #[test]
    fn transcript_path_resolution() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("s1.jsonl");
        assert_eq!(subagent_transcript(&t, "s1", "a1"), None);
        let sub = d.path().join("s1/subagents");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("agent-a1.jsonl"), "").unwrap();
        assert_eq!(
            subagent_transcript(&t, "s1", "a1"),
            Some(sub.join("agent-a1.jsonl"))
        );
    }
}
