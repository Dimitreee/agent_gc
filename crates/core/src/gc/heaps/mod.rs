//! One heap per kind of garbage.

pub mod build_cache;
pub mod file_history;
pub mod plugin;
pub mod procs;
pub mod tmp;
pub mod transcript;
pub mod worktree;

pub use build_cache::BuildCacheHeap;
pub use file_history::FileHistoryHeap;
pub use plugin::{PluginTempHeap, PluginVersionHeap};
pub use procs::{IdleSessionHeap, OrphanHeap};
pub use tmp::TmpHeap;
pub use transcript::TranscriptHeap;
pub use worktree::{WorktreeHeap, WorktreeRecordsHeap};

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use crate::cleanup::size_of;
use crate::gc::graveyard::PutError;
use crate::gc::{Freed, Object, ReclaimEnv};
use crate::store::JournalEntry;

/// Quarantine a file object for `ttl`; on another filesystem, `fallback`.
pub(crate) fn quarantine(
    obj: &Object,
    env: &ReclaimEnv,
    ttl: Duration,
    repos: &[PathBuf],
    fallback: impl FnOnce() -> Result<Freed>,
) -> Result<Freed> {
    let path = Path::new(&obj.id);
    if fs::symlink_metadata(path).is_err() {
        return Ok(Freed::default());
    }
    let action = if obj.kind == crate::model::GarbageKind::Worktree {
        "quarantine-worktree"
    } else {
        "quarantine"
    };
    match env
        .graveyard
        .put_path(obj.kind, path, &obj.label, ttl, repos)
    {
        Ok(e) => {
            env.store.journal(
                &JournalEntry::new(action, obj.id.as_str())
                    .bytes(e.bytes)
                    .label(obj.label.as_str())
                    .detail(format!("restore id {}", e.id)),
            )?;
            Ok(Freed::held(e.bytes))
        }
        Err(PutError::CrossDevice) => fallback(),
        Err(PutError::Io(e)) => Err(e),
    }
}

/// Quarantine a file object, or move it to the trash when it lives on
/// another filesystem.
pub(crate) fn quarantine_or_trash(obj: &Object, env: &ReclaimEnv, ttl: Duration) -> Result<Freed> {
    quarantine(obj, env, ttl, &[], || trash_reclaim(obj, env))
}

/// Move a file object to the trash and journal it; bytes freed.
pub(crate) fn trash_reclaim(obj: &Object, env: &ReclaimEnv) -> Result<Freed> {
    let path = Path::new(&obj.id);
    if !path.exists() {
        return Ok(Freed::default());
    }
    let bytes = size_of(path);
    env.trasher.trash(path)?;
    env.store.journal(
        &JournalEntry::new("trash", obj.id.as_str())
            .bytes(bytes)
            .label(obj.label.as_str()),
    )?;
    Ok(Freed::now(bytes))
}
