//! `agent-gc sched`: the status line wrapper.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agent_gc_core::chrono::Utc;
use agent_gc_core::engine::data_dir;
use agent_gc_core::sched::{sched_dir, window};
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
