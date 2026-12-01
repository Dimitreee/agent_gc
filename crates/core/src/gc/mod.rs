//! The collector: one pipeline for every kind of agent garbage.
//!
//! Snapshot (roots) → Heap::enumerate → mark → plan → barrier → reclaim.
//! Heaps only report facts about their objects; whether an object is garbage
//! is decided in one place, [`mark::mark`].

pub mod collector;
pub mod graveyard;
pub mod heaps;
pub mod mark;
pub mod pacer;
pub mod plan;
pub mod snapshot;
#[cfg(test)]
pub(crate) mod testkit;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;

use crate::cleanup::Trasher;
use crate::model::{GarbageItem, GarbageKind};
use crate::procs::ProcessTable;
use crate::store::Store;

pub use collector::Collector;
pub use mark::{mark, Verdict};
pub use snapshot::Snapshot;

/// Young garbage dies fast and is cheap to find; old garbage is checked rarely.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Generation {
    Young,
    Old,
}

/// What can hold an object alive from the roots.
#[derive(Clone, Debug, PartialEq)]
pub enum Anchor {
    /// Alive while a live process works inside this path.
    Path(PathBuf),
    /// Alive while some config references this key (`Snapshot::referenced`).
    Key(String),
    /// The process itself; nothing to collect once it is gone or replaced.
    Process { pid: u32, start_time: u64 },
}

/// The heap's own verdict about an object.
#[derive(Clone, Debug, PartialEq)]
pub enum Intrinsic {
    Garbage,
    /// Holds work: uncommitted changes, a repository, ...
    Live(String),
    /// Could not find out; treated as live.
    Unknown(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Object {
    pub kind: GarbageKind,
    /// Path, or "pid:start_time" for processes.
    pub id: String,
    pub label: String,
    pub bytes: u64,
    /// Latest sign of use.
    pub last_touch: Option<SystemTime>,
    pub anchors: Vec<Anchor>,
    pub intrinsic: Intrinsic,
}

/// How a heap's objects are judged.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    /// Objects used more recently than this are alive.
    pub min_idle: Duration,
    /// An object must have looked dead for this long in a row.
    pub tenure: Duration,
    /// Store key prefix for `tenure` bookkeeping.
    pub tenure_prefix: &'static str,
    /// Alive if any running agent may have started using it before it went quiet.
    pub agent_epoch: bool,
    /// May be collected without the user.
    pub auto: bool,
}

impl Policy {
    pub fn new(min_idle: Duration) -> Policy {
        Policy {
            min_idle,
            tenure: Duration::ZERO,
            tenure_prefix: "",
            agent_epoch: false,
            auto: true,
        }
    }
}

/// What a heap may use to act on a dead object.
pub struct ReclaimEnv<'a> {
    pub store: &'a Store,
    pub trasher: &'a dyn Trasher,
    pub procs: &'a dyn ProcessTable,
    pub snap: &'a Snapshot,
    pub graveyard: &'a graveyard::Graveyard,
}

/// What reclaiming one object did.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Freed {
    pub bytes: u64,
    /// Moved to the graveyard: still on disk, restorable for a while.
    pub held: bool,
    /// Start-up tokens a switched-off context source no longer costs.
    pub tokens: u32,
}

impl Freed {
    pub fn now(bytes: u64) -> Freed {
        Freed {
            bytes,
            held: false,
            tokens: 0,
        }
    }
    /// A context source switched off: nothing on disk, a way back kept.
    pub fn switched_off(tokens: u32) -> Freed {
        Freed {
            tokens,
            ..Freed::held(0)
        }
    }
    pub fn held(bytes: u64) -> Freed {
        Freed {
            bytes,
            held: true,
            tokens: 0,
        }
    }
}

/// One kind of garbage.
pub trait Heap: Send + Sync {
    fn kind(&self) -> GarbageKind;
    fn generation(&self) -> Generation;
    fn policy(&self) -> Policy;
    /// Every object of this heap, with facts. Decides nothing.
    fn enumerate(&self, snap: &Snapshot) -> Vec<Object>;
    /// Barrier: the object's facts as they are now; `None` once it is gone.
    fn refresh(&self, obj: &Object, snap: &Snapshot) -> Option<Object>;
    /// Act on a dead object.
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<Freed>;
}

impl Object {
    pub fn item(&self, auto: bool) -> GarbageItem {
        GarbageItem {
            kind: self.kind,
            id: self.id.clone(),
            label: self.label.clone(),
            bytes: self.bytes,
            auto,
        }
    }
}

/// Canonical form of a path that may no longer exist: canonicalize the
/// nearest existing ancestor and re-append the rest.
pub fn canonical_lenient(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            return rest.iter().rev().fold(c, |acc, part| acc.join(part));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}
