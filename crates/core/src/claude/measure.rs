//! Real session start cost from Claude Code transcripts.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

use crate::claude::sources::tool_name_part;
use crate::model::Measurement;

#[derive(Clone, Debug, PartialEq)]
pub struct HookOutput {
    pub event: String,
    pub name: String,
    pub command: Option<String>,
    pub text: String,
}

/// Session id, time and token cost of the first assistant message:
/// input + cache creation + cache read tokens.
pub fn start_cost(lines: impl BufRead) -> Option<(String, DateTime<Utc>, u32)> {
    for line in lines.lines().map_while(|l| l.ok()) {
        if !line.contains("\"assistant\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if !is_main_assistant(&v) {
            continue;
        }
        if headless(&v) {
            return None;
        }
        let usage = &v["message"]["usage"];
        let field = |k: &str| usage[k].as_u64().unwrap_or(0);
        let tokens = field("input_tokens")
            + field("cache_creation_input_tokens")
            + field("cache_read_input_tokens");
        let at = v["timestamp"].as_str()?.parse::<DateTime<Utc>>().ok()?;
        let session = v["sessionId"].as_str()?.to_string();
        return Some((session, at, tokens.min(u32::MAX as u64) as u32));
    }
    None
}

/// An assistant line of the main conversation (not a subagent's).
fn is_main_assistant(v: &Value) -> bool {
    v["type"] == "assistant" && v["isSidechain"] != true
}

/// Headless SDK runs (other tools driving Claude) are not session starts a
/// person pays for; only interactive CLI sessions count. Decided by the
/// first main assistant line; a missing entrypoint counts as interactive.
fn headless(first_assistant: &Value) -> bool {
    first_assistant["entrypoint"]
        .as_str()
        .is_some_and(|e| e != "cli")
}

/// What Claude Code actually put in context at session start, by source,
/// read from the attachment lines of a transcript.
#[derive(Default, Debug, Clone, PartialEq)]
pub struct ContextSeen {
    /// key: server in tool-name form (`tool_name_part(display name)`), value: chars
    /// of its instructions block + its deferred tool lines + its surfaced definitions.
    pub mcp: HashMap<String, usize>,
    /// key: skill name exactly as in `skill_listing.names`, value: chars of its line + 1.
    pub skills: HashMap<String, usize>,
    /// key: agent type as in `agent_listing_delta.addedTypes`, value: chars of its line + 1.
    pub agents: HashMap<String, usize>,
    /// a `skill_listing` attachment was present.
    pub listing_seen: bool,
    /// When the newest `skill_listing` was written, if its line records it.
    pub listing_at: Option<DateTime<Utc>>,
    /// Some `mcp__` tool was deferred (listed by name or surfaced). Without
    /// one, MCP tools were loaded in full and `mcp` holds instructions only.
    pub deferred_seen: bool,
}

/// Server part of an `mcp__<server>__<tool>` tool name.
fn mcp_server_of(tool: &str) -> Option<&str> {
    tool.strip_prefix("mcp__")?.split_once("__").map(|(s, _)| s)
}

fn strings(v: &Value) -> Vec<&str> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Sizes of the context sources named in a transcript's attachments.
/// Instruction blocks, skill lines and agent lines: the latest observation per
/// name wins. Deferred tool lines and surfaced definitions are deduplicated by
/// tool name and summed per server. Lines that do not parse are skipped.
pub fn context_seen(lines: impl BufRead) -> ContextSeen {
    let mut seen = SeenBuilder::default();
    for line in lines.lines().map_while(|l| l.ok()) {
        if !line.contains("\"attachment\"") {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(&line) {
            seen.add(&v);
        }
    }
    seen.finish()
}

/// [`ContextSeen`] built one transcript line at a time.
#[derive(Default)]
struct SeenBuilder {
    seen: ContextSeen,
    instructions: HashMap<String, usize>,
    tool_lines: HashMap<String, (String, usize)>,
    definitions: HashMap<String, (String, usize)>,
}

impl SeenBuilder {
    fn add(&mut self, v: &Value) {
        let seen = &mut self.seen;
        let a = &v["attachment"];
        match a["type"].as_str() {
            Some("mcp_instructions_delta") => {
                let blocks = strings(&a["addedBlocks"]);
                for (name, block) in strings(&a["addedNames"]).into_iter().zip(blocks) {
                    self.instructions
                        .insert(tool_name_part(name), block.chars().count());
                }
            }
            Some("deferred_tools_delta") => {
                let names = strings(&a["addedNames"]);
                for (i, text) in strings(&a["addedLines"]).into_iter().enumerate() {
                    let tool = names.get(i).copied().unwrap_or(text);
                    if let Some(server) = mcp_server_of(tool) {
                        seen.deferred_seen = true;
                        let chars = text.chars().count() + 1;
                        self.tool_lines
                            .insert(tool.to_string(), (server.to_string(), chars));
                    }
                }
                for d in a["surfacedDefinitions"].as_array().into_iter().flatten() {
                    let Some(tool) = d["name"].as_str() else {
                        continue;
                    };
                    if let (Some(server), Ok(json)) =
                        (mcp_server_of(tool), serde_json::to_string(&d["definition"]))
                    {
                        seen.deferred_seen = true;
                        self.definitions
                            .insert(tool.to_string(), (server.to_string(), json.chars().count()));
                    }
                }
            }
            Some("skill_listing") => {
                seen.listing_seen = true;
                if let Some(at) = v["timestamp"]
                    .as_str()
                    .and_then(|t| t.parse::<DateTime<Utc>>().ok())
                {
                    seen.listing_at = seen.listing_at.max(Some(at));
                }
                let content = a["content"].as_str().unwrap_or("");
                // An entry runs from its `- <name>` line to the next entry's;
                // descriptions can span several lines. A name is followed by
                // `: ` or the line's end, so `foo` does not take `- foo:bar: …`.
                let names = strings(&a["names"]);
                let entry_of = |l: &str| {
                    names.iter().copied().find(|n| {
                        l.strip_prefix("- ")
                            .and_then(|r| r.strip_prefix(n))
                            .is_some_and(|rest| {
                                rest.is_empty() || rest == ":" || rest.starts_with(": ")
                            })
                    })
                };
                let mut current: Option<&str> = None;
                for l in content.lines() {
                    if let Some(name) = entry_of(l) {
                        current = Some(name);
                        seen.skills.insert(name.to_string(), 0);
                    }
                    if let Some(name) = current {
                        *seen.skills.entry(name.to_string()).or_insert(0) += l.chars().count() + 1;
                    }
                }
            }
            Some("agent_listing_delta") => {
                let added = strings(&a["addedLines"]);
                for (ty, text) in strings(&a["addedTypes"]).into_iter().zip(added) {
                    seen.agents.insert(ty.to_string(), text.chars().count() + 1);
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> ContextSeen {
        let mut seen = self.seen;
        seen.mcp = self.instructions;
        for (server, chars) in self.tool_lines.values().chain(self.definitions.values()) {
            *seen.mcp.entry(server.clone()).or_insert(0) += chars;
        }
        seen
    }
}

/// Everything sizing needs from one session transcript, read in one pass.
#[derive(Debug, Default)]
pub struct SessionRead {
    pub outputs: Vec<HookOutput>,
    pub commands: HashSet<String>,
    pub seen: ContextSeen,
    /// A headless SDK session (see [`start_cost`]); reading stopped there,
    /// so the other fields are empty.
    pub headless: bool,
}

/// [`hook_outputs`], [`hook_commands`] and [`context_seen`] of a transcript
/// in one pass, plus whether it is a headless session.
pub fn read_session(lines: impl BufRead) -> SessionRead {
    let mut out = SessionRead::default();
    let mut seen = SeenBuilder::default();
    let mut answered = false;
    for line in lines.lines().map_while(|l| l.ok()) {
        let attachment = line.contains("\"attachment\"");
        let hook = line.contains("\"hook_");
        let assistant = !answered && line.contains("\"assistant\"");
        if !(attachment || hook || assistant) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if assistant && is_main_assistant(&v) {
            answered = true;
            if headless(&v) {
                return SessionRead {
                    headless: true,
                    ..Default::default()
                };
            }
        }
        if hook {
            if line.contains("\"command\"") {
                if let Some(c) = hook_command_of(&v) {
                    out.commands.insert(c);
                }
            }
            if let Some(o) = hook_output_of(&v) {
                out.outputs.push(o);
            }
        }
        if attachment {
            seen.add(&v);
        }
    }
    out.seen = seen.finish();
    out
}

/// The part of a successful hook's output that reaches the model. JSON output
/// is read by Claude Code itself (decisions, rewritten tool input); only its
/// `additionalContext` is added to the conversation. Plain stdout is added only
/// for SessionStart and UserPromptSubmit; for other events it is shown to the
/// user at most.
fn model_visible(event: &str, out: &str) -> Option<String> {
    let trimmed = out.trim_start();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            return v["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .map(String::from);
        }
    }
    matches!(event, "SessionStart" | "UserPromptSubmit").then(|| out.to_string())
}

/// Hook output recorded in a transcript (SessionStart context, prompt hooks, ...).
pub fn hook_outputs(lines: impl BufRead) -> Vec<HookOutput> {
    lines
        .lines()
        .map_while(|l| l.ok())
        .filter(|l| l.contains("\"hook_"))
        .filter_map(|l| serde_json::from_str::<Value>(&l).ok())
        .filter_map(|v| hook_output_of(&v))
        .collect()
}

/// The model-visible hook output of one transcript line, if it has any.
pub(crate) fn hook_output_of(v: &Value) -> Option<HookOutput> {
    if v["type"] != "attachment" {
        return None;
    }
    let a = &v["attachment"];
    let kind = a["type"].as_str()?;
    if kind != "hook_additional_context" && kind != "hook_success" {
        return None;
    }
    let event = a["hookEvent"].as_str().unwrap_or_default();
    let raw = a["content"]
        .as_str()
        .filter(|t| !t.is_empty())
        .or_else(|| a["stdout"].as_str())?;
    let text = if kind == "hook_additional_context" {
        raw.to_string()
    } else {
        model_visible(event, raw)?
    };
    if text.is_empty() {
        return None;
    }
    Some(HookOutput {
        event: event.to_string(),
        name: a["hookName"].as_str().unwrap_or_default().to_string(),
        command: a["command"].as_str().map(String::from),
        text,
    })
}

/// Commands of every hook that ran, whether or not it printed anything.
pub fn hook_commands(lines: impl BufRead) -> HashSet<String> {
    lines
        .lines()
        .map_while(|l| l.ok())
        .filter(|l| l.contains("\"hook_") && l.contains("\"command\""))
        .filter_map(|l| serde_json::from_str::<Value>(&l).ok())
        .filter_map(|v| hook_command_of(&v))
        .collect()
}

fn hook_command_of(v: &Value) -> Option<String> {
    v["attachment"]["command"].as_str().map(String::from)
}

/// Median start cost over the 7 days before `now`.
pub fn headline(ms: &[Measurement], now: DateTime<Utc>) -> Option<u32> {
    median(
        ms.iter()
            .filter(|m| m.at > now - Duration::days(7) && m.at <= now)
            .map(|m| m.start_tokens)
            .collect(),
    )
}

/// Median start cost per week, oldest first; `None` for weeks without sessions.
pub fn weekly_trend(ms: &[Measurement], now: DateTime<Utc>, weeks: usize) -> Vec<Option<u32>> {
    (0..weeks)
        .rev()
        .map(|w| {
            let end = now - Duration::days(7 * w as i64);
            let start = end - Duration::days(7);
            median(
                ms.iter()
                    .filter(|m| m.at > start && m.at <= end)
                    .map(|m| m.start_tokens)
                    .collect(),
            )
        })
        .collect()
}

/// Every top-level session transcript under `<config>/projects`.
pub fn transcripts(config_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(projects) = fs::read_dir(config_dir.join("projects")) else {
        return out;
    };
    for project in projects.filter_map(|e| e.ok()) {
        let Ok(files) = fs::read_dir(project.path()) else {
            continue;
        };
        out.extend(
            files
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl")),
        );
    }
    out
}

/// Every transcript that can show a source in use: the top-level session
/// transcripts plus the subagent ones Claude Code writes beside them, in
/// `<config>/projects/<project>/<session>/subagents/*.jsonl`. A subagent's
/// tool calls appear only in its own file. `false` when a directory that
/// exists could not be listed: the list may be missing transcripts.
pub fn usage_transcripts(config_dir: &Path) -> (Vec<PathBuf>, bool) {
    let mut out = Vec::new();
    let mut complete = true;
    let list = |dir: &Path, complete: &mut bool| -> Vec<fs::DirEntry> {
        match fs::read_dir(dir) {
            Ok(entries) => entries
                .filter_map(|e| {
                    if e.is_err() {
                        *complete = false;
                    }
                    e.ok()
                })
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(_) => {
                *complete = false;
                vec![]
            }
        }
    };
    let is_jsonl = |p: &Path| p.extension().is_some_and(|x| x == "jsonl");
    for project in list(&config_dir.join("projects"), &mut complete) {
        if !project.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        for entry in list(&project.path(), &mut complete) {
            let path = entry.path();
            if is_jsonl(&path) {
                out.push(path);
            } else if entry.file_type().is_ok_and(|t| t.is_dir()) {
                out.extend(
                    list(&path.join("subagents"), &mut complete)
                        .into_iter()
                        .map(|e| e.path())
                        .filter(|p| is_jsonl(p)),
                );
            }
        }
    }
    (out, complete)
}

pub fn measure_dir(config_dir: &Path) -> Vec<Measurement> {
    transcripts(config_dir)
        .into_iter()
        .filter_map(|p| fs::File::open(p).ok())
        .filter_map(|f| start_cost(BufReader::new(f)))
        .map(|(session_id, at, start_tokens)| Measurement {
            session_id,
            at,
            start_tokens,
        })
        .collect()
}

/// Claude Code's directory name for a working directory: every character
/// outside `[A-Za-z0-9]` becomes `-`.
pub fn encode_project_dir(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The `cwd` of the first transcript line that records one.
fn transcript_cwd(path: &Path) -> Option<PathBuf> {
    const MAX_LINES: usize = 50;
    const MAX_BYTES: u64 = 64 * 1024;
    let file = fs::File::open(path).ok()?;
    BufReader::new(file.take(MAX_BYTES))
        .lines()
        .map_while(|l| l.ok())
        .take(MAX_LINES)
        .filter(|l| l.contains("\"cwd\""))
        .find_map(|l| {
            let v: Value = serde_json::from_str(&l).ok()?;
            v["cwd"].as_str().map(PathBuf::from)
        })
}

/// The working directories of sessions active in the last `days` days: one
/// per project folder, from its newest recent transcript.
pub fn recent_cwds(config_dir: &Path, now: std::time::SystemTime, days: u64) -> Vec<PathBuf> {
    let cutoff = now - std::time::Duration::from_secs(days * 86400);
    let Ok(projects) = fs::read_dir(config_dir.join("projects")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for project in projects.filter_map(|e| e.ok()) {
        let Ok(files) = fs::read_dir(project.path()) else {
            continue;
        };
        let newest = files
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .filter(|(t, _)| *t >= cutoff)
            .max();
        if let Some(cwd) = newest.and_then(|(_, p)| transcript_cwd(&p)) {
            if !out.contains(&cwd) {
                out.push(cwd);
            }
        }
    }
    out
}

/// Start-cost measurements of the sessions that ran in `repo` or inside it
/// (see [`repo_transcripts`]), peeking into unknown folders.
pub fn repo_measurements(config_dir: &Path, repo: &Path) -> Vec<Measurement> {
    measurements_of(&repo_transcripts(
        config_dir,
        repo,
        &mut FolderCwds::peeking(),
    ))
}

/// Where the sessions of project folders not named like the repository ran,
/// so such a folder is looked into once, not at every session start.
#[derive(Clone, Debug, Default)]
pub struct FolderCwds {
    /// Folder name -> the `cwd` its first transcript records.
    pub known: BTreeMap<String, PathBuf>,
    /// Open one transcript of a folder not in `known` to learn its `cwd`.
    pub peek: bool,
    /// `known` gained an entry.
    pub changed: bool,
}

impl FolderCwds {
    pub fn peeking() -> FolderCwds {
        FolderCwds {
            peek: true,
            ..Default::default()
        }
    }
    pub fn cache_only(known: BTreeMap<String, PathBuf>) -> FolderCwds {
        FolderCwds {
            known,
            ..Default::default()
        }
    }
}

/// The transcripts of the sessions that ran in `repo` or inside it. Project
/// folders named like the repo are listed, and so are others whose `cwd` (in
/// `cwds`, else from one peeked transcript when `cwds.peek`) is inside it;
/// each transcript's own `cwd` decides membership (by path components, so
/// `/w/app-old` is not inside `/w/app`).
pub fn repo_transcripts(config_dir: &Path, repo: &Path, cwds: &mut FolderCwds) -> Vec<PathBuf> {
    // Claude Code shortens very long folder names and appends a hash, so only
    // the first 180 characters are reliable; the transcript's cwd decides.
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let repo_real = canon(repo);
    let prefixes: Vec<String> = [repo, repo_real.as_path()]
        .iter()
        .map(|p| encode_project_dir(p).chars().take(180).collect())
        .collect();
    let inside_cwd = |c: &Path| c.starts_with(repo) || canon(c).starts_with(&repo_real);
    let Ok(projects) = fs::read_dir(config_dir.join("projects")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for project in projects.filter_map(|e| e.ok()) {
        let name = project.file_name().to_string_lossy().to_string();
        let named_like_repo = prefixes.iter().any(|p| name.starts_with(p.as_str()));
        // A folder not named like the repo (a renamed or odd spelling) is
        // still ours when its sessions ran inside it: known, or learnt from
        // its first transcript (one file per folder, at most).
        if !named_like_repo {
            let cwd = match cwds.known.get(&name) {
                Some(c) => Some(c.clone()),
                None if cwds.peek => {
                    let first = fs::read_dir(project.path()).ok().and_then(|files| {
                        files
                            .filter_map(|e| e.ok())
                            .map(|e| e.path())
                            .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                            .min()
                    });
                    let cwd = first.and_then(|f| transcript_cwd(&f));
                    if let Some(c) = &cwd {
                        cwds.known.insert(name.clone(), c.clone());
                        cwds.changed = true;
                    }
                    cwd
                }
                None => None,
            };
            if !cwd.as_deref().is_some_and(inside_cwd) {
                continue;
            }
        }
        let Ok(files) = fs::read_dir(project.path()) else {
            continue;
        };
        let mut files: Vec<PathBuf> = files
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
            .collect();
        files.sort();
        out.extend(
            files
                .into_iter()
                .filter(|p| transcript_cwd(p).as_deref().is_some_and(inside_cwd)),
        );
    }
    out
}

/// Start-cost measurements of these transcripts.
pub fn measurements_of(files: &[PathBuf]) -> Vec<Measurement> {
    files
        .iter()
        .filter_map(|p| fs::File::open(p).ok())
        .filter_map(|f| start_cost(BufReader::new(f)))
        .map(|(session_id, at, start_tokens)| Measurement {
            session_id,
            at,
            start_tokens,
        })
        .collect()
}

/// A repository's typical start cost: the 7-day median, or the median of its
/// newest 10 sessions when fewer than 3 fall in the window.
pub fn repo_headline(ms: &[Measurement], now: DateTime<Utc>) -> Option<u32> {
    if recent_window(ms, now) {
        return headline(ms, now);
    }
    let mut newest: Vec<&Measurement> = ms.iter().filter(|m| m.at <= now).collect();
    newest.sort_by_key(|m| std::cmp::Reverse(m.at));
    median(newest.iter().take(10).map(|m| m.start_tokens).collect())
}

/// At least 3 sessions in the last 7 days: [`repo_headline`] is their median.
pub fn recent_window(ms: &[Measurement], now: DateTime<Utc>) -> bool {
    ms.iter()
        .filter(|m| m.at > now - Duration::days(7) && m.at <= now)
        .count()
        >= 3
}

fn median(mut v: Vec<u32>) -> Option<u32> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        ((v[n / 2 - 1] as u64 + v[n / 2] as u64) / 2) as u32
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    const ASSISTANT: &str = r#"{"type":"assistant","isSidechain":false,"sessionId":"s1","timestamp":"2026-11-30T10:34:10.781Z","message":{"usage":{"input_tokens":2,"cache_creation_input_tokens":29952,"cache_read_input_tokens":24768,"output_tokens":5}}}"#;

    fn m(days_ago: i64, tokens: u32, now: DateTime<Utc>) -> Measurement {
        Measurement {
            session_id: format!("s{days_ago}-{tokens}"),
            at: now - Duration::days(days_ago),
            start_tokens: tokens,
        }
    }

    fn attach(body: &str) -> String {
        format!(r#"{{"type":"attachment","attachment":{body}}}"#)
    }

    fn seen_of(lines: &[String]) -> ContextSeen {
        context_seen(Cursor::new(lines.join("\n")))
    }

    #[test]
    fn context_seen_attributes_mcp_by_tool_name_form() {
        let (b1, b2) = ("x".repeat(100), "y".repeat(50));
        let lines = [
            attach(&format!(
                r#"{{"type":"mcp_instructions_delta","addedNames":["claude.ai Docs","plugin:mem:search"],"addedBlocks":["{b1}","{b2}"]}}"#
            )),
            attach(
                r#"{"type":"deferred_tools_delta","addedLines":["mcp__claude_ai_Docs__a","mcp__plugin_mem_search__bb","CronCreate"]}"#,
            ),
        ];
        let seen = seen_of(&lines);
        assert_eq!(seen.mcp["claude_ai_Docs"], 100 + 23);
        assert_eq!(seen.mcp["plugin_mem_search"], 50 + 27);
        assert_eq!(seen.mcp.len(), 2);
    }

    #[test]
    fn context_seen_counts_reconnected_server_once() {
        let block = "z".repeat(200);
        let one = attach(&format!(
            r#"{{"type":"mcp_instructions_delta","addedNames":["heavy"],"addedBlocks":["{block}"]}}"#
        ));
        let seen = seen_of(&[one.clone(), one]);
        assert_eq!(seen.mcp["heavy"], 200);
    }

    #[test]
    fn context_seen_sums_deferred_tools_across_attachments_deduped_by_name() {
        let first =
            attach(r#"{"type":"deferred_tools_delta","addedLines":["mcp__s__a","mcp__s__b"]}"#);
        let second =
            attach(r#"{"type":"deferred_tools_delta","addedLines":["mcp__s__b","mcp__s__c"]}"#);
        let seen = seen_of(&[first, second]);
        assert_eq!(seen.mcp["s"], 3 * 10);
    }

    #[test]
    fn context_seen_counts_surfaced_definitions() {
        let l = attach(
            r#"{"type":"deferred_tools_delta","addedLines":[],"surfacedDefinitions":[{"name":"mcp__s__a","definition":{"k":1}}]}"#,
        );
        assert_eq!(seen_of(&[l.clone(), l]).mcp["s"], r#"{"k":1}"#.len());
    }

    #[test]
    fn context_seen_skill_lines() {
        let l = attach(r#"{"type":"skill_listing","content":"- a: hello\n- b","names":["a","b"]}"#);
        let seen = seen_of(&[l]);
        assert_eq!(seen.skills["a"], 11);
        assert_eq!(seen.skills["b"], 4);
        assert!(seen.listing_seen);
    }

    #[test]
    fn context_seen_skill_entry_spans_continuation_lines() {
        let l = attach(
            r#"{"type":"skill_listing","content":"- a: hello\nmore text\n- b: x","names":["a","b"]}"#,
        );
        let seen = seen_of(&[l]);
        assert_eq!(seen.skills["a"], 11 + 10);
        assert_eq!(seen.skills["b"], 7);
    }

    #[test]
    fn context_seen_skill_name_is_not_a_prefix_of_another() {
        let l = attach(
            r#"{"type":"skill_listing","content":"- foo: a\n- foo:bar: b","names":["foo","foo:bar"]}"#,
        );
        let seen = seen_of(&[l]);
        assert_eq!(seen.skills["foo"], "- foo: a".len() + 1);
        assert_eq!(seen.skills["foo:bar"], "- foo:bar: b".len() + 1);
    }

    #[test]
    fn context_seen_records_listing_time() {
        let l = r#"{"type":"attachment","timestamp":"2026-12-01T21:41:22.744Z","attachment":{"type":"skill_listing","content":"- a: x","names":["a"]}}"#;
        let seen = seen_of(&[l.to_string()]);
        assert_eq!(
            seen.listing_at.unwrap().to_rfc3339(),
            "2026-12-01T21:41:22.744+00:00"
        );
        let untimed = attach(r#"{"type":"skill_listing","content":"- a: x","names":["a"]}"#);
        assert_eq!(seen_of(&[untimed]).listing_at, None);
    }

    #[test]
    fn context_seen_notes_whether_mcp_tools_were_deferred() {
        let instr = attach(
            r#"{"type":"mcp_instructions_delta","addedNames":["srv"],"addedBlocks":["abc"]}"#,
        );
        let builtin = attach(r#"{"type":"deferred_tools_delta","addedLines":["CronCreate"]}"#);
        assert!(!seen_of(&[instr.clone(), builtin.clone()]).deferred_seen);
        let mcp = attach(r#"{"type":"deferred_tools_delta","addedLines":["mcp__srv__a"]}"#);
        assert!(seen_of(&[instr, builtin, mcp]).deferred_seen);
    }

    #[test]
    fn read_session_reads_everything_in_one_pass() {
        let ctx = r#"{"type":"attachment","attachment":{"type":"hook_additional_context","hookEvent":"SessionStart","hookName":"SessionStart","command":"start-hook","content":"hello"}}"#;
        let ran = r#"{"type":"attachment","attachment":{"type":"hook_success","hookEvent":"PreToolUse","hookName":"PreToolUse","command":"quiet","content":"","stdout":""}}"#;
        let instr = attach(
            r#"{"type":"mcp_instructions_delta","addedNames":["srv"],"addedBlocks":["abc"]}"#,
        );
        let text = [
            ctx.to_string(),
            ran.to_string(),
            instr,
            ASSISTANT.to_string(),
        ]
        .join("\n");
        let r = read_session(Cursor::new(text.clone()));
        assert!(!r.headless);
        assert_eq!(r.outputs, hook_outputs(Cursor::new(text.clone())));
        assert_eq!(r.commands, hook_commands(Cursor::new(text.clone())));
        assert_eq!(r.seen, context_seen(Cursor::new(text)));
        assert_eq!(r.outputs.len(), 1);
        assert_eq!(r.commands.len(), 2);
        assert_eq!(r.seen.mcp["srv"], 3);
    }

    #[test]
    fn read_session_flags_headless_sessions() {
        let with = |entry: &str| {
            ASSISTANT.replace(
                r#""isSidechain":false"#,
                &format!(r#""isSidechain":false,"entrypoint":"{entry}""#),
            )
        };
        assert!(read_session(Cursor::new(with("sdk-cli"))).headless);
        assert!(!read_session(Cursor::new(with("cli"))).headless);
        assert!(!read_session(Cursor::new(ASSISTANT)).headless);
        // A session not answered yet (no assistant line) is not headless.
        assert!(!read_session(Cursor::new(r#"{"type":"user"}"#)).headless);
    }

    #[test]
    fn context_seen_agent_lines_align_by_index() {
        let l = attach(
            r#"{"type":"agent_listing_delta","addedTypes":["x","y"],"addedLines":["- x: one","- y: two2"]}"#,
        );
        let seen = seen_of(&[l]);
        assert_eq!(seen.agents["x"], 9);
        assert_eq!(seen.agents["y"], 10);
    }

    #[test]
    fn context_seen_survives_truncated_last_line() {
        let l = attach(
            r#"{"type":"mcp_instructions_delta","addedNames":["srv"],"addedBlocks":["abc"]}"#,
        );
        let seen = seen_of(&[l, r#"{"type":"attach"#.to_string()]);
        assert_eq!(seen.mcp["srv"], 3);
    }

    #[test]
    fn calibration_matches_ab_measurement() {
        use crate::tokens::measured_tokens;
        let load = |name: &str| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/attachments")
                .join(format!("{name}.jsonl"));
            context_seen(BufReader::new(fs::File::open(path).unwrap()))
        };
        let cost = |s: &ContextSeen| {
            measured_tokens(s.mcp.values().sum::<usize>() + s.skills.values().sum::<usize>())
        };
        let baseline = load("baseline");
        let meshy = cost(&baseline) - cost(&load("meshy_off"));
        assert!((2000..=3000).contains(&meshy), "meshy {meshy}");
        let unused = cost(&baseline) - cost(&load("all_unused_off"));
        assert!((3120..=4680).contains(&unused), "unused {unused}");
        let heavy = measured_tokens(baseline.mcp["heavy"]);
        assert!((2000..=3000).contains(&heavy), "heavy {heavy}");
        // The only skills-only data point: switching off 81 unused skills
        // saved about 0.8k. Noisier than the MCP points, hence ±30%.
        let skills = |s: &ContextSeen| s.skills.values().sum::<usize>();
        let off = load("all_unused_off");
        let skills_only = measured_tokens(skills(&baseline) - skills(&off));
        assert!((560..=1040).contains(&skills_only), "skills {skills_only}");
    }

    #[test]
    fn start_cost_sums_three_fields() {
        let text = format!(
            "{}\n{}\n{}\n",
            r#"{"type":"user","sessionId":"s1"}"#,
            ASSISTANT,
            ASSISTANT.replace("29952", "1")
        );
        let (sid, at, tokens) = start_cost(Cursor::new(text)).unwrap();
        assert_eq!(sid, "s1");
        assert_eq!(at.to_rfc3339(), "2026-11-30T10:34:10.781+00:00");
        assert_eq!(tokens, 54722);
    }

    #[test]
    fn skips_truncated_last_line() {
        let text = format!("{}\n{}", r#"{"type":"user"}"#, &ASSISTANT[..40]);
        assert_eq!(start_cost(Cursor::new(text)), None);
        let text = format!("{{broken\n{ASSISTANT}\n");
        assert_eq!(start_cost(Cursor::new(text)).unwrap().2, 54722);
    }

    #[test]
    fn skips_headless_sdk_sessions() {
        let headless = ASSISTANT.replace(
            r#""isSidechain":false"#,
            r#""isSidechain":false,"entrypoint":"sdk-cli""#,
        );
        assert_eq!(start_cost(Cursor::new(headless)), None);
        let interactive = ASSISTANT.replace(
            r#""isSidechain":false"#,
            r#""isSidechain":false,"entrypoint":"cli""#,
        );
        assert_eq!(start_cost(Cursor::new(interactive)).unwrap().2, 54722);
    }

    #[test]
    fn skips_sidechain() {
        let text = ASSISTANT.replace(r#""isSidechain":false"#, r#""isSidechain":true"#);
        assert_eq!(start_cost(Cursor::new(text)), None);
    }

    #[test]
    fn headline_is_median_of_last_7_days() {
        let now = Utc::now();
        let ms = [m(1, 10, now), m(2, 30, now), m(3, 20, now), m(8, 1000, now)];
        assert_eq!(headline(&ms, now), Some(20));
        assert_eq!(headline(&[m(8, 5, now)], now), None);
    }

    #[test]
    fn weekly_trend_has_none_for_empty_week() {
        let now = Utc::now();
        let ms = [m(1, 10, now), m(2, 20, now), m(15, 40, now)];
        assert_eq!(weekly_trend(&ms, now, 3), vec![Some(40), None, Some(15)]);
    }

    #[test]
    fn hook_outputs_reads_session_start_context() {
        let context = "x".repeat(12684);
        let line = format!(
            r#"{{"type":"attachment","attachment":{{"type":"hook_additional_context","hookEvent":"SessionStart","hookName":"SessionStart","content":"{context}"}}}}"#
        );
        let empty = r#"{"type":"attachment","attachment":{"type":"hook_success","hookEvent":"SessionStart","hookName":"SessionStart:startup","content":""}}"#;
        let other = r#"{"type":"attachment","attachment":{"type":"prompt_snapshot"}}"#;
        let out = hook_outputs(Cursor::new(format!("{line}\n{empty}\n{other}\n")));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].event, "SessionStart");
        assert_eq!(out[0].text.chars().count(), 12684);
    }

    fn success(event: &str, stdout: &str) -> String {
        serde_json::json!({
            "type": "attachment",
            "attachment": {
                "type": "hook_success", "hookEvent": event, "hookName": event,
                "command": "some hook", "content": "", "stdout": stdout,
            }
        })
        .to_string()
    }

    #[test]
    fn pre_tool_use_decision_json_is_not_context() {
        // rtk's command rewrite: Claude Code consumes it, the model never sees it.
        let rtk = r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecisionReason":"RTK auto-rewrite","updatedInput":{"command":"rtk ls -la"}}}"#;
        let out = hook_outputs(Cursor::new(success("PreToolUse", rtk)));
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn plain_stdout_counts_only_for_events_that_add_it_to_context() {
        let lines = [
            success("PreToolUse", "checked"),
            success("PostToolUse", "formatted"),
            success("Stop", "bye"),
            success("UserPromptSubmit", "today is Monday"),
            success("SessionStart", "branch: main"),
        ]
        .join("\n");
        let out = hook_outputs(Cursor::new(lines));
        let texts: Vec<&str> = out.iter().map(|o| o.text.as_str()).collect();
        assert_eq!(texts, ["today is Monday", "branch: main"]);
    }

    #[test]
    fn json_output_counts_only_additional_context() {
        let json = r#"{"decision":"approve","hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":"lint: 2 warnings"}}"#;
        let out = hook_outputs(Cursor::new(success("PostToolUse", json)));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "lint: 2 warnings");
    }

    #[test]
    fn encodes_like_claude_code() {
        assert_eq!(
            encode_project_dir(Path::new("/Users/a/Personal")),
            "-Users-a-Personal"
        );
        assert_eq!(encode_project_dir(Path::new("/w/my.app")), "-w-my-app");
    }

    fn write_session(config: &Path, dir: &str, file: &str, cwd: &str, session: &str, at: &str) {
        let d = config.join("projects").join(dir);
        fs::create_dir_all(&d).unwrap();
        let text = format!(
            "{}\n{}\n",
            serde_json::json!({"type":"user","cwd":cwd}),
            ASSISTANT
                .replace("\"s1\"", &format!("\"{session}\""))
                .replace("2026-11-30T10:34:10.781Z", at)
        );
        fs::write(d.join(file), text).unwrap();
    }

    #[test]
    fn subdirectory_sessions_count_sibling_prefix_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let c = tmp.path();
        let t = "2026-11-30T10:00:00Z";
        write_session(c, "-w-app", "a.jsonl", "/w/app", "root", t);
        write_session(c, "-w-app-sub", "b.jsonl", "/w/app/sub", "sub", t);
        write_session(c, "-w-app-old", "c.jsonl", "/w/app-old", "old", t);
        let mut ids: Vec<String> = repo_measurements(c, Path::new("/w/app"))
            .into_iter()
            .map(|m| m.session_id)
            .collect();
        ids.sort();
        assert_eq!(ids, ["root", "sub"]);
    }

    #[test]
    fn repo_headline_falls_back_to_last_ten() {
        let now = Utc::now();
        assert_eq!(repo_headline(&[], now), None);
        let recent = [m(1, 10, now), m(2, 30, now)];
        // fewer than 3 in the window: median of the newest ten overall
        let mut ms: Vec<Measurement> = recent.to_vec();
        for i in 0..12 {
            ms.push(m(10 + i, 100 + i as u32, now));
        }
        // newest ten: 10, 30, then 100..=107 -> sorted median of 10 values
        assert_eq!(repo_headline(&ms, now), Some(102));
        let three = [m(1, 10, now), m(2, 30, now), m(3, 20, now), m(20, 999, now)];
        assert_eq!(repo_headline(&three, now), Some(20));
    }

    fn ids(ms: Vec<Measurement>) -> Vec<String> {
        let mut v: Vec<String> = ms.into_iter().map(|m| m.session_id).collect();
        v.sort();
        v
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_repo_matches_real_path_sessions_and_vice_versa() {
        let tmp = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(tmp.path()).unwrap().join("real");
        fs::create_dir_all(real.join("sub")).unwrap();
        let link = real.parent().unwrap().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let config = tmp.path().join("cfg");
        let t = "2026-11-30T10:00:00Z";
        let real_s = real.to_string_lossy().to_string();
        let link_s = link.to_string_lossy().to_string();
        write_session(
            &config,
            &encode_project_dir(&real),
            "a.jsonl",
            &real_s,
            "viaReal",
            t,
        );
        write_session(
            &config,
            &encode_project_dir(&link),
            "b.jsonl",
            &link_s,
            "viaLink",
            t,
        );
        assert_eq!(
            ids(repo_measurements(&config, &link)),
            ["viaLink", "viaReal"]
        );
        assert_eq!(
            ids(repo_measurements(&config, &real)),
            ["viaLink", "viaReal"]
        );
    }

    #[test]
    fn long_repo_paths_match_truncated_folder_names() {
        let tmp = tempfile::tempdir().unwrap();
        let c = tmp.path();
        let base = format!("/w/{}", "a".repeat(190));
        let repo = format!("{base}/x");
        let other = format!("{base}/y");
        let folder = format!("{}-h4sh", &encode_project_dir(Path::new(&repo))[..180]);
        let t = "2026-11-30T10:00:00Z";
        write_session(c, &folder, "a.jsonl", &repo, "mine", t);
        write_session(c, &folder, "b.jsonl", &other, "theirs", t);
        assert_eq!(ids(repo_measurements(c, Path::new(&repo))), ["mine"]);
    }

    fn raw_session(config: &Path, dir: &str, file: &str, head: &[String], session: &str) {
        let d = config.join("projects").join(dir);
        fs::create_dir_all(&d).unwrap();
        let mut text = head.join("\n");
        text.push('\n');
        text.push_str(&ASSISTANT.replace("\"s1\"", &format!("\"{session}\"")));
        text.push('\n');
        fs::write(d.join(file), text).unwrap();
    }

    fn cwd_line(cwd: &str) -> String {
        serde_json::json!({"type":"user","cwd":cwd}).to_string()
    }

    #[test]
    fn cwd_search_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let c = tmp.path();
        let mut late: Vec<String> = (0..100).map(|_| r#"{"type":"x"}"#.to_string()).collect();
        late.push(cwd_line("/w/app"));
        raw_session(c, "-w-app", "late.jsonl", &late, "late");
        raw_session(c, "-w-app", "early.jsonl", &[cwd_line("/w/app")], "early");
        assert_eq!(ids(repo_measurements(c, Path::new("/w/app"))), ["early"]);
    }

    /// A named pipe: opening it for reading blocks until a writer comes, so a
    /// test that must not read a file makes it one.
    #[cfg(unix)]
    pub(crate) fn fifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt as _;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    }

    /// Runs `f` on a thread; panics when it has not finished in `secs`.
    pub(crate) fn within<T: Send + 'static>(
        secs: u64,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(secs))
            .expect("blocked: it opened a file it must not read")
    }

    #[cfg(unix)]
    #[test]
    fn peek_opens_one_file_per_unrelated_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let c = tmp.path().to_path_buf();
        let none = [r#"{"type":"x"}"#.to_string()];
        raw_session(&c, "elsewhere", "a.jsonl", &none, "a");
        fifo(&c.join("projects/elsewhere/b.jsonl"));
        raw_session(&c, "renamed", "a.jsonl", &[cwd_line("/w/app/sub")], "r");
        let got = within(5, move || ids(repo_measurements(&c, Path::new("/w/app"))));
        assert_eq!(got, ["r"]);
    }

    #[cfg(unix)]
    #[test]
    fn cache_only_peek_reads_no_unrelated_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let c = tmp.path().to_path_buf();
        raw_session(&c, "-w-app", "a.jsonl", &[cwd_line("/w/app")], "a");
        raw_session(&c, "renamed", "b.jsonl", &[cwd_line("/w/app/sub")], "b");
        // A full look learns where each folder's sessions ran.
        let mut cwds = FolderCwds::peeking();
        let all = repo_transcripts(&c, Path::new("/w/app"), &mut cwds);
        assert_eq!(all.len(), 2);
        assert!(cwds.changed);
        // Cache only: a folder it does not know is not opened at all.
        fifo(&c.join("projects/unknown/x.jsonl"));
        let mut cached = FolderCwds::cache_only(cwds.known.clone());
        let got = within(5, move || {
            let files = repo_transcripts(&c, Path::new("/w/app"), &mut cached);
            ids(measurements_of(&files))
        });
        assert_eq!(got, ["a", "b"]);
    }

    #[test]
    fn unrelated_folder_name_is_found_by_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let c = tmp.path();
        raw_session(c, "renamed", "a.jsonl", &[cwd_line("/w/app")], "a");
        raw_session(c, "other", "b.jsonl", &[cwd_line("/w/app-old")], "b");
        assert_eq!(ids(repo_measurements(c, Path::new("/w/app"))), ["a"]);
    }

    #[cfg(unix)]
    #[test]
    fn deleted_cwd_under_symlinked_repo_still_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(tmp.path()).unwrap().join("real");
        fs::create_dir_all(&real).unwrap();
        let link = real.parent().unwrap().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let gone = format!("{}/gone/sub", link.display());
        let config = tmp.path().join("cfg");
        raw_session(
            &config,
            &encode_project_dir(&link),
            "a.jsonl",
            &[cwd_line(&gone)],
            "a",
        );
        assert_eq!(ids(repo_measurements(&config, &link)), ["a"]);
    }
}
