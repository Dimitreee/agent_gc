//! Hermes Agent module: `$HERMES_HOME` (default `~/.hermes`).
//!
//! - Start cost: measured only for sessions caught at their first request
//!   (see [`starts`]). `state.db`'s `session_model_usage` is an accumulator:
//!   Hermes upserts every API call's delta into one row per (session, model,
//!   task), so a row is the whole session's, except while it holds one call.
//! - MCP servers are `mcp_servers.<name>` maps in `config.yaml`. On/off follows
//!   Hermes' one reader (`tools/mcp/common.py::mcp_server_enabled`): `enabled`
//!   absent, null or unparseable means on; a legacy `disabled: true` wins.
//! - Skills are `SKILL.md` files under `skills/` and `skills.external_dirs`;
//!   their front matter is listed at start unless named in `skills.disabled`,
//!   which is also how they are switched.
//! - Global instructions: `SOUL.md`.
//! - Live sessions (for `top`): `runtime/active_sessions.json`, see [`live`].

pub mod db;
pub mod live;
pub mod starts;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde_json::Value;

use crate::agent::Agent;
use crate::claude::measure::headline;
use crate::claude::sources::{calibrate, estimate_tokens_n, source};
use crate::config_edit::edit_text;
use crate::mcp_probe::{probe_config, Probe};
use crate::model::{AgentKind, Flag, Installation, Measurement, Source, SourceKind};
use crate::store::Store;

/// `data` is Agent GC's data dir, where measured start costs are kept.
pub struct HermesAgent {
    pub data: PathBuf,
}

/// Hermes' own manual: the system prompt points at it, it cannot be disabled.
const ESSENTIAL_SKILLS: &[&str] = &["hermes-agent"];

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

fn parse_yaml(text: &str) -> Option<Value> {
    serde_norway::from_str(text).ok()
}

fn config(dir: &Path) -> Value {
    fs::read_to_string(dir.join("config.yaml"))
        .ok()
        .and_then(|t| parse_yaml(&t))
        .unwrap_or(Value::Null)
}

/// Hermes' `_parse_boolish`: numbers by truthiness, a fixed word list, and
/// `default` for null or anything it does not recognise.
fn boolish(v: &Value, default: bool) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

/// Hermes' `mcp_server_enabled`.
fn server_enabled(cfg: &Value) -> bool {
    boolish(&cfg["enabled"], true) && !boolish(&cfg["disabled"], false)
}

/// `(name, config, enabled)` for every configured MCP server.
fn mcp_servers(dir: &Path) -> Vec<(String, Value, bool)> {
    let cfg = config(dir);
    let Some(servers) = cfg["mcp_servers"].as_object() else {
        return vec![];
    };
    servers
        .iter()
        .map(|(n, c)| (n.clone(), c.clone(), server_enabled(c)))
        .collect()
}

/// Hermes' `parse_config_string_list`: a list, a JSON/Python-style list
/// written as a string by `hermes config set`, or one bare name.
fn string_list(v: &Value) -> Vec<String> {
    let items = match v {
        Value::String(s) if s.trim_start().starts_with('[') => match parse_yaml(s) {
            Some(Value::Array(a)) => a,
            _ => vec![v.clone()],
        },
        Value::String(_) => vec![v.clone()],
        Value::Array(a) => a.clone(),
        _ => vec![],
    };
    items
        .iter()
        .map(|i| match i {
            Value::String(s) => s.trim().to_string(),
            other => other.to_string(),
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// `~`, `${VAR}` and `$VAR` expansion; relative paths are under HERMES_HOME.
fn expand_dir(raw: &str, hermes_home: &Path) -> PathBuf {
    let mut s = String::new();
    let mut rest = raw.trim();
    if let Some(r) = rest.strip_prefix('~') {
        if r.is_empty() || r.starts_with('/') {
            s.push_str(&dirs::home_dir().unwrap_or_default().to_string_lossy());
            rest = r;
        }
    }
    while let Some(i) = rest.find('$') {
        s.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let (name, tail) = if let Some(b) = after.strip_prefix('{') {
            match b.find('}') {
                Some(e) => (&b[..e], &b[e + 1..]),
                None => ("", after),
            }
        } else {
            let e = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..e], &after[e..])
        };
        match std::env::var(name) {
            Ok(v) if !name.is_empty() => s.push_str(&v),
            _ => s.push('$'),
        }
        rest = if name.is_empty() { after } else { tail };
    }
    s.push_str(rest);
    let p = PathBuf::from(s);
    if p.is_absolute() {
        p
    } else {
        hermes_home.join(p)
    }
}

fn skill_roots(dir: &Path, cfg: &Value) -> Vec<PathBuf> {
    let local = dir.join("skills");
    let mut roots = vec![local.clone()];
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mut seen: HashSet<PathBuf> = HashSet::from([canon(&local)]);
    for raw in string_list(&cfg["skills"]["external_dirs"]) {
        let p = expand_dir(&raw, dir);
        if p.is_dir() && seen.insert(canon(&p)) {
            roots.push(p);
        }
    }
    roots
}

/// Never scanned for skills (Hermes' `EXCLUDED_SKILL_DIRS` and
/// `SKILL_SUPPORT_DIRS`: a skill's own references, templates, ...).
const SKIPPED_DIRS: &[&str] = &[
    ".git",
    ".github",
    ".hub",
    ".archive",
    ".curator_backups",
    ".locks",
    ".hermes-dist",
    ".venv",
    "venv",
    "node_modules",
    "site-packages",
    "__pycache__",
    ".tox",
    ".nox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "references",
    "templates",
    "assets",
    "scripts",
];

fn as_list(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a
            .iter()
            .filter_map(|x| x.as_str())
            .map(|x| x.trim().to_lowercase())
            .collect(),
        Value::String(s) => vec![s.trim().to_lowercase()],
        _ => vec![],
    }
}

/// Hermes' offer-time filters that do not depend on the session: the skill's
/// `platforms:` must include this OS, and one of its `environments:` must be
/// active (`kanban` when a toolset list in config.yaml opts into it, `docker`
/// and `s6` from their marker files; unknown tags count as active).
fn offered(front: &Value, cfg: &Value) -> bool {
    let os = match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        _ => "linux",
    };
    let platforms = as_list(&front["platforms"]);
    if !platforms.is_empty() && !platforms.iter().any(|p| p == os) {
        return false;
    }
    let active = |tag: &str| match tag {
        "kanban" => {
            as_list(&cfg["toolsets"]).iter().any(|t| t == "kanban")
                || cfg["platform_toolsets"]
                    .as_object()
                    .is_some_and(|m| m.values().any(|v| as_list(v).iter().any(|t| t == "kanban")))
        }
        "docker" => Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists(),
        "s6" => Path::new("/run/s6").is_dir() || Path::new("/package/admin/s6-overlay").is_dir(),
        _ => true,
    };
    let envs = as_list(&front["environments"]);
    envs.is_empty() || envs.iter().any(|e| active(e))
}

/// `(name, front matter chars, enabled)` of the skills Hermes offers here. A
/// local skill shadows an external one with the same name, as in Hermes.
fn skills(dir: &Path) -> Vec<(String, usize, bool)> {
    let cfg = config(dir);
    let disabled: HashSet<String> = string_list(&cfg["skills"]["disabled"])
        .into_iter()
        .filter(|n| !ESSENTIAL_SKILLS.contains(&n.as_str()))
        .collect();
    let mut out = vec![];
    let mut names = HashSet::new();
    for root in skill_roots(dir, &cfg) {
        let mut found = vec![];
        let mut stack = vec![root];
        while let Some(d) = stack.pop() {
            let Ok(it) = fs::read_dir(&d) else { continue };
            for e in it.flatten() {
                let p = e.path();
                if p.is_dir() {
                    let skip = p
                        .file_name()
                        .is_some_and(|n| SKIPPED_DIRS.contains(&n.to_string_lossy().as_ref()));
                    if !skip {
                        stack.push(p);
                    }
                } else if p.file_name().is_some_and(|n| n == "SKILL.md") {
                    found.push(p);
                }
            }
        }
        found.sort();
        for p in found {
            let Ok(text) = fs::read_to_string(&p) else {
                continue;
            };
            let front = text.split("---").nth(1).unwrap_or("");
            let dir_name = p
                .parent()
                .and_then(|x| x.file_name())
                .map(|x| x.to_string_lossy().to_string())
                .unwrap_or_default();
            let meta = parse_yaml(front).unwrap_or(Value::Null);
            if !offered(&meta, &cfg) {
                continue;
            }
            let name = meta["name"]
                .as_str()
                .map(str::to_string)
                .unwrap_or(dir_name);
            if names.insert(name.clone()) {
                let on = !disabled.contains(&name);
                out.push((name, front.len(), on));
            }
        }
    }
    out.sort();
    out
}

pub fn sources(inst: &Installation, store: &Store) -> Vec<Source> {
    sources_with_probe(inst, store, &crate::mcp_probe::Probing::Start(store))
}

pub fn sources_cached(inst: &Installation, store: &Store) -> Vec<Source> {
    sources_with_probe(inst, store, &crate::mcp_probe::Probing::cached(store))
}

fn sources_with_probe(
    inst: &Installation,
    store: &Store,
    probing: &crate::mcp_probe::Probing,
) -> Vec<Source> {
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
    for (name, chars, on) in skills(dir) {
        let switchable = !ESSENTIAL_SKILLS.contains(&name.as_str());
        list.push(source(
            format!("skill:{name}"),
            SourceKind::Skill,
            name,
            estimate_tokens_n(chars),
            on,
            switchable,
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
    starts::record(store.root(), &inst.id, dir);
    let ms = starts::measured(store.root(), &inst.id);
    calibrate(&mut list, headline(&ms, Utc::now()));
    list
}

fn indent(l: &str) -> usize {
    l.len() - l.trim_start().len()
}

/// A line's content without a trailing ` # comment` (quotes are not tracked:
/// a key containing ` #` is not found, and the edit then refuses).
fn content(l: &str) -> &str {
    let t = l.trim();
    if t.starts_with('#') {
        return "";
    }
    match t.find(" #") {
        Some(i) => t[..i].trim_end(),
        None => t,
    }
}

/// The key of a `key:` line that opens a block (nothing after the colon).
fn block_key(l: &str) -> Option<&str> {
    let k = content(l).strip_suffix(':')?.trim();
    let unq = k
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .or_else(|| k.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')));
    Some(unq.unwrap_or(k))
}

/// `config` with `mcp_servers.<name>`'s on/off keys dropped, to compare a
/// file before and after a toggle.
fn without_switch(mut config: Value, name: &str) -> Value {
    let server = config
        .get_mut("mcp_servers")
        .and_then(|m| m.get_mut(name))
        .and_then(Value::as_object_mut);
    if let Some(s) = server {
        s.remove("enabled");
        s.remove("disabled");
    }
    config
}

/// Line-level YAML edit that keeps comments, formatting and every other value:
/// inside the top-level `mcp_servers:` block find the `<name>:` block, drop
/// its `enabled:`/`disabled:` lines and, to switch off, add `enabled: false`.
/// The result is parsed back and must differ from the input only in that
/// server's switch; anything else (flow style, unusual layout) is refused
/// rather than written.
pub fn toggle_yaml(text: &str, name: &str, on: bool) -> Result<String> {
    let before = parse_yaml(text).context("config.yaml is not valid YAML")?;
    let lines: Vec<&str> = text.lines().collect();
    let live = |l: &str| !content(l).is_empty();
    let Some(root) = lines
        .iter()
        .position(|l| indent(l) == 0 && content(l) == "mcp_servers:")
    else {
        bail!("no mcp_servers block in config.yaml");
    };
    // Servers sit at the indent of the first line under `mcp_servers:`.
    let mut server_indent = None;
    let mut header = None;
    for (i, l) in lines.iter().enumerate().skip(root + 1) {
        if !live(l) {
            continue;
        }
        if indent(l) == 0 {
            break;
        }
        let si = *server_indent.get_or_insert(indent(l));
        if indent(l) == si && block_key(l) == Some(name) {
            header = Some(i);
            break;
        }
    }
    let Some(h) = header else {
        bail!("no MCP server {name} in config.yaml (or not in block style)");
    };
    let base = indent(lines[h]);
    let mut end = h + 1;
    let mut child = None;
    while end < lines.len() {
        let l = lines[end];
        if live(l) {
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
        let t = content(l);
        if own && (t.starts_with("enabled:") || t.starts_with("disabled:")) {
            continue;
        }
        out.push(l.to_string());
        if j == h && !on {
            out.push(format!("{}enabled: false", " ".repeat(child)));
        }
    }
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut s = out.join(newline);
    if text.ends_with('\n') {
        s.push_str(newline);
    }
    let after = parse_yaml(&s).context("edit would break config.yaml; left unchanged")?;
    if server_enabled(&after["mcp_servers"][name]) != on
        || without_switch(before, name) != without_switch(after, name)
    {
        bail!("cannot switch MCP server {name} safely in this config.yaml layout; left unchanged");
    }
    Ok(s)
}

/// A YAML double-quoted scalar.
fn quoted(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

/// `config` with `skills.disabled` dropped, to compare a file before and
/// after a skill switch.
fn without_disabled_skills(mut config: Value) -> Value {
    let empty = match config.get_mut("skills").and_then(Value::as_object_mut) {
        Some(s) => {
            s.remove("disabled");
            s.is_empty()
        }
        None => false,
    };
    if empty {
        if let Some(c) = config.as_object_mut() {
            c.remove("skills");
        }
    }
    config
}

/// Line-level edit of `skills.disabled`, keeping every other line. The list
/// is rewritten as a block list of quoted names (an existing value in any
/// style is replaced, its lines only); a missing `skills:` or `disabled:` is
/// added. Like [`toggle_yaml`], the result is parsed back and must differ
/// from the input only in that list.
pub fn toggle_skill_yaml(text: &str, name: &str, on: bool) -> Result<String> {
    if ESSENTIAL_SKILLS.contains(&name) {
        bail!("{name} is Hermes' own manual and cannot be switched off");
    }
    let before = parse_yaml(text).context("config.yaml is not valid YAML")?;
    let mut names = string_list(&before["skills"]["disabled"]);
    if names.iter().any(|n| n == name) != on {
        return Ok(text.to_string()); // already as asked
    }
    names.retain(|n| n != name);
    if !on {
        names.push(name.to_string());
    }
    let lines: Vec<&str> = text.lines().collect();
    let live = |l: &str| !content(l).is_empty();
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    let root = lines
        .iter()
        .position(|l| indent(l) == 0 && content(l) == "skills:");
    let block = |key_indent: usize| -> Vec<String> {
        if names.is_empty() {
            return vec![format!("{}disabled: []", " ".repeat(key_indent))];
        }
        std::iter::once(format!("{}disabled:", " ".repeat(key_indent)))
            .chain(
                names
                    .iter()
                    .map(|n| format!("{}- {}", " ".repeat(key_indent + 2), quoted(n))),
            )
            .collect()
    };
    match root {
        None => {
            if text
                .lines()
                .any(|l| indent(l) == 0 && content(l).starts_with("skills:"))
            {
                bail!("skills in config.yaml is not in block style; left unchanged");
            }
            if out.last().is_some_and(|l| !l.trim().is_empty()) {
                out.push(String::new());
            }
            out.push("skills:".into());
            out.extend(block(2));
        }
        Some(r) => {
            // The block's children and where it ends.
            let mut end = r + 1;
            let mut child = None;
            while end < lines.len() {
                let l = lines[end];
                if live(l) {
                    if indent(l) == 0 {
                        break;
                    }
                    child.get_or_insert(indent(l));
                }
                end += 1;
            }
            let child = child.unwrap_or(2);
            let key = (r + 1..end).find(|&i| {
                indent(lines[i]) == child
                    && (content(lines[i]) == "disabled:"
                        || content(lines[i]).starts_with("disabled: "))
            });
            match key {
                None => {
                    let at = r + 1;
                    out.splice(at..at, block(child));
                }
                Some(k) => {
                    // The value: deeper lines, or `- ` items at the key's indent.
                    let mut stop = k + 1;
                    while stop < end {
                        let l = lines[stop];
                        let item = indent(l) == child && content(l).starts_with('-');
                        if live(l) && indent(l) <= child && !item {
                            break;
                        }
                        stop += 1;
                    }
                    // Trailing blank or comment lines belong to what follows.
                    while stop > k + 1 && !live(lines[stop - 1]) {
                        stop -= 1;
                    }
                    out.splice(k..stop, block(child));
                }
            }
        }
    }
    let mut s = out.join(newline);
    if text.ends_with('\n') || root.is_none() {
        s.push_str(newline);
    }
    let after = parse_yaml(&s).context("edit would break config.yaml; left unchanged")?;
    let now: HashSet<String> = string_list(&after["skills"]["disabled"])
        .into_iter()
        .collect();
    if now != names.iter().cloned().collect::<HashSet<_>>()
        || without_disabled_skills(before) != without_disabled_skills(after)
    {
        bail!("cannot switch skill {name} safely in this config.yaml layout; left unchanged");
    }
    Ok(s)
}

pub fn set_enabled(inst: &Installation, store: &Store, source_id: &str, on: bool) -> Result<()> {
    let path = inst.config_dir.join("config.yaml");
    if let Some(name) = source_id.strip_prefix("mcp:") {
        return edit_text(&path, &store.backups_dir(), |before| {
            toggle_yaml(before.unwrap_or(""), name, on)
        });
    }
    if let Some(name) = source_id.strip_prefix("skill:") {
        if !skills(&inst.config_dir).iter().any(|(n, _, _)| n == name) {
            bail!("no skill {name} in {}", inst.label);
        }
        return edit_text(&path, &store.backups_dir(), |before| {
            toggle_skill_yaml(before.unwrap_or(""), name, on)
        });
    }
    bail!("{source_id} cannot be switched in Hermes")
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
        starts::record(&self.data, &inst.id, &inst.config_dir);
        starts::measured(&self.data, &inst.id)
    }
    fn sources(&self, inst: &Installation, store: &Store) -> Vec<Source> {
        sources(inst, store)
    }

    fn sources_cached(&self, inst: &Installation, store: &Store) -> Vec<Source> {
        sources_cached(inst, store)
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
        let v = parse_yaml(&off).unwrap();
        assert_eq!(v["mcp_servers"]["docs"]["enabled"], Value::Bool(false));
        // `y` stays `y`: Hermes' own `config set` rewrites it to `true`.
        assert!(off.ends_with("backend: y\n"));
        assert_eq!(toggle_yaml(&off, "docs", true).unwrap(), CFG);
        assert!(toggle_yaml(CFG, "nope", false).is_err());
    }

    #[test]
    fn toggle_handles_comments_quotes_legacy_key_and_crlf() {
        let cfg = "mcp_servers:   # servers\n  \"my.srv\":   # quoted\n    disabled: true\n    url: https://e.com\n";
        let on = toggle_yaml(cfg, "my.srv", true).unwrap();
        assert_eq!(
            on,
            "mcp_servers:   # servers\n  \"my.srv\":   # quoted\n    url: https://e.com\n"
        );
        let crlf = CFG.replace('\n', "\r\n");
        let off = toggle_yaml(&crlf, "docs", false).unwrap();
        assert!(off.contains("  docs:\r\n    enabled: false\r\n"));
        assert!(!off.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn toggle_refuses_what_it_cannot_edit_safely() {
        // flow style
        let flow = "mcp_servers:\n  docs: {command: npx}\n";
        assert!(toggle_yaml(flow, "docs", false).is_err());
        // a nested key with the server's name is not the server
        let nested =
            "mcp_servers:\n  a:\n    env:\n      docs:\n        x: 1\n  docs:\n    command: npx\n";
        let off = toggle_yaml(nested, "docs", false).unwrap();
        assert!(
            off.ends_with("  docs:\n    enabled: false\n    command: npx\n"),
            "{off}"
        );
        assert!(toggle_yaml("not: [valid", "docs", false).is_err());
    }

    #[test]
    fn enabled_follows_hermes_reader() {
        let v = |s: &str| parse_yaml(s).unwrap();
        assert!(server_enabled(&v("command: x")));
        assert!(!server_enabled(&v("enabled: false")));
        assert!(!server_enabled(&v("enabled: 'off'")));
        assert!(!server_enabled(&v("enabled: 0")));
        assert!(server_enabled(&v("enabled: maybe")));
        assert!(server_enabled(&v("disabled: maybe")));
        assert!(!server_enabled(&v("enabled: true\ndisabled: true")));
    }

    fn disabled_skills(text: &str) -> Vec<String> {
        string_list(&parse_yaml(text).unwrap()["skills"]["disabled"])
    }

    #[test]
    fn skill_switch_edits_only_the_disabled_list() {
        // no skills block: one is appended
        let off = toggle_skill_yaml(CFG, "alpha", false).unwrap();
        assert!(off.starts_with(CFG), "{off}");
        assert!(
            off.ends_with("\nskills:\n  disabled:\n    - \"alpha\"\n"),
            "{off}"
        );
        // back on: the list empties, nothing else moves
        let on = toggle_skill_yaml(&off, "alpha", true).unwrap();
        assert!(disabled_skills(&on).is_empty());
        assert!(on.starts_with(CFG));
        // already on: untouched
        assert_eq!(toggle_skill_yaml(CFG, "alpha", true).unwrap(), CFG);
        // hermes-agent is never switched off
        assert!(toggle_skill_yaml(CFG, "hermes-agent", false).is_err());
    }

    #[test]
    fn skill_switch_replaces_any_list_style_and_keeps_neighbours() {
        let block = "skills:\n  # nudge\n  creation_nudge_interval: 15\n  disabled:\n  - a   # first\n  - b\n\n  # external\n  external_dirs: []\nagent:\n  x: 1\n";
        let out = toggle_skill_yaml(block, "c", false).unwrap();
        assert_eq!(disabled_skills(&out), ["a", "b", "c"]);
        assert!(out.contains("  creation_nudge_interval: 15\n  disabled:\n    - \"a\"\n    - \"b\"\n    - \"c\"\n\n  # external\n  external_dirs: []\nagent:"), "{out}");
        let flow = "skills:\n  disabled: [a, b]\n  external_dirs: []\n";
        let out = toggle_skill_yaml(flow, "a", true).unwrap();
        assert_eq!(disabled_skills(&out), ["b"]);
        assert!(out.ends_with("  external_dirs: []\n"));
        let json_string = "skills:\n  disabled: \"['a']\"\n";
        let out = toggle_skill_yaml(json_string, "b", false).unwrap();
        assert_eq!(disabled_skills(&out), ["a", "b"]);
        // a skills block without `disabled:` gets one
        let bare = "skills:\n  creation_nudge_interval: 15\n";
        let out = toggle_skill_yaml(bare, "a", false).unwrap();
        assert_eq!(disabled_skills(&out), ["a"]);
        assert!(out.ends_with("  creation_nudge_interval: 15\n"));
        // flow-style skills is refused
        assert!(toggle_skill_yaml("skills: {disabled: []}\n", "a", false).is_err());
    }

    fn skill(root: &Path, dir: &str, name: Option<&str>) {
        let d = root.join(dir);
        fs::create_dir_all(&d).unwrap();
        let front = name.map(|n| format!("name: {n}\n")).unwrap_or_default();
        fs::write(
            d.join("SKILL.md"),
            format!("---\n{front}description: d\n---\nbody"),
        )
        .unwrap();
    }

    #[test]
    fn skills_respect_disabled_and_external_dirs() {
        let home = tempfile::tempdir().unwrap();
        let ext = tempfile::tempdir().unwrap();
        let h = home.path();
        skill(&h.join("skills"), "cat/alpha", None);
        skill(&h.join("skills"), "hermes-agent", Some("hermes-agent"));
        skill(&h.join("skills"), "b-dir", Some("beta"));
        skill(ext.path(), "x/alpha", None); // shadowed by the local one
        skill(ext.path(), "gamma", None);
        fs::write(
            h.join("config.yaml"),
            format!(
                "skills:\n  disabled: \"['beta', 'hermes-agent']\"\n  external_dirs:\n    - {}\n    - missing\n",
                ext.path().display()
            ),
        )
        .unwrap();
        let got: Vec<(String, bool)> = skills(h).into_iter().map(|(n, _, on)| (n, on)).collect();
        assert_eq!(
            got,
            [
                ("alpha".into(), true),
                ("beta".into(), false),
                ("gamma".into(), true),
                ("hermes-agent".into(), true),
            ]
        );
    }

    #[test]
    fn skills_hermes_does_not_offer_here_are_left_out() {
        let h = tempfile::tempdir().unwrap();
        let root = h.path().join("skills");
        let write = |dir: &str, front: &str| {
            let d = root.join(dir);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("SKILL.md"), format!("---\n{front}---\nbody")).unwrap();
        };
        write("plain", "name: plain\n");
        write("other-os", "name: other-os\nplatforms: [plan9]\n");
        write(
            "this-os",
            &format!("name: this-os\nplatforms: [{}]\n", std::env::consts::OS),
        );
        write("board", "name: board\nenvironments:\n  - kanban\n");
        write("future", "name: future\nenvironments: [some-new-env]\n");
        write("plain/references/inner", "name: inner\n");
        write(".archive/old", "name: old\n");
        let names = |h: &Path| -> Vec<String> { skills(h).into_iter().map(|s| s.0).collect() };
        assert_eq!(names(h.path()), ["future", "plain", "this-os"]);
        // a profile that opts into the kanban toolset offers the kanban skill
        fs::write(
            h.path().join("config.yaml"),
            "platform_toolsets:\n  cli: [web, kanban]\n",
        )
        .unwrap();
        assert_eq!(names(h.path()), ["board", "future", "plain", "this-os"]);
    }

    #[test]
    fn expands_home_vars_and_relative_dirs() {
        let hh = Path::new("/hh");
        std::env::set_var("AGC_HERMES_TEST_DIR", "/v");
        assert_eq!(
            expand_dir("${AGC_HERMES_TEST_DIR}/s", hh),
            PathBuf::from("/v/s")
        );
        assert_eq!(
            expand_dir("$AGC_HERMES_TEST_DIR/s", hh),
            PathBuf::from("/v/s")
        );
        assert_eq!(expand_dir("rel", hh), PathBuf::from("/hh/rel"));
        assert!(expand_dir("~/s", hh).ends_with("s"));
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
        let data = tempfile::tempdir().unwrap();
        let agent = HermesAgent {
            data: data.path().to_path_buf(),
        };
        assert!(agent.measured(i).is_empty());
    }
}
