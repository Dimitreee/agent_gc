//! Sending text into a Claude Code session without losing the user's draft:
//! stash the draft (ctrl+s) behind a sentinel, type the message, submit, and
//! restore the draft once the session is idle again.

use std::time::Duration;

use super::cc_settings::StashKey;
use super::snapshot::SessionRow;
use super::terminal::{Key, TermError, TerminalBackend, Where};

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum Refusal {
    #[error("session is busy")]
    Busy,
    #[error("session is waiting on a tool call")]
    PendingTool,
    #[error("status unknown (approximate row)")]
    NoStatus,
    #[error("vim mode is on")]
    VimMode,
    #[error("prompt stash key is not ctrl+s")]
    NoStash,
    #[error("cannot reach this terminal")]
    Unreachable,
    #[error("empty message")]
    Empty,
    #[error("slash commands other than /compact are not sent")]
    SlashCommand,
    #[error("messages starting with ! or # change Claude Code's input mode and are not sent")]
    PromptPrefix(char),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stage {
    BeforeSubmit,
    AfterSubmit,
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stage::BeforeSubmit => write!(
                f,
                "before submit; the draft may be in Claude Code's stash, recoverable with ctrl+s on an empty prompt"
            ),
            Stage::AfterSubmit => write!(f, "after submit"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[error("terminal error ({stage}): {err}")]
    Term { err: TermError, stage: Stage },
}

#[derive(Debug, PartialEq)]
pub enum SendOutcome {
    Sent,
    /// The session did not return to idle in time; the draft stays stashed
    /// behind the sentinel and Backspace was not sent.
    DraftKeptSentinel,
}

pub const SENTINEL: &str = ".";

pub struct Waits {
    pub poll: Duration,
    pub instant: Duration,
    pub cap: Duration,
}

impl Default for Waits {
    fn default() -> Self {
        Waits {
            poll: Duration::from_millis(250),
            instant: Duration::from_secs(3),
            cap: Duration::from_secs(600),
        }
    }
}

/// Newlines and other control characters become spaces; the result is trimmed.
fn clean(text: &str) -> String {
    let s: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    s.trim().to_string()
}

/// `(first part, second part)`: stash the draft behind a sentinel, type and
/// submit the message; the second part (Backspace) removes the sentinel once
/// the draft has been restored.
pub fn sequence(text: &str) -> (Vec<Key>, Vec<Key>) {
    (
        vec![
            Key::Text(SENTINEL.into()),
            Key::CtrlS,
            Key::Text(clean(text)),
            Key::Enter,
        ],
        vec![Key::Backspace],
    )
}

pub fn check(row: &SessionRow, vim: bool, stash: &StashKey, w: &Where) -> Result<(), Refusal> {
    match row.status.as_deref() {
        None => return Err(Refusal::NoStatus),
        Some("idle") => {}
        Some(_) => return Err(Refusal::Busy),
    }
    if row.stats.dangling_tool_use {
        return Err(Refusal::PendingTool);
    }
    if vim {
        return Err(Refusal::VimMode);
    }
    if !matches!(stash, StashKey::CtrlS) {
        return Err(Refusal::NoStash);
    }
    if matches!(w, Where::Elsewhere { .. }) {
        return Err(Refusal::Unreachable);
    }
    Ok(())
}

fn is_idle(s: Option<String>) -> bool {
    s.as_deref() == Some("idle")
}

#[allow(clippy::too_many_arguments)]
pub fn send(
    term: &dyn TerminalBackend,
    row: &SessionRow,
    recheck: &mut dyn FnMut() -> Option<String>,
    text: &str,
    vim: bool,
    stash: &StashKey,
    waits: &Waits,
    sleep: &mut dyn FnMut(Duration),
) -> Result<SendOutcome, SendError> {
    let text = clean(text);
    if text.is_empty() {
        return Err(Refusal::Empty.into());
    }
    if text.starts_with('/') && text != "/compact" {
        return Err(Refusal::SlashCommand.into());
    }
    if let Some(c) = text.chars().next().filter(|c| matches!(c, '!' | '#')) {
        return Err(Refusal::PromptPrefix(c).into());
    }
    let tty = row.tty.as_deref().ok_or(Refusal::Unreachable)?;
    let w = term.locate(tty);
    check(row, vim, stash, &w)?;
    if !is_idle(recheck()) {
        return Err(Refusal::Busy.into());
    }
    let (first, second) = sequence(&text);
    term.send(&w, &first).map_err(|err| SendError::Term {
        err,
        stage: Stage::BeforeSubmit,
    })?;

    let mut elapsed = Duration::ZERO;
    let mut left_idle = false;
    loop {
        sleep(waits.poll);
        elapsed += waits.poll;
        let idle = is_idle(recheck());
        if !left_idle {
            if !idle {
                left_idle = true;
            } else if elapsed >= waits.instant {
                break; // instant command: never left idle
            }
        } else if idle {
            break;
        }
        if elapsed >= waits.cap {
            return Ok(SendOutcome::DraftKeptSentinel);
        }
    }
    // The message is already submitted; a failed Backspace only leaves the sentinel.
    Ok(match term.send(&w, &second) {
        Ok(()) => SendOutcome::Sent,
        Err(_) => SendOutcome::DraftKeptSentinel,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::snapshot::{Load, TranscriptStatsView};
    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        sent: RefCell<Vec<Vec<Key>>>,
        /// 1-based index of the `send` call that fails (0 = never).
        fail_on: std::cell::Cell<usize>,
        calls: std::cell::Cell<usize>,
    }
    impl TerminalBackend for Fake {
        fn locate(&self, tty: &str) -> Where {
            Where::Tmux { pane: tty.into() }
        }
        fn focus(&self, _: &Where) -> Result<(), TermError> {
            Ok(())
        }
        fn send(&self, _: &Where, keys: &[Key]) -> Result<(), TermError> {
            self.calls.set(self.calls.get() + 1);
            if self.calls.get() == self.fail_on.get() {
                return Err(TermError::Other("boom".into()));
            }
            self.sent.borrow_mut().push(keys.to_vec());
            Ok(())
        }
    }

    fn row(status: Option<&str>) -> SessionRow {
        SessionRow {
            install_id: "i".into(),
            pid: Some(1),
            tty: Some("ttys001".into()),
            session_id: Some("s".into()),
            name: "n".into(),
            cwd: "/".into(),
            status: status.map(String::from),
            service: false,
            approximate: status.is_none(),
            transcript_known: true,
            stats: TranscriptStatsView::default(),
            load: Load::Normal,
            growth_10m: None,
            agents: vec![],
        }
    }

    fn tmux() -> Where {
        Where::Tmux { pane: "p".into() }
    }

    /// Scripted statuses ("none" yields None); repeats the last one when exhausted.
    fn script(v: &[&str]) -> impl FnMut() -> Option<String> {
        let v: Vec<String> = v.iter().map(|s| s.to_string()).collect();
        let mut i = 0;
        move || {
            let s = v[i.min(v.len() - 1)].clone();
            i += 1;
            (s != "none").then_some(s)
        }
    }

    fn run(
        fake: &Fake,
        r: &SessionRow,
        statuses: &[&str],
        text: &str,
    ) -> Result<SendOutcome, SendError> {
        let mut rc = script(statuses);
        let mut sleep = |_d: Duration| {};
        send(
            fake,
            r,
            &mut rc,
            text,
            false,
            &StashKey::CtrlS,
            &Waits::default(),
            &mut sleep,
        )
    }

    fn refused(res: Result<SendOutcome, SendError>) -> Refusal {
        match res {
            Err(SendError::Refused(r)) => r,
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    #[test]
    fn busy_refuses_without_sending() {
        let f = Fake::default();
        assert_eq!(
            refused(run(&f, &row(Some("busy")), &["idle"], "x")),
            Refusal::Busy
        );
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn waiting_status_refused() {
        let f = Fake::default();
        assert_eq!(
            refused(run(&f, &row(Some("waiting")), &["idle"], "x")),
            Refusal::Busy
        );
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn pending_tool_refuses() {
        let mut r = row(Some("idle"));
        r.stats.dangling_tool_use = true;
        assert_eq!(
            check(&r, false, &StashKey::CtrlS, &tmux()),
            Err(Refusal::PendingTool)
        );
    }

    #[test]
    fn approximate_row_refuses() {
        assert_eq!(
            check(&row(None), false, &StashKey::CtrlS, &tmux()),
            Err(Refusal::NoStatus)
        );
    }

    #[test]
    fn vim_refuses() {
        assert_eq!(
            check(&row(Some("idle")), true, &StashKey::CtrlS, &tmux()),
            Err(Refusal::VimMode)
        );
    }

    #[test]
    fn rebound_stash_refuses() {
        let r = row(Some("idle"));
        assert_eq!(
            check(&r, false, &StashKey::Other("ctrl+x".into()), &tmux()),
            Err(Refusal::NoStash)
        );
        assert_eq!(
            check(&r, false, &StashKey::Unbound, &tmux()),
            Err(Refusal::NoStash)
        );
    }

    #[test]
    fn elsewhere_refuses_unreachable() {
        let w = Where::Elsewhere { tty: "t".into() };
        assert_eq!(
            check(&row(Some("idle")), false, &StashKey::CtrlS, &w),
            Err(Refusal::Unreachable)
        );
    }

    #[test]
    fn status_flip_just_before_send_refuses() {
        let f = Fake::default();
        assert_eq!(
            refused(run(&f, &row(Some("idle")), &["busy"], "x")),
            Refusal::Busy
        );
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn idle_sends_stash_sequence() {
        let f = Fake::default();
        let out = run(&f, &row(Some("idle")), &["idle"], "say ok").unwrap();
        assert_eq!(out, SendOutcome::Sent);
        assert_eq!(
            *f.sent.borrow(),
            vec![
                vec![
                    Key::Text(".".into()),
                    Key::CtrlS,
                    Key::Text("say ok".into()),
                    Key::Enter
                ],
                vec![Key::Backspace]
            ]
        );
    }

    #[test]
    fn newlines_become_spaces() {
        assert_eq!(sequence("a\nb").0[2], Key::Text("a b".into()));
        assert_eq!(sequence("a\r\nb").0[2], Key::Text("a  b".into()));
    }

    #[test]
    fn empty_refused() {
        let f = Fake::default();
        assert_eq!(
            refused(run(&f, &row(Some("idle")), &["idle"], " \n ")),
            Refusal::Empty
        );
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn slash_command_other_than_compact_refused() {
        let f = Fake::default();
        assert_eq!(
            refused(run(&f, &row(Some("idle")), &["idle"], " /status")),
            Refusal::SlashCommand
        );
        assert_eq!(
            refused(run(&f, &row(Some("idle")), &["idle"], "/compact now")),
            Refusal::SlashCommand
        );
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn compact_allowed() {
        let f = Fake::default();
        run(&f, &row(Some("idle")), &["idle"], "/compact").unwrap();
        assert_eq!(f.sent.borrow()[0][2], Key::Text("/compact".into()));
    }

    #[test]
    fn backspace_after_status_returns_to_idle() {
        let f = Fake::default();
        let out = run(
            &f,
            &row(Some("idle")),
            &["idle", "busy", "busy", "idle"],
            "/compact",
        )
        .unwrap();
        assert_eq!(out, SendOutcome::Sent);
        assert_eq!(f.sent.borrow().len(), 2);
        assert_eq!(f.sent.borrow()[1], vec![Key::Backspace]);
    }

    #[test]
    fn instant_command_gets_backspace_after_instant_window() {
        let f = Fake::default();
        let mut rc = script(&["idle"]);
        let mut slept = Duration::ZERO;
        let mut sleep = |d: Duration| slept += d;
        let out = send(
            &f,
            &row(Some("idle")),
            &mut rc,
            "hi",
            false,
            &StashKey::CtrlS,
            &Waits::default(),
            &mut sleep,
        )
        .unwrap();
        assert_eq!(out, SendOutcome::Sent);
        assert!(slept >= Waits::default().instant);
        assert_eq!(f.sent.borrow()[1], vec![Key::Backspace]);
    }

    #[test]
    fn cap_reached_keeps_sentinel() {
        let f = Fake::default();
        let out = run(&f, &row(Some("idle")), &["idle", "busy"], "/compact").unwrap();
        assert_eq!(out, SendOutcome::DraftKeptSentinel);
        assert_eq!(f.sent.borrow().len(), 1);
    }

    #[test]
    fn waiting_during_wait_never_gets_backspace() {
        let f = Fake::default();
        let out = run(&f, &row(Some("idle")), &["idle", "busy", "waiting"], "hi").unwrap();
        assert_eq!(out, SendOutcome::DraftKeptSentinel);
        assert_eq!(f.sent.borrow().len(), 1);
    }

    #[test]
    fn none_status_during_wait_counts_as_not_idle() {
        let f = Fake::default();
        let out = run(&f, &row(Some("idle")), &["idle", "busy", "none"], "hi").unwrap();
        assert_eq!(out, SendOutcome::DraftKeptSentinel);
        assert_eq!(f.sent.borrow().len(), 1);
    }

    #[test]
    fn failure_before_submit_reports_stage() {
        let f = Fake::default();
        f.fail_on.set(1);
        match run(&f, &row(Some("idle")), &["idle"], "hi") {
            Err(SendError::Term {
                stage: Stage::BeforeSubmit,
                ..
            }) => {}
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn backspace_failure_is_sent_with_sentinel() {
        let f = Fake::default();
        f.fail_on.set(2);
        let out = run(&f, &row(Some("idle")), &["idle"], "hi").unwrap();
        assert_eq!(out, SendOutcome::DraftKeptSentinel);
    }

    #[test]
    fn bang_prefix_refused() {
        let f = Fake::default();
        assert_eq!(
            refused(run(&f, &row(Some("idle")), &["idle"], " !rm -rf x")),
            Refusal::PromptPrefix('!')
        );
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn hash_prefix_refused() {
        let f = Fake::default();
        assert_eq!(
            refused(run(&f, &row(Some("idle")), &["idle"], "#note")),
            Refusal::PromptPrefix('#')
        );
        assert!(f.sent.borrow().is_empty());
    }
}
