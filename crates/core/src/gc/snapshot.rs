//! The roots: what is alive on the machine right now, taken once per cycle.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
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
    /// Little free space: free disk now rather than quarantine.
    pub disk_low: bool,
    /// Originals already in the graveyard; never collected twice.
    pub held: HashSet<String>,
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
            disk_low: false,
            held: HashSet::new(),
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

/// Every plugin `installPath` of every installation, or `None` if any
/// installation's `installed_plugins.json` is missing, unreadable or has an
/// entry without one (then no plugin version is garbage).
pub fn referenced(installs: &[Installation]) -> Option<HashSet<String>> {
    let mut keep = HashSet::new();
    for inst in installs {
        let file = inst.config_dir.join("plugins/installed_plugins.json");
        // No list and no cache: this installation has no plugins at all.
        if !file.exists() && !inst.config_dir.join("plugins/cache").exists() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_slice(&fs::read(&file).ok()?).ok()?;
        for (_, entry) in v["plugins"].as_object()? {
            // Current format: a list of installs; older format: one object.
            let installs: Vec<&serde_json::Value> = match entry {
                serde_json::Value::Array(a) => a.iter().collect(),
                obj @ serde_json::Value::Object(_) => vec![obj],
                _ => return None,
            };
            for i in installs {
                keep.insert(crate::gc::heaps::plugin::key(Path::new(
                    i["installPath"].as_str()?,
                )));
            }
        }
    }
    Some(keep)
}
