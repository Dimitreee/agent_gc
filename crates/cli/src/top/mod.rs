//! `agent-gc top`: live tree of Claude Code sessions and their subagents, with
//! keys to jump to a session's terminal and to type into it.

mod render;
mod screen;
mod tail;

pub use render::draw;
use render::tilde;
pub use screen::{TopAction, TopScreen};
use tail::read_tail;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::time::{Duration as StdDuration, Instant};

use agent_gc_core::chrono::Utc;
use agent_gc_core::engine::Engine;
use agent_gc_core::procs::{ProcessTable, SystemProcesses};
use agent_gc_core::top::cc_settings::{stash_key, vim_mode};
use agent_gc_core::top::send::{send, SendError, SendOutcome, Waits};
use agent_gc_core::top::sessions::read_sessions;
use agent_gc_core::top::snapshot::{SessionRow, Thresholds, Top};
use agent_gc_core::top::terminal::{Key, SystemTerminals, TermError, TerminalBackend, Where};
use agent_gc_core::{AgentKind, Installation};

const AUTOMATION_OFF: &str =
    "iTerm2 automation is off: System Settings → Privacy & Security → Automation";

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

    pub(crate) fn two() -> Vec<SessionRow> {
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
        text_at(s, 110)
    }

    pub(crate) fn many() -> Vec<SessionRow> {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::fixtures::*;
    use agent_gc_core::top::send::{Refusal, Stage};
    use agent_gc_core::top::terminal::{Key, TermError, Where};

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
}
