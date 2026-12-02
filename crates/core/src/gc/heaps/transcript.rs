//! Session transcripts older than the installation's `cleanupPeriodDays`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use crate::claude::sources::read_json;
use crate::cleanup::DEFAULT_CLEANUP_PERIOD_DAYS;
use crate::gc::graveyard::TTL_FILES;
use crate::gc::heaps::quarantine_or_trash;
use crate::gc::{Freed, Generation, Heap, Intrinsic, Object, Policy, ReclaimEnv, Snapshot};
use crate::model::GarbageKind;

pub struct TranscriptHeap {
    pub config_dir: PathBuf,
}

impl TranscriptHeap {
    fn object(path: &Path) -> Object {
        // A transcript is one file: one stat gives size and time.
        let meta = std::fs::symlink_metadata(path).ok();
        Object {
            kind: GarbageKind::Transcript,
            id: path.display().to_string(),
            label: format!(
                "old transcript · {}",
                path.file_name().unwrap_or_default().to_string_lossy()
            ),
            bytes: meta.as_ref().map_or(0, |m| m.len()),
            last_touch: meta.and_then(|m| m.modified().ok()),
            anchors: vec![],
            intrinsic: Intrinsic::Garbage,
        }
    }
}

impl Heap for TranscriptHeap {
    fn kind(&self) -> GarbageKind {
        GarbageKind::Transcript
    }
    fn generation(&self) -> Generation {
        Generation::Old
    }
    /// The installation's own `cleanupPeriodDays`, never less than a day; a
    /// running session may still write any transcript touched after it started.
    fn policy(&self) -> Policy {
        let days = read_json(&self.config_dir.join("settings.json"))["cleanupPeriodDays"]
            .as_u64()
            .unwrap_or(DEFAULT_CLEANUP_PERIOD_DAYS)
            .max(1);
        Policy {
            agent_epoch: true,
            ..Policy::new(Duration::from_secs(days * 86400))
        }
    }
    fn enumerate(&self, _: &Snapshot) -> Vec<Object> {
        crate::claude::measure::transcripts(&self.config_dir)
            .iter()
            .map(|p| Self::object(p))
            .collect()
    }
    fn refresh(&self, obj: &Object, _: &Snapshot) -> Option<Object> {
        let p = Path::new(&obj.id);
        p.is_file().then(|| Self::object(p))
    }
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<Freed> {
        quarantine_or_trash(obj, env, TTL_FILES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleanup::tests::set_mtime;
    use crate::gc::testkit::*;
    use std::fs;
    use std::time::SystemTime;

    #[test]
    fn transcript_of_a_live_session_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let cfg = root.path().join("cfg");
        fs::create_dir_all(cfg.join("projects/p")).unwrap();
        fs::write(cfg.join("settings.json"), r#"{"cleanupPeriodDays": 0}"#).unwrap();
        for (name, hours) in [
            ("today.jsonl", 2),
            ("old.jsonl", 72),
            ("during-live.jsonl", 30),
        ] {
            let f = cfg.join("projects/p").join(name);
            fs::write(&f, "{}").unwrap();
            set_mtime(&f, SystemTime::now() - Duration::from_secs(hours * 3600));
        }
        let mut s = snap(vec![]);
        // An agent started 40 hours ago may still be writing during-live.jsonl.
        s.agent_starts = vec![SystemTime::now() - Duration::from_secs(40 * 3600)];
        let items = garbage_of(TranscriptHeap { config_dir: cfg }, s);
        let names: Vec<_> = items
            .iter()
            .map(|g| {
                Path::new(&g.id)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            })
            .collect();
        assert_eq!(names, ["old.jsonl"]);
    }

    #[test]
    fn transcript_respects_cleanup_period_days() {
        let root = tempfile::tempdir().unwrap();
        let cfg = root.path().join("cfg");
        fs::create_dir_all(cfg.join("projects/p")).unwrap();
        fs::write(cfg.join("settings.json"), r#"{"cleanupPeriodDays": 10}"#).unwrap();
        for (name, days) in [("old.jsonl", 11), ("new.jsonl", 9)] {
            fs::write(cfg.join("projects/p").join(name), "{}").unwrap();
            age(&cfg.join("projects/p").join(name), days);
        }
        let items = garbage_of(TranscriptHeap { config_dir: cfg }, snap(vec![]));
        assert_eq!(items.len(), 1);
        assert!(items[0].id.ends_with("old.jsonl"));
        assert!(items[0].auto);
    }

    #[test]
    fn transcript_reclaim_quarantines_or_trashes() {
        let root = tempfile::tempdir().unwrap();
        let (store, trash) = store_and_trash(root.path());
        let file = root.path().join("old.jsonl");
        fs::write(&file, "12345").unwrap();
        let s = snap(vec![]);
        let h = TranscriptHeap {
            config_dir: root.path().into(),
        };
        let g = graveyard(root.path());
        let obj = TranscriptHeap::object(&file);
        assert_eq!(
            h.reclaim(&obj, &env(&store, &trash, &s, &g)).unwrap(),
            Freed::held(5)
        );
        assert!(!file.exists());
        assert_eq!(g.list().len(), 1);
        assert!(trash.0.borrow().is_empty());
        // On another filesystem: to the system trash instead.
        fs::write(&file, "12345").unwrap();
        let far = crate::gc::graveyard::Graveyard::cross_device(root.path().join("graveyard"));
        assert_eq!(
            h.reclaim(&obj, &env(&store, &trash, &s, &far)).unwrap(),
            Freed::now(5)
        );
        assert_eq!(*trash.0.borrow(), vec![file]);
        let actions: Vec<_> = store
            .journal_since(chrono::Utc::now() - chrono::Duration::minutes(1))
            .into_iter()
            .map(|e| e.action)
            .collect();
        assert_eq!(actions, ["quarantine", "trash"]);
    }
}
