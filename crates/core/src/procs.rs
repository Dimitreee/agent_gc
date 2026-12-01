//! Orphaned helper processes of dead agent sessions, and agent sessions that
//! sit idle for days. Agent processes themselves are never killed automatically.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Result};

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
    /// Suspended (SIGSTOP); Agent GC's quarantine for processes.
    pub stopped: bool,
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
                stopped: p.status() == sysinfo::ProcessStatus::Stop,
            })
            .collect()
    }
}

/// A coding agent process (Claude Code or Codex CLI).
pub fn is_agent(p: &Proc) -> bool {
    let argv0 = p.cmdline.split_whitespace().next().unwrap_or("");
    let base = Path::new(argv0)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    base == "claude"
        || p.name == "claude"
        || p.cmdline.contains("@anthropic-ai/claude-code")
        || base == "codex"
        || p.name == "codex"
        || p.cmdline.contains("@openai/codex")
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
pub(crate) fn is_orphaned(t: &[Proc], p: &Proc) -> bool {
    if p.ppid <= 1 {
        return true;
    }
    match t.iter().find(|x| x.pid == p.ppid) {
        None => true,
        Some(parent) => parent.name == "systemd" || parent.name == "launchd",
    }
}

/// Send `sig` to one process, never to a group or to something that would
/// take the system or Agent GC itself down: pid 0 and negative pids address
/// process groups, 1 is init/launchd, and our own process, parent and group
/// leader are off limits. Returns whether the signal was sent.
pub fn signal(pid: u32, sig: libc::c_int) -> bool {
    let Ok(p) = libc::pid_t::try_from(pid) else {
        return false;
    };
    let forbidden = unsafe { [libc::getpid(), libc::getppid(), libc::getpgrp()] };
    if p <= 1 || forbidden.contains(&p) {
        return false;
    }
    unsafe { libc::kill(p, sig) == 0 }
}

/// Stop a process, but only if it is still the one we saw (pid reuse guard).
pub fn terminate(t: &dyn ProcessTable, pid: u32, start_time: u64) -> Result<()> {
    match t.list().into_iter().find(|p| p.pid == pid) {
        Some(p) if p.start_time == start_time => {}
        Some(_) => bail!("process {pid} is no longer the one that was found"),
        None => return Ok(()),
    }
    if !signal(pid, libc::SIGTERM) {
        bail!("process {pid} cannot be signalled");
    }
    for _ in 0..25 {
        std::thread::sleep(Duration::from_millis(200));
        if t.list().iter().all(|p| p.pid != pid) {
            return Ok(());
        }
    }
    signal(pid, libc::SIGKILL);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_refuses_dangerous_targets() {
        let me = std::process::id();
        for pid in [0, 1, u32::MAX, me, unsafe { libc::getppid() } as u32] {
            assert!(!signal(pid, 0), "signalled {pid}");
        }
        let child = crate::testchild::sleep();
        assert!(signal(child.id(), 0));
    }

    #[test]
    fn terminate_refuses_pid_reuse() {
        let mut child = crate::testchild::sleep();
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
