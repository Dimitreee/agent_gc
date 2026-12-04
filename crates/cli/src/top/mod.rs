//! `agent-gc top`: live tree of Claude Code sessions and their subagents, with
//! keys to jump to a session's terminal and to type into it.

mod heap_view;
mod render;
mod screen;
mod tail;

pub use render::draw;
use render::tilde;
use screen::key_of;
pub use screen::{ProcStat, TopAction, TopScreen};
use tail::read_tail;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration as StdDuration, Instant};

use agent_gc_core::chrono::Utc;
use agent_gc_core::claude::sources::{configured_hook_commands, configured_mcp_servers};
use agent_gc_core::engine::Engine;
use agent_gc_core::heap::{self, Heap};
use agent_gc_core::procs::{ProcInfo, ProcSampler, ProcessTable, SystemProcesses};
use agent_gc_core::top::cc_settings::{stash_key, vim_mode};
use agent_gc_core::top::limits::{group_by_account, AccountLimits};
use agent_gc_core::top::send::{send, Live, SendError, SendOutcome, Waits};
use agent_gc_core::top::sessions::read_sessions;
use agent_gc_core::top::snapshot::{
    live_paths, ClosedScan, ClosedWeights, SessionRow, Thresholds, Top, TopInputs,
};
use agent_gc_core::top::terminal::{
    ps_stat, Key, SystemTerminals, TermError, TerminalBackend, Where,
};
use agent_gc_core::{AgentKind, Installation};

const AUTOMATION_OFF: &str =
    "iTerm2 automation is off: System Settings → Privacy & Security → Automation";

/// CPU and memory of each session's process with all it started (MCP
/// servers, shells, builds), like a folded process tree in htop.
pub fn proc_stats(
    rows: &[SessionRow],
    procs: &[ProcInfo],
) -> std::collections::HashMap<u32, ProcStat> {
    rows.iter()
        .filter_map(|r| r.pid)
        .filter_map(|pid| {
            let me = procs.iter().find(|p| p.proc.pid == pid)?;
            let tree: Vec<&ProcInfo> = std::iter::once(me)
                .chain(agent_gc_core::procs::descendants(procs, pid))
                .collect();
            Some((
                pid,
                ProcStat {
                    // Known once every process in the tree has two samples.
                    cpu: tree.iter().map(|p| p.cpu).sum::<Option<f32>>(),
                    rss: tree.iter().map(|p| p.proc.rss).sum(),
                    start_time: me.proc.start_time,
                },
            ))
        })
        .collect()
}

/// Ends a session's process; the status line text. Only an agent process,
/// and only the one that was shown (pid and start time).
fn end_session(pid: u32, start_time: u64) -> String {
    let alive = SystemProcesses
        .list()
        .into_iter()
        .find(|p| p.pid == pid && p.start_time == start_time);
    match alive {
        None => "the session had already ended".into(),
        // The engine checks again: an agent process, or a Hermes process that
        // runs this one session only.
        Some(_) => match Engine::system().and_then(|e| e.terminate_session(pid, start_time)) {
            Ok(()) => format!("ended pid {pid}"),
            Err(e) => format!("could not end pid {pid}: {e:#}"),
        },
    }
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

/// Default for `top_stall_secs`.
const STALL_SECS: u64 = 120;
/// Shortest gap between two process samples (CPU needs two samples, and
/// sysinfo a minimum interval between them).
const SAMPLE_EVERY: StdDuration = StdDuration::from_secs(2);

/// What `top` reads besides transcripts: installs, settings and the
/// configured hook and MCP commands (for the stall diagnosis).
pub struct Sources {
    pub installs: Vec<Installation>,
    pub th: Thresholds,
    pub stall_after: StdDuration,
    pub hook_cmds: Vec<String>,
    pub mcp_cmds: Vec<(String, String)>,
    pub data_dir: PathBuf,
    pub home: PathBuf,
    pub tmp_root: PathBuf,
}

/// Claude Code installs, thresholds from settings and configured commands.
pub fn sources(engine: &Engine) -> Sources {
    let settings = engine.store.settings();
    let th = Thresholds {
        warn: settings.top_warn_tokens.unwrap_or(150_000),
        alert: settings.top_alert_tokens.unwrap_or(300_000),
    };
    let installs: Vec<Installation> = engine.installs().into_iter().map(|(_, i)| i).collect();
    let claude = || installs.iter().filter(|i| i.agent == AgentKind::Claude);
    let mut hook_cmds: Vec<String> = claude().flat_map(configured_hook_commands).collect();
    hook_cmds.sort();
    hook_cmds.dedup();
    let mut mcp_cmds: Vec<(String, String)> = claude().flat_map(configured_mcp_servers).collect();
    mcp_cmds.sort();
    mcp_cmds.dedup();
    Sources {
        th,
        stall_after: StdDuration::from_secs(settings.top_stall_secs.unwrap_or(STALL_SECS)),
        hook_cmds,
        mcp_cmds,
        data_dir: engine.store.root().to_path_buf(),
        home: engine.home.clone(),
        tmp_root: engine.tmp_root(),
        installs,
    }
}

fn inputs<'a>(
    src: &'a Sources,
    procs: &'a [ProcInfo],
    ttys: &'a std::collections::HashMap<u32, String>,
) -> TopInputs<'a> {
    TopInputs {
        installs: &src.installs,
        procs,
        ttys,
        th: src.th,
        data_dir: &src.data_dir,
        home: &src.home,
        tmp_root: &src.tmp_root,
        stall_after: src.stall_after,
        hook_cmds: &src.hook_cmds,
        mcp_cmds: &src.mcp_cmds,
    }
}

/// `agent-gc top --json`: one snapshot with compaction counts filled in, as
/// `{ "limits": [...], "disk_total": n, "sessions": [...] }`. One process sample, so child
/// CPU is unknown.
pub fn json(engine: &Engine) -> anyhow::Result<()> {
    let (sessions, limits, disk_total) = one_snapshot(engine);
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "limits": limits,
            "disk_total": disk_total,
            "sessions": sessions,
        }))?
    );
    Ok(())
}

/// Analyze a session's context on its own thread; the result comes back
/// keyed by the session, so a view opened on another session ignores it.
fn spawn_heap(
    row: &SessionRow,
    installs: &[Installation],
    data_dir: &Path,
    tx: &Sender<(String, Result<Heap, String>)>,
) {
    let key = key_of(row);
    let Some(transcript) = row.transcript.clone() else {
        let _ = tx.send((key, Err("no transcript found for this session".into())));
        return;
    };
    let inst = installs
        .iter()
        .find(|i| i.id == row.install_id && i.agent == AgentKind::Claude)
        .cloned();
    let (cwd, data_dir, tx) = (row.cwd.clone(), data_dir.to_path_buf(), tx.clone());
    std::thread::spawn(move || {
        let cfg = inst.and_then(|i| {
            let store = agent_gc_core::store::Store::open(data_dir).ok()?;
            Some(heap::base::config(&i, &cwd, &store))
        });
        let r = heap::analyze(&transcript, cfg).map_err(|e| format!("cannot read transcript: {e}"));
        let _ = tx.send((key, r));
    });
}

/// One snapshot of the live sessions, outside the interactive screen.
fn one_snapshot(engine: &Engine) -> (Vec<SessionRow>, Vec<AccountLimits>, Option<u64>) {
    let src = sources(engine);
    let procs = ProcSampler::new().sample();
    let ttys = agent_gc_core::top::tty::ttys();
    let mut top = Top::new();
    // The first pass only starts the compaction counts; the closed
    // transcripts are scanned once, in the second.
    top.snapshot_rows(&inputs(&src, &procs, &ttys), Utc::now());
    top.finish_counts();
    let (rows, limits) = top.snapshot_with_limits(&inputs(&src, &procs, &ttys), Utc::now());
    (rows, limits, top.disk_total())
}

/// The live sessions, as `top --json` lists them.
pub(crate) fn live_rows(engine: &Engine) -> Vec<SessionRow> {
    one_snapshot(engine).0
}

/// Closed transcripts are scanned at most this often.
const CLOSED_EVERY: StdDuration = StdDuration::from_secs(30);

/// Runs `ClosedScan` on its own thread: at most one scan in flight, at most
/// one started per `CLOSED_EVERY`, the last result kept.
struct LimitsWorker {
    tx: Sender<HashSet<PathBuf>>,
    rx: Receiver<ClosedWeights>,
    in_flight: bool,
    started: Option<Instant>,
    latest: Option<ClosedWeights>,
}

impl LimitsWorker {
    fn spawn(mut scan: impl FnMut(HashSet<PathBuf>) -> ClosedWeights + Send + 'static) -> Self {
        let (tx, req) = channel::<HashSet<PathBuf>>();
        let (res, rx) = channel();
        std::thread::spawn(move || {
            for live in req {
                if res.send(scan(live)).is_err() {
                    break;
                }
            }
        });
        LimitsWorker {
            tx,
            rx,
            in_flight: false,
            started: None,
            latest: None,
        }
    }

    /// Takes a finished scan, if any; true when a new result arrived.
    fn receive(&mut self) -> bool {
        let mut got = false;
        while let Ok(r) = self.rx.try_recv() {
            self.latest = Some(r);
            self.in_flight = false;
            got = true;
        }
        got
    }

    /// Takes a finished scan and starts the next one when none is running
    /// and the last started `CLOSED_EVERY` or more before `now`. `live` (the
    /// live transcripts, not read by the scan) is built only then.
    fn poll(&mut self, live: impl FnOnce() -> HashSet<PathBuf>, now: Instant) {
        self.receive();
        let due = self
            .started
            .is_none_or(|t| now.saturating_duration_since(t) >= CLOSED_EVERY);
        if !self.in_flight && due && self.tx.send(live()).is_ok() {
            self.in_flight = true;
            self.started = Some(now);
        }
    }
}

/// Header limits and shares for a frame from the worker's latest result:
/// `(limits, loading)`. Before the first result, one placeholder per
/// account and no shares.
fn frame_limits(
    top: &Top,
    rows: &mut [SessionRow],
    worker: &LimitsWorker,
    groups: &[Vec<String>],
    now: agent_gc_core::chrono::DateTime<Utc>,
) -> (Vec<AccountLimits>, bool) {
    match &worker.latest {
        Some(scan) => (top.apply_limits(rows, scan, now), false),
        None => (
            groups
                .iter()
                .map(|g| AccountLimits {
                    installs: g.clone(),
                    five_hour: None,
                    seven_day: None,
                    fresh: false,
                    snapshot_at: None,
                    other: None,
                })
                .collect(),
            true,
        ),
    }
}

/// How often a running send re-lists processes to see the session is alive.
const PROCS_EVERY: StdDuration = StdDuration::from_secs(5);

/// What a send thread reports to the screen, tagged with the session key.
enum SendEvent {
    /// The message is typed and submitted (the first `term.send` returned).
    Submitted(String),
    Done(String, String),
}

fn apply(screen: &mut TopScreen, ev: SendEvent) {
    match ev {
        SendEvent::Submitted(key) => screen.send_submitted(&key),
        SendEvent::Done(key, msg) => screen.send_done(&key, msg),
    }
}

/// Runs `f` on its own thread and always reports exactly one message on
/// `tx`: what `f` returns, or `fallback` if `f` panics, so the screen never
/// waits forever on a thread that died.
fn spawn_reporting<T: Send + 'static>(
    tx: Sender<T>,
    fallback: T,
    f: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<()> {
    struct Report<T> {
        tx: Sender<T>,
        msg: Option<T>,
    }
    impl<T> Drop for Report<T> {
        fn drop(&mut self) {
            if let Some(m) = self.msg.take() {
                let _ = self.tx.send(m);
            }
        }
    }
    std::thread::spawn(move || {
        let mut report = Report {
            tx,
            msg: Some(fallback),
        };
        report.msg = Some(f());
    })
}

/// Real terminals; reports `Submitted` once the first `send` (stash, text,
/// Enter) has returned without error.
struct Reporting {
    tx: Sender<SendEvent>,
    key: String,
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
            let _ = self.tx.send(SendEvent::Submitted(self.key.clone()));
        }
        r
    }
}

/// Runs one send on its own thread (a `/compact` can wait up to 10 minutes
/// for the session to go idle again) and reports on `tx`.
fn spawn_send(tx: Sender<SendEvent>, row: SessionRow, dir: PathBuf, home: PathBuf, text: String) {
    let key = key_of(&row);
    let fallback = SendEvent::Done(
        key.clone(),
        format!(
            "send to {} failed unexpectedly; its draft may end with \".\" or be in Claude Code's stash (ctrl+s on an empty prompt restores it)",
            row.name
        ),
    );
    spawn_reporting(tx.clone(), fallback, move || {
        let vim = vim_mode(&dir, &home);
        let stash = stash_key(&dir);
        let mut procs = Vec::new();
        let mut listed: Option<Instant> = None;
        let mut status = || {
            if listed.is_none_or(|t| t.elapsed() >= PROCS_EVERY) {
                procs = SystemProcesses.list();
                listed = Some(Instant::now());
            }
            read_sessions(&dir, &procs)?
                .into_iter()
                .find(|s| Some(s.pid) == row.pid)
                .map(|s| s.status)
        };
        let mut stat = ps_stat;
        let mut sleep = std::thread::sleep;
        let mut live = Live {
            status: &mut status,
            stat: &mut stat,
            sleep: &mut sleep,
        };
        let term = Reporting {
            tx,
            key: key.clone(),
            told: std::cell::Cell::new(false),
        };
        let r = send(
            &term,
            &row,
            &mut live,
            &text,
            vim,
            &stash,
            &Waits::default(),
        );
        SendEvent::Done(key, outcome_message(&row.name, &r))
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
    let mut src = sources(engine);
    src.installs
        .retain(|i| matches!(i.agent, AgentKind::Claude | AgentKind::Hermes));
    let installs = src.installs.clone();
    let watched: Vec<PathBuf> = installs
        .iter()
        .flat_map(|i| match i.agent {
            // Session leases, and state.db's write-ahead log (titles, turns).
            AgentKind::Hermes => [
                i.config_dir.join("runtime"),
                i.config_dir.join("state.db-wal"),
            ],
            _ => [i.config_dir.join("sessions"), i.config_dir.join("projects")],
        })
        .collect();
    let watcher = FsWatcher::new(&watched).ok();
    let mut top = Top::new();
    // One sampler for the whole run: CPU is measured between its samples.
    let mut sampler = ProcSampler::new();
    let mut procs = sampler.sample();
    let mut sampled = Instant::now();
    // Accounts are read once; snapshots and closed transcripts are read on
    // a worker so no frame waits for them.
    let groups = group_by_account(&installs, &src.home);
    let mut worker = {
        let (installs, groups, data_dir) = (installs.clone(), groups.clone(), src.data_dir.clone());
        let mut scan = ClosedScan::default();
        LimitsWorker::spawn(move |live| scan.scan(&installs, &groups, &data_dir, &live, Utc::now()))
    };
    let frame = |top: &mut Top, worker: &mut LimitsWorker, procs: &[ProcInfo]| {
        let ttys = agent_gc_core::top::tty::ttys();
        let now = Utc::now();
        let mut rows = top.snapshot_rows(&inputs(&src, procs, &ttys), now);
        worker.poll(|| live_paths(&rows), Instant::now());
        let (limits, loading) = frame_limits(top, &mut rows, worker, &groups, now);
        (rows, limits, loading, now)
    };
    let (rows, limits, loading, now) = frame(&mut top, &mut worker, &procs);
    let mut screen = TopScreen::new(rows, now);
    screen.disk_total = top.disk_total();
    screen.limits = limits;
    screen.limits_loading = loading;
    screen.labels = installs
        .iter()
        .map(|i| (i.id.clone(), i.label.clone()))
        .collect();
    screen.home = engine.home.clone();
    screen.procs = proc_stats(
        &screen
            .sessions
            .iter()
            .map(|x| x.row.clone())
            .collect::<Vec<_>>(),
        &procs,
    );
    let (tx, rx) = channel();
    let (focus_tx, focus_rx) = channel::<String>();
    let (kill_tx, kill_rx) = channel::<(String, String)>();
    let (heap_tx, heap_rx) = channel::<(String, Result<Heap, String>)>();
    let mut terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let hook = std::panic::take_hook();
    let main_thread = std::thread::current().id();
    std::panic::set_hook(Box::new(move |info| {
        // A send or focus thread: its guard reports the failure on the
        // status line. Restoring the terminal here (ratatui's hook) would
        // drop raw mode and bracketed paste under a screen that keeps running,
        // and a paste could then arrive as `c` / `s` keys.
        if std::thread::current().id() != main_thread {
            return;
        }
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
                                spawn_reporting(
                                    focus_tx.clone(),
                                    "could not switch to the session".into(),
                                    move || focus_message(&SystemTerminals, &row, &home),
                                );
                            }
                            TopAction::Send { row, text } => {
                                start(&mut screen, &installs, row, text, &tx, &engine.home)
                            }
                            TopAction::Compact(row) => start(
                                &mut screen,
                                &installs,
                                row,
                                "/compact".into(),
                                &tx,
                                &engine.home,
                            ),
                            TopAction::Kill(i) => {
                                let key = key_of(&screen.sessions[i].row);
                                let pid = screen.sessions[i].row.pid;
                                let start =
                                    pid.and_then(|p| screen.procs.get(&p)).map(|p| p.start_time);
                                match (pid, start) {
                                    (Some(pid), Some(start)) => {
                                        // SIGTERM, then up to 5 s before SIGKILL: off the UI thread.
                                        let k = key.clone();
                                        spawn_reporting(
                                            kill_tx.clone(),
                                            (key, format!("could not end pid {pid}")),
                                            move || (k, end_session(pid, start)),
                                        );
                                    }
                                    _ => screen
                                        .end_done(&key, "no process known for this session".into()),
                                }
                            }
                            TopAction::Heap(i) | TopAction::HeapRefresh(i) => spawn_heap(
                                &screen.sessions[i].row,
                                &installs,
                                engine.store.root(),
                                &heap_tx,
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
                apply(&mut screen, ev);
            }
            if let Ok(msg) = focus_rx.try_recv() {
                screen.focus_done(msg);
            }
            while let Ok((key, msg)) = kill_rx.try_recv() {
                screen.end_done(&key, msg);
            }
            while let Ok((key, r)) = heap_rx.try_recv() {
                if let Some(v) = screen.heap.as_mut().filter(|v| v.key == key) {
                    v.loaded(r);
                }
            }
            changed |= watcher.as_ref().is_some_and(FsWatcher::changed);
            // A finished limits scan is shown on the next frame.
            let scanned = worker.receive();
            let age = last.elapsed();
            if scanned
                || age >= StdDuration::from_secs(2)
                || (changed && age >= StdDuration::from_millis(500))
            {
                if sampled.elapsed() >= SAMPLE_EVERY {
                    procs = sampler.sample();
                    sampled = Instant::now();
                }
                let (rows, limits, loading, now) = frame(&mut top, &mut worker, &procs);
                screen.procs = proc_stats(&rows, &procs);
                screen.update(rows, now);
                screen.disk_total = top.disk_total();
                screen.limits = limits;
                screen.limits_loading = loading;
                last = Instant::now();
                changed = false;
            }
        }
    })();
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    if !screen.sending.is_empty() {
        let name = screen.sending_names();
        eprintln!(
            "agent-gc: left while sending to {name} — its draft may end with \".\" or still be in Claude Code's stash (ctrl+s on an empty prompt restores it)"
        );
    }
    result
}

/// Config folder of the install a row belongs to.
fn config_dir_for(installs: &[Installation], row: &SessionRow) -> Option<PathBuf> {
    installs
        .iter()
        .find(|i| i.id == row.install_id)
        .map(|i| i.config_dir.clone())
}

fn start(
    screen: &mut TopScreen,
    installs: &[Installation],
    row: usize,
    text: String,
    tx: &Sender<SendEvent>,
    home: &Path,
) {
    let row = screen.sessions[row].row.clone();
    match config_dir_for(installs, &row) {
        Some(dir) => spawn_send(tx.clone(), row, dir, home.to_path_buf(), text),
        None => screen.send_done(
            &key_of(&row),
            "Claude Code install of this session not found; not sent".into(),
        ),
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use agent_gc_core::chrono::{DateTime, Utc};
    use agent_gc_core::chrono::{Duration, TimeZone};
    use agent_gc_core::top::snapshot::SessionRow;
    use agent_gc_core::top::snapshot::{AgentRow, Load, TranscriptStatsView};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::path::PathBuf;

    pub(crate) fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
    }

    pub(crate) fn stats(ctx: u32) -> TranscriptStatsView {
        TranscriptStatsView {
            ctx_tokens: Some(ctx),
            model: Some("claude-opus-5-5".into()),
            last_activity: Some(t0() - Duration::minutes(3)),
            compactions: Some(1),
            dangling_tool_use: false,
            pending_tool: None,
        }
    }

    pub(crate) fn agent(id: &str, desc: &str, finished: bool) -> AgentRow {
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

    pub(crate) fn session(
        name: &str,
        pid: u32,
        ctx: u32,
        status: &str,
        agents: Vec<AgentRow>,
    ) -> SessionRow {
        SessionRow {
            install_id: "claude:~/.claude".into(),
            agent: AgentKind::Claude,
            pid: Some(pid),
            shared_pid: false,
            tty: Some(format!("ttys0{pid}")),
            session_id: Some(format!("sid-{pid}")),
            name: name.into(),
            cwd: PathBuf::from("/home/u/blog"),
            status: Some(status.into()),
            service: false,
            approximate: false,
            transcript_known: true,
            disk: None,
            stats: stats(ctx),
            load: Load::Alert,
            growth_10m: Some(40_000),
            agents,
            share_5h: None,
            transcript: None,
            stall: None,
        }
    }

    pub(crate) fn two() -> Vec<SessionRow> {
        vec![
            session(
                "blog-18",
                11,
                712_000,
                "idle",
                vec![agent("ac9ed17e", "Fix bug", false)],
            ),
            session("notes-46", 12, 180_000, "busy", vec![]),
        ]
    }

    pub(crate) fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    pub(crate) fn text_at(s: &TopScreen, width: u16) -> String {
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

    pub(crate) fn text(s: &TopScreen) -> String {
        text_at(s, 160)
    }

    pub(crate) fn many() -> Vec<SessionRow> {
        vec![session(
            "blog-18",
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::fixtures::*;
    use agent_gc_core::top::send::{Refusal, Stage};
    use agent_gc_core::top::terminal::{Key, TermError, Where};
    use ratatui::crossterm::event::KeyCode;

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

    /// Blocks until the worker's scan finishes (test helper).
    fn wait_result(w: &mut LimitsWorker) {
        let deadline = Instant::now() + StdDuration::from_secs(5);
        while !w.receive() {
            assert!(Instant::now() < deadline, "no scan result");
            std::thread::sleep(StdDuration::from_millis(5));
        }
    }

    #[test]
    fn closed_scan_throttled_to_30s() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let mut w = LimitsWorker::spawn(move |_| {
            c.fetch_add(1, Ordering::SeqCst);
            ClosedWeights::default()
        });
        let t = Instant::now();
        w.poll(HashSet::new, t);
        wait_result(&mut w);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(w.latest.is_some());
        // Refreshes within 30 s reuse the last result.
        w.poll(HashSet::new, t + StdDuration::from_secs(2));
        w.poll(HashSet::new, t + StdDuration::from_secs(29));
        assert!(!w.in_flight);
        std::thread::sleep(StdDuration::from_millis(50));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        w.poll(HashSet::new, t + StdDuration::from_secs(31));
        wait_result(&mut w);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn first_frame_draws_before_limits_ready() {
        use agent_gc_core::top::snapshot::AccountScan;
        let (go_tx, go_rx) = channel::<()>();
        let mut w = LimitsWorker::spawn(move |_| {
            // A slow scan: waits until the test lets it finish.
            let _ = go_rx.recv();
            ClosedWeights {
                accounts: vec![AccountScan {
                    installs: vec!["claude:~/.claude".into()],
                    snapshot: None,
                    closed: vec![(PathBuf::from("/x/closed.jsonl"), 100.0)],
                }],
            }
        });
        let groups = vec![vec!["claude:~/.claude".to_string()]];
        let top = Top::new();
        let mut rows = two();
        w.poll(HashSet::new, Instant::now());
        assert!(w.in_flight);
        let (limits, loading) = frame_limits(&top, &mut rows, &w, &groups, t0());
        assert!(loading);
        assert!(rows.iter().all(|r| r.share_5h.is_none()));
        let mut s = TopScreen::new(rows, t0());
        s.limits = limits;
        s.limits_loading = loading;
        let t = text(&s);
        assert!(t.contains("~/.claude  limits: loading"), "{t}");
        assert!(!t.contains("%u"), "{t}");
        // The result arrives: the next frame has the header and the split.
        go_tx.send(()).unwrap();
        wait_result(&mut w);
        let mut rows = two();
        let (limits, loading) = frame_limits(&top, &mut rows, &w, &groups, t0());
        assert!(!loading);
        assert_eq!(limits[0].installs, groups[0]);
        assert!(!limits[0].fresh);
        assert_eq!(
            limits[0].other,
            Some(agent_gc_core::top::limits::Share::Relative(100.0))
        );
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
            "session is in ttys011, folder ~/blog"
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
        let ok = FakeTerm(Where::Tmux { pane: "%1".into() }, None);
        assert_eq!(focus_message(&ok, row, &home), "");
    }

    #[test]
    fn outcome_messages() {
        assert_eq!(
            outcome_message("blog-18", &Ok(SendOutcome::Sent)),
            "sent to blog-18"
        );
        assert_eq!(
            outcome_message("blog-18", &Ok(SendOutcome::DraftKeptSentinel)),
            "sent to blog-18; a \".\" was left in its draft"
        );
        assert_eq!(
            outcome_message(
                "blog-18",
                &Err(SendError::Refused(Refusal::Busy("waiting".into())))
            ),
            "session is waiting"
        );
        let e = SendError::Term {
            err: TermError::NotFound,
            stage: Stage::BeforeSubmit,
        };
        assert!(outcome_message("x", &Err(e))
            .starts_with("terminal error (before submit; the draft may be in Claude Code's stash"));
    }

    #[test]
    fn panicking_send_thread_still_clears_its_in_flight_state() {
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(0));
        let k = key_of(&two()[0]);
        let (tx, rx) = channel();
        let h = spawn_reporting(tx, SendEvent::Done(k, "send failed".into()), || {
            panic!("boom in send")
        });
        assert!(h.join().is_err(), "the closure panicked");
        while let Ok(ev) = rx.try_recv() {
            apply(&mut s, ev);
        }
        assert!(s.sending.is_empty());
        assert_eq!(s.last_result(), "send failed");
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), TopAction::Quit);
    }

    #[test]
    fn reporting_thread_sends_its_result_once() {
        let (tx, rx) = channel();
        spawn_reporting(tx, "fallback".to_string(), || "done".to_string())
            .join()
            .unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["done"]);
    }

    #[test]
    fn unknown_install_is_refused_not_read_from_cwd() {
        let row = two().remove(0);
        assert_eq!(config_dir_for(&[], &row), None);
        let inst = Installation {
            agent: AgentKind::Claude,
            id: row.install_id.clone(),
            config_dir: PathBuf::from("/cfg"),
            label: "~/.claude".into(),
        };
        assert_eq!(config_dir_for(&[inst], &row), Some(PathBuf::from("/cfg")));
        let mut s = TopScreen::new(two(), t0());
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), TopAction::Compact(0));
        let (tx, rx) = channel();
        start(&mut s, &[], 0, "/compact".into(), &tx, Path::new("/home/u"));
        assert!(rx.try_recv().is_err(), "no send thread");
        assert!(s.sending.is_empty());
        assert!(
            s.last_result()
                .contains("install of this session not found"),
            "{}",
            s.last_result()
        );
    }
}
