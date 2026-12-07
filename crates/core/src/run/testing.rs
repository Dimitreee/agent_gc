//! Shared by the tests of `exec` and of the run as a whole: a leftover
//! process whose environment can be read on every system, and the guards
//! that make sure every test ends what it left.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::boundary::{classify, Rule, RunTable, SystemRunTable};
use super::Boundary;
use crate::procs::Proc;

/// The test that is started as the leftover.
pub(crate) const HELPER: &str = "run::testing::leftover_helper";
const MODE_VARIABLE: &str = "AGENT_GC_TEST_LEFTOVER";
/// A file the leftover creates once it runs.
const READY_VARIABLE: &str = "AGENT_GC_TEST_READY";

/// Tests that change this process's signal dispositions take it for
/// writing; every other wait takes it for reading, so no handler is
/// installed while such a test runs.
pub(crate) static DISPOSITIONS: std::sync::RwLock<()> = std::sync::RwLock::new(());

pub(crate) fn unique_marker() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!(
        "t{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// The marker rule for the processes of one test.
pub(crate) fn marker_rule(marker: &str) -> Rule<'_> {
    Rule {
        boundary: Boundary::Marker,
        wrapper: std::process::id(),
        run_id: marker,
        started: 0,
        uid: unsafe { libc::getuid() },
        places: &[],
        prior_children: false,
        recorded: None,
        claude: None,
        typed: &[],
    }
}

/// Live processes carrying the marker, or a marker nested in it.
pub(crate) fn ours(marker: &str) -> Vec<Proc> {
    classify(
        &HashSet::new(),
        &SystemRunTable.snapshot(),
        &marker_rule(marker),
    )
    .ours
}

/// Kills, when dropped, every process still carrying the test's marker.
pub(crate) struct Sweep(pub String);

impl Drop for Sweep {
    fn drop(&mut self) {
        for p in ours(&self.0) {
            crate::procs::signal(p.pid, libc::SIGKILL);
        }
    }
}

pub(crate) fn alive(pid: u32) -> bool {
    use crate::procs::ProcessTable;
    crate::procs::SystemProcesses
        .list_light()
        .into_iter()
        .find(|p| p.pid == pid)
        .is_some_and(|p| crate::procs::SystemProcesses.alive(pid, p.start_time))
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Shell text that starts this test binary's `leftover_helper` detached,
/// in the given mode, and waits (at most ten seconds) until it runs: from
/// then on its environment, marker included, can be read.
pub(crate) fn launch_leftover(mode: &str, ready: &Path) -> String {
    let exe = std::env::current_exe().unwrap();
    let ready = quoted(&ready.to_string_lossy());
    format!(
        "{MODE_VARIABLE}={mode} {READY_VARIABLE}={ready} nohup {} --exact {HELPER} \
         --ignored --nocapture >/dev/null 2>&1 </dev/null & \
         i=0; while [ ! -e {ready} ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done; ",
        quoted(&exe.to_string_lossy())
    )
}

static TERM_RECEIVED: AtomicBool = AtomicBool::new(false);
extern "C" fn note_term(_: libc::c_int) {
    TERM_RECEIVED.store(true, Ordering::SeqCst);
}

/// A leftover for the tests, started as a copy of this test binary so that
/// its environment can be read on macOS too. The mode comes from
/// `AGENT_GC_TEST_LEFTOVER`: `sleep` sleeps, `ignore-term` sleeps and
/// ignores SIGTERM, `respawn` starts a `sleep` leftover on SIGTERM and then
/// exits. It ends by itself after a minute.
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
    if let Ok(ready) = std::env::var(READY_VARIABLE) {
        let _ = std::fs::write(ready, "");
    }
    while Instant::now() < until {
        if TERM_RECEIVED.load(Ordering::SeqCst) {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", HELPER, "--ignored", "--nocapture"])
                .env(MODE_VARIABLE, "sleep")
                .env_remove(READY_VARIABLE)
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
