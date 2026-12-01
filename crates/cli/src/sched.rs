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
/// failure to start or timeout (the child is killed).
fn run_previous(command: &str, input: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let data = input.to_vec();
    std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return reader.join().ok(),
            Ok(None) if start.elapsed() < TIMEOUT => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}
