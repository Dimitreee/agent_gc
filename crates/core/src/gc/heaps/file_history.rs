//! Claude Code's per-session edit history: `file-history/<session>/<file>@vN`,
//! the snapshots `/rewind` restores. A session's history is garbage once its
//! transcript is gone (the session can no longer be resumed or rewound).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use crate::cleanup::{children, newest_mtime, size_of};
use crate::gc::graveyard::TTL_FILES;
use crate::gc::heaps::quarantine_or_trash;
use crate::gc::{Freed, Generation, Heap, Intrinsic, Object, Policy, ReclaimEnv, Snapshot};
use crate::model::GarbageKind;

pub struct FileHistoryHeap {
    pub config_dir: PathBuf,
}

impl FileHistoryHeap {
    /// Session ids that still have a transcript in some project: one
    /// listing of the projects for all sessions, not one per session.
    fn transcripts(&self) -> std::collections::HashSet<String> {
        children(&self.config_dir.join("projects"))
            .iter()
            .filter_map(|p| std::fs::read_dir(p).ok())
            .flatten()
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.strip_suffix(".jsonl").map(String::from)
            })
            .collect()
    }

    fn object(&self, dir: &Path, transcripts: &std::collections::HashSet<String>) -> Object {
        let session = dir.file_name().unwrap_or_default().to_string_lossy();
        let live = transcripts.contains(session.as_ref());
        Object {
            kind: GarbageKind::FileHistory,
            id: dir.display().to_string(),
            label: format!("edit history of an ended session · {session}"),
            // A history kept for its session is never sized.
            bytes: if live { 0 } else { size_of(dir) },
            last_touch: newest_mtime(dir),
            anchors: vec![],
            intrinsic: if live {
                Intrinsic::Live("its session can still be resumed".into())
            } else {
                Intrinsic::Garbage
            },
        }
    }
}

impl Heap for FileHistoryHeap {
    fn kind(&self) -> GarbageKind {
        GarbageKind::FileHistory
    }
    fn generation(&self) -> Generation {
        Generation::Old
    }
    fn policy(&self) -> Policy {
        Policy {
            agent_epoch: true,
            ..Policy::new(Duration::from_secs(86400))
        }
    }
    fn enumerate(&self, _: &Snapshot) -> Vec<Object> {
        let transcripts = self.transcripts();
        children(&self.config_dir.join("file-history"))
            .iter()
            .map(|d| self.object(d, &transcripts))
            .collect()
    }
    fn refresh(&self, obj: &Object, _: &Snapshot) -> Option<Object> {
        let p = Path::new(&obj.id);
        p.is_dir().then(|| self.object(p, &self.transcripts()))
    }
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<Freed> {
        quarantine_or_trash(obj, env, TTL_FILES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::testkit::*;
    use std::fs;
    use std::time::SystemTime;

    fn history(cfg: &Path, session: &str, days: u64) -> PathBuf {
        let d = cfg.join("file-history").join(session);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("4bd4e18d55cce4c8@v1"), "x".repeat(500)).unwrap();
        age(&d, days);
        d
    }

    fn transcript(cfg: &Path, session: &str) {
        let p = cfg.join("projects/-code-p");
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join(format!("{session}.jsonl")), "{}").unwrap();
    }

    fn ids(cfg: &Path, s: Snapshot) -> Vec<String> {
        garbage_of(
            FileHistoryHeap {
                config_dir: cfg.into(),
            },
            s,
        )
        .into_iter()
        .map(|g| g.id)
        .collect()
    }

    #[test]
    fn history_of_a_session_without_transcript_is_garbage() {
        let d = tempfile::tempdir().unwrap();
        let gone = history(d.path(), "aaa", 3);
        history(d.path(), "bbb", 3);
        transcript(d.path(), "bbb");
        assert_eq!(ids(d.path(), snap(vec![])), [gone.display().to_string()]);
    }

    #[test]
    fn recent_history_is_kept() {
        let d = tempfile::tempdir().unwrap();
        history(d.path(), "aaa", 0);
        assert!(ids(d.path(), snap(vec![])).is_empty());
    }

    #[test]
    fn history_a_running_agent_may_write_is_kept() {
        let d = tempfile::tempdir().unwrap();
        history(d.path(), "aaa", 3);
        let mut s = snap(vec![]);
        s.agent_starts = vec![SystemTime::now() - Duration::from_secs(4 * 86400)];
        assert!(ids(d.path(), s).is_empty());
    }

    #[test]
    fn history_goes_to_the_graveyard() {
        let d = tempfile::tempdir().unwrap();
        let dir = history(d.path(), "aaa", 3);
        let (store, trash) = store_and_trash(d.path());
        let g = graveyard(d.path());
        let h = FileHistoryHeap {
            config_dir: d.path().into(),
        };
        let s = snap(vec![]);
        let obj = h.enumerate(&s).remove(0);
        let freed = h.reclaim(&obj, &env(&store, &trash, &s, &g)).unwrap();
        assert!(freed.held && freed.bytes >= 500);
        assert!(!dir.exists());
        assert_eq!(g.list().len(), 1);
    }
}
