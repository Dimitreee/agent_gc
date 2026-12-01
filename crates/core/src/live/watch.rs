//! File changes under the places agents write: FSEvents / inotify.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};

use anyhow::Result;
use notify::{RecursiveMode, Watcher};

pub struct FsWatcher {
    _watcher: notify::RecommendedWatcher,
    rx: Receiver<()>,
}

impl FsWatcher {
    /// Watch these paths recursively; missing ones are skipped.
    pub fn new(paths: &[PathBuf]) -> Result<FsWatcher> {
        let (tx, rx) = channel();
        let mut w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if res.is_ok() {
                let _ = tx.send(());
            }
        })?;
        for p in paths.iter().filter(|p| p.exists()) {
            let _ = w.watch(p, RecursiveMode::Recursive);
        }
        Ok(FsWatcher { _watcher: w, rx })
    }

    /// Whether anything changed since the last call. Never blocks.
    pub fn changed(&self) -> bool {
        let mut any = false;
        while self.rx.try_recv().is_ok() {
            any = true;
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn fs_change_is_seen() {
        let d = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(d.path()).unwrap();
        let w = FsWatcher::new(std::slice::from_ref(&dir)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        w.changed();
        std::fs::write(dir.join("new.txt"), "x").unwrap();
        let mut seen = false;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            if w.changed() {
                seen = true;
                break;
            }
        }
        assert!(seen);
    }
}
