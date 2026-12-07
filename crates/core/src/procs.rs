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
    /// The same table without working directories and memory, for callers
    /// that only need the tree and command lines: reading every process's
    /// cwd is the expensive part on macOS.
    fn list_light(&self) -> Vec<Proc> {
        self.list()
    }
    /// Whether this exact process (pid and start time) still runs.
    fn alive(&self, pid: u32, start_time: u64) -> bool {
        self.list()
            .iter()
            .any(|p| p.pid == pid && p.start_time == start_time)
    }
}

pub struct SystemProcesses;

impl ProcessTable for SystemProcesses {
    fn list(&self) -> Vec<Proc> {
        use sysinfo::System;
        let mut sys = System::new();
        refresh(&mut sys, false);
        sys.processes().values().map(to_proc).collect()
    }
    fn list_light(&self) -> Vec<Proc> {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
        );
        sys.processes().values().map(to_proc).collect()
    }
    fn alive(&self, pid: u32, start_time: u64) -> bool {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
        let mut sys = System::new();
        let p = Pid::from_u32(pid);
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[p]),
            true,
            ProcessRefreshKind::nothing(),
        );
        // A zombie has ended; it only waits for its parent to reap it.
        sys.process(p).is_some_and(|x| {
            x.start_time() == start_time && x.status() != sysinfo::ProcessStatus::Zombie
        })
    }
}

fn refresh(sys: &mut sysinfo::System, cpu: bool) {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, UpdateKind};
    let mut kind = ProcessRefreshKind::nothing()
        .with_cmd(UpdateKind::Always)
        .with_cwd(UpdateKind::Always)
        .with_memory();
    if cpu {
        kind = kind.with_cpu();
    }
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
}

fn to_proc(p: &sysinfo::Process) -> Proc {
    Proc {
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
    }
}

/// A process plus its CPU usage (percent of one core).
#[derive(Clone, Debug, PartialEq)]
pub struct ProcInfo {
    pub proc: Proc,
    /// `None` until a second sample of that pid.
    pub cpu: Option<f32>,
}

/// Keeps one `sysinfo::System` alive so CPU usage can be measured between samples.
pub struct ProcSampler {
    sys: sysinfo::System,
    /// pid -> start_time of every process seen by an earlier sample.
    seen: std::collections::HashMap<u32, u64>,
}

impl Default for ProcSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcSampler {
    pub fn new() -> Self {
        ProcSampler {
            sys: sysinfo::System::new(),
            seen: std::collections::HashMap::new(),
        }
    }

    pub fn sample(&mut self) -> Vec<ProcInfo> {
        refresh(&mut self.sys, true);
        let out: Vec<ProcInfo> = self
            .sys
            .processes()
            .values()
            .map(|p| {
                let proc = to_proc(p);
                let known = self.seen.get(&proc.pid) == Some(&proc.start_time);
                ProcInfo {
                    cpu: known.then(|| p.cpu_usage()),
                    proc,
                }
            })
            .collect();
        self.seen = out
            .iter()
            .map(|i| (i.proc.pid, i.proc.start_time))
            .collect();
        out
    }
}

/// Children, grandchildren, … of `root` (not `root` itself).
pub fn descendants(all: &[ProcInfo], root: u32) -> Vec<&ProcInfo> {
    let mut out: Vec<&ProcInfo> = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for p in all.iter().filter(|p| p.proc.ppid == parent) {
            if p.proc.pid != root && !out.iter().any(|o| o.proc.pid == p.proc.pid) {
                out.push(p);
                frontier.push(p.proc.pid);
            }
        }
    }
    out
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

/// Remember the helpers of a live agent; forget records whose process is gone.
///
/// Recorded are the agent's direct children (MCP servers, hooks) and, under a
/// direct child that runs a configured MCP command, its whole subtree: a
/// server started through `npx` or `uvx` is the launcher's child, the agent's
/// grandchild. Anything under another child (a dev server started through the
/// agent's shell) belongs to the user.
pub fn update_registry(t: &[Proc], reg: &mut ProcessRegistry, mcp: &[String]) {
    reg.children.retain(|pid, rec| {
        t.iter()
            .any(|p| p.pid == *pid && p.start_time == rec.start_time)
    });
    for p in t.iter().filter(|p| !is_agent(p)) {
        let chain = ancestors(t, p);
        let Some(at) = chain.iter().position(|a| is_agent(a)) else {
            continue;
        };
        // The agent's direct child on the way down to `p`.
        let top = if at == 0 { p } else { chain[at - 1] };
        if at == 0 || is_mcp(top, mcp) {
            reg.children.entry(p.pid).or_insert_with(|| ProcessRecord {
                cmdline: p.cmdline.clone(),
                start_time: p.start_time,
                parent_agent_pid: chain[at].pid,
            });
        }
    }
}

/// Parent, grandparent, … of `p`, nearest first, up to init.
pub(crate) fn ancestors<'a>(t: &'a [Proc], p: &Proc) -> Vec<&'a Proc> {
    let mut out: Vec<&Proc> = Vec::new();
    let mut current = p.ppid;
    while out.len() < 64 && current > 0 && current != p.pid {
        let Some(parent) = t.iter().find(|x| x.pid == current) else {
            break;
        };
        if out.iter().any(|x| x.pid == parent.pid) {
            break;
        }
        out.push(parent);
        if parent.ppid == parent.pid {
            break;
        }
        current = parent.ppid;
    }
    out
}

/// Whether `p` runs one of the configured MCP commands.
pub(crate) fn is_mcp(p: &Proc, mcp: &[String]) -> bool {
    mcp.iter().any(|c| same_command(c, &p.cmdline))
}

/// A configured command and a process command line are the same program:
/// equal, or the same package run by a launcher whose process line differs
/// from its config line (`npx -y X` runs as `npm exec X`, `uvx X` as
/// `uv tool uvx X`).
pub fn same_command(config: &str, process: &str) -> bool {
    let (c, p) = (config.trim(), process.trim());
    if c.is_empty() {
        return false;
    }
    c == p || launched(c).is_some_and(|k| launched(p) == Some(k))
}

/// A process runs a configured hook command: the same program
/// ([`same_command`]), or a shell (`sh`, `bash`, `zsh`, `dash`) started as
/// `<shell> -c <hook>`, which is how hooks are launched. A leading `~` in the
/// configured text also matches its expansion to `home`.
pub fn runs_hook(config: &str, process: &str, home: &Path) -> bool {
    let c = config.trim();
    if c.is_empty() {
        return false;
    }
    let mut forms = vec![c.to_string()];
    if c == "~" || c.starts_with("~/") {
        forms.push(format!("{}{}", home.display(), &c[1..]));
    }
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let tok: Vec<&str> = process.split_whitespace().collect();
    let shell_arg = match tok.as_slice() {
        [sh, flag, rest @ ..]
            if *flag == "-c"
                && !rest.is_empty()
                && Path::new(sh).file_name().is_some_and(|n| {
                    matches!(n.to_str(), Some("sh" | "bash" | "zsh" | "dash"))
                }) =>
        {
            Some(rest.join(" "))
        }
        _ => None,
    };
    forms
        .iter()
        .any(|f| same_command(f, process) || shell_arg.as_deref().is_some_and(|a| a == norm(f)))
}

/// Splits a command line on whitespace, honouring single and double quotes.
fn shell_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                any = true;
            }
            None if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            None => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A process command line is one of agent-gc's own status line runs:
/// `<dir>/agent-gc statusline --install <id> [--data-dir …]`, directly or as
/// the argument of `sh|bash|zsh|dash -c`. Claude Code runs these itself every
/// 30 s when `limits` is on.
pub fn is_agent_gc_statusline(cmdline: &str) -> bool {
    let is_exe = |t: &str| Path::new(t).file_name().is_some_and(|n| n == "agent-gc");
    let check = |tok: &[String]| {
        tok.first().is_some_and(|t| is_exe(t))
            && tok.iter().any(|t| t == "statusline")
            && tok.iter().any(|t| t == "--install")
    };
    let tok = shell_words(cmdline);
    if check(&tok) {
        return true;
    }
    match tok.as_slice() {
        [sh, flag, rest @ ..]
            if flag == "-c"
                && !rest.is_empty()
                && Path::new(sh).file_name().is_some_and(|n| {
                    matches!(n.to_str(), Some("sh" | "bash" | "zsh" | "dash"))
                }) =>
        {
            // The command string is one argument when the line kept its
            // quoting, or several when the process list joined them.
            check(&shell_words(&rest.join(" ")))
        }
        _ => false,
    }
}

/// `family:package args` for a command run through a package launcher.
fn launched(cmd: &str) -> Option<String> {
    let mut tok: Vec<&str> = cmd.split_whitespace().collect();
    let base = |s: &str| {
        Path::new(s)
            .file_name()
            .map(|n| n.to_string_lossy().trim_end_matches(".js").to_string())
            .unwrap_or_default()
    };
    // `node /path/to/npx …` before npm renames its process.
    if tok.len() > 1 && matches!(base(tok[0]).as_str(), "node" | "nodejs") {
        tok.remove(0);
    }
    let (family, skip) = match base(tok.first()?).as_str() {
        "npx" | "npx-cli" => ("npm", 1),
        "npm" | "npm-cli" if matches!(tok.get(1), Some(&"exec") | Some(&"x")) => ("npm", 2),
        "uvx" => ("uv", 1),
        "uv" if tok.get(1) == Some(&"tool")
            && matches!(tok.get(2), Some(&"run") | Some(&"uvx")) =>
        {
            ("uv", 3)
        }
        _ => return None,
    };
    let rest: Vec<&str> = tok[skip..]
        .iter()
        .copied()
        .skip_while(|a| matches!(*a, "-y" | "--yes" | "--"))
        .collect();
    (!rest.is_empty()).then(|| format!("{family}:{}", rest.join(" ")))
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
/// The answer says how it ended, for the journal.
pub fn terminate(t: &dyn ProcessTable, pid: u32, start_time: u64) -> Result<&'static str> {
    match t.list_light().into_iter().find(|p| p.pid == pid) {
        Some(p) if p.start_time == start_time => {}
        Some(_) => bail!("process {pid} is no longer the one that was found"),
        None => return Ok("already gone"),
    }
    if !signal(pid, libc::SIGTERM) {
        bail!("process {pid} cannot be signalled");
    }
    // Gone, or the pid now belongs to another process: done, and never
    // SIGKILL what took the pid over.
    for _ in 0..25 {
        std::thread::sleep(Duration::from_millis(200));
        if !t.alive(pid, start_time) {
            return Ok("ended (SIGTERM)");
        }
    }
    signal(pid, libc::SIGKILL);
    Ok("killed (SIGKILL after 5 s)")
}

/// The TCP ports a process listens on, sorted. Any failure gives an empty
/// list.
#[cfg(target_os = "linux")]
pub fn listening_ports(pid: u32) -> Vec<u16> {
    use std::collections::HashSet;
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return vec![];
    };
    let inodes: HashSet<u64> = entries
        .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
        .filter_map(|target| {
            let t = target.to_str()?;
            t.strip_prefix("socket:[")?.strip_suffix(']')?.parse().ok()
        })
        .collect();
    let mut ports: Vec<u16> = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|f| std::fs::read_to_string(f).ok())
        .flat_map(|text| parse_proc_net_listening(&text))
        .filter(|(inode, _)| inodes.contains(inode))
        .map(|(_, port)| port)
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// The TCP ports a process listens on, sorted. Any failure gives an empty
/// list.
#[cfg(not(target_os = "linux"))]
pub fn listening_ports(pid: u32) -> Vec<u16> {
    let pid = pid.to_string();
    match std::process::Command::new("lsof")
        .args(["-nP", "-a", "-p", &pid, "-iTCP", "-sTCP:LISTEN", "-Fn"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(out) => parse_lsof_ports(&String::from_utf8_lossy(&out.stdout)),
        Err(_) => vec![],
    }
}

/// `(socket inode, local port)` of every listening row (state `0A`) of
/// `/proc/net/tcp` or `/proc/net/tcp6`.
pub fn parse_proc_net_listening(text: &str) -> Vec<(u64, u16)> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.get(3) != Some(&"0A") {
                return None;
            }
            let (_, port) = fields.get(1)?.rsplit_once(':')?;
            let port = u16::from_str_radix(port, 16).ok()?;
            let inode = fields.get(9)?.parse().ok()?;
            Some((inode, port))
        })
        .collect()
}

/// The ports in `lsof -Fn` output (`n*:8000`, `n127.0.0.1:8000`,
/// `n[::1]:8000`), sorted and without repeats.
pub fn parse_lsof_ports(text: &str) -> Vec<u16> {
    let mut ports: Vec<u16> = text
        .lines()
        .filter_map(|line| line.strip_prefix('n')?.rsplit_once(':')?.1.parse().ok())
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// One process as the ancestry walk needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct Ancestor {
    pub ppid: u32,
    /// Process name (executable file name).
    pub name: String,
    /// Arguments, `args[0]` being the program as started.
    pub args: Vec<String>,
}

/// Looks up one process by pid.
pub trait AncestorLookup {
    fn get(&self, pid: u32) -> Option<Ancestor>;
}

/// The system process table, one process at a time.
pub struct SystemAncestors;

impl AncestorLookup for SystemAncestors {
    fn get(&self, pid: u32) -> Option<Ancestor> {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut sys = System::new();
        let pid = Pid::from_u32(pid);
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            false,
            ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
        );
        let p = sys.process(pid)?;
        Some(Ancestor {
            ppid: p.parent().map_or(0, |x| x.as_u32()),
            name: p.name().to_string_lossy().into_owned(),
            args: p
                .cmd()
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        })
    }
}

/// Is this process itself an agent-gc status line run (`agent-gc statusline
/// …` or the `agent-gc sched --statusline …` alias)? A shell running one
/// (`sh -c '…'`) does not count: Claude Code may start the top-level line
/// that way.
pub fn is_statusline_process(p: &Ancestor) -> bool {
    let named = |t: &str| Path::new(t).file_name().is_some_and(|n| n == "agent-gc");
    let Some(first) = p.args.first() else {
        return false;
    };
    if !named(first) && p.name != "agent-gc" {
        return false;
    }
    match p.args.get(1).map(String::as_str) {
        Some("statusline") => true,
        Some("sched") => p.args.iter().any(|a| a == "--statusline"),
        _ => false,
    }
}

/// Is `pid` running under an agent-gc status line (any of up to 16
/// ancestors)? Cannot be fooled by a cleared environment.
pub fn has_statusline_ancestor(pid: u32, lookup: &dyn AncestorLookup) -> bool {
    let mut seen = vec![pid];
    let mut cur = match lookup.get(pid) {
        Some(p) => p.ppid,
        None => return false,
    };
    for _ in 0..16 {
        if cur == 0 || seen.contains(&cur) {
            return false;
        }
        seen.push(cur);
        let Some(p) = lookup.get(cur) else {
            return false;
        };
        if is_statusline_process(&p) {
            return true;
        }
        cur = p.ppid;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Table(HashMap<u32, Ancestor>);
    impl AncestorLookup for Table {
        fn get(&self, pid: u32) -> Option<Ancestor> {
            self.0.get(&pid).cloned()
        }
    }
    fn anc(ppid: u32, name: &str, args: &[&str]) -> Ancestor {
        Ancestor {
            ppid,
            name: name.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
        }
    }

    #[test]
    fn statusline_ancestor_found_through_shells_and_env() {
        let gc = "/a b/agent-gc";
        let t = Table(HashMap::from([
            (
                10,
                anc(9, "agent-gc", &[gc, "statusline", "--install", "x"]),
            ),
            (9, anc(8, "env", &["env", "-i", gc, "statusline"])),
            (8, anc(7, "sh", &["sh", "-c", "env -i x"])),
            (
                7,
                anc(
                    6,
                    "agent-gc",
                    &[gc, "statusline", "--install", "x", "--data-dir", "/d"],
                ),
            ),
            (6, anc(1, "claude", &["claude"])),
            (1, anc(0, "launchd", &["/sbin/launchd"])),
        ]));
        assert!(has_statusline_ancestor(10, &t));
        // The top-level run: its ancestors are a shell and Claude Code.
        let top = Table(HashMap::from([
            (
                10,
                anc(9, "agent-gc", &[gc, "statusline", "--install", "x"]),
            ),
            (
                9,
                anc(6, "sh", &["sh", "-c", "/a/agent-gc statusline --install x"]),
            ),
            (6, anc(1, "claude", &["claude"])),
            (1, anc(0, "launchd", &["/sbin/launchd"])),
        ]));
        assert!(!has_statusline_ancestor(10, &top));
        // The alias form counts; other agent-gc runs do not.
        let alias = anc(
            0,
            "agent-gc",
            &[gc, "sched", "--statusline", "--install", "/c"],
        );
        assert!(is_statusline_process(&alias));
        assert!(!is_statusline_process(&anc(
            0,
            "agent-gc",
            &[gc, "sched", "--hook", "pre"]
        )));
        assert!(!is_statusline_process(&anc(0, "agent-gc", &[gc, "top"])));
        // Name only (args unreadable) is not enough to say which run it is.
        assert!(!is_statusline_process(&anc(0, "agent-gc", &[])));
    }

    #[test]
    fn statusline_ancestor_walk_is_bounded() {
        // A cycle and a chain longer than 16 end the walk.
        let cyc = Table(HashMap::from([
            (5, anc(4, "sh", &["sh"])),
            (4, anc(5, "sh", &["sh"])),
        ]));
        assert!(!has_statusline_ancestor(5, &cyc));
        let mut long: HashMap<u32, Ancestor> =
            (2..40).map(|p| (p, anc(p - 1, "sh", &["sh"]))).collect();
        long.insert(
            1,
            anc(0, "agent-gc", &["agent-gc", "statusline", "--install", "x"]),
        );
        assert!(!has_statusline_ancestor(39, &Table(long.clone())));
        assert!(has_statusline_ancestor(10, &Table(long)));
    }

    #[test]
    fn agent_gc_statusline_runs_are_recognised() {
        for c in [
            "/usr/local/bin/agent-gc statusline --install abc",
            "'/Users/me/My Tools/agent-gc' statusline --install abc",
            "sh -c '/opt/bin/agent-gc statusline --install abc'",
            "sh -c /opt/bin/agent-gc statusline --install abc",
            "/bin/zsh -c \"'/a b/agent-gc' statusline --install abc --data-dir /d\"",
            "sh -c '/opt/bin/agent-gc statusline --install abc --data-dir /tmp/x y'",
        ] {
            assert!(is_agent_gc_statusline(c), "{c}");
        }
        for c in [
            "cargo test",
            "sh -c 'cargo test statusline --install'",
            "/opt/bin/agent-gc top",
            "/opt/bin/agent-gc statusline",
            "sh -c ~/bin/hook.sh",
            "",
        ] {
            assert!(!is_agent_gc_statusline(c), "{c}");
        }
    }

    #[test]
    fn launchers_are_normalised() {
        let same = [
            ("npx -y @a/srv /v", "npm exec @a/srv /v"),
            ("npx @a/srv /v", "npm exec -y @a/srv /v"),
            ("npx --yes @a/srv", "node /opt/homebrew/bin/npx -y @a/srv"),
            ("npx -y @a/srv", "npm exec -- @a/srv"),
            ("/usr/local/bin/npx -y @a/srv", "npm x @a/srv"),
            (
                "uvx mcp-server-git --repo .",
                "uv tool run mcp-server-git --repo .",
            ),
            ("uvx mcp-server-git", "uv tool uvx mcp-server-git"),
            (
                "uvx --from git+https://x/y srv",
                "/Users/me/.local/bin/uv tool uvx --from git+https://x/y srv",
            ),
        ];
        for (config, process) in same {
            assert!(same_command(config, process), "{config} ≠ {process}");
        }
        let different = [
            ("npx -y @a/srv /v", "npm exec @a/srv /w"),
            ("npx -y @a/srv", "npm install @a/srv"),
            ("npx -y @a/srv", "@a/srv"),
            ("uvx srv", "npx srv"),
            ("npx", "npm exec"),
            ("", ""),
        ];
        for (config, process) in different {
            assert!(!same_command(config, process), "{config} = {process}");
        }
        assert!(same_command("node /x/server.js", "node /x/server.js"));
    }

    #[test]
    fn hooks_match_through_a_shell() {
        let home = Path::new("/Users/me");
        let yes = [
            ("~/bin/hook.sh --x", "/bin/sh -c ~/bin/hook.sh --x"),
            ("~/bin/hook.sh --x", "bash -c ~/bin/hook.sh   --x"),
            ("~/bin/hook.sh", "/bin/zsh -c /Users/me/bin/hook.sh"),
            ("~/bin/hook.sh", "/Users/me/bin/hook.sh"),
            ("python3 /h/check.py", "/bin/sh -c python3 /h/check.py"),
            ("python3 /h/check.py", "python3 /h/check.py"),
        ];
        for (config, process) in yes {
            assert!(runs_hook(config, process, home), "{config} vs {process}");
        }
        let no = [
            ("~/bin/hook.sh", "/bin/sh -c ~/bin/other.sh"),
            ("~/bin/hook.sh", "/bin/sh ~/bin/hook.sh"),
            ("~/bin/hook.sh", "/usr/bin/python -c ~/bin/hook.sh"),
            ("~/bin/hook.sh", "/bin/sh -c"),
            ("", "/bin/sh -c "),
            ("~/bin/hook.sh", "/Users/other/bin/hook.sh"),
        ];
        for (config, process) in no {
            assert!(!runs_hook(config, process, home), "{config} vs {process}");
        }
    }

    #[test]
    fn parses_listening_rows() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:1F40 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 41234 1 0000000000000000 100 0 0 10 0
   1: 0100007F:0050 0100007F:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 41235 1 0000000000000000 20 4 30 10 -1
   2: 00000000000000000000000000000000:0BB8 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 41236 1 0 100 0 0 10 0
";
        assert_eq!(
            parse_proc_net_listening(tcp),
            vec![(41234, 8000), (41236, 3000)]
        );
        assert!(parse_proc_net_listening("garbage\n1: x").is_empty());
        let lsof = "p48211\nf5\nn*:8000\nf6\nn127.0.0.1:9000\nf7\nn[::1]:8000\nnbad\n";
        assert_eq!(parse_lsof_ports(lsof), vec![8000, 9000]);
        assert!(parse_lsof_ports("").is_empty());
    }

    #[test]
    fn listening_ports_sees_a_real_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(listening_ports(std::process::id()).contains(&port));
        assert!(listening_ports(u32::MAX).is_empty());
    }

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
    fn alive_and_list_light_see_the_exact_process() {
        let mut child = crate::testchild::sleep();
        let pid = child.id();
        let me = SystemProcesses
            .list_light()
            .into_iter()
            .find(|p| p.pid == pid)
            .unwrap();
        assert!(SystemProcesses.alive(pid, me.start_time));
        assert!(!SystemProcesses.alive(pid, me.start_time + 1000));
        assert_eq!(
            terminate(&SystemProcesses, pid, me.start_time).unwrap(),
            "ended (SIGTERM)"
        );
        let _ = child.wait();
        assert!(!SystemProcesses.alive(pid, me.start_time));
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

    fn info(pid: u32, ppid: u32) -> ProcInfo {
        ProcInfo {
            proc: Proc {
                pid,
                ppid,
                name: String::new(),
                cmdline: String::new(),
                start_time: 1,
                cwd: None,
                rss: 0,
                stopped: false,
            },
            cpu: None,
        }
    }

    #[test]
    fn descendants_walks_tree() {
        let all = [
            info(10, 1),
            info(11, 10),
            info(12, 11),
            info(20, 1),
            info(13, 10),
        ];
        let mut got: Vec<u32> = descendants(&all, 10).iter().map(|p| p.proc.pid).collect();
        got.sort();
        assert_eq!(got, vec![11, 12, 13]);
        assert!(descendants(&all, 99).is_empty());
        // Cycle-safe, and the root is never its own descendant.
        let cyc = [info(1, 2), info(2, 1), info(3, 3)];
        let got: Vec<u32> = descendants(&cyc, 1).iter().map(|p| p.proc.pid).collect();
        assert_eq!(got, vec![2]);
        assert!(descendants(&cyc, 3).is_empty());
    }

    #[test]
    fn first_sample_has_no_cpu() {
        let me = std::process::id();
        let mut s = ProcSampler::new();
        let first = s.sample();
        let mine = first.iter().find(|p| p.proc.pid == me).unwrap();
        assert_eq!(mine.cpu, None);
        assert!(!mine.proc.cmdline.is_empty());
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL + Duration::from_millis(50));
        let second = s.sample();
        let mine = second.iter().find(|p| p.proc.pid == me).unwrap();
        assert!(mine.cpu.is_some());
    }
}
