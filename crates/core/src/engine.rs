//! Ties agents, cleanup, processes and worktrees into one scan / clean cycle.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use chrono::{Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::agent::Agent;
use crate::claude::measure;
use crate::claude::sources::{claude_json, mcp_scopes, read_json};
use crate::cleanup::{self, Trasher};
use crate::gc::heaps::TmpHeap;
use crate::gc::{Collector, Heap, Snapshot};
use crate::model::{GarbageCtx, GarbageItem, GarbageKind, Installation, Source};
use crate::procs::{self, ProcessTable};
use crate::store::{JournalEntry, Store};
use crate::worktrees;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct InstallReport {
    pub install: Installation,
    pub headline: Option<u32>,
    pub week_ago: Option<u32>,
    pub trend: Vec<Option<u32>>,
    pub sources: Vec<Source>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct CleanedSummary {
    pub bytes: u64,
    pub processes: u32,
    pub worktrees: u32,
    pub errors: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Report {
    pub installs: Vec<InstallReport>,
    pub garbage: Vec<GarbageItem>,
    pub cleaned_today: CleanedSummary,
    pub auto_clean_confirmed: bool,
    /// What the last automatic cleaning could not do, so it is not silent.
    #[serde(default)]
    pub clean_errors: Vec<String>,
}

pub const TREND_WEEKS: usize = 8;

pub struct Engine {
    pub home: PathBuf,
    pub env: HashMap<String, String>,
    pub store: Store,
    pub agents: Vec<Box<dyn Agent>>,
    pub procs: Box<dyn ProcessTable + Send + Sync>,
    pub trasher: Box<dyn Trasher + Send + Sync>,
}

impl Engine {
    /// The real machine: $HOME, process environment, system processes and trash.
    /// `AGENT_GC_DATA_DIR` overrides where Agent GC keeps its own data.
    pub fn system() -> Result<Engine> {
        let home = dirs::home_dir().context("no home directory")?;
        let env: HashMap<String, String> = std::env::vars().collect();
        let data = match env.get("AGENT_GC_DATA_DIR") {
            Some(d) => PathBuf::from(d),
            None => dirs::data_dir()
                .context("no data directory")?
                .join("agent-gc"),
        };
        Ok(Engine {
            home,
            env,
            store: Store::open(data)?,
            agents: vec![Box::new(crate::claude::ClaudeAgent)],
            procs: Box::new(procs::SystemProcesses),
            trasher: Box::new(cleanup::SystemTrash),
        })
    }

    pub fn installs(&self) -> Vec<(usize, Installation)> {
        self.agents
            .iter()
            .enumerate()
            .flat_map(|(i, a)| {
                a.discover(&self.home, &self.env)
                    .into_iter()
                    .map(move |inst| (i, inst))
            })
            .collect()
    }

    pub fn scan(&self) -> Report {
        let now = Utc::now();
        let mut installs: Vec<InstallReport> = self
            .installs()
            .into_iter()
            .map(|(i, inst)| {
                let agent = &self.agents[i];
                let ms = agent.measured(&inst);
                let trend = measure::weekly_trend(&ms, now, TREND_WEEKS);
                InstallReport {
                    headline: measure::headline(&ms, now),
                    week_ago: trend.get(TREND_WEEKS - 2).copied().flatten(),
                    trend,
                    sources: agent.sources(&inst, &self.store),
                    install: inst,
                }
            })
            .collect();
        installs.sort_by(|a, b| {
            b.headline
                .cmp(&a.headline)
                .then(a.install.label.cmp(&b.install.label))
        });
        Report {
            installs,
            garbage: self.garbage(),
            cleaned_today: self.cleaned_today(),
            auto_clean_confirmed: self.store.settings().auto_clean_confirmed,
            clean_errors: self.store.last_clean_errors(),
        }
    }

    pub fn tmp_root(&self) -> PathBuf {
        match self.env.get("CLAUDE_CODE_TMPDIR") {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from(format!("/tmp/claude-{}", unsafe { libc::getuid() })),
        }
    }

    /// The roots: what is alive right now. Also keeps the registry of
    /// agent helper processes current.
    pub fn snapshot(&self) -> Snapshot {
        let installs: Vec<Installation> = self.installs().into_iter().map(|(_, i)| i).collect();
        let table = self.procs.list();
        let mut registry = self.store.registry();
        procs::update_registry(&table, &mut registry);
        let _ = self.store.save_registry(&registry);
        let mut s = Snapshot::empty(SystemTime::now());
        s.mcp_commands = mcp_commands(&installs);
        s.repos = worktrees::repos_from_installs(&installs);
        s.installs = installs;
        s.registry = registry;
        s.referenced = None;
        s.tmp_root = self.tmp_root();
        s.set_procs(table);
        s
    }

    /// Every heap on this machine.
    pub fn heaps(&self) -> Vec<Box<dyn Heap + '_>> {
        let mut heaps: Vec<Box<dyn Heap + '_>> = vec![Box::new(TmpHeap {
            root: self.tmp_root(),
        })];
        for (i, inst) in self.installs() {
            heaps.extend(self.agents[i].heaps(&inst));
        }
        heaps
    }

    fn collector(&self) -> Collector<'_> {
        Collector {
            heaps: self.heaps(),
            store: &self.store,
        }
    }

    pub fn garbage(&self) -> Vec<GarbageItem> {
        let snap = self.snapshot();
        let installs = snap.installs.clone();
        let table = snap.procs.clone();
        let registry = snap.registry.clone();
        let ctx = GarbageCtx {
            now: snap.taken_at,
            installs: installs.clone(),
            live_cwds: table.iter().filter_map(|p| p.cwd.clone()).collect(),
            live_agent_starts: snap.agent_starts.clone(),
            tmp_root: snap.tmp_root.clone(),
        };
        let mut out = self.collector().garbage(&snap);
        let mut legacy = Vec::new();
        for (i, inst) in self.installs() {
            legacy.extend(self.agents[i].garbage(&inst, &ctx));
        }
        out.extend(self.wait_for_unreferenced(legacy, &ctx));
        out.extend(procs::orphans(&table, &registry, &snap.mcp_commands));
        out.extend(procs::idle_sessions(
            &table,
            |p| last_write(&installs, p.cwd.as_deref()?),
            SystemTime::now(),
        ));
        for repo in &snap.repos {
            out.extend(worktrees::worktree_garbage(repo, &ctx.live_cwds, ctx.now));
        }
        out
    }

    pub fn clean_auto(&self) -> Result<CleanedSummary> {
        let mut summary = CleanedSummary::default();
        if !self.store.settings().auto_clean_confirmed {
            return Ok(summary);
        }
        let snap = self.snapshot();
        let live_cwds: Vec<PathBuf> = snap.procs.iter().filter_map(|p| p.cwd.clone()).collect();
        summary = self
            .collector()
            .collect(None, snap, self.trasher.as_ref(), self.procs.as_ref());
        for item in self.garbage().into_iter().filter(|g| g.auto) {
            let result = match item.kind {
                GarbageKind::TmpDir => continue,
                GarbageKind::Transcript => continue,
                GarbageKind::PluginTemp | GarbageKind::PluginVersion => {
                    cleanup::apply(&item, &self.store, self.trasher.as_ref())
                        .map(|b| summary.bytes += b)
                }
                GarbageKind::Worktree | GarbageKind::WorktreePrune => {
                    worktrees::apply(&item, &self.store, self.trasher.as_ref(), &live_cwds).map(
                        |b| {
                            summary.bytes += b;
                            summary.worktrees += 1;
                        },
                    )
                }
                GarbageKind::OrphanProcess => {
                    self.kill(&item.id, "kill").map(|_| summary.processes += 1)
                }
                GarbageKind::IdleSession => continue,
            };
            if let Err(e) = result {
                summary.errors.push(format!("{}: {e:#}", item.label));
            }
        }
        let _ = self.store.set_last_clean_errors(&summary.errors);
        Ok(summary)
    }

    pub fn confirm_auto_clean(&self) -> Result<CleanedSummary> {
        let mut settings = self.store.settings();
        settings.auto_clean_confirmed = true;
        self.store.save_settings(&settings)?;
        self.clean_auto()
    }

    pub fn set_enabled(&self, install_id: &str, source_id: &str, on: bool) -> Result<()> {
        let (i, inst) = self
            .installs()
            .into_iter()
            .find(|(_, inst)| inst.id == install_id)
            .with_context(|| format!("no installation {install_id}"))?;
        self.agents[i].set_enabled(&inst, &self.store, source_id, on)
    }

    pub fn terminate_session(&self, pid: u32, start_time: u64) -> Result<()> {
        self.kill(&format!("{pid}:{start_time}"), "end session")
    }

    fn kill(&self, id: &str, action: &str) -> Result<()> {
        let (pid, start) = id.split_once(':').context("bad process id")?;
        procs::terminate(self.procs.as_ref(), pid.parse()?, start.parse()?)?;
        self.store.journal(&JournalEntry {
            at: Utc::now(),
            action: action.into(),
            target: id.into(),
            bytes: 0,
        })
    }

    /// A plugin version counts as garbage only 7 days after Agent GC first saw
    /// it unreferenced, and only if no running agent is older than that moment
    /// (it may have loaded the version before the update).
    fn wait_for_unreferenced(&self, items: Vec<GarbageItem>, ctx: &GarbageCtx) -> Vec<GarbageItem> {
        const PREFIX: &str = "unreferenced:";
        let keys: Vec<String> = items
            .iter()
            .filter(|g| g.kind == GarbageKind::PluginVersion)
            .map(|g| format!("{PREFIX}{}", g.id))
            .collect();
        let _ = self.store.retain_first_seen(PREFIX, &keys);
        let now = Utc::now();
        items
            .into_iter()
            .filter(|g| {
                if g.kind != GarbageKind::PluginVersion {
                    return true;
                }
                let first = self.store.first_seen(&format!("{PREFIX}{}", g.id));
                let first_sys = SystemTime::from(first);
                now - first >= chrono::Duration::days(7)
                    && !ctx.live_agent_starts.iter().any(|s| *s <= first_sys)
            })
            .collect()
    }

    fn cleaned_today(&self) -> CleanedSummary {
        let today = Local::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .and_then(|t| Local.from_local_datetime(&t).single())
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);
        let mut s = CleanedSummary::default();
        for e in self.store.journal_since(today) {
            match e.action.as_str() {
                "delete" | "trash" => s.bytes += e.bytes,
                "worktree" => {
                    s.bytes += e.bytes;
                    s.worktrees += 1;
                }
                "kill" => s.processes += 1,
                _ => {}
            }
        }
        s
    }
}

/// Exact command lines of every configured MCP server, for orphan matching.
fn mcp_commands(installs: &[Installation]) -> Vec<String> {
    installs
        .iter()
        .flat_map(|inst| mcp_scopes(&read_json(&claude_json(&inst.config_dir))))
        .flat_map(|(_, servers)| servers)
        .filter_map(|(_, cfg)| {
            let cmd = cfg["command"].as_str()?;
            let args: Vec<&str> = cfg["args"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str())
                .collect();
            Some(
                std::iter::once(cmd)
                    .chain(args)
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        })
        .collect()
}

/// Newest transcript write for a working directory, across installations.
/// Claude Code names project dirs after the path with every non-alphanumeric
/// character replaced by '-'.
fn last_write(installs: &[Installation], cwd: &Path) -> Option<SystemTime> {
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
    use crate::claude::sources::fixture::build;
    use crate::claude::ClaudeAgent;
    use crate::cleanup::tests::set_mtime;
    use std::process::Command;

    struct NoProcs;
    impl ProcessTable for NoProcs {
        fn list(&self) -> Vec<procs::Proc> {
            vec![]
        }
    }
    struct NoTrash;
    impl Trasher for NoTrash {
        fn trash(&self, p: &Path) -> Result<()> {
            fs::remove_dir_all(p).or_else(|_| fs::remove_file(p))?;
            Ok(())
        }
    }

    fn engine(home: &Path) -> Engine {
        let env = HashMap::from([(
            "CLAUDE_CODE_TMPDIR".to_string(),
            home.join("tmp").display().to_string(),
        )]);
        Engine {
            home: home.to_path_buf(),
            env,
            store: Store::open(home.join("gc-data")).unwrap(),
            agents: vec![Box::new(ClaudeAgent)],
            procs: Box::new(NoProcs),
            trasher: Box::new(NoTrash),
        }
    }

    fn old_session(home: &Path, name: &str) -> PathBuf {
        let d = home.join("tmp/-proj").join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("out.txt"), "x".repeat(2000)).unwrap();
        let t = SystemTime::now() - std::time::Duration::from_secs(5 * 86400);
        set_mtime(&d.join("out.txt"), t);
        set_mtime(&d, t);
        d
    }

    #[test]
    fn clean_auto_is_noop_before_confirmation() {
        let f = build();
        let home = f._home.path();
        let s = old_session(home, "s1");
        let e = engine(home);
        assert!(e.garbage().iter().any(|g| g.kind == GarbageKind::TmpDir));
        assert_eq!(e.clean_auto().unwrap(), CleanedSummary::default());
        assert!(s.exists());
    }

    #[test]
    fn confirm_then_clean_journals_actions() {
        let f = build();
        let home = f._home.path();
        let s = old_session(home, "s1");
        let e = engine(home);
        let summary = e.confirm_auto_clean().unwrap();
        assert!(summary.bytes >= 2000, "{summary:?}");
        assert!(!s.exists());
        assert!(e.store.settings().auto_clean_confirmed);
        assert!(e.scan().cleaned_today.bytes >= 2000);
    }

    #[test]
    fn scan_sorts_installs_by_cost() {
        let f = build();
        let home = f._home.path();
        let cheap = home.join(".claude-y/projects/p");
        fs::create_dir_all(&cheap).unwrap();
        let line = serde_json::json!({"type": "assistant", "sessionId": "c", "timestamp": Utc::now().to_rfc3339(), "message": {"usage": {"input_tokens": 10}}});
        fs::write(cheap.join("c.jsonl"), format!("{line}\n")).unwrap();
        let r = engine(home).scan();
        let labels: Vec<_> = r.installs.iter().map(|i| i.install.label.clone()).collect();
        assert_eq!(labels, ["~/.claude-x", "~/.claude-y"]);
        assert_eq!(r.installs[0].headline, Some(100000));
        assert_eq!(r.installs[0].trend.len(), TREND_WEEKS);
    }

    #[test]
    fn unreferenced_plugin_version_waits_seven_days_from_first_sight() {
        let f = build();
        let home = f._home.path();
        let old = f.inst.config_dir.join("plugins/cache/m/sp/0.9");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("x"), "x").unwrap();
        let t = SystemTime::now() - std::time::Duration::from_secs(60 * 86400);
        set_mtime(&old.join("x"), t);
        set_mtime(&old, t);
        let e = engine(home);
        let has = |e: &Engine| {
            e.garbage()
                .iter()
                .any(|g| g.kind == GarbageKind::PluginVersion && g.id == old.display().to_string())
        };
        assert!(
            !has(&e),
            "installed 60 days ago, but unreferenced only since now"
        );
        e.store
            .set_first_seen(
                &format!("unreferenced:{}", old.display()),
                Utc::now() - chrono::Duration::days(8),
            )
            .unwrap();
        assert!(has(&e));
    }

    #[test]
    fn clean_errors_reach_the_report() {
        struct BrokenTrash;
        impl Trasher for BrokenTrash {
            fn trash(&self, _: &Path) -> Result<()> {
                anyhow::bail!("Finder said no")
            }
        }
        let f = build();
        let home = f._home.path();
        let leftover = f.inst.config_dir.join("plugins/cache/temp_git_1");
        fs::create_dir_all(&leftover).unwrap();
        set_mtime(
            &leftover,
            SystemTime::now() - std::time::Duration::from_secs(3 * 86400),
        );
        let mut e = engine(home);
        e.trasher = Box::new(BrokenTrash);
        e.confirm_auto_clean().unwrap();
        let r = e.scan();
        assert!(
            r.clean_errors.iter().any(|m| m.contains("Finder said no")),
            "{:?}",
            r.clean_errors
        );
    }

    #[test]
    fn tmp_dir_holding_unmerged_worktree_is_kept() {
        let f = build();
        let home = f._home.path();
        let repo = home.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            assert!(Command::new("git")
                .arg("-C")
                .arg(dir)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@e.com",
                    "-c",
                    "init.defaultBranch=main"
                ])
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
        let s = old_session(home, "s1");
        let wt = s.join("scratchpad/wt");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                wt.to_str().unwrap(),
            ],
        );
        fs::write(wt.join("work.txt"), "unsaved").unwrap();
        // Make the session look old again after the worktree was created.
        let t = SystemTime::now() - std::time::Duration::from_secs(5 * 86400);
        for p in [
            wt.join("work.txt"),
            wt.join(".git"),
            wt.clone(),
            s.join("scratchpad"),
            s.clone(),
        ] {
            set_mtime(&p, t);
        }
        // Register the repo as a Claude project.
        let cj = f.inst.config_dir.join(".claude.json");
        let mut v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cj).unwrap()).unwrap();
        v["projects"][repo.display().to_string()] = serde_json::json!({});
        fs::write(&cj, v.to_string()).unwrap();

        let e = engine(home);
        e.confirm_auto_clean().unwrap();
        assert!(
            wt.join("work.txt").exists(),
            "unsaved work in a worktree was deleted"
        );
    }
}
