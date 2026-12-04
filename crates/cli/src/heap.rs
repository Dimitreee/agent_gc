//! `agent-gc heap`: what is in one session's context, entry by entry, raw.
//! `--all` (every live session in one table) lives in `heap_all`.

use std::io::Write;
use std::path::{Path, PathBuf};

use agent_gc_core::chrono::Local;
use agent_gc_core::engine::Engine;
use agent_gc_core::heap::base::{self, Config};
use agent_gc_core::heap::{analyze, sanitize, Entry, Heap};
use agent_gc_core::top::snapshot::SessionRow;
use agent_gc_core::{AgentKind, Installation};

use crate::progress;

/// Run `agent-gc heap …`.
pub fn run(engine: &Engine, args: &[String]) -> anyhow::Result<()> {
    let has = |f: &str| args.iter().any(|a| a == f);
    let value = |f: &str| -> Option<&str> {
        let i = args.iter().position(|a| a == f)?;
        args.get(i + 1)
            .map(String::as_str)
            .filter(|v| !v.starts_with("--"))
    };
    let json = has("--json");
    let cwd = std::env::current_dir().unwrap_or_default();
    let installs: Vec<Installation> = engine
        .installs()
        .into_iter()
        .map(|(_, i)| i)
        .filter(|i| i.agent == AgentKind::Claude)
        .collect();

    if has("--all") {
        check_all(&args[1..]).map_err(anyhow::Error::msg)?;
        return crate::heap_all::run(engine, &installs, json);
    }
    if has("--config") {
        let folder = value("--config").map(PathBuf::from).unwrap_or(cwd);
        return print_config(engine, &installs, &folder, json);
    }

    // The session: the first word that is not an option or an option's value.
    let takes_value = ["--show", "--grep"];
    let sel = args[1..]
        .iter()
        .enumerate()
        .find(|(i, a)| {
            !a.starts_with("--") && (*i == 0 || !takes_value.contains(&args[*i].as_str()))
        })
        .map(|(_, a)| a.as_str());

    let (name, transcript, install, folder) = match sel.filter(|s| s.ends_with(".jsonl")) {
        Some(path) => {
            let path = PathBuf::from(path);
            anyhow::ensure!(path.is_file(), "no transcript at {}", path.display());
            let inst = installs
                .iter()
                .find(|i| path.starts_with(&i.config_dir))
                .cloned();
            let name = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            (name, path, inst, None)
        }
        None => {
            let rows =
                progress::while_running("reading sessions", || crate::top::live_rows(engine));
            let row = resolve(&rows, sel, &cwd).map_err(anyhow::Error::msg)?;
            let Some(t) = row.transcript.clone() else {
                anyhow::bail!("no transcript found for session {}", row.name);
            };
            let inst = installs.iter().find(|i| i.id == row.install_id).cloned();
            (row.name.clone(), t, inst, Some(row.cwd.clone()))
        }
    };
    let heap = progress::while_running("reading transcript", || {
        // A transcript given by path: its own cwd decides the project's
        // servers, so it is read once to learn it.
        let folder = match folder {
            Some(f) => f,
            None => analyze(&transcript, None)?
                .cwd
                .unwrap_or_else(|| cwd.clone()),
        };
        let cfg = install
            .as_ref()
            .map(|inst| base::config(inst, &folder, &engine.store));
        analyze(&transcript, cfg)
    })?;

    let out = &mut std::io::stdout().lock();
    if let Some(id) = value("--show") {
        let id: usize = id
            .trim_start_matches('#')
            .parse()
            .map_err(|_| anyhow::anyhow!("--show takes an entry number, like 37"))?;
        let e = heap
            .entry(id)
            .ok_or_else(|| anyhow::anyhow!("no entry #{id}"))?;
        if json {
            writeln!(out, "{}", serde_json::to_string_pretty(e)?)?;
        } else {
            write!(out, "{}", raw_block(e))?;
        }
        return Ok(());
    }
    if let Some(text) = value("--grep") {
        let needle = text.to_lowercase();
        let hits: Vec<&Entry> = all(&heap)
            .filter(|e| e.raw.to_lowercase().contains(&needle))
            .collect();
        if json {
            writeln!(out, "{}", serde_json::to_string_pretty(&hits)?)?;
        } else {
            let w = width();
            for e in hits {
                writeln!(out, "{}", list_line(e, w))?;
            }
        }
        return Ok(());
    }
    if has("--jumps") {
        let jumps = heap.jumps(10);
        if json {
            let v: Vec<_> = jumps
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "turn": t,
                        "entries": t.entries.iter().filter_map(|id| heap.entry(*id)).collect::<Vec<_>>(),
                    })
                })
                .collect();
            writeln!(out, "{}", serde_json::to_string_pretty(&v)?)?;
            return Ok(());
        }
        writeln!(out, "{}", header(&name, &heap))?;
        let w = width();
        for t in jumps {
            writeln!(
                out,
                "turn {}  {}  +{}  ctx {}",
                t.index,
                t.at.with_timezone(&Local).format("%H:%M"),
                thousands(t.added.unwrap_or(0).max(0) as u64),
                thousands(t.ctx_exact as u64)
            )?;
            for e in t.entries.iter().filter_map(|id| heap.entry(*id)) {
                writeln!(out, "  {}", list_line(e, w.saturating_sub(2)))?;
            }
        }
        return Ok(());
    }
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(&heap)?)?;
        return Ok(());
    }
    writeln!(out, "{}", header(&name, &heap))?;
    if has("--raw") {
        for e in all(&heap) {
            write!(out, "{}", raw_block(e))?;
        }
        return Ok(());
    }
    let w = width();
    writeln!(out, "BASE")?;
    for e in &heap.base {
        writeln!(out, "{}", list_line(e, w))?;
    }
    writeln!(out, "CONVERSATION")?;
    for e in &heap.conversation {
        writeln!(out, "{}", list_line(e, w))?;
    }
    if !heap.not_loaded.is_empty() {
        writeln!(out, "NOT LOADED")?;
        for n in &heap.not_loaded {
            writeln!(out, "{}", not_loaded_line(n))?;
        }
    }
    if let Some(f) = hidden_footer(&heap) {
        writeln!(out, "{f}")?;
    }
    Ok(())
}

fn print_config(
    engine: &Engine,
    installs: &[Installation],
    folder: &Path,
    json: bool,
) -> anyhow::Result<()> {
    let configs: Vec<(&Installation, Config)> =
        progress::while_running("reading configuration", || {
            installs
                .iter()
                .map(|i| (i, base::config(i, folder, &engine.store)))
                .collect()
        });
    if json {
        let v: serde_json::Map<String, serde_json::Value> = configs
            .iter()
            .map(|(i, c)| (i.id.clone(), serde_json::to_value(c).unwrap_or_default()))
            .collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let w = width();
    for (inst, c) in configs {
        println!(
            "{}",
            sanitize(&format!("{} · {}", inst.label, folder.display()))
        );
        for (i, e) in c.entries.iter().enumerate() {
            let mut e = e.clone();
            e.id = i + 1;
            println!("{}", list_line(&e, w));
        }
        if !c.not_loaded.is_empty() {
            println!("NOT LOADED");
            for n in &c.not_loaded {
                println!("{}", not_loaded_line(n));
            }
        }
        println!();
    }
    Ok(())
}

/// `  name — reason (origin)`, safe for a terminal.
pub(crate) fn not_loaded_line(n: &base::NotLoaded) -> String {
    sanitize(&format!("  {} — {} ({})", n.name, n.reason, n.origin))
}

fn all(h: &Heap) -> impl Iterator<Item = &Entry> {
    h.base.iter().chain(&h.conversation)
}

/// `--all` is a table of every session: it takes `--json` and nothing else.
pub(crate) fn check_all(args: &[String]) -> Result<(), String> {
    match args
        .iter()
        .find(|a| !matches!(a.as_str(), "--all" | "--json"))
    {
        Some(a) if a.starts_with("--") => Err(format!("--all cannot be combined with {a}")),
        Some(a) => Err(format!(
            "--all shows every session; leave out {a}, or leave out --all to see {a} alone"
        )),
        None => Ok(()),
    }
}

/// Terminal width, or 80 when it is not a terminal.
pub(crate) fn width() -> usize {
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        if let Ok((w, _)) = ratatui::crossterm::terminal::size() {
            if w > 0 {
                return w as usize;
            }
        }
    }
    80
}

/// `<name> · ctx 542,118 exact · compacted 14:02 · base ≈92k · <n> entries`
pub(crate) fn header(name: &str, h: &Heap) -> String {
    let ctx = h.ctx_exact.map_or("ctx unknown".to_string(), |c| {
        format!("ctx {} exact", thousands(c as u64))
    });
    let mut parts = vec![sanitize(name), ctx];
    if let Some(t) = h.compacted_at {
        parts.push(format!(
            "compacted {}",
            t.with_timezone(&Local).format("%H:%M")
        ));
    }
    let base: u64 = h.base.iter().map(|e| e.size as u64).sum();
    parts.push(format!("base {}", size_text(base as u32, false)));
    parts.push(format!("{} entries", h.base.len() + h.conversation.len()));
    parts.join(" · ")
}

fn hidden_footer(h: &Heap) -> Option<String> {
    if h.hidden_attachments.is_empty() {
        return None;
    }
    let list: Vec<String> = h
        .hidden_attachments
        .iter()
        .map(|(k, n)| format!("{k} ×{n}"))
        .collect();
    Some(format!(
        "not shown (not sent to the model): {}",
        list.join(", ")
    ))
}

pub(crate) fn kind_name(e: &Entry) -> String {
    serde_json::to_value(e.kind)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

pub(crate) fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `60,214` when exact, `≈1.2k` or `≈340` when estimated.
pub(crate) fn size_text(n: u32, exact: bool) -> String {
    if exact {
        thousands(n as u64)
    } else if n >= 1000 {
        format!("≈{:.1}k", n as f64 / 1000.0)
    } else {
        format!("≈{n}")
    }
}

/// The session `sel` names: a row name, a session id prefix (4+ chars) or a
/// pid; without one, the most recently active session in `cwd`.
pub(crate) fn resolve<'a>(
    rows: &'a [SessionRow],
    sel: Option<&str>,
    cwd: &Path,
) -> Result<&'a SessionRow, String> {
    let names = || {
        let n: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        if n.is_empty() {
            "no live sessions".to_string()
        } else {
            format!("live sessions: {}", n.join(", "))
        }
    };
    let Some(sel) = sel else {
        return rows
            .iter()
            .filter(|r| r.cwd == cwd)
            .max_by_key(|r| r.stats.last_activity)
            .ok_or_else(|| format!("no session in {}; {}", cwd.display(), names()));
    };
    if let Some(r) = rows.iter().find(|r| r.name == sel) {
        return Ok(r);
    }
    if let Ok(pid) = sel.parse::<u32>() {
        if let Some(r) = rows.iter().find(|r| r.pid == Some(pid)) {
            return Ok(r);
        }
    }
    if sel.chars().count() >= 4 {
        let hits: Vec<&SessionRow> = rows
            .iter()
            .filter(|r| {
                r.session_id
                    .as_deref()
                    .is_some_and(|id| id.starts_with(sel))
            })
            .collect();
        match hits.as_slice() {
            [one] => return Ok(one),
            [] => {}
            many => {
                let n: Vec<&str> = many.iter().map(|r| r.name.as_str()).collect();
                return Err(format!("{sel} matches several sessions: {}", n.join(", ")));
            }
        }
    }
    Err(format!("no session {sel}; {}", names()))
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    if n == 0 {
        return String::new();
    }
    let mut t: String = s.chars().take(n - 1).collect();
    t.push('…');
    t
}

/// `#id  turn  kind  label  size`, fit to `width`.
pub(crate) fn list_line(e: &Entry, width: usize) -> String {
    let turn = e.turn.map_or("-".to_string(), |t| t.to_string());
    let left = format!(
        "{:<5} {:>4}  {:<15} ",
        format!("#{}", e.id),
        turn,
        kind_name(e)
    );
    let size = format!("{:>7}", size_text(e.size, e.size_exact));
    let room = width.saturating_sub(left.chars().count() + size.chars().count() + 1);
    let label = truncate(&sanitize(&e.label).replace(['\n', '\t'], " "), room);
    let pad = room.saturating_sub(label.chars().count());
    truncate(&format!("{left}{label}{} {size}", " ".repeat(pad)), width)
}

/// A ruled header line and the entry's raw text, safe for a terminal.
pub(crate) fn raw_block(e: &Entry) -> String {
    let turn = e.turn.map_or(String::new(), |t| format!(" · turn {t}"));
    let exact = if e.size_exact { " exact" } else { "" };
    format!(
        "── #{}{turn} · {} · {} · {}{exact} ──\n{}\n\n",
        e.id,
        kind_name(e),
        sanitize(&e.label),
        size_text(e.size, e.size_exact),
        sanitize(&e.raw)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::fixtures::session;
    use agent_gc_core::heap::Kind;
    use std::path::PathBuf;

    fn rows() -> Vec<SessionRow> {
        let mut a = session("blog-18", 11, 100, "idle", vec![]);
        a.session_id = Some("abcd1234-x".into());
        let mut b = session("api-3", 22, 100, "idle", vec![]);
        b.session_id = Some("abce9999-y".into());
        b.cwd = PathBuf::from("/work/api");
        let mut c = session("api-4", 33, 100, "idle", vec![]);
        c.session_id = Some("ffff0000-z".into());
        c.cwd = PathBuf::from("/work/api");
        c.stats.last_activity = b
            .stats
            .last_activity
            .map(|t| t + agent_gc_core::chrono::Duration::minutes(1));
        vec![a, b, c]
    }

    fn entry(size: u32, exact: bool, raw: &str) -> Entry {
        Entry {
            id: 37,
            kind: Kind::ToolResult,
            label: "Read src/some/really/long/path/to/a/file/that/goes/on/and/on.json".into(),
            turn: Some(12),
            at: None,
            raw: raw.into(),
            size,
            size_exact: exact,
            origin: None,
        }
    }

    #[test]
    fn resolve_by_name_prefix_pid_and_default_cwd() {
        let r = rows();
        let cwd = Path::new("/nowhere");
        assert_eq!(resolve(&r, Some("blog-18"), cwd).unwrap().name, "blog-18");
        assert_eq!(resolve(&r, Some("abcd"), cwd).unwrap().name, "blog-18");
        assert_eq!(resolve(&r, Some("22"), cwd).unwrap().name, "api-3");
        // Most recently active in the current directory.
        assert_eq!(
            resolve(&r, None, Path::new("/work/api")).unwrap().name,
            "api-4"
        );
        let none = resolve(&r, None, cwd).unwrap_err();
        assert!(none.contains("blog-18") && none.contains("api-3"), "{none}");
        assert!(
            resolve(&r, Some("abc"), cwd).is_err(),
            "prefix under 4 chars"
        );
    }

    #[test]
    fn resolve_ambiguous_prefix_names_both() {
        let mut r = rows();
        r[1].session_id = Some("abcd5678".into());
        let amb = resolve(&r, Some("abcd"), Path::new("/x")).unwrap_err();
        assert!(amb.contains("blog-18") && amb.contains("api-3"), "{amb}");
    }

    #[test]
    fn all_takes_json_and_nothing_else() {
        let a = |v: &[&str]| check_all(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(a(&["--all"]).is_ok());
        assert!(a(&["--json", "--all"]).is_ok());
        assert!(a(&["--all", "--raw"]).unwrap_err().contains("--raw"));
        assert!(a(&["blog-18", "--all"]).unwrap_err().contains("blog-18"));
    }

    #[test]
    fn list_line_fits_width_and_marks_estimates() {
        let exact = list_line(&entry(60_214, true, ""), 60);
        assert!(exact.chars().count() <= 60, "{exact}");
        assert!(exact.contains("60,214"), "{exact}");
        assert!(exact.starts_with("#37"), "{exact}");
        assert!(exact.contains("tool_result"), "{exact}");
        let est = list_line(&entry(1_234, false, ""), 60);
        assert!(est.contains("≈1.2k"), "{est}");
        assert!(!list_line(&entry(5, false, ""), 200).contains('\n'));
    }

    #[test]
    fn not_loaded_line_is_sanitized() {
        let n = agent_gc_core::heap::base::NotLoaded {
            kind: agent_gc_core::model::SourceKind::McpServer,
            name: "evil\x1b]0;pwned\x07".into(),
            reason: "folder not trusted in this install".into(),
            origin: "/r/.mcp.json".into(),
        };
        let l = not_loaded_line(&n);
        assert!(!l.contains('\x1b') && !l.contains('\x07'), "{l:?}");
        assert!(l.contains("folder not trusted"));
    }

    #[test]
    fn raw_escapes_are_neutralized() {
        let b = raw_block(&entry(10, true, "a\x1b[2Jb"));
        assert!(b.contains("a\u{FFFD}[2Jb"), "{b:?}");
        assert!(!b.contains('\x1b'));
        assert!(b.starts_with("── #37 · turn 12 · tool_result · "), "{b}");
    }
}
