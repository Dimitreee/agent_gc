//! `agent-gc scan [--json]`, `agent-gc clean [--dry-run] [--yes]`,
//! `agent-gc restore [id]` and `agent-gc toggle`.

mod service;
mod tui;

use std::process::ExitCode;

use agent_gc_core::engine::Engine;
use agent_gc_core::GarbageItem;

const USAGE: &str = "usage: agent-gc (interactive) | agent-gc scan [--json] | agent-gc clean [--dry-run] [--yes] | agent-gc top [--json] | agent-gc restore [<id>] | agent-gc auto on|off|status | agent-gc toggle <install-id> <source-id> on|off | agent-gc toggle <install-id> unused off";

use anyhow::Context as _;

fn top(engine: &Engine, json: bool) -> anyhow::Result<()> {
    use agent_gc_core::procs::{ProcessTable, SystemProcesses};
    use agent_gc_core::top::snapshot::{Thresholds, Top};
    anyhow::ensure!(json, "top screen is not built yet");
    let settings = engine.store.settings();
    let th = Thresholds {
        warn: settings.top_warn_tokens.unwrap_or(150_000),
        alert: settings.top_alert_tokens.unwrap_or(300_000),
    };
    let installs: Vec<_> = engine.installs().into_iter().map(|(_, i)| i).collect();
    let procs = SystemProcesses.list();
    let ttys = agent_gc_core::top::tty::ttys();
    let now = agent_gc_core::chrono::Utc::now();
    let mut top = Top::new();
    top.snapshot(&installs, &procs, &ttys, th, now);
    // One-shot: wait for the background compaction counts, then re-read.
    top.finish_counts();
    let rows = top.snapshot(&installs, &procs, &ttys, th, now);
    println!("{}", serde_json::to_string_pretty(&rows)?);
    Ok(())
}

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("agent-gc: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<String>) -> anyhow::Result<()> {
    let has = |flag: &str| args.iter().any(|a| a == flag);
    if matches!(
        args.first().map(String::as_str),
        Some("--version" | "-V" | "version")
    ) {
        println!("agent-gc {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if matches!(
        args.first().map(String::as_str),
        Some("--help" | "-h" | "help")
    ) {
        println!("{USAGE}");
        return Ok(());
    }
    let engine = Engine::system()?;
    match args.first().map(String::as_str) {
        None if std::io::IsTerminal::is_terminal(&std::io::stdout()) => tui::run(&engine),
        None | Some("scan") => {
            let report = engine.scan();
            if has("--json") {
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(());
            }
            for inst in &report.installs {
                let cost = inst
                    .headline
                    .map_or("no sessions in the last 7 days".to_string(), |t| {
                        format!("{} tokens at session start", tokens(t))
                    });
                println!("{} — {cost}", inst.install.label);
                for s in inst.sources.iter().take(10) {
                    let state = if s.enabled { "on " } else { "off" };
                    let flags: Vec<String> = s.flags.iter().map(|f| format!("{f:?}")).collect();
                    println!(
                        "  [{state}] ≈{:>6}  {}  {}",
                        tokens(s.tokens),
                        s.name,
                        flags.join(" ")
                    );
                }
                println!();
            }
            print_garbage(&report.garbage);
            Ok(())
        }
        Some("clean") => {
            if has("--dry-run") {
                print_garbage(
                    &engine
                        .garbage()
                        .into_iter()
                        .filter(|g| g.auto)
                        .collect::<Vec<_>>(),
                );
                return Ok(());
            }
            let summary = if engine.store.settings().auto_clean_confirmed {
                engine.clean_auto()?
            } else if has("--yes") {
                engine.confirm_auto_clean()?
            } else {
                anyhow::bail!("automatic cleaning is not confirmed yet; review `agent-gc clean --dry-run`, then run `agent-gc clean --yes`");
            };
            println!(
                "freed {}, {} processes, {} worktrees",
                bytes(summary.bytes),
                summary.processes,
                summary.worktrees
            );
            if summary.quarantined > 0 {
                println!(
                    "{} items ({}) kept for a while so they can be put back: agent-gc restore",
                    summary.quarantined,
                    bytes(summary.held)
                );
            }
            for e in &summary.errors {
                eprintln!("  skipped: {e}");
            }
            Ok(())
        }
        Some("top") => top(&engine, has("--json")),
        Some("auto") => auto(&engine, args.get(1).map(String::as_str)),
        Some("daemon") => daemon(&engine),
        Some("restore") => {
            match args.get(1) {
                None => {
                    let entries = engine.graveyard().list();
                    if entries.is_empty() {
                        println!("nothing to restore");
                    }
                    for e in entries {
                        println!(
                            "{}  {}  {}  until {}",
                            e.id,
                            bytes(e.bytes),
                            e.label,
                            e.expires
                                .with_timezone(&agent_gc_core::chrono::Local)
                                .format("%Y-%m-%d %H:%M")
                        );
                    }
                }
                Some(id) => {
                    let e = engine.restore(id)?;
                    println!("put back {}", e.original);
                }
            }
            Ok(())
        }
        Some("toggle") => {
            let [_, install, source, state] = args.as_slice() else {
                anyhow::bail!(USAGE)
            };
            let on = match state.as_str() {
                "on" => true,
                "off" => false,
                _ => anyhow::bail!(USAGE),
            };
            if source == "unused" {
                anyhow::ensure!(!on, "only `unused off`: switch sources back on one by one");
                let report = engine.scan();
                let inst = report
                    .installs
                    .iter()
                    .find(|i| i.install.id == *install)
                    .with_context(|| format!("no installation {install}"))?;
                let ids: Vec<String> = inst
                    .sources
                    .iter()
                    .filter(|s| s.idle())
                    .map(|s| s.id.clone())
                    .collect();
                let r = engine.switch_off(install, &ids);
                for id in &r.done {
                    println!("off  {id}");
                }
                for e in &r.errors {
                    eprintln!("could not switch off {e}");
                }
                println!(
                    "{} switched off in {install}; takes effect in new sessions. Back on: agent-gc toggle {install} <source-id> on",
                    r.done.len()
                );
                return if r.errors.is_empty() {
                    Ok(())
                } else {
                    anyhow::bail!("{} could not be switched off", r.errors.len())
                };
            }
            engine.set_enabled(install, source, on)?;
            println!("{source} is {state} in {install}; takes effect in new sessions");
            Ok(())
        }
        _ => anyhow::bail!(USAGE),
    }
}

/// `agent-gc auto on|off|status`.
fn auto(engine: &Engine, cmd: Option<&str>) -> anyhow::Result<()> {
    let setup = service::setup(engine.store.root().to_path_buf())?;
    match cmd {
        Some("on") => {
            let exe = service::find_exe(std::env::var("PATH").ok().as_deref()).ok_or_else(|| {
                anyhow::anyhow!(
                    "auto mode needs agent-gc installed for good (brew install dimitreee/tap/agent-gc, or npm i -g agent-gc-cli); a copy run through npx goes away"
                )
            })?;
            let file = set_auto(engine, &service::System, &setup, &exe)?;
            println!(
                "auto mode is on: agent-gc follows your agents in the background ({})",
                file.display()
            );
            println!("everything it removes stays restorable for a while: agent-gc restore");
            Ok(())
        }
        Some("off") => {
            if service::uninstall(&service::System, &setup)? {
                println!("auto mode is off");
            } else {
                println!("auto mode was already off");
            }
            Ok(())
        }
        Some("status") | None => {
            let st = service::status(&service::System, &setup);
            println!(
                "auto mode: {}",
                match (st.installed, st.running) {
                    (true, true) => "on, running",
                    (true, false) => "on, not running (see daemon.log in Agent GC's data folder)",
                    _ => "off",
                }
            );
            if engine.store.try_own().is_none() {
                println!("collecting now: another Agent GC (the service or the menu bar app)");
            }
            Ok(())
        }
        Some(_) => anyhow::bail!(USAGE),
    }
}

/// Confirm automatic cleaning and install the service; if the service
/// cannot be installed, the confirmation is taken back.
pub fn set_auto(
    engine: &Engine,
    runner: &dyn service::Runner,
    setup: &service::Setup,
    exe: &std::path::Path,
) -> anyhow::Result<std::path::PathBuf> {
    let before = engine.store.settings();
    let mut settings = before.clone();
    settings.auto_clean_confirmed = true;
    engine.store.save_settings(&settings)?;
    service::install(runner, setup, exe).inspect_err(|_| {
        let _ = engine.store.save_settings(&before);
        let _ = service::uninstall(runner, setup);
    })
}

/// Keep the service log under 1 MB while it runs.
fn trim_log(log: &std::path::Path) {
    if std::fs::metadata(log).is_ok_and(|m| m.len() > 1_000_000) {
        let _ = std::fs::write(log, "");
    }
}

/// `agent-gc daemon`: the live collector, while this process is the owner.
fn daemon(engine: &Engine) -> anyhow::Result<()> {
    use std::sync::atomic::AtomicBool;
    let log = engine.store.root().join("daemon.log");
    trim_log(&log);
    let stop = AtomicBool::new(false);
    let cfg = agent_gc_core::live::Config::default();
    eprintln!("agent-gc {} daemon started", env!("CARGO_PKG_VERSION"));
    loop {
        match engine.store.try_own() {
            Some(_owner) => {
                eprintln!("collecting live");
                agent_gc_core::live::run(engine, &cfg, &stop, &|g, s| {
                    trim_log(&log);
                    if s.touched() {
                        eprintln!(
                            "{g:?}: freed {}, kept {} restorable, {} processes, {} worktrees, {} errors",
                            bytes(s.bytes),
                            bytes(s.held),
                            s.processes,
                            s.worktrees,
                            s.errors.len()
                        );
                    }
                })?;
            }
            None => std::thread::sleep(std::time::Duration::from_secs(60)),
        }
    }
}

fn print_garbage(items: &[GarbageItem]) {
    let total: u64 = items.iter().map(|g| g.bytes).sum();
    println!("{} items to clean, {}", items.len(), bytes(total));
    for g in items {
        println!(
            "  {}{}  {}",
            if g.auto { "" } else { "(ask) " },
            bytes(g.bytes),
            g.label
        );
    }
}

fn tokens(t: u32) -> String {
    if t >= 1000 {
        format!("{}k", (t + 500) / 1000)
    } else {
        t.to_string()
    }
}

fn bytes(b: u64) -> String {
    match b {
        b if b >= 1_000_000_000 => format!("{:.1} GB", b as f64 / 1e9),
        b if b >= 1_000_000 => format!("{:.1} MB", b as f64 / 1e6),
        b if b >= 1_000 => format!("{:.1} KB", b as f64 / 1e3),
        b => format!("{b} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Failing;
    impl service::Runner for Failing {
        fn run(&self, prog: &str, args: &[&str]) -> anyhow::Result<String> {
            if args.first() == Some(&"bootstrap") {
                anyhow::bail!("{prog}: Bootstrap failed: 5: Input/output error");
            }
            Ok(String::new())
        }
    }

    #[test]
    fn failed_install_takes_the_confirmation_back() {
        let d = tempfile::tempdir().unwrap();
        let data = d.path().join("data");
        let engine = Engine {
            home: d.path().to_path_buf(),
            env: Default::default(),
            store: agent_gc_core::store::Store::open(data.clone()).unwrap(),
            agents: vec![],
            procs: Box::new(agent_gc_core::procs::SystemProcesses),
            trasher: Box::new(agent_gc_core::cleanup::SystemTrash),
        };
        let setup = service::Setup {
            os: service::Os::Mac,
            home: d.path().to_path_buf(),
            data,
            xdg_config: None,
            uid: 501,
            env: vec![],
        };
        let r = set_auto(
            &engine,
            &Failing,
            &setup,
            std::path::Path::new("/x/agent-gc"),
        );
        assert!(r.is_err());
        assert!(!engine.store.settings().auto_clean_confirmed);
        assert!(!setup.file().exists());
    }

    #[test]
    fn log_is_trimmed_past_a_megabyte() {
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("daemon.log");
        std::fs::write(&log, vec![b'x'; 1_000_001]).unwrap();
        trim_log(&log);
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        std::fs::write(&log, "short").unwrap();
        trim_log(&log);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "short");
    }
}
