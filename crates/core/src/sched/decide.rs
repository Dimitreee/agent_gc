//! What the `pre` hook tells the agent: nothing, a note, or a deny.

use std::path::{Path, PathBuf};

use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::journal::Record;
use super::lag::{self, Call};
use super::usage::Cursor;
use super::window::Window;
use super::{SchedSettings, Status, Verdict, DENY_INEFFECTIVE_MODES};

/// Per-agent state, `<sched_dir>/<session>/<agent>.state.json`.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct AgentState {
    pub status: Status,
    pub reason: String,
    /// What the last note was about (`{status}:{kind}[:{bucket}]`); a note
    /// with the same key is not sent again.
    pub last_note_key: Option<String>,
    pub cursor: Cursor,
    pub sub_tokens: u64,
    /// `sub_tokens` at the last `release`: the subagent quota counts from
    /// here, so a release can lift a hard-quota stop.
    pub quota_base: u64,
    pub resumed_calls: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    Silent,
    Note(String),
    Deny(String),
}

pub fn state_path(dir: &Path, session: &str, agent: &str) -> PathBuf {
    dir.join(session).join(format!("{agent}.state.json"))
}

/// The saved state; missing or unreadable is the default.
pub fn load_state(path: &Path) -> AgentState {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Tools a stopped agent may still use to gather its report.
const READ_ONLY: [&str; 4] = ["Read", "Grep", "Glob", "LS"];

fn rank(s: Status) -> u8 {
    match s {
        Status::Stopped => 2,
        Status::Warned => 1,
        _ => 0,
    }
}

/// The instruction sentence that follows a reason (spec, «Тексты»).
fn instruction(status: Status, reason: &str) -> &'static str {
    if reason.starts_with("subagent quota of") {
        "Return what you have found to the parent."
    } else if reason.starts_with("subagent used") {
        "Wrap up and report."
    } else if reason.starts_with("context is") {
        "Suggest /compact or a fresh session to the user."
    } else if reason.contains("of the 5-hour subscription window used") {
        "Avoid starting new research."
    } else if status == Status::Stopped {
        "Stop and tell the user what you are trying to do and what blocks you."
    } else {
        "Check whether you are stuck before repeating it."
    }
}

fn text(st: &AgentState) -> String {
    format!(
        "agent-gc: {} — {}. {}",
        st.status.as_str(),
        st.reason,
        instruction(st.status, &st.reason)
    )
}

fn quota(ctx_tokens: Option<u64>, is_subagent: bool, s: &SchedSettings) -> Option<Verdict> {
    let tokens = ctx_tokens?;
    let k = tokens / 1000;
    if is_subagent {
        let hard = s.subagent_hard_tokens / 1000;
        if tokens >= s.subagent_hard_tokens {
            Some(Verdict {
                status: Status::Stopped,
                reason: format!("subagent quota of {hard}k tokens used"),
            })
        } else if tokens >= s.subagent_soft_tokens {
            Some(Verdict {
                status: Status::Warned,
                reason: format!("subagent used {k}k of its {hard}k quota"),
            })
        } else {
            None
        }
    } else {
        // The main session is never stopped for its size: only warned.
        (tokens >= s.session_warn_tokens).then(|| Verdict {
            status: Status::Warned,
            reason: format!("context is {k}k tokens"),
        })
    }
}

fn window_verdict(window: Option<&Window>, s: &SchedSettings) -> Option<Verdict> {
    let w = window?;
    // NaN never warns.
    if w.five_hour_pct.is_nan() || w.five_hour_pct < f64::from(s.window_warn_pct) {
        return None;
    }
    let pct = w.five_hour_pct.floor() as u64;
    let resets = w
        .resets_at
        .map(|r| format!(" (resets {})", r.with_timezone(&Local).format("%H:%M")))
        .unwrap_or_default();
    Some(Verdict {
        status: Status::Warned,
        reason: format!("{pct}% of the 5-hour subscription window used{resets}"),
    })
}

/// Decide for one incoming tool call and update `st`.
///
/// `ctx_tokens`: for the main session its current context size; for a
/// subagent the tokens it has used so far (`None` when its transcript was not
/// found — the quota is then skipped).
#[allow(clippy::too_many_arguments)]
pub fn decide(
    st: &mut AgentState,
    call: &Call,
    journal: &[Record],
    ctx_tokens: Option<u64>,
    window: Option<&Window>,
    is_subagent: bool,
    mode: Option<&str>,
    s: &SchedSettings,
) -> Output {
    decide_in(
        st,
        call,
        journal,
        ctx_tokens,
        window,
        is_subagent,
        mode,
        s,
        DENY_INEFFECTIVE_MODES,
    )
}

/// [`decide`] with the list of modes where a deny has no effect.
#[allow(clippy::too_many_arguments)]
fn decide_in(
    st: &mut AgentState,
    call: &Call,
    journal: &[Record],
    ctx_tokens: Option<u64>,
    window: Option<&Window>,
    is_subagent: bool,
    mode: Option<&str>,
    s: &SchedSettings,
    ineffective: &[&str],
) -> Output {
    let deny_ineffective = mode.filter(|m| ineffective.contains(m));

    if st.status == Status::Stopped {
        if READ_ONLY.contains(&call.tool.as_str()) {
            return Output::Silent;
        }
        return match deny_ineffective {
            Some(_) => note_once(st),
            None => Output::Deny(text(st)),
        };
    }

    // A subagent's quota counts from its last release.
    let ctx_tokens = match (ctx_tokens, is_subagent) {
        (Some(t), true) => Some(t.saturating_sub(st.quota_base)),
        (t, _) => t,
    };
    let mut best: Option<Verdict> = None;
    for v in [
        lag::detect(journal, call, s),
        quota(ctx_tokens, is_subagent, s),
        window_verdict(window, s),
    ]
    .into_iter()
    .flatten()
    {
        if best
            .as_ref()
            .is_none_or(|b| rank(v.status) > rank(b.status))
        {
            best = Some(v);
        }
    }

    let Some(v) = best else {
        if st.status == Status::Resumed && st.resumed_calls > 0 {
            st.resumed_calls -= 1;
        } else {
            st.status = Status::Running;
            st.reason.clear();
            st.last_note_key = None;
            st.resumed_calls = 0;
        }
        return Output::Silent;
    };

    st.status = v.status;
    st.reason = v.reason;
    st.resumed_calls = 0;
    match (v.status, deny_ineffective) {
        (Status::Stopped, None) => {
            if READ_ONLY.contains(&call.tool.as_str()) {
                Output::Silent
            } else {
                Output::Deny(text(st))
            }
        }
        (Status::Stopped, Some(m)) => {
            st.reason = format!("{} (stop unavailable in {m})", st.reason);
            note_once(st)
        }
        _ => note_once(st),
    }
}

/// The leading number of `s` (e.g. `312` in `312k tokens`).
fn leading_number(s: &str) -> u64 {
    let digits: String = s.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap_or(0)
}

/// What a note is about, `{status}:{kind}[:{bucket}]`: numbers that grow on
/// every call (context size, quota use, window percent) are bucketed so the
/// same warning is not repeated on each tool call.
fn note_key(status: Status, reason: &str) -> String {
    let st = status.as_str();
    if let Some(rest) = reason.strip_prefix("context is ") {
        // Once per 100k tokens crossed.
        format!("{st}:context:{}", leading_number(rest) / 100)
    } else if reason.starts_with("subagent used") {
        format!("{st}:subagent_quota")
    } else if reason.contains("of the 5-hour subscription window used") {
        // Once per 10 percentage points.
        format!("{st}:window:{}", leading_number(reason) / 10)
    } else {
        let mut key = format!("{st}:");
        key.extend(reason.chars().filter(|c| !c.is_ascii_digit()));
        key
    }
}

/// A note with the current text, unless the last note had the same key.
fn note_once(st: &mut AgentState) -> Output {
    let key = note_key(st.status, &st.reason);
    if st.last_note_key.as_deref() == Some(key.as_str()) {
        return Output::Silent;
    }
    st.last_note_key = Some(key);
    Output::Note(text(st))
}

/// The hook's stdout for an output; `None` means print nothing. Never emits
/// an "allow": a silent hook leaves the normal permission flow untouched.
pub fn output_json(event: &str, o: &Output) -> Option<String> {
    let v = match o {
        Output::Silent => return None,
        Output::Note(t) => json!({"hookSpecificOutput":{
            "hookEventName": event,
            "additionalContext": t,
        }}),
        Output::Deny(t) => json!({"hookSpecificOutput":{
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": t,
        }}),
    };
    Some(v.to_string())
}

/// Is this reason one of the stuck detector's (see [`lag::detect`])?
fn from_detector(reason: &str) -> bool {
    ["same command ", "same error ", "edit of "]
        .iter()
        .any(|p| reason.starts_with(p))
}

/// A new user message in the main session. The caller also empties the main
/// session journal, which resets the detector. A stop, or a detector
/// warning, is lifted; quota and window notes stay as they are so they do
/// not fire again on every user turn.
pub fn on_prompt(st: &mut AgentState) {
    if st.status == Status::Stopped || from_detector(&st.reason) {
        st.status = Status::Resumed;
        st.reason.clear();
        st.last_note_key = None;
        st.resumed_calls = 1;
    }
}

/// `agent-gc sched release`: lift the stop. The subagent quota then counts
/// from the tokens used so far, so a hard-quota stop does not come straight
/// back. The caller also empties the agent's journal.
pub fn release(st: &mut AgentState) {
    st.status = Status::Resumed;
    st.last_note_key = None;
    st.resumed_calls = 1;
    st.quota_base = st.sub_tokens;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sched::fp::fp;
    use crate::sched::lag::call_from_pre;
    use chrono::Utc;
    use serde_json::json;

    fn s() -> SchedSettings {
        SchedSettings {
            enabled: true,
            ..SchedSettings::default()
        }
    }

    fn bash(cmd: &str) -> Call {
        call_from_pre(&json!({"tool_name":"Bash","tool_input":{"command":cmd}}))
    }

    fn tool(name: &str) -> Call {
        call_from_pre(&json!({"tool_name":name,"tool_input":{"file_path":"/x"}}))
    }

    fn errs(n: usize) -> Vec<Record> {
        (0..n)
            .map(|i| Record {
                ts: Utc::now(),
                tool: "Bash".into(),
                cmd_fp: fp(&format!("c{i}")),
                res_fp: 9,
                err: true,
                err_fp: Some(9),
                edit: None,
            })
            .collect()
    }

    fn main_call(st: &mut AgentState, c: &Call, j: &[Record], ctx: Option<u64>) -> Output {
        decide(st, c, j, ctx, None, false, Some("default"), &s())
    }

    const STOP4: &str = "agent-gc: stopped — same error 4 times in a row. Stop and tell the user what you are trying to do and what blocks you.";

    #[test]
    fn stopped_denies_writes_allows_reads() {
        let mut st = AgentState::default();
        assert_eq!(
            main_call(&mut st, &bash("x"), &errs(4), None),
            Output::Deny(STOP4.into())
        );
        assert_eq!(st.status, Status::Stopped);
        // Still stopped with a clean journal: same deny again.
        assert_eq!(
            main_call(&mut st, &bash("y"), &[], None),
            Output::Deny(STOP4.into())
        );
        for t in ["Read", "Grep", "Glob", "LS"] {
            assert_eq!(main_call(&mut st, &tool(t), &[], None), Output::Silent);
        }
        assert_eq!(
            main_call(&mut st, &tool("Edit"), &[], None),
            Output::Deny(STOP4.into())
        );
        // Subagents get the same read-only exception.
        let mut sub = st.clone();
        let r = decide(&mut sub, &tool("Grep"), &[], None, None, true, None, &s());
        assert_eq!(r, Output::Silent);
    }

    #[test]
    fn warn_note_not_repeated() {
        let mut st = AgentState::default();
        let w = "agent-gc: warned — same error 3 times in a row. Check whether you are stuck before repeating it.";
        assert_eq!(
            main_call(&mut st, &bash("x"), &errs(3), None),
            Output::Note(w.into())
        );
        assert_eq!(
            main_call(&mut st, &bash("x"), &errs(3), None),
            Output::Silent
        );
        assert_eq!(st.status, Status::Warned);
        // Back to running clears the memory: the same warning is new again.
        assert_eq!(main_call(&mut st, &bash("x"), &[], None), Output::Silent);
        assert_eq!(st.status, Status::Running);
        assert_eq!(st.last_note_key, None);
        assert_eq!(
            main_call(&mut st, &bash("x"), &errs(3), None),
            Output::Note(w.into())
        );
    }

    #[test]
    fn subagent_hard_quota_stops() {
        let mut st = AgentState::default();
        let r = decide(
            &mut st,
            &bash("x"),
            &[],
            Some(230_000),
            None,
            true,
            None,
            &s(),
        );
        assert_eq!(
            r,
            Output::Deny(
                "agent-gc: stopped — subagent quota of 230k tokens used. Return what you have found to the parent.".into()
            )
        );
        let mut st = AgentState::default();
        let r = decide(
            &mut st,
            &bash("x"),
            &[],
            Some(110_999),
            None,
            true,
            None,
            &s(),
        );
        assert_eq!(
            r,
            Output::Note(
                "agent-gc: warned — subagent used 110k of its 230k quota. Wrap up and report."
                    .into()
            )
        );
        // Unknown subagent usage: quota skipped.
        let mut st = AgentState::default();
        let r = decide(&mut st, &bash("x"), &[], None, None, true, None, &s());
        assert_eq!(r, Output::Silent);
    }

    #[test]
    fn main_session_never_stopped_by_tokens() {
        let mut st = AgentState::default();
        assert_eq!(
            main_call(&mut st, &bash("x"), &[], Some(900_500)),
            Output::Note(
                "agent-gc: warned — context is 900k tokens. Suggest /compact or a fresh session to the user.".into()
            )
        );
        assert_eq!(st.status, Status::Warned);
        assert_eq!(
            main_call(&mut st, &bash("x"), &[], Some(299_999)),
            Output::Silent
        );
        assert_eq!(st.status, Status::Running);
    }

    #[test]
    fn window_warns_with_local_reset_time() {
        let now = Utc::now();
        let resets = now + chrono::Duration::hours(2);
        let w = Window {
            five_hour_pct: 81.7,
            resets_at: Some(resets),
            captured_at: now,
            seven_day_pct: None,
        };
        let hhmm = resets.with_timezone(&chrono::Local).format("%H:%M");
        let mut st = AgentState::default();
        let r = decide(&mut st, &bash("x"), &[], None, Some(&w), false, None, &s());
        assert_eq!(
            r,
            Output::Note(format!(
                "agent-gc: warned — 81% of the 5-hour subscription window used (resets {hhmm}). Avoid starting new research."
            ))
        );
        let w2 = Window {
            resets_at: None,
            five_hour_pct: 80.0,
            ..w.clone()
        };
        let mut st = AgentState::default();
        let r = decide(&mut st, &bash("x"), &[], None, Some(&w2), false, None, &s());
        assert_eq!(
            r,
            Output::Note(
                "agent-gc: warned — 80% of the 5-hour subscription window used. Avoid starting new research.".into()
            )
        );
        let w3 = Window {
            five_hour_pct: 79.9,
            ..w
        };
        let mut st = AgentState::default();
        let r = decide(&mut st, &bash("x"), &[], None, Some(&w3), false, None, &s());
        assert_eq!(r, Output::Silent);
    }

    #[test]
    fn ineffective_mode_turns_stop_into_note() {
        let mut st = AgentState::default();
        let r = decide_in(
            &mut st,
            &bash("x"),
            &errs(4),
            None,
            None,
            false,
            Some("weird"),
            &s(),
            &["weird"],
        );
        let t = "agent-gc: stopped — same error 4 times in a row (stop unavailable in weird). Stop and tell the user what you are trying to do and what blocks you.";
        assert_eq!(r, Output::Note(t.into()));
        assert_eq!(st.status, Status::Stopped);
        // Not repeated, never a deny in that mode.
        let r = decide_in(
            &mut st,
            &bash("x"),
            &[],
            None,
            None,
            false,
            Some("weird"),
            &s(),
            &["weird"],
        );
        assert_eq!(r, Output::Silent);
        // Production list is empty: every verified mode denies.
        assert!(crate::sched::DENY_INEFFECTIVE_MODES.is_empty());
        let mut st = AgentState::default();
        let r = decide(
            &mut st,
            &bash("x"),
            &errs(4),
            None,
            None,
            false,
            Some("bypassPermissions"),
            &s(),
        );
        assert_eq!(r, Output::Deny(STOP4.into()));
    }

    #[test]
    fn prompt_resumes_stopped_main_session() {
        let mut st = AgentState::default();
        assert!(matches!(
            main_call(&mut st, &bash("x"), &errs(4), None),
            Output::Deny(_)
        ));
        on_prompt(&mut st);
        assert_eq!(st.status, Status::Resumed);
        assert_eq!(main_call(&mut st, &bash("x"), &[], None), Output::Silent);
        assert_eq!(st.status, Status::Resumed);
        assert_eq!(main_call(&mut st, &bash("x"), &[], None), Output::Silent);
        assert_eq!(st.status, Status::Running);
    }

    #[test]
    fn resumed_call_still_reports_new_verdict() {
        let mut st = AgentState::default();
        on_prompt(&mut st);
        assert!(matches!(
            main_call(&mut st, &bash("x"), &errs(3), None),
            Output::Note(_)
        ));
        assert_eq!(st.status, Status::Warned);
    }

    #[test]
    fn output_json_shapes() {
        assert_eq!(output_json("PreToolUse", &Output::Silent), None);
        let n: serde_json::Value =
            serde_json::from_str(&output_json("PreToolUse", &Output::Note("hi".into())).unwrap())
                .unwrap();
        assert_eq!(
            n,
            json!({"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"hi"}})
        );
        let d = output_json("PreToolUse", &Output::Deny("no".into())).unwrap();
        assert!(!d.contains("allow"));
        let d: serde_json::Value = serde_json::from_str(&d).unwrap();
        assert_eq!(
            d,
            json!({"hookSpecificOutput":{"hookEventName":"PreToolUse",
                "permissionDecision":"deny","permissionDecisionReason":"no"}})
        );
    }

    #[test]
    fn state_tolerates_unknown_fields_and_garbage() {
        let d = tempfile::tempdir().unwrap();
        let p = state_path(d.path(), "s", "main");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, r#"{"status":"stopped","reason":"r","future":1}"#).unwrap();
        let st = load_state(&p);
        assert_eq!((st.status, st.reason.as_str()), (Status::Stopped, "r"));
        std::fs::write(&p, "{garbage").unwrap();
        assert_eq!(load_state(&p), AgentState::default());
    }

    #[test]
    fn main_context_note_not_repeated_within_bucket() {
        let mut st = AgentState::default();
        assert!(matches!(
            main_call(&mut st, &bash("x"), &[], Some(300_500)),
            Output::Note(_)
        ));
        assert_eq!(
            main_call(&mut st, &bash("x"), &[], Some(301_700)),
            Output::Silent
        );
        assert_eq!(
            main_call(&mut st, &bash("x"), &[], Some(400_100)),
            Output::Note(
                "agent-gc: warned — context is 400k tokens. Suggest /compact or a fresh session to the user.".into()
            )
        );
    }

    #[test]
    fn subagent_soft_note_once() {
        let mut st = AgentState::default();
        let r = decide(
            &mut st,
            &bash("x"),
            &[],
            Some(170_000),
            None,
            true,
            None,
            &s(),
        );
        assert!(matches!(r, Output::Note(_)));
        let r = decide(
            &mut st,
            &bash("x"),
            &[],
            Some(200_000),
            None,
            true,
            None,
            &s(),
        );
        assert_eq!(r, Output::Silent);
    }

    #[test]
    fn window_and_detector_notes_keyed_not_by_number() {
        let now = Utc::now();
        let w = |p: f64| Window {
            five_hour_pct: p,
            resets_at: None,
            captured_at: now,
            seven_day_pct: None,
        };
        let mut st = AgentState::default();
        let mut call = |p: f64| {
            decide(
                &mut st,
                &bash("x"),
                &[],
                None,
                Some(&w(p)),
                false,
                None,
                &s(),
            )
        };
        assert!(matches!(call(80.0), Output::Note(_)));
        assert_eq!(call(85.0), Output::Silent);
        assert!(matches!(call(90.0), Output::Note(_)));
        // Detector: "same command 3" then "same command 4" share a key.
        let mut st = AgentState::default();
        let j = |n: usize| -> Vec<Record> {
            (0..n)
                .map(|_| Record {
                    ts: Utc::now(),
                    tool: "Bash".into(),
                    cmd_fp: bash("make").cmd_fp,
                    res_fp: 1,
                    err: false,
                    err_fp: None,
                    edit: None,
                })
                .collect()
        };
        assert!(matches!(
            main_call(&mut st, &bash("make"), &j(2), None),
            Output::Note(_)
        ));
        assert_eq!(
            main_call(&mut st, &bash("make"), &j(3), None),
            Output::Silent
        );
    }

    #[test]
    fn on_prompt_keeps_quota_and_window_notes_quiet() {
        let mut st = AgentState::default();
        assert!(matches!(
            main_call(&mut st, &bash("x"), &[], Some(350_000)),
            Output::Note(_)
        ));
        let before = st.clone();
        on_prompt(&mut st);
        // Not a detector verdict: status and note key untouched.
        assert_eq!(st, before);
        assert_eq!(
            main_call(&mut st, &bash("x"), &[], Some(351_000)),
            Output::Silent
        );
        // Running: nothing to change either.
        let mut st = AgentState::default();
        on_prompt(&mut st);
        assert_eq!(st, AgentState::default());
    }

    #[test]
    fn on_prompt_resumes_after_detector_warning() {
        let mut st = AgentState::default();
        assert!(matches!(
            main_call(&mut st, &bash("x"), &errs(3), None),
            Output::Note(_)
        ));
        on_prompt(&mut st);
        assert_eq!(st.status, Status::Resumed);
        assert_eq!(st.resumed_calls, 1);
        assert_eq!(st.last_note_key, None);
    }

    #[test]
    fn release_lifts_subagent_hard_quota_until_a_new_full_quota() {
        let sub = |st: &mut AgentState, tokens: u64| {
            st.sub_tokens = tokens;
            decide(st, &bash("x"), &[], Some(tokens), None, true, None, &s())
        };
        let mut st = AgentState::default();
        assert!(matches!(sub(&mut st, 240_000), Output::Deny(_)));
        release(&mut st);
        assert_eq!(
            (st.status, st.resumed_calls, st.quota_base),
            (Status::Resumed, 1, 240_000)
        );
        assert_eq!(st.last_note_key, None);
        // No new tokens: not denied.
        assert_eq!(sub(&mut st, 240_000), Output::Silent);
        assert_eq!(sub(&mut st, 300_000), Output::Silent);
        // Soft quota counts from the release too.
        assert!(matches!(sub(&mut st, 350_000), Output::Note(_)));
        // Another full hard quota of new tokens: stopped again.
        assert!(matches!(sub(&mut st, 470_000), Output::Deny(_)));
    }
}
