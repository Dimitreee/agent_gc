//! `agent-gc hook session-start|session-end`: Claude Code's SessionStart and
//! SessionEnd hooks. Always exits 0 and prints nothing; failures go to the
//! journal.

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use agent_gc_core::procs::{ProcessTable, SystemProcesses};
use agent_gc_core::run::files;
use agent_gc_core::store::Store;
use agent_gc_core::watch::hook::{self, HookHost, HookInput, StartOutcome};

const STDIN_MAX: u64 = 64 * 1024;

pub fn run(kind: &str) {
    std::panic::set_hook(Box::new(|_| {}));
    let _ = std::panic::catch_unwind(|| body(kind));
}

/// This binary, with the short `agc` link mapped to `agent-gc`.
fn self_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if exe.file_name().is_some_and(|n| n == "agc") {
        let full = exe.with_file_name("agent-gc");
        if full.exists() {
            return Some(full);
        }
    }
    Some(exe)
}

fn body(kind: &str) {
    let env: HashMap<String, String> = std::env::vars().collect();
    let Some(data_root) = agent_gc_core::engine::data_dir_for(&env) else {
        return;
    };
    let store = Store::open(data_root.clone()).ok();
    if let Err(e) = work(kind, &env, &data_root) {
        if let Some(store) = &store {
            hook::journal_error(store, kind, &e);
        }
    }
}

fn work(
    kind: &str,
    env: &HashMap<String, String>,
    data_root: &std::path::Path,
) -> anyhow::Result<()> {
    let mut raw = Vec::new();
    std::io::stdin().take(STDIN_MAX).read_to_end(&mut raw)?;
    let input: HookInput = serde_json::from_slice(&raw)?;
    let home = hook::home_dir().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let run_base = files::base_dir(env.get("AGENT_GC_RUN_DIR").map(String::as_str), euid);
    let table = SystemProcesses.list_light();
    let host = HookHost {
        table: &table,
        me: std::process::id(),
        env,
        data_root,
        run_base: &run_base,
        home: &home,
    };
    match kind {
        "session-start" => {
            if let StartOutcome::Started {
                watch,
                spawn_worker: true,
                ..
            } = hook::session_start(&input, &host)?
            {
                spawn_worker(&watch)?;
            }
        }
        "session-end" => {
            hook::session_end(&input, &host)?;
        }
        _ => {}
    }
    Ok(())
}

/// `agent-gc watch --run <id>` in its own session, detached from the hook.
fn spawn_worker(id: &str) -> anyhow::Result<()> {
    let exe = self_exe().ok_or_else(|| anyhow::anyhow!("cannot find the agent-gc binary"))?;
    let mut cmd = Command::new(exe);
    cmd.args(["watch", "--run", id])
        // Never inside a project: a process working in a worktree keeps it.
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches no shared state.
    unsafe {
        cmd.pre_exec(|| {
            // Failure (already a group leader) only means no new session.
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()?;
    Ok(())
}
