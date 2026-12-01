//! `agent-gc scan [--json]`, `agent-gc clean [--dry-run] [--yes]`,
//! `agent-gc restore [id]` and `agent-gc toggle`.

mod tui;

use std::process::ExitCode;

use agent_gc_core::engine::Engine;
use agent_gc_core::GarbageItem;

const USAGE: &str = "usage: agent-gc (interactive) | agent-gc scan [--json] | agent-gc clean [--dry-run] [--yes] | agent-gc restore [<id>] | agent-gc toggle <install-id> <source-id> on|off";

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
            engine.set_enabled(install, source, on)?;
            println!("{source} is {state} in {install}; takes effect in new sessions");
            Ok(())
        }
        _ => anyhow::bail!(USAGE),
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
