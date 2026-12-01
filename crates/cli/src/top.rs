//! `agent-gc top`: live tree of Claude Code sessions and their subagents, with
//! keys to jump to a session's terminal and to type into it.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::time::{Duration as StdDuration, Instant};

use agent_gc_core::chrono::{DateTime, Duration, Utc};
use agent_gc_core::engine::Engine;
use agent_gc_core::procs::{ProcessTable, SystemProcesses};
use agent_gc_core::top::cc_settings::{stash_key, vim_mode};
use agent_gc_core::top::send::{send, SendError, SendOutcome, Waits};
use agent_gc_core::top::sessions::read_sessions;
use agent_gc_core::top::snapshot::{AgentRow, Load, SessionRow, Thresholds, Top};
use agent_gc_core::top::terminal::{Key, SystemTerminals, TermError, TerminalBackend, Where};
use agent_gc_core::top::transcript::TAIL_BYTES;
use agent_gc_core::{AgentKind, Installation};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use ratatui::Frame;
use serde_json::Value;

const KEEP_GONE: i64 = 60;
const TAIL_EVENTS: usize = 30;
const TAIL_CHARS: usize = 80;
const AUTOMATION_OFF: &str =
    "iTerm2 automation is off: System Settings → Privacy & Security → Automation";
const IN_PROGRESS: &str = "a send is already in progress";
const ENDED: &str = "session has ended";
/// Narrowest the SESSION / AGENT column gets before columns are dropped.
const MIN_NAME: usize = 24;
/// Context tokens per bar cell; the bar has 8 cells.
const PER_CELL: u64 = 64_000;

#[derive(Debug, PartialEq)]
pub enum TopAction {
    None,
    Quit,
    Focus(usize),
    StartInput(usize),
    Send { row: usize, text: String },
    Compact(usize),
    ShowTail(usize, String),
    ToggleService,
    Collapse(usize),
    Expand(usize),
}

pub struct Shown {
    pub row: SessionRow,
    /// When the session dropped out of the snapshot; shown grey for a minute.
    pub gone_since: Option<DateTime<Utc>>,
}

pub struct Input {
    pub buf: String,
    key: String,
}

/// Selected line, by identity so it survives refreshes.
#[derive(Clone, PartialEq, Debug)]
enum Sel {
    Session(String),
    Agent(String, String),
    Done(String),
}

enum Kind<'a> {
    Session,
    Agent(&'a AgentRow, String),
    Done(usize),
}

struct Row<'a> {
    sel: Sel,
    si: usize,
    kind: Kind<'a>,
}

/// Agent tree with hidden (finished) agents removed; their visible
/// descendants move up a level.
struct Node<'a> {
    a: &'a AgentRow,
    kids: Vec<Node<'a>>,
}

fn visible<'a>(agents: &'a [AgentRow], all: bool, hidden: &mut usize) -> Vec<Node<'a>> {
    let mut out = Vec::new();
    for a in agents {
        let kids = visible(&a.children, all, hidden);
        if all || !a.finished {
            out.push(Node { a, kids });
        } else {
            *hidden += 1;
            out.extend(kids);
        }
    }
    out
}

fn push_nodes<'a>(
    nodes: Vec<Node<'a>>,
    indent: &str,
    si: usize,
    key: &str,
    out: &mut Vec<Row<'a>>,
) {
    let n = nodes.len();
    for (i, node) in nodes.into_iter().enumerate() {
        let last = i + 1 == n;
        let prefix = format!("{indent}{}", if last { "└ " } else { "├ " });
        out.push(Row {
            sel: Sel::Agent(key.to_string(), node.a.id.clone()),
            si,
            kind: Kind::Agent(node.a, prefix),
        });
        let deeper = format!("{indent}{}", if last { "  " } else { "│ " });
        push_nodes(node.kids, &deeper, si, key, out);
    }
}

fn key_of(r: &SessionRow) -> String {
    format!(
        "{}#{}#{}",
        r.install_id,
        r.pid.unwrap_or(0),
        r.session_id.as_deref().unwrap_or("")
    )
}

fn find_agent<'a>(agents: &'a [AgentRow], id: &str) -> Option<&'a AgentRow> {
    agents.iter().find_map(|a| {
        (a.id == id)
            .then_some(a)
            .or_else(|| find_agent(&a.children, id))
    })
}

fn running(agents: &[AgentRow]) -> usize {
    agents
        .iter()
        .map(|a| usize::from(!a.finished) + running(&a.children))
        .sum()
}

pub struct TopScreen {
    pub sessions: Vec<Shown>,
    pub now: DateTime<Utc>,
    pub home: PathBuf,
    pub status: String,
    pub input: Option<Input>,
    /// Name of the session a send is running for.
    pub sending: Option<String>,
    /// The running send has typed and submitted its message.
    pub submitted: bool,
    /// A jump to a session's terminal is running.
    pub focusing: bool,
    /// (title, lines) of an open transcript tail.
    pub tail: Option<(String, Vec<String>)>,
    pub show_service: bool,
    folded: HashSet<String>,
    open_done: HashSet<String>,
    sel: Option<Sel>,
    quit_armed: bool,
}

impl TopScreen {
    pub fn new(rows: Vec<SessionRow>, now: DateTime<Utc>) -> TopScreen {
        TopScreen {
            sessions: Vec::new(),
            now,
            home: PathBuf::new(),
            status: String::new(),
            input: None,
            sending: None,
            submitted: false,
            focusing: false,
            tail: None,
            show_service: false,
            folded: HashSet::new(),
            open_done: HashSet::new(),
            sel: None,
            quit_armed: false,
        }
        .with(rows, now)
    }

    fn with(mut self, rows: Vec<SessionRow>, now: DateTime<Utc>) -> TopScreen {
        self.update(rows, now);
        self
    }

    /// New snapshot. Sessions missing from it stay (grey) for a minute.
    pub fn update(&mut self, rows: Vec<SessionRow>, now: DateTime<Utc>) {
        self.now = now;
        let live: HashSet<String> = rows.iter().map(key_of).collect();
        let gone = std::mem::take(&mut self.sessions)
            .into_iter()
            .filter(|s| !live.contains(&key_of(&s.row)))
            .map(|mut s| {
                s.gone_since.get_or_insert(now);
                s
            })
            .filter(|s| {
                s.gone_since
                    .is_some_and(|t| now - t <= Duration::seconds(KEEP_GONE))
            });
        self.sessions = rows
            .into_iter()
            .map(|row| Shown {
                row,
                gone_since: None,
            })
            .chain(gone)
            .collect();
    }

    pub fn send_submitted(&mut self) {
        self.submitted = self.sending.is_some();
    }

    pub fn focus_done(&mut self, msg: String) {
        self.focusing = false;
        self.status = msg;
    }

    /// Bracketed paste: goes into the input line only, control characters
    /// (newlines included) as spaces, so a paste never submits or acts as keys.
    pub fn on_paste(&mut self, text: &str) {
        if let Some(input) = self.input.as_mut() {
            input
                .buf
                .extend(text.chars().map(|c| if c.is_control() { ' ' } else { c }));
        }
    }

    pub fn send_done(&mut self, msg: String) {
        self.sending = None;
        self.submitted = false;
        self.status = msg;
    }

    pub fn agent(&self, si: usize, id: &str) -> Option<&AgentRow> {
        find_agent(&self.sessions.get(si)?.row.agents, id)
    }

    fn rows(&self) -> Vec<Row<'_>> {
        let mut out = Vec::new();
        for (si, s) in self.sessions.iter().enumerate() {
            if s.row.service && !self.show_service {
                continue;
            }
            let key = key_of(&s.row);
            out.push(Row {
                sel: Sel::Session(key.clone()),
                si,
                kind: Kind::Session,
            });
            // A gone session shows only its own line.
            if self.folded.contains(&key) || s.gone_since.is_some() {
                continue;
            }
            let mut hidden = 0;
            let nodes = visible(&s.row.agents, self.open_done.contains(&key), &mut hidden);
            push_nodes(nodes, "    ", si, &key, &mut out);
            if hidden > 0 {
                out.push(Row {
                    sel: Sel::Done(key),
                    si,
                    kind: Kind::Done(hidden),
                });
            }
        }
        out
    }

    fn cursor(&self, rows: &[Row]) -> usize {
        let Some(sel) = &self.sel else { return 0 };
        if let Some(i) = rows.iter().position(|r| &r.sel == sel) {
            return i;
        }
        let (Sel::Session(k) | Sel::Agent(k, _) | Sel::Done(k)) = sel;
        let session = Sel::Session(k.clone());
        rows.iter().position(|r| r.sel == session).unwrap_or(0)
    }

    pub fn on_key(&mut self, key: KeyEvent) -> TopAction {
        // Raw mode delivers ctrl+c as a key: it quits (or cancels input); other
        // ctrl and alt (Option as Meta) combinations must never reach s / c.
        let armed = std::mem::take(&mut self.quit_armed);
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            let ctrl_c =
                key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
            if !ctrl_c || self.input.take().is_some() || self.tail.take().is_some() {
                return TopAction::None;
            }
            return self.quit(armed);
        }
        if self.tail.is_some() {
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                self.tail = None;
            }
            return TopAction::None;
        }
        if self.input.is_some() {
            return self.on_input_key(key);
        }
        let rows = self.rows();
        let cur = self.cursor(&rows);
        let sels: Vec<Sel> = rows.iter().map(|r| r.sel.clone()).collect();
        let here = rows.get(cur).map(|r| (r.si, r.sel.clone()));
        drop(rows);
        let last = sels.len().saturating_sub(1);
        let to = match key.code {
            KeyCode::Down | KeyCode::Char('j') => Some((cur + 1).min(last)),
            KeyCode::Up | KeyCode::Char('k') => Some(cur.saturating_sub(1)),
            KeyCode::Home | KeyCode::Char('g') => Some(0),
            KeyCode::End | KeyCode::Char('G') => Some(last),
            _ => None,
        };
        if let Some(to) = to {
            self.sel = sels.get(to).cloned();
            return TopAction::None;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit(armed),
            KeyCode::Char('h') => {
                self.show_service = !self.show_service;
                TopAction::ToggleService
            }
            _ => match here {
                Some((si, sel)) => self.on_row_key(key, si, sel),
                None => TopAction::None,
            },
        }
    }

    /// Quit, unless a send is running: refused while it types, then asks once.
    fn quit(&mut self, armed: bool) -> TopAction {
        match &self.sending {
            None => TopAction::Quit,
            Some(name) if !self.submitted => {
                self.status = format!("wait: the message is being typed into {name}");
                TopAction::None
            }
            Some(_) if armed => TopAction::Quit,
            Some(name) => {
                self.quit_armed = true;
                self.status = format!(
                    "a send to {name} is in progress; press q again to quit (its draft may keep a \".\")"
                );
                TopAction::None
            }
        }
    }

    fn on_row_key(&mut self, key: KeyEvent, si: usize, sel: Sel) -> TopAction {
        let k = key_of(&self.sessions[si].row);
        let gone = self.sessions[si].gone_since.is_some();
        match (key.code, &sel) {
            (KeyCode::Right, Sel::Session(_)) if self.folded.remove(&k) => TopAction::Expand(si),
            (KeyCode::Right, Sel::Session(_)) => {
                let mut hidden = 0;
                visible(&self.sessions[si].row.agents, false, &mut hidden);
                if hidden > 0 && self.open_done.insert(k) {
                    TopAction::Expand(si)
                } else {
                    TopAction::None
                }
            }
            (KeyCode::Right | KeyCode::Enter, Sel::Done(_)) => {
                self.open_done.insert(k);
                TopAction::Expand(si)
            }
            (KeyCode::Left, _) => {
                self.sel = Some(Sel::Session(k.clone()));
                if self.open_done.remove(&k) || self.folded.insert(k) {
                    TopAction::Collapse(si)
                } else {
                    TopAction::None
                }
            }
            (KeyCode::Enter, Sel::Agent(_, id)) => TopAction::ShowTail(si, id.clone()),
            (KeyCode::Enter | KeyCode::Char('s' | 'c'), _) if gone => {
                self.status = ENDED.into();
                TopAction::None
            }
            (KeyCode::Enter, Sel::Session(_)) if self.focusing => TopAction::None,
            (KeyCode::Enter, Sel::Session(_)) => {
                self.focusing = true;
                self.status = "switching…".into();
                TopAction::Focus(si)
            }
            (KeyCode::Char('s'), _) if self.sending.is_some() => {
                self.status = IN_PROGRESS.into();
                TopAction::None
            }
            (KeyCode::Char('s'), _) => {
                let buf = match &sel {
                    Sel::Agent(_, id) => format!("agent {id}: "),
                    _ => String::new(),
                };
                self.input = Some(Input { buf, key: k });
                TopAction::StartInput(si)
            }
            (KeyCode::Char('c'), Sel::Session(_)) if self.sending.is_some() => {
                self.status = IN_PROGRESS.into();
                TopAction::None
            }
            (KeyCode::Char('c'), Sel::Session(_)) => {
                self.start_sending(si);
                TopAction::Compact(si)
            }
            _ => TopAction::None,
        }
    }

    fn start_sending(&mut self, si: usize) {
        let name = self.sessions[si].row.name.clone();
        self.status = format!("sending to {name}…");
        self.sending = Some(name);
        self.submitted = false;
    }

    fn on_input_key(&mut self, key: KeyEvent) -> TopAction {
        let Some(input) = self.input.as_mut() else {
            return TopAction::None;
        };
        match key.code {
            KeyCode::Esc => self.input = None,
            KeyCode::Backspace => {
                input.buf.pop();
            }
            KeyCode::Char(c) => input.buf.push(c),
            KeyCode::Enter => {
                let Some(Input { buf, key, .. }) = self.input.take() else {
                    return TopAction::None;
                };
                let row = self
                    .sessions
                    .iter()
                    .position(|s| s.gone_since.is_none() && key_of(&s.row) == key);
                match row {
                    None => self.status = ENDED.into(),
                    Some(_) if self.sending.is_some() => self.status = IN_PROGRESS.into(),
                    Some(row) => {
                        self.start_sending(row);
                        return TopAction::Send { row, text: buf };
                    }
                }
            }
            _ => {}
        }
        TopAction::None
    }
}

fn fit(s: &str, w: usize) -> String {
    let mut out: String = s.chars().take(w).collect();
    let n = out.chars().count();
    out.extend(std::iter::repeat_n(' ', w - n));
    out
}

fn tilde(p: &Path, home: &Path) -> String {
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

/// Which optional columns fit, and the width left for SESSION / AGENT.
struct Cols {
    growth: bool,
    cmp: bool,
    model: bool,
    name: usize,
}

impl Cols {
    // Widths with their leading space: CTX 15, +10m 7, STATE 8, CMP 4, MODEL 10, AGO 5.
    fn of(width: usize) -> Cols {
        let mut c = Cols {
            growth: true,
            cmp: true,
            model: true,
            name: 0,
        };
        for drop in 0..=3 {
            match drop {
                1 => c.model = false,
                2 => c.cmp = false,
                3 => c.growth = false,
                _ => {}
            }
            let fixed = 15
                + 8
                + 5
                + [c.growth, c.cmp, c.model]
                    .iter()
                    .zip([7, 4, 10])
                    .map(|(on, w)| if *on { w } else { 0 })
                    .sum::<usize>();
            c.name = width.saturating_sub(fixed);
            if c.name >= MIN_NAME {
                break;
            }
        }
        c
    }

    #[allow(clippy::too_many_arguments)]
    fn line<'a>(
        &self,
        name: String,
        ctx: String,
        bar: String,
        ctx_style: Style,
        growth: String,
        state: String,
        cmp: String,
        model: String,
        ago: String,
    ) -> Vec<Span<'a>> {
        let mut v = vec![
            Span::raw(fit(&name, self.name)),
            Span::styled(format!(" {ctx:>5} {bar}"), ctx_style),
        ];
        if self.growth {
            v.push(Span::raw(format!(" {growth:>6}")));
        }
        v.push(Span::raw(format!(" {}", fit(&state, 7))));
        if self.cmp {
            v.push(Span::raw(format!(" {cmp:>3}")));
        }
        if self.model {
            v.push(Span::raw(format!(" {}", fit(&model, 9))));
        }
        v.push(Span::raw(format!(" {ago:>4}")));
        v
    }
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

pub fn draw(f: &mut Frame, s: &TopScreen) {
    let [head, cols_area, list, foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(3),
    ])
    .areas(f.area());
    let dim = Style::new().add_modifier(Modifier::DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let live: Vec<&Shown> = s
        .sessions
        .iter()
        .filter(|x| x.gone_since.is_none() && (s.show_service || !x.row.service))
        .collect();
    let agents: usize = live.iter().map(|x| running(&x.row.agents)).sum();
    let hidden = s.sessions.iter().filter(|x| x.row.service).count();
    let plural = |n: usize, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    let title = format!(
        "agent-gc top · {} · {} running",
        plural(live.len(), "session"),
        plural(agents, "agent")
    );
    let keys = if s.show_service || hidden == 0 {
        "h service  q quit".to_string()
    } else {
        format!("h service ({hidden})  q quit")
    };
    let gap = usize::from(head.width).saturating_sub(title.chars().count() + keys.chars().count());
    let mut header = vec![Span::styled(title, bold)];
    if gap >= 2 {
        header.push(Span::styled(format!("{}{keys}", " ".repeat(gap)), dim));
    }
    f.render_widget(Paragraph::new(Line::from(header)), head);

    if let Some((title, lines)) = &s.tail {
        let mut text = vec![Line::styled(format!("tail of {title} · esc closes"), bold)];
        text.extend(lines.iter().map(|l| Line::raw(l.clone())));
        f.render_widget(Paragraph::new(text), cols_area.union(list));
    } else {
        draw_tree(f, s, cols_area, list);
    }

    let status = match &s.input {
        Some(i) => Line::from(vec![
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
        ]),
        None => Line::raw(s.status.clone()),
    };
    let help = if s.input.is_some() {
        "enter send · esc cancel"
    } else {
        "enter go to · s send · c /compact · ←/→ fold/unfold · ↑↓ move"
    };
    f.render_widget(
        Paragraph::new(vec![
            Line::styled("─".repeat(usize::from(foot.width)), dim),
            status,
            Line::styled(help, dim),
        ]),
        foot,
    );
}

fn draw_tree(
    f: &mut Frame,
    s: &TopScreen,
    cols_area: ratatui::layout::Rect,
    list: ratatui::layout::Rect,
) {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let c = Cols::of(usize::from(list.width));
    f.render_widget(
        Paragraph::new(Line::from(c.line(
            "SESSION / AGENT".into(),
            "CTX".into(),
            fit("", 8),
            Style::new(),
            "+10m".into(),
            "STATE".into(),
            "CMP".into(),
            "MODEL".into(),
            "AGO".into(),
        )))
        .style(dim),
        cols_area,
    );
    let rows = s.rows();
    let items: Vec<ListItem> = rows
        .iter()
        .map(|r| {
            let shown = &s.sessions[r.si];
            let line = match &r.kind {
                Kind::Session => {
                    let row = &shown.row;
                    let arrow = if s.folded.contains(&key_of(row)) {
                        "▶"
                    } else {
                        "▼"
                    };
                    let mark = if row.approximate { "≈" } else { "" };
                    let name = format!(
                        "{arrow} {mark}{:<12} {}",
                        row.name,
                        tilde(&row.cwd, &s.home)
                    );
                    let state = if shown.gone_since.is_some() {
                        "gone".to_string()
                    } else {
                        row.status.clone().unwrap_or_else(|| "?".into())
                    };
                    let (ctx, bar, cmp, model, ago) = stat_cells(&row.stats, s.now);
                    let growth = row.growth_10m.map_or("—".into(), signed);
                    Line::from(c.line(
                        name,
                        ctx,
                        bar,
                        load_style(row.load),
                        growth,
                        state,
                        cmp,
                        model,
                        ago,
                    ))
                }
                Kind::Agent(a, prefix) => {
                    let id: String = a.id.chars().take(8).collect();
                    let name = format!("{prefix}{id} {:<15} {}", a.agent_type, a.description);
                    let state = if a.finished { "done" } else { "running" };
                    let (ctx, bar, cmp, model, ago) = stat_cells(&a.stats, s.now);
                    Line::from(c.line(
                        name,
                        ctx,
                        bar,
                        load_style(a.load),
                        "—".into(),
                        state.into(),
                        cmp,
                        model,
                        ago,
                    ))
                }
                Kind::Done(n) => Line::styled(format!("    +{n} done"), dim),
            };
            if shown.gone_since.is_some() {
                ListItem::new(line).style(Style::new().fg(Color::DarkGray))
            } else {
                ListItem::new(line)
            }
        })
        .collect();
    let mut state = ListState::default().with_selected((!rows.is_empty()).then(|| s.cursor(&rows)));
    f.render_stateful_widget(
        List::new(items).highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
        list,
        &mut state,
    );
}

/// Status line text after a send finished.
pub fn outcome_message(name: &str, r: &Result<SendOutcome, SendError>) -> String {
    match r {
        Ok(SendOutcome::Sent) => format!("sent to {name}"),
        Ok(SendOutcome::DraftKeptSentinel) => {
            format!("sent to {name}; a \".\" was left in its draft")
        }
        Err(e) => e.to_string(),
    }
}

/// Brings the session's terminal to the front; returns the status line text
/// (empty when it worked).
pub fn focus_message(term: &dyn TerminalBackend, row: &SessionRow, home: &Path) -> String {
    let folder = tilde(&row.cwd, home);
    let Some(tty) = row.tty.as_deref() else {
        return format!("no terminal for this session, folder {folder}");
    };
    match term.locate(tty) {
        Where::Elsewhere { tty } => format!("session is in {tty}, folder {folder}"),
        w => match term.focus(&w) {
            Ok(()) => String::new(),
            Err(TermError::AutomationDenied) => AUTOMATION_OFF.into(),
            Err(e) => e.to_string(),
        },
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(TAIL_CHARS)
        .collect()
}

fn summarize(v: &Value) -> String {
    let kind = v["type"].as_str().unwrap_or("?");
    let text_of = |c: &Value| match c {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    };
    let (tool, body) = match &v["message"]["content"] {
        Value::Array(blocks) => match blocks.iter().find(|b| b["type"] == "tool_use") {
            Some(b) => (
                b["name"].as_str().unwrap_or("?").to_string(),
                b["input"].to_string(),
            ),
            None => match blocks.first() {
                Some(b) if b["type"] == "tool_result" => {
                    ("tool_result".into(), text_of(&b["content"]))
                }
                Some(b) if b["type"] == "thinking" => ("thinking".into(), text_of(&b["thinking"])),
                Some(b) => (
                    String::new(),
                    b["text"].as_str().unwrap_or_default().to_string(),
                ),
                None => (String::new(), String::new()),
            },
        },
        Value::Null => (
            v["subtype"].as_str().unwrap_or_default().to_string(),
            text_of(&v["content"]),
        ),
        c => (String::new(), text_of(c)),
    };
    let head = if tool.is_empty() {
        kind.to_string()
    } else {
        format!("{kind} {tool}")
    };
    format!("{head} {}", one_line(&body)).trim_end().to_string()
}

/// One line per transcript event (role/type, tool name, first 80 chars), the last `n`.
pub fn tail_lines(text: &str, n: usize) -> Vec<String> {
    let all: Vec<String> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|v| summarize(&v))
        .collect();
    all[all.len().saturating_sub(n)..].to_vec()
}

/// Last events of a transcript, reading only its last `TAIL_BYTES`.
fn read_tail(path: &Path) -> std::io::Result<Vec<String>> {
    let mut f = std::fs::File::open(path)?;
    let start = f.metadata()?.len().saturating_sub(TAIL_BYTES);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let text = match text.find('\n') {
        Some(i) if start > 0 => &text[i + 1..],
        _ => &text[..],
    };
    Ok(tail_lines(text, TAIL_EVENTS))
}

/// Claude Code installs and the load thresholds from settings.
pub fn sources(engine: &Engine) -> (Vec<Installation>, Thresholds) {
    let settings = engine.store.settings();
    let th = Thresholds {
        warn: settings.top_warn_tokens.unwrap_or(150_000),
        alert: settings.top_alert_tokens.unwrap_or(300_000),
    };
    let installs = engine.installs().into_iter().map(|(_, i)| i).collect();
    (installs, th)
}

fn snapshot(top: &mut Top, installs: &[Installation], th: Thresholds) -> Vec<SessionRow> {
    let procs = SystemProcesses.list();
    let ttys = agent_gc_core::top::tty::ttys();
    top.snapshot(installs, &procs, &ttys, th, Utc::now())
}

/// `agent-gc top --json`: one snapshot with compaction counts filled in.
pub fn json(engine: &Engine) -> anyhow::Result<()> {
    let (installs, th) = sources(engine);
    let mut top = Top::new();
    snapshot(&mut top, &installs, th);
    top.finish_counts();
    println!(
        "{}",
        serde_json::to_string_pretty(&snapshot(&mut top, &installs, th))?
    );
    Ok(())
}

/// How often a running send re-lists processes to see the session is alive.
const PROCS_EVERY: StdDuration = StdDuration::from_secs(5);

/// Runs one send on its own thread (it can wait up to 10 minutes for the
/// session to go idle again) and reports the status line text on `tx`.
/// What a send thread reports to the screen.
enum SendEvent {
    /// The message is typed and submitted (the first `term.send` returned).
    Submitted,
    Done(String),
}

/// Real terminals; reports `Submitted` once the first `send` (stash, text,
/// Enter) has returned without error.
struct Reporting {
    tx: Sender<SendEvent>,
    told: std::cell::Cell<bool>,
}

impl TerminalBackend for Reporting {
    fn locate(&self, tty: &str) -> Where {
        SystemTerminals.locate(tty)
    }
    fn focus(&self, w: &Where) -> Result<(), TermError> {
        SystemTerminals.focus(w)
    }
    fn send(&self, w: &Where, keys: &[Key]) -> Result<(), TermError> {
        let r = SystemTerminals.send(w, keys);
        if r.is_ok() && !self.told.replace(true) {
            let _ = self.tx.send(SendEvent::Submitted);
        }
        r
    }
}

fn spawn_send(tx: Sender<SendEvent>, row: SessionRow, dir: PathBuf, home: PathBuf, text: String) {
    std::thread::spawn(move || {
        let vim = vim_mode(&dir, &home);
        let stash = stash_key(&dir);
        let mut procs = Vec::new();
        let mut listed: Option<Instant> = None;
        let mut recheck = || {
            if listed.is_none_or(|t| t.elapsed() >= PROCS_EVERY) {
                procs = SystemProcesses.list();
                listed = Some(Instant::now());
            }
            read_sessions(&dir, &procs)?
                .into_iter()
                .find(|s| Some(s.pid) == row.pid)
                .map(|s| s.status)
        };
        let term = Reporting {
            tx: tx.clone(),
            told: std::cell::Cell::new(false),
        };
        let r = send(
            &term,
            &row,
            &mut recheck,
            &text,
            vim,
            &stash,
            &Waits::default(),
            &mut std::thread::sleep,
        );
        let _ = tx.send(SendEvent::Done(outcome_message(&row.name, &r)));
    });
}

/// The live screen: refreshes on file changes (at most twice a second) and
/// at least every 2 s, until `q`.
pub fn run(engine: &Engine) -> anyhow::Result<()> {
    use agent_gc_core::live::watch::FsWatcher;
    use ratatui::crossterm::event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind,
    };
    use ratatui::crossterm::execute;
    anyhow::ensure!(
        std::io::IsTerminal::is_terminal(&std::io::stdout()),
        "agent-gc top needs a terminal; use agent-gc top --json"
    );
    let (installs, th) = sources(engine);
    let installs: Vec<Installation> = installs
        .into_iter()
        .filter(|i| i.agent == AgentKind::Claude)
        .collect();
    let watched: Vec<PathBuf> = installs
        .iter()
        .flat_map(|i| [i.config_dir.join("sessions"), i.config_dir.join("projects")])
        .collect();
    let watcher = FsWatcher::new(&watched).ok();
    let mut top = Top::new();
    let mut screen = TopScreen::new(snapshot(&mut top, &installs, th), Utc::now());
    screen.home = engine.home.clone();
    let (tx, rx) = channel();
    let (focus_tx, focus_rx) = channel::<String>();
    let mut terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(std::io::stdout(), DisableBracketedPaste);
        hook(info);
    }));
    let result = (|| -> anyhow::Result<()> {
        let mut last = Instant::now();
        let mut changed = false;
        loop {
            terminal.draw(|f| draw(f, &screen))?;
            if event::poll(StdDuration::from_millis(250))? {
                let ev = event::read()?;
                if let Event::Paste(text) = &ev {
                    screen.on_paste(text);
                }
                if let Event::Key(key) = ev {
                    if key.kind == KeyEventKind::Press {
                        match screen.on_key(key) {
                            TopAction::Quit => return Ok(()),
                            TopAction::Focus(i) => {
                                // osascript may sit behind the macOS Automation prompt.
                                let (row, home) =
                                    (screen.sessions[i].row.clone(), engine.home.clone());
                                let tx = focus_tx.clone();
                                std::thread::spawn(move || {
                                    let _ = tx.send(focus_message(&SystemTerminals, &row, &home));
                                });
                            }
                            TopAction::Send { row, text } => {
                                start(&screen, &installs, row, text, &tx, &engine.home)
                            }
                            TopAction::Compact(row) => start(
                                &screen,
                                &installs,
                                row,
                                "/compact".into(),
                                &tx,
                                &engine.home,
                            ),
                            TopAction::ShowTail(i, id) => {
                                let path = screen.agent(i, &id).map(|a| a.transcript.clone());
                                match path.map(|p| read_tail(&p)) {
                                    Some(Ok(lines)) => screen.tail = Some((id, lines)),
                                    Some(Err(e)) => {
                                        screen.status = format!("cannot read transcript: {e}")
                                    }
                                    None => screen.status = "agent is gone".into(),
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    SendEvent::Submitted => screen.send_submitted(),
                    SendEvent::Done(msg) => screen.send_done(msg),
                }
            }
            if let Ok(msg) = focus_rx.try_recv() {
                screen.focus_done(msg);
            }
            changed |= watcher.as_ref().is_some_and(FsWatcher::changed);
            let age = last.elapsed();
            if age >= StdDuration::from_secs(2) || (changed && age >= StdDuration::from_millis(500))
            {
                screen.update(snapshot(&mut top, &installs, th), Utc::now());
                last = Instant::now();
                changed = false;
            }
        }
    })();
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    if let Some(name) = &screen.sending {
        eprintln!(
            "agent-gc: left while sending to {name} — its draft may end with \".\" or still be in Claude Code's stash (ctrl+s on an empty prompt restores it)"
        );
    }
    result
}

fn start(
    screen: &TopScreen,
    installs: &[Installation],
    row: usize,
    text: String,
    tx: &Sender<SendEvent>,
    home: &Path,
) {
    let row = screen.sessions[row].row.clone();
    let dir = installs
        .iter()
        .find(|i| i.id == row.install_id)
        .map(|i| i.config_dir.clone())
        .unwrap_or_default();
    spawn_send(tx.clone(), row, dir, home.to_path_buf(), text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_gc_core::chrono::{Duration, TimeZone};
    use agent_gc_core::top::send::{Refusal, Stage};
    use agent_gc_core::top::snapshot::{AgentRow, Load, TranscriptStatsView};
    use agent_gc_core::top::terminal::{Key, TermError, Where};
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
    }

    fn stats(ctx: u32) -> TranscriptStatsView {
        TranscriptStatsView {
            ctx_tokens: Some(ctx),
            model: Some("claude-opus-5-5".into()),
            last_activity: Some(t0() - Duration::minutes(3)),
            compactions: Some(1),
            dangling_tool_use: false,
        }
    }

    fn agent(id: &str, desc: &str, finished: bool) -> AgentRow {
        AgentRow {
            id: id.into(),
            agent_type: "general-purpose".into(),
            description: desc.into(),
            background: false,
            finished,
            stats: stats(130_000),
            load: Load::Normal,
            transcript: PathBuf::from(format!("/x/agent-{id}.jsonl")),
            children: vec![],
        }
    }

    fn session(name: &str, pid: u32, ctx: u32, status: &str, agents: Vec<AgentRow>) -> SessionRow {
        SessionRow {
            install_id: "claude:~/.claude".into(),
            pid: Some(pid),
            tty: Some(format!("ttys0{pid}")),
            session_id: Some(format!("sid-{pid}")),
            name: name.into(),
            cwd: PathBuf::from("/home/u/EMCD"),
            status: Some(status.into()),
            service: false,
            approximate: false,
            stats: stats(ctx),
            load: Load::Alert,
            growth_10m: Some(40_000),
            agents,
        }
    }

    fn two() -> Vec<SessionRow> {
        vec![
            session(
                "emcd-18",
                11,
                712_000,
                "idle",
                vec![agent("ac9ed17e", "Geo gap", false)],
            ),
            session("personal-46", 12, 180_000, "busy", vec![]),
        ]
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn text_at(s: &TopScreen, width: u16) -> String {
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 20)).unwrap();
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

    fn text(s: &TopScreen) -> String {
        text_at(s, 110)
    }

    #[test]
    fn renders_tree_with_ctx_and_status() {
        let s = TopScreen::new(two(), t0());
        let t = text(&s);
        for want in [
            "emcd-18",
            "712k",
            "idle",
            "busy",
            "└ ac9ed17e",
            "Geo gap",
            "personal-46",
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
        let line = t.lines().find(|l| l.contains("personal-46")).unwrap();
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

    #[test]
    fn service_sessions_hidden_until_h() {
        let mut rows = two();
        let mut svc = session("observer", 13, 5_000, "idle", vec![]);
        svc.service = true;
        rows.push(svc);
        let mut s = TopScreen::new(rows, t0());
        assert!(!text(&s).contains("observer"));
        assert_eq!(s.on_key(key(KeyCode::Char('h'))), TopAction::ToggleService);
        assert!(text(&s).contains("observer"), "{}", text(&s));
        s.on_key(key(KeyCode::Char('h')));
        assert!(!text(&s).contains("observer"));
    }

    #[test]
    fn enter_on_session_focuses_on_agent_shows_tail() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::Focus(0));
        s.focus_done(String::new());
        s.on_key(key(KeyCode::Down));
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            TopAction::ShowTail(0, "ac9ed17e".into())
        );
        s.on_key(key(KeyCode::Char('j')));
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::Focus(1));
        s.focus_done(String::new());
        s.on_key(key(KeyCode::Char('k')));
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::Focus(0));
    }

    #[test]
    fn tail_view_shows_lines_and_esc_closes() {
        let mut s = TopScreen::new(two(), t0());
        s.tail = Some(("ac9ed17e".into(), vec!["assistant Bash ls -la".into()]));
        assert!(text(&s).contains("assistant Bash ls -la"));
        assert_eq!(s.on_key(key(KeyCode::Esc)), TopAction::None);
        assert!(s.tail.is_none());
        assert!(text(&s).contains("emcd-18"));
    }

    #[test]
    fn s_on_subagent_targets_parent_with_prefill() {
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Char('s'))), TopAction::StartInput(0));
        let input = s.input.as_ref().unwrap();
        assert!(input.buf.starts_with("agent ac9ed17e: "), "{}", input.buf);
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::None);
        s.on_key(key(KeyCode::Backspace));
        for c in "hi".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        assert!(
            text(&s).contains("to emcd-18: agent ac9ed17e: hi"),
            "{}",
            text(&s)
        );
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            TopAction::Send {
                row: 0,
                text: "agent ac9ed17e: hi".into()
            }
        );
        assert!(s.input.is_none());
        assert_eq!(s.sending.as_deref(), Some("emcd-18"));
        assert!(text(&s).contains("sending to emcd-18…"), "{}", text(&s));
    }

    #[test]
    fn esc_cancels_input() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('s'))), TopAction::StartInput(0));
        assert_eq!(s.input.as_ref().unwrap().buf, "");
        s.on_key(key(KeyCode::Char('x')));
        assert_eq!(s.on_key(key(KeyCode::Esc)), TopAction::None);
        assert!(s.input.is_none());
        assert!(s.sending.is_none());
    }

    #[test]
    fn c_on_subagent_is_ignored() {
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::None);
        assert!(s.sending.is_none());
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(0));
        assert_eq!(s.sending.as_deref(), Some("emcd-18"));
    }

    #[test]
    fn second_send_while_in_flight_is_refused() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(0));
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::None);
        assert_eq!(s.status, "a send is already in progress");
        assert_eq!(s.on_key(key(KeyCode::Char('s'))), TopAction::None);
        assert!(s.input.is_none());
        s.send_done("sent to emcd-18".into());
        assert!(s.sending.is_none());
        assert_eq!(s.status, "sent to emcd-18");
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(1));
    }

    #[test]
    fn q_while_sending_asks_twice() {
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('c')));
        s.send_submitted();
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::None);
        assert!(s.status.contains("q again"), "{}", s.status);
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::Quit);
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::Quit);
    }

    #[test]
    fn ctrl_keys_never_send() {
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(ctrl('s')), TopAction::None);
        assert!(s.input.is_none());
        assert_eq!(s.on_key(ctrl('c')), TopAction::Quit);
        assert!(s.sending.is_none());
        s.on_key(key(KeyCode::Char('s')));
        assert_eq!(s.on_key(ctrl('c')), TopAction::None);
        assert!(s.input.is_none(), "ctrl+c cancels the input");
    }

    #[test]
    fn ctrl_c_during_send_needs_confirmation() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(0));
        s.send_submitted();
        assert_eq!(s.on_key(ctrl_c), TopAction::None);
        assert!(s.status.contains("again"), "{}", s.status);
        assert_eq!(s.on_key(ctrl_c), TopAction::Quit);
    }

    #[test]
    fn quit_refused_before_submitted() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('c')));
        let wait = "wait: the message is being typed into emcd-18";
        for k in [
            key(KeyCode::Char('q')),
            key(KeyCode::Char('q')),
            ctrl_c,
            ctrl_c,
        ] {
            assert_eq!(s.on_key(k), TopAction::None);
            assert_eq!(s.status, wait);
        }
        s.send_submitted();
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::None);
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::Quit);
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('c')));
        s.send_done("session is busy".into());
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::Quit);
    }

    #[test]
    fn second_enter_while_focusing_is_ignored() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::Focus(0));
        assert_eq!(s.status, "switching…");
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::None);
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::None);
        s.focus_done("session is in ttys011, folder ~/EMCD".into());
        assert_eq!(s.status, "session is in ttys011, folder ~/EMCD");
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::Focus(1));
    }

    #[test]
    fn paste_appends_to_input_without_sending() {
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('s')));
        s.on_key(key(KeyCode::Char('>')));
        s.on_paste("line one\nline two\r\n\tc");
        assert_eq!(s.input.as_ref().unwrap().buf, ">line one line two   c");
        assert!(s.sending.is_none());
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            TopAction::Send {
                row: 0,
                text: ">line one line two   c".into()
            }
        );
    }

    #[test]
    fn paste_outside_input_is_ignored() {
        let mut s = TopScreen::new(two(), t0());
        s.on_paste("c\nq\n");
        assert!(s.input.is_none());
        assert!(s.sending.is_none());
        assert_eq!(s.status, "");
    }

    #[test]
    fn alt_c_does_not_compact() {
        let alt = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT);
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(alt('c')), TopAction::None);
        assert_eq!(s.on_key(alt('s')), TopAction::None);
        assert_eq!(s.on_key(alt('q')), TopAction::None);
        assert!(s.sending.is_none() && s.input.is_none());
        s.on_key(key(KeyCode::Char('s')));
        s.on_key(alt('x'));
        assert_eq!(s.input.as_ref().unwrap().buf, "");
    }

    #[test]
    fn gone_session_stays_grey_for_60s() {
        let mut s = TopScreen::new(two(), t0());
        let only_second = vec![two().remove(1)];
        s.update(only_second.clone(), t0() + Duration::seconds(10));
        let t = text(&s);
        let line = t.lines().find(|l| l.contains("emcd-18")).expect(&t);
        assert!(line.contains("gone"), "{line}");
        s.on_key(key(KeyCode::End));
        s.update(only_second.clone(), t0() + Duration::seconds(69));
        assert!(text(&s).contains("emcd-18"));
        s.update(only_second, t0() + Duration::seconds(71));
        assert!(!text(&s).contains("emcd-18"), "{}", text(&s));
        assert!(text(&s).contains("personal-46"));
    }

    #[test]
    fn enter_on_gone_session_does_not_focus() {
        let mut s = TopScreen::new(two(), t0());
        s.update(vec![two().remove(1)], t0() + Duration::seconds(1));
        // The live session sorts first, the gone one after it.
        s.on_key(key(KeyCode::End));
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::None);
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::None);
        assert_eq!(s.status, "session has ended");
    }

    fn many() -> Vec<SessionRow> {
        vec![session(
            "emcd-18",
            11,
            712_000,
            "idle",
            vec![
                agent("aaaa0001", "Running one", false),
                agent("dddd0001", "Old task one", true),
                agent("dddd0002", "Old task two", true),
                agent("dddd0003", "Old task three", true),
            ],
        )]
    }

    #[test]
    fn finished_agents_collapsed_into_done_line() {
        let s = TopScreen::new(many(), t0());
        let t = text(&s);
        assert!(t.contains("Running one"), "{t}");
        assert!(t.contains("+3 done"), "{t}");
        assert!(!t.contains("Old task"), "{t}");
    }

    #[test]
    fn right_arrow_expands_done_line() {
        let mut s = TopScreen::new(many(), t0());
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Right)), TopAction::Expand(0));
        let t = text(&s);
        for want in ["Old task one", "Old task two", "Old task three", "done"] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
        assert!(!t.contains("+3 done"), "{t}");
        assert_eq!(s.on_key(key(KeyCode::Left)), TopAction::Collapse(0));
        assert!(!text(&s).contains("Old task"));
        assert!(text(&s).contains("+3 done"));
    }

    #[test]
    fn left_on_session_folds_its_agents() {
        let mut s = TopScreen::new(many(), t0());
        assert_eq!(s.on_key(key(KeyCode::Left)), TopAction::Collapse(0));
        let t = text(&s);
        assert!(!t.contains("Running one"), "{t}");
        assert!(t.contains("▶ emcd-18"), "{t}");
        assert_eq!(s.on_key(key(KeyCode::Right)), TopAction::Expand(0));
        assert!(text(&s).contains("▼ emcd-18"));
        assert!(text(&s).contains("Running one"));
    }

    struct FakeTerm(Where, Option<TermError>);
    impl TerminalBackend for FakeTerm {
        fn locate(&self, _tty: &str) -> Where {
            self.0.clone()
        }
        fn focus(&self, _w: &Where) -> Result<(), TermError> {
            match &self.1 {
                Some(TermError::AutomationDenied) => Err(TermError::AutomationDenied),
                Some(e) => Err(TermError::Other(e.to_string())),
                None => Ok(()),
            }
        }
        fn send(&self, _w: &Where, _k: &[Key]) -> Result<(), TermError> {
            unreachable!("focus never types")
        }
    }

    #[test]
    fn focus_messages() {
        let row = &two()[0];
        let home = PathBuf::from("/home/u");
        let elsewhere = FakeTerm(
            Where::Elsewhere {
                tty: "ttys011".into(),
            },
            None,
        );
        assert_eq!(
            focus_message(&elsewhere, row, &home),
            "session is in ttys011, folder ~/EMCD"
        );
        let denied = FakeTerm(
            Where::ITerm {
                tty: "ttys011".into(),
            },
            Some(TermError::AutomationDenied),
        );
        assert_eq!(
            focus_message(&denied, row, &home),
            "iTerm2 automation is off: System Settings → Privacy & Security → Automation"
        );
        let ok = FakeTerm(
            Where::Tmux {
                pane: "main:1.0".into(),
            },
            None,
        );
        assert_eq!(focus_message(&ok, row, &home), "");
    }

    #[test]
    fn outcome_messages() {
        assert_eq!(
            outcome_message("emcd-18", &Ok(SendOutcome::Sent)),
            "sent to emcd-18"
        );
        assert_eq!(
            outcome_message("emcd-18", &Ok(SendOutcome::DraftKeptSentinel)),
            "sent to emcd-18; a \".\" was left in its draft"
        );
        assert_eq!(
            outcome_message("emcd-18", &Err(SendError::Refused(Refusal::Busy))),
            "session is busy"
        );
        let e = SendError::Term {
            err: TermError::NotFound,
            stage: Stage::AfterSubmit,
        };
        assert_eq!(
            outcome_message("x", &Err(e)),
            "terminal error (after submit): session window not found"
        );
    }

    #[test]
    fn tail_lines_summarize_last_events() {
        let long = "x".repeat(200);
        let text = [
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"first\"}}".to_string(),
            "not json".to_string(),
            format!("{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{long}\"}}]}}}}"),
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"name\":\"Bash\",\"input\":{\"command\":\"ls -la\"}}]}}".to_string(),
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"content\":\"file.txt\"}]}}".to_string(),
        ]
        .join("\n");
        let lines = tail_lines(&text, 3);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].starts_with("assistant"), "{lines:?}");
        assert_eq!(lines[0].chars().filter(|c| *c == 'x').count(), 80);
        assert!(
            lines[1].contains("Bash") && lines[1].contains("ls -la"),
            "{lines:?}"
        );
        assert!(
            lines[2].contains("tool_result") && lines[2].contains("file.txt"),
            "{lines:?}"
        );
    }
}
