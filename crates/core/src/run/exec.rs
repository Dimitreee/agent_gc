//! Start the agent's command, wait for it, and end every process the run
//! left behind.

use std::collections::{BTreeMap, HashSet};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::boundary::{classify, Rule, RunTable};
use super::{Boundary, Ended, Item, Kind, Outcome};
use crate::procs::{self, Proc, SystemProcesses};

/// After `--timeout`, how long the child gets between SIGTERM and SIGKILL.
const KILL_AFTER: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);
/// Rounds of find-and-end before what is still alive is reported as left.
const ROUNDS: usize = 5;

pub struct Start<'a> {
    pub command: &'a [String],
    pub env: &'a [(String, String)],
    pub timeout: Option<Duration>,
    /// True only with `Boundary::Descendants`: wait with `waitpid(-1)` and
    /// discard adopted children. False: wait for the one child only.
    pub reap_adopted: bool,
}

/// Makes this process the reaper of its orphaned descendants
/// (`PR_SET_CHILD_SUBREAPER`). Returns whether that worked; always false
/// outside Linux.
#[cfg(target_os = "linux")]
pub fn become_reaper() -> bool {
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == 0 }
}

#[cfg(not(target_os = "linux"))]
pub fn become_reaper() -> bool {
    false
}

static RECEIVED_TERM: AtomicBool = AtomicBool::new(false);
static RECEIVED_HUP: AtomicBool = AtomicBool::new(false);
static RECEIVED_INT: AtomicBool = AtomicBool::new(false);

extern "C" fn note_signal(sig: libc::c_int) {
    match sig {
        libc::SIGTERM => RECEIVED_TERM.store(true, Ordering::SeqCst),
        libc::SIGHUP => RECEIVED_HUP.store(true, Ordering::SeqCst),
        libc::SIGINT => RECEIVED_INT.store(true, Ordering::SeqCst),
        _ => {}
    }
}

const PASSED_ON: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT];

/// How many waits have the handlers installed, and the dispositions they
/// replaced. Several waits can run at once in one process (tests): the
/// first one installs, the last one restores.
static HANDLERS: Mutex<(usize, Vec<libc::sigaction>)> = Mutex::new((0, Vec::new()));

/// The handlers for SIGTERM, SIGHUP and SIGINT, installed while it lives.
struct Handlers;

impl Handlers {
    fn install() -> Handlers {
        let mut state = HANDLERS.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 == 0 {
            state.1.clear();
            for sig in PASSED_ON {
                unsafe {
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction = note_signal as extern "C" fn(libc::c_int) as usize;
                    action.sa_flags = libc::SA_RESTART;
                    libc::sigemptyset(&mut action.sa_mask);
                    let mut previous: libc::sigaction = std::mem::zeroed();
                    libc::sigaction(sig, &action, &mut previous);
                    state.1.push(previous);
                }
            }
        }
        state.0 += 1;
        Handlers
    }
}

impl Drop for Handlers {
    fn drop(&mut self) {
        let mut state = HANDLERS.lock().unwrap_or_else(|e| e.into_inner());
        state.0 -= 1;
        if state.0 == 0 {
            for (sig, previous) in PASSED_ON.iter().zip(state.1.iter()) {
                unsafe { libc::sigaction(*sig, previous, std::ptr::null_mut()) };
            }
            state.1.clear();
        }
    }
}

/// Whether this process is in the terminal's foreground process group, in
/// which case the terminal already delivered SIGINT to the child too.
fn in_foreground() -> bool {
    unsafe { libc::isatty(0) == 1 && libc::tcgetpgrp(0) == libc::getpgrp() }
}

/// Passes on the signals this process received since the last call.
fn pass_on_signals(child: u32) {
    if RECEIVED_TERM.swap(false, Ordering::SeqCst) {
        procs::signal(child, libc::SIGTERM);
    }
    if RECEIVED_HUP.swap(false, Ordering::SeqCst) {
        procs::signal(child, libc::SIGHUP);
    }
    if RECEIVED_INT.swap(false, Ordering::SeqCst) && !in_foreground() {
        procs::signal(child, libc::SIGINT);
    }
}

/// Starts the command with standard input, output and error inherited and
/// the extra environment added, passes on SIGTERM, SIGHUP and SIGINT, and
/// waits for it to end.
pub fn start_and_wait(s: &Start) -> Ended {
    let Some((program, args)) = s.command.split_first() else {
        return Ended::NotStarted(127);
    };
    let _handlers = Handlers::install();
    let mut child = match Command::new(program)
        .args(args)
        .envs(s.env.iter().map(|(k, v)| (k, v)))
        .spawn()
    {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ended::NotStarted(127),
        Err(_) => return Ended::NotStarted(126),
    };
    let pid = child.id();
    let deadline = s.timeout.map(|t| Instant::now() + t);
    let mut timed_out: Option<Instant> = None;
    let mut killed = false;
    loop {
        if let Some(status) = poll(&mut child, s.reap_adopted) {
            return match (timed_out, status.code(), status.signal()) {
                (Some(_), _, _) => Ended::TimedOut,
                (None, Some(code), _) => Ended::Exited(code),
                (None, None, Some(sig)) => Ended::Signaled(sig),
                (None, None, None) => Ended::Exited(0),
            };
        }
        pass_on_signals(pid);
        let now = Instant::now();
        if timed_out.is_none() && deadline.is_some_and(|d| now >= d) {
            procs::signal(pid, libc::SIGTERM);
            timed_out = Some(now);
        }
        if !killed && timed_out.is_some_and(|t| now >= t + KILL_AFTER) {
            procs::signal(pid, libc::SIGKILL);
            killed = true;
        }
        std::thread::sleep(POLL);
    }
}

/// The child's status once it has ended. With `reap_adopted`, every other
/// ended child (adopted orphans) is reaped and discarded on the way.
fn poll(child: &mut Child, reap_adopted: bool) -> Option<ExitStatus> {
    if !reap_adopted {
        // An error here means the child cannot be waited for at all;
        // treat it as ended rather than wait forever.
        return match child.try_wait() {
            Ok(status) => status,
            Err(_) => Some(ExitStatus::from_raw(0)),
        };
    }
    let main = child.id() as libc::pid_t;
    loop {
        let mut raw: libc::c_int = 0;
        let pid = unsafe { libc::waitpid(-1, &mut raw, libc::WNOHANG) };
        if pid == main {
            return Some(ExitStatus::from_raw(raw));
        }
        if pid > 0 {
            continue;
        }
        if pid == 0 || std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            return None;
        }
        // No child left to wait for: the main child was reaped elsewhere.
        return Some(ExitStatus::from_raw(0));
    }
}

/// Reaps ended children without blocking: under the descendants boundary
/// the wrapper adopts the run's orphans, and an ended one stays in the
/// process table, still counted as a descendant, until it is reaped.
fn reap_ended_children() {
    let mut raw: libc::c_int = 0;
    while unsafe { libc::waitpid(-1, &mut raw, libc::WNOHANG) } > 0 {}
}

fn process_item(p: &Proc, outcome: Outcome, attributed_by: &str, ports: Vec<u16>) -> Item {
    Item {
        kind: Kind::Process,
        outcome,
        pid: Some(p.pid),
        command: Some(p.cmdline.clone()),
        ports,
        attributed_by: Some(attributed_by.to_string()),
        path: None,
        bytes: None,
        entries: None,
        error: None,
    }
}

/// Finds the run's processes and, when `act`, ends them: SIGTERM, then
/// SIGKILL after five seconds, several at a time. Finding and ending is
/// repeated, at most five rounds, so that what a process starts while it
/// ends is ended too. Processes attributed only by place are reported as
/// left and never signalled. Returns the items and how many processes
/// could not be attributed.
pub fn end_processes(
    table: &dyn RunTable,
    before: &HashSet<(u32, u64)>,
    rule: &Rule,
    act: bool,
) -> (Vec<Item>, usize) {
    let attributed_by = match rule.boundary {
        Boundary::Descendants => "descendants",
        Boundary::Marker => "marker",
    };
    let first = classify(before, &table.snapshot(), rule);
    let unattributed = first.unattributed;
    let by_place: Vec<Item> = first
        .by_place
        .iter()
        .map(|p| process_item(p, Outcome::Left, "place", vec![]))
        .collect();
    if !act {
        let mut items: Vec<Item> = first
            .ours
            .iter()
            .map(|p| {
                process_item(
                    p,
                    Outcome::Left,
                    attributed_by,
                    procs::listening_ports(p.pid),
                )
            })
            .collect();
        items.extend(by_place);
        return (items, unattributed);
    }
    // Keyed by (pid, start time) so that a reused pid is a new item.
    let mut ended: BTreeMap<(u32, u64), Item> = BTreeMap::new();
    let mut found = first.ours;
    for _ in 0..ROUNDS {
        if found.is_empty() {
            break;
        }
        for p in &found {
            ended.entry((p.pid, p.start_time)).or_insert_with(|| {
                process_item(
                    p,
                    Outcome::Removed,
                    attributed_by,
                    procs::listening_ports(p.pid),
                )
            });
        }
        let errors: Vec<(u32, u64, String)> = std::thread::scope(|scope| {
            let workers: Vec<_> = found
                .iter()
                .map(|p| {
                    let (pid, start) = (p.pid, p.start_time);
                    scope.spawn(move || {
                        procs::terminate(&SystemProcesses, pid, start)
                            .err()
                            .map(|e| (pid, start, e.to_string()))
                    })
                })
                .collect();
            workers
                .into_iter()
                .filter_map(|w| w.join().ok().flatten())
                .collect()
        });
        for (pid, start, error) in errors {
            if let Some(item) = ended.get_mut(&(pid, start)) {
                item.error = Some(error);
            }
        }
        if rule.boundary == Boundary::Descendants {
            reap_ended_children();
        }
        found = classify(before, &table.snapshot(), rule).ours;
    }
    let still: HashSet<(u32, u64)> = found.iter().map(|p| (p.pid, p.start_time)).collect();
    for p in &found {
        ended
            .entry((p.pid, p.start_time))
            .or_insert_with(|| process_item(p, Outcome::Removed, attributed_by, vec![]));
    }
    let mut items: Vec<Item> = ended
        .into_iter()
        .map(|(key, mut item)| {
            if still.contains(&key) {
                item.outcome = Outcome::Left;
                if item.error.is_none() {
                    item.error = Some(format!("still running after {ROUNDS} rounds"));
                }
            } else {
                item.error = None;
            }
            item
        })
        .collect();
    items.extend(by_place);
    (items, unattributed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::boundary::{classify, Rule, SystemRunTable, MARKER_VARIABLE};
    use crate::run::{Boundary, Ended, Kind, Outcome};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const HELPER: &str = "run::exec::tests::leftover_helper";
    const MODE_VARIABLE: &str = "AGENT_GC_TEST_LEFTOVER";

    fn unique_marker() -> String {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        format!(
            "t{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn rule(marker: &str) -> Rule<'_> {
        Rule {
            boundary: Boundary::Marker,
            wrapper: std::process::id(),
            run_id: marker,
            started: 0,
            uid: unsafe { libc::getuid() },
            places: &[],
        }
    }

    /// Kills, when dropped, every process still carrying the test's marker.
    struct Sweep(String);
    impl Drop for Sweep {
        fn drop(&mut self) {
            let found = classify(&HashSet::new(), &SystemRunTable.snapshot(), &rule(&self.0));
            for p in found.ours {
                crate::procs::signal(p.pid, libc::SIGKILL);
            }
        }
    }

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    fn run(command: &[String], env: &[(String, String)], timeout: Option<Duration>) -> Ended {
        start_and_wait(&Start {
            command,
            env,
            timeout,
            reap_adopted: false,
        })
    }

    fn marker_env(marker: &str) -> Vec<(String, String)> {
        vec![(MARKER_VARIABLE.into(), marker.into())]
    }

    /// Runs a shell that leaves this test binary's `leftover_helper` behind,
    /// detached, in the given mode; returns once the leftover can be seen
    /// by its marker.
    fn leave_behind(marker: &str, mode: &str) {
        let exe = std::env::current_exe().unwrap();
        let mut env = marker_env(marker);
        env.push(("LEFTOVER_EXE".into(), exe.to_string_lossy().into()));
        env.push((MODE_VARIABLE.into(), mode.into()));
        let script = format!(
            "nohup \"$LEFTOVER_EXE\" --exact {HELPER} --ignored --nocapture \
             >/dev/null 2>&1 </dev/null & exit 0"
        );
        assert_eq!(run(&sh(&script), &env, None), Ended::Exited(0));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let found = classify(&HashSet::new(), &SystemRunTable.snapshot(), &rule(marker));
            if found.ours.iter().any(|p| p.cmdline.contains(HELPER)) {
                return;
            }
            assert!(Instant::now() < deadline, "the leftover never showed up");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn ours(marker: &str) -> Vec<crate::procs::Proc> {
        classify(&HashSet::new(), &SystemRunTable.snapshot(), &rule(marker)).ours
    }

    fn alive(pid: u32) -> bool {
        use crate::procs::ProcessTable;
        crate::procs::SystemProcesses
            .list_light()
            .into_iter()
            .find(|p| p.pid == pid)
            .is_some_and(|p| crate::procs::SystemProcesses.alive(pid, p.start_time))
    }

    static TERM_RECEIVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    extern "C" fn note_term(_: libc::c_int) {
        TERM_RECEIVED.store(true, Ordering::SeqCst);
    }

    /// A leftover for the tests above, started as a copy of this test
    /// binary so that its environment can be read on macOS too. The mode
    /// comes from `AGENT_GC_TEST_LEFTOVER`: `sleep` sleeps, `ignore-term`
    /// sleeps and ignores SIGTERM, `respawn` starts a `sleep` leftover on
    /// SIGTERM and then exits.
    #[test]
    #[ignore]
    fn leftover_helper() {
        let Ok(mode) = std::env::var(MODE_VARIABLE) else {
            return;
        };
        let until = Instant::now() + Duration::from_secs(60);
        match mode.as_str() {
            "ignore-term" => unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
            },
            "respawn" => unsafe {
                libc::signal(libc::SIGTERM, note_term as *const () as libc::sighandler_t);
            },
            _ => {}
        }
        while Instant::now() < until {
            if TERM_RECEIVED.load(Ordering::SeqCst) {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", HELPER, "--ignored", "--nocapture"])
                    .env(MODE_VARIABLE, "sleep")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap();
                std::process::exit(0);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn exit_status_of_the_child_is_returned() {
        assert_eq!(run(&sh("exit 7"), &[], None), Ended::Exited(7));
        assert_eq!(run(&sh("exit 0"), &[], None), Ended::Exited(0));
    }

    #[test]
    fn missing_command_is_127_and_unrunnable_is_126() {
        assert_eq!(
            run(&["/no/such/cmd".to_string()], &[], None),
            Ended::NotStarted(127)
        );
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "#!/bin/sh\nexit 0\n").unwrap();
        let unrunnable = vec![file.path().to_string_lossy().to_string()];
        assert_eq!(run(&unrunnable, &[], None), Ended::NotStarted(126));
    }

    #[test]
    fn child_killed_by_signal_is_signaled() {
        assert_eq!(
            run(&sh("kill -TERM $$"), &[], None),
            Ended::Signaled(libc::SIGTERM)
        );
    }

    #[test]
    fn timeout_ends_the_child() {
        let started = Instant::now();
        let ended = run(&sh("exec sleep 30"), &[], Some(Duration::from_millis(300)));
        assert_eq!(ended, Ended::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn environment_reaches_the_child() {
        let marker = unique_marker();
        let tmp = tempfile::tempdir().unwrap();
        let mut env = marker_env(&marker);
        env.push(("TMPDIR".into(), tmp.path().to_string_lossy().into()));
        let script = format!(
            "test \"$AGENT_GC_RUN\" = {marker} && test \"$TMPDIR\" = '{}'",
            tmp.path().display()
        );
        assert_eq!(run(&sh(&script), &env, None), Ended::Exited(0));
        assert_eq!(
            run(&sh("test -z \"$TMPDIR\""), &env, None),
            Ended::Exited(1)
        );
    }

    #[test]
    fn detached_leftover_is_found_and_ended() {
        let marker = unique_marker();
        let _sweep = Sweep(marker.clone());
        leave_behind(&marker, "sleep");
        let (items, _) = end_processes(&SystemRunTable, &HashSet::new(), &rule(&marker), true);
        assert_eq!(items.len(), 1, "{items:?}");
        let item = &items[0];
        assert_eq!(item.kind, Kind::Process);
        assert_eq!(item.outcome, Outcome::Removed);
        assert!(item.command.as_deref().unwrap().contains(HELPER));
        assert_eq!(item.attributed_by.as_deref(), Some("marker"));
        assert_eq!(item.error, None);
        assert!(!alive(item.pid.unwrap()));
        assert!(ours(&marker).is_empty());
    }

    #[test]
    fn report_mode_ends_nothing() {
        let marker = unique_marker();
        let _sweep = Sweep(marker.clone());
        leave_behind(&marker, "sleep");
        let (items, _) = end_processes(&SystemRunTable, &HashSet::new(), &rule(&marker), false);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].outcome, Outcome::Left);
        assert_eq!(items[0].error, None);
        assert!(alive(items[0].pid.unwrap()));
    }

    #[test]
    fn leftover_that_ignores_sigterm_is_killed() {
        let marker = unique_marker();
        let _sweep = Sweep(marker.clone());
        leave_behind(&marker, "ignore-term");
        let (items, _) = end_processes(&SystemRunTable, &HashSet::new(), &rule(&marker), true);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].outcome, Outcome::Removed);
        assert!(!alive(items[0].pid.unwrap()));
    }

    #[test]
    fn leftover_that_respawns_is_ended_too() {
        let marker = unique_marker();
        let _sweep = Sweep(marker.clone());
        leave_behind(&marker, "respawn");
        let (items, _) = end_processes(&SystemRunTable, &HashSet::new(), &rule(&marker), true);
        assert!(
            items.len() >= 2,
            "the respawned process was missed: {items:?}"
        );
        assert!(
            items.iter().all(|i| i.outcome == Outcome::Removed),
            "{items:?}"
        );
        assert!(ours(&marker).is_empty());
    }
}
