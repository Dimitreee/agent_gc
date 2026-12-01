//! Scheduler: shared model for the hooks that warn or stop runaway agents.

pub mod decide;
pub mod fp;
pub mod journal;
pub mod lag;
pub mod usage;
pub mod window;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Running,
    Warned,
    Stopped,
    Resumed,
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Warned => "warned",
            Status::Stopped => "stopped",
            Status::Resumed => "resumed",
        }
    }
}

/// A decision with a short English reason, no trailing period
/// (e.g. `same error 4 times in a row`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Verdict {
    pub status: Status,
    pub reason: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct SchedSettings {
    pub enabled: bool,
    pub window_warn_pct: u8,
    pub session_warn_tokens: u64,
    pub subagent_soft_tokens: u64,
    pub subagent_hard_tokens: u64,
    pub same_cmd: (u32, u32),
    pub same_err: (u32, u32),
    pub ping_pong: (u32, u32),
    /// Written by older versions: per installation `config_dir`, the
    /// `statusLine` before `sched on` (null if none). Read only to migrate it
    /// to `Settings.wrapped_status_line`.
    pub prev_status_line: BTreeMap<String, Value>,
}

impl Default for SchedSettings {
    fn default() -> Self {
        SchedSettings {
            enabled: false,
            window_warn_pct: 80,
            session_warn_tokens: 300_000,
            subagent_soft_tokens: 110_000,
            subagent_hard_tokens: 230_000,
            same_cmd: (3, 5),
            same_err: (3, 4),
            ping_pong: (2, 3),
            prev_status_line: BTreeMap::new(),
        }
    }
}

/// Permission modes in which a `PreToolUse` deny does not stop the call.
/// Verified on Claude Code 2.1.326: deny works in `default`, `acceptEdits`,
/// `bypassPermissions` and `auto`, so the list is empty.
pub const DENY_INEFFECTIVE_MODES: &[&str] = &[];

pub fn sched_dir(store_root: &Path) -> PathBuf {
    store_root.join("sched")
}
