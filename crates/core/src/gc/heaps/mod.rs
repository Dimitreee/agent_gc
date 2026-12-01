//! One heap per kind of garbage.

pub mod plugin;
pub mod procs;
pub mod tmp;
pub mod transcript;
pub mod worktree;

pub use plugin::{PluginTempHeap, PluginVersionHeap};
pub use procs::{IdleSessionHeap, OrphanHeap};
pub use tmp::TmpHeap;
pub use transcript::TranscriptHeap;
pub use worktree::{WorktreeHeap, WorktreeRecordsHeap};

use std::path::Path;

use anyhow::Result;
use chrono::Utc;

use crate::cleanup::size_of;
use crate::gc::{Object, ReclaimEnv};
use crate::store::JournalEntry;

/// Move a file object to the trash and journal it; bytes freed.
pub(crate) fn trash_reclaim(obj: &Object, env: &ReclaimEnv) -> Result<u64> {
    let path = Path::new(&obj.id);
    if !path.exists() {
        return Ok(0);
    }
    let bytes = size_of(path);
    env.trasher.trash(path)?;
    env.store.journal(&JournalEntry {
        at: Utc::now(),
        action: "trash".into(),
        target: obj.id.clone(),
        bytes,
    })?;
    Ok(bytes)
}
