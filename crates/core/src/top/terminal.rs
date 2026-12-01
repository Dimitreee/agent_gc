//! Terminal backends for `top`: locate the terminal hosting a session's tty,
//! focus it, and type into it (tmux and iTerm2).

use std::process::Command;

#[derive(Clone, Debug, PartialEq)]
pub enum Key {
    Text(String),
    CtrlS,
    Enter,
    Backspace,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Where {
    Tmux { pane: String },
    ITerm { tty: String },
    Elsewhere { tty: String },
}

#[derive(Debug, thiserror::Error)]
pub enum TermError {
    #[error("no access to iTerm2 automation")]
    AutomationDenied,
    #[error("session window not found")]
    NotFound,
    #[error("{0}")]
    Other(String),
}

pub trait TerminalBackend {
    fn locate(&self, tty: &str) -> Where;
    fn focus(&self, w: &Where) -> Result<(), TermError>;
    fn send(&self, w: &Where, keys: &[Key]) -> Result<(), TermError>;
}

/// Real implementation shelling out to `tmux` and `osascript`.
pub struct SystemTerminals;

const TMUX_LIST_FORMAT: &str = "#{pane_tty} #{session_name}:#{window_index}.#{pane_index}";

/// Finds the pane id (`session:window.pane`) whose `pane_tty` is `/dev/<tty>`.
pub fn tmux_pane_for(list_panes_out: &str, tty: &str) -> Option<String> {
    let want = format!("/dev/{tty}");
    list_panes_out.lines().find_map(|line| {
        let (t, pane) = line.trim().split_once(char::is_whitespace)?;
        let pane = pane.trim();
        (t == want && !pane.is_empty()).then(|| pane.to_string())
    })
}

fn applescript_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn iterm_wrap(tty: &str, body: &str) -> String {
    let tty_lit = applescript_string(&format!("/dev/{tty}"));
    format!(
        "tell application \"iTerm2\"\n\
         repeat with w in windows\n\
         repeat with t in tabs of w\n\
         repeat with s in sessions of t\n\
         if tty of s is {tty_lit} then\n\
         {body}\
         return \"ok\"\n\
         end if\n\
         end repeat\n\
         end repeat\n\
         end repeat\n\
         return \"notfound\"\n\
         end tell\n"
    )
}

fn key_expr(k: &Key) -> String {
    match k {
        Key::Text(t) => applescript_string(t),
        Key::CtrlS => "(ASCII character 19)".into(),
        Key::Enter => "(ASCII character 13)".into(),
        Key::Backspace => "(ASCII character 127)".into(),
    }
}

pub fn iterm_script_send(tty: &str, keys: &[Key]) -> String {
    let body: String = keys
        .iter()
        .map(|k| format!("tell s to write text {} newline NO\n", key_expr(k)))
        .collect();
    iterm_wrap(tty, &body)
}

pub fn iterm_script_focus(tty: &str) -> String {
    iterm_wrap(
        tty,
        "select s\ntell t to select\ntell w to select\nactivate\n",
    )
}

fn iterm_script_find(tty: &str) -> String {
    iterm_wrap(tty, "")
}

pub fn classify_osascript_error(stderr: &str) -> TermError {
    if stderr.contains("-1743") {
        TermError::AutomationDenied
    } else {
        TermError::Other(stderr.trim().to_string())
    }
}

fn run_osascript(script: &str) -> Result<String, TermError> {
    let out = Command::new("osascript")
        .args(["-e", script])
        .output()
        .map_err(|e| TermError::Other(e.to_string()))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(classify_osascript_error(&String::from_utf8_lossy(
            &out.stderr,
        )))
    }
}

fn run_osascript_found(script: &str) -> Result<(), TermError> {
    match run_osascript(script)?.as_str() {
        "ok" => Ok(()),
        _ => Err(TermError::NotFound),
    }
}

fn iterm_running() -> bool {
    Command::new("osascript")
        .args(["-e", "application \"iTerm2\" is running"])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
        .unwrap_or(false)
}

fn tmux(args: &[&str]) -> Result<String, TermError> {
    let out = Command::new("tmux")
        .args(args)
        .output()
        .map_err(|e| TermError::Other(e.to_string()))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(TermError::Other(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

impl TerminalBackend for SystemTerminals {
    fn locate(&self, tty: &str) -> Where {
        if let Ok(out) = tmux(&["list-panes", "-a", "-F", TMUX_LIST_FORMAT]) {
            if let Some(pane) = tmux_pane_for(&out, tty) {
                return Where::Tmux { pane };
            }
        }
        if iterm_running() && run_osascript_found(&iterm_script_find(tty)).is_ok() {
            return Where::ITerm {
                tty: tty.to_string(),
            };
        }
        Where::Elsewhere {
            tty: tty.to_string(),
        }
    }

    fn focus(&self, w: &Where) -> Result<(), TermError> {
        match w {
            Where::Tmux { pane } => {
                tmux(&["select-window", "-t", pane])?;
                tmux(&["select-pane", "-t", pane])?;
                if std::env::var_os("TMUX").is_some() {
                    tmux(&["switch-client", "-t", pane])?;
                }
                Ok(())
            }
            Where::ITerm { tty } => run_osascript_found(&iterm_script_focus(tty)),
            Where::Elsewhere { .. } => Err(TermError::NotFound),
        }
    }

    fn send(&self, w: &Where, keys: &[Key]) -> Result<(), TermError> {
        match w {
            Where::Tmux { pane } => {
                for k in keys {
                    match k {
                        Key::Text(t) => tmux(&["send-keys", "-l", "-t", pane, t])?,
                        Key::CtrlS => tmux(&["send-keys", "-t", pane, "C-s"])?,
                        Key::Enter => tmux(&["send-keys", "-t", pane, "Enter"])?,
                        Key::Backspace => tmux(&["send-keys", "-t", pane, "BSpace"])?,
                    };
                }
                Ok(())
            }
            Where::ITerm { tty } => run_osascript_found(&iterm_script_send(tty, keys)),
            Where::Elsewhere { .. } => Err(TermError::NotFound),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmux_pane_found_by_tty() {
        let out = "/dev/ttys001 main:0.0\n/dev/ttys011 work:2.1\n";
        assert_eq!(tmux_pane_for(out, "ttys011"), Some("work:2.1".to_string()));
    }

    #[test]
    fn tmux_pane_missing_is_none() {
        let out = "/dev/ttys001 main:0.0\n";
        assert_eq!(tmux_pane_for(out, "ttys011"), None);
        assert_eq!(tmux_pane_for("/dev/ttys0011 a:0.0\n", "ttys001"), None);
        assert_eq!(tmux_pane_for("", "ttys011"), None);
    }

    #[test]
    fn iterm_script_escapes_quotes_and_backslashes() {
        let s = iterm_script_send("ttys011", &[Key::Text(r#"say "hi" \ ok"#.into())]);
        assert!(
            s.contains(r#"write text "say \"hi\" \\ ok" newline NO"#),
            "{s}"
        );
        assert!(s.contains(r#"tty of s is "/dev/ttys011""#), "{s}");
    }

    #[test]
    fn iterm_script_contains_control_codes() {
        let s = iterm_script_send("ttys011", &[Key::CtrlS, Key::Enter, Key::Backspace]);
        let a = s.find("ASCII character 19").unwrap();
        let b = s.find("ASCII character 13").unwrap();
        let c = s.find("ASCII character 127").unwrap();
        assert!(a < b && b < c);
    }

    #[test]
    fn iterm_focus_script_selects_and_activates() {
        let s = iterm_script_focus("ttys011");
        assert!(s.contains("select") && s.contains("activate"), "{s}");
    }

    #[test]
    fn osascript_1743_maps_to_automation_denied() {
        let e = classify_osascript_error(
            "execution error: Not authorized to send Apple events to iTerm2. (-1743)",
        );
        assert!(matches!(e, TermError::AutomationDenied));
        assert!(matches!(classify_osascript_error("boom"), TermError::Other(m) if m == "boom"));
    }
}
