//! `agent-gc run`: types, modes and decisions.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use after::After;

pub mod after;
pub mod boundary;
pub mod config;
pub mod exec;
pub mod files;
pub mod keep;
pub mod report;
#[cfg(test)]
pub(crate) mod testing;

/// What the run does about what the agent left behind.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Clean,
    Strict,
    Report,
}

/// What happens when something could not be inspected or attributed.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OnUnknown {
    Fail,
    Warn,
}

/// How the run decides what belongs to the agent.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Boundary {
    Descendants,
    Marker,
    /// A watched session's: the processes recorded as its descendants, and
    /// those carrying its marker. Not used by `run`.
    Recorded,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Process,
    Temp,
    Worktree,
    Cache,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Removed,
    Left,
    Kept,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Clean,
    Cleaned,
    Left,
    Unknown,
}

/// How the agent's command ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Exited(i32),
    Signaled(i32),
    TimedOut,
    /// The command could not be run: 126 (not executable) or 127 (not found).
    NotStarted(i32),
}

/// One thing the run found.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Item {
    pub kind: Kind,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<u16>,
    /// "descendants", "marker", "recorded" or "place".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Why something was left or kept, when the outcome alone does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The machine-readable result of a run.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Report {
    pub schema: u32,
    pub run: String,
    pub command: Vec<String>,
    pub started: DateTime<Utc>,
    pub seconds: f64,
    pub agent_status: Option<i32>,
    pub status: i32,
    pub mode: Mode,
    pub boundary: Boundary,
    pub verdict: Verdict,
    pub items: Vec<Item>,
    pub checked: Vec<String>,
    pub not_checked: Vec<String>,
    pub unattributed_processes: usize,
    /// Reasons something could not be inspected.
    pub unknown: Vec<String>,
}

/// Left beats unknown beats cleaned beats clean. Kept items never count.
pub fn verdict(items: &[Item], unknown: &[String]) -> Verdict {
    if items.iter().any(|i| i.outcome == Outcome::Left) {
        Verdict::Left
    } else if !unknown.is_empty() {
        Verdict::Unknown
    } else if items.iter().any(|i| i.outcome == Outcome::Removed) {
        Verdict::Cleaned
    } else {
        Verdict::Clean
    }
}

/// The status `agent-gc run` exits with. The agent's own status always
/// wins; otherwise 90 (left) is decided before 91 (something could not be
/// checked: `unknown` holds a reason, whatever the verdict).
pub fn exit_status(
    ended: &Ended,
    mode: Mode,
    on_unknown: OnUnknown,
    items: &[Item],
    unknown: bool,
) -> i32 {
    match *ended {
        Ended::Exited(status) if status != 0 => return status,
        Ended::Exited(_) => {}
        Ended::Signaled(signal) => return 128 + signal,
        Ended::TimedOut => return 124,
        Ended::NotStarted(status) => return status,
    }
    let failed = match mode {
        Mode::Report => return 0,
        Mode::Clean => items
            .iter()
            .any(|i| i.outcome == Outcome::Left && i.error.is_some()),
        Mode::Strict => items.iter().any(|i| i.outcome != Outcome::Kept),
    };
    if failed {
        90
    } else if unknown && on_unknown == OnUnknown::Fail {
        91
    } else {
        0
    }
}

/// `fail` when the `CI` environment variable is set and not empty.
pub fn default_on_unknown(ci: Option<&str>) -> OnUnknown {
    match ci {
        Some(value) if !value.is_empty() => OnUnknown::Fail,
        _ => OnUnknown::Warn,
    }
}

/// How `agent-gc run` was asked to behave.
pub struct Options {
    pub mode: Mode,
    pub on_unknown: OnUnknown,
    pub timeout: Option<Duration>,
    /// Handled by the caller, which decides whether to print the text.
    pub quiet: bool,
}

/// What a run needs from the machine it runs on.
pub struct Host<'a> {
    pub table: &'a dyn boundary::RunTable,
    pub graveyard: &'a crate::gc::graveyard::Graveyard,
    pub cwd: &'a Path,
    pub home: &'a Path,
    /// Where run directories are made.
    pub base: &'a Path,
    /// The marker of a run this one runs inside, if any.
    pub outer_marker: Option<&'a str>,
    /// `platform_boundary()` outside tests.
    pub boundary: Boundary,
    /// The folder of the watched Claude Code processes: a new worktree is
    /// left while a live one works in the same project.
    pub watches: Option<&'a Path>,
}

/// A run's report, and the run directory when it was kept.
pub struct Finished {
    pub report: Report,
    pub kept_run_dir: Option<PathBuf>,
}

/// When this process started, in the unit of `Proc::start_time`.
pub(crate) fn own_start_time() -> Option<u64> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let pid = Pid::from_u32(std::process::id());
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    sys.process(pid).map(|p| p.start_time())
}

/// Runs the command and removes, according to the mode, what it left.
/// Fails only before the command starts; after that a report always comes
/// back.
pub fn run(host: &Host, opts: &Options, command: &[String]) -> anyhow::Result<Finished> {
    use crate::procs::ProcessTable;
    if command.is_empty() {
        anyhow::bail!("no command to run");
    }
    // A signal received during the cleanup must not end the wrapper.
    let _hold = exec::hold_signals();
    let wrapper = std::process::id();
    let act = matches!(opts.mode, Mode::Clean | Mode::Strict);
    files::sweep_stale(
        host.base,
        &|pid, start| crate::procs::SystemProcesses.alive(pid, start),
        SystemTime::now(),
    );
    let id = files::new_id();
    // Without it the owner record would never match a live wrapper, and
    // another run could sweep this directory while it is in use.
    let Some(wrapper_start) = own_start_time() else {
        anyhow::bail!("cannot read when this process started");
    };
    let dir = files::make(host.base, &id, wrapper, wrapper_start)?;
    let marker = match host.outer_marker {
        Some(outer) => format!("{outer}/{id}"),
        None => id.clone(),
    };
    let env = vec![
        (boundary::MARKER_VARIABLE.to_string(), marker.clone()),
        ("TMPDIR".to_string(), dir.tmp.to_string_lossy().to_string()),
        (
            "CLAUDE_CODE_TMPDIR".to_string(),
            dir.agent_tmp.to_string_lossy().to_string(),
        ),
    ];
    let before = files::before(host.cwd, host.home);
    // So that a watch counts this run only in its repository. When it
    // cannot be written, the run counts everywhere.
    let _ = files::record_project(&dir.root, before.project.as_deref());
    // After the git commands of `files::before`: a helper process git
    // leaves behind is then not adopted, and is not taken for a child the
    // wrapper's process had before the run.
    // As pid 1 (a container's first process) every orphan of the system is
    // a descendant, so the run's processes are told by their marker
    // (environments are readable on Linux); the orphans the wrapper adopts
    // are still reaped while it waits and before each look.
    let (boundary, reap) = if wrapper == 1 {
        (Boundary::Marker, true)
    } else if host.boundary == Boundary::Descendants && exec::become_reaper() {
        (Boundary::Descendants, true)
    } else {
        (Boundary::Marker, false)
    };
    let places: Vec<PathBuf> = before
        .project
        .iter()
        .cloned()
        .chain([dir.root.clone()])
        .collect();
    // Read before the snapshot, so that no process falls between the two.
    let started_at = Utc::now();
    let started = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let rows_before = host.table.snapshot();
    let processes: HashSet<(u32, u64)> = rows_before
        .iter()
        .map(|s| (s.proc.pid, s.proc.start_time))
        .collect();
    // Children the wrapper's process already had (`service & exec agent-gc
    // run …`): their orphans would be re-parented to the wrapper too.
    let prior_children = rows_before.iter().any(|s| s.proc.ppid == wrapper);
    drop(rows_before);
    let clock = Instant::now();
    let ended = exec::start_and_wait(&exec::Start {
        command,
        env: &env,
        timeout: opts.timeout,
        reap_adopted: reap,
    });
    let seconds = clock.elapsed().as_secs_f64();

    let rule = boundary::Rule {
        boundary,
        wrapper,
        run_id: &marker,
        started,
        // SAFETY: geteuid has no preconditions.
        uid: unsafe { libc::geteuid() },
        places: &places,
        prior_children,
        recorded: None,
        claude: None,
        typed: &[],
    };
    let alive = |pid: u32, start: u64| crate::procs::SystemProcesses.alive(pid, start);
    let busy = |project: &Path| {
        files::another_run_in_progress(host.base, wrapper, &alive)
            || host
                .watches
                .is_some_and(|dir| crate::watch::state::other_live_watch(dir, project, "", &alive))
    };
    let After {
        items,
        unattributed,
        unknown,
        checked,
        not_checked,
        kept_run_dir,
    } = after::after(&after::Leftovers {
        table: host.table,
        graveyard: host.graveyard,
        home: host.home,
        base: host.base,
        before: &before,
        processes_before: &processes,
        rule: &rule,
        act,
        reap,
        temps: std::slice::from_ref(&dir),
        wrapper,
        claimed: None,
        busy: &busy,
    });
    let verdict = verdict(&items, &unknown);
    let status = exit_status(
        &ended,
        opts.mode,
        opts.on_unknown,
        &items,
        !unknown.is_empty(),
    );
    let report = Report {
        schema: 1,
        run: id,
        command: command.to_vec(),
        started: started_at,
        seconds,
        agent_status: match ended {
            Ended::Exited(code) => Some(code),
            _ => None,
        },
        status,
        mode: opts.mode,
        boundary,
        verdict,
        items,
        checked,
        not_checked,
        unattributed_processes: unattributed,
        unknown,
    };
    Ok(Finished {
        report,
        kept_run_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(outcome: Outcome, error: Option<&str>) -> Item {
        Item {
            kind: Kind::Process,
            outcome,
            pid: None,
            command: None,
            ports: vec![],
            attributed_by: None,
            path: None,
            bytes: None,
            entries: None,
            error: error.map(str::to_string),
            reason: None,
        }
    }

    #[test]
    fn verdict_orders_left_unknown_cleaned_clean() {
        let removed = item(Outcome::Removed, None);
        let left = item(Outcome::Left, None);
        let kept = item(Outcome::Kept, None);
        let reason = ["no access".to_string()];
        assert_eq!(verdict(&[], &[]), Verdict::Clean);
        assert_eq!(
            verdict(std::slice::from_ref(&removed), &[]),
            Verdict::Cleaned
        );
        assert_eq!(
            verdict(std::slice::from_ref(&removed), &reason),
            Verdict::Unknown
        );
        assert_eq!(verdict(&[], &reason), Verdict::Unknown);
        assert_eq!(verdict(&[removed, left], &reason), Verdict::Left);
        assert_eq!(verdict(&[kept], &[]), Verdict::Clean);
    }

    #[test]
    fn exit_status_table() {
        use Mode::*;
        use OnUnknown::*;
        let removed = [item(Outcome::Removed, None)];
        let left = [item(Outcome::Left, None)];
        let left_error = [item(Outcome::Left, Some("denied"))];
        let kept = [item(Outcome::Kept, None)];
        let ok = Ended::Exited(0);
        let v = false;
        assert_eq!(
            exit_status(&Ended::Exited(3), Strict, Fail, &left, false),
            3
        );
        assert_eq!(exit_status(&Ended::Signaled(15), Clean, Fail, &[], v), 143);
        assert_eq!(exit_status(&Ended::TimedOut, Clean, Fail, &[], v), 124);
        assert_eq!(
            exit_status(&Ended::NotStarted(127), Clean, Fail, &[], v),
            127
        );
        assert_eq!(
            exit_status(&Ended::NotStarted(126), Clean, Fail, &[], v),
            126
        );
        assert_eq!(exit_status(&ok, Report, Fail, &left, false), 0);
        assert_eq!(exit_status(&ok, Clean, Fail, &removed, false), 0);
        assert_eq!(exit_status(&ok, Clean, Fail, &left, false), 0);
        assert_eq!(exit_status(&ok, Clean, Fail, &left_error, false), 90);
        assert_eq!(exit_status(&ok, Strict, Fail, &removed, false), 90);
        assert_eq!(exit_status(&ok, Strict, Fail, &kept, v), 0);
        assert_eq!(exit_status(&ok, Clean, Fail, &[], true), 91);
        assert_eq!(exit_status(&ok, Clean, Warn, &[], true), 0);
        assert_eq!(exit_status(&ok, Report, Fail, &[], true), 0);
        assert_eq!(exit_status(&ok, Strict, Fail, &removed, true), 90);
        // An unknown reason with something left but not failing: 91.
        assert_eq!(exit_status(&ok, Clean, Fail, &left, true), 91);
        assert_eq!(exit_status(&ok, Clean, Warn, &left, true), 0);
        assert_eq!(exit_status(&ok, Clean, Fail, &left_error, true), 90);
        assert_eq!(exit_status(&Ended::Exited(3), Clean, Fail, &left, true), 3);
    }

    #[test]
    fn default_on_unknown_follows_ci() {
        assert_eq!(default_on_unknown(Some("true")), OnUnknown::Fail);
        assert_eq!(default_on_unknown(Some("")), OnUnknown::Warn);
        assert_eq!(default_on_unknown(None), OnUnknown::Warn);
    }

    #[test]
    fn report_serializes_with_spec_names() {
        let mut found = item(Outcome::Removed, None);
        found.pid = Some(7);
        let report = Report {
            schema: 1,
            run: "7f3a".into(),
            command: vec!["true".into()],
            started: chrono::Utc::now(),
            seconds: 1.5,
            agent_status: Some(0),
            status: 0,
            mode: Mode::Clean,
            boundary: Boundary::Marker,
            verdict: Verdict::Cleaned,
            items: vec![found],
            checked: vec![],
            not_checked: vec![],
            unattributed_processes: 0,
            unknown: vec!["x".into()],
        };
        let json = serde_json::to_string(&report).unwrap();
        for part in [
            "\"schema\":1",
            "\"boundary\":\"marker\"",
            "\"verdict\":\"cleaned\"",
            "\"outcome\":\"removed\"",
            "\"kind\":\"process\"",
            "\"agent_status\":0",
            "\"mode\":\"clean\"",
            "\"unknown\":[\"x\"]",
        ] {
            assert!(json.contains(part), "{part} missing in {json}");
        }
        assert!(!json.contains("ports"), "empty ports are skipped: {json}");
        assert!(!json.contains("bytes"), "None fields are skipped: {json}");
    }

    mod whole_run {
        use super::super::*;
        use crate::gc::graveyard::Graveyard;
        use crate::run::boundary::{EnvRead, RunTable, Seen, SystemRunTable};
        use crate::run::testing::{
            alive, launch_leftover, ours, unique_marker, Sweep, DISPOSITIONS, HELPER,
        };
        use std::path::Path;

        /// The system's processes without those whose environment cannot be
        /// read: other tests and the system start such processes at any
        /// time, and they would make a run of these tests "unknown".
        struct Readable;
        impl RunTable for Readable {
            fn snapshot(&self) -> Vec<Seen> {
                SystemRunTable
                    .snapshot()
                    .into_iter()
                    .filter(|s| s.marker != EnvRead::Unreadable)
                    .collect()
            }
        }

        struct Place {
            _root: tempfile::TempDir,
            base: std::path::PathBuf,
            cwd: std::path::PathBuf,
            home: std::path::PathBuf,
            graveyard: Graveyard,
            watches: Option<std::path::PathBuf>,
        }

        fn place() -> Place {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().canonicalize().unwrap();
            let (base, cwd, home) = (path.join("runs"), path.join("work"), path.join("home"));
            std::fs::create_dir(&cwd).unwrap();
            std::fs::create_dir(&home).unwrap();
            Place {
                graveyard: Graveyard::new(path.join("graveyard")),
                _root: root,
                base,
                cwd,
                home,
                watches: None,
            }
        }

        fn options(mode: Mode) -> Options {
            Options {
                mode,
                on_unknown: OnUnknown::Warn,
                timeout: None,
                quiet: false,
            }
        }

        fn run_in(p: &Place, outer: &str, mode: Mode, script: &str) -> Finished {
            run_with(p, &SystemRunTable, outer, &options(mode), script)
        }

        fn run_with(
            p: &Place,
            table: &dyn RunTable,
            outer: &str,
            opts: &Options,
            script: &str,
        ) -> Finished {
            let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
            let host = Host {
                table,
                graveyard: &p.graveyard,
                cwd: &p.cwd,
                home: &p.home,
                base: &p.base,
                outer_marker: Some(outer),
                boundary: Boundary::Marker,
                watches: p.watches.as_deref(),
            };
            let command = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
            run(&host, opts, &command).unwrap()
        }

        /// The system's processes (only the `Readable` ones when
        /// `filtered`), plus, from the second snapshot on (after the one
        /// taken before the start), one new process of this user whose
        /// environment cannot be read, working in `cwd`. It is never
        /// signalled: such a process is not ended.
        struct WithHidden {
            cwd: std::path::PathBuf,
            filtered: bool,
            snapshots: std::sync::atomic::AtomicUsize,
        }

        impl RunTable for WithHidden {
            fn snapshot(&self) -> Vec<Seen> {
                let mut all = if self.filtered {
                    Readable.snapshot()
                } else {
                    SystemRunTable.snapshot()
                };
                let n = self
                    .snapshots
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n > 0 {
                    all.push(Seen {
                        proc: crate::procs::Proc {
                            pid: 3_999_999,
                            ppid: 1,
                            name: "hidden".into(),
                            cmdline: "hidden".into(),
                            start_time: u64::MAX / 2,
                            cwd: Some(self.cwd.clone()),
                            rss: 0,
                            stopped: false,
                        },
                        uid: Some(unsafe { libc::geteuid() }),
                        marker: EnvRead::Unreadable,
                        keep: false,
                    });
                }
                all
            }
        }

        fn hidden_in(cwd: &Path, filtered: bool) -> WithHidden {
            WithHidden {
                cwd: cwd.to_path_buf(),
                filtered,
                snapshots: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        /// Makes the place's working directory a git repository: the
        /// project, and so a place a process can be attributed by.
        fn make_project(p: &Place) {
            use crate::worktrees::git;
            git(&p.cwd, &["init", "-q", "-b", "main"]).unwrap();
            git(&p.cwd, &["config", "user.name", "Test"]).unwrap();
            git(&p.cwd, &["config", "user.email", "test@example.com"]).unwrap();
            std::fs::write(p.cwd.join("a.txt"), "a").unwrap();
            git(&p.cwd, &["add", "."]).unwrap();
            git(&p.cwd, &["commit", "-q", "-m", "first"]).unwrap();
        }

        #[test]
        fn run_directory_stays_while_a_process_of_the_run_is_left() {
            let p = place();
            make_project(&p);
            let table = hidden_in(&p.cwd.join("sub"), false);
            let finished = run_with(
                &p,
                &table,
                &unique_marker(),
                &options(Mode::Clean),
                "echo x > \"$TMPDIR/f\"",
            );
            let r = &finished.report;
            assert_eq!(kinds(r), vec![Kind::Process, Kind::Temp], "{r:?}");
            assert_eq!(r.items[0].outcome, Outcome::Left);
            assert_eq!(r.items[0].attributed_by.as_deref(), Some("place"));
            assert_eq!(r.items[1].outcome, Outcome::Left);
            assert_eq!(r.items[1].error, None);
            assert_eq!(r.verdict, Verdict::Left);
            assert_eq!(r.status, 0, "clean fails only on items with an error");
            let kept = finished
                .kept_run_dir
                .clone()
                .expect("the directory is kept");
            assert!(kept.join("tmp/f").is_file());
            // Review round 2, I2: a watch counts the run only in its project.
            assert_eq!(
                std::fs::read(kept.join("project")).unwrap(),
                p.cwd
                    .canonicalize()
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes()
            );
            let text = report::text(r, Some(&kept));
            assert!(
                text.lines().next().unwrap().ends_with("— left in place"),
                "{text}"
            );
        }

        #[test]
        fn an_empty_run_directory_stays_while_a_process_of_the_run_is_left() {
            for mode in [Mode::Clean, Mode::Report] {
                let p = place();
                make_project(&p);
                let table = hidden_in(&p.cwd.join("sub"), false);
                let finished = run_with(&p, &table, &unique_marker(), &options(mode), "exit 0");
                let r = &finished.report;
                assert!(r.items.iter().all(|i| i.kind != Kind::Temp), "{r:?}");
                let kept = finished
                    .kept_run_dir
                    .clone()
                    .expect("the directory is kept");
                assert!(kept.join("tmp").is_dir(), "{mode:?}: the TMPDIR is gone");
                let text = report::text(r, Some(&kept));
                assert!(
                    text.contains(&format!("run directory kept at {}", kept.display())),
                    "{text}"
                );
            }
        }

        /// Filtered: the test counts the unattributed processes exactly,
        /// and strangers start on a working machine at any time.
        #[test]
        fn a_hidden_process_elsewhere_is_only_counted() {
            let p = place();
            let table = hidden_in(Path::new("/"), true);
            let opts = Options {
                on_unknown: OnUnknown::Fail,
                ..options(Mode::Clean)
            };
            let r = run_with(&p, &table, &unique_marker(), &opts, "exit 0").report;
            assert!(r.items.is_empty(), "{r:?}");
            assert_eq!(r.unattributed_processes, 1);
            assert!(r.unknown.is_empty(), "{:?}", r.unknown);
            assert_eq!(r.verdict, Verdict::Clean);
            assert_eq!(r.status, 0);
            let text = report::text(&r, None);
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines[0], format!("agent-gc run {}: clean", r.run));
            assert!(
                lines.contains(&"could not be attributed: 1 process"),
                "{text}"
            );
        }

        #[test]
        fn a_project_whose_worktrees_cannot_be_listed_is_unknown() {
            for (on_unknown, status) in [(OnUnknown::Fail, 91), (OnUnknown::Warn, 0)] {
                let p = place();
                std::fs::write(p.cwd.join(".git"), "gitdir: /no/such/directory\n").unwrap();
                let opts = Options {
                    on_unknown,
                    ..options(Mode::Clean)
                };
                let r = run_with(&p, &SystemRunTable, &unique_marker(), &opts, "exit 0").report;
                assert_eq!(
                    r.unknown,
                    vec!["the worktree list of the project could not be read".to_string()]
                );
                assert!(!r.checked.contains(&"worktrees".to_string()), "{r:?}");
                assert!(r.not_checked.contains(&"worktrees".to_string()), "{r:?}");
                assert_eq!(r.verdict, Verdict::Unknown);
                assert_eq!(r.status, status, "{on_unknown:?}");
            }
        }

        fn kinds(report: &Report) -> Vec<Kind> {
            report.items.iter().map(|i| i.kind).collect()
        }

        fn leftover_script(ready: &Path, status: i32, temp_file: bool) -> String {
            let write = if temp_file {
                "echo x > \"$TMPDIR/f\"; "
            } else {
                ""
            };
            format!("{write}{} exit {status}", launch_leftover("sleep", ready))
        }

        /// A live interactive session in the project may own a new
        /// worktree: `run` leaves it.
        #[test]
        fn run_leaves_worktree_while_a_watch_lives_in_the_project() {
            let mut p = place();
            make_project(&p);
            let watches = p.home.join("watches");
            let start = own_start_time().unwrap();
            let me = std::process::id();
            crate::watch::state::open_or_create(
                &watches,
                crate::watch::state::Watch {
                    id: format!("{me}-{start}"),
                    claude_pid: me,
                    claude_start: start,
                    cwd: p.cwd.clone(),
                    before: files::before_worktrees(&p.cwd),
                    caches_scanned: true,
                    sessions: vec![],
                    created: Utc::now(),
                },
            )
            .unwrap();
            p.watches = Some(watches);
            // Absolute paths: the command runs in the test's directory.
            let script = format!(
                "git -C '{}' worktree add -q '{}' -b wt",
                p.cwd.display(),
                p.cwd.parent().unwrap().join("wt").display()
            );
            let r = run_in(&p, &unique_marker(), Mode::Clean, &script).report;
            let wt: Vec<&Item> = r
                .items
                .iter()
                .filter(|i| i.kind == Kind::Worktree)
                .collect();
            assert_eq!(wt.len(), 1, "{r:?}");
            assert_eq!(wt[0].outcome, Outcome::Left);
            assert_eq!(
                wt[0].reason.as_deref(),
                Some("another run is in progress; it may be that run's")
            );
            assert!(p.cwd.parent().unwrap().join("wt").is_dir());
        }

        #[test]
        fn clean_run_reports_clean() {
            let p = place();
            let outer = unique_marker();
            let finished = run_in(&p, &outer, Mode::Clean, "exit 0");
            let r = &finished.report;
            assert_eq!(r.verdict, Verdict::Clean, "{r:?}");
            assert_eq!(r.status, 0);
            assert_eq!(r.agent_status, Some(0));
            assert!(r.items.is_empty(), "{:?}", r.items);
            assert_eq!(r.boundary, Boundary::Marker);
            assert_eq!(finished.kept_run_dir, None);
            assert_eq!(std::fs::read_dir(&p.base).unwrap().count(), 0);
        }

        #[test]
        fn leftover_process_and_temp_file_are_cleaned() {
            for (mode, status) in [(Mode::Clean, 0), (Mode::Strict, 90)] {
                let p = place();
                let outer = unique_marker();
                let _sweep = Sweep(outer.clone());
                let ready = p.cwd.join("ready");
                let finished = run_in(&p, &outer, mode, &leftover_script(&ready, 0, true));
                let r = &finished.report;
                assert_eq!(r.verdict, Verdict::Cleaned, "{mode:?} {r:?}");
                assert_eq!(r.status, status, "{mode:?}");
                assert_eq!(kinds(r), vec![Kind::Process, Kind::Temp], "{r:?}");
                assert!(r.items.iter().all(|i| i.outcome == Outcome::Removed));
                let process = &r.items[0];
                assert!(process.command.as_deref().unwrap().contains(HELPER));
                assert!(!alive(process.pid.unwrap()));
                assert!(ours(&outer).is_empty());
                assert_eq!(finished.kept_run_dir, None);
                assert_eq!(std::fs::read_dir(&p.base).unwrap().count(), 0);
            }
        }

        #[test]
        fn report_mode_leaves_the_process_and_the_file() {
            let p = place();
            let outer = unique_marker();
            let _sweep = Sweep(outer.clone());
            let ready = p.cwd.join("ready");
            let finished = run_in(&p, &outer, Mode::Report, &leftover_script(&ready, 0, true));
            let r = &finished.report;
            assert_eq!(r.verdict, Verdict::Left, "{r:?}");
            assert_eq!(r.status, 0);
            assert_eq!(kinds(r), vec![Kind::Process, Kind::Temp], "{r:?}");
            assert!(r.items.iter().all(|i| i.outcome == Outcome::Left));
            assert!(alive(r.items[0].pid.unwrap()));
            let kept = finished.kept_run_dir.expect("the run directory is kept");
            assert_eq!(kept, p.base.join(&r.run));
            assert!(kept.join("tmp/f").is_file());
        }

        #[test]
        fn failing_agent_keeps_its_status() {
            let p = place();
            let outer = unique_marker();
            let _sweep = Sweep(outer.clone());
            let ready = p.cwd.join("ready");
            let finished = run_in(&p, &outer, Mode::Clean, &leftover_script(&ready, 3, false));
            let r = &finished.report;
            assert_eq!(r.status, 3);
            assert_eq!(r.agent_status, Some(3));
            assert_eq!(r.verdict, Verdict::Cleaned, "{r:?}");
            assert!(ours(&outer).is_empty());
        }

        #[test]
        fn nested_marker_is_outer_slash_inner() {
            let p = place();
            let script = "printf %s \"$AGENT_GC_RUN\" | grep -Eq '^aa11/[0-9a-f]{8}$' \
                          && test -d \"$TMPDIR\" && test -d \"$CLAUDE_CODE_TMPDIR\" \
                          && test \"$TMPDIR\" != \"$CLAUDE_CODE_TMPDIR\"";
            let r = run_in(&p, "aa11", Mode::Clean, script).report;
            assert_eq!(r.agent_status, Some(0), "the child saw another marker");
            assert_eq!(r.run.len(), 8);
            assert!(r.run.bytes().all(|b| b.is_ascii_hexdigit()));
        }

        #[test]
        fn empty_command_is_an_error_before_the_start() {
            let p = place();
            let host = Host {
                table: &SystemRunTable,
                graveyard: &p.graveyard,
                cwd: &p.cwd,
                home: &p.home,
                base: &p.base,
                outer_marker: None,
                boundary: Boundary::Marker,
                watches: None,
            };
            assert!(run(&host, &options(Mode::Clean), &[]).is_err());
        }
    }
}
