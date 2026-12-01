//! The roots: what is alive on the machine right now, taken once per cycle.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use crate::gc::canonical_lenient;
use crate::model::Installation;
use crate::procs::{self, Proc, ProcessTable};
use crate::store::ProcessRegistry;

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub taken_at: SystemTime,
    pub installs: Vec<Installation>,
    pub procs: Vec<Proc>,
    /// Working directories of live processes, canonical.
    pub live_cwds: Vec<PathBuf>,
    /// Start times of running agent processes.
    pub agent_starts: Vec<SystemTime>,
    /// Keys some config references; `None` when a config could not be read,
    /// which keeps every `Anchor::Key` alive.
    pub referenced: Option<HashSet<String>>,
    pub registry: ProcessRegistry,
    pub mcp_commands: Vec<String>,
    pub repos: Vec<PathBuf>,
    pub tmp_root: PathBuf,
}

impl Snapshot {
    /// Nothing alive, nothing referenced: the base for tests and for `take`.
    pub fn empty(taken_at: SystemTime) -> Snapshot {
        Snapshot {
            taken_at,
            installs: vec![],
            procs: vec![],
            live_cwds: vec![],
            agent_starts: vec![],
            referenced: Some(HashSet::new()),
            registry: ProcessRegistry::default(),
            mcp_commands: vec![],
            repos: vec![],
            tmp_root: PathBuf::new(),
        }
    }

    /// Replace the process part with a fresh look at the process table.
    pub fn refresh_procs(&mut self, table: &dyn ProcessTable) {
        self.set_procs(table.list());
    }

    pub fn set_procs(&mut self, procs: Vec<Proc>) {
        self.live_cwds = procs
            .iter()
            .filter_map(|p| p.cwd.as_deref().map(canonical_lenient))
            .collect();
        self.agent_starts = procs
            .iter()
            .filter(|p| procs::is_agent(p))
            .map(|p| SystemTime::UNIX_EPOCH + Duration::from_secs(p.start_time))
            .collect();
        self.procs = procs;
    }
}
