//! Hermes read-only SQLite (`state.db`) adapter.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};

use super::{AgentAuditInput, AgentKind, RawSession, RawToolResult, RawTurn, ToolLeakKind};

pub fn collect(cutoff: Option<DateTime<Utc>>) -> AgentAuditInput {
    let dir = hermes_home();
    match dir {
        Some(d) => collect_from_dir(&d, cutoff),
        None => empty_input(),
    }
}

fn hermes_home() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("HERMES_HOME") {
        let p = PathBuf::from(raw);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    dirs::home_dir().map(|h| h.join(".hermes"))
}

fn empty_input() -> AgentAuditInput {
    AgentAuditInput {
        agent: AgentKind::Hermes,
        sessions: Vec::new(),
        supports_peak_context: false,
        cross_window_cumulative: true,
    }
}

fn classify_hermes_tool(tool_name: &str) -> (ToolLeakKind, String) {
    let lower = tool_name.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("mcp__") {
        let srv = rest.split("__").next().unwrap_or(rest);
        return (ToolLeakKind::Mcp, format!("mcp:{srv}"));
    }
    if let Some(rest) = lower.strip_prefix("mcp_") {
        let srv = rest.split('_').next().unwrap_or(rest);
        return (ToolLeakKind::Mcp, format!("mcp:{srv}"));
    }
    if matches!(
        lower.as_str(),
        "terminal" | "bash" | "shell" | "run_command" | "execute_command"
    ) {
        return (ToolLeakKind::Shell, tool_name.to_string());
    }
    if matches!(lower.as_str(), "read_file" | "view_file" | "read") {
        return (ToolLeakKind::Read, tool_name.to_string());
    }
    (ToolLeakKind::Other, tool_name.to_string())
}

pub fn collect_from_dir(dir: &Path, cutoff: Option<DateTime<Utc>>) -> AgentAuditInput {
    let path = dir.join("state.db");
    if !path.is_file() {
        return empty_input();
    }
    let Ok(db) = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return empty_input();
    };
    let _ = db.busy_timeout(Duration::from_millis(500));

    let cutoff_ts = cutoff.map_or(f64::NEG_INFINITY, |c| c.timestamp() as f64);

    let mut sessions_map: HashMap<String, RawSession> = HashMap::new();

    // 1. Usage rows from session_model_usage joined with sessions.
    // Check available columns so older Hermes schemas lacking actual_cost_usd
    // or estimated_cost_usd still return token usage.
    let cols: Vec<String> = db
        .prepare("PRAGMA table_info(session_model_usage)")
        .ok()
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(1))
                .ok()
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    let has_col = |name: &str| cols.iter().any(|c| c == name);
    if !cols.is_empty() {
        let calls_expr = if has_col("api_call_count") {
            "COALESCE(u.api_call_count, 1)"
        } else {
            "1"
        };
        let actual_expr = if has_col("actual_cost_usd") {
            "u.actual_cost_usd"
        } else {
            "NULL"
        };
        let est_expr = if has_col("estimated_cost_usd") {
            "u.estimated_cost_usd"
        } else {
            "NULL"
        };
        let usage_sql = format!(
            "SELECT u.session_id, s.parent_session_id,
                    COALESCE(u.model, ''),
                    {calls_expr},
                    COALESCE(u.input_tokens, 0),
                    COALESCE(u.cache_write_tokens, 0),
                    COALESCE(u.cache_read_tokens, 0),
                    COALESCE(u.output_tokens, 0),
                    {actual_expr},
                    {est_expr}
             FROM session_model_usage u
             LEFT JOIN sessions s ON s.id = u.session_id
             WHERE u.last_seen IS NULL OR u.last_seen >= ?1"
        );
        if let Ok(mut stmt) = db.prepare(&usage_sql) {
            if let Ok(rows) = stmt.query_map([cutoff_ts], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?.max(1) as usize,
                    r.get::<_, i64>(4)?.max(0) as u64,
                    r.get::<_, i64>(5)?.max(0) as u64,
                    r.get::<_, i64>(6)?.max(0) as u64,
                    r.get::<_, i64>(7)?.max(0) as u64,
                    r.get::<_, Option<f64>>(8)?,
                    r.get::<_, Option<f64>>(9)?,
                ))
            }) {
                for row in rows.flatten() {
                    let (sid, parent, model, calls, inp, cw, cr, out, actual, est) = row;
                    let entry = sessions_map
                        .entry(sid.clone())
                        .or_insert_with(|| RawSession {
                            id: sid,
                            is_subagent: parent.is_some(),
                            turns: Vec::new(),
                            tool_results: Vec::new(),
                            peak_context: None,
                        });
                    entry.turns.push(RawTurn {
                        model,
                        turn_count: calls,
                        input_tokens: inp,
                        cache_write_tokens: cw,
                        cache_read_tokens: cr,
                        output_tokens: out,
                        context_tokens: None,
                        explicit_cost_usd: actual.or(est),
                    });
                }
            }
        }
    }

    // 2. Tool results from messages.
    let msg_sql = "SELECT session_id, COALESCE(tool_name, ''), COALESCE(content, '')
                   FROM messages
                   WHERE (role = 'tool' OR (tool_name IS NOT NULL AND tool_name != ''))
                     AND (timestamp IS NULL OR timestamp >= ?1)";
    if let Ok(mut stmt) = db.prepare(msg_sql) {
        if let Ok(rows) = stmt.query_map([cutoff_ts], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (sid, tool_name, content) in rows.flatten() {
                if tool_name.is_empty() {
                    continue;
                }
                let (kind, label) = classify_hermes_tool(&tool_name);
                let chars = content.chars().count();
                let entry = sessions_map
                    .entry(sid.clone())
                    .or_insert_with(|| RawSession {
                        id: sid,
                        is_subagent: false,
                        turns: Vec::new(),
                        tool_results: Vec::new(),
                        peak_context: None,
                    });
                entry.tool_results.push(RawToolResult {
                    kind,
                    label,
                    chars,
                    file_path: None,
                });
            }
        }
    }

    let mut sessions: Vec<RawSession> = sessions_map.into_values().collect();
    sessions.sort_by(|a, b| a.id.cmp(&b.id));

    AgentAuditInput {
        agent: AgentKind::Hermes,
        sessions,
        supports_peak_context: false,
        cross_window_cumulative: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::ToolLeakKind;
    use rusqlite::Connection;

    #[test]
    fn hermes_reads_usage_subagents_and_tool_messages() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, parent_session_id TEXT);
             CREATE TABLE session_model_usage (
                session_id TEXT, model TEXT, api_call_count INTEGER,
                input_tokens INTEGER, output_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER,
                estimated_cost_usd REAL, actual_cost_usd REAL,
                last_seen REAL
             );
             CREATE TABLE messages (
                session_id TEXT, role TEXT, content TEXT, tool_name TEXT, timestamp REAL
             );
             INSERT INTO sessions VALUES ('s1', NULL), ('s2', 's1');
             INSERT INTO session_model_usage VALUES
                ('s1', 'claude-sonnet-4-6', 10, 5000, 1000, 20000, 2000, 0.50, 0.42, 1800000000.0),
                ('s2', 'claude-haiku-4-5', 4, 1000, 200, 3000, 0, 0.05, NULL, 1800000010.0);
             INSERT INTO messages VALUES
                ('s1', 'tool', 'shell output text', 'terminal', 1800000005.0),
                ('s1', 'tool', 'jira json payload', 'mcp_atlassian_search', 1800000006.0);",
        )
        .unwrap();
        drop(conn);

        let out = collect_from_dir(dir.path(), None);
        assert!(!out.supports_peak_context);
        assert!(out.cross_window_cumulative);
        assert_eq!(out.sessions.len(), 2);
        let main = out.sessions.iter().find(|s| s.id == "s1").unwrap();
        let sub = out.sessions.iter().find(|s| s.id == "s2").unwrap();
        assert!(!main.is_subagent);
        assert!(sub.is_subagent);
        assert_eq!(main.turns.len(), 1);
        assert_eq!(main.turns[0].turn_count, 10);
        assert_eq!(main.turns[0].explicit_cost_usd, Some(0.42));
        assert_eq!(sub.turns[0].turn_count, 4);
        assert_eq!(sub.turns[0].explicit_cost_usd, Some(0.05));
        assert!(main
            .tool_results
            .iter()
            .any(|r| r.kind == ToolLeakKind::Shell && r.label == "terminal"));
        assert!(main
            .tool_results
            .iter()
            .any(|r| r.kind == ToolLeakKind::Mcp && r.label == "mcp:atlassian"));
    }

    #[test]
    fn hermes_tolerates_missing_tables_and_missing_db() {
        let empty = tempfile::tempdir().unwrap();
        let out = collect_from_dir(empty.path(), None);
        assert!(out.sessions.is_empty());

        let bare = tempfile::tempdir().unwrap();
        let conn = Connection::open(bare.path().join("state.db")).unwrap();
        drop(conn);
        let out2 = collect_from_dir(bare.path(), None);
        assert!(out2.sessions.is_empty());
    }

    #[test]
    fn hermes_falls_back_when_actual_cost_column_missing() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("state.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, parent_session_id TEXT);
             CREATE TABLE session_model_usage (
                session_id TEXT, model TEXT, api_call_count INTEGER,
                input_tokens INTEGER, output_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER,
                estimated_cost_usd REAL, last_seen REAL
             );
             INSERT INTO sessions VALUES ('old1', NULL);
             INSERT INTO session_model_usage VALUES
                ('old1', 'claude-sonnet-4-6', 7, 2000, 400, 8000, 0, 0.19, 1800000000.0);",
        )
        .unwrap();
        drop(conn);

        let out = collect_from_dir(dir.path(), None);
        assert_eq!(out.sessions.len(), 1);
        assert_eq!(out.sessions[0].turns[0].turn_count, 7);
        assert_eq!(out.sessions[0].turns[0].explicit_cost_usd, Some(0.19));
    }
}
