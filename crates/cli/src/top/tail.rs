//! The last events of a subagent transcript, one line each.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use agent_gc_core::top::transcript::TAIL_BYTES;
use serde_json::Value;

const TAIL_EVENTS: usize = 30;
const TAIL_CHARS: usize = 80;

fn one_line(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(TAIL_CHARS)
        .collect()
}

fn summarize(v: &Value) -> String {
    let kind = v["type"].as_str().unwrap_or("?");
    let text_of = |c: &Value| match c {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    };
    let (tool, body) = match &v["message"]["content"] {
        Value::Array(blocks) => match blocks.iter().find(|b| b["type"] == "tool_use") {
            Some(b) => (
                b["name"].as_str().unwrap_or("?").to_string(),
                b["input"].to_string(),
            ),
            None => match blocks.first() {
                Some(b) if b["type"] == "tool_result" => {
                    ("tool_result".into(), text_of(&b["content"]))
                }
                Some(b) if b["type"] == "thinking" => ("thinking".into(), text_of(&b["thinking"])),
                Some(b) => (
                    String::new(),
                    b["text"].as_str().unwrap_or_default().to_string(),
                ),
                None => (String::new(), String::new()),
            },
        },
        Value::Null => (
            v["subtype"].as_str().unwrap_or_default().to_string(),
            text_of(&v["content"]),
        ),
        c => (String::new(), text_of(c)),
    };
    let head = if tool.is_empty() {
        kind.to_string()
    } else {
        format!("{kind} {tool}")
    };
    format!("{head} {}", one_line(&body)).trim_end().to_string()
}

/// One line per transcript event (role/type, tool name, first 80 chars), the last `n`.
pub fn tail_lines(text: &str, n: usize) -> Vec<String> {
    let all: Vec<String> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|v| summarize(&v))
        .collect();
    all[all.len().saturating_sub(n)..].to_vec()
}

/// Last events of a transcript, reading only its last `TAIL_BYTES`.
pub(super) fn read_tail(path: &Path) -> std::io::Result<Vec<String>> {
    let mut f = std::fs::File::open(path)?;
    let start = f.metadata()?.len().saturating_sub(TAIL_BYTES);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let text = match text.find('\n') {
        Some(i) if start > 0 => &text[i + 1..],
        _ => &text[..],
    };
    Ok(tail_lines(text, TAIL_EVENTS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_lines_summarize_last_events() {
        let long = "x".repeat(200);
        let text = [
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"first\"}}".to_string(),
            "not json".to_string(),
            format!("{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{long}\"}}]}}}}"),
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"name\":\"Bash\",\"input\":{\"command\":\"ls -la\"}}]}}".to_string(),
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"content\":\"file.txt\"}]}}".to_string(),
        ]
        .join("\n");
        let lines = tail_lines(&text, 3);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].starts_with("assistant"), "{lines:?}");
        assert_eq!(lines[0].chars().filter(|c| *c == 'x').count(), 80);
        assert!(
            lines[1].contains("Bash") && lines[1].contains("ls -la"),
            "{lines:?}"
        );
        assert!(
            lines[2].contains("tool_result") && lines[2].contains("file.txt"),
            "{lines:?}"
        );
    }
}
