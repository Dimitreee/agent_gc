//! Build caches a session made: garbage once every session that made them
//! has ended. What was there before a session is never listed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use anyhow::Result;

use crate::artifacts::{
    attribute, disk_usage, root_of, with_scratchpad, Artifact, DirsIndex, SessionDirs,
};
use crate::gc::graveyard::TTL_CACHE;
use crate::gc::heaps::quarantine_or_trash;
use crate::gc::{Anchor, Freed, Generation, Heap, Intrinsic, Object, Policy, ReclaimEnv, Snapshot};
use crate::model::GarbageKind;
use crate::procs::Proc;
use crate::top::sessions::read_sessions;

/// The first characters of a session id, as shown to people.
pub fn short_id(id: &str) -> &str {
    id.char_indices().nth(8).map_or(id, |(i, _)| &id[..i])
}

/// Indexes kept for the life of the process, by the file they are saved in:
/// transcripts are read once, then only their new tails.
fn indexes() -> &'static Mutex<HashMap<PathBuf, DirsIndex>> {
    static ALL: OnceLock<Mutex<HashMap<PathBuf, DirsIndex>>> = OnceLock::new();
    ALL.get_or_init(Default::default)
}

/// A measured size is trusted this long: a cache nobody uses does not
/// change, and walking tens of gigabytes on every pass would cost more than
/// the feature saves.
const SIZE_TTL: Duration = Duration::from_secs(24 * 3600);

/// Sizes of dead caches, with when they were measured (seconds since the
/// epoch), saved beside the index so every process shares them.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Sizes {
    sizes: HashMap<PathBuf, (u64, u64)>,
}

fn size_caches() -> &'static Mutex<HashMap<PathBuf, Sizes>> {
    static ALL: OnceLock<Mutex<HashMap<PathBuf, Sizes>>> = OnceLock::new();
    ALL.get_or_init(Default::default)
}

fn epoch_secs(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The size of the cache at `path`, measured at most once per `SIZE_TTL`
/// when there is a place (`file`) to remember it.
fn size_cached(path: &Path, file: Option<&Path>) -> u64 {
    let Some(file) = file else {
        return disk_usage(path);
    };
    let now = epoch_secs(SystemTime::now());
    let fresh = |at: u64| now.saturating_sub(at) < SIZE_TTL.as_secs();
    let mut all = size_caches().lock().unwrap_or_else(|e| e.into_inner());
    let known = all.entry(file.to_path_buf()).or_insert_with(|| {
        std::fs::read(file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    });
    if let Some((bytes, _)) = known.sizes.get(path).filter(|(_, at)| fresh(*at)) {
        return *bytes;
    }
    let bytes = disk_usage(path);
    known.sizes.retain(|_, (_, at)| fresh(*at));
    known.sizes.insert(path.to_path_buf(), (bytes, now));
    if let Ok(json) = serde_json::to_vec(known) {
        let _ = crate::config_edit::write_atomic(file, &json);
    }
    bytes
}

/// Every Claude Code session of these installations with its directories.
pub fn sessions_of(
    config_dirs: &[PathBuf],
    tmp_root: &Path,
    index_path: Option<&Path>,
) -> Vec<(usize, SessionDirs)> {
    let read = |ix: &mut DirsIndex| {
        let mut out = Vec::new();
        let mut live = HashSet::new();
        for (i, dir) in config_dirs.iter().enumerate() {
            for t in crate::claude::measure::transcripts(dir) {
                if let Some(s) = ix.get(&t) {
                    out.push((i, with_scratchpad(s, tmp_root)));
                }
                live.insert(t);
            }
        }
        ix.retain(&live);
        out
    };
    match index_path {
        None => read(&mut DirsIndex::default()),
        Some(path) => {
            let mut all = indexes().lock().unwrap_or_else(|e| e.into_inner());
            let ix = all
                .entry(path.to_path_buf())
                .or_insert_with(|| DirsIndex::load(path));
            let out = read(ix);
            ix.save(path);
            out
        }
    }
}

/// Build caches born in agent sessions. One heap owns the caches in main
/// checkouts (`main_checkout: true`), another the rest.
pub struct BuildCacheHeap {
    /// Claude Code installations.
    pub config_dirs: Vec<PathBuf>,
    pub tmp_root: PathBuf,
    pub home: PathBuf,
    /// Which half of the caches this heap owns: the ones only listed
    /// (anything outside a linked worktree and the sessions' temp
    /// directories), or the ones an agent's session may lose.
    pub listed_only: bool,
    pub auto: bool,
    pub born: fn(&Path) -> Option<SystemTime>,
    /// Where the sessions' directories are remembered between runs.
    pub index_path: Option<PathBuf>,
    /// The last attribution, by the snapshot it was made for: `refresh`
    /// and `reclaim` of the same pass do not search the disk again.
    pub memo: Mutex<Option<(SystemTime, Arc<Found>)>>,
}

pub type Found = (Vec<Artifact>, Running);

/// Live Claude Code sessions, as far as their session files tell.
#[derive(Default)]
pub struct Live {
    pub ids: HashSet<String>,
    /// Where they are now.
    pub cwds: Vec<PathBuf>,
    /// Per installation: it keeps session files at all.
    pub known: Vec<bool>,
    /// A Claude Code process runs that no readable session file accounts
    /// for: which session it is cannot be told.
    pub unmatched: bool,
}

fn is_claude(p: &Proc) -> bool {
    let argv0 = p.cmdline.split_whitespace().next().unwrap_or("");
    p.name == "claude"
        || Path::new(argv0).file_name().is_some_and(|n| n == "claude")
        || p.cmdline.contains("@anthropic-ai/claude-code")
}

pub fn live_sessions(config_dirs: &[PathBuf], procs: &[Proc]) -> Live {
    let mut live = Live::default();
    let mut pids = HashSet::new();
    for dir in config_dirs {
        let sessions = read_sessions(dir, procs);
        live.known.push(sessions.is_some());
        for l in sessions.into_iter().flatten() {
            pids.insert(l.pid);
            live.ids.insert(l.session_id);
            if l.cwd.is_absolute() {
                live.cwds.push(crate::gc::canonical_lenient(&l.cwd));
            }
        }
    }
    // Claude Code runs its own tools (its built-in grep, for one) as child
    // processes with the same name: a process below a known session is
    // that session's helper, not a session of its own.
    let parent: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let under_a_session = |pid: u32| {
        let mut at = pid;
        for _ in 0..32 {
            if pids.contains(&at) {
                return true;
            }
            match parent.get(&at) {
                Some(up) if *up != at => at = *up,
                _ => return false,
            }
        }
        false
    };
    live.unmatched = procs
        .iter()
        .any(|p| is_claude(p) && !under_a_session(p.pid));
    live
}

/// Whether someone is there for the cache at `path`: one of the sessions
/// that made it runs, or a live session is in its checkout (or, outside a
/// repository, in the directory it sits in).
pub fn wanted(
    path: &Path,
    sessions: &[String],
    live_ids: &HashSet<String>,
    live_cwds: &[PathBuf],
) -> bool {
    let root = root_of(path);
    sessions.iter().any(|s| live_ids.contains(s)) || live_cwds.iter().any(|c| c.starts_with(&root))
}

/// Which sessions run, as far as it can be known.
pub struct Running {
    ids: HashSet<String>,
    /// Where live sessions are now.
    cwds: Vec<PathBuf>,
    /// Sessions of installations that keep no session files while some
    /// agent runs: any of them may be that agent's.
    unknown: HashSet<String>,
}

impl BuildCacheHeap {
    fn artifacts(&self, snap: &Snapshot) -> Arc<Found> {
        let mut memo = self.memo.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, found)) = memo.as_ref() {
            if *at == snap.taken_at {
                return found.clone();
            }
        }
        let found = Arc::new(self.look(snap));
        *memo = Some((snap.taken_at, found.clone()));
        found
    }

    fn look(&self, snap: &Snapshot) -> Found {
        let sessions = sessions_of(
            &self.config_dirs,
            &self.tmp_root,
            self.index_path.as_deref(),
        );
        let live = live_sessions(&self.config_dirs, &snap.procs);
        let agent_runs = snap.procs.iter().any(crate::procs::is_agent);
        let mut running = Running {
            ids: live.ids,
            cwds: live.cwds,
            unknown: HashSet::new(),
        };
        for (i, s) in &sessions {
            // No session files while an agent runs, or a Claude Code
            // process no session file accounts for: it may be this session.
            if live.unmatched || (!live.known[*i] && agent_runs) {
                running.unknown.insert(s.session_id.clone());
            }
        }
        // A session that runs, or may run, still owns what is made now.
        let open: HashSet<String> = running.ids.union(&running.unknown).cloned().collect();
        let dirs: Vec<SessionDirs> = sessions.into_iter().map(|(_, s)| s).collect();
        let tmp_root = crate::gc::canonical_lenient(&self.tmp_root);
        let mut found = attribute(&dirs, &self.home, &self.born, &open);
        found.retain(|a| {
            let agents_own = a.linked_worktree || a.path.starts_with(&tmp_root);
            agents_own != self.listed_only
        });
        (found, running)
    }

    fn sizes_file(&self) -> Option<PathBuf> {
        self.index_path
            .as_ref()
            .map(|p| p.with_file_name("cache_sizes.json"))
    }

    fn object(&self, a: &Artifact, running: &Running) -> Object {
        let short: Vec<&str> = a.sessions.iter().map(|s| short_id(s)).collect();
        let intrinsic = if wanted(&a.path, &a.sessions, &running.ids, &running.cwds) {
            Intrinsic::Live("its session runs or an agent works beside it".into())
        } else if a.sessions.iter().any(|s| running.unknown.contains(s)) {
            Intrinsic::Unknown("an agent runs and its session cannot be told".into())
        } else {
            Intrinsic::Garbage
        };
        Object {
            kind: GarbageKind::BuildCache,
            id: a.path.display().to_string(),
            label: format!(
                "build cache · {} · session {}",
                a.path.display(),
                short.join(", ")
            ),
            // Sized only when it may go.
            bytes: if intrinsic == Intrinsic::Garbage {
                size_cached(&a.path, self.sizes_file().as_deref())
            } else {
                0
            },
            last_touch: None,
            anchors: vec![Anchor::Path(root_of(&a.path))],
            intrinsic,
        }
    }
}

impl Heap for BuildCacheHeap {
    fn kind(&self) -> GarbageKind {
        GarbageKind::BuildCache
    }
    fn generation(&self) -> Generation {
        Generation::Young
    }
    fn policy(&self) -> Policy {
        Policy {
            auto: self.auto,
            ..Policy::new(Duration::ZERO)
        }
    }
    fn enumerate(&self, snap: &Snapshot) -> Vec<Object> {
        let found = self.artifacts(snap);
        found.0.iter().map(|a| self.object(a, &found.1)).collect()
    }
    fn refresh(&self, obj: &Object, snap: &Snapshot) -> Option<Object> {
        // Gone, or no longer a cache: nothing to act on.
        if !Path::new(&obj.id)
            .join(crate::artifacts::CACHE_TAG)
            .is_file()
        {
            return None;
        }
        let found = self.artifacts(snap);
        found
            .0
            .iter()
            .find(|a| a.path.display().to_string() == obj.id)
            .map(|a| self.object(a, &found.1))
    }
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<Freed> {
        let found = self.artifacts(env.snap);
        let freed = quarantine_or_trash(obj, env, TTL_CACHE)?;
        if !freed.held {
            return Ok(freed);
        }
        let sessions = found
            .0
            .iter()
            .find(|a| a.path.display().to_string() == obj.id)
            .map(|a| a.sessions.clone())
            .unwrap_or_default();
        if let Some(e) = env.graveyard.list().iter().find(|e| e.original == obj.id) {
            // What it takes on disk, not the sum of file lengths: the
            // graveyard's share of the free space is counted from this.
            env.graveyard.tag_cache(&e.id, &sessions, obj.bytes)?;
        }
        Ok(Freed::held(obj.bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::{CACHE_SIGNATURE, CACHE_TAG};
    use crate::gc::graveyard::TTL_CACHE;
    use crate::gc::testkit::*;
    use crate::gc::Collector;
    use crate::procs::Proc;
    use std::fs;

    /// Born while the session was at work (it started an hour ago).
    fn born_then(_: &Path) -> Option<SystemTime> {
        Some(SystemTime::now() - Duration::from_secs(3590))
    }
    fn born_now(_: &Path) -> Option<SystemTime> {
        Some(SystemTime::now())
    }
    /// Directories named `old…` were there before any session.
    fn born_by_name(p: &Path) -> Option<SystemTime> {
        let old = p
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("old"));
        Some(if old {
            SystemTime::UNIX_EPOCH + Duration::from_secs(1)
        } else {
            SystemTime::now()
        })
    }

    struct World {
        _d: tempfile::TempDir,
        root: PathBuf,
    }

    impl World {
        fn new() -> World {
            let d = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(d.path()).unwrap();
            fs::create_dir_all(root.join("cfg/projects/p")).unwrap();
            fs::create_dir_all(root.join("cfg/sessions")).unwrap();
            fs::create_dir_all(root.join("home")).unwrap();
            fs::create_dir_all(root.join("tmp")).unwrap();
            World { _d: d, root }
        }
        /// A linked worktree (`.git` is a file) the session worked in.
        fn worktree(&self, name: &str) -> PathBuf {
            let w = self.root.join(name);
            fs::create_dir_all(&w).unwrap();
            fs::write(
                w.join(".git"),
                format!("gitdir: /repo/.git/worktrees/{name}\n"),
            )
            .unwrap();
            w
        }
        fn main_checkout(&self, name: &str) -> PathBuf {
            let w = self.root.join(name);
            fs::create_dir_all(w.join(".git")).unwrap();
            w
        }
        fn cache(&self, dir: &Path) -> PathBuf {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join(CACHE_TAG), format!("{CACHE_SIGNATURE}\n")).unwrap();
            fs::write(dir.join("blob"), vec![0u8; 1000]).unwrap();
            dir.to_path_buf()
        }
        /// A session that started an hour ago and worked in `cwd`.
        fn session(&self, id: &str, cwd: &Path) {
            let started: chrono::DateTime<chrono::Utc> =
                (SystemTime::now() - Duration::from_secs(3600)).into();
            fs::write(
                self.root.join(format!("cfg/projects/p/{id}.jsonl")),
                format!(
                    "{{\"cwd\":\"{}\",\"timestamp\":\"{}\"}}\n",
                    cwd.display(),
                    started.to_rfc3339()
                ),
            )
            .unwrap();
        }
        /// The session runs: a session file and its process.
        fn running(&self, id: &str, pid: u32) -> Proc {
            fs::write(
                self.root.join(format!("cfg/sessions/{pid}.json")),
                format!("{{\"pid\":{pid},\"sessionId\":\"{id}\",\"cwd\":\"/elsewhere\"}}"),
            )
            .unwrap();
            Proc {
                pid,
                ppid: 1,
                name: "claude".into(),
                cmdline: "claude".into(),
                start_time: 1,
                cwd: None,
                rss: 0,
                stopped: false,
            }
        }
        fn heap(&self, listed_only: bool, born: fn(&Path) -> Option<SystemTime>) -> BuildCacheHeap {
            BuildCacheHeap {
                config_dirs: vec![self.root.join("cfg")],
                tmp_root: self.root.join("tmp"),
                home: self.root.join("home"),
                listed_only,
                auto: !listed_only,
                born,
                index_path: None,
                memo: Default::default(),
            }
        }
    }

    #[test]
    fn cache_of_an_ended_session_is_garbage() {
        let w = World::new();
        let wt = w.worktree("wt");
        let c = w.cache(&wt.join("target"));
        w.session("s1", &wt);
        let items = garbage_of(w.heap(false, born_then), snap(vec![]));
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].kind, GarbageKind::BuildCache);
        assert_eq!(items[0].id, c.display().to_string());
        assert!(items[0].auto);
        assert!(items[0].bytes >= 1000);
        assert!(
            items[0].label.starts_with("build cache · "),
            "{}",
            items[0].label
        );
        assert!(items[0].label.ends_with("session s1"), "{}", items[0].label);
    }

    #[test]
    fn cache_of_a_running_session_is_kept() {
        let w = World::new();
        let wt = w.worktree("wt");
        w.cache(&wt.join("target"));
        w.session("s1", &wt);
        let mut s = snap(vec![]);
        s.procs = vec![w.running("s1", 4242)];
        assert!(garbage_of(w.heap(false, born_then), s).is_empty());
    }

    #[test]
    fn shared_cache_lives_until_the_last_session_ends() {
        let w = World::new();
        let wt = w.worktree("wt");
        w.cache(&wt.join("target"));
        w.session("s1", &wt);
        w.session("s2", &wt);
        let mut s = snap(vec![]);
        s.procs = vec![w.running("s2", 4242)];
        assert!(garbage_of(w.heap(false, born_then), s).is_empty());
        fs::remove_file(w.root.join("cfg/sessions/4242.json")).unwrap();
        assert_eq!(garbage_of(w.heap(false, born_then), snap(vec![])).len(), 1);
    }

    #[test]
    fn cache_from_before_the_session_is_never_listed() {
        let w = World::new();
        let wt = w.worktree("wt");
        w.cache(&wt.join("old-target"));
        w.session("s1", &wt);
        let heap = w.heap(false, born_by_name);
        assert!(heap.enumerate(&snap(vec![])).is_empty());
    }

    #[test]
    fn a_shell_left_in_the_directory_keeps_the_cache() {
        let w = World::new();
        let wt = w.worktree("wt");
        w.cache(&wt.join("target"));
        w.session("s1", &wt);
        assert!(garbage_of(w.heap(false, born_then), snap(vec![wt.join("src")])).is_empty());
    }

    #[test]
    fn cache_outside_a_worktree_or_scratchpad_is_only_listed() {
        let w = World::new();
        // Not a repository at all, and a submodule of a main checkout.
        let plain = w.root.join("experiments/foo");
        let sub = w.root.join("repo/vendor/sub");
        fs::create_dir_all(w.root.join("repo/.git")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join(".git"), "gitdir: ../../.git/modules/sub\n").unwrap();
        w.cache(&plain.join("target"));
        w.cache(&sub.join("target"));
        w.session("s1", &plain);
        w.session("s2", &sub);
        assert!(garbage_of(w.heap(false, born_then), snap(vec![])).is_empty());
        let listed = garbage_of(w.heap(true, born_then), snap(vec![]));
        assert_eq!(listed.len(), 2, "{listed:?}");
        assert!(listed.iter().all(|i| !i.auto));
    }

    #[test]
    fn a_helper_of_a_live_session_is_not_an_unknown_agent() {
        let w = World::new();
        let wt = w.worktree("wt");
        w.cache(&wt.join("target"));
        w.session("s1", &wt);
        let mut s = snap(vec![]);
        // Another session runs elsewhere; Claude Code runs its own tools
        // (its built-in grep) as child processes named `claude`.
        let parent = w.running("another", 4242);
        let mut child = parent.clone();
        child.pid = 5000;
        child.ppid = 4242;
        child.cmdline = "ugrep -G --hidden pattern".into();
        let mut grandchild = child.clone();
        grandchild.pid = 5001;
        grandchild.ppid = 5000;
        s.procs = vec![parent, child, grandchild];
        assert_eq!(garbage_of(w.heap(false, born_then), s).len(), 1);
    }

    #[test]
    fn a_running_agent_without_a_session_file_keeps_every_cache() {
        let w = World::new();
        let wt = w.worktree("wt");
        w.cache(&wt.join("target"));
        w.session("s1", &wt);
        let mut s = snap(vec![]);
        // `sessions/` exists, but this agent's file there cannot be read.
        let p = w.running("ignored", 9);
        fs::write(w.root.join("cfg/sessions/9.json"), "{ half written").unwrap();
        s.procs = vec![p];
        assert!(garbage_of(w.heap(false, born_then), s).is_empty());
    }

    #[test]
    fn someone_at_the_worktree_root_keeps_a_nested_cache() {
        let w = World::new();
        let wt = w.worktree("wt");
        w.cache(&wt.join("app/src-tauri/target"));
        w.session("s1", &wt);
        // A shell at the root of the worktree.
        assert!(garbage_of(w.heap(false, born_then), snap(vec![wt.clone()])).is_empty());
        // A live session of another id there.
        let mut s = snap(vec![]);
        let p = w.running("another", 4242);
        fs::write(
            w.root.join("cfg/sessions/4242.json"),
            format!(
                "{{\"pid\":4242,\"sessionId\":\"another\",\"cwd\":\"{}\"}}",
                wt.display()
            ),
        )
        .unwrap();
        s.procs = vec![p];
        assert!(garbage_of(w.heap(false, born_then), s).is_empty());
        fs::remove_file(w.root.join("cfg/sessions/4242.json")).unwrap();
        assert_eq!(garbage_of(w.heap(false, born_then), snap(vec![])).len(), 1);
    }

    #[test]
    fn made_after_the_session_ended_is_not_its() {
        let w = World::new();
        let wt = w.worktree("wt");
        w.cache(&wt.join("target"));
        // The session's only line is an hour old; the cache is born now.
        w.session("s1", &wt);
        assert!(w.heap(false, born_now).enumerate(&snap(vec![])).is_empty());
        assert_eq!(w.heap(false, born_then).enumerate(&snap(vec![])).len(), 1);
    }

    #[test]
    fn attribution_is_computed_once_per_snapshot() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn counted(_: &Path) -> Option<SystemTime> {
            CALLS.fetch_add(1, Ordering::SeqCst);
            Some(SystemTime::now() - Duration::from_secs(3590))
        }
        let w = World::new();
        let wt = w.worktree("wt");
        w.cache(&wt.join("target"));
        w.session("s1", &wt);
        let heap = w.heap(false, counted);
        let s = snap(vec![]);
        let objs = heap.enumerate(&s);
        assert_eq!(objs.len(), 1);
        heap.refresh(&objs[0], &s).unwrap();
        heap.refresh(&objs[0], &s).unwrap();
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_live_session_in_the_directory_keeps_the_cache() {
        let w = World::new();
        let wt = w.worktree("wt");
        w.cache(&wt.join("target"));
        w.session("s1", &wt);
        let mut s = snap(vec![]);
        let p = w.running("another", 4242);
        fs::write(
            w.root.join("cfg/sessions/4242.json"),
            format!(
                "{{\"pid\":4242,\"sessionId\":\"another\",\"cwd\":\"{}\"}}",
                wt.join("src").display()
            ),
        )
        .unwrap();
        s.procs = vec![p];
        assert!(garbage_of(w.heap(false, born_then), s).is_empty());
    }

    #[test]
    fn without_session_files_a_running_agent_keeps_every_cache() {
        let w = World::new();
        let wt = w.worktree("wt");
        w.cache(&wt.join("target"));
        w.session("s1", &wt);
        fs::remove_dir_all(w.root.join("cfg/sessions")).unwrap();
        let mut s = snap(vec![]);
        s.procs = vec![Proc {
            pid: 7,
            ppid: 1,
            name: "claude".into(),
            cmdline: "claude".into(),
            start_time: 1,
            cwd: None,
            rss: 0,
            stopped: false,
        }];
        assert!(garbage_of(w.heap(false, born_then), s).is_empty());
        // Nobody runs: the sessions are over.
        assert_eq!(garbage_of(w.heap(false, born_then), snap(vec![])).len(), 1);
    }

    #[test]
    fn main_checkout_cache_is_listed_but_not_automatic() {
        let w = World::new();
        let repo = w.main_checkout("repo");
        w.cache(&repo.join("target"));
        w.session("s1", &repo);
        let items = garbage_of(w.heap(true, born_then), snap(vec![]));
        assert_eq!(items.len(), 1);
        assert!(!items[0].auto);
        assert!(garbage_of(w.heap(false, born_then), snap(vec![])).is_empty());
    }

    #[test]
    fn scratchpad_cache_is_the_sessions() {
        let w = World::new();
        let wt = w.worktree("wt");
        w.session("s1", &wt);
        let c = w.cache(&w.root.join("tmp/proj/s1/scratchpad/target"));
        let items = garbage_of(w.heap(false, born_then), snap(vec![]));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, c.display().to_string());
    }

    #[test]
    fn a_dead_cache_is_sized_once_not_on_every_pass() {
        let w = World::new();
        let wt = w.worktree("wt");
        let c = w.cache(&wt.join("target"));
        w.session("s1", &wt);
        let mut heap = w.heap(false, born_then);
        heap.index_path = Some(w.root.join("data/session_dirs.json"));
        fs::create_dir_all(w.root.join("data")).unwrap();
        let first = heap.enumerate(&snap(vec![]))[0].bytes;
        assert!(first >= 1000);
        fs::write(c.join("more"), vec![1u8; 300_000]).unwrap();
        assert_eq!(heap.enumerate(&snap(vec![]))[0].bytes, first);
        // Another process (the CLI after the daemon) reads the saved sizes.
        assert!(w.root.join("data/cache_sizes.json").exists());
    }

    #[test]
    fn reclaim_quarantines_for_a_day_and_records_the_sessions() {
        let w = World::new();
        let wt = w.worktree("wt");
        let c = w.cache(&wt.join("target"));
        fs::write(c.join("lib"), vec![1u8; 400_000]).unwrap();
        fs::hard_link(c.join("lib"), c.join("lib-again")).unwrap();
        w.session("s1", &wt);
        let (store, trash) = store_and_trash(&w.root);
        let g = graveyard(&w.root);
        let collector = Collector {
            heaps: vec![Box::new(w.heap(false, born_then))],
            store: &store,
        };
        let s = snap(vec![]);
        let summary = collector.collect(None, s, &trash, &NoProcs, &g);
        assert!(summary.errors.is_empty(), "{:?}", summary.errors);
        assert!(!c.exists());
        let entries = g.list();
        assert_eq!(entries.len(), 1);
        let e = &entries[0];
        assert!((400_000..700_000).contains(&e.bytes), "{}", e.bytes);
        assert_eq!(e.kind, GarbageKind::BuildCache);
        assert_eq!(e.original, c.display().to_string());
        assert_eq!(e.sessions, vec!["s1".to_string()]);
        assert_eq!((e.expires - e.at).to_std().unwrap(), TTL_CACHE);
        assert_eq!(TTL_CACHE, Duration::from_secs(24 * 3600));
    }
}
