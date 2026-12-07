//! `agent-gc hooks on|off|status`. Every child runs with a throwaway HOME and
//! none of the real agent config variables.

use assert_cmd::Command;
use std::fs;

fn agc(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::cargo_bin("agent-gc")
        .unwrap()
        .env("HOME", home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("HERMES_HOME")
        .env("AGENT_GC_DATA_DIR", home.join("data"))
        .env("AGENT_GC_RUN_DIR", home.join("run"))
        .env("CLAUDE_CODE_TMPDIR", home.join("tmp"))
        .current_dir(home)
        .args(args)
        .output()
        .unwrap()
}

fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join(".claude");
    fs::create_dir_all(&cfg).unwrap();
    let settings = cfg.join("settings.json");
    fs::write(&settings, r#"{"theme":"dark"}"#).unwrap();
    (home, settings)
}

fn text(o: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn json(p: &std::path::Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
}

#[test]
fn hooks_on_requires_yes() {
    let (home, settings) = fixture();
    let o = agc(home.path(), &["hooks", "on"]);
    assert!(!o.status.success());
    assert!(text(&o).contains("--yes"), "{}", text(&o));
    assert_eq!(json(&settings), serde_json::json!({"theme":"dark"}));
}

#[test]
fn hooks_on_off_round_trip_leaves_settings_as_before() {
    let (home, settings) = fixture();
    let o = agc(home.path(), &["hooks", "on", "--yes"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("1 installation"), "{}", text(&o));
    let v = json(&settings);
    for (event, args) in [
        ("SessionStart", "hook session-start"),
        ("SessionEnd", "hook session-end"),
    ] {
        let c = v["hooks"][event][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(c.ends_with(args), "{c}");
    }
    assert!(text(&agc(home.path(), &["hooks", "status"])).contains("on"));
    let o = agc(home.path(), &["hooks", "off"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(json(&settings), serde_json::json!({"theme":"dark"}));
    assert!(text(&agc(home.path(), &["hooks", "status"])).contains("off"));
}

#[test]
fn hooks_on_twice_installs_once() {
    let (home, settings) = fixture();
    for _ in 0..2 {
        let o = agc(home.path(), &["hooks", "on", "--yes"]);
        assert!(o.status.success(), "{}", text(&o));
        assert!(text(&o).contains("1 installation"), "{}", text(&o));
    }
    let v = json(&settings);
    assert_eq!(v["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
    assert_eq!(v["hooks"]["SessionEnd"].as_array().unwrap().len(), 1);
}

#[test]
fn hooks_status_lists_live_watch_and_session_entries() {
    let (home, _) = fixture();
    let data = home.path().join("data");
    let w = data.join("watches/4242-99");
    fs::create_dir_all(&w).unwrap();
    fs::write(
        w.join("watch.json"),
        r#"{"id":"4242-99","claude_pid":4242,"claude_start":99,"cwd":"/work/proj",
"before":{"project":"/work/proj","worktrees":null,"caches":[]},
"sessions":[{"session_id":"s1","n":1,"ended":false}],"created":"2026-12-07T10:00:00Z"}"#,
    )
    .unwrap();
    fs::write(
        data.join("journal.jsonl"),
        "{\"at\":\"2026-12-07T10:05:00Z\",\"action\":\"session\",\"target\":\"4242-99\",\"bytes\":0,\"label\":\"clean\"}\n",
    )
    .unwrap();
    let o = agc(home.path(), &["hooks", "status"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("4242-99  /work/proj  sessions 1  since "), "{t}");
    assert!(t.contains("session") && t.contains("clean"), "{t}");
}
