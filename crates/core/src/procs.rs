//! Orphaned helper processes of dead agent sessions, and agent sessions that
//! sit idle for days. Agent processes themselves are never killed automatically.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Result};

use crate::model::{GarbageItem, GarbageKind};
use crate::store::{ProcessRecord, ProcessRegistry};

pub const IDLE_AFTER: Duration = Duration::from_secs(24 * 3600);

#[derive(Clone, Debug, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub cmdline: String,
    pub start_time: u64,
    pub cwd: Option<PathBuf>,
    pub rss: u64,
}

pub trait ProcessTable {
    fn list(&self) -> Vec<Proc>;
}

pub struct SystemProcesses;

impl ProcessTable for SystemProcesses {
    fn list(&self) -> Vec<Proc> {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cmd(UpdateKind::Always)
                .with_cwd(UpdateKind::Always)
                .with_memory(),
        );
        sys.processes()
            .values()
            .map(|p| Proc {
                pid: p.pid().as_u32(),
                ppid: p.parent().map(|x| x.as_u32()).unwrap_or(0),
                name: p.name().to_string_lossy().to_string(),
                cmdline: p
                    .cmd()
                    .iter()
                    .map(|a| a.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" "),
                start_time: p.start_time(),
                cwd: p.cwd().map(Path::to_path_buf),
                rss: p.memory(),
            })
            .collect()
    }
}

/// A coding agent process (Claude Code CLI).
pub fn is_agent(p: &Proc) -> bool {
    let argv0 = p.cmdline.split_whitespace().next().unwrap_or("");
    let base = Path::new(argv0)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    base == "claude" || p.name == "claude" || p.cmdline.contains("@anthropic-ai/claude-code")
}

/// Remember the direct children of a live agent; forget records whose process is gone.
pub fn update_registry(t: &[Proc], reg: &mut ProcessRegistry) {
    reg.children.retain(|pid, rec| {
        t.iter()
            .any(|p| p.pid == *pid && p.start_time == rec.start_time)
    });
    for p in t.iter().filter(|p| !is_agent(p)) {
        // Direct children only: MCP servers and hooks. Anything further down
        // (a dev server started through the agent's shell) belongs to the user.
        let parent_is_agent = t.iter().any(|x| x.pid == p.ppid && is_agent(x));
        if let Some(agent) = agent_ancestor(t, p).filter(|_| parent_is_agent) {
            reg.children.entry(p.pid).or_insert_with(|| ProcessRecord {
                cmdline: p.cmdline.clone(),
                start_time: p.start_time,
                parent_agent_pid: agent,
            });
        }
    }
}

fn agent_ancestor(t: &[Proc], p: &Proc) -> Option<u32> {
    let mut current = p.ppid;
    for _ in 0..32 {
        let parent = t.iter().find(|x| x.pid == current)?;
        if is_agent(parent) {
            return Some(parent.pid);
        }
        if parent.ppid == parent.pid || parent.ppid == 0 {
            return None;
        }
        current = parent.ppid;
    }
    None
}

/// Re-parented to init/launchd, or to a systemd user subreaper on Linux.
fn is_orphaned(t: &[Proc], p: &Proc) -> bool {
    if p.ppid <= 1 {
        return true;
    }
    match t.iter().find(|x| x.pid == p.ppid) {
        None => true,
        Some(parent) => parent.name == "systemd" || parent.name == "launchd",
    }
}

/// Helpers left running after their agent died.
pub fn orphans(t: &[Proc], reg: &ProcessRegistry, mcp_commands: &[String]) -> Vec<GarbageItem> {
    t.iter()
        .filter(|p| !is_agent(p) && is_orphaned(t, p))
        .filter(|p| {
            reg.children
                .get(&p.pid)
                .is_some_and(|r| r.start_time == p.start_time)
                || mcp_commands.iter().any(|c| c.trim() == p.cmdline.trim())
        })
        .map(|p| GarbageItem {
            kind: GarbageKind::OrphanProcess,
            id: format!("{}:{}", p.pid, p.start_time),
            label: format!("orphaned helper · {}", shorten(&p.cmdline)),
            bytes: p.rss,
            auto: true,
        })
        .collect()
}

fn shorten(s: &str) -> String {
    if s.chars().count() <= 80 {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(80).collect::<String>())
    }
}

/// Agent sessions whose transcript has not been written for `IDLE_AFTER`.
pub fn idle_sessions(
    t: &[Proc],
    last_write: impl Fn(&Proc) -> Option<SystemTime>,
    now: SystemTime,
) -> Vec<GarbageItem> {
    t.iter()
        .filter(|p| is_agent(p) && !p.cmdline.contains("--output-format"))
        .filter_map(|p| {
            let idle = now.duration_since(last_write(p)?).ok()?;
            (idle >= IDLE_AFTER).then(|| {
                let place = p
                    .cwd
                    .as_ref()
                    .map(|c| c.display().to_string())
                    .unwrap_or_else(|| "?".into());
                GarbageItem {
                    kind: GarbageKind::IdleSession,
                    id: format!("{}:{}", p.pid, p.start_time),
                    label: format!("claude in {place} · idle {} d", idle.as_secs() / 86400),
                    bytes: p.rss,
                    auto: false,
                }
            })
        })
        .collect()
}

/// Stop a process, but only if it is still the one we saw (pid reuse guard).
pub fn terminate(t: &dyn ProcessTable, pid: u32, start_time: u64) -> Result<()> {
    match t.list().into_iter().find(|p| p.pid == pid) {
        Some(p) if p.start_time == start_time => {}
        Some(_) => bail!("process {pid} is no longer the one that was found"),
        None => return Ok(()),
    }
    let pid = pid as libc::pid_t;
    unsafe { libc::kill(pid, libc::SIGTERM) };
    for _ in 0..25 {
        std::thread::sleep(Duration::from_millis(200));
        if t.list().iter().all(|p| p.pid as libc::pid_t != pid) {
            return Ok(());
        }
    }
    unsafe { libc::kill(pid, libc::SIGKILL) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, ppid: u32, cmd: &str, start: u64) -> Proc {
        let name = cmd
            .split_whitespace()
            .next()
            .map(|a| {
                Path::new(a)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            })
            .unwrap_or_default();
        Proc {
            pid,
            ppid,
            name,
            cmdline: cmd.into(),
            start_time: start,
            cwd: None,
            rss: 1000,
        }
    }

    #[test]
    fn child_of_dead_agent_is_orphan() {
        let mut reg = ProcessRegistry::default();
        let alive = [
            p(100, 50, "/opt/homebrew/bin/claude", 1),
            p(101, 100, "node /x/serena-mcp", 2),
            p(102, 101, "python serena", 3),
        ];
        update_registry(&alive, &mut reg);
        // Only direct children (MCP servers, hooks) are remembered: a dev
        // server the agent started through a shell is the user's to keep.
        assert_eq!(reg.children.keys().collect::<Vec<_>>(), [&101]);
        // The agent exits; its helpers are re-parented to launchd.
        let after = [
            p(101, 1, "node /x/serena-mcp", 2),
            p(102, 101, "python serena", 3),
        ];
        update_registry(&after, &mut reg);
        let items = orphans(&after, &reg, &[]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, GarbageKind::OrphanProcess);
        assert_eq!(items[0].id, "101:2");
        assert!(items[0].auto);
    }

    #[test]
    fn configured_mcp_command_orphan_is_found_without_registry() {
        let t = [p(200, 1, "npx -y @bitbonsai/mcpvault /vault", 9)];
        let items = orphans(
            &t,
            &ProcessRegistry::default(),
            &["npx -y @bitbonsai/mcpvault /vault".to_string()],
        );
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn unrelated_orphan_is_ignored() {
        let t = [
            p(300, 1, "node /Users/me/my-own-server.js", 5),
            p(301, 1, "python -m http.server", 6),
        ];
        assert!(orphans(
            &t,
            &ProcessRegistry::default(),
            &["npx -y something".to_string()]
        )
        .is_empty());
    }

    #[test]
    fn pid_reuse_is_ignored() {
        let mut reg = ProcessRegistry::default();
        reg.children.insert(
            400,
            ProcessRecord {
                cmdline: "node mcp".into(),
                start_time: 10,
                parent_agent_pid: 99,
            },
        );
        let t = [p(400, 1, "node mcp", 11)];
        assert!(orphans(&t, &reg, &[]).is_empty());
    }

    #[test]
    fn agent_process_is_never_orphan() {
        let mut reg = ProcessRegistry::default();
        reg.children.insert(
            500,
            ProcessRecord {
                cmdline: "claude".into(),
                start_time: 1,
                parent_agent_pid: 99,
            },
        );
        let t = [
            p(500, 1, "claude", 1),
            p(
                501,
                1,
                "node /usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js",
                1,
            ),
        ];
        assert!(is_agent(&t[0]) && is_agent(&t[1]));
        assert!(orphans(&t, &reg, &["claude".to_string()]).is_empty());
    }

    #[test]
    fn idle_after_24h_is_flagged_not_auto() {
        let now = SystemTime::now();
        let mut idle = p(600, 10, "claude", 1);
        idle.cwd = Some(PathBuf::from("/work/old"));
        let mut busy = p(601, 10, "claude", 2);
        busy.cwd = Some(PathBuf::from("/work/new"));
        let t = [idle, busy, p(602, 10, "node other", 3)];
        let items = idle_sessions(
            &t,
            |p| {
                Some(if p.pid == 600 {
                    now - Duration::from_secs(30 * 3600)
                } else {
                    now - Duration::from_secs(60)
                })
            },
            now,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, GarbageKind::IdleSession);
        assert_eq!(items[0].id, "600:1");
        assert!(!items[0].auto);
        assert!(items[0].label.contains("/work/old"), "{}", items[0].label);
    }

    #[test]
    fn terminate_refuses_pid_reuse() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let real = SystemProcesses
            .list()
            .into_iter()
            .find(|p| p.pid == pid)
            .unwrap();
        assert!(terminate(&SystemProcesses, pid, real.start_time + 1000).is_err());
        assert!(
            child.try_wait().unwrap().is_none(),
            "killed the wrong process"
        );
        terminate(&SystemProcesses, pid, real.start_time).unwrap();
        assert!(child.wait().is_ok());
    }
}
