//! Files agents leave behind: temp session dirs, interrupted plugin
//! installs, unused plugin versions and expired transcripts.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;

pub const TMP_IDLE: Duration = Duration::from_secs(3 * 86400);
pub const PLUGIN_TEMP_AGE: Duration = Duration::from_secs(86400);
pub const DEFAULT_CLEANUP_PERIOD_DAYS: u64 = 30;
/// Old plugin versions may still be loaded by long-running sessions.
pub const PLUGIN_VERSION_AGE: Duration = Duration::from_secs(7 * 86400);

pub trait Trasher {
    fn trash(&self, path: &Path) -> Result<()>;
}

/// Moves files to the system trash (Finder Trash, freedesktop trash).
pub struct SystemTrash;

impl Trasher for SystemTrash {
    fn trash(&self, path: &Path) -> Result<()> {
        #[allow(unused_mut)]
        let mut ctx = trash::TrashContext::default();
        // Not through Finder: no "control Finder" prompt and no sound per item.
        #[cfg(target_os = "macos")]
        {
            use trash::macos::{DeleteMethod, TrashContextExtMacos};
            ctx.set_delete_method(DeleteMethod::NsFileManager);
        }
        ctx.delete(path)?;
        Ok(())
    }
}

pub(crate) fn children(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .map(|it| {
            it.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_dir() && !p.is_symlink())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

pub fn size_of(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .map(|it| it.filter_map(|e| e.ok()).map(|e| size_of(&e.path())).sum())
        .unwrap_or(0)
}

/// Newest modification time of anything inside `path`, itself included.
pub fn newest_mtime(path: &Path) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(path).ok()?;
    let own = meta.modified().ok();
    if !meta.is_dir() {
        return own;
    }
    fs::read_dir(path)
        .ok()?
        .filter_map(|e| e.ok())
        .filter_map(|e| newest_mtime(&e.path()))
        .chain(own)
        .max()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn set_mtime(path: &Path, t: SystemTime) {
        fs::set_times(path, fs::FileTimes::new().set_modified(t)).unwrap();
    }
}
