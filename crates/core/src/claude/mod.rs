//! Claude Code module.

pub mod discover;
pub mod measure;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::agent::Agent;
use crate::model::{GarbageCtx, GarbageItem, Installation, Measurement, Source};
use crate::store::Store;

pub struct ClaudeAgent;

/// The user-level `.claude.json` of an installation: `~/.claude.json` for the
/// default `~/.claude`, `<dir>/.claude.json` for a custom `CLAUDE_CONFIG_DIR`.
pub fn claude_json(inst: &Installation, home: &Path) -> PathBuf {
    if inst.config_dir == home.join(".claude") {
        home.join(".claude.json")
    } else {
        inst.config_dir.join(".claude.json")
    }
}

impl Agent for ClaudeAgent {
    fn discover(&self, home: &Path, env: &HashMap<String, String>) -> Vec<Installation> {
        discover::discover(home, env)
    }
    fn measured(&self, inst: &Installation) -> Vec<Measurement> {
        measure::measure_dir(&inst.config_dir)
    }
    fn sources(&self, _inst: &Installation, _store: &Store) -> Vec<Source> {
        vec![]
    }
    fn set_enabled(&self, _inst: &Installation, _store: &Store, _source_id: &str, _on: bool) -> Result<()> {
        anyhow::bail!("not implemented")
    }
    fn garbage(&self, _inst: &Installation, _ctx: &GarbageCtx) -> Vec<GarbageItem> {
        vec![]
    }
}
