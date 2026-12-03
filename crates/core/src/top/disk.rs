//! What each live session holds on disk in build caches, for `top`.
//!
//! The same attribution the collector uses ([`crate::artifacts`]). Nothing
//! here walks a directory on the caller's thread: sizes are measured in the
//! background and are unknown until the first measurement arrives.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

use crate::artifacts::{attribute, disk_usage, with_scratchpad, DirsIndex, SessionDirs};

/// How often the sessions' directories are searched for caches.
const LOOK_EVERY: Duration = Duration::from_secs(10);
/// How long a measured size is trusted.
const SIZE_EVERY: Duration = Duration::from_secs(60);

/// What travels to the background thread and back.
#[derive(Default)]
struct State {
    index: DirsIndex,
    sizes: HashMap<PathBuf, (u64, Instant)>,
}

/// One look: bytes per session transcript, and of all caches together.
struct Look {
    by_transcript: HashMap<PathBuf, u64>,
    total: u64,
}

pub struct DiskMeter {
    born: fn(&Path) -> Option<SystemTime>,
    /// `None` while a look runs.
    state: Option<State>,
    tx: Sender<(State, Look)>,
    rx: Receiver<(State, Look)>,
    last: Option<Look>,
    looked: Option<Instant>,
    /// The transcripts the last look was asked about.
    asked: Vec<PathBuf>,
    pub look_every: Duration,
}

fn look(
    state: &mut State,
    transcripts: &[PathBuf],
    tmp_root: &Path,
    home: &Path,
    born: fn(&Path) -> Option<SystemTime>,
) -> Look {
    let sessions: Vec<(PathBuf, SessionDirs)> = transcripts
        .iter()
        .filter_map(|t| Some((t.clone(), with_scratchpad(state.index.get(t)?, tmp_root))))
        .collect();
    let dirs: Vec<SessionDirs> = sessions.iter().map(|(_, s)| s.clone()).collect();
    // Every session asked about is a live one: what is made now is its.
    let open = dirs.iter().map(|s| s.session_id.clone()).collect();
    let found = attribute(&dirs, home, &born, &open);
    let now = Instant::now();
    state
        .sizes
        .retain(|p, _| found.iter().any(|a| a.path == *p));
    let mut by_transcript: HashMap<PathBuf, u64> =
        sessions.iter().map(|(t, _)| (t.clone(), 0)).collect();
    let mut total = 0;
    for a in &found {
        let fresh = state
            .sizes
            .get(&a.path)
            .filter(|(_, at)| now.duration_since(*at) < SIZE_EVERY);
        let bytes = match fresh {
            Some((b, _)) => *b,
            None => {
                let b = disk_usage(&a.path);
                state.sizes.insert(a.path.clone(), (b, now));
                b
            }
        };
        total += bytes;
        for (t, s) in &sessions {
            if a.sessions.contains(&s.session_id) {
                *by_transcript.entry(t.clone()).or_default() += bytes;
            }
        }
    }
    Look {
        by_transcript,
        total,
    }
}

impl DiskMeter {
    pub fn new(born: fn(&Path) -> Option<SystemTime>) -> DiskMeter {
        let (tx, rx) = channel();
        DiskMeter {
            born,
            state: Some(State::default()),
            tx,
            rx,
            last: None,
            looked: None,
            asked: Vec::new(),
            look_every: LOOK_EVERY,
        }
    }

    fn apply(&mut self, (state, look): (State, Look)) {
        self.state = Some(state);
        self.last = Some(look);
        self.looked = Some(Instant::now());
    }

    /// Bytes each session (by transcript; `None` for a row without one)
    /// holds in build caches, and of all their caches together, each cache
    /// once. `None` until measured. Never blocks: starts a look in the
    /// background when the last one is old or the sessions changed.
    pub fn measure(
        &mut self,
        transcripts: &[Option<&Path>],
        tmp_root: &Path,
        home: &Path,
    ) -> (Vec<Option<u64>>, Option<u64>) {
        if let Ok(done) = self.rx.try_recv() {
            self.apply(done);
        }
        let mut wanted: Vec<PathBuf> = transcripts
            .iter()
            .flatten()
            .map(|t| t.to_path_buf())
            .collect();
        wanted.sort();
        wanted.dedup();
        let stale = self.looked.is_none_or(|t| t.elapsed() >= self.look_every);
        if (stale || wanted != self.asked) && self.state.is_some() {
            let mut state = self.state.take().unwrap_or_default();
            self.asked = wanted.clone();
            let (tx, born) = (self.tx.clone(), self.born);
            let (tmp_root, home) = (tmp_root.to_path_buf(), home.to_path_buf());
            std::thread::spawn(move || {
                let l = look(&mut state, &wanted, &tmp_root, &home, born);
                let _ = tx.send((state, l));
            });
        }
        let rows = transcripts
            .iter()
            .map(|t| {
                let t = (*t)?;
                self.last.as_ref()?.by_transcript.get(t).copied()
            })
            .collect();
        (rows, self.last.as_ref().map(|l| l.total))
    }

    /// Waits for the look in flight, at most `limit` (for one-shot output).
    pub fn finish_within(&mut self, limit: Duration) {
        if self.state.is_none() {
            if let Ok(done) = self.rx.recv_timeout(limit) {
                self.apply(done);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::{CACHE_SIGNATURE, CACHE_TAG};
    use std::fs;

    fn born_now(_: &Path) -> Option<SystemTime> {
        Some(SystemTime::now())
    }

    struct World {
        _d: tempfile::TempDir,
        root: PathBuf,
    }

    impl World {
        fn new() -> World {
            let d = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(d.path()).unwrap();
            for sub in ["home", "tmp", "t"] {
                fs::create_dir_all(root.join(sub)).unwrap();
            }
            World { _d: d, root }
        }
        fn transcript(&self, id: &str, cwd: &Path) -> PathBuf {
            let started: chrono::DateTime<chrono::Utc> =
                (SystemTime::now() - Duration::from_secs(3600)).into();
            let p = self.root.join(format!("t/{id}.jsonl"));
            fs::write(
                &p,
                format!(
                    "{{\"cwd\":\"{}\",\"timestamp\":\"{}\"}}\n",
                    cwd.display(),
                    started.to_rfc3339()
                ),
            )
            .unwrap();
            p
        }
        fn cache(&self, dir: &Path, bytes: usize) {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join(CACHE_TAG), format!("{CACHE_SIGNATURE}\n")).unwrap();
            fs::write(dir.join("blob"), vec![0u8; bytes]).unwrap();
        }
        fn measure(
            &self,
            m: &mut DiskMeter,
            ts: &[Option<&Path>],
        ) -> (Vec<Option<u64>>, Option<u64>) {
            m.measure(ts, &self.root.join("tmp"), &self.root.join("home"))
        }
    }

    #[test]
    fn disk_is_unknown_until_measured_then_the_sessions_caches() {
        let w = World::new();
        let wt = w.root.join("wt");
        w.cache(&wt.join("target"), 5000);
        let t = w.transcript("s1", &wt);
        let mut m = DiskMeter::new(born_now);
        let (rows, total) = w.measure(&mut m, &[Some(&t)]);
        assert_eq!((rows, total), (vec![None], None));
        m.finish_within(Duration::from_secs(5));
        let (rows, total) = w.measure(&mut m, &[Some(&t)]);
        let size = rows[0].unwrap();
        assert!((5000..50_000).contains(&size), "{size}");
        assert_eq!(total, Some(size));
    }

    #[test]
    fn shared_cache_counts_once_in_the_total() {
        let w = World::new();
        let wt = w.root.join("wt");
        w.cache(&wt.join("target"), 5000);
        let (a, b) = (w.transcript("a", &wt), w.transcript("b", &wt));
        let mut m = DiskMeter::new(born_now);
        w.measure(&mut m, &[Some(&a), Some(&b)]);
        m.finish_within(Duration::from_secs(5));
        let (rows, total) = w.measure(&mut m, &[Some(&a), Some(&b)]);
        assert_eq!(rows[0], rows[1]);
        assert_eq!(total, rows[0]);
        assert!(total.unwrap() >= 5000);
    }

    #[test]
    fn a_session_without_caches_holds_nothing_and_no_transcript_is_unknown() {
        let w = World::new();
        let wt = w.root.join("wt");
        fs::create_dir_all(&wt).unwrap();
        let t = w.transcript("s1", &wt);
        let mut m = DiskMeter::new(born_now);
        w.measure(&mut m, &[Some(&t), None]);
        m.finish_within(Duration::from_secs(5));
        let (rows, total) = w.measure(&mut m, &[Some(&t), None]);
        assert_eq!(rows, vec![Some(0), None]);
        assert_eq!(total, Some(0));
    }

    #[test]
    fn a_cache_made_later_shows_up_after_the_next_look() {
        let w = World::new();
        let wt = w.root.join("wt");
        fs::create_dir_all(&wt).unwrap();
        let t = w.transcript("s1", &wt);
        let mut m = DiskMeter::new(born_now);
        m.look_every = Duration::ZERO;
        w.measure(&mut m, &[Some(&t)]);
        m.finish_within(Duration::from_secs(5));
        w.cache(&wt.join("target"), 5000);
        // This call shows the last look and starts the next one.
        assert_eq!(w.measure(&mut m, &[Some(&t)]).0, vec![Some(0)]);
        m.finish_within(Duration::from_secs(5));
        assert!(w.measure(&mut m, &[Some(&t)]).0[0].unwrap() >= 5000);
    }

    #[test]
    fn a_new_session_is_looked_at_without_waiting() {
        let w = World::new();
        let wt = w.root.join("wt");
        w.cache(&wt.join("target"), 5000);
        let (a, b) = (w.transcript("a", &wt), w.transcript("b", &wt));
        let mut m = DiskMeter::new(born_now);
        w.measure(&mut m, &[Some(&a)]);
        m.finish_within(Duration::from_secs(5));
        assert_eq!(w.measure(&mut m, &[Some(&a), Some(&b)]).0[1], None);
        m.finish_within(Duration::from_secs(5));
        assert!(w.measure(&mut m, &[Some(&a), Some(&b)]).0[1].unwrap() >= 5000);
    }
}
