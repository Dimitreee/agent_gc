use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentKind {
    Claude,
    Codex,
    Hermes,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Installation {
    pub agent: AgentKind,
    /// Stable id, e.g. "claude:~/.claude-personal".
    pub id: String,
    pub config_dir: PathBuf,
    pub label: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Plugin,
    Skill,
    McpServer,
    Hook,
    Instructions,
    Other,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Flag {
    Duplicate,
    NotConnecting,
    Unused { days: u32 },
    LoadedWhileDisabled,
    Remote,
}

/// Whose context a source is: one machine's own, or the repository's (shared
/// by the team; Agent GC measures it but never switches it off).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    #[default]
    Machine,
    Repo,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Source {
    pub id: String,
    pub kind: SourceKind,
    pub name: String,
    pub tokens: u32,
    pub approx: bool,
    pub enabled: bool,
    pub toggleable: bool,
    pub flags: Vec<Flag>,
    /// Newest transcript time, within the last 30 days, in which the source
    /// was used; `None` when it was not used in that window.
    #[serde(default)]
    pub last_used: Option<DateTime<Utc>>,
    #[serde(default)]
    pub scope: Scope,
}

impl Source {
    /// Switched on, switchable, and not used in the last 30 days: what
    /// "switch off unused" takes.
    pub fn idle(&self) -> bool {
        self.enabled
            && self.toggleable
            && self.flags.iter().any(|f| matches!(f, Flag::Unused { .. }))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Measurement {
    pub session_id: String,
    pub at: DateTime<Utc>,
    pub start_tokens: u32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum GarbageKind {
    TmpDir,
    PluginTemp,
    PluginVersion,
    Transcript,
    OrphanProcess,
    IdleSession,
    Worktree,
    WorktreePrune,
    FileHistory,
    /// A plugin, skill, MCP server or hook Agent GC switched off.
    ContextSource,
    /// A build cache (`CACHEDIR.TAG`) made by an agent session that ended.
    BuildCache,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GarbageItem {
    pub kind: GarbageKind,
    /// Path, or "pid:start_time" for processes.
    pub id: String,
    pub label: String,
    pub bytes: u64,
    /// Safe to clean silently once automatic cleaning is confirmed.
    pub auto: bool,
}
