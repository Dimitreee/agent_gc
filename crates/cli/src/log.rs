//! `agent-gc log`: what Agent GC did, when and why — every removal, process
//! stopped or ended, source switched off and thing put back.

use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::time::Duration;

use agent_gc_core::chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use agent_gc_core::engine::Engine;
use agent_gc_core::store::JournalEntry;

/// What to show.
#[derive(Debug, Default, PartialEq)]
pub struct Query {
    pub since: Option<DateTime<Utc>>,
    /// Only these actions (after group names are expanded).
    pub actions: Vec<String>,
    /// Case-insensitive text anywhere in target, label or detail.
    pub grep: Option<String>,
    /// Newest this many (after filters); 0: all.
    pub limit: usize,
    pub json: bool,
    pub follow: bool,
    pub verbose: bool,
    pub daemon: bool,
}

/// Groups of actions people ask for.
fn expand(name: &str) -> Vec<String> {
    let v: &[&str] = match name {
        "processes" | "process" | "procs" => &["stop", "end", "end session", "keep", "left"],
        "sessions" | "session" => &["session", "keep"],
        "files" => &[
            "quarantine",
            "quarantine-worktree",
            "trash",
            "delete",
            "reclaim",
            "worktree",
            "left",
        ],
        "sources" => &["switch-off", "enable", "disable"],
        "restores" => &["restore"],
        other => return vec![other.to_string()],
    };
    v.iter().map(|s| s.to_string()).collect()
}

/// `30m`, `2h`, `3d`, `1w`, or a date `2026-12-01`.
pub fn parse_since(s: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let t = d.and_hms_opt(0, 0, 0).ok_or("bad date")?;
        return Local
            .from_local_datetime(&t)
            .single()
            .map(|t| t.with_timezone(&Utc))
            .ok_or_else(|| format!("{s} is not a date here"));
    }
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: i64 = num
        .parse()
        .map_err(|_| format!("--since {s}: use 30m, 2h, 3d, 1w or 2026-12-01"))?;
    let secs = match unit {
        "s" => 1,
        "m" | "min" => 60,
        "h" => 3600,
        "d" => 86400,
        "w" => 7 * 86400,
        _ => return Err(format!("--since {s}: use 30m, 2h, 3d, 1w or 2026-12-01")),
    };
    Ok(now - agent_gc_core::chrono::Duration::seconds(n * secs))
}

/// The query from `log`'s arguments (`args[0]` is `log`).
pub fn parse(args: &[String], now: DateTime<Utc>) -> Result<Query, String> {
    let mut q = Query {
        limit: 50,
        ..Query::default()
    };
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match a.as_str() {
            "--since" => q.since = Some(parse_since(&value("--since")?, now)?),
            "--action" => {
                for name in value("--action")?.split(',') {
                    q.actions.extend(expand(name.trim()));
                }
            }
            "--processes" => q.actions.extend(expand("processes")),
            "--files" => q.actions.extend(expand("files")),
            "--sources" => q.actions.extend(expand("sources")),
            "--grep" => q.grep = Some(value("--grep")?.to_lowercase()),
            "-n" | "--limit" => {
                q.limit = value("--limit")?
                    .parse()
                    .map_err(|_| "--limit needs a number (0: all)".to_string())?
            }
            "--all" => q.limit = 0,
            "--json" => q.json = true,
            "-f" | "--follow" => q.follow = true,
            "-v" | "--verbose" => q.verbose = true,
            "--daemon" => q.daemon = true,
            other => return Err(format!("unexpected argument {other:?}")),
        }
    }
    // A time window shows all of it unless a limit was asked for.
    if q.since.is_some() && !args.iter().any(|a| a == "-n" || a == "--limit") {
        q.limit = 0;
    }
    Ok(q)
}

pub fn matches(q: &Query, e: &JournalEntry) -> bool {
    q.since.is_none_or(|t| e.at >= t)
        && (q.actions.is_empty() || q.actions.contains(&e.action))
        && q.grep.as_ref().is_none_or(|g| {
            [
                e.target.as_str(),
                e.label.as_str(),
                e.detail.as_deref().unwrap_or(""),
            ]
            .iter()
            .any(|s| s.to_lowercase().contains(g))
        })
}

fn size(b: u64) -> String {
    match b {
        0 => String::new(),
        b if b >= 1_000_000_000 => format!("{:.1} GB", b as f64 / 1e9),
        b if b >= 1_000_000 => format!("{:.1} MB", b as f64 / 1e6),
        b if b >= 1_000 => format!("{:.1} KB", b as f64 / 1e3),
        b => format!("{b} B"),
    }
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!(
            "{}…",
            s.chars().take(n.saturating_sub(1)).collect::<String>()
        )
    }
}

/// One entry as text: a line, and its detail indented below (cut unless
/// `verbose`).
pub fn line(e: &JournalEntry, verbose: bool) -> String {
    let when = e.at.with_timezone(&Local).format("%m-%d %H:%M:%S");
    let what = if e.label.is_empty() {
        e.target.as_str()
    } else {
        e.label.as_str()
    };
    let amount = if e.tokens > 0 {
        format!("≈{}k tok", (e.tokens + 500) / 1000)
    } else {
        size(e.bytes)
    };
    let mut out = format!("{when}  {:<12} {:>9}  {what}", e.action, amount);
    if !e.label.is_empty() && e.label != e.target && verbose {
        out.push_str(&format!("\n{:28}target: {}", "", e.target));
    }
    if let Some(d) = &e.detail {
        let d = if verbose { d.clone() } else { cut(d, 140) };
        out.push_str(&format!("\n{:28}{d}", ""));
    }
    out
}

fn print(q: &Query, e: &JournalEntry, out: &mut impl std::io::Write) -> std::io::Result<()> {
    if q.json {
        writeln!(out, "{}", serde_json::to_string(e).unwrap_or_default())
    } else {
        writeln!(out, "{}", line(e, q.verbose))
    }
}

pub fn run(engine: &Engine, args: &[String]) -> anyhow::Result<()> {
    let q = parse(args, Utc::now()).map_err(anyhow::Error::msg)?;
    if q.daemon {
        return daemon_log(&engine.store.root().join("daemon.log"), &q);
    }
    let all: Vec<JournalEntry> = engine
        .store
        .journal_since(DateTime::UNIX_EPOCH)
        .into_iter()
        .filter(|e| matches(&q, e))
        .collect();
    let skip = if q.limit == 0 {
        0
    } else {
        all.len().saturating_sub(q.limit)
    };
    let mut out = std::io::stdout().lock();
    if all.is_empty() && !q.json && !q.follow {
        writeln!(out, "nothing in the journal matches")?;
    }
    for e in &all[skip..] {
        print(&q, e, &mut out)?;
    }
    if !q.json && !q.follow && skip > 0 {
        writeln!(
            out,
            "({skip} older not shown: --all, --limit <n> or --since <30m|2h|3d|date>)"
        )?;
    }
    drop(out);
    if q.follow {
        follow(&engine.store.journal_path(), &q)?;
    }
    Ok(())
}

/// New entries as they are written; a rotated journal is followed into
/// the new file.
fn follow(path: &Path, q: &Query) -> anyhow::Result<()> {
    let mut pos = std::fs::metadata(path).map_or(0, |m| m.len());
    let mut pending = String::new();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let len = std::fs::metadata(path).map_or(0, |m| m.len());
        if len < pos {
            pos = 0; // rotated
        }
        if len == pos {
            continue;
        }
        let mut f = std::fs::File::open(path)?;
        f.seek(SeekFrom::Start(pos))?;
        let mut chunk = String::new();
        f.read_to_string(&mut chunk)?;
        pos += chunk.len() as u64;
        pending.push_str(&chunk);
        let mut out = std::io::stdout().lock();
        while let Some(i) = pending.find('\n') {
            let l: String = pending.drain(..=i).collect();
            if let Ok(e) = serde_json::from_str::<JournalEntry>(l.trim()) {
                if matches(q, &e) {
                    print(q, &e, &mut out)?;
                }
            }
        }
        out.flush()?;
    }
}

/// The background service's own log: its last lines, or followed.
fn daemon_log(path: &Path, q: &Query) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    if text.is_empty() && !q.follow {
        println!("no daemon log yet ({})", path.display());
        return Ok(());
    }
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| q.grep.as_ref().is_none_or(|g| l.to_lowercase().contains(g)))
        .collect();
    let n = if q.limit == 0 { lines.len() } else { q.limit };
    for l in &lines[lines.len().saturating_sub(n)..] {
        println!("{l}");
    }
    if q.follow {
        let mut pos = std::fs::metadata(path).map_or(0, |m| m.len());
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let len = std::fs::metadata(path).map_or(0, |m| m.len());
            if len < pos {
                pos = 0;
            }
            if len > pos {
                let mut f = std::fs::File::open(path)?;
                f.seek(SeekFrom::Start(pos))?;
                let mut s = String::new();
                f.read_to_string(&mut s)?;
                pos += s.len() as u64;
                print!("{s}");
                std::io::stdout().flush()?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
    }

    fn args(a: &[&str]) -> Vec<String> {
        std::iter::once("log")
            .chain(a.iter().copied())
            .map(String::from)
            .collect()
    }

    #[test]
    fn since_accepts_durations_and_dates() {
        assert_eq!(
            parse_since("2h", now()).unwrap(),
            now() - agent_gc_core::chrono::Duration::hours(2)
        );
        assert_eq!(
            parse_since("1w", now()).unwrap(),
            now() - agent_gc_core::chrono::Duration::days(7)
        );
        assert!(parse_since("2026-12-01", now()).unwrap() < now());
        assert!(parse_since("soon", now()).is_err());
        assert!(parse_since("5y", now()).is_err());
    }

    #[test]
    fn groups_expand_and_since_shows_the_whole_window() {
        let q = parse(&args(&["--processes", "--since", "1d"]), now()).unwrap();
        assert_eq!(q.actions, ["stop", "end", "end session", "keep", "left"]);
        assert_eq!(q.limit, 0);
        let q = parse(&args(&["--action", "trash,sources", "-n", "5"]), now()).unwrap();
        assert!(
            q.actions.contains(&"trash".to_string())
                && q.actions.contains(&"switch-off".to_string())
        );
        assert_eq!(q.limit, 5);
        assert!(parse(&args(&["--since"]), now()).is_err());
        assert!(parse(&args(&["extra"]), now()).is_err());
    }

    #[test]
    fn log_sessions_filter_shows_session_entries() {
        let q = parse(&args(&["--action", "sessions"]), now()).unwrap();
        assert_eq!(q.actions, ["session", "keep"]);
        let s = JournalEntry::new("session", "1-2").label("left · partial");
        assert!(matches(&q, &s));
        assert!(matches(&q, &JournalEntry::new("keep", "/x")));
        assert!(!matches(&q, &JournalEntry::new("end", "9")));
    }

    #[test]
    fn filters_by_action_time_and_text_in_detail() {
        let mut e = JournalEntry::new("stop", "123:456")
            .label("orphaned helper · npm exec x")
            .detail("helper of agent pid 9 (gone) · ppid 1 · npm exec @acme/mcp-server");
        e.at = now() - agent_gc_core::chrono::Duration::hours(1);
        let q = |a: &[&str]| parse(&args(a), now()).unwrap();
        assert!(matches(&q(&["--processes", "--grep", "ACME"]), &e));
        assert!(!matches(&q(&["--files"]), &e));
        assert!(!matches(&q(&["--since", "30m"]), &e));
        assert!(matches(&q(&["--since", "2h"]), &e));
    }

    #[test]
    fn line_shows_label_and_detail() {
        let e = JournalEntry::new("end", "123:456")
            .label("orphaned helper · node srv.js")
            .detail("killed (SIGKILL after 5 s)");
        let l = line(&e, false);
        assert!(l.contains("end") && l.contains("orphaned helper · node srv.js"));
        assert!(l.lines().nth(1).unwrap().trim() == "killed (SIGKILL after 5 s)");
        let long = JournalEntry::new("stop", "1:2").detail("x".repeat(500));
        assert!(line(&long, false).chars().count() < 250);
        assert!(line(&long, true).chars().count() > 500);
    }
}
