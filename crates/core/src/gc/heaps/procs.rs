//! Processes: helpers left running after their agent died, and agent
//! sessions idle for a day (shown, never ended automatically).

use std::fs;
use std::path::Path;
use std::time::SystemTime;

use anyhow::{bail, Context, Result};

use crate::gc::graveyard::TTL_PROCESS;
use crate::gc::{Anchor, Freed, Generation, Heap, Intrinsic, Object, Policy, ReclaimEnv, Snapshot};
use crate::model::{GarbageKind, Installation};
use crate::procs::{ancestors, is_agent, is_mcp, is_orphaned, Proc, IDLE_AFTER};
use crate::store::JournalEntry;

fn shorten(s: &str) -> String {
    if s.chars().count() <= 80 {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(80).collect::<String>())
    }
}

fn find<'a>(snap: &'a Snapshot, id: &str) -> Option<&'a Proc> {
    snap.procs
        .iter()
        .find(|p| format!("{}:{}", p.pid, p.start_time) == id)
}

fn process(kind: GarbageKind, p: &Proc, label: String, last_touch: Option<SystemTime>) -> Object {
    Object {
        kind,
        id: format!("{}:{}", p.pid, p.start_time),
        label,
        bytes: p.rss,
        last_touch,
        anchors: vec![Anchor::Process {
            pid: p.pid,
            start_time: p.start_time,
        }],
        intrinsic: Intrinsic::Garbage,
    }
}

/// Helpers of a dead agent. A process is one when no agent is among its
/// ancestors any more and either it was recorded while its agent lived (pid
/// and start time), or it or an ancestor runs a configured MCP command and
/// was re-parented to init/launchd/systemd. Agent processes themselves are
/// never objects here. Each process is its own object, suspended and later
/// ended on its own: never a process group, which may hold processes that
/// are not ours.
pub struct OrphanHeap;

impl OrphanHeap {
    fn object(snap: &Snapshot, p: &Proc) -> Option<Object> {
        // Never system processes, nor ones whose command line cannot be read
        // (an empty line would match an empty configured command).
        if p.pid <= 1 || p.cmdline.trim().is_empty() || is_agent(p) || is_tool_shell(p) {
            return None;
        }
        let id = format!("{}:{}", p.pid, p.start_time);
        if snap.held.contains(&id) {
            return None;
        }
        let chain = ancestors(&snap.procs, p);
        if chain.iter().any(|a| is_agent(a)) {
            return None;
        }
        let recorded = snap
            .registry
            .children
            .get(&p.pid)
            .is_some_and(|r| r.start_time == p.start_time);
        let launched = std::iter::once(p)
            .chain(chain.iter().copied())
            .any(|q| is_mcp(q, &snap.mcp_commands) && is_orphaned(&snap.procs, q));
        (recorded || launched).then(|| {
            process(
                GarbageKind::OrphanProcess,
                p,
                format!("orphaned helper · {}", shorten(&p.cmdline)),
                None,
            )
        })
    }
}

/// A shell Claude Code's Bash tool started (`zsh -c source …/shell-snapshots/
/// snapshot-… && eval '…'`): it runs the user's own command, a dev server
/// say, which must outlive a crashed agent rather than be frozen with it.
fn is_tool_shell(p: &Proc) -> bool {
    p.cmdline.contains("/shell-snapshots/snapshot-")
}

impl Heap for OrphanHeap {
    fn kind(&self) -> GarbageKind {
        GarbageKind::OrphanProcess
    }
    fn generation(&self) -> Generation {
        Generation::Young
    }
    fn policy(&self) -> Policy {
        Policy::new(std::time::Duration::ZERO)
    }
    fn enumerate(&self, snap: &Snapshot) -> Vec<Object> {
        snap.procs
            .iter()
            .filter_map(|p| Self::object(snap, p))
            .collect()
    }
    fn refresh(&self, obj: &Object, snap: &Snapshot) -> Option<Object> {
        Self::object(snap, find(snap, &obj.id)?)
    }
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<Freed> {
        let (pid, start) = obj.id.split_once(':').context("bad process id")?;
        env.graveyard.put_process(
            pid.parse()?,
            start.parse()?,
            &obj.label,
            obj.bytes,
            TTL_PROCESS,
        )?;
        // Everything needed to tell later what this was and why it was taken.
        let detail = find(env.snap, &obj.id).map(|p| {
            let why = match env.snap.registry.children.get(&p.pid) {
                Some(r) if r.start_time == p.start_time => {
                    format!("helper of agent pid {} (gone)", r.parent_agent_pid)
                }
                _ => "runs a configured MCP command, re-parented".to_string(),
            };
            let cwd = p
                .cwd
                .as_ref()
                .map(|c| format!(" · cwd {}", c.display()))
                .unwrap_or_default();
            format!("{why} · ppid {}{cwd} · {}", p.ppid, p.cmdline)
        });
        env.store.journal(
            &JournalEntry::new("stop", obj.id.as_str())
                .bytes(obj.bytes)
                .label(obj.label.as_str())
                .detail(detail.unwrap_or_default()),
        )?;
        Ok(Freed::held(0))
    }
}

/// Interactive agent sessions whose transcript has not been written for a day.
pub struct IdleSessionHeap {
    /// Newest transcript write for a working directory.
    pub last_write: fn(&[Installation], &Path) -> Option<SystemTime>,
}

impl Default for IdleSessionHeap {
    fn default() -> Self {
        IdleSessionHeap { last_write }
    }
}

impl IdleSessionHeap {
    fn object(&self, snap: &Snapshot, p: &Proc) -> Option<Object> {
        if !is_agent(p) || p.cmdline.contains("--output-format") {
            return None;
        }
        let last = p
            .cwd
            .as_deref()
            .and_then(|c| (self.last_write)(&snap.installs, c));
        let place = p
            .cwd
            .as_ref()
            .map(|c| c.display().to_string())
            .unwrap_or_else(|| "?".into());
        let days = last
            .and_then(|t| snap.taken_at.duration_since(t).ok())
            .map_or(0, |d| d.as_secs() / 86400);
        Some(process(
            GarbageKind::IdleSession,
            p,
            format!("claude in {place} · idle {days} d"),
            last,
        ))
    }
}

impl Heap for IdleSessionHeap {
    fn kind(&self) -> GarbageKind {
        GarbageKind::IdleSession
    }
    fn generation(&self) -> Generation {
        Generation::Young
    }
    fn policy(&self) -> Policy {
        Policy {
            auto: false,
            ..Policy::new(IDLE_AFTER)
        }
    }
    fn enumerate(&self, snap: &Snapshot) -> Vec<Object> {
        snap.procs
            .iter()
            .filter_map(|p| self.object(snap, p))
            .collect()
    }
    fn refresh(&self, obj: &Object, snap: &Snapshot) -> Option<Object> {
        self.object(snap, find(snap, &obj.id)?)
    }
    fn reclaim(&self, _: &Object, _: &ReclaimEnv) -> Result<Freed> {
        bail!("sessions are ended by hand")
    }
}

/// Newest transcript write for a working directory, across installations.
/// Claude Code names project dirs after the path with every non-alphanumeric
/// character replaced by '-'.
pub fn last_write(installs: &[Installation], cwd: &Path) -> Option<SystemTime> {
    let name: String = cwd
        .display()
        .to_string()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    installs
        .iter()
        .filter_map(|i| fs::read_dir(i.config_dir.join("projects").join(&name)).ok())
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::testkit::garbage_of;
    use crate::procs::update_registry;
    use crate::store::{ProcessRecord, ProcessRegistry};
    use std::path::PathBuf;
    use std::time::Duration;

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
            stopped: false,
        }
    }

    #[test]
    fn bash_tool_shell_of_a_dead_agent_is_left_alone() {
        let shell = "/bin/zsh -c source /h/.claude/shell-snapshots/snapshot-zsh-1-x.sh && eval 'npm run dev'";
        let t = vec![p(50, 1, shell, 7)];
        let mut reg = ProcessRegistry::default();
        reg.children.insert(
            50,
            ProcessRecord {
                cmdline: shell.into(),
                start_time: 7,
                parent_agent_pid: 10,
            },
        );
        assert!(orphans(&t, &reg, &[]).is_empty());
    }

    fn snap(t: &[Proc], reg: &ProcessRegistry, mcp: &[String]) -> Snapshot {
        let mut s = Snapshot::empty(SystemTime::now());
        s.set_procs(t.to_vec());
        s.registry = reg.clone();
        s.mcp_commands = mcp.to_vec();
        s
    }

    fn orphans(
        t: &[Proc],
        reg: &ProcessRegistry,
        mcp: &[String],
    ) -> Vec<crate::model::GarbageItem> {
        garbage_of(OrphanHeap, snap(t, reg, mcp))
    }

    #[test]
    fn child_of_dead_agent_is_orphan() {
        let mut reg = ProcessRegistry::default();
        let alive = [
            p(100, 50, "/opt/homebrew/bin/claude", 1),
            p(101, 100, "node /x/serena-mcp", 2),
            p(102, 101, "python serena", 3),
        ];
        update_registry(&alive, &mut reg, &[]);
        // Only direct children (MCP servers, hooks) are remembered: a dev
        // server the agent started through a shell is the user's to keep.
        assert_eq!(reg.children.keys().collect::<Vec<_>>(), [&101]);
        // The agent exits; its helpers are re-parented to launchd.
        let after = [
            p(101, 1, "node /x/serena-mcp", 2),
            p(102, 101, "python serena", 3),
        ];
        update_registry(&after, &mut reg, &[]);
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
    fn system_and_unreadable_processes_are_never_orphans() {
        let mut reg = ProcessRegistry::default();
        for pid in [0, 1, 300] {
            reg.children.insert(
                pid,
                ProcessRecord {
                    cmdline: String::new(),
                    start_time: 0,
                    parent_agent_pid: 99,
                },
            );
        }
        let t = [p(0, 0, "", 0), p(1, 0, "", 0), p(300, 1, "", 0)];
        assert!(orphans(&t, &reg, &[String::new()]).is_empty());
    }

    #[test]
    fn quarantined_or_spared_orphan_is_not_taken_again() {
        let t = [p(200, 1, "npx -y @bitbonsai/mcpvault /vault", 9)];
        let mcp = ["npx -y @bitbonsai/mcpvault /vault".to_string()];
        let mut s = snap(&t, &ProcessRegistry::default(), &mcp);
        s.held.insert("200:9".into());
        assert!(garbage_of(OrphanHeap, s).is_empty());
    }

    /// npx: the agent starts `npm exec pkg`, which starts the real server.
    fn npx_tree(agent_alive: bool) -> Vec<Proc> {
        let mut t = vec![
            p(201, 100, "npm exec @scope/srv /vault", 2),
            p(
                202,
                201,
                "node /Users/me/.npm/_npx/ab12/node_modules/.bin/srv /vault",
                3,
            ),
            // The agent's Bash tool: what runs under it belongs to the user.
            p(203, 100, "/bin/zsh -c npm run dev", 4),
            p(204, 203, "node /code/app/node_modules/.bin/vite", 5),
        ];
        if agent_alive {
            t.insert(0, p(100, 50, "/opt/homebrew/bin/claude", 1));
        } else {
            for x in &mut t {
                if x.ppid == 100 {
                    x.ppid = 1;
                }
            }
        }
        t
    }

    #[test]
    fn npx_server_grandchild_is_collected_but_not_a_shells_child() {
        let mcp = ["npx -y @scope/srv /vault".to_string()];
        let mut reg = ProcessRegistry::default();
        update_registry(&npx_tree(true), &mut reg, &mcp);
        let mut known: Vec<_> = reg.children.keys().copied().collect();
        known.sort();
        assert_eq!(
            known,
            [201, 202, 203],
            "the server subtree, and the shell itself"
        );
        let after = npx_tree(false);
        update_registry(&after, &mut reg, &mcp);
        let mut ids: Vec<_> = orphans(&after, &reg, &[])
            .into_iter()
            .map(|i| i.id)
            .collect();
        ids.sort();
        // The wrapper and the real server; the dev server stays the user's.
        assert_eq!(ids, ["201:2", "202:3", "203:4"]);
    }

    #[test]
    fn npx_server_whose_wrapper_already_exited_is_collected() {
        let mcp = ["npx -y @scope/srv /vault".to_string()];
        let mut reg = ProcessRegistry::default();
        update_registry(&npx_tree(true), &mut reg, &mcp);
        // The wrapper exits with the agent; the server is re-parented to launchd.
        let after = [p(
            202,
            1,
            "node /Users/me/.npm/_npx/ab12/node_modules/.bin/srv /vault",
            3,
        )];
        update_registry(&after, &mut reg, &mcp);
        let ids: Vec<_> = orphans(&after, &reg, &[])
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, ["202:3"]);
    }

    #[test]
    fn server_under_an_orphaned_configured_launcher_is_collected_without_registry() {
        // Agent GC was not running while the agent lived: nothing recorded.
        let t = npx_tree(false);
        let mcp = ["npx -y @scope/srv /vault".to_string()];
        let mut ids: Vec<_> = orphans(&t, &ProcessRegistry::default(), &mcp)
            .into_iter()
            .map(|i| i.id)
            .collect();
        ids.sort();
        assert_eq!(ids, ["201:2", "202:3"]);
    }

    #[test]
    fn recorded_server_under_a_live_agent_is_kept() {
        let mcp = ["npx -y @scope/srv /vault".to_string()];
        let t = npx_tree(true);
        let mut reg = ProcessRegistry::default();
        update_registry(&t, &mut reg, &mcp);
        assert!(orphans(&t, &reg, &mcp).is_empty());
    }

    #[test]
    fn idle_after_24h_is_flagged_not_auto() {
        let mut idle = p(600, 10, "claude", 1);
        idle.cwd = Some(PathBuf::from("/work/old"));
        let mut busy = p(601, 10, "claude", 2);
        busy.cwd = Some(PathBuf::from("/work/new"));
        let t = [idle, busy, p(602, 10, "node other", 3)];
        fn fake(_: &[Installation], cwd: &Path) -> Option<SystemTime> {
            Some(if cwd == Path::new("/work/old") {
                SystemTime::now() - Duration::from_secs(30 * 3600)
            } else {
                SystemTime::now() - Duration::from_secs(60)
            })
        }
        let items = garbage_of(
            IdleSessionHeap { last_write: fake },
            snap(&t, &ProcessRegistry::default(), &[]),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, GarbageKind::IdleSession);
        assert_eq!(items[0].id, "600:1");
        assert!(!items[0].auto);
        assert!(items[0].label.contains("/work/old"), "{}", items[0].label);
    }
}
