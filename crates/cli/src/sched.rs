//! `agent-gc sched`: the status line wrapper and the tool-call hooks.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agent_gc_core::chrono::Utc;
use agent_gc_core::config_edit::write_atomic;
use agent_gc_core::engine::data_dir;
use agent_gc_core::sched::{decide, journal, lag, sched_dir, usage, window};
use agent_gc_core::store::Store;
use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(5);

/// `agent-gc sched --statusline --install <config_dir>`: capture the rate
/// limits, then behave exactly like the user's previous status line. Never
/// fails and never prints anything but what the previous command printed.
pub fn run_statusline(args: &[String]) {
    let mut input = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut input);
    let config_dir = args
        .iter()
        .position(|a| a == "--install")
        .and_then(|i| args.get(i + 1));

    let mut command = None;
    let env: HashMap<String, String> = std::env::vars().collect();
    if let Ok(root) = data_dir(&env) {
        if let Ok(parsed) = serde_json::from_slice::<Value>(&input) {
            let _ = window::capture(&sched_dir(&root), &parsed, Utc::now());
        }
        if let (Some(dir), Ok(store)) = (config_dir, Store::open(root)) {
            command = prev_command(&store.settings().sched.prev_status_line.get(dir));
        }
    }

    let out = command.and_then(|c| run_previous(&c, &input));
    let mut stdout = std::io::stdout().lock();
    match out {
        Some(bytes) => {
            let _ = stdout.write_all(&bytes);
        }
        None => {
            let _ = writeln!(stdout);
        }
    }
    let _ = stdout.flush();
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
            let win = window::current(&dir, now);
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

fn prev_command(prev: &Option<&Value>) -> Option<String> {
    let v = (*prev)?;
    if v["type"] != "command" {
        return None;
    }
    v["command"].as_str().map(str::to_string)
}

/// Run `sh -c command` with `input` on stdin; its stdout, or None on
/// failure to start or timeout (the whole process group is killed). If the
/// child exits but a leftover background process still holds the pipe, we
/// return what was read so far once the time budget is spent.
fn run_previous(command: &str, input: &[u8]) -> Option<Vec<u8>> {
    use std::os::unix::process::CommandExt as _;
    use std::sync::{mpsc, Arc, Mutex};

    let mut child = Command::new("sh")
        .args(["-c", command])
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let pgid = child.id() as i32;
    let kill_group = |child: &mut std::process::Child| {
        // SAFETY: plain signal to the process group we created.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        let _ = child.kill();
        let _ = child.wait();
    };
    let Some(mut stdin) = child.stdin.take() else {
        kill_group(&mut child);
        return None;
    };
    let data = input.to_vec();
    std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let Some(mut stdout) = child.stdout.take() else {
        kill_group(&mut child);
        return None;
    };
    let buf = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let shared = Arc::clone(&buf);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut chunk) {
            if n == 0 {
                break;
            }
            if let Ok(mut b) = shared.lock() {
                b.extend_from_slice(&chunk[..n]);
            }
        }
        let _ = done_tx.send(());
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let left = TIMEOUT.saturating_sub(start.elapsed());
                // Timeout here: a background holder keeps the pipe open;
                // take what arrived and do not wait for the reader.
                let _ = done_rx.recv_timeout(left);
                return buf.lock().ok().map(|b| b.clone());
            }
            Ok(None) if start.elapsed() < TIMEOUT => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                kill_group(&mut child);
                return None;
            }
        }
    }
}

// ---- on / off / status / release ----

use std::cell::RefCell;
use std::io::{BufRead, IsTerminal};
use std::path::PathBuf;

use agent_gc_core::chrono::Local;
use agent_gc_core::claude::hooks_install::{command_for, is_agent_gc_command, set_hook};
use agent_gc_core::config_edit::edit_json;
use agent_gc_core::engine::Engine;
use agent_gc_core::model::AgentKind;
use agent_gc_core::sched::Status;
use anyhow::Context as _;
use serde_json::json;

/// (event, matcher, hook args)
const HOOKS: [(&str, Option<&str>, &str); 4] = [
    ("PreToolUse", Some("*"), "sched --hook pre"),
    ("PostToolUse", Some("*"), "sched --hook post"),
    // Failed calls (a non-zero Bash exit too) arrive only here.
    ("PostToolUseFailure", Some("*"), "sched --hook post"),
    ("UserPromptSubmit", None, "sched --hook prompt"),
];

/// The statusLine arguments; the dir is single-quoted for `sh`.
fn status_line_args(config_dir: &str) -> String {
    format!(
        "sched --statusline --install '{}'",
        config_dir.replace('\'', "'\\''")
    )
}

/// Is this statusLine value the one we installed (for any config dir)?
fn is_our_status_line(v: &Value) -> bool {
    let Some(cmd) = v["command"].as_str() else {
        return false;
    };
    cmd.split_once(" sched --statusline --install ")
        .is_some_and(|(exe, _)| is_agent_gc_command(&format!("{exe} x"), "x"))
}

/// Our statusLine: the previous object with only `type` and `command`
/// replaced, so its other fields (e.g. `padding`) keep working while on.
fn wrapped_status_line(prev: Option<&Value>, command: &str) -> Value {
    let mut line = match prev {
        Some(Value::Object(o)) => Value::Object(o.clone()),
        _ => json!({}),
    };
    line["type"] = json!("command");
    line["command"] = json!(command);
    line
}

fn claude_installs(engine: &Engine) -> Vec<PathBuf> {
    engine
        .installs()
        .into_iter()
        .filter(|(_, i)| i.agent == AgentKind::Claude)
        .map(|(_, i)| i.config_dir)
        .collect()
}

fn hooks_installed(path: &Path) -> bool {
    let Ok(v) = std::fs::read(path)
        .map_err(anyhow::Error::from)
        .and_then(|b| Ok(serde_json::from_slice::<Value>(&b)?))
    else {
        return false;
    };
    HOOKS.iter().all(|(event, _, args)| {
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

fn confirm(dirs: &[PathBuf], yes: bool) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("sched on changes Claude Code settings; re-run with --yes to confirm");
    }
    for d in dirs {
        println!(
            "adds PreToolUse, PostToolUse, PostToolUseFailure, UserPromptSubmit hooks and wraps statusLine in {}",
            d.join("settings.json").display()
        );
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

pub fn sched_on(engine: &Engine, exe: &Path, yes: bool) -> anyhow::Result<usize> {
    let dirs = claude_installs(engine);
    confirm(&dirs, yes)?;
    let mut settings = engine.store.settings_strict()?;
    for dir in &dirs {
        let key = dir.display().to_string();
        let path = dir.join("settings.json");
        let command = command_for(exe, &status_line_args(&key));
        // Persist the previous statusLine before touching the file, so a
        // later failure can never lose it.
        let existing: Value = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|_| {
                anyhow::anyhow!("{} is not valid JSON; left untouched", path.display())
            })?,
            Err(_) => json!({}),
        };
        match existing.get("statusLine") {
            Some(c) if is_our_status_line(c) => {}
            other => {
                settings
                    .sched
                    .prev_status_line
                    .insert(key.clone(), other.cloned().unwrap_or(Value::Null));
                engine.store.save_settings(&settings)?;
            }
        }
        edit_json(&path, &engine.store.backups_dir(), |v| {
            for (event, matcher, args) in HOOKS {
                let command = command_for(exe, args);
                set_hook(v, event, matcher, &command, true, &|c| {
                    is_agent_gc_command(c, args)
                })?;
            }
            v["statusLine"] = wrapped_status_line(v.get("statusLine"), &command);
            Ok(())
        })?;
    }
    settings.sched.enabled = true;
    engine.store.save_settings(&settings)?;
    Ok(dirs.len())
}

pub fn sched_off(engine: &Engine, exe: &Path) -> anyhow::Result<usize> {
    let mut settings = engine.store.settings_strict()?;
    let dirs = claude_installs(engine);
    for dir in &dirs {
        let key = dir.display().to_string();
        let path = dir.join("settings.json");
        if !path.exists() {
            continue;
        }
        let saved = settings.sched.prev_status_line.get(&key).cloned();
        let restored = RefCell::new(false);
        let edited = edit_json(&path, &engine.store.backups_dir(), |v| {
            for (event, matcher, args) in HOOKS {
                let command = command_for(exe, args);
                set_hook(v, event, matcher, &command, false, &|c| {
                    is_agent_gc_command(c, args)
                })?;
            }
            *restored.borrow_mut() = false;
            if v.get("statusLine").is_some_and(is_our_status_line) {
                match &saved {
                    Some(p) if !p.is_null() => v["statusLine"] = p.clone(),
                    _ => {
                        if let Some(o) = v.as_object_mut() {
                            o.remove("statusLine");
                        }
                    }
                }
                *restored.borrow_mut() = true;
            }
            Ok(())
        });
        if let Err(e) = edited {
            eprintln!("skipped {}: {e}", path.display());
            continue;
        }
        if restored.into_inner() {
            settings.sched.prev_status_line.remove(&key);
            engine.store.save_settings(&settings)?;
        }
    }
    settings.sched.enabled = false;
    engine.store.save_settings(&settings)?;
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
        let state = if hooks_installed(&d.join("settings.json")) {
            "installed"
        } else {
            "not installed"
        };
        out.push_str(&format!("  {}: hooks {state}\n", d.display()));
    }
    match window::current(&dir, Utc::now()) {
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
            let exe = std::env::current_exe().context("cannot find the agent-gc binary")?;
            let n = sched_on(engine, &exe, yes)?;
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
