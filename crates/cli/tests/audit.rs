use std::process::Command;

#[test]
fn bare_agc_json_runs_cleanly_on_empty_home() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_agent-gc"))
        .args(["--json", "--days", "14"])
        .env("HOME", dir.path())
        .env("CLAUDE_CONFIG_DIR", dir.path().join("no-claude"))
        .env("HERMES_HOME", dir.path().join("no-hermes"))
        .env("AGY_BRAIN_DIRS", dir.path().join("no-agy"))
        .output()
        .expect("run agent-gc");

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    assert_eq!(v["version"], 1);
    assert_eq!(v["total_sessions"], 0);
}
