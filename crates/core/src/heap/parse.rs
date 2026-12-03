//! One streaming pass over a transcript (JSONL) into context entries.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{Call, Entry, Kind, Parsed};
use crate::claude::measure::hook_output_of;
use crate::tokens::estimate_tokens;

/// Tokens counted for an image that is not sized exactly.
pub const IMAGE_TOKENS: u32 = 1600;
const LABEL_MAX: usize = 100;

/// Attachments that stand for the whole session: the latest of each wins.
const STANDING: &[&str] = &[
    "instructions",
    "nested_memory",
    "skill_listing",
    "agent_listing_delta",
    "deferred_tools_delta",
    "mcp_instructions_delta",
    "session_context",
];

/// Attachments that are part of the conversation where they appear.
const INJECTED: &[&str] = &[
    "hook_success",
    "hook_additional_context",
    "edited_text_file",
    "file",
    "total_tokens_reminder",
    "silent_turn_reminder",
    "queued_command",
    "invoked_skills",
    "compact_file_reference",
    "read_truncation_notice",
    "task_status",
    "date",
    "command_permissions",
    "async_hook_response",
    "auto_mode",
    "auto_mode_exit",
    "plan_mode_exit",
];

/// A tool call seen earlier, so its result can be labelled.
struct ToolCall {
    name: String,
    label: String,
}

/// A delta listing: lines by name, in the order they were added.
#[derive(Default)]
struct Delta {
    lines: Vec<(String, String)>,
}

impl Delta {
    fn apply(&mut self, added_names: &Value, added_lines: &Value, removed: &Value) {
        let removed: Vec<&str> = strs(removed);
        self.lines.retain(|(n, _)| !removed.contains(&n.as_str()));
        let lines = strs(added_lines);
        let names = strs(added_names);
        for (i, line) in lines.iter().enumerate() {
            let name = names.get(i).copied().unwrap_or(line).to_string();
            self.lines.retain(|(n, _)| *n != name);
            self.lines.push((name, line.to_string()));
        }
    }
}

fn strs(v: &Value) -> Vec<&str> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

#[derive(Default)]
struct Reader {
    out: Parsed,
    calls: HashMap<String, ToolCall>,
    /// (type, path) -> base entry, latest wins.
    standing: BTreeMap<(String, String), Entry>,
    deltas: BTreeMap<String, Delta>,
    delta_at: BTreeMap<String, Option<DateTime<Utc>>>,
    /// `message.id` of the reply being read and where its entries start.
    reply: Option<(String, usize)>,
    /// Conversation indices of the reply's own entries.
    reply_own: Vec<usize>,
    /// `message.id` of the last recorded call.
    call_id: Option<String>,
}

/// Read a transcript once. A half-written last line is skipped.
pub fn read(path: &Path) -> std::io::Result<Parsed> {
    let mut r = Reader::default();
    let mut reader = BufReader::new(File::open(path)?);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        // A line with invalid UTF-8 is read lossily, never ends the read.
        let line = String::from_utf8_lossy(&buf);
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        r.line(&v);
    }
    Ok(r.finish())
}

impl Reader {
    fn line(&mut self, v: &Value) {
        if v["isSidechain"].as_bool() == Some(true) {
            return;
        }
        if let Some(cwd) = v["cwd"].as_str() {
            self.out.cwd = Some(PathBuf::from(cwd));
        }
        let at = v["timestamp"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc));
        match v["type"].as_str() {
            Some("system") => {
                if v["subtype"].as_str().is_some_and(|s| s.contains("compact")) {
                    self.out.conversation.clear();
                    self.out.calls.clear();
                    self.reply = None;
                    self.reply_own.clear();
                    self.call_id = None;
                    self.out.compacted_at = at;
                }
            }
            Some("user") => self.user(v, at),
            Some("assistant") => self.assistant(v, at),
            Some("attachment") => self.attachment(v, at),
            _ => {}
        }
    }

    fn push(&mut self, kind: Kind, label: String, raw: String, at: Option<DateTime<Utc>>) {
        let size = if kind == Kind::Image {
            IMAGE_TOKENS
        } else {
            estimate_tokens(&raw)
        };
        self.out
            .conversation
            .push(entry(kind, label, raw, at, size));
    }

    fn user(&mut self, v: &Value, at: Option<DateTime<Utc>>) {
        let content = &v["message"]["content"];
        if v["isCompactSummary"].as_bool() == Some(true) {
            let raw = text_of(content);
            self.push(
                Kind::CompactSummary,
                "summary of the earlier conversation".into(),
                raw,
                at,
            );
            return;
        }
        let meta = v["isMeta"].as_bool() == Some(true);
        let text_kind = |t: &str| {
            if meta || t.contains("<system-reminder>") {
                Kind::Injected
            } else {
                Kind::User
            }
        };
        if let Some(t) = content.as_str() {
            self.push(text_kind(t), first_line(t), t.to_string(), at);
            return;
        }
        for b in content.as_array().into_iter().flatten() {
            match b["type"].as_str() {
                Some("text") => {
                    let t = b["text"].as_str().unwrap_or_default();
                    self.push(text_kind(t), first_line(t), t.to_string(), at);
                }
                Some("image") => {
                    let raw = image_placeholder(b, "pasted");
                    self.push(Kind::Image, "pasted".into(), raw, at);
                }
                Some("tool_result") => self.tool_result(b, at),
                _ => {}
            }
        }
    }

    fn tool_result(&mut self, b: &Value, at: Option<DateTime<Utc>>) {
        let id = b["tool_use_id"].as_str().unwrap_or_default();
        let (name, label) = self
            .calls
            .get(id)
            .map(|c| (c.name.clone(), c.label.clone()))
            .unwrap_or_else(|| (String::new(), "tool result".into()));
        let kind = if name == "Agent" || name == "Task" {
            Kind::SubagentResult
        } else {
            Kind::ToolResult
        };
        let mut images = vec![];
        let raw = match &b["content"] {
            Value::String(s) => s.clone(),
            Value::Array(blocks) => {
                let mut texts = vec![];
                for c in blocks {
                    match c["type"].as_str() {
                        Some("text") => texts.push(c["text"].as_str().unwrap_or_default()),
                        Some("image") => {
                            images.push(image_placeholder(c, &format!("from {label}")))
                        }
                        _ => {}
                    }
                }
                texts.join("\n")
            }
            _ => String::new(),
        };
        if !raw.is_empty() || images.is_empty() {
            self.push(kind, label.clone(), raw, at);
            if let Some(e) = self.out.conversation.last_mut() {
                e.origin = Some(label.clone());
            }
        }
        for img in images {
            self.push(Kind::Image, label.clone(), img, at);
            if let Some(e) = self.out.conversation.last_mut() {
                e.origin = Some(label.clone());
            }
        }
    }

    fn assistant(&mut self, v: &Value, at: Option<DateTime<Utc>>) {
        let msg = &v["message"];
        let id = msg["id"].as_str().unwrap_or_default().to_string();
        if self.reply.as_ref().is_none_or(|(r, _)| *r != id) {
            self.reply = Some((id.clone(), self.out.conversation.len()));
            self.reply_own.clear();
        }
        let before = self.out.conversation.len();
        self.blocks(v, at);
        self.reply_own.extend(before..self.out.conversation.len());
        let u = &msg["usage"];
        if u.is_object() {
            let f = |k: &str| u[k].as_u64().unwrap_or(0) as u32;
            let ctx =
                f("input_tokens") + f("cache_creation_input_tokens") + f("cache_read_input_tokens");
            let output = f("output_tokens");
            let same = self.call_id.as_deref() == Some(id.as_str()) && !id.is_empty();
            match (same, self.out.calls.last_mut()) {
                (true, Some(c)) => {
                    c.ctx = ctx;
                    c.output = output;
                    c.own = self.reply_own.clone();
                }
                _ => {
                    let after = self.reply.as_ref().map_or(0, |(_, a)| *a);
                    self.out.calls.push(Call {
                        after,
                        own: self.reply_own.clone(),
                        at: at.unwrap_or_default(),
                        ctx,
                        output,
                    });
                    self.call_id = Some(id);
                }
            }
        }
    }

    fn blocks(&mut self, v: &Value, at: Option<DateTime<Utc>>) {
        for b in v["message"]["content"].as_array().into_iter().flatten() {
            match b["type"].as_str() {
                Some("text") => {
                    let t = b["text"].as_str().unwrap_or_default();
                    self.push(Kind::Assistant, first_line(t), t.to_string(), at);
                }
                Some("tool_use") => {
                    let name = b["name"].as_str().unwrap_or_default().to_string();
                    let label = tool_label(&name, &b["input"]);
                    let raw = serde_json::to_string_pretty(&b["input"]).unwrap_or_default();
                    if let Some(id) = b["id"].as_str() {
                        self.calls.insert(
                            id.to_string(),
                            ToolCall {
                                name,
                                label: label.clone(),
                            },
                        );
                    }
                    self.push(Kind::ToolCall, label, raw, at);
                }
                _ => {}
            }
        }
    }

    fn attachment(&mut self, v: &Value, at: Option<DateTime<Utc>>) {
        let a = &v["attachment"];
        let ty = a["type"].as_str().unwrap_or_default().to_string();
        if STANDING.contains(&ty.as_str()) {
            self.standing_attachment(&ty, a, at);
            return;
        }
        if !INJECTED.contains(&ty.as_str()) {
            *self.out.hidden_attachments.entry(ty).or_default() += 1;
            return;
        }
        if ty == "hook_success" || ty == "hook_additional_context" {
            match hook_output_of(v) {
                Some(h) => {
                    let label = clip(&format!(
                        "hook {}",
                        if h.name.is_empty() { &h.event } else { &h.name }
                    ));
                    self.push(Kind::Injected, label, h.text, at);
                }
                None => *self.out.hidden_attachments.entry(ty).or_default() += 1,
            }
            return;
        }
        let raw = ["content", "text", "context", "snippet", "prompt"]
            .iter()
            .find_map(|k| a[*k].as_str().map(String::from))
            .unwrap_or_else(|| {
                let mut o = a.clone();
                if let Some(m) = o.as_object_mut() {
                    m.remove("type");
                }
                serde_json::to_string_pretty(&o).unwrap_or_default()
            });
        let what = ["path", "filename", "hookName"]
            .iter()
            .find_map(|k| a[*k].as_str());
        let label = clip(&match what {
            Some(w) => format!("{ty} {w}"),
            None => ty.clone(),
        });
        self.push(Kind::Injected, label, raw, at);
    }

    fn standing_attachment(&mut self, ty: &str, a: &Value, at: Option<DateTime<Utc>>) {
        let mut put = |kind: Kind, path: &str, label: String, raw: String| {
            let size = estimate_tokens(&raw);
            let mut e = entry(kind, label, raw, at, size);
            if !path.is_empty() {
                e.origin = Some(path.to_string());
            }
            self.standing.insert((ty.to_string(), path.to_string()), e);
        };
        match ty {
            "instructions" => {
                for f in a["files"].as_array().into_iter().flatten() {
                    let path = f["path"].as_str().unwrap_or_default();
                    let raw = f["content"].as_str().unwrap_or_default().to_string();
                    put(Kind::Instructions, path, clip(path), raw);
                }
            }
            "nested_memory" => {
                let path = a["path"].as_str().unwrap_or_default();
                let raw = text_or_json(&a["content"]);
                let label = if path.is_empty() {
                    "memory".into()
                } else {
                    clip(path)
                };
                put(Kind::Instructions, path, label, raw);
            }
            "skill_listing" => {
                let raw = a["content"].as_str().unwrap_or_default().to_string();
                let n = a["skillCount"]
                    .as_u64()
                    .unwrap_or_else(|| raw.lines().filter(|l| l.starts_with("- ")).count() as u64);
                put(Kind::Listing, "", format!("skills ({n})"), raw);
            }
            "session_context" => {
                put(
                    Kind::Listing,
                    "",
                    "session context".into(),
                    text_or_json(&a["context"]),
                );
            }
            _ => {
                let (names, lines, removed) = match ty {
                    "mcp_instructions_delta" => ("addedNames", "addedBlocks", "removedNames"),
                    "agent_listing_delta" => ("addedTypes", "addedLines", "removedTypes"),
                    _ => ("addedNames", "addedLines", "removedNames"),
                };
                self.deltas.entry(ty.to_string()).or_default().apply(
                    &a[names],
                    &a[lines],
                    &a[removed],
                );
                self.delta_at.insert(ty.to_string(), at);
            }
        }
    }

    fn finish(mut self) -> Parsed {
        let mut base: Vec<Entry> = std::mem::take(&mut self.standing).into_values().collect();
        for (ty, d) in &self.deltas {
            let (what, sep) = match ty.as_str() {
                "mcp_instructions_delta" => ("MCP instructions", "\n\n"),
                "agent_listing_delta" => ("agents", "\n"),
                _ => ("deferred tools", "\n"),
            };
            let raw = d
                .lines
                .iter()
                .map(|(_, l)| l.as_str())
                .collect::<Vec<_>>()
                .join(sep);
            let size = estimate_tokens(&raw);
            let at = self.delta_at.get(ty).copied().flatten();
            base.push(entry(
                Kind::Listing,
                format!("{what} ({})", d.lines.len()),
                raw,
                at,
                size,
            ));
        }
        self.out.base = base;
        self.out
    }
}

fn entry(kind: Kind, label: String, raw: String, at: Option<DateTime<Utc>>, size: u32) -> Entry {
    Entry {
        id: 0,
        kind,
        label,
        turn: None,
        at,
        raw,
        size,
        size_exact: false,
        origin: None,
    }
}

fn text_or_json(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

/// Text of a message's content: a string, or its text blocks joined.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(bs) => bs
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// At most [`LABEL_MAX`] characters, one line.
pub(crate) fn clip(s: &str) -> String {
    let one: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if one.chars().count() <= LABEL_MAX {
        one
    } else {
        let mut t: String = one.chars().take(LABEL_MAX - 1).collect();
        t.push('…');
        t
    }
}

fn first_line(t: &str) -> String {
    clip(
        t.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or(""),
    )
}

fn tool_label(name: &str, input: &Value) -> String {
    let s = |k: &str| input[k].as_str().unwrap_or_default();
    let label = match name {
        "Read" | "Edit" | "Write" | "MultiEdit" => format!("{name} {}", s("file_path")),
        "NotebookEdit" => format!("{name} {}", s("notebook_path")),
        "Bash" => {
            let cmd = s("command").lines().next().unwrap_or_default();
            format!("Bash {}", cmd.chars().take(60).collect::<String>())
        }
        "Grep" | "Glob" => format!("{name} {}", s("pattern")),
        "WebFetch" => format!("WebFetch {}", s("url")),
        "WebSearch" => format!("WebSearch {}", s("query")),
        "Agent" | "Task" => format!("Agent {}", s("description")),
        "Skill" => format!("Skill {}", s("skill")),
        n if n.starts_with("mcp__") => {
            let mut parts = n.splitn(3, "__").skip(1);
            let server = parts.next().unwrap_or_default();
            let tool = parts.next().unwrap_or_default();
            format!("mcp:{server}/{tool}")
        }
        n => n.to_string(),
    };
    clip(label.trim_end())
}

/// `[image <type>, <bytes> bytes, <source>]`: never the image data itself.
fn image_placeholder(b: &Value, source: &str) -> String {
    let src = &b["source"];
    let media = src["media_type"].as_str().unwrap_or("image");
    let data = src["data"].as_str().unwrap_or_default();
    let pad = data.bytes().rev().take_while(|c| *c == b'=').count();
    let bytes = (data.len() / 4 * 3).saturating_sub(pad);
    format!("[image {media}, {bytes} bytes, {source}]")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::heap::{Entry, Kind};
    use serde_json::{json, Value};
    use std::io::Write;

    pub(crate) fn parse_lines(lines: &[Value]) -> Parsed {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        parse_text(&text)
    }

    pub(crate) fn parse_text(text: &str) -> Parsed {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        read(&path).unwrap()
    }

    pub(crate) fn user(content: Value) -> Value {
        json!({"type":"user","timestamp":"2026-12-02T10:00:00Z","cwd":"/r",
               "message":{"role":"user","content":content}})
    }

    pub(crate) fn assistant(id: &str, content: Value, usage: Option<Value>) -> Value {
        let mut m = json!({"id":id,"role":"assistant","content":content});
        if let Some(u) = usage {
            m["usage"] = u;
        }
        json!({"type":"assistant","timestamp":"2026-12-02T10:00:01Z","message":m})
    }

    pub(crate) fn tool_use(id: &str, name: &str, input: Value) -> Value {
        assistant(
            &format!("m-{id}"),
            json!([{"type":"tool_use","id":id,"name":name,"input":input}]),
            None,
        )
    }

    pub(crate) fn tool_result(id: &str, content: Value) -> Value {
        user(json!([{"type":"tool_result","tool_use_id":id,"content":content}]))
    }

    fn attachment(a: Value) -> Value {
        json!({"type":"attachment","timestamp":"2026-12-02T10:00:00Z","attachment":a})
    }

    fn kinds(es: &[Entry]) -> Vec<Kind> {
        es.iter().map(|e| e.kind).collect()
    }

    #[test]
    fn blocks_become_entries_in_order() {
        let p = parse_lines(&[
            user(json!("hi")),
            assistant("m1", json!([{"type":"text","text":"Reading it."}]), None),
            tool_use("t1", "Read", json!({"file_path":"/r/a.rs"})),
            tool_result("t1", json!("abc")),
        ]);
        let c = &p.conversation;
        assert_eq!(
            kinds(c),
            vec![
                Kind::User,
                Kind::Assistant,
                Kind::ToolCall,
                Kind::ToolResult
            ]
        );
        assert_eq!(c[0].label, "hi");
        assert_eq!(c[2].label, "Read /r/a.rs");
        assert!(c[2].raw.contains("\"file_path\": \"/r/a.rs\""));
        assert_eq!(c[3].label, "Read /r/a.rs");
        assert_eq!(c[3].raw, "abc");
        assert!(c[3].origin.as_deref().unwrap().contains("Read /r/a.rs"));
        assert_eq!(p.cwd.as_deref(), Some(Path::new("/r")));
    }

    #[test]
    fn labels_per_tool() {
        let long = "x".repeat(100);
        let p = parse_lines(&[
            tool_use("b", "Bash", json!({"command": long})),
            tool_use("g", "Grep", json!({"pattern":"fn main"})),
            tool_use("gl", "Glob", json!({"pattern":"**/*.rs"})),
            tool_use("w", "WebFetch", json!({"url":"https://e.x/a"})),
            tool_use(
                "a",
                "Agent",
                json!({"description":"find tests","prompt":"..."}),
            ),
            tool_result("a", json!("found")),
            tool_use("m", "mcp__github__get_issue", json!({"n":1})),
        ]);
        let l: Vec<&str> = p.conversation.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(l[0], format!("Bash {}", "x".repeat(60)));
        assert_eq!(l[1], "Grep fn main");
        assert_eq!(l[2], "Glob **/*.rs");
        assert_eq!(l[3], "WebFetch https://e.x/a");
        assert_eq!(l[4], "Agent find tests");
        assert_eq!(p.conversation[5].kind, Kind::SubagentResult);
        assert_eq!(l[5], "Agent find tests");
        assert_eq!(l[6], "mcp:github/get_issue");
    }

    #[test]
    fn images_are_their_own_entries() {
        let p = parse_lines(&[
            tool_use("t1", "Read", json!({"file_path":"/r/s.png"})),
            tool_result(
                "t1",
                json!([{"type":"text","text":"see image"},
                       {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}]),
            ),
            user(
                json!([{"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"AAAAAAAA"}}]),
            ),
        ]);
        let c = &p.conversation;
        assert_eq!(
            kinds(c),
            vec![Kind::ToolCall, Kind::ToolResult, Kind::Image, Kind::Image]
        );
        assert_eq!(c[1].raw, "see image");
        assert_eq!(c[2].raw, "[image image/png, 3 bytes, from Read /r/s.png]");
        assert_eq!(c[3].label, "pasted");
        assert!(c.iter().all(|e| !e.raw.contains("AAAA")));
        assert_eq!(c[2].size, 1600);
    }

    #[test]
    fn system_reminder_text_is_injected() {
        let mut meta = user(json!("Caveat: local command"));
        meta["isMeta"] = json!(true);
        let p = parse_lines(&[
            user(json!([{"type":"text","text":"<system-reminder>x</system-reminder>"}])),
            meta,
            user(json!("real")),
        ]);
        assert_eq!(
            kinds(&p.conversation),
            vec![Kind::Injected, Kind::Injected, Kind::User]
        );
    }

    #[test]
    fn restarts_at_last_compaction() {
        let mut summary = user(json!("Summary of the earlier conversation"));
        summary["isCompactSummary"] = json!(true);
        let p = parse_lines(&[
            user(json!("old")),
            json!({"type":"system","subtype":"compact_boundary","timestamp":"2026-12-02T11:00:00Z"}),
            summary,
            user(json!("new")),
        ]);
        assert_eq!(
            kinds(&p.conversation),
            vec![Kind::CompactSummary, Kind::User]
        );
        assert_eq!(
            p.compacted_at.unwrap().to_rfc3339(),
            "2026-12-02T11:00:00+00:00"
        );
    }

    #[test]
    fn sidechain_lines_are_ignored() {
        let mut side = user(json!("from a subagent"));
        side["isSidechain"] = json!(true);
        let p = parse_lines(&[side, user(json!("main"))]);
        assert_eq!(p.conversation.len(), 1);
        assert_eq!(p.conversation[0].label, "main");
    }

    #[test]
    fn thinking_is_skipped() {
        let p = parse_lines(&[assistant(
            "m1",
            json!([{"type":"thinking","thinking":"hmm","signature":"s"},
                   {"type":"text","text":"answer"}]),
            None,
        )]);
        assert_eq!(kinds(&p.conversation), vec![Kind::Assistant]);
    }

    #[test]
    fn attachments() {
        let p = parse_lines(&[
            attachment(json!({"type":"hook_success","hookEvent":"SessionStart",
                "hookName":"SessionStart:startup","content":"ctx","stdout":"ctx"})),
            attachment(json!({"type":"edited_text_file","filename":"/r/a.rs","snippet":"1 fn a"})),
            attachment(json!({"type":"environment","snapshot":{}})),
        ]);
        let c = &p.conversation;
        assert_eq!(kinds(c), vec![Kind::Injected, Kind::Injected]);
        assert_eq!(c[0].raw, "ctx");
        assert!(c[1].label.contains("/r/a.rs"));
        assert_eq!(c[1].raw, "1 fn a");
        assert_eq!(p.hidden_attachments.get("environment"), Some(&1));
    }

    #[test]
    fn standing_attachments_form_the_base() {
        let p = parse_lines(&[
            attachment(json!({"type":"instructions","files":[
                {"path":"/h/.claude/CLAUDE.md","content":"old rules"}]})),
            attachment(json!({"type":"skill_listing","skillCount":2,"content":"- a: x\n- b: y"})),
            attachment(json!({"type":"deferred_tools_delta","addedNames":["A","B"],
                "addedLines":["A","B"],"removedNames":[]})),
            attachment(json!({"type":"mcp_instructions_delta","addedNames":["gh"],
                "addedBlocks":["## gh\nuse it"],"removedNames":[]})),
            attachment(json!({"type":"agent_listing_delta","addedTypes":["x"],
                "addedLines":["- x: does x"],"removedTypes":[]})),
            attachment(json!({"type":"nested_memory","path":"/r/CLAUDE.md","content":"nested"})),
            attachment(json!({"type":"session_context","context":{"userEmail":"e"}})),
            json!({"type":"system","subtype":"compact_boundary","timestamp":"2026-12-02T11:00:00Z"}),
            attachment(json!({"type":"instructions","files":[
                {"path":"/h/.claude/CLAUDE.md","content":"new rules"}]})),
            attachment(json!({"type":"deferred_tools_delta","addedNames":["C"],
                "addedLines":["C"],"removedNames":["A"]})),
        ]);
        let b = &p.base;
        let find = |label: &str| b.iter().find(|e| e.label == label).unwrap();
        assert_eq!(find("/h/.claude/CLAUDE.md").raw, "new rules");
        assert_eq!(find("/h/.claude/CLAUDE.md").kind, Kind::Instructions);
        assert_eq!(find("skills (2)").kind, Kind::Listing);
        assert_eq!(find("skills (2)").raw, "- a: x\n- b: y");
        assert_eq!(find("deferred tools (2)").raw, "B\nC");
        assert_eq!(find("MCP instructions (1)").raw, "## gh\nuse it");
        assert_eq!(find("agents (1)").raw, "- x: does x");
        assert_eq!(find("/r/CLAUDE.md").raw, "nested");
        assert!(find("session context").raw.contains("userEmail"));
        assert_eq!(b.len(), 7);
        assert!(p.conversation.is_empty());
    }

    #[test]
    fn one_reply_over_many_lines_is_one_call() {
        let u1 = json!({"input_tokens":10,"cache_creation_input_tokens":100,
            "cache_read_input_tokens":890,"output_tokens":5});
        let u2 = json!({"input_tokens":10,"cache_creation_input_tokens":100,
            "cache_read_input_tokens":890,"output_tokens":40});
        let p = parse_lines(&[
            user(json!("hi")),
            assistant("m1", json!([{"type":"text","text":"ok"}]), Some(u1)),
            assistant(
                "m1",
                json!([{"type":"tool_use","id":"t","name":"Bash","input":{"command":"ls"}}]),
                Some(u2),
            ),
        ]);
        assert_eq!(p.calls.len(), 1);
        assert_eq!(p.calls[0].after, 1);
        assert_eq!(p.calls[0].ctx, 1000);
        assert_eq!(p.calls[0].output, 40);
    }

    #[test]
    fn reply_split_by_a_result_keeps_both_calls_as_its_own() {
        let u = json!({"input_tokens":0,"cache_creation_input_tokens":0,
            "cache_read_input_tokens":1000,"output_tokens":90});
        let p = parse_lines(&[
            assistant(
                "m1",
                json!([{"type":"tool_use","id":"a","name":"Bash","input":{"command":"ls"}}]),
                Some(u.clone()),
            ),
            tool_result("a", json!("r1")),
            assistant(
                "m1",
                json!([{"type":"tool_use","id":"b","name":"Bash","input":{"command":"pwd"}}]),
                Some(u),
            ),
            tool_result("b", json!("r2")),
        ]);
        assert_eq!(p.calls.len(), 1);
        assert_eq!(p.calls[0].own, vec![0, 2]);
    }

    #[test]
    fn invalid_utf8_line_does_not_stop_the_read() {
        let mut bytes = format!("{}\n", user(json!("first"))).into_bytes();
        bytes.extend_from_slice(b"{\"type\":\"user\",\"x\":\"\xff\xfe\"}\n");
        bytes.extend_from_slice(format!("{}\n", user(json!("after"))).as_bytes());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, bytes).unwrap();
        let p = read(&path).unwrap();
        assert_eq!(p.conversation.last().unwrap().label, "after");
    }

    #[test]
    fn half_written_last_line_is_skipped() {
        let text = format!("{}\n{{\"type\":\"user\",\"mess", user(json!("hi")));
        let p = parse_text(&text);
        assert_eq!(p.conversation.len(), 1);
    }
}
