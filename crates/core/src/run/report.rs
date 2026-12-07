//! The text report of a run, for standard error.

use std::path::Path;

use super::{Boundary, Item, Kind, Outcome, Report, Verdict};

/// Width of the column that says what an item is.
const DETAIL: usize = 44;
/// Longest command shown for a process.
const COMMAND: usize = 30;

/// A size in binary steps, as a whole number: `411 MB`.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "kB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.0} {}", UNITS[unit])
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn shortened(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut cut: String = text.chars().take(max - 1).collect();
        cut.push('…');
        cut
    }
}

/// "1 process, 1 directory": what was found, by kind; kept items do not count.
fn summary(items: &[&Item]) -> String {
    let words = [
        (Kind::Process, "process", "processes"),
        (Kind::Temp, "directory", "directories"),
        (Kind::Worktree, "worktree", "worktrees"),
        (Kind::Cache, "build cache", "build caches"),
    ];
    words
        .iter()
        .filter_map(|(kind, one, many)| {
            let n = items.iter().filter(|i| i.kind == *kind).count();
            (n > 0).then(|| plural(n, one, many))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn item_line(i: &Item) -> String {
    let path = || {
        i.path
            .as_ref()
            .map_or(String::new(), |p| p.display().to_string())
    };
    let bytes = || i.bytes.map_or(String::new(), size);
    let removed = i.outcome == Outcome::Removed;
    let (word, detail, action) = match i.kind {
        Kind::Process => {
            let mut detail = format!(
                "{:<6} {}",
                i.pid.map_or(String::new(), |p| p.to_string()),
                shortened(i.command.as_deref().unwrap_or(""), COMMAND)
            );
            if !i.ports.is_empty() {
                let ports: Vec<String> = i.ports.iter().map(|p| format!(":{p}")).collect();
                detail.push_str(&format!("   listening on {}", ports.join(", ")));
            }
            let action = match (&i.reason, removed) {
                (_, true) => "ended".to_string(),
                (Some(reason), false) if i.outcome == Outcome::Kept => {
                    format!("kept running: {reason}")
                }
                (Some(reason), false) => format!("left running: {reason}"),
                (None, false) => "left running".to_string(),
            };
            ("process", detail, action)
        }
        Kind::Temp => {
            let detail = format!(
                "{} in {}",
                bytes(),
                plural(i.entries.unwrap_or(0), "entry", "entries")
            );
            let action = if removed {
                "deleted".to_string()
            } else {
                format!("kept at {}", path())
            };
            ("temp", detail, action)
        }
        Kind::Worktree => {
            let word = match i.outcome {
                Outcome::Removed => "quarantined",
                Outcome::Left => "left",
                Outcome::Kept => "kept",
            };
            let action = match (&i.reason, removed) {
                (Some(reason), false) => format!("{word}: {reason}"),
                _ => word.to_string(),
            };
            ("worktree", format!("{}  {}", bytes(), path()), action)
        }
        Kind::Cache => (
            "cache",
            format!("{}  {}", bytes(), path()),
            "kept".to_string(),
        ),
    };
    let mut line = format!("  {word:<9}{detail:<DETAIL$}  {action}");
    if let Some(error) = &i.error {
        line.push_str(&format!(" ({error})"));
    }
    line
}

/// The first line, from the verdict and what happened to what was found.
fn head(r: &Report, counted: &[&Item]) -> String {
    let id = &r.run;
    if r.verdict == Verdict::Clean {
        return format!("agent-gc run {id}: clean");
    }
    if counted.is_empty() {
        return format!("agent-gc run {id}: nothing found, but not everything could be checked");
    }
    let left = counted.iter().any(|i| i.outcome == Outcome::Left);
    let what = if counted.iter().any(|i| i.error.is_some()) {
        "some could not be removed".to_string()
    } else if left && counted.iter().any(|i| i.outcome == Outcome::Removed) {
        "some left in place".to_string()
    } else if left {
        "left in place".to_string()
    } else if r.verdict == Verdict::Unknown {
        "removed; not everything could be checked".to_string()
    } else {
        "removed".to_string()
    };
    format!("agent-gc run {id}: left {} — {what}", summary(counted))
}

/// The report as lines of text. `run_dir_kept` is the run directory when it
/// was kept (report mode); it is named unless an item line already does.
pub fn text(r: &Report, run_dir_kept: Option<&Path>) -> String {
    let counted: Vec<&Item> = r
        .items
        .iter()
        .filter(|i| i.outcome != Outcome::Kept)
        .collect();
    let mut lines = vec![head(r, &counted)];
    lines.extend(r.items.iter().map(item_line));
    let by = match r.boundary {
        Boundary::Descendants => "processes (by descent)",
        Boundary::Marker => "processes (by marker)",
        Boundary::Recorded => "processes (recorded or by marker)",
    };
    let checked: Vec<&str> = r
        .checked
        .iter()
        .map(|c| if c == "processes" { by } else { c.as_str() })
        .collect();
    lines.push(format!("checked: {}", checked.join(", ")));
    lines.push(format!("not checked: {}", r.not_checked.join(", ")));
    if r.unattributed_processes > 0 {
        lines.push(format!(
            "could not be attributed: {}",
            plural(r.unattributed_processes, "process", "processes")
        ));
    }
    if matches!(r.boundary, Boundary::Marker | Boundary::Recorded) {
        lines.push("processes are found by a marker in their environment;".into());
        lines.push("a process that clears its environment is not seen".into());
    }
    lines.extend(r.unknown.iter().map(|reason| format!("unknown: {reason}")));
    if let Some(dir) = run_dir_kept {
        let named = r.items.iter().any(|i| {
            i.kind == Kind::Temp && i.outcome != Outcome::Removed && i.path.as_deref() == Some(dir)
        });
        if !named {
            lines.push(format!("run directory kept at {}", dir.display()));
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::{verdict, Boundary, Item, Kind, Mode, Outcome, Report, Verdict};
    use std::path::PathBuf;

    fn item(kind: Kind, outcome: Outcome) -> Item {
        Item {
            kind,
            outcome,
            pid: None,
            command: None,
            ports: vec![],
            attributed_by: None,
            path: None,
            bytes: None,
            entries: None,
            error: None,
            reason: None,
        }
    }

    fn report(items: Vec<Item>, boundary: Boundary) -> Report {
        Report {
            schema: 1,
            run: "7f3a01bc".into(),
            command: vec!["claude".into()],
            started: chrono::Utc::now(),
            seconds: 1.0,
            agent_status: Some(0),
            status: 0,
            mode: Mode::Clean,
            boundary,
            verdict: Verdict::Clean,
            items,
            checked: vec![
                "processes".into(),
                "temp files".into(),
                "worktrees".into(),
                "build caches".into(),
            ],
            not_checked: vec![
                "files outside the project".into(),
                "shared stores (Docker, uv, npm)".into(),
            ],
            unattributed_processes: 0,
            unknown: vec![],
        }
    }

    /// The text of a report whose verdict follows from its items, as `run`
    /// makes it.
    fn render(r: &Report, kept: Option<&std::path::Path>) -> String {
        let mut r = r.clone();
        r.verdict = verdict(&r.items, &r.unknown);
        text(&r, kept)
    }

    fn leftovers() -> Vec<Item> {
        let mut process = item(Kind::Process, Outcome::Removed);
        process.pid = Some(48211);
        process.command = Some("python3 -m http.server 8000".into());
        process.ports = vec![8000];
        process.attributed_by = Some("marker".into());
        let mut temp = item(Kind::Temp, Outcome::Removed);
        temp.path = Some(PathBuf::from("/tmp/agent-gc-501/7f3a01bc"));
        temp.bytes = Some(431_000_000);
        temp.entries = Some(3);
        vec![process, temp]
    }

    #[test]
    fn clean_text_is_one_line_plus_checked() {
        let text = render(&report(vec![], Boundary::Descendants), None);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "agent-gc run 7f3a01bc: clean");
        assert!(lines.iter().any(|l| l.starts_with("checked: ")), "{text}");
        assert!(
            lines.iter().any(|l| l.starts_with("not checked: ")),
            "{text}"
        );
        assert!(!text.contains("could not be attributed"), "{text}");
        assert_eq!(lines.len(), 3, "{text}");
    }

    #[test]
    fn text_lists_each_item_with_what_was_done() {
        let text = render(&report(leftovers(), Boundary::Marker), None);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "agent-gc run 7f3a01bc: left 1 process, 1 directory — removed"
        );
        assert!(lines[1].contains("listening on :8000"), "{text}");
        assert!(lines[1].contains("48211"), "{text}");
        assert!(lines[1].trim_end().ends_with("ended"), "{text}");
        assert!(lines[2].contains("411 MB"), "{text}");
        assert!(lines[2].trim_end().ends_with("deleted"), "{text}");
    }

    #[test]
    fn text_names_the_marker_limit() {
        let marker = render(&report(vec![], Boundary::Marker), None);
        assert!(
            marker.contains("a process that clears its environment is not seen"),
            "{marker}"
        );
        let descendants = render(&report(vec![], Boundary::Descendants), None);
        assert!(!descendants.contains("clears its environment"));
    }

    #[test]
    fn text_fits_80_columns_for_short_commands() {
        let mut r = report(leftovers(), Boundary::Marker);
        let mut watcher = item(Kind::Process, Outcome::Left);
        watcher.pid = Some(48230);
        watcher.command = Some("node watch.js".into());
        r.items.insert(1, watcher);
        r.unattributed_processes = 2;
        let text = render(&r, None);
        for line in text.lines() {
            assert!(line.chars().count() <= 80, "too wide: {line:?}");
        }
    }

    #[test]
    fn report_mode_says_left_in_place_and_where_the_files_are() {
        let mut items = leftovers();
        for i in &mut items {
            i.outcome = Outcome::Left;
        }
        let mut cache = item(Kind::Cache, Outcome::Kept);
        cache.path = Some(PathBuf::from("/work/target"));
        cache.bytes = Some(2048);
        items.push(cache);
        let mut r = report(items, Boundary::Marker);
        r.mode = Mode::Report;
        r.unattributed_processes = 1;
        r.unknown = vec!["the worktree list of the project could not be read".into()];
        let kept = PathBuf::from("/tmp/agent-gc-501/7f3a01bc");
        let text = render(&r, Some(&kept));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "agent-gc run 7f3a01bc: left 1 process, 1 directory — left in place"
        );
        assert!(lines[1].trim_end().ends_with("left running"), "{text}");
        assert!(
            lines[2]
                .trim_end()
                .ends_with("kept at /tmp/agent-gc-501/7f3a01bc"),
            "{text}"
        );
        assert!(lines[3].contains("2 kB") && lines[3].trim_end().ends_with("kept"));
        let counted = lines
            .iter()
            .position(|l| *l == "could not be attributed: 1 process")
            .expect(&text);
        assert!(lines[counted + 1].starts_with("processes are found by a marker"));
        assert!(lines.contains(&"unknown: the worktree list of the project could not be read"));
    }

    #[test]
    fn an_error_says_some_could_not_be_removed() {
        let mut items = leftovers();
        items[0].outcome = Outcome::Left;
        items[0].error = Some("operation not permitted".into());
        let text = render(&report(items, Boundary::Descendants), None);
        assert!(
            text.lines()
                .next()
                .unwrap()
                .ends_with("— some could not be removed"),
            "{text}"
        );
        assert!(text.contains("operation not permitted"), "{text}");
    }

    #[test]
    fn sizes_use_binary_steps() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(1023), "1023 B");
        assert_eq!(size(2048), "2 kB");
        assert_eq!(size(431_000_000), "411 MB");
        assert_eq!(size(3 * 1024 * 1024 * 1024), "3 GB");
    }

    fn first_line(r: &Report) -> String {
        render(r, None).lines().next().unwrap().to_string()
    }

    #[test]
    fn nothing_counted_but_unknown_is_not_clean() {
        let mut cache = item(Kind::Cache, Outcome::Kept);
        cache.path = Some(PathBuf::from("/work/target"));
        for items in [vec![], vec![cache]] {
            let mut r = report(items.clone(), Boundary::Marker);
            r.unknown = vec!["no access to /proc".into()];
            assert_eq!(
                first_line(&r),
                "agent-gc run 7f3a01bc: nothing found, but not everything could be checked"
            );
            let mut r = report(items, Boundary::Marker);
            r.unattributed_processes = 1;
            assert_eq!(first_line(&r), "agent-gc run 7f3a01bc: clean");
        }
    }

    #[test]
    fn all_removed_but_unknown_says_so() {
        let mut r = report(leftovers(), Boundary::Marker);
        r.unattributed_processes = 1;
        assert_eq!(
            first_line(&r),
            "agent-gc run 7f3a01bc: left 1 process, 1 directory — removed"
        );
        r.unknown = vec!["the worktree list of the project could not be read".into()];
        assert_eq!(
            first_line(&r),
            "agent-gc run 7f3a01bc: left 1 process, 1 directory — removed; \
             not everything could be checked"
        );
    }

    #[test]
    fn some_removed_some_left_is_not_removed() {
        let mut items = leftovers();
        items[1].outcome = Outcome::Left;
        let r = report(items, Boundary::Marker);
        assert_eq!(
            first_line(&r),
            "agent-gc run 7f3a01bc: left 1 process, 1 directory — some left in place"
        );
    }

    #[test]
    fn all_left_without_error_is_left_in_place() {
        let mut items = leftovers();
        for i in &mut items {
            i.outcome = Outcome::Left;
        }
        let r = report(items, Boundary::Marker);
        assert_eq!(
            first_line(&r),
            "agent-gc run 7f3a01bc: left 1 process, 1 directory — left in place"
        );
    }

    #[test]
    fn a_worktree_line_says_why_it_was_left_or_kept() {
        let tree = |outcome: Outcome, reason: Option<&str>, error: Option<&str>| {
            let mut i = item(Kind::Worktree, outcome);
            i.path = Some(PathBuf::from("/work/wt"));
            i.bytes = Some(2048);
            i.reason = reason.map(str::to_string);
            i.error = error.map(str::to_string);
            item_line(&i)
        };
        let line = tree(
            Outcome::Left,
            Some("has work that exists nowhere else"),
            None,
        );
        assert!(
            line.ends_with("left: has work that exists nowhere else"),
            "{line}"
        );
        let line = tree(
            Outcome::Left,
            Some("another run is in progress; it may be that run's"),
            None,
        );
        assert!(
            line.ends_with("left: another run is in progress; it may be that run's"),
            "{line}"
        );
        let line = tree(Outcome::Kept, Some("a reason"), None);
        assert!(line.ends_with("kept: a reason"), "{line}");
        let line = tree(Outcome::Left, None, Some("permission denied"));
        assert!(line.ends_with("left (permission denied)"), "{line}");
        assert!(tree(Outcome::Removed, None, None).ends_with("quarantined"));
    }

    #[test]
    fn a_process_left_with_a_reason_says_it() {
        let mut i = item(Kind::Process, Outcome::Left);
        i.pid = Some(4242);
        i.command = Some("sleep 300".into());
        i.reason = Some("may belong to a process that ran before the run started".into());
        let line = item_line(&i);
        assert!(
            line.ends_with("left running: may belong to a process that ran before the run started"),
            "{line}"
        );
    }
}
