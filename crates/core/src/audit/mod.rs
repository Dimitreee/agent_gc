//! Multi-agent token-waste audit across Claude Code, Antigravity (agy), and Hermes.
//! Strictly local-only and read-only: never spawns subprocesses or modifies agent files.

use chrono::{DateTime, Utc};
use serde::Serialize;

pub mod aggregate;
pub mod agy;
pub mod claude;
pub mod hermes;
pub mod pricing;

pub const REPORT_VERSION: u32 = 1;
pub const FAT_RESULT_CHARS: usize = 20_000;
pub const BLOATED_CONTEXT_TOKENS: u64 = 100_000;

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Claude,
    Agy,
    Hermes,
}

impl AgentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Agy => "agy",
            AgentKind::Hermes => "hermes",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            AgentKind::Claude => "Claude Code",
            AgentKind::Agy => "Antigravity",
            AgentKind::Hermes => "Hermes",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(AgentKind::Claude),
            "agy" | "antigravity" => Some(AgentKind::Agy),
            "hermes" => Some(AgentKind::Hermes),
            _ => None,
        }
    }

    pub fn all() -> Vec<Self> {
        vec![AgentKind::Claude, AgentKind::Agy, AgentKind::Hermes]
    }
}

#[derive(Clone, Debug)]
pub struct AuditOptions {
    pub days: Option<u32>,
    pub agents: Vec<AgentKind>,
    pub now: DateTime<Utc>,
}

impl Default for AuditOptions {
    fn default() -> Self {
        Self {
            days: Some(14),
            agents: AgentKind::all(),
            now: Utc::now(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolLeakKind {
    Mcp,
    Shell,
    Read,
    Other,
}

#[derive(Clone, Debug)]
pub struct RawTurn {
    pub model: String,
    pub turn_count: usize,
    pub input_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub context_tokens: Option<u64>,
    pub explicit_cost_usd: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct RawToolResult {
    pub kind: ToolLeakKind,
    pub label: String,
    pub chars: usize,
    pub file_path: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RawSession {
    pub id: String,
    pub is_subagent: bool,
    pub turns: Vec<RawTurn>,
    pub tool_results: Vec<RawToolResult>,
    pub peak_context: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct AgentAuditInput {
    pub agent: AgentKind,
    pub sessions: Vec<RawSession>,
    pub supports_peak_context: bool,
    pub cross_window_cumulative: bool,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct CostShares {
    pub input_pct: f64,
    pub cache_write_pct: f64,
    pub cache_read_pct: f64,
    pub output_pct: f64,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct AgentSummary {
    pub agent: String,
    pub label: String,
    pub sessions: usize,
    pub subagents: usize,
    pub turns: usize,
    pub input_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub cost_shares: CostShares,
    pub unpriced_models: Vec<String>,
    pub cross_window_cumulative: bool,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ModelSummary {
    pub model: String,
    pub turns: usize,
    pub input_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
    pub cost_share_pct: Option<f64>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ToolOffender {
    pub name: String,
    pub agent: String,
    pub chars: usize,
    pub share_pct: f64,
    pub calls: usize,
    pub fat_calls: usize,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct RepeatedReadsSummary {
    pub files: usize,
    pub wasted_chars: usize,
    pub total_read_chars: usize,
    pub pct_of_reads: f64,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct BloatedSessionsSummary {
    pub p90_context: Option<u64>,
    pub median_context: Option<u64>,
    pub over_100k: usize,
    pub total_main_sessions: usize,
    pub covered_agents: Vec<String>,
    pub unavailable_agents: Vec<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct TopLeak {
    pub category: String,
    pub title: String,
    pub total_chars: usize,
    pub share_pct: f64,
    pub fat_calls: usize,
    pub top_offender: Option<String>,
    pub detail: String,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct AuditReport {
    pub version: u32,
    pub window_days: Option<u32>,
    pub total_sessions: usize,
    pub total_subagents: usize,
    pub total_turns: usize,
    pub total_cost_usd: f64,
    pub cost_shares: CostShares,
    pub unpriced_models: Vec<String>,
    pub subagent_turn_pct: f64,
    pub total_tool_chars: usize,
    pub agents: Vec<AgentSummary>,
    pub models: Vec<ModelSummary>,
    pub mcp_servers: Vec<ToolOffender>,
    pub shell_commands: Vec<ToolOffender>,
    pub repeated_reads: RepeatedReadsSummary,
    pub bloated_sessions: BloatedSessionsSummary,
    pub top_leaks: Vec<TopLeak>,
    pub next_actions: Vec<String>,
}

/// Run a multi-agent token-waste audit for the selected agents and lookback window.
pub fn run(opts: &AuditOptions) -> AuditReport {
    let cutoff = opts
        .days
        .map(|d| opts.now - chrono::Duration::days(i64::from(d)));
    let mut inputs = Vec::new();
    for agent in &opts.agents {
        let input = match agent {
            AgentKind::Claude => claude::collect(cutoff),
            AgentKind::Agy => agy::collect(cutoff),
            AgentKind::Hermes => hermes::collect(cutoff),
        };
        if !input.sessions.is_empty() {
            inputs.push(input);
        }
    }
    aggregate::build(inputs, opts.days)
}
