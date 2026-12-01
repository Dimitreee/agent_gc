//! Calibration for `agent-gc sched`: subagent token percentiles, a replay of
//! the stuck-agent detector over real main-session transcripts, and hook
//! timing. Strictly read-only on the transcripts. Prints numbers only.
//!
//! Run: `cargo build --release && cargo run --release --example sched_calibrate`
//! Optional args: `--same-cmd W,S --same-err W,S --ping-pong W,S` to override
//! the detector thresholds for the replay.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use agent_gc_core::chrono::{DateTime, Utc};
use agent_gc_core::engine::Engine;
use agent_gc_core::model::AgentKind;
use agent_gc_core::sched::journal::{record_from_post, Record};
use agent_gc_core::sched::lag::{call_from_pre, detect};
use agent_gc_core::sched::usage::{subagent_new_tokens, Cursor};
use agent_gc_core::sched::{SchedSettings, Status};
use serde_json::{json, Value};

const DAYS: u64 = 14;

fn pct(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i]
}

fn recent(p: &Path) -> bool {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map_or(false, |d| d < Duration::from_secs(DAYS * 86400))
}

fn jsonl_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map_or(false, |x| x == "jsonl") && p.is_file() {
                out.push(p);
            }
        }
    }
    out
}

struct Layout {
    mains: Vec<PathBuf>,
    subs: Vec<PathBuf>,
    slugs: usize,
}

fn scan(config_dirs: &[PathBuf]) -> Layout {
    let mut l = Layout {
        mains: vec![],
        subs: vec![],
        slugs: 0,
    };
    for cd in config_dirs {
        let Ok(rd) = fs::read_dir(cd.join("projects")) else {
            continue;
        };
        for slug in rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
            l.slugs += 1;
            l.mains.extend(jsonl_files(&slug));
            if let Ok(rd) = fs::read_dir(&slug) {
                for sess in rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
                    l.subs.extend(jsonl_files(&sess.join("subagents")));
                }
            }
        }
    }
    l
}

fn result_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|x| x.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

/// Main-session tool calls with their results, in order.
fn calls_of(path: &Path, since: DateTime<Utc>) -> Vec<(DateTime<Utc>, Value, Record)> {
    let Ok(text) = fs::read_to_string(path) else {
        return vec![];
    };
    let mut pending: HashMap<String, (DateTime<Utc>, Value)> = HashMap::new();
    let mut order: Vec<String> = vec![];
    let mut out = vec![];
    let _ = &mut order;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let ts = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<DateTime<Utc>>().ok());
        let Some(ts) = ts else { continue };
        let Some(items) = v.pointer("/message/content").and_then(Value::as_array) else {
            continue;
        };
        for it in items {
            match it.get("type").and_then(Value::as_str) {
                Some("tool_use") if ts >= since => {
                    let id = it["id"].as_str().unwrap_or("").to_string();
                    pending.insert(
                        id,
                        (
                            ts,
                            json!({"tool_name": it["name"], "tool_input": it["input"]}),
                        ),
                    );
                }
                Some("tool_result") => {
                    let id = it["tool_use_id"].as_str().unwrap_or("");
                    if let Some((cts, mut input)) = pending.remove(id) {
                        let err = it.get("is_error").and_then(Value::as_bool) == Some(true);
                        let txt = result_text(&it["content"]);
                        input["tool_response"] = json!({
                            "stdout": txt,
                            "stderr": if err { txt.clone() } else { String::new() },
                            "is_error": err,
                        });
                        if let Some(rec) = record_from_post(&input, cts) {
                            out.push((cts, input, rec));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

fn parse_pair(s: &str) -> (u32, u32) {
    let (a, b) = s.split_once(',').expect("W,S");
    (a.parse().unwrap(), b.parse().unwrap())
}

fn replay(mains: &[PathBuf], s: &SchedSettings, since: DateTime<Utc>) {
    // (session, day) -> (warned calls, stopped calls, warned episodes, stopped episodes)
    let mut per: BTreeMap<(usize, String), [u32; 4]> = BTreeMap::new();
    let mut total_calls = 0usize;
    for (si, p) in mains.iter().enumerate() {
        let calls = calls_of(p, since);
        total_calls += calls.len();
        let mut journal: Vec<Record> = vec![];
        let mut prev: Option<Status> = None;
        for (ts, input, rec) in calls {
            let call = call_from_pre(&input);
            let tail = &journal[journal.len().saturating_sub(50)..];
            let verdict = detect(tail, &call, s);
            let day = ts.format("%Y-%m-%d").to_string();
            let e = per.entry((si, day)).or_default();
            let st = verdict.map(|v| v.status);
            match st {
                Some(Status::Warned) => {
                    e[0] += 1;
                    if prev != Some(Status::Warned) {
                        e[2] += 1;
                    }
                }
                Some(Status::Stopped) => {
                    e[1] += 1;
                    if prev != Some(Status::Stopped) {
                        e[3] += 1;
                    }
                }
                _ => {}
            }
            prev = st;
            journal.push(rec);
        }
    }
    let sd = per.len().max(1) as f64;
    let sum = |i: usize| per.values().map(|e| e[i] as f64).sum::<f64>();
    println!(
        "replay same_cmd={:?} same_err={:?} ping_pong={:?}: {} calls, {} active session-days",
        s.same_cmd,
        s.same_err,
        s.ping_pong,
        total_calls,
        per.len()
    );
    println!(
        "  warned: {} calls / {} episodes -> {:.3} episodes per session-day",
        sum(0),
        sum(2),
        sum(2) / sd
    );
    println!(
        "  stopped: {} calls / {} episodes -> {:.3} episodes per session-day ({:.3} calls)",
        sum(1),
        sum(3),
        sum(3) / sd,
        sum(1) / sd
    );
    let days: std::collections::BTreeSet<&String> = per.keys().map(|(_, d)| d).collect();
    println!(
        "  per calendar day ({} days): warned {:.2} episodes, stopped {:.2} episodes",
        days.len(),
        sum(2) / days.len().max(1) as f64,
        sum(3) / days.len().max(1) as f64
    );
}

fn run_hook(bin: &Path, data: &Path, stdin: &str) -> Duration {
    let t = Instant::now();
    let mut c = Command::new(bin)
        .args(["sched", "--hook", "pre"])
        .env("AGENT_GC_DATA_DIR", data)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    c.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    c.wait().unwrap();
    t.elapsed()
}

fn fresh_dir(tag: &str, n: usize) -> PathBuf {
    let d = std::env::temp_dir().join(format!("agc-calib-{tag}-{}-{n}", std::process::id()));
    fs::create_dir_all(&d).unwrap();
    fs::write(d.join("settings.json"), r#"{"sched":{"enabled":true}}"#).unwrap();
    d
}

fn report(name: &str, mut ms: Vec<f64>) {
    ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let q = |p: f64| ms[((ms.len() - 1) as f64 * p).round() as usize];
    println!(
        "{name}: n={} p50={:.1} ms p95={:.1} ms max={:.1} ms",
        ms.len(),
        q(0.5),
        q(0.95),
        ms[ms.len() - 1]
    );
}

fn main() -> anyhow::Result<()> {
    let mut s = SchedSettings::default();
    let args: Vec<String> = std::env::args().collect();
    for w in args.windows(2) {
        match w[0].as_str() {
            "--same-cmd" => s.same_cmd = parse_pair(&w[1]),
            "--same-err" => s.same_err = parse_pair(&w[1]),
            "--ping-pong" => s.ping_pong = parse_pair(&w[1]),
            _ => {}
        }
    }
    let engine = Engine::system()?;
    let dirs: Vec<PathBuf> = engine
        .installs()
        .into_iter()
        .filter(|(_, i)| i.agent == AgentKind::Claude)
        .map(|(_, i)| i.config_dir)
        .collect();
    let l = scan(&dirs);
    let since = Utc::now() - agent_gc_core::chrono::Duration::days(DAYS as i64);
    println!(
        "installs: {}, project slugs: {}, main transcripts: {}, subagent transcripts: {}",
        dirs.len(),
        l.slugs,
        l.mains.len(),
        l.subs.len()
    );

    // (a) subagent "new" tokens over the whole file
    let mut totals: Vec<u64> = vec![];
    let mut big = 0;
    for p in l.subs.iter().filter(|p| recent(p)) {
        if fs::metadata(p).map_or(0, |m| m.len()) > 256 * 1024 {
            big += 1;
        }
        let mut cur = Cursor {
            len_seen: 1, // not a "first call": read from the start, not the tail
            ..Cursor::default()
        };
        let mut acc = 0;
        subagent_new_tokens(p, &mut cur, &mut acc);
        if acc > 0 {
            totals.push(acc);
        }
    }
    totals.sort();
    println!(
        "subagent new tokens (modified within {DAYS} d): n={} ({big} files > 256 KB) p50={} p75={} p95={} max={}",
        totals.len(),
        pct(&totals, 0.5),
        pct(&totals, 0.75),
        pct(&totals, 0.95),
        totals.last().copied().unwrap_or(0)
    );

    // (b) detector replay
    let recent_mains: Vec<PathBuf> = l.mains.iter().filter(|p| recent(p)).cloned().collect();
    println!(
        "main transcripts modified within {DAYS} d: {}",
        recent_mains.len()
    );
    replay(&recent_mains, &s, since);

    // (c) hook timing on the largest main transcript
    let Some(big_t) = l
        .mains
        .iter()
        .max_by_key(|p| fs::metadata(p).map_or(0, |m| m.len()))
    else {
        return Ok(());
    };
    let size = fs::metadata(big_t)?.len();
    println!("largest main transcript: {} KB", size / 1024);
    let bin = std::env::current_exe()?
        .ancestors()
        .nth(2)
        .map(|t| t.join("agent-gc"))
        .unwrap();
    anyhow::ensure!(bin.is_file(), "build the release binary first: {bin:?}");
    let stdin = json!({
        "session_id": "calib-session",
        "transcript_path": big_t,
        "cwd": "/",
        "permission_mode": "default",
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": "echo calibrate"},
        "tool_use_id": "toolu_calib",
    })
    .to_string();
    let mut cold = vec![];
    for i in 0..20 {
        let d = fresh_dir("cold", i);
        cold.push(run_hook(&bin, &d, &stdin).as_secs_f64() * 1e3);
        let _ = fs::remove_dir_all(d);
    }
    report("hook pre cold (fresh data dir)", cold);
    let d = fresh_dir("warm", 0);
    run_hook(&bin, &d, &stdin); // primes the cursor; not counted
    let warm: Vec<f64> = (0..200)
        .map(|_| run_hook(&bin, &d, &stdin).as_secs_f64() * 1e3)
        .collect();
    report("hook pre warm (same data dir)", warm);
    let _ = fs::remove_dir_all(d);
    Ok(())
}
