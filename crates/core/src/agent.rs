use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;

use crate::gc::Heap;
use crate::model::{Installation, Measurement, Source};
use crate::store::Store;

/// One coding agent (Claude Code, Codex, ...). Each agent is one module implementing this.
pub trait Agent: Send + Sync {
    fn discover(&self, home: &Path, env: &HashMap<String, String>) -> Vec<Installation>;
    fn measured(&self, inst: &Installation) -> Vec<Measurement>;
    fn sources(&self, inst: &Installation, store: &Store) -> Vec<Source>;
    fn sources_cached(&self, inst: &Installation, store: &Store) -> Vec<Source> {
        self.sources(inst, store)
    }
    fn set_enabled(
        &self,
        inst: &Installation,
        store: &Store,
        source_id: &str,
        on: bool,
    ) -> Result<()>;
    /// Exact command lines of this installation's stdio MCP servers, so
    /// their orphans are recognised.
    fn mcp_commands(&self, _inst: &Installation) -> Vec<String> {
        vec![]
    }
    /// This installation's heaps.
    fn heaps(&self, _inst: &Installation) -> Vec<Box<dyn Heap>> {
        vec![]
    }
}
