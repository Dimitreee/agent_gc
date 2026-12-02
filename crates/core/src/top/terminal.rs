//! Terminal backends for `top`: locate the terminal hosting a session's tty,
//! focus it, and type into it (tmux and iTerm2).

use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Wall-clock limit for every `osascript`, `tmux` and `ps` call, so a hung
/// child (e.g. osascript behind a stuck Automation prompt) can never hang `top`.
pub const CHILD_TIMEOUT: Duration = Duration::from_secs(10);
/// At most this much of a child's stdout and of its stderr is kept.
pub const MAX_CAPTURE: usize = 1024 * 1024;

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

/// `#{pane_id}` (`%N`) is stable for the pane's lifetime, unlike
/// `session:window.pane`, which shifts when windows are renumbered or moved.
const TMUX_LIST_FORMAT: &str = "#{pane_tty} #{pane_id}";

/// Finds the pane id (`%N`) whose `pane_tty` is `/dev/<tty>`.
pub fn tmux_pane_for(list_panes_out: &str, tty: &str) -> Option<String> {
    let want = format!("/dev/{tty}");
    list_panes_out.lines().find_map(|line| {
        let (t, pane) = line.trim().split_once(char::is_whitespace)?;
        let pane = pane.trim();
        (t == want && !pane.is_empty()).then(|| pane.to_string())
    })
}

/// Replaces C0 control characters (tab included) and DEL with spaces so typed
/// text can never submit, interrupt or drive the TUI. Non-ASCII is kept.
fn sanitize_text(t: &str) -> String {
    t.chars()
        .map(|c| {
            if c.is_control() && (c as u32) < 0x80 {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// tmux `send-keys` argv (without the leading `send-keys`) for one key.
fn tmux_send_args(pane: &str, key: &Key) -> Vec<String> {
    let s = |x: &str| x.to_string();
    match key {
        Key::Text(t) => vec![
            s("send-keys"),
            s("-l"),
            s("-t"),
            s(pane),
            s("--"),
            sanitize_text(t),
        ],
        Key::CtrlS => vec![s("send-keys"), s("-t"), s(pane), s("C-s")],
        Key::Enter => vec![s("send-keys"), s("-t"), s(pane), s("Enter")],
        Key::Backspace => vec![s("send-keys"), s("-t"), s(pane), s("BSpace")],
    }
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
        "if application \"iTerm2\" is running then\n\
         tell application \"iTerm2\"\n\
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
         end tell\n\
         end if\n\
         return \"notfound\"\n"
    )
}

fn key_expr(k: &Key) -> String {
    match k {
        Key::Text(t) => applescript_string(&sanitize_text(t)),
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

/// Runs `cmd` (stdin closed, output captured), killing it once `limit` has
/// passed: then `TermError::Other("timed out")`.
pub fn output_within(cmd: Command, limit: Duration) -> Result<Output, TermError> {
    run_limited(cmd, limit, None, false)
}

/// Like [`output_within`], but feeds `stdin` to the child (written on its own
/// thread, so a child that never reads cannot block the limit) and runs it in
/// its own process group, which is killed whole at the limit so that
/// grandchildren do not outlive it. Pipes held open by a descendant after the
/// child exited do not extend the limit: what was read so far is returned.
pub fn output_within_stdin(
    cmd: Command,
    limit: Duration,
    stdin: &[u8],
) -> Result<Output, TermError> {
    run_limited(cmd, limit, Some(stdin), true)
}

type Buf = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;

fn run_limited(
    mut cmd: Command,
    limit: Duration,
    stdin: Option<&[u8]>,
    group: bool,
) -> Result<Output, TermError> {
    use std::os::unix::process::CommandExt;
    if group {
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| TermError::Other(e.to_string()))?;
    let pgid = child.id() as libc::pid_t;
    let kill_all = |child: &mut std::process::Child| {
        if group {
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let bytes = bytes.to_vec();
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = pipe.write_all(&bytes);
        });
    }
    // Drain the pipes on their own threads so a chatty child cannot block;
    // they fill shared buffers and signal EOF, and are never joined.
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let drain = |p: Option<Box<dyn Read + Send>>| -> Buf {
        let buf: Buf = Default::default();
        let (b, tx) = (buf.clone(), tx.clone());
        std::thread::spawn(move || {
            if let Some(mut p) = p {
                let mut chunk = [0u8; 8192];
                while let Ok(n) = p.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    // Keep reading (a full pipe would stall the child) but
                    // stop keeping: a runaway command must not eat memory.
                    if let Ok(mut v) = b.lock() {
                        let room = MAX_CAPTURE.saturating_sub(v.len());
                        v.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
            let _ = tx.send(());
        });
        buf
    };
    let out = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    drop(tx);
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                kill_all(&mut child);
                return Err(TermError::Other("timed out".into()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(TermError::Other(e.to_string())),
        }
    };
    let mut eofs = 0;
    while eofs < 2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if rx.recv_timeout(remaining).is_err() {
            break;
        }
        eofs += 1;
    }
    if eofs < 2 {
        // A descendant still holds a pipe open.
        if group {
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
        if !status.success() {
            return Err(TermError::Other("timed out".into()));
        }
    }
    let take = |b: &Buf| b.lock().map(|v| v.clone()).unwrap_or_default();
    Ok(Output {
        status,
        stdout: take(&out),
        stderr: take(&err),
    })
}

fn run(program: &str, args: &[&str]) -> Result<Output, TermError> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    output_within(cmd, CHILD_TIMEOUT)
}

/// `ps -o stat= -p <pid>` (e.g. `S+`, `T`, `Ss`); `None` if it cannot be read.
pub fn ps_stat(pid: u32) -> Option<String> {
    let out = run("ps", &["-o", "stat=", "-p", &pid.to_string()]).ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

fn run_osascript(script: &str) -> Result<String, TermError> {
    let out = run("osascript", &["-e", script])?;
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
    run("osascript", &["-e", "application \"iTerm2\" is running"])
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
        .unwrap_or(false)
}

fn tmux(args: &[&str]) -> Result<String, TermError> {
    let out = run("tmux", args)?;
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
                    let args = tmux_send_args(pane, k);
                    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                    tmux(&refs)?;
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
    fn child_past_the_limit_is_killed_and_times_out() {
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let t = Instant::now();
        let r = output_within(cmd, Duration::from_millis(100));
        assert!(matches!(r, Err(TermError::Other(m)) if m == "timed out"));
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn child_within_the_limit_returns_its_output() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2"]);
        let o = output_within(cmd, Duration::from_secs(5)).unwrap();
        assert!(o.status.success());
        assert_eq!(String::from_utf8_lossy(&o.stdout), "out\n");
        assert_eq!(String::from_utf8_lossy(&o.stderr), "err\n");
    }

    #[test]
    fn missing_program_is_an_error() {
        let cmd = Command::new("/nonexistent/agent-gc-test-binary");
        assert!(output_within(cmd, Duration::from_secs(1)).is_err());
    }

    #[test]
    fn tmux_pane_found_by_tty() {
        let out = "/dev/ttys001 %0\n/dev/ttys011 %17\n";
        assert_eq!(tmux_pane_for(out, "ttys011"), Some("%17".to_string()));
    }

    #[test]
    fn tmux_list_format_uses_stable_pane_id() {
        assert_eq!(TMUX_LIST_FORMAT, "#{pane_tty} #{pane_id}");
        let a = tmux_send_args("%17", &Key::Enter);
        assert_eq!(a, ["send-keys", "-t", "%17", "Enter"]);
    }

    #[test]
    fn tmux_pane_missing_is_none() {
        let out = "/dev/ttys001 %0\n";
        assert_eq!(tmux_pane_for(out, "ttys011"), None);
        assert_eq!(tmux_pane_for("/dev/ttys0011 %3\n", "ttys001"), None);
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

    #[test]
    fn tmux_text_starting_with_dash_is_literal() {
        let a = tmux_send_args("%0", &Key::Text("- fix the bullet".into()));
        let n = a.len();
        assert_eq!(a[n - 2], "--");
        assert_eq!(a[n - 1], "- fix the bullet");
    }

    #[test]
    fn control_chars_in_text_become_spaces() {
        let t = "a\rb\x03c\x1b[Dd\x7f";
        let want = "a b c [Dd ";
        let a = tmux_send_args("p", &Key::Text(t.into()));
        assert_eq!(a.last().unwrap(), want);
        let s = iterm_script_send("ttys011", &[Key::Text(t.into())]);
        assert!(
            s.contains(&format!("write text \"{want}\" newline NO")),
            "{s}"
        );
    }

    #[test]
    fn non_ascii_text_is_kept() {
        let t = "привет “ok” 🙂";
        let a = tmux_send_args("p", &Key::Text(t.into()));
        assert_eq!(a.last().unwrap(), t);
        let s = iterm_script_send("ttys011", &[Key::Text(t.into())]);
        assert!(s.contains(&format!("write text \"{t}\" newline NO")), "{s}");
    }

    #[test]
    fn iterm_scripts_never_launch_iterm() {
        let g = "if application \"iTerm2\" is running then";
        for s in [
            iterm_script_send("ttys011", &[Key::Enter]),
            iterm_script_focus("ttys011"),
            iterm_script_find("ttys011"),
        ] {
            assert!(s.starts_with(g), "{s}");
            assert!(s.contains("return \"notfound\""));
        }
    }

    #[test]
    fn background_child_holding_stdout_does_not_block() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo hi; sleep 10 &"]);
        let t = Instant::now();
        let o = output_within_stdin(cmd, Duration::from_millis(500), b"").unwrap();
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "hi");
    }

    #[test]
    fn timeout_kills_the_whole_process_group() {
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("pid");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            &format!("sleep 30 & echo $! > {}; sleep 30", pidfile.display()),
        ]);
        assert!(output_within_stdin(cmd, Duration::from_millis(300), b"").is_err());
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        // Dead (or a zombie reparented and reaped): kill(pid, 0) fails.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
    }
}
