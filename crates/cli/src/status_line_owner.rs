//! The one Claude Code `statusLine` Agent GC installs, shared by its users
//! (`limits`, `sched`).
//!
//! The line is `<exe> statusline --install <install-id> [--data-dir <dir>]`.
//! The user's own line is saved once per install in
//! `Settings.wrapped_status_line` and put back only when the last user lets
//! go. `sched`'s former line (`<exe> sched --statusline --install <dir>`,
//! with the user's line in `Settings.sched.prev_status_line`) is recognised
//! as ours and migrated.

use std::path::{Path, PathBuf};

use agent_gc_core::claude::hooks_install::is_agent_gc_command;
use agent_gc_core::config_edit::edit_json;
use agent_gc_core::engine::Engine;
use agent_gc_core::model::AgentKind;
use anyhow::Context as _;
use serde_json::{json, Value};

pub const LIMITS: &str = "limits";
pub const SCHED: &str = "sched";

/// POSIX single-quote escaping; plain strings stay readable.
pub fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | ':' | '~' | '+' | '-')
        });
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Split a command line the way a POSIX shell would (quotes and backslashes
/// only; no expansion). None when a quote is left open.
pub fn tokenize(cmd: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => cur.push(c),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            c @ ('"' | '\\' | '$' | '`') => cur.push(c),
                            c => {
                                cur.push('\\');
                                cur.push(c);
                            }
                        },
                        c => cur.push(c),
                    }
                }
            }
            '\\' => {
                started = true;
                cur.push(chars.next()?);
            }
            c => {
                started = true;
                cur.push(c);
            }
        }
    }
    if started {
        out.push(cur);
    }
    Some(out)
}

/// Is this status line command an agent-gc status line, for any install
/// (whatever path the binary had)? Those are never wrapped. Only a command
/// exactly as `command_for` writes it counts: anything appended to it
/// (`; x`) makes it the user's.
pub fn is_ours(command: &str) -> bool {
    let Some(t) = tokenize(command) else {
        return false;
    };
    let data_dir = match t.len() {
        4 => None,
        6 if t[4] == "--data-dir" => Some(Path::new(&t[5])),
        _ => return false,
    };
    Path::new(&t[0])
        .file_name()
        .is_some_and(|n| n == "agent-gc")
        && t[1] == "statusline"
        && t[2] == "--install"
        && command == command_for(Path::new(&t[0]), &t[3], data_dir)
}

/// `sched`'s former status line, `<exe> sched --statusline --install '<dir>'`.
pub fn is_legacy_sched(command: &str) -> bool {
    command
        .split_once(" sched --statusline --install ")
        .is_some_and(|(exe, _)| is_agent_gc_command(&format!("{exe} x"), "x"))
}

/// Words of a shell command, split into simple commands at `;`, `|`, `&`,
/// parentheses, backquotes and newlines. Quotes are removed (no expansion).
fn simple_commands(cmd: &str) -> Vec<Vec<String>> {
    let mut out = vec![Vec::new()];
    let mut cur = String::new();
    let mut started = false;
    let mut chars = cmd.chars();
    let flush = |out: &mut Vec<Vec<String>>, cur: &mut String, started: &mut bool| {
        if *started {
            if let Some(last) = out.last_mut() {
                last.push(std::mem::take(cur));
            }
            *started = false;
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                started = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    cur.push(c);
                }
            }
            '"' => {
                started = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => cur.extend(chars.next()),
                        c => cur.push(c),
                    }
                }
            }
            '\\' => {
                started = true;
                cur.extend(chars.next());
            }
            ';' | '|' | '&' | '(' | ')' | '`' | '\n' => {
                flush(&mut out, &mut cur, &mut started);
                out.push(Vec::new());
            }
            c if c.is_whitespace() => flush(&mut out, &mut cur, &mut started),
            c => {
                started = true;
                cur.push(c);
            }
        }
    }
    flush(&mut out, &mut cur, &mut started);
    out
}

/// Index of the program a simple command runs: past `NAME=VALUE`
/// assignments, `exec`, `command`, `nohup`, and `env` (by file name) with its
/// options (`-i`, `-u NAME`, `-C DIR`, `-S STRING`, `--`, `NAME=VALUE`).
fn command_word(words: &[String]) -> Option<usize> {
    let base = |w: &str| {
        Path::new(w)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let mut i = 0;
    while i < words.len() {
        let w = words[i].as_str();
        let assignment = w.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        if assignment {
            i += 1;
            continue;
        }
        match base(w).as_str() {
            "exec" | "command" | "nohup" => i += 1,
            "env" => {
                i += 1;
                while let Some(o) = words.get(i).map(String::as_str) {
                    if o == "--" {
                        i += 1;
                        break;
                    }
                    if matches!(
                        o,
                        "-u" | "--unset" | "-C" | "--chdir" | "-S" | "--split-string"
                    ) {
                        i += 2;
                    } else if o.starts_with('-')
                        || o.split_once('=').is_some_and(|(k, _)| !k.is_empty())
                    {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            _ => return Some(i),
        }
    }
    None
}

/// Does this command run an agent-gc status line (`statusline` or
/// `sched --statusline`) anywhere in it: piped, chained, or inside a quoted
/// `sh -c` script? Such a line must never be run by our status line.
pub fn wraps_our_status_line(command: &str) -> bool {
    fn check(cmd: &str, depth: u8) -> bool {
        if depth > 4 {
            return false;
        }
        simple_commands(cmd).iter().any(|words| {
            if words
                .iter()
                .any(|w| w.contains(char::is_whitespace) && check(w, depth + 1))
            {
                return true;
            }
            let Some(at) = command_word(words) else {
                return false;
            };
            let exe = &words[at];
            if Path::new(exe).file_name().is_none_or(|n| n != "agent-gc") {
                return false;
            }
            let rest: Vec<&String> = words[at + 1..].iter().collect();
            match rest.first().map(|w| w.as_str()) {
                Some("statusline") => true,
                Some("sched") => rest.iter().any(|w| *w == "--statusline"),
                _ => false,
            }
        })
    }
    check(command, 0)
}

/// `--data-dir` is added only when agent-gc runs with `AGENT_GC_DATA_DIR`,
/// so the status line writes where this agent-gc reads.
pub fn command_for(exe: &Path, install_id: &str, data_dir: Option<&Path>) -> String {
    let mut c = format!(
        "{} statusline --install {}",
        shell_quote(&exe.display().to_string()),
        shell_quote(install_id)
    );
    if let Some(d) = data_dir {
        c.push_str(" --data-dir ");
        c.push_str(&shell_quote(&d.display().to_string()));
    }
    c
}

/// A `statusLine` value of ours: the unified line or sched's former one.
pub fn value_is_ours(v: &Value) -> bool {
    v.get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| is_ours(c) || is_legacy_sched(c))
}

/// The status line binary: refuses a temporary npx copy.
/// This binary's path as other programs should call it. Run through the
/// `agc` link (macOS reports the link's own path), it is the `agent-gc`
/// beside the link, so settings and services never point at the short name.
pub fn self_exe() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot find the agent-gc binary")?;
    Ok(long_name(exe))
}

fn long_name(exe: PathBuf) -> PathBuf {
    if exe.file_name().is_some_and(|n| n == "agc") {
        let beside = exe.with_file_name("agent-gc");
        if beside.is_file() {
            return beside;
        }
    }
    exe
}

pub fn installable_exe() -> anyhow::Result<PathBuf> {
    let exe = self_exe()?;
    if exe.components().any(|c| c.as_os_str() == "_npx") {
        anyhow::bail!(
            "agent-gc is running through npx, which would leave Claude Code settings pointing at a temporary copy; install it first (for example with cargo install or a release binary) and run this command from there"
        );
    }
    Ok(exe)
}

/// A data folder chosen by environment, passed on explicitly: Claude Code
/// does not run the status line with this environment.
pub fn data_dir_arg(engine: &Engine) -> anyhow::Result<Option<PathBuf>> {
    match engine.env.get("AGENT_GC_DATA_DIR") {
        Some(d) if !d.is_empty() => Ok(Some(
            std::path::absolute(engine.store.root()).context("cannot resolve AGENT_GC_DATA_DIR")?,
        )),
        _ => Ok(None),
    }
}

/// Who uses the line: the recorded users, plus `sched` while it is enabled
/// (settings written before users were recorded).
pub fn users(s: &agent_gc_core::store::Settings) -> Vec<String> {
    let mut u = s.status_line_users.clone();
    if s.sched.enabled {
        u.insert(SCHED.to_string());
    }
    u.into_iter().collect()
}

/// Brings settings written by older versions in line:
/// - an enabled `sched` is a user of the line;
/// - `sched.prev_status_line[<config dir>]` moves to
///   `wrapped_status_line[<install id>]` unless that already holds a line
///   of the user's; a saved line that is itself ours is never kept.
fn migrate(engine: &Engine) -> anyhow::Result<()> {
    let installs = engine.installs();
    engine.store.update_settings(|s| {
        if s.sched.enabled {
            s.status_line_users.insert(SCHED.to_string());
        }
        for (_, inst) in &installs {
            if inst.agent != AgentKind::Claude {
                continue;
            }
            let key = inst.config_dir.display().to_string();
            let prev = s.sched.prev_status_line.remove(&key);
            let had_prev = prev.is_some();
            let prev = prev.filter(|p| !p.is_null() && !value_is_ours(p));
            let user_saved = s
                .wrapped_status_line
                .get(&inst.id)
                .is_some_and(|w| !value_is_ours(w));
            // With sched's former line installed, `prev` is what sched saved
            // when it put that line there: newer than any `wrapped` entry.
            let legacy_installed = std::fs::read(inst.config_dir.join("settings.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| v["statusLine"]["command"].as_str().map(is_legacy_sched))
                .unwrap_or(false);
            if !user_saved || (had_prev && legacy_installed) {
                match prev {
                    Some(p) => s.wrapped_status_line.insert(inst.id.clone(), p),
                    None => s.wrapped_status_line.remove(&inst.id),
                };
            }
        }
        Ok(())
    })
}

pub type EditFn<'a> =
    dyn Fn(&Path, &Path, &dyn Fn(&mut Value) -> anyhow::Result<()>) -> anyhow::Result<()> + 'a;

/// `user` starts using the line: it is installed in every Claude
/// installation where it is not. Returns how many settings files changed.
pub fn acquire(engine: &Engine, exe: &Path, user: &str) -> anyhow::Result<usize> {
    let dd = data_dir_arg(engine)?;
    set_with(engine, exe, user, true, dd.as_deref(), &|p, b, f| {
        edit_json(p, b, f)
    })
}

/// `user` stops using the line. Only when no user is left is the user's own
/// line put back. Returns how many settings files changed.
pub fn release(engine: &Engine, exe: &Path, user: &str) -> anyhow::Result<usize> {
    set_with(engine, exe, user, false, None, &|p, b, f| {
        edit_json(p, b, f)
    })
}

/// Ordering, per install. Whether the current line is ours is decided from
/// the value `edit` hands the closure (what is on disk at write time).
///
/// - on: the user's line is saved to agent-gc's settings inside the
///   closure, before settings.json is written (and again on a retry, from
///   that retry's value). A crash after the save leaves the user's line in
///   both places, never in neither.
/// - off (last user): settings.json gets the user's line back first; the
///   saved entry is dropped only after that write. A crash in between leaves
///   a stale entry, which the next `on` overwrites from settings.json.
/// - If writing settings.json fails, the saved entry is put back as it was;
///   if that also fails, both errors are reported. Other installs are still
///   handled; the errors are reported together at the end.
pub fn set_with(
    engine: &Engine,
    exe: &Path,
    user: &str,
    on: bool,
    data_dir: Option<&Path>,
    edit: &EditFn,
) -> anyhow::Result<usize> {
    migrate(engine)?;
    let users_left = engine.store.update_settings(|s| {
        if on {
            s.status_line_users.insert(user.to_string());
        } else {
            s.status_line_users.remove(user);
        }
        Ok(s.status_line_users.len())
    })?;
    if !on && users_left > 0 {
        return Ok(0);
    }
    let mut changed = 0;
    let mut errors = Vec::new();
    for (_, inst) in engine.installs() {
        if inst.agent != AgentKind::Claude {
            continue;
        }
        match set_one(engine, exe, &inst, on, data_dir, edit) {
            Ok(true) => changed += 1,
            Ok(false) => {}
            Err(e) => errors.push(format!("{}: {e:#}", inst.label)),
        }
    }
    if !errors.is_empty() {
        anyhow::bail!("{}", errors.join("; "));
    }
    Ok(changed)
}

fn set_one(
    engine: &Engine,
    exe: &Path,
    inst: &agent_gc_core::model::Installation,
    on: bool,
    data_dir: Option<&Path>,
    edit: &EditFn,
) -> anyhow::Result<bool> {
    use std::cell::RefCell;
    let path = inst.config_dir.join("settings.json");
    if !on && !path.exists() {
        return Ok(false);
    }
    let command = command_for(exe, &inst.id, data_dir);
    let base = engine.store.settings_strict()?;
    let saved = base.wrapped_status_line.get(&inst.id).cloned();
    let before = std::fs::read(&path).ok();
    let save_entry = |entry: &Option<Value>| -> anyhow::Result<()> {
        engine.store.update_settings(|s| {
            match entry {
                Some(w) => s.wrapped_status_line.insert(inst.id.clone(), w.clone()),
                None => s.wrapped_status_line.remove(&inst.id),
            };
            Ok(())
        })
    };

    // The saved entry as it is on disk now.
    let on_disk: RefCell<Option<Value>> = RefCell::new(saved.clone());
    let result = edit(&path, &engine.store.backups_dir(), &|v| {
        let root = v
            .as_object_mut()
            .context("settings.json is not an object")?;
        let cur = root.get("statusLine").cloned();
        let ours = cur.as_ref().is_some_and(value_is_ours);
        if on {
            // The user's line (or none) when it is not ours; ours keeps
            // the line saved earlier.
            let wanted = if ours { saved.clone() } else { cur.clone() };
            if *on_disk.borrow() != wanted {
                save_entry(&wanted)?;
                *on_disk.borrow_mut() = wanted.clone();
            }
            let mut line = json!({"type": "command", "command": command, "refreshInterval": 30});
            if let Some(p) = wanted.as_ref().and_then(|w| w.get("padding")) {
                line["padding"] = p.clone();
            }
            if cur.as_ref() != Some(&line) {
                root.insert("statusLine".into(), line);
            }
        } else if ours {
            match &saved {
                Some(prev) => root.insert("statusLine".into(), prev.clone()),
                None => root.remove("statusLine"),
            };
        }
        Ok(())
    });
    if let Err(e) = result {
        if *on_disk.borrow() != saved {
            if let Err(e2) = save_entry(&saved) {
                return Err(e.context(format!(
                    "and the saved status line of {} could not be put back: {e2:#}",
                    inst.label
                )));
            }
        }
        return Err(e);
    }
    // Off: restored, or replaced/removed by the user: nothing to keep.
    if !on && on_disk.borrow().is_some() {
        save_entry(&None)?;
    }
    Ok(std::fs::read(&path).ok() != before)
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_agc_link_is_named_by_the_agent_gc_beside_it() {
        let d = tempfile::tempdir().unwrap();
        let long = d.path().join("agent-gc");
        std::fs::write(&long, "").unwrap();
        assert_eq!(super::long_name(d.path().join("agc")), long);
        assert_eq!(super::long_name(long.clone()), long);
        let alone = tempfile::tempdir().unwrap();
        assert_eq!(
            super::long_name(alone.path().join("agc")),
            alone.path().join("agc")
        );
    }
    use crate::limits::set_limits;
    use crate::sched::{sched_off, sched_on};
    use agent_gc_core::engine::Engine;
    use serde_json::{json, Value};
    use std::fs;
    use std::path::Path;

    const ID: &str = "claude:~/.claude";
    const EXE: &str = "/opt/bin/agent-gc";
    const USER: &str =
        r#"{"statusLine":{"type":"command","command":"~/bin/line.sh","padding":1},"x":1}"#;
    const NONE: &str = r#"{"x":1}"#;

    fn setup(settings: &str) -> (tempfile::TempDir, Engine, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join(".claude")).unwrap();
        let path = d.path().join(".claude/settings.json");
        fs::write(&path, settings).unwrap();
        let e = Engine {
            home: d.path().to_path_buf(),
            env: Default::default(),
            store: agent_gc_core::store::Store::open(d.path().join("data")).unwrap(),
            agents: vec![Box::new(agent_gc_core::claude::ClaudeAgent)],
            procs: Box::new(agent_gc_core::procs::SystemProcesses),
            trasher: Box::new(agent_gc_core::cleanup::SystemTrash),
        };
        (d, e, path)
    }

    fn json_of(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    fn unified() -> String {
        format!("{EXE} statusline --install {ID}")
    }

    #[derive(Clone, Copy, Debug)]
    enum Step {
        LimitsOn,
        LimitsOff,
        SchedOn,
        SchedOff,
    }

    fn run(e: &Engine, s: Step) {
        let exe = Path::new(EXE);
        match s {
            Step::LimitsOn => set_limits(e, exe, true, None).map(drop),
            Step::LimitsOff => set_limits(e, exe, false, None).map(drop),
            Step::SchedOn => sched_on(e, exe, true).map(drop),
            Step::SchedOff => sched_off(e, exe).map(drop),
        }
        .unwrap_or_else(|err| panic!("{s:?}: {err:#}"));
    }

    fn line_cmd(path: &Path) -> Option<String> {
        json_of(path)["statusLine"]["command"]
            .as_str()
            .map(str::to_string)
    }

    #[test]
    fn sched_on_limits_off_sched_off_restores_user_line() {
        for original in [USER, NONE] {
            let (_d, e, path) = setup(original);
            run(&e, Step::SchedOn);
            assert_eq!(line_cmd(&path).as_deref(), Some(unified().as_str()));
            run(&e, Step::LimitsOff);
            // sched still uses the line.
            assert_eq!(line_cmd(&path).as_deref(), Some(unified().as_str()));
            run(&e, Step::SchedOff);
            assert_eq!(
                json_of(&path),
                serde_json::from_str::<Value>(original).unwrap()
            );
            assert!(e.store.settings().wrapped_status_line.is_empty());
            assert!(e.store.settings().status_line_users.is_empty());
        }
    }

    #[test]
    fn limits_on_sched_on_sched_off_keeps_line_for_limits() {
        for original in [USER, NONE] {
            let (_d, e, path) = setup(original);
            run(&e, Step::LimitsOn);
            run(&e, Step::SchedOn);
            run(&e, Step::SchedOff);
            assert_eq!(line_cmd(&path).as_deref(), Some(unified().as_str()));
            let users: Vec<String> = e.store.settings().status_line_users.into_iter().collect();
            assert_eq!(users, ["limits"]);
            assert!(json_of(&path)["hooks"]["PreToolUse"].is_null());
            run(&e, Step::LimitsOff);
            assert_eq!(
                json_of(&path),
                serde_json::from_str::<Value>(original).unwrap()
            );
        }
    }

    #[test]
    fn both_on_both_off_restores_exactly() {
        use Step::*;
        let orders: [&[Step]; 6] = [
            &[LimitsOn, SchedOn, LimitsOff, SchedOff],
            &[LimitsOn, SchedOn, SchedOff, LimitsOff],
            &[SchedOn, LimitsOn, LimitsOff, SchedOff],
            &[SchedOn, LimitsOn, SchedOff, LimitsOff],
            &[SchedOn, SchedOn, LimitsOn, LimitsOn, SchedOff, LimitsOff],
            &[LimitsOn, LimitsOff, SchedOn, LimitsOff, SchedOff, SchedOff],
        ];
        for original in [USER, NONE] {
            for order in orders {
                let (_d, e, path) = setup(original);
                let (mut limits, mut sched) = (false, false);
                for s in order {
                    run(&e, *s);
                    match s {
                        LimitsOn => limits = true,
                        LimitsOff => limits = false,
                        SchedOn => sched = true,
                        SchedOff => sched = false,
                    }
                    if limits || sched {
                        assert_eq!(
                            line_cmd(&path).as_deref(),
                            Some(unified().as_str()),
                            "{order:?} after {s:?}"
                        );
                        if original == USER {
                            assert_eq!(json_of(&path)["statusLine"]["padding"], 1);
                            assert_eq!(
                                e.store.settings().wrapped_status_line[ID],
                                json!({"type":"command","command":"~/bin/line.sh","padding":1})
                            );
                        }
                    }
                }
                assert_eq!(
                    json_of(&path),
                    serde_json::from_str::<Value>(original).unwrap(),
                    "{order:?}"
                );
                assert!(e.store.settings().wrapped_status_line.is_empty());
            }
        }
    }

    fn legacy_setup(
        original_line: Option<Value>,
    ) -> (tempfile::TempDir, Engine, std::path::PathBuf) {
        let (d, e, path) = setup("{}");
        let dir = d.path().join(".claude").display().to_string();
        let mut legacy = json!({"type":"command",
            "command": format!("{EXE} sched --statusline --install '{dir}'")});
        if let Some(p) = original_line.as_ref().and_then(|l| l.get("padding")) {
            legacy["padding"] = p.clone();
        }
        fs::write(&path, json!({"statusLine": legacy, "x": 1}).to_string()).unwrap();
        fs::write(
            e.store.root().join("settings.json"),
            json!({"sched": {"enabled": true,
                "prev_status_line": {dir: original_line.unwrap_or(Value::Null)}}})
            .to_string(),
        )
        .unwrap();
        (d, e, path)
    }

    #[test]
    fn legacy_sched_line_migrates_on_limits_on() {
        let user = json!({"type":"command","command":"~/bin/line.sh","padding":1});
        for last_two in [
            [Step::SchedOff, Step::LimitsOff],
            [Step::LimitsOff, Step::SchedOff],
        ] {
            for original in [Some(user.clone()), None] {
                let (_d, e, path) = legacy_setup(original.clone());
                run(&e, Step::LimitsOn);
                assert_eq!(line_cmd(&path).as_deref(), Some(unified().as_str()));
                let s = e.store.settings();
                assert!(s.sched.prev_status_line.is_empty());
                assert_eq!(s.wrapped_status_line.get(ID), original.as_ref());
                let users: Vec<String> = s.status_line_users.into_iter().collect();
                assert_eq!(users, ["limits", "sched"]);
                run(&e, last_two[0]);
                assert_eq!(line_cmd(&path).as_deref(), Some(unified().as_str()));
                run(&e, last_two[1]);
                let mut want = json!({"x": 1});
                if let Some(u) = &original {
                    want["statusLine"] = u.clone();
                }
                assert_eq!(json_of(&path), want, "{last_two:?}");
                assert!(e.store.settings().wrapped_status_line.is_empty());
            }
        }
    }

    #[test]
    fn env_options_do_not_hide_our_status_line() {
        use super::wraps_our_status_line as w;
        assert!(w(
            "env -u AGENT_GC_IN_STATUSLINE /opt/bin/agent-gc statusline --install x"
        ));
        assert!(w(
            "/usr/bin/env -i PATH=/bin HOME=/h '/a b/agent-gc' statusline --install x"
        ));
        assert!(w("env -- agent-gc sched --statusline --install /c"));
        assert!(w("env -S '/opt/bin/agent-gc statusline --install x'"));
        assert!(w(
            "env --unset=AGENT_GC_IN_STATUSLINE -C /tmp agent-gc statusline --install x"
        ));
        assert!(w(
            "x | /usr/bin/env -uAGENT_GC_IN_STATUSLINE agent-gc statusline --install x"
        ));
        assert!(!w("env -i PATH=/bin ~/bin/line.sh"));
        assert!(!w("/usr/bin/env node ~/line.js agent-gc statusline"));
    }

    #[test]
    fn migration_prefers_prev_when_legacy_line_installed() {
        // The legacy line is installed, so sched saved `prev` when it put
        // it there; an older `wrapped` entry is stale.
        let user = json!({"type":"command","command":"~/bin/line.sh"});
        let (_d, e, path) = legacy_setup(Some(user.clone()));
        let mut s = e.store.settings();
        s.wrapped_status_line
            .insert(ID.into(), json!({"type":"command","command":"old.sh"}));
        e.store.save_settings(&s).unwrap();
        run(&e, Step::LimitsOn);
        assert_eq!(e.store.settings().wrapped_status_line[ID], user);
        run(&e, Step::LimitsOff);
        run(&e, Step::SchedOff);
        assert_eq!(json_of(&path), json!({"statusLine": user, "x": 1}));
    }

    #[test]
    fn legacy_sched_line_restored_by_sched_off_alone() {
        let user = json!({"type":"command","command":"~/bin/line.sh","padding":1});
        let (_d, e, path) = legacy_setup(Some(user.clone()));
        run(&e, Step::SchedOff);
        assert_eq!(json_of(&path), json!({"statusLine": user, "x": 1}));
        let s = e.store.settings();
        assert!(s.sched.prev_status_line.is_empty());
        assert!(s.wrapped_status_line.is_empty());
    }

    #[test]
    fn legacy_line_saved_by_old_limits_is_not_restored() {
        // Old `sched on`, then old `limits on`: limits saved sched's legacy
        // line as "the user's"; the real user line sits in prev_status_line.
        let user = json!({"type":"command","command":"~/bin/line.sh"});
        let (_d, e, path) = legacy_setup(Some(user.clone()));
        let legacy = json_of(&path)["statusLine"].clone();
        let mut s = e.store.settings();
        s.wrapped_status_line.insert(ID.into(), legacy);
        e.store.save_settings(&s).unwrap();
        fs::write(
            &path,
            json!({"statusLine": {"type":"command","command": unified(),"refreshInterval":30}, "x": 1})
                .to_string(),
        )
        .unwrap();
        run(&e, Step::LimitsOff);
        run(&e, Step::SchedOff);
        assert_eq!(json_of(&path), json!({"statusLine": user, "x": 1}));
    }
}
