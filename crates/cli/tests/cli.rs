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

#[test]
fn top_json_lists_a_fixture_session() {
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
    let line = r#"{"type":"assistant","timestamp":"2026-12-01T10:00:00Z","message":{"id":"m","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":1234,"output_tokens":1}}}"#;
    fs::write(claude.join("projects/p/sid-top.jsonl"), format!("{line}\n")).unwrap();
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
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v[0]["name"], "fixture-name");
    assert_eq!(v[0]["stats"]["ctx_tokens"], 1234);
    assert_eq!(v[0]["stats"]["compactions"], 0);
}
