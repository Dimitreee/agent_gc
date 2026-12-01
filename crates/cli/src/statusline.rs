//! `agent-gc statusline --install <id>`: the Claude Code status line command.
//! It records the plan limits Claude Code passes in and prints them, after the
//! output of the status line command that was wrapped, if any. It never fails:
//! every error path prints a line (possibly empty) and exits 0.

use std::io::Read as _;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use agent_gc_core::chrono::{DateTime, Utc};
use agent_gc_core::config_edit::write_atomic;
use agent_gc_core::engine::data_dir_for;
use agent_gc_core::store::Settings;
use agent_gc_core::top::limits::{parse_status_input, snapshot_path, write_snapshot, Snapshot};
use agent_gc_core::top::terminal::output_within_stdin;

const MAX_INPUT: u64 = 1_048_576;
const WRAPPED_LIMIT: Duration = Duration::from_secs(5);

/// Runs the wrapped command (`sh -c`) with `stdin`, killed after `limit`;
/// its first stdout line, trimmed. `None` on failure, timeout or no output.
pub fn run_wrapped(command: &str, stdin: &[u8], limit: Duration) -> Option<String> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command);
    let out = output_within_stdin(cmd, limit, stdin).ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_string())
}

/// Floored, so a limit is never shown as reached before it is.
fn pct(w: f64) -> String {
    format!("{}%", w.floor() as i64)
}

fn read_cached(cache: &Path) -> Option<String> {
    let text = std::fs::read_to_string(cache).ok()?;
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_string())
}

pub fn render(
    input: &[u8],
    wrapped: Option<&str>,
    data_dir: &Path,
    install_id: &str,
    now: DateTime<Utc>,
    run: &dyn Fn(&str, &[u8]) -> Option<String>,
) -> String {
    let path = snapshot_path(data_dir, install_id);
    let cache = path.with_extension("wrapped.txt");
    // Truncated input is never handed to the wrapped command.
    let oversized = input.len() as u64 > MAX_INPUT;
    let mut parts: Vec<String> = Vec::new();
    if let Some(command) = wrapped {
        let fresh = if oversized { None } else { run(command, input) };
        match fresh {
            Some(w) => {
                if read_cached(&cache).as_deref() != Some(w.as_str()) {
                    let _ = std::fs::create_dir_all(data_dir.join("limits"));
                    let _ = write_atomic(&cache, w.as_bytes());
                }
                parts.push(w);
            }
            None => parts.extend(read_cached(&cache)),
        }
    }
    if oversized {
        return parts.join(" \u{b7} ");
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

/// The wrapped command for `install_id`, read-only and tolerant: anything
/// unreadable is "none".
fn wrapped_command(data_dir: &Path, install_id: &str) -> Option<String> {
    let bytes = std::fs::read(data_dir.join("settings.json")).ok()?;
    let settings: Settings = serde_json::from_slice(&bytes).ok()?;
    settings
        .wrapped_status_line
        .get(install_id)?
        .get("command")?
        .as_str()
        .map(str::to_string)
}

pub fn main(install_id: &str) {
    use std::io::Write as _;
    let line = if install_id.is_empty() {
        String::new()
    } else {
        let mut input = Vec::new();
        let _ = std::io::stdin()
            .lock()
            .take(MAX_INPUT + 1)
            .read_to_end(&mut input);
        let env: std::collections::HashMap<String, String> = std::env::vars().collect();
        // Not Engine/Store::open: that creates and renames files on every refresh.
        let data_dir = data_dir_for(&env).unwrap_or_default();
        let wrapped = wrapped_command(&data_dir, install_id);
        render(
            &input,
            wrapped.as_deref(),
            &data_dir,
            install_id,
            Utc::now(),
            &|c, i| run_wrapped(c, i, WRAPPED_LIMIT),
        )
    };
    let _ = writeln!(std::io::stdout().lock(), "{line}");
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
        // Wrapped command is not run on it; the cached line is printed.
        let ok = |_: &str, _: &[u8]| Some("main ok".to_string());
        r(&input(1.0, 2.0), Some("x"), d.path(), &ok);
        let boom = |_: &str, _: &[u8]| -> Option<String> { panic!("must not run") };
        assert_eq!(r(&big, Some("x"), d.path(), &boom), "main ok");
    }

    #[test]
    fn percentages_floor() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(
            r(&input(99.6, 42.5), None, d.path(), &none),
            "5h 99% \u{b7} 7d 42%"
        );
    }

    #[test]
    fn cache_not_rewritten_when_unchanged() {
        let d = tempfile::tempdir().unwrap();
        let ok = |_: &str, _: &[u8]| Some("main ok".to_string());
        r(b"{}", Some("x"), d.path(), &ok);
        let cache = snapshot_path(d.path(), "inst").with_extension("wrapped.txt");
        let m1 = std::fs::metadata(&cache).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(30));
        r(b"{}", Some("x"), d.path(), &ok);
        assert_eq!(m1, std::fs::metadata(&cache).unwrap().modified().unwrap());
    }

    #[test]
    fn unreadable_data_dir_still_prints_wrapped_or_empty() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let bad = f.path().join("sub"); // parent is a file
        let ok = |_: &str, _: &[u8]| Some("main ok".to_string());
        assert_eq!(
            r(&input(42.0, 18.0), Some("x"), &bad, &ok),
            "main ok \u{b7} 5h 42% \u{b7} 7d 18%"
        );
        assert_eq!(r(b"nope", None, &bad, &none), "");
        assert_eq!(wrapped_command(&bad, "inst"), None);
    }

    #[test]
    fn wrapped_command_read_from_settings() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("settings.json"),
            r#"{"wrapped_status_line":{"inst":{"command":"echo hi"}}}"#,
        )
        .unwrap();
        assert_eq!(
            wrapped_command(d.path(), "inst").as_deref(),
            Some("echo hi")
        );
        assert_eq!(wrapped_command(d.path(), "other"), None);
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
