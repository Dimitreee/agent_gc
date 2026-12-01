use std::path::PathBuf;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentKind {
    Claude,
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

/// What garbage detection needs to know about the machine right now.
#[derive(Clone, Debug)]
pub struct GarbageCtx {
    pub now: SystemTime,
    pub installs: Vec<Installation>,
    /// Working directories of live processes; nothing under them is removed.
    pub live_cwds: Vec<PathBuf>,
    /// Start times of running agent processes; a temp dir touched after one
    /// of them started may belong to it.
    pub live_agent_starts: Vec<SystemTime>,
    /// Agent temp root, e.g. /tmp/claude-<uid>.
    pub tmp_root: PathBuf,
}
