//! Antigravity (agy) transcript.jsonl adapter.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::claude::extract_shell_command;
use super::{AgentAuditInput, AgentKind, RawSession, RawToolResult, RawTurn, ToolLeakKind};

pub fn collect(cutoff: Option<DateTime<Utc>>) -> AgentAuditInput {
    let mut dirs = Vec::new();
    if let Ok(raw) = std::env::var("AGY_BRAIN_DIRS") {
        for p in std::env::split_paths(&raw) {
            if !p.as_os_str().is_empty() {
                dirs.push(p);
            }
        }
    } else if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".gemini/antigravity-cli/brain"));
        dirs.push(home.join(".gemini/antigravity/brain"));
    }
    collect_from_roots(&dirs, cutoff)
}

pub fn collect_from_roots(
    brain_dirs: &[PathBuf],
    cutoff: Option<DateTime<Utc>>,
) -> AgentAuditInput {
    let mut sessions = Vec::new();
    let cutoff_sys: Option<SystemTime> = cutoff.map(SystemTime::from);

    for brain in brain_dirs {
        let Ok(entries) = fs::read_dir(brain) else {
            continue;
        };
        for entry in entries.flatten() {
            let conv_dir = entry.path();
            if !conv_dir.is_dir() {
                continue;
            }
            let transcript = conv_dir.join(".system_generated/logs/transcript.jsonl");
            if !transcript.is_file() {
                continue;
            }
            if let Some(cs) = cutoff_sys {
                if let Ok(meta) = fs::metadata(&transcript) {
                    if let Ok(mtime) = meta.modified() {
                        if mtime < cs {
                            continue;
                        }
                    }
                }
            }
            if let Some(sess) = parse_transcript(&transcript, cutoff) {
                sessions.push(sess);
            }
        }
    }

    AgentAuditInput {
        agent: AgentKind::Agy,
        sessions,
        supports_peak_context: true,
        cross_window_cumulative: false,
    }
}

fn classify_tool_call(tc: &Value) -> (ToolLeakKind, String, Option<String>) {
    let name = tc.get("name").and_then(Value::as_str).unwrap_or("");
    let args = tc.get("args");
    match name {
        "call_mcp_tool" => {
            let server = args
                .and_then(|a| a.get("ServerName"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            (ToolLeakKind::Mcp, format!("mcp:{server}"), None)
        }
        "run_command" => {
            let cmd = args
                .and_then(|a| a.get("CommandLine"))
                .and_then(Value::as_str)
                .unwrap_or("");
            (ToolLeakKind::Shell, extract_shell_command(cmd), None)
        }
        "read_file" | "view_file" => {
            let fp = args
                .and_then(|a| a.get("Path").or_else(|| a.get("AbsolutePath")))
                .and_then(Value::as_str)
                .map(String::from);
            (ToolLeakKind::Read, name.to_string(), fp)
        }
        _ => (ToolLeakKind::Other, name.to_string(), None),
    }
}

fn parse_transcript(path: &Path, cutoff: Option<DateTime<Utc>>) -> Option<RawSession> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut turns = Vec::new();
    let mut tool_results = Vec::new();
    let mut peak_context: Option<u64> = None;
    let mut pending_calls: VecDeque<(ToolLeakKind, String, Option<String>)> = VecDeque::new();

    for line in reader.lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(c) = cutoff {
            if let Some(ts_str) = v.get("created_at").and_then(Value::as_str) {
                if let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) {
                    if ts.with_timezone(&Utc) < c {
                        continue;
                    }
                }
            }
        }
        let step_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        if step_type == "PLANNER_RESPONSE" {
            let input = v.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
            let cr = v
                .get("cache_read_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output = v.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
            if input > 0 || cr > 0 || output > 0 {
                let ctx = input + cr;
                peak_context = Some(peak_context.map_or(ctx, |p| p.max(ctx)));
                let model = v
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                turns.push(RawTurn {
                    model,
                    turn_count: 1,
                    input_tokens: input,
                    cache_write_tokens: 0,
                    cache_read_tokens: cr,
                    output_tokens: output,
                    context_tokens: Some(ctx),
                    explicit_cost_usd: None,
                });
            }
            if let Some(calls) = v.get("tool_calls").and_then(Value::as_array) {
                for tc in calls {
                    pending_calls.push_back(classify_tool_call(tc));
                }
            }
        } else if step_type != "USER_INPUT" && !step_type.is_empty() {
            if let Some(content) = v.get("content").and_then(Value::as_str) {
                if let Some((tk, label, fp)) = pending_calls.pop_front() {
                    tool_results.push(RawToolResult {
                        kind: tk,
                        label,
                        chars: content.chars().count(),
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
        is_subagent: false,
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
    fn agy_parses_planner_responses_and_links_tool_results() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("conv-1/.system_generated/logs");
        fs::create_dir_all(&logs).unwrap();

        let lines = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-10T07:53:12Z","content":"hi"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-10T07:53:14Z","model":"claude-opus-5-5-medium","input_tokens":20000,"cache_read_tokens":9000,"output_tokens":400,"tool_calls":[{"name":"call_mcp_tool","args":{"ServerName":"serena","ToolName":"find_symbol"}},{"name":"run_command","args":{"CommandLine":"cargo test --workspace"}},{"name":"read_file","args":{"Path":"/a/b.rs"}}]}"#,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","created_at":"2026-12-10T07:53:15Z","content":"mcp_result_payload"}"#,
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","created_at":"2026-12-10T07:53:16Z","content":"cargo_test_output"}"#,
            r#"{"step_index":4,"source":"MODEL","type":"GENERIC","created_at":"2026-12-10T07:53:17Z","content":"file_contents"}"#,
        ];
        fs::write(logs.join("transcript.jsonl"), lines.join("\n")).unwrap();

        let out = collect_from_roots(&[dir.path().to_path_buf()], None);
        assert!(out.supports_peak_context);
        assert_eq!(out.sessions.len(), 1);
        let s = &out.sessions[0];
        assert_eq!(s.turns.len(), 1);
        assert_eq!(s.turns[0].input_tokens, 20_000);
        assert_eq!(s.turns[0].cache_read_tokens, 9_000);
        assert_eq!(s.turns[0].output_tokens, 400);
        assert_eq!(s.peak_context, Some(29_000));
        assert!(s
            .tool_results
            .iter()
            .any(|r| r.kind == ToolLeakKind::Mcp && r.label == "mcp:serena"));
        assert!(s
            .tool_results
            .iter()
            .any(|r| r.kind == ToolLeakKind::Shell && r.label == "cargo"));
        assert!(s
            .tool_results
            .iter()
            .any(|r| r.kind == ToolLeakKind::Read && r.file_path.as_deref() == Some("/a/b.rs")));
    }

    #[test]
    fn agy_skips_malformed_lines_and_respects_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("conv-2/.system_generated/logs");
        fs::create_dir_all(&logs).unwrap();

        let lines = [
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-11-01T07:00:00Z","model":"gemini-2.5-pro","input_tokens":1000,"cache_read_tokens":0,"output_tokens":50}"#,
            "{not valid json",
            r#"{"step_index":2,"type":"PLANNER_RESPONSE","created_at":"2026-12-10T07:00:00Z","model":"gemini-2.5-pro","input_tokens":2000,"cache_read_tokens":500,"output_tokens":75}"#,
        ];
        fs::write(logs.join("transcript.jsonl"), lines.join("\n")).unwrap();

        let cutoff = DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let out = collect_from_roots(&[dir.path().to_path_buf()], Some(cutoff));
        assert_eq!(out.sessions.len(), 1);
        assert_eq!(out.sessions[0].turns.len(), 1);
        assert_eq!(out.sessions[0].turns[0].output_tokens, 75);
    }
}
