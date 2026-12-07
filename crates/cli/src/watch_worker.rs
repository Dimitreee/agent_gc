//! `agent-gc watch --run <id>`: the detached worker the SessionStart hook
//! starts for a watched Claude Code process. Prints nothing and exits 0;
//! failures go to the journal.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_gc_core::procs::{ProcessTable, SystemProcesses};
use agent_gc_core::run::{boundary, files};
use agent_gc_core::store::Store;
use agent_gc_core::watch::{hook, worker};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

pub fn run(args: &[String]) {
    let Some(id) = args
        .iter()
        .position(|a| a == "--run")
        .and_then(|i| args.get(i + 1))
    else {
        return;
    };
    // SAFETY: the handler only stores to an atomic. SIGHUP is ignored: the
    // worker outlives the terminal of the session it follows.
    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_term as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let env: HashMap<String, String> = std::env::vars().collect();
    let Some(data_root) = agent_gc_core::engine::data_dir_for(&env) else {
        return;
    };
    let Ok(store) = Store::open(data_root) else {
        return;
    };
    if let Err(e) = work(id, &env, &store) {
        hook::journal_error(&store, "watch", &e);
    }
}

fn work(id: &str, env: &HashMap<String, String>, store: &Store) -> anyhow::Result<()> {
    let home = hook::home_dir().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let run_base = files::base_dir(env.get("AGENT_GC_RUN_DIR").map(String::as_str), euid);
    let graveyard = agent_gc_core::gc::graveyard::Graveyard::new(store.root().join("graveyard"));
    let alive = |pid: u32, start: u64| SystemProcesses.alive(pid, start);
    let host = worker::WorkerHost {
        table: &boundary::SystemRunTable,
        graveyard: &graveyard,
        store,
        home: &home,
        run_base: &run_base,
        alive: &alive,
    };
    worker::work(id, &host, &STOP)
}
