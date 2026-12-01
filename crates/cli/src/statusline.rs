//! `agent-gc statusline --install <id>`: the Claude Code status line command.
//! It records the plan limits Claude Code passes in and prints them, after the
//! output of the status line command that was wrapped, if any. It never fails:
//! every error path prints a line (possibly empty) and exits 0.

use std::io::Read as _;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use agent_gc_core::chrono::{DateTime, Utc};
use agent_gc_core::engine::Engine;
use agent_gc_core::top::limits::{parse_status_input, snapshot_path, write_snapshot, Snapshot};
use agent_gc_core::top::terminal::output_within_stdin;

const MAX_INPUT: u64 = 1_048_576;
const WRAPPED_LIMIT: Duration = Duration::from_secs(5);

/// Runs the wrapped command (`sh -c`) with `stdin`, killed after `limit`;
/// its first stdout line, trimmed. `None` on failure, timeout or no output.
pub fn run_wrapped(command: &str, stdin: &[u8], limit: Duration) -> Option<String> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command);
    let out = output_within_stdin(cmd, limit, Some(stdin)).ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_string())
}

fn pct(w: f64) -> String {
    format!("{w:.0}%")
}

pub fn render(
    input: &[u8],
    wrapped: Option<&str>,
    data_dir: &Path,
    install_id: &str,
    now: DateTime<Utc>,
    run: &dyn Fn(&str, &[u8]) -> Option<String>,
) -> String {
    if input.len() as u64 > MAX_INPUT {
        return String::new();
    }
    let path = snapshot_path(data_dir, install_id);
    let mut parts: Vec<String> = Vec::new();
    if let Some(command) = wrapped {
        let cache = path.with_extension("wrapped.txt");
        match run(command, input) {
            Some(w) => {
                let _ = std::fs::create_dir_all(data_dir.join("limits"));
                let _ = std::fs::write(&cache, &w);
                parts.push(w);
            }
            None => {
                if let Ok(old) = std::fs::read_to_string(&cache) {
                    let old = old.lines().next().unwrap_or("").trim();
                    if !old.is_empty() {
                        parts.push(old.to_string());
                    }
                }
            }
        }
    }
    let limits = serde_json::from_slice::<serde_json::Value>(input)
        .ok()
        .and_then(|v| parse_status_input(&v));
    if let Some((five, seven)) = limits {
        let _ = std::fs::create_dir_all(data_dir.join("limits"));
        let snap = Snapshot {
            at: now,
            five_hour: five.clone(),
            seven_day: seven.clone(),
        };
        let _ = write_snapshot(&path, &snap, now);
        let mut ours = Vec::new();
        if let Some(w) = five {
            ours.push(format!("5h {}", pct(w.used_percentage)));
        }
        if let Some(w) = seven {
            ours.push(format!("7d {}", pct(w.used_percentage)));
        }
        parts.push(ours.join(" \u{b7} "));
    }
    parts.join(" \u{b7} ")
}

pub fn main(install_id: &str) {
    let mut input = Vec::new();
    let _ = std::io::stdin()
        .lock()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut input);
    let line = Engine::system()
        .ok()
        .map(|engine| {
            let wrapped = engine
                .store
                .settings()
                .wrapped_status_line
                .get(install_id)
                .and_then(|v| v.get("command"))
                .and_then(|c| c.as_str())
                .map(str::to_string);
            render(
                &input,
                wrapped.as_deref(),
                engine.store.root(),
                install_id,
                Utc::now(),
                &|c, i| run_wrapped(c, i, WRAPPED_LIMIT),
            )
        })
        .unwrap_or_default();
    println!("{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(five: f64, seven: f64) -> Vec<u8> {
        serde_json::json!({"rate_limits": {
            "five_hour": {"used_percentage": five, "resets_at": 4_000_000_000i64},
            "seven_day": {"used_percentage": seven, "resets_at": 4_000_000_000i64}}})
        .to_string()
        .into_bytes()
    }
    fn none(_: &str, _: &[u8]) -> Option<String> {
        None
    }
    fn r(
        i: &[u8],
        w: Option<&str>,
        d: &Path,
        run: &dyn Fn(&str, &[u8]) -> Option<String>,
    ) -> String {
        render(i, w, d, "inst", Utc::now(), run)
    }

    #[test]
    fn line_with_both_windows() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(
            r(&input(42.0, 18.0), None, d.path(), &none),
            "5h 42% \u{b7} 7d 18%"
        );
    }

    #[test]
    fn line_without_rate_limits_is_empty_and_writes_nothing() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(r(b"{\"model\":{}}", None, d.path(), &none), "");
        assert!(!snapshot_path(d.path(), "inst").exists());
    }

    #[test]
    fn malformed_input_prints_nothing() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(r(b"not json {", None, d.path(), &none), "");
        assert_eq!(r(b"", None, d.path(), &none), "");
    }

    #[test]
    fn oversized_input_ignored() {
        let d = tempfile::tempdir().unwrap();
        let big = vec![b' '; 2 * 1_048_576];
        assert_eq!(r(&big, None, d.path(), &none), "");
    }

    #[test]
    fn wrapped_output_joined() {
        let d = tempfile::tempdir().unwrap();
        let run = |_: &str, _: &[u8]| Some("main ok".to_string());
        assert_eq!(
            r(&input(42.0, 18.0), Some("x"), d.path(), &run),
            "main ok \u{b7} 5h 42% \u{b7} 7d 18%"
        );
        assert_eq!(r(b"{}", Some("x"), d.path(), &run), "main ok");
    }

    #[test]
    fn wrapped_failure_reuses_last_good() {
        let d = tempfile::tempdir().unwrap();
        let ok = |_: &str, _: &[u8]| Some("main ok".to_string());
        r(&input(1.0, 2.0), Some("x"), d.path(), &ok);
        let line = r(&input(42.0, 18.0), Some("x"), d.path(), &none);
        assert!(line.starts_with("main ok"), "{line}");
    }

    #[test]
    fn snapshot_written_for_install() {
        let d = tempfile::tempdir().unwrap();
        r(&input(42.0, 18.0), None, d.path(), &none);
        let s =
            agent_gc_core::top::limits::read_snapshot(&snapshot_path(d.path(), "inst")).unwrap();
        assert_eq!(s.five_hour.unwrap().used_percentage, 42.0);
    }

    #[test]
    fn real_wrapped_command_success_failure_timeout() {
        let l = Duration::from_secs(5);
        assert_eq!(
            run_wrapped("echo main ok", b"", l).as_deref(),
            Some("main ok")
        );
        assert_eq!(
            run_wrapped("cat", b"from stdin\nsecond", l).as_deref(),
            Some("from stdin")
        );
        assert_eq!(run_wrapped("exit 3", b"", l), None);
        let t = std::time::Instant::now();
        assert_eq!(
            run_wrapped("sleep 10", b"", Duration::from_millis(200)),
            None
        );
        assert!(t.elapsed() < Duration::from_secs(5));
    }
}
