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
/// (whatever path the binary had)? Those are never wrapped. Only a command
/// exactly as `limits on` writes it counts: anything appended to it (`; x`)
/// makes it the user's.
fn is_ours(command: &str) -> bool {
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

/// `--data-dir` is added only when agent-gc runs with `AGENT_GC_DATA_DIR`,
/// so the status line writes where this agent-gc reads.
fn command_for(exe: &Path, install_id: &str, data_dir: Option<&Path>) -> String {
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

type EditFn<'a> =
    dyn Fn(&Path, &Path, &dyn Fn(&mut Value) -> anyhow::Result<()>) -> anyhow::Result<()> + 'a;

/// Install (or remove) our status line in every Claude installation.
/// Returns how many installations were changed.
pub fn set_limits(
    engine: &Engine,
    exe: &Path,
    on: bool,
    data_dir: Option<&Path>,
) -> anyhow::Result<usize> {
    set_limits_with(engine, exe, on, data_dir, &|p, b, f| edit_json(p, b, f))
}

/// Ordering, per install. Whether the current line is ours is decided from
/// the value `edit_json` hands the closure (what is on disk at write time).
///
/// - `on`: the user's line is saved to agent-gc's settings inside the
///   closure, before settings.json is written (and again on a retry, from
///   that retry's value). A crash after the save leaves the user's line in
///   both places, never in neither.
/// - `off`: settings.json gets the user's line back first; the saved entry
///   is dropped only after that write. A crash in between leaves a stale
///   entry, which the next `on` overwrites from settings.json.
/// - If writing settings.json fails, the saved entry is put back as it was;
///   if that also fails, both errors are reported.
fn set_limits_with(
    engine: &Engine,
    exe: &Path,
    on: bool,
    data_dir: Option<&Path>,
    edit: &EditFn,
) -> anyhow::Result<usize> {
    use std::cell::RefCell;
    let mut changed = 0;
    for (_, inst) in engine.installs() {
        if inst.agent != AgentKind::Claude {
            continue;
        }
        let path = inst.config_dir.join("settings.json");
        if !on && !path.exists() {
            continue;
        }
        let command = command_for(exe, &inst.id, data_dir);
        let base = engine.store.settings_strict()?;
        let saved = base.wrapped_status_line.get(&inst.id).cloned();
        let before = std::fs::read(&path).ok();
        let save_entry = |entry: &Option<Value>| -> anyhow::Result<()> {
            let mut s = engine.store.settings_strict()?;
            match entry {
                Some(w) => s.wrapped_status_line.insert(inst.id.clone(), w.clone()),
                None => s.wrapped_status_line.remove(&inst.id),
            };
            engine.store.save_settings(&s)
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
                let mut line =
                    json!({"type": "command", "command": command, "refreshInterval": 30});
                if let Some(p) = wanted.as_ref().and_then(|w| w.get("padding")) {
                    line["padding"] = p.clone();
                }
                if cur.as_ref() != Some(&line) {
                    root.insert("statusLine".into(), line);
                }
            } else {
                if ours {
                    match &saved {
                        Some(prev) => root.insert("statusLine".into(), prev.clone()),
                        None => root.remove("statusLine"),
                    };
                }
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

/// The line `limits on` prints. The status line clause only when some install
/// had a status line of its own that is now wrapped.
fn on_message(engine: &Engine, n: usize) -> String {
    let wrapped = engine.store.settings().wrapped_status_line;
    let any = engine
        .installs()
        .iter()
        .any(|(_, inst)| inst.agent == AgentKind::Claude && wrapped.contains_key(&inst.id));
    let mut msg = format!("limits status line is on in {n} Claude Code installation(s)");
    if any {
        msg.push_str("; an existing status line is kept and still shown");
    }
    msg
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
            // A data folder chosen by environment is passed on explicitly:
            // Claude Code does not run the status line with this environment.
            let data_dir = match engine.env.get("AGENT_GC_DATA_DIR") {
                Some(d) if !d.is_empty() => Some(
                    std::path::absolute(engine.store.root())
                        .context("cannot resolve AGENT_GC_DATA_DIR")?,
                ),
                _ => None,
            };
            let n = set_limits(engine, &exe, on, data_dir.as_deref())?;
            if on {
                println!("{}", on_message(engine, n));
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
    use agent_gc_core::top::limits::Snapshot;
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
        assert_eq!(set_limits(&e, exe, true, None).unwrap(), 1);
        let on = json_of(&path);
        assert_eq!(
            on["statusLine"],
            json!({"type":"command","command":format!("{EXE} statusline --install {ID}"),"refreshInterval":30})
        );
        assert!(e.store.settings().wrapped_status_line.is_empty());
        set_limits(&e, exe, false, None).unwrap();
        assert_eq!(json_of(&path), json!({"x":1}));
    }

    #[test]
    fn on_then_off_restores_user_status_line_exactly() {
        let (_d, e, path) = setup(Some(USER));
        let exe = Path::new(EXE);
        set_limits(&e, exe, true, None).unwrap();
        assert_eq!(
            e.store.settings().wrapped_status_line[ID],
            json!({"type":"command","command":"~/bin/line.sh","padding":1})
        );
        set_limits(&e, exe, false, None).unwrap();
        assert_eq!(json_of(&path), serde_json::from_str::<Value>(USER).unwrap());
        assert!(e.store.settings().wrapped_status_line.is_empty());
    }

    #[test]
    fn on_message_mentions_status_line_only_when_wrapped() {
        let (_d, e, _path) = setup(Some(r#"{"x":1}"#));
        let n = set_limits(&e, Path::new(EXE), true, None).unwrap();
        let msg = on_message(&e, n);
        assert_eq!(
            msg,
            "limits status line is on in 1 Claude Code installation(s)"
        );
        let (_d, e, _path) = setup(Some(USER));
        let n = set_limits(&e, Path::new(EXE), true, None).unwrap();
        assert!(on_message(&e, n).ends_with("an existing status line is kept and still shown"));
    }

    #[test]
    fn on_twice_is_idempotent() {
        let (_d, e, path) = setup(Some(USER));
        let exe = Path::new(EXE);
        set_limits(&e, exe, true, None).unwrap();
        let once = fs::read_to_string(&path).unwrap();
        assert_eq!(set_limits(&e, exe, true, None).unwrap(), 0);
        assert_eq!(fs::read_to_string(&path).unwrap(), once);
        // The saved original is not overwritten by our own entry.
        assert_eq!(
            e.store.settings().wrapped_status_line[ID]["command"],
            "~/bin/line.sh"
        );
        set_limits(&e, exe, false, None).unwrap();
        assert_eq!(set_limits(&e, exe, false, None).unwrap(), 0);
        assert_eq!(json_of(&path), serde_json::from_str::<Value>(USER).unwrap());
    }

    #[test]
    fn path_with_spaces_is_quoted_and_recognised() {
        let (_d, e, path) = setup(Some(r#"{}"#));
        let exe = Path::new("/Applications/My Tools/agent-gc");
        set_limits(&e, exe, true, None).unwrap();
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
        let cmd = command_for(Path::new("/opt/bin/agent-gc"), id, None);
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
        let cmd = command_for(Path::new("/o'brien dir/agent-gc"), ID, None);
        assert!(cmd.starts_with("'/o'\\''brien dir/agent-gc' statusline"));
        assert!(is_ours(&cmd));
        assert_eq!(tokenize(&cmd).unwrap()[0], "/o'brien dir/agent-gc");
    }

    #[test]
    fn any_agent_gc_status_line_is_ours_and_never_wrapped() {
        let other = r#"{"statusLine":{"type":"command","command":"/x/agent-gc statusline --install claude:~/.other"}}"#;
        let (_d, e, path) = setup(Some(other));
        set_limits(&e, Path::new(EXE), true, None).unwrap();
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
        set_limits(&e, exe, true, None).unwrap();
        fs::write(&path, r#"{"x":1}"#).unwrap();
        set_limits(&e, exe, false, None).unwrap();
        assert!(e.store.settings().wrapped_status_line.is_empty());
        set_limits(&e, exe, true, None).unwrap();
        set_limits(&e, exe, false, None).unwrap();
        assert_eq!(json_of(&path), json!({"x":1}));
        assert!(e.store.settings().wrapped_status_line.is_empty());
    }

    #[test]
    fn user_replacement_while_on_is_kept_on_off() {
        let (_d, e, path) = setup(Some(USER));
        let exe = Path::new(EXE);
        set_limits(&e, exe, true, None).unwrap();
        fs::write(
            &path,
            r#"{"statusLine":{"type":"command","command":"new.sh"}}"#,
        )
        .unwrap();
        set_limits(&e, exe, false, None).unwrap();
        assert_eq!(json_of(&path)["statusLine"]["command"], "new.sh");
        assert!(e.store.settings().wrapped_status_line.is_empty());
    }

    #[test]
    fn status_reports_wrapped_and_age() {
        let (_d, e, _path) = setup(Some(USER));
        let now = Utc::now();
        assert_eq!(status(&e, now), vec!["~/.claude: off"]);
        set_limits(&e, Path::new(EXE), true, None).unwrap();
        assert_eq!(
            status(&e, now),
            vec!["~/.claude: on, wraps your status line, no snapshot yet"]
        );
        let snap = Snapshot {
            at: now - Duration::minutes(2),
            five_hour: None,
            seven_day: None,
        };
        // Written raw: `write_snapshot` stamps `at` with the current time.
        let sp = snapshot_path(e.store.root(), ID);
        std::fs::create_dir_all(sp.parent().unwrap()).unwrap();
        std::fs::write(&sp, serde_json::to_vec(&snap).unwrap()).unwrap();
        assert_eq!(
            status(&e, now),
            vec!["~/.claude: on, wraps your status line, snapshot 2m old"]
        );
    }

    #[test]
    fn status_reports_wrapped_timeout_until_next_success() {
        let (_d, e, _path) = setup(Some(USER));
        let now = Utc::now();
        set_limits(&e, Path::new(EXE), true, None).unwrap();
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
        set_limits(&e, Path::new(EXE), true, None).unwrap();
        assert_eq!(
            status(&e, Utc::now()),
            vec!["~/.claude: on, no snapshot yet"]
        );
    }

    #[test]
    fn backup_made_before_edit() {
        let (_d, e, _path) = setup(Some(USER));
        set_limits(&e, Path::new(EXE), true, None).unwrap();
        let backups: Vec<_> = fs::read_dir(e.store.backups_dir())
            .unwrap()
            .map(|f| fs::read_to_string(f.unwrap().path()).unwrap())
            .collect();
        assert_eq!(backups, vec![USER.to_string()]);
    }

    #[test]
    fn appended_command_is_not_ours() {
        let mine = format!("{EXE} statusline --install x");
        assert!(is_ours(&mine));
        assert!(!is_ours(&format!("{mine};~/bin/mine.sh")));
        assert!(!is_ours(&format!("{mine} && ~/bin/mine.sh")));
        assert!(!is_ours(&format!("{mine} --data-dir")));
        assert!(!is_ours(&format!("{mine} --other /d")));
        assert!(is_ours(&format!("{mine} --data-dir /tmp/d")));
        assert!(!is_ours(&format!("{mine} --data-dir /tmp/d;x")));
    }

    #[test]
    fn user_line_with_extra_command_is_wrapped_not_dropped() {
        let line = format!("{EXE} statusline --install {ID};~/bin/mine.sh");
        let (_d, e, path) = setup(Some(
            &json!({"statusLine": {"type": "command", "command": line}}).to_string(),
        ));
        set_limits(&e, Path::new(EXE), true, None).unwrap();
        assert_eq!(e.store.settings().wrapped_status_line[ID]["command"], line);
        set_limits(&e, Path::new(EXE), false, None).unwrap();
        assert_eq!(json_of(&path)["statusLine"]["command"], line);
    }

    #[test]
    fn padding_kept_while_on() {
        let (_d, e, path) = setup(Some(USER));
        set_limits(&e, Path::new(EXE), true, None).unwrap();
        assert_eq!(json_of(&path)["statusLine"]["padding"], 1);
        assert!(is_ours(
            json_of(&path)["statusLine"]["command"].as_str().unwrap()
        ));
        // No padding without one to keep.
        let (_d, e, path) = setup(Some("{}"));
        set_limits(&e, Path::new(EXE), true, None).unwrap();
        assert!(json_of(&path)["statusLine"].get("padding").is_none());
    }

    #[test]
    fn data_dir_embedded_in_command() {
        let (_d, e, path) = setup(Some(USER));
        let dd = Path::new("/tmp/agc data");
        set_limits(&e, Path::new(EXE), true, Some(dd)).unwrap();
        let cmd = json_of(&path)["statusLine"]["command"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            cmd,
            format!("{EXE} statusline --install {ID} --data-dir '/tmp/agc data'")
        );
        assert!(is_ours(&cmd));
        assert_eq!(tokenize(&cmd).unwrap()[5], "/tmp/agc data");
        // Switching back to the default data folder replaces it, keeps the
        // saved line, and off still restores exactly.
        set_limits(&e, Path::new(EXE), true, None).unwrap();
        assert_eq!(
            json_of(&path)["statusLine"]["command"],
            format!("{EXE} statusline --install {ID}")
        );
        set_limits(&e, Path::new(EXE), false, None).unwrap();
        assert_eq!(json_of(&path), serde_json::from_str::<Value>(USER).unwrap());
    }

    #[test]
    fn on_saves_user_line_before_settings_json_is_written() {
        let (_d, e, path) = setup(Some(USER));
        let edit = |p: &Path, b: &Path, f: &dyn Fn(&mut Value) -> anyhow::Result<()>| {
            edit_json(p, b, |v| {
                f(v)?;
                // At write time the user's line is already saved.
                assert_eq!(
                    e.store.settings().wrapped_status_line[ID]["command"],
                    "~/bin/line.sh"
                );
                assert_eq!(fs::read_to_string(p).unwrap(), USER);
                Ok(())
            })
        };
        set_limits_with(&e, Path::new(EXE), true, None, &edit).unwrap();
        assert!(is_ours(
            json_of(&path)["statusLine"]["command"].as_str().unwrap()
        ));
    }

    #[test]
    fn retry_resaves_from_the_value_seen() {
        let (_d, e, _path) = setup(Some(USER));
        // First attempt sees the user's line; the retry sees another one.
        let edit = |p: &Path, b: &Path, f: &dyn Fn(&mut Value) -> anyhow::Result<()>| {
            let mut first: Value = serde_json::from_str(USER).unwrap();
            f(&mut first)?;
            edit_json(p, b, |v| {
                v["statusLine"] = json!({"type":"command","command":"changed.sh"});
                f(v)
            })
        };
        set_limits_with(&e, Path::new(EXE), true, None, &edit).unwrap();
        assert_eq!(
            e.store.settings().wrapped_status_line[ID]["command"],
            "changed.sh"
        );
    }

    #[test]
    fn failed_rollback_is_reported() {
        let (_d, e, path) = setup(Some(USER));
        let edit = |_: &Path, _: &Path, f: &dyn Fn(&mut Value) -> anyhow::Result<()>| {
            let mut v: Value = serde_json::from_str(USER).unwrap();
            f(&mut v)?;
            // agent-gc's settings.json can no longer be written.
            let s = e.store.root().join("settings.json");
            fs::remove_file(&s).unwrap();
            fs::create_dir(&s).unwrap();
            anyhow::bail!("disk full")
        };
        let err = set_limits_with(&e, Path::new(EXE), true, None, &edit).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("disk full"), "{msg}");
        assert!(msg.contains("could not be put back"), "{msg}");
        assert_eq!(fs::read_to_string(&path).unwrap(), USER);
    }

    #[test]
    fn failed_edit_rolls_back_saved_entry() {
        let (_d, e, path) = setup(Some(USER));
        // A regular file where the backups directory should be makes the edit fail.
        let b = e.store.backups_dir();
        let _ = fs::remove_dir_all(&b);
        fs::write(&b, "x").unwrap();
        assert!(set_limits(&e, Path::new(EXE), true, None).is_err());
        assert!(e.store.settings().wrapped_status_line.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), USER);
    }
}
