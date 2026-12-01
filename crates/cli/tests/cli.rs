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

fn statusline(data: &std::path::Path, stdin: &str) -> std::process::Output {
    Command::cargo_bin("agent-gc")
        .unwrap()
        .env("AGENT_GC_DATA_DIR", data)
        .args(["sched", "--statusline", "--install", "/cfg"])
        .write_stdin(stdin.to_string())
        .output()
        .unwrap()
}

#[test]
fn statusline_passes_stdin_to_previous_command() {
    let d = tempfile::tempdir().unwrap();
    fs::write(
        d.path().join("settings.json"),
        r#"{"sched":{"prev_status_line":{"/cfg":{"type":"command","command":"cat"}}}}"#,
    )
    .unwrap();
    let input =
        r#"{"x":1,"rate_limits":{"five_hour":{"used_percentage":64,"resets_at":4102444800}}}"#;
    let out = statusline(d.path(), input);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), input);
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(d.path().join("sched/rate_limits.json")).unwrap())
            .unwrap();
    assert_eq!(saved["five_hour_pct"], 64.0);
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
    assert!(t.elapsed().as_secs() < 7);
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
    assert!(t.elapsed().as_secs() < 7);
}
