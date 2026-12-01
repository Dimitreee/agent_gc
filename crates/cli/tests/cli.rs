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
        .stdout(writer)
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{status:?}");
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
