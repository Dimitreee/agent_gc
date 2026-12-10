//! Claude Code JSONL transcript adapter (main sessions + /subagents/*.jsonl).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{AgentAuditInput, AgentKind, RawSession, RawToolResult, RawTurn, ToolLeakKind};

pub fn collect(cutoff: Option<DateTime<Utc>>) -> AgentAuditInput {
    let Some(home) = dirs::home_dir() else {
        return empty_input();
    };
    let env: HashMap<String, String> = std::env::vars().collect();
    let roots: Vec<PathBuf> = crate::claude::discover::discover(&home, &env)
        .into_iter()
        .map(|inst| inst.config_dir)
        .collect();
    collect_from_roots(&roots, cutoff)
}

pub fn collect_from_roots(roots: &[PathBuf], cutoff: Option<DateTime<Utc>>) -> AgentAuditInput {
    let mut sessions = Vec::new();
    let cutoff_sys: Option<SystemTime> = cutoff.map(SystemTime::from);

    for root in roots {
        let projects = root.join("projects");
        if !projects.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        walk_jsonl(&projects, &mut files);
        for path in files {
            if let Some(cs) = cutoff_sys {
                if let Ok(meta) = fs::metadata(&path) {
                    if let Ok(mtime) = meta.modified() {
                        if mtime < cs {
                            continue;
                        }
                    }
                }
            }
            if let Some(sess) = parse_transcript(&path, cutoff) {
                sessions.push(sess);
            }
        }
    }

    AgentAuditInput {
        agent: AgentKind::Claude,
        sessions,
        supports_peak_context: true,
        cross_window_cumulative: false,
    }
}

fn empty_input() -> AgentAuditInput {
    AgentAuditInput {
        agent: AgentKind::Claude,
        sessions: Vec::new(),
        supports_peak_context: true,
        cross_window_cumulative: false,
    }
}

fn walk_jsonl(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            walk_jsonl(&p, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(p);
        }
    }
}

pub(crate) fn extract_shell_command(cmd: &str) -> String {
    let trimmed = cmd.trim();
    let after_cd = if trimmed.starts_with("cd ") {
        if let Some((_, rest)) = trimmed.split_once("&&") {
            rest.trim()
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    let first = after_cd
        .split_whitespace()
        .find(|w| !w.contains('='))
        .unwrap_or("shell");
    let base = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    base.chars().take(24).collect()
}

fn content_char_len(val: &Value) -> usize {
    match val {
        Value::String(s) => s.chars().count(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(s) => s.chars().count(),
                Value::Object(map) => match map.get("type").and_then(Value::as_str) {
                    Some("text") => map
                        .get("text")
                        .and_then(Value::as_str)
                        .map_or(0, |s| s.chars().count()),
                    Some("image") => 6_000,
                    _ => 0,
                },
                _ => 0,
            })
            .sum(),
        _ => 0,
    }
}

fn parse_transcript(path: &Path, cutoff: Option<DateTime<Utc>>) -> Option<RawSession> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let path_str = path.to_string_lossy();
    let is_subagent = path_str.contains("/subagents/") || path_str.contains("\\subagents\\");

    let mut turns = Vec::new();
    let mut tool_results = Vec::new();
    let mut peak_context: Option<u64> = None;
    let mut pending: HashMap<String, (ToolLeakKind, String, Option<String>)> = HashMap::new();

    for line in reader.lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(c) = cutoff {
            if let Some(ts_str) = v.get("timestamp").and_then(Value::as_str) {
                if let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) {
                    if ts.with_timezone(&Utc) < c {
                        continue;
                    }
                }
            }
        }
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        let Some(msg) = v.get("message").and_then(Value::as_object) else {
            continue;
        };

        if kind == "assistant" {
            if let Some(u) = msg.get("usage").and_then(Value::as_object) {
                let input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                let cw = u
                    .get("cache_creation_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cr = u
                    .get("cache_read_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let output = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                let ctx = input + cw + cr;
                peak_context = Some(peak_context.map_or(ctx, |p| p.max(ctx)));
                let model = msg
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                turns.push(RawTurn {
                    model,
                    turn_count: 1,
                    input_tokens: input,
                    cache_write_tokens: cw,
                    cache_read_tokens: cr,
                    output_tokens: output,
                    context_tokens: Some(ctx),
                    explicit_cost_usd: None,
                });
            }
            if let Some(content) = msg.get("content").and_then(Value::as_array) {
                for item in content {
                    if item.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let Some(id) = item.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let inp = item.get("input");
                    let entry = if let Some(rest) = name.strip_prefix("mcp__") {
                        let server = rest.split("__").next().unwrap_or(rest);
                        (ToolLeakKind::Mcp, format!("mcp:{server}"), None)
                    } else if name == "Bash" {
                        let cmd = inp
                            .and_then(|i| i.get("command"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        (ToolLeakKind::Shell, extract_shell_command(cmd), None)
                    } else if name == "Read" {
                        let fp = inp
                            .and_then(|i| i.get("file_path"))
                            .and_then(Value::as_str)
                            .map(String::from);
                        (ToolLeakKind::Read, "Read".to_string(), fp)
                    } else {
                        (ToolLeakKind::Other, name.to_string(), None)
                    };
                    pending.insert(id.to_string(), entry);
                }
            }
        } else if kind == "user" {
            if let Some(content) = msg.get("content").and_then(Value::as_array) {
                for item in content {
                    if item.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let chars = item.get("content").map_or(0, content_char_len);
                    let id = item
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let (tk, label, fp) = pending.get(id).cloned().unwrap_or((
                        ToolLeakKind::Other,
                        "unknown".into(),
                        None,
                    ));
                    tool_results.push(RawToolResult {
                        kind: tk,
                        label,
                        chars,
                        file_path: fp,
                    });
                }
            }
        }
    }

    if turns.is_empty() && tool_results.is_empty() {
        return None;
    }

    Some(RawSession {
        id: path.to_string_lossy().into_owned(),
        is_subagent,
        turns,
        tool_results,
        peak_context,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::ToolLeakKind;
    use std::fs;

    #[test]
    fn claude_parses_turns_mcp_bash_rereads_and_subagents() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("projects/p");
        let sub = proj.join("s1/subagents");
        fs::create_dir_all(&sub).unwrap();

        let main_lines = [
            r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-12-09T10:00:00Z","message":{"model":"claude-opus-5-5","usage":{"input_tokens":10,"cache_creation_input_tokens":1000,"cache_read_input_tokens":20000,"output_tokens":300},"content":[{"type":"tool_use","id":"t1","name":"mcp__plugin_atlassian__search","input":{}},{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"cd /tmp && git status"}},{"type":"tool_use","id":"t3","name":"Read","input":{"file_path":"/tmp/foo.rs"}},{"type":"tool_use","id":"t4","name":"Read","input":{"file_path":"/tmp/foo.rs"}}]}}"#,
            r#"{"type":"user","sessionId":"s1","timestamp":"2026-12-09T10:00:01Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"jira_payload"},{"type":"tool_result","tool_use_id":"t2","content":"git_out"},{"type":"tool_result","tool_use_id":"t3","content":"file_body"},{"type":"tool_result","tool_use_id":"t4","content":"file_body"}]}}"#,
        ];
        fs::write(proj.join("s1.jsonl"), main_lines.join("\n")).unwrap();

        let sub_lines = [
            r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-12-09T10:00:02Z","message":{"model":"claude-haiku-4-5","usage":{"input_tokens":5,"cache_creation_input_tokens":100,"cache_read_input_tokens":500,"output_tokens":50},"content":[{"type":"tool_use","id":"ts1","name":"Read","input":{"file_path":"/tmp/foo.rs"}}]}}"#,
            r#"{"type":"user","sessionId":"s1","timestamp":"2026-12-09T10:00:03Z","message":{"content":[{"type":"tool_result","tool_use_id":"ts1","content":"file_body"}]}}"#,
        ];
        fs::write(sub.join("agent-1.jsonl"), sub_lines.join("\n")).unwrap();

        let out = collect_from_roots(&[dir.path().to_path_buf()], None);
        assert!(out.supports_peak_context);
        assert!(!out.cross_window_cumulative);
        assert_eq!(out.sessions.len(), 2);
        let main = out.sessions.iter().find(|s| !s.is_subagent).unwrap();
        let sub_s = out.sessions.iter().find(|s| s.is_subagent).unwrap();
        assert_eq!(main.peak_context, Some(21_010));
        assert!(main
            .tool_results
            .iter()
            .any(|r| r.kind == ToolLeakKind::Mcp && r.label == "mcp:plugin_atlassian"));
        assert!(main
            .tool_results
            .iter()
            .any(|r| r.kind == ToolLeakKind::Shell && r.label == "git"));
        assert_eq!(
            main.tool_results
                .iter()
                .filter(|r| r.kind == ToolLeakKind::Read
                    && r.file_path.as_deref() == Some("/tmp/foo.rs"))
                .count(),
            2
        );
        assert_eq!(sub_s.turns.len(), 1);
    }

    #[test]
    fn claude_filters_entries_by_cutoff_and_skips_malformed_lines() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("projects/p");
        fs::create_dir_all(&proj).unwrap();
        let lines = [
            r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-11-01T10:00:00Z","message":{"model":"claude-opus-5-5","usage":{"input_tokens":1,"cache_creation_input_tokens":100,"cache_read_input_tokens":100,"output_tokens":10},"content":[]}}"#,
            "{broken json line",
            r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-12-09T10:00:00Z","message":{"model":"claude-opus-5-5","usage":{"input_tokens":2,"cache_creation_input_tokens":200,"cache_read_input_tokens":200,"output_tokens":20},"content":[]}}"#,
        ];
        fs::write(proj.join("s1.jsonl"), lines.join("\n")).unwrap();

        let cutoff = DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let out = collect_from_roots(&[dir.path().to_path_buf()], Some(cutoff));
        assert_eq!(out.sessions.len(), 1);
        assert_eq!(out.sessions[0].turns.len(), 1);
        assert_eq!(out.sessions[0].turns[0].output_tokens, 20);
    }
}
