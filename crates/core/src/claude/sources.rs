//! What a Claude Code installation loads into every session, and how much.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::measure::{self, ContextSeen, HookOutput};
use crate::mcp_probe::{Probe, Probing};
use crate::model::{Flag, Installation, Source, SourceKind};
use crate::store::Store;
use crate::tokens::measured_tokens;

pub const UNUSED_DAYS: u32 = 30;
const RECENT_SESSIONS: usize = 5;

/// The user-level `.claude.json`: `~/.claude.json` beside the default
/// `~/.claude`, `<dir>/.claude.json` for a custom `CLAUDE_CONFIG_DIR`.
pub fn claude_json(config_dir: &Path) -> PathBuf {
    match (config_dir.file_name(), config_dir.parent()) {
        (Some(n), Some(parent)) if n == ".claude" => parent.join(".claude.json"),
        _ => config_dir.join(".claude.json"),
    }
}

pub fn read_json(path: &Path) -> Value {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

pub fn sources(inst: &Installation, store: &Store) -> Vec<Source> {
    sources_checked(inst, store).0
}

/// The sources, and whether every transcript could be read: when not, a
/// source's `last_used` may be missing usage that happened.
pub fn sources_checked(inst: &Installation, store: &Store) -> (Vec<Source>, bool) {
    sources_with(inst, store, Depth::Full)
}

/// How much [`sources_with`] may do to size the sources.
#[derive(Clone, Copy, Debug)]
pub enum Depth<'a> {
    /// Everything: MCP servers not probed yet are started, every transcript
    /// is read for last use, and the estimates are calibrated against the
    /// installation's measured start cost (adding "system & other").
    Full,
    /// Full transcripts and calibration, but cached MCP probe results only
    /// (never spawns stdio MCP servers).
    FullCached,
    /// For the session-start hook: cached MCP probe results only (an unknown
    /// server counts 0), hook output from `recent` only, no last use (no
    /// `Unused` flags, `complete` is false) and no calibration.
    Cheap { recent: &'a [PathBuf] },
}

/// The sources, sized as `depth` allows; see [`sources_checked`].
pub fn sources_with(inst: &Installation, store: &Store, depth: Depth) -> (Vec<Source>, bool) {
    let cfg = &inst.config_dir;
    let full = matches!(depth, Depth::Full | Depth::FullCached);
    let probe = matches!(depth, Depth::Full);
    let settings = read_json(&cfg.join("settings.json"));
    let enabled_map = settings["enabledPlugins"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let overrides = settings["skillOverrides"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let plugins = installed_plugins(cfg, &enabled_map);
    let (
        recent,
        Usage {
            used,
            complete: usage_complete,
        },
    ) = match depth {
        Depth::Full | Depth::FullCached => (recent_sessions(cfg), last_used(cfg, store)),
        Depth::Cheap { recent } => (
            newest_sessions(recent.to_vec()),
            Usage {
                used: HashMap::new(),
                complete: false,
            },
        ),
    };
    let n_sessions = recent.len().max(1) as u32;
    let mut seen = newest_seen(&recent);
    // A skill switched on (skillOverrides, enabledPlugins) after the newest
    // listing was off when it was made: its absence proves nothing.
    let toggled_at = fs::metadata(cfg.join("settings.json"))
        .and_then(|m| m.modified())
        .ok()
        .map(DateTime::<Utc>::from);
    if toggled_at.is_some_and(|t| seen.listing_at.is_some_and(|l| t > l)) {
        seen.listing_at = None;
    }
    let all_runs: HashSet<String> = recent
        .iter()
        .flat_map(|s| s.commands.iter().cloned())
        .collect();

    // Hook output: by command when known, else by skill names mentioned.
    let settings_hooks = settings_hook_groups(&settings);
    let mut plugin_chars: BTreeMap<String, usize> = BTreeMap::new();
    let mut hook_chars: BTreeMap<String, usize> = BTreeMap::new();
    for out in recent.iter().flat_map(|s| s.outputs.iter()) {
        let chars = out.text.chars().count();
        if let Some(cmd) = &out.command {
            if let Some((id, _)) = settings_hooks
                .iter()
                .find(|(_, g)| g.commands.contains(cmd))
            {
                *hook_chars.entry(id.clone()).or_default() += chars;
                continue;
            }
            if let Some(p) = plugins.iter().find(|p| p.hook_commands.contains(cmd)) {
                *plugin_chars.entry(p.key.clone()).or_default() += chars;
                continue;
            }
        }
        let best = plugins
            .iter()
            .map(|p| {
                (
                    p.skills
                        .iter()
                        .filter(|s| out.text.contains(s.name.as_str()))
                        .count(),
                    p,
                )
            })
            .filter(|(n, _)| *n >= 2)
            .max_by_key(|(n, _)| *n);
        if let Some((_, p)) = best {
            *plugin_chars.entry(p.key.clone()).or_default() += chars;
        }
    }

    let loaded_while_disabled: HashSet<String> = plugins
        .iter()
        .filter(|p| !p.enabled)
        .filter(|p| {
            plugin_chars.get(&p.key).is_some_and(|c| *c > 0)
                || p.hook_commands.iter().any(|c| all_runs.contains(c))
        })
        .map(|p| p.key.clone())
        .collect();
    let loaded = |p: &Plugin| p.enabled || loaded_while_disabled.contains(&p.key);

    // Probe every MCP server up front, in parallel; later lookups hit the cache.
    let user_json = read_json(&claude_json(cfg));
    let mut all_mcp: Vec<Value> = plugins
        .iter()
        .filter(|p| p.enabled)
        .flat_map(|p| p.mcp.iter().map(|(_, c)| c.clone()))
        .collect();
    all_mcp.extend(
        mcp_scopes(&user_json)
            .into_iter()
            .flat_map(|(_, servers)| servers.into_iter().map(|(_, c)| c)),
    );
    let probing = if probe {
        Probing::Start(store)
    } else {
        Probing::cached(store)
    };
    probing.prepare(&all_mcp);

    let mut list = Vec::new();
    for p in &plugins {
        let mut flags = Vec::new();
        if loaded_while_disabled.contains(&p.key) {
            flags.push(Flag::LoadedWhileDisabled);
        }
        if loaded(p)
            && plugins
                .iter()
                .any(|o| o.key != p.key && loaded(o) && overlap(p, o))
        {
            flags.push(Flag::Duplicate);
        }
        let hook_chars = plugin_chars.get(&p.key).copied().unwrap_or(0);
        let mut tokens = estimate_tokens_n(hook_chars) / n_sessions;
        // Hook output is counted at an estimated 4 characters per token.
        let mut approx = hook_chars > 0;
        if p.enabled {
            for (name, server) in &p.mcp {
                let part = format!(
                    "plugin_{}_{}",
                    tool_name_part(&p.short),
                    tool_name_part(name)
                );
                let size = mcp_size(probing.get(server).as_ref(), &seen, &part);
                tokens += size.tokens;
                approx |= size.approx;
            }
        }
        // A switched-off plugin's agents are not listed any more, even if
        // an older session saw them.
        if loaded(p) {
            tokens += plugin_agent_tokens(&seen.seen, &p.short);
        }
        let mcp_prefix = format!("mcp__plugin_{}_", tool_name_part(&p.short));
        let command_prefix = format!("{}:", p.short);
        let plugin_used = newest(
            used.iter()
                .filter(|(n, _)| {
                    n.starts_with(&mcp_prefix)
                        || n.starts_with(&command_prefix)
                        || p.skills.iter().any(|s| *n == &s.name)
                        || n.strip_prefix(HOOK_PREFIX)
                            .is_some_and(|c| p.hook_commands.contains(c))
                })
                .map(|(_, t)| *t),
        );
        let mut plugin = source(
            format!("plugin:{}", p.key),
            SourceKind::Plugin,
            p.key.clone(),
            tokens,
            p.enabled,
            true,
            flags,
        );
        plugin.last_used = plugin_used.map(DateTime::from);
        plugin.approx = approx;
        list.push(plugin);
        if p.enabled {
            for s in &p.skills {
                let key = format!("{}:{}", p.short, s.name);
                let on = overrides.get(&key).and_then(|v| v.as_str()) != Some("off");
                let at = newest(
                    [used.get(&key), used.get(&s.name)]
                        .into_iter()
                        .flatten()
                        .copied(),
                );
                list.push(skill_source(
                    format!("skill:{key}"),
                    key,
                    s,
                    on,
                    at,
                    full,
                    &seen,
                ));
            }
        }
    }
    for s in user_skills(cfg) {
        let on = overrides.get(&s.name).and_then(|v| v.as_str()) != Some("off");
        let at = used.get(&s.name).copied();
        list.push(skill_source(
            format!("skill:{}", s.name),
            s.name.clone(),
            &s,
            on,
            at,
            full,
            &seen,
        ));
    }

    for (scope, servers) in mcp_scopes(&user_json) {
        for (name, config) in servers {
            let mut flags = Vec::new();
            let probe = probing.get(&config);
            match probe {
                Some(Probe::Failed(_)) => flags.push(Flag::NotConnecting),
                Some(Probe::Remote) => flags.push(Flag::Remote),
                _ => {}
            }
            let size = mcp_size(probe.as_ref(), &seen, &tool_name_part(&name));
            let at = used
                .get(&format!("mcp__{}", tool_name_part(&name)))
                .copied();
            if full && at.is_none() {
                flags.push(Flag::Unused { days: UNUSED_DAYS });
            }
            let mut server = source(
                format!("mcp:{scope}:{name}"),
                SourceKind::McpServer,
                mcp_label(&scope, &name),
                size.tokens,
                true,
                true,
                flags,
            );
            server.approx = size.approx;
            server.last_used = at.map(DateTime::from);
            list.push(server);
        }
    }
    let prefix = format!("{}|mcp|", inst.id);
    for key in store.stash_keys(&prefix) {
        let rest = &key[prefix.len()..];
        let Some((scope, name)) = rest.rsplit_once('|') else {
            continue;
        };
        list.push(source(
            format!("mcp:{scope}:{name}"),
            SourceKind::McpServer,
            mcp_label(scope, name),
            0,
            false,
            true,
            vec![],
        ));
    }

    for (id, group) in &settings_hooks {
        let tokens = estimate_tokens_n(hook_chars.get(id).copied().unwrap_or(0)) / n_sessions;
        let mut hook = source(
            id.clone(),
            SourceKind::Hook,
            group.label.clone(),
            tokens,
            true,
            true,
            vec![],
        );
        hook.last_used = newest(
            group
                .commands
                .iter()
                .filter_map(|c| used.get(&format!("{HOOK_PREFIX}{c}")).copied()),
        )
        .map(DateTime::from);
        list.push(hook);
    }
    let prefix = format!("{}|hook|", inst.id);
    for key in store.stash_keys(&prefix) {
        let rest = &key[prefix.len()..];
        let label = store_peek_label(store, &key).unwrap_or_else(|| rest.to_string());
        list.push(source(
            format!("hook-off:{rest}"),
            SourceKind::Hook,
            label,
            0,
            false,
            true,
            vec![],
        ));
    }

    let instructions = instructions_chars(&cfg.join("CLAUDE.md"), 0, &mut HashSet::new());
    if instructions > 0 {
        list.push(source(
            "instructions:CLAUDE.md".into(),
            SourceKind::Instructions,
            "CLAUDE.md".into(),
            estimate_tokens_n(instructions),
            true,
            false,
            vec![],
        ));
    }

    // One row per id: a live entry wins over a switched-off twin of the same
    // name, and a skill found twice is listed once (the UI keys rows by id).
    let mut ids = HashSet::new();
    list.retain(|s| ids.insert(s.id.clone()));

    if full {
        calibrate(&mut list, headline_for(inst));
    }
    list.sort_by(|a, b| b.tokens.cmp(&a.tokens).then(a.name.cmp(&b.name)));
    (list, usage_complete)
}

/// A server or plugin name as Claude Code puts it in tool names
/// (`mcp__<server>__<tool>`): every character outside `[A-Za-z0-9_-]`
/// becomes `_`.
pub(crate) fn tool_name_part(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// An MCP server's share of the session-start context.
struct McpSize {
    tokens: u32,
    approx: bool,
}

/// What `part` (a server in tool-name form) puts in context: what was
/// observed when it was; else, for a server that connects, its deferred tool
/// names (`mcp__<part>__<tool>` plus about 20 characters each). A server that
/// does not connect counts 0, even if an older session saw it; a remote one
/// counts 0 only when it was not observed. An observation from a session
/// that deferred no MCP tools holds instructions only: the tool schemas were
/// loaded in full, so the probe's schema estimate is added.
fn mcp_size(probe: Option<&Probe>, seen: &Observed, part: &str) -> McpSize {
    match (probe, seen.seen.mcp.get(part)) {
        (Some(Probe::Failed(_)), _) => McpSize {
            tokens: 0,
            approx: true,
        },
        (_, Some(chars)) if seen.mcp_not_deferred.contains(part) => {
            let schema = match probe {
                Some(Probe::Tools { schema_chars, .. }) => estimate_tokens_n(*schema_chars),
                _ => 0,
            };
            McpSize {
                tokens: measured_tokens(*chars) + schema,
                approx: true,
            }
        }
        (_, Some(chars)) => McpSize {
            tokens: measured_tokens(*chars),
            approx: false,
        },
        (Some(Probe::Remote), None) => McpSize {
            tokens: 0,
            approx: true,
        },
        (Some(Probe::Tools { count, .. }), None) => McpSize {
            tokens: measured_tokens(count * ("mcp__".len() + part.len() + 2 + 20)),
            approx: true,
        },
        (None, None) => McpSize {
            tokens: 0,
            approx: true,
        },
    }
}

/// The observed listing lines of a plugin's agents (`<short>:<agent>`).
fn plugin_agent_tokens(seen: &ContextSeen, short: &str) -> u32 {
    let prefix = format!("{short}:");
    seen.agents
        .iter()
        .filter(|(ty, _)| ty.starts_with(&prefix))
        .map(|(_, chars)| measured_tokens(*chars))
        .sum()
}

/// Server name, plus the project folder for project-scoped servers.
fn mcp_label(scope: &str, name: &str) -> String {
    if scope == "global" {
        name.to_string()
    } else {
        format!(
            "{name} · {}",
            Path::new(scope)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| scope.to_string())
        )
    }
}

fn headline_for(inst: &Installation) -> Option<u32> {
    measure::headline(&measure::measure_dir(&inst.config_dir), Utc::now())
}

/// Scale estimates down to the measured total if they exceed it, and add the
/// unexplained remainder as "other". A scaled row is no longer what was
/// measured, so it is marked `approx`.
pub(crate) fn calibrate(list: &mut Vec<Source>, headline: Option<u32>) {
    let counts = |s: &Source| s.enabled || s.flags.contains(&Flag::LoadedWhileDisabled);
    let sum: u64 = list
        .iter()
        .filter(|s| counts(s))
        .map(|s| s.tokens as u64)
        .sum();
    let Some(total) = headline else { return };
    let other = if sum > total as u64 {
        for s in list.iter_mut().filter(|s| counts(s)) {
            if s.tokens > 0 {
                s.approx = true;
            }
            s.tokens = (s.tokens as u64 * total as u64 / sum) as u32;
        }
        let scaled: u64 = list
            .iter()
            .filter(|s| counts(s))
            .map(|s| s.tokens as u64)
            .sum();
        total as u64 - scaled
    } else {
        total as u64 - sum
    };
    list.push(source(
        "other".into(),
        SourceKind::Other,
        "system & other".into(),
        other as u32,
        true,
        false,
        vec![],
    ));
}

pub(crate) fn estimate_tokens_n(chars: usize) -> u32 {
    chars.div_ceil(4) as u32
}

pub(crate) fn source(
    id: String,
    kind: SourceKind,
    name: String,
    tokens: u32,
    enabled: bool,
    toggleable: bool,
    flags: Vec<Flag>,
) -> Source {
    Source {
        id,
        kind,
        name,
        tokens,
        approx: true,
        enabled,
        toggleable,
        flags,
        last_used: None,
        scope: crate::model::Scope::Machine,
    }
}

fn newest(times: impl Iterator<Item = SystemTime>) -> Option<SystemTime> {
    times.max()
}

fn skill_source(
    id: String,
    name: String,
    skill: &SkillInfo,
    on: bool,
    last_used: Option<SystemTime>,
    usage_known: bool,
    seen: &Observed,
) -> Source {
    let flags = if usage_known && last_used.is_none() {
        vec![Flag::Unused { days: UNUSED_DAYS }]
    } else {
        vec![]
    };
    // Observed in Claude Code's skill listing. Absent from a listing made
    // after its SKILL.md was last written: not listed, costs nothing. Else
    // (no listing seen, or the skill is newer than it) estimated from SKILL.md.
    let older_than_listing = match (seen.listing_at, skill.modified) {
        (Some(listed), Some(modified)) => DateTime::<Utc>::from(modified) < listed,
        _ => false,
    };
    let (tokens, approx) = match (on, seen.seen.skills.get(&name)) {
        (false, _) => (0, false),
        (true, Some(listed)) => (measured_tokens(*listed), false),
        (true, None) if older_than_listing => (0, false),
        (true, None) => (estimate_tokens_n(skill.chars), true),
    };
    let mut s = source(id, SourceKind::Skill, name, tokens, on, true, flags);
    s.approx = approx;
    s.last_used = last_used.map(DateTime::from);
    s
}

fn overlap(a: &Plugin, b: &Plugin) -> bool {
    let names_a: HashSet<&str> = a.skills.iter().map(|s| s.name.as_str()).collect();
    let names_b: HashSet<&str> = b.skills.iter().map(|s| s.name.as_str()).collect();
    let smaller = names_a.len().min(names_b.len());
    smaller > 0 && names_a.intersection(&names_b).count() * 2 >= smaller
}

pub(crate) struct SkillInfo {
    pub name: String,
    /// Characters of name + description: what the skill listing costs.
    pub chars: usize,
    /// When its SKILL.md was last written.
    pub modified: Option<SystemTime>,
}

pub(crate) struct Plugin {
    pub key: String,
    pub short: String,
    pub enabled: bool,
    pub skills: Vec<SkillInfo>,
    pub hook_commands: HashSet<String>,
    /// `.mcp.json` servers: name and config.
    pub mcp: Vec<(String, Value)>,
    pub root: PathBuf,
}

pub(crate) fn installed_plugins(
    cfg: &Path,
    enabled: &serde_json::Map<String, Value>,
) -> Vec<Plugin> {
    let installed = read_json(&cfg.join("plugins/installed_plugins.json"));
    let mut keys: Vec<String> = installed["plugins"]
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    for k in enabled.keys() {
        if !keys.contains(k) {
            keys.push(k.clone());
        }
    }
    keys.into_iter()
        .filter_map(|key| {
            let root = PathBuf::from(installed["plugins"][&key][0]["installPath"].as_str()?);
            let short = key.split('@').next().unwrap_or(&key).to_string();
            let hooks = read_json(&root.join("hooks/hooks.json"));
            let mut hook_commands = HashSet::new();
            collect_commands(&hooks, &mut hook_commands);
            let root_str = root.display().to_string();
            let mcp_file = read_json(&root.join(".mcp.json"));
            let servers = mcp_file.get("mcpServers").unwrap_or(&mcp_file);
            let mcp = servers
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, v)| v.is_object())
                .filter_map(|(name, v)| {
                    let config = serde_json::from_str(
                        &v.to_string().replace("${CLAUDE_PLUGIN_ROOT}", &root_str),
                    )
                    .ok()?;
                    Some((name.clone(), config))
                })
                .collect();
            Some(Plugin {
                enabled: enabled.get(&key).and_then(|v| v.as_bool()).unwrap_or(false),
                skills: skills_in(&root.join("skills"), 1),
                key,
                short,
                hook_commands,
                mcp,
                root,
            })
        })
        .collect()
}

fn collect_commands(v: &Value, out: &mut HashSet<String>) {
    match v {
        Value::Object(m) => {
            if let Some(c) = m.get("command").and_then(|c| c.as_str()) {
                out.insert(c.to_string());
            }
            m.values().for_each(|x| collect_commands(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| collect_commands(x, out)),
        _ => {}
    }
}

fn user_skills(cfg: &Path) -> Vec<SkillInfo> {
    skills_in(&cfg.join("skills"), 3)
}

/// Skills (`<name>/SKILL.md`) under `dir`, searching `depth` levels down.
pub(crate) fn skills_in(dir: &Path, depth: usize) -> Vec<SkillInfo> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    paths.sort();
    for p in paths {
        let md = p.join("SKILL.md");
        if let Ok(text) = fs::read_to_string(&md) {
            let (name, description) = frontmatter(&text);
            let name = name.unwrap_or_else(|| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string()
            });
            let chars = name.chars().count() + description.chars().count();
            let modified = fs::metadata(&md).and_then(|m| m.modified()).ok();
            out.push(SkillInfo {
                name,
                chars,
                modified,
            });
        } else if depth > 1 {
            out.extend(skills_in(&p, depth - 1));
        }
    }
    out
}

/// `name` and `description` from YAML frontmatter, tolerating folded descriptions.
fn frontmatter(text: &str) -> (Option<String>, String) {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, String::new());
    }
    let mut name = None;
    let mut description = String::new();
    let mut in_description = false;
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if let Some(v) = line.strip_prefix("name:") {
            name = Some(v.trim().trim_matches(['"', '\'']).to_string());
            in_description = false;
        } else if let Some(v) = line.strip_prefix("description:") {
            description = v
                .trim()
                .trim_start_matches(['>', '|'])
                .trim()
                .trim_matches(['"', '\''])
                .to_string();
            in_description = true;
        } else if in_description && line.starts_with([' ', '\t']) {
            description.push(' ');
            description.push_str(line.trim());
        } else {
            in_description = false;
        }
    }
    (name, description)
}

pub(crate) struct HookGroup {
    pub commands: HashSet<String>,
    pub label: String,
}

/// Hook groups from settings.json, keyed `hook:<event>:<index>`.
pub(crate) fn settings_hook_groups(settings: &Value) -> Vec<(String, HookGroup)> {
    let mut out = Vec::new();
    for (event, groups) in settings["hooks"].as_object().into_iter().flatten() {
        for (i, g) in groups.as_array().into_iter().flatten().enumerate() {
            let mut commands = HashSet::new();
            collect_commands(g, &mut commands);
            let mut sorted: Vec<&String> = commands.iter().collect();
            sorted.sort();
            let first = sorted.first().map(|c| c.as_str()).unwrap_or("");
            let short = Path::new(first.split_whitespace().next().unwrap_or(""))
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            out.push((
                format!("hook:{event}:{i}"),
                HookGroup {
                    commands,
                    label: format!("{event} · {short}"),
                },
            ));
        }
    }
    out
}

/// Every configured hook command of the install, for the stall diagnosis:
/// settings.json hooks and enabled plugins' hooks, sorted.
pub fn configured_hook_commands(inst: &Installation) -> Vec<String> {
    let settings = read_json(&inst.config_dir.join("settings.json"));
    let enabled = settings["enabledPlugins"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut out: Vec<String> = settings_hook_groups(&settings)
        .into_iter()
        .flat_map(|(_, g)| g.commands)
        .collect();
    for p in installed_plugins(&inst.config_dir, &enabled) {
        if p.enabled {
            let root = p.root.display().to_string();
            out.extend(
                p.hook_commands
                    .iter()
                    .map(|c| c.replace("${CLAUDE_PLUGIN_ROOT}", &root)),
            );
        }
    }
    out.sort();
    out.dedup();
    out
}

/// `(name, command line)` of every configured local MCP server, for the
/// stall diagnosis: global and per-project servers and enabled plugins'.
pub fn configured_mcp_servers(inst: &Installation) -> Vec<(String, String)> {
    let settings = read_json(&inst.config_dir.join("settings.json"));
    let enabled = settings["enabledPlugins"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut servers: Vec<(String, Value)> = mcp_scopes(&read_json(&claude_json(&inst.config_dir)))
        .into_iter()
        .flat_map(|(_, s)| s)
        .collect();
    servers.extend(
        installed_plugins(&inst.config_dir, &enabled)
            .into_iter()
            .filter(|p| p.enabled)
            .flat_map(|p| p.mcp),
    );
    servers
        .into_iter()
        .filter_map(|(name, cfg)| Some((name, mcp_command_line(&cfg)?)))
        .collect()
}

/// `command args…` of a local (stdio) MCP server config; `None` for remote ones.
pub(crate) fn mcp_command_line(cfg: &Value) -> Option<String> {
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
}

fn store_peek_label(store: &Store, key: &str) -> Option<String> {
    store
        .stash_peek(key)
        .and_then(|v| v["label"].as_str().map(String::from))
}

/// `(scope, servers)` for the global `mcpServers` and each project's.
pub(crate) fn mcp_scopes(user_json: &Value) -> Vec<(String, Vec<(String, Value)>)> {
    let pairs = |v: &Value| -> Vec<(String, Value)> {
        v.as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    let mut out = vec![("global".to_string(), pairs(&user_json["mcpServers"]))];
    for (path, project) in user_json["projects"].as_object().into_iter().flatten() {
        let servers = pairs(&project["mcpServers"]);
        if !servers.is_empty() {
            out.push((path.clone(), servers));
        }
    }
    out
}

pub(crate) fn instructions_chars(path: &Path, depth: usize, seen: &mut HashSet<PathBuf>) -> usize {
    if depth > 5 || !seen.insert(path.to_path_buf()) {
        return 0;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return 0;
    };
    let base = path.parent().unwrap_or(Path::new("."));
    let mut total = text.chars().count();
    for word in text.split_whitespace().filter_map(|w| w.strip_prefix('@')) {
        if word.is_empty() || word.contains("://") {
            continue;
        }
        let target = match word.strip_prefix("~/") {
            Some(rest) => std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(rest),
            None => base.join(word),
        };
        if target.is_file() {
            total += instructions_chars(&target, depth + 1, seen);
        }
    }
    total
}

struct RecentSession {
    /// When the transcript was last written.
    at: SystemTime,
    outputs: Vec<HookOutput>,
    commands: HashSet<String>,
    seen: ContextSeen,
}

/// What the newest sessions put in context.
#[derive(Default)]
struct Observed {
    /// Per name, the size from the newest session that has it.
    seen: ContextSeen,
    /// When the newest skill listing was made: its recorded time, else the
    /// time its transcript was last written.
    listing_at: Option<DateTime<Utc>>,
    /// Servers whose size came from a session that deferred no MCP tool:
    /// the tools were loaded in full, so only their instructions were seen.
    mcp_not_deferred: HashSet<String>,
}

/// What the newest sessions put in context: per name, the size from the
/// newest session (`recent` is newest first) that has it.
fn newest_seen(recent: &[RecentSession]) -> Observed {
    let mut out = Observed::default();
    for s in recent {
        let merge = |into: &mut HashMap<String, usize>, from: &HashMap<String, usize>| {
            for (k, v) in from {
                into.entry(k.clone()).or_insert(*v);
            }
        };
        for server in s.seen.mcp.keys() {
            if !s.seen.deferred_seen && !out.seen.mcp.contains_key(server) {
                out.mcp_not_deferred.insert(server.clone());
            }
        }
        merge(&mut out.seen.mcp, &s.seen.mcp);
        merge(&mut out.seen.skills, &s.seen.skills);
        merge(&mut out.seen.agents, &s.seen.agents);
        if s.seen.listing_seen {
            let at = s.seen.listing_at.unwrap_or_else(|| DateTime::from(s.at));
            out.listing_at = out.listing_at.max(Some(at));
        }
        out.seen.listing_seen |= s.seen.listing_seen;
    }
    out
}

fn recent_sessions(cfg: &Path) -> Vec<RecentSession> {
    newest_sessions(measure::transcripts(cfg))
}

/// The newest RECENT_SESSIONS interactive sessions of these transcripts,
/// each read once. Headless SDK sessions (background tools driving Claude)
/// are skipped, as for the measured start cost: they load other things and
/// would crowd out the sessions a person runs.
fn newest_sessions(paths: Vec<PathBuf>) -> Vec<RecentSession> {
    let mut files: Vec<(SystemTime, PathBuf)> = paths
        .into_iter()
        .filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    files
        .into_iter()
        .filter_map(|(at, p)| {
            let read = measure::read_session(BufReader::new(fs::File::open(&p).ok()?));
            (!read.headless).then_some(RecentSession {
                at,
                outputs: read.outputs,
                commands: read.commands,
                seen: read.seen,
            })
        })
        .take(RECENT_SESSIONS)
        .collect()
}

/// Prefix marking a hook command among the used names.
const HOOK_PREFIX: &str = "hook-command:";

/// What the transcripts show was used, and whether every one was read.
struct Usage {
    used: HashMap<String, SystemTime>,
    complete: bool,
}

/// Skill names, slash commands, subagent types, `mcp__<server>` prefixes and
/// ran hook commands (prefixed `hook-command:`) seen in transcripts
/// (subagents' included) of the last UNUSED_DAYS days, each with the newest
/// transcript time that used it. Per-file results are cached by size and
/// mtime; a file that failed to read is never cached.
fn last_used(cfg: &Path, store: &Store) -> Usage {
    let cutoff = SystemTime::now() - Duration::from_secs(UNUSED_DAYS as u64 * 86400);
    let cache_key = format!("usage-index:{}", cfg.display());
    let old: BTreeMap<String, Value> = store
        .cache_get(&cache_key)
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let mut index = BTreeMap::new();
    let mut used: HashMap<String, SystemTime> = HashMap::new();
    let (paths, mut complete) = measure::usage_transcripts(cfg);
    for path in paths {
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            // Deleted since it was listed: nothing to read.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let Ok(modified) = meta.modified() else {
            complete = false;
            continue;
        };
        if modified < cutoff {
            continue;
        }
        // "v3": entries now include subagent types.
        let stamp = format!(
            "v3:{}:{}",
            meta.len(),
            modified
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        );
        let key = path.display().to_string();
        let names: Vec<String> = match old.get(&key) {
            Some(v) if v["stamp"] == stamp.as_str() => {
                serde_json::from_value(v["names"].clone()).unwrap_or_default()
            }
            _ => match fs::read(&path) {
                Ok(bytes) => {
                    let mut names = names_in(BufReader::new(bytes.as_slice()));
                    names.extend(
                        measure::hook_commands(BufReader::new(bytes.as_slice()))
                            .into_iter()
                            .map(|c| format!("{HOOK_PREFIX}{c}")),
                    );
                    names
                }
                Err(e) => {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        complete = false;
                    }
                    continue;
                }
            },
        };
        for n in &names {
            let at = used.entry(n.clone()).or_insert(modified);
            *at = (*at).max(modified);
        }
        index.insert(key, serde_json::json!({"stamp": stamp, "names": names}));
    }
    let _ = store.cache_put(
        &cache_key,
        serde_json::to_value(index).unwrap_or_default(),
        Duration::from_secs((UNUSED_DAYS as u64 + 1) * 86400),
    );
    Usage { used, complete }
}

fn names_in(lines: impl BufRead) -> Vec<String> {
    let mut out = HashSet::new();
    for line in lines.lines().map_while(|l| l.ok()) {
        if line.contains("\"tool_use\"") {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            for item in v["message"]["content"].as_array().into_iter().flatten() {
                if item["type"] != "tool_use" {
                    continue;
                }
                let name = item["name"].as_str().unwrap_or_default();
                if name == "Skill" {
                    if let Some(s) = item["input"]["skill"].as_str() {
                        out.insert(s.to_string());
                    }
                } else if name == "Agent" || name == "Task" {
                    // `<plugin>:<agent>` for a plugin's agent.
                    if let Some(s) = item["input"]["subagent_type"].as_str() {
                        out.insert(s.to_string());
                    }
                } else if let Some(rest) = name.strip_prefix("mcp__") {
                    if let Some((server, _)) = rest.split_once("__") {
                        out.insert(format!("mcp__{server}"));
                    }
                }
            }
        }
        let mut rest = line.as_str();
        while let Some(i) = rest.find("<command-name>/") {
            rest = &rest[i + "<command-name>/".len()..];
            if let Some(end) = rest.find("</command-name>") {
                out.insert(rest[..end].to_string());
            }
        }
    }
    out.into_iter().collect()
}

#[cfg(test)]
pub(crate) mod fixture {
    use super::*;

    pub struct Fixture {
        pub _home: tempfile::TempDir,
        pub inst: Installation,
        pub store: Store,
    }

    fn skill(dir: &Path, name: &str, description: &str) {
        fs::create_dir_all(dir.join(name)).unwrap();
        fs::write(
            dir.join(name).join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: {description}\n---\n\nBody that is not loaded.\n"
            ),
        )
        .unwrap();
    }

    /// An executable stdio MCP server at `dir/srv.sh` that reports `tools`
    /// (a JSON array) and, when started, touches `marker`.
    pub fn write_server(dir: &Path, tools: &str, marker: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("srv.sh");
        fs::write(
            &script,
            format!(
                r#"#!/bin/bash
touch '{marker}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-06-18","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"srv","version":"1"}}}}}}\n' "$id" ;;
    *'"tools/list"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":%s}}}}\n' "$id" '{tools}' ;;
  esac
done
"#,
                marker = marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub fn fixture_path(name: &str) -> String {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
            .display()
            .to_string()
    }

    /// A custom-dir installation with three plugins (two overlapping, one of
    /// them disabled but still injected by a hook), a user skill, three MCP
    /// servers, a settings hook, CLAUDE.md with an import and one session.
    pub fn build() -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".claude-x");
        let cache = cfg.join("plugins/cache");
        let long = "d".repeat(400);
        for s in ["brainstorming", "writing-plans", "tdd"] {
            skill(&cache.join("m/sp/1.0/skills"), s, &long);
            skill(&cache.join("m2/ccg/2.0/skills"), s, &long);
        }
        skill(&cache.join("m2/ccg/2.0/skills"), "extra", "extra skill");
        skill(
            &cache.join("m/tiny/0.1/skills"),
            "tiny-skill",
            "rarely used",
        );
        fs::create_dir_all(cache.join("m2/ccg/2.0/hooks")).unwrap();
        fs::write(
            cache.join("m2/ccg/2.0/hooks/hooks.json"),
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"ccg-start"}]}]}}"#,
        )
        .unwrap();
        skill(&cfg.join("skills"), "mine", "my own skill");
        fs::write(
            cfg.join("plugins/installed_plugins.json"),
            serde_json::json!({"version": 2, "plugins": {
                "sp@m": [{"installPath": cache.join("m/sp/1.0")}],
                "ccg@m2": [{"installPath": cache.join("m2/ccg/2.0")}],
                "tiny@m": [{"installPath": cache.join("m/tiny/0.1")}],
            }})
            .to_string(),
        )
        .unwrap();
        fs::write(
            cfg.join("settings.json"),
            "{\n  \"enabledPlugins\": {\n    \"sp@m\": true,\n    \"ccg@m2\": false,\n    \"tiny@m\": true\n  },\n  \"hooks\": {\n    \"SessionStart\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"/bin/status\"\n          }\n        ]\n      }\n    ]\n  },\n  \"theme\": \"dark\"\n}\n",
        )
        .unwrap();
        fs::write(
            cfg.join(".claude.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "numStartups": 7,
                "mcpServers": {
                    "fake": {"command": fixture_path("fake_mcp.sh"), "args": []},
                    "dead": {"command": fixture_path("dead_mcp.sh"), "args": []},
                    "remote": {"type": "http", "url": "https://example.com/mcp"}
                },
                "projects": {"/work/app": {"mcpServers": {"gopls": {"type": "http", "url": "http://localhost:1"}}}}
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            cfg.join("CLAUDE.md"),
            format!("{}\n@extra.md\n", "x".repeat(400)),
        )
        .unwrap();
        fs::write(cfg.join("extra.md"), "y".repeat(400)).unwrap();

        let now = Utc::now().to_rfc3339();
        let context = format!(
            "Skills: brainstorming, writing-plans, tdd, extra. {}",
            "c".repeat(4000)
        );
        let lines = [
            serde_json::json!({"type": "attachment", "attachment": {"type": "hook_additional_context", "hookEvent": "SessionStart", "hookName": "SessionStart", "content": context}}),
            serde_json::json!({"type": "attachment", "attachment": {"type": "hook_success", "hookEvent": "SessionStart", "hookName": "SessionStart:startup", "command": "ccg-start", "content": ""}}),
            serde_json::json!({"type": "attachment", "attachment": {"type": "hook_success", "hookEvent": "SessionStart", "hookName": "SessionStart:startup", "command": "/bin/status", "content": "s".repeat(800)}}),
            serde_json::json!({"type": "assistant", "isSidechain": false, "sessionId": "s1", "timestamp": now, "message": {"usage": {"input_tokens": 100000, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}, "content": [{"type": "tool_use", "name": "Skill", "input": {"skill": "mine"}}]}}),
        ];
        fs::create_dir_all(cfg.join("projects/-work-app")).unwrap();
        fs::write(
            cfg.join("projects/-work-app/s1.jsonl"),
            lines
                .iter()
                .map(|l| l.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();

        let label = "~/.claude-x".to_string();
        let inst = Installation {
            agent: crate::model::AgentKind::Claude,
            id: format!("claude:{label}"),
            config_dir: cfg,
            label,
        };
        let store = Store::open(home.path().join("gc-data")).unwrap();
        Fixture {
            _home: home,
            inst,
            store,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::build;
    use super::*;

    fn by_id<'a>(list: &'a [Source], id: &str) -> &'a Source {
        list.iter().find(|s| s.id == id).unwrap_or_else(|| {
            panic!(
                "no {id} in {:?}",
                list.iter().map(|s| &s.id).collect::<Vec<_>>()
            )
        })
    }

    #[test]
    fn lists_plugins_skills_mcp_hooks_sorted_by_tokens_desc() {
        let f = build();
        let list = sources(&f.inst, &f.store);
        for kind in [
            SourceKind::Plugin,
            SourceKind::Skill,
            SourceKind::McpServer,
            SourceKind::Hook,
            SourceKind::Instructions,
            SourceKind::Other,
        ] {
            assert!(list.iter().any(|s| s.kind == kind), "missing {kind:?}");
        }
        assert!(
            list.windows(2).all(|w| w[0].tokens >= w[1].tokens),
            "not sorted"
        );
        // Sources are sized from what transcripts show Claude Code put in
        // context, estimated (`approx`) only when not observed. The fixture's
        // session has no listing or MCP attachments, so every live skill and
        // MCP server is still an estimate; a plugin is exact only when all its
        // MCP servers were observed (vacuously so for plugins without any).
        assert!(list
            .iter()
            .filter(|s| s.enabled && matches!(s.kind, SourceKind::Skill | SourceKind::McpServer))
            .all(|s| s.approx));
        assert!(!by_id(&list, "plugin:sp@m").approx);
        // Hook output and CLAUDE.md are never read from listings: estimates.
        assert!(list
            .iter()
            .filter(|s| matches!(s.kind, SourceKind::Hook | SourceKind::Instructions))
            .all(|s| s.approx));
        let claude_md = by_id(&list, "instructions:CLAUDE.md");
        assert!(!claude_md.toggleable);
        assert!(
            claude_md.tokens >= 200,
            "import not followed: {}",
            claude_md.tokens
        );
        assert!(by_id(&list, "hook:SessionStart:0").tokens >= 200);
        assert!(by_id(&list, "skill:mine").enabled);
    }

    #[test]
    fn flags_duplicate_superpowers() {
        let f = build();
        let list = sources(&f.inst, &f.store);
        assert!(by_id(&list, "plugin:sp@m").flags.contains(&Flag::Duplicate));
        assert!(!by_id(&list, "plugin:tiny@m")
            .flags
            .contains(&Flag::Duplicate));
    }

    #[test]
    fn flags_plugin_loaded_while_disabled() {
        let f = build();
        let list = sources(&f.inst, &f.store);
        let ccg = by_id(&list, "plugin:ccg@m2");
        assert!(!ccg.enabled);
        assert!(ccg.flags.contains(&Flag::LoadedWhileDisabled));
        assert!(
            ccg.tokens > 500,
            "hook context not attributed: {}",
            ccg.tokens
        );
        assert!(!by_id(&list, "plugin:sp@m")
            .flags
            .contains(&Flag::LoadedWhileDisabled));
    }

    #[test]
    fn flags_not_connecting_mcp() {
        let f = build();
        let list = sources(&f.inst, &f.store);
        assert!(by_id(&list, "mcp:global:dead")
            .flags
            .contains(&Flag::NotConnecting));
        assert!(by_id(&list, "mcp:global:remote")
            .flags
            .contains(&Flag::Remote));
        assert!(by_id(&list, "mcp:global:fake").tokens > 10);
    }

    #[test]
    fn project_mcp_name_says_which_project() {
        let f = build();
        let list = sources(&f.inst, &f.store);
        assert_eq!(by_id(&list, "mcp:/work/app:gopls").name, "gopls · app");
        assert_eq!(by_id(&list, "mcp:global:fake").name, "fake");
    }

    #[test]
    fn flags_unused_skills() {
        let f = build();
        let list = sources(&f.inst, &f.store);
        assert!(by_id(&list, "skill:tiny:tiny-skill")
            .flags
            .contains(&Flag::Unused { days: UNUSED_DAYS }));
        assert!(!by_id(&list, "skill:mine")
            .flags
            .iter()
            .any(|fl| matches!(fl, Flag::Unused { .. })));
    }

    fn transcript(cfg: &Path, name: &str, lines: &[Value], age_days: u64) {
        let path = cfg.join("projects/-work-app").join(name);
        fs::write(
            &path,
            lines
                .iter()
                .map(|l| l.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
        let t = SystemTime::now() - Duration::from_secs(age_days * 86400);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    /// Sets `path`'s mtime `days` ago.
    fn age(path: &Path, days: u64) {
        let t = SystemTime::now() - Duration::from_secs(days * 86400);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    fn age_days(t: chrono::DateTime<Utc>) -> f64 {
        (Utc::now() - t).num_seconds() as f64 / 86400.0
    }

    #[test]
    fn last_used_is_newest_transcript_using_it() {
        let f = build();
        let cfg = &f.inst.config_dir;
        let use_gopls = serde_json::json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "mcp__gopls__find", "input": {}}]}});
        transcript(cfg, "a.jsonl", std::slice::from_ref(&use_gopls), 3);
        transcript(cfg, "b.jsonl", &[use_gopls], 10);
        let list = sources(&f.inst, &f.store);
        let gopls = by_id(&list, "mcp:/work/app:gopls");
        let age = age_days(gopls.last_used.expect("used"));
        assert!((age - 3.0).abs() < 1.0 / 24.0 / 60.0 * 2.0, "age {age}");
        assert!(!gopls
            .flags
            .iter()
            .any(|fl| matches!(fl, Flag::Unused { .. })));
        let dead = by_id(&list, "mcp:global:dead");
        assert!(dead.last_used.is_none());
        assert!(dead.flags.contains(&Flag::Unused { days: UNUSED_DAYS }));
    }

    #[test]
    fn plugin_used_through_hook_is_not_unused() {
        let f = build();
        let cfg = &f.inst.config_dir;
        let hook = serde_json::json!({"type": "attachment", "attachment": {"type": "hook_success", "hookEvent": "SessionStart", "hookName": "SessionStart:startup", "command": "ccg-start", "content": ""}});
        transcript(cfg, "s1.jsonl", &[hook], 2);
        let list = sources(&f.inst, &f.store);
        let ccg = by_id(&list, "plugin:ccg@m2");
        assert!(!ccg.flags.iter().any(|fl| matches!(fl, Flag::Unused { .. })));
        let age = age_days(ccg.last_used.expect("hook ran"));
        assert!((age - 2.0).abs() < 0.01, "age {age}");
    }

    /// A subagent transcript as Claude Code writes it:
    /// `projects/<project>/<session>/subagents/agent-<id>.jsonl`.
    fn subagent_transcript(cfg: &Path, session: &str, lines: &[Value]) {
        let dir = cfg
            .join("projects/-work-app")
            .join(session)
            .join("subagents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("agent-a13721bc326010c3b.jsonl"),
            lines
                .iter()
                .map(|l| l.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
    }

    #[test]
    fn mcp_used_only_inside_a_subagent_is_used() {
        let f = build();
        let cfg = &f.inst.config_dir;
        let call = serde_json::json!({"parentUuid": "p1", "isSidechain": true, "agentId": "a13721bc326010c3b", "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "mcp__gopls__find", "input": {}, "caller": {"type": "direct"}}]}});
        subagent_transcript(cfg, "2d6eec29-5401-41dd-9768-b2cb6b20deb3", &[call]);
        let list = sources(&f.inst, &f.store);
        let gopls = by_id(&list, "mcp:/work/app:gopls");
        assert!(gopls.last_used.is_some(), "subagent call not seen");
        assert!(!gopls
            .flags
            .iter()
            .any(|fl| matches!(fl, Flag::Unused { .. })));
    }

    #[test]
    fn plugin_agent_used_through_subagent_type_is_used() {
        let f = build();
        let cfg = &f.inst.config_dir;
        for tool in ["Agent", "Task"] {
            let call = serde_json::json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": tool, "input": {"subagent_type": "tiny:helper", "prompt": "x"}}]}});
            transcript(cfg, "s1.jsonl", &[call], 1);
            let list = sources(&f.inst, &f.store);
            assert!(
                by_id(&list, "plugin:tiny@m").last_used.is_some(),
                "{tool} subagent_type not counted"
            );
        }
    }

    #[test]
    fn start_cost_list_stays_top_level() {
        let f = build();
        let call = serde_json::json!({"type": "assistant", "isSidechain": true, "sessionId": "s9", "timestamp": Utc::now().to_rfc3339(), "message": {"usage": {"input_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}});
        subagent_transcript(&f.inst.config_dir, "s9", &[call]);
        assert!(measure::transcripts(&f.inst.config_dir)
            .iter()
            .all(|p| !p.to_string_lossy().contains("subagents")));
    }

    /// Claude Code builds tool names from server names with every character
    /// outside `[A-Za-z0-9_-]` replaced by `_`.
    #[test]
    fn mcp_names_are_matched_as_claude_code_normalises_them() {
        let f = build();
        let cfg = &f.inst.config_dir;
        let path = claude_json(cfg);
        let mut v = read_json(&path);
        v["mcpServers"]["my.server"] =
            serde_json::json!({"type": "http", "url": "https://example.com/a"});
        v["mcpServers"]["github copilot"] =
            serde_json::json!({"type": "http", "url": "https://example.com/b"});
        fs::write(&path, v.to_string()).unwrap();
        // A plugin whose name has a dot, with an MCP server.
        let plugins = cfg.join("plugins/installed_plugins.json");
        let text = fs::read_to_string(&plugins)
            .unwrap()
            .replace("tiny@m", "ti.ny@m");
        fs::write(&plugins, text).unwrap();
        fs::write(
            cfg.join("plugins/cache/m/tiny/0.1/.mcp.json"),
            serde_json::json!({"mcpServers": {"t": {"type": "http", "url": "https://example.com/c"}}}).to_string(),
        )
        .unwrap();
        let call = |name: &str| serde_json::json!({"message": {"content": [{"type": "tool_use", "name": name, "input": {}}]}});
        transcript(
            cfg,
            "n.jsonl",
            &[
                call("mcp__my_server__x"),
                call("mcp__github_copilot__y"),
                call("mcp__plugin_ti_ny_t__z"),
            ],
            1,
        );
        let list = sources(&f.inst, &f.store);
        assert!(by_id(&list, "mcp:global:my.server").last_used.is_some());
        assert!(by_id(&list, "mcp:global:github copilot")
            .last_used
            .is_some());
        assert!(by_id(&list, "plugin:ti.ny@m").last_used.is_some());
    }

    #[test]
    fn other_is_headline_minus_estimates() {
        let f = build();
        let list = sources(&f.inst, &f.store);
        let other = by_id(&list, "other");
        assert!(!other.toggleable);
        let loaded: u32 = list
            .iter()
            .filter(|s| s.id != "other" && s.enabled)
            .map(|s| s.tokens)
            .sum();
        let loaded_while_disabled: u32 = list
            .iter()
            .filter(|s| !s.enabled && s.flags.contains(&Flag::LoadedWhileDisabled))
            .map(|s| s.tokens)
            .sum();
        assert_eq!(other.tokens + loaded + loaded_while_disabled, 100000);
    }

    #[test]
    fn configured_hooks_and_mcp_servers_for_stall_diagnosis() {
        let f = build();
        let cfg = &f.inst.config_dir;
        let tiny = cfg.join("plugins/cache/m/tiny/0.1");
        fs::create_dir_all(tiny.join("hooks")).unwrap();
        fs::write(
            tiny.join("hooks/hooks.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"${CLAUDE_PLUGIN_ROOT}/bin/h.sh run"}]}]}}"#,
        )
        .unwrap();
        fs::write(
            tiny.join(".mcp.json"),
            r#"{"mcpServers":{"pm":{"command":"${CLAUDE_PLUGIN_ROOT}/srv","args":["--x"]}}}"#,
        )
        .unwrap();
        let path = claude_json(cfg);
        let mut v = read_json(&path);
        v["projects"]["/work/app"]["mcpServers"]["proj"] =
            serde_json::json!({"command": "node", "args": ["s.js"]});
        fs::write(&path, v.to_string()).unwrap();

        let root = tiny.display().to_string();
        // Settings hooks and enabled plugins' hooks; the disabled ccg's
        // `ccg-start` is not configured to run.
        assert_eq!(
            configured_hook_commands(&f.inst),
            vec!["/bin/status".to_string(), format!("{root}/bin/h.sh run")]
        );
        let mcp = configured_mcp_servers(&f.inst);
        for want in [
            ("fake".to_string(), fixture::fixture_path("fake_mcp.sh")),
            ("dead".to_string(), fixture::fixture_path("dead_mcp.sh")),
            ("proj".to_string(), "node s.js".to_string()),
            ("pm".to_string(), format!("{root}/srv --x")),
        ] {
            assert!(mcp.contains(&want), "missing {want:?} in {mcp:?}");
        }
        // Remote servers run no local process.
        assert!(
            mcp.iter().all(|(n, _)| n != "remote" && n != "gopls"),
            "{mcp:?}"
        );
    }

    /// A stdio server config whose probe is already cached, so nothing starts.
    fn cached_server(f: &super::fixture::Fixture, name: &str, probe: Probe) -> Value {
        let config = serde_json::json!({"command": format!("/nonexistent/{name}"), "args": []});
        f.store
            .cache_put(
                &crate::mcp_probe::cache_key(&config, None),
                serde_json::to_value(probe).unwrap(),
                Duration::from_secs(3600),
            )
            .unwrap();
        config
    }

    fn add_global_server(f: &super::fixture::Fixture, name: &str, config: Value) {
        let path = claude_json(&f.inst.config_dir);
        let mut v = read_json(&path);
        v["mcpServers"][name] = config;
        fs::write(&path, v.to_string()).unwrap();
    }

    fn attachment(a: Value) -> Value {
        serde_json::json!({"type": "attachment", "attachment": a})
    }

    fn instructions(server: &str, chars: usize) -> Value {
        attachment(
            serde_json::json!({"type": "mcp_instructions_delta", "addedNames": [server], "addedBlocks": ["i".repeat(chars)]}),
        )
    }

    /// One deferred tool line of `server`: MCP tools were behind tool search.
    fn deferred(server: &str) -> Value {
        attachment(
            serde_json::json!({"type": "deferred_tools_delta", "addedLines": [format!("mcp__{server}__x")]}),
        )
    }

    fn heavy_probe() -> Probe {
        Probe::Tools {
            schema_chars: 80_000,
            count: 30,
        }
    }

    #[test]
    fn observed_mcp_server_is_measured_not_probed() {
        let f = build();
        let config = cached_server(&f, "heavy", heavy_probe());
        add_global_server(&f, "heavy", config);
        let tool = "mcp__heavy__q";
        // Claude Code counts each deferred tool line plus its newline.
        let line = "t".repeat(866);
        let tools = attachment(
            serde_json::json!({"type": "deferred_tools_delta", "addedNames": [tool], "addedLines": [line]}),
        );
        transcript(
            &f.inst.config_dir,
            "s.jsonl",
            &[instructions("heavy", 4118), tools],
            0,
        );
        let list = sources(&f.inst, &f.store);
        let heavy = by_id(&list, "mcp:global:heavy");
        assert_eq!(heavy.tokens, crate::tokens::measured_tokens(4985));
        assert!(!heavy.approx);
    }

    #[test]
    fn unobserved_mcp_server_estimates_names_only() {
        let f = build();
        let config = cached_server(&f, "heavy", heavy_probe());
        add_global_server(&f, "heavy", config);
        let list = sources(&f.inst, &f.store);
        let heavy = by_id(&list, "mcp:global:heavy");
        assert!(heavy.approx);
        assert_eq!(
            heavy.tokens,
            crate::tokens::measured_tokens(30 * (5 + 5 + 2 + 20))
        );
    }

    fn listing(names: &[&str]) -> Value {
        let content: String = names
            .iter()
            .map(|n| format!("- {n}: does things\n"))
            .collect();
        attachment(serde_json::json!({"type": "skill_listing", "names": names, "content": content}))
    }

    #[test]
    fn skill_missing_from_listing_costs_zero() {
        let f = build();
        let cfg = &f.inst.config_dir;
        fs::create_dir_all(cfg.join("skills/x")).unwrap();
        fs::write(
            cfg.join("skills/x/SKILL.md"),
            "---\nname: x\ndescription: a skill Claude Code does not list\n---\n",
        )
        .unwrap();
        age(&cfg.join("skills/x/SKILL.md"), 2);
        age(&cfg.join("settings.json"), 1);
        transcript(cfg, "s.jsonl", &[listing(&["mine"])], 0);
        let list = sources(&f.inst, &f.store);
        let x = by_id(&list, "skill:x");
        assert_eq!(x.tokens, 0);
        assert!(!x.approx);
        let mine = by_id(&list, "skill:mine");
        assert_eq!(
            mine.tokens,
            crate::tokens::measured_tokens("- mine: does things\n".len())
        );
        assert!(!mine.approx);
    }

    #[test]
    fn skill_switched_on_after_the_listing_is_estimated() {
        let f = build();
        let cfg = &f.inst.config_dir;
        fs::create_dir_all(cfg.join("skills/x")).unwrap();
        let description = "off during that session";
        fs::write(
            cfg.join("skills/x/SKILL.md"),
            format!("---\nname: x\ndescription: {description}\n---\n"),
        )
        .unwrap();
        age(&cfg.join("skills/x/SKILL.md"), 3);
        transcript(cfg, "s.jsonl", &[listing(&["mine"])], 2);
        // Switched back on since: settings.json written after the listing.
        let path = cfg.join("settings.json");
        let mut v = read_json(&path);
        v["skillOverrides"]["x"] = Value::String("on".into());
        fs::write(&path, v.to_string()).unwrap();
        let list = sources(&f.inst, &f.store);
        let x = by_id(&list, "skill:x");
        assert_eq!(x.tokens, estimate_tokens_n(1 + description.len()));
        assert!(x.approx);
    }

    #[test]
    fn skill_newer_than_the_listing_is_estimated() {
        let f = build();
        let cfg = &f.inst.config_dir;
        transcript(cfg, "s.jsonl", &[listing(&["mine"])], 1);
        fs::create_dir_all(cfg.join("skills/x")).unwrap();
        let description = "added after that session";
        fs::write(
            cfg.join("skills/x/SKILL.md"),
            format!("---\nname: x\ndescription: {description}\n---\n"),
        )
        .unwrap();
        let list = sources(&f.inst, &f.store);
        let x = by_id(&list, "skill:x");
        assert_eq!(x.tokens, estimate_tokens_n(1 + description.len()));
        assert!(x.approx);
    }

    #[test]
    fn listing_time_recorded_in_the_transcript_wins() {
        let f = build();
        let cfg = &f.inst.config_dir;
        // Listed 3 days ago in a session written to until now.
        let mut l = listing(&["mine"]);
        l["timestamp"] = Value::String((Utc::now() - chrono::Duration::days(3)).to_rfc3339());
        transcript(cfg, "s.jsonl", &[l], 0);
        fs::create_dir_all(cfg.join("skills/x")).unwrap();
        fs::write(
            cfg.join("skills/x/SKILL.md"),
            "---\nname: x\ndescription: d\n---\n",
        )
        .unwrap();
        age(&cfg.join("skills/x/SKILL.md"), 1);
        let list = sources(&f.inst, &f.store);
        assert!(by_id(&list, "skill:x").approx);
    }

    #[test]
    fn no_listing_keeps_skill_estimate() {
        let f = build();
        let list = sources(&f.inst, &f.store);
        let mine = by_id(&list, "skill:mine");
        assert_eq!(
            mine.tokens,
            estimate_tokens_n("mine".len() + "my own skill".len())
        );
        assert!(mine.approx);
    }

    #[test]
    fn failed_server_stays_zero_even_if_seen() {
        let f = build();
        transcript(
            &f.inst.config_dir,
            "s.jsonl",
            &[instructions("dead", 4000)],
            0,
        );
        let list = sources(&f.inst, &f.store);
        let dead = by_id(&list, "mcp:global:dead");
        assert_eq!(dead.tokens, 0);
        assert!(dead.flags.contains(&Flag::NotConnecting));
    }

    #[test]
    fn newest_session_wins() {
        let f = build();
        let config = cached_server(&f, "heavy", heavy_probe());
        add_global_server(&f, "heavy", config);
        let cfg = &f.inst.config_dir;
        transcript(
            cfg,
            "new.jsonl",
            &[instructions("heavy", 3000), deferred("other")],
            1,
        );
        transcript(
            cfg,
            "old.jsonl",
            &[instructions("heavy", 1000), deferred("other")],
            2,
        );
        let list = sources(&f.inst, &f.store);
        assert_eq!(
            by_id(&list, "mcp:global:heavy").tokens,
            crate::tokens::measured_tokens(3000)
        );
    }

    #[test]
    fn plugin_server_and_agents_measured() {
        let f = build();
        let cfg = &f.inst.config_dir;
        let root = cfg.join("plugins/cache/m/mem/1.0");
        fs::create_dir_all(&root).unwrap();
        let config = cached_server(&f, "mem-search", heavy_probe());
        fs::write(
            root.join(".mcp.json"),
            serde_json::json!({"mcpServers": {"search": config}}).to_string(),
        )
        .unwrap();
        let installed = cfg.join("plugins/installed_plugins.json");
        let mut v = read_json(&installed);
        v["plugins"]["mem@m"] = serde_json::json!([{"installPath": root}]);
        fs::write(&installed, v.to_string()).unwrap();
        let settings = cfg.join("settings.json");
        let mut v = read_json(&settings);
        v["enabledPlugins"]["mem@m"] = Value::Bool(true);
        fs::write(&settings, v.to_string()).unwrap();
        let agent = attachment(
            serde_json::json!({"type": "agent_listing_delta", "addedTypes": ["mem:helper"], "addedLines": ["a".repeat(40)]}),
        );
        transcript(
            cfg,
            "s.jsonl",
            &[
                instructions("plugin_mem_search", 2000),
                agent,
                deferred("other"),
            ],
            0,
        );
        let list = sources(&f.inst, &f.store);
        let mem = by_id(&list, "plugin:mem@m");
        assert_eq!(
            mem.tokens,
            crate::tokens::measured_tokens(2000) + crate::tokens::measured_tokens(41)
        );
        assert!(!mem.approx);
    }

    #[test]
    fn observed_remote_server_is_measured() {
        let f = build();
        let cfg = &f.inst.config_dir;
        // A plugin whose only MCP server is remote.
        fs::write(
            cfg.join("plugins/cache/m/tiny/0.1/.mcp.json"),
            serde_json::json!({"mcpServers": {"web": {"type": "http", "url": "https://example.com/w"}}}).to_string(),
        )
        .unwrap();
        transcript(
            cfg,
            "s.jsonl",
            &[
                instructions("remote", 1500),
                instructions("plugin_tiny_web", 700),
                deferred("other"),
            ],
            0,
        );
        let list = sources(&f.inst, &f.store);
        let remote = by_id(&list, "mcp:global:remote");
        assert_eq!(remote.tokens, crate::tokens::measured_tokens(1500));
        assert!(!remote.approx);
        assert!(remote.flags.contains(&Flag::Remote));
        let tiny = by_id(&list, "plugin:tiny@m");
        assert_eq!(tiny.tokens, crate::tokens::measured_tokens(700));
        assert!(!tiny.approx);
    }

    #[test]
    fn mcp_tools_not_deferred_add_the_schema_estimate() {
        let f = build();
        let config = cached_server(&f, "heavy", heavy_probe());
        add_global_server(&f, "heavy", config);
        // Tool search off: instructions arrive, tool definitions are loaded
        // in full and never show up as deferred lines.
        transcript(
            &f.inst.config_dir,
            "s.jsonl",
            &[instructions("heavy", 2000)],
            0,
        );
        let list = sources(&f.inst, &f.store);
        let heavy = by_id(&list, "mcp:global:heavy");
        assert!(heavy.approx);
        assert_eq!(
            heavy.tokens,
            crate::tokens::measured_tokens(2000) + estimate_tokens_n(80_000)
        );
    }

    /// A session as an entrypoint writes it: `cli` for a person's, `sdk-cli`
    /// for a background tool's.
    fn session_by(cfg: &Path, name: &str, entry: &str, chars: usize, age_days: u64) {
        let first = serde_json::json!({"type": "assistant", "isSidechain": false, "entrypoint": entry, "sessionId": name, "timestamp": Utc::now().to_rfc3339(), "message": {"usage": {"input_tokens": 100000}}});
        transcript(
            cfg,
            name,
            &[instructions("heavy", chars), deferred("other"), first],
            age_days,
        );
    }

    #[test]
    fn headless_sessions_do_not_crowd_out_real_ones() {
        let f = build();
        let config = cached_server(&f, "heavy", heavy_probe());
        add_global_server(&f, "heavy", config);
        let cfg = &f.inst.config_dir;
        session_by(cfg, "cli1.jsonl", "cli", 3000, 2);
        session_by(cfg, "cli2.jsonl", "cli", 3000, 3);
        for name in ["sdk1.jsonl", "sdk2.jsonl", "sdk3.jsonl"] {
            session_by(cfg, name, "sdk-cli", 1000, 1);
        }
        let list = sources(&f.inst, &f.store);
        let heavy = by_id(&list, "mcp:global:heavy");
        assert_eq!(heavy.tokens, crate::tokens::measured_tokens(3000));
        assert!(!heavy.approx);
    }

    #[test]
    fn switched_off_plugin_shows_no_agent_cost() {
        let f = build();
        let cfg = &f.inst.config_dir;
        let settings = cfg.join("settings.json");
        let mut v = read_json(&settings);
        v["enabledPlugins"]["tiny@m"] = Value::Bool(false);
        fs::write(&settings, v.to_string()).unwrap();
        let agent = attachment(
            serde_json::json!({"type": "agent_listing_delta", "addedTypes": ["tiny:helper"], "addedLines": ["a".repeat(400)]}),
        );
        transcript(cfg, "s.jsonl", &[agent], 0);
        let list = sources(&f.inst, &f.store);
        assert_eq!(by_id(&list, "plugin:tiny@m").tokens, 0);
    }

    #[test]
    fn calibrate_marks_scaled_rows_approx() {
        let row = |id: &str, tokens: u32| {
            let mut s = source(
                id.into(),
                SourceKind::Skill,
                id.into(),
                tokens,
                true,
                true,
                vec![],
            );
            s.approx = false;
            s
        };
        let mut fits = vec![row("a", 100)];
        calibrate(&mut fits, Some(1000));
        assert!(!fits[0].approx, "not scaled, still measured");
        let mut over = vec![row("a", 1000), row("b", 1000)];
        calibrate(&mut over, Some(1000));
        assert!(over.iter().filter(|s| s.id != "other").all(|s| s.approx));
    }

    #[test]
    fn plugin_with_hook_output_is_approx() {
        let f = build();
        let cfg = &f.inst.config_dir;
        let root = cfg.join("plugins/cache/m/tiny/0.1");
        fs::write(
            root.join(".mcp.json"),
            serde_json::json!({"mcpServers": {"web": {"type": "http", "url": "https://example.com/w"}}}).to_string(),
        )
        .unwrap();
        fs::create_dir_all(root.join("hooks")).unwrap();
        fs::write(
            root.join("hooks/hooks.json"),
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"tiny-start"}]}]}}"#,
        )
        .unwrap();
        let hook = attachment(
            serde_json::json!({"type": "hook_success", "hookEvent": "SessionStart", "hookName": "SessionStart:startup", "command": "tiny-start", "content": "h".repeat(400)}),
        );
        transcript(
            cfg,
            "s.jsonl",
            &[
                instructions("plugin_tiny_web", 700),
                deferred("other"),
                hook,
            ],
            0,
        );
        let list = sources(&f.inst, &f.store);
        let tiny = by_id(&list, "plugin:tiny@m");
        assert!(tiny.tokens > crate::tokens::measured_tokens(700));
        assert!(tiny.approx, "hook output is an estimate");
    }

    #[test]
    fn newest_seen_prefers_newest_session_per_key() {
        let session = |mcp: &[(&str, usize)], listing_seen: bool| RecentSession {
            at: SystemTime::now(),
            outputs: vec![],
            commands: HashSet::new(),
            seen: measure::ContextSeen {
                mcp: mcp.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
                listing_seen,
                ..Default::default()
            },
        };
        let seen = newest_seen(&[
            session(&[("a", 3)], false),
            session(&[("a", 1), ("b", 2)], true),
        ]);
        assert_eq!(seen.seen.mcp["a"], 3);
        assert_eq!(seen.seen.mcp["b"], 2);
        assert!(seen.seen.listing_seen);
    }
}
