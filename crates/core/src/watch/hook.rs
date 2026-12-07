//! The decisions of Claude Code's SessionStart and SessionEnd hooks: find the
//! Claude Code process, create or extend its watch, mark its Bash commands
//! through `CLAUDE_ENV_FILE`, and say whether a worker must be started.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use super::state;
use crate::procs::{self, Proc};

#[derive(Deserialize)]
pub struct HookInput {
    pub session_id: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub source: String,
    /// Claude Code's transcript of the session (JSON lines).
    #[serde(default)]
    pub transcript_path: Option<PathBuf>,
}

pub struct HookHost<'a> {
    pub table: &'a [Proc],
    pub me: u32,
    /// `AGENT_GC_RUN`, `CLAUDE_ENV_FILE`, `CLAUDE_PID`.
    pub env: &'a HashMap<String, String>,
    pub data_root: &'a Path,
    pub run_base: &'a Path,
    pub home: &'a Path,
}

#[derive(Debug, PartialEq)]
pub enum StartOutcome {
    Skipped(&'static str),
    Started {
        watch: String,
        n: u32,
        spawn_worker: bool,
    },
}

pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

/// Record a hook failure in the journal; the hook itself stays silent.
pub fn journal_error(store: &crate::store::Store, kind: &str, e: &anyhow::Error) {
    let _ = store.journal(&crate::store::JournalEntry {
        at: chrono::Utc::now(),
        action: "error".into(),
        target: format!("hook {kind}"),
        bytes: 0,
        tokens: 0,
        label: format!("{e:#}"),
        detail: None,
    });
}

fn is_codex(p: &Proc) -> bool {
    let argv0 = p.cmdline.split_whitespace().next().unwrap_or("");
    let base = Path::new(argv0)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    base == "codex" || p.name == "codex" || p.cmdline.contains("@openai/codex")
}

pub(crate) fn is_claude(p: &Proc) -> bool {
    procs::is_agent(p) && !is_codex(p)
}

/// The Claude Code process above `me`: `CLAUDE_PID` when that is one of the
/// ancestors and is Claude Code, else the nearest Claude Code ancestor.
pub fn claude_ancestor(t: &[Proc], me: u32) -> Option<&Proc> {
    claude_ancestor_with(t, me, None)
}

fn claude_ancestor_with(t: &[Proc], me: u32, hint: Option<u32>) -> Option<&Proc> {
    let me = t.iter().find(|p| p.pid == me)?;
    let chain = procs::ancestors(t, me);
    if let Some(pid) = hint {
        if let Some(p) = chain.iter().find(|p| p.pid == pid && is_claude(p)) {
            return Some(p);
        }
    }
    chain.into_iter().find(|p| is_claude(p))
}

fn find_claude<'a>(h: &HookHost<'a>) -> Option<&'a Proc> {
    let hint = h.env.get("CLAUDE_PID").and_then(|s| s.parse().ok());
    claude_ancestor_with(h.table, h.me, hint)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The watch a session marker (`w-<id>/<n>`) names; `None` for anything
/// else, a run's marker or one nested in a watch's included.
fn watch_of(marker: &str) -> Option<&str> {
    let (id, n) = marker.strip_prefix("w-")?.split_once('/')?;
    let valid = !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    (valid && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

pub fn session_start(i: &HookInput, h: &HookHost) -> Result<StartOutcome> {
    let inherited = h.env.get("AGENT_GC_RUN").filter(|v| !v.is_empty());
    // A run's marker is never overwritten. A watch's is only when it is
    // another Claude Code's: one started from inside a watched session
    // (in a kept `!tmux`, a terminal app) gets its own watch.
    let outer_watch = match inherited {
        Some(v) => match watch_of(v) {
            Some(w) => Some(w),
            None => return Ok(StartOutcome::Skipped("inside agent-gc run")),
        },
        None => None,
    };
    let Some(claude) = find_claude(h) else {
        return Ok(StartOutcome::Skipped("no Claude Code process"));
    };
    let id = format!("{}-{}", claude.pid, claude.start_time);
    if outer_watch == Some(id.as_str()) {
        return Ok(StartOutcome::Skipped("inside its own watch"));
    }
    let dir = state::watches_dir(h.data_root);
    // The (slow) before-state is only taken when the watch is new.
    let exists = dir.join(&id).join("watch.json").is_file();
    let before = if exists {
        crate::run::files::Before {
            project: None,
            worktrees: None,
            caches: Default::default(),
        }
    } else {
        crate::run::files::before_worktrees(&i.cwd)
    };
    let (_, _created) = state::open_or_create(
        &dir,
        state::Watch {
            id: id.clone(),
            claude_pid: claude.pid,
            claude_start: claude.start_time,
            cwd: i.cwd.clone(),
            before,
            caches_scanned: false,
            sessions: Vec::new(),
            created: chrono::Utc::now(),
        },
    )?;
    let session = state::add_session(&dir, &id, &i.session_id, i.transcript_path.as_deref())?;
    let tmp = state::temp_dir(h.run_base, &id, session.n);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    if let Some(file) = h.env.get("CLAUDE_ENV_FILE").filter(|f| !f.is_empty()) {
        let lines = format!(
            "export AGENT_GC_RUN={}\nexport TMPDIR={}\n",
            sh_quote(&state::session_marker(&id, session.n)),
            sh_quote(&tmp.to_string_lossy()),
        );
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .and_then(|mut f| f.write_all(lines.as_bytes()))
            .with_context(|| format!("write {file}"))?;
    }
    let live_owner = state::read_owner(&dir, &id).is_some_and(|(pid, start)| {
        h.table
            .iter()
            .any(|p| p.pid == pid && p.start_time == start)
    });
    Ok(StartOutcome::Started {
        watch: id,
        n: session.n,
        spawn_worker: !live_owner,
    })
}

pub fn session_end(i: &HookInput, h: &HookHost) -> Result<Option<(String, u32)>> {
    let Some(claude) = find_claude(h) else {
        return Ok(None);
    };
    let id = format!("{}-{}", claude.pid, claude.start_time);
    let dir = state::watches_dir(h.data_root);
    if !dir.join(&id).join("watch.json").is_file() {
        return Ok(None);
    }
    Ok(state::end_session(&dir, &id, &i.session_id)?.map(|s| (id, s.n)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, ppid: u32, name: &str, cmd: &str) -> Proc {
        Proc {
            pid,
            ppid,
            name: name.into(),
            cmdline: cmd.into(),
            start_time: 1000 + pid as u64,
            cwd: None,
            rss: 0,
            stopped: false,
        }
    }

    struct Fx {
        _d: tempfile::TempDir,
        data: PathBuf,
        runs: PathBuf,
        home: PathBuf,
        env_file: PathBuf,
    }

    fn fx() -> Fx {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().to_path_buf();
        for s in ["data", "runs", "home"] {
            fs::create_dir_all(p.join(s)).unwrap();
        }
        Fx {
            data: p.join("data"),
            runs: p.join("runs"),
            home: p.join("home"),
            env_file: p.join("envfile"),
            _d: d,
        }
    }

    fn table() -> Vec<Proc> {
        vec![
            proc(1, 0, "init", "init"),
            proc(10, 1, "claude", "claude"),
            proc(11, 10, "sh", "sh"),
            proc(12, 11, "agent-gc", "agent-gc hook session-start"),
        ]
    }

    fn input(session: &str, cwd: &Path) -> HookInput {
        HookInput {
            session_id: session.into(),
            cwd: cwd.into(),
            source: "startup".into(),
            transcript_path: None,
        }
    }

    fn host<'a>(
        f: &'a Fx,
        t: &'a [Proc],
        env: &'a HashMap<String, String>,
        me: u32,
    ) -> HookHost<'a> {
        HookHost {
            table: t,
            me,
            env,
            data_root: &f.data,
            run_base: &f.runs,
            home: &f.home,
        }
    }

    fn env_with_file(f: &Fx) -> HashMap<String, String> {
        HashMap::from([(
            "CLAUDE_ENV_FILE".to_string(),
            f.env_file.to_string_lossy().to_string(),
        )])
    }

    #[test]
    fn skips_inside_run() {
        let f = fx();
        let t = table();
        let mut env = env_with_file(&f);
        env.insert("AGENT_GC_RUN".into(), "abc".into());
        let out = session_start(&input("s1", &f.home), &host(&f, &t, &env, 12)).unwrap();
        assert_eq!(out, StartOutcome::Skipped("inside agent-gc run"));
        assert!(!f.env_file.exists());
        // A run inside a watched session: its marker nests in the watch's.
        env.insert("AGENT_GC_RUN".into(), "w-99-1099/1/abcdef01".into());
        let out = session_start(&input("s1", &f.home), &host(&f, &t, &env, 12)).unwrap();
        assert_eq!(out, StartOutcome::Skipped("inside agent-gc run"));
        assert!(!f.env_file.exists());
    }

    /// Review round 2, I1: a Claude Code started from inside a watched
    /// session (in a kept `!tmux`, a terminal app) inherits that session's
    /// marker; it gets a watch of its own, and its Bash commands its own
    /// marker and temp dir.
    #[test]
    fn a_claude_code_inside_a_watched_session_gets_its_own_watch() {
        let f = fx();
        let t = table();
        let mut env = env_with_file(&f);
        env.insert("AGENT_GC_RUN".into(), "w-99-1099/1".into());
        let out = session_start(&input("s1", &f.home), &host(&f, &t, &env, 12)).unwrap();
        assert!(
            matches!(out, StartOutcome::Started { ref watch, n: 1, .. } if watch == "10-1010"),
            "{out:?}"
        );
        let tmp = f.runs.join("w-10-1010-1").join("tmp");
        assert_eq!(
            fs::read_to_string(&f.env_file).unwrap(),
            format!(
                "export AGENT_GC_RUN='w-10-1010/1'\nexport TMPDIR='{}'\n",
                tmp.display()
            )
        );
    }

    /// The marker of the very Claude Code process found: nothing to add.
    #[test]
    fn its_own_watch_marker_is_skipped() {
        let f = fx();
        let t = table();
        let mut env = env_with_file(&f);
        env.insert("AGENT_GC_RUN".into(), "w-10-1010/1".into());
        let out = session_start(&input("s1", &f.home), &host(&f, &t, &env, 12)).unwrap();
        assert_eq!(out, StartOutcome::Skipped("inside its own watch"));
        assert!(!f.env_file.exists());
    }

    #[test]
    fn watch_of_reads_only_a_session_marker() {
        assert_eq!(watch_of("w-10-1010/1"), Some("10-1010"));
        assert_eq!(watch_of("w-10-1010/12"), Some("10-1010"));
        assert_eq!(watch_of("w-10-1010/1/abcdef01"), None);
        assert_eq!(watch_of("w-10-1010"), None);
        assert_eq!(watch_of("w-/1"), None);
        assert_eq!(watch_of("w-10-1010/"), None);
        assert_eq!(watch_of("w-10 1010/1"), None);
        assert_eq!(watch_of("abcdef01"), None);
    }

    #[test]
    fn skips_without_claude_ancestor() {
        let f = fx();
        let t = vec![
            proc(1, 0, "init", "init"),
            proc(11, 1, "sh", "sh"),
            proc(12, 11, "agent-gc", "agent-gc"),
            proc(20, 1, "codex", "codex"),
            proc(21, 20, "agent-gc", "agent-gc"),
        ];
        let env = HashMap::new();
        for me in [12, 21] {
            let out = session_start(&input("s1", &f.home), &host(&f, &t, &env, me)).unwrap();
            assert_eq!(out, StartOutcome::Skipped("no Claude Code process"));
        }
    }

    #[test]
    fn start_creates_watch_writes_env_file() {
        let f = fx();
        let t = table();
        let env = env_with_file(&f);
        let out = session_start(&input("s1", &f.home), &host(&f, &t, &env, 12)).unwrap();
        let id = "10-1010";
        assert_eq!(
            out,
            StartOutcome::Started {
                watch: id.into(),
                n: 1,
                spawn_worker: true
            }
        );
        let tmp = f.runs.join("w-10-1010-1").join("tmp");
        assert!(tmp.is_dir());
        assert_eq!(
            fs::read_to_string(&f.env_file).unwrap(),
            format!(
                "export AGENT_GC_RUN='w-10-1010/1'\nexport TMPDIR='{}'\n",
                tmp.display()
            )
        );
        let w = state::watches_dir(&f.data).join(id).join("watch.json");
        assert!(w.is_file());
    }

    #[test]
    fn live_owner_means_no_worker() {
        let f = fx();
        let t = table();
        let env = env_with_file(&f);
        session_start(&input("s1", &f.home), &host(&f, &t, &env, 12)).unwrap();
        state::write_owner(&state::watches_dir(&f.data), "10-1010", 1, 1001).unwrap();
        let out = session_start(&input("s2", &f.home), &host(&f, &t, &env, 12)).unwrap();
        assert!(matches!(
            out,
            StartOutcome::Started {
                n: 2,
                spawn_worker: false,
                ..
            }
        ));
    }

    #[test]
    fn clear_reuses_the_watch_with_next_number() {
        let f = fx();
        let t = table();
        let env = env_with_file(&f);
        session_start(&input("s1", &f.home), &host(&f, &t, &env, 12)).unwrap();
        let out = session_start(&input("s2", &f.home), &host(&f, &t, &env, 12)).unwrap();
        assert!(matches!(out, StartOutcome::Started { n: 2, ref watch, .. } if watch == "10-1010"));
        let again = session_start(&input("s1", &f.home), &host(&f, &t, &env, 12)).unwrap();
        assert!(matches!(again, StartOutcome::Started { n: 1, .. }));
    }

    /// The transcript is stored with the session, also when a session
    /// comes back (`/resume`) with the watch reused; missing → none.
    #[test]
    fn transcript_path_is_stored_in_the_session() {
        let f = fx();
        let t = table();
        let env = env_with_file(&f);
        let raw = format!(
            r#"{{"session_id":"s1","cwd":"{}","source":"startup","transcript_path":"/t/s1.jsonl"}}"#,
            f.home.display()
        );
        let with: HookInput = serde_json::from_str(&raw).unwrap();
        session_start(&with, &host(&f, &t, &env, 12)).unwrap();
        session_start(&input("s2", &f.home), &host(&f, &t, &env, 12)).unwrap();
        let dir = state::watches_dir(&f.data);
        let sessions = state::get(&dir, "10-1010").unwrap().sessions;
        assert_eq!(sessions[0].transcript, Some(PathBuf::from("/t/s1.jsonl")));
        assert_eq!(sessions[1].transcript, None);
        let mut again = input("s2", &f.home);
        again.transcript_path = Some(PathBuf::from("/t/s2.jsonl"));
        session_start(&again, &host(&f, &t, &env, 12)).unwrap();
        let sessions = state::get(&dir, "10-1010").unwrap().sessions;
        assert_eq!(sessions[1].transcript, Some(PathBuf::from("/t/s2.jsonl")));
    }

    #[test]
    fn tmux_above_claude_is_fine() {
        let t = vec![
            proc(1, 0, "init", "init"),
            proc(5, 1, "tmux", "tmux"),
            proc(6, 5, "zsh", "-zsh"),
            proc(10, 6, "claude", "claude"),
            proc(11, 10, "sh", "sh"),
            proc(12, 11, "agent-gc", "agent-gc"),
        ];
        assert_eq!(claude_ancestor(&t, 12).map(|p| p.pid), Some(10));
    }

    #[test]
    fn stale_claude_pid_not_an_ancestor_is_ignored() {
        let f = fx();
        let mut t = table();
        t.push(proc(30, 1, "claude", "claude"));
        let mut env = env_with_file(&f);
        env.insert("CLAUDE_PID".into(), "30".into());
        let out = session_start(&input("s1", &f.home), &host(&f, &t, &env, 12)).unwrap();
        assert!(matches!(out, StartOutcome::Started { ref watch, .. } if watch == "10-1010"));
        // an ancestor hint wins
        let mut t2 = table();
        t2.insert(2, proc(9, 10, "claude", "claude"));
        t2[3].ppid = 9; // sh under the inner claude
        let env2 = HashMap::from([("CLAUDE_PID".to_string(), "10".to_string())]);
        let h = host(&f, &t2, &env2, 12);
        assert_eq!(find_claude(&h).map(|p| p.pid), Some(10));
    }

    #[test]
    fn concurrent_starts_make_one_watch_with_distinct_numbers() {
        let f = fx();
        let t = vec![
            proc(1, 0, "init", "init"),
            proc(10, 1, "claude", "claude"),
            proc(11, 10, "sh", "sh"),
            proc(12, 11, "agent-gc", "agent-gc"),
            proc(13, 10, "sh", "sh"),
            proc(14, 13, "agent-gc", "agent-gc"),
        ];
        let env = env_with_file(&f);
        let ns: Vec<u32> = std::thread::scope(|s| {
            let hs: Vec<_> = [(12, "a"), (14, "b")]
                .into_iter()
                .map(|(me, sid)| {
                    let (f, t, env) = (&f, &t, &env);
                    s.spawn(move || {
                        match session_start(&input(sid, &f.home), &host(f, t, env, me)).unwrap() {
                            StartOutcome::Started { n, .. } => n,
                            o => panic!("{o:?}"),
                        }
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut ns = ns;
        ns.sort();
        assert_eq!(ns, vec![1, 2]);
        let dirs: Vec<_> = fs::read_dir(state::watches_dir(&f.data)).unwrap().collect();
        assert_eq!(dirs.len(), 1);
        assert!(state::watches_dir(&f.data)
            .join("10-1010/watch.json")
            .is_file());
    }

    #[test]
    fn quotes_paths_with_single_quote() {
        assert_eq!(sh_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn end_marks_session_ended() {
        let f = fx();
        let t = table();
        let env = env_with_file(&f);
        session_start(&input("s1", &f.home), &host(&f, &t, &env, 12)).unwrap();
        let out = session_end(&input("s1", &f.home), &host(&f, &t, &env, 12)).unwrap();
        assert_eq!(out, Some(("10-1010".to_string(), 1)));
        let w = fs::read_to_string(state::watches_dir(&f.data).join("10-1010/watch.json")).unwrap();
        assert!(w.contains("\"ended\": true"));
        let none = session_end(&input("zzz", &f.home), &host(&f, &t, &env, 12)).unwrap();
        assert_eq!(none, None);
    }
}
