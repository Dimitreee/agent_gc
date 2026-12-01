//! `agent-gc statusline --install <id> [--data-dir <dir>]`: the Claude Code
//! status line command. It records the plan limits Claude Code passes in and
//! prints them, after the output of the status line command that was
//! wrapped, if any. It never fails: every error path prints a line (possibly
//! empty) and exits 0.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use agent_gc_core::chrono::{DateTime, Utc};
use agent_gc_core::config_edit::write_atomic;
use agent_gc_core::engine::data_dir_for;
use agent_gc_core::store::Settings;
use agent_gc_core::top::limits::{
    parse_status_input, slug, snapshot_path, write_snapshot, Snapshot,
};
use agent_gc_core::top::terminal::{output_within_stdin, TermError};

use crate::status_line_owner::{value_is_ours, wraps_our_status_line};

const MAX_INPUT: u64 = 1_048_576;
const WRAPPED_LIMIT: Duration = Duration::from_secs(5);
/// Per-session cached lines older than this are removed.
const CACHE_KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

/// What one run of the wrapped command gave.
#[derive(Debug, Clone, PartialEq)]
pub enum Wrapped {
    /// Its whole stdout, trailing whitespace of each line and blank lines at
    /// either end removed; not empty (whatever the exit status).
    Line(String),
    /// It finished without printing anything.
    Empty,
    /// It could not be started.
    Failed,
    /// Cut off at the time limit.
    TimedOut,
}

/// Runs the wrapped command (`sh -c`) with `stdin`, killed after `limit`.
pub fn run_wrapped(command: &str, stdin: &[u8], limit: Duration) -> Wrapped {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command).env(GUARD, "1");
    match output_within_stdin(cmd, limit, stdin) {
        Ok(out) => {
            let text = cap(tidy(&String::from_utf8_lossy(&out.stdout)));
            if text.is_empty() {
                Wrapped::Empty
            } else {
                Wrapped::Line(text)
            }
        }
        Err(TermError::Other(m)) if m == "timed out" => Wrapped::TimedOut,
        Err(_) => Wrapped::Failed,
    }
}

/// Each line without trailing whitespace, blank lines at either end dropped.
fn tidy(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    lines.join("\n").trim_matches('\n').to_string()
}

const MAX_LINES: usize = 16;
const MAX_BYTES: usize = 16 * 1024;

/// At most 16 lines and 16 KiB; a cut text ends with `…`.
fn cap(text: String) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut cut = lines.len() > MAX_LINES;
    let mut out = lines[..lines.len().min(MAX_LINES)].join("\n");
    let room = MAX_BYTES - '\u{2026}'.len_utf8();
    if out.len() > MAX_BYTES || (cut && out.len() > room) {
        let mut i = room;
        while !out.is_char_boundary(i) {
            i -= 1;
        }
        out.truncate(i);
        cut = true;
    }
    if cut {
        out.push('\u{2026}');
    }
    out
}

/// Floored, so a limit is never shown as reached before it is.
fn pct(w: f64) -> String {
    format!("{}%", w.floor() as i64)
}

fn read_cached(cache: &Path) -> Option<String> {
    let text = cap(tidy(&std::fs::read_to_string(cache).ok()?));
    (!text.is_empty()).then_some(text)
}

/// Last good output of the wrapped command (all its lines), per session: a line is never shown
/// in another session. Without a session id, one line per install.
pub fn cache_path(data_dir: &Path, install_id: &str, session: Option<&str>) -> PathBuf {
    match session {
        Some(s) => data_dir
            .join("limits")
            .join("wrapped")
            .join(slug(install_id))
            .join(format!("{}.txt", slug(s))),
        None => snapshot_path(data_dir, install_id).with_extension("wrapped.txt"),
    }
}

/// Present (with the time) when the wrapped command was last cut off at the
/// time limit and has not completed since.
pub fn timeout_marker(data_dir: &Path, install_id: &str) -> PathBuf {
    snapshot_path(data_dir, install_id).with_extension("wrapped-timeout")
}

/// Removes per-session cached lines not touched for a week.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > CACHE_KEEP);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn store_cached(cache: &Path, line: &str) {
    if read_cached(cache).as_deref() == Some(line) {
        return;
    }
    if let Some(dir) = cache.parent() {
        let _ = std::fs::create_dir_all(dir);
        if dir.file_name().is_some_and(|n| n != "limits") {
            prune(dir);
        }
    }
    let _ = write_atomic(cache, line.as_bytes());
}

/// The status line. `data_dir` is `None` when no data folder can be found:
/// then nothing is written and only the limits from stdin are shown.
pub fn render(
    input: &[u8],
    wrapped: Option<&str>,
    data_dir: Option<&Path>,
    install_id: &str,
    now: DateTime<Utc>,
    run: &dyn Fn(&str, &[u8]) -> Wrapped,
) -> String {
    // Truncated input is never handed to the wrapped command, and has no
    // session id to pick a cached line by: nothing from the wrapped command.
    if input.len() as u64 > MAX_INPUT {
        return String::new();
    }
    let json = serde_json::from_slice::<serde_json::Value>(input).ok();
    let session = json
        .as_ref()
        .and_then(|v| v.get("session_id")?.as_str())
        .filter(|s| !s.is_empty());
    let mut parts: Vec<String> = Vec::new();
    if let Some(command) = wrapped {
        let cache = data_dir.map(|d| cache_path(d, install_id, session));
        let marker = data_dir.map(|d| timeout_marker(d, install_id));
        match run(command, input) {
            Wrapped::Line(w) => {
                let w = cap(w);
                if let Some(c) = &cache {
                    store_cached(c, &w);
                }
                if let Some(m) = &marker {
                    let _ = std::fs::remove_file(m);
                }
                parts.push(w);
            }
            Wrapped::Empty => {
                if let Some(m) = &marker {
                    let _ = std::fs::remove_file(m);
                }
            }
            Wrapped::Failed => {}
            Wrapped::TimedOut => {
                if let Some(m) = &marker {
                    if let Some(dir) = m.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    let _ = write_atomic(m, now.to_rfc3339().as_bytes());
                }
                parts.extend(cache.as_deref().and_then(read_cached));
            }
        }
    }
    if let Some((five, seven)) = json.as_ref().and_then(parse_status_input) {
        if let Some(d) = data_dir {
            let snap = Snapshot {
                at: now,
                five_hour: five.clone(),
                seven_day: seven.clone(),
            };
            let _ = write_snapshot(&snapshot_path(d, install_id), &snap, now);
        }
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
/// unreadable is "none". `legacy_dir`: the config dir of a line installed by
/// an older `sched on`, whose saved line may still be in
/// `sched.prev_status_line` (not yet migrated).
fn wrapped_command(data_dir: &Path, install_id: &str, legacy_dir: Option<&str>) -> Option<String> {
    let bytes = std::fs::read(data_dir.join("settings.json")).ok()?;
    let settings: Settings = serde_json::from_slice(&bytes).ok()?;
    // A saved line that is (or runs) an agent-gc status line is never run:
    // it would call this one again. The user's own line may then still be
    // where an older `sched on` kept it.
    let usable = |v: &serde_json::Value| -> Option<String> {
        if v.get("type").is_some_and(|t| t != "command") || value_is_ours(v) {
            return None;
        }
        let c = v.get("command")?.as_str()?;
        (!wraps_our_status_line(c)).then(|| c.to_string())
    };
    settings
        .wrapped_status_line
        .get(install_id)
        .and_then(usable)
        .or_else(|| {
            settings
                .sched
                .prev_status_line
                .get(legacy_dir?)
                .and_then(usable)
        })
}

/// The line for `input`, with the data folder already resolved (`None`: no
/// data folder, so no wrapped command and no writes).
#[cfg(test)]
pub fn line_for(
    input: &[u8],
    install_id: &str,
    data_dir: Option<&Path>,
    now: DateTime<Utc>,
    run: &dyn Fn(&str, &[u8]) -> Wrapped,
) -> String {
    line_with(input, install_id, None, data_dir, now, run)
}

#[cfg(test)]
fn line_with(
    input: &[u8],
    install_id: &str,
    legacy_dir: Option<&str>,
    data_dir: Option<&Path>,
    now: DateTime<Utc>,
    run: &dyn Fn(&str, &[u8]) -> Wrapped,
) -> String {
    let wrapped = data_dir.and_then(|d| wrapped_command(d, install_id, legacy_dir));
    render(input, wrapped.as_deref(), data_dir, install_id, now, run)
}

/// Set in the wrapped command's environment: an agent-gc status line that
/// finds it set is running inside another one and runs no wrapped command.
pub const GUARD: &str = "AGENT_GC_IN_STATUSLINE";

/// The line as `main` computes it, with the environment given.
#[allow(clippy::too_many_arguments)]
pub fn line_in_env(
    input: &[u8],
    install_id: &str,
    legacy_dir: Option<&str>,
    data_dir: Option<&Path>,
    env: &std::collections::HashMap<String, String>,
    now: DateTime<Utc>,
    nested: &dyn Fn() -> bool,
    run: &dyn Fn(&str, &[u8]) -> Wrapped,
) -> String {
    // Inside another agent-gc status line: never run a wrapped command, so
    // a line that (indirectly) wraps ours cannot call itself without end.
    // The variable is the fast path; `nested` (the process ancestry) cannot
    // be stripped by `env -i` and is asked only when there is a command.
    if env.get(GUARD).is_some_and(|v| !v.is_empty()) {
        return render(input, None, data_dir, install_id, now, run);
    }
    let derived = legacy_dir_for(install_id, env.get("HOME").map(String::as_str));
    let legacy = legacy_dir.or(derived.as_deref());
    let wrapped = data_dir
        .and_then(|d| wrapped_command(d, install_id, legacy))
        .filter(|_| !nested());
    render(input, wrapped.as_deref(), data_dir, install_id, now, run)
}

/// The config dir an older `sched on` keyed its saved line by, for a Claude
/// install id (`claude:~/x` -> `$HOME/x`, `claude:/abs` -> `/abs`).
fn legacy_dir_for(install_id: &str, home: Option<&str>) -> Option<String> {
    let label = install_id.strip_prefix("claude:")?;
    match label.strip_prefix("~/") {
        Some(rest) => Some(Path::new(home?).join(rest).display().to_string()),
        None => Some(label.to_string()),
    }
}

/// The data folder: `--data-dir` when given (as installed by `limits on`
/// under `AGENT_GC_DATA_DIR`), else the usual one; `None` when there is none.
pub fn resolve_data_dir(
    arg: Option<&str>,
    env: &std::collections::HashMap<String, String>,
) -> Option<PathBuf> {
    match arg {
        Some(d) if !d.is_empty() => Some(PathBuf::from(d)),
        _ => data_dir_for(env).filter(|d| !d.as_os_str().is_empty()),
    }
}

pub fn main(install_id: &str, data_dir_arg: Option<&str>) {
    main_with(install_id, data_dir_arg, None)
}

/// [`main`]; `legacy_dir` as in [`wrapped_command`].
pub fn main_with(install_id: &str, data_dir_arg: Option<&str>, legacy_dir: Option<&str>) {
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
        let data_dir = resolve_data_dir(data_dir_arg, &env);
        line_in_env(
            &input,
            install_id,
            legacy_dir,
            data_dir.as_deref(),
            &env,
            Utc::now(),
            &|| {
                agent_gc_core::procs::has_statusline_ancestor(
                    std::process::id(),
                    &agent_gc_core::procs::SystemAncestors,
                )
            },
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
    fn in_session(sid: &str) -> Vec<u8> {
        serde_json::json!({"session_id": sid})
            .to_string()
            .into_bytes()
    }
    fn none(_: &str, _: &[u8]) -> Wrapped {
        Wrapped::Failed
    }
    fn ok(_: &str, _: &[u8]) -> Wrapped {
        Wrapped::Line("main ok".into())
    }
    fn timeout(_: &str, _: &[u8]) -> Wrapped {
        Wrapped::TimedOut
    }
    fn r(i: &[u8], w: Option<&str>, d: &Path, run: &dyn Fn(&str, &[u8]) -> Wrapped) -> String {
        render(i, w, Some(d), "inst", Utc::now(), run)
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
        // The wrapped command is not run on it, and no cached line (which
        // could be another session's) is shown.
        r(&input(1.0, 2.0), Some("x"), d.path(), &ok);
        let boom = |_: &str, _: &[u8]| -> Wrapped { panic!("must not run") };
        assert_eq!(r(&big, Some("x"), d.path(), &boom), "");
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
        r(b"{}", Some("x"), d.path(), &ok);
        let cache = cache_path(d.path(), "inst", None);
        let m1 = std::fs::metadata(&cache).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(30));
        r(b"{}", Some("x"), d.path(), &ok);
        assert_eq!(m1, std::fs::metadata(&cache).unwrap().modified().unwrap());
    }

    #[test]
    fn unreadable_data_dir_still_prints_wrapped_or_empty() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let bad = f.path().join("sub"); // parent is a file
        assert_eq!(
            r(&input(42.0, 18.0), Some("x"), &bad, &ok),
            "main ok \u{b7} 5h 42% \u{b7} 7d 18%"
        );
        assert_eq!(r(b"nope", None, &bad, &none), "");
        assert_eq!(wrapped_command(&bad, "inst", None), None);
    }

    #[test]
    fn no_data_dir_writes_nothing_and_shows_stdin_limits() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("settings.json"),
            r#"{"wrapped_status_line":{"inst":{"command":"echo hi"}}}"#,
        )
        .unwrap();
        let boom = |_: &str, _: &[u8]| -> Wrapped { panic!("must not run") };
        assert_eq!(
            line_for(&input(42.0, 18.0), "inst", None, Utc::now(), &boom),
            "5h 42% \u{b7} 7d 18%"
        );
        // Not even relative to the working directory.
        assert!(!Path::new("limits").exists());
        // An empty AGENT_GC_DATA_DIR resolves to nothing, not to the cwd.
        let env = [("AGENT_GC_DATA_DIR".to_string(), String::new())].into();
        assert_eq!(resolve_data_dir(None, &env), None);
        // --data-dir wins over the environment.
        let env = [("AGENT_GC_DATA_DIR".to_string(), "/elsewhere".to_string())].into();
        assert_eq!(
            resolve_data_dir(Some("/given"), &env),
            Some(PathBuf::from("/given"))
        );
        assert_eq!(
            resolve_data_dir(None, &env),
            Some(PathBuf::from("/elsewhere"))
        );
        // With a data dir the same call runs the wrapped command.
        assert_eq!(
            line_for(&input(42.0, 18.0), "inst", Some(d.path()), Utc::now(), &ok),
            "main ok \u{b7} 5h 42% \u{b7} 7d 18%"
        );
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
            wrapped_command(d.path(), "inst", None).as_deref(),
            Some("echo hi")
        );
        assert_eq!(wrapped_command(d.path(), "other", None), None);
    }

    #[test]
    fn wrapped_output_joined() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(
            r(&input(42.0, 18.0), Some("x"), d.path(), &ok),
            "main ok \u{b7} 5h 42% \u{b7} 7d 18%"
        );
        assert_eq!(r(b"{}", Some("x"), d.path(), &ok), "main ok");
    }

    #[test]
    fn timeout_reuses_last_good_line_of_same_session() {
        let d = tempfile::tempdir().unwrap();
        r(&in_session("s1"), Some("x"), d.path(), &ok);
        assert_eq!(
            r(&in_session("s1"), Some("x"), d.path(), &timeout),
            "main ok"
        );
    }

    #[test]
    fn failure_or_empty_output_does_not_reuse_cached_line() {
        let d = tempfile::tempdir().unwrap();
        r(&in_session("s1"), Some("x"), d.path(), &ok);
        assert_eq!(r(&in_session("s1"), Some("x"), d.path(), &none), "");
        let empty = |_: &str, _: &[u8]| Wrapped::Empty;
        assert_eq!(r(&in_session("s1"), Some("x"), d.path(), &empty), "");
    }

    #[test]
    fn sessions_never_see_each_others_cached_line() {
        let d = tempfile::tempdir().unwrap();
        let a = |_: &str, _: &[u8]| Wrapped::Line("line of A".into());
        r(&in_session("sess-a"), Some("x"), d.path(), &a);
        assert_eq!(r(&in_session("sess-b"), Some("x"), d.path(), &timeout), "");
        assert_eq!(
            r(&in_session("sess-a"), Some("x"), d.path(), &timeout),
            "line of A"
        );
        // Nor does a session-less run, nor a session-less cached line leak in.
        assert_eq!(r(b"{}", Some("x"), d.path(), &timeout), "");
        r(b"{}", Some("x"), d.path(), &ok);
        assert_eq!(r(&in_session("sess-c"), Some("x"), d.path(), &timeout), "");
    }

    #[test]
    fn timeout_marker_written_and_cleared() {
        let d = tempfile::tempdir().unwrap();
        let m = timeout_marker(d.path(), "inst");
        r(&in_session("s"), Some("x"), d.path(), &timeout);
        let at: DateTime<Utc> = std::fs::read_to_string(&m).unwrap().parse().unwrap();
        assert!((Utc::now() - at).num_seconds() < 60);
        r(&in_session("s"), Some("x"), d.path(), &none);
        assert!(m.exists(), "a failure to start is not a successful run");
        r(&in_session("s"), Some("x"), d.path(), &ok);
        assert!(!m.exists());
        r(&in_session("s"), Some("x"), d.path(), &timeout);
        let empty = |_: &str, _: &[u8]| Wrapped::Empty;
        r(&in_session("s"), Some("x"), d.path(), &empty);
        assert!(!m.exists());
    }

    #[test]
    fn old_session_lines_pruned() {
        let d = tempfile::tempdir().unwrap();
        r(&in_session("old"), Some("x"), d.path(), &ok);
        let old = cache_path(d.path(), "inst", Some("old"));
        let f = std::fs::File::options().write(true).open(&old).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 3600))
            .unwrap();
        r(&in_session("new"), Some("x"), d.path(), &ok);
        assert!(!old.exists());
        assert!(cache_path(d.path(), "inst", Some("new")).exists());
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
    fn two_sessions_alternating_keep_highest_numbers() {
        let d = tempfile::tempdir().unwrap();
        let mk = |f: Option<f64>, s: Option<f64>| {
            let mut rl = serde_json::Map::new();
            let w =
                |p: f64| serde_json::json!({"used_percentage": p, "resets_at": 4_000_000_000i64});
            rl.insert("five_hour".into(), f.map_or(serde_json::Value::Null, w));
            if let Some(s) = s {
                rl.insert("seven_day".into(), w(s));
            }
            serde_json::json!({ "rate_limits": rl })
                .to_string()
                .into_bytes()
        };
        let base = Utc::now();
        for i in 0..4i64 {
            let now = base + agent_gc_core::chrono::Duration::seconds(i * 20);
            let a = if i % 2 == 0 {
                mk(Some(26.0), Some(22.0))
            } else {
                mk(None, Some(35.0))
            };
            render(&a, None, Some(d.path()), "inst", now, &none);
            let b = if i % 2 == 0 {
                mk(None, Some(35.0))
            } else {
                mk(Some(26.0), Some(22.0))
            };
            render(&b, None, Some(d.path()), "inst", now, &none);
            let s = agent_gc_core::top::limits::read_snapshot(&snapshot_path(d.path(), "inst"))
                .unwrap();
            assert_eq!(s.five_hour.unwrap().used_percentage, 26.0);
            assert_eq!(s.seven_day.unwrap().used_percentage, 35.0);
        }
    }

    #[test]
    fn real_wrapped_command_success_failure_timeout() {
        let l = Duration::from_secs(5);
        assert_eq!(
            run_wrapped("echo main ok", b"", l),
            Wrapped::Line("main ok".into())
        );
        assert_eq!(
            run_wrapped("cat", b"from stdin\nsecond", l),
            Wrapped::Line("from stdin\nsecond".into())
        );
        // Output counts whatever the exit status.
        assert_eq!(
            run_wrapped("echo \"user line\"; exit 1", b"", l),
            Wrapped::Line("user line".into())
        );
        assert_eq!(run_wrapped("exit 3", b"", l), Wrapped::Empty);
        let t = std::time::Instant::now();
        assert_eq!(
            run_wrapped("sleep 10", b"", Duration::from_millis(200)),
            Wrapped::TimedOut
        );
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    fn settings_in(d: &Path, v: serde_json::Value) {
        std::fs::write(d.join("settings.json"), v.to_string()).unwrap();
    }

    fn env_home(home: &str) -> std::collections::HashMap<String, String> {
        [("HOME".to_string(), home.to_string())].into()
    }

    #[test]
    fn legacy_saved_as_user_line_does_not_recurse() {
        // Old `sched on`, then the old `limits on`: the legacy sched line was
        // saved as the user's line; the user's real line is in `prev`.
        let d = tempfile::tempdir().unwrap();
        settings_in(
            d.path(),
            serde_json::json!({
                "wrapped_status_line": {"claude:~/.claude": {"type": "command",
                    "command": "/opt/bin/agent-gc sched --statusline --install '/h/.claude'"}},
                "sched": {"prev_status_line": {"/h/.claude": {"type": "command", "command": "echo mine"}}}
            }),
        );
        let ran = std::cell::RefCell::new(Vec::new());
        let run = |c: &str, _: &[u8]| {
            ran.borrow_mut().push(c.to_string());
            Wrapped::Line("mine".into())
        };
        let out = line_in_env(
            &input(42.0, 18.0),
            "claude:~/.claude",
            None,
            Some(d.path()),
            &env_home("/h"),
            Utc::now(),
            &|| false,
            &run,
        );
        assert_eq!(ran.into_inner(), ["echo mine"]);
        assert_eq!(out, "mine \u{b7} 5h 42% \u{b7} 7d 18%");
    }

    #[test]
    fn reentry_guard_skips_wrapped() {
        let d = tempfile::tempdir().unwrap();
        settings_in(
            d.path(),
            serde_json::json!({"wrapped_status_line": {"inst": {"command": "echo hi"}}}),
        );
        let boom = |_: &str, _: &[u8]| -> Wrapped { panic!("must not run") };
        let mut env = env_home("/h");
        env.insert(GUARD.into(), "1".into());
        assert_eq!(
            line_in_env(
                &input(42.0, 18.0),
                "inst",
                None,
                Some(d.path()),
                &env,
                Utc::now(),
                &|| false,
                &boom
            ),
            "5h 42% \u{b7} 7d 18%"
        );
        // Under another status line (process ancestry), even without the
        // variable, nothing is run.
        assert_eq!(
            line_in_env(
                &input(42.0, 18.0),
                "inst",
                None,
                Some(d.path()),
                &env_home("/h"),
                Utc::now(),
                &|| true,
                &boom
            ),
            "5h 42% \u{b7} 7d 18%"
        );
        // The wrapped command runs with the guard set.
        assert_eq!(
            run_wrapped(
                "echo \"$AGENT_GC_IN_STATUSLINE\"",
                b"",
                Duration::from_secs(5)
            ),
            Wrapped::Line("1".into())
        );
    }

    #[test]
    fn hand_edited_line_wrapping_ours_is_not_run() {
        let boom = |_: &str, _: &[u8]| -> Wrapped { panic!("must not run") };
        for cmd in [
            "/opt/bin/agent-gc statusline --install claude:~/.claude | cat",
            "echo x; '/a b/agent-gc' statusline --install inst --data-dir /d",
            "sh -c \"/opt/bin/agent-gc sched --statusline --install '/h/.claude'\"",
            "/opt/bin/agent-gc sched --statusline --install '/h/.claude'",
        ] {
            let d = tempfile::tempdir().unwrap();
            settings_in(
                d.path(),
                serde_json::json!({"wrapped_status_line": {"inst": {"command": cmd}}}),
            );
            assert_eq!(
                line_in_env(
                    &input(1.0, 2.0),
                    "inst",
                    None,
                    Some(d.path()),
                    &env_home("/h"),
                    Utc::now(),
                    &|| false,
                    &boom
                ),
                "5h 1% \u{b7} 7d 2%",
                "{cmd}"
            );
        }
        // A user line merely naming agent-gc still runs.
        assert!(!wraps_our_status_line("agent-gc-report --statusline-ish"));
        assert!(!wraps_our_status_line("echo agent-gc statusline"));
    }

    #[test]
    fn long_wrapped_output_is_capped() {
        let l = Duration::from_secs(5);
        let Wrapped::Line(t) = run_wrapped("seq 1 40", b"", l) else {
            panic!()
        };
        assert_eq!(t.lines().count(), 16);
        assert!(t.ends_with("\n16\u{2026}"), "{t}");
        let Wrapped::Line(t) = run_wrapped("head -c 40000 /dev/zero | tr '\\0' x", b"", l) else {
            panic!()
        };
        assert!(t.len() <= 16 * 1024, "{}", t.len());
        assert!(t.ends_with("x\u{2026}"));
        // The cache holds the capped text.
        let d = tempfile::tempdir().unwrap();
        let long = |_: &str, _: &[u8]| {
            Wrapped::Line(
                (1..=40)
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        };
        r(&in_session("s"), Some("x"), d.path(), &long);
        let cached = std::fs::read_to_string(cache_path(d.path(), "inst", Some("s"))).unwrap();
        assert_eq!(cached.lines().count(), 16);
    }

    #[test]
    fn multiline_wrapped_output_kept() {
        let d = tempfile::tempdir().unwrap();
        let run = |c: &str, i: &[u8]| run_wrapped(c, i, Duration::from_secs(5));
        assert_eq!(
            run_wrapped("printf 'a  \\nb\\n\\n'", b"", Duration::from_secs(5)),
            Wrapped::Line("a\nb".into())
        );
        assert_eq!(
            r(
                &input(42.0, 18.0),
                Some("printf 'a\\nb\\n'"),
                d.path(),
                &run
            ),
            "a\nb \u{b7} 5h 42% \u{b7} 7d 18%"
        );
    }

    #[test]
    fn multiline_cached_output_round_trips() {
        let d = tempfile::tempdir().unwrap();
        let two = |_: &str, _: &[u8]| Wrapped::Line("a\nb".into());
        r(&in_session("s1"), Some("x"), d.path(), &two);
        assert_eq!(r(&in_session("s1"), Some("x"), d.path(), &timeout), "a\nb");
        assert_eq!(
            r(&input(42.0, 18.0), Some("x"), d.path(), &timeout),
            "5h 42% \u{b7} 7d 18%",
            "no session: no cached line"
        );
    }

    #[test]
    fn failing_wrapped_command_with_output_is_shown() {
        let d = tempfile::tempdir().unwrap();
        let run = |c: &str, i: &[u8]| run_wrapped(c, i, Duration::from_secs(5));
        assert_eq!(
            r(
                &input(42.0, 18.0),
                Some("echo \"user line\"; exit 1"),
                d.path(),
                &run
            ),
            "user line \u{b7} 5h 42% \u{b7} 7d 18%"
        );
    }
}
