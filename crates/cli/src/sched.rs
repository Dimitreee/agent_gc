//! `agent-gc sched`: the tool-call hooks. The status line is Agent GC's
//! shared one (`status_line_owner`); `sched --statusline` is kept as an
//! alias for lines installed by older versions.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;

use agent_gc_core::chrono::Utc;
use agent_gc_core::claude::discover::install_id_for;
use agent_gc_core::config_edit::write_atomic;
use agent_gc_core::engine::data_dir;
use agent_gc_core::sched::{decide, journal, lag, sched_dir, usage, window};
use agent_gc_core::store::Store;
use serde_json::Value;

use crate::status_line_owner as owner;

/// `agent-gc sched --statusline --install <config_dir>` (older versions'
/// line): runs the shared status line for that installation. The user's
/// line is read from where older versions kept it until `limits on` or
/// `sched on` migrates it.
pub fn run_statusline(args: &[String]) {
    let config_dir = args
        .iter()
        .position(|a| a == "--install")
        .and_then(|i| args.get(i + 1))
        .map_or("", String::as_str);
    let env: HashMap<String, String> = std::env::vars().collect();
    let home = env
        .get("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    let id = if config_dir.is_empty() {
        String::new()
    } else {
        install_id_for(Path::new(config_dir), &home)
    };
    crate::statusline::main_with(&id, None, Some(config_dir));
}

/// `agent-gc sched --hook pre|post|prompt`. Exits 0 and prints nothing on
/// any error or panic: a broken scheduler must never block a session.
pub fn run_hook(kind: &str) {
    std::panic::set_hook(Box::new(|_| {}));
    let out = std::panic::catch_unwind(|| hook_body(kind).ok().flatten())
        .ok()
        .flatten();
    if let Some(line) = out {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }
}

/// A session or agent id usable as a single path component.
fn safe_name(s: &str) -> Option<&str> {
    let ok = !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0']);
    ok.then_some(s)
}

fn hook_body(kind: &str) -> anyhow::Result<Option<String>> {
    let mut raw = Vec::new();
    std::io::stdin().read_to_end(&mut raw)?;
    let input: Value = serde_json::from_slice(&raw)?;
    let env: HashMap<String, String> = std::env::vars().collect();
    let root = data_dir(&env)?;
    if !root.join("settings.json").is_file() {
        return Ok(None); // never configured, so never enabled
    }
    let store = Store::open(root.clone())?;
    let settings = store.settings().sched;
    if !settings.enabled {
        return Ok(None);
    }
    let dir = sched_dir(&root);
    let session = input
        .get("session_id")
        .and_then(Value::as_str)
        .and_then(safe_name)
        .ok_or_else(|| anyhow::anyhow!("no session_id"))?;
    let agent = journal::agent_key(&input);
    let agent = safe_name(&agent).ok_or_else(|| anyhow::anyhow!("bad agent_id"))?;
    let jpath = journal::journal_path(&dir, session, agent);
    let spath = decide::state_path(&dir, session, agent);
    match kind {
        "post" => {
            if let Some(rec) = journal::record_from_post(&input, Utc::now()) {
                journal::append(&jpath, &rec)?;
            }
            Ok(None)
        }
        "prompt" => {
            if agent == "main" {
                std::fs::create_dir_all(dir.join(session))?;
                write_atomic(&jpath, b"")?;
                let mut st = decide::load_state(&spath);
                decide::on_prompt(&mut st);
                write_atomic(&spath, &serde_json::to_vec(&st)?)?;
            }
            Ok(None)
        }
        "pre" => {
            let now = Utc::now();
            let mut st = decide::load_state(&spath);
            let call = lag::call_from_pre(&input);
            let journal = journal::tail(&jpath, 50);
            let transcript = input
                .get("transcript_path")
                .and_then(Value::as_str)
                .map(Path::new);
            let is_subagent = agent != "main";
            let tokens = match transcript {
                None => None,
                Some(t) if !is_subagent => usage::main_context(t, &mut st.cursor),
                Some(t) => usage::subagent_transcript(t, session, agent).map(|p| {
                    usage::subagent_new_tokens(&p, &mut st.cursor, &mut st.sub_tokens);
                    st.sub_tokens
                }),
            };
            let win = window::current_for_env(&root, &env, now);
            let mode = input.get("permission_mode").and_then(Value::as_str);
            let out = decide::decide(
                &mut st,
                &call,
                &journal,
                tokens,
                win.as_ref(),
                is_subagent,
                mode,
                &settings,
            );
            std::fs::create_dir_all(dir.join(session))?;
            // A lost state write must not swallow a deny already decided.
            let _ = serde_json::to_vec(&st).map(|b| write_atomic(&spath, &b));
            Ok(decide::output_json("PreToolUse", &out))
        }
        _ => Ok(None),
    }
}

// ---- on / off / status / release ----

use std::io::{BufRead, IsTerminal};
use std::path::PathBuf;

use agent_gc_core::chrono::Local;
use agent_gc_core::claude::hooks_install::{command_for, is_agent_gc_command, set_hook};
use agent_gc_core::config_edit::edit_json;
use agent_gc_core::engine::Engine;
use agent_gc_core::model::AgentKind;
use agent_gc_core::sched::Status;
use anyhow::Context as _;

/// (event, matcher, hook args)
const HOOKS: [(&str, Option<&str>, &str); 4] = [
    ("PreToolUse", Some("*"), "sched --hook pre"),
    ("PostToolUse", Some("*"), "sched --hook post"),
    // Failed calls (a non-zero Bash exit too) arrive only here.
    ("PostToolUseFailure", Some("*"), "sched --hook post"),
    ("UserPromptSubmit", None, "sched --hook prompt"),
];

pub(crate) fn claude_installs(engine: &Engine) -> Vec<PathBuf> {
    engine
        .installs()
        .into_iter()
        .filter(|(_, i)| i.agent == AgentKind::Claude)
        .map(|(_, i)| i.config_dir)
        .collect()
}

pub(crate) fn hooks_installed(path: &Path, hooks: &[(&str, Option<&str>, &str)]) -> bool {
    let Ok(v) = std::fs::read(path)
        .map_err(anyhow::Error::from)
        .and_then(|b| Ok(serde_json::from_slice::<Value>(&b)?))
    else {
        return false;
    };
    hooks.iter().all(|(event, _, args)| {
        v["hooks"][event].as_array().is_some_and(|groups| {
            groups.iter().any(|g| {
                g["hooks"].as_array().is_some_and(|hs| {
                    hs.iter().any(|h| {
                        h["command"]
                            .as_str()
                            .is_some_and(|c| is_agent_gc_command(c, args))
                    })
                })
            })
        })
    })
}

/// Asks before changing Claude Code settings; `cmd` names the command in the
/// refusal and `line` makes the per-file line shown from the settings path.
pub(crate) fn confirm(
    dirs: &[PathBuf],
    yes: bool,
    cmd: &str,
    line: &dyn Fn(&Path) -> String,
) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("{cmd} on changes Claude Code settings; re-run with --yes to confirm");
    }
    for d in dirs {
        println!("{}", line(&d.join("settings.json")));
    }
    print!("Continue? [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    anyhow::ensure!(
        matches!(line.trim(), "y" | "Y" | "yes"),
        "cancelled; nothing changed"
    );
    Ok(())
}

/// Takes the shared status line (which records the plan window), then adds
/// the hooks.
pub fn sched_on(engine: &Engine, exe: &Path, yes: bool) -> anyhow::Result<usize> {
    let dirs = claude_installs(engine);
    confirm(&dirs, yes, "sched", &|p| {
        format!(
                "adds PreToolUse, PostToolUse, PostToolUseFailure, UserPromptSubmit hooks and Agent GC's status line (shared with limits; your own line is kept and still shown) in {}",
                p.display()
            )
    })?;
    owner::acquire(engine, exe, owner::SCHED)?;
    for dir in &dirs {
        let path = dir.join("settings.json");
        edit_json(&path, &engine.store.backups_dir(), |v| {
            for (event, matcher, args) in HOOKS {
                let command = command_for(exe, args);
                set_hook(v, event, matcher, &command, true, &|c| {
                    is_agent_gc_command(c, args)
                })?;
            }
            Ok(())
        })?;
    }
    engine.store.update_settings(|s| {
        s.sched.enabled = true;
        Ok(())
    })?;
    Ok(dirs.len())
}

/// Removes the hooks, then lets go of the shared status line (which stays
/// while `limits` uses it).
pub fn sched_off(engine: &Engine, exe: &Path) -> anyhow::Result<usize> {
    let dirs = claude_installs(engine);
    for dir in &dirs {
        let path = dir.join("settings.json");
        if !path.exists() {
            continue;
        }
        let edited = edit_json(&path, &engine.store.backups_dir(), |v| {
            for (event, matcher, args) in HOOKS {
                let command = command_for(exe, args);
                set_hook(v, event, matcher, &command, false, &|c| {
                    is_agent_gc_command(c, args)
                })?;
            }
            Ok(())
        });
        if let Err(e) = edited {
            eprintln!("skipped {}: {e}", path.display());
        }
    }
    let released = owner::release(engine, exe, owner::SCHED);
    engine.store.update_settings(|s| {
        s.sched.enabled = false;
        Ok(())
    })?;
    released?;
    Ok(dirs.len())
}

/// Every `<session>/<agent>.state.json` under the scheduler directory.
fn all_states(dir: &Path) -> Vec<(String, String, decide::AgentState)> {
    let mut out = Vec::new();
    let Ok(sessions) = std::fs::read_dir(dir) else {
        return out;
    };
    for s in sessions.flatten().filter(|e| e.path().is_dir()) {
        let session = s.file_name().to_string_lossy().into_owned();
        let Ok(files) = std::fs::read_dir(s.path()) else {
            continue;
        };
        for f in files.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if let Some(agent) = name.strip_suffix(".state.json") {
                out.push((
                    session.clone(),
                    agent.to_string(),
                    decide::load_state(&f.path()),
                ));
            }
        }
    }
    out.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    out
}

pub fn status_text(engine: &Engine) -> String {
    let root = engine.store.root().to_path_buf();
    let dir = sched_dir(&root);
    let mut out = format!(
        "sched: {}\n",
        if engine.store.settings().sched.enabled {
            "on"
        } else {
            "off"
        }
    );
    for d in claude_installs(engine) {
        let state = if hooks_installed(&d.join("settings.json"), &HOOKS) {
            "installed"
        } else {
            "not installed"
        };
        out.push_str(&format!("  {}: hooks {state}\n", d.display()));
    }
    match window::current_for_env(&root, &engine.env, Utc::now()) {
        Some(w) => {
            let resets = w.resets_at.map_or(String::new(), |t| {
                format!(" · resets {}", t.with_timezone(&Local).format("%H:%M"))
            });
            out.push_str(&format!(
                "window: five_hour {:.0}%{resets}\n",
                w.five_hour_pct
            ));
        }
        None => out.push_str("window: unknown\n"),
    }
    for (session, agent, st) in all_states(&dir) {
        if st.status != Status::Running {
            let short: String = session.chars().take(8).collect();
            out.push_str(&format!(
                "  {short} {agent} {} — {}\n",
                st.status.as_str(),
                st.reason
            ));
        }
    }
    out
}

pub fn release(engine: &Engine, id: &str) -> anyhow::Result<usize> {
    anyhow::ensure!(
        !id.is_empty(),
        "usage: agent-gc sched release <session-or-agent id>"
    );
    let dir = sched_dir(engine.store.root());
    let hits: Vec<_> = all_states(&dir)
        .into_iter()
        .filter(|(s, a, _)| s.starts_with(id) || a.starts_with(id))
        .collect();
    anyhow::ensure!(!hits.is_empty(), "no scheduler state matches {id}");
    if hits.iter().any(|h| h.0 != hits[0].0) {
        let list: Vec<String> = hits.iter().map(|(s, a, _)| format!("  {s} {a}")).collect();
        anyhow::bail!("{id} matches more than one session:\n{}", list.join("\n"));
    }
    for (session, agent, mut st) in hits.clone() {
        decide::release(&mut st);
        let spath = decide::state_path(&dir, &session, &agent);
        write_atomic(&spath, &serde_json::to_vec(&st)?)?;
        write_atomic(&journal::journal_path(&dir, &session, &agent), b"")?;
    }
    Ok(hits.len())
}

/// `agent-gc sched on|off|status|release <id>`.
pub fn command(engine: &Engine, args: &[String]) -> anyhow::Result<()> {
    let yes = args.iter().any(|a| a == "--yes");
    match args.get(1).map(String::as_str) {
        Some("on") => {
            let n = sched_on(engine, &owner::installable_exe()?, yes)?;
            println!(
                "sched is on in {n} installation(s); running sessions need a restart to pick it up"
            );
        }
        Some("off") => {
            let exe = std::env::current_exe().context("cannot find the agent-gc binary")?;
            let n = sched_off(engine, &exe)?;
            println!("sched is off ({n} installation(s) checked); running sessions need a restart to drop it");
        }
        Some("status") => print!("{}", status_text(engine)),
        Some("release") => {
            let id = args.get(2).map_or("", String::as_str);
            let n = release(engine, id)?;
            println!("released {n} agent(s)");
        }
        _ => anyhow::bail!("usage: agent-gc sched on [--yes] | off | status | release <id>"),
    }
    Ok(())
}
