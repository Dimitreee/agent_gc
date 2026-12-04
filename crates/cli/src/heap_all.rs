//! `agent-gc heap --all`: every live session's context in one table, and the
//! base entries that several sessions load.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

use agent_gc_core::engine::Engine;
use agent_gc_core::heap::base::{self, Config};
use agent_gc_core::heap::{analyze, sanitize, Entry, Heap, Kind};
use agent_gc_core::{AgentKind, Installation};
use serde::Serialize;

use crate::heap::kind_name;
use crate::progress;

/// Tokens, and whether every part of the sum was exact.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sum {
    pub tokens: u64,
    pub exact: bool,
}

impl Default for Sum {
    fn default() -> Self {
        Sum {
            tokens: 0,
            exact: true,
        }
    }
}

impl Sum {
    fn add(&mut self, e: &Entry) {
        self.tokens += e.size as u64;
        self.exact &= e.size_exact;
    }

    fn of<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Sum {
        let mut s = Sum::default();
        for e in entries {
            s.add(e);
        }
        s
    }
}

/// The heaviest conversation entry of a session.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub(crate) struct Biggest {
    pub id: usize,
    pub kind: String,
    pub label: String,
    pub size: u32,
    pub size_exact: bool,
}

/// One session, summed by what its context is made of.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub(crate) struct Summary {
    pub name: String,
    /// Exact context of the last reply; `None` before the first one.
    pub ctx: Option<u32>,
    pub entries: usize,
    pub base: Sum,
    /// Your messages, the agent's replies, the compaction summary, images.
    pub text: Sum,
    /// Tool calls with their input.
    pub tools: Sum,
    /// Tool and subagent results.
    pub results: Sum,
    /// System reminders, hook output, file-change notices.
    pub injected: Sum,
    pub biggest: Option<Biggest>,
    /// Why the session could not be read; the sums are then empty.
    pub error: Option<String>,
}

/// A base entry that two or more sessions load.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub(crate) struct Shared {
    pub kind: String,
    pub label: String,
    pub sessions: usize,
    pub total: Sum,
}

pub(crate) fn summarize(name: &str, h: &Heap) -> Summary {
    let of = |kinds: &[Kind]| Sum::of(h.conversation.iter().filter(|e| kinds.contains(&e.kind)));
    let biggest = h
        .conversation
        .iter()
        // The first of equals, so the answer does not depend on the order.
        .rev()
        .max_by_key(|e| e.size)
        .map(|e| Biggest {
            id: e.id,
            kind: kind_name(e),
            label: e.label.clone(),
            size: e.size,
            size_exact: e.size_exact,
        });
    Summary {
        name: name.to_string(),
        ctx: h.ctx_exact,
        entries: h.base.len() + h.conversation.len(),
        base: Sum::of(&h.base),
        text: of(&[
            Kind::User,
            Kind::Assistant,
            Kind::CompactSummary,
            Kind::Image,
        ]),
        tools: of(&[Kind::ToolCall]),
        results: of(&[Kind::ToolResult, Kind::SubagentResult]),
        injected: of(&[Kind::Injected]),
        biggest,
        error: None,
    }
}

fn unread(name: &str, why: String) -> Summary {
    Summary {
        error: Some(why),
        ..summarize(name, &Heap::default())
    }
}

/// `skills (105)` and `skills (98)` are the same thing in two sessions.
fn shared_label(label: &str) -> &str {
    let Some(rest) = label.strip_suffix(')') else {
        return label;
    };
    match rest.rsplit_once(" (") {
        Some((name, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => label,
    }
}

/// Base entries found in two or more of `heaps`, the costliest first.
pub(crate) fn shared(heaps: &[&Heap]) -> Vec<Shared> {
    let mut by_key: BTreeMap<(String, String), (usize, Sum)> = BTreeMap::new();
    for h in heaps {
        // An entry repeated inside one session still counts as one session.
        let mut seen: BTreeMap<(String, String), Sum> = BTreeMap::new();
        for e in &h.base {
            seen.entry((kind_name(e), shared_label(&e.label).to_string()))
                .or_default()
                .add(e);
        }
        for (key, sum) in seen {
            let slot = by_key.entry(key).or_default();
            slot.0 += 1;
            slot.1.tokens += sum.tokens;
            slot.1.exact &= sum.exact;
        }
    }
    let mut out: Vec<Shared> = by_key
        .into_iter()
        // A server whose tools are not counted costs nothing that can be shown.
        .filter(|(_, (n, sum))| *n >= 2 && sum.tokens > 0)
        .map(|((kind, label), (sessions, total))| Shared {
            kind,
            label,
            sessions,
            total,
        })
        .collect();
    out.sort_by(|a, b| {
        b.total
            .tokens
            .cmp(&a.total.tokens)
            .then_with(|| a.label.cmp(&b.label))
    });
    out
}

/// `409.8k` when exact, `≈51.7k` when any part was estimated, `-` for nothing.
pub(crate) fn compact(s: Sum) -> String {
    if s.tokens == 0 {
        return "-".to_string();
    }
    let n = if s.tokens >= 1000 {
        format!("{:.1}k", s.tokens as f64 / 1000.0)
    } else {
        s.tokens.to_string()
    };
    if s.exact {
        n
    } else {
        format!("≈{n}")
    }
}

fn clip(s: &str, n: usize) -> String {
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

fn one_line(s: &str) -> String {
    sanitize(s).replace(['\n', '\t'], " ")
}

const NUM: usize = 8;

/// The table: one line per session, the largest context first, then a total.
pub(crate) fn table(sessions: &[Summary], width: usize) -> Vec<String> {
    let mut rows: Vec<&Summary> = sessions.iter().collect();
    rows.sort_by(|a, b| b.ctx.cmp(&a.ctx).then_with(|| a.name.cmp(&b.name)));
    let name_w = rows
        .iter()
        .map(|s| s.name.chars().count())
        .chain(["SESSION".len(), "total".len()])
        .max()
        .unwrap_or(0)
        .min(24);
    let line = |name: &str, cells: [String; 6], tail: &str| {
        let mut l = format!("{:<name_w$}", clip(&one_line(name), name_w));
        for c in cells {
            l.push_str(&format!(" {c:>NUM$}"));
        }
        let room = width.saturating_sub(l.chars().count() + 2);
        if !tail.is_empty() && room > 0 {
            l.push_str("  ");
            l.push_str(&clip(tail, room));
        }
        l
    };
    let ctx = |c: Option<u32>| {
        c.map_or("?".to_string(), |c| {
            compact(Sum {
                tokens: c as u64,
                exact: true,
            })
        })
    };
    let mut out = vec![line(
        "SESSION",
        ["CTX", "BASE", "TEXT", "TOOLS", "RESULTS", "INJECTED"].map(String::from),
        "BIGGEST ENTRY",
    )];
    let mut total = [Sum::default(); 5];
    let mut total_ctx = 0u64;
    for s in &rows {
        if let Some(why) = &s.error {
            out.push(line(&s.name, std::array::from_fn(|_| "?".into()), why));
            continue;
        }
        let parts = [s.base, s.text, s.tools, s.results, s.injected];
        for (t, p) in total.iter_mut().zip(parts) {
            t.tokens += p.tokens;
            t.exact &= p.exact;
        }
        total_ctx += s.ctx.unwrap_or(0) as u64;
        let tail = s.biggest.as_ref().map_or(String::new(), |b| {
            format!(
                "{} #{} {} {}",
                compact(Sum {
                    tokens: b.size as u64,
                    exact: b.size_exact
                }),
                b.id,
                b.kind,
                one_line(&b.label)
            )
        });
        let [base, text, tools, results, injected] = parts.map(compact);
        out.push(line(
            &s.name,
            [ctx(s.ctx), base, text, tools, results, injected],
            &tail,
        ));
    }
    if rows.len() > 1 {
        let [base, text, tools, results, injected] = total.map(compact);
        out.push(line(
            "total",
            [
                compact(Sum {
                    tokens: total_ctx,
                    exact: true,
                }),
                base,
                text,
                tools,
                results,
                injected,
            ],
            "",
        ));
    }
    out
}

/// `SHARED BASE` lines: what several sessions load, and what it costs in all.
pub(crate) fn shared_lines(shared: &[Shared], width: usize) -> Vec<String> {
    shared
        .iter()
        .map(|s| {
            let left = format!("{:<13} ", s.kind);
            let right = format!(" ×{:<3} {:>NUM$}", s.sessions, compact(s.total));
            let room = width.saturating_sub(left.chars().count() + right.chars().count());
            let label = clip(&one_line(&s.label), room);
            let pad = room.saturating_sub(label.chars().count());
            format!("{left}{label}{}{right}", " ".repeat(pad))
        })
        .collect()
}

/// Run `agent-gc heap --all`.
pub fn run(engine: &Engine, installs: &[Installation], json: bool) -> anyhow::Result<()> {
    let rows = progress::while_running("reading sessions", || crate::top::live_rows(engine));
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|r| r.agent == AgentKind::Claude)
        .collect();
    anyhow::ensure!(!rows.is_empty(), "no live Claude Code sessions");

    let heaps: Vec<Result<Heap, String>> = progress::while_running("reading transcripts", || {
        // One configuration per install and folder, however many sessions share it.
        let mut configs: BTreeMap<(String, PathBuf), Option<Config>> = BTreeMap::new();
        for r in &rows {
            configs
                .entry((r.install_id.clone(), r.cwd.clone()))
                .or_insert_with(|| {
                    installs
                        .iter()
                        .find(|i| i.id == r.install_id)
                        .map(|i| base::config(i, &r.cwd, &engine.store))
                });
        }
        std::thread::scope(|scope| {
            let jobs: Vec<_> = rows
                .iter()
                .map(|r| {
                    let cfg = configs
                        .get(&(r.install_id.clone(), r.cwd.clone()))
                        .cloned()
                        .flatten();
                    scope.spawn(move || match &r.transcript {
                        Some(t) => analyze(t, cfg).map_err(|e| e.to_string()),
                        None => Err("no transcript found".to_string()),
                    })
                })
                .collect();
            jobs.into_iter()
                .map(|j| {
                    j.join()
                        .unwrap_or_else(|_| Err("could not be read".to_string()))
                })
                .collect()
        })
    });

    let sessions: Vec<Summary> = rows
        .iter()
        .zip(&heaps)
        .map(|(r, h)| match h {
            Ok(h) => summarize(&r.name, h),
            Err(why) => unread(&r.name, why.clone()),
        })
        .collect();
    let read: Vec<&Heap> = heaps.iter().filter_map(|h| h.as_ref().ok()).collect();
    let shared = shared(&read);

    let out = &mut std::io::stdout().lock();
    if json {
        let v = serde_json::json!({ "sessions": sessions, "shared": shared });
        writeln!(out, "{}", serde_json::to_string_pretty(&v)?)?;
        return Ok(());
    }
    let w = crate::heap::width();
    for l in table(&sessions, w) {
        writeln!(out, "{l}")?;
    }
    if !shared.is_empty() {
        writeln!(out, "\nSHARED BASE (loaded by two or more sessions)")?;
        for l in shared_lines(&shared, w) {
            writeln!(out, "{l}")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(id: usize, kind: Kind, label: &str, size: u32, exact: bool) -> Entry {
        Entry {
            id,
            kind,
            label: label.into(),
            turn: None,
            at: None,
            raw: String::new(),
            size,
            size_exact: exact,
            origin: None,
        }
    }

    fn heap(ctx: u32, skills: &str) -> Heap {
        Heap {
            ctx_exact: Some(ctx),
            base: vec![
                e(1, Kind::Unreadable, "system prompt", 36_000, false),
                e(2, Kind::Listing, skills, 7_500, false),
            ],
            conversation: vec![
                e(3, Kind::User, "hello", 8, false),
                e(4, Kind::Assistant, "hi", 40, true),
                e(5, Kind::ToolCall, "Bash ls", 200, true),
                e(6, Kind::ToolResult, "Bash ls", 9_000, true),
                e(7, Kind::SubagentResult, "Explore", 1_000, true),
                e(8, Kind::Injected, "date", 7, false),
                e(9, Kind::CompactSummary, "summary", 100, true),
            ],
            ..Heap::default()
        }
    }

    #[test]
    fn summary_adds_every_entry_to_exactly_one_column() {
        let h = heap(60_000, "skills (105)");
        let s = summarize("blog-18", &h);
        assert_eq!(s.ctx, Some(60_000));
        assert_eq!(s.entries, 9);
        assert_eq!(
            s.base,
            Sum {
                tokens: 43_500,
                exact: false
            }
        );
        assert_eq!(
            s.text,
            Sum {
                tokens: 148,
                exact: false
            }
        );
        assert_eq!(
            s.tools,
            Sum {
                tokens: 200,
                exact: true
            }
        );
        assert_eq!(
            s.results,
            Sum {
                tokens: 10_000,
                exact: true
            }
        );
        assert_eq!(
            s.injected,
            Sum {
                tokens: 7,
                exact: false
            }
        );
        let all: u64 = [s.base, s.text, s.tools, s.results, s.injected]
            .iter()
            .map(|p| p.tokens)
            .sum();
        let every: u64 = h
            .base
            .iter()
            .chain(&h.conversation)
            .map(|e| e.size as u64)
            .sum();
        assert_eq!(all, every);
    }

    #[test]
    fn biggest_is_a_conversation_entry_never_the_base() {
        let s = summarize("x", &heap(1, "skills (1)"));
        let b = s.biggest.unwrap();
        assert_eq!((b.id, b.kind.as_str(), b.size), (6, "tool_result", 9_000));
        assert!(summarize("x", &Heap::default()).biggest.is_none());
    }

    #[test]
    fn shared_base_groups_across_sessions_whatever_the_count_in_the_label() {
        let (a, b) = (heap(1, "skills (105)"), heap(1, "skills (98)"));
        let mut c = heap(1, "skills (7)");
        c.base.push(e(10, Kind::McpServer, "meshy", 400, false));
        let (mut a, mut b) = (a, b);
        a.base.push(e(11, Kind::McpServer, "codex", 0, false));
        b.base.push(e(11, Kind::McpServer, "codex", 0, false));
        let s = shared(&[&a, &b, &c]);
        // The costliest first; a server only one session loads is not shared,
        // and one that costs nothing is not worth a line.
        assert_eq!(s.len(), 2, "{s:?}");
        assert_eq!(
            (s[0].label.as_str(), s[0].sessions, s[0].total.tokens),
            ("system prompt", 3, 108_000)
        );
        assert_eq!(
            (
                s[1].kind.as_str(),
                s[1].label.as_str(),
                s[1].sessions,
                s[1].total.tokens
            ),
            ("listing", "skills", 3, 22_500)
        );
    }

    #[test]
    fn an_entry_twice_in_one_session_is_one_session() {
        let mut a = heap(1, "skills (1)");
        a.base
            .push(e(10, Kind::Instructions, "CLAUDE.md", 5, false));
        a.base
            .push(e(11, Kind::Instructions, "CLAUDE.md", 5, false));
        let s = shared(&[&a, &heap(1, "skills (1)")]);
        assert!(s.iter().all(|x| x.label != "CLAUDE.md"), "{s:?}");
    }

    #[test]
    fn labels_that_only_look_like_counts_are_kept_whole() {
        assert_eq!(shared_label("skills (105)"), "skills");
        assert_eq!(shared_label("notes (draft)"), "notes (draft)");
        assert_eq!(shared_label("plain"), "plain");
        assert_eq!(shared_label("()"), "()");
    }

    #[test]
    fn compact_marks_estimates_and_empties() {
        let s = |tokens, exact| Sum { tokens, exact };
        assert_eq!(compact(s(409_811, true)), "409.8k");
        assert_eq!(compact(s(51_700, false)), "≈51.7k");
        assert_eq!(compact(s(340, false)), "≈340");
        assert_eq!(compact(s(0, true)), "-");
    }

    #[test]
    fn table_is_largest_first_fits_the_width_and_ends_with_a_total() {
        let small = summarize("small", &heap(10_000, "skills (1)"));
        let big = summarize("big\x1b[2J", &heap(400_000, "skills (1)"));
        let gone = unread("gone", "no transcript found".into());
        let t = table(&[small, gone, big], 100);
        assert!(t[0].starts_with("SESSION"), "{}", t[0]);
        assert!(t[0].contains("BIGGEST ENTRY"));
        assert!(t[1].starts_with("big"), "{t:#?}");
        assert!(
            t[1].contains("400.0k") && t[1].contains("≈43.5k"),
            "{}",
            t[1]
        );
        assert!(t[1].contains("9.0k #6 tool_result Bash ls"), "{}", t[1]);
        assert!(t[2].starts_with("small"));
        assert!(t[3].starts_with("gone") && t[3].contains("no transcript found"));
        let total = t.last().unwrap();
        assert!(
            total.starts_with("total") && total.contains("410.0k") && total.contains("≈87.0k"),
            "{total}"
        );
        for l in &t {
            assert!(l.chars().count() <= 100, "{l}");
            assert!(!l.contains('\x1b'), "{l:?}");
        }
        // One session: nothing to add up.
        let one = table(&[summarize("only", &heap(1, "s"))], 100);
        assert_eq!(one.len(), 2, "{one:#?}");
    }

    #[test]
    fn shared_lines_show_how_many_sessions_and_the_total() {
        let (a, b) = (heap(1, "skills (105)"), heap(1, "skills (98)"));
        let l = shared_lines(&shared(&[&a, &b]), 60);
        assert!(
            l[0].contains("system prompt") && l[0].contains("×2"),
            "{l:#?}"
        );
        assert!(l[0].trim_end().ends_with("≈72.0k"), "{}", l[0]);
        assert!(l[1].starts_with("listing") && l[1].contains("skills"));
        assert!(l.iter().all(|x| x.chars().count() <= 60), "{l:#?}");
    }
}
