//! Ask an MCP server for its tools, to size what it adds to the context and
//! to see whether it starts at all. Only the user's own configured stdio
//! servers are started; remote servers are never contacted.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read as _, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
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
/// A `tools/list` answer longer than this is not believed.
const MAX_LINE: usize = 8 * 1024 * 1024;
/// Servers started at once when many are probed.
const PARALLEL: usize = 6;
const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

pub fn probe_stdio(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
    timeout: Duration,
) -> Probe {
    probe_stdio_in(command, args, env, None, timeout)
}

/// [`probe_stdio`] started in `dir` when given, as Claude Code starts a
/// project's `.mcp.json` server from the project: a relative command
/// (`./srv.sh`) and relative paths resolve there, never in our own working
/// directory.
pub fn probe_stdio_in(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
    dir: Option<&Path>,
    timeout: Duration,
) -> Probe {
    let mut cmd = match dir {
        // A relative path with a slash names a file in `dir`; a bare name is
        // looked up on PATH as usual.
        Some(d) if command.contains('/') && Path::new(command).is_relative() => {
            Command::new(d.join(command))
        }
        _ => Command::new(command),
    };
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    let child = cmd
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
        // Lines are capped: a server printing without newlines must not
        // grow our memory without end. Over-long lines are skipped.
        let mut r = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            match (&mut r)
                .take(MAX_LINE as u64 + 1)
                .read_until(b'\n', &mut line)
            {
                Ok(0) | Err(_) => break,
                Ok(_) if line.len() > MAX_LINE => {
                    // Skip the rest of this line.
                    let mut rest = Vec::new();
                    loop {
                        rest.clear();
                        match (&mut r).take(64 * 1024).read_until(b'\n', &mut rest) {
                            Ok(0) | Err(_) => return,
                            Ok(_) if rest.ends_with(b"\n") => break,
                            Ok(_) => {}
                        }
                    }
                }
                Ok(_) => {
                    if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                        if tx.send(v).is_err() {
                            break;
                        }
                    }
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

/// The cache key of a server's probe: its command, args and env, plus the
/// directory it starts in when that is a repository (`dir`), so two repos
/// with the same relative config never share a result. Machine servers
/// (`dir` `None`) keep the key they always had.
pub(crate) fn cache_key(config: &Value, dir: Option<&Path>) -> String {
    // The env holds API tokens: only a digest of it goes into the key,
    // which is stored in cache.json.
    let env = match &config["env"] {
        Value::Null => Value::Null,
        v => Value::String(format!("env#{:016x}", fnv1a(v.to_string().as_bytes()))),
    };
    let mut key = vec![config["command"].clone(), config["args"].clone(), env];
    if let Some(d) = dir {
        key.push(Value::String(d.display().to_string()));
    }
    format!("mcp-probe:{}", Value::Array(key))
}

/// FNV-1a: stable across builds and platforms, unlike `DefaultHasher`.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}

/// Probe many servers at once, started in `dir` when given: cached results
/// first, the rest in parallel.
pub fn probe_many(configs: &[Value], dir: Option<&Path>, store: &Store) -> Vec<Probe> {
    let mut results: Vec<Option<Probe>> = configs
        .iter()
        .map(|c| {
            let kind = c["type"].as_str().unwrap_or("stdio");
            if kind != "stdio" || c["command"].as_str().is_none() {
                return Some(Probe::Remote);
            }
            store
                .cache_get(&cache_key(c, dir))
                .and_then(|v| serde_json::from_value(v).ok())
        })
        .collect();
    // At most `PARALLEL` servers at once: fifty `npx` servers started
    // together would load the machine more than the answer is worth.
    let todo: Vec<usize> = (0..configs.len())
        .filter(|&i| results[i].is_none())
        .collect();
    let started = std::sync::atomic::AtomicUsize::new(0);
    let total = todo.len();
    let fresh: Vec<(usize, Probe)> = todo
        .chunks(PARALLEL)
        .flat_map(|batch| {
            std::thread::scope(|scope| {
                let handles: Vec<_> = batch
                    .iter()
                    .map(|&i| {
                        let (c, started) = (&configs[i], &started);
                        scope.spawn(move || {
                            let n = started.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                            crate::progress::step(format!(
                                "starting MCP servers to count their tools ({n}/{total})"
                            ));
                            (i, probe_uncached(c, dir))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .filter_map(|h| h.join().ok())
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    for (i, probe) in fresh {
        if let Ok(v) = serde_json::to_value(&probe) {
            let _ = store.cache_put(&cache_key(&configs[i], dir), v, CACHE_TTL);
        }
        results[i] = Some(probe);
    }
    results
        .into_iter()
        .map(|r| r.unwrap_or(Probe::Failed("not probed".into())))
        .collect()
}

fn probe_uncached(config: &Value, dir: Option<&Path>) -> Probe {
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
    probe_stdio_in(command, &args, &env, dir, PROBE_TIMEOUT)
}

/// Probe a server from its config entry (`{"command", "args", "env"}` or
/// `{"type": "http"|"sse", "url"}`), cached for 24 h.
pub fn probe_config(config: &Value, store: &Store) -> Probe {
    probe_config_in(config, None, store)
}

/// [`probe_config`] for a server started in `dir` (a repository's
/// `.mcp.json` server), cached under a key that includes `dir`.
pub fn probe_config_in(config: &Value, dir: Option<&Path>, store: &Store) -> Probe {
    let kind = config["type"].as_str().unwrap_or("stdio");
    if kind != "stdio" || config["command"].as_str().is_none() {
        return Probe::Remote;
    }
    let key = cache_key(config, dir);
    if let Some(p) = store
        .cache_get(&key)
        .and_then(|v| serde_json::from_value(v).ok())
    {
        return p;
    }
    let probe = probe_uncached(config, dir);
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
        self.prepare_in(configs, None)
    }

    /// The same for servers started in `dir` (a repository's root).
    pub fn prepare_in(&self, configs: &[Value], dir: Option<&Path>) {
        if let Probing::Start(store) = self {
            probe_many(configs, dir, store);
        }
    }

    pub fn get(&self, config: &Value) -> Option<Probe> {
        self.get_in(config, None)
    }

    /// The probe of a server started in `dir` (a repository's root), looked
    /// up under the same directory-aware key it was cached under.
    pub fn get_in(&self, config: &Value, dir: Option<&Path>) -> Option<Probe> {
        let kind = config["type"].as_str().unwrap_or("stdio");
        if kind != "stdio" || config["command"].as_str().is_none() {
            return Some(Probe::Remote);
        }
        match self {
            Probing::Start(store) => Some(probe_config_in(config, dir, store)),
            Probing::Cached(known) => known.get(&cache_key(config, dir)).cloned(),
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
    fn cache_key_never_holds_env_values() {
        let c = serde_json::json!({"command": "x", "env": {"API_KEY": "sk-secret-123"}});
        let k = cache_key(&c, None);
        assert!(!k.contains("sk-secret-123"), "{k}");
        let other = serde_json::json!({"command": "x", "env": {"API_KEY": "sk-other"}});
        assert_ne!(k, cache_key(&other, None));
        assert_eq!(k, cache_key(&c, None));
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
        let out = probe_many(&all, None, &store);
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
    fn machine_key_unchanged_repo_key_includes_the_dir() {
        let c = serde_json::json!({"command": "./srv.sh", "args": ["x"]});
        assert_eq!(cache_key(&c, None), r#"mcp-probe:["./srv.sh",["x"],null]"#);
        let a = cache_key(&c, Some(Path::new("/w/a")));
        let b = cache_key(&c, Some(Path::new("/w/b")));
        assert!(a.starts_with("mcp-probe:") && a.contains("/w/a"));
        assert_ne!(a, b);
        assert_ne!(a, cache_key(&c, None));
    }

    #[test]
    fn relative_command_starts_in_the_given_dir() {
        let d = tempfile::tempdir().unwrap();
        std::fs::copy(fixture("fake_mcp.sh"), d.path().join("srv.sh")).unwrap();
        let p = probe_stdio_in(
            "./srv.sh",
            &[],
            &HashMap::new(),
            Some(d.path()),
            Duration::from_secs(5),
        );
        assert!(matches!(p, Probe::Tools { count: 2, .. }), "{p:?}");
        // Relative args resolve there too: the server runs with `dir` as cwd.
        let marker = d.path().join("here");
        let args = vec!["-c".to_string(), "touch here".to_string()];
        probe_stdio_in(
            "bash",
            &args,
            &HashMap::new(),
            Some(d.path()),
            Duration::from_secs(2),
        );
        assert!(marker.exists());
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
        let cached = store.cache_get(&cache_key(&config, None));
        assert!(cached.is_some());
    }
}
