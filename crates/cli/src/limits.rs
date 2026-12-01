//! `agent-gc limits on|off|status`: installs Agent GC's status line into
//! Claude Code, so plan limits can be recorded for `agent-gc top`.

use std::path::Path;

use agent_gc_core::chrono::{DateTime, Utc};
use agent_gc_core::config_edit::edit_json;
use agent_gc_core::engine::Engine;
use agent_gc_core::model::AgentKind;
use agent_gc_core::top::limits::{read_snapshot, snapshot_path};
use anyhow::Context as _;
use serde_json::{json, Value};

/// POSIX single-quote escaping; plain strings stay readable.
fn shell_quote(s: &str) -> String {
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
fn tokenize(cmd: &str) -> Option<Vec<String>> {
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
/// (whatever path the binary had)? Those are never wrapped.
fn is_ours(command: &str) -> bool {
    let Some(t) = tokenize(command) else {
        return false;
    };
    t.len() == 4
        && Path::new(&t[0])
            .file_name()
            .is_some_and(|n| n == "agent-gc")
        && t[1] == "statusline"
        && t[2] == "--install"
}

fn command_for(exe: &Path, install_id: &str) -> String {
    format!(
        "{} statusline --install {}",
        shell_quote(&exe.display().to_string()),
        shell_quote(install_id)
    )
}

fn value_is_ours(v: &Value) -> bool {
    v.get("command")
        .and_then(Value::as_str)
        .is_some_and(is_ours)
}

fn status_line_is_ours(v: &Value) -> bool {
    v.get("statusLine").is_some_and(value_is_ours)
}

fn read_settings(path: &Path) -> anyhow::Result<Value> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("{} is not valid JSON", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}

/// Install (or remove) our status line in every Claude installation.
/// Returns how many installations were changed.
///
/// Ordering: ours or not is decided from the value `edit_json` hands the
/// closure (what is really on disk at write time). The user's previous line
/// is saved only after settings.json was written; if that save fails,
/// settings.json is put back as the closure saw it. So the previous line is
/// always in settings.json or in the saved entry, except for a crash in the
/// instant between the two writes.
pub fn set_limits(engine: &Engine, exe: &Path, on: bool) -> anyhow::Result<usize> {
    let mut changed = 0;
    for (_, inst) in engine.installs() {
        if inst.agent != AgentKind::Claude {
            continue;
        }
        let path = inst.config_dir.join("settings.json");
        if !on && !path.exists() {
            continue;
        }
        let command = command_for(exe, &inst.id);
        let mut saved_settings = engine.store.settings_strict()?;
        let saved = saved_settings.wrapped_status_line.get(&inst.id).cloned();
        let before = std::fs::read(&path).ok();

        // (statusLine as the closure saw it, was it ours)
        let seen: std::cell::RefCell<Option<(Option<Value>, bool)>> = Default::default();
        edit_json(&path, &engine.store.backups_dir(), |v| {
            let root = v
                .as_object_mut()
                .context("settings.json is not an object")?;
            let cur = root.get("statusLine").cloned();
            let ours = cur.as_ref().is_some_and(value_is_ours);
            *seen.borrow_mut() = Some((cur.clone(), ours));
            if on {
                if ours
                    && cur.as_ref().and_then(|c| c["command"].as_str()) == Some(command.as_str())
                {
                    return Ok(());
                }
                // A moved binary replaces our own entry; the saved original stays.
                root.insert(
                    "statusLine".into(),
                    json!({"type": "command", "command": command, "refreshInterval": 30}),
                );
            } else if ours {
                match &saved {
                    Some(prev) => root.insert("statusLine".into(), prev.clone()),
                    None => root.remove("statusLine"),
                };
            }
            Ok(())
        })?;
        let (cur, ours) = seen.into_inner().unwrap_or((None, false));

        let wanted = if on && !ours {
            // Whatever the user has now (or nothing) is the line to give back.
            cur.clone()
        } else if !on {
            // Restored, or replaced/removed by the user: nothing to keep.
            None
        } else {
            saved.clone()
        };
        if wanted != saved {
            match &wanted {
                Some(w) => {
                    saved_settings
                        .wrapped_status_line
                        .insert(inst.id.clone(), w.clone());
                }
                None => {
                    saved_settings.wrapped_status_line.remove(&inst.id);
                }
            }
            if let Err(e) = engine.store.save_settings(&saved_settings) {
                // Put settings.json back as the closure saw it.
                let _ = edit_json(&path, &engine.store.backups_dir(), |v| {
                    if let Some(root) = v.as_object_mut() {
                        match &cur {
                            Some(c) => root.insert("statusLine".into(), c.clone()),
                            None => root.remove("statusLine"),
                        };
                    }
                    Ok(())
                });
                return Err(e);
            }
        }
        if std::fs::read(&path).ok() != before {
            changed += 1;
        }
    }
    Ok(changed)
}

fn age(secs: i64) -> String {
    match secs.max(0) {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

/// One line per Claude installation.
pub fn status(engine: &Engine, now: DateTime<Utc>) -> Vec<String> {
    let wrapped = engine.store.settings().wrapped_status_line;
    let mut out = Vec::new();
    for (_, inst) in engine.installs() {
        if inst.agent != AgentKind::Claude {
            continue;
        }
        let on = read_settings(&inst.config_dir.join("settings.json"))
            .map(|v| status_line_is_ours(&v))
            .unwrap_or(false);
        if !on {
            out.push(format!("{}: off", inst.label));
            continue;
        }
        let mut line = format!("{}: on", inst.label);
        if wrapped.contains_key(&inst.id) {
            line.push_str(", wraps your status line");
        }
        let marker = crate::statusline::timeout_marker(engine.store.root(), &inst.id);
        if let Some(at) = std::fs::read_to_string(marker)
            .ok()
            .and_then(|t| t.trim().parse::<DateTime<Utc>>().ok())
        {
            line.push_str(&format!(
                ", your status line timed out {} ago",
                age((now - at).num_seconds())
            ));
        }
        match read_snapshot(&snapshot_path(engine.store.root(), &inst.id)) {
            Some(s) => line.push_str(&format!(
                ", snapshot {} old",
                age((now - s.at).num_seconds())
            )),
            None => line.push_str(", no snapshot yet"),
        }
        out.push(line);
    }
    out
}

/// `agent-gc limits on|off|status`.
pub fn limits(engine: &Engine, cmd: Option<&str>) -> anyhow::Result<()> {
    match cmd {
        Some("on") | Some("off") => {
            let on = cmd == Some("on");
            let exe = std::env::current_exe().context("cannot find the agent-gc binary")?;
            if on && exe.components().any(|c| c.as_os_str() == "_npx") {
                anyhow::bail!(
                    "agent-gc is running through npx, which would leave the status line pointing at a temporary copy; install it first (for example with cargo install or a release binary) and run `agent-gc limits on` from there"
                );
            }
            let n = set_limits(engine, &exe, on)?;
            if on {
                println!("limits status line is on in {n} Claude Code installation(s); an existing status line is kept and still shown");
            } else {
                println!("limits status line is off ({n} installation(s) changed)");
            }
        }
        Some("status") => {
            for line in status(engine, Utc::now()) {
                println!("{line}");
            }
        }
        _ => anyhow::bail!("usage: agent-gc limits on|off|status"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_gc_core::chrono::Duration;
    use agent_gc_core::top::limits::{write_snapshot, Snapshot};
    use std::fs;

    const ID: &str = "claude:~/.claude";
    const EXE: &str = "/opt/bin/agent-gc";

    fn setup(settings: Option<&str>) -> (tempfile::TempDir, Engine, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join(".claude")).unwrap();
        let path = d.path().join(".claude/settings.json");
        if let Some(s) = settings {
            fs::write(&path, s).unwrap();
        }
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

    const USER: &str =
        r#"{"statusLine":{"type":"command","command":"~/bin/line.sh","padding":1},"x":1}"#;

    #[test]
    fn on_then_off_restores_absent_key() {
        let (_d, e, path) = setup(Some(r#"{"x":1}"#));
        let exe = Path::new(EXE);
        assert_eq!(set_limits(&e, exe, true).unwrap(), 1);
        let on = json_of(&path);
        assert_eq!(
            on["statusLine"],
            json!({"type":"command","command":format!("{EXE} statusline --install {ID}"),"refreshInterval":30})
        );
        assert!(e.store.settings().wrapped_status_line.is_empty());
        set_limits(&e, exe, false).unwrap();
        assert_eq!(json_of(&path), json!({"x":1}));
    }

    #[test]
    fn on_then_off_restores_user_status_line_exactly() {
        let (_d, e, path) = setup(Some(USER));
        let exe = Path::new(EXE);
        set_limits(&e, exe, true).unwrap();
        assert_eq!(
            e.store.settings().wrapped_status_line[ID],
            json!({"type":"command","command":"~/bin/line.sh","padding":1})
        );
        set_limits(&e, exe, false).unwrap();
        assert_eq!(json_of(&path), serde_json::from_str::<Value>(USER).unwrap());
        assert!(e.store.settings().wrapped_status_line.is_empty());
    }

    #[test]
    fn on_twice_is_idempotent() {
        let (_d, e, path) = setup(Some(USER));
        let exe = Path::new(EXE);
        set_limits(&e, exe, true).unwrap();
        let once = fs::read_to_string(&path).unwrap();
        assert_eq!(set_limits(&e, exe, true).unwrap(), 0);
        assert_eq!(fs::read_to_string(&path).unwrap(), once);
        // The saved original is not overwritten by our own entry.
        assert_eq!(
            e.store.settings().wrapped_status_line[ID]["command"],
            "~/bin/line.sh"
        );
        set_limits(&e, exe, false).unwrap();
        assert_eq!(set_limits(&e, exe, false).unwrap(), 0);
        assert_eq!(json_of(&path), serde_json::from_str::<Value>(USER).unwrap());
    }

    #[test]
    fn path_with_spaces_is_quoted_and_recognised() {
        let (_d, e, path) = setup(Some(r#"{}"#));
        let exe = Path::new("/Applications/My Tools/agent-gc");
        set_limits(&e, exe, true).unwrap();
        let cmd = json_of(&path)["statusLine"]["command"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            cmd,
            format!("'/Applications/My Tools/agent-gc' statusline --install {ID}")
        );
        assert!(is_ours(&cmd));
        assert!(!is_ours("~/bin/line.sh"));
    }

    #[test]
    fn install_id_with_spaces_round_trips() {
        let id = "claude:~/Library/Application Support/claude";
        let cmd = command_for(Path::new("/opt/bin/agent-gc"), id);
        assert!(is_ours(&cmd));
        assert_eq!(
            tokenize(&cmd).unwrap(),
            ["/opt/bin/agent-gc", "statusline", "--install", id]
        );
        let out = std::process::Command::new("sh")
            .args([
                "-c",
                &format!("printf '%s\\n' {}", cmd.replace("/opt/bin/agent-gc", "x")),
            ])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("x\nstatusline\n--install\n{id}\n")
        );
    }

    #[test]
    fn exe_with_quote_is_escaped() {
        let cmd = command_for(Path::new("/o'brien dir/agent-gc"), ID);
        assert!(cmd.starts_with("'/o'\\''brien dir/agent-gc' statusline"));
        assert!(is_ours(&cmd));
        assert_eq!(tokenize(&cmd).unwrap()[0], "/o'brien dir/agent-gc");
    }

    #[test]
    fn any_agent_gc_status_line_is_ours_and_never_wrapped() {
        let other = r#"{"statusLine":{"type":"command","command":"/x/agent-gc statusline --install claude:~/.other"}}"#;
        let (_d, e, path) = setup(Some(other));
        set_limits(&e, Path::new(EXE), true).unwrap();
        assert!(e.store.settings().wrapped_status_line.is_empty());
        assert!(json_of(&path)["statusLine"]["command"]
            .as_str()
            .unwrap()
            .contains(ID));
    }

    #[test]
    fn deleted_user_line_is_not_resurrected() {
        let (_d, e, path) = setup(Some(USER));
        let exe = Path::new(EXE);
        set_limits(&e, exe, true).unwrap();
        fs::write(&path, r#"{"x":1}"#).unwrap();
        set_limits(&e, exe, false).unwrap();
        assert!(e.store.settings().wrapped_status_line.is_empty());
        set_limits(&e, exe, true).unwrap();
        set_limits(&e, exe, false).unwrap();
        assert_eq!(json_of(&path), json!({"x":1}));
        assert!(e.store.settings().wrapped_status_line.is_empty());
    }

    #[test]
    fn user_replacement_while_on_is_kept_on_off() {
        let (_d, e, path) = setup(Some(USER));
        let exe = Path::new(EXE);
        set_limits(&e, exe, true).unwrap();
        fs::write(
            &path,
            r#"{"statusLine":{"type":"command","command":"new.sh"}}"#,
        )
        .unwrap();
        set_limits(&e, exe, false).unwrap();
        assert_eq!(json_of(&path)["statusLine"]["command"], "new.sh");
        assert!(e.store.settings().wrapped_status_line.is_empty());
    }

    #[test]
    fn status_reports_wrapped_and_age() {
        let (_d, e, _path) = setup(Some(USER));
        let now = Utc::now();
        assert_eq!(status(&e, now), vec!["~/.claude: off"]);
        set_limits(&e, Path::new(EXE), true).unwrap();
        assert_eq!(
            status(&e, now),
            vec!["~/.claude: on, wraps your status line, no snapshot yet"]
        );
        let snap = Snapshot {
            at: now - Duration::minutes(2),
            five_hour: None,
            seven_day: None,
        };
        write_snapshot(&snapshot_path(e.store.root(), ID), &snap, now).unwrap();
        assert_eq!(
            status(&e, now),
            vec!["~/.claude: on, wraps your status line, snapshot 2m old"]
        );
    }

    #[test]
    fn status_reports_wrapped_timeout_until_next_success() {
        let (_d, e, _path) = setup(Some(USER));
        let now = Utc::now();
        set_limits(&e, Path::new(EXE), true).unwrap();
        let data = e.store.root();
        let input = br#"{"session_id":"s"}"#;
        let t = |_: &str, _: &[u8]| crate::statusline::Wrapped::TimedOut;
        crate::statusline::line_for(input, ID, Some(data), now - Duration::minutes(3), &t);
        assert_eq!(
            status(&e, now),
            vec!["~/.claude: on, wraps your status line, your status line timed out 3m ago, no snapshot yet"]
        );
        let ok = |_: &str, _: &[u8]| crate::statusline::Wrapped::Line("x".into());
        crate::statusline::line_for(input, ID, Some(data), now, &ok);
        assert_eq!(
            status(&e, now),
            vec!["~/.claude: on, wraps your status line, no snapshot yet"]
        );
    }

    #[test]
    fn status_without_wrapping() {
        let (_d, e, _path) = setup(Some("{}"));
        set_limits(&e, Path::new(EXE), true).unwrap();
        assert_eq!(
            status(&e, Utc::now()),
            vec!["~/.claude: on, no snapshot yet"]
        );
    }

    #[test]
    fn backup_made_before_edit() {
        let (_d, e, _path) = setup(Some(USER));
        set_limits(&e, Path::new(EXE), true).unwrap();
        let backups: Vec<_> = fs::read_dir(e.store.backups_dir())
            .unwrap()
            .map(|f| fs::read_to_string(f.unwrap().path()).unwrap())
            .collect();
        assert_eq!(backups, vec![USER.to_string()]);
    }

    #[test]
    fn failed_edit_rolls_back_saved_entry() {
        let (_d, e, path) = setup(Some(USER));
        // A regular file where the backups directory should be makes the edit fail.
        let b = e.store.backups_dir();
        let _ = fs::remove_dir_all(&b);
        fs::write(&b, "x").unwrap();
        assert!(set_limits(&e, Path::new(EXE), true).is_err());
        assert!(e.store.settings().wrapped_status_line.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), USER);
    }
}
