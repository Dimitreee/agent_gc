//! Installing and removing our hooks in a Claude Code settings.json.

use std::path::Path;

use anyhow::Context as _;
use serde_json::{json, Map, Value};

/// Is this hook command ours (whatever path the binary had)?
pub fn is_agent_gc_command(command: &str, args: &str) -> bool {
    let Some(exe) = command.trim().strip_suffix(&format!(" {args}")) else {
        return false;
    };
    let exe = exe.trim();
    let exe = match exe.strip_prefix('\'').and_then(|e| e.strip_suffix('\'')) {
        Some(inner) => inner.replace("'\\''", "'"),
        None => exe.trim_matches('"').to_string(),
    };
    Path::new(&exe)
        .file_name()
        .is_some_and(|n| n == "agent-gc" || n == "agc")
}

/// The hook command line: the binary path, quoted for `sh` when it holds
/// anything but plain path characters (spaces, `$`, `;`, quotes…), and args.
pub fn command_for(exe: &Path, args: &str) -> String {
    let p = exe.display().to_string();
    let plain = !p.is_empty()
        && p.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | ':' | '~' | '+' | '-')
        });
    if plain {
        format!("{p} {args}")
    } else {
        format!("'{}' {args}", p.replace('\'', "'\\''"))
    }
}

/// Add (`on`) or remove our hook for `event` in a settings value.
/// `is_ours` recognises our commands whatever path the binary had.
pub fn set_hook(
    settings: &mut Value,
    event: &str,
    matcher: Option<&str>,
    command: &str,
    on: bool,
    is_ours: &dyn Fn(&str) -> bool,
) -> anyhow::Result<()> {
    let root = settings
        .as_object_mut()
        .context("settings.json is not an object")?;
    if !on {
        remove_ours(root, event, is_ours);
        return Ok(());
    }
    // A copy from a binary that has since moved is replaced, not doubled;
    // also when our exact command is there already.
    remove_ours(root, event, &|c| c != command && is_ours(c));
    let already = root
        .get("hooks")
        .and_then(|h| h.get(event))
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
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    let hooks = hooks
        .as_object_mut()
        .context("\"hooks\" is not an object")?;
    let groups = hooks.entry(event).or_insert_with(|| json!([]));
    let mut group = json!({"hooks": [{"type": "command", "command": command}]});
    if let Some(m) = matcher {
        group["matcher"] = json!(m);
    }
    groups
        .as_array_mut()
        .with_context(|| format!("\"{event}\" is not a list"))?
        .push(group);
    Ok(())
}

/// Remove our hook entries; groups and containers left empty by that go too.
fn remove_ours(root: &mut Map<String, Value>, event: &str, is_ours: &dyn Fn(&str) -> bool) {
    let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(groups) = hooks.get_mut(event).and_then(Value::as_array_mut) else {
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
        hooks.remove(event);
        if hooks.is_empty() {
            root.remove("hooks");
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_hook_installed_through_agc_is_ours() {
        let cmd = command_for(Path::new("/opt/homebrew/bin/agc"), "sched --hook pre");
        assert!(is_agent_gc_command(&cmd, "sched --hook pre"));
        assert!(!is_agent_gc_command(
            "/usr/bin/agcx sched --hook pre",
            "sched --hook pre"
        ));
    }
    use super::*;

    /// Review round 2, M4: with our exact command present, an older copy
    /// of ours in the same event still goes.
    #[test]
    fn an_older_copy_goes_even_when_the_exact_command_is_present() {
        let args = "hook session-start";
        let old = command_for(Path::new("/old/agent-gc"), args);
        let new = command_for(Path::new("/new/agent-gc"), args);
        let mut v = json!({"hooks": {"SessionStart": [
            {"hooks": [{"type": "command", "command": old}]},
            {"hooks": [{"type": "command", "command": new}]},
            {"hooks": [{"type": "command", "command": "other"}]},
        ]}});
        let ours = |c: &str| is_agent_gc_command(c, args);
        set_hook(&mut v, "SessionStart", None, &new, true, &ours).unwrap();
        let commands: Vec<&str> = v["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["hooks"][0]["command"].as_str().unwrap())
            .collect();
        assert_eq!(commands, vec![new.as_str(), "other"]);
    }

    #[test]
    fn command_for_quotes_shell_characters_and_is_recognised() {
        for exe in [
            "/opt/bin/agent-gc",
            "/My Tools/agent-gc",
            "/a$HOME;x/agent-gc",
            "/o'brien/agent-gc",
        ] {
            let cmd = command_for(Path::new(exe), "sched --hook pre");
            assert!(is_agent_gc_command(&cmd, "sched --hook pre"), "{cmd}");
            let out = std::process::Command::new("sh")
                .args([
                    "-c",
                    &format!("printf %s {}", cmd.trim_end_matches(" sched --hook pre")),
                ])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), exe);
        }
        assert_eq!(
            command_for(Path::new("/opt/agent-gc"), "x"),
            "/opt/agent-gc x"
        );
    }

    fn ours(c: &str) -> bool {
        is_agent_gc_command(c, "sched hook pre")
    }

    #[test]
    fn pre_tool_use_round_trip_keeps_foreign_hooks() {
        let orig = json!({"hooks": {"PreToolUse": [
            {"matcher": "Bash", "hooks": [{"type": "command", "command": "/bin/x"}]}
        ]}});
        let mut v = orig.clone();
        let cmd = command_for(Path::new("/opt/bin/agent-gc"), "sched hook pre");
        set_hook(&mut v, "PreToolUse", Some("*"), &cmd, true, &ours).unwrap();
        let groups = v["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[1]["matcher"], "*");
        assert_eq!(groups[1]["hooks"][0]["command"], cmd.as_str());
        set_hook(&mut v, "PreToolUse", Some("*"), &cmd, false, &ours).unwrap();
        assert_eq!(v, orig);
    }

    #[test]
    fn moved_binary_is_replaced_not_doubled() {
        let mut v = json!({});
        let old = command_for(Path::new("/old/agent-gc"), "sched hook pre");
        let new = command_for(Path::new("/new dir/agent-gc"), "sched hook pre");
        assert_eq!(new, "'/new dir/agent-gc' sched hook pre");
        set_hook(&mut v, "PreToolUse", None, &old, true, &ours).unwrap();
        set_hook(&mut v, "PreToolUse", None, &new, true, &ours).unwrap();
        let groups = v["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["hooks"][0]["command"], new.as_str());
        assert!(groups[0].get("matcher").is_none());
    }

    #[test]
    fn off_removes_empty_containers() {
        let mut v = json!({"a": 1});
        let cmd = command_for(Path::new("/opt/bin/agent-gc"), "sched hook pre");
        set_hook(&mut v, "PreToolUse", Some("*"), &cmd, true, &ours).unwrap();
        set_hook(&mut v, "PreToolUse", Some("*"), &cmd, false, &ours).unwrap();
        assert_eq!(v, json!({"a": 1}));
    }
}
