//! Claude Code module.

pub mod discover;
pub mod hooks_install;
pub mod measure;
pub mod repo_sources;
pub mod source_heap;
pub mod sources;
pub mod toggle;

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;

use crate::agent::Agent;
use crate::gc::heaps::{FileHistoryHeap, PluginTempHeap, PluginVersionHeap, TranscriptHeap};
use crate::gc::Heap;
use crate::model::{Installation, Measurement, Source};
use crate::store::Store;

pub struct ClaudeAgent;

pub use sources::claude_json;

impl Agent for ClaudeAgent {
    fn discover(&self, home: &Path, env: &HashMap<String, String>) -> Vec<Installation> {
        discover::discover(home, env)
    }
    fn measured(&self, inst: &Installation) -> Vec<Measurement> {
        measure::measure_dir(&inst.config_dir)
    }
    fn sources(&self, inst: &Installation, store: &Store) -> Vec<Source> {
        sources::sources(inst, store)
    }

    fn sources_cached(&self, inst: &Installation, store: &Store) -> Vec<Source> {
        sources::sources_with(inst, store, sources::Depth::FullCached).0
    }
    fn set_enabled(
        &self,
        inst: &Installation,
        store: &Store,
        source_id: &str,
        on: bool,
    ) -> Result<()> {
        toggle::set_enabled(inst, store, source_id, on)
    }
    fn mcp_commands(&self, inst: &Installation) -> Vec<String> {
        crate::engine::mcp_commands(std::slice::from_ref(inst))
    }
    fn heaps(&self, inst: &Installation) -> Vec<Box<dyn Heap>> {
        let dir = || inst.config_dir.clone();
        vec![
            Box::new(TranscriptHeap { config_dir: dir() }),
            Box::new(PluginTempHeap { config_dir: dir() }),
            Box::new(PluginVersionHeap { config_dir: dir() }),
            Box::new(FileHistoryHeap { config_dir: dir() }),
        ]
    }
}
