//! Sending text into a Claude Code session without losing the user's draft:
//! stash the draft (ctrl+s) behind a sentinel, type the message, submit, and
//! remove the sentinel once Claude Code has put the draft back.

use std::time::Duration;

use super::cc_settings::StashKey;
use super::snapshot::SessionRow;
use super::terminal::{Key, TermError, TerminalBackend, Where};

/// First characters a message may start with besides letters and digits.
/// Anything else (`!`, `#`, `?`, `@`, `&`, `*`, `-`, …) may switch Claude
/// Code's input mode or open a menu that Enter would act on.
pub const ALLOWED_FIRST: &str = "\"'([{<«";

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum Refusal {
    #[error("session is {0}")]
    Busy(String),
    #[error("session is waiting on a tool call")]
    PendingTool,
    #[error("transcript not found; cannot tell if a tool call is pending")]
    NoTranscript,
    #[error("status unknown (approximate row)")]
    NoStatus,
    #[error("vim mode is on")]
    VimMode,
    #[error("prompt stash key is not ctrl+s")]
    NoStash,
    #[error("cannot reach this terminal")]
    Unreachable,
    #[error("session is not in the foreground of its terminal (suspended or in background)")]
    NotForeground,
    #[error("empty message")]
    Empty,
    #[error("slash commands other than /compact are not sent")]
    SlashCommand,
    #[error("instructions after /compact are limited to {0} characters")]
    TooLong(usize),
    #[error(
        "messages must start with a letter, a digit or one of \" ' ( [ {{ < «: {0:?} could switch Claude Code's input mode or open a menu"
    )]
    BadStart(char),
    #[error(
        "the message ends with an @-mention: Claude Code would open file completion and Enter would pick a file instead of sending"
    )]
    FileMention,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stage {
    BeforeSubmit,
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stage::BeforeSubmit => write!(
                f,
                "before submit; the draft may be in Claude Code's stash, recoverable with ctrl+s on an empty prompt"
            ),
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
    /// The draft was not seen coming back in time (or the session left the
    /// foreground); Backspace was not sent, so the draft keeps the sentinel.
    DraftKeptSentinel,
}

pub const SENTINEL: &str = ".";
pub const COMPACT: &str = "/compact";

/// Longest instructions after `/compact`, in characters.
pub const MAX_INSTRUCTIONS: usize = 500;

/// `/compact` alone or followed by a space and instructions, never another
/// command that only starts the same way (`/compactify`).
pub fn is_compact(text: &str) -> bool {
    text.strip_prefix(COMPACT)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

pub struct Waits {
    /// Pause before Backspace after a normal message: Claude Code restores
    /// the draft right after Enter (checked live).
    pub restore: Duration,
    /// `/compact` restores the draft only when it finishes: poll the status.
    pub poll: Duration,
    /// `/compact` that never leaves idle within this is treated as instant.
    pub instant: Duration,
    /// Longest wait for `/compact` to finish before giving up on Backspace.
    pub cap: Duration,
}

impl Default for Waits {
    fn default() -> Self {
        Waits {
            restore: Duration::from_secs(1),
            poll: Duration::from_millis(250),
            instant: Duration::from_secs(3),
            cap: Duration::from_secs(600),
        }
    }
}

/// Live probes of the target session, injectable for tests.
pub struct Live<'a> {
    /// Current `status` from the session file (`None`: no longer listed).
    pub status: &'a mut dyn FnMut() -> Option<String>,
    /// `ps -o stat=` of a pid (`None`: unreadable).
    pub stat: &'a mut dyn FnMut(u32) -> Option<String>,
    pub sleep: &'a mut dyn FnMut(Duration),
}

/// `ps` stat of a process that may be typed into: in its terminal's
/// foreground process group (`+`) and not stopped (`T`, e.g. after ctrl+z).
/// Otherwise keystrokes would reach the shell (ctrl+s freezes it, `.` sources
/// a file).
pub fn foreground_ok(stat: &str) -> bool {
    let s = stat.trim();
    s.contains('+') && !s.starts_with('T')
}

/// Newlines and other control characters become spaces; the result is trimmed.
fn clean(text: &str) -> String {
    let s: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    s.trim().to_string()
}

/// The cleaned text if it may be typed into a prompt as a plain message.
pub fn check_text(text: &str) -> Result<String, Refusal> {
    let text = clean(text);
    let Some(first) = text.chars().next() else {
        return Err(Refusal::Empty);
    };
    if text == COMPACT {
        return Ok(text);
    }
    if is_compact(&text) {
        // Instructions are free text for the summary: the first character
        // cannot switch the input mode here, the last word still can.
        if text[COMPACT.len()..].trim().chars().count() > MAX_INSTRUCTIONS {
            return Err(Refusal::TooLong(MAX_INSTRUCTIONS));
        }
    } else if first == '/' {
        return Err(Refusal::SlashCommand);
    } else if !(first.is_alphanumeric() || ALLOWED_FIRST.contains(first)) {
        return Err(Refusal::BadStart(first));
    }
    if text
        .split_whitespace()
        .last()
        .is_some_and(|w| w.starts_with('@'))
    {
        return Err(Refusal::FileMention);
    }
    Ok(text)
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

/// Checks that need no terminal lookup; `stat` is the session process's
/// `ps` stat.
pub fn check(
    row: &SessionRow,
    vim: bool,
    stash: &StashKey,
    stat: Option<&str>,
) -> Result<(), Refusal> {
    match row.status.as_deref() {
        None => return Err(Refusal::NoStatus),
        Some("idle") => {}
        Some(s) => return Err(Refusal::Busy(s.to_string())),
    }
    if !row.transcript_known {
        return Err(Refusal::NoTranscript);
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
    if !stat.is_some_and(foreground_ok) {
        return Err(Refusal::NotForeground);
    }
    Ok(())
}

fn is_idle(s: Option<&str>) -> bool {
    s == Some("idle")
}

/// Waits for `/compact` to finish: status leaves idle and comes back (or
/// never leaves it within `instant`). False when `cap` ran out.
fn wait_compact(live: &mut Live, waits: &Waits) -> bool {
    let mut elapsed = Duration::ZERO;
    let mut left_idle = false;
    loop {
        (live.sleep)(waits.poll);
        elapsed += waits.poll;
        let idle = is_idle((live.status)().as_deref());
        if !left_idle {
            if !idle {
                left_idle = true;
            } else if elapsed >= waits.instant {
                return true; // instant command: never left idle
            }
        } else if idle {
            return true;
        }
        if elapsed >= waits.cap {
            return false;
        }
    }
}

pub fn send(
    term: &dyn TerminalBackend,
    row: &SessionRow,
    live: &mut Live,
    text: &str,
    vim: bool,
    stash: &StashKey,
    waits: &Waits,
) -> Result<SendOutcome, SendError> {
    let text = check_text(text)?;
    let (Some(tty), Some(pid)) = (row.tty.as_deref(), row.pid) else {
        return Err(Refusal::Unreachable.into());
    };
    // Everything that needs no osascript/tmux first.
    check(row, vim, stash, (live.stat)(pid).as_deref())?;
    let w = term.locate(tty);
    if matches!(w, Where::Elsewhere { .. }) {
        return Err(Refusal::Unreachable.into());
    }
    // Locating can take a while: look again right before typing.
    let status = (live.status)();
    if !is_idle(status.as_deref()) {
        let s = status.unwrap_or_else(|| "no longer listed".into());
        return Err(Refusal::Busy(s).into());
    }
    if !(live.stat)(pid).is_some_and(|s| foreground_ok(&s)) {
        return Err(Refusal::NotForeground.into());
    }
    let (first, second) = sequence(&text);
    term.send(&w, &first).map_err(|err| SendError::Term {
        err,
        stage: Stage::BeforeSubmit,
    })?;

    if is_compact(&text) {
        if !wait_compact(live, waits) {
            return Ok(SendOutcome::DraftKeptSentinel);
        }
    } else {
        (live.sleep)(waits.restore);
    }
    // Suspended or backgrounded meanwhile: Backspace would go to the shell.
    if !(live.stat)(pid).is_some_and(|s| foreground_ok(&s)) {
        return Ok(SendOutcome::DraftKeptSentinel);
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
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Fake {
        sent: RefCell<Vec<Vec<Key>>>,
        /// 1-based index of the `send` call that fails (0 = never).
        fail_on: Cell<usize>,
        calls: Cell<usize>,
        located: Cell<usize>,
    }
    impl TerminalBackend for Fake {
        fn locate(&self, tty: &str) -> Where {
            self.located.set(self.located.get() + 1);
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
            agent: crate::model::AgentKind::Claude,
            shared_pid: false,
            pid: Some(1),
            tty: Some("ttys001".into()),
            session_id: Some("s".into()),
            name: "n".into(),
            cwd: "/".into(),
            status: status.map(String::from),
            service: false,
            approximate: status.is_none(),
            transcript_known: true,
            disk: None,
            stats: TranscriptStatsView::default(),
            load: Load::Normal,
            growth_10m: None,
            agents: vec![],
            share_5h: None,
            transcript: None,
            stall: None,
        }
    }

    /// Scripted values ("none" yields None); repeats the last one when exhausted.
    fn script(v: &[&str]) -> impl FnMut() -> Option<String> {
        let v: Vec<String> = v.iter().map(|s| s.to_string()).collect();
        let mut i = 0;
        move || {
            let s = v[i.min(v.len() - 1)].clone();
            i += 1;
            (s != "none").then_some(s)
        }
    }

    /// Runs `send` with scripted statuses and `ps` stats; returns the result
    /// and the total time slept.
    fn run_with(
        fake: &Fake,
        r: &SessionRow,
        statuses: &[&str],
        stats: &[&str],
        text: &str,
    ) -> (Result<SendOutcome, SendError>, Duration) {
        let mut status = script(statuses);
        let mut st = script(stats);
        let mut stat = |_pid: u32| st();
        let mut slept = Duration::ZERO;
        let mut sleep = |d: Duration| slept += d;
        let mut live = Live {
            status: &mut status,
            stat: &mut stat,
            sleep: &mut sleep,
        };
        let res = send(
            fake,
            r,
            &mut live,
            text,
            false,
            &StashKey::CtrlS,
            &Waits::default(),
        );
        (res, slept)
    }

    fn run(
        fake: &Fake,
        r: &SessionRow,
        statuses: &[&str],
        text: &str,
    ) -> Result<SendOutcome, SendError> {
        run_with(fake, r, statuses, &["S+"], text).0
    }

    fn refused(res: Result<SendOutcome, SendError>) -> Refusal {
        match res {
            Err(SendError::Refused(r)) => r,
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    fn chk(r: &SessionRow, vim: bool, stash: &StashKey) -> Result<(), Refusal> {
        check(r, vim, stash, Some("S+"))
    }

    #[test]
    fn busy_refuses_without_sending_and_names_the_status() {
        let f = Fake::default();
        let r = refused(run(&f, &row(Some("busy")), &["idle"], "x"));
        assert_eq!(r, Refusal::Busy("busy".into()));
        assert_eq!(r.to_string(), "session is busy");
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn waiting_status_refused() {
        let f = Fake::default();
        let r = refused(run(&f, &row(Some("waiting")), &["idle"], "x"));
        assert_eq!(r.to_string(), "session is waiting");
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn busy_row_never_locates_its_terminal() {
        let f = Fake::default();
        refused(run(&f, &row(Some("busy")), &["idle"], "x"));
        let mut r = row(Some("idle"));
        r.stats.dangling_tool_use = true;
        refused(run(&f, &r, &["idle"], "x"));
        refused(run_with(&f, &row(Some("idle")), &["idle"], &["T"], "x").0);
        assert_eq!(f.located.get(), 0);
    }

    #[test]
    fn pending_tool_refuses() {
        let mut r = row(Some("idle"));
        r.stats.dangling_tool_use = true;
        assert_eq!(chk(&r, false, &StashKey::CtrlS), Err(Refusal::PendingTool));
    }

    #[test]
    fn missing_transcript_fails_closed() {
        let mut r = row(Some("idle"));
        r.transcript_known = false;
        let e = chk(&r, false, &StashKey::CtrlS).unwrap_err();
        assert_eq!(e, Refusal::NoTranscript);
        assert_eq!(
            e.to_string(),
            "transcript not found; cannot tell if a tool call is pending"
        );
        let f = Fake::default();
        refused(run(&f, &r, &["idle"], "x"));
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn approximate_row_refuses() {
        assert_eq!(
            chk(&row(None), false, &StashKey::CtrlS),
            Err(Refusal::NoStatus)
        );
    }

    #[test]
    fn vim_refuses() {
        assert_eq!(
            chk(&row(Some("idle")), true, &StashKey::CtrlS),
            Err(Refusal::VimMode)
        );
    }

    #[test]
    fn rebound_stash_refuses() {
        let r = row(Some("idle"));
        assert_eq!(
            chk(&r, false, &StashKey::Other("ctrl+x".into())),
            Err(Refusal::NoStash)
        );
        assert_eq!(chk(&r, false, &StashKey::Unbound), Err(Refusal::NoStash));
    }

    #[test]
    fn foreground_stat_parsing() {
        for ok in ["S+", "R+", "Ss+", "S+s", " S+ "] {
            assert!(foreground_ok(ok), "{ok}");
        }
        for bad in ["T", "T+", "S", "Ss", "R", "", "TN+"] {
            assert!(!foreground_ok(bad), "{bad}");
        }
    }

    #[test]
    fn suspended_or_background_session_refused() {
        let r = row(Some("idle"));
        for stat in [Some("T"), Some("T+"), Some("S"), None] {
            assert_eq!(
                check(&r, false, &StashKey::CtrlS, stat),
                Err(Refusal::NotForeground),
                "{stat:?}"
            );
        }
        let f = Fake::default();
        let e = refused(run_with(&f, &r, &["idle"], &["T"], "hi").0);
        assert_eq!(
            e.to_string(),
            "session is not in the foreground of its terminal (suspended or in background)"
        );
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn suspended_right_before_typing_refused() {
        let f = Fake::default();
        let res = run_with(&f, &row(Some("idle")), &["idle"], &["S+", "T"], "hi").0;
        assert_eq!(refused(res), Refusal::NotForeground);
        assert_eq!(f.located.get(), 1);
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn suspended_before_backspace_keeps_sentinel() {
        let f = Fake::default();
        let res = run_with(&f, &row(Some("idle")), &["idle"], &["S+", "S+", "T"], "hi").0;
        assert_eq!(res.unwrap(), SendOutcome::DraftKeptSentinel);
        assert_eq!(f.sent.borrow().len(), 1);
    }

    #[test]
    fn elsewhere_refuses_unreachable() {
        struct Nowhere;
        impl TerminalBackend for Nowhere {
            fn locate(&self, tty: &str) -> Where {
                Where::Elsewhere { tty: tty.into() }
            }
            fn focus(&self, _: &Where) -> Result<(), TermError> {
                Ok(())
            }
            fn send(&self, _: &Where, _: &[Key]) -> Result<(), TermError> {
                unreachable!()
            }
        }
        let mut status = script(&["idle"]);
        let mut stat = |_| Some("S+".to_string());
        let mut sleep = |_| {};
        let mut live = Live {
            status: &mut status,
            stat: &mut stat,
            sleep: &mut sleep,
        };
        let r = send(
            &Nowhere,
            &row(Some("idle")),
            &mut live,
            "hi",
            false,
            &StashKey::CtrlS,
            &Waits::default(),
        );
        assert_eq!(refused(r), Refusal::Unreachable);
    }

    #[test]
    fn status_flip_just_before_send_refuses() {
        let f = Fake::default();
        assert_eq!(
            refused(run(&f, &row(Some("idle")), &["busy"], "x")),
            Refusal::Busy("busy".into())
        );
        let e = refused(run(&f, &row(Some("idle")), &["none"], "x"));
        assert_eq!(e.to_string(), "session is no longer listed");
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
    fn plain_message_gets_backspace_after_one_second_without_waiting_for_idle() {
        let f = Fake::default();
        // the session goes busy after Enter and stays busy
        let (res, slept) = run_with(&f, &row(Some("idle")), &["idle", "busy"], &["S+"], "hi");
        assert_eq!(res.unwrap(), SendOutcome::Sent);
        assert_eq!(slept, Duration::from_secs(1));
        assert_eq!(f.sent.borrow()[1], vec![Key::Backspace]);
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
        // Not `/compact` with instructions: another command that starts the same.
        for other in ["/compactify", "/compact-now x", "/compact\u{a0}x"] {
            assert_eq!(
                refused(run(&f, &row(Some("idle")), &["idle"], other)),
                Refusal::SlashCommand,
                "{other:?}"
            );
        }
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn compact_with_instructions_allowed_and_waited_for() {
        let f = Fake::default();
        // Not idle again within the wait: a plain message would have returned
        // `Sent` after one sleep; a compaction keeps the sentinel instead.
        let out = run(
            &f,
            &row(Some("idle")),
            &["idle", "idle", "busy"],
            " /compact  keep the plan,\ndrop test output ",
        )
        .unwrap();
        assert_eq!(
            f.sent.borrow()[0][2],
            Key::Text("/compact  keep the plan, drop test output".into())
        );
        assert_eq!(out, SendOutcome::DraftKeptSentinel);
    }

    #[test]
    fn compact_instructions_have_the_limits_of_a_message() {
        let f = Fake::default();
        assert_eq!(
            refused(run(&f, &row(Some("idle")), &["idle"], "/compact keep @")),
            Refusal::FileMention
        );
        assert_eq!(
            refused(run(
                &f,
                &row(Some("idle")),
                &["idle"],
                "/compact keep @src/"
            )),
            Refusal::FileMention
        );
        let long = format!("/compact {}", "x".repeat(MAX_INSTRUCTIONS + 1));
        assert_eq!(
            refused(run(&f, &row(Some("idle")), &["idle"], &long)),
            Refusal::TooLong(MAX_INSTRUCTIONS)
        );
        let fits = format!("/compact {}", "x".repeat(MAX_INSTRUCTIONS));
        assert_eq!(check_text(&fits), Ok(fits.clone()));
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn is_compact_knows_the_command_from_its_lookalikes() {
        assert!(is_compact("/compact"));
        assert!(is_compact("/compact keep the plan"));
        assert!(!is_compact("/compactify"));
        assert!(!is_compact("compact this"));
    }

    #[test]
    fn compact_allowed() {
        let f = Fake::default();
        run(&f, &row(Some("idle")), &["idle"], "/compact").unwrap();
        assert_eq!(f.sent.borrow()[0][2], Key::Text("/compact".into()));
    }

    #[test]
    fn first_character_allowlist() {
        for ok in [
            "hello",
            "Привет, как дела",
            "42 is the answer",
            "\"quoted\"",
            "'single'",
            "(aside)",
            "[x] done",
            "{json}",
            "<tag>",
            "«ёлки»",
            "see @src/main.rs please",
            "/compact",
        ] {
            assert!(check_text(ok).is_ok(), "{ok}");
        }
        for (bad, c) in [
            ("?help", '?'),
            ("!rm -rf x", '!'),
            ("#note", '#'),
            ("@file", '@'),
            ("&bg", '&'),
            ("*", '*'),
            ("- bullet", '-'),
            ("…", '…'),
        ] {
            assert_eq!(check_text(bad), Err(Refusal::BadStart(c)), "{bad}");
        }
        let e = check_text("?help").unwrap_err().to_string();
        assert!(e.contains("must start with a letter"), "{e}");
    }

    #[test]
    fn trailing_at_mention_refused() {
        let e = check_text("see @src/main.rs").unwrap_err();
        assert_eq!(e, Refusal::FileMention);
        assert!(e.to_string().contains("file completion"), "{e}");
        assert_eq!(check_text("ask @"), Err(Refusal::FileMention));
        let f = Fake::default();
        refused(run(
            &f,
            &row(Some("idle")),
            &["idle"],
            "look at @README.md\n",
        ));
        assert!(f.sent.borrow().is_empty());
    }

    #[test]
    fn compact_waits_for_status_to_return_to_idle() {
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
    fn instant_compact_gets_backspace_after_instant_window() {
        let f = Fake::default();
        let (res, slept) = run_with(&f, &row(Some("idle")), &["idle"], &["S+"], "/compact");
        assert_eq!(res.unwrap(), SendOutcome::Sent);
        assert!(slept >= Waits::default().instant);
        assert_eq!(f.sent.borrow()[1], vec![Key::Backspace]);
    }

    #[test]
    fn compact_cap_reached_keeps_sentinel() {
        let f = Fake::default();
        let (res, slept) = run_with(
            &f,
            &row(Some("idle")),
            &["idle", "busy"],
            &["S+"],
            "/compact",
        );
        assert_eq!(res.unwrap(), SendOutcome::DraftKeptSentinel);
        assert_eq!(slept, Waits::default().cap);
        assert_eq!(f.sent.borrow().len(), 1);
    }

    #[test]
    fn waiting_during_compact_never_gets_backspace() {
        let f = Fake::default();
        let out = run(
            &f,
            &row(Some("idle")),
            &["idle", "busy", "waiting"],
            "/compact",
        )
        .unwrap();
        assert_eq!(out, SendOutcome::DraftKeptSentinel);
        assert_eq!(f.sent.borrow().len(), 1);
    }

    #[test]
    fn none_status_during_compact_counts_as_not_idle() {
        let f = Fake::default();
        let out = run(
            &f,
            &row(Some("idle")),
            &["idle", "busy", "none"],
            "/compact",
        )
        .unwrap();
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
}
