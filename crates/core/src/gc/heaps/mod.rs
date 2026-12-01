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

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;

use crate::cleanup::size_of;
use crate::gc::graveyard::PutError;
use crate::gc::{Object, ReclaimEnv};
use crate::store::JournalEntry;

/// Quarantine a file object for `ttl`; on another filesystem, `fallback`.
pub(crate) fn quarantine(
    obj: &Object,
    env: &ReclaimEnv,
    ttl: Duration,
    repo: Option<PathBuf>,
    fallback: impl FnOnce() -> Result<u64>,
) -> Result<u64> {
    let path = Path::new(&obj.id);
    if fs::symlink_metadata(path).is_err() {
        return Ok(0);
    }
    let action = if repo.is_some() {
        "quarantine-worktree"
    } else {
        "quarantine"
    };
    match env
        .graveyard
        .put_path(obj.kind, path, &obj.label, ttl, repo)
    {
        Ok(e) => {
            env.store.journal(&JournalEntry {
                at: Utc::now(),
                action: action.into(),
                target: obj.id.clone(),
                bytes: e.bytes,
            })?;
            Ok(e.bytes)
        }
        Err(PutError::CrossDevice) => fallback(),
        Err(PutError::Io(e)) => Err(e),
    }
}

/// Quarantine a file object, or move it to the trash when it lives on
/// another filesystem.
pub(crate) fn quarantine_or_trash(obj: &Object, env: &ReclaimEnv, ttl: Duration) -> Result<u64> {
    quarantine(obj, env, ttl, None, || trash_reclaim(obj, env))
}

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
