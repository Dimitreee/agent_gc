//! State and keys of the `top` screen: the session tree, selection, folding,
//! the input line and the guards around sending.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration as StdDuration, Instant};

use super::heap_view::{HeapKey, HeapView};
use agent_gc_core::chrono::{DateTime, Duration, Local, Utc};
use agent_gc_core::top::limits::AccountLimits;
use agent_gc_core::top::snapshot::{AgentRow, SessionRow};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

const KEEP_GONE: i64 = 60;
const IN_PROGRESS: &str = "a send to this session is already in progress";
const ENDED: &str = "session has ended";
const NOT_CLAUDE: &str = "send and /compact work in Claude Code sessions only";
/// Finished commands kept for the bottom of the screen.
const KEEP_RESULTS: usize = 2;

/// A command running in the background: one line at the bottom until it ends.
pub struct Job {
    /// What it does, e.g. `/compact → blog-18`.
    pub what: String,
    pub since: Instant,
}

impl Job {
    fn new(what: String) -> Job {
        Job {
            what,
            since: Instant::now(),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum TopAction {
    None,
    Quit,
    Focus(usize),
    StartInput(usize),
    Send {
        row: usize,
        text: String,
    },
    Compact(usize),
    ShowTail(usize, String),
    ToggleService,
    Collapse(usize),
    Expand(usize),
    /// End this session's process (confirmed with `y`).
    Kill(usize),
    /// Analyze this session's context for the `H` overlay.
    Heap(usize),
    /// Analyze it again (`r` in the overlay).
    HeapRefresh(usize),
}

/// Column the session lines are ordered by. Agents keep their tree order
/// under their session; sessions that ended stay at the bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    /// As the snapshot lists them.
    Tree,
    Pid,
    Cpu,
    Mem,
    Disk,
    Ctx,
    Share,
    Growth,
    State,
    Ago,
    Name,
}

impl SortKey {
    /// Order `<` and `>` move through, the same as the columns on screen.
    pub const ALL: [SortKey; 11] = [
        SortKey::Pid,
        SortKey::Cpu,
        SortKey::Mem,
        SortKey::Disk,
        SortKey::Ctx,
        SortKey::Share,
        SortKey::Growth,
        SortKey::State,
        SortKey::Ago,
        SortKey::Name,
        SortKey::Tree,
    ];

    pub fn title(self) -> &'static str {
        match self {
            SortKey::Tree => "tree",
            SortKey::Pid => "PID",
            SortKey::Cpu => "%CPU",
            SortKey::Mem => "MEM",
            SortKey::Disk => "DISK",
            SortKey::Ctx => "CTX",
            SortKey::Share => "5h",
            SortKey::Growth => "+10m",
            SortKey::State => "STATE",
            SortKey::Ago => "AGO",
            SortKey::Name => "SESSION",
        }
    }

    /// Like top: the biggest first, except for names and pids.
    fn descending(self) -> bool {
        !matches!(
            self,
            SortKey::Pid | SortKey::Name | SortKey::Tree | SortKey::Ago
        )
    }
}

/// A session's process with everything it started (MCP servers, shells…).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProcStat {
    /// Percent of one core; `None` until a second sample.
    pub cpu: Option<f32>,
    /// Resident memory, bytes.
    pub rss: u64,
    /// The session process's own start time (to end exactly it).
    pub start_time: u64,
}

/// Every key of the screen, for `?`.
pub const HELP: &[&str] = &[
    "move       ↑ ↓  j k  g G (first, last)",
    "tree       ← fold · → unfold, show finished agents",
    "session    enter go to its terminal · s send a message · c /compact",
    "agent      enter show the end of its transcript",
    "sort       < > previous/next column · R reverse",
    "           P %CPU · M memory · T context · N pid",
    "filter     / type to filter by name, folder or agent · enter keep · esc clear",
    "heap       H what is in the selected session's context",
    "end        K end the selected session (asks y/n; SIGTERM, SIGKILL after 5 s)",
    "show       h service sessions · ? this help",
    "quit       q (esc clears a filter first)",
];

pub struct Shown {
    pub row: SessionRow,
    /// When the session dropped out of the snapshot; shown grey for a minute.
    pub gone_since: Option<DateTime<Utc>>,
}

pub struct Input {
    pub buf: String,
    pub(super) key: String,
}

/// Selected line, by identity so it survives refreshes.
#[derive(Clone, PartialEq, Debug)]
enum Sel {
    Session(String),
    Agent(String, String),
    Done(String),
}

pub(super) enum Kind<'a> {
    Session,
    Agent(&'a AgentRow, String),
    Done(usize),
}

pub(super) struct Row<'a> {
    sel: Sel,
    pub(super) si: usize,
    pub(super) kind: Kind<'a>,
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

/// Identity of a session line: install + pid. Not the session id, which
/// changes on `/clear` while the process (and its terminal) stays the same.
pub(super) fn key_of(r: &SessionRow) -> String {
    match r.pid {
        Some(pid) => format!("{}#{pid}", r.install_id),
        None => format!(
            "{}#sid:{}",
            r.install_id,
            r.session_id.as_deref().unwrap_or("")
        ),
    }
}

fn find_agent<'a>(agents: &'a [AgentRow], id: &str) -> Option<&'a AgentRow> {
    agents.iter().find_map(|a| {
        (a.id == id)
            .then_some(a)
            .or_else(|| find_agent(&a.children, id))
    })
}

pub(super) fn running(agents: &[AgentRow]) -> usize {
    agents
        .iter()
        .map(|a| usize::from(!a.finished) + running(&a.children))
        .sum()
}

/// A send running for one session.
pub struct InFlight {
    pub name: String,
    /// The message has been typed and submitted.
    pub submitted: bool,
    /// `/compact`: after submitting it waits for the compaction to finish.
    pub compact: bool,
    pub job: Job,
}

pub struct TopScreen {
    pub sessions: Vec<Shown>,
    pub now: DateTime<Utc>,
    pub home: PathBuf,
    pub status: String,
    pub input: Option<Input>,
    /// Sends in flight, by session key; other sessions stay controllable.
    pub sending: HashMap<String, InFlight>,
    /// A jump to a session's terminal is running.
    pub focusing: Option<Job>,
    /// Sessions being ended (SIGTERM, then SIGKILL), by session key.
    pub ending: HashMap<String, Job>,
    /// The last finished commands, oldest first, with when they finished.
    pub results: Vec<(DateTime<Local>, String)>,
    /// (title, lines) of an open transcript tail.
    pub tail: Option<(String, Vec<String>)>,
    /// The `H` overlay, when open.
    pub heap: Option<HeapView>,
    pub show_service: bool,
    /// Plan limits per account, for the header.
    pub limits: Vec<AccountLimits>,
    /// The limits worker has not delivered yet: header says `limits: loading`.
    pub limits_loading: bool,
    /// All sessions' build caches together; `None` until measured.
    pub disk_total: Option<u64>,
    /// Install labels by install id.
    pub labels: HashMap<String, String>,
    /// CPU and memory per session pid (its process tree).
    pub procs: HashMap<u32, ProcStat>,
    pub sort: SortKey,
    pub reverse: bool,
    /// Sessions shown: name, folder or an agent contains it (any case).
    pub filter: String,
    /// The filter is being typed.
    pub filtering: bool,
    /// Session key waiting for `y` to be ended.
    confirm_kill: Option<String>,
    pub(super) folded: HashSet<String>,
    open_done: HashSet<String>,
    sel: Option<Sel>,
    /// Consecutive quit presses while a send was in flight.
    quit_presses: u8,
}

impl TopScreen {
    pub fn new(rows: Vec<SessionRow>, now: DateTime<Utc>) -> TopScreen {
        TopScreen {
            sessions: Vec::new(),
            now,
            home: PathBuf::new(),
            status: String::new(),
            input: None,
            sending: HashMap::new(),
            focusing: None,
            ending: HashMap::new(),
            results: Vec::new(),
            tail: None,
            heap: None,
            show_service: false,
            limits: Vec::new(),
            limits_loading: false,
            disk_total: None,
            labels: HashMap::new(),
            procs: HashMap::new(),
            sort: SortKey::Tree,
            reverse: false,
            filter: String::new(),
            filtering: false,
            confirm_kill: None,
            folded: HashSet::new(),
            open_done: HashSet::new(),
            sel: None,
            quit_presses: 0,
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

    pub fn send_submitted(&mut self, key: &str) {
        if let Some(f) = self.sending.get_mut(key) {
            f.submitted = true;
        }
    }

    pub fn focus_done(&mut self, msg: String) {
        let job = self.focusing.take();
        match (msg.is_empty(), job) {
            (true, Some(j)) => self.finished(j.what.replace("switching to", "switched to")),
            (true, None) => {}
            (false, _) => self.finished(msg),
        }
    }

    /// The session's process has been dealt with (`msg` says how).
    pub fn end_done(&mut self, key: &str, msg: String) {
        self.ending.remove(key);
        self.finished(msg);
    }

    /// A command finished: its result goes under the running ones, and the
    /// hint it may have left on the status line is dropped.
    fn finished(&mut self, msg: String) {
        self.status.clear();
        self.results.push((Local::now(), msg));
        let extra = self.results.len().saturating_sub(KEEP_RESULTS);
        self.results.drain(..extra);
    }

    /// The latest result, or "" if nothing has finished yet.
    #[cfg(test)]
    pub fn last_result(&self) -> &str {
        self.results.last().map_or("", |(_, m)| m.as_str())
    }

    /// What is running, oldest first: (what and its phase, running for).
    pub fn jobs(&self) -> Vec<(String, StdDuration)> {
        let mut v: Vec<(&Job, String)> = self
            .sending
            .values()
            .map(|f| {
                let phase = match (f.compact, f.submitted) {
                    (_, false) => "typing",
                    (true, true) => "compacting; the draft comes back when it ends",
                    (false, true) => "submitted; restoring the draft",
                };
                (&f.job, format!("{} · {phase}", f.job.what))
            })
            .chain(self.focusing.iter().map(|j| (j, j.what.clone())))
            .chain(self.ending.values().map(|j| {
                (
                    j,
                    format!("{} · SIGTERM, SIGKILL if still there after 5 s", j.what),
                )
            }))
            .collect();
        v.sort_by_key(|(j, _)| j.since);
        v.into_iter()
            .map(|(j, text)| (text, j.since.elapsed()))
            .collect()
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

    pub fn send_done(&mut self, key: &str, msg: String) {
        self.sending.remove(key);
        self.finished(msg);
    }

    pub fn agent(&self, si: usize, id: &str) -> Option<&AgentRow> {
        find_agent(&self.sessions.get(si)?.row.agents, id)
    }

    /// Sessions in screen order: hidden service ones and those the filter
    /// leaves out dropped, sorted by `sort`, ended ones last.
    pub(super) fn order(&self) -> Vec<usize> {
        let needle = self.filter.to_lowercase();
        let mut idx: Vec<usize> = (0..self.sessions.len())
            .filter(|&si| {
                let s = &self.sessions[si];
                (self.show_service || !s.row.service)
                    && (needle.is_empty() || self.matches(&s.row, &needle))
            })
            .collect();
        let key = self.sort;
        let flip = key.descending() != self.reverse;
        idx.sort_by(|&a, &b| {
            let (x, y) = (&self.sessions[a], &self.sessions[b]);
            x.gone_since
                .is_some()
                .cmp(&y.gone_since.is_some())
                .then_with(|| {
                    let o = self.compare(key, &x.row, &y.row);
                    if flip {
                        o.reverse()
                    } else {
                        o
                    }
                })
                .then(a.cmp(&b))
        });
        idx
    }

    fn matches(&self, row: &SessionRow, needle: &str) -> bool {
        fn agents(list: &[AgentRow], needle: &str) -> bool {
            list.iter().any(|a| {
                a.description.to_lowercase().contains(needle)
                    || a.agent_type.to_lowercase().contains(needle)
                    || agents(&a.children, needle)
            })
        }
        row.name.to_lowercase().contains(needle)
            || row
                .cwd
                .display()
                .to_string()
                .to_lowercase()
                .contains(needle)
            || agents(&row.agents, needle)
    }

    /// Ascending order of two sessions by `key`; unknown values first.
    fn compare(&self, key: SortKey, x: &SessionRow, y: &SessionRow) -> std::cmp::Ordering {
        use std::cmp::Ordering::Equal;
        let stat = |r: &SessionRow| r.pid.and_then(|p| self.procs.get(&p)).copied();
        let f = |v: Option<f64>| v.unwrap_or(f64::NEG_INFINITY);
        let num = |a: Option<f64>, b: Option<f64>| f(a).partial_cmp(&f(b)).unwrap_or(Equal);
        let share = |r: &SessionRow| {
            r.share_5h.as_ref().map(|s| match s {
                agent_gc_core::top::limits::Share::Estimated(v)
                | agent_gc_core::top::limits::Share::Relative(v) => *v,
            })
        };
        match key {
            SortKey::Tree => Equal,
            SortKey::Pid => x.pid.cmp(&y.pid),
            SortKey::Cpu => num(
                stat(x).and_then(|s| s.cpu).map(f64::from),
                stat(y).and_then(|s| s.cpu).map(f64::from),
            ),
            SortKey::Mem => stat(x).map(|s| s.rss).cmp(&stat(y).map(|s| s.rss)),
            SortKey::Disk => x.disk.cmp(&y.disk),
            SortKey::Ctx => x.stats.ctx_tokens.cmp(&y.stats.ctx_tokens),
            SortKey::Share => num(share(x), share(y)),
            SortKey::Growth => x.growth_10m.cmp(&y.growth_10m),
            SortKey::State => {
                // Stalled first, then busy, then the rest.
                let rank = |r: &SessionRow| {
                    (
                        r.stall.is_some(),
                        r.status.as_deref() == Some("busy"),
                        r.status.clone(),
                    )
                };
                rank(x).cmp(&rank(y))
            }
            // Most recent activity first (ascending age).
            SortKey::Ago => y.stats.last_activity.cmp(&x.stats.last_activity),
            SortKey::Name => x.name.cmp(&y.name),
        }
    }

    pub(super) fn rows(&self) -> Vec<Row<'_>> {
        let mut out = Vec::new();
        for si in self.order() {
            let s = &self.sessions[si];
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

    pub(super) fn cursor(&self, rows: &[Row]) -> usize {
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
        let presses = std::mem::take(&mut self.quit_presses).saturating_add(1);
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            let ctrl_c =
                key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
            if !ctrl_c || self.input.take().is_some() || self.tail.take().is_some() {
                return TopAction::None;
            }
            return self.quit(presses);
        }
        if let Some(v) = &mut self.heap {
            return match v.on_key(key) {
                HeapKey::Stay => TopAction::None,
                HeapKey::Close => {
                    self.heap = None;
                    TopAction::None
                }
                HeapKey::Refresh => {
                    // Rows are rebuilt on every snapshot: find the session again.
                    let key = v.key.clone();
                    match self
                        .sessions
                        .iter()
                        .position(|s| s.gone_since.is_none() && key_of(&s.row) == key)
                    {
                        Some(i) => {
                            if let Some(v) = &mut self.heap {
                                v.row = i;
                            }
                            TopAction::HeapRefresh(i)
                        }
                        None => {
                            if let Some(v) = &mut self.heap {
                                v.loaded(Err("the session has ended".into()));
                            }
                            TopAction::None
                        }
                    }
                }
            };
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
        if self.filtering {
            match key.code {
                KeyCode::Esc => {
                    self.filter.clear();
                    self.filtering = false;
                }
                KeyCode::Enter => self.filtering = false,
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Char(c) => self.filter.push(c),
                _ => {}
            }
            return TopAction::None;
        }
        if let Some(k) = self.confirm_kill.take() {
            if key.code != KeyCode::Char('y') {
                self.status = "not ended".into();
                return TopAction::None;
            }
            return match self
                .sessions
                .iter()
                .position(|s| s.gone_since.is_none() && key_of(&s.row) == k)
            {
                Some(si) => {
                    self.status.clear();
                    let name = &self.sessions[si].row.name;
                    self.ending.insert(k, Job::new(format!("ending {name}")));
                    TopAction::Kill(si)
                }
                None => {
                    self.status = ENDED.into();
                    TopAction::None
                }
            };
        }
        let sort = |s: &mut Self, k: SortKey| {
            s.sort = k;
            s.reverse = false;
            s.status = format!("sorted by {}", k.title());
            TopAction::None
        };
        match key.code {
            KeyCode::Char('?') => {
                self.tail = Some(("keys".into(), HELP.iter().map(|l| l.to_string()).collect()));
                return TopAction::None;
            }
            KeyCode::Char('/') => {
                self.filtering = true;
                return TopAction::None;
            }
            KeyCode::Char('<' | '>') => {
                let i = SortKey::ALL
                    .iter()
                    .position(|k| *k == self.sort)
                    .unwrap_or(0);
                let n = SortKey::ALL.len();
                let next = if key.code == KeyCode::Char('>') {
                    (i + 1) % n
                } else {
                    (i + n - 1) % n
                };
                return sort(self, SortKey::ALL[next]);
            }
            KeyCode::Char('R') => {
                self.reverse = !self.reverse;
                return TopAction::None;
            }
            KeyCode::Char('P') => return sort(self, SortKey::Cpu),
            KeyCode::Char('M') => return sort(self, SortKey::Mem),
            KeyCode::Char('T') => return sort(self, SortKey::Ctx),
            KeyCode::Char('N') => return sort(self, SortKey::Pid),
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                return TopAction::None;
            }
            _ => {}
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
            KeyCode::Char('q') | KeyCode::Esc => self.quit(presses),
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

    /// Quit, unless a send is running. While a message is being typed the
    /// third press in a row quits anyway; once all are submitted, the second.
    /// `presses` counts consecutive quit presses, this one included.
    fn quit(&mut self, presses: u8) -> TopAction {
        if self.sending.is_empty() {
            return TopAction::Quit;
        }
        let typing = self
            .sending
            .values()
            .find(|f| !f.submitted)
            .map(|f| f.name.clone());
        let needed = if typing.is_some() { 3 } else { 2 };
        if presses >= needed {
            return TopAction::Quit;
        }
        self.quit_presses = presses;
        self.status = match typing {
            Some(name) if presses + 1 == needed => format!(
                "wait: the message is being typed into {name}; press q once more to quit anyway"
            ),
            Some(name) => format!("wait: the message is being typed into {name}"),
            None => format!(
                "a send to {} is in progress; press q again to quit (its draft may keep a \".\")",
                self.sending_names()
            ),
        };
        TopAction::None
    }

    /// Names of the sessions with a send in flight, sorted, comma-separated.
    pub fn sending_names(&self) -> String {
        let mut v: Vec<&str> = self.sending.values().map(|f| f.name.as_str()).collect();
        v.sort_unstable();
        v.join(", ")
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
            (KeyCode::Char('H'), _) => {
                let name = self.sessions[si].row.name.clone();
                self.heap = Some(HeapView::new(name, si, k));
                TopAction::Heap(si)
            }
            (KeyCode::Char('K'), _) if gone => {
                self.status = ENDED.into();
                TopAction::None
            }
            (KeyCode::Char('K'), _) if self.sessions[si].row.shared_pid => {
                let row = &self.sessions[si].row;
                self.status = format!(
                    "{} shares its process (pid {}) with other sessions; end it from Hermes",
                    row.name,
                    row.pid.unwrap_or_default()
                );
                TopAction::None
            }
            (KeyCode::Char('K'), _) => {
                let row = &self.sessions[si].row;
                self.status = match row.pid {
                    Some(pid) => {
                        self.confirm_kill = Some(k);
                        format!(
                            "end {} (pid {pid})? y ends it (SIGTERM, then SIGKILL after 5 s), any other key keeps it",
                            row.name
                        )
                    }
                    None => format!("no process known for {}", row.name),
                };
                TopAction::None
            }
            (KeyCode::Enter | KeyCode::Char('s' | 'c'), _) if gone => {
                self.status = ENDED.into();
                TopAction::None
            }
            (KeyCode::Char('s' | 'c'), _)
                if self.sessions[si].row.agent != agent_gc_core::model::AgentKind::Claude =>
            {
                self.status = NOT_CLAUDE.into();
                TopAction::None
            }
            (KeyCode::Enter, Sel::Session(_)) if self.focusing.is_some() => TopAction::None,
            (KeyCode::Enter, Sel::Session(_)) => {
                self.status.clear();
                let name = &self.sessions[si].row.name;
                self.focusing = Some(Job::new(format!("switching to {name}")));
                TopAction::Focus(si)
            }
            (KeyCode::Char('s'), _) if self.sending.contains_key(&k) => {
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
            (KeyCode::Char('c'), Sel::Session(_)) if self.sending.contains_key(&k) => {
                self.status = IN_PROGRESS.into();
                TopAction::None
            }
            (KeyCode::Char('c'), Sel::Session(_)) => {
                self.start_sending(si, true);
                TopAction::Compact(si)
            }
            _ => TopAction::None,
        }
    }

    fn start_sending(&mut self, si: usize, compact: bool) {
        let row = &self.sessions[si].row;
        let (key, name) = (key_of(row), row.name.clone());
        self.status.clear();
        let what = if compact {
            format!("/compact → {name}")
        } else {
            format!("sending to {name}")
        };
        self.sending.insert(
            key,
            InFlight {
                name,
                submitted: false,
                compact,
                job: Job::new(what),
            },
        );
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
                    Some(_) if self.sending.contains_key(&key) => self.status = IN_PROGRESS.into(),
                    Some(row) => {
                        // `/compact keep …` typed here is still a compaction.
                        let compact = agent_gc_core::top::send::is_compact(buf.trim());
                        self.start_sending(row, compact);
                        return TopAction::Send { row, text: buf };
                    }
                }
            }
            _ => {}
        }
        TopAction::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::fixtures::*;
    use agent_gc_core::chrono::Duration;
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};

    /// Key of `two()[0]` (blog-18).
    fn k0() -> String {
        key_of(&two()[0])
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
    fn shift_h_on_session_and_agent_asks_for_heap() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('H'))), TopAction::Heap(0));
        assert_eq!(s.heap.as_ref().unwrap().name, "blog-18");
        // Keys go to the overlay while it is open; esc closes it.
        assert_eq!(s.on_key(key(KeyCode::Char('r'))), TopAction::HeapRefresh(0));
        assert_eq!(s.on_key(key(KeyCode::Esc)), TopAction::None);
        assert!(s.heap.is_none());
        // On a subagent row: the session it belongs to.
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Char('H'))), TopAction::Heap(0));
    }

    #[test]
    fn refresh_follows_the_session_not_the_row_index() {
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('H')));
        // The session list is rebuilt with the viewed session second.
        let mut rows = two();
        rows.reverse();
        s.update(rows, t0());
        let want = s
            .sessions
            .iter()
            .position(|x| x.row.name == "blog-18")
            .unwrap();
        assert_eq!(
            s.on_key(key(KeyCode::Char('r'))),
            TopAction::HeapRefresh(want)
        );
        // Gone: no refresh, the view says so instead of waiting forever.
        s.update(vec![], t0() + Duration::minutes(1));
        assert_eq!(s.on_key(key(KeyCode::Char('r'))), TopAction::None);
        assert!(s.heap.as_ref().unwrap().state.is_err());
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
            text(&s).contains("to blog-18: agent ac9ed17e: hi"),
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
        assert_eq!(s.sending_names(), "blog-18");
        assert!(
            text(&s).contains("sending to blog-18 · typing"),
            "{}",
            text(&s)
        );
    }

    #[test]
    fn esc_cancels_input() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('s'))), TopAction::StartInput(0));
        assert_eq!(s.input.as_ref().unwrap().buf, "");
        s.on_key(key(KeyCode::Char('x')));
        assert_eq!(s.on_key(key(KeyCode::Esc)), TopAction::None);
        assert!(s.input.is_none());
        assert!(s.sending.is_empty());
    }

    fn hermes(shared: bool) -> SessionRow {
        let mut r = session("ping", 92, 0, "idle", vec![]);
        r.agent = agent_gc_core::model::AgentKind::Hermes;
        r.shared_pid = shared;
        r
    }

    #[test]
    fn hermes_rows_refuse_send_compact_and_shared_kill() {
        let mut s = TopScreen::new(vec![hermes(true)], t0());
        assert_eq!(s.on_key(key(KeyCode::Char('s'))), TopAction::None);
        assert_eq!(s.status, NOT_CLAUDE);
        assert!(s.input.is_none());
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::None);
        assert!(s.sending.is_empty());
        assert_eq!(s.on_key(key(KeyCode::Char('K'))), TopAction::None);
        assert!(s.confirm_kill.is_none(), "{}", s.status);
        assert!(s.status.contains("shares its process"));
        // a Hermes chat with its own process can be ended
        let mut s = TopScreen::new(vec![hermes(false)], t0());
        s.on_key(key(KeyCode::Char('K')));
        assert!(s.confirm_kill.is_some());
        assert_eq!(s.on_key(key(KeyCode::Char('y'))), TopAction::Kill(0));
    }

    #[test]
    fn c_on_subagent_is_ignored() {
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::None);
        assert!(s.sending.is_empty());
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(0));
        assert_eq!(s.sending_names(), "blog-18");
    }

    #[test]
    fn compact_with_instructions_typed_as_a_message_shows_as_a_compaction() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('s'))), TopAction::StartInput(0));
        for c in "/compact keep the plan".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        assert!(matches!(
            s.on_key(key(KeyCode::Enter)),
            TopAction::Send { .. }
        ));
        assert!(text(&s).contains("/compact → "), "{}", text(&s));
    }

    #[test]
    fn second_send_to_the_same_session_is_refused() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(0));
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::None);
        assert_eq!(s.status, "a send to this session is already in progress");
        // s on its subagent targets the same session
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Char('s'))), TopAction::None);
        assert!(s.input.is_none());
        s.send_done(&k0(), "sent to blog-18".into());
        assert!(s.sending.is_empty());
        assert_eq!(s.last_result(), "sent to blog-18");
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(0));
    }

    #[test]
    fn other_sessions_stay_controllable_while_one_sends() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(0));
        s.on_key(key(KeyCode::End));
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(1));
        assert_eq!(s.sending_names(), "blog-18, notes-46");
        // A's result does not end B's send
        s.send_done(&k0(), "sent to blog-18".into());
        assert_eq!(s.sending_names(), "notes-46");
        assert_eq!(s.on_key(key(KeyCode::Char('s'))), TopAction::None);
        s.on_key(key(KeyCode::Home));
        assert_eq!(s.on_key(key(KeyCode::Char('s'))), TopAction::StartInput(0));
        s.on_key(key(KeyCode::Char('x')));
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            TopAction::Send {
                row: 0,
                text: "x".into()
            }
        );
    }

    #[test]
    fn quit_guard_applies_while_any_send_is_typing() {
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('c')));
        s.on_key(key(KeyCode::End));
        s.on_key(key(KeyCode::Char('c')));
        s.send_submitted(&k0());
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::None);
        assert!(
            s.status.contains("being typed into notes-46"),
            "{}",
            s.status
        );
        let k1 = key_of(&two()[1]);
        s.send_submitted(&k1);
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::Quit);
    }

    #[test]
    fn key_survives_clear_in_the_target() {
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('s')));
        s.on_key(key(KeyCode::Char('h')));
        // /clear in blog-18: same process, new session id
        let mut rows = two();
        rows[0].session_id = Some("sid-after-clear".into());
        s.update(rows.clone(), t0() + Duration::seconds(2));
        assert!(!text(&s).contains("gone"), "{}", text(&s));
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            TopAction::Send {
                row: 0,
                text: "h".into()
            }
        );
        // the selection stays on the same line too
        s.send_done(&k0(), String::new());
        s.on_key(key(KeyCode::End));
        rows[1].session_id = Some("other".into());
        s.update(rows, t0() + Duration::seconds(4));
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::Focus(1));
    }

    #[test]
    fn q_while_sending_asks_twice() {
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('c')));
        s.send_submitted(&k0());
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
        assert!(s.sending.is_empty());
        s.on_key(key(KeyCode::Char('s')));
        assert_eq!(s.on_key(ctrl('c')), TopAction::None);
        assert!(s.input.is_none(), "ctrl+c cancels the input");
    }

    #[test]
    fn ctrl_c_during_send_needs_confirmation() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(0));
        s.send_submitted(&k0());
        assert_eq!(s.on_key(ctrl_c), TopAction::None);
        assert!(s.status.contains("again"), "{}", s.status);
        assert_eq!(s.on_key(ctrl_c), TopAction::Quit);
    }

    #[test]
    fn quit_refused_before_submitted_until_the_third_press() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        for third in [key(KeyCode::Char('q')), ctrl_c] {
            let mut s = TopScreen::new(two(), t0());
            s.on_key(key(KeyCode::Char('c')));
            assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::None);
            assert_eq!(s.status, "wait: the message is being typed into blog-18");
            assert_eq!(s.on_key(ctrl_c), TopAction::None);
            assert!(
                s.status.contains("once more to quit anyway"),
                "{}",
                s.status
            );
            assert_eq!(s.on_key(third), TopAction::Quit);
            assert_eq!(s.sending_names(), "blog-18", "run() prints the notice");
        }
        // another key in between starts the count again
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('c')));
        s.on_key(key(KeyCode::Char('q')));
        s.on_key(key(KeyCode::Char('q')));
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::None);
        // after submit the second press quits
        s.send_submitted(&k0());
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::Quit);
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('c')));
        s.send_done(&k0(), "session is busy".into());
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::Quit);
    }

    #[test]
    fn second_enter_while_focusing_is_ignored() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::Focus(0));
        assert!(text(&s).contains("switching to blog-18"), "{}", text(&s));
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::None);
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::None);
        s.focus_done("session is in ttys011, folder ~/blog".into());
        assert_eq!(s.last_result(), "session is in ttys011, folder ~/blog");
        assert!(!text(&s).contains("switching to"), "{}", text(&s));
        assert_eq!(s.on_key(key(KeyCode::Enter)), TopAction::Focus(1));
    }

    #[test]
    fn paste_appends_to_input_without_sending() {
        let mut s = TopScreen::new(two(), t0());
        s.on_key(key(KeyCode::Char('s')));
        s.on_key(key(KeyCode::Char('>')));
        s.on_paste("line one\nline two\r\n\tc");
        assert_eq!(s.input.as_ref().unwrap().buf, ">line one line two   c");
        assert!(s.sending.is_empty());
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
        assert!(s.sending.is_empty());
        assert_eq!(s.status, "");
    }

    #[test]
    fn alt_c_does_not_compact() {
        let alt = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT);
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(alt('c')), TopAction::None);
        assert_eq!(s.on_key(alt('s')), TopAction::None);
        assert_eq!(s.on_key(alt('q')), TopAction::None);
        assert!(s.sending.is_empty() && s.input.is_none());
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
        let line = t.lines().find(|l| l.contains("blog-18")).expect(&t);
        assert!(line.contains("gone"), "{line}");
        s.on_key(key(KeyCode::End));
        s.update(only_second.clone(), t0() + Duration::seconds(69));
        assert!(text(&s).contains("blog-18"));
        s.update(only_second, t0() + Duration::seconds(71));
        assert!(!text(&s).contains("blog-18"), "{}", text(&s));
        assert!(text(&s).contains("notes-46"));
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
        assert!(t.contains("▶ blog-18"), "{t}");
        assert_eq!(s.on_key(key(KeyCode::Right)), TopAction::Expand(0));
        assert!(text(&s).contains("▼ blog-18"));
        assert!(text(&s).contains("Running one"));
    }
    fn names(s: &TopScreen) -> Vec<String> {
        s.rows()
            .iter()
            .filter(|r| matches!(r.kind, Kind::Session))
            .map(|r| s.sessions[r.si].row.name.clone())
            .collect()
    }

    fn three() -> Vec<SessionRow> {
        let mut v = two();
        v.push(session("alpha-03", 5, 400_000, "idle", vec![]));
        v
    }

    #[test]
    fn sorting_like_top() {
        let mut s = TopScreen::new(three(), t0());
        assert_eq!(names(&s), ["blog-18", "notes-46", "alpha-03"]);
        for (pid, cpu, rss) in [(11, 1.0, 300), (12, 50.0, 100), (5, 9.0, 900)] {
            s.procs.insert(
                pid,
                ProcStat {
                    cpu: Some(cpu),
                    rss,
                    start_time: 0,
                },
            );
        }
        s.on_key(key(KeyCode::Char('P')));
        assert_eq!(names(&s), ["notes-46", "alpha-03", "blog-18"]);
        s.on_key(key(KeyCode::Char('M')));
        assert_eq!(names(&s), ["alpha-03", "blog-18", "notes-46"]);
        s.on_key(key(KeyCode::Char('T')));
        assert_eq!(names(&s), ["blog-18", "alpha-03", "notes-46"]);
        s.on_key(key(KeyCode::Char('R')));
        assert_eq!(names(&s), ["notes-46", "alpha-03", "blog-18"]);
        s.on_key(key(KeyCode::Char('N')));
        assert_eq!(names(&s), ["alpha-03", "blog-18", "notes-46"]);
        // `>` moves to the next column; past the last comes the tree order.
        s.sort = SortKey::Name;
        s.on_key(key(KeyCode::Char('>')));
        assert_eq!(s.sort, SortKey::Tree);
        assert_eq!(names(&s), ["blog-18", "notes-46", "alpha-03"]);
        s.on_key(key(KeyCode::Char('<')));
        assert_eq!(s.sort, SortKey::Name);
        assert_eq!(names(&s), ["alpha-03", "blog-18", "notes-46"]);
    }

    #[test]
    fn ended_sessions_stay_last_whatever_the_sort() {
        let mut s = TopScreen::new(three(), t0());
        s.update(two(), t0() + Duration::seconds(5));
        s.on_key(key(KeyCode::Char('N')));
        assert_eq!(names(&s), ["blog-18", "notes-46", "alpha-03"]);
    }

    #[test]
    fn filter_by_name_folder_or_agent() {
        let mut s = TopScreen::new(three(), t0());
        s.on_key(key(KeyCode::Char('/')));
        assert!(s.filtering);
        for c in "NOTES".chars() {
            assert_eq!(s.on_key(key(KeyCode::Char(c))), TopAction::None);
        }
        assert_eq!(names(&s), ["notes-46"]);
        s.on_key(key(KeyCode::Enter));
        assert!(!s.filtering);
        // Keys act again, the filter stays.
        assert_eq!(s.on_key(key(KeyCode::Char('j'))), TopAction::None);
        assert_eq!(names(&s), ["notes-46"]);
        // Agents count: "fix bug" is blog-18's agent.
        s.filter = "fix bug".into();
        assert_eq!(names(&s), ["blog-18"]);
        // Esc clears the filter first, then quits.
        assert_eq!(s.on_key(key(KeyCode::Esc)), TopAction::None);
        assert_eq!(names(&s).len(), 3);
        assert_eq!(s.on_key(key(KeyCode::Esc)), TopAction::Quit);
    }

    #[test]
    fn end_session_asks_first() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('K'))), TopAction::None);
        assert!(s.status.contains("end blog-18 (pid 11)?"), "{}", s.status);
        // Anything but y keeps it, and is not acted on.
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::None);
        assert_eq!(s.status, "not ended");
        s.on_key(key(KeyCode::Char('K')));
        assert_eq!(s.on_key(key(KeyCode::Char('y'))), TopAction::Kill(0));
        assert!(
            text(&s).contains("ending blog-18 · SIGTERM"),
            "{}",
            text(&s)
        );
        s.end_done(&k0(), "ended pid 11".into());
        assert!(s.ending.is_empty());
        assert_eq!(s.last_result(), "ended pid 11");
        // An ended session cannot be ended.
        let mut s = TopScreen::new(two(), t0());
        s.update(vec![], t0() + Duration::seconds(5));
        s.on_key(key(KeyCode::Char('K')));
        assert_eq!(s.on_key(key(KeyCode::Char('y'))), TopAction::None);
    }
}
