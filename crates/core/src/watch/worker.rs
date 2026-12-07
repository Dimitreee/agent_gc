//! The worker of a watch (`agent-gc watch --run <id>`): follows one Claude
//! Code process, records its descendants, ends what has certainly come
//! loose from a session when that session ends, and does `run`'s cleanup
//! with the recorded boundary when the process exits. Nothing is ended
//! while the process lives, except by `partial`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};

use super::state::{self, Recorded, Watch};
use crate::run::boundary::{owns, EnvRead, Rule, RunTable, Seen};
use crate::run::{after, exec, files, Boundary, Item, Kind, Mode, Outcome, Report};

pub struct WorkerHost<'a> {
    pub table: &'a dyn RunTable,
    pub graveyard: &'a crate::gc::graveyard::Graveyard,
    pub store: &'a crate::store::Store,
    pub home: &'a Path,
    pub run_base: &'a Path,
    pub alive: &'a dyn Fn(u32, u64) -> bool,
}

/// Build a [`WorkerHost`] from what a process has (the store, the
/// environment for the run directory) and run `f` with it. Shared by the
/// detached worker and the background service.
pub fn with_host<R>(
    store: &crate::store::Store,
    home: &Path,
    env: &HashMap<String, String>,
    alive: &dyn Fn(u32, u64) -> bool,
    f: impl FnOnce(&WorkerHost) -> R,
) -> R {
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let run_base =
        crate::run::files::base_dir(env.get("AGENT_GC_RUN_DIR").map(String::as_str), euid);
    let graveyard = crate::gc::graveyard::Graveyard::new(store.root().join("graveyard"));
    let host = WorkerHost {
        table: &crate::run::boundary::SystemRunTable,
        graveyard: &graveyard,
        store,
        home,
        run_base: &run_base,
        alive,
    };
    f(&host)
}

/// How often the descendants are sampled.
const TICK: Duration = Duration::from_secs(5);
/// After Claude Code exits: its own shutdown (MCP servers, background
/// tasks) finishes before the look.
const GRACE: Duration = Duration::from_secs(2);

fn key(s: &Seen) -> (u32, u64) {
    (s.proc.pid, s.proc.start_time)
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn watches(h: &WorkerHost) -> PathBuf {
    state::watches_dir(h.store.root())
}

/// Descendants of the Claude Code process now, to be recorded. Nothing
/// when that process (pid and start time) is not in the rows. Never this
/// process: the worker is the hook's child, so a descendant of Claude
/// Code, until the hook exits.
pub fn sample(rows: &[Seen], claude: (u32, u64)) -> Vec<Recorded> {
    if !rows.iter().any(|s| key(s) == claude) {
        return vec![];
    }
    let me = std::process::id();
    let mut children: HashMap<u32, Vec<&Seen>> = HashMap::new();
    for s in rows {
        children.entry(s.proc.ppid).or_default().push(s);
    }
    let mut out = vec![];
    let mut visited = HashSet::new();
    let mut stack = vec![claude.0];
    while let Some(parent) = stack.pop() {
        for s in children.get(&parent).into_iter().flatten() {
            if s.proc.pid <= 1 || s.proc.pid == me || !visited.insert(s.proc.pid) {
                continue;
            }
            stack.push(s.proc.pid);
            out.push(Recorded {
                pid: s.proc.pid,
                start: s.proc.start_time,
                cwd: s.proc.cwd.clone(),
            });
        }
    }
    out
}

/// The process table without the Claude Code process and its descendants:
/// what `partial` may look at.
struct Detached<'a> {
    table: &'a dyn RunTable,
    claude: (u32, u64),
}

impl RunTable for Detached<'_> {
    fn snapshot(&self) -> Vec<Seen> {
        let rows = self.table.snapshot();
        let under: HashSet<(u32, u64)> = sample(&rows, self.claude)
            .iter()
            .map(|r| (r.pid, r.start))
            .collect();
        rows.into_iter()
            .filter(|s| key(s) != self.claude && !under.contains(&key(s)))
            .collect()
    }
}

/// The processes of another live Claude Code: any Claude Code process but
/// the watch's, everything below one, and what another watch whose Claude
/// Code lives has recorded. A Claude Code started from inside the session
/// (in a kept tmux) carries the session's marker, and so does what it
/// starts outside Bash; while it lives, none of it is this watch's.
struct Others<'a> {
    table: &'a dyn RunTable,
    claude: (u32, u64),
    /// Recorded by other live watches, and what the first look found.
    known: HashSet<(u32, u64)>,
}

impl<'a> Others<'a> {
    fn new(table: &'a dyn RunTable, w: &Watch, h: &WorkerHost) -> Self {
        let dir = watches(h);
        let mut known: HashSet<(u32, u64)> = state::list(&dir)
            .iter()
            .filter(|o| o.id != w.id && (h.alive)(o.claude_pid, o.claude_start))
            .flat_map(|o| state::recorded(&dir, &o.id))
            .map(|r| (r.pid, r.start))
            .collect();
        let claude = (w.claude_pid, w.claude_start);
        known.extend(below_other_claudes(&table.snapshot(), claude));
        Others {
            table,
            claude,
            known,
        }
    }
}

fn below_other_claudes(rows: &[Seen], claude: (u32, u64)) -> HashSet<(u32, u64)> {
    rows.iter()
        .filter(|s| key(s) != claude && super::hook::is_claude(&s.proc))
        .flat_map(|s| {
            sample(rows, key(s))
                .into_iter()
                .map(|r| (r.pid, r.start))
                .chain([key(s)])
        })
        .collect()
}

/// Theirs are shown without a marker: never this watch's, and strangers
/// to its worktrees.
impl RunTable for Others<'_> {
    fn snapshot(&self) -> Vec<Seen> {
        let mut rows = self.table.snapshot();
        let now = below_other_claudes(&rows, self.claude);
        for s in rows.iter_mut() {
            if self.known.contains(&key(s)) || now.contains(&key(s)) {
                s.marker = EnvRead::Absent;
                s.keep = false;
            }
        }
        rows
    }
}

fn rule<'a>(
    w: &Watch,
    run_id: &'a str,
    recorded: &'a HashSet<(u32, u64)>,
    places: &'a [PathBuf],
    typed: &'a [String],
) -> Rule<'a> {
    Rule {
        boundary: Boundary::Recorded,
        // Under the recorded boundary the wrapper is only excluded: this
        // process is never ended, even when recorded or marked.
        wrapper: std::process::id(),
        run_id,
        started: w.claude_start,
        // SAFETY: geteuid has no preconditions.
        uid: unsafe { libc::geteuid() },
        places,
        prior_children: false,
        recorded: Some(recorded),
        claude: Some(w.claude_pid),
        typed,
    }
}

/// What is not checked when a session's transcript cannot be read.
const TRANSCRIPT_UNREAD: &str = "commands you typed (the transcript could not be read)";

/// The commands typed with `!` in all the watch's sessions, read from
/// their transcripts now: a session started or resumed since `w` was read
/// counts too. Also whether a known transcript could not be read.
fn typed(w: &Watch, h: &WorkerHost) -> (Vec<String>, bool) {
    let now = state::get(&watches(h), &w.id);
    let sessions = now.as_ref().map_or(&w.sessions, |n| &n.sessions);
    let mut out = Vec::new();
    let mut unread = false;
    for t in sessions.iter().filter_map(|s| s.transcript.as_deref()) {
        match crate::run::keep::read_typed(t) {
            Some(c) => out.extend(c),
            None => unread = true,
        }
    }
    (out, unread)
}

/// The temp dir of session `n`, as a run directory whose id is the
/// session's marker (see `after`).
fn session_dir(run_base: &Path, w: &Watch, n: u32) -> files::RunDir {
    let tmp = state::temp_dir(run_base, &w.id, n);
    let root = tmp.parent().unwrap_or(run_base).to_path_buf();
    files::RunDir {
        id: state::session_marker(&w.id, n),
        agent_tmp: root.join("agent-tmp"),
        root,
        tmp,
    }
}

/// SessionEnd: end processes marked with this session that are not
/// descendants of Claude Code any more; delete the session's temp dir when
/// nothing of the session is left. Never touches anything else.
pub fn partial(w: &Watch, n: u32, h: &WorkerHost) -> Vec<Item> {
    partial_noting(w, n, h).0
}

/// `partial`, and whether a transcript could not be read.
fn partial_noting(w: &Watch, n: u32, h: &WorkerHost) -> (Vec<Item>, bool) {
    let marker = state::session_marker(&w.id, n);
    let none = HashSet::new();
    let detached = Detached {
        table: h.table,
        claude: (w.claude_pid, w.claude_start),
    };
    let table = Others::new(&detached, w, h);
    let (typed, unread) = typed(w, h);
    let rule = rule(w, &marker, &none, &[], &typed);
    let (mut items, _, _) = exec::end_processes(&table, &none, &rule, true, false);
    // A process of the session still there, under Claude Code too, keeps
    // the temp dir: it is that process's `TMPDIR`.
    let left = items
        .iter()
        .any(|i| i.kind == Kind::Process && i.outcome != Outcome::Removed)
        || h.table
            .snapshot()
            .iter()
            .any(|s| matches!(&s.marker, EnvRead::Value(v) if owns(v, &marker)));
    // (The unfiltered table: another Claude Code's process with this
    // session's marker may use the temp dir too.)
    items.extend(files::temp_item(&session_dir(h.run_base, w, n), true, left));
    (items, unread)
}

/// One journal entry per item acted on or kept, then a summary.
fn journal_run(
    h: &WorkerHost,
    w: &Watch,
    sessions: &[&str],
    items: &[Item],
    label: String,
    checked: &[String],
    not_checked: &[String],
) {
    let ids = sessions.join(",");
    let kind = |k: Kind| match k {
        Kind::Process => "process",
        Kind::Temp => "temp",
        Kind::Worktree => "worktree",
        Kind::Cache => "cache",
    };
    for i in items {
        let action = match (i.outcome, i.kind) {
            (Outcome::Kept, _) => "keep",
            (Outcome::Left, _) => "left",
            (Outcome::Removed, Kind::Process) => "end",
            (Outcome::Removed, Kind::Worktree) => "quarantine-worktree",
            (Outcome::Removed, _) => "delete",
        };
        let target = match (i.kind, i.pid) {
            (Kind::Process, Some(pid)) => pid.to_string(),
            _ => i
                .path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        };
        let what = i
            .command
            .clone()
            .unwrap_or_else(|| kind(i.kind).to_string());
        let mut detail = format!("watch {} · sessions {ids}", w.id);
        if let Some(r) = &i.reason {
            detail.push_str(&format!(" · {r}"));
        }
        let mut e = crate::store::JournalEntry::new(action, target)
            .label(format!("session leftover · {what}"))
            .detail(detail);
        e.bytes = i.bytes.unwrap_or(0);
        let _ = h.store.journal(&e);
    }
    let e = crate::store::JournalEntry::new("session", w.id.clone())
        .label(label)
        .detail(format!(
            "checked: {}; not checked: {}",
            checked.join(", "),
            not_checked.join(", ")
        ));
    let _ = h.store.journal(&e);
}

/// The summary label: the verdict as serialized (lowercase).
fn verdict_label(v: crate::run::Verdict) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// `partial`, journaled.
pub fn partial_journaled(w: &Watch, n: u32, h: &WorkerHost) -> Vec<Item> {
    let (items, unread) = partial_noting(w, n, h);
    let mut not_checked = vec!["everything else (decided when Claude Code exits)".to_string()];
    if unread {
        not_checked.push(TRANSCRIPT_UNREAD.to_string());
    }
    let id = w
        .sessions
        .iter()
        .find(|s| s.n == n)
        .map(|s| s.session_id.as_str())
        .unwrap_or_default();
    let label = format!(
        "{} · partial",
        verdict_label(crate::run::verdict(&items, &[]))
    );
    journal_run(
        h,
        w,
        &[id],
        &items,
        label,
        &[
            "processes marked with the session".to_string(),
            "its temp dir".to_string(),
        ],
        &not_checked,
    );
    items
}

/// `finish`, journaled.
pub fn finish_journaled(w: &Watch, h: &WorkerHost) -> Report {
    let r = finish(w, h);
    let ids: Vec<&str> = w.sessions.iter().map(|s| s.session_id.as_str()).collect();
    journal_run(
        h,
        w,
        &ids,
        &r.items,
        verdict_label(r.verdict),
        &r.checked,
        &r.not_checked,
    );
    r
}

/// When a cache directory came to be: its birth time, else its last
/// change.
fn born(path: &Path) -> Option<SystemTime> {
    let m = std::fs::metadata(path).ok()?;
    m.created().or_else(|_| m.modified()).ok()
}

/// The project's build caches born before the watch was created.
fn caches_before(w: &Watch, home: &Path) -> BTreeSet<PathBuf> {
    let Some(project) = &w.before.project else {
        return BTreeSet::new();
    };
    let created: SystemTime = w.created.into();
    files::caches_of(project, home)
        .into_iter()
        .filter(|c| born(c).is_some_and(|b| b < created))
        .collect()
}

/// The hook leaves the build caches of the "before" record to the worker:
/// they are scanned once, before any comparison. When the watch cannot be
/// updated, every cache there is now counts as before, so that none is
/// taken for the session's.
pub(crate) fn scan_caches(w: &Watch, h: &WorkerHost) -> Watch {
    if w.caches_scanned {
        return w.clone();
    }
    state::scan_caches_once(&watches(h), &w.id, |w| caches_before(w, h.home)).unwrap_or_else(|_| {
        let mut w = w.clone();
        if let Some(project) = &w.before.project {
            w.before.caches = files::caches_of(project, h.home);
        }
        w.caches_scanned = true;
        w
    })
}

/// Another run in progress in the project, or another live watch there:
/// either may own a new worktree. A run directory that records no project
/// (an older version) counts wherever it is.
fn busy(h: &WorkerHost, dir: &Path, me: &str, project: &Path) -> bool {
    state::other_live_watch(dir, project, me, h.alive)
        || files::another_run_in_project(h.run_base, project, h.alive)
}

/// Worktrees deferred by earlier watches of the project, decided by the
/// same rules. They stay in the list until decided: one left busy stays
/// deferred, every other one is forgotten. When the worktree list cannot
/// be read, nothing is decided and they all stay.
fn decide_deferred(
    h: &WorkerHost,
    dir: &Path,
    marker: &str,
    me: &str,
    project: &Path,
) -> Vec<Item> {
    let deferred = state::deferred(dir, project);
    if deferred.is_empty() {
        return vec![];
    }
    let rows = crate::worktrees::list(project);
    // Unreadable now: nothing can be decided, and they all stay deferred.
    if rows.is_empty() {
        return vec![];
    }
    // Everything listed now except the deferred ones is "before": only
    // those can come out as new.
    let worktrees = rows
        .iter()
        .filter(|r| !deferred.contains(&canonical(&r.path)))
        .flat_map(|r| [r.path.clone(), canonical(&r.path)])
        .collect();
    let before = files::Before {
        project: Some(project.to_path_buf()),
        worktrees: Some(worktrees),
        caches: BTreeSet::new(),
    };
    let last = h.table.snapshot();
    let claimed = |p: &Path| deferred.iter().any(|d| d == p);
    let busy = |p: &Path| busy(h, dir, me, p);
    let items = files::new_worktrees(
        &before,
        &files::WorktreeContext {
            graveyard: h.graveyard,
            ttl: crate::gc::graveyard::TTL_FILES,
            act: true,
            processes: &last,
            run_id: marker,
            wrapper: 0,
            // A kept process of another watch has that watch's marker:
            // it is a stranger here and protects the worktree anyway.
            kept: &[],
            claimed: Some(&claimed),
            busy: &busy,
        },
    );
    let decided: Vec<PathBuf> = deferred
        .into_iter()
        .filter(|d| {
            !items
                .iter()
                .any(|i| is_busy_worktree(i) && i.path.as_ref() == Some(d))
        })
        .collect();
    let _ = state::forget_deferred(dir, project, &decided);
    items
}

fn is_busy_worktree(i: &Item) -> bool {
    i.kind == Kind::Worktree && i.reason.as_deref() == Some(files::BUSY)
}

fn is_unclaimed_worktree(i: &Item) -> bool {
    i.kind == Kind::Worktree && i.reason.as_deref() == Some(files::UNCLAIMED)
}

/// Claude Code has exited: `run::after` with the recorded boundary and
/// this watch's marker. A new worktree is the watch's only with evidence
/// (a recorded descendant worked in it); one without is left and reported
/// (`files::UNCLAIMED`), and one a kept process works in is left too. One left because the project is
/// busy (another live watch there, a run in progress) is deferred, and a
/// later finish in the project decides it once nothing is busy.
pub fn finish(w: &Watch, h: &WorkerHost) -> Report {
    let others = Others::new(h.table, w, h);
    // Session markers another Claude Code's processes carry: their
    // `TMPDIR` is that session's temp dir.
    let held: Vec<String> = {
        let rows = h.table.snapshot();
        let now = below_other_claudes(&rows, others.claude);
        rows.into_iter()
            .filter(|s| others.known.contains(&key(s)) || now.contains(&key(s)))
            .filter_map(|s| match s.marker {
                EnvRead::Value(v) => Some(v),
                _ => None,
            })
            .collect()
    };
    let h = &WorkerHost {
        table: &others,
        graveyard: h.graveyard,
        store: h.store,
        home: h.home,
        run_base: h.run_base,
        alive: h.alive,
    };
    let dir = watches(h);
    let w = &scan_caches(w, h);
    let recorded: Vec<Recorded> = state::recorded(&dir, &w.id)
        .into_iter()
        .filter(|r| !others.known.contains(&(r.pid, r.start)))
        .collect();
    let set: HashSet<(u32, u64)> = recorded.iter().map(|r| (r.pid, r.start)).collect();
    let cwds: Vec<PathBuf> = recorded
        .iter()
        .filter_map(|r| r.cwd.as_deref().map(canonical))
        .collect();
    let temps: Vec<files::RunDir> = w
        .sessions
        .iter()
        .map(|s| session_dir(h.run_base, w, s.n))
        .collect();
    let (held, temps): (Vec<files::RunDir>, Vec<files::RunDir>) = temps
        .into_iter()
        .partition(|t| held.iter().any(|v| owns(v, &t.id)));
    let places: Vec<PathBuf> = w
        .before
        .project
        .iter()
        .cloned()
        .chain(temps.iter().map(|t| t.root.clone()))
        .collect();
    let marker = state::marker(&w.id);
    let (typed, unread) = typed(w, h);
    let rule = rule(w, &marker, &set, &places, &typed);
    // A process of the watch that came loose before any sample (a server
    // started with `&`) is not recorded: where it works now, read before
    // anything is ended, is evidence too.
    let cwds: Vec<PathBuf> = h
        .table
        .snapshot()
        .iter()
        .filter(|s| matches!(&s.marker, EnvRead::Value(v) if owns(v, &marker)))
        .filter_map(|s| s.proc.cwd.as_deref().map(canonical))
        .chain(cwds)
        .collect();
    let claimed = |p: &Path| cwds.iter().any(|c| c.starts_with(p));
    let is_busy = |p: &Path| busy(h, &dir, &w.id, p);
    let a = after::after(&after::Leftovers {
        table: h.table,
        graveyard: h.graveyard,
        home: h.home,
        base: h.run_base,
        before: &w.before,
        processes_before: &HashSet::new(),
        rule: &rule,
        act: true,
        reap: false,
        temps: &temps,
        wrapper: 0,
        claimed: Some(&claimed),
        busy: &is_busy,
    });
    let mut items = a.items;
    items.extend(held.iter().filter_map(|t| files::temp_item(t, true, true)));
    if let Some(project) = &w.before.project {
        // A deferred worktree is another watch's, waiting to be decided:
        // not reported as one this watch has no evidence for.
        let deferred = state::deferred(&dir, project);
        items.retain(|i| {
            !(is_unclaimed_worktree(i) && i.path.as_ref().is_some_and(|p| deferred.contains(p)))
        });
        if !busy(h, &dir, &w.id, project) {
            let theirs = decide_deferred(h, &dir, &marker, &w.id, project);
            let mine: Vec<PathBuf> = items.iter().filter_map(|i| i.path.clone()).collect();
            items.extend(
                theirs
                    .into_iter()
                    .filter(|i| i.path.as_ref().is_none_or(|p| !mine.contains(p))),
            );
        }
        for i in items.iter().filter(|i| is_busy_worktree(i)) {
            if let Some(path) = &i.path {
                let _ = state::defer_worktree(&dir, project, path);
            }
        }
    }
    let mut not_checked = a.not_checked;
    not_checked.push("temp files of programs that ignore TMPDIR (macOS mktemp)".to_string());
    if unread {
        not_checked.push(TRANSCRIPT_UNREAD.to_string());
    }
    let verdict = crate::run::verdict(&items, &a.unknown);
    let status = crate::run::exit_status(
        &crate::run::Ended::Exited(0),
        Mode::Clean,
        crate::run::OnUnknown::Warn,
        &items,
        !a.unknown.is_empty(),
    );
    Report {
        schema: 1,
        run: w.id.clone(),
        command: vec!["claude".to_string()],
        started: w.created,
        seconds: (chrono::Utc::now() - w.created).num_milliseconds().max(0) as f64 / 1000.0,
        agent_status: None,
        status,
        mode: Mode::Clean,
        boundary: Boundary::Recorded,
        verdict,
        items,
        checked: a.checked,
        not_checked,
        unattributed_processes: a.unattributed,
        unknown: a.unknown,
    }
}

/// The pause before the stale pass looks again whether Claude Code is gone.
const RECHECK: Duration = Duration::from_millis(100);

/// Every unfinished watch whose Claude Code is gone and whose worker is
/// gone too (machine slept, worker killed) is finished and marked done.
/// Returns how many. A folder marked done but not moved (a worker died in
/// between) is moved first.
pub fn finish_stale(h: &WorkerHost) -> usize {
    let dir = watches(h);
    state::move_done(&dir);
    let Some(start) = crate::run::own_start_time() else {
        return 0;
    };
    let me = std::process::id();
    let mut finished = 0;
    for w in state::list(&dir) {
        if (h.alive)(w.claude_pid, w.claude_start)
            || state::read_owner(&dir, &w.id).is_some_and(|(p, s)| (h.alive)(p, s))
        {
            continue;
        }
        // One read that missed it is not an exit (as in the worker loop).
        std::thread::sleep(RECHECK);
        if (h.alive)(w.claude_pid, w.claude_start)
            || !state::take_ownership(&dir, &w.id, me, start, h.alive).unwrap_or(false)
        {
            continue;
        }
        // Finished by another meanwhile.
        let Some(w) = state::get(&dir, &w.id) else {
            continue;
        };
        let _report = finish_journaled(&w, h);
        if state::mark_done(&dir, &w.id).is_ok() {
            finished += 1;
        }
    }
    finished
}

/// The loop: record every 5 s, partial on each newly ended session, finish
/// on exit (+ 2 s grace), mark done, then finish stale watches. With
/// `stop`, returns without finishing: a later worker or the service does.
pub fn work(id: &str, h: &WorkerHost, stop: &AtomicBool) -> Result<()> {
    work_with(id, h, stop, TICK, GRACE)
}

pub(crate) fn work_with(
    id: &str,
    h: &WorkerHost,
    stop: &AtomicBool,
    tick: Duration,
    grace: Duration,
) -> Result<()> {
    let dir = watches(h);
    let start = crate::run::own_start_time().context("cannot read when this process started")?;
    if !state::take_ownership(&dir, id, std::process::id(), start, h.alive)? {
        return Ok(());
    }
    let w = state::get(&dir, id).with_context(|| format!("no watch {id}"))?;
    // Before any comparison of caches.
    let w = scan_caches(&w, h);
    let claude = (w.claude_pid, w.claude_start);
    let mut exits = crate::live::exits::ExitWatcher::new().ok();
    if let Some(e) = &mut exits {
        e.set(&[claude.0]);
    }
    let mut handled: HashSet<u32> = HashSet::new();
    // A failed record is journaled once until one succeeds again.
    let mut failing = false;
    // Stale watches are finished after the first look at this one, so that
    // their cleanup does not leave the new session unsampled for seconds.
    let mut stale_done = false;
    loop {
        loop {
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            let rows = h.table.light();
            // An empty read is a failed read, not an empty machine.
            if !rows.is_empty() {
                // A reused pid is another process: Claude Code may have
                // exited; the look after the grace tells.
                if !rows.iter().any(|s| key(s) == claude) {
                    break;
                }
                match state::record(&dir, id, &sample(&rows, claude)) {
                    Ok(()) => failing = false,
                    Err(e) if !failing => {
                        failing = true;
                        super::hook::journal_error(h.store, "watch", &e);
                    }
                    Err(_) => {}
                }
                drop(rows);
                if !std::mem::replace(&mut stale_done, true) {
                    finish_stale(h);
                }
                if let Some(now) = state::get(&dir, id) {
                    for s in &now.sessions {
                        if !s.ended {
                            // Resumed: its next end is handled again.
                            handled.remove(&s.n);
                        } else if handled.insert(s.n) {
                            let _items = partial_journaled(&now, s.n, h);
                        }
                    }
                }
            }
            let exited = match &mut exits {
                Some(e) => e.wait(tick).contains(&claude.0),
                None => {
                    std::thread::sleep(tick);
                    false
                }
            };
            if exited {
                break;
            }
        }
        let until = Instant::now() + grace;
        while Instant::now() < until {
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50).min(grace));
        }
        // One read that missed it is not an exit.
        if !(h.alive)(claude.0, claude.1) {
            break;
        }
    }
    let w = state::get(&dir, id).unwrap_or(w);
    let _report = finish_journaled(&w, h);
    state::mark_done(&dir, id)?;
    finish_stale(h);
    Ok(())
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
