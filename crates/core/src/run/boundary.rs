//! Which live processes belong to a run: every descendant of the wrapper
//! (where the wrapper is a child subreaper) except what its process had
//! before the run and, when it had such children, new direct children
//! without the run's marker (reported, never ended); or every process
//! carrying the run's marker in its environment; or, for a watched
//! session, every process recorded as the session's or carrying its
//! marker, except those the user keeps on purpose (`keep`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use super::keep::{hidden_multiplexer, kept_reason};
use super::Boundary;
use crate::procs::Proc;

/// The environment variable the wrapper sets in the command's environment.
pub const MARKER_VARIABLE: &str = "AGENT_GC_RUN";
/// `AGENT_GC_KEEP=1` in a process's environment: the user keeps it.
pub const KEEP_VARIABLE: &str = "AGENT_GC_KEEP";

/// What was learned about a process's marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvRead {
    Value(String),
    /// The environment was read and has no marker.
    Absent,
    /// The environment could not be read.
    Unreadable,
}

#[derive(Clone, Debug)]
pub struct Seen {
    pub proc: Proc,
    pub uid: Option<u32>,
    pub marker: EnvRead,
    /// The readable environment holds `AGENT_GC_KEEP=1`. Read in the same
    /// pass as the marker, with the same limits: false wherever the
    /// environment cannot be read (on macOS, that of system binaries).
    pub keep: bool,
}

pub trait RunTable {
    /// Every live process with the value of its `AGENT_GC_RUN`.
    fn snapshot(&self) -> Vec<Seen>;
    /// A cheaper read for frequent sampling: pid, parent, start time and
    /// working directory are filled; the rest (command line, user,
    /// marker) may be missing, so nothing is decided from it but who
    /// descends from whom.
    fn light(&self) -> Vec<Seen> {
        self.snapshot()
    }
}

pub struct SystemRunTable;

impl RunTable for SystemRunTable {
    fn snapshot(&self) -> Vec<Seen> {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut sys = System::new();
        let mut kind = ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_cwd(UpdateKind::Always)
            .with_user(UpdateKind::Always)
            .with_memory();
        if cfg!(not(target_os = "linux")) {
            kind = kind.with_environ(UpdateKind::Always);
        }
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
        sys.processes()
            .values()
            // Threads are not processes, and a zombie has already ended.
            .filter(|p| p.thread_kind().is_none() && p.status() != sysinfo::ProcessStatus::Zombie)
            .map(|p| {
                let pid = p.pid().as_u32();
                let (marker, keep) = read_marker(p, pid);
                Seen {
                    proc: Proc {
                        pid,
                        ppid: p.parent().map(|x| x.as_u32()).unwrap_or(0),
                        name: p.name().to_string_lossy().to_string(),
                        cmdline: p
                            .cmd()
                            .iter()
                            .map(|a| a.to_string_lossy())
                            .collect::<Vec<_>>()
                            .join(" "),
                        start_time: p.start_time(),
                        cwd: p.cwd().map(|c| c.to_path_buf()),
                        rss: p.memory(),
                        stopped: p.status() == sysinfo::ProcessStatus::Stop,
                    },
                    uid: p.user_id().map(|u| **u),
                    marker,
                    keep,
                }
            })
            .collect()
    }

    /// Pid, parent, start time and working directory only: no command
    /// line, user or environment.
    fn light(&self) -> Vec<Seen> {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut sys = System::new();
        let kind = ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always);
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
        sys.processes()
            .values()
            .filter(|p| p.thread_kind().is_none() && p.status() != sysinfo::ProcessStatus::Zombie)
            .map(|p| Seen {
                proc: Proc {
                    pid: p.pid().as_u32(),
                    ppid: p.parent().map(|x| x.as_u32()).unwrap_or(0),
                    name: p.name().to_string_lossy().to_string(),
                    cmdline: String::new(),
                    start_time: p.start_time(),
                    cwd: p.cwd().map(|c| c.to_path_buf()),
                    rss: 0,
                    stopped: false,
                },
                uid: None,
                marker: EnvRead::Unreadable,
                keep: false,
            })
            .collect()
    }
}

/// The marker and whether the process is kept (`AGENT_GC_KEEP=1`), from
/// one read of its environment. On Linux `/proc/<pid>/environ` tells "read
/// but empty" from "not ours to read"; elsewhere an empty environment is
/// taken as unreadable. An unreadable environment is never kept.
#[cfg(target_os = "linux")]
fn read_marker(_p: &sysinfo::Process, pid: u32) -> (EnvRead, bool) {
    match std::fs::read(format!("/proc/{pid}/environ")) {
        Ok(bytes) => marker_in(
            bytes
                .split(|b| *b == 0)
                .filter_map(|e| std::str::from_utf8(e).ok().map(str::to_string)),
        ),
        Err(_) => (EnvRead::Unreadable, false),
    }
}

#[cfg(not(target_os = "linux"))]
fn read_marker(p: &sysinfo::Process, _pid: u32) -> (EnvRead, bool) {
    if p.environ().is_empty() {
        return (EnvRead::Unreadable, false);
    }
    marker_in(p.environ().iter().map(|e| e.to_string_lossy().to_string()))
}

fn marker_in(entries: impl Iterator<Item = String>) -> (EnvRead, bool) {
    let prefix = format!("{MARKER_VARIABLE}=");
    let keep_entry = format!("{KEEP_VARIABLE}=1");
    let mut marker = EnvRead::Absent;
    let mut keep = false;
    for entry in entries {
        if let Some(value) = entry.strip_prefix(&prefix) {
            if marker == EnvRead::Absent {
                marker = EnvRead::Value(value.to_string());
            }
        } else if entry == keep_entry {
            keep = true;
        }
    }
    (marker, keep)
}

pub struct Rule<'a> {
    pub boundary: Boundary,
    pub wrapper: u32,
    pub run_id: &'a str,
    /// Seconds, as `Proc::start_time`.
    pub started: u64,
    pub uid: u32,
    /// The project root and the run directory.
    pub places: &'a [PathBuf],
    /// Whether the wrapper's process already had children before the run
    /// (`service & exec agent-gc run …`). Then an orphan of such a child
    /// is re-parented to the wrapper too, and a new direct child of the
    /// wrapper without the run's marker cannot be told from it.
    pub prior_children: bool,
    /// Under `Boundary::Recorded`: the processes recorded as the session's,
    /// by pid and start time. `None` for `run`.
    pub recorded: Option<&'a HashSet<(u32, u64)>>,
    /// Under `Boundary::Recorded`: the watched Claude Code process. A
    /// multiplexer above it is never the session's. `None` for `run`.
    pub claude: Option<u32>,
    /// Under `Boundary::Recorded`: the commands the user typed with `!` in
    /// the watch's sessions; what they started is kept. Empty for `run`.
    pub typed: &'a [String],
}

#[derive(Debug, Default)]
pub struct Found {
    pub ours: Vec<Proc>,
    /// Unreadable newcomers whose working directory is inside a run place.
    pub by_place: Vec<Proc>,
    /// Unreadable newcomers that could be neither ruled in nor out.
    pub unattributed: usize,
    /// New direct children of the wrapper without the run's marker, while
    /// the wrapper's process had children before the run: they may be
    /// orphans of those. Never ended; what hangs below them is not looked
    /// at.
    pub ambiguous: Vec<Proc>,
    /// Under `Boundary::Recorded`: the session's processes the user keeps
    /// on purpose, with why. Never ended, never in `ours`.
    pub kept: Vec<(Proc, &'static str)>,
}

/// A marker belongs to the run when it is the run's id or a nested run's
/// (`<id>/<inner>`).
pub fn owns(marker: &str, run_id: &str) -> bool {
    !run_id.is_empty()
        && (marker == run_id
            || marker
                .strip_prefix(run_id)
                .is_some_and(|rest| rest.starts_with('/')))
}

pub fn platform_boundary() -> Boundary {
    if cfg!(target_os = "linux") {
        Boundary::Descendants
    } else {
        Boundary::Marker
    }
}

/// A process whose environment cannot be read (a macOS system binary): a
/// newcomer of the user is found by place when it works inside a run
/// place, else counted; never ended. Shared by the marker and the
/// recorded boundary.
fn unreadable_newcomer(found: &mut Found, before: &HashSet<(u32, u64)>, s: &Seen, rule: &Rule) {
    let new = !before.contains(&(s.proc.pid, s.proc.start_time))
        && s.proc.start_time >= rule.started
        && s.uid == Some(rule.uid);
    if !new {
        return;
    }
    let inside = s
        .proc
        .cwd
        .as_ref()
        .is_some_and(|c| rule.places.iter().any(|p| c.starts_with(p)));
    if inside {
        found.by_place.push(s.proc.clone());
    } else {
        found.unattributed += 1;
    }
}

pub fn classify(before: &HashSet<(u32, u64)>, after: &[Seen], rule: &Rule) -> Found {
    let mut found = Found::default();
    let excluded = |pid: u32| pid == 0 || pid == 1 || pid == rule.wrapper;
    match rule.boundary {
        // As pid 1 every orphan of the system would be a descendant.
        Boundary::Descendants if rule.wrapper <= 1 => {}
        Boundary::Descendants => {
            let mut children: HashMap<u32, Vec<&Seen>> = HashMap::new();
            for s in after {
                children.entry(s.proc.ppid).or_default().push(s);
            }
            let mut visited = HashSet::new();
            let mut stack = vec![rule.wrapper];
            while let Some(parent) = stack.pop() {
                for s in children.get(&parent).into_iter().flatten() {
                    if !visited.insert(s.proc.pid) {
                        continue;
                    }
                    // A child the wrapper's process already had before the
                    // run (`service & exec agent-gc run …`) is not the run's,
                    // and what hangs below it is not looked at.
                    if before.contains(&(s.proc.pid, s.proc.start_time)) {
                        continue;
                    }
                    // When it had such children, a new direct child without
                    // the run's marker may be one of their orphans,
                    // re-parented to the wrapper: never taken, and not
                    // descended through.
                    let marked = matches!(&s.marker, EnvRead::Value(v) if owns(v, rule.run_id));
                    if rule.prior_children && parent == rule.wrapper && !marked {
                        if !excluded(s.proc.pid) {
                            found.ambiguous.push(s.proc.clone());
                        }
                        continue;
                    }
                    if !excluded(s.proc.pid) {
                        stack.push(s.proc.pid);
                        found.ours.push(s.proc.clone());
                    }
                }
            }
        }
        Boundary::Marker if rule.run_id.is_empty() || rule.wrapper == 0 => {}
        Boundary::Marker => {
            for s in after.iter().filter(|s| !excluded(s.proc.pid)) {
                match &s.marker {
                    EnvRead::Value(v) if owns(v, rule.run_id) => found.ours.push(s.proc.clone()),
                    EnvRead::Unreadable => unreadable_newcomer(&mut found, before, s, rule),
                    _ => {}
                }
            }
        }
        Boundary::Recorded => {
            let none = HashSet::new();
            let recorded = rule.recorded.unwrap_or(&none);
            let marked = |s: &Seen| matches!(&s.marker, EnvRead::Value(v) if owns(v, rule.run_id));
            let ours = |s: &Seen| recorded.contains(&(s.proc.pid, s.proc.start_time)) || marked(s);
            // A multiplexer is the session's when it is ours, or hidden
            // (see `hidden_multiplexer`).
            let sessions = |s: &Seen| {
                ours(s) || hidden_multiplexer(s, after, rule.started, rule.claude, &marked)
            };
            for s in after.iter().filter(|s| !excluded(s.proc.pid)) {
                if ours(s) {
                    match kept_reason(s, after, &sessions, rule.typed) {
                        Some(reason) => found.kept.push((s.proc.clone(), reason)),
                        None => found.ours.push(s.proc.clone()),
                    }
                } else if s.marker == EnvRead::Unreadable {
                    unreadable_newcomer(&mut found, before, s, rule);
                }
            }
        }
    }
    found.ours.sort_by_key(|p| p.pid);
    found.kept.sort_by_key(|(p, _)| p.pid);
    found.by_place.sort_by_key(|p| p.pid);
    found.ambiguous.sort_by_key(|p| p.pid);
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    fn seen(pid: u32, ppid: u32, start: u64, marker: EnvRead, cwd: &str) -> Seen {
        Seen {
            proc: Proc {
                pid,
                ppid,
                name: "x".into(),
                cmdline: "x".into(),
                start_time: start,
                cwd: Some(PathBuf::from(cwd)),
                rss: 0,
                stopped: false,
            },
            uid: Some(501),
            marker,
            keep: false,
        }
    }

    fn rule<'a>(boundary: Boundary, places: &'a [PathBuf]) -> Rule<'a> {
        Rule {
            boundary,
            wrapper: 100,
            run_id: "ab12",
            started: 1000,
            uid: 501,
            places,
            prior_children: false,
            recorded: None,
            claude: None,
            typed: &[],
        }
    }

    fn pids(procs: &[Proc]) -> Vec<u32> {
        let v: Vec<u32> = procs.iter().map(|p| p.pid).collect();
        v
    }

    #[test]
    fn owns_exact_and_nested() {
        assert!(owns("ab12", "ab12"));
        assert!(owns("ab12/cd34", "ab12"));
        assert!(!owns("ab123", "ab12"));
        assert!(!owns("cd34", "ab12"));
        assert!(!owns("", ""));
        assert!(!owns("/x", ""));
        assert!(!owns("ab12", ""));
    }

    #[test]
    fn empty_run_id_owns_nothing_under_the_marker_boundary() {
        let after = vec![
            seen(200, 1, 1001, EnvRead::Value("".into()), "/"),
            seen(201, 1, 1001, EnvRead::Value("/x".into()), "/"),
        ];
        let mut r = rule(Boundary::Marker, &[]);
        r.run_id = "";
        assert!(classify(&HashSet::new(), &after, &r).ours.is_empty());
    }

    #[test]
    fn a_wrapper_of_0_or_1_finds_nothing() {
        let after = vec![
            seen(1, 0, 1000, EnvRead::Absent, "/"),
            seen(101, 1, 1001, EnvRead::Absent, "/"),
            seen(102, 0, 1001, EnvRead::Absent, "/"),
        ];
        for wrapper in [0, 1] {
            let mut r = rule(Boundary::Descendants, &[]);
            r.wrapper = wrapper;
            let found = classify(&HashSet::new(), &after, &r);
            assert!(found.ours.is_empty());
        }
    }

    #[test]
    fn a_child_the_wrapper_had_before_is_not_ours_nor_its_children() {
        let after = vec![
            // Started before the run (in `before`), with a child of its own.
            seen(101, 100, 900, EnvRead::Absent, "/"),
            seen(102, 101, 1001, EnvRead::Absent, "/"),
            // A sibling started during the run.
            seen(103, 100, 1001, EnvRead::Absent, "/"),
        ];
        let mut known = HashSet::new();
        known.insert((101, 900));
        let found = classify(&known, &after, &rule(Boundary::Descendants, &[]));
        assert_eq!(pids(&found.ours), vec![103]);
    }

    #[test]
    fn as_pid_1_the_marker_boundary_still_finds_marked_processes() {
        let after = vec![
            seen(1, 0, 1000, EnvRead::Value("ab12".into()), "/"),
            seen(7, 1, 1001, EnvRead::Value("ab12".into()), "/"),
            seen(8, 1, 1001, EnvRead::Value("zz99".into()), "/"),
        ];
        let mut r = rule(Boundary::Marker, &[]);
        r.wrapper = 1;
        let found = classify(&HashSet::new(), &after, &r);
        assert_eq!(pids(&found.ours), vec![7]);
        r.wrapper = 0;
        assert!(classify(&HashSet::new(), &after, &r).ours.is_empty());
    }

    #[test]
    fn never_walks_through_pid_1_or_0() {
        let after = vec![
            seen(1, 100, 1000, EnvRead::Absent, "/"),
            seen(0, 100, 1000, EnvRead::Absent, "/"),
            seen(500, 1, 1001, EnvRead::Absent, "/"),
            seen(501, 0, 1001, EnvRead::Absent, "/"),
            seen(101, 100, 1001, EnvRead::Absent, "/"),
        ];
        let found = classify(&HashSet::new(), &after, &rule(Boundary::Descendants, &[]));
        assert_eq!(pids(&found.ours), vec![101]);
    }

    #[test]
    fn results_are_sorted_by_pid() {
        let after = vec![
            seen(103, 100, 1001, EnvRead::Absent, "/"),
            seen(101, 100, 1001, EnvRead::Absent, "/"),
            seen(102, 101, 1001, EnvRead::Absent, "/"),
        ];
        let found = classify(&HashSet::new(), &after, &rule(Boundary::Descendants, &[]));
        assert_eq!(pids(&found.ours), vec![101, 102, 103]);
    }

    #[test]
    fn without_prior_children_an_unmarked_direct_child_is_ours() {
        let after = vec![
            seen(101, 100, 1001, EnvRead::Absent, "/"),
            seen(102, 101, 1002, EnvRead::Unreadable, "/"),
        ];
        let found = classify(&HashSet::new(), &after, &rule(Boundary::Descendants, &[]));
        assert_eq!(pids(&found.ours), vec![101, 102]);
        assert!(found.ambiguous.is_empty());
    }

    /// The wrapper's process had a child (101) before the run. A new direct
    /// child without the run's marker (103) may be an orphan of it: it is
    /// ambiguous, and its own descendants are not reported at all.
    #[test]
    fn with_prior_children_an_unmarked_new_direct_child_is_ambiguous() {
        let after = vec![
            seen(101, 100, 900, EnvRead::Absent, "/"),
            seen(103, 100, 1001, EnvRead::Absent, "/"),
            seen(104, 103, 1002, EnvRead::Absent, "/"),
            seen(105, 100, 1001, EnvRead::Unreadable, "/"),
            seen(106, 100, 1001, EnvRead::Value("zz99".into()), "/"),
        ];
        let mut known = HashSet::new();
        known.insert((101, 900));
        let mut r = rule(Boundary::Descendants, &[]);
        r.prior_children = true;
        let found = classify(&known, &after, &r);
        assert!(found.ours.is_empty(), "{:?}", found.ours);
        assert_eq!(pids(&found.ambiguous), vec![103, 105, 106]);
    }

    #[test]
    fn with_prior_children_a_marked_direct_child_and_what_hangs_below_are_ours() {
        let after = vec![
            seen(101, 100, 900, EnvRead::Absent, "/"),
            seen(103, 100, 1001, EnvRead::Value("ab12".into()), "/"),
            seen(104, 103, 1002, EnvRead::Absent, "/"),
            seen(107, 104, 1003, EnvRead::Unreadable, "/"),
            seen(108, 100, 1001, EnvRead::Value("ab12/cd34".into()), "/"),
        ];
        let mut known = HashSet::new();
        known.insert((101, 900));
        let mut r = rule(Boundary::Descendants, &[]);
        r.prior_children = true;
        let found = classify(&known, &after, &r);
        assert_eq!(pids(&found.ours), vec![103, 104, 107, 108]);
        assert!(found.ambiguous.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn snapshot_lists_processes_not_threads() {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
        let me = std::process::id();
        let thread_ids: Vec<u32> = std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .filter(|tid| *tid != me)
            .collect();
        assert!(!thread_ids.is_empty());
        let rows = SystemRunTable.snapshot();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        thread.join().unwrap();
        for row in rows {
            assert!(
                !thread_ids.contains(&row.proc.pid),
                "thread {} listed as a process",
                row.proc.pid
            );
        }
    }

    fn recorded_rule<'a>(recorded: &'a HashSet<(u32, u64)>) -> Rule<'a> {
        let mut r = rule(Boundary::Recorded, &[]);
        r.recorded = Some(recorded);
        r
    }

    #[test]
    fn recorded_boundary_takes_recorded_and_marked() {
        let after = vec![
            seen(101, 1, 1001, EnvRead::Absent, "/"),
            seen(102, 1, 1001, EnvRead::Value("ab12/3".into()), "/"),
            seen(103, 1, 1001, EnvRead::Absent, "/"),
            seen(104, 1, 1001, EnvRead::Unreadable, "/"),
            seen(105, 1, 1001, EnvRead::Value("zz99".into()), "/"),
        ];
        let recorded: HashSet<(u32, u64)> = [(101, 1001)].into();
        let found = classify(&HashSet::new(), &after, &recorded_rule(&recorded));
        assert_eq!(pids(&found.ours), vec![101, 102]);
        assert!(found.kept.is_empty());
        assert!(found.by_place.is_empty());
        // 104: unreadable, new, outside every place.
        assert_eq!(found.unattributed, 1);
    }

    /// Final review I2: as under the marker boundary, a newcomer whose
    /// environment cannot be read is found by place and reported, or
    /// counted; one from before Claude Code started, or of another user,
    /// is not looked at.
    #[test]
    fn recorded_boundary_finds_unreadable_newcomers_by_place() {
        let places = vec![PathBuf::from("/proj")];
        let mut other_user = seen(204, 1, 1001, EnvRead::Unreadable, "/proj");
        other_user.uid = Some(0);
        let after = vec![
            seen(201, 1, 1001, EnvRead::Unreadable, "/proj/sub"),
            seen(202, 1, 1001, EnvRead::Unreadable, "/elsewhere"),
            seen(203, 1, 999, EnvRead::Unreadable, "/proj"),
            other_user,
            seen(205, 1, 1001, EnvRead::Unreadable, "/proj"),
        ];
        let recorded: HashSet<(u32, u64)> = [(205, 1001)].into();
        let mut r = recorded_rule(&recorded);
        r.places = &places;
        let found = classify(&HashSet::new(), &after, &r);
        assert_eq!(pids(&found.ours), vec![205]);
        assert_eq!(pids(&found.by_place), vec![201]);
        assert_eq!(found.unattributed, 1);
    }

    #[test]
    fn recorded_boundary_ignores_reused_pid() {
        let after = vec![seen(10, 1, 6, EnvRead::Absent, "/")];
        let recorded: HashSet<(u32, u64)> = [(10, 5)].into();
        let found = classify(&HashSet::new(), &after, &recorded_rule(&recorded));
        assert!(found.ours.is_empty(), "{:?}", found.ours);
    }

    #[test]
    fn recorded_boundary_never_takes_the_wrapper_or_pid_1() {
        let after = vec![
            seen(1, 0, 1000, EnvRead::Value("ab12".into()), "/"),
            seen(100, 1, 1000, EnvRead::Value("ab12".into()), "/"),
            seen(101, 100, 1001, EnvRead::Value("ab12".into()), "/"),
        ];
        let recorded: HashSet<(u32, u64)> = [(1, 1000), (100, 1000)].into();
        let found = classify(&HashSet::new(), &after, &recorded_rule(&recorded));
        assert_eq!(pids(&found.ours), vec![101]);
    }

    #[test]
    fn keep_variable_is_kept() {
        let mut keep = seen(102, 1, 1001, EnvRead::Value("ab12".into()), "/");
        keep.keep = true;
        let after = vec![seen(101, 1, 1001, EnvRead::Value("ab12".into()), "/"), keep];
        let recorded = HashSet::new();
        let found = classify(&HashSet::new(), &after, &recorded_rule(&recorded));
        assert_eq!(pids(&found.ours), vec![101]);
        let kept: Vec<(u32, &str)> = found.kept.iter().map(|(p, r)| (p.pid, *r)).collect();
        assert_eq!(kept, vec![(102, "started with AGENT_GC_KEEP=1")]);
    }

    fn named(mut s: Seen, name: &str, cmdline: &str) -> Seen {
        s.proc.name = name.into();
        s.proc.cmdline = cmdline.into();
        s
    }

    /// R13: macOS `/usr/bin/screen` hides its environment and daemonises
    /// before it can be recorded. Started during the session, not above
    /// Claude Code, with a marked process below it: it is the session's.
    #[test]
    fn unreadable_screen_with_marked_pane_is_the_sessions() {
        let screen = |start: u64| {
            named(
                seen(60, 1, start, EnvRead::Unreadable, "/"),
                "SCREEN",
                "SCREEN -dmS x",
            )
        };
        let rows = |start: u64| {
            vec![
                seen(50, 1, 900, EnvRead::Absent, "/"),
                screen(start),
                seen(61, 60, 1001, EnvRead::Unreadable, "/"),
                seen(62, 61, 1001, EnvRead::Value("ab12/1".into()), "/"),
                seen(63, 62, 1002, EnvRead::Value("ab12/1".into()), "/"),
            ]
        };
        let recorded = HashSet::new();
        let mut r = recorded_rule(&recorded);
        r.claude = Some(50);
        let found = classify(&HashSet::new(), &rows(1001), &r);
        assert!(found.ours.is_empty(), "{:?}", found.ours);
        let kept: Vec<(u32, &str)> = found.kept.iter().map(|(p, r)| (p.pid, *r)).collect();
        let inside = "runs inside a terminal multiplexer the session started";
        assert_eq!(kept, vec![(62, inside), (63, inside)]);
        // Started before the session: not the session's.
        let found = classify(&HashSet::new(), &rows(999), &r);
        assert_eq!(pids(&found.ours), vec![62, 63]);
        assert!(found.kept.is_empty());
        // Without a marked process below it, a recorded one below it is
        // not kept.
        let unmarked = vec![
            screen(1001),
            seen(61, 60, 1001, EnvRead::Unreadable, "/"),
            seen(64, 61, 1001, EnvRead::Unreadable, "/"),
        ];
        let recorded: HashSet<(u32, u64)> = [(64, 1001)].into();
        let mut r = recorded_rule(&recorded);
        r.claude = Some(50);
        let found = classify(&HashSet::new(), &unmarked, &r);
        assert_eq!(pids(&found.ours), vec![64]);
        assert!(found.kept.is_empty());
    }

    #[test]
    fn unreadable_screen_claude_runs_in_is_not() {
        let after = vec![
            named(
                seen(10, 1, 1001, EnvRead::Unreadable, "/"),
                "screen",
                "SCREEN",
            ),
            seen(11, 10, 1001, EnvRead::Absent, "/"),
            seen(12, 11, 1002, EnvRead::Value("ab12/1".into()), "/"),
            seen(13, 12, 1002, EnvRead::Value("ab12/1".into()), "/"),
        ];
        let recorded = HashSet::new();
        let mut r = recorded_rule(&recorded);
        r.claude = Some(11);
        let found = classify(&HashSet::new(), &after, &r);
        assert_eq!(pids(&found.ours), vec![12, 13]);
        assert!(found.kept.is_empty());
        // Unknown Claude Code process: the rule cannot be applied.
        r.claude = None;
        let found = classify(&HashSet::new(), &after, &r);
        assert_eq!(pids(&found.ours), vec![12, 13]);
    }

    /// `run` is unchanged: the keep rules belong to the recorded boundary.
    #[test]
    fn the_keep_rules_do_not_apply_to_run() {
        let mut keep = seen(101, 100, 1001, EnvRead::Value("ab12".into()), "/");
        keep.keep = true;
        for boundary in [Boundary::Descendants, Boundary::Marker] {
            let found = classify(&HashSet::new(), &[keep.clone()], &rule(boundary, &[]));
            assert_eq!(pids(&found.ours), vec![101]);
            assert!(found.kept.is_empty());
        }
    }

    #[test]
    fn keep_is_read_in_the_same_pass_as_the_marker() {
        let read = |entries: &[&str]| marker_in(entries.iter().map(|e| e.to_string()));
        assert_eq!(
            read(&["AGENT_GC_RUN=w-1/2", "AGENT_GC_KEEP=1"]),
            (EnvRead::Value("w-1/2".into()), true)
        );
        assert_eq!(
            read(&["AGENT_GC_KEEP=1", "PATH=/bin"]),
            (EnvRead::Absent, true)
        );
        assert_eq!(read(&["AGENT_GC_KEEP=0"]), (EnvRead::Absent, false));
        assert_eq!(read(&["AGENT_GC_KEEP="]), (EnvRead::Absent, false));
        assert_eq!(read(&["AGENT_GC_KEEPER=1"]), (EnvRead::Absent, false));
    }

    #[test]
    fn descendants_boundary_takes_the_whole_tree_and_nothing_else() {
        let after = vec![
            seen(100, 1, 1000, EnvRead::Absent, "/"),
            seen(101, 100, 1001, EnvRead::Absent, "/"),
            seen(102, 101, 1002, EnvRead::Absent, "/"),
            seen(200, 1, 1003, EnvRead::Value("ab12".into()), "/"),
        ];
        let found = classify(&HashSet::new(), &after, &rule(Boundary::Descendants, &[]));
        assert_eq!(pids(&found.ours), vec![101, 102]);
        assert!(found.by_place.is_empty());
        assert_eq!(found.unattributed, 0);
    }

    #[test]
    fn marker_boundary_takes_marked_processes_wherever_they_hang() {
        let after = vec![
            seen(200, 1, 1001, EnvRead::Value("ab12".into()), "/"),
            seen(201, 1, 1001, EnvRead::Value("ab12/ff00".into()), "/"),
            seen(202, 1, 1001, EnvRead::Value("zz99".into()), "/"),
            seen(203, 1, 1001, EnvRead::Absent, "/"),
        ];
        let found = classify(&HashSet::new(), &after, &rule(Boundary::Marker, &[]));
        assert_eq!(pids(&found.ours), vec![200, 201]);
    }

    #[test]
    fn marker_boundary_unreadable_new_process_is_placed_or_counted() {
        let places = [PathBuf::from("/work/project")];
        let r = rule(Boundary::Marker, &places);
        let inside = seen(300, 1, 1001, EnvRead::Unreadable, "/work/project/sub");
        let outside = seen(301, 1, 1001, EnvRead::Unreadable, "/elsewhere");
        let found = classify(&HashSet::new(), &[inside.clone(), outside.clone()], &r);
        assert_eq!(pids(&found.by_place), vec![300]);
        assert_eq!(found.unattributed, 1);
        assert!(found.ours.is_empty());

        let mut known = HashSet::new();
        known.insert((300, 1001));
        known.insert((301, 1001));
        let found = classify(&known, &[inside.clone(), outside.clone()], &r);
        assert!(found.by_place.is_empty());
        assert_eq!(found.unattributed, 0);

        let old = seen(302, 1, 999, EnvRead::Unreadable, "/work/project");
        let mut other_user = seen(303, 1, 1001, EnvRead::Unreadable, "/work/project");
        other_user.uid = Some(0);
        let mut unknown_user = seen(304, 1, 1001, EnvRead::Unreadable, "/work/project");
        unknown_user.uid = None;
        let found = classify(&HashSet::new(), &[old, other_user, unknown_user], &r);
        assert!(found.by_place.is_empty());
        assert_eq!(found.unattributed, 0);
    }

    #[test]
    fn never_takes_the_wrapper_or_pid_1() {
        let after = vec![
            seen(1, 0, 1000, EnvRead::Value("ab12".into()), "/"),
            seen(100, 1, 1000, EnvRead::Value("ab12".into()), "/"),
            seen(101, 100, 1001, EnvRead::Value("ab12".into()), "/"),
        ];
        for boundary in [Boundary::Descendants, Boundary::Marker] {
            let found = classify(&HashSet::new(), &after, &rule(boundary, &[]));
            assert_eq!(pids(&found.ours), vec![101]);
        }
    }

    /// Sleeps so that a test can spawn this test binary as a child whose
    /// environment is readable (system binaries hide theirs on macOS).
    #[test]
    #[ignore]
    fn sleeper_helper() {
        std::thread::sleep(std::time::Duration::from_secs(30));
    }

    struct Guard(Child);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn snapshot_leaves_out_ended_processes_not_yet_reaped() {
        let mut child = Guard(
            Command::new("sh")
                .args(["-c", "exit 0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        // Not waited for yet: it stays in the table as a zombie.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let listed = SystemRunTable.snapshot().iter().any(|s| s.proc.pid == pid);
        let _ = child.0.wait();
        assert!(!listed, "the zombie {pid} was listed");
    }

    #[test]
    fn system_table_reads_the_marker_of_a_real_child() {
        let marker = format!("t-{}", std::process::id());
        let child = Guard(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "run::boundary::tests::sleeper_helper",
                    "--ignored",
                    "--nocapture",
                ])
                .env(MARKER_VARIABLE, &marker)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let mut read = None;
        for _ in 0..40 {
            let rows = SystemRunTable.snapshot();
            read = rows
                .into_iter()
                .find(|s| s.proc.pid == pid)
                .map(|s| s.marker);
            if read == Some(EnvRead::Value(marker.clone())) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(read, Some(EnvRead::Value(marker)));
    }

    #[test]
    fn system_table_reads_the_keep_variable_of_a_real_child() {
        let marker = format!("k-{}", std::process::id());
        let child = Guard(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "run::boundary::tests::sleeper_helper",
                    "--ignored",
                    "--nocapture",
                ])
                .env(MARKER_VARIABLE, &marker)
                .env(KEEP_VARIABLE, "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let mut read = None;
        for _ in 0..40 {
            read = SystemRunTable
                .snapshot()
                .into_iter()
                .find(|s| s.proc.pid == pid)
                .map(|s| (s.marker, s.keep));
            if read == Some((EnvRead::Value(marker.clone()), true)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(read, Some((EnvRead::Value(marker), true)));
    }
}
