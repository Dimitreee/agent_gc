//! The session-start notice: an opt-in Claude Code SessionStart hook that
//! tells the user what Agent GC switched off since they were last told.

use std::path::{Path, PathBuf};

use agent_gc_core::chrono::{DateTime, Utc};
use agent_gc_core::config_edit::edit_json;
use agent_gc_core::engine::Engine;
use agent_gc_core::gc::graveyard::Entry;
use agent_gc_core::model::{AgentKind, GarbageKind};
use anyhow::Context as _;
use serde_json::{json, Value};

/// What to tell the user about context sources switched off after `since`.
pub fn notice_text(entries: &[Entry], since: DateTime<Utc>) -> Option<String> {
    let fresh: Vec<&Entry> = entries
        .iter()
        .filter(|e| e.kind == GarbageKind::ContextSource && e.at > since)
        .collect();
    if fresh.is_empty() {
        return None;
    }
    // Labels read "<name> · <k> tokens".
    let names: Vec<&str> = fresh
        .iter()
        .map(|e| e.label.split(" · ").next().unwrap_or(&e.label))
        .collect();
    let tokens: u32 = fresh
        .iter()
        .filter_map(|e| e.source.as_ref())
        .map(|s| s.tokens)
        .sum();
    Some(format!(
        "Agent GC switched off {} (unused 30 days, \u{2248}{}k tokens). Run `agent-gc restore` to bring it back.",
        names.join(", "),
        (tokens + 500) / 1000
    ))
}

/// What Claude Code tells a SessionStart hook on stdin that we use.
#[derive(Debug, PartialEq, Eq)]
pub struct HookInput {
    pub cwd: PathBuf,
    /// The installation: the ancestor of `transcript_path` holding `projects`.
    pub config_dir: PathBuf,
}

/// `None` on anything missing, malformed or outside a config directory.
pub fn parse_hook_input(stdin: &str) -> Option<HookInput> {
    let v: Value = serde_json::from_str(stdin).ok()?;
    let cwd = PathBuf::from(v["cwd"].as_str().filter(|s| !s.is_empty())?);
    let transcript = PathBuf::from(v["transcript_path"].as_str().filter(|s| !s.is_empty())?);
    let config_dir = transcript
        .ancestors()
        .skip(1)
        .find(|a| a.join("projects").is_dir())?
        .to_path_buf();
    Some(HookInput { cwd, config_dir })
}

/// The repo-budget warning for this session's repo and installation, if over.
fn budget_text(engine: &Engine, input: &HookInput) -> Option<String> {
    use agent_gc_core::budget::{k_label as k, read_budget, repo_root, BudgetFile};
    let repo = repo_root(&input.cwd)?;
    // Cheap path: most repositories have no budget file.
    let BudgetFile::Budget(limit) = read_budget(&repo) else {
        return None;
    };
    // Only this installation, sized from caches and the repo's own
    // transcripts: nothing is started, the rest of the machine is not read.
    let rb = engine.repo_budget_at_start(&input.cwd, &input.config_dir)?;
    let i = rb.installs.first()?;
    let measured = i.measured?;
    if !i.over {
        return None;
    }
    let mut s = format!(
        "Sessions in this repo start at {} tokens (budget {}): repo {}, your setup {}",
        k(measured),
        k(limit),
        k(i.repo_part),
        k(i.machine_part.unwrap_or(0))
    );
    if !i.heaviest_machine.is_empty() {
        let list: Vec<String> = i
            .heaviest_machine
            .iter()
            .take(3)
            .map(|(n, t)| format!("{n} {}", k(*t)))
            .collect();
        s.push_str(&format!(" \u{2014} {}", list.join(", ")));
    }
    s.push_str(". Run `agent-gc budget repo` for the breakdown.");
    Some(s)
}

/// The hook output, if there is anything to say. The switch-off notice is
/// told once (then remembered); the budget warning at every session start
/// while the repository is over.
pub fn hook_json(engine: &Engine, input: Option<&HookInput>) -> anyhow::Result<Option<String>> {
    let mut settings = engine.store.settings_strict()?;
    let since = settings.notice_seen.unwrap_or(DateTime::UNIX_EPOCH);
    let now = Utc::now();
    let switched = notice_text(&engine.graveyard().list(), since);
    let budget = input.and_then(|i| budget_text(engine, i));
    let text = match (&switched, budget) {
        (None, None) => return Ok(None),
        (Some(a), Some(b)) => format!("{a}\n\n{b}"),
        (Some(a), None) => a.clone(),
        (None, Some(b)) => b,
    };
    let out = serde_json::to_string(&json!({ "systemMessage": text }))?;
    if switched.is_some() {
        settings.notice_seen = Some(now);
        engine.store.save_settings(&settings)?;
    }
    Ok(Some(out))
}

/// The hook's stdin, unless it is a terminal. Capped in size and in time: a
/// parent that never closes the pipe must not hold up the session start.
fn read_stdin() -> String {
    use std::io::{IsTerminal as _, Read as _};
    if std::io::stdin().is_terminal() {
        return String::new();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = std::io::stdin()
            .lock()
            .take(64 * 1024)
            .read_to_string(&mut buf);
        let _ = tx.send(buf);
    });
    rx.recv_timeout(std::time::Duration::from_secs(2))
        .unwrap_or_default()
}

/// `agent-gc notice --hook`: on any error, say nothing; always succeed.
pub fn run_hook() {
    let input = parse_hook_input(&read_stdin());
    let out = Engine::system().and_then(|e| hook_json(&e, input.as_ref()));
    if let Ok(Some(json)) = out {
        // Not println!: it panics (exit 101) when stdout is closed.
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), "{json}");
    }
}

/// Is this hook command ours (whatever path the binary had)?
fn is_ours(command: &str) -> bool {
    let Some(exe) = command.trim().strip_suffix(" notice --hook") else {
        return false;
    };
    let exe = exe.trim_matches(|c| c == '\'' || c == '"');
    Path::new(exe).file_name().is_some_and(|n| n == "agent-gc")
}

fn command_for(exe: &Path) -> String {
    let p = exe.display().to_string();
    if p.contains(char::is_whitespace) {
        format!("'{p}' notice --hook")
    } else {
        format!("{p} notice --hook")
    }
}

/// Add (or remove) our SessionStart hook in every Claude installation.
/// Returns how many installations were changed.
pub fn set_notify(engine: &Engine, exe: &Path, on: bool) -> anyhow::Result<usize> {
    let command = command_for(exe);
    let mut changed = 0;
    for (_, inst) in engine.installs() {
        if inst.agent != AgentKind::Claude {
            continue;
        }
        let path = inst.config_dir.join("settings.json");
        if !on && !path.exists() {
            continue;
        }
        let before = std::fs::read(&path).ok();
        edit_json(&path, &engine.store.backups_dir(), |v| {
            edit_settings(v, &command, on)
        })?;
        if std::fs::read(&path).ok() != before {
            changed += 1;
        }
    }
    Ok(changed)
}

fn edit_settings(v: &mut Value, command: &str, on: bool) -> anyhow::Result<()> {
    let root = v
        .as_object_mut()
        .context("settings.json is not an object")?;
    if on {
        let already = root
            .get("hooks")
            .and_then(|h| h.get("SessionStart"))
            .and_then(Value::as_array)
            .is_some_and(|gs| {
                gs.iter().any(|g| {
                    g["hooks"]
                        .as_array()
                        .is_some_and(|hs| hs.iter().any(|h| h["command"].as_str() == Some(command)))
                })
            });
        if already {
            return Ok(());
        }
        // A copy from a binary that has since moved is replaced, not doubled.
        remove_ours(root);
        let hooks = root.entry("hooks").or_insert_with(|| json!({}));
        let hooks = hooks
            .as_object_mut()
            .context("\"hooks\" is not an object")?;
        let groups = hooks.entry("SessionStart").or_insert_with(|| json!([]));
        groups
            .as_array_mut()
            .context("\"SessionStart\" is not a list")?
            .push(json!({"hooks": [{"type": "command", "command": command}]}));
    } else {
        remove_ours(root);
    }
    Ok(())
}

/// Remove our hook entries; groups and containers left empty by that go too.
fn remove_ours(root: &mut serde_json::Map<String, Value>) {
    let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(groups) = hooks.get_mut("SessionStart").and_then(Value::as_array_mut) else {
        return;
    };
    let mut touched = false;
    groups.retain_mut(|g| {
        let Some(hs) = g.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let n = hs.len();
        hs.retain(|h| !h["command"].as_str().is_some_and(is_ours));
        if hs.len() == n {
            return true;
        }
        touched = true;
        !hs.is_empty()
    });
    if touched && groups.is_empty() {
        hooks.remove("SessionStart");
        if hooks.is_empty() {
            root.remove("hooks");
        }
    }
}

/// `agent-gc notify on|off`.
pub fn notify(engine: &Engine, cmd: Option<&str>) -> anyhow::Result<()> {
    match cmd {
        Some("on") => {
            let exe = std::env::current_exe().context("cannot find the agent-gc binary")?;
            let n = set_notify(engine, &exe, true)?;
            println!(
                "session notice is on in {n} Claude Code installation(s): you are told at the start of a session what Agent GC switched off"
            );
        }
        Some("off") => {
            let exe = std::env::current_exe().context("cannot find the agent-gc binary")?;
            let n = set_notify(engine, &exe, false)?;
            println!("session notice is off ({n} installation(s) changed)");
        }
        _ => anyhow::bail!("usage: agent-gc notify on|off"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_gc_core::chrono::Duration;
    use agent_gc_core::gc::graveyard::SourceRef;
    use std::fs;

    fn engine(home: &Path) -> Engine {
        Engine {
            home: home.to_path_buf(),
            env: Default::default(),
            store: agent_gc_core::store::Store::open(home.join("data")).unwrap(),
            agents: vec![Box::new(agent_gc_core::claude::ClaudeAgent)],
            procs: Box::new(agent_gc_core::procs::SystemProcesses),
            trasher: Box::new(agent_gc_core::cleanup::SystemTrash),
        }
    }

    fn put(engine: &Engine, id: &str, tokens: u32) -> Entry {
        engine
            .graveyard()
            .put_source(
                SourceRef {
                    install: "claude:~/.claude".into(),
                    id: id.into(),
                    tokens,
                },
                &format!("{id} · {}k tokens", tokens / 1000),
                agent_gc_core::gc::graveyard::TTL_SOURCE,
            )
            .unwrap()
    }

    #[test]
    fn text_none_for_no_entries() {
        assert_eq!(notice_text(&[], Utc::now() - Duration::days(1)), None);
    }

    #[test]
    fn text_one_entry() {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        let one = put(&e, "big", 19_000);
        assert_eq!(
            notice_text(&[one], Utc::now() - Duration::days(1)).unwrap(),
            "Agent GC switched off big (unused 30 days, ≈19k tokens). Run `agent-gc restore` to bring it back."
        );
    }

    #[test]
    fn text_two_entries_and_ignores_old_ones() {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        let a = put(&e, "big", 19_000);
        let b = put(&e, "small", 4_000);
        let since = Utc::now() - Duration::days(1);
        assert_eq!(
            notice_text(&[a.clone(), b.clone()], since).unwrap(),
            "Agent GC switched off big, small (unused 30 days, ≈23k tokens). Run `agent-gc restore` to bring it back."
        );
        assert_eq!(notice_text(&[a, b], Utc::now() + Duration::days(1)), None);
    }

    #[test]
    fn notice_prints_nothing_when_store_unreadable() {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        put(&e, "big", 19_000);
        fs::write(e.store.root().join("settings.json"), "{ not json").unwrap();
        assert!(hook_json(&e, None).is_err());
        // run_hook swallows the error; the corrupt file is not overwritten.
        assert_eq!(
            fs::read_to_string(e.store.root().join("settings.json")).unwrap(),
            "{ not json"
        );
    }

    #[test]
    fn hook_prints_once_then_nothing() {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        put(&e, "big", 19_000);
        let out = hook_json(&e, None).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["systemMessage"]
            .as_str()
            .unwrap()
            .starts_with("Agent GC switched off big"));
        assert_eq!(v.as_object().unwrap().len(), 1);
        assert_eq!(hook_json(&e, None).unwrap(), None);
    }

    /// A repo with a 5k budget and one measured 9k session in installation `home/.claude`.
    fn budget_fixture(d: &Path, start: u32) -> (Engine, HookInput) {
        let home = d.join("home");
        let repo = d.join("app");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join("CLAUDE.md"), "r".repeat(4000)).unwrap();
        fs::write(
            repo.join(".agent-gc.toml"),
            "[budget]\nmax_start_tokens = 5000\n",
        )
        .unwrap();
        let cfg = home.join(".claude");
        let proj = cfg
            .join("projects")
            .join(agent_gc_core::claude::measure::encode_project_dir(&repo));
        fs::create_dir_all(&proj).unwrap();
        fs::write(cfg.join("CLAUDE.md"), "m".repeat(12000)).unwrap();
        let user = json!({"type":"user","cwd":repo});
        let asst = json!({"type":"assistant","isSidechain":false,"sessionId":"s1",
            "timestamp":Utc::now().to_rfc3339(),
            "message":{"usage":{"input_tokens":start,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}});
        fs::write(proj.join("s1.jsonl"), format!("{user}\n{asst}\n")).unwrap();
        let input = HookInput {
            cwd: repo,
            config_dir: cfg,
        };
        (engine(&home), input)
    }

    fn message(out: Option<String>) -> String {
        let v: Value = serde_json::from_str(&out.unwrap()).unwrap();
        v["systemMessage"].as_str().unwrap().to_string()
    }

    #[test]
    fn parse_hook_input_cases() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("cfg");
        fs::create_dir_all(cfg.join("projects/p")).unwrap();
        let t = cfg.join("projects/p/s.jsonl");
        let ok = json!({"cwd":"/w/app","transcript_path":t,"session_id":"x"}).to_string();
        assert_eq!(
            parse_hook_input(&ok),
            Some(HookInput {
                cwd: "/w/app".into(),
                config_dir: cfg.clone()
            })
        );
        assert_eq!(parse_hook_input(""), None);
        assert_eq!(parse_hook_input("not json"), None);
        assert_eq!(parse_hook_input("{}"), None);
        let outside = json!({"cwd":"/w/app","transcript_path":d.path().join("x/s.jsonl")});
        assert_eq!(parse_hook_input(&outside.to_string()), None);
    }

    #[test]
    fn over_budget_adds_budget_line_every_time() {
        let d = tempfile::tempdir().unwrap();
        let (e, input) = budget_fixture(d.path(), 9000);
        for _ in 0..2 {
            let m = message(hook_json(&e, Some(&input)).unwrap());
            assert!(
                m.starts_with(
                    "Sessions in this repo start at 9k tokens (budget 5k): repo 1k, your setup 8k"
                ),
                "{m}"
            );
            assert!(m.contains("~/.claude/CLAUDE.md 3k"), "{m}");
            assert!(
                m.ends_with(". Run `agent-gc budget repo` for the breakdown."),
                "{m}"
            );
        }
        // No budget file: nothing, without needing the engine's report.
        fs::remove_file(input.cwd.join(".agent-gc.toml")).unwrap();
        assert_eq!(hook_json(&e, Some(&input)).unwrap(), None);
    }

    /// The hook never starts an MCP server and reads no transcript outside
    /// the repository's folders of its own installation.
    #[test]
    fn hook_is_cheap_on_a_cold_cache() {
        let d = tempfile::tempdir().unwrap();
        let (e, input) = budget_fixture(d.path(), 9000);
        let marker = d.path().join("started");
        let slow = json!({"command": "bash",
            "args": ["-c", format!("touch '{}'; sleep 5", marker.display())]});
        fs::write(
            input.config_dir.parent().unwrap().join(".claude.json"),
            json!({"mcpServers": {"slow": slow}}).to_string(),
        )
        .unwrap();
        // A named pipe blocks whoever opens it for reading.
        let pipe = input.config_dir.join("projects/-elsewhere/x.jsonl");
        fs::create_dir_all(pipe.parent().unwrap()).unwrap();
        let ok = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(ok.success());
        let (tx, rx) = std::sync::mpsc::channel();
        let start = std::time::Instant::now();
        std::thread::spawn(move || {
            let _ = tx.send(hook_json(&e, Some(&input)).map_err(|e| e.to_string()));
        });
        let out = rx
            .recv_timeout(std::time::Duration::from_secs(8))
            .expect("the hook blocked");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
        assert!(message(out.unwrap()).starts_with("Sessions in this repo start at 9k"));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!marker.exists(), "the hook started an MCP server");
    }

    #[test]
    fn small_parts_read_under_1k() {
        let d = tempfile::tempdir().unwrap();
        let (e, input) = budget_fixture(d.path(), 9000);
        fs::write(input.cwd.join("CLAUDE.md"), "r".repeat(400)).unwrap();
        let m = message(hook_json(&e, Some(&input)).unwrap());
        assert!(m.contains(": repo <1k, your setup 9k"), "{m}");
    }

    #[test]
    fn under_budget_adds_nothing() {
        let d = tempfile::tempdir().unwrap();
        let (e, input) = budget_fixture(d.path(), 4000);
        assert_eq!(hook_json(&e, Some(&input)).unwrap(), None);
        // A different installation's config dir matches nothing.
        let (e, mut input) = budget_fixture(&d.path().join("o"), 9000);
        input.config_dir = d.path().join("elsewhere");
        assert_eq!(hook_json(&e, Some(&input)).unwrap(), None);
        // No input at all: the switch-off part only.
        assert_eq!(hook_json(&e, None).unwrap(), None);
    }

    #[test]
    fn switch_off_notice_still_once() {
        let d = tempfile::tempdir().unwrap();
        let (e, input) = budget_fixture(d.path(), 9000);
        put(&e, "big", 19_000);
        let first = message(hook_json(&e, Some(&input)).unwrap());
        assert!(first.contains("Agent GC switched off big"), "{first}");
        let second = message(hook_json(&e, Some(&input)).unwrap());
        assert!(!second.contains("switched off"), "{second}");
        assert!(second.starts_with("Sessions in this repo"), "{second}");
    }

    #[test]
    fn both_parts_joined() {
        let d = tempfile::tempdir().unwrap();
        let (e, input) = budget_fixture(d.path(), 9000);
        put(&e, "big", 19_000);
        let m = message(hook_json(&e, Some(&input)).unwrap());
        let (a, b) = m.split_once("\n\n").expect(&m);
        assert!(a.starts_with("Agent GC switched off big"));
        assert!(b.starts_with("Sessions in this repo start at 9k"));
    }

    #[test]
    fn budget_part_does_not_touch_notice_seen() {
        let d = tempfile::tempdir().unwrap();
        let (e, input) = budget_fixture(d.path(), 9000);
        hook_json(&e, Some(&input)).unwrap().unwrap();
        assert_eq!(e.store.settings_strict().unwrap().notice_seen, None);
    }

    const SETTINGS: &str = r#"{
  "enabledPlugins": {
    "a@b": true
  },
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "echo hi"
          }
        ]
      }
    ],
    "Stop": [
      {
        "matcher": "x",
        "hooks": [
          {
            "type": "command",
            "command": "echo stop"
          }
        ]
      }
    ]
  }
}
"#;

    fn setup(settings: Option<&str>) -> (tempfile::TempDir, Engine, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join(".claude")).unwrap();
        let path = d.path().join(".claude/settings.json");
        if let Some(s) = settings {
            fs::write(&path, s).unwrap();
        }
        let e = engine(d.path());
        (d, e, path)
    }

    #[test]
    fn notify_on_then_off_leaves_settings_identical() {
        let (_d, e, path) = setup(Some(SETTINGS));
        let exe = Path::new("/opt/bin/agent-gc");
        assert_eq!(set_notify(&e, exe, true).unwrap(), 1);
        let on: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let groups = on["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["hooks"][0]["command"], "echo hi");
        assert_eq!(
            groups[1]["hooks"][0]["command"],
            "/opt/bin/agent-gc notice --hook"
        );
        assert!(groups[1]["hooks"][0].get("async").is_none());
        set_notify(&e, exe, false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), SETTINGS);
    }

    #[test]
    fn notify_on_twice_does_not_duplicate() {
        let (_d, e, path) = setup(Some(SETTINGS));
        let exe = Path::new("/opt/bin/agent-gc");
        set_notify(&e, exe, true).unwrap();
        let once = fs::read_to_string(&path).unwrap();
        set_notify(&e, exe, true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), once);
    }

    #[test]
    fn notify_off_without_settings_file_creates_nothing() {
        let (_d, e, path) = setup(None);
        set_notify(&e, Path::new("/opt/bin/agent-gc"), false).unwrap();
        assert!(!path.exists());
    }
}
