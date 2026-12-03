//! Quarantine: what was collected automatically stays restorable for a while.
//!
//! Files and directories are moved into `<data>/graveyard/<id>/payload`;
//! processes are suspended (SIGSTOP). After the entry's time is up the
//! payload is deleted or the process ended.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::cleanup::size_of;
use crate::config_edit::write_atomic;
use crate::model::GarbageKind;
use crate::procs::ProcessTable;

/// Temp files are garbage by nature: keep them a day.
pub const TTL_TEMP: Duration = Duration::from_secs(86400);
pub const TTL_FILES: Duration = Duration::from_secs(7 * 86400);
/// A build cache can be rebuilt: a day is for the session that comes back.
pub const TTL_CACHE: Duration = Duration::from_secs(24 * 3600);
pub const TTL_PROCESS: Duration = Duration::from_secs(3600);
/// A switched-off context source can be switched back on for a month.
pub const TTL_SOURCE: Duration = Duration::from_secs(30 * 86400);
/// When disk space is low, files stay at most this long.
pub const TTL_DISK_LOW: Duration = Duration::from_secs(3600);
/// The graveyard may hold at most this share of the free space.
pub const MAX_SHARE_OF_FREE: f64 = 0.10;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: String,
    pub kind: GarbageKind,
    /// Where it was: a path, or "pid:start_time".
    pub original: String,
    pub label: String,
    pub bytes: u64,
    pub at: DateTime<Utc>,
    pub expires: DateTime<Utc>,
    /// Worktrees inside the payload, locked while it is here so that no
    /// `git worktree prune` (ours or git gc's) drops their records.
    #[serde(default)]
    pub locks: Vec<Lock>,
    /// A process the user put back: never taken again while it runs.
    #[serde(default)]
    pub spared: bool,
    /// For a process: pid and start time.
    #[serde(default)]
    pub pid: Option<(u32, u64)>,
    /// For a context source Agent GC switched off: nothing lives on disk,
    /// the entry is the record that lets the user switch it back on.
    #[serde(default)]
    pub source: Option<SourceRef>,
    /// For a build cache: ids of the sessions it was made in.
    #[serde(default)]
    pub sessions: Vec<String>,
}

/// A context source (plugin, skill, MCP server, hook) in an installation.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SourceRef {
    pub install: String,
    pub id: String,
    pub tokens: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Lock {
    pub repo: PathBuf,
    pub worktree: PathBuf,
}

const LOCK_REASON: &str = "agent-gc graveyard";

fn unlock(locks: &[Lock]) {
    for l in locks {
        let _ = crate::worktrees::git(
            &l.repo,
            &["worktree", "unlock", &l.worktree.display().to_string()],
        );
    }
}

/// Lock every unlocked worktree of `repos` at or below `path`.
fn lock_under(path: &Path, repos: &[PathBuf]) -> Vec<Lock> {
    let base = crate::gc::canonical_lenient(path);
    let mut out = Vec::new();
    for repo in repos {
        for w in crate::worktrees::list(repo) {
            if w.main || w.locked || !w.path.starts_with(&base) {
                continue;
            }
            let wt = w.path.display().to_string();
            if crate::worktrees::git(repo, &["worktree", "lock", "--reason", LOCK_REASON, &wt])
                .is_ok()
            {
                out.push(Lock {
                    repo: repo.clone(),
                    worktree: w.path,
                });
            }
        }
    }
    out
}

#[derive(Debug, thiserror::Error)]
pub enum PutError {
    /// The object lives on another filesystem; moving it would mean copying.
    #[error("on another filesystem")]
    CrossDevice,
    #[error(transparent)]
    Io(#[from] anyhow::Error),
}

pub struct Graveyard {
    root: PathBuf,
    same_device: fn(&Path, &Path) -> bool,
}

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn new_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "{nanos:x}-{:x}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn deadline(at: DateTime<Utc>, ttl: Duration) -> DateTime<Utc> {
    at + chrono::Duration::from_std(ttl).unwrap_or(chrono::Duration::days(1))
}

fn exists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

fn remove(p: &Path) -> Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p)?,
        Ok(_) => fs::remove_file(p)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// Free and total bytes of the filesystem holding `path`.
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let block = st.f_frsize as u64;
    Some((st.f_bavail as u64 * block, st.f_blocks as u64 * block))
}

impl Graveyard {
    pub fn new(root: PathBuf) -> Graveyard {
        Graveyard { root, same_device }
    }

    /// A graveyard that sees every object as being on another filesystem.
    #[cfg(test)]
    pub(crate) fn cross_device(root: PathBuf) -> Graveyard {
        Graveyard {
            root,
            same_device: |_, _| false,
        }
    }

    fn dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    fn save(&self, e: &Entry) -> Result<()> {
        write_atomic(
            &self.dir(&e.id).join("manifest.json"),
            &serde_json::to_vec_pretty(e)?,
        )
    }

    fn load(&self, id: &str) -> Result<Entry> {
        if id.is_empty() || id.contains('/') || id.contains("..") {
            bail!("no such entry: {id}");
        }
        let bytes = fs::read(self.dir(id).join("manifest.json"))
            .with_context(|| format!("no such entry: {id}"))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub(crate) fn drop_entry(&self, id: &str) -> Result<()> {
        remove(&self.dir(id))
    }

    /// Move a file or directory into the graveyard. Nothing is moved when
    /// it lives on another filesystem than the graveyard.
    pub fn put_path(
        &self,
        kind: GarbageKind,
        path: &Path,
        label: &str,
        ttl: Duration,
        repos: &[PathBuf],
    ) -> Result<Entry, PutError> {
        fs::create_dir_all(&self.root).map_err(anyhow::Error::from)?;
        if !(self.same_device)(path, &self.root) {
            return Err(PutError::CrossDevice);
        }
        let at = Utc::now();
        let e = Entry {
            id: new_id(),
            kind,
            original: path.display().to_string(),
            label: label.into(),
            bytes: size_of(path),
            at,
            expires: deadline(at, ttl),
            locks: vec![],
            spared: false,
            pid: None,
            source: None,
            sessions: vec![],
        };
        let mut e = e;
        e.locks = lock_under(path, repos);
        let dir = self.dir(&e.id);
        let undo = |e: &Entry| {
            let _ = remove(&dir);
            unlock(&e.locks);
        };
        if let Err(err) = fs::create_dir_all(&dir) {
            undo(&e);
            return Err(anyhow::Error::from(err).into());
        }
        // The manifest first: a payload without one would be lost to restore.
        if let Err(err) = self.save(&e) {
            undo(&e);
            return Err(err.into());
        }
        if let Err(err) = fs::rename(path, dir.join("payload")) {
            undo(&e);
            if err.raw_os_error() == Some(libc::EXDEV) {
                return Err(PutError::CrossDevice);
            }
            return Err(anyhow::Error::from(err)
                .context(format!("moving {}", path.display()))
                .into());
        }
        Ok(e)
    }

    /// Record the sessions a quarantined build cache belongs to.
    pub fn tag_sessions(&self, id: &str, sessions: &[String]) -> Result<()> {
        let mut e = self.load(id)?;
        e.sessions = sessions.to_vec();
        self.save(&e)
    }

    /// Record a quarantined build cache's sessions and what it takes on disk.
    pub fn tag_cache(&self, id: &str, sessions: &[String], bytes: u64) -> Result<()> {
        let mut e = self.load(id)?;
        e.sessions = sessions.to_vec();
        e.bytes = bytes;
        self.save(&e)
    }

    /// Suspend a process; it is ended once the entry expires.
    pub fn put_process(
        &self,
        pid: u32,
        start_time: u64,
        label: &str,
        bytes: u64,
        ttl: Duration,
    ) -> Result<Entry> {
        fs::create_dir_all(&self.root)?;
        let at = Utc::now();
        let e = Entry {
            id: new_id(),
            kind: GarbageKind::OrphanProcess,
            original: format!("{pid}:{start_time}"),
            label: label.into(),
            bytes,
            at,
            expires: deadline(at, ttl),
            locks: vec![],
            spared: false,
            pid: Some((pid, start_time)),
            source: None,
            sessions: vec![],
        };
        fs::create_dir_all(self.dir(&e.id))?;
        self.save(&e)?;
        if !crate::procs::signal(pid, libc::SIGSTOP) {
            let _ = self.drop_entry(&e.id);
            bail!("cannot suspend process {pid}");
        }
        Ok(e)
    }

    /// Record a switched-off context source. Nothing is moved or stopped.
    pub fn put_source(&self, r: SourceRef, label: &str, ttl: Duration) -> Result<Entry> {
        fs::create_dir_all(&self.root)?;
        let at = Utc::now();
        let e = Entry {
            id: new_id(),
            kind: GarbageKind::ContextSource,
            original: format!("source:{}#{}", r.install, r.id),
            label: label.into(),
            bytes: 0,
            at,
            expires: deadline(at, ttl),
            locks: vec![],
            spared: false,
            pid: None,
            source: Some(r),
            sessions: vec![],
        };
        fs::create_dir_all(self.dir(&e.id))?;
        self.save(&e)?;
        Ok(e)
    }

    /// One entry by id, spared or not.
    pub fn get(&self, id: &str) -> Result<Entry> {
        self.load(id)
    }

    /// What can be put back, newest first.
    pub fn list(&self) -> Vec<Entry> {
        self.all().into_iter().filter(|e| !e.spared).collect()
    }

    /// Originals of every entry, spared processes included: none of them
    /// may be collected again.
    pub fn held(&self) -> std::collections::HashSet<String> {
        self.all().into_iter().map(|e| e.original).collect()
    }

    /// When the next entry is due.
    pub fn next_expiry(&self) -> Option<DateTime<Utc>> {
        self.list().iter().map(|e| e.expires).min()
    }

    fn all(&self) -> Vec<Entry> {
        let mut out: Vec<Entry> = fs::read_dir(&self.root)
            .map(|it| {
                it.filter_map(|d| d.ok())
                    .filter_map(|d| self.load(&d.file_name().to_string_lossy()).ok())
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|e| std::cmp::Reverse(e.at));
        out
    }

    /// Put it back where it was. Refuses when something else is there now.
    pub fn restore(&self, id: &str, procs: &dyn ProcessTable) -> Result<Entry> {
        let mut e = self.load(id)?;
        if e.spared {
            bail!("no such entry: {id}");
        }
        if let Some((pid, start)) = e.pid {
            if !procs.alive(pid, start) {
                self.drop_entry(id)?;
                bail!("process {pid} is no longer running");
            }
            crate::procs::signal(pid, libc::SIGCONT);
            // Keep a record so the same process is not taken again.
            e.spared = true;
            self.save(&e)?;
            return Ok(e);
        }
        if e.source.is_some() {
            // Switching it back on in the config is the caller's job; this
            // keeps the record so the collector never takes it again.
            e.spared = true;
            self.save(&e)?;
            return Ok(e);
        }
        let original = Path::new(&e.original);
        if exists(original) {
            bail!("{} exists again; kept in the graveyard", original.display());
        }
        if let Some(parent) = original.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(self.dir(id).join("payload"), original)
            .with_context(|| format!("restoring {}", original.display()))?;
        unlock(&e.locks);
        self.drop_entry(id)?;
        Ok(e)
    }

    /// Finish entries whose time is up: at `expires`, or after
    /// `TTL_DISK_LOW` for files when the disk is low, or build caches and
    /// then the rest, oldest first, while the graveyard holds more than its
    /// share of `free` bytes.
    pub fn expire(
        &self,
        now: DateTime<Utc>,
        disk_low: bool,
        free: Option<u64>,
        procs: &dyn ProcessTable,
    ) -> Vec<(Entry, Result<String>)> {
        let mut entries = self.all();
        // One look at the processes for the whole pass.
        let table = procs.list();
        let running =
            |pid: u32, start: u64| table.iter().any(|p| p.pid == pid && p.start_time == start);
        entries.reverse(); // oldest first
                           // Over the cap, what can be rebuilt goes before what cannot: a build
                           // cache never pushes a worktree or a transcript out.
        entries.sort_by_key(|e| e.kind != GarbageKind::BuildCache);
        let mut held: u64 = entries
            .iter()
            .filter(|e| e.pid.is_none() && e.source.is_none())
            .map(|e| e.bytes)
            .sum();
        let cap = free.map(|f| (f as f64 * MAX_SHARE_OF_FREE) as u64);
        let mut out = Vec::new();
        for e in entries {
            if e.spared && e.source.is_some() {
                continue; // the memory that it must not be collected again
            }
            if e.spared {
                // Dropped once the process it protects is gone.
                let (pid, start) = e.pid.unwrap_or_default();
                if !running(pid, start) {
                    let id = e.id.clone();
                    let r = self
                        .drop_entry(&id)
                        .map(|()| "the process it protected is gone".to_string());
                    out.push((e, r));
                }
                continue;
            }
            let file = e.pid.is_none() && e.source.is_none();
            let due = e.expires <= now
                || (file && disk_low && deadline(e.at, TTL_DISK_LOW) <= now)
                || (file && cap.is_some_and(|c| held > c));
            if !due {
                continue;
            }
            if file {
                held = held.saturating_sub(e.bytes);
            }
            let result = self.finish(&e, &table, procs);
            out.push((e, result));
        }
        out
    }

    /// Finish one entry; the answer says what happened, for the journal.
    fn finish(
        &self,
        e: &Entry,
        table: &[crate::procs::Proc],
        procs: &dyn ProcessTable,
    ) -> Result<String> {
        let note = match e.pid {
            Some((pid, start)) => {
                let same = table.iter().find(|p| p.pid == pid && p.start_time == start);
                // Resumed by someone, or gone: not ours to end any more.
                match same {
                    None => "already gone".to_string(),
                    Some(p) if p.stopped || is_stopped(pid) => end(procs, pid, start).to_string(),
                    Some(_) => "resumed by someone else; left running".to_string(),
                }
            }
            None if e.source.is_some() => "kept switched off; no longer restorable".to_string(),
            None => {
                remove_writable(&self.dir(&e.id).join("payload"))?;
                // Best effort: the repository may be gone by now.
                unlock(&e.locks);
                for l in &e.locks {
                    let _ = crate::worktrees::prune_records_under(&l.repo, &l.worktree);
                }
                "deleted".to_string()
            }
        };
        self.drop_entry(&e.id)?;
        Ok(note)
    }
}

/// Whether `ps` shows the process as stopped (state T). A second opinion
/// for systems where the process table does not report the state.
pub fn is_stopped(pid: u32) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim_start()
                .starts_with('T')
        })
}

/// SIGTERM, wake it so it can handle the signal, then SIGKILL after 5 s.
/// Only the one process is looked at each time, not the whole table.
fn end(procs: &dyn ProcessTable, pid: u32, start: u64) -> &'static str {
    use crate::procs::signal;
    signal(pid, libc::SIGTERM);
    signal(pid, libc::SIGCONT);
    for _ in 0..25 {
        std::thread::sleep(Duration::from_millis(200));
        if !procs.alive(pid, start) {
            return "ended (SIGTERM)";
        }
    }
    if signal(pid, libc::SIGKILL) {
        "killed (SIGKILL after 5 s)"
    } else {
        "could not be killed"
    }
}

/// [`remove`], making read-only directories inside writable first when
/// the first attempt fails (a Go module cache is all 0555): otherwise the
/// payload could never be deleted and would be retried forever.
fn remove_writable(p: &Path) -> Result<()> {
    if remove(p).is_ok() {
        return Ok(());
    }
    fn chmod_dirs(p: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let Ok(m) = fs::symlink_metadata(p) else {
            return;
        };
        if !m.is_dir() {
            return;
        }
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(m.mode() | 0o700));
        if let Ok(it) = fs::read_dir(p) {
            for e in it.flatten() {
                chmod_dirs(&e.path());
            }
        }
    }
    chmod_dirs(p);
    remove(p)
}

fn same_device(path: &Path, root: &Path) -> bool {
    let dev = |p: &Path| fs::symlink_metadata(p).ok().map(|m| m.dev());
    let parent = path.parent().unwrap_or(path);
    matches!((dev(parent), dev(root)), (Some(a), Some(b)) if a == b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procs::SystemProcesses;

    fn yard(d: &Path) -> Graveyard {
        Graveyard::new(d.join("graveyard"))
    }

    fn file(d: &Path, name: &str, body: &str) -> PathBuf {
        let p = d.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
        p
    }

    fn src() -> SourceRef {
        SourceRef {
            install: "claude:~/.claude".into(),
            id: "plugin:x".into(),
            tokens: 900,
        }
    }

    #[test]
    fn source_entry_restores_as_spared_and_stays_held() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let e = g.put_source(src(), "plugin x", TTL_SOURCE).unwrap();
        assert_eq!(e.kind, GarbageKind::ContextSource);
        assert_eq!(g.list().len(), 1);
        let r = g.restore(&e.id, &SystemProcesses).unwrap();
        assert!(r.spared);
        assert!(g.list().is_empty());
        assert!(g.held().contains("source:claude:~/.claude#plugin:x"));
        assert!(g.get(&e.id).unwrap().spared);
    }

    #[test]
    fn spared_source_entry_survives_expiry() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let e = g.put_source(src(), "plugin x", TTL_SOURCE).unwrap();
        g.restore(&e.id, &SystemProcesses).unwrap();
        let now = Utc::now() + chrono::Duration::days(400);
        let done = g.expire(now, true, Some(0), &SystemProcesses);
        assert!(done.is_empty());
        assert!(g.held().contains("source:claude:~/.claude#plugin:x"));
    }

    #[test]
    fn unspared_source_entry_expires_without_touching_disk() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let e = g.put_source(src(), "plugin x", TTL_SOURCE).unwrap();
        assert!(g
            .expire(Utc::now(), true, Some(0), &SystemProcesses)
            .is_empty());
        let done = g.expire(e.expires, false, None, &SystemProcesses);
        assert_eq!(done.len(), 1);
        assert!(done[0].1.is_ok());
        assert!(g.held().is_empty());
    }

    #[test]
    fn put_then_restore_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let dir = d.path().join("session");
        file(&dir, "a/out.txt", "hello");
        let e = g
            .put_path(GarbageKind::TmpDir, &dir, "temp", TTL_TEMP, &[])
            .unwrap();
        assert!(!dir.exists());
        assert_eq!(e.bytes, 5);
        assert_eq!(g.list(), std::slice::from_ref(&e));
        g.restore(&e.id, &SystemProcesses).unwrap();
        assert_eq!(fs::read_to_string(dir.join("a/out.txt")).unwrap(), "hello");
        assert!(g.list().is_empty());
    }

    #[test]
    fn restore_refuses_occupied_path() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let f = file(d.path(), "t.jsonl", "old");
        let e = g
            .put_path(GarbageKind::Transcript, &f, "t", TTL_FILES, &[])
            .unwrap();
        fs::write(&f, "new").unwrap();
        assert!(g.restore(&e.id, &SystemProcesses).is_err());
        assert_eq!(fs::read_to_string(&f).unwrap(), "new");
        assert_eq!(g.list().len(), 1, "entry is kept");
    }

    #[test]
    fn cross_device_falls_back() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let f = file(d.path(), "t.jsonl", "x");
        let g = Graveyard::cross_device(g.root.clone());
        let r = g.put_path(GarbageKind::Transcript, &f, "t", TTL_FILES, &[]);
        assert!(matches!(r, Err(PutError::CrossDevice)));
        assert!(f.exists(), "nothing is moved");
        assert!(g.list().is_empty());
    }

    #[test]
    fn expire_deletes_after_ttl() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let f = file(d.path(), "t.jsonl", "x");
        let e = g
            .put_path(GarbageKind::Transcript, &f, "t", TTL_FILES, &[])
            .unwrap();
        let none = g.expire(Utc::now(), false, None, &SystemProcesses);
        assert!(none.is_empty());
        let done = g.expire(e.expires, false, None, &SystemProcesses);
        assert_eq!(done.len(), 1);
        assert!(done[0].1.is_ok());
        assert!(g.list().is_empty());
        assert!(!g.dir(&e.id).exists());
    }

    #[test]
    fn disk_low_shortens_file_ttl() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let f = file(d.path(), "t.jsonl", "x");
        let e = g
            .put_path(GarbageKind::Transcript, &f, "t", TTL_FILES, &[])
            .unwrap();
        let later = e.at + chrono::Duration::hours(1);
        assert!(g.expire(later, false, None, &SystemProcesses).is_empty());
        assert_eq!(g.expire(later, true, None, &SystemProcesses).len(), 1);
    }

    #[test]
    fn cap_expires_oldest_first() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let a = g
            .put_path(
                GarbageKind::Transcript,
                &file(d.path(), "a", &"x".repeat(60)),
                "a",
                TTL_FILES,
                &[],
            )
            .unwrap();
        let b = g
            .put_path(
                GarbageKind::Transcript,
                &file(d.path(), "b", &"x".repeat(60)),
                "b",
                TTL_FILES,
                &[],
            )
            .unwrap();
        // 1000 bytes free: the graveyard may hold 100; it holds 120.
        let done = g.expire(Utc::now(), false, Some(1000), &SystemProcesses);
        assert_eq!(done.iter().map(|(e, _)| &e.id).collect::<Vec<_>>(), [&a.id]);
        assert_eq!(g.list(), [b]);
    }

    fn sleeper() -> (crate::testchild::TestChild, u64) {
        let child = crate::testchild::sleep();
        let start = SystemProcesses
            .list()
            .into_iter()
            .find(|p| p.pid == child.id())
            .unwrap()
            .start_time;
        (child, start)
    }

    /// Whether the process shows as stopped within 2 s.
    fn stopped(pid: u32) -> bool {
        (0..20).any(|_| {
            let s = is_stopped(pid);
            if !s {
                std::thread::sleep(Duration::from_millis(100));
            }
            s
        })
    }

    /// Wait for the child at most 10 s; never hang the test run.
    fn wait_bounded(child: &mut std::process::Child) -> std::process::ExitStatus {
        for _ in 0..100 {
            if let Some(s) = child.try_wait().unwrap() {
                return s;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("child {} did not end in 10 s", child.id());
    }

    #[test]
    fn process_stop_restore() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let (mut child, start) = sleeper();
        let e = g
            .put_process(child.id(), start, "sleep", 0, TTL_PROCESS)
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(stopped(child.id()));
        g.restore(&e.id, &SystemProcesses).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!is_stopped(child.id()));
        assert!(child.try_wait().unwrap().is_none(), "still running");
        child.kill().unwrap();
        wait_bounded(&mut child);
    }

    #[test]
    fn expired_process_is_terminated() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let (mut child, start) = sleeper();
        let e = g
            .put_process(child.id(), start, "sleep", 0, TTL_PROCESS)
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let done = g.expire(e.expires, false, None, &SystemProcesses);
        assert_eq!(done.len(), 1);
        let status = wait_bounded(&mut child);
        assert!(!status.success());
        assert!(g.list().is_empty());
    }

    #[test]
    fn expired_process_not_stopped_is_left_alone() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let (mut child, start) = sleeper();
        let e = g
            .put_process(child.id(), start, "sleep", 0, TTL_PROCESS)
            .unwrap();
        // The user resumed it themselves.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGCONT) };
        std::thread::sleep(Duration::from_millis(100));
        g.expire(e.expires, false, None, &SystemProcesses);
        assert!(child.try_wait().unwrap().is_none(), "was killed");
        assert!(g.list().is_empty(), "entry is dropped");
        child.kill().unwrap();
        wait_bounded(&mut child);
    }

    #[test]
    fn quarantined_worktree_survives_prune_and_restores() {
        use crate::worktrees::tests::{age_worktree, repo};
        use crate::worktrees::{git, list};
        let (d, repo, wt) = repo();
        age_worktree(&wt, 4);
        let g = yard(d.path());
        let e = g
            .put_path(
                GarbageKind::Worktree,
                &wt,
                "wt",
                TTL_FILES,
                std::slice::from_ref(&repo),
            )
            .unwrap();
        // Anyone (a later collection, git gc) prunes while it is quarantined.
        git(&repo, &["worktree", "prune"]).unwrap();
        g.restore(&e.id, &SystemProcesses).unwrap();
        assert!(
            git(&wt, &["status", "--porcelain"]).is_ok(),
            "restored worktree is broken"
        );
        assert!(list(&repo).iter().all(|w| !w.prunable && !w.locked));
    }

    #[test]
    fn worktrees_inside_a_quarantined_dir_are_kept_whole() {
        use crate::worktrees::tests::{repo, run};
        use crate::worktrees::{git, list};
        let (d, repo, _) = repo();
        let session = d.path().join("session");
        let inner = session.join("scratchpad/wt2");
        run(
            &repo,
            &["worktree", "add", "-q", "-b", "w2", inner.to_str().unwrap()],
        );
        let g = yard(d.path());
        let e = g
            .put_path(
                GarbageKind::TmpDir,
                &session,
                "s",
                TTL_TEMP,
                std::slice::from_ref(&repo),
            )
            .unwrap();
        git(&repo, &["worktree", "prune"]).unwrap();
        g.restore(&e.id, &SystemProcesses).unwrap();
        assert!(git(&inner, &["status", "--porcelain"]).is_ok());
        assert!(list(&repo).iter().all(|w| !w.locked));
    }

    #[test]
    fn worktree_entry_of_a_deleted_repo_still_expires() {
        use crate::worktrees::tests::{age_worktree, repo};
        let (d, repo, wt) = repo();
        age_worktree(&wt, 4);
        let g = yard(d.path());
        let e = g
            .put_path(
                GarbageKind::Worktree,
                &wt,
                "wt",
                TTL_FILES,
                std::slice::from_ref(&repo),
            )
            .unwrap();
        fs::remove_dir_all(&repo).unwrap();
        let done = g.expire(e.expires, false, None, &SystemProcesses);
        assert!(done[0].1.is_ok(), "{:?}", done[0].1);
        assert!(g.list().is_empty());
    }

    #[test]
    fn over_the_cap_build_caches_go_first() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let old = d.path().join("old.jsonl");
        fs::write(&old, "x".repeat(10)).unwrap();
        let kept = g
            .put_path(GarbageKind::Transcript, &old, "t", TTL_FILES, &[])
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let cache = d.path().join("target");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("blob"), "x".repeat(1000)).unwrap();
        g.put_path(GarbageKind::BuildCache, &cache, "c", TTL_CACHE, &[])
            .unwrap();
        // The cap is 500 bytes: without the cache the graveyard fits.
        let done = g.expire(Utc::now(), false, Some(5000), &SystemProcesses);
        assert_eq!(
            done.len(),
            1,
            "{:?}",
            done.iter().map(|d| &d.0.label).collect::<Vec<_>>()
        );
        assert_eq!(done[0].0.kind, GarbageKind::BuildCache);
        let left = g.list();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, kept.id);
    }

    #[test]
    fn over_the_cap_without_caches_is_oldest_first_as_before() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let mut ids = vec![];
        for name in ["a", "b"] {
            let f = d.path().join(name);
            fs::write(&f, "x".repeat(400)).unwrap();
            ids.push(
                g.put_path(GarbageKind::Transcript, &f, name, TTL_FILES, &[])
                    .unwrap()
                    .id,
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let done = g.expire(Utc::now(), false, Some(5000), &SystemProcesses);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].0.id, ids[0]);
    }

    #[test]
    fn restored_process_is_spared_not_listed() {
        let d = tempfile::tempdir().unwrap();
        let g = yard(d.path());
        let (mut child, start) = sleeper();
        let e = g
            .put_process(child.id(), start, "sleep", 0, TTL_PROCESS)
            .unwrap();
        g.restore(&e.id, &SystemProcesses).unwrap();
        assert!(g.list().is_empty(), "nothing left to put back");
        assert!(g.held().contains(&e.original), "but it is not taken again");
        g.expire(e.expires, false, None, &SystemProcesses);
        assert!(
            child.try_wait().unwrap().is_none(),
            "a spared process is never ended"
        );
        child.kill().unwrap();
        wait_bounded(&mut child);
        // Once it is gone, the record goes too.
        g.expire(e.expires, false, None, &SystemProcesses);
        assert!(!g.held().contains(&e.original));
    }

    #[test]
    fn worktree_restore_round_trip() {
        use crate::worktrees::list;
        use crate::worktrees::tests::{age_worktree, repo};
        let (d, repo, wt) = repo();
        age_worktree(&wt, 4);
        let g = yard(d.path());
        let e = g
            .put_path(
                GarbageKind::Worktree,
                &wt,
                "wt",
                TTL_FILES,
                std::slice::from_ref(&repo),
            )
            .unwrap();
        assert!(!wt.exists());
        // Not pruned yet: the record is still there, so restore is complete.
        assert_eq!(list(&repo).len(), 2);
        g.restore(&e.id, &SystemProcesses).unwrap();
        let wts = list(&repo);
        assert_eq!(wts.len(), 2);
        assert!(wts.iter().all(|w| !w.prunable), "{wts:?}");
        // And once expired, the record goes with the files.
        let e = g
            .put_path(
                GarbageKind::Worktree,
                &wt,
                "wt",
                TTL_FILES,
                std::slice::from_ref(&repo),
            )
            .unwrap();
        g.expire(e.expires, false, None, &SystemProcesses);
        assert_eq!(list(&repo).len(), 1);
    }
}
