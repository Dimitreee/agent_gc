//! On-disk state of one watch: `<data root>/watches/<id>/` with `watch.json`,
//! `recorded.json`, `owner` and a `lock` file. Every write goes through a
//! temp file and a rename; every change of a watch runs under its lock.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Watch {
    /// `<claude_pid>-<claude_start>`
    pub id: String,
    pub claude_pid: u32,
    pub claude_start: u64,
    pub cwd: PathBuf,
    pub before: crate::run::files::Before,
    /// Whether `before.caches` was scanned (the hook leaves it to the worker).
    #[serde(default)]
    pub caches_scanned: bool,
    pub sessions: Vec<Session>,
    pub created: DateTime<Utc>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Session {
    pub session_id: String,
    pub n: u32,
    pub ended: bool,
    /// Claude Code's transcript of the session (`transcript_path`), where
    /// the commands typed with `!` are found.
    #[serde(default)]
    pub transcript: Option<PathBuf>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Recorded {
    pub pid: u32,
    pub start: u64,
    pub cwd: Option<PathBuf>,
}

/// An empty watch folder older than this was left by a dead creator.
const STALE_EMPTY: Duration = Duration::from_secs(30);

/// How long a finished watch is kept under `done/`.
const DONE_KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

pub fn watches_dir(data_root: &Path) -> PathBuf {
    data_root.join("watches")
}

pub fn marker(id: &str) -> String {
    format!("w-{id}")
}

pub fn session_marker(id: &str, n: u32) -> String {
    format!("w-{id}/{n}")
}

/// The temp dir of one session of a watch. Its `w-` name never looks like a
/// run id, so run sweeping and another-run checks ignore it.
pub fn temp_dir(run_base: &Path, id: &str, n: u32) -> PathBuf {
    run_base.join(format!("w-{id}-{n}")).join("tmp")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn folder(dir: &Path, id: &str) -> Result<PathBuf> {
    if !valid_id(id) {
        bail!("invalid watch id {id:?}");
    }
    Ok(dir.join(id))
}

/// Write through a temp file in the same folder, then rename.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

struct Lock(#[allow(dead_code)] fs::File);

fn lock(folder: &Path) -> Result<Lock> {
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(folder.join("lock"))
        .with_context(|| format!("open lock in {}", folder.display()))?;
    // SAFETY: flock on a descriptor we own.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        bail!("cannot lock {}", folder.display());
    }
    Ok(Lock(f))
}

fn read_watch(folder: &Path) -> Option<Watch> {
    serde_json::from_slice(&fs::read(folder.join("watch.json")).ok()?).ok()
}

/// Creates the watch atomically (create_dir of its folder) or returns the
/// existing one; bool = created now.
/// A folder with no `watch.json` that is older than `STALE_EMPTY`: left by a
/// creator that died. A younger one is never stale, however long we waited.
fn is_stale(f: &Path) -> bool {
    !f.join("watch.json").exists()
        && fs::metadata(f)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age > STALE_EMPTY)
}

/// Remove a stale folder. Reclaiming is serialised by a lock and re-checks
/// the folder under it, so a fresh folder made by another reclaimer is
/// never removed.
fn reclaim_stale(dir: &Path, f: &Path) -> Result<()> {
    let _lock = lock(dir)?;
    if is_stale(f) {
        let _ = fs::remove_dir_all(f);
    }
    Ok(())
}

pub fn open_or_create(dir: &Path, w: Watch) -> Result<(Watch, bool)> {
    let f = folder(dir, &w.id)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    for attempt in 0..2 {
        match fs::DirBuilder::new().mode(0o700).create(&f) {
            Ok(()) => {
                if let Err(e) = write_json(&f.join("watch.json"), &w) {
                    let _ = fs::remove_dir_all(&f);
                    return Err(e);
                }
                return Ok((w, true));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // The creator may not have written the file yet.
                let mut stale = false;
                for _ in 0..200 {
                    if let Some(existing) = read_watch(&f) {
                        return Ok((existing, false));
                    }
                    if is_stale(&f) {
                        stale = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if stale && attempt == 0 {
                    reclaim_stale(dir, &f)?;
                    continue;
                }
                bail!("watch {} exists but cannot be read", w.id)
            }
            Err(e) => return Err(e).with_context(|| format!("create {}", f.display())),
        }
    }
    bail!("watch {} exists but cannot be read", w.id)
}

/// Records the process that works for the watch in `<watch folder>/owner`
/// (the run owner format: `<pid> <start>`).
pub fn write_owner(dir: &Path, id: &str, pid: u32, start: u64) -> Result<()> {
    write_atomic(
        &folder(dir, id)?.join("owner"),
        format!("{pid} {start}\n").as_bytes(),
    )
}

pub fn read_owner(dir: &Path, id: &str) -> Option<(u32, u64)> {
    crate::run::files::read_owner(&folder(dir, id).ok()?)
}

/// The watch as it is on disk now.
pub fn get(dir: &Path, id: &str) -> Option<Watch> {
    read_watch(&folder(dir, id).ok()?)
}

/// Becomes the watch's owner unless another live process already is;
/// false when it is (that one does the work). Under the watch's lock, so
/// two workers never both own it.
pub fn take_ownership(
    dir: &Path,
    id: &str,
    pid: u32,
    start: u64,
    alive: &dyn Fn(u32, u64) -> bool,
) -> Result<bool> {
    let f = folder(dir, id)?;
    let _lock = lock(&f)?;
    if crate::run::files::read_owner(&f).is_some_and(|(p, s)| (p, s) != (pid, start) && alive(p, s))
    {
        return Ok(false);
    }
    write_atomic(&f.join("owner"), format!("{pid} {start}\n").as_bytes())?;
    Ok(true)
}

/// Fills `before.caches` once, under the lock, with what `scan` returns;
/// a watch already scanned is left as it is. Returns the watch.
pub fn scan_caches_once(
    dir: &Path,
    id: &str,
    scan: impl FnOnce(&Watch) -> std::collections::BTreeSet<PathBuf>,
) -> Result<Watch> {
    update(dir, id, |w| {
        if !w.caches_scanned {
            w.before.caches = scan(w);
            w.caches_scanned = true;
        }
        w.clone()
    })
}

/// Change the watch under its lock; `f` returns what to hand back.
fn update<T>(dir: &Path, id: &str, f: impl FnOnce(&mut Watch) -> T) -> Result<T> {
    let folder = folder(dir, id)?;
    let _lock = lock(&folder)?;
    let mut w = read_watch(&folder).with_context(|| format!("no watch {id}"))?;
    let out = f(&mut w);
    write_json(&folder.join("watch.json"), &w)?;
    Ok(out)
}

/// Adds the session if new (same session_id → same n) and returns it; n is
/// 1 + the highest so far, under a lock file in the watch folder. A session
/// that was ended and is seen again (`/resume`) is open again. A known
/// `transcript` is stored, also on a session seen again.
pub fn add_session(
    dir: &Path,
    id: &str,
    session_id: &str,
    transcript: Option<&Path>,
) -> Result<Session> {
    update(dir, id, |w| {
        if let Some(s) = w.sessions.iter_mut().find(|s| s.session_id == session_id) {
            s.ended = false;
            if let Some(t) = transcript {
                s.transcript = Some(t.to_path_buf());
            }
            return s.clone();
        }
        let n = w.sessions.iter().map(|s| s.n).max().unwrap_or(0) + 1;
        let s = Session {
            session_id: session_id.to_string(),
            n,
            ended: false,
            transcript: transcript.map(Path::to_path_buf),
        };
        w.sessions.push(s.clone());
        s
    })
}

pub fn end_session(dir: &Path, id: &str, session_id: &str) -> Result<Option<Session>> {
    update(dir, id, |w| {
        w.sessions
            .iter_mut()
            .find(|s| s.session_id == session_id)
            .map(|s| {
                s.ended = true;
                s.clone()
            })
    })
}

pub fn record(dir: &Path, id: &str, seen: &[Recorded]) -> Result<()> {
    let folder = folder(dir, id)?;
    let _lock = lock(&folder)?;
    let mut all = recorded_in(&folder);
    for r in seen {
        if !all.iter().any(|o| o.pid == r.pid && o.start == r.start) {
            all.push(r.clone());
        } else if r.cwd.is_some() {
            if let Some(o) = all
                .iter_mut()
                .find(|o| o.pid == r.pid && o.start == r.start)
            {
                if o.cwd.is_none() {
                    o.cwd = r.cwd.clone();
                }
            }
        }
    }
    write_json(&folder.join("recorded.json"), &all)
}

fn recorded_in(folder: &Path) -> Vec<Recorded> {
    fs::read(folder.join("recorded.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn recorded(dir: &Path, id: &str) -> Vec<Recorded> {
    folder(dir, id).map(|f| recorded_in(&f)).unwrap_or_default()
}

/// Unfinished watches; a folder without a readable `watch.json` is skipped.
pub fn list(dir: &Path) -> Vec<Watch> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Watch> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| e.file_name() != "done")
        .filter(|e| !e.path().join("done").exists())
        .filter_map(|e| read_watch(&e.path()))
        .collect();
    out.sort_by(|a, b| a.created.cmp(&b.created).then(a.id.cmp(&b.id)));
    out
}

/// The folder is renamed to `done/<id>`; finished watches older than seven
/// days are removed.
pub fn mark_done(dir: &Path, id: &str) -> Result<()> {
    let f = folder(dir, id)?;
    if !f.is_dir() {
        return Ok(());
    }
    let done = dir.join("done");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&done)?;
    {
        let _lock = lock(&f)?;
        // Writing a file also stamps the folder's modification time.
        write_atomic(&f.join("done"), b"")?;
        let target = done.join(id);
        let _ = fs::remove_dir_all(&target);
        fs::rename(&f, &target)?;
    }
    let now = SystemTime::now();
    for e in fs::read_dir(&done)?.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > DONE_KEEP);
        if old {
            let _ = fs::remove_dir_all(e.path());
        }
    }
    Ok(())
}

/// Moves to `done/` every folder marked done but not moved: its worker
/// died between writing `done` and the rename. `list` hides such a folder.
pub fn move_done(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name != "done"
            && e.file_type().is_ok_and(|t| t.is_dir())
            && e.path().join("done").exists()
        {
            let _ = mark_done(dir, &name);
        }
    }
}

/// "pid:start" of every process recorded by an unfinished watch.
pub fn held_processes(dir: &Path) -> HashSet<String> {
    list(dir)
        .iter()
        .flat_map(|w| recorded(dir, &w.id))
        .map(|r| format!("{}:{}", r.pid, r.start))
        .collect()
}

fn with_deferred<T>(
    dir: &Path,
    f: impl FnOnce(&mut BTreeMap<String, Vec<PathBuf>>) -> T,
) -> Result<T> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let _lock = lock(dir)?;
    let path = dir.join("deferred.json");
    let mut map: BTreeMap<String, Vec<PathBuf>> = fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let out = f(&mut map);
    write_json(&path, &map)?;
    Ok(out)
}

fn canonical(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// A worktree that could not be removed yet because another watch of the
/// project is alive; the last watch to end takes it.
pub fn defer_worktree(dir: &Path, project: &Path, worktree: &Path) -> Result<()> {
    let project = canonical(project);
    with_deferred(dir, |m| {
        let list = m.entry(project.to_string_lossy().into_owned()).or_default();
        if !list.iter().any(|p| p == worktree) {
            list.push(worktree.to_path_buf());
        }
    })
}

/// The worktrees deferred in this project, left in the list: they are
/// forgotten only once decided (`forget_deferred`), so that a worker that
/// dies while deciding loses none.
pub fn deferred(dir: &Path, project: &Path) -> Vec<PathBuf> {
    let project = canonical(project);
    with_deferred(dir, |m| {
        m.get(project.to_string_lossy().as_ref())
            .cloned()
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Removes `decided` from the project's deferred worktrees.
pub fn forget_deferred(dir: &Path, project: &Path, decided: &[PathBuf]) -> Result<()> {
    let project = canonical(project);
    with_deferred(dir, |m| {
        let key = project.to_string_lossy().into_owned();
        if let Some(list) = m.get_mut(&key) {
            list.retain(|p| !decided.contains(p));
            if list.is_empty() {
                m.remove(&key);
            }
        }
    })
}

pub fn take_deferred(dir: &Path, project: &Path) -> Vec<PathBuf> {
    let project = canonical(project);
    with_deferred(dir, |m| {
        m.remove(project.to_string_lossy().as_ref())
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Another unfinished watch in this project whose Claude Code is alive.
pub fn other_live_watch(
    dir: &Path,
    project: &Path,
    me: &str,
    alive: &dyn Fn(u32, u64) -> bool,
) -> bool {
    let project = canonical(project);
    list(dir).iter().any(|w| {
        w.id != me
            && w.before.project.as_deref().map(canonical).as_deref() == Some(project.as_path())
            && alive(w.claude_pid, w.claude_start)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::files::Before;
    use std::collections::BTreeSet;

    fn watch(id: &str, project: Option<&str>) -> Watch {
        let (pid, start) = id.split_once('-').unwrap();
        Watch {
            id: id.to_string(),
            claude_pid: pid.parse().unwrap(),
            claude_start: start.parse().unwrap(),
            cwd: PathBuf::from("/work"),
            before: Before {
                project: project.map(PathBuf::from),
                worktrees: None,
                caches: BTreeSet::new(),
            },
            caches_scanned: false,
            sessions: vec![],
            created: Utc::now(),
        }
    }

    #[test]
    fn names_are_stable() {
        assert_eq!(watches_dir(Path::new("/d")), PathBuf::from("/d/watches"));
        assert_eq!(marker("1-2"), "w-1-2");
        assert_eq!(session_marker("1-2", 3), "w-1-2/3");
        assert!(crate::run::boundary::owns(
            &session_marker("1-2", 3),
            &marker("1-2")
        ));
        assert_eq!(
            temp_dir(Path::new("/r"), "1-2", 3),
            PathBuf::from("/r/w-1-2-3/tmp")
        );
    }

    #[test]
    fn watch_temp_dirs_are_not_run_ids() {
        for (id, n) in [("12345678-99", 1), ("1-2", 1), ("deadbeef-1", 2)] {
            let t = temp_dir(Path::new("/r"), id, n);
            let name = t.parent().unwrap().file_name().unwrap().to_str().unwrap();
            assert!(!crate::run::files::is_run_id(name), "{name}");
        }
    }

    #[test]
    fn open_or_create_twice_gives_one_watch() {
        let d = tempfile::tempdir().unwrap();
        let (a, created) = open_or_create(d.path(), watch("10-20", None)).unwrap();
        assert!(created);
        let mut other = watch("10-20", Some("/p"));
        other.cwd = PathBuf::from("/elsewhere");
        let (b, created) = open_or_create(d.path(), other).unwrap();
        assert!(!created);
        assert_eq!(a, b);
        assert_eq!(list(d.path()).len(), 1);
    }

    #[test]
    fn concurrent_open_or_create_has_one_creator() {
        let d = tempfile::tempdir().unwrap();
        let created: Vec<bool> = std::thread::scope(|s| {
            (0..8)
                .map(|_| s.spawn(|| open_or_create(d.path(), watch("10-20", None)).unwrap().1))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect()
        });
        assert_eq!(created.iter().filter(|c| **c).count(), 1);
    }

    /// A watch.json written before sessions had a transcript still loads.
    #[test]
    fn a_session_without_transcript_key_loads() {
        let s: Session = serde_json::from_str(r#"{"session_id":"x","n":1,"ended":false}"#).unwrap();
        assert_eq!(s.transcript, None);
    }

    #[test]
    fn concurrent_add_session_gives_distinct_numbers() {
        let d = tempfile::tempdir().unwrap();
        open_or_create(d.path(), watch("10-20", None)).unwrap();
        let ns: Vec<(String, u32)> = std::thread::scope(|s| {
            (0..8)
                .map(|i| {
                    let sid = if i % 2 == 0 { "a" } else { "b" };
                    let d = d.path();
                    s.spawn(move || {
                        let s = add_session(d, "10-20", sid, None).unwrap();
                        (s.session_id, s.n)
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect()
        });
        let a: BTreeSet<u32> = ns.iter().filter(|(s, _)| s == "a").map(|x| x.1).collect();
        let b: BTreeSet<u32> = ns.iter().filter(|(s, _)| s == "b").map(|x| x.1).collect();
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(
            a.union(&b).copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([1, 2])
        );
        assert_eq!(list(d.path())[0].sessions.len(), 2);
    }

    #[test]
    fn same_session_id_keeps_its_number() {
        let d = tempfile::tempdir().unwrap();
        open_or_create(d.path(), watch("10-20", None)).unwrap();
        let a = add_session(d.path(), "10-20", "x", None).unwrap();
        let b = add_session(d.path(), "10-20", "y", None).unwrap();
        assert_eq!((a.n, b.n), (1, 2));
        assert_eq!(add_session(d.path(), "10-20", "x", None).unwrap().n, 1);
    }

    #[test]
    fn resumed_session_is_open_again() {
        let d = tempfile::tempdir().unwrap();
        open_or_create(d.path(), watch("10-20", None)).unwrap();
        let a = add_session(d.path(), "10-20", "x", None).unwrap();
        let ended = end_session(d.path(), "10-20", "x").unwrap().unwrap();
        assert!(ended.ended);
        assert!(end_session(d.path(), "10-20", "nope").unwrap().is_none());
        let again = add_session(d.path(), "10-20", "x", None).unwrap();
        assert_eq!(again.n, a.n);
        assert!(!again.ended);
        assert!(!list(d.path())[0].sessions[0].ended);
    }

    #[test]
    fn record_merges_and_deduplicates() {
        let d = tempfile::tempdir().unwrap();
        open_or_create(d.path(), watch("10-20", None)).unwrap();
        let r = |pid, cwd: Option<&str>| Recorded {
            pid,
            start: 5,
            cwd: cwd.map(PathBuf::from),
        };
        record(d.path(), "10-20", &[r(1, None), r(2, None)]).unwrap();
        record(d.path(), "10-20", &[r(1, Some("/a")), r(3, None)]).unwrap();
        let got = recorded(d.path(), "10-20");
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].cwd, Some(PathBuf::from("/a")));
    }

    #[test]
    fn held_processes_lists_unfinished_only() {
        let d = tempfile::tempdir().unwrap();
        for id in ["1-1", "2-2"] {
            open_or_create(d.path(), watch(id, None)).unwrap();
        }
        let r = |pid| Recorded {
            pid,
            start: 9,
            cwd: None,
        };
        record(d.path(), "1-1", &[r(100)]).unwrap();
        record(d.path(), "2-2", &[r(200)]).unwrap();
        mark_done(d.path(), "2-2").unwrap();
        assert_eq!(
            held_processes(d.path()),
            HashSet::from(["100:9".to_string()])
        );
        assert!(d.path().join("done/2-2/watch.json").exists());
        assert_eq!(list(d.path()).len(), 1);
    }

    #[test]
    fn old_done_watches_are_pruned() {
        let d = tempfile::tempdir().unwrap();
        open_or_create(d.path(), watch("1-1", None)).unwrap();
        mark_done(d.path(), "1-1").unwrap();
        let old = SystemTime::now() - Duration::from_secs(8 * 24 * 3600);
        fs::File::open(d.path().join("done/1-1"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        open_or_create(d.path(), watch("2-2", None)).unwrap();
        mark_done(d.path(), "2-2").unwrap();
        assert!(!d.path().join("done/1-1").exists());
        assert!(d.path().join("done/2-2").exists());
    }

    #[test]
    fn deferred_is_per_project_and_taken_once() {
        let d = tempfile::tempdir().unwrap();
        defer_worktree(d.path(), Path::new("/p1"), Path::new("/w1")).unwrap();
        defer_worktree(d.path(), Path::new("/p1"), Path::new("/w1")).unwrap();
        defer_worktree(d.path(), Path::new("/p1"), Path::new("/w2")).unwrap();
        defer_worktree(d.path(), Path::new("/p2"), Path::new("/w3")).unwrap();
        assert_eq!(
            take_deferred(d.path(), Path::new("/p1")),
            vec![PathBuf::from("/w1"), PathBuf::from("/w2")]
        );
        assert!(take_deferred(d.path(), Path::new("/p1")).is_empty());
        assert_eq!(take_deferred(d.path(), Path::new("/p2")).len(), 1);
    }

    #[test]
    fn other_live_watch_ignores_other_projects_and_dead_processes() {
        let d = tempfile::tempdir().unwrap();
        open_or_create(d.path(), watch("1-1", Some("/p"))).unwrap();
        open_or_create(d.path(), watch("2-2", Some("/p"))).unwrap();
        open_or_create(d.path(), watch("3-3", Some("/q"))).unwrap();
        let p = Path::new("/p");
        assert!(other_live_watch(d.path(), p, "1-1", &|pid, _| pid == 2));
        assert!(!other_live_watch(d.path(), p, "1-1", &|pid, _| pid == 3));
        assert!(!other_live_watch(d.path(), p, "1-1", &|pid, _| pid == 1));
        assert!(!other_live_watch(d.path(), p, "1-1", &|_, _| false));
    }

    #[test]
    fn corrupt_watch_file_is_skipped_by_list() {
        let d = tempfile::tempdir().unwrap();
        open_or_create(d.path(), watch("1-1", None)).unwrap();
        open_or_create(d.path(), watch("2-2", None)).unwrap();
        fs::write(d.path().join("2-2/watch.json"), "{not json").unwrap();
        fs::create_dir(d.path().join("3-3")).unwrap();
        let ids: Vec<String> = list(d.path()).into_iter().map(|w| w.id).collect();
        assert_eq!(ids, vec!["1-1"]);
    }

    #[test]
    fn owner_uses_the_run_format() {
        let d = tempfile::tempdir().unwrap();
        open_or_create(d.path(), watch("1-1", None)).unwrap();
        write_owner(d.path(), "1-1", 42, 7).unwrap();
        assert_eq!(
            fs::read_to_string(d.path().join("1-1/owner"))
                .unwrap()
                .trim(),
            "42 7"
        );
        assert_eq!(read_owner(d.path(), "1-1"), Some((42, 7)));
    }

    #[test]
    fn bad_ids_are_refused() {
        let d = tempfile::tempdir().unwrap();
        assert!(open_or_create(d.path(), watch("1-1", None)).is_ok());
        let mut w = watch("1-1", None);
        w.id = "../x".into();
        assert!(open_or_create(d.path(), w).is_err());
        assert!(add_session(d.path(), "a/b", "s", None).is_err());
    }

    #[test]
    fn stale_empty_watch_folder_is_replaced() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("1-1");
        fs::create_dir(&f).unwrap();
        let old = SystemTime::now() - Duration::from_secs(120);
        fs::File::open(&f).unwrap().set_modified(old).unwrap();
        let (_, created) = open_or_create(d.path(), watch("1-1", None)).unwrap();
        assert!(created);
        assert_eq!(list(d.path()).len(), 1);
    }

    #[test]
    fn unusable_parent_is_an_error_and_leaves_nothing() {
        let d = tempfile::tempdir().unwrap();
        // Unwritable parent: creating the folder fails, nothing is left.
        let mut w = watch("1-1", None);
        w.id = "1-1".into();
        let blocked = d.path().join("file");
        fs::write(&blocked, "x").unwrap();
        assert!(open_or_create(&blocked, w).is_err());
        assert!(!blocked.join("1-1").exists());
    }

    #[test]
    fn project_paths_match_through_a_symlink() {
        let d = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(d.path()).unwrap().join("proj");
        fs::create_dir(&real).unwrap();
        let link = real.parent().unwrap().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let w = d.path().join("watches");
        open_or_create(&w, watch("1-1", Some(real.to_str().unwrap()))).unwrap();
        open_or_create(&w, watch("2-2", Some(real.to_str().unwrap()))).unwrap();
        assert!(other_live_watch(&w, &link, "1-1", &|pid, _| pid == 2));
        defer_worktree(&w, &link, Path::new("/wt")).unwrap();
        assert_eq!(take_deferred(&w, &real), vec![PathBuf::from("/wt")]);
    }

    #[test]
    fn mark_done_twice_is_ok() {
        let d = tempfile::tempdir().unwrap();
        open_or_create(d.path(), watch("1-1", None)).unwrap();
        mark_done(d.path(), "1-1").unwrap();
        mark_done(d.path(), "1-1").unwrap();
        mark_done(d.path(), "9-9").unwrap();
        // A folder with a `done` file (crash before the rename) is not listed.
        open_or_create(d.path(), watch("3-3", None)).unwrap();
        fs::write(d.path().join("3-3/done"), "").unwrap();
        assert!(list(d.path()).is_empty());
    }

    #[test]
    fn young_empty_watch_folder_is_left_alone() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("1-1");
        fs::create_dir(&f).unwrap();
        assert!(open_or_create(d.path(), watch("1-1", None)).is_err());
        assert!(f.is_dir());
    }

    #[test]
    fn concurrent_stale_reclaim_creates_once() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("1-1");
        fs::create_dir(&f).unwrap();
        let old = SystemTime::now() - Duration::from_secs(120);
        fs::File::open(&f).unwrap().set_modified(old).unwrap();
        let got: Vec<(Watch, bool)> = std::thread::scope(|s| {
            (0..8)
                .map(|_| s.spawn(|| open_or_create(d.path(), watch("1-1", None)).unwrap()))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect()
        });
        assert_eq!(got.iter().filter(|g| g.1).count(), 1);
        assert!(got.iter().all(|g| g.0.id == "1-1"));
        assert_eq!(list(d.path()).len(), 1);
    }
}
