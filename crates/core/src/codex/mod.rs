//! Codex CLI module: `$CODEX_HOME` (default `~/.codex`).
//!
//! - Sessions ("rollouts") live in `sessions/YYYY/MM/DD/rollout-<ts>-<id>.jsonl`.
//!   Each line is `{"timestamp", "type", "payload"}`. `session_meta` carries the
//!   session id and `source` (`cli`, `vscode`, `exec`, ...); model usage is in
//!   `token_usage_record` (`payload.usage`) or, in older files, in
//!   `event_msg` / `token_count` (`payload.info.last_token_usage`). OpenAI's
//!   `input_tokens` already include cached ones.
//! - MCP servers are `[mcp_servers.<name>]` tables in `config.toml`; a server is
//!   switched off with `enabled = false`, which Codex itself understands.
//! - Global instructions: `AGENTS.override.md`, else `AGENTS.md`.
//! - Codex keeps sessions forever (no retention setting), so Agent GC does not
//!   collect them: they are the user's history, not leftovers.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use toml_edit::{DocumentMut, Item};

use crate::agent::Agent;
use crate::claude::measure::headline;
use crate::claude::sources::{calibrate, estimate_tokens_n, source};
use crate::config_edit::edit_text;
use crate::mcp_probe::{probe_config, Probe};
use crate::model::{AgentKind, Flag, Installation, Measurement, Source, SourceKind};
use crate::store::Store;

pub struct CodexAgent;

/// Instruction files Codex reads at most this much of (`project_doc_max_bytes`).
const AGENTS_MD_MAX: usize = 32 * 1024;

fn home_dir(home: &Path, env: &HashMap<String, String>) -> PathBuf {
    env.get("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"))
}

fn label(dir: &Path, home: &Path) -> String {
    match dir.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => dir.display().to_string(),
    }
}

pub fn discover(home: &Path, env: &HashMap<String, String>) -> Vec<Installation> {
    let dir = home_dir(home, env);
    if !dir.join("config.toml").exists() && !dir.join("sessions").is_dir() {
        return vec![];
    }
    let label = label(&dir, home);
    vec![Installation {
        agent: AgentKind::Codex,
        id: format!("codex:{label}"),
        config_dir: dir,
        label,
    }]
}

/// Every plain rollout file (compressed `.jsonl.zst` ones are older than the
/// week the headline looks at).
fn rollouts(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![dir.join("sessions")];
    while let Some(d) = stack.pop() {
        let Ok(it) = fs::read_dir(&d) else { continue };
        for e in it.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n.starts_with("rollout-") && n.ends_with(".jsonl")
            }) {
                out.push(p);
            }
        }
    }
    out
}

/// The start cost of one interactive session: the input tokens of its first
/// model request. `None` for headless sessions or files without usage.
pub fn start_cost(path: &Path) -> Option<Measurement> {
    let f = fs::File::open(path).ok()?;
    let mut meta: Option<(String, DateTime<Utc>)> = None;
    for line in BufReader::new(f).lines().map_while(|l| l.ok()) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let payload = &v["payload"];
        match v["type"].as_str() {
            Some("session_meta") if meta.is_none() => {
                // Headless runs (`codex exec`, MCP, subagents) start differently.
                if !matches!(payload["source"].as_str(), Some("cli" | "vscode")) {
                    return None;
                }
                let at = payload["timestamp"]
                    .as_str()
                    .or(v["timestamp"].as_str())
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())?
                    .with_timezone(&Utc);
                meta = Some((payload["id"].as_str()?.to_string(), at));
            }
            Some("token_usage_record") => {
                return first(meta, &payload["usage"]);
            }
            Some("event_msg")
                if payload["type"] == "token_count" && payload["info"].is_object() =>
            {
                return first(meta, &payload["info"]["last_token_usage"]);
            }
            _ => {}
        }
    }
    None
}

fn first(meta: Option<(String, DateTime<Utc>)>, usage: &Value) -> Option<Measurement> {
    let (session_id, at) = meta?;
    let tokens = usage["input_tokens"].as_u64()?;
    Some(Measurement {
        session_id,
        at,
        start_tokens: u32::try_from(tokens).unwrap_or(u32::MAX),
    })
}

pub fn measure_dir(dir: &Path) -> Vec<Measurement> {
    let mut out: Vec<Measurement> = rollouts(dir).iter().filter_map(|p| start_cost(p)).collect();
    out.sort_by_key(|m| m.at);
    out
}

fn config(dir: &Path) -> DocumentMut {
    fs::read_to_string(dir.join("config.toml"))
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or_default()
}

/// A TOML value as JSON, for the MCP probe.
fn to_json(item: &Item) -> Value {
    match item {
        Item::Value(v) => value_json(v),
        Item::Table(t) => {
            Value::Object(t.iter().map(|(k, v)| (k.to_string(), to_json(v))).collect())
        }
        _ => Value::Null,
    }
}

fn value_json(v: &toml_edit::Value) -> Value {
    use toml_edit::Value as V;
    match v {
        V::String(s) => Value::String(s.value().clone()),
        V::Integer(i) => Value::from(*i.value()),
        V::Float(f) => Value::from(*f.value()),
        V::Boolean(b) => Value::Bool(*b.value()),
        V::Array(a) => Value::Array(a.iter().map(value_json).collect()),
        V::InlineTable(t) => Value::Object(
            t.iter()
                .map(|(k, v)| (k.to_string(), value_json(v)))
                .collect(),
        ),
        V::Datetime(d) => Value::String(d.to_string()),
    }
}

/// `(name, config as JSON, enabled)` for every configured MCP server.
fn mcp_servers(dir: &Path) -> Vec<(String, Value, bool)> {
    let doc = config(dir);
    let Some(servers) = doc.get("mcp_servers").and_then(Item::as_table_like) else {
        return vec![];
    };
    servers
        .iter()
        .map(|(name, item)| {
            let json = to_json(item);
            let on = json["enabled"].as_bool().unwrap_or(true);
            (name.to_string(), json, on)
        })
        .collect()
}

fn instructions(dir: &Path) -> Option<(String, usize)> {
    ["AGENTS.override.md", "AGENTS.md"].iter().find_map(|n| {
        let text = fs::read_to_string(dir.join(n)).ok()?;
        Some((n.to_string(), text.len().min(AGENTS_MD_MAX)))
    })
}

/// Skill descriptions Codex lists at start: `skills/<name>/SKILL.md`.
fn skills(dir: &Path) -> Vec<(String, usize)> {
    let Ok(it) = fs::read_dir(dir.join("skills")) else {
        return vec![];
    };
    let mut out: Vec<(String, usize)> = it
        .flatten()
        .filter_map(|e| {
            let text = fs::read_to_string(e.path().join("SKILL.md")).ok()?;
            let front = text.split("---").nth(1).unwrap_or("");
            Some((e.file_name().to_string_lossy().to_string(), front.len()))
        })
        .collect();
    out.sort();
    out
}

pub fn sources(inst: &Installation, store: &Store) -> Vec<Source> {
    sources_with_probe(inst, &crate::mcp_probe::Probing::Start(store))
}

pub fn sources_cached(inst: &Installation, store: &Store) -> Vec<Source> {
    sources_with_probe(inst, &crate::mcp_probe::Probing::cached(store))
}

fn sources_with_probe(inst: &Installation, probing: &crate::mcp_probe::Probing) -> Vec<Source> {
    let dir = &inst.config_dir;
    let mut list = vec![];
    if let Some((name, chars)) = instructions(dir) {
        list.push(source(
            format!("instructions:{name}"),
            SourceKind::Instructions,
            name,
            estimate_tokens_n(chars),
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
            match probing.get(&cfg) {
                Some(Probe::Tools { schema_chars, .. }) => estimate_tokens_n(schema_chars),
                Some(Probe::Failed(_)) => {
                    flags.push(Flag::NotConnecting);
                    0
                }
                Some(Probe::Remote) => {
                    flags.push(Flag::Remote);
                    0
                }
                None => 0,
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

/// Switch an MCP server with Codex's own `enabled` key; nothing is removed.
pub fn set_enabled(inst: &Installation, store: &Store, source_id: &str, on: bool) -> Result<()> {
    let Some(name) = source_id.strip_prefix("mcp:") else {
        bail!("{source_id} cannot be switched in Codex yet");
    };
    let path = inst.config_dir.join("config.toml");
    edit_text(&path, &store.backups_dir(), |before| {
        let mut doc: DocumentMut = before
            .unwrap_or("")
            .parse()
            .with_context(|| format!("{} is not valid TOML; left as it is", path.display()))?;
        let server = doc
            .get_mut("mcp_servers")
            .and_then(|s| s.get_mut(name))
            .and_then(Item::as_table_like_mut)
            .with_context(|| format!("no MCP server {name} in {}", path.display()))?;
        if on {
            server.remove("enabled");
        } else {
            server.insert("enabled", toml_edit::value(false));
        }
        Ok(doc.to_string())
    })
}

/// Exact command lines of the configured stdio MCP servers.
pub fn mcp_commands(inst: &Installation) -> Vec<String> {
    mcp_servers(&inst.config_dir)
        .into_iter()
        .filter_map(|(_, cfg, _)| {
            let cmd = cfg["command"].as_str()?;
            let args = cfg["args"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str());
            Some(
                std::iter::once(cmd)
                    .chain(args)
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        })
        .collect()
}

impl Agent for CodexAgent {
    fn discover(&self, home: &Path, env: &HashMap<String, String>) -> Vec<Installation> {
        discover(home, env)
    }
    fn measured(&self, inst: &Installation) -> Vec<Measurement> {
        measure_dir(&inst.config_dir)
    }
    fn sources(&self, inst: &Installation, store: &Store) -> Vec<Source> {
        sources(inst, store)
    }

    fn sources_cached(&self, inst: &Installation, store: &Store) -> Vec<Source> {
        sources_cached(inst, store)
    }
    fn set_enabled(
        &self,
        inst: &Installation,
        store: &Store,
        source_id: &str,
        on: bool,
    ) -> Result<()> {
        set_enabled(inst, store, source_id, on)
    }
    fn mcp_commands(&self, inst: &Installation) -> Vec<String> {
        mcp_commands(inst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rollout(dir: &Path, name: &str, lines: &[Value]) -> PathBuf {
        let d = dir.join("sessions/2026/12/01");
        fs::create_dir_all(&d).unwrap();
        let p = d.join(name);
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        fs::write(&p, text).unwrap();
        p
    }

    fn meta(id: &str, source: &str) -> Value {
        json!({"timestamp": "2026-12-01T10:00:00.000Z", "type": "session_meta",
               "payload": {"id": id, "session_id": id, "timestamp": "2026-12-01T10:00:00.000Z",
                           "cwd": "/w", "originator": "codex_cli_rs", "cli_version": "0.1", "source": source}})
    }

    #[test]
    fn start_cost_is_the_first_request_of_an_interactive_session() {
        let d = tempfile::tempdir().unwrap();
        let usage = |n: u64| json!({"type": "token_usage_record", "payload": {"usage": {"input_tokens": n, "cached_input_tokens": 0, "output_tokens": 5, "reasoning_output_tokens": 0, "total_tokens": n + 5}, "turn_token_usage": {}}});
        let p = rollout(
            d.path(),
            "rollout-a.jsonl",
            &[meta("a", "cli"), usage(21000), usage(25000)],
        );
        let m = start_cost(&p).unwrap();
        assert_eq!((m.session_id.as_str(), m.start_tokens), ("a", 21000));
        // Headless runs do not count.
        let p = rollout(
            d.path(),
            "rollout-b.jsonl",
            &[meta("b", "exec"), usage(9000)],
        );
        assert!(start_cost(&p).is_none());
    }

    #[test]
    fn older_token_count_events_are_understood() {
        let d = tempfile::tempdir().unwrap();
        let p = rollout(
            d.path(),
            "rollout-c.jsonl",
            &[
                meta("c", "vscode"),
                json!({"type": "event_msg", "payload": {"type": "token_count", "info": null}}),
                json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"last_token_usage": {"input_tokens": 18000, "cached_input_tokens": 12000}, "total_token_usage": {}}}}),
            ],
        );
        assert_eq!(start_cost(&p).unwrap().start_tokens, 18000);
    }

    #[test]
    fn discovers_codex_home_and_respects_codex_home_env() {
        let d = tempfile::tempdir().unwrap();
        assert!(discover(d.path(), &HashMap::new()).is_empty());
        fs::create_dir_all(d.path().join(".codex")).unwrap();
        fs::write(d.path().join(".codex/config.toml"), "").unwrap();
        let i = discover(d.path(), &HashMap::new());
        assert_eq!(i[0].id, "codex:~/.codex");
        let other = d.path().join("cx");
        fs::create_dir_all(other.join("sessions")).unwrap();
        let env = HashMap::from([("CODEX_HOME".to_string(), other.display().to_string())]);
        assert_eq!(discover(d.path(), &env)[0].config_dir, other);
    }

    const CONFIG: &str = r#"# my codex config
model = "gpt-5"

[mcp_servers.docs]
command = "npx"
args = ["-y", "docs-mcp"]   # keep this comment

[mcp_servers.remote]
url = "https://example.com/mcp"
"#;

    fn inst(dir: &Path) -> Installation {
        Installation {
            agent: AgentKind::Codex,
            id: "codex:x".into(),
            config_dir: dir.to_path_buf(),
            label: "x".into(),
        }
    }

    #[test]
    fn mcp_toggle_round_trip_keeps_the_file() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("config.toml"), CONFIG).unwrap();
        let store = Store::open(d.path().join("gc")).unwrap();
        let i = inst(d.path());
        set_enabled(&i, &store, "mcp:docs", false).unwrap();
        let off = fs::read_to_string(d.path().join("config.toml")).unwrap();
        assert!(off.contains("enabled = false"), "{off}");
        assert!(off.contains("# keep this comment"));
        assert!(
            !mcp_servers(d.path())
                .iter()
                .find(|s| s.0 == "docs")
                .unwrap()
                .2
        );
        set_enabled(&i, &store, "mcp:docs", true).unwrap();
        assert_eq!(
            fs::read_to_string(d.path().join("config.toml")).unwrap(),
            CONFIG
        );
        assert!(set_enabled(&i, &store, "mcp:nope", false).is_err());
        assert!(set_enabled(&i, &store, "skill:x", false).is_err());
    }

    #[test]
    fn mcp_commands_are_exact_command_lines() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("config.toml"), CONFIG).unwrap();
        assert_eq!(mcp_commands(&inst(d.path())), ["npx -y docs-mcp"]);
    }

    #[test]
    fn sources_list_instructions_skills_and_switched_off_servers() {
        let d = tempfile::tempdir().unwrap();
        let cfg = CONFIG.replace(
            "[mcp_servers.remote]",
            "[mcp_servers.remote]\nenabled = false",
        );
        fs::write(d.path().join("config.toml"), cfg).unwrap();
        fs::write(d.path().join("AGENTS.md"), "x".repeat(4000)).unwrap();
        fs::create_dir_all(d.path().join("skills/review")).unwrap();
        fs::write(
            d.path().join("skills/review/SKILL.md"),
            "---\nname: review\ndescription: d\n---\nbody",
        )
        .unwrap();
        let store = Store::open(d.path().join("gc")).unwrap();
        let list = sources(&inst(d.path()), &store);
        let ids: Vec<&str> = list.iter().map(|s| s.id.as_str()).collect();
        assert!(
            ids.contains(&"instructions:AGENTS.md") && ids.contains(&"skill:review"),
            "{ids:?}"
        );
        let remote = list.iter().find(|s| s.id == "mcp:remote").unwrap();
        assert!(!remote.enabled && remote.toggleable);
    }
}
