//! Git worktrees of the user's repositories: merged and idle ones, and the
//! records of worktrees whose directory is already gone.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Result;

use crate::cleanup::size_of;
use crate::gc::graveyard::TTL_FILES;
use crate::gc::heaps::quarantine;
use crate::gc::{
    canonical_lenient, Anchor, Freed, Generation, Heap, Intrinsic, Object, Policy, ReclaimEnv,
    Snapshot,
};
use crate::model::GarbageKind;
use crate::store::JournalEntry;
use crate::worktrees::{default_ref, is_disposable, last_activity, list, Worktree, WORKTREE_IDLE};

fn journal(env: &ReclaimEnv, target: &str, bytes: u64) -> Result<()> {
    env.store.journal(
        &JournalEntry::new("worktree", target)
            .bytes(bytes)
            .label(format!("worktree · {target}")),
    )
}

/// Linked worktrees that are clean, fully merged into the default branch and
/// idle. Main, locked and already-missing worktrees are never objects here.
pub struct WorktreeHeap {
    pub repo: PathBuf,
}

impl WorktreeHeap {
    fn repo(&self) -> PathBuf {
        canonical_lenient(&self.repo)
    }

    fn object(&self, w: &Worktree, default: Option<&str>) -> Object {
        // Three stats first. Used within `WORKTREE_IDLE`: kept on time alone,
        // so `git status` over the whole checkout and a walk of every file
        // for its size would go unused (the same as for temp dirs).
        let last_touch = last_activity(&w.path);
        let recent = last_touch.is_some_and(|t| {
            SystemTime::now()
                .duration_since(t)
                .is_ok_and(|age| age < WORKTREE_IDLE)
        });
        let intrinsic = match default {
            _ if recent => Intrinsic::Garbage, // judged "recently used"
            None => Intrinsic::Unknown("no default branch".into()),
            Some(d) if is_disposable(&w.path, d) => Intrinsic::Garbage,
            Some(d) => Intrinsic::Live(format!("has work that is not in {d}")),
        };
        Object {
            kind: GarbageKind::Worktree,
            id: w.path.display().to_string(),
            label: format!("merged worktree · {}", w.path.display()),
            // Sized only when it may go.
            bytes: if !recent && intrinsic == Intrinsic::Garbage {
                size_of(&w.path)
            } else {
                0
            },
            last_touch,
            anchors: vec![Anchor::Path(w.path.clone())],
            intrinsic,
        }
    }

    fn candidates(&self) -> Vec<Worktree> {
        list(&self.repo())
            .into_iter()
            .filter(|w| !w.main && !w.prunable && !w.locked)
            .collect()
    }
}

impl Heap for WorktreeHeap {
    fn kind(&self) -> GarbageKind {
        GarbageKind::Worktree
    }
    fn generation(&self) -> Generation {
        Generation::Old
    }
    fn policy(&self) -> Policy {
        Policy::new(WORKTREE_IDLE)
    }
    fn enumerate(&self, _: &Snapshot) -> Vec<Object> {
        let default = default_ref(&self.repo());
        self.candidates()
            .iter()
            .map(|w| self.object(w, default.as_deref()))
            .collect()
    }
    fn refresh(&self, obj: &Object, _: &Snapshot) -> Option<Object> {
        let w = self
            .candidates()
            .into_iter()
            .find(|w| w.path.display().to_string() == obj.id)?;
        Some(self.object(&w, default_ref(&self.repo()).as_deref()))
    }
    /// Into the graveyard, not `git worktree remove`: ignored files (.env,
    /// local data) stay recoverable, and the worktree is locked while it is
    /// there, so no prune drops its record and a restored worktree is whole.
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<Freed> {
        let repo = self.repo();
        quarantine(obj, env, TTL_FILES, std::slice::from_ref(&repo), || {
            let path = Path::new(&obj.id);
            let bytes = size_of(path);
            env.trasher.trash(path)?;
            crate::worktrees::prune_records_under(&repo, path)?;
            journal(env, &obj.id, bytes)?;
            Ok(Freed::now(bytes))
        })
    }
}

/// `git worktree prune` for a repository whose worktree records point at
/// directories that no longer exist.
pub struct WorktreeRecordsHeap {
    pub repo: PathBuf,
}

impl WorktreeRecordsHeap {
    fn object(&self) -> Option<Object> {
        let repo = canonical_lenient(&self.repo);
        list(&repo)
            .iter()
            .any(|w| w.prunable && !w.locked)
            .then(|| Object {
                kind: GarbageKind::WorktreePrune,
                id: repo.display().to_string(),
                label: format!("stale worktree records · {}", repo.display()),
                bytes: 0,
                last_touch: None,
                anchors: vec![],
                intrinsic: Intrinsic::Garbage,
            })
    }
}

impl Heap for WorktreeRecordsHeap {
    fn kind(&self) -> GarbageKind {
        GarbageKind::WorktreePrune
    }
    fn generation(&self) -> Generation {
        Generation::Old
    }
    fn policy(&self) -> Policy {
        Policy::new(std::time::Duration::ZERO)
    }
    fn enumerate(&self, _: &Snapshot) -> Vec<Object> {
        self.object().into_iter().collect()
    }
    fn refresh(&self, _: &Object, _: &Snapshot) -> Option<Object> {
        self.object()
    }
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<Freed> {
        crate::worktrees::prune_deleted_records(Path::new(&obj.id))?;
        journal(env, &obj.id, 0)?;
        Ok(Freed::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::testkit::{garbage_of, snap};
    use crate::gc::Collector;
    use crate::model::GarbageItem;
    use crate::store::Store;
    use crate::worktrees::protected_paths;
    use crate::worktrees::tests::{age_worktree, canon, repo, run, MoveTrash};
    use std::fs;

    fn garbage_with(repo: &Path, live: Vec<PathBuf>) -> Vec<GarbageItem> {
        let mut out = garbage_of(
            WorktreeRecordsHeap { repo: repo.into() },
            snap(live.clone()),
        );
        out.extend(garbage_of(WorktreeHeap { repo: repo.into() }, snap(live)));
        out
    }

    fn garbage(repo: &Path) -> Vec<GarbageItem> {
        garbage_with(repo, vec![])
    }

    fn ids(items: &[GarbageItem], kind: GarbageKind) -> Vec<String> {
        items
            .iter()
            .filter(|i| i.kind == kind)
            .map(|i| i.id.clone())
            .collect()
    }

    /// Run the real collector over both heaps of `repo`.
    fn collect(repo: &Path, store: &Store, trash: &MoveTrash) -> crate::engine::CleanedSummary {
        let c = Collector {
            heaps: vec![
                Box::new(WorktreeRecordsHeap { repo: repo.into() }),
                Box::new(WorktreeHeap { repo: repo.into() }),
            ],
            store,
        };
        let g = crate::gc::testkit::graveyard(store.root());
        c.collect(None, snap(vec![]), trash, &crate::gc::testkit::NoProcs, &g)
    }

    #[test]
    fn fresh_worktree_is_kept() {
        let (_d, repo, _wt) = repo();
        assert!(ids(&garbage(&repo), GarbageKind::Worktree).is_empty());
    }

    #[test]
    fn worktree_with_live_cwd_is_kept() {
        let (_d, repo, wt) = repo();
        age_worktree(&wt, 4);
        assert!(!ids(&garbage(&repo), GarbageKind::Worktree).is_empty());
        assert!(ids(
            &garbage_with(&repo, vec![wt.join("src")]),
            GarbageKind::Worktree
        )
        .is_empty());
    }

    #[test]
    fn merged_clean_worktree_is_garbage() {
        let (_d, repo, wt) = repo();
        age_worktree(&wt, 4);
        let items = garbage(&repo);
        assert_eq!(ids(&items, GarbageKind::Worktree), [canon(&wt)]);
        assert!(items[0].auto);
    }

    #[test]
    fn worktree_with_untracked_files_is_kept() {
        let (_d, repo, wt) = repo();
        fs::write(wt.join("new.txt"), "work").unwrap();
        assert!(ids(&garbage(&repo), GarbageKind::Worktree).is_empty());
        assert_eq!(
            protected_paths(&[repo])
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>(),
            [canon(&wt)]
        );
    }

    #[test]
    fn merged_then_new_commit_is_kept() {
        let (_d, repo, wt) = repo();
        fs::write(wt.join("b.txt"), "b").unwrap();
        run(&wt, &["add", "."]);
        run(&wt, &["commit", "-qm", "b"]);
        assert!(ids(&garbage(&repo), GarbageKind::Worktree).is_empty());
    }

    #[test]
    fn missing_dir_is_prunable() {
        let (d, repo, wt) = repo();
        fs::remove_dir_all(&wt).unwrap();
        let items = garbage(&repo);
        assert_eq!(ids(&items, GarbageKind::WorktreePrune), [canon(&repo)]);
        let store = Store::open(d.path().join("gc")).unwrap();
        let s = collect(&repo, &store, &MoveTrash(d.path().join(".trash")));
        assert!(s.errors.is_empty(), "{s:?}");
        assert_eq!(list(&repo).len(), 1);
    }

    #[test]
    fn main_worktree_is_never_garbage() {
        let (_d, repo, wt) = repo();
        run(&repo, &["worktree", "remove", wt.to_str().unwrap()]);
        assert!(garbage(&repo).is_empty());
    }

    #[test]
    fn work_appearing_before_reclaim_keeps_the_worktree() {
        let (d, repo, wt) = repo();
        let store = Store::open(d.path().join("gc")).unwrap();
        age_worktree(&wt, 4);
        let h = WorktreeHeap { repo: repo.clone() };
        let s = snap(vec![]);
        let obj = h.enumerate(&s).remove(0);
        assert_eq!(
            crate::gc::mark(&obj, &h.policy(), &s, None),
            crate::gc::Verdict::Dead
        );
        // Work appears between scan and reclaim: the barrier sees it.
        fs::write(wt.join("late.txt"), "late").unwrap();
        let now = h.refresh(&obj, &s).unwrap();
        assert_ne!(
            crate::gc::mark(&now, &h.policy(), &s, None),
            crate::gc::Verdict::Dead
        );
        let trash = MoveTrash(d.path().join(".trash"));
        collect(&repo, &store, &trash);
        assert!(wt.join("late.txt").exists());
        fs::remove_file(wt.join("late.txt")).unwrap();
        age_worktree(&wt, 4);
        let summary = collect(&repo, &store, &trash);
        assert_eq!(summary.worktrees, 1, "{summary:?}");
        assert!(!wt.exists());
        // In the graveyard: the record stays until the entry expires.
        assert_eq!(list(&repo).len(), 2);
    }
}
