//! Diagnosis of what a stalled (busy, silent) session is waiting on.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::snapshot::{AgentRow, SessionRow};
use crate::procs::{is_agent_gc_statusline, runs_hook, same_command, ProcInfo};

#[derive(Serialize, Clone, Debug, PartialEq)]
pub enum Stall {
    Subagent {
        id: String,
        agent_type: String,
        /// `None` when the subagent has not written anything yet.
        last_write_secs: Option<u64>,
        stalled: bool,
        /// What a stalled subagent itself is waiting on.
        waiting: Option<String>,
    },
    HookOrMcp {
        what: String,
    },
    Tool {
        name: String,
        summary: String,
        secs: u64,
        child: Option<ChildInfo>,
    },
    /// A process under claude started after the session's last write (and
    /// is not an MCP server): something local is still going on.
    LocalChild {
        name: String,
        cpu: Option<f32>,
        /// Since the child started.
        secs: u64,
    },
    NoLocalActivity {
        secs: u64,
    },
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ChildInfo {
    pub name: String,
    pub cpu: Option<f32>,
    pub idle_input_suspect: bool,
}

/// Remembers, per process (pid, start time), since when it has been below 1% CPU.
#[derive(Default)]
pub struct IdleTracker {
    low_since: HashMap<(u32, u64), DateTime<Utc>>,
}

/// Quiet for this long (below 1% CPU) before a child is suspected of waiting for input.
const IDLE_AFTER: Duration = Duration::from_secs(60);

impl IdleTracker {
    /// Records one sample of the descendants. A sample at 1% or more, or
    /// without a CPU figure, resets the timer; vanished processes are forgotten.
    pub fn observe(&mut self, all: &[&ProcInfo], now: DateTime<Utc>) {
        let mut next = HashMap::new();
        for p in all {
            if p.cpu.is_some_and(|c| c < 1.0) {
                let key = (p.proc.pid, p.proc.start_time);
                next.insert(key, self.low_since.get(&key).copied().unwrap_or(now));
            }
        }
        self.low_since = next;
    }

    pub fn is_suspect(&self, p: &ProcInfo, now: DateTime<Utc>) -> bool {
        p.cpu.is_some_and(|c| c < 1.0)
            && self
                .low_since
                .get(&(p.proc.pid, p.proc.start_time))
                .is_some_and(|since| (now - *since).to_std().is_ok_and(|d| d >= IDLE_AFTER))
    }
}

pub fn diagnose(
    row: &SessionRow,
    children: &[&ProcInfo],
    hook_cmds: &[String],
    mcp_cmds: &[(String, String)],
    home: &Path,
    threshold: Duration,
    now: DateTime<Utc>,
) -> Option<Stall> {
    let cfg = Configured {
        hook_cmds,
        mcp_cmds,
        home,
    };
    diagnose_with(row, children, &cfg, threshold, now, &IdleTracker::default())
}

/// What the user configured, for recognising hook and MCP processes.
pub struct Configured<'a> {
    pub hook_cmds: &'a [String],
    /// (server name, command line)
    pub mcp_cmds: &'a [(String, String)],
    /// For a leading `~` in hook commands.
    pub home: &'a Path,
}

fn secs_between(later: DateTime<Utc>, earlier: DateTime<Utc>) -> u64 {
    (later - earlier).num_seconds().max(0) as u64
}

fn flatten<'a>(rows: &'a [AgentRow], out: &mut Vec<&'a AgentRow>) {
    for r in rows {
        out.push(r);
        flatten(&r.children, out);
    }
}

pub fn diagnose_with(
    row: &SessionRow,
    children: &[&ProcInfo],
    cfg: &Configured,
    threshold: Duration,
    now: DateTime<Utc>,
    idle: &IdleTracker,
) -> Option<Stall> {
    let Configured {
        hook_cmds,
        mcp_cmds,
        home,
    } = *cfg;
    if row.status.as_deref() != Some("busy") {
        return None;
    }
    let last = row.stats.last_activity?;
    let silent = secs_between(now, last);
    if silent < threshold.as_secs() {
        return None;
    }
    let pending = row.stats.pending_tool.as_ref();

    // Subagent: the pending call is an Agent/Task, or an unfinished subagent
    // wrote during the current silence; the most recently written one wins.
    let agent_call = pending.is_some_and(|t| matches!(t.name.as_str(), "Agent" | "Task"));
    let mut all = Vec::new();
    flatten(&row.agents, &mut all);
    let running = all
        .into_iter()
        .filter(|a| !a.finished)
        .filter(|a| agent_call || a.stats.last_activity.is_some_and(|t| t >= last))
        .max_by_key(|a| a.stats.last_activity);
    if let Some(a) = running {
        let write = a.stats.last_activity.map(|t| secs_between(now, t));
        let stalled = write.is_some_and(|w| w >= threshold.as_secs());
        let waiting = stalled.then(|| match a.stats.pending_tool.as_ref() {
            Some(t) => Stall::Tool {
                name: t.name.clone(),
                summary: t.summary.clone(),
                secs: secs_between(now, t.at),
                child: None,
            }
            .to_string(),
            None => format!(
                "no local activity ({})",
                short_duration(write.unwrap_or_default())
            ),
        });
        return Some(Stall::Subagent {
            id: a.id.chars().take(8).collect(),
            agent_type: a.agent_type.clone(),
            last_write_secs: write,
            stalled,
            waiting,
        });
    }

    // Hook or MCP server child that is using CPU. A busy MCP server only
    // explains the stall when no other tool is pending: an idle-looking call
    // to that server, or nothing at all.
    let mcp_explains = |name: &str| match pending {
        None => true,
        Some(t) => {
            t.name.starts_with(&format!("mcp__{name}__"))
                || t.name
                    .starts_with(&format!("mcp__{}__", mcp_tool_prefix(name)))
        }
    };
    let busy = |p: &&&ProcInfo| p.cpu.is_some_and(|c| c > 1.0);
    for p in children.iter().filter(busy) {
        if let Some(h) = hook_cmds
            .iter()
            .find(|h| runs_hook(h, &p.proc.cmdline, home))
        {
            let cmd: String = h.trim().chars().take(40).collect();
            return Some(Stall::HookOrMcp {
                what: format!("hook running: {cmd}"),
            });
        }
        if let Some((name, _)) = mcp_cmds
            .iter()
            .find(|(n, c)| same_command(c, &p.proc.cmdline) && mcp_explains(n))
        {
            return Some(Stall::HookOrMcp {
                what: format!("MCP {name} busy"),
            });
        }
    }

    // agent-gc's own status line runs (and whatever they wrap) are Claude
    // Code's periodic bookkeeping, never a cause of the stall.
    let in_tree = |p: &ProcInfo, hit: &dyn Fn(&ProcInfo) -> bool| {
        let mut cur = Some(p);
        let mut hops = 0;
        while let Some(q) = cur {
            if hit(q) {
                return true;
            }
            hops += 1;
            if hops > 64 {
                break;
            }
            cur = children.iter().find(|x| x.proc.pid == q.proc.ppid).copied();
        }
        false
    };
    let in_statusline = |p: &ProcInfo| in_tree(p, &|q| is_agent_gc_statusline(&q.proc.cmdline));

    if let Some(t) = pending {
        let started = t.at.timestamp().max(0) as u64;
        let child = children
            .iter()
            .filter(|p| p.proc.start_time >= started && !in_statusline(p))
            .max_by(|a, b| {
                let key = |p: &&&ProcInfo| p.cpu.unwrap_or(-1.0);
                key(a)
                    .total_cmp(&key(b))
                    .then(a.proc.start_time.cmp(&b.proc.start_time))
            })
            .map(|p| ChildInfo {
                name: p.proc.name.clone(),
                cpu: p.cpu,
                idle_input_suspect: idle.is_suspect(p, now),
            });
        return Some(Stall::Tool {
            name: t.name.clone(),
            summary: t.summary.clone(),
            secs: secs_between(now, t.at),
            child,
        });
    }

    // Anything started under claude since the last write (MCP servers and
    // their launchers' children excluded) is local activity: never claim
    // "no local activity" while it runs.
    let in_mcp_tree = |p: &ProcInfo| {
        in_tree(p, &|q| {
            mcp_cmds
                .iter()
                .any(|(_, c)| same_command(c, &q.proc.cmdline))
        })
    };
    let since = last.timestamp().max(0) as u64;
    let local = children
        .iter()
        .filter(|p| p.proc.start_time >= since && !in_mcp_tree(p) && !in_statusline(p))
        .max_by(|a, b| {
            let key = |p: &&&ProcInfo| p.cpu.unwrap_or(-1.0);
            key(a)
                .total_cmp(&key(b))
                .then(a.proc.start_time.cmp(&b.proc.start_time))
        });
    if let Some(p) = local {
        let started = DateTime::from_timestamp(p.proc.start_time as i64, 0).unwrap_or(now);
        return Some(Stall::LocalChild {
            name: p.proc.name.clone(),
            cpu: p.cpu,
            secs: secs_between(now, started),
        });
    }
    Some(Stall::NoLocalActivity { secs: silent })
}

/// The server name as it appears in MCP tool names (`mcp__<name>__tool`):
/// characters other than letters, digits, `_` and `-` become `_`.
fn mcp_tool_prefix(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn write_cpu(f: &mut fmt::Formatter<'_>, cpu: Option<f32>) -> fmt::Result {
    match cpu {
        Some(c) if c < 1.0 => write!(f, "<1% CPU"),
        Some(c) => write!(f, "{}% CPU", c.floor()),
        None => write!(f, "CPU ?"),
    }
}

/// Largest whole unit: `45s`, `8m`, `2h`.
pub fn short_duration(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        _ => format!("{}h", secs / 3600),
    }
}

impl fmt::Display for Stall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stall::Subagent {
                id,
                agent_type,
                last_write_secs,
                stalled,
                waiting,
            } => {
                match last_write_secs {
                    Some(s) => write!(
                        f,
                        "subagent {id} ({agent_type}): last write {} ago",
                        short_duration(*s)
                    )?,
                    None => write!(f, "subagent {id} ({agent_type}): no writes yet")?,
                }
                if *stalled {
                    write!(f, ", also stalled")?;
                    if let Some(w) = waiting {
                        write!(f, ": {w}")?;
                    }
                }
                Ok(())
            }
            Stall::HookOrMcp { what } => write!(f, "{what}"),
            Stall::Tool {
                name,
                summary,
                secs,
                child,
            } => {
                write!(f, "{name}")?;
                if !summary.is_empty() {
                    write!(f, ": {summary}")?;
                }
                write!(f, " ({})", short_duration(*secs))?;
                if let Some(c) = child {
                    write!(f, " \u{b7} child {} ", c.name)?;
                    write_cpu(f, c.cpu)?;
                    if c.idle_input_suspect {
                        write!(f, ", may be waiting for input")?;
                    }
                }
                Ok(())
            }
            Stall::LocalChild { name, cpu, secs } => {
                write!(
                    f,
                    "child {name} running (started after last write, {}) \u{b7} ",
                    short_duration(*secs)
                )?;
                write_cpu(f, *cpu)
            }
            Stall::NoLocalActivity { secs } => write!(
                f,
                "waiting on model/API, no local activity ({})",
                short_duration(*secs)
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procs::Proc;
    use crate::top::snapshot::{Load, TranscriptStatsView};
    use crate::top::transcript::PendingTool;
    use chrono::{Duration as Dur, TimeZone};
    use std::path::PathBuf;

    const TH: Duration = Duration::from_secs(120);

    fn none() -> Configured<'static> {
        Configured {
            hook_cmds: &[],
            mcp_cmds: &[],
            home: Path::new("/h"),
        }
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
    }

    fn row(status: &str, silent_secs: i64, pending: Option<PendingTool>) -> SessionRow {
        SessionRow {
            install_id: "i".into(),
            agent: crate::model::AgentKind::Claude,
            shared_pid: false,
            pid: Some(100),
            tty: None,
            session_id: Some("s".into()),
            name: "n".into(),
            cwd: "/".into(),
            status: Some(status.into()),
            service: false,
            approximate: false,
            transcript_known: true,
            disk: None,
            stats: TranscriptStatsView {
                last_activity: Some(now() - Dur::seconds(silent_secs)),
                pending_tool: pending,
                ..Default::default()
            },
            load: Load::Normal,
            growth_10m: None,
            agents: vec![],
            share_5h: None,
            transcript: None,
            stall: None,
        }
    }

    fn tool(name: &str, summary: &str, ago_secs: i64) -> PendingTool {
        PendingTool {
            name: name.into(),
            summary: summary.into(),
            at: now() - Dur::seconds(ago_secs),
            id: "t1".into(),
        }
    }

    fn agent(id: &str, finished: bool, write_ago: i64) -> AgentRow {
        AgentRow {
            id: id.into(),
            agent_type: "general-purpose".into(),
            description: String::new(),
            background: false,
            finished,
            stats: TranscriptStatsView {
                last_activity: Some(now() - Dur::seconds(write_ago)),
                ..Default::default()
            },
            load: Load::Normal,
            transcript: PathBuf::from("/x"),
            children: vec![],
        }
    }

    fn child(pid: u32, name: &str, cmd: &str, started_ago: i64, cpu: Option<f32>) -> ProcInfo {
        ProcInfo {
            proc: Proc {
                pid,
                ppid: 100,
                name: name.into(),
                cmdline: cmd.into(),
                start_time: (now() - Dur::seconds(started_ago)).timestamp() as u64,
                cwd: None,
                rss: 0,
                stopped: false,
            },
            cpu,
        }
    }

    fn diag(r: &SessionRow, kids: &[ProcInfo]) -> Option<Stall> {
        let refs: Vec<&ProcInfo> = kids.iter().collect();
        diagnose(r, &refs, &[], &[], Path::new("/home/me"), TH, now())
    }

    #[test]
    fn not_busy_no_stall() {
        assert_eq!(diag(&row("idle", 600, None), &[]), None);
    }

    #[test]
    fn recent_write_no_stall() {
        assert_eq!(diag(&row("busy", 119, None), &[]), None);
        assert!(diag(&row("busy", 120, None), &[]).is_some());
    }

    #[test]
    fn agent_tool_reports_subagent() {
        let mut r = row("busy", 300, Some(tool("Agent", "x", 290)));
        r.agents = vec![agent("a95598f5aa", false, 10), agent("old", true, 5)];
        assert_eq!(
            diag(&r, &[]),
            Some(Stall::Subagent {
                id: "a95598f5".into(),
                agent_type: "general-purpose".into(),
                last_write_secs: Some(10),
                stalled: false,
                waiting: None,
            })
        );
        // an unfinished subagent counts without a pending Agent tool; most recent wins
        let mut r = row("busy", 300, Some(tool("Bash", "ls", 290)));
        r.agents = vec![agent("slow", false, 200), agent("fresh", false, 3)];
        match diag(&r, &[]) {
            Some(Stall::Subagent { id, stalled, .. }) => {
                assert_eq!(id, "fresh");
                assert!(!stalled);
            }
            other => panic!("{other:?}"),
        }
        let mut r = row("busy", 300, None);
        r.agents = vec![agent("slow", false, 200)];
        assert!(matches!(
            diag(&r, &[]),
            Some(Stall::Subagent { stalled: true, .. })
        ));
    }

    #[test]
    fn hook_child_busy_reported() {
        let r = row("busy", 300, Some(tool("Bash", "ls", 290)));
        let kids = [
            child(1, "sh", "sh /h/hook.sh --flag", 100, Some(40.0)),
            child(2, "mcpx", "node /m/server.js", 1000, Some(0.0)),
        ];
        let refs: Vec<&ProcInfo> = kids.iter().collect();
        let hooks = vec!["sh /h/hook.sh --flag".to_string()];
        let got = diagnose(&r, &refs, &hooks, &[], Path::new("/home/me"), TH, now());
        assert_eq!(
            got,
            Some(Stall::HookOrMcp {
                what: "hook running: sh /h/hook.sh --flag".into()
            })
        );
        // MCP busy, and the pending call is to that server
        let kids = [child(2, "node", "node /m/server.js", 1000, Some(30.0))];
        let refs: Vec<&ProcInfo> = kids.iter().collect();
        let mcps = vec![("docs".to_string(), "node /m/server.js".to_string())];
        let r_mcp = row("busy", 300, Some(tool("mcp__docs__search", "", 290)));
        assert_eq!(
            diagnose(&r_mcp, &refs, &[], &mcps, Path::new("/home/me"), TH, now()),
            Some(Stall::HookOrMcp {
                what: "MCP docs busy".into()
            })
        );
        // quiet hook child (cpu <= 1%) is not reported
        let kids = [child(1, "sh", "sh /h/hook.sh --flag", 100, Some(0.5))];
        let refs: Vec<&ProcInfo> = kids.iter().collect();
        assert!(matches!(
            diagnose(&r, &refs, &hooks, &[], Path::new("/home/me"), TH, now()),
            Some(Stall::Tool { .. })
        ));
    }

    #[test]
    fn busy_mcp_does_not_hide_another_pending_tool() {
        let kids = [child(2, "node", "node /m/server.js", 1000, Some(30.0))];
        let refs: Vec<&ProcInfo> = kids.iter().collect();
        let mcps = vec![("my docs".to_string(), "node /m/server.js".to_string())];
        let d = |r: &SessionRow| diagnose(r, &refs, &[], &mcps, Path::new("/h"), TH, now());
        let bash = row("busy", 300, Some(tool("Bash", "cargo test", 290)));
        assert!(
            matches!(d(&bash), Some(Stall::Tool { .. })),
            "{:?}",
            d(&bash)
        );
        let other = row("busy", 300, Some(tool("mcp__github__search", "", 290)));
        assert!(matches!(d(&other), Some(Stall::Tool { .. })));
        let own = row("busy", 300, Some(tool("mcp__my_docs__search", "", 290)));
        assert_eq!(
            d(&own),
            Some(Stall::HookOrMcp {
                what: "MCP my docs busy".into()
            })
        );
        let none = row("busy", 300, None);
        assert_eq!(
            d(&none),
            Some(Stall::HookOrMcp {
                what: "MCP my docs busy".into()
            })
        );
    }

    #[test]
    fn hook_run_through_a_shell_is_recognised() {
        let r = row("busy", 300, None);
        let kids = [child(
            1,
            "sh",
            "/bin/sh -c ~/bin/hook.sh --x",
            100,
            Some(20.0),
        )];
        let refs: Vec<&ProcInfo> = kids.iter().collect();
        let hooks = vec!["~/bin/hook.sh --x".to_string()];
        assert_eq!(
            diagnose(&r, &refs, &hooks, &[], Path::new("/Users/me"), TH, now()),
            Some(Stall::HookOrMcp {
                what: "hook running: ~/bin/hook.sh --x".into()
            })
        );
        // The script itself, with the `~` expanded by the shell.
        let kids = [child(
            2,
            "bash",
            "/Users/me/bin/hook.sh --x",
            100,
            Some(20.0),
        )];
        let refs: Vec<&ProcInfo> = kids.iter().collect();
        assert!(matches!(
            diagnose(&r, &refs, &hooks, &[], Path::new("/Users/me"), TH, now()),
            Some(Stall::HookOrMcp { .. })
        ));
    }

    #[test]
    fn child_started_after_last_write_is_local_activity() {
        // Silent for 300 s; a quiet hook-like child started 100 s ago.
        let r = row("busy", 300, None);
        let kids = [
            child(1, "node", "node /m/server.js", 5000, Some(0.0)),
            child(2, "sh", "/bin/sh -c ~/bin/hook.sh", 100, Some(0.5)),
        ];
        assert_eq!(
            diag(&r, &kids),
            Some(Stall::LocalChild {
                name: "sh".into(),
                cpu: Some(0.5),
                secs: 100
            })
        );
        assert_eq!(
            diag(&r, &kids).unwrap().to_string(),
            "child sh running (started after last write, 1m) \u{b7} <1% CPU"
        );
        // Children from before the last write: nothing local.
        assert_eq!(
            diag(&r, &kids[..1]),
            Some(Stall::NoLocalActivity { secs: 300 })
        );
    }

    #[test]
    fn statusline_child_is_not_a_local_cause() {
        let r = row("busy", 300, None);
        let mut wrapped = child(11, "node", "node /u/wrapped-statusline.js", 20, Some(5.0));
        wrapped.proc.ppid = 10;
        let kids = [
            child(
                10,
                "sh",
                "sh -c '/usr/local/bin/agent-gc statusline --install abc'",
                20,
                Some(0.0),
            ),
            wrapped,
        ];
        assert_eq!(diag(&r, &kids), Some(Stall::NoLocalActivity { secs: 300 }));
        // A pending tool's busiest child ignores it too.
        let r = row("busy", 300, Some(tool("Bash", "sleep 9", 250)));
        match diag(&r, &kids) {
            Some(Stall::Tool { child, .. }) => assert_eq!(child, None),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mcp_server_started_after_last_write_is_not_local_activity() {
        let r = row("busy", 300, None);
        let mut launcher = child(1, "npm", "npm exec @a/srv", 100, Some(0.0));
        launcher.proc.ppid = 100;
        let mut server = child(2, "node", "node /cache/srv/index.js", 100, Some(0.0));
        server.proc.ppid = 1;
        let kids = [launcher, server];
        let refs: Vec<&ProcInfo> = kids.iter().collect();
        let mcps = vec![("a".to_string(), "npx -y @a/srv".to_string())];
        assert_eq!(
            diagnose(&r, &refs, &[], &mcps, Path::new("/h"), TH, now()),
            Some(Stall::NoLocalActivity { secs: 300 })
        );
    }

    #[test]
    fn local_child_cpu_texts() {
        let t = |cpu| {
            Stall::LocalChild {
                name: "cargo".into(),
                cpu,
                secs: 45,
            }
            .to_string()
        };
        assert_eq!(
            t(Some(97.4)),
            "child cargo running (started after last write, 45s) \u{b7} 97% CPU"
        );
        assert_eq!(
            t(None),
            "child cargo running (started after last write, 45s) \u{b7} CPU ?"
        );
    }

    #[test]
    fn tool_with_busy_child() {
        let r = row("busy", 300, Some(tool("Bash", "cargo test", 290)));
        let kids = [
            child(1, "cargo", "cargo test", 280, Some(97.0)),
            child(2, "rustc", "rustc", 270, Some(10.0)),
        ];
        match diag(&r, &kids) {
            Some(Stall::Tool {
                name, secs, child, ..
            }) => {
                assert_eq!(name, "Bash");
                assert_eq!(secs, 290);
                assert_eq!(
                    child,
                    Some(ChildInfo {
                        name: "cargo".into(),
                        cpu: Some(97.0),
                        idle_input_suspect: false
                    })
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn idle_child_suspected_after_a_minute() {
        let r = row("busy", 600, Some(tool("Bash", "cargo test", 590)));
        let kids = [child(1, "cargo", "cargo test", 580, Some(0.0))];
        let refs: Vec<&ProcInfo> = kids.iter().collect();
        let mut idle = IdleTracker::default();
        idle.observe(&refs, now() - Dur::seconds(61));
        idle.observe(&refs, now() - Dur::seconds(30));
        idle.observe(&refs, now());
        let got = diagnose_with(&r, &refs, &none(), TH, now(), &idle);
        let Some(Stall::Tool { child: Some(c), .. }) = got else {
            panic!()
        };
        assert!(c.idle_input_suspect);
        // only 30 s of quiet: not yet
        let mut idle = IdleTracker::default();
        idle.observe(&refs, now() - Dur::seconds(30));
        idle.observe(&refs, now());
        let Some(Stall::Tool { child: Some(c), .. }) =
            diagnose_with(&r, &refs, &none(), TH, now(), &idle)
        else {
            panic!()
        };
        assert!(!c.idle_input_suspect);
        // a busy sample resets the timer
        let mut idle = IdleTracker::default();
        idle.observe(&refs, now() - Dur::seconds(90));
        let busy = [child(1, "cargo", "cargo test", 580, Some(50.0))];
        let busy_refs: Vec<&ProcInfo> = busy.iter().collect();
        idle.observe(&busy_refs, now() - Dur::seconds(40));
        idle.observe(&refs, now());
        assert!(!idle.is_suspect(&kids[0], now()));
    }

    #[test]
    fn mcp_children_before_tool_call_ignored() {
        let r = row("busy", 300, Some(tool("Bash", "ls", 100)));
        let kids = [
            child(1, "node", "node a", 5000, Some(0.0)),
            child(2, "node", "node b", 5000, Some(0.0)),
            child(3, "node", "node c", 5000, Some(0.0)),
        ];
        let mut idle = IdleTracker::default();
        let refs: Vec<&ProcInfo> = kids.iter().collect();
        idle.observe(&refs, now() - Dur::seconds(200));
        match diagnose_with(&r, &refs, &none(), TH, now(), &idle) {
            Some(Stall::Tool { child, .. }) => assert_eq!(child, None),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn first_frame_cpu_unknown() {
        let r = row("busy", 300, Some(tool("Bash", "npm run build", 180)));
        let kids = [child(1, "node", "node", 170, None)];
        let s = diag(&r, &kids).unwrap().to_string();
        assert!(s.contains("CPU ?"), "{s}");
        assert!(!s.contains("waiting for input"), "{s}");
    }

    #[test]
    fn nothing_local_is_model_or_api() {
        assert_eq!(
            diag(&row("busy", 360, None), &[]),
            Some(Stall::NoLocalActivity { secs: 360 })
        );
    }

    #[test]
    fn display_texts_exact() {
        let s = Stall::Subagent {
            id: "a95598f5".into(),
            agent_type: "general-purpose".into(),
            last_write_secs: Some(10),
            stalled: false,
            waiting: None,
        };
        assert_eq!(
            s.to_string(),
            "subagent a95598f5 (general-purpose): last write 10s ago"
        );
        let t = Stall::Tool {
            name: "Bash".into(),
            summary: "cargo test --workspace".into(),
            secs: 480,
            child: Some(ChildInfo {
                name: "cargo".into(),
                cpu: Some(0.0),
                idle_input_suspect: true,
            }),
        };
        assert_eq!(
            t.to_string(),
            "Bash: cargo test --workspace (8m) \u{b7} child cargo <1% CPU, may be waiting for input"
        );
        let t = Stall::Tool {
            name: "Bash".into(),
            summary: "npm run build".into(),
            secs: 180,
            child: Some(ChildInfo {
                name: "node".into(),
                cpu: None,
                idle_input_suspect: false,
            }),
        };
        assert_eq!(
            t.to_string(),
            "Bash: npm run build (3m) \u{b7} child node CPU ?"
        );
        let sub = Stall::Subagent {
            id: "a95598f5".into(),
            agent_type: "general-purpose".into(),
            last_write_secs: None,
            stalled: false,
            waiting: None,
        };
        assert_eq!(
            sub.to_string(),
            "subagent a95598f5 (general-purpose): no writes yet"
        );
        let cpu = |c: f32| {
            Stall::Tool {
                name: "Bash".into(),
                summary: String::new(),
                secs: 5,
                child: Some(ChildInfo {
                    name: "x".into(),
                    cpu: Some(c),
                    idle_input_suspect: false,
                }),
            }
            .to_string()
        };
        assert_eq!(cpu(0.7), "Bash (5s) \u{b7} child x <1% CPU");
        assert_eq!(cpu(0.0), "Bash (5s) \u{b7} child x <1% CPU");
        assert_eq!(cpu(97.9), "Bash (5s) \u{b7} child x 97% CPU");
        assert_eq!(
            Stall::NoLocalActivity { secs: 360 }.to_string(),
            "waiting on model/API, no local activity (6m)"
        );
        assert_eq!(
            Stall::HookOrMcp {
                what: "MCP x busy".into()
            }
            .to_string(),
            "MCP x busy"
        );
        assert_eq!(
            Stall::NoLocalActivity { secs: 7300 }.to_string(),
            "waiting on model/API, no local activity (2h)"
        );
    }

    #[test]
    fn old_unfinished_agent_does_not_hide_pending_bash() {
        let mut r = row("busy", 300, Some(tool("Bash", "cargo test", 290)));
        r.agents = vec![agent("old", false, 300 + 3600)];
        let kids = [child(1, "cargo", "cargo test", 280, Some(90.0))];
        assert!(matches!(diag(&r, &kids), Some(Stall::Tool { .. })));
        // an agent written during the silence still wins
        r.agents = vec![agent("live", false, 100)];
        assert!(matches!(diag(&r, &kids), Some(Stall::Subagent { .. })));
    }

    #[test]
    fn stalled_subagent_shows_its_own_pending_tool() {
        let mut r = row("busy", 600, Some(tool("Agent", "x", 590)));
        let mut a = agent("a95598f5", false, 360);
        a.stats.pending_tool = Some(tool("Bash", "cargo test", 360));
        r.agents = vec![a];
        let s = diag(&r, &[]).unwrap().to_string();
        assert_eq!(
            s,
            "subagent a95598f5 (general-purpose): last write 6m ago, also stalled: Bash: cargo test (6m)"
        );
        r.agents = vec![agent("a95598f5", false, 360)];
        let s = diag(&r, &[]).unwrap().to_string();
        assert_eq!(
            s,
            "subagent a95598f5 (general-purpose): last write 6m ago, also stalled: no local activity (6m)"
        );
    }

    #[test]
    fn subagent_without_writes_says_so() {
        let mut r = row("busy", 300, Some(tool("Agent", "x", 290)));
        let mut a = agent("a95598f5", false, 0);
        a.stats.last_activity = None;
        r.agents = vec![a];
        let s = diag(&r, &[]).unwrap().to_string();
        assert_eq!(s, "subagent a95598f5 (general-purpose): no writes yet");
    }
}
