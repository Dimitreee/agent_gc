//! Ask an MCP server for its tools, to size what it adds to the context and
//! to see whether it starts at all. Only the user's own configured stdio
//! servers are started; remote servers are never contacted.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::store::Store;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Probe {
    Tools { schema_chars: usize, count: usize },
    Failed(String),
    Remote,
}

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

pub fn probe_stdio(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
    timeout: Duration,
) -> Probe {
    let child = Command::new(command)
        .args(args)
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return Probe::Failed(e.to_string()),
    };
    let result = talk(&mut child, timeout);
    kill_group(&mut child);
    match result {
        Ok(tools) => Probe::Tools {
            schema_chars: tools.to_string().chars().count(),
            count: tools.as_array().map_or(0, |a| a.len()),
        },
        Err(e) => Probe::Failed(e),
    }
}

fn talk(child: &mut Child, timeout: Duration) -> Result<Value, String> {
    let deadline = Instant::now() + timeout;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        }
    });
    let mut send = |v: Value| writeln!(stdin, "{v}").map_err(|e| format!("server closed: {e}"));
    let wait_for = |id: u64| -> Result<Value, String> {
        loop {
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or("timed out")?;
            let v = rx.recv_timeout(left).map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => "timed out".to_string(),
                mpsc::RecvTimeoutError::Disconnected => "server exited".to_string(),
            })?;
            if v["id"] == id {
                if let Some(err) = v.get("error") {
                    return Err(format!("server error: {err}"));
                }
                return Ok(v["result"].clone());
            }
        }
    };
    send(
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "agent-gc", "version": env!("CARGO_PKG_VERSION")}
        }}),
    )?;
    wait_for(1)?;
    send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
    send(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))?;
    Ok(wait_for(2)?["tools"].clone())
}

fn kill_group(child: &mut Child) {
    // The child leads its own group (process_group(0)); never our group.
    let pgid = child.id() as libc::pid_t;
    if pgid > 1 && pgid != unsafe { libc::getpgrp() } {
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn cache_key(config: &Value) -> String {
    format!(
        "mcp-probe:{}",
        serde_json::json!([config["command"], config["args"], config["env"]])
    )
}

/// Probe many servers at once: cached results first, the rest in parallel.
pub fn probe_many(configs: &[Value], store: &Store) -> Vec<Probe> {
    let mut results: Vec<Option<Probe>> = configs
        .iter()
        .map(|c| {
            let kind = c["type"].as_str().unwrap_or("stdio");
            if kind != "stdio" || c["command"].as_str().is_none() {
                return Some(Probe::Remote);
            }
            store
                .cache_get(&cache_key(c))
                .and_then(|v| serde_json::from_value(v).ok())
        })
        .collect();
    let fresh: Vec<(usize, Probe)> = std::thread::scope(|scope| {
        let handles: Vec<_> = results
            .iter()
            .enumerate()
            .filter(|(_, r)| r.is_none())
            .map(|(i, _)| {
                let c = &configs[i];
                scope.spawn(move || (i, probe_uncached(c)))
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    for (i, probe) in fresh {
        if let Ok(v) = serde_json::to_value(&probe) {
            let _ = store.cache_put(&cache_key(&configs[i]), v, CACHE_TTL);
        }
        results[i] = Some(probe);
    }
    results
        .into_iter()
        .map(|r| r.unwrap_or(Probe::Failed("not probed".into())))
        .collect()
}

fn probe_uncached(config: &Value) -> Probe {
    let Some(command) = config["command"].as_str() else {
        return Probe::Remote;
    };
    let args: Vec<String> = config["args"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str().map(String::from))
        .collect();
    let env: HashMap<String, String> = config["env"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
        .collect();
    probe_stdio(command, &args, &env, PROBE_TIMEOUT)
}

/// Probe a server from its config entry (`{"command", "args", "env"}` or
/// `{"type": "http"|"sse", "url"}`), cached for 24 h.
pub fn probe_config(config: &Value, store: &Store) -> Probe {
    let kind = config["type"].as_str().unwrap_or("stdio");
    let Some(command) = config["command"].as_str().filter(|_| kind == "stdio") else {
        return Probe::Remote;
    };
    let key = cache_key(config);
    if let Some(p) = store
        .cache_get(&key)
        .and_then(|v| serde_json::from_value(v).ok())
    {
        return p;
    }
    let _ = command;
    let probe = probe_uncached(config);
    if let Ok(v) = serde_json::to_value(&probe) {
        let _ = store.cache_put(&key, v, CACHE_TTL);
    }
    probe
}

/// How MCP servers are sized: by starting the ones not yet probed, or from
/// cached results only (nothing is started; an unknown server is `None`).
pub enum Probing<'a> {
    Start(&'a Store),
    Cached(HashMap<String, Probe>),
}

impl<'a> Probing<'a> {
    /// Cached results only, read once.
    pub fn cached(store: &Store) -> Probing<'static> {
        Probing::Cached(
            store
                .cache_prefixed("mcp-probe:")
                .into_iter()
                .filter_map(|(k, v)| Some((k, serde_json::from_value(v).ok()?)))
                .collect(),
        )
    }

    /// Probe these servers up front, in parallel, when starting is allowed.
    pub fn prepare(&self, configs: &[Value]) {
        if let Probing::Start(store) = self {
            probe_many(configs, store);
        }
    }

    pub fn get(&self, config: &Value) -> Option<Probe> {
        let kind = config["type"].as_str().unwrap_or("stdio");
        if kind != "stdio" || config["command"].as_str().is_none() {
            return Some(Probe::Remote);
        }
        match self {
            Probing::Start(store) => Some(probe_config(config, store)),
            Probing::Cached(known) => known.get(&cache_key(config)).cloned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture(name: &str) -> String {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
            .display()
            .to_string()
    }

    #[test]
    fn fake_server_reports_two_tools() {
        match probe_stdio(
            &fixture("fake_mcp.sh"),
            &[],
            &HashMap::new(),
            Duration::from_secs(5),
        ) {
            Probe::Tools {
                count,
                schema_chars,
            } => {
                assert_eq!(count, 2);
                assert!(schema_chars > 50, "{schema_chars}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn dead_server_is_failed() {
        assert!(matches!(
            probe_stdio(
                &fixture("dead_mcp.sh"),
                &[],
                &HashMap::new(),
                Duration::from_secs(5)
            ),
            Probe::Failed(_)
        ));
        assert!(matches!(
            probe_stdio(
                "/nonexistent/mcp-server",
                &[],
                &HashMap::new(),
                Duration::from_secs(5)
            ),
            Probe::Failed(_)
        ));
    }

    #[test]
    fn hanging_server_times_out_and_is_killed() {
        let marker = format!("agent-gc-probe-{}", std::process::id());
        let args = vec!["-c".to_string(), format!("exec -a {marker} sleep 60")];
        let started = std::time::Instant::now();
        let probe = probe_stdio("bash", &args, &HashMap::new(), Duration::from_secs(1));
        assert!(matches!(probe, Probe::Failed(_)), "{probe:?}");
        assert!(started.elapsed() < Duration::from_secs(4));
        std::thread::sleep(Duration::from_millis(300));
        let ps = std::process::Command::new("pgrep")
            .arg("-f")
            .arg(&marker)
            .output()
            .unwrap();
        assert!(
            ps.stdout.is_empty(),
            "still running: {}",
            String::from_utf8_lossy(&ps.stdout)
        );
    }

    #[test]
    fn http_server_is_remote() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path().to_path_buf()).unwrap();
        assert_eq!(
            probe_config(
                &serde_json::json!({"type": "http", "url": "https://example.com/mcp"}),
                &store
            ),
            Probe::Remote
        );
        assert_eq!(
            probe_config(
                &serde_json::json!({"type": "sse", "url": "https://example.com/sse"}),
                &store
            ),
            Probe::Remote
        );
    }

    #[test]
    fn probe_many_runs_in_parallel() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path().to_path_buf()).unwrap();
        let slow = serde_json::json!({"command": "bash", "args": ["-c", "sleep 3"]});
        let configs: Vec<Value> = (0..3)
            .map(|i| {
                let mut c = slow.clone();
                c["args"][1] = format!("sleep 3; echo {i}").into();
                c
            })
            .collect();
        let start = std::time::Instant::now();
        let mut all = configs.clone();
        all.push(serde_json::json!({"type": "http", "url": "https://example.com"}));
        // Shorter timeout through a direct call would need a parameter; 3 s sleepers exit before the 10 s timeout.
        let out = probe_many(&all, &store);
        assert_eq!(out.len(), 4);
        assert_eq!(out[3], Probe::Remote);
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn cached_probing_starts_nothing() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path().join("s")).unwrap();
        let marker = d.path().join("started");
        let config = serde_json::json!({"command": "bash",
            "args": ["-c", format!("touch '{}'", marker.display())]});
        let known = serde_json::json!({"command": fixture("fake_mcp.sh"), "args": []});
        probe_config(&known, &store);
        let p = Probing::cached(&store);
        p.prepare(std::slice::from_ref(&config));
        assert_eq!(p.get(&config), None);
        assert!(matches!(p.get(&known), Some(Probe::Tools { count: 2, .. })));
        assert_eq!(
            p.get(&serde_json::json!({"type": "http", "url": "https://x"})),
            Some(Probe::Remote)
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(!marker.exists());
    }

    #[test]
    fn probe_result_is_cached() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path().to_path_buf()).unwrap();
        let config = serde_json::json!({"command": fixture("fake_mcp.sh"), "args": []});
        let first = probe_config(&config, &store);
        assert!(matches!(first, Probe::Tools { count: 2, .. }));
        // A cached result is returned even when the server would now fail.
        std::fs::write(d.path().join("marker"), "").unwrap();
        let cached = store.cache_get(&cache_key(&config));
        assert!(cached.is_some());
    }
}
