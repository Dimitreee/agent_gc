//! `agent-gc scan [--json]`, `agent-gc clean [--dry-run] [--yes]`,
//! `agent-gc restore [id]` and `agent-gc toggle`.

mod args;
mod audit;
mod heap;
mod heap_all;
mod hooks_cmd;
mod limits;
mod log;
mod notice;
mod progress;
mod run;
mod sched;
mod service;
mod session_hook;
mod status_line_owner;
mod statusline;
mod top;
mod tui;
mod watch_worker;

use std::process::ExitCode;

use agent_gc_core::engine::Engine;
use agent_gc_core::GarbageItem;

/// What to print when a command's words do not fit: that command's help.
fn usage(cmd: &str) -> String {
    format!(
        "wrong arguments\n\n{}",
        args::command_help(cmd).unwrap_or(args::HELP)
    )
}

use anyhow::Context as _;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Everything after `run`'s `--` belongs to the wrapped command, so it
    // never goes through the option checks of the other commands.
    if args.first().map(String::as_str) == Some("run") {
        return ExitCode::from(run::main(&args[1..]));
    }
    match run(args) {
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
    if args.first().map(String::as_str) == Some("notice") && has("--hook") {
        notice::run_hook();
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("statusline") {
        let opt = |name: &str| {
            args.iter()
                .position(|a| a == name)
                .and_then(|i| args.get(i + 1))
                .map(String::as_str)
        };
        statusline::main(opt("--install").unwrap_or(""), opt("--data-dir"));
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("sched") && has("--statusline") {
        sched::run_statusline(&args);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("sched") && has("--hook") {
        let kind = args
            .iter()
            .position(|a| a == "--hook")
            .and_then(|i| args.get(i + 1))
            .map_or("", String::as_str);
        sched::run_hook(kind);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("hook") {
        session_hook::run(args.get(1).map_or("", String::as_str));
        return Ok(());
    }
    // Hidden: started detached by the SessionStart hook.
    if args.first().map(String::as_str) == Some("watch") && has("--run") {
        watch_worker::run(&args);
        return Ok(());
    }
    // Before anything runs: `--help` only shows help, and an option a
    // command does not know is an error, not ignored.
    match args::check(&args) {
        Ok(args::Check::Help(text)) => {
            println!("{text}");
            return Ok(());
        }
        Ok(args::Check::Run) => {}
        Err(e) => anyhow::bail!(e),
    }
    if args.is_empty()
        || args.first().map(String::as_str) == Some("audit")
        || args
            .first()
            .is_some_and(|a| a.starts_with('-'))
    {
        return audit::run(&args);
    }
    let engine = Engine::system()?;
    match args.first().map(String::as_str) {
        Some("tui") => tui::run(&engine),
        Some("scan") => {
            let probe = has("--probe");
            if has("--json") {
                let report = progress::while_running("scanning", || {
                    engine.scan_with_probe(None, probe).0
                });
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(());
            }
            // The repo budget of the current directory is sized together
            // with the scan, never a second time.
            let here = std::env::current_dir()
                .ok()
                .and_then(|d| agent_gc_core::budget::repo_root(&d));
            let file = here.as_deref().map(agent_gc_core::budget::read_budget);
            let budgeted = matches!(file, Some(agent_gc_core::budget::BudgetFile::Budget(_)));
            let (report, here_budget) = progress::while_running("scanning", || {
                engine.scan_with_probe(here.as_deref().filter(|_| budgeted), probe)
            });
            for inst in &report.installs {
                let cost = inst
                    .headline
                    .map_or("no sessions in the last 7 days".to_string(), |t| {
                        format!("{} tokens at session start", tokens(t))
                    });
                println!("{} — {cost}", inst.install.label);
                for s in inst.sources.iter().take(10) {
                    println!("{}", scan_row(s));
                }
                if let Some(line) = switched_off_line(&report.restorable, &inst.install.id) {
                    println!("  {line}");
                }
                println!();
            }
            print_repo_budget_lines(file.as_ref(), here_budget.as_ref());
            print_garbage(&report.garbage);
            if let Some(line) = switch_off_consent_line(&report) {
                println!("{line}");
            }
            announce_build_caches(&engine, &report.garbage);
            Ok(())
        }
        Some("clean") => {
            if has("--dry-run") {
                let garbage = progress::while_running("looking for leftovers", || engine.garbage());
                print_garbage(&garbage.into_iter().filter(|g| g.auto).collect::<Vec<_>>());
                return Ok(());
            }
            let summary = if engine.store.settings().auto_clean_confirmed {
                progress::while_running("cleaning", || engine.clean_auto())?
            } else if has("--yes") {
                progress::while_running("cleaning", || engine.confirm_auto_clean())?
            } else {
                anyhow::bail!("automatic cleaning is not confirmed yet; it removes what `agc clean --dry-run` lists and, from then on, also switches off context sources unused for 30 days (reversibly: agc restore); review, then run `agc clean --yes`");
            };
            println!("{}", clean_line(&summary));
            if summary.quarantined > 0 {
                println!(
                    "{} items ({}) kept for a while so they can be put back: agc restore",
                    summary.quarantined,
                    bytes(summary.held)
                );
            }
            for e in &summary.errors {
                eprintln!("  skipped: {e}");
            }
            // After the cleaning, so this run took none of them yet.
            if !engine.store.settings().build_cache_announced {
                announce_build_caches(&engine, &engine.garbage());
            }
            Ok(())
        }
        Some("top") if has("--json") => top::json(&engine),
        Some("top") => top::run(&engine),
        Some("auto") if args.get(1).map(String::as_str) == Some("switch-off") => {
            anyhow::ensure!(
                args.get(2).map(String::as_str) == Some("on"),
                "usage: agc auto switch-off on"
            );
            engine.confirm_auto_switch_off()?;
            println!("automatic mode may now switch off context sources unused for 30 days (reversibly: agc restore)");
            Ok(())
        }
        Some("auto") => auto(&engine, args.get(1).map(String::as_str)),
        Some("limits") => limits::limits(&engine, args.get(1).map(String::as_str)),
        Some("notify") => notice::notify(&engine, args.get(1).map(String::as_str)),
        Some("sched") => sched::command(&engine, &args),
        Some("hooks") => hooks_cmd::command(&engine, &args),
        Some("daemon") => daemon(&engine),
        Some("log") => log::run(&engine, &args),
        Some("heap") => heap::run(&engine, &args),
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
                anyhow::bail!(usage("toggle"))
            };
            let on = match state.as_str() {
                "on" => true,
                "off" => false,
                _ => anyhow::bail!(usage("toggle")),
            };
            if source == "unused" {
                anyhow::ensure!(!on, "only `unused off`: switch sources back on one by one");
                let report = progress::while_running("scanning", || engine.scan());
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
                    "{} switched off in {install}; takes effect in new sessions. Back on: agc toggle {install} <source-id> on",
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
        Some("budget") if args.get(1).map(String::as_str) == Some("repo") => {
            anyhow::ensure!(args.len() <= 3, usage("budget"));
            let path = match args.get(2) {
                Some(p) => std::path::PathBuf::from(p),
                None => std::env::current_dir()?,
            };
            print_repo_budget(&engine, &path);
            Ok(())
        }
        Some("budget") => {
            let [_, install, limit] = args.as_slice() else {
                anyhow::bail!(usage("budget"))
            };
            if limit == "off" {
                engine.set_budget(install, None)?;
                println!("no start-up budget for {install}");
            } else {
                let tokens: u32 = limit.parse().map_err(|_| {
                    anyhow::anyhow!("{limit} is not a number of tokens\n\n{}", usage("budget"))
                })?;
                engine.set_budget(install, Some(tokens))?;
                println!(
                    "{install} keeps its start-up cost within {tokens} tokens: unused sources over it are switched off automatically"
                );
            }
            Ok(())
        }
        _ => anyhow::bail!(usage("")),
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
            println!("it also switches off context sources (plugins, skills, MCP servers) unused for 30 days");
            println!(
                "everything it removes or switches off stays restorable for a while: agc restore"
            );
            if !engine.store.settings().build_cache_announced {
                announce_build_caches(engine, &engine.garbage());
            }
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
        Some(_) => anyhow::bail!(usage("auto")),
    }
}

/// Asked of people who confirmed automatic mode before it could switch
/// context sources off.
/// What to say, once, before build caches of ended sessions are collected
/// automatically. `None` once it has been said.
fn build_cache_announcement(
    items: &[agent_gc_core::model::GarbageItem],
    announced: bool,
    interactive: bool,
) -> Option<String> {
    // Said only to someone who is reading: a script's or an agent's `scan`
    // must not count as the person having been told.
    if announced || !interactive {
        return None;
    }
    let caches: Vec<_> = items
        .iter()
        .filter(|g| g.kind == agent_gc_core::model::GarbageKind::BuildCache)
        .collect();
    let now = if caches.is_empty() {
        String::new()
    } else {
        format!(
            ": {} caches, {} now",
            caches.len(),
            bytes(caches.iter().map(|g| g.bytes).sum())
        )
    };
    Some(format!(
        "New: build caches (CACHEDIR.TAG) made by agent sessions that have ended are now quarantined for 24 hours (sooner if they would take more than a tenth of the free disk space), then deleted{now}. A cache comes back by itself when its session returns; agc restore brings one back by hand. Caches in a repository's main checkout are only listed."
    ))
}

/// Say it once and remember that it was said: from the next pass on,
/// automatic mode collects these caches. The daemon never calls this, so
/// nothing is collected before a person has seen the line.
fn announce_build_caches(engine: &Engine, items: &[agent_gc_core::model::GarbageItem]) {
    let announced = engine.store.settings().build_cache_announced;
    let interactive = std::io::IsTerminal::is_terminal(&std::io::stdout());
    if let Some(text) = build_cache_announcement(items, announced, interactive) {
        println!("{text}");
        let _ = engine.store.update_settings(|s| {
            s.build_cache_announced = true;
            Ok(())
        });
    }
}

fn switch_off_consent_line(r: &agent_gc_core::engine::Report) -> Option<&'static str> {
    (r.auto_clean_confirmed && !r.auto_switch_off_confirmed).then_some(
        "Automatic mode can now also switch off unused context sources: run `agc auto switch-off on` to allow.",
    )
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
    settings.auto_switch_off_confirmed = true;
    engine.store.save_settings(&settings)?;
    service::install(runner, setup, exe).inspect_err(|_| {
        let _ = engine.store.save_settings(&before);
        let _ = service::uninstall(runner, setup);
    })
}

/// Keep the service log under 1 MB while it runs.
/// Past 1 MB the log is copied to `daemon.log.1` (replacing the one
/// before) and emptied. Copied, not renamed: launchd and systemd keep the
/// file open for append, and would go on writing to the renamed one.
fn trim_log(log: &std::path::Path) {
    if std::fs::metadata(log).is_ok_and(|m| m.len() > 1_000_000) {
        let _ = std::fs::copy(log, log.with_extension("log.1"));
        let _ = std::fs::write(log, "");
    }
}

/// A daemon log line: local time first, so the log can be read later.
macro_rules! say {
    ($($arg:tt)*) => {
        eprintln!(
            "{} {}",
            agent_gc_core::chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            format!($($arg)*)
        )
    };
}

/// `agent-gc daemon`: the live collector, while this process is the owner.
fn daemon(engine: &Engine) -> anyhow::Result<()> {
    use std::sync::atomic::AtomicBool;
    let log = engine.store.root().join("daemon.log");
    trim_log(&log);
    let stop = AtomicBool::new(false);
    let cfg = agent_gc_core::live::Config::default();
    say!("agent-gc {} daemon started", env!("CARGO_PKG_VERSION"));
    loop {
        match engine.store.try_own() {
            Some(_owner) => {
                say!("collecting live");
                agent_gc_core::live::run(engine, &cfg, &stop, &|g, s| {
                    trim_log(&log);
                    if s.touched() {
                        say!("{g:?}: {}", daemon_line(s));
                        for e in &s.errors {
                            say!("  error: {e}");
                        }
                    }
                })?;
            }
            None => std::thread::sleep(std::time::Duration::from_secs(60)),
        }
    }
}

/// `, switched off 2 · ≈20k` when sources were switched off, else nothing.
fn switched_off_part(s: &agent_gc_core::engine::CleanedSummary) -> String {
    if s.sources == 0 {
        return String::new();
    }
    format!(", switched off {} · ≈{}", s.sources, tokens(s.tokens))
}

/// What `agent-gc clean` did.
fn clean_line(s: &agent_gc_core::engine::CleanedSummary) -> String {
    format!(
        "freed {}, {} processes, {} worktrees{}",
        bytes(s.bytes),
        s.processes,
        s.worktrees,
        switched_off_part(s)
    )
}

/// What one live collection did, for the daemon log.
fn daemon_line(s: &agent_gc_core::engine::CleanedSummary) -> String {
    format!(
        "freed {}, kept {} restorable, {} processes, {} worktrees{}, {} errors",
        bytes(s.bytes),
        bytes(s.held),
        s.processes,
        s.worktrees,
        switched_off_part(s),
        s.errors.len()
    )
}

/// `switched off automatically: meshy (16k), serena (4k) · agc restore <id> …`
fn switched_off_line(
    restorable: &[agent_gc_core::gc::graveyard::Entry],
    install: &str,
) -> Option<String> {
    let mine: Vec<_> = restorable
        .iter()
        .filter(|e| e.source.as_ref().is_some_and(|s| s.install == install))
        .collect();
    if mine.is_empty() {
        return None;
    }
    let names: Vec<String> = mine
        .iter()
        .map(|e| {
            let src = e.source.as_ref().expect("filtered");
            let name = e.label.rsplit_once(" · ").map_or(e.label.as_str(), |l| l.0);
            format!("{name} ({})", tokens(src.tokens))
        })
        .collect();
    let ids: Vec<String> = mine
        .iter()
        .map(|e| format!("agc restore {}", e.id))
        .collect();
    Some(format!(
        "switched off automatically: {} · {}",
        names.join(", "),
        ids.join(" · ")
    ))
}

fn print_garbage(items: &[GarbageItem]) {
    let total: u64 = items.iter().map(|g| g.bytes).sum();
    println!("{} items to clean, {}", items.len(), bytes(total));
    for g in items {
        println!("{}", garbage_line(g));
    }
}

/// One item of `clean --dry-run`: a context source is switched off, not sized.
fn garbage_line(g: &GarbageItem) -> String {
    let ask = if g.auto { "" } else { "(ask) " };
    if g.kind == agent_gc_core::model::GarbageKind::ContextSource {
        format!("  {ask}switch off · {}", g.label)
    } else {
        format!("  {ask}{}  {}", bytes(g.bytes), g.label)
    }
}

/// The scan's repo-budget lines: nothing unless the current directory is in a
/// repository with a budget file (a missing file costs one file read).
fn print_repo_budget_lines(
    file: Option<&agent_gc_core::budget::BudgetFile>,
    rb: Option<&agent_gc_core::budget::RepoBudget>,
) {
    use agent_gc_core::budget::{budget_line, BudgetFile};
    match (file, rb) {
        (Some(BudgetFile::Bad(why)), _) => println!("repo budget file unreadable: {why}"),
        (Some(BudgetFile::Budget(limit)), Some(rb)) => {
            for line in rb.installs.iter().filter_map(|i| budget_line(i, *limit)) {
                println!("{line}");
            }
        }
        _ => {}
    }
}

/// Token counts in the `budget repo` breakdown: `850 tokens`, `3.2k tokens`,
/// `12k tokens`.
fn fmt_tokens(n: u32) -> String {
    if n < 1000 {
        format!("{n} tokens")
    } else if n < 9950 {
        format!("{:.1}k tokens", f64::from(n) / 1000.0)
    } else {
        format!("{}k tokens", (u64::from(n) + 500) / 1000)
    }
}

/// `40000` -> `40,000`.
fn thousands(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// One `scan` row; `≈` only on estimates, with the column kept aligned.
fn scan_row(s: &agent_gc_core::Source) -> String {
    let state = if s.enabled { "on " } else { "off" };
    let mark = if s.approx { '≈' } else { ' ' };
    format!(
        "  [{state}] {mark}{:>6}  {}  {}",
        tokens(s.tokens),
        s.name,
        tui::flags_text(&s.flags)
    )
}

/// A repository source named relative to the repository.
fn repo_source_label(s: &agent_gc_core::Source) -> String {
    use agent_gc_core::SourceKind;
    match s.kind {
        SourceKind::Skill => format!(".claude/skills/{}", s.name),
        SourceKind::McpServer => format!(".mcp.json: {}", s.name),
        SourceKind::Hook => format!(".claude/settings.json: {}", s.name),
        _ => s.name.clone(),
    }
}

/// `agent-gc budget repo [path]`: the full breakdown, with or without a file.
fn print_repo_budget(engine: &Engine, path: &std::path::Path) {
    use agent_gc_core::budget::{budget_line, BudgetFile};
    let Some(rb) = progress::while_running("sizing the repository", || engine.repo_budget(path))
    else {
        println!("not inside a git repository");
        return;
    };
    println!("{}", rb.repo.display());
    let limit = match &rb.budget {
        BudgetFile::Budget(n) => {
            println!("budget: {} tokens", thousands(*n));
            Some(*n)
        }
        BudgetFile::Missing => {
            println!("no budget file (.agent-gc.toml with [budget] max_start_tokens)");
            None
        }
        BudgetFile::Bad(why) => {
            println!("budget file unreadable: {why}");
            None
        }
    };
    println!("(all figures are estimates)");
    for i in &rb.installs {
        println!();
        let now = agent_gc_core::chrono::Utc::now();
        match i.measured {
            None => println!("{}", measured_line(i, now)),
            Some(_) => {
                println!("{}", i.label);
                println!("{}", measured_line(i, now));
                if let Some(line) = limit.and_then(|l| budget_line(i, l)) {
                    println!("  {line}");
                }
                println!("  repo part:  {}", fmt_tokens(i.repo_part));
                if let Some(y) = i.machine_part {
                    println!("  your setup: {}", fmt_tokens(y));
                }
                for (name, t) in &i.heaviest_machine {
                    println!("    {}  {name}", fmt_tokens(*t));
                }
            }
        }
    }
    println!();
    println!("repo sources, heaviest first:");
    for s in sorted_repo_sources(&rb.repo_sources) {
        println!("  {}  {}", fmt_tokens(s.tokens), repo_source_label(s));
    }
}

/// What was measured for one installation: the 7-day median, or the median
/// of the last 10 sessions with the newest one's age, or nothing recorded.
fn measured_line(
    i: &agent_gc_core::budget::RepoInstallBudget,
    now: agent_gc_core::chrono::DateTime<agent_gc_core::chrono::Utc>,
) -> String {
    let Some(m) = i.measured else {
        return format!("{} — no recorded sessions in this repository", i.label);
    };
    let mut s = format!("  measured at session start: {}", fmt_tokens(m));
    if !i.recent_window {
        s.push_str(" (median of the last 10 sessions");
        if let Some(at) = i.newest_session {
            let days = (now - at).num_days().max(0);
            s.push_str(&match days {
                0 => ", newest today".to_string(),
                1 => ", newest 1 day ago".to_string(),
                d => format!(", newest {d} days ago"),
            });
        }
        s.push(')');
    }
    s
}

fn sorted_repo_sources(list: &[agent_gc_core::Source]) -> Vec<&agent_gc_core::Source> {
    let mut v: Vec<_> = list.iter().collect();
    v.sort_by(|a, b| b.tokens.cmp(&a.tokens).then(a.name.cmp(&b.name)));
    v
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

    fn row_source(approx: bool) -> agent_gc_core::Source {
        agent_gc_core::Source {
            id: "meshy".into(),
            kind: agent_gc_core::model::SourceKind::Plugin,
            name: "meshy".into(),
            tokens: 19_000,
            approx,
            enabled: true,
            toggleable: true,
            flags: vec![],
            last_used: None,
            scope: Default::default(),
        }
    }

    #[test]
    fn scan_row_marks_only_estimates() {
        let measured = scan_row(&row_source(false));
        assert!(!measured.contains('≈'), "{measured}");
        assert!(measured.contains("[on ]"), "{measured}");
        let estimate = scan_row(&row_source(true));
        assert!(estimate.contains("≈"), "{estimate}");
        // Same column for the name either way.
        assert_eq!(
            measured.chars().count(),
            estimate.chars().count(),
            "{measured} / {estimate}"
        );
    }

    fn install_budget(
        measured: Option<u32>,
        newest_days: Option<i64>,
        recent_window: bool,
        now: agent_gc_core::chrono::DateTime<agent_gc_core::chrono::Utc>,
    ) -> agent_gc_core::budget::RepoInstallBudget {
        agent_gc_core::budget::RepoInstallBudget {
            install_id: "i".into(),
            label: "~/.claude".into(),
            config_dir: Default::default(),
            measured,
            repo_part: 0,
            machine_part: None,
            heaviest_machine: vec![],
            over: false,
            newest_session: newest_days.map(|d| now - agent_gc_core::chrono::Duration::days(d)),
            recent_window,
        }
    }

    #[test]
    fn measured_lines_say_what_was_measured() {
        let now = agent_gc_core::chrono::Utc::now();
        assert_eq!(
            measured_line(&install_budget(None, None, false, now), now),
            "~/.claude — no recorded sessions in this repository"
        );
        assert_eq!(
            measured_line(&install_budget(Some(9000), Some(0), true, now), now),
            "  measured at session start: 9.0k tokens"
        );
        assert_eq!(
            measured_line(&install_budget(Some(9000), Some(12), false, now), now),
            "  measured at session start: 9.0k tokens (median of the last 10 sessions, newest 12 days ago)"
        );
        assert_eq!(
            measured_line(&install_budget(Some(9000), Some(1), false, now), now),
            "  measured at session start: 9.0k tokens (median of the last 10 sessions, newest 1 day ago)"
        );
    }

    #[test]
    fn dry_run_lists_a_source_as_a_switch_off_not_bytes() {
        let g = |kind, label: &str, bytes| GarbageItem {
            kind,
            id: "x".into(),
            label: label.into(),
            bytes,
            auto: true,
        };
        assert_eq!(
            garbage_line(&g(
                agent_gc_core::model::GarbageKind::ContextSource,
                "meshy · 16k tokens",
                0
            )),
            "  switch off · meshy · 16k tokens"
        );
        assert_eq!(
            garbage_line(&g(
                agent_gc_core::model::GarbageKind::TmpDir,
                "temp files · s1",
                2000
            )),
            "  2.0 KB  temp files · s1"
        );
    }

    #[test]
    fn clean_and_daemon_lines_count_switched_off_sources() {
        let s = agent_gc_core::engine::CleanedSummary {
            bytes: 2000,
            processes: 1,
            sources: 2,
            tokens: 20000,
            ..Default::default()
        };
        assert_eq!(
            clean_line(&s),
            "freed 2.0 KB, 1 processes, 0 worktrees, switched off 2 · ≈20k"
        );
        assert!(
            daemon_line(&s).contains(", switched off 2 · ≈20k,"),
            "{}",
            daemon_line(&s)
        );
        let none = agent_gc_core::engine::CleanedSummary::default();
        assert!(!clean_line(&none).contains("switched off"));
        assert!(!daemon_line(&none).contains("switched off"));
    }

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
    fn build_cache_announcement_is_shown_once() {
        use agent_gc_core::model::{GarbageItem, GarbageKind};
        let item = |kind, bytes| GarbageItem {
            kind,
            id: "x".into(),
            label: "x".into(),
            bytes,
            auto: false,
        };
        let items = vec![
            item(GarbageKind::BuildCache, 3_000_000_000),
            item(GarbageKind::BuildCache, 1_500_000_000),
            item(GarbageKind::TmpDir, 9_000_000_000),
        ];
        let text = build_cache_announcement(&items, false, true).unwrap();
        assert!(text.starts_with("New: build caches"), "{text}");
        assert!(text.contains("2 caches, 4.5 GB now"), "{text}");
        assert!(text.contains("24 hours"), "{text}");
        assert!(text.contains("agc restore"), "{text}");
        assert!(text.contains("main checkout are only listed"), "{text}");
        assert_eq!(build_cache_announcement(&items, true, true), None);
        // Nobody is reading: not said, and so not counted as said.
        assert_eq!(build_cache_announcement(&items, false, false), None);
        assert!(text.contains("sooner"), "{text}");
        // Nothing to collect yet: still said once, without numbers.
        let none = build_cache_announcement(&[], false, true).unwrap();
        assert!(!none.contains("caches,"), "{none}");
        assert!(none.contains("24 hours"), "{none}");
    }

    #[test]
    fn scan_asks_for_switch_off_consent_only_when_missing() {
        let mut r = agent_gc_core::engine::Report {
            installs: vec![],
            garbage: vec![],
            cleaned_today: Default::default(),
            auto_clean_confirmed: true,
            auto_switch_off_confirmed: false,
            clean_errors: vec![],
            restorable: vec![],
            repo_budgets: vec![],
        };
        let line = switch_off_consent_line(&r).unwrap();
        assert!(line.contains("agc auto switch-off on"));
        r.auto_switch_off_confirmed = true;
        assert!(switch_off_consent_line(&r).is_none());
        r.auto_switch_off_confirmed = false;
        r.auto_clean_confirmed = false;
        assert!(switch_off_consent_line(&r).is_none());
    }

    #[test]
    fn log_is_trimmed_past_a_megabyte() {
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("daemon.log");
        std::fs::write(&log, vec![b'x'; 1_000_001]).unwrap();
        trim_log(&log);
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        assert_eq!(
            std::fs::metadata(log.with_extension("log.1"))
                .unwrap()
                .len(),
            1_000_001
        );
        std::fs::write(&log, "short").unwrap();
        trim_log(&log);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "short");
    }
}

#[cfg(test)]
mod breakdown_tests {
    use super::*;

    #[test]
    fn token_formatter_ranges() {
        assert_eq!(fmt_tokens(0), "0 tokens");
        assert_eq!(fmt_tokens(999), "999 tokens");
        assert_eq!(fmt_tokens(1000), "1.0k tokens");
        assert_eq!(fmt_tokens(3240), "3.2k tokens");
        assert_eq!(fmt_tokens(9999), "10k tokens");
        assert_eq!(fmt_tokens(10_000), "10k tokens");
        assert_eq!(fmt_tokens(52_300), "52k tokens");
        assert_eq!(thousands(40_000), "40,000");
        assert_eq!(thousands(500), "500");
    }
}
