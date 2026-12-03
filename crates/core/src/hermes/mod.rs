//! Hermes Agent module: `$HERMES_HOME` (default `~/.hermes`).
//!
//! - Sessions live in `state.db` (SQLite). `session_model_usage` has one row
//!   per model/task per session; the earliest row's input + cache tokens is
//!   the start cost of the session's first request.
//! - MCP servers are `mcp_servers.<name>` maps in `config.yaml`; Hermes
//!   switches one off with `enabled: false`.
//! - Skills are `skills/**/SKILL.md`; their front matter is listed at start.
//! - Global instructions: `SOUL.md`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::agent::Agent;
use crate::claude::measure::headline;
use crate::claude::sources::{calibrate, estimate_tokens_n, source};
use crate::config_edit::edit_text;
use crate::mcp_probe::{probe_config, Probe};
use crate::model::{AgentKind, Flag, Installation, Measurement, Source, SourceKind};
use crate::store::Store;

pub struct HermesAgent;

fn home_dir(home: &Path, env: &HashMap<String, String>) -> PathBuf {
    env.get("HERMES_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".hermes"))
}

pub fn discover(home: &Path, env: &HashMap<String, String>) -> Vec<Installation> {
    let dir = home_dir(home, env);
    if !dir.join("config.yaml").exists() && !dir.join("state.db").exists() {
        return vec![];
    }
    let label = match dir.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => dir.display().to_string(),
    };
    vec![Installation {
        agent: AgentKind::Hermes,
        id: format!("hermes:{label}"),
        config_dir: dir,
        label,
    }]
}

/// Start cost of each top-level session: tokens of its first model request.
pub fn measure_dir(dir: &Path) -> Vec<Measurement> {
    let Ok(db) = Connection::open_with_flags(
        dir.join("state.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return vec![];
    };
    let sql = "SELECT u.session_id, u.first_seen,
                      u.input_tokens + u.cache_read_tokens + u.cache_write_tokens
               FROM session_model_usage u JOIN sessions s ON s.id = u.session_id
               WHERE s.parent_session_id IS NULL AND u.first_seen IS NOT NULL
                 AND u.first_seen = (SELECT min(first_seen) FROM session_model_usage
                                     WHERE session_id = u.session_id)
               ORDER BY u.first_seen";
    let Ok(mut stmt) = db.prepare(sql) else {
        return vec![];
    };
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, f64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    });
    let Ok(rows) = rows else { return vec![] };
    rows.flatten()
        .filter_map(|(id, at, n)| {
            let at = DateTime::<Utc>::from_timestamp(at as i64, 0)?;
            Some(Measurement {
                session_id: id,
                at,
                start_tokens: u32::try_from(n.max(0)).unwrap_or(u32::MAX),
            })
        })
        .collect()
}

fn config(dir: &Path) -> Value {
    fs::read_to_string(dir.join("config.yaml"))
        .ok()
        .and_then(|t| serde_yaml::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

fn boolish(v: &Value, default: bool) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => !matches!(s.to_lowercase().as_str(), "false" | "no" | "off" | "0"),
        Value::Null => default,
        _ => default,
    }
}

/// `(name, config, enabled)` for every configured MCP server.
fn mcp_servers(dir: &Path) -> Vec<(String, Value, bool)> {
    let cfg = config(dir);
    let Some(servers) = cfg["mcp_servers"].as_object() else {
        return vec![];
    };
    servers
        .iter()
        .map(|(n, c)| {
            let on = boolish(&c["enabled"], true) && !boolish(&c["disabled"], false);
            (n.clone(), c.clone(), on)
        })
        .collect()
}

fn skills(dir: &Path) -> Vec<(String, usize)> {
    let mut out = vec![];
    let mut stack = vec![dir.join("skills")];
    while let Some(d) = stack.pop() {
        let Ok(it) = fs::read_dir(&d) else { continue };
        for e in it.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n == "SKILL.md") {
                let Ok(text) = fs::read_to_string(&p) else {
                    continue;
                };
                let front = text.split("---").nth(1).unwrap_or("");
                let name = p
                    .parent()
                    .and_then(|x| x.file_name())
                    .map(|x| x.to_string_lossy().to_string())
                    .unwrap_or_default();
                out.push((name, front.len()));
            }
        }
    }
    out.sort();
    out
}

pub fn sources(inst: &Installation, store: &Store) -> Vec<Source> {
    let dir = &inst.config_dir;
    let mut list = vec![];
    if let Ok(t) = fs::read_to_string(dir.join("SOUL.md")) {
        list.push(source(
            "instructions:SOUL.md".into(),
            SourceKind::Instructions,
            "SOUL.md".into(),
            estimate_tokens_n(t.len()),
            true,
            false,
            vec![],
        ));
    }
    for (name, chars) in skills(dir) {
        list.push(source(
            format!("skill:{name}"),
            SourceKind::Skill,
            name,
            estimate_tokens_n(chars),
            true,
            false,
            vec![],
        ));
    }
    for (name, cfg, on) in mcp_servers(dir) {
        let mut flags = vec![];
        let tokens = if on {
            match probe_config(&cfg, store) {
                Probe::Tools { schema_chars, .. } => estimate_tokens_n(schema_chars),
                Probe::Failed(_) => {
                    flags.push(Flag::NotConnecting);
                    0
                }
                Probe::Remote => {
                    flags.push(Flag::Remote);
                    0
                }
            }
        } else {
            0
        };
        list.push(source(
            format!("mcp:{name}"),
            SourceKind::McpServer,
            name,
            tokens,
            on,
            true,
            flags,
        ));
    }
    list.sort_by_key(|s| std::cmp::Reverse(s.tokens));
    calibrate(&mut list, headline(&measure_dir(dir), Utc::now()));
    list
}

/// Line-level YAML edit that keeps comments: inside `mcp_servers:` find the
/// `<name>:` block and set or drop its `enabled: false` line.
pub fn toggle_yaml(text: &str, name: &str, on: bool) -> Result<String> {
    let lines: Vec<&str> = text.lines().collect();
    let indent = |l: &str| l.len() - l.trim_start().len();
    let Some(root) = lines.iter().position(|l| l.trim_end() == "mcp_servers:") else {
        bail!("no mcp_servers in config.yaml");
    };
    let mut i = root + 1;
    let mut header = None;
    while i < lines.len() {
        let l = lines[i];
        if !l.trim().is_empty() && !l.trim_start().starts_with('#') {
            if indent(l) == 0 {
                break;
            }
            if l.trim_end() == format!("{}{name}:", " ".repeat(indent(l))) && header.is_none() {
                header = Some(i);
                break;
            }
        }
        i += 1;
    }
    let Some(h) = header else {
        bail!("no MCP server {name} in config.yaml");
    };
    let base = indent(lines[h]);
    let mut end = h + 1;
    let mut child = None;
    while end < lines.len() {
        let l = lines[end];
        if !l.trim().is_empty() && !l.trim_start().starts_with('#') {
            if indent(l) <= base {
                break;
            }
            child.get_or_insert(indent(l));
        }
        end += 1;
    }
    let child = child.unwrap_or(base + 2);
    let mut out: Vec<String> = vec![];
    for (j, l) in lines.iter().enumerate() {
        let own = j > h && j < end && indent(l) == child;
        let t = l.trim_start();
        if own && (t.starts_with("enabled:") || t.starts_with("disabled:")) {
            continue;
        }
        out.push(l.to_string());
        if j == h && !on {
            out.push(format!("{}enabled: false", " ".repeat(child)));
        }
    }
    let mut s = out.join("\n");
    if text.ends_with('\n') {
        s.push('\n');
    }
    Ok(s)
}

pub fn set_enabled(inst: &Installation, store: &Store, source_id: &str, on: bool) -> Result<()> {
    let Some(name) = source_id.strip_prefix("mcp:") else {
        bail!("{source_id} cannot be switched in Hermes yet");
    };
    let path = inst.config_dir.join("config.yaml");
    edit_text(&path, &store.backups_dir(), |before| {
        toggle_yaml(before.unwrap_or(""), name, on)
    })
}

pub fn mcp_commands(inst: &Installation) -> Vec<String> {
    mcp_servers(&inst.config_dir)
        .into_iter()
        .filter_map(|(_, c, _)| {
            let cmd = c["command"].as_str()?.to_string();
            let args = c["args"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str());
            Some(
                std::iter::once(cmd.as_str())
                    .chain(args)
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        })
        .collect()
}

impl Agent for HermesAgent {
    fn discover(&self, home: &Path, env: &HashMap<String, String>) -> Vec<Installation> {
        discover(home, env)
    }
    fn measured(&self, inst: &Installation) -> Vec<Measurement> {
        measure_dir(&inst.config_dir)
    }
    fn sources(&self, inst: &Installation, store: &Store) -> Vec<Source> {
        sources(inst, store)
    }
    fn set_enabled(&self, inst: &Installation, store: &Store, id: &str, on: bool) -> Result<()> {
        set_enabled(inst, store, id, on)
    }
    fn mcp_commands(&self, inst: &Installation) -> Vec<String> {
        mcp_commands(inst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CFG: &str = "# top\nmodel: x\nmcp_servers:\n  docs:\n    command: npx   # keep\n    args:\n      - -y\n      - docs-mcp\n  other:\n    url: https://e.com/mcp\nweb:\n  backend: y\n";

    #[test]
    fn toggle_round_trip_keeps_the_file() {
        let off = toggle_yaml(CFG, "docs", false).unwrap();
        assert!(
            off.contains("  docs:\n    enabled: false\n    command"),
            "{off}"
        );
        let v: Value = serde_yaml::from_str(&off).unwrap();
        assert_eq!(v["mcp_servers"]["docs"]["enabled"], Value::Bool(false));
        assert_eq!(toggle_yaml(&off, "docs", true).unwrap(), CFG);
        assert!(toggle_yaml(CFG, "nope", false).is_err());
    }

    #[test]
    fn measures_first_request_from_state_db() {
        let d = tempfile::tempdir().unwrap();
        let db = Connection::open(d.path().join("state.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE sessions(id TEXT, parent_session_id TEXT);
             CREATE TABLE session_model_usage(session_id TEXT, input_tokens INT,
               cache_read_tokens INT, cache_write_tokens INT, first_seen REAL);
             INSERT INTO sessions VALUES('a',NULL),('sub','a');
             INSERT INTO session_model_usage VALUES('a',100,20000,0,1796314115.0),
               ('a',630,0,0,1796314116.0),('sub',5,0,0,1796314117.0);",
        )
        .unwrap();
        let m = measure_dir(d.path());
        assert_eq!(m.len(), 1);
        assert_eq!((m[0].session_id.as_str(), m[0].start_tokens), ("a", 20100));
    }

    #[test]
    fn discovers_hermes_home() {
        let d = tempfile::tempdir().unwrap();
        assert!(discover(d.path(), &HashMap::new()).is_empty());
        fs::create_dir_all(d.path().join(".hermes")).unwrap();
        fs::write(d.path().join(".hermes/config.yaml"), CFG).unwrap();
        assert_eq!(
            discover(d.path(), &HashMap::new())[0].id,
            "hermes:~/.hermes"
        );
        let i = &discover(d.path(), &HashMap::new())[0];
        let names: Vec<_> = mcp_servers(&i.config_dir)
            .into_iter()
            .map(|s| s.0)
            .collect();
        assert_eq!(names, ["docs", "other"]);
    }
}
