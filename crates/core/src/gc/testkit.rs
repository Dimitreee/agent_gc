//! Shared test helpers for heaps.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;

use crate::cleanup::Trasher;
use crate::gc::graveyard::Graveyard;
use crate::gc::{canonical_lenient, Collector, Heap, ReclaimEnv, Snapshot};
use crate::model::GarbageItem;
use crate::procs::{Proc, ProcessTable};
use crate::store::Store;

pub struct FakeTrash(pub RefCell<Vec<PathBuf>>);
impl Trasher for FakeTrash {
    fn trash(&self, path: &Path) -> Result<()> {
        self.0.borrow_mut().push(path.to_path_buf());
        Ok(())
    }
}

pub struct NoProcs;
impl ProcessTable for NoProcs {
    fn list(&self) -> Vec<Proc> {
        vec![]
    }
}

/// Ages every entry under `path`. An entry that vanishes during the walk is
/// skipped: on macOS, git can still be creating and removing files under
/// `.git` (fsmonitor cookies, lock files) right after a test's git command.
pub fn age(path: &Path, days: u64) {
    let t = SystemTime::now() - Duration::from_secs(days * 86400);
    for entry in walk(path) {
        match fs::File::open(&entry) {
            Ok(f) => f.set_modified(t).unwrap(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("{}: {e}", entry.display()),
        }
    }
}

fn walk(p: &Path) -> Vec<PathBuf> {
    let mut out = vec![p.to_path_buf()];
    if p.is_dir() && !p.is_symlink() {
        for e in fs::read_dir(p).into_iter().flatten().flatten() {
            out.extend(walk(&e.path()));
        }
    }
    out
}

/// A snapshot taken now with these live working directories.
pub fn snap(live: Vec<PathBuf>) -> Snapshot {
    let mut s = Snapshot::empty(SystemTime::now());
    s.live_cwds = live.iter().map(|p| canonical_lenient(p)).collect();
    s
}

/// The items one heap reports, through the real collector.
pub fn garbage_of(heap: impl Heap + 'static, s: Snapshot) -> Vec<GarbageItem> {
    let d = tempfile::tempdir().unwrap();
    let store = Store::open(d.path().join("gc")).unwrap();
    let c = Collector {
        heaps: vec![Box::new(heap)],
        store: &store,
    };
    c.garbage(&s)
}

pub fn store_and_trash(root: &Path) -> (Store, FakeTrash) {
    (
        Store::open(root.join("gc")).unwrap(),
        FakeTrash(RefCell::new(vec![])),
    )
}

pub fn env<'a>(
    store: &'a Store,
    trash: &'a FakeTrash,
    s: &'a Snapshot,
    graveyard: &'a Graveyard,
) -> ReclaimEnv<'a> {
    ReclaimEnv {
        store,
        trasher: trash,
        procs: &NoProcs,
        snap: s,
        graveyard,
    }
}

pub fn graveyard(root: &Path) -> Graveyard {
    Graveyard::new(root.join("graveyard"))
}

pub fn git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ],
    ] {
        // No fsmonitor daemon or background maintenance: they keep changing
        // `.git` after the command returns.
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
            ])
            .args(args)
            .status()
            .unwrap()
            .success());
    }
}

/// Ids of objects that are dead apart from tenure (as if they had looked
/// dead for a long time already).
pub fn candidates_of(heap: impl Heap, s: Snapshot) -> Vec<String> {
    let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
    let p = heap.policy();
    heap.enumerate(&s)
        .into_iter()
        .filter(|o| crate::gc::mark(o, &p, &s, Some(long_ago)) == crate::gc::Verdict::Dead)
        .map(|o| o.id)
        .collect()
}
