//! Drawing the `top` screen like htop: a summary header, narrow number
//! columns on the left, the session / agent tree filling the rest of the
//! width, status and keys at the bottom.

use super::screen::{key_of, running, Kind, ProcStat, Shown, SortKey, TopScreen};
use std::path::Path;

use super::heap_view::{HeapView, Tab};
use crate::heap as heap_cli;
use agent_gc_core::chrono::{DateTime, Local, Utc};
use agent_gc_core::heap::sanitize;
use agent_gc_core::top::limits::{AccountLimits, Share};
use agent_gc_core::top::snapshot::{Load, SessionRow};
use agent_gc_core::top::stall::short_duration;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use ratatui::Frame;

/// Narrowest the SESSION / AGENT column gets before columns are dropped.
const MIN_NAME: usize = 24;
/// Context tokens per bar cell; the bar has 8 cells.
const PER_CELL: u64 = 64_000;

fn fit(s: &str, w: usize) -> String {
    let mut out: String = s.chars().take(w).collect();
    let n = out.chars().count();
    out.extend(std::iter::repeat_n(' ', w - n));
    out
}

pub(super) fn tilde(p: &Path, home: &Path) -> String {
    match p.strip_prefix(home) {
        Ok(rest) if !home.as_os_str().is_empty() => format!("~/{}", rest.display()),
        _ => p.display().to_string(),
    }
}

fn bar(ctx: Option<u32>) -> String {
    const PART: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let eighths = (u64::from(ctx.unwrap_or(0)) * 8 / PER_CELL).min(64) as usize;
    fit(
        &format!("{}{}", "█".repeat(eighths / 8), PART[eighths % 8]),
        8,
    )
}

fn signed(n: i64) -> String {
    let t = crate::tokens(n.unsigned_abs().min(u64::from(u32::MAX)) as u32);
    if n < 0 {
        format!("-{t}")
    } else {
        format!("+{t}")
    }
}

fn ago(t: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(t) = t else { return "—".into() };
    let s = (now - t).num_seconds().max(0);
    match s {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// A number column: what it shows, its title, its width (without the space
/// after it), and the sort key it stands for.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Col {
    Pid,
    Cpu,
    Mem,
    Disk,
    Ctx,
    Share,
    Growth,
    State,
    Cmp,
    Model,
    Ago,
}

impl Col {
    const ALL: [Col; 11] = [
        Col::Pid,
        Col::Cpu,
        Col::Mem,
        Col::Disk,
        Col::Ctx,
        Col::Share,
        Col::Growth,
        Col::State,
        Col::Cmp,
        Col::Model,
        Col::Ago,
    ];
    /// Dropped first to last when the terminal is narrow.
    const DROP: [Col; 8] = [
        Col::Model,
        Col::Cmp,
        Col::Disk,
        Col::Growth,
        Col::Mem,
        Col::Cpu,
        Col::Pid,
        Col::Share,
    ];

    fn title(self) -> &'static str {
        match self {
            Col::Pid => "PID",
            Col::Cpu => "%CPU",
            Col::Mem => "MEM",
            Col::Disk => "DISK",
            Col::Ctx => "CTX",
            Col::Share => "5h",
            Col::Growth => "+10m",
            Col::State => "STATE",
            Col::Cmp => "CMP",
            Col::Model => "MODEL",
            Col::Ago => "AGO",
        }
    }

    fn width(self) -> usize {
        match self {
            Col::Pid => 6,
            Col::Cpu => 5,
            Col::Mem => 5,
            Col::Disk => 5,
            Col::Ctx => 14, // "713k ████████"
            Col::Share => 5,
            Col::Growth => 6,
            Col::State => 7,
            Col::Cmp => 3,
            Col::Model => 9,
            Col::Ago => 4,
        }
    }

    /// Text columns are left-aligned, numbers right-aligned.
    fn left(self) -> bool {
        matches!(self, Col::State | Col::Model)
    }

    fn sort(self) -> Option<SortKey> {
        Some(match self {
            Col::Pid => SortKey::Pid,
            Col::Cpu => SortKey::Cpu,
            Col::Mem => SortKey::Mem,
            Col::Disk => SortKey::Disk,
            Col::Ctx => SortKey::Ctx,
            Col::Share => SortKey::Share,
            Col::Growth => SortKey::Growth,
            Col::State => SortKey::State,
            Col::Ago => SortKey::Ago,
            Col::Cmp | Col::Model => return None,
        })
    }
}

/// The number columns that fit with at least `MIN_NAME` left for the tree,
/// and the width the tree gets (all the rest).
struct Cols {
    on: Vec<Col>,
    name: usize,
}

impl Cols {
    fn of(width: usize) -> Cols {
        let mut on: Vec<Col> = Col::ALL.to_vec();
        let used = |on: &[Col]| on.iter().map(|c| c.width() + 1).sum::<usize>();
        for drop in Col::DROP {
            if width.saturating_sub(used(&on)) >= MIN_NAME {
                break;
            }
            on.retain(|c| *c != drop);
        }
        let name = width.saturating_sub(used(&on));
        Cols { on, name }
    }

    fn cell(c: Col, text: &str) -> String {
        let w = c.width();
        let t: String = text.chars().take(w).collect();
        if c.left() {
            format!("{t:<w$} ")
        } else {
            format!("{t:>w$} ")
        }
    }
}

/// Values of one line, by column (missing ones are blank).
#[derive(Default)]
struct Cells {
    pid: String,
    cpu: String,
    mem: String,
    disk: String,
    ctx: String,
    bar: String,
    ctx_style: Style,
    share: String,
    growth: String,
    state: String,
    cmp: String,
    model: String,
    ago: String,
}

impl Cells {
    fn spans<'a>(&self, c: &Cols, name: Vec<Span<'a>>) -> Vec<Span<'a>> {
        let mut v = Vec::new();
        for &col in &c.on {
            let text = match col {
                Col::Pid => &self.pid,
                Col::Cpu => &self.cpu,
                Col::Mem => &self.mem,
                Col::Disk => &self.disk,
                Col::Ctx => {
                    v.push(Span::styled(
                        format!("{:>5} {} ", self.ctx, fit(&self.bar, 8)),
                        self.ctx_style,
                    ));
                    continue;
                }
                Col::Share => &self.share,
                Col::Growth => &self.growth,
                Col::State => &self.state,
                Col::Cmp => &self.cmp,
                Col::Model => &self.model,
                Col::Ago => &self.ago,
            };
            v.push(Span::raw(Cols::cell(col, text)));
        }
        v.extend(name);
        v
    }
}

/// `434M`, `1.2G`, `980K`: memory as top prints it.
fn mem(b: u64) -> String {
    const K: f64 = 1024.0;
    let b = b as f64;
    if b >= K * K * K {
        format!("{:.1}G", b / (K * K * K))
    } else if b >= K * K {
        format!("{:.0}M", b / (K * K))
    } else {
        format!("{:.0}K", b / K)
    }
}

/// What the session holds in build caches: `4.9G`, blank for nothing or a
/// session whose transcript is unknown, `…` until it is measured.
fn disk_cell(row: &SessionRow, gone: bool) -> String {
    match row.disk {
        Some(0) => String::new(),
        Some(b) => mem(b),
        None if row.transcript_known && !gone => "…".into(),
        None => String::new(),
    }
}

fn proc_cells(p: Option<&ProcStat>) -> (String, String) {
    match p {
        Some(p) => (p.cpu.map_or("…".into(), |c| format!("{c:.1}")), mem(p.rss)),
        None => (String::new(), String::new()),
    }
}

/// `~12%` for an estimate of the plan window, `31%u` for a share of usage.
fn share_text(s: Option<&Share>) -> String {
    // Whole percent; anything that rounds to zero (or -0.0) prints as 0.
    let pct = |x: f64| {
        let r = x.round();
        if r == 0.0 {
            0.0
        } else {
            r
        }
    };
    match s {
        Some(Share::Estimated(x)) => format!("~{:.0}%", pct(*x)),
        Some(Share::Relative(x)) => format!("{:.0}%u", pct(*x)),
        None => "—".into(),
    }
}

/// A stalled session's diagnosis on one line: control characters (newlines
/// from tool input included) become spaces.
fn waiting_text(row: &SessionRow) -> String {
    row.stall.as_ref().map_or(String::new(), |st| {
        st.to_string()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    })
}

fn install_label<'a>(s: &'a TopScreen, id: &'a str) -> &'a str {
    s.labels
        .get(id)
        .map(String::as_str)
        .unwrap_or_else(|| id.strip_prefix("claude:").unwrap_or(id))
}

/// One header line per account: plan windows, or the hint to turn them on.
fn limits_line(s: &TopScreen, a: &AccountLimits) -> String {
    let labels: Vec<&str> = a.installs.iter().map(|i| install_label(s, i)).collect();
    let labels = labels.join(", ");
    if s.limits_loading {
        return format!("{labels}  limits: loading");
    }
    const LEGEND: &str = "%u = share of usage, last 5h";
    if !a.fresh {
        return match a.snapshot_at {
            Some(at) => format!(
                "{labels}  limits stale (last numbers {} old) · {LEGEND}",
                short_duration((s.now - at).num_seconds().max(0) as u64)
            ),
            None => format!("{labels}  limits unknown: run agent-gc limits on · {LEGEND}"),
        };
    }
    let local = |ts: i64, fmt: &str| {
        DateTime::<Utc>::from_timestamp(ts, 0).map_or("?".into(), |t| {
            t.with_timezone(&Local).format(fmt).to_string()
        })
    };
    let mut parts = Vec::new();
    if a.five_hour.is_none() {
        parts.push("5h not started".into());
    }
    if let Some(w) = &a.five_hour {
        parts.push(format!(
            "5h {}% resets {}",
            w.used_percentage.floor() as i64,
            local(w.resets_at, "%H:%M")
        ));
    }
    if let Some(w) = &a.seven_day {
        parts.push(format!(
            "7d {}% resets {}",
            w.used_percentage.floor() as i64,
            local(w.resets_at, "%a")
        ));
    }
    if let Some(o) = &a.other {
        parts.push(format!("other {}", share_text(Some(o))));
    }
    // Rows show a share of usage when there is no five-hour percentage to split.
    if a.five_hour.is_none() {
        parts.push(LEGEND.into());
    }
    format!("{labels}  {}", parts.join(" · "))
}

fn load_style(l: Load) -> Style {
    match l {
        Load::Normal => Style::new(),
        Load::Warn => Style::new().fg(Color::Yellow),
        Load::Alert => Style::new().fg(Color::Red),
    }
}

fn stat_cells(
    st: &agent_gc_core::top::snapshot::TranscriptStatsView,
    now: DateTime<Utc>,
) -> (String, String, String, String, String) {
    (
        st.ctx_tokens.map_or("—".into(), crate::tokens),
        bar(st.ctx_tokens),
        st.compactions.map_or("…".into(), |n| n.to_string()),
        st.model.as_deref().map_or("—".into(), |m| {
            m.trim_start_matches("claude-").to_string()
        }),
        ago(st.last_activity, now),
    )
}

/// `12:04:31 · 7 sessions: 1 busy, 5 idle, 1 stalled · 3 agents running ·
/// ctx 2.4M · cpu 33% · mem 2.1G`, the way top opens with its summary.
fn summary(s: &TopScreen) -> String {
    let live: Vec<&Shown> = s
        .sessions
        .iter()
        .filter(|x| x.gone_since.is_none() && (s.show_service || !x.row.service))
        .collect();
    let count = |f: &dyn Fn(&SessionRow) -> bool| live.iter().filter(|x| f(&x.row)).count();
    let busy = count(&|r| r.status.as_deref() == Some("busy"));
    let idle = count(&|r| r.status.as_deref() == Some("idle"));
    let stalled = count(&|r| r.stall.is_some());
    let agents: usize = live.iter().map(|x| running(&x.row.agents)).sum();
    let ctx: u64 = live
        .iter()
        .filter_map(|x| x.row.stats.ctx_tokens)
        .map(u64::from)
        .sum();
    let stats: Vec<&ProcStat> = live
        .iter()
        .filter_map(|x| x.row.pid.and_then(|p| s.procs.get(&p)))
        .collect();
    let cpu: f32 = stats.iter().filter_map(|p| p.cpu).sum();
    let rss: u64 = stats.iter().map(|p| p.rss).sum();
    let plural = |n: usize, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    let mut parts = vec![
        s.now.with_timezone(&Local).format("%H:%M:%S").to_string(),
        format!(
            "{}: {busy} busy, {idle} idle, {stalled} stalled",
            plural(live.len(), "session")
        ),
        format!("{} running", plural(agents, "agent")),
        format!("ctx {}", tokens_big(ctx)),
    ];
    if !stats.is_empty() {
        parts.push(format!("cpu {cpu:.0}%"));
        parts.push(format!("mem {}", mem(rss)));
    }
    if let Some(d) = s.disk_total.filter(|d| *d > 0) {
        parts.push(format!("disk {}", mem(d)));
    }
    format!("agent-gc top · {}", parts.join(" · "))
}

/// `2.4M`, `713k`, `950`: a token count for the summary.
fn tokens_big(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 => format!("{}k", (n + 500) / 1000),
        n => n.to_string(),
    }
}

/// Running commands shown one per line; more are counted on one line.
const MAX_JOB_LINES: usize = 3;

/// One line per running command (spinner, what, phase, time) and one per
/// recent result (finish time, message), oldest first.
fn activity(s: &TopScreen) -> Vec<Line<'static>> {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let jobs = s.jobs();
    let shown = if jobs.len() > MAX_JOB_LINES {
        MAX_JOB_LINES - 1
    } else {
        jobs.len()
    };
    let mut lines: Vec<Line> = s
        .results
        .iter()
        .map(|(at, msg)| {
            Line::from(vec![
                Span::styled(format!("{} ", at.format("%H:%M:%S")), dim),
                Span::raw(msg.clone()),
            ])
        })
        .collect();
    for (text, took) in &jobs[..shown] {
        let frame = crate::progress::FRAMES
            [(took.as_millis() / 100) as usize % crate::progress::FRAMES.len()];
        lines.push(Line::from(vec![
            Span::styled(format!("{frame} "), Style::new().fg(Color::Yellow)),
            Span::raw(text.clone()),
            Span::styled(format!(" · {}", short_duration(took.as_secs())), dim),
        ]));
    }
    if shown < jobs.len() {
        lines.push(Line::styled(
            format!("  +{} more running", jobs.len() - shown),
            dim,
        ));
    }
    lines
}

pub fn draw(f: &mut Frame, s: &TopScreen) {
    let head_lines = 1 + s.limits.len() as u16;
    let activity = activity(s);
    let [head, cols_area, list, foot] = Layout::vertical([
        Constraint::Length(head_lines),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(3 + activity.len() as u16),
    ])
    .areas(f.area());
    let dim = Style::new().add_modifier(Modifier::DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let hidden = s.sessions.iter().filter(|x| x.row.service).count();
    let title = summary(s);
    let mut right = Vec::new();
    if s.sort != SortKey::Tree {
        right.push(format!(
            "sort {}{}",
            s.sort.title(),
            if s.reverse { "▲" } else { "▼" }
        ));
    }
    if !s.filter.is_empty() && !s.filtering {
        right.push(format!("filter \"{}\"", s.filter));
    }
    if !s.show_service && hidden > 0 {
        right.push(format!("h service ({hidden})"));
    }
    right.push("? help  q quit".into());
    let keys = right.join(" · ");
    let gap = usize::from(head.width).saturating_sub(title.chars().count() + keys.chars().count());
    let mut header = vec![Span::styled(title, bold)];
    if gap >= 2 {
        header.push(Span::styled(format!("{}{keys}", " ".repeat(gap)), dim));
    }
    let mut head_text = vec![Line::from(header)];
    head_text.extend(s.limits.iter().map(|a| Line::raw(limits_line(s, a))));
    f.render_widget(Paragraph::new(head_text), head);

    // The selected session's diagnosis when its line cut it short.
    let mut diagnosis = None;
    if let Some(v) = &s.heap {
        draw_heap(f, v, cols_area.union(list));
    } else if let Some((title, lines)) = &s.tail {
        let mut text = vec![Line::styled(format!("{title} · esc closes"), bold)];
        text.extend(lines.iter().map(|l| Line::raw(l.clone())));
        f.render_widget(Paragraph::new(text), cols_area.union(list));
    } else {
        diagnosis = draw_tree(f, s, cols_area, list);
    }

    let status = if let Some(i) = &s.input {
        Line::from(vec![
            Span::styled(
                format!(
                    "to {}: ",
                    s.sessions
                        .iter()
                        .find(|x| key_of(&x.row) == i.key)
                        .map_or("?", |x| x.row.name.as_str())
                ),
                dim,
            ),
            Span::raw(format!("{}▏", i.buf)),
        ])
    } else if s.filtering {
        Line::from(vec![
            Span::styled("filter: ", dim),
            Span::raw(format!("{}▏", s.filter)),
        ])
    } else {
        match diagnosis {
            Some(d) if s.status.is_empty() => Line::raw(d),
            Some(d) => Line::raw(format!("{} · {d}", s.status)),
            None => Line::raw(s.status.clone()),
        }
    };
    let help = if s.heap.as_ref().is_some_and(|v| v.open.is_some()) {
        "↑↓ PgUp PgDn scroll · esc back to the list"
    } else if s.heap.as_ref().is_some_and(|v| v.filtering) {
        "type to filter by text · enter keep · esc clear"
    } else if s.heap.is_some() {
        "enter open · / filter · f kind · s by size · n N big entries · tab list/jumps/config · r again · esc close"
    } else if s.input.is_some() {
        "enter send · esc cancel"
    } else if s.filtering {
        "type to filter by name, folder or agent · enter keep · esc clear"
    } else {
        "enter go to · s send · c /compact · K end · / filter · < > sort · ←/→ fold · ? help"
    };
    let mut lines = vec![Line::styled("─".repeat(usize::from(foot.width)), dim)];
    lines.extend(activity);
    lines.extend([status, Line::styled(help, dim)]);
    f.render_widget(Paragraph::new(lines), foot);
}

/// The `H` overlay over the session list.
pub fn draw_heap(f: &mut Frame, v: &HeapView, area: Rect) {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let width = usize::from(area.width);
    let height = usize::from(area.height);
    let mut title = vec![format!("heap · {}", sanitize(&v.name))];
    if let Some(h) = v.heap() {
        title.push(h.ctx_exact.map_or("ctx unknown".into(), |c| {
            format!("ctx {} exact", heap_cli::thousands(c as u64))
        }));
        let base: u32 = h.base.iter().map(|e| e.size).sum();
        title.push(format!("base {}", heap_cli::size_text(base, false)));
    }
    let tab = match v.tab {
        Tab::List => "list",
        Tab::Jumps => "jumps",
        Tab::Config => "config",
    };
    title.push(format!("tab {tab}"));
    if !v.filter.is_empty() {
        title.push(format!("filter \"{}\"", v.filter));
    }
    if let Some(k) = v.kind {
        title.push(format!(
            "kind {}",
            serde_json::to_value(k)
                .ok()
                .and_then(|x| x.as_str().map(String::from))
                .unwrap_or_default()
        ));
    }
    if v.by_size {
        title.push("by size".into());
    }
    title.push("esc closes".into());
    let mut lines = vec![Line::styled(title.join(" · "), bold)];
    let room = height.saturating_sub(1);
    let h = match &v.state {
        Err(e) => {
            lines.push(Line::raw(sanitize(e)));
            f.render_widget(Paragraph::new(lines), area);
            return;
        }
        Ok(None) => {
            let el = v.since.elapsed();
            let frame = crate::progress::FRAMES
                [(el.as_millis() / 100) as usize % crate::progress::FRAMES.len()];
            lines.push(Line::from(vec![
                Span::styled(format!("{frame} "), Style::new().fg(Color::Yellow)),
                Span::raw(format!("analyzing {}", sanitize(&v.name))),
                Span::styled(format!(" · {}", short_duration(el.as_secs())), dim),
            ]));
            f.render_widget(Paragraph::new(lines), area);
            return;
        }
        Ok(Some(h)) => h,
    };
    if let Some((id, scroll)) = v.open {
        if let Some(e) = h.entry(id) {
            let rule = heap_cli::raw_block(&agent_gc_core::heap::Entry {
                raw: String::new(),
                ..e.clone()
            });
            lines.push(Line::styled(
                rule.lines().next().unwrap_or_default().to_string(),
                dim,
            ));
            lines.extend(
                wrapped(&e.raw, width)
                    .skip(scroll)
                    .take(room.saturating_sub(1))
                    .map(|l| Line::raw(sanitize(&l))),
            );
        }
        f.render_widget(Paragraph::new(lines), area);
        return;
    }
    let mut body: Vec<Line> = vec![];
    match v.tab {
        Tab::List => {
            let shown = v.visible();
            let is_base = |e: &agent_gc_core::heap::Entry| e.id <= h.base.len();
            let mut rows: Vec<(Option<usize>, Line)> = vec![];
            let mut section = None;
            for (i, e) in shown.iter().enumerate() {
                if !v.by_size && section != Some(is_base(e)) {
                    section = Some(is_base(e));
                    let name = if is_base(e) { "BASE" } else { "CONVERSATION" };
                    rows.push((None, Line::styled(name, dim)));
                }
                let text = heap_cli::list_line(e, width);
                let line = if i == v.sel {
                    Line::styled(text, Style::new().add_modifier(Modifier::REVERSED))
                } else {
                    Line::raw(text)
                };
                rows.push((Some(i), line));
            }
            let sel_at = rows
                .iter()
                .position(|(i, _)| *i == Some(v.sel))
                .unwrap_or(0);
            let start = (sel_at + 1).saturating_sub(room);
            body.extend(rows.into_iter().skip(start).take(room).map(|(_, l)| l));
        }
        Tab::Jumps => {
            for t in h.jumps(usize::MAX) {
                body.push(Line::styled(
                    format!(
                        "turn {}  {}  +{}  ctx {}",
                        t.index,
                        t.at.with_timezone(&Local).format("%H:%M"),
                        heap_cli::thousands(t.added.unwrap_or(0).max(0) as u64),
                        heap_cli::thousands(t.ctx_exact as u64)
                    ),
                    bold,
                ));
                for e in t.entries.iter().filter_map(|id| h.entry(*id)) {
                    body.push(Line::raw(format!(
                        "  {}",
                        heap_cli::list_line(e, width.saturating_sub(2))
                    )));
                }
                if body.len() >= room {
                    break;
                }
            }
        }
        Tab::Config => {
            for e in h.base.iter().filter(|e| {
                matches!(
                    e.kind,
                    agent_gc_core::heap::Kind::McpServer | agent_gc_core::heap::Kind::Unreadable
                )
            }) {
                body.push(Line::raw(heap_cli::list_line(e, width)));
            }
            if !h.not_loaded.is_empty() {
                body.push(Line::styled("not loaded", dim));
                for n in &h.not_loaded {
                    body.push(Line::raw(sanitize(&format!("  {} — {}", n.name, n.reason))));
                }
            }
            if !h.hidden_attachments.is_empty() {
                let list: Vec<String> = h
                    .hidden_attachments
                    .iter()
                    .map(|(k, n)| format!("{k} ×{n}"))
                    .collect();
                body.push(Line::styled(
                    format!("not sent to the model: {}", list.join(", ")),
                    dim,
                ));
            }
        }
    }
    lines.extend(body.into_iter().take(room));
    f.render_widget(Paragraph::new(lines), area);
}

/// Lines of `raw` cut to `width` characters, produced lazily so a huge
/// entry costs only what is shown.
fn wrapped(raw: &str, width: usize) -> impl Iterator<Item = String> + '_ {
    let width = width.max(1);
    raw.split('\n').flat_map(move |line| {
        let mut chars = line.chars().peekable();
        let mut first = true;
        std::iter::from_fn(move || {
            if chars.peek().is_none() && !first {
                return None;
            }
            first = false;
            Some(chars.by_ref().take(width).collect::<String>())
        })
    })
}

const HEADER: &str = "SESSION / AGENT";

fn session_name(s: &TopScreen, shown: &Shown, arrow: &str) -> String {
    let row = &shown.row;
    let mark = if row.approximate { "≈" } else { "" };
    let tag = match row.agent {
        agent_gc_core::model::AgentKind::Claude => "",
        agent_gc_core::model::AgentKind::Codex => "[codex] ",
        agent_gc_core::model::AgentKind::Hermes => "[hermes] ",
    };
    format!(
        "{arrow} {mark}{tag}{:<12} {}",
        row.name,
        tilde(&row.cwd, &s.home)
    )
}

fn agent_name(a: &agent_gc_core::top::snapshot::AgentRow, prefix: &str) -> String {
    let id: String = a.id.chars().take(8).collect();
    format!("{prefix}{id} {:<15} {}", a.agent_type, a.description)
}

fn done_name(n: usize) -> String {
    format!("    +{n} done")
}

/// Draws the column titles and the tree. Returns the selected session's
/// diagnosis when it is stalled and its line was too narrow to show it.
fn draw_tree(
    f: &mut Frame,
    s: &TopScreen,
    cols_area: ratatui::layout::Rect,
    list: ratatui::layout::Rect,
) -> Option<String> {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let rows = s.rows();
    let c = Cols::of(usize::from(list.width));
    // Column titles; the sorted one stands out.
    let mut titles: Vec<Span> =
        c.on.iter()
            .map(|&col| {
                let text = if col == Col::Ctx {
                    format!("{:>5} {:8} ", "CTX", "")
                } else {
                    Cols::cell(col, col.title())
                };
                if col.sort() == Some(s.sort) {
                    Span::styled(
                        text,
                        Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED),
                    )
                } else {
                    Span::styled(text, dim)
                }
            })
            .collect();
    let name_title = if s.sort == SortKey::Name {
        Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else {
        dim
    };
    titles.push(Span::styled(fit(HEADER, c.name), name_title));
    f.render_widget(Paragraph::new(Line::from(titles)), cols_area);

    let stalled_warn = Style::new().fg(Color::Yellow);
    let mut cut = std::collections::HashSet::new();
    let items: Vec<ListItem> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let shown = &s.sessions[r.si];
            let line = match &r.kind {
                Kind::Session => {
                    let row = &shown.row;
                    let arrow = if s.folded.contains(&key_of(row)) {
                        "▶"
                    } else {
                        "▼"
                    };
                    let name = session_name(s, shown, arrow);
                    let state = if shown.gone_since.is_some() {
                        "gone".to_string()
                    } else {
                        row.status.clone().unwrap_or_else(|| "?".into())
                    };
                    let (ctx, bar, cmp, model, ago) = stat_cells(&row.stats, s.now);
                    let (cpu, mem) = proc_cells(row.pid.and_then(|p| s.procs.get(&p)));
                    let cells = Cells {
                        pid: row.pid.map_or(String::new(), |p| p.to_string()),
                        cpu,
                        mem,
                        disk: disk_cell(row, shown.gone_since.is_some()),
                        ctx,
                        bar,
                        ctx_style: load_style(row.load),
                        share: share_text(row.share_5h.as_ref()),
                        growth: row.growth_10m.map_or("—".into(), signed),
                        state,
                        cmp,
                        model,
                        ago,
                    };
                    let waiting = if shown.gone_since.is_some() {
                        String::new()
                    } else {
                        waiting_text(row)
                    };
                    let mut name_spans = vec![Span::raw(name.clone())];
                    let used = name.chars().count();
                    if !waiting.is_empty() {
                        let tail = format!("  · {waiting}");
                        if used + tail.chars().count() > c.name {
                            cut.insert(i);
                        }
                        name_spans.push(Span::styled(tail, stalled_warn));
                    }
                    Line::from(cells.spans(&c, name_spans))
                }
                Kind::Agent(a, prefix) => {
                    let state = if a.finished { "done" } else { "running" };
                    let (ctx, bar, cmp, model, ago) = stat_cells(&a.stats, s.now);
                    let cells = Cells {
                        ctx,
                        bar,
                        ctx_style: load_style(a.load),
                        growth: "—".into(),
                        state: state.into(),
                        cmp,
                        model,
                        ago,
                        ..Cells::default()
                    };
                    Line::from(cells.spans(&c, vec![Span::raw(agent_name(a, prefix))]))
                }
                Kind::Done(n) => {
                    Line::from(Cells::default().spans(&c, vec![Span::styled(done_name(*n), dim)]))
                }
            };
            if shown.gone_since.is_some() {
                ListItem::new(line).style(Style::new().fg(Color::DarkGray))
            } else {
                ListItem::new(line)
            }
        })
        .collect();
    let cur = (!rows.is_empty()).then(|| s.cursor(&rows));
    let mut state = ListState::default().with_selected(cur);
    f.render_stateful_widget(
        List::new(items).highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
        list,
        &mut state,
    );
    let i = cur?;
    let r = rows.get(i)?;
    (cut.contains(&i) && matches!(r.kind, Kind::Session)).then(|| {
        let row = &s.sessions[r.si].row;
        format!("{}: {}", row.name, waiting_text(row))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::fixtures::*;
    use crate::top::TopAction;
    use agent_gc_core::chrono::{Duration, Local};
    use agent_gc_core::top::limits::{AccountLimits, Share, Window};
    use agent_gc_core::top::stall::Stall;
    use ratatui::crossterm::event::KeyCode;

    fn heap_screen(open: Option<(usize, usize)>) -> TopScreen {
        let mut s = TopScreen::new(two(), t0());
        let mut v = crate::top::heap_view::HeapView::new("blog-18".into(), 0, "k".into());
        v.loaded(Ok(crate::top::heap_view::tests::heap()));
        v.open = open;
        s.heap = Some(v);
        s
    }

    fn text_120x30(s: &TopScreen) -> String {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|f| draw(f, s)).unwrap();
        let buf = term.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    + "\n"
            })
            .collect()
    }

    #[test]
    fn heap_list_shows_sections_and_marks_estimates() {
        let t = text_120x30(&heap_screen(None));
        for want in [
            "heap · blog-18",
            "ctx 90,000 exact",
            "BASE",
            "CONVERSATION",
            "skills (3)",
            "Read /r/a.json",
            "≈60.0k",
            "esc closes",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
        assert!(
            !t.contains("SESSION / AGENT"),
            "the tree is hidden under the overlay"
        );
    }

    #[test]
    fn raw_pane_shows_rule_and_text() {
        let t = text_120x30(&heap_screen(Some((4, 0))));
        assert!(t.contains("── #4"), "{t}");
        assert!(t.contains("SCHEMA body"), "{t}");
    }

    #[test]
    fn analyzing_shows_spinner_line() {
        let mut s = TopScreen::new(two(), t0());
        s.heap = Some(crate::top::heap_view::HeapView::new(
            "blog-18".into(),
            0,
            "k".into(),
        ));
        let t = text_120x30(&s);
        assert!(t.contains("analyzing blog-18"), "{t}");
        assert!(
            crate::progress::FRAMES.iter().any(|c| t.contains(*c)),
            "{t}"
        );
    }

    #[test]
    fn huge_entry_renders_only_visible_lines() {
        let mut s = heap_screen(Some((4, 3)));
        let big: String = (0..100_000)
            .map(|i| format!("line {i} {}\n", "x".repeat(40)))
            .collect();
        assert!(big.len() > 5_000_000);
        if let Some(Ok(Some(h))) = s
            .heap
            .as_mut()
            .map(|v| v.state.as_mut().map(|h| h.as_mut()))
        {
            h.conversation[2].raw = big;
        }
        let t0 = std::time::Instant::now();
        let t = text_120x30(&s);
        let took = t0.elapsed();
        assert_eq!(t.lines().count(), 30);
        assert!(t.contains("line 3 "), "scrolled by 3: {t}");
        assert!(!t.contains("line 2 "), "{t}");
        assert!(took < std::time::Duration::from_millis(50), "{took:?}");
    }

    #[test]
    fn renders_tree_with_ctx_and_status() {
        let s = TopScreen::new(two(), t0());
        let t = text(&s);
        for want in [
            "blog-18",
            "712k",
            "idle",
            "busy",
            "└ ac9ed17e",
            "Fix bug",
            "notes-46",
            "SESSION / AGENT",
            "CTX",
            "MODEL",
            "opus-5-5",
            "+40k",
            "3m",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
    }

    #[test]
    fn unknown_ctx_and_compactions_show_placeholders() {
        let mut rows = two();
        rows[1].stats.ctx_tokens = None;
        rows[1].stats.compactions = None;
        let t = text(&TopScreen::new(rows, t0()));
        let line = t.lines().find(|l| l.contains("notes-46")).unwrap();
        assert!(line.contains('—'), "{line}");
        assert!(line.contains('…'), "{line}");
    }

    #[test]
    fn narrow_terminal_drops_model_then_cmp() {
        let s = TopScreen::new(two(), t0());
        let t = text_at(&s, 70);
        assert!(!t.contains("MODEL"), "{t}");
        assert!(t.contains("CTX"), "{t}");
        let t = text_at(&s, 60);
        assert!(!t.contains("CMP"), "{t}");
    }

    fn col_of(t: &str, line_has: &str, val: &str) -> usize {
        let line = t.lines().find(|l| l.contains(line_has)).unwrap();
        let byte = line.find(val).unwrap_or_else(|| panic!("{val} in {line}"));
        line[..byte].chars().count()
    }

    #[test]
    fn tail_view_shows_lines_and_esc_closes() {
        let mut s = TopScreen::new(two(), t0());
        s.tail = Some(("ac9ed17e".into(), vec!["assistant Bash ls -la".into()]));
        assert!(text(&s).contains("assistant Bash ls -la"));
        assert_eq!(s.on_key(key(KeyCode::Esc)), TopAction::None);
        assert!(s.tail.is_none());
        assert!(text(&s).contains("blog-18"));
    }

    #[test]
    fn finished_agents_collapsed_into_done_line() {
        let s = TopScreen::new(many(), t0());
        let t = text(&s);
        assert!(t.contains("Running one"), "{t}");
        assert!(t.contains("+3 done"), "{t}");
        assert!(!t.contains("Old task"), "{t}");
    }

    fn limits(fresh: bool) -> Vec<AccountLimits> {
        vec![
            AccountLimits {
                installs: vec!["claude:~/.claude".into()],
                five_hour: Some(Window {
                    used_percentage: 42.4,
                    resets_at: (t0() + Duration::hours(3)).timestamp(),
                }),
                seven_day: Some(Window {
                    used_percentage: 18.0,
                    resets_at: (t0() + Duration::days(2)).timestamp(),
                }),
                fresh,
                snapshot_at: Some(t0() - Duration::minutes(20)),
                other: Some(Share::Estimated(8.2)),
            },
            AccountLimits {
                installs: vec!["claude:~/.claude-work".into()],
                five_hour: Some(Window {
                    used_percentage: 10.0,
                    resets_at: (t0() + Duration::hours(1)).timestamp(),
                }),
                seven_day: None,
                fresh: true,
                snapshot_at: Some(t0()),
                other: None,
            },
        ]
    }

    fn local(ts: i64, fmt: &str) -> String {
        DateTime::<Utc>::from_timestamp(ts, 0)
            .unwrap()
            .with_timezone(&Local)
            .format(fmt)
            .to_string()
    }

    #[test]
    fn header_shows_limits_per_account() {
        let mut s = TopScreen::new(two(), t0());
        s.limits = limits(true);
        let t = text(&s);
        let five = local((t0() + Duration::hours(3)).timestamp(), "%H:%M");
        let seven = local((t0() + Duration::days(2)).timestamp(), "%a");
        let want = format!("~/.claude  5h 42% resets {five} · 7d 18% resets {seven} · other ~8%");
        assert!(t.contains(&want), "missing {want:?} in\n{t}");
        let five = local((t0() + Duration::hours(1)).timestamp(), "%H:%M");
        let line = t.lines().find(|l| l.contains("~/.claude-work")).expect(&t);
        assert!(
            line.trim_end() == format!("~/.claude-work  5h 10% resets {five}"),
            "{line}"
        );
        // Header lines sit above the column titles.
        let head = t.lines().position(|l| l.contains("~/.claude-work"));
        let cols = t.lines().position(|l| l.contains("SESSION / AGENT"));
        assert!(head < cols, "{t}");
    }

    #[test]
    fn disk_column_is_shown() {
        let mut s = TopScreen::new(two(), t0());
        s.sessions[0].row.disk = Some(5_261_334_938);
        s.sessions[0].row.transcript_known = true;
        s.sessions[1].row.disk = None;
        s.sessions[1].row.transcript_known = true;
        let t = text(&s);
        let titles = t.lines().find(|l| l.contains("SESSION / AGENT")).expect(&t);
        let (mem, disk, ctx) = (
            titles.find("MEM").unwrap(),
            titles.find("DISK").expect(titles),
            titles.find("CTX").unwrap(),
        );
        assert!(mem < disk && disk < ctx, "{titles}");
        assert!(t.contains(" 4.9G "), "{t}");
        // Not measured yet: the same mark as an unsampled CPU.
        let other = t.lines().find(|l| l.contains("notes-46")).expect(&t);
        assert!(other.contains(" …  180k"), "{other}");
    }

    #[test]
    fn header_sums_disk() {
        let mut s = TopScreen::new(two(), t0());
        assert!(!text(&s).lines().next().unwrap().contains("disk"));
        s.disk_total = Some(12 * 1024 * 1024 * 1024);
        let t = text(&s);
        assert!(t.lines().next().unwrap().contains("disk 12.0G"), "{t}");
    }

    #[test]
    fn disk_can_be_sorted_by() {
        assert!(SortKey::ALL.contains(&SortKey::Disk));
        assert_eq!(SortKey::Disk.title(), "DISK");
    }

    #[test]
    fn header_when_five_hour_not_started() {
        let mut s = TopScreen::new(two(), t0());
        s.limits = limits(true);
        s.limits[0].five_hour = None;
        s.limits[0].other = None;
        s.limits[0].seven_day.as_mut().unwrap().used_percentage = 22.0;
        let t = text(&s);
        let seven = local((t0() + Duration::days(2)).timestamp(), "%a");
        let want = format!(
            "~/.claude  5h not started · 7d 22% resets {seven} · %u = share of usage, last 5h"
        );
        assert!(t.contains(&want), "missing {want:?} in\n{t}");
        assert!(!t.contains("limits stale"), "{t}");
    }

    #[test]
    fn header_percentages_floor() {
        let mut s = TopScreen::new(two(), t0());
        s.limits = limits(true);
        s.limits[0].five_hour.as_mut().unwrap().used_percentage = 99.6;
        s.limits[0].seven_day.as_mut().unwrap().used_percentage = 42.5;
        let t = text(&s);
        assert!(t.contains("5h 99% resets"), "{t}");
        assert!(t.contains("7d 42% resets"), "{t}");
        assert!(!t.contains("100%"), "{t}");
    }

    #[test]
    fn header_stale_numbers_say_how_old() {
        let mut s = TopScreen::new(two(), t0());
        s.limits = limits(false);
        let t = text(&s);
        assert!(
            t.contains("~/.claude  limits stale (last numbers 20m old)"),
            "{t}"
        );
        assert!(!t.contains("run agent-gc limits on"), "{t}");
        assert!(!t.contains("5h 42%"), "{t}");
    }

    #[test]
    fn header_hint_without_snapshot() {
        let mut s = TopScreen::new(two(), t0());
        s.limits = limits(false);
        s.limits[0].snapshot_at = None;
        let t = text(&s);
        assert!(
            t.contains("~/.claude  limits unknown: run agent-gc limits on"),
            "{t}"
        );
        assert!(!t.contains("5h 42%"), "{t}");
    }

    #[test]
    fn share_column_estimated_and_relative() {
        let mut rows = two();
        rows[0].share_5h = Some(Share::Estimated(12.4));
        rows[1].share_5h = Some(Share::Relative(31.0));
        let t = text(&TopScreen::new(rows, t0()));
        let cols = t.lines().find(|l| l.contains("SESSION / AGENT")).unwrap();
        assert!(cols.contains(" 5h "), "{cols}");
        assert!(
            col_of(&t, "blog-18", "~12%") > col_of(&t, "blog-18", "712k"),
            "{t}"
        );
        assert!(col_of(&t, "notes-46", "31%u") > col_of(&t, "notes-46", "180k"));
        assert_eq!(
            col_of(&t, "SESSION", " 5h") + 2,
            col_of(&t, "blog-18", "~12%") + 3
        );
        // A subagent line has no share of its own.
        let agent = t.lines().find(|l| l.contains("ac9ed17e")).unwrap();
        assert!(!agent.contains('%'), "{agent}");
    }

    #[test]
    fn idle_row_share_has_no_negative_zero() {
        let mut rows = two();
        rows[0].share_5h = Some(Share::Relative(-0.0));
        rows[1].share_5h = Some(Share::Estimated(-0.0));
        let t = text(&TopScreen::new(rows, t0()));
        assert!(!t.contains("-0"), "{t}");
        let line = |n: &str| t.lines().find(|l| l.contains(n)).unwrap().to_string();
        assert!(line("blog-18").contains(" 0%u"), "{t}");
        assert!(line("notes-46").contains(" ~0%"), "{t}");
    }

    #[test]
    fn tree_fills_the_width_after_the_numbers() {
        let desc = "x".repeat(120);
        let rows = vec![session(
            "blog-18",
            11,
            712_000,
            "idle",
            vec![agent("ac9ed17e", &desc, false)],
        )];
        let t = text_at(&TopScreen::new(rows, t0()), 260);
        // Numbers first, the tree after them, like htop.
        assert!(
            col_of(&t, "blog-18", "712k") < col_of(&t, "blog-18", "blog-18"),
            "{t}"
        );
        assert!(
            col_of(&t, "SESSION", "PID") < col_of(&t, "SESSION", "SESSION"),
            "{t}"
        );
        // A long description uses the whole width instead of a fixed cap.
        let line = t.lines().find(|l| l.contains("ac9ed17e")).unwrap();
        assert!(line.contains(&desc), "{line}");
    }

    #[test]
    fn pid_cpu_and_memory_of_the_session_tree() {
        let mut s = TopScreen::new(two(), t0());
        s.procs.insert(
            11,
            crate::top::ProcStat {
                cpu: Some(12.5),
                rss: 434 * 1024 * 1024,
                start_time: 1,
            },
        );
        let t = text(&s);
        let line = t.lines().find(|l| l.contains("blog-18")).unwrap();
        for want in ["11", "12.5", "434M"] {
            assert!(line.contains(want), "missing {want:?} in {line}");
        }
        // Not sampled twice yet: a placeholder, not 0.
        s.procs.get_mut(&11).unwrap().cpu = None;
        let t = text(&s);
        assert!(t
            .lines()
            .find(|l| l.contains("blog-18"))
            .unwrap()
            .contains('…'));
        // A subagent runs inside its session's process: no numbers of its own.
        let agent = t.lines().find(|l| l.contains("ac9ed17e")).unwrap();
        assert!(!agent.contains("434M"), "{agent}");
    }

    #[test]
    fn header_summarises_like_top() {
        let mut rows = two();
        rows[1].stall = Some(Stall::NoLocalActivity { secs: 360 });
        let mut s = TopScreen::new(rows, t0());
        s.procs.insert(
            11,
            crate::top::ProcStat {
                cpu: Some(20.0),
                rss: 1024 * 1024 * 1024,
                start_time: 1,
            },
        );
        s.procs.insert(
            12,
            crate::top::ProcStat {
                cpu: Some(13.0),
                rss: 1024 * 1024 * 1024,
                start_time: 2,
            },
        );
        let head = text(&s).lines().next().unwrap().to_string();
        for want in [
            "2 sessions: 1 busy, 1 idle, 1 stalled",
            "1 agent running",
            "ctx 892k",
            "cpu 33%",
            "mem 2.0G",
            "? help",
        ] {
            assert!(head.contains(want), "missing {want:?} in {head}");
        }
    }

    #[test]
    fn running_commands_and_results_sit_above_the_status_line() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(0));
        s.on_key(key(KeyCode::End));
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::Focus(1));
        let t = text(&s);
        let bottom: Vec<&str> = t.lines().rev().take(4).collect();
        assert!(bottom[3].contains("/compact → blog-18 · typing"), "{t}");
        assert!(bottom[2].contains("switching to notes-46"), "{t}");
        // Sorting leaves a hint on the status line; the commands stay.
        s.on_key(key(KeyCode::Char('>')));
        s.send_submitted(&crate::top::screen::key_of(&s.sessions[0].row));
        let t = text(&s);
        assert!(t.contains("/compact → blog-18 · compacting"), "{t}");
        assert!(t.contains("sorted by"), "{t}");
        s.focus_done(String::new());
        s.send_done(
            &crate::top::screen::key_of(&s.sessions[0].row),
            "sent to blog-18".into(),
        );
        let t = text(&s);
        assert!(!t.contains("/compact →"), "{t}");
        let bottom: Vec<&str> = t.lines().rev().take(4).collect();
        assert!(bottom[3].contains(" switched to notes-46"), "{t}");
        assert!(bottom[2].contains(" sent to blog-18"), "{t}");
    }

    #[test]
    fn waiting_on_follows_the_stalled_session_name() {
        let mut rows = two();
        rows[1].stall = Some(Stall::NoLocalActivity { secs: 360 });
        let t = text_at(&TopScreen::new(rows.clone(), t0()), 200);
        let line = t.lines().find(|l| l.contains("notes-46")).unwrap();
        assert!(
            line.contains("· waiting on model/API, no local activity (6m)"),
            "{line}"
        );
        assert!(col_of(&t, "notes-46", "waiting") > col_of(&t, "notes-46", "notes-46"));
        let other = t.lines().find(|l| l.contains("blog-18")).unwrap();
        assert!(!other.contains("waiting"), "{other}");
        // Newlines in a tool summary never break the line.
        rows[1].stall = Some(Stall::Tool {
            name: "Bash".into(),
            summary: "cargo\ntest\r--all".into(),
            secs: 480,
            child: None,
        });
        let t = text_at(&TopScreen::new(rows, t0()), 200);
        let line = t.lines().find(|l| l.contains("notes-46")).unwrap();
        assert!(line.contains("Bash: cargo test --all (8m)"), "{line}");
    }

    #[test]
    fn cut_diagnosis_of_the_selected_row_goes_to_the_status_line() {
        let mut rows = two();
        rows[1].stall = Some(Stall::NoLocalActivity { secs: 360 });
        let mut s = TopScreen::new(rows, t0());
        s.on_key(key(KeyCode::End));
        // Narrow: the line cannot hold it, the status line does.
        let t = text_at(&s, 100);
        let status = t.lines().rev().nth(1).unwrap();
        assert!(
            status.starts_with("notes-46: waiting on model/API, no local activity"),
            "{t}"
        );
        // Wide: shown once, on its line.
        let t = text_at(&s, 220);
        assert_eq!(t.matches("model/API").count(), 1, "{t}");
    }

    #[test]
    fn sorted_column_is_named_in_the_header() {
        let mut s = TopScreen::new(two(), t0());
        assert!(!text(&s).lines().next().unwrap().contains("sort"));
        s.on_key(key(KeyCode::Char('T')));
        assert!(text(&s).lines().next().unwrap().contains("sort CTX▼"));
        s.on_key(key(KeyCode::Char('R')));
        assert!(text(&s).lines().next().unwrap().contains("sort CTX▲"));
    }

    #[test]
    fn help_screen_lists_keys_and_closes() {
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('?')));
        let t = text(&s);
        for want in [
            "keys · esc closes",
            "K end the selected session",
            "/ type to filter",
            "P %CPU",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
        s.on_key(key(KeyCode::Esc));
        assert!(text(&s).contains("blog-18"));
    }
}
