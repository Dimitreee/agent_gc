//! Agent temp session dirs: `<tmp_root>/-<project>/<session>`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Result;

use crate::cleanup::{children, newest_mtime_after, size_of, TMP_IDLE};
use crate::gc::graveyard::TTL_TEMP;
use crate::gc::heaps::quarantine;
use crate::gc::{Anchor, Freed, Generation, Heap, Intrinsic, Object, Policy, ReclaimEnv, Snapshot};
use crate::model::GarbageKind;
use crate::store::JournalEntry;
use crate::worktrees;

pub struct TmpHeap {
    pub root: PathBuf,
}

impl TmpHeap {
    fn object(&self, session: &Path) -> Object {
        let cutoff = SystemTime::now()
            .checked_sub(TMP_IDLE)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let last_touch = newest_mtime_after(session, cutoff);
        // Used within `TMP_IDLE`: kept on time alone, so its size and git
        // state would go unused. A busy session can hold tens of thousands
        // of files, and this runs on every collection and every reschedule.
        let recent = last_touch.is_some_and(|t| t > cutoff);
        Object {
            kind: GarbageKind::TmpDir,
            id: session.display().to_string(),
            label: format!(
                "temp files · {}",
                session.file_name().unwrap_or_default().to_string_lossy()
            ),
            bytes: if recent { 0 } else { size_of(session) },
            last_touch,
            anchors: vec![Anchor::Path(session.to_path_buf())],
            // A temp dir holding git work (a dirty or unmerged worktree, a
            // local repo) is never garbage, whether or not its repo is known.
            intrinsic: if !recent && worktrees::holds_work(session) {
                Intrinsic::Live("holds git work".into())
            } else {
                Intrinsic::Garbage
            },
        }
    }

    /// Claude names per-project dirs after the absolute path ("-Users-me-x");
    /// anything else (bundled-skills, ...) belongs to Claude Code itself.
    fn sessions(&self) -> Vec<PathBuf> {
        if !owned_privately(&self.root) {
            return vec![];
        }
        children(&self.root)
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('-'))
            })
            .flat_map(|project| children(&project))
            .collect()
    }
}

/// The temp root is ours and nobody else can write in it. `/tmp` is shared:
/// another user could create `/tmp/claude-<our uid>` first and fill it, and
/// we would then move their files around and run git in their folders.
fn owned_privately(root: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(root)
        .is_ok_and(|m| m.is_dir() && m.uid() == unsafe { libc::getuid() } && m.mode() & 0o022 == 0)
}

impl Heap for TmpHeap {
    fn kind(&self) -> GarbageKind {
        GarbageKind::TmpDir
    }
    fn generation(&self) -> Generation {
        Generation::Young
    }
    fn policy(&self) -> Policy {
        Policy {
            agent_epoch: true,
            ..Policy::new(TMP_IDLE)
        }
    }
    fn enumerate(&self, _: &Snapshot) -> Vec<Object> {
        self.sessions().iter().map(|s| self.object(s)).collect()
    }
    fn refresh(&self, obj: &Object, _: &Snapshot) -> Option<Object> {
        let path = Path::new(&obj.id);
        (path.is_dir() && !path.is_symlink()).then(|| self.object(path))
    }
    /// Into the graveyard; deleted right away when the disk is low or the
    /// dir is on another filesystem (Linux /tmp on tmpfs).
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<Freed> {
        let delete = || {
            let path = Path::new(&obj.id);
            let bytes = size_of(path);
            fs::remove_dir_all(path)?;
            let _ = worktrees::prune_worktrees_under(path, &env.snap.repos);
            env.store.journal(
                &JournalEntry::new("delete", obj.id.as_str())
                    .bytes(bytes)
                    .label(obj.label.as_str())
                    .detail("deleted at once: disk low or another filesystem"),
            )?;
            Ok(Freed::now(bytes))
        };
        if env.snap.disk_low {
            return delete();
        }
        quarantine(obj, env, TTL_TEMP, &env.snap.repos, delete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::mark::{mark, Verdict};
    use crate::gc::testkit::*;
    use std::time::{Duration, SystemTime};

    fn session(root: &Path, name: &str, days: u64) -> PathBuf {
        let d = root.join("tmp/-Users-me-proj").join(name);
        fs::create_dir_all(d.join("scratchpad")).unwrap();
        fs::write(d.join("scratchpad/out.txt"), "x".repeat(1000)).unwrap();
        age(&d, days);
        d
    }

    fn heap(root: &Path) -> TmpHeap {
        TmpHeap {
            root: root.join("tmp"),
        }
    }

    #[test]
    fn old_tmp_session_is_auto() {
        let root = tempfile::tempdir().unwrap();
        let old = session(root.path(), "old", 4);
        let items = garbage_of(heap(root.path()), snap(vec![]));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, GarbageKind::TmpDir);
        assert_eq!(items[0].id, old.display().to_string());
        assert!(items[0].auto);
        assert!(items[0].bytes >= 1000);
    }

    #[test]
    fn recent_tmp_session_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let d = session(root.path(), "recent", 4);
        fs::write(d.join("scratchpad/new.txt"), "fresh").unwrap();
        session(root.path(), "young", 1);
        assert!(garbage_of(heap(root.path()), snap(vec![])).is_empty());
    }

    #[test]
    fn tmp_session_with_live_cwd_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let d = session(root.path(), "live", 10);
        let items = garbage_of(heap(root.path()), snap(vec![d.join("scratchpad")]));
        assert!(items.is_empty());
    }

    #[test]
    fn group_or_world_writable_tmp_root_is_not_collected() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        session(root.path(), "old", 10);
        let tmp = root.path().join("tmp");
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(garbage_of(heap(root.path()), snap(vec![])).is_empty());
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(garbage_of(heap(root.path()), snap(vec![])).len(), 1);
    }

    #[test]
    fn non_project_tmp_dirs_are_kept() {
        let root = tempfile::tempdir().unwrap();
        let skills = root.path().join("tmp/bundled-skills/2.1.326");
        fs::create_dir_all(&skills).unwrap();
        fs::write(skills.join("SKILL.md"), "x").unwrap();
        age(&root.path().join("tmp/bundled-skills"), 10);
        assert!(garbage_of(heap(root.path()), snap(vec![])).is_empty());
    }

    #[test]
    fn tmp_session_touched_after_live_agent_started_is_kept() {
        let root = tempfile::tempdir().unwrap();
        session(root.path(), "four-days", 4);
        session(root.path(), "ten-days", 10);
        let mut s = snap(vec![]);
        // An agent running for five days may still own the four-day-old dir.
        s.agent_starts = vec![SystemTime::now() - Duration::from_secs(5 * 86400)];
        let items = garbage_of(heap(root.path()), s);
        assert_eq!(items.len(), 1);
        assert!(items[0].id.ends_with("ten-days"));
    }

    #[test]
    fn next_due_is_when_the_youngest_tmp_dir_turns_three_days() {
        let root = tempfile::tempdir().unwrap();
        session(root.path(), "old", 10);
        let young = session(root.path(), "young", 1);
        let touched = crate::cleanup::newest_mtime(&young).unwrap();
        let store = crate::store::Store::open(root.path().join("gc")).unwrap();
        let c = crate::gc::Collector {
            heaps: vec![Box::new(heap(root.path()))],
            store: &store,
        };
        assert_eq!(
            c.next_due(&snap(vec![])),
            Some((touched + TMP_IDLE, crate::gc::Generation::Young))
        );
    }

    #[test]
    fn recent_session_is_kept_on_time_without_sizing_or_git() {
        let root = tempfile::tempdir().unwrap();
        let d = session(root.path(), "busy", 1);
        // A busy session: its work would keep it too, but time alone does.
        git_repo(&d.join("scratchpad/clone"));
        // Big enough that the size check below never depends on how much
        // `git init` writes (hook samples vary by git build).
        fs::write(d.join("scratchpad/clone/dirty.txt"), "x".repeat(2000)).unwrap();
        let h = heap(root.path());
        let s = snap(vec![]);
        let obj = h.enumerate(&s).remove(0);
        assert_eq!(obj.bytes, 0, "a recent session is not walked for its size");
        assert_eq!(obj.intrinsic, Intrinsic::Garbage, "nor asked about git");
        assert_eq!(
            mark(&obj, &h.policy(), &s, None),
            Verdict::Live("recently used")
        );
        // Once it is old, the full facts are back: the git work keeps it.
        age(&d, 4);
        let obj = h.refresh(&obj, &s).unwrap();
        assert!(obj.bytes >= 1000);
        assert_ne!(mark(&obj, &h.policy(), &s, None), Verdict::Dead);
    }

    #[test]
    fn tmp_refresh_sees_new_git_work() {
        let root = tempfile::tempdir().unwrap();
        let dir = session(root.path(), "has-repo", 5);
        let h = heap(root.path());
        let s = snap(vec![]);
        let obj = h.enumerate(&s).remove(0);
        assert_eq!(mark(&obj, &h.policy(), &s, None), Verdict::Dead);
        // Between the scan and the action, someone cloned a repo into it.
        git_repo(&dir.join("scratchpad/clone"));
        let now = h.refresh(&obj, &s).unwrap();
        assert_ne!(mark(&now, &h.policy(), &s, None), Verdict::Dead);
    }

    #[test]
    fn tmp_reclaim_quarantines_and_journals() {
        let root = tempfile::tempdir().unwrap();
        let (store, trash) = store_and_trash(root.path());
        let g = graveyard(root.path());
        let tmp = session(root.path(), "gone", 5);
        let h = heap(root.path());
        let s = snap(vec![]);
        let obj = h.enumerate(&s).remove(0);
        let freed = h.reclaim(&obj, &env(&store, &trash, &s, &g)).unwrap();
        assert!(freed.bytes >= 1000 && freed.held, "{freed:?}");
        assert!(!tmp.exists());
        assert_eq!(g.list().len(), 1);
        let j = store.journal_since(chrono::Utc::now() - chrono::Duration::minutes(1));
        assert_eq!(j.len(), 1);
        assert_eq!(j[0].action, "quarantine");
    }

    #[test]
    fn tmp_is_deleted_right_away_when_disk_is_low() {
        let root = tempfile::tempdir().unwrap();
        let (store, trash) = store_and_trash(root.path());
        let g = graveyard(root.path());
        let tmp = session(root.path(), "gone", 5);
        let h = heap(root.path());
        let mut s = snap(vec![]);
        s.disk_low = true;
        let obj = h.enumerate(&s).remove(0);
        let freed = h.reclaim(&obj, &env(&store, &trash, &s, &g)).unwrap();
        assert!(!tmp.exists());
        assert!(!freed.held && freed.bytes >= 1000);
        assert!(g.list().is_empty());
    }

    #[test]
    fn tmp_on_another_filesystem_is_deleted() {
        let root = tempfile::tempdir().unwrap();
        let (store, trash) = store_and_trash(root.path());
        let g = crate::gc::graveyard::Graveyard::cross_device(root.path().join("graveyard"));
        let tmp = session(root.path(), "gone", 5);
        let h = heap(root.path());
        let s = snap(vec![]);
        let obj = h.enumerate(&s).remove(0);
        h.reclaim(&obj, &env(&store, &trash, &s, &g)).unwrap();
        assert!(!tmp.exists());
        assert!(g.list().is_empty());
        assert!(
            trash.0.borrow().is_empty(),
            "temp files are deleted, not trashed"
        );
        let j = store.journal_since(chrono::Utc::now() - chrono::Duration::minutes(1));
        assert_eq!(j[0].action, "delete");
    }
}
