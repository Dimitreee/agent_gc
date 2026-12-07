//! `agent-gc hooks on|off|status`: the SessionStart/SessionEnd hooks that
//! clean before and after every Claude Code session.

use std::path::Path;

use agent_gc_core::chrono::{DateTime, Local, Utc};
use agent_gc_core::claude::hooks_install::{command_for, is_agent_gc_command, set_hook};
use agent_gc_core::config_edit::edit_json;
use agent_gc_core::engine::Engine;
use agent_gc_core::watch::state;
use anyhow::Context as _;

use crate::sched::{claude_installs, confirm, hooks_installed};

/// (event, matcher, hook args)
const HOOKS: [(&str, Option<&str>, &str); 2] = [
    ("SessionStart", None, "hook session-start"),
    ("SessionEnd", None, "hook session-end"),
];

fn edit_all(engine: &Engine, exe: &Path, present: bool) -> anyhow::Result<usize> {
    let dirs = claude_installs(engine);
    for dir in &dirs {
        let path = dir.join("settings.json");
        if !present && !path.exists() {
            continue;
        }
        let edited = edit_json(&path, &engine.store.backups_dir(), |v| {
            for (event, matcher, args) in HOOKS {
                let command = command_for(exe, args);
                set_hook(v, event, matcher, &command, present, &|c| {
                    is_agent_gc_command(c, args)
                })?;
            }
            Ok(())
        });
        match edited {
            Err(e) if present => return Err(e),
            Err(e) => eprintln!("skipped {}: {e}", path.display()),
            Ok(()) => {}
        }
    }
    Ok(dirs.len())
}

pub fn hooks_on(engine: &Engine, exe: &Path, yes: bool) -> anyhow::Result<usize> {
    confirm(&claude_installs(engine), yes, "hooks", &|p| {
        format!(
            "adds SessionStart and SessionEnd hooks in {}: Agent GC records each session and, when Claude Code exits, ends the processes it left, deletes its temp files and quarantines new empty worktrees it worked in",
            p.display()
        )
    })?;
    let n = edit_all(engine, exe, true)?;
    engine.store.update_settings(|s| {
        s.session_hooks = true;
        Ok(())
    })?;
    Ok(n)
}

pub fn hooks_off(engine: &Engine, exe: &Path) -> anyhow::Result<usize> {
    let n = edit_all(engine, exe, false)?;
    engine.store.update_settings(|s| {
        s.session_hooks = false;
        Ok(())
    })?;
    Ok(n)
}

pub fn status_text(engine: &Engine) -> String {
    let mut out = format!(
        "hooks: {}\n",
        if engine.store.settings().session_hooks {
            "on"
        } else {
            "off"
        }
    );
    for d in claude_installs(engine) {
        let on = hooks_installed(&d.join("settings.json"), &HOOKS);
        out.push_str(&format!(
            "  {}: {}\n",
            d.display(),
            if on { "on" } else { "off" }
        ));
    }
    let watches = state::list(&state::watches_dir(engine.store.root()));
    out.push_str("live watches:");
    if watches.is_empty() {
        out.push_str(" none\n");
    } else {
        out.push('\n');
    }
    for w in &watches {
        let project = w.before.project.as_ref().unwrap_or(&w.cwd);
        let since = w.created.with_timezone(&Local).format("%Y-%m-%d %H:%M");
        out.push_str(&format!(
            "  {}  {}  sessions {}  since {since}\n",
            w.id,
            project.display(),
            w.sessions.len()
        ));
    }
    let epoch = DateTime::<Utc>::UNIX_EPOCH;
    let all = engine.store.journal_since(epoch);
    let recent: Vec<_> = all.iter().filter(|e| e.action == "session").collect();
    out.push_str("last sessions:");
    if recent.is_empty() {
        out.push_str(" none\n");
    } else {
        out.push('\n');
    }
    for e in recent.iter().rev().take(5).rev() {
        out.push_str(&format!(
            "  {}  {}  {}\n",
            e.at.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
            e.target,
            e.label
        ));
    }
    out
}

/// `agent-gc hooks on [--yes] | off | status`.
pub fn command(engine: &Engine, args: &[String]) -> anyhow::Result<()> {
    let yes = args.iter().any(|a| a == "--yes");
    match args.get(1).map(String::as_str) {
        Some("on") => {
            let n = hooks_on(engine, &crate::status_line_owner::installable_exe()?, yes)?;
            println!(
                "hooks are on in {n} installation(s); running sessions need a restart to pick them up"
            );
        }
        Some("off") => {
            let exe = std::env::current_exe().context("cannot find the agent-gc binary")?;
            let n = hooks_off(engine, &exe)?;
            println!("hooks are off ({n} installation(s) checked); sessions already watched still finish");
        }
        Some("status") => print!("{}", status_text(engine)),
        _ => anyhow::bail!("usage: agent-gc hooks on [--yes] | off | status"),
    }
    Ok(())
}
