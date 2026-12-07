//! Start the agent's command, wait for it, and end every process the run
//! left behind.

use std::collections::{BTreeMap, HashSet};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::boundary::{classify, Found, Rule, RunTable, Seen};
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

/// The dispositions a hold replaced: `(signal, previous)`.
struct Saved {
    users: usize,
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

/// Several holds can be alive at once (a run's hold and the wait inside
/// it, or tests in one process): the first one installs, the last one
/// restores.
static HELD: Mutex<Saved> = Mutex::new(Saved {
    users: 0,
    previous: Vec::new(),
});

/// While it lives, SIGTERM, SIGHUP and SIGINT only set flags instead of
/// ending this process, and SIGCHLD has its default disposition so that
/// the child's exit status can be waited for. A signal this process
/// inherited as ignored stays ignored, and is so never passed on: the
/// child inherits it ignored too (`nohup agent-gc run …` keeps working).
/// The orchestrator holds one across the whole run, so that a signal
/// received after the command ended does not interrupt the cleanup. A
/// signal flagged under a hold before the child is spawned is passed on to
/// that child (a SIGTERM just before the start means stop). Once the child
/// has been reaped, `start_and_wait` clears the flags before it returns:
/// nothing flagged during or after that wait reaches a later child, and
/// signals arriving during the cleanup are swallowed. Dropping the last
/// hold restores the previous dispositions and clears the flags.
pub struct SignalHold {
    _private: (),
}

pub fn hold_signals() -> SignalHold {
    let mut state = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if state.users == 0 {
        state.previous.clear();
        for sig in PASSED_ON {
            unsafe {
                let mut current: libc::sigaction = std::mem::zeroed();
                libc::sigaction(sig, std::ptr::null(), &mut current);
                if current.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = note_signal as extern "C" fn(libc::c_int) as usize;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(sig, &action, std::ptr::null_mut());
                state.previous.push((sig, current));
            }
        }
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut action.sa_mask);
            let mut current: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGCHLD, &action, &mut current);
            state.previous.push((libc::SIGCHLD, current));
        }
    }
    state.users += 1;
    SignalHold { _private: () }
}

impl Drop for SignalHold {
    fn drop(&mut self) {
        let mut state = HELD.lock().unwrap_or_else(|e| e.into_inner());
        state.users -= 1;
        if state.users == 0 {
            for (sig, previous) in state.previous.drain(..) {
                unsafe { libc::sigaction(sig, &previous, std::ptr::null_mut()) };
            }
            clear_flags();
        }
    }
}

/// Whether this process is in the terminal's foreground process group, in
/// which case the terminal already delivered SIGINT to the child too.
fn in_foreground() -> bool {
    unsafe { libc::isatty(0) == 1 && libc::tcgetpgrp(0) == libc::getpgrp() }
}

/// Forgets every signal flagged so far.
fn clear_flags() {
    for flag in [&RECEIVED_TERM, &RECEIVED_HUP, &RECEIVED_INT] {
        flag.store(false, Ordering::SeqCst);
    }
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
    let _hold = hold_signals();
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
        match poll(&mut child, s.reap_adopted) {
            Waited::Running => {}
            ended => {
                clear_flags();
                return ended_from(timed_out, ended);
            }
        }
        pass_on_signals(pid);
        let now = Instant::now();
        if timed_out.is_none() && deadline.is_some_and(|d| now >= d) {
            // A child that ended by itself since the last look did not
            // time out.
            if let Some(ended) = ended_by_now(&mut child, s.reap_adopted) {
                clear_flags();
                return ended_from(None, ended);
            }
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

enum Waited {
    Running,
    Done(ExitStatus),
    /// The child cannot be waited for: its status is gone.
    Lost,
}

/// What the run reports for a child that has ended. A status that was lost
/// is 125, never a success.
fn ended_from(timed_out: Option<Instant>, waited: Waited) -> Ended {
    let status = match waited {
        Waited::Done(status) => status,
        Waited::Running | Waited::Lost => {
            note_lost_status();
            return Ended::Exited(125);
        }
    };
    match (timed_out, status.code(), status.signal()) {
        (Some(_), _, _) => Ended::TimedOut,
        (None, Some(code), _) => Ended::Exited(code),
        (None, None, Some(sig)) => Ended::Signaled(sig),
        (None, None, None) => {
            note_lost_status();
            Ended::Exited(125)
        }
    }
}

/// One line on standard error; a closed or broken stream is ignored, since
/// a panic here would replace the status with 101.
fn note_lost_status() {
    use std::io::Write as _;
    let _ = std::io::stderr()
        .lock()
        .write_all(b"agent-gc: the exit status of the command was lost\n");
}

/// The child's end when it has ended, looked at once more.
fn ended_by_now(child: &mut Child, reap_adopted: bool) -> Option<Waited> {
    match poll(child, reap_adopted) {
        Waited::Running => None,
        ended => Some(ended),
    }
}

/// Whether the child has ended. With `reap_adopted`, every other ended
/// child (adopted orphans) is reaped and discarded on the way.
fn poll(child: &mut Child, reap_adopted: bool) -> Waited {
    if !reap_adopted {
        return match child.try_wait() {
            Ok(Some(status)) => Waited::Done(status),
            Ok(None) => Waited::Running,
            Err(_) => Waited::Lost,
        };
    }
    let main = child.id() as libc::pid_t;
    loop {
        let mut raw: libc::c_int = 0;
        let pid = unsafe { libc::waitpid(-1, &mut raw, libc::WNOHANG) };
        if pid == main {
            return Waited::Done(ExitStatus::from_raw(raw));
        }
        if pid > 0 {
            continue;
        }
        if pid == 0 || std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            return Waited::Running;
        }
        return Waited::Lost;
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
        reason: None,
    }
}

/// How long a process gets between SIGTERM and SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(5);
const TERM_POLL: Duration = Duration::from_millis(200);

/// Ends every target in one loop, without a thread per process: SIGTERM
/// to each that is still the same process (pid and start time), then a
/// look every 200 ms for up to five seconds, then SIGKILL to each still
/// alive whose identity is checked once more. A pid whose start time
/// changed belongs to another process and is never signalled. Returns the
/// errors by `(pid, start time)`.
fn end_all(targets: &[(u32, u64)]) -> Vec<((u32, u64), String)> {
    use procs::ProcessTable;
    let same = |pid: u32, start: u64| SystemProcesses.alive(pid, start);
    let mut errors = vec![];
    let mut waiting: Vec<(u32, u64)> = vec![];
    for &(pid, start) in targets {
        if !same(pid, start) {
            continue;
        }
        if procs::signal(pid, libc::SIGTERM) {
            waiting.push((pid, start));
        } else {
            errors.push(((pid, start), format!("process {pid} cannot be signalled")));
        }
    }
    let until = Instant::now() + TERM_GRACE;
    while !waiting.is_empty() && Instant::now() < until {
        std::thread::sleep(TERM_POLL);
        waiting.retain(|&(pid, start)| same(pid, start));
    }
    for (pid, start) in waiting {
        if same(pid, start) {
            procs::signal(pid, libc::SIGKILL);
        }
    }
    errors
}

/// Finds the run's processes and, when `act`, ends them: SIGTERM, then
/// SIGKILL after five seconds. Finding and ending is repeated, at most
/// five rounds, so that what a process starts while it ends is ended too.
/// A process found as the run's in any round stays the run's, whatever a
/// later look says about it; one still in the last snapshot is left.
/// Processes attributed only by place (first look), and new direct
/// children of the wrapper that may be orphans of a process from before
/// the run (any look), are reported as left and never signalled; only
/// those still there at the end are reported. With
/// `reap`, ended children are reaped before each look (the wrapper adopts
/// the run's orphans under the descendants boundary or as pid 1). Returns
/// the items, how many processes could not be attributed, and the last
/// snapshot of the process table.
pub fn end_processes(
    table: &dyn RunTable,
    before: &HashSet<(u32, u64)>,
    rule: &Rule,
    act: bool,
    reap: bool,
) -> (Vec<Item>, usize, Vec<Seen>) {
    let attributed_by = match rule.boundary {
        Boundary::Descendants => "descendants",
        Boundary::Marker => "marker",
        Boundary::Recorded => "recorded",
    };
    let kept_item = |(p, reason): &(Proc, &'static str)| {
        let mut item = process_item(
            p,
            Outcome::Kept,
            attributed_by,
            procs::listening_ports(p.pid),
        );
        item.reason = Some(reason.to_string());
        item
    };
    if reap {
        reap_ended_children();
    }
    let mut rows = table.snapshot();
    let first = classify(before, &rows, rule);
    let unattributed = first.unattributed;
    let place_item = |p: &Proc| process_item(p, Outcome::Left, "place", vec![]);
    let ambiguous_item = |p: &Proc| {
        let mut item = process_item(p, Outcome::Left, "descent", vec![]);
        item.reason = Some("may belong to a process that ran before the run started".to_string());
        item
    };
    if !act {
        let mut by_place: Vec<Item> = first.by_place.iter().map(place_item).collect();
        by_place.extend(first.ambiguous.iter().map(ambiguous_item));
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
        items.extend(first.kept.iter().map(kept_item));
        return (items, unattributed, rows);
    }
    let by_place = first.by_place;
    let mut rounds = Rounds::default();
    let mut found = Found {
        ours: first.ours,
        ambiguous: first.ambiguous,
        kept: first.kept,
        ..Found::default()
    };
    let mut round = 0;
    loop {
        rounds.record(found, |p| {
            process_item(
                p,
                Outcome::Removed,
                attributed_by,
                procs::listening_ports(p.pid),
            )
        });
        let targets = rounds.targets(&rows);
        if targets.is_empty() || round == ROUNDS {
            break;
        }
        round += 1;
        for (key, error) in end_all(&targets) {
            rounds.fail(key, error);
        }
        if reap {
            reap_ended_children();
        }
        rows = table.snapshot();
        found = classify(before, &rows, rule);
    }
    let (mut items, ambiguous, kept) = rounds.finish(&rows);
    // A process found by place may have ended with the processes it hung
    // under: only one still there, the same one, is reported as left.
    let present = present_in(&rows);
    items.extend(
        by_place
            .iter()
            .filter(|p| present.contains(&(p.pid, p.start_time)))
            .map(place_item),
    );
    // Neither is one that may be an orphan of a process from before the
    // run: never signalled, reported only while it is still there.
    items.extend(ambiguous.iter().map(ambiguous_item));
    // Nor is one the user keeps on purpose.
    items.extend(kept.iter().map(kept_item));
    (items, unattributed, rows)
}

/// The processes of a snapshot, by pid and start time.
fn present_in(rows: &[Seen]) -> HashSet<(u32, u64)> {
    rows.iter()
        .map(|s| (s.proc.pid, s.proc.start_time))
        .collect()
}

/// What the rounds of `end_processes` learned, keyed by pid and start time
/// so that a reused pid is another process. A process classified as ours
/// in any round stays ours: a later round may see it re-parented to the
/// wrapper without the run's marker, which makes it look ambiguous, but it
/// is still ended while it is there, and reported as left if it stays.
#[derive(Default)]
struct Rounds {
    ours: BTreeMap<(u32, u64), Item>,
    /// New direct children that may be orphans of a process from before
    /// the run, from every round. Never signalled.
    ambiguous: BTreeMap<(u32, u64), Proc>,
    /// The session's processes the user keeps on purpose, from every
    /// round. Never signalled.
    kept: BTreeMap<(u32, u64), (Proc, &'static str)>,
}

impl Rounds {
    fn record(&mut self, found: Found, item: impl Fn(&Proc) -> Item) {
        for p in &found.ours {
            self.ours
                .entry((p.pid, p.start_time))
                .or_insert_with(|| item(p));
        }
        for p in found.ambiguous {
            self.ambiguous.entry((p.pid, p.start_time)).or_insert(p);
        }
        for (p, reason) in found.kept {
            self.kept
                .entry((p.pid, p.start_time))
                .or_insert((p, reason));
        }
    }

    /// The processes that were ours in any round and are in `rows`.
    fn targets(&self, rows: &[Seen]) -> Vec<(u32, u64)> {
        let present = present_in(rows);
        self.ours
            .keys()
            .filter(|key| present.contains(key))
            .copied()
            .collect()
    }

    fn fail(&mut self, key: (u32, u64), error: String) {
        if let Some(item) = self.ours.get_mut(&key) {
            item.error = Some(error);
        }
    }

    /// The items of the processes that were ours: still in the last
    /// snapshot, left with their error; gone, removed. And the ambiguous
    /// processes that were never ours and are still in the last snapshot,
    /// and likewise the kept ones.
    #[allow(clippy::type_complexity)]
    fn finish(self, rows: &[Seen]) -> (Vec<Item>, Vec<Proc>, Vec<(Proc, &'static str)>) {
        let present = present_in(rows);
        let items = self
            .ours
            .iter()
            .map(|(key, item)| {
                let mut item = item.clone();
                if present.contains(key) {
                    item.outcome = Outcome::Left;
                    if item.error.is_none() {
                        item.error = Some(format!("still running after {ROUNDS} rounds"));
                    }
                } else {
                    item.outcome = Outcome::Removed;
                    item.error = None;
                }
                item
            })
            .collect();
        let ambiguous = self
            .ambiguous
            .into_iter()
            .filter(|(key, _)| !self.ours.contains_key(key) && present.contains(key))
            .map(|(_, p)| p)
            .collect();
        let kept = self
            .kept
            .into_iter()
            .filter(|(key, _)| !self.ours.contains_key(key) && present.contains(key))
            .map(|(_, k)| k)
            .collect();
        (items, ambiguous, kept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::boundary::{classify, EnvRead, Seen, SystemRunTable, MARKER_VARIABLE};
    use crate::run::testing::{
        alive, launch_leftover, marker_rule as rule, ours, unique_marker, Sweep, DISPOSITIONS,
        HELPER,
    };
    use crate::run::{Ended, Kind, Outcome};
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    fn run(command: &[String], env: &[(String, String)], timeout: Option<Duration>) -> Ended {
        let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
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

    /// Runs a shell that leaves the shared `leftover_helper` behind,
    /// detached, in the given mode; returns once the leftover can be seen
    /// by its marker.
    fn leave_behind(marker: &str, mode: &str) {
        let ready = tempfile::tempdir().unwrap();
        let script = format!(
            "{} exit 0",
            launch_leftover(mode, &ready.path().join("ready"))
        );
        assert_eq!(
            run(&sh(&script), &marker_env(marker), None),
            Ended::Exited(0)
        );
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

    fn disposition(sig: libc::c_int) -> (usize, libc::c_int) {
        unsafe {
            let mut current: libc::sigaction = std::mem::zeroed();
            libc::sigaction(sig, std::ptr::null(), &mut current);
            (current.sa_sigaction, current.sa_flags)
        }
    }

    #[test]
    fn an_ignored_hangup_stays_ignored_for_the_child() {
        let _alone = DISPOSITIONS.write().unwrap_or_else(|e| e.into_inner());
        let previous = unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
        let ended = start_and_wait(&Start {
            command: &sh("kill -HUP $$; exit 3"),
            env: &[],
            timeout: None,
            reap_adopted: false,
        });
        let during = disposition(libc::SIGHUP).0;
        unsafe { libc::signal(libc::SIGHUP, previous) };
        assert_eq!(ended, Ended::Exited(3));
        assert_eq!(during, libc::SIG_IGN, "the wrapper must leave it ignored");
    }

    #[test]
    fn holding_signals_restores_the_previous_disposition() {
        let _alone = DISPOSITIONS.write().unwrap_or_else(|e| e.into_inner());
        let before = disposition(libc::SIGTERM);
        let hold = hold_signals();
        assert_eq!(
            disposition(libc::SIGTERM).0,
            note_signal as extern "C" fn(libc::c_int) as usize
        );
        let inner = hold_signals();
        drop(inner);
        assert_ne!(
            disposition(libc::SIGTERM),
            before,
            "nested hold dropped too early"
        );
        drop(hold);
        assert_eq!(disposition(libc::SIGTERM), before);
    }

    /// The child raises SIGTERM at this test process (its parent). That
    /// cannot end the test process: the outer hold has installed the
    /// handler that only sets a flag (or SIGTERM was inherited ignored),
    /// and the write lock keeps every other disposition change out.
    #[test]
    fn flags_are_passed_on_before_the_start_and_cleared_after_the_reap() {
        let _alone = DISPOSITIONS.write().unwrap_or_else(|e| e.into_inner());
        let _hold = hold_signals();
        let wait = |script: &str| {
            start_and_wait(&Start {
                command: &sh(script),
                env: &[],
                timeout: None,
                reap_adopted: false,
            })
        };
        // Flagged before the start: the child is asked to stop. It is
        // passed on right after the spawn, before a shell could set a
        // trap, so the child has none and ends by the signal.
        RECEIVED_TERM.store(true, Ordering::SeqCst);
        let started = Instant::now();
        assert_eq!(wait("exec sleep 5"), Ended::Signaled(libc::SIGTERM));
        assert!(started.elapsed() < Duration::from_secs(3));
        // Flagged while the child ends: nothing is left for a later child.
        assert_eq!(wait("kill -TERM $PPID; exit 0"), Ended::Exited(0));
        assert!(
            !RECEIVED_TERM.load(Ordering::SeqCst),
            "a stale flag survived the wait"
        );
    }

    #[test]
    fn a_lost_status_is_125_never_0() {
        assert_eq!(ended_from(None, Waited::Lost), Ended::Exited(125));
        assert_eq!(
            ended_from(Some(Instant::now()), Waited::Lost),
            Ended::Exited(125)
        );
        // A raw status that is neither an exit nor a signal (stopped).
        let stopped = ExitStatus::from_raw(0x137f);
        assert_eq!(ended_from(None, Waited::Done(stopped)), Ended::Exited(125));
        assert_eq!(
            ended_from(None, Waited::Done(ExitStatus::from_raw(0))),
            Ended::Exited(0)
        );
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

    /// The first snapshot holds a marked process and a hidden one working in
    /// the place; every later snapshot is empty: both are gone. Neither pid
    /// is a real process of this test, so nothing is signalled.
    struct GoneAfterFirst(std::sync::atomic::AtomicUsize);
    impl RunTable for GoneAfterFirst {
        fn snapshot(&self) -> Vec<Seen> {
            if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
                return vec![];
            }
            let row = |pid: u32, marker: EnvRead| Seen {
                proc: Proc {
                    pid,
                    ppid: 1,
                    name: "x".into(),
                    cmdline: "x".into(),
                    start_time: u64::MAX / 2,
                    cwd: Some("/work/project".into()),
                    rss: 0,
                    stopped: false,
                },
                uid: Some(unsafe { libc::geteuid() }),
                marker,
                keep: false,
            };
            vec![
                row(3_999_998, EnvRead::Value("gone-run".into())),
                row(3_999_999, EnvRead::Unreadable),
            ]
        }
    }

    #[test]
    fn a_process_found_by_place_that_went_away_is_not_reported() {
        let places = [std::path::PathBuf::from("/work/project")];
        let mut r = rule("gone-run");
        r.places = &places;
        let table = GoneAfterFirst(std::sync::atomic::AtomicUsize::new(0));
        let (items, _, _) = end_processes(&table, &HashSet::new(), &r, true, false);
        let pids: Vec<Option<u32>> = items.iter().map(|i| i.pid).collect();
        assert_eq!(pids, vec![Some(3_999_998)], "{items:?}");
        assert_eq!(items[0].outcome, Outcome::Removed);
        // In report mode nothing is ended: the single snapshot stands.
        let table = GoneAfterFirst(std::sync::atomic::AtomicUsize::new(0));
        let (items, _, _) = end_processes(&table, &HashSet::new(), &r, false, false);
        assert_eq!(items.len(), 2, "{items:?}");
        assert!(items.iter().all(|i| i.outcome == Outcome::Left));
    }

    /// A wrapper (3_999_900) whose process had a child before the run
    /// (3_999_901), and a new unmarked direct child (3_999_903) that may be
    /// an orphan of it; with `vanish`, the latter is gone from the second
    /// snapshot on, together with a marked child of the wrapper (3_999_904)
    /// that makes the run look again. None of these pids is a real process
    /// of this test, so none is ever signalled.
    struct PriorChild {
        snapshots: std::sync::atomic::AtomicUsize,
        vanish: bool,
    }
    impl RunTable for PriorChild {
        fn snapshot(&self) -> Vec<Seen> {
            let n = self.snapshots.fetch_add(1, Ordering::SeqCst);
            let row = |pid: u32, start: u64, marker: EnvRead| Seen {
                proc: Proc {
                    pid,
                    ppid: 3_999_900,
                    name: "x".into(),
                    cmdline: format!("service {pid}"),
                    start_time: start,
                    cwd: None,
                    rss: 0,
                    stopped: false,
                },
                uid: Some(0),
                marker,
                keep: false,
            };
            let mut rows = vec![row(3_999_901, 10, EnvRead::Absent)];
            if !(self.vanish && n > 0) {
                rows.push(row(3_999_903, 20, EnvRead::Absent));
            }
            if self.vanish && n == 0 {
                rows.push(row(3_999_904, 20, EnvRead::Value("prior-run".into())));
            }
            rows
        }
    }

    #[test]
    fn an_ambiguous_orphan_is_left_and_never_signalled() {
        let mut before = HashSet::new();
        before.insert((3_999_901, 10));
        for act in [true, false] {
            let table = PriorChild {
                snapshots: std::sync::atomic::AtomicUsize::new(0),
                vanish: false,
            };
            let mut r = rule("prior-run");
            r.boundary = Boundary::Descendants;
            r.wrapper = 3_999_900;
            r.prior_children = true;
            let (items, _, _) = end_processes(&table, &before, &r, act, false);
            assert_eq!(items.len(), 1, "act {act}: {items:?}");
            let item = &items[0];
            assert_eq!(item.kind, Kind::Process);
            assert_eq!(item.pid, Some(3_999_903));
            assert_eq!(item.outcome, Outcome::Left);
            assert_eq!(item.error, None);
            assert_eq!(item.attributed_by.as_deref(), Some("descent"));
            assert_eq!(
                item.reason.as_deref(),
                Some("may belong to a process that ran before the run started")
            );
        }
        // One that went away by the last look is not reported.
        let table = PriorChild {
            snapshots: std::sync::atomic::AtomicUsize::new(0),
            vanish: true,
        };
        let mut r = rule("prior-run");
        r.boundary = Boundary::Descendants;
        r.wrapper = 3_999_900;
        r.prior_children = true;
        let (items, _, _) = end_processes(&table, &before, &r, true, false);
        let pids: Vec<Option<u32>> = items.iter().map(|i| i.pid).collect();
        assert_eq!(pids, vec![Some(3_999_904)], "{items:?}");
    }

    /// A wrapper (3_999_910) whose process had a child before the run
    /// (3_999_911), and a marked child of the wrapper (3_999_912) that is
    /// gone from the second snapshot on. With `orphan_below`, an unmarked
    /// child of the marked one (3_999_913) is there from the first
    /// snapshot on and re-parented to the wrapper once its parent is gone.
    /// Without it, an unmarked direct child of the wrapper (3_999_914)
    /// first appears in the second snapshot. None of these pids is a real
    /// process of this test, and no start time matches a real process, so
    /// none is ever signalled.
    struct Reparented {
        snapshots: std::sync::atomic::AtomicUsize,
        orphan_below: bool,
    }
    impl RunTable for Reparented {
        fn snapshot(&self) -> Vec<Seen> {
            let n = self.snapshots.fetch_add(1, Ordering::SeqCst);
            let row = |pid: u32, ppid: u32, start: u64, marker: EnvRead| Seen {
                proc: Proc {
                    pid,
                    ppid,
                    name: "x".into(),
                    cmdline: format!("process {pid}"),
                    start_time: start,
                    cwd: None,
                    rss: 0,
                    stopped: false,
                },
                uid: Some(0),
                marker,
                keep: false,
            };
            let mut rows = vec![row(3_999_911, 3_999_910, 10, EnvRead::Absent)];
            if n == 0 {
                rows.push(row(
                    3_999_912,
                    3_999_910,
                    20,
                    EnvRead::Value("reparent-run".into()),
                ));
            }
            if self.orphan_below {
                let parent = if n == 0 { 3_999_912 } else { 3_999_910 };
                rows.push(row(3_999_913, parent, 20, EnvRead::Unreadable));
            } else if n > 0 {
                rows.push(row(3_999_914, 3_999_910, 20, EnvRead::Absent));
            }
            rows
        }
    }

    /// A session's processes: a marked one to end (3_999_920) and one the
    /// user keeps (3_999_921). Neither pid is a real process of this test,
    /// so nothing is signalled whatever happens; the first is gone from
    /// the second snapshot on, the kept one stays.
    struct Session(std::sync::atomic::AtomicUsize);
    impl RunTable for Session {
        fn snapshot(&self) -> Vec<Seen> {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            let row = |pid: u32, keep: bool| Seen {
                proc: Proc {
                    pid,
                    ppid: 1,
                    name: "x".into(),
                    cmdline: format!("process {pid}"),
                    start_time: 20,
                    cwd: None,
                    rss: 0,
                    stopped: false,
                },
                uid: Some(0),
                marker: EnvRead::Value("w-session/1".into()),
                keep,
            };
            let mut rows = vec![row(3_999_921, true)];
            if n == 0 {
                rows.push(row(3_999_920, false));
            }
            rows
        }
    }

    #[test]
    fn a_kept_process_is_reported_as_kept_and_never_ended() {
        let recorded = HashSet::new();
        for act in [true, false] {
            let table = Session(std::sync::atomic::AtomicUsize::new(0));
            let mut r = rule("w-session");
            r.boundary = Boundary::Recorded;
            r.recorded = Some(&recorded);
            let (items, _, _) = end_processes(&table, &HashSet::new(), &r, act, false);
            let kept: Vec<&Item> = items.iter().filter(|i| i.pid == Some(3_999_921)).collect();
            assert_eq!(kept.len(), 1, "act {act}: {items:?}");
            assert_eq!(kept[0].outcome, Outcome::Kept);
            assert_eq!(kept[0].error, None);
            assert_eq!(kept[0].attributed_by.as_deref(), Some("recorded"));
            assert_eq!(
                kept[0].reason.as_deref(),
                Some("started with AGENT_GC_KEEP=1")
            );
            let ended = items.iter().find(|i| i.pid == Some(3_999_920)).unwrap();
            let expected = if act { Outcome::Removed } else { Outcome::Left };
            assert_eq!(ended.outcome, expected, "{items:?}");
            assert_eq!(items.len(), 2, "{items:?}");
        }
    }

    fn reparented_rule() -> Rule<'static> {
        let mut r = rule("reparent-run");
        r.boundary = Boundary::Descendants;
        r.wrapper = 3_999_910;
        r.prior_children = true;
        r
    }

    fn prior_child() -> HashSet<(u32, u64)> {
        let mut before = HashSet::new();
        before.insert((3_999_911, 10));
        before
    }

    #[test]
    fn a_process_that_was_ours_and_is_still_there_is_left_after_it_is_reparented() {
        let table = Reparented {
            snapshots: std::sync::atomic::AtomicUsize::new(0),
            orphan_below: true,
        };
        let (items, _, _) = end_processes(&table, &prior_child(), &reparented_rule(), true, false);
        let find = |pid: u32| {
            let found: Vec<&Item> = items.iter().filter(|i| i.pid == Some(pid)).collect();
            assert_eq!(found.len(), 1, "{pid}: {items:?}");
            found[0].clone()
        };
        let parent = find(3_999_912);
        assert_eq!(parent.outcome, Outcome::Removed, "{parent:?}");
        let orphan = find(3_999_913);
        assert_eq!(orphan.outcome, Outcome::Left, "{orphan:?}");
        assert_eq!(orphan.attributed_by.as_deref(), Some("descendants"));
        assert!(orphan.error.is_some(), "{orphan:?}");
        assert_eq!(orphan.reason, None);
        assert_eq!(items.len(), 2, "{items:?}");
    }

    #[test]
    fn an_unmarked_direct_child_first_seen_in_a_later_round_is_left_and_not_ended() {
        let table = Reparented {
            snapshots: std::sync::atomic::AtomicUsize::new(0),
            orphan_below: false,
        };
        let (items, _, _) = end_processes(&table, &prior_child(), &reparented_rule(), true, false);
        let pids: Vec<Option<u32>> = items.iter().map(|i| i.pid).collect();
        assert_eq!(pids, vec![Some(3_999_912), Some(3_999_914)], "{items:?}");
        assert_eq!(items[0].outcome, Outcome::Removed);
        let late = &items[1];
        assert_eq!(late.outcome, Outcome::Left);
        assert_eq!(late.error, None);
        assert_eq!(late.attributed_by.as_deref(), Some("descent"));
        assert_eq!(
            late.reason.as_deref(),
            Some("may belong to a process that ran before the run started")
        );
    }

    #[test]
    fn a_child_that_ended_by_the_deadline_is_not_timed_out() {
        let mut child = Command::new("sh").args(["-c", "exit 5"]).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        match ended_by_now(&mut child, false) {
            Some(Waited::Done(status)) => assert_eq!(status.code(), Some(5)),
            _ => panic!("the ended child was not seen"),
        }
    }

    #[test]
    fn detached_leftover_is_found_and_ended() {
        let marker = unique_marker();
        let _sweep = Sweep(marker.clone());
        leave_behind(&marker, "sleep");
        let (items, _, _) = end_processes(
            &SystemRunTable,
            &HashSet::new(),
            &rule(&marker),
            true,
            false,
        );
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
        let (items, _, _) = end_processes(
            &SystemRunTable,
            &HashSet::new(),
            &rule(&marker),
            false,
            false,
        );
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
        let (items, _, _) = end_processes(
            &SystemRunTable,
            &HashSet::new(),
            &rule(&marker),
            true,
            false,
        );
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].outcome, Outcome::Removed);
        assert!(!alive(items[0].pid.unwrap()));
    }

    #[test]
    fn leftover_that_respawns_is_ended_too() {
        let marker = unique_marker();
        let _sweep = Sweep(marker.clone());
        leave_behind(&marker, "respawn");
        let (items, _, _) = end_processes(
            &SystemRunTable,
            &HashSet::new(),
            &rule(&marker),
            true,
            false,
        );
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
