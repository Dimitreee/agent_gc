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

/// Like [`newest_mtime`], but stops at the first time later than `after`.
/// A recently used tree answers after a few entries instead of a full walk;
/// the answer is then any time past `after`, not necessarily the newest.
/// When nothing is past `after`, the walk is full and the answer exact.
pub fn newest_mtime_after(path: &Path, after: SystemTime) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(path).ok()?;
    let own = meta.modified().ok();
    if !meta.is_dir() || own.is_some_and(|t| t > after) {
        return own;
    }
    let mut newest = own;
    for entry in fs::read_dir(path).ok()?.filter_map(|e| e.ok()) {
        let t = newest_mtime_after(&entry.path(), after);
        if t.is_some_and(|t| t > after) {
            return t;
        }
        newest = newest.max(t);
    }
    newest
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn set_mtime(path: &Path, t: SystemTime) {
        // `File::set_modified` (stable since 1.75), not `fs::set_times`:
        // CI images can ship an older stable. Works on directories too.
        fs::File::open(path).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn newest_mtime_after_stops_early_only_past_the_cutoff() {
        const DAY: Duration = Duration::from_secs(86400);
        let root = tempfile::tempdir().unwrap();
        let d = root.path().join("s");
        fs::create_dir_all(d.join("a/b")).unwrap();
        fs::write(d.join("a/old.txt"), "x").unwrap();
        fs::write(d.join("a/b/new.txt"), "x").unwrap();
        let now = SystemTime::now();
        for (p, days) in [
            ("a/old.txt", 10),
            ("a/b/new.txt", 1),
            ("a/b", 10),
            ("a", 10),
            ("", 10),
        ] {
            set_mtime(&d.join(p), now - DAY * days);
        }
        let newest = newest_mtime(&d).unwrap();
        // Nothing past the cutoff: the full walk, the exact answer.
        assert_eq!(newest_mtime_after(&d, now - DAY / 2), Some(newest));
        // Something past it: any time past it will do, never one before.
        let early = newest_mtime_after(&d, now - DAY * 3).unwrap();
        assert!(early > now - DAY * 3 && early <= newest);
        // A file, and a missing path.
        assert_eq!(
            newest_mtime_after(&d.join("a/old.txt"), now),
            newest_mtime(&d.join("a/old.txt"))
        );
        assert_eq!(newest_mtime_after(&d.join("gone"), now), None);
    }
}
