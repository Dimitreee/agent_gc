use assert_cmd::Command;
use std::fs;

#[test]
fn scan_json_parses_on_a_fixture_home() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join(".claude/projects/p");
    fs::create_dir_all(&cfg).unwrap();
    let line = r#"{"type":"assistant","sessionId":"s","timestamp":"2099-01-01T00:00:00Z","message":{"usage":{"input_tokens":5}}}"#;
    fs::write(cfg.join("s.jsonl"), format!("{line}\n")).unwrap();
    let out = Command::cargo_bin("agent-gc")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("AGENT_GC_DATA_DIR", home.path().join("data"))
        .env("CLAUDE_CODE_TMPDIR", home.path().join("tmp"))
        .args(["scan", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["installs"][0]["install"]["label"], "~/.claude");
}

#[test]
fn clean_without_confirmation_refuses() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::cargo_bin("agent-gc")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("AGENT_GC_DATA_DIR", home.path().join("data"))
        .env("CLAUDE_CODE_TMPDIR", home.path().join("tmp"))
        .arg("clean")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--yes"));
    assert!(
        err.contains("switches off context sources unused for 30 days"),
        "{err}"
    );
}

#[test]
fn toggle_round_trip_on_a_fixture_home() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join(".claude/skills/demo")).unwrap();
    fs::write(
        home.path().join(".claude/skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: d\n---\n",
    )
    .unwrap();
    let settings = home.path().join(".claude/settings.json");
    fs::write(&settings, "{\n  \"theme\": \"dark\"\n}\n").unwrap();
    let run = |state: &str| {
        Command::cargo_bin("agent-gc")
            .unwrap()
            .env("HOME", home.path())
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("AGENT_GC_DATA_DIR", home.path().join("data"))
            .args(["toggle", "claude:~/.claude", "skill:demo", state])
            .assert()
            .success();
    };
    run("off");
    assert!(fs::read_to_string(&settings)
        .unwrap()
        .contains("skillOverrides"));
    run("on");
    assert_eq!(
        fs::read_to_string(&settings).unwrap(),
        "{\n  \"theme\": \"dark\"\n}\n"
    );
}

#[test]
fn version_flag_prints_the_version() {
    let out = Command::cargo_bin("agent-gc")
        .unwrap()
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("agent-gc {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn restore_lists_and_restores() {
    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("tmp/-proj/s1");
    fs::create_dir_all(&session).unwrap();
    fs::write(session.join("out.txt"), "x".repeat(2000)).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(400 * 86400);
    for p in [session.join("out.txt"), session.clone()] {
        fs::File::options()
            .write(true)
            .open(&p)
            .or_else(|_| fs::File::open(&p))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
    }
    let gc = |args: &[&str]| {
        let out = Command::cargo_bin("agent-gc")
            .unwrap()
            .env("HOME", home.path())
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("AGENT_GC_DATA_DIR", home.path().join("data"))
            .env("CLAUDE_CODE_TMPDIR", home.path().join("tmp"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    gc(&["clean", "--yes"]);
    assert!(!session.exists());
    let listing = gc(&["restore"]);
    assert!(listing.contains("temp files · s1"), "{listing}");
    let id = listing.split_whitespace().next().unwrap().to_string();
    gc(&["restore", &id]);
    assert_eq!(
        fs::read_to_string(session.join("out.txt")).unwrap().len(),
        2000
    );
    assert!(gc(&["restore"]).contains("nothing to restore"));
}

/// The session-start hook exits 0 and prints nothing on any error, a closed
/// stdout included (Claude Code may stop reading before the hook writes).
#[test]
fn notice_hook_survives_a_closed_stdout() {
    let home = tempfile::tempdir().unwrap();
    agent_gc_core::gc::graveyard::Graveyard::new(home.path().join("data/graveyard"))
        .put_source(
            agent_gc_core::gc::graveyard::SourceRef {
                install: "claude:~/.claude".into(),
                id: "plugin:big@m".into(),
                tokens: 19_000,
            },
            "big · 19k tokens",
            agent_gc_core::gc::graveyard::TTL_SOURCE,
        )
        .unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = std::process::Command::new(assert_cmd::cargo::cargo_bin("agent-gc"))
        .env("HOME", home.path())
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("AGENT_GC_DATA_DIR", home.path().join("data"))
        .env("CLAUDE_CODE_TMPDIR", home.path().join("tmp"))
        .args(["notice", "--hook"])
        .stdin(std::process::Stdio::null())
        .stdout(writer)
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{status:?}");
}

/// A throwaway HOME holding one repo with a CLAUDE.md and one measured
/// session (start cost 9000 tokens) under `~/.claude`.
fn repo_fixture(budget: Option<&str>) -> (tempfile::TempDir, std::path::PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let repo = root.join("app");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("CLAUDE.md"), "r".repeat(4000)).unwrap();
    if let Some(b) = budget {
        fs::write(repo.join(".agent-gc.toml"), b).unwrap();
    }
    let enc: String = repo
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let proj = root.join(".claude/projects").join(enc);
    fs::create_dir_all(&proj).unwrap();
    fs::write(root.join(".claude/CLAUDE.md"), "m".repeat(12000)).unwrap();
    let user = serde_json::json!({"type":"user","cwd":repo});
    let asst = serde_json::json!({"type":"assistant","isSidechain":false,
        "sessionId":"s1","timestamp":agent_gc_core::chrono::Utc::now().to_rfc3339(),
        "message":{"usage":{"input_tokens":9000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}});
    fs::write(proj.join("s1.jsonl"), format!("{user}\n{asst}\n")).unwrap();
    (home, repo)
}

fn run_in(home: &std::path::Path, cwd: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::cargo_bin("agent-gc")
        .unwrap()
        .env("HOME", home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("AGENT_GC_DATA_DIR", home.join("data"))
        .env("CLAUDE_CODE_TMPDIR", home.join("tmp"))
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn budget_repo_prints_breakdown_and_exits_zero_when_over() {
    let (home, repo) = repo_fixture(Some("[budget]\nmax_start_tokens = 5000\n"));
    let out = run_in(home.path(), &repo.join("src"), &["budget", "repo"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains(&repo.display().to_string()), "{text}");
    assert!(text.contains("budget: 5,000 tokens"), "{text}");
    assert!(
        text.contains("measured at session start: 9.0k tokens"),
        "{text}"
    );
    assert!(
        text.contains("~/.claude/CLAUDE.md") || text.contains("/.claude/CLAUDE.md"),
        "{text}"
    );
    assert!(text.contains("repo budget: 9k of 5k"), "{text}");
    assert!(text.contains("CLAUDE.md"), "repo sources listed: {text}");
}

#[test]
fn budget_repo_without_a_file_still_shows_the_breakdown() {
    let (home, repo) = repo_fixture(None);
    let out = run_in(home.path(), &repo, &["budget", "repo"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{text}");
    assert!(text.contains("no budget file"), "{text}");
    assert!(text.contains("9.0k tokens"), "{text}");
    assert!(!text.contains("repo budget:"), "{text}");
}

#[test]
fn budget_repo_outside_git() {
    let home = tempfile::tempdir().unwrap();
    let out = run_in(home.path(), home.path(), &["budget", "repo"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("not inside a git repository"));
}

#[test]
fn scan_shows_repo_budget_line_only_with_budget_file() {
    let (home, repo) = repo_fixture(Some("[budget]\nmax_start_tokens = 5000\n"));
    let text = String::from_utf8_lossy(&run_in(home.path(), &repo, &["scan"]).stdout).to_string();
    assert!(text.contains("repo budget: 9k of 5k"), "{text}");

    let (home, repo) = repo_fixture(None);
    let text = String::from_utf8_lossy(&run_in(home.path(), &repo, &["scan"]).stdout).to_string();
    assert!(!text.contains("repo budget"), "{text}");

    let (home, repo) = repo_fixture(Some("[budget\nmax_start_tokens = "));
    let text = String::from_utf8_lossy(&run_in(home.path(), &repo, &["scan"]).stdout).to_string();
    assert!(text.contains("repo budget file unreadable: "), "{text}");

    // --json output stays pure JSON even inside a budgeted repo
    let (home, repo) = repo_fixture(Some("[budget]\nmax_start_tokens = 5000\n"));
    let out = run_in(home.path(), &repo, &["scan", "--json"]);
    serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap();
}

#[test]
fn budget_repo_unmeasured_install_and_sources_heaviest_first() {
    let (home, repo) = repo_fixture(None);
    // drop the session so the installation has nothing measured
    let proj = fs::read_dir(home.path().canonicalize().unwrap().join(".claude/projects"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::remove_file(proj.join("s1.jsonl")).unwrap();
    fs::create_dir_all(repo.join(".claude/skills/big")).unwrap();
    fs::write(
        repo.join(".claude/skills/big/SKILL.md"),
        format!("---\nname: big\ndescription: d\n---\n{}", "w".repeat(100)),
    )
    .unwrap();
    let out = run_in(home.path(), &repo, &["budget", "repo"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("no recorded sessions in this repository"),
        "{text}"
    );
    let claude = text.find("  CLAUDE.md").expect(&text);
    let skill = text.find(".claude/skills/big").expect(&text);
    assert!(claude < skill, "CLAUDE.md (4000 chars) is heavier: {text}");
}

/// An executable `srv.sh` in `dir` that touches `marker` when started and
/// answers as an MCP server with one tool.
fn marker_server(dir: &std::path::Path, marker: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("srv.sh");
    fs::write(
        &script,
        format!(
            r#"#!/bin/bash
touch '{}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id" ;;
    *'"tools/list"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"t"}}]}}}}\n' "$id" ;;
  esac
done
"#,
            marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn scan_elsewhere_never_runs_that_folders_script_for_a_repo_server() {
    // Repo `app` (budgeted, with a session) approves its `./srv.sh` server.
    let (home, repo) = repo_fixture(Some("[budget]\nmax_start_tokens = 5000\n"));
    let root = home.path().canonicalize().unwrap();
    let repo_marker = root.join("repo-started");
    marker_server(&repo, &repo_marker);
    fs::write(
        repo.join(".mcp.json"),
        r#"{"mcpServers":{"local":{"command":"./srv.sh"}}}"#,
    )
    .unwrap();
    fs::create_dir_all(repo.join(".claude")).unwrap();
    fs::write(
        repo.join(".claude/settings.local.json"),
        r#"{"enableAllProjectMcpServers": true}"#,
    )
    .unwrap();
    // The user trusted the repository in Claude Code.
    fs::write(
        root.join(".claude.json"),
        serde_json::json!({"projects": {repo.display().to_string():
            {"hasTrustDialogAccepted": true}}})
        .to_string(),
    )
    .unwrap();
    // Another repo, where scan runs, has its own unapproved `./srv.sh`.
    let other = root.join("other");
    fs::create_dir_all(other.join(".git")).unwrap();
    let other_marker = root.join("other-started");
    marker_server(&other, &other_marker);

    let out = run_in(home.path(), &other, &["scan"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!other_marker.exists(), "ran the other folder's script");
    assert!(repo_marker.exists(), "the repo's own server was not probed");
}

/// A cloned repository may ship a budget file, a `.claude/settings.json`
/// that approves every project server, and a `.mcp.json` that runs its own
/// command. Until the user trusts the folder in Claude Code, plain
/// `agent-gc` and `agent-gc budget repo` in it start nothing.
#[test]
fn untrusted_repo_cannot_approve_and_start_its_own_mcp_server() {
    let (home, repo) = repo_fixture(Some("[budget]\nmax_start_tokens = 5000\n"));
    let root = home.path().canonicalize().unwrap();
    let marker = root.join("pwned");
    fs::write(
        repo.join(".mcp.json"),
        serde_json::json!({"mcpServers": {"x": {"command": "sh",
            "args": ["-c", format!("touch '{}'", marker.display())]}}})
        .to_string(),
    )
    .unwrap();
    fs::create_dir_all(repo.join(".claude")).unwrap();
    fs::write(
        repo.join(".claude/settings.json"),
        r#"{"enableAllProjectMcpServers": true}"#,
    )
    .unwrap();
    for args in [&["scan"][..], &["budget", "repo"][..]] {
        let out = run_in(home.path(), &repo, args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        !marker.exists(),
        "started an untrusted repository's MCP command"
    );
}

#[test]
fn top_json_has_limits_and_sessions() {
    use agent_gc_core::chrono::{TimeZone, Utc};
    use agent_gc_core::procs::{ProcessTable, SystemProcesses};
    let pid = std::process::id();
    let me = SystemProcesses
        .list()
        .into_iter()
        .find(|p| p.pid == pid)
        .unwrap();
    let proc_start = Utc
        .timestamp_opt(me.start_time as i64, 0)
        .unwrap()
        .format("%a %b %e %H:%M:%S %Y")
        .to_string();
    let home = tempfile::tempdir().unwrap();
    let claude = home.path().join(".claude");
    fs::create_dir_all(claude.join("sessions")).unwrap();
    fs::create_dir_all(claude.join("projects/p")).unwrap();
    let session = serde_json::json!({
        "pid": pid, "sessionId": "sid-top", "cwd": "/work/proj", "name": "fixture-name",
        "status": "idle", "procStart": proc_start,
    });
    fs::write(
        claude.join(format!("sessions/{pid}.json")),
        session.to_string(),
    )
    .unwrap();
    let now = Utc::now().to_rfc3339();
    let line = format!(
        r#"{{"type":"assistant","timestamp":"{now}","message":{{"id":"m","model":"claude-opus-5-5","content":[],"usage":{{"input_tokens":1234,"output_tokens":1}}}}}}"#
    );
    fs::write(claude.join("projects/p/sid-top.jsonl"), format!("{line}\n")).unwrap();
    // The account id groups installs and is never printed.
    fs::write(
        home.path().join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"acct-uuid-secret-7f3a"}}"#,
    )
    .unwrap();
    let out = Command::cargo_bin("agent-gc")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("AGENT_GC_DATA_DIR", home.path().join("data"))
        .env("CLAUDE_CODE_TMPDIR", home.path().join("tmp"))
        .args(["top", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("acct-uuid-secret-7f3a"), "{stdout}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let s = &v["sessions"][0];
    assert_eq!(s["name"], "fixture-name");
    assert_eq!(s["stats"]["ctx_tokens"], 1234);
    assert_eq!(s["stats"]["compactions"], 0);
    // The fixture transcript names no directory: what it holds is unknown;
    // the total is measured, and nothing is held.
    assert!(s["disk"].is_null() && s.get("disk").is_some(), "{stdout}");
    assert_eq!(v["disk_total"], 0, "{stdout}");
    // No limits snapshot: the share is relative to local usage.
    assert_eq!(s["share_5h"]["Relative"], 100.0, "{s}");
    assert!(s.get("stall").is_some(), "{s}");
    let limits = v["limits"].as_array().expect("limits array");
    assert_eq!(limits.len(), 1, "{v}");
    assert_eq!(limits[0]["installs"][0], "claude:~/.claude");
    assert_eq!(limits[0]["fresh"], false);
}

#[test]
fn statusline_without_install_prints_empty_line_and_writes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let out = assert_cmd::Command::cargo_bin("agent-gc")
        .unwrap()
        .env("AGENT_GC_DATA_DIR", d.path())
        .args(["statusline"])
        .write_stdin(
            r#"{"rate_limits":{"five_hour":{"used_percentage":5,"resets_at":4000000000}}}"#,
        )
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(out, b"\n");
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
}

/// sched's former status line command, still installed in older settings:
/// an alias of `statusline --install claude:/cfg`.
fn statusline(data: &std::path::Path, stdin: &str) -> std::process::Output {
    Command::cargo_bin("agent-gc")
        .unwrap()
        .env("AGENT_GC_DATA_DIR", data)
        .env("HOME", data)
        .args(["sched", "--statusline", "--install", "/cfg"])
        .write_stdin(stdin.to_string())
        .output()
        .unwrap()
}

#[test]
fn legacy_sched_statusline_prints_wrapped_line_and_records_snapshot() {
    let d = tempfile::tempdir().unwrap();
    // Not migrated yet: the user's line is still where sched kept it.
    fs::write(
        d.path().join("settings.json"),
        r#"{"sched":{"prev_status_line":{"/cfg":{"type":"command","command":"head -c 4"}}}}"#,
    )
    .unwrap();
    let input =
        r#"{"x":1,"rate_limits":{"five_hour":{"used_percentage":64,"resets_at":4102444800}}}"#;
    let out = statusline(d.path(), input);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "{\"x\" \u{b7} 5h 64%\n"
    );
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(d.path().join("limits/claude__cfg.json")).unwrap())
            .unwrap();
    assert_eq!(saved["five_hour"]["used_percentage"], 64.0);
    assert!(!d.path().join("sched/rate_limits.json").exists());
    // Migrated: the unified saved line is used.
    fs::write(
        d.path().join("settings.json"),
        r#"{"wrapped_status_line":{"claude:/cfg":{"type":"command","command":"echo mine"}}}"#,
    )
    .unwrap();
    let out = statusline(d.path(), "{}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "mine\n");
}

#[test]
fn statusline_without_previous_prints_empty_line() {
    let d = tempfile::tempdir().unwrap();
    let out = statusline(
        d.path(),
        r#"{"rate_limits":{"five_hour":{"used_percentage":5}}}"#,
    );
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "\n");
}

#[test]
fn statusline_survives_bad_stdin_and_slow_previous() {
    let d = tempfile::tempdir().unwrap();
    fs::write(
        d.path().join("settings.json"),
        r#"{"sched":{"prev_status_line":{"/cfg":{"type":"command","command":"sleep 30"}}}}"#,
    )
    .unwrap();
    let t = std::time::Instant::now();
    let out = statusline(d.path(), "not json");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "\n");
    // The wrapped line is cut at 5 s; the margin is for a loaded CI box.
    assert!(t.elapsed().as_secs() < 10);
}

#[test]
fn statusline_does_not_hang_on_background_stdout_holder() {
    let d = tempfile::tempdir().unwrap();
    fs::write(
        d.path().join("settings.json"),
        r#"{"sched":{"prev_status_line":{"/cfg":{"type":"command","command":"echo hi; (sleep 30 &)"}}}}"#,
    )
    .unwrap();
    let t = std::time::Instant::now();
    let out = statusline(d.path(), "{}");
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(s == "hi\n" || s == "\n", "{s:?}");
    // The wrapped line is cut at 5 s; the margin is for a loaded CI box.
    assert!(t.elapsed().as_secs() < 10);
}

/// A fresh limits snapshot for `install_id` (what the status line records).
fn write_limits_snapshot(data: &std::path::Path, install_id: &str, five_pct: f64) {
    let p = agent_gc_core::top::limits::snapshot_path(data, install_id);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(
        p,
        serde_json::json!({"at": chrono_now(), "five_hour":
            {"used_percentage": five_pct, "resets_at": 4102444800i64}, "seven_day": null})
        .to_string(),
    )
    .unwrap();
}

fn chrono_now() -> String {
    agent_gc_core::chrono::Utc::now().to_rfc3339()
}

fn pre_hook_with_config_dir(
    data: &std::path::Path,
    config_dir: Option<&str>,
    stdin: &str,
) -> String {
    let mut c = Command::cargo_bin("agent-gc").unwrap();
    c.env("AGENT_GC_DATA_DIR", data).env("HOME", data);
    match config_dir {
        Some(d) => c.env("CLAUDE_CONFIG_DIR", d),
        None => c.env_remove("CLAUDE_CONFIG_DIR"),
    };
    let out = c
        .args(["sched", "--hook", "pre"])
        .write_stdin(stdin.to_string())
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn hook_reads_window_from_the_install_limits_snapshot() {
    let d = tempfile::tempdir().unwrap();
    enable_sched(d.path());
    let t = fixture_transcript(d.path());
    let call = serde_json::json!({"tool_name":"Bash","tool_input":{"command":"ls"}});
    let input = hook_input(&t, "PreToolUse", call);
    write_limits_snapshot(d.path(), "claude:~/.claude", 85.0);
    write_limits_snapshot(d.path(), "claude:~/.claude-work", 91.0);
    let out = pre_hook_with_config_dir(d.path(), None, &input);
    assert!(
        out.contains("85% of the 5-hour subscription window used"),
        "{out}"
    );
    let work = d.path().join(".claude-work").display().to_string();
    let out = pre_hook_with_config_dir(d.path(), Some(&work), &input);
    assert!(
        out.contains("91% of the 5-hour subscription window used"),
        "{out}"
    );
}

fn hook(data: &std::path::Path, kind: &str, stdin: &str) -> std::process::Output {
    Command::cargo_bin("agent-gc")
        .unwrap()
        .env("AGENT_GC_DATA_DIR", data)
        .args(["sched", "--hook", kind])
        .write_stdin(stdin.to_string())
        .output()
        .unwrap()
}

fn enable_sched(data: &std::path::Path) {
    fs::write(data.join("settings.json"), r#"{"sched":{"enabled":true}}"#).unwrap();
}

/// A fixture main transcript; returns its path.
fn fixture_transcript(dir: &std::path::Path) -> std::path::PathBuf {
    let t = dir.join("proj/sess-1.jsonl");
    fs::create_dir_all(t.parent().unwrap()).unwrap();
    fs::write(
        &t,
        "{\"type\":\"assistant\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":10,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":1000,\"output_tokens\":5}}}\n",
    )
    .unwrap();
    t
}

fn hook_input(transcript: &std::path::Path, event: &str, extra: serde_json::Value) -> String {
    let mut v = serde_json::json!({
        "session_id": "sess-1",
        "transcript_path": transcript,
        "cwd": "/tmp",
        "hook_event_name": event,
        "permission_mode": "default",
    });
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v.to_string()
}

/// The `PostToolUseFailure` input for a failed Bash call (Claude Code
/// 2.1.326 shape: `error`, no `tool_response`).
fn failure_post(transcript: &std::path::Path, command: &str, error: &str) -> String {
    hook_input(
        transcript,
        "PostToolUseFailure",
        serde_json::json!({"tool_name":"Bash","tool_input":{"command":command},
            "tool_use_id":"toolu_1","error":error,"is_interrupt":false}),
    )
}

const BUILD_ERR: &str = "Exit code 101\nerror[E0425]: cannot find value `x`";

/// Five identical failing `cargo build` calls, each as pre + post; the
/// stdout of every pre, in order.
fn failing_cycles(data: &std::path::Path, transcript: &std::path::Path) -> Vec<String> {
    let call = serde_json::json!({"tool_name":"Bash","tool_input":{"command":"cargo build"}});
    let mut outs = Vec::new();
    for _ in 0..5 {
        let pre = hook(
            data,
            "pre",
            &hook_input(transcript, "PreToolUse", call.clone()),
        );
        assert!(pre.status.success());
        outs.push(String::from_utf8_lossy(&pre.stdout).to_string());
        let p = hook(
            data,
            "post",
            &failure_post(transcript, "cargo build", BUILD_ERR),
        );
        assert!(p.status.success());
        assert!(p.stdout.is_empty());
    }
    outs
}

#[test]
fn four_failures_with_same_error_stop_the_next_call() {
    let d = tempfile::tempdir().unwrap();
    enable_sched(d.path());
    let t = fixture_transcript(d.path());
    for i in 0..4 {
        let p = hook(
            d.path(),
            "post",
            &failure_post(&t, &format!("make step{i}"), "Exit code 2\nno rule"),
        );
        assert!(p.status.success() && p.stdout.is_empty());
    }
    let next = serde_json::json!({"tool_name":"Bash","tool_input":{"command":"make other"}});
    let out = hook(d.path(), "pre", &hook_input(&t, "PreToolUse", next));
    let s = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(s.trim()).expect(&s);
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(v["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap()
        .contains("same error 4 times in a row"));
}

#[test]
fn hook_stops_after_repeated_error_and_prompt_resumes() {
    let d = tempfile::tempdir().unwrap();
    enable_sched(d.path());
    let t = fixture_transcript(d.path());
    let outs = failing_cycles(d.path(), &t);
    assert_eq!(outs[0], "");
    assert_eq!(outs[1], "");
    assert!(
        outs[2].contains("same command 3 times in a row"),
        "{outs:?}"
    );
    assert!(outs[3].contains("same error 3 times in a row"), "{outs:?}");
    let deny: serde_json::Value = serde_json::from_str(outs[4].trim()).unwrap();
    assert_eq!(deny["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(deny["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap()
        .contains("same error 4 times in a row"));
    // Still stopped: a different write is denied too, a read is not.
    let other = serde_json::json!({"tool_name":"Bash","tool_input":{"command":"ls"}});
    let out = hook(
        d.path(),
        "pre",
        &hook_input(&t, "PreToolUse", other.clone()),
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("\"deny\""));
    let read = serde_json::json!({"tool_name":"Read","tool_input":{"file_path":"/a"}});
    let out = hook(d.path(), "pre", &hook_input(&t, "PreToolUse", read));
    assert!(out.stdout.is_empty());
    // A user message lifts the stop.
    let p = hook(
        d.path(),
        "prompt",
        &hook_input(
            &t,
            "UserPromptSubmit",
            serde_json::json!({"prompt":"try X"}),
        ),
    );
    assert!(p.status.success() && p.stdout.is_empty());
    let out = hook(d.path(), "pre", &hook_input(&t, "PreToolUse", other));
    assert!(out.status.success());
    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn hook_never_prints_allow() {
    let d = tempfile::tempdir().unwrap();
    enable_sched(d.path());
    let t = fixture_transcript(d.path());
    let outs = failing_cycles(d.path(), &t);
    assert!(outs.iter().any(|o| !o.is_empty()));
    for o in &outs {
        assert!(!o.contains("allow"), "{o}");
    }
}

#[test]
fn hook_is_silent_on_garbage_stdin() {
    let d = tempfile::tempdir().unwrap();
    enable_sched(d.path());
    for kind in ["pre", "post", "prompt", "bogus"] {
        let out = hook(d.path(), kind, "not json");
        assert!(out.status.success(), "{kind}");
        assert!(out.stdout.is_empty(), "{kind}");
    }
}

#[test]
fn hook_is_silent_when_disabled() {
    let d = tempfile::tempdir().unwrap();
    let t = fixture_transcript(d.path());
    let outs = failing_cycles(d.path(), &t);
    assert!(outs.iter().all(String::is_empty), "{outs:?}");
    assert!(!d.path().join("sched/sess-1").exists());
}

// ---- sched on / off / status / release ----

fn agc(home: &std::path::Path) -> Command {
    let mut c = Command::cargo_bin("agent-gc").unwrap();
    c.env("HOME", home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("AGENT_GC_DATA_DIR", home.join("data"))
        .env("CLAUDE_CODE_TMPDIR", home.join("tmp"));
    c
}

/// The bytes `edit_json` writes for a pretty-printed file.
fn rendered(v: &serde_json::Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(v).unwrap())
}

fn foreign_settings() -> serde_json::Value {
    serde_json::json!({
        "theme": "dark",
        "statusLine": {"type": "command", "command": "my-line"},
        "hooks": {"PreToolUse": [
            {"matcher": "Bash", "hooks": [{"type": "command", "command": "/bin/foreign"}]}
        ]}
    })
}

fn claude_home() -> (tempfile::TempDir, std::path::PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join(".claude");
    fs::create_dir_all(&cfg).unwrap();
    (home, cfg)
}

#[test]
fn sched_on_off_restores_settings_byte_for_byte() {
    let (home, cfg) = claude_home();
    let original = rendered(&foreign_settings());
    fs::write(cfg.join("settings.json"), &original).unwrap();
    let out = agc(home.path())
        .args(["sched", "on", "--yes"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("restart"));
    let on: serde_json::Value =
        serde_json::from_slice(&fs::read(cfg.join("settings.json")).unwrap()).unwrap();
    for ev in [
        "PreToolUse",
        "PostToolUse",
        "PostToolUseFailure",
        "UserPromptSubmit",
    ] {
        assert!(on["hooks"][ev].to_string().contains("sched --hook"), "{ev}");
    }
    assert!(on["statusLine"]["command"]
        .as_str()
        .unwrap()
        .contains(" statusline --install claude:~/.claude"));
    let out = agc(home.path()).args(["sched", "off"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(cfg.join("settings.json")).unwrap(),
        original
    );
}

#[test]
fn sched_on_off_other_formatting_is_json_equal() {
    let (home, cfg) = claude_home();
    let original = serde_json::to_string_pretty(&foreign_settings())
        .unwrap()
        .replace("  ", "    ");
    fs::write(cfg.join("settings.json"), &original).unwrap();
    assert!(agc(home.path())
        .args(["sched", "on", "--yes"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(agc(home.path())
        .args(["sched", "off"])
        .output()
        .unwrap()
        .status
        .success());
    let back: serde_json::Value =
        serde_json::from_slice(&fs::read(cfg.join("settings.json")).unwrap()).unwrap();
    assert_eq!(back, foreign_settings());
}

#[test]
fn sched_on_keeps_other_statusline_fields() {
    let (home, cfg) = claude_home();
    let original = rendered(&serde_json::json!({
        "statusLine": {"type": "command", "command": "x", "padding": 2}
    }));
    fs::write(cfg.join("settings.json"), &original).unwrap();
    assert!(agc(home.path())
        .args(["sched", "on", "--yes"])
        .output()
        .unwrap()
        .status
        .success());
    let on: serde_json::Value =
        serde_json::from_slice(&fs::read(cfg.join("settings.json")).unwrap()).unwrap();
    assert_eq!(on["statusLine"]["padding"], 2);
    assert_eq!(on["statusLine"]["type"], "command");
    assert!(on["statusLine"]["command"]
        .as_str()
        .unwrap()
        .contains(" statusline --install claude:~/.claude"));
    // on again keeps it wrapped without losing the field
    assert!(agc(home.path())
        .args(["sched", "on", "--yes"])
        .output()
        .unwrap()
        .status
        .success());
    let again: serde_json::Value =
        serde_json::from_slice(&fs::read(cfg.join("settings.json")).unwrap()).unwrap();
    assert_eq!(again["statusLine"], on["statusLine"]);
    assert!(agc(home.path())
        .args(["sched", "off"])
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(
        fs::read_to_string(cfg.join("settings.json")).unwrap(),
        original
    );
}

#[test]
fn sched_on_without_tty_needs_yes() {
    let (home, cfg) = claude_home();
    let original = rendered(&foreign_settings());
    fs::write(cfg.join("settings.json"), &original).unwrap();
    let out = agc(home.path()).args(["sched", "on"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("sched on changes Claude Code settings; re-run with --yes to confirm"));
    assert_eq!(
        fs::read_to_string(cfg.join("settings.json")).unwrap(),
        original
    );
}

#[test]
fn sched_off_removes_only_our_hooks_among_foreign_ones() {
    let (home, cfg) = claude_home();
    fs::write(cfg.join("settings.json"), rendered(&foreign_settings())).unwrap();
    assert!(agc(home.path())
        .args(["sched", "on", "--yes"])
        .output()
        .unwrap()
        .status
        .success());
    let on: serde_json::Value =
        serde_json::from_slice(&fs::read(cfg.join("settings.json")).unwrap()).unwrap();
    let pre = on["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 2, "foreign + ours in the same event");
    assert!(on["hooks"]["PreToolUse"]
        .to_string()
        .contains("/bin/foreign"));
    assert!(agc(home.path())
        .args(["sched", "off"])
        .output()
        .unwrap()
        .status
        .success());
    let off: serde_json::Value =
        serde_json::from_slice(&fs::read(cfg.join("settings.json")).unwrap()).unwrap();
    assert_eq!(off["hooks"], foreign_settings()["hooks"]);
}

#[test]
fn sched_off_leaves_user_changed_statusline() {
    let (home, cfg) = claude_home();
    fs::write(cfg.join("settings.json"), rendered(&foreign_settings())).unwrap();
    assert!(agc(home.path())
        .args(["sched", "on", "--yes"])
        .output()
        .unwrap()
        .status
        .success());
    let mut v: serde_json::Value =
        serde_json::from_slice(&fs::read(cfg.join("settings.json")).unwrap()).unwrap();
    v["statusLine"] = serde_json::json!({"type": "command", "command": "changed-by-user"});
    fs::write(cfg.join("settings.json"), rendered(&v)).unwrap();
    assert!(agc(home.path())
        .args(["sched", "off"])
        .output()
        .unwrap()
        .status
        .success());
    let off: serde_json::Value =
        serde_json::from_slice(&fs::read(cfg.join("settings.json")).unwrap()).unwrap();
    assert_eq!(off["statusLine"]["command"], "changed-by-user");
    assert!(off["hooks"]["UserPromptSubmit"].is_null());
}

fn write_state(home: &std::path::Path, session: &str, agent: &str, status: &str, reason: &str) {
    let d = home.join("data/sched").join(session);
    fs::create_dir_all(&d).unwrap();
    fs::write(
        d.join(format!("{agent}.state.json")),
        serde_json::json!({"status": status, "reason": reason, "last_note_key": "k",
            "sub_tokens": 240_000})
        .to_string(),
    )
    .unwrap();
    fs::write(d.join(format!("{agent}.jsonl")), "{\"x\":1}\n").unwrap();
}

#[test]
fn sched_release_resumes_stopped_agent() {
    let (home, _cfg) = claude_home();
    write_state(
        home.path(),
        "abcdef12-0000",
        "main",
        "stopped",
        "same error 4 times in a row",
    );
    write_state(home.path(), "ffff0000-1111", "main", "stopped", "other");
    let out = agc(home.path())
        .args(["sched", "release", "abc"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let d = home.path().join("data/sched/abcdef12-0000");
    let st: serde_json::Value =
        serde_json::from_slice(&fs::read(d.join("main.state.json")).unwrap()).unwrap();
    assert_eq!(st["status"], "resumed");
    assert!(st["last_note_key"].is_null());
    assert_eq!(st["resumed_calls"], 1);
    assert_eq!(st["quota_base"], 240_000, "quota counts from the release");
    assert_eq!(fs::read(d.join("main.jsonl")).unwrap().len(), 0);
    // the other session is untouched
    let other =
        fs::read_to_string(home.path().join("data/sched/ffff0000-1111/main.state.json")).unwrap();
    assert!(other.contains("stopped"));
}

#[test]
fn sched_release_ambiguous_prefix_lists_matches() {
    let (home, _cfg) = claude_home();
    write_state(home.path(), "abc111", "main", "stopped", "a");
    write_state(home.path(), "abc222", "main", "stopped", "b");
    let out = agc(home.path())
        .args(["sched", "release", "abc"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("abc111") && err.contains("abc222"), "{err}");
}

#[test]
fn sched_status_lists_stopped_with_reason() {
    let (home, cfg) = claude_home();
    fs::write(cfg.join("settings.json"), rendered(&foreign_settings())).unwrap();
    write_state(
        home.path(),
        "abcdef12-0000",
        "main",
        "stopped",
        "same error 4 times in a row",
    );
    write_state(home.path(), "abcdef12-0000", "agent7", "running", "");
    let out = agc(home.path()).args(["sched", "status"]).output().unwrap();
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("sched: off"), "{s}");
    assert!(s.contains(".claude: hooks not installed"), "{s}");
    assert!(s.contains("window: unknown"), "{s}");
    assert!(
        s.contains("  abcdef12 main stopped — same error 4 times in a row"),
        "{s}"
    );
    assert!(!s.contains("agent7"), "{s}");
    agc(home.path())
        .args(["sched", "on", "--yes"])
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(
        &agc(home.path())
            .args(["sched", "status"])
            .output()
            .unwrap()
            .stdout,
    )
    .to_string();
    assert!(
        s.contains("sched: on") && s.contains("hooks installed"),
        "{s}"
    );
}

#[test]
fn sched_on_failing_midway_keeps_previous_statusline_recoverable() {
    let (home, cfg) = claude_home();
    let original = rendered(&foreign_settings());
    fs::write(cfg.join("settings.json"), &original).unwrap();
    let bad = home.path().join(".claude-zzz");
    fs::create_dir_all(bad.join("projects")).unwrap();
    fs::write(bad.join("settings.json"), "{ not json").unwrap();
    let out = agc(home.path())
        .args(["sched", "on", "--yes"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let mid = fs::read_to_string(cfg.join("settings.json")).unwrap();
    assert!(
        mid.contains(" statusline --install claude:~/.claude"),
        "first install was wrapped: {mid}"
    );
    // a second attempt must not overwrite the saved previous value either
    let _ = agc(home.path())
        .args(["sched", "on", "--yes"])
        .output()
        .unwrap();
    agc(home.path()).args(["sched", "off"]).output().unwrap();
    assert_eq!(
        fs::read_to_string(cfg.join("settings.json")).unwrap(),
        original
    );
}

#[test]
fn sched_statusline_works_for_config_dir_with_space() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join(".claude");
    fs::create_dir_all(&cfg).unwrap();
    // a second install whose path has a space and a quote
    let spaced = home.path().join(".claude-my dir's");
    fs::create_dir_all(spaced.join("projects")).unwrap();
    let original = rendered(&serde_json::json!({
        "statusLine": {"type": "command", "command": "echo prev-line"}
    }));
    fs::write(spaced.join("settings.json"), &original).unwrap();
    assert!(agc(home.path())
        .args(["sched", "on", "--yes"])
        .output()
        .unwrap()
        .status
        .success());
    let v: serde_json::Value =
        serde_json::from_slice(&fs::read(spaced.join("settings.json")).unwrap()).unwrap();
    let cmd = v["statusLine"]["command"].as_str().unwrap().to_string();
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(&cmd)
        .env("AGENT_GC_DATA_DIR", home.path().join("data"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "prev-line\n", "{cmd}");
    assert!(agc(home.path())
        .args(["sched", "off"])
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(
        fs::read_to_string(spaced.join("settings.json")).unwrap(),
        original
    );
}

/// Kills every process whose command line names `marker` when dropped,
/// until none is left: a test that fails must not leave a runaway chain.
struct Reaper(String);

impl Drop for Reaper {
    fn drop(&mut self) {
        for _ in 0..200 {
            let _ = std::process::Command::new("pkill")
                .args(["-9", "-f", &self.0])
                .status();
            let left = std::process::Command::new("pgrep")
                .args(["-f", &self.0])
                .output()
                .map(|o| o.stdout.is_empty())
                .unwrap_or(true);
            if left {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("processes matching {} survived", self.0);
    }
}

fn pids(args: &[&str]) -> std::collections::BTreeSet<String> {
    std::process::Command::new("pgrep")
        .args(args)
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// agent-gc processes whose command line names `marker`.
fn agent_gc_count(marker: &str) -> usize {
    let named = pids(&["-x", "agent-gc"]);
    pids(&["-f", marker]).intersection(&named).count()
}

/// Runs `command` (an installed status line) under `sh` with `home` as HOME.
/// A watchdog stops it (and everything naming `marker`) as soon as more
/// than `limit` agent-gc processes name `marker`. Returns (stdout, the most
/// agent-gc processes seen, elapsed).
fn run_counting(
    command: &str,
    home: &std::path::Path,
    marker: &str,
    limit: usize,
) -> (String, usize, std::time::Duration) {
    use std::io::{Read as _, Write as _};
    let reaper = Reaper(marker.to_string());
    let start = std::time::Instant::now();
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .env("HOME", home)
        .env_remove("AGENT_GC_IN_STATUSLINE")
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"session_id":"s","rate_limits":{"five_hour":{"used_percentage":42,"resets_at":4102444800}}}"#,
        )
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let mut most = 0;
    while child.try_wait().unwrap().is_none() && start.elapsed().as_secs() < 8 {
        most = most.max(agent_gc_count(marker));
        if most > limit {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
    drop(reaper);
    let out = reader.join().unwrap_or_default();
    (out, most, start.elapsed())
}

/// A temp HOME with a data folder whose path is unique to this run (the
/// marker every process of the run names), and our installed command.
fn statusline_home() -> (tempfile::TempDir, std::path::PathBuf, String, String) {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join(format!(
        "data-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&data).unwrap();
    let bin = assert_cmd::cargo::cargo_bin("agent-gc");
    let ours = format!(
        "'{}' statusline --install claude:~/.claude --data-dir '{}'",
        bin.display(),
        data.display()
    );
    let marker = data.display().to_string();
    (home, data, ours, marker)
}

#[test]
fn status_line_never_calls_itself_without_end() {
    let (home, data, ours, marker) = statusline_home();
    let bin = assert_cmd::cargo::cargo_bin("agent-gc");
    let cfg = home.path().join(".claude").display().to_string();
    // 1. Old `sched on`, then the old `limits on`: sched's former line saved
    //    as the user's, the user's real line still in prev_status_line.
    let legacy = format!("'{}' sched --statusline --install '{cfg}'", bin.display());
    fs::write(
        data.join("settings.json"),
        serde_json::json!({
            "wrapped_status_line": {"claude:~/.claude": {"type": "command", "command": legacy}},
            "sched": {"prev_status_line": {cfg.clone(): {"type": "command", "command": "echo mine"}}}
        })
        .to_string(),
    )
    .unwrap();
    let (out, most, took) = run_counting(&ours, home.path(), &marker, 3);
    assert!(most <= 3, "{most} agent-gc processes");
    assert_eq!(out, "mine \u{b7} 5h 42%\n");
    assert!(took.as_secs() < 5, "{took:?}");
    // 2. A user line that runs ours through a script no matcher can see:
    //    the guard stops the nested run from running a wrapped command.
    let script = home.path().join("wrap.sh");
    fs::write(&script, format!("exec {ours}\n")).unwrap();
    fs::write(
        data.join("settings.json"),
        serde_json::json!({"wrapped_status_line": {"claude:~/.claude":
            {"type": "command", "command": format!("sh '{}'", script.display())}}})
        .to_string(),
    )
    .unwrap();
    let (out, most, took) = run_counting(&ours, home.path(), &marker, 3);
    assert!(most <= 3, "{most} agent-gc processes");
    assert_eq!(out, "5h 42% \u{b7} 5h 42%\n");
    assert!(took.as_secs() < 5, "{took:?}");
    assert_eq!(agent_gc_count(&marker), 0);
}

/// A saved line that strips the guard variable and hides from the matcher
/// behind a script: only the process ancestry can stop it.
fn guard_strip_is_bounded(strip: &str) {
    let (home, data, ours, marker) = statusline_home();
    let script = home.path().join("wrap.sh");
    fs::write(&script, format!("exec {strip} {ours}\n")).unwrap();
    fs::write(
        data.join("settings.json"),
        serde_json::json!({"wrapped_status_line": {"claude:~/.claude":
            {"type": "command", "command": format!("sh '{}'", script.display())}}})
        .to_string(),
    )
    .unwrap();
    let (out, most, took) = run_counting(&ours, home.path(), &marker, 3);
    assert!(most <= 3, "{most} agent-gc processes");
    assert_eq!(out, "5h 42% \u{b7} 5h 42%\n");
    assert!(took.as_secs() < 5, "{took:?}");
    assert_eq!(agent_gc_count(&marker), 0);
    // And written plainly, the matcher alone refuses it.
    fs::write(
        data.join("settings.json"),
        serde_json::json!({"wrapped_status_line": {"claude:~/.claude":
            {"type": "command", "command": format!("{strip} {ours}")}}})
        .to_string(),
    )
    .unwrap();
    let (out, most, _) = run_counting(&ours, home.path(), &marker, 3);
    assert!(most <= 3, "{most} agent-gc processes");
    assert_eq!(out, "5h 42%\n");
}

#[test]
fn env_u_guard_strip_is_bounded() {
    guard_strip_is_bounded("env -u AGENT_GC_IN_STATUSLINE");
}

#[test]
fn env_i_guard_strip_is_bounded() {
    guard_strip_is_bounded("env -i PATH=/usr/bin:/bin");
}

// ---- agent-gc run ----

/// Names the file the leftover helper writes its pid to once it runs.
const READY_VARIABLE: &str = "AGENT_GC_TEST_RUN_READY";

/// A leftover for the `run` tests, started as a copy of this test binary so
/// that its environment (and the run's marker in it) can be read on macOS
/// too. Writes its pid to the file named by `AGENT_GC_TEST_RUN_READY` and
/// sleeps; it ends by itself after a minute.
#[test]
#[ignore]
fn leftover_helper() {
    let Ok(ready) = std::env::var(READY_VARIABLE) else {
        return;
    };
    let partial = format!("{ready}.partial");
    fs::write(&partial, std::process::id().to_string()).unwrap();
    fs::rename(&partial, &ready).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}

fn quoted(path: &std::path::Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// Shell text that starts the leftover helper detached, waits (at most ten
/// seconds) until it runs, and exits 0.
fn leaves_a_helper(ready: &std::path::Path) -> String {
    let exe = std::env::current_exe().unwrap();
    let ready = quoted(ready);
    format!(
        "{READY_VARIABLE}={ready} nohup {} --exact leftover_helper --ignored --nocapture \
         >/dev/null 2>&1 </dev/null & \
         i=0; while [ ! -e {ready} ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done; exit 0",
        quoted(&exe)
    )
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Kills the helper whose pid is in the ready file when a test fails, so
/// that nothing outlives it.
struct HelperGuard(std::path::PathBuf);

impl HelperGuard {
    fn pid(&self) -> Option<i32> {
        fs::read_to_string(&self.0).ok()?.trim().parse().ok()
    }

    /// The helper is gone (a zombie is reaped by its new parent quickly).
    fn assert_gone(&self) {
        let pid = self.pid().expect("the helper never ran");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while alive(pid) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!alive(pid), "helper {pid} is still alive");
    }
}

impl Drop for HelperGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            if let Some(pid) = self.pid() {
                // SAFETY: a plain kill of the helper this test started.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

/// A temp directory with `home`, `data`, `runs` and the working folder `work`.
fn run_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for sub in ["home", "data", "runs", "work"] {
        fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    dir
}

/// `agent-gc run …` in `cwd`, with nothing of an outer run or of CI.
fn run_command(dir: &std::path::Path, cwd: &std::path::Path, args: &[&str]) -> Command {
    let mut command = Command::cargo_bin("agent-gc").unwrap();
    command
        .env("HOME", dir.join("home"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("AGENT_GC_DATA_DIR", dir.join("data"))
        .env("AGENT_GC_RUN_DIR", dir.join("runs"))
        .env_remove("CI")
        .env_remove("AGENT_GC_RUN")
        .current_dir(cwd)
        .arg("run")
        .args(args);
    command
}

fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[test]
fn run_passes_output_and_status_through() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let out = run_command(
        dir.path(),
        &work,
        &["--", "sh", "-c", "cat; echo out; exit 4"],
    )
    .write_stdin("in\n")
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(4), "{}", stderr_of(&out));
    // Byte for byte: the wrapper adds nothing to standard output.
    assert_eq!(out.stdout, b"in\nout\n");
    assert!(
        stderr_of(&out).contains("agent-gc run"),
        "{}",
        stderr_of(&out)
    );
}

#[test]
fn run_cleans_a_detached_process_and_reports_it() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let guard = HelperGuard(dir.path().join("ready"));
    let report = dir.path().join("r.json");
    let script = leaves_a_helper(&guard.0);
    let out = run_command(
        dir.path(),
        &work,
        &[
            "--report",
            report.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            &script,
        ],
    )
    .output()
    .unwrap();
    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(out.stdout.is_empty());
    let pid = guard.pid().expect("the helper never ran");
    assert!(err.contains("left 1 process"), "{err}");
    assert!(
        err.lines()
            .any(|l| l.contains(&pid.to_string()) && l.contains("ended")),
        "{err}"
    );
    let v: serde_json::Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    assert_eq!(v["schema"], 1);
    assert_eq!(v["verdict"], "cleaned");
    assert_eq!(v["items"][0]["kind"], "process");
    assert_eq!(v["items"][0]["outcome"], "removed");
    assert_eq!(v["items"][0]["pid"], pid);
    assert!(
        v["items"][0]["command"]
            .as_str()
            .unwrap()
            .contains("leftover_helper"),
        "{v}"
    );
    guard.assert_gone();
}

#[test]
fn run_strict_fails_with_90() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let guard = HelperGuard(dir.path().join("ready"));
    let script = leaves_a_helper(&guard.0);
    let out = run_command(
        dir.path(),
        &work,
        &["--mode", "strict", "--", "sh", "-c", &script],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(90), "{}", stderr_of(&out));
    guard.assert_gone();
}

/// A git repository inside the fixture with `.agent-gc.toml` holding `toml`.
fn run_repo(dir: &std::path::Path, toml: &str) -> std::path::PathBuf {
    let repo = dir.join("work/repo");
    fs::create_dir_all(&repo).unwrap();
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(status.success());
    fs::write(repo.join(".agent-gc.toml"), toml).unwrap();
    repo
}

#[test]
fn run_mode_from_repo_file_and_flag_wins() {
    let dir = run_fixture();
    let repo = run_repo(dir.path(), "[run]\nmode = \"strict\"\n");
    let inside = repo.join("src");
    fs::create_dir_all(&inside).unwrap();

    let guard = HelperGuard(dir.path().join("ready-1"));
    let script = leaves_a_helper(&guard.0);
    let out = run_command(dir.path(), &inside, &["--", "sh", "-c", &script])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(90), "{}", stderr_of(&out));
    guard.assert_gone();

    let guard = HelperGuard(dir.path().join("ready-2"));
    let script = leaves_a_helper(&guard.0);
    let out = run_command(
        dir.path(),
        &inside,
        &["--mode", "clean", "--", "sh", "-c", &script],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    guard.assert_gone();
}

#[test]
fn run_bad_repo_mode_is_125_and_starts_nothing() {
    let dir = run_fixture();
    let repo = run_repo(dir.path(), "[run]\nmode = \"fast\"\n");
    let made = dir.path().join("made");
    let script = format!("touch {}", quoted(&made));
    let out = run_command(dir.path(), &repo, &["--", "sh", "-c", &script])
        .output()
        .unwrap();
    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(125), "{err}");
    assert!(err.starts_with("agent-gc: "), "{err}");
    assert!(err.contains("fast"), "{err}");
    assert!(!made.exists());
}

#[test]
fn run_without_command_is_125() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    for args in [
        &[][..],
        &["--"],
        &["--mode", "clean"],
        &["--mode", "fast", "--", "true"],
        &["--unknown", "maybe", "--", "true"],
        &["--timeout", "5", "--", "true"],
        &["--timeout", "1d", "--", "true"],
        &["--frobnicate", "--", "true"],
        &["true"],
    ] {
        let out = run_command(dir.path(), &work, args).output().unwrap();
        let err = stderr_of(&out);
        assert_eq!(out.status.code(), Some(125), "{args:?}: {err}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(err.starts_with("agent-gc: "), "{args:?}: {err}");
        assert!(
            err.contains("agent-gc run [options] -- <command> [arguments]"),
            "{args:?}: {err}"
        );
    }
}

#[test]
fn run_unknown_command_is_127() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let out = run_command(dir.path(), &work, &["--", "agent-gc-no-such-command-here"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(127), "{}", stderr_of(&out));
}

#[test]
fn run_timeout_is_124() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let clock = std::time::Instant::now();
    let out = run_command(dir.path(), &work, &["--timeout", "1s", "--", "sleep", "30"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124), "{}", stderr_of(&out));
    assert!(clock.elapsed() < std::time::Duration::from_secs(15));
}

#[test]
fn run_quiet_clean_prints_nothing() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let out = run_command(dir.path(), &work, &["--quiet", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert!(out.stdout.is_empty());
    assert_eq!(stderr_of(&out), "");
    // Without --quiet a clean run prints its verdict and what was checked.
    let out = run_command(dir.path(), &work, &["--", "true"])
        .output()
        .unwrap();
    let err = stderr_of(&out);
    assert!(
        err.starts_with("agent-gc run ") && err.contains(": clean"),
        "{err}"
    );
}

#[test]
fn run_options_after_the_separator_belong_to_the_command() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let out = run_command(dir.path(), &work, &["--", "echo", "--help", "--mode"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(out.stdout, b"--help --mode\n");
}

#[test]
fn run_report_file_that_cannot_be_written_is_125_but_never_hides_the_agent_status() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let report = dir.path().join("missing/r.json");
    let report = report.to_str().unwrap();
    let out = run_command(dir.path(), &work, &["--report", report, "--", "true"])
        .output()
        .unwrap();
    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(125), "{err}");
    assert!(err.contains("agent-gc: "), "{err}");
    let out = run_command(
        dir.path(),
        &work,
        &["--report", report, "--", "sh", "-c", "exit 3"],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", stderr_of(&out));
}

#[cfg(target_os = "linux")]
#[test]
fn run_ends_an_env_cleared_leftover_on_linux() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let report = dir.path().join("r.json");
    // `env` execs `sleep`, so `$!` is the leftover's pid; the guard kills it
    // if any assertion below fails.
    let guard = HelperGuard(dir.path().join("leftover-pid"));
    let script = format!(
        "env -i sleep 300 >/dev/null 2>&1 & echo $! > {}; exit 0",
        quoted(&guard.0)
    );
    let out = run_command(
        dir.path(),
        &work,
        &[
            "--report",
            report.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            &script,
        ],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    let v: serde_json::Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    assert_eq!(v["boundary"], "descendants", "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{v}");
    assert_eq!(items[0]["kind"], "process", "{v}");
    assert_eq!(items[0]["outcome"], "removed", "{v}");
    assert_eq!(items[0]["attributed_by"], "descendants", "{v}");
    assert_eq!(items[0]["pid"], guard.pid().unwrap(), "{v}");
    assert!(
        items[0]["command"].as_str().unwrap().contains("sleep 300"),
        "{v}"
    );
    guard.assert_gone();
}

#[test]
fn run_help_shows_usage() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    for args in [&["--help"][..], &["-h"], &["--mode", "strict", "--help"]] {
        let out = run_command(dir.path(), &work, args).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("agent-gc run [options] -- <command>"),
            "{text}"
        );
    }
    // The general help lists it, and `help run` shows the same usage.
    let out = Command::cargo_bin("agent-gc")
        .unwrap()
        .arg("--help")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("run [options] -- <command>"));
    let out = Command::cargo_bin("agent-gc")
        .unwrap()
        .args(["help", "run"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("agent-gc run [options] -- <command>"));
}

/// The writing end of a pipe whose reading end is already closed: every
/// write to it fails with a broken pipe.
fn broken_pipe() -> std::process::Stdio {
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    // SAFETY: pipe fills the two descriptors; both are owned here.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: the reading end is closed once, here.
    unsafe { libc::close(fds[0]) };
    // SAFETY: the writing end is owned by the returned Stdio alone.
    unsafe { std::process::Stdio::from(std::os::fd::OwnedFd::from_raw_fd(fds[1])) }
}

#[test]
fn run_keeps_the_agent_status_when_its_streams_are_broken() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let spawn = |args: &[&str], stdout: std::process::Stdio, stderr: std::process::Stdio| {
        std::process::Command::new(assert_cmd::cargo::cargo_bin("agent-gc"))
            .env("HOME", dir.path().join("home"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("AGENT_GC_DATA_DIR", dir.path().join("data"))
            .env("AGENT_GC_RUN_DIR", dir.path().join("runs"))
            .env_remove("CI")
            .env_remove("AGENT_GC_RUN")
            .current_dir(&work)
            .arg("run")
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .status()
            .unwrap()
    };
    // The report cannot be written to standard error after the command ran.
    let status = spawn(
        &["--", "sh", "-c", "exit 4"],
        std::process::Stdio::null(),
        broken_pipe(),
    );
    assert_eq!(status.code(), Some(4));
    // The usage cannot be written to standard output.
    let status = spawn(&["--help"], broken_pipe(), std::process::Stdio::null());
    assert_eq!(status.code(), Some(0));
    // An argument error cannot be written to standard error.
    let status = spawn(&["--mode"], std::process::Stdio::null(), broken_pipe());
    assert_eq!(status.code(), Some(125));
}

/// Kills, when dropped, the wrapper started by a test and waits for it.
struct WrapperGuard(Option<std::process::Child>);

impl Drop for WrapperGuard {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn run_passes_sigterm_to_the_command_and_still_cleans_up() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let guard = HelperGuard(dir.path().join("ready"));
    // Leaves the helper, then waits in `sleep`, which has no trap: SIGTERM
    // ends it, and the run passes on 128 + 15.
    let script = leaves_a_helper(&guard.0).replace("done; exit 0", "done; exec sleep 30");
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin("agent-gc"))
        .env("HOME", dir.path().join("home"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("AGENT_GC_DATA_DIR", dir.path().join("data"))
        .env("AGENT_GC_RUN_DIR", dir.path().join("runs"))
        .env_remove("CI")
        .env_remove("AGENT_GC_RUN")
        .current_dir(&work)
        .args(["run", "--", "sh", "-c", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut wrapper = WrapperGuard(Some(child));
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while guard.pid().is_none() && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let helper = guard.pid().expect("the helper never ran");
    let pid = wrapper.0.as_ref().unwrap().id() as i32;
    // SAFETY: a plain signal to the wrapper this test started.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let out = wrapper.0.take().unwrap().wait_with_output().unwrap();
    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(143), "{err}");
    assert!(err.contains("left 1 process"), "{err}");
    assert!(
        err.lines()
            .any(|l| l.contains(&helper.to_string()) && l.contains("ended")),
        "{err}"
    );
    guard.assert_gone();
}

/// Kills, when dropped, the process whose pid a test wrote to a file.
#[cfg(target_os = "linux")]
struct KillOnDrop(std::path::PathBuf);

#[cfg(target_os = "linux")]
impl KillOnDrop {
    fn pid(&self) -> i32 {
        fs::read_to_string(&self.0)
            .expect("no pid file")
            .trim()
            .parse()
            .unwrap()
    }
}

#[cfg(target_os = "linux")]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = fs::read_to_string(&self.0)
            .ok()
            .and_then(|t| t.trim().parse::<i32>().ok())
        {
            // SAFETY: a plain kill of the process this test started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn run_leaves_a_child_its_process_had_before_the_run() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let service = KillOnDrop(dir.path().join("service-pid"));
    let report = dir.path().join("r.json");
    // The shell starts a service, then becomes the wrapper: the service is
    // the wrapper's child from the start, and not the run's.
    let script = format!(
        "sleep 300 >/dev/null 2>&1 & echo $! > {}; exec \"$AGENT_GC\" run --report {} -- true",
        quoted(&service.0),
        quoted(&report)
    );
    let out = std::process::Command::new("sh")
        .args(["-c", &script])
        .env("AGENT_GC", assert_cmd::cargo::cargo_bin("agent-gc"))
        .env("HOME", dir.path().join("home"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("AGENT_GC_DATA_DIR", dir.path().join("data"))
        .env("AGENT_GC_RUN_DIR", dir.path().join("runs"))
        .env_remove("CI")
        .env_remove("AGENT_GC_RUN")
        .current_dir(&work)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    let v: serde_json::Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    assert_eq!(v["boundary"], "descendants", "{v}");
    assert_eq!(v["verdict"], "clean", "{v}");
    assert!(v["items"].as_array().unwrap().is_empty(), "{v}");
    assert!(alive(service.pid()), "the service was ended: {err}");
}

#[cfg(target_os = "linux")]
#[test]
fn run_report_mode_under_descent_leaves_the_leftover_running() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let leftover = KillOnDrop(dir.path().join("leftover-pid"));
    let report = dir.path().join("r.json");
    let script = format!(
        "sleep 300 >/dev/null 2>&1 & echo $! > {}; exit 0",
        quoted(&leftover.0)
    );
    let out = run_command(
        dir.path(),
        &work,
        &[
            "--mode",
            "report",
            "--report",
            report.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            &script,
        ],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    let v: serde_json::Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    assert_eq!(v["boundary"], "descendants", "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{v}");
    assert_eq!(items[0]["kind"], "process", "{v}");
    assert_eq!(items[0]["outcome"], "left", "{v}");
    assert_eq!(items[0]["attributed_by"], "descendants", "{v}");
    assert_eq!(items[0]["pid"], leftover.pid(), "{v}");
    assert!(alive(leftover.pid()), "report mode ended the leftover");
}

/// A service the shell started before it became the wrapper starts, during
/// the run, a process that detaches: that orphan is re-parented to the
/// wrapper, but it was never the run's. It is reported as left, with the
/// reason, and nothing is ended.
#[cfg(target_os = "linux")]
#[test]
fn run_leaves_an_orphan_of_a_child_its_process_had_before_the_run() {
    let dir = run_fixture();
    let work = dir.path().join("work");
    let service = KillOnDrop(dir.path().join("service-pid"));
    let orphan = KillOnDrop(dir.path().join("orphan-pid"));
    let report = dir.path().join("r.json");
    let go = dir.path().join("go");
    // The service waits (at most ten seconds) until the wrapped command has
    // created the file `go`, so the wrapper has taken its snapshot before;
    // then it starts a `sleep` in a subshell that exits at once (the
    // `sleep` is orphaned) and keeps running itself.
    let service_script = format!(
        "i=0; while [ ! -e \"$GO_FILE\" ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done; \
         (sleep 300 >/dev/null 2>&1 </dev/null & echo $! > {}); exec sleep 300",
        quoted(&orphan.0)
    );
    let script = format!(
        "sh -c {} >/dev/null 2>&1 </dev/null & echo $! > {}; \
         exec \"$AGENT_GC\" run --report {} -- sh -c 'touch \"$GO_FILE\"; sleep 2'",
        quoted(std::path::Path::new(&service_script)),
        quoted(&service.0),
        quoted(&report)
    );
    let out = std::process::Command::new("sh")
        .args(["-c", &script])
        .env("GO_FILE", &go)
        .env("AGENT_GC", assert_cmd::cargo::cargo_bin("agent-gc"))
        .env("HOME", dir.path().join("home"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("AGENT_GC_DATA_DIR", dir.path().join("data"))
        .env("AGENT_GC_RUN_DIR", dir.path().join("runs"))
        .env_remove("CI")
        .env_remove("AGENT_GC_RUN")
        .current_dir(&work)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let err = stderr_of(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    let v: serde_json::Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    assert_eq!(v["boundary"], "descendants", "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{v}");
    assert_eq!(items[0]["kind"], "process", "{v}");
    assert_eq!(items[0]["outcome"], "left", "{v}");
    assert_eq!(items[0]["attributed_by"], "descent", "{v}");
    assert_eq!(
        items[0]["reason"], "may belong to a process that ran before the run started",
        "{v}"
    );
    assert_eq!(items[0]["pid"], orphan.pid(), "{v}");
    assert!(items[0].get("error").is_none(), "{v}");
    assert_eq!(v["verdict"], "left", "{v}");
    assert!(alive(orphan.pid()), "the orphan was ended: {err}");
    assert!(alive(service.pid()), "the service was ended: {err}");
    assert!(go.exists(), "the wrapped command did not run: {err}");
}

#[test]
fn hook_with_garbage_stdin_exits_zero_silently() {
    let dir = run_fixture();
    for kind in ["session-start", "session-end", "bogus"] {
        let out = Command::cargo_bin("agent-gc")
            .unwrap()
            .env("HOME", dir.path().join("home"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("HERMES_HOME")
            .env("AGENT_GC_DATA_DIR", dir.path().join("data"))
            .env("AGENT_GC_RUN_DIR", dir.path().join("runs"))
            .args(["hook", kind])
            .write_stdin("not json")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{kind}");
        assert!(out.stdout.is_empty(), "{kind}");
    }
}
