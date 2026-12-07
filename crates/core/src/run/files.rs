//! The files of a run: its own directory for temporary files, and the
//! worktrees and build caches the agent created while it ran.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::boundary::{owns, EnvRead, Seen};
use super::{Item, Kind, Outcome};
use crate::artifacts::{disk_usage, find_caches, in_linked_worktree};
use crate::budget::repo_root;
use crate::gc::graveyard::{Graveyard, PutError};
use crate::model::GarbageKind;
use crate::worktrees::{holds_work, list};

/// A stale run directory is only deleted when it is older than this.
const STALE_AFTER: Duration = Duration::from_secs(24 * 3600);

/// The directory of one run, with a folder for each kind of temporary file.
pub struct RunDir {
    pub id: String,
    pub root: PathBuf,
    /// The child's `TMPDIR`.
    pub tmp: PathBuf,
    /// The child's `CLAUDE_CODE_TMPDIR`.
    pub agent_tmp: PathBuf,
}

/// Eight lowercase hexadecimal characters.
pub fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u128(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    format!("{:08x}", hasher.finish() as u32)
}

/// Short and without spaces: sockets under `TMPDIR` have a path limit of
/// about 100 bytes.
pub fn base_dir(env_override: Option<&str>, uid: u32) -> PathBuf {
    match env_override {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => PathBuf::from(format!("/tmp/agent-gc-{uid}")),
    }
}

fn create_private(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).with_context(|| format!("create {}", path.display())),
    }
}

/// Create the run directory `base/id` (mode 0700) with its two folders and
/// the `owner` file. Refuses a base that is a link or belongs to someone else.
pub fn make(base: &Path, id: &str, wrapper_pid: u32, wrapper_start: u64) -> Result<RunDir> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        bail!("invalid run id {id:?}");
    }
    create_private(base)?;
    let meta = fs::symlink_metadata(base)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        bail!("{} is not a plain directory", base.display());
    }
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } {
        bail!("{} belongs to another user", base.display());
    }
    fs::set_permissions(base, fs::Permissions::from_mode(0o700))?;
    let base = fs::canonicalize(base)?;
    let root = base.join(id);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .with_context(|| format!("create {}", root.display()))?;
    let tmp = root.join("tmp");
    let agent_tmp = root.join("agent-tmp");
    for dir in [&tmp, &agent_tmp] {
        fs::DirBuilder::new().mode(0o700).create(dir)?;
    }
    fs::write(
        root.join("owner"),
        format!("{wrapper_pid} {wrapper_start}\n"),
    )?;
    Ok(RunDir {
        id: id.to_string(),
        root,
        tmp,
        agent_tmp,
    })
}

/// Exactly eight lowercase hexadecimal characters, as `new_id` makes them.
pub(crate) fn is_run_id(name: &str) -> bool {
    name.len() == 8 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Longest `owner` file that is read: `<pid> <start time>\n` fits easily.
const OWNER_MAX: usize = 64;

/// The wrapper recorded in a run directory's `owner` file. Only a regular
/// file of at most 64 bytes is read, so that a link, a pipe or a huge file
/// cannot make the run hang or fill its memory; anything else is no
/// readable owner.
pub(crate) fn read_owner(dir: &Path) -> Option<(u32, u64)> {
    let text = String::from_utf8(read_small(&dir.join("owner"), OWNER_MAX)?).ok()?;
    let mut parts = text.split_whitespace();
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// A regular file of at most `max` bytes, read without following a link
/// and without waiting; anything else is `None`.
fn read_small(path: &Path, max: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    if !fs::symlink_metadata(path).ok()?.file_type().is_file() {
        return None;
    }
    // Opened without following a link and without waiting, then checked
    // again, in case it was replaced in between.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut bytes = Vec::with_capacity(max.min(4096) + 1);
    file.take(max as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= max).then_some(bytes)
}

/// Longest `project` file that is read.
const PROJECT_MAX: usize = 8192;

/// Record in a run directory the repository the run works in (canonical),
/// or that it works in none (an empty file).
pub fn record_project(root: &Path, project: Option<&Path>) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = project.map_or(&[][..], |p| p.as_os_str().as_bytes());
    fs::write(root.join("project"), bytes)
        .with_context(|| format!("write {}", root.join("project").display()))
}

/// The repository a run directory records: `Some(None)` for none, `None`
/// when nothing readable is recorded (an older version).
fn recorded_project(dir: &Path) -> Option<Option<PathBuf>> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = read_small(&dir.join("project"), PROJECT_MAX)?;
    Some((!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&bytes))))
}

/// Delete run directories next to the current one whose wrapper is gone and
/// that are older than a day. Returns how many were deleted.
pub fn sweep_stale(base: &Path, alive: &dyn Fn(u32, u64) -> bool, now: SystemTime) -> usize {
    // Only a plain directory of our own is swept; a link or a directory of
    // someone else is never touched.
    let Ok(base_meta) = fs::symlink_metadata(base) else {
        return 0;
    };
    // SAFETY: geteuid has no preconditions.
    if !base_meta.is_dir() || base_meta.uid() != unsafe { libc::geteuid() } {
        return 0;
    }
    let Ok(entries) = fs::read_dir(base) else {
        return 0;
    };
    let mut deleted = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_run_id(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        // Never a link, never a file: only real directories inside the base.
        if !meta.is_dir() {
            continue;
        }
        if read_owner(&path).is_some_and(|(pid, start)| alive(pid, start)) {
            continue;
        }
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > STALE_AFTER);
        if old && fs::remove_dir_all(&path).is_ok() {
            deleted += 1;
        }
    }
    deleted
}

/// What existed before the run.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Before {
    pub project: Option<PathBuf>,
    /// The project's worktrees, main included, each both as git printed it
    /// and in its canonical form when that could be resolved. `None` when
    /// there is no project or its worktree list could not be read: then no
    /// worktree is ever taken as new.
    pub worktrees: Option<BTreeSet<PathBuf>>,
    pub caches: BTreeSet<PathBuf>,
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether a worktree path was listed before the run, in either form: as
/// git printed it, or canonical. A directory that was missing before has
/// only its printed form recorded, which may differ from its canonical form
/// once it is back (a prefix through a symbolic link).
fn listed_before(before: &BTreeSet<PathBuf>, path: &Path) -> bool {
    before.contains(path) || before.contains(&canonical(path))
}

pub fn before(cwd: &Path, home: &Path) -> Before {
    scan(cwd, Some(home))
}

/// [`before`] without the build-cache scan (the slow part): `caches` is left
/// empty for a later scan.
pub fn before_worktrees(cwd: &Path) -> Before {
    scan(cwd, None)
}

fn scan(cwd: &Path, home: Option<&Path>) -> Before {
    let Some(project) = repo_root(cwd).map(|p| canonical(&p)) else {
        return Before {
            project: None,
            worktrees: None,
            caches: BTreeSet::new(),
        };
    };
    // A list that was read holds the main worktree at least; an empty one
    // means git failed.
    let rows = list(&project);
    let worktrees = (!rows.is_empty()).then(|| {
        rows.iter()
            .flat_map(|w| [w.path.clone(), canonical(&w.path)])
            .collect()
    });
    let caches = home.map_or_else(BTreeSet::new, |home| caches_of(&project, home));
    Before {
        project: Some(project),
        worktrees,
        caches,
    }
}

/// The tagged build caches under the project, canonical: the slow part of
/// [`before`].
pub fn caches_of(project: &Path, home: &Path) -> BTreeSet<PathBuf> {
    find_caches(project, home)
        .iter()
        .map(|p| canonical(p))
        .collect()
}

fn count_entries(dir: &Path) -> usize {
    fs::read_dir(dir).map_or(0, |d| d.flatten().count())
}

/// Measure and (with `act`) delete the run directory. While a process of
/// the run is left it is kept, even when empty: it is that process's
/// `TMPDIR`. `None` when the agent left nothing in either folder; the empty
/// directory is then deleted, unless it is kept.
pub fn temp_item(dir: &RunDir, act: bool, process_left: bool) -> Option<Item> {
    let entries = count_entries(&dir.tmp) + count_entries(&dir.agent_tmp);
    if entries == 0 {
        if !process_left {
            let _ = fs::remove_dir_all(&dir.root);
        }
        return None;
    }
    let act = act && !process_left;
    let bytes = disk_usage(&dir.tmp) + disk_usage(&dir.agent_tmp);
    let (outcome, error) = if act {
        match fs::remove_dir_all(&dir.root) {
            Ok(()) => (Outcome::Removed, None),
            Err(e) => (Outcome::Left, Some(e.to_string())),
        }
    } else {
        (Outcome::Left, None)
    };
    Some(Item {
        kind: Kind::Temp,
        outcome,
        pid: None,
        command: None,
        ports: vec![],
        attributed_by: None,
        path: Some(dir.root.clone()),
        bytes: Some(bytes),
        entries: Some(entries),
        error,
        reason: None,
    })
}

/// Why a new worktree was left for another run or a live watch.
pub const BUSY: &str = "another run is in progress; it may be that run's";

/// Why a new worktree a watch has no evidence for was left.
pub const UNCLAIMED: &str = "nothing shows this session made it";

/// Why a new worktree a process kept on purpose works in was left.
pub const KEPT_INSIDE: &str = "a kept process is working in it";

/// What `new_worktrees` may consult besides the project.
pub struct WorktreeContext<'a> {
    pub graveyard: &'a Graveyard,
    pub ttl: Duration,
    /// False in report mode: nothing is moved.
    pub act: bool,
    /// The last snapshot of the process table.
    pub processes: &'a [Seen],
    /// The marker of this run.
    pub run_id: &'a str,
    pub wrapper: u32,
    /// The pids of the run's processes kept on purpose (still in
    /// `processes`): one working inside a new worktree protects it.
    pub kept: &'a [u32],
    /// Which new worktrees are this caller's to consider; `None`: every
    /// one. An unclaimed one is left, reported (`UNCLAIMED`), not touched.
    pub claimed: Option<&'a dyn Fn(&Path) -> bool>,
    /// Whether another run or a live watch may own a new worktree of this
    /// project (the argument).
    pub busy: &'a dyn Fn(&Path) -> bool,
}

/// Whether another run is in progress in `base`: a run directory whose
/// owner is a live process other than `wrapper`. The run this one runs
/// inside counts too: it may make a worktree itself meanwhile.
pub fn another_run_in_progress(
    base: &Path,
    wrapper: u32,
    alive: &dyn Fn(u32, u64) -> bool,
) -> bool {
    let Ok(entries) = fs::read_dir(base) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().to_string();
        is_run_id(&name)
            && read_owner(&entry.path())
                .is_some_and(|(pid, start)| pid != wrapper && alive(pid, start))
    })
}

/// Whether a run is in progress that may make a worktree of `project`: a
/// run directory with a live owner that records this repository, records
/// none (the run works outside any repository, so anywhere), or records
/// nothing (an older version). For a watch: a run elsewhere is not
/// counted.
pub fn another_run_in_project(
    base: &Path,
    project: &Path,
    alive: &dyn Fn(u32, u64) -> bool,
) -> bool {
    let Ok(entries) = fs::read_dir(base) else {
        return false;
    };
    let project = canonical(project);
    entries.flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().to_string();
        let dir = entry.path();
        is_run_id(&name)
            && read_owner(&dir).is_some_and(|(pid, start)| alive(pid, start))
            && match recorded_project(&dir) {
                Some(Some(p)) => canonical(&p) == project,
                _ => true,
            }
    })
}

/// Whether a live process that is not this run's works inside `path`.
fn a_stranger_works_in(c: &WorktreeContext, path: &Path) -> bool {
    c.processes.iter().any(|s| {
        let ours =
            s.proc.pid == c.wrapper || matches!(&s.marker, EnvRead::Value(v) if owns(v, c.run_id));
        !ours
            && s.proc
                .cwd
                .as_ref()
                .is_some_and(|cwd| canonical(cwd).starts_with(path))
    })
}

/// Whether a process of this run kept on purpose works inside `path`.
fn a_kept_process_works_in(c: &WorktreeContext, path: &Path) -> bool {
    c.processes.iter().any(|s| {
        c.kept.contains(&s.proc.pid)
            && s.proc
                .cwd
                .as_ref()
                .is_some_and(|cwd| canonical(cwd).starts_with(path))
    })
}

/// New linked worktrees, and what happens to each, in this order:
/// unclaimed (a watch without evidence), locked, holding work, a process
/// of someone else or one kept on purpose working in it: left; another
/// run in progress in the same base, an outer run included: left, since it
/// may be that run's; report mode: left; otherwise moved into the
/// graveyard, the same way the cleaner does it. One on another file system than the graveyard is left
/// without an error.
pub fn new_worktrees(b: &Before, c: &WorktreeContext) -> Vec<Item> {
    let (Some(project), Some(before)) = (&b.project, &b.worktrees) else {
        return vec![];
    };
    // Unreadable now: `list` is empty, and nothing is taken as new.
    let all = list(project);
    let repos: Vec<PathBuf> = all
        .iter()
        .find(|w| w.main)
        .map(|w| canonical(&w.path))
        .into_iter()
        .collect();
    let mut other_run: Option<bool> = None;
    let mut items = vec![];
    for w in all.iter().filter(|w| !w.main && !w.prunable) {
        if listed_before(before, &w.path) {
            continue;
        }
        let path = canonical(&w.path);
        if !path.exists() {
            continue;
        }
        let bytes = disk_usage(&path);
        let left = |reason: &str| (Outcome::Left, None, Some(reason.to_string()));
        // The check for work sits right next to the move.
        let (outcome, error, reason) = if c.claimed.is_some_and(|claimed| !claimed(&path)) {
            left(UNCLAIMED)
        } else if w.locked {
            left("locked")
        } else if holds_work(&path) {
            left("has work that exists nowhere else")
        } else if a_stranger_works_in(c, &path) {
            left("a process is working in it")
        } else if a_kept_process_works_in(c, &path) {
            left(KEPT_INSIDE)
        } else if *other_run.get_or_insert_with(|| (c.busy)(project)) {
            left(BUSY)
        } else if !c.act {
            left("report mode")
        } else {
            let label = format!("worktree of a run · {}", path.display());
            match c
                .graveyard
                .put_path(GarbageKind::Worktree, &path, &label, c.ttl, &repos)
            {
                Ok(_) => (Outcome::Removed, None, None),
                Err(PutError::CrossDevice) => {
                    left("on another file system than the quarantine; not moved")
                }
                Err(e) => (Outcome::Left, Some(e.to_string()), None),
            }
        };
        items.push(Item {
            kind: Kind::Worktree,
            outcome,
            pid: None,
            command: None,
            ports: vec![],
            attributed_by: None,
            path: Some(path),
            bytes: Some(bytes),
            entries: None,
            error,
            reason,
        });
    }
    items
}

/// Tagged build caches that appeared during the run, outside new worktrees.
pub fn new_caches(b: &Before, home: &Path) -> Vec<Item> {
    let Some(project) = &b.project else {
        return vec![];
    };
    // With an unread list before, no worktree is new.
    let new_trees: Vec<PathBuf> = match &b.worktrees {
        Some(before) => list(project)
            .iter()
            .filter(|w| !listed_before(before, &w.path))
            .map(|w| canonical(&w.path))
            .collect(),
        None => vec![],
    };
    find_caches(project, home)
        .iter()
        .map(|p| canonical(p))
        .filter(|p| !b.caches.contains(p))
        .filter(|p| !new_trees.iter().any(|t| p.starts_with(t)))
        .filter(|p| match &b.worktrees {
            Some(before) => {
                !(in_linked_worktree(p)
                    && !before
                        .iter()
                        .any(|w| p.starts_with(w) || p.starts_with(canonical(w))))
            }
            None => true,
        })
        .map(|path| Item {
            kind: Kind::Cache,
            outcome: Outcome::Kept,
            pid: None,
            command: None,
            ports: vec![],
            attributed_by: None,
            bytes: Some(disk_usage(&path)),
            path: Some(path),
            entries: None,
            error: None,
            reason: None,
        })
        .collect()
}

/// Whether the project's worktree list can be read: `worktrees::list`
/// gives an empty list on a git error, which would hide it.
pub fn worktrees_readable(project: &Path) -> bool {
    crate::worktrees::git(project, &["worktree", "list", "--porcelain"]).is_ok()
}

/// What the run looked at, and what it did not: (checked, not_checked).
pub fn checked(b: &Before) -> (Vec<String>, Vec<String>) {
    let strings = |items: &[&str]| items.iter().map(|s| s.to_string()).collect();
    if b.project.is_some() {
        (
            strings(&["processes", "temp files", "worktrees", "build caches"]),
            strings(&[
                "files outside the project",
                "shared stores (Docker, uv, npm)",
            ]),
        )
    } else {
        (
            strings(&["processes", "temp files"]),
            strings(&[
                "worktrees",
                "build caches",
                "files outside the project",
                "shared stores (Docker, uv, npm)",
            ]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::CACHE_SIGNATURE;
    use crate::gc::graveyard::TTL_FILES;
    use crate::run::boundary::{EnvRead, Seen};
    use crate::worktrees::git;
    use std::time::Duration;

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = canonical(tmp.path()).join("repo");
        fs::create_dir(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        git(&dir, &["config", "user.name", "Test"]).unwrap();
        git(&dir, &["config", "user.email", "test@example.com"]).unwrap();
        fs::write(dir.join("a.txt"), "a").unwrap();
        git(&dir, &["add", "."]).unwrap();
        git(&dir, &["commit", "-q", "-m", "first"]).unwrap();
        (tmp, dir)
    }

    fn add_worktree(repo: &Path, name: &str) -> PathBuf {
        let path = repo.parent().unwrap().join(name);
        git(
            repo,
            &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
        )
        .unwrap();
        canonical(&path)
    }

    fn run_dir() -> (tempfile::TempDir, RunDir) {
        let base = tempfile::tempdir().unwrap();
        let dir = make(base.path(), "abcd1234", 42, 7).unwrap();
        (base, dir)
    }

    #[test]
    fn run_dir_is_private_and_has_both_folders() {
        let (_base, dir) = run_dir();
        let mode = fs::metadata(&dir.root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(dir.tmp.is_dir() && dir.agent_tmp.is_dir());
        assert_eq!(
            fs::read_to_string(dir.root.join("owner")).unwrap().trim(),
            "42 7"
        );
        assert_eq!(new_id().len(), 8);
    }

    #[test]
    fn base_must_not_be_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(make(&link, "x", 1, 1).is_err());
    }

    #[test]
    fn temp_item_measures_and_deletes() {
        let (_base, dir) = run_dir();
        fs::write(dir.tmp.join("a"), "0123456789").unwrap();
        fs::create_dir(dir.agent_tmp.join("s")).unwrap();
        fs::write(dir.agent_tmp.join("s/b"), "x").unwrap();
        let item = temp_item(&dir, true, false).unwrap();
        assert_eq!(item.kind, Kind::Temp);
        assert_eq!(item.entries, Some(2));
        assert!(item.bytes.unwrap() > 0);
        assert_eq!(item.outcome, Outcome::Removed);
        assert!(!dir.root.exists());
    }

    #[test]
    fn temp_item_in_report_mode_keeps_the_directory() {
        let (_base, dir) = run_dir();
        fs::write(dir.tmp.join("a"), "x").unwrap();
        let item = temp_item(&dir, false, false).unwrap();
        assert_eq!(item.outcome, Outcome::Left);
        assert_eq!(item.error, None);
        assert!(dir.tmp.join("a").exists());
    }

    #[test]
    fn empty_run_dir_is_deleted_and_gives_no_item() {
        let (_base, dir) = run_dir();
        assert!(temp_item(&dir, false, false).is_none());
        assert!(!dir.root.exists());
    }

    #[test]
    fn empty_run_dir_stays_while_a_process_of_the_run_is_left() {
        for act in [true, false] {
            let (_base, dir) = run_dir();
            assert!(temp_item(&dir, act, true).is_none());
            assert!(dir.tmp.is_dir(), "act {act}: the directory was deleted");
        }
    }

    #[test]
    fn a_run_dir_with_files_stays_while_a_process_of_the_run_is_left() {
        let (_base, dir) = run_dir();
        fs::write(dir.tmp.join("a"), "x").unwrap();
        let item = temp_item(&dir, true, true).unwrap();
        assert_eq!(item.outcome, Outcome::Left);
        assert_eq!(item.error, None);
        assert!(dir.tmp.join("a").exists());
    }

    #[test]
    fn sweep_deletes_only_dead_and_old() {
        let base = tempfile::tempdir().unwrap();
        for (name, pid) in [("aaaaaaaa", 1u32), ("bbbbbbbb", 2), ("cccccccc", 3)] {
            let d = base.path().join(name);
            fs::create_dir(&d).unwrap();
            fs::write(d.join("owner"), format!("{pid} 0\n")).unwrap();
        }
        fs::write(base.path().join("plain-file"), "x").unwrap();
        let alive = |pid: u32, _| pid == 1;
        let now = SystemTime::now();
        let set_age = |name: &str, hours: u64| {
            let f = fs::File::open(base.path().join(name)).unwrap();
            f.set_modified(now - Duration::from_secs(hours * 3600))
                .unwrap();
        };
        set_age("aaaaaaaa", 100);
        set_age("bbbbbbbb", 1);
        set_age("cccccccc", 25);
        assert_eq!(sweep_stale(base.path(), &alive, now), 1);
        assert!(base.path().join("aaaaaaaa").exists());
        assert!(base.path().join("bbbbbbbb").exists());
        assert!(!base.path().join("cccccccc").exists());
        assert!(base.path().join("plain-file").exists());
    }

    fn age(path: &Path, now: SystemTime, hours: u64) {
        let f = fs::File::open(path).unwrap();
        f.set_modified(now - Duration::from_secs(hours * 3600))
            .unwrap();
    }

    #[test]
    fn sweep_only_touches_run_id_shaped_directories() {
        let base = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let stray = base.path().join("projects");
        let ours = base.path().join("0123abcd");
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep"), "x").unwrap();
        let link = base.path().join("deadbeef");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        for d in [&stray, &ours] {
            fs::create_dir(d).unwrap();
            age(d, now, 48);
        }
        assert_eq!(sweep_stale(base.path(), &|_, _| false, now), 1);
        assert!(stray.exists());
        assert!(!ours.exists());
        assert!(outside.path().join("keep").exists());
    }

    #[test]
    fn sweep_deletes_nothing_in_a_symlinked_base() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        let victim = real.join("0123abcd");
        fs::create_dir(&victim).unwrap();
        let now = SystemTime::now();
        age(&victim, now, 48);
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(sweep_stale(&link, &|_, _| false, now), 0);
        assert!(victim.exists());
    }

    #[test]
    fn make_rejects_ids_that_could_leave_the_base() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        for id in ["..", "a/b", "/abs", "", "../x", "a.b"] {
            assert!(make(&base, id, 1, 1).is_err(), "{id:?}");
        }
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
        assert!(make(&base, "abc-123", 1, 1).is_ok());
    }

    #[test]
    fn locked_new_worktree_is_left_untouched() {
        let (_t, repo) = repo();
        let home = repo.parent().unwrap().to_path_buf();
        let b = before(&repo, &home);
        let wt = add_worktree(&repo, "feature");
        git(&repo, &["worktree", "lock", wt.to_str().unwrap()]).unwrap();
        let (_g, graveyard) = graveyard();
        let items = new_worktrees(&b, &context(&graveyard, true));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].outcome, Outcome::Left);
        assert_eq!(items[0].error, None);
        assert!(wt.exists());
        assert!(graveyard.list().is_empty());
    }

    /// What `new_worktrees` may consult in a test: no process, no other
    /// run, nothing alive.
    fn context(graveyard: &Graveyard, act: bool) -> WorktreeContext<'_> {
        WorktreeContext {
            graveyard,
            ttl: TTL_FILES,
            act,
            processes: &[],
            run_id: "ab12cd34",
            wrapper: 1,
            kept: &[],
            claimed: None,
            busy: &|_| false,
        }
    }

    fn seen_in(cwd: &Path, marker: EnvRead) -> Seen {
        Seen {
            proc: crate::procs::Proc {
                pid: 3_999_999,
                ppid: 1,
                name: "x".into(),
                cmdline: "x".into(),
                start_time: 1,
                cwd: Some(cwd.to_path_buf()),
                rss: 0,
                stopped: false,
            },
            uid: Some(0),
            marker,
            keep: false,
        }
    }

    /// A repository with one new clean linked worktree made after `before`.
    fn with_a_new_worktree() -> (tempfile::TempDir, Before, PathBuf) {
        let (t, repo) = repo();
        let home = repo.parent().unwrap().to_path_buf();
        let b = before(&repo, &home);
        let wt = add_worktree(&repo, "feature");
        (t, b, wt)
    }

    fn only(items: Vec<Item>) -> Item {
        assert_eq!(items.len(), 1, "{items:?}");
        items.into_iter().next().unwrap()
    }

    #[test]
    fn new_worktree_reasons() {
        // Locked, and holding work: left, each with its reason.
        let (_t, repo) = repo();
        let home = repo.parent().unwrap().to_path_buf();
        let b = before(&repo, &home);
        let locked = add_worktree(&repo, "locked");
        git(&repo, &["worktree", "lock", locked.to_str().unwrap()]).unwrap();
        let work = add_worktree(&repo, "work");
        fs::write(work.join("new.txt"), "work").unwrap();
        let (_g, graveyard) = graveyard();
        let items = new_worktrees(&b, &context(&graveyard, true));
        let reason = |path: &Path| {
            let i = items
                .iter()
                .find(|i| i.path.as_deref() == Some(path))
                .unwrap();
            assert_eq!(i.outcome, Outcome::Left, "{i:?}");
            assert_eq!(i.error, None, "{i:?}");
            i.reason.clone().unwrap()
        };
        assert_eq!(reason(&locked), "locked");
        assert_eq!(reason(&work), "has work that exists nowhere else");
        assert!(graveyard.list().is_empty());
    }

    #[test]
    fn a_new_worktree_a_stranger_works_in_is_left() {
        let (_t, b, wt) = with_a_new_worktree();
        let (_g, graveyard) = graveyard();
        let processes = [seen_in(&wt.join("src"), EnvRead::Absent)];
        let c = WorktreeContext {
            processes: &processes,
            ..context(&graveyard, true)
        };
        let item = only(new_worktrees(&b, &c));
        assert_eq!(item.outcome, Outcome::Left);
        assert_eq!(item.reason.as_deref(), Some("a process is working in it"));
        assert_eq!(item.error, None);
        assert!(wt.exists());
    }

    #[test]
    fn a_process_of_this_run_working_in_a_new_worktree_does_not_keep_it() {
        let (_t, b, wt) = with_a_new_worktree();
        let (_g, graveyard) = graveyard();
        let processes = [seen_in(&wt, EnvRead::Value("ab12cd34".into()))];
        let c = WorktreeContext {
            processes: &processes,
            ..context(&graveyard, true)
        };
        let item = only(new_worktrees(&b, &c));
        assert_eq!(item.outcome, Outcome::Removed, "{item:?}");
        assert!(!wt.exists());
    }

    #[test]
    fn a_kept_process_of_this_run_working_in_a_new_worktree_keeps_it() {
        let (_t, b, wt) = with_a_new_worktree();
        let (_g, graveyard) = graveyard();
        let processes = [seen_in(&wt, EnvRead::Value("ab12cd34".into()))];
        let kept = [processes[0].proc.pid];
        let c = WorktreeContext {
            processes: &processes,
            kept: &kept,
            ..context(&graveyard, true)
        };
        let item = only(new_worktrees(&b, &c));
        assert_eq!(item.outcome, Outcome::Left, "{item:?}");
        assert_eq!(item.reason.as_deref(), Some(KEPT_INSIDE));
        assert!(wt.exists());
    }

    #[test]
    fn a_new_worktree_is_left_while_another_run_is_in_progress() {
        use crate::procs::ProcessTable;
        let (_t, b, wt) = with_a_new_worktree();
        let (_g, graveyard) = graveyard();
        // Another run directory, owned by this test process: alive.
        let base = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let start = crate::procs::SystemProcesses
            .list_light()
            .into_iter()
            .find(|p| p.pid == me)
            .unwrap()
            .start_time;
        make(base.path(), "0123abcd", me, start).unwrap();
        let alive = |pid: u32, start: u64| crate::procs::SystemProcesses.alive(pid, start);
        let c = WorktreeContext {
            busy: &|_| another_run_in_progress(base.path(), 1, &alive),
            ..context(&graveyard, true)
        };
        let item = only(new_worktrees(&b, &c));
        assert_eq!(item.outcome, Outcome::Left, "{item:?}");
        assert_eq!(item.error, None, "{item:?}");
        assert_eq!(
            item.reason.as_deref(),
            Some("another run is in progress; it may be that run's")
        );
        assert!(wt.exists());
        // The same directory owned by this run's own wrapper does not count.
        let c = WorktreeContext {
            wrapper: me,
            busy: &|_| another_run_in_progress(base.path(), me, &alive),
            ..context(&graveyard, true)
        };
        assert_eq!(only(new_worktrees(&b, &c)).outcome, Outcome::Removed);
    }

    /// The pid and start time of this test process: an owner that is alive.
    fn me() -> (u32, u64) {
        use crate::procs::ProcessTable;
        let me = std::process::id();
        let start = crate::procs::SystemProcesses
            .list_light()
            .into_iter()
            .find(|p| p.pid == me)
            .unwrap()
            .start_time;
        (me, start)
    }

    /// An outer run may make a worktree itself while this nested run is in
    /// progress: its run directory counts as another run like any other.
    #[test]
    fn the_run_directory_of_an_outer_run_counts_as_another_run() {
        let (_t, b, wt) = with_a_new_worktree();
        let (_g, graveyard) = graveyard();
        let base = tempfile::tempdir().unwrap();
        let (me, start) = me();
        make(base.path(), "0123abcd", me, start).unwrap();
        let alive = |pid: u32, start: u64| crate::procs::SystemProcesses.alive(pid, start);
        use crate::procs::ProcessTable;
        let c = WorktreeContext {
            busy: &|_| another_run_in_progress(base.path(), 1, &alive),
            run_id: "0123abcd/ab12cd34",
            ..context(&graveyard, true)
        };
        let item = only(new_worktrees(&b, &c));
        assert_eq!(item.outcome, Outcome::Left, "{item:?}");
        assert_eq!(item.error, None, "{item:?}");
        assert_eq!(
            item.reason.as_deref(),
            Some("another run is in progress; it may be that run's")
        );
        assert!(wt.exists());
        assert!(graveyard.list().is_empty());
    }

    /// Review round 2, I2: for a watch, only a run in the same repository
    /// counts. A run directory that records no project (an older version)
    /// and a run outside any repository count everywhere.
    #[test]
    fn another_run_in_the_project_counts_only_runs_there() {
        let base = tempfile::tempdir().unwrap();
        let alive = |_: u32, _: u64| true;
        let (p, q) = (Path::new("/p"), Path::new("/q"));
        let here = make(base.path(), "0000000a", 7, 1).unwrap();
        record_project(&here.root, Some(p)).unwrap();
        assert!(another_run_in_project(base.path(), p, &alive));
        assert!(!another_run_in_project(base.path(), q, &alive));
        assert!(!another_run_in_project(base.path(), p, &|_, _| false));
        let nowhere = make(base.path(), "0000000b", 8, 1).unwrap();
        record_project(&nowhere.root, None).unwrap();
        assert!(another_run_in_project(base.path(), q, &alive));
        fs::remove_dir_all(&nowhere.root).unwrap();
        assert!(!another_run_in_project(base.path(), q, &alive));
        make(base.path(), "0000000c", 9, 1).unwrap();
        assert!(another_run_in_project(base.path(), q, &alive));
    }

    /// An `owner` that is far too long, or a directory, is no readable
    /// owner: it neither counts as another run nor keeps a stale directory.
    #[test]
    fn an_owner_that_is_oversized_or_a_directory_is_not_read() {
        use crate::procs::ProcessTable;
        let (me, start) = me();
        let alive = |pid: u32, start: u64| crate::procs::SystemProcesses.alive(pid, start);
        let oversized = |dir: &Path| {
            let mut text = format!("{me} {start}\n");
            text.push_str(&" ".repeat(1 << 20));
            fs::write(dir.join("owner"), text).unwrap();
        };
        let directory = |dir: &Path| fs::create_dir(dir.join("owner")).unwrap();
        for (name, shape) in [
            ("oversized", &oversized as &dyn Fn(&Path)),
            ("directory", &directory),
        ] {
            let (_t, b, wt) = with_a_new_worktree();
            let (_g, graveyard) = graveyard();
            let base = tempfile::tempdir().unwrap();
            let other = base.path().join("0123abcd");
            fs::create_dir(&other).unwrap();
            shape(&other);
            let c = WorktreeContext {
                busy: &|_| another_run_in_progress(base.path(), 1, &alive),
                ..context(&graveyard, true)
            };
            let item = only(new_worktrees(&b, &c));
            assert_eq!(item.outcome, Outcome::Removed, "{name}: {item:?}");
            assert!(!wt.exists(), "{name}");
            let now = SystemTime::now();
            age(&other, now, 48);
            assert_eq!(sweep_stale(base.path(), &alive, now), 1, "{name}");
            assert!(!other.exists(), "{name}");
        }
    }

    #[test]
    fn report_mode_leaves_a_new_worktree() {
        let (_t, b, wt) = with_a_new_worktree();
        let (_g, graveyard) = graveyard();
        let item = only(new_worktrees(&b, &context(&graveyard, false)));
        assert_eq!(item.outcome, Outcome::Left);
        assert_eq!(item.reason.as_deref(), Some("report mode"));
        assert!(wt.exists());
    }

    #[test]
    fn a_new_worktree_on_another_file_system_is_left_without_an_error() {
        let (_t, b, wt) = with_a_new_worktree();
        let g = tempfile::tempdir().unwrap();
        let graveyard = Graveyard::cross_device(g.path().join("graveyard"));
        let item = only(new_worktrees(&b, &context(&graveyard, true)));
        assert_eq!(item.outcome, Outcome::Left);
        assert_eq!(item.error, None, "{item:?}");
        assert_eq!(
            item.reason.as_deref(),
            Some("on another file system than the quarantine; not moved")
        );
        assert!(wt.exists());
    }

    fn graveyard() -> (tempfile::TempDir, Graveyard) {
        let tmp = tempfile::tempdir().unwrap();
        let g = Graveyard::new(tmp.path().join("graveyard"));
        (tmp, g)
    }

    #[test]
    fn new_clean_worktree_is_quarantined() {
        let (_t, repo) = repo();
        let home = repo.parent().unwrap().to_path_buf();
        let b = before(&repo, &home);
        let wt = add_worktree(&repo, "feature");
        let (_g, graveyard) = graveyard();
        let items = new_worktrees(&b, &context(&graveyard, true));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, Kind::Worktree);
        assert_eq!(items[0].outcome, Outcome::Removed, "{:?}", items[0].error);
        assert!(!wt.exists());
        assert_eq!(graveyard.list().len(), 1);
    }

    #[test]
    fn unclaimed_new_worktree_is_reported_and_left() {
        let (_t, b, wt) = with_a_new_worktree();
        let (_g, graveyard) = graveyard();
        let c = WorktreeContext {
            claimed: Some(&|_| false),
            ..context(&graveyard, true)
        };
        let item = only(new_worktrees(&b, &c));
        assert_eq!(item.outcome, Outcome::Left);
        assert_eq!(item.reason.as_deref(), Some(UNCLAIMED));
        assert!(wt.exists());
        assert!(graveyard.list().is_empty());
    }

    #[test]
    fn claimed_new_worktree_follows_the_rules() {
        let (_t, b, wt) = with_a_new_worktree();
        let (_g, graveyard) = graveyard();
        let c = WorktreeContext {
            claimed: Some(&|_| true),
            ..context(&graveyard, true)
        };
        let item = only(new_worktrees(&b, &c));
        assert_eq!(item.outcome, Outcome::Removed, "{item:?}");
        assert!(!wt.exists());
        assert_eq!(graveyard.list().len(), 1);
    }

    #[test]
    fn new_worktree_with_work_is_left_untouched() {
        let (_t, repo) = repo();
        let home = repo.parent().unwrap().to_path_buf();
        let b = before(&repo, &home);
        let wt = add_worktree(&repo, "feature");
        fs::write(wt.join("new.txt"), "work").unwrap();
        let (_g, graveyard) = graveyard();
        let items = new_worktrees(&b, &context(&graveyard, true));
        assert_eq!(items[0].outcome, Outcome::Left);
        assert_eq!(items[0].error, None);
        assert!(wt.exists());
    }

    #[test]
    fn worktree_that_was_there_before_is_ignored() {
        let (_t, repo) = repo();
        let home = repo.parent().unwrap().to_path_buf();
        add_worktree(&repo, "old");
        let b = before(&repo, &home);
        let (_g, graveyard) = graveyard();
        assert!(new_worktrees(&b, &context(&graveyard, true)).is_empty());
    }

    #[test]
    fn new_cache_in_main_checkout_is_kept() {
        let (_t, repo) = repo();
        let home = repo.parent().unwrap().to_path_buf();
        let b = before(&repo, &home);
        fs::create_dir(repo.join("target")).unwrap();
        fs::write(
            repo.join("target").join("CACHEDIR.TAG"),
            format!("{CACHE_SIGNATURE}\n"),
        )
        .unwrap();
        let items = new_caches(&b, &home);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, Kind::Cache);
        assert_eq!(items[0].outcome, Outcome::Kept);
    }

    #[test]
    fn outside_a_repository_worktrees_and_caches_are_not_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let b = before(tmp.path(), tmp.path());
        assert!(b.project.is_none());
        let (checked, not_checked) = checked(&b);
        assert_eq!(checked, ["processes", "temp files"]);
        assert!(not_checked.contains(&"worktrees".to_string()));
        assert!(not_checked.contains(&"build caches".to_string()));
        assert_eq!(
            not_checked.last().unwrap(),
            "shared stores (Docker, uv, npm)"
        );
    }

    #[test]
    fn worktree_list_of_a_broken_project_is_not_readable() {
        let tmp = tempfile::tempdir().unwrap();
        let broken = canonical(tmp.path()).join("broken");
        fs::create_dir(&broken).unwrap();
        fs::write(broken.join(".git"), "gitdir: /no/such/directory\n").unwrap();
        assert_eq!(repo_root(&broken), Some(broken.clone()));
        assert!(!worktrees_readable(&broken));
        let (_keep, good) = repo();
        assert!(worktrees_readable(&good));
    }

    #[test]
    fn an_unread_list_before_makes_no_worktree_new() {
        let (_t, repo) = repo();
        let old = add_worktree(&repo, "old");
        let b = Before {
            project: Some(repo.clone()),
            worktrees: None,
            caches: BTreeSet::new(),
        };
        let (_g, graveyard) = graveyard();
        assert!(new_worktrees(&b, &context(&graveyard, true)).is_empty());
        assert!(old.exists());
        assert!(graveyard.list().is_empty());
    }

    #[test]
    fn before_tells_an_unread_list_from_a_read_one() {
        let tmp = tempfile::tempdir().unwrap();
        let broken = canonical(tmp.path()).join("broken");
        fs::create_dir(&broken).unwrap();
        fs::write(broken.join(".git"), "gitdir: /no/such/directory\n").unwrap();
        let b = before(&broken, tmp.path());
        assert_eq!(b.project, Some(broken));
        assert_eq!(b.worktrees, None);
        let (_keep, good) = repo();
        let b = before(&good, tmp.path());
        assert!(b.worktrees.expect("the list was read").contains(&good));
    }

    /// A clean linked worktree that git lists through a symbolic link
    /// (`link/wt`, where `link -> real`), and whose directory is missing
    /// while `before` runs, so only the path as git prints it can be
    /// recorded. `real` and `link` are made in `base`. Returns the
    /// `Before`, the home, and the real path.
    fn worktree_listed_through_a_link_and_missing_before(
        repo: &Path,
        base: &Path,
    ) -> (Before, PathBuf, PathBuf) {
        let parent = repo.parent().unwrap();
        let real = base.join("real");
        fs::create_dir(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let wt = real.join("wt");
        git(
            repo,
            &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()],
        )
        .unwrap();
        // Git records the resolved path; an older git or a manual move
        // leaves the path through the link, which is what git then prints.
        fs::write(
            repo.join(".git/worktrees/wt/gitdir"),
            format!("{}\n", link.join("wt/.git").display()),
        )
        .unwrap();
        assert!(list(repo).iter().any(|w| w.path == link.join("wt")));
        let aside = real.join("wt-aside");
        fs::rename(&wt, &aside).unwrap();
        let home = parent.to_path_buf();
        let b = before(repo, &home);
        fs::rename(&aside, &wt).unwrap();
        (b, home, wt)
    }

    #[test]
    fn worktree_listed_before_through_a_link_is_never_new() {
        let (_t, repo) = repo();
        let (b, _home, wt) =
            worktree_listed_through_a_link_and_missing_before(&repo, repo.parent().unwrap());
        let (_g, graveyard) = graveyard();
        let items = new_worktrees(&b, &context(&graveyard, true));
        assert!(items.is_empty(), "{items:?}");
        assert!(wt.join("a.txt").exists());
        assert!(graveyard.list().is_empty());
    }

    #[test]
    fn new_cache_in_a_worktree_listed_before_through_a_link_is_listed() {
        let (_t, repo) = repo();
        let (b, home, wt) = worktree_listed_through_a_link_and_missing_before(&repo, &repo);
        fs::create_dir(wt.join("target")).unwrap();
        fs::write(
            wt.join("target").join("CACHEDIR.TAG"),
            format!("{CACHE_SIGNATURE}\n"),
        )
        .unwrap();
        let items = new_caches(&b, &home);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].path, Some(wt.join("target")));
        assert_eq!(items[0].outcome, Outcome::Kept);
    }

    #[test]
    fn with_an_unread_list_caches_are_still_only_listed() {
        let (_t, repo) = repo();
        let home = repo.parent().unwrap().to_path_buf();
        let b = Before {
            project: Some(repo.clone()),
            worktrees: None,
            caches: BTreeSet::new(),
        };
        fs::create_dir(repo.join("target")).unwrap();
        fs::write(
            repo.join("target").join("CACHEDIR.TAG"),
            format!("{CACHE_SIGNATURE}\n"),
        )
        .unwrap();
        let items = new_caches(&b, &home);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].outcome, Outcome::Kept);
        assert!(repo.join("target").exists());
    }
}
