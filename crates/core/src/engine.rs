//! Ties agents, cleanup, processes and worktrees into one scan / clean cycle.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use chrono::{Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::agent::Agent;
use crate::budget::{self, RepoBudget, RepoInstallBudget};
use crate::claude::repo_sources::{self, McpApproval};
use crate::claude::source_heap::ContextSourceHeap;
use crate::claude::sources::{claude_json, mcp_command_line, mcp_scopes, read_json};
use crate::claude::{measure, sources};
use crate::cleanup::{self, Trasher};
use crate::gc::graveyard::{disk_space, Entry, Graveyard};
use crate::gc::heaps::{
    BuildCacheHeap, IdleSessionHeap, OrphanHeap, TmpHeap, WorktreeHeap, WorktreeRecordsHeap,
};
use crate::gc::pacer::{self, PacerState};
use crate::gc::{Collector, Generation, Heap, Snapshot};
use crate::mcp_probe::Probing;
use crate::model::{AgentKind, GarbageItem, Installation, Scope, Source, SourceKind};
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
    /// Objects moved to the graveyard: still restorable for a while.
    #[serde(default)]
    pub quarantined: u32,
    /// Bytes those objects still take; `bytes` counts only freed space.
    #[serde(default)]
    pub held: u64,
    /// Stopped at the tick budget: more is dead and waiting.
    #[serde(default)]
    pub more: bool,
    /// Context sources switched off (each can be switched back on).
    #[serde(default)]
    pub sources: u32,
    /// What those sources cost at the start of every session.
    #[serde(default)]
    pub tokens: u32,
}

impl CleanedSummary {
    /// Anything happened at all.
    pub fn touched(&self) -> bool {
        self.bytes + self.held > 0
            || self.processes + self.worktrees + self.quarantined + self.sources > 0
            || !self.errors.is_empty()
    }
}

/// The next moment something may need collecting, and which generation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Due {
    pub at: SystemTime,
    pub generation: Generation,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Report {
    pub installs: Vec<InstallReport>,
    pub garbage: Vec<GarbageItem>,
    pub cleaned_today: CleanedSummary,
    pub auto_clean_confirmed: bool,
    #[serde(default)]
    pub auto_switch_off_confirmed: bool,
    /// What the last automatic cleaning could not do, so it is not silent.
    #[serde(default)]
    pub clean_errors: Vec<String>,
    /// What can still be put back, newest first.
    #[serde(default)]
    pub restorable: Vec<Entry>,
    /// Repositories seen in the last 30 days whose budget file says they start
    /// over budget, one line per installation.
    #[serde(default)]
    pub repo_budgets: Vec<RepoBudgetLine>,
}

/// One over-budget repository as the tray shows it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RepoBudgetLine {
    pub repo: PathBuf,
    pub install: String,
    pub line: String,
}

pub const TREND_WEEKS: usize = 8;
const FOLDER_CWDS_TTL: std::time::Duration = std::time::Duration::from_secs(31 * 86400);

fn folder_cwds_key(config_dir: &Path) -> String {
    format!("project-cwds:{}", config_dir.display())
}

/// Does the machine source `id` load in sessions inside `repo`? An MCP
/// server configured for one project folder (`mcp:<folder>:<name>`) loads
/// only there: kept when the folder is the repository or inside it.
fn loads_in(id: &str, repo: &Path) -> bool {
    let Some(rest) = id.strip_prefix("mcp:") else {
        return true;
    };
    if rest.starts_with("global:") {
        return true;
    }
    let Some((folder, _)) = rest.rsplit_once(':') else {
        return true;
    };
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let folder = Path::new(folder);
    folder.starts_with(repo) || canon(folder).starts_with(canon(repo))
}

/// How a repo budget sizes the machine sources.
enum Pass<'a> {
    /// Fully, reusing sources already computed (by installation id).
    Full(Option<&'a HashMap<String, Vec<Source>>>),
    /// Full transcripts and calibration, cached MCP probes only (no spawning).
    Cached(Option<&'a HashMap<String, Vec<Source>>>),
    /// For the session-start hook: see [`Engine::repo_budget_at_start`].
    Cheap,
}
const PACER: &str = "pacer.json";

/// What [`Engine::switch_off`] did.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct SwitchedOff {
    pub done: Vec<String>,
    pub errors: Vec<String>,
}

pub struct Engine {
    pub home: PathBuf,
    pub env: HashMap<String, String>,
    pub store: Store,
    pub agents: Vec<Box<dyn Agent>>,
    pub procs: Box<dyn ProcessTable + Send + Sync>,
    pub trasher: Box<dyn Trasher + Send + Sync>,
}

/// Where Agent GC keeps its own data: `AGENT_GC_DATA_DIR`, else the platform
/// data directory. Pure lookup, creates nothing.
pub fn data_dir_for(env: &HashMap<String, String>) -> Option<PathBuf> {
    match env.get("AGENT_GC_DATA_DIR") {
        Some(d) => Some(PathBuf::from(d)),
        None => dirs::data_dir().map(|d| d.join("agent-gc")),
    }
}

/// [`data_dir_for`], erroring when there is no platform data directory.
pub fn data_dir(env: &HashMap<String, String>) -> Result<PathBuf> {
    data_dir_for(env).context("no data directory")
}

impl Engine {
    /// The real machine: $HOME, process environment, system processes and trash.
    /// `AGENT_GC_DATA_DIR` overrides where Agent GC keeps its own data.
    pub fn system() -> Result<Engine> {
        let home = dirs::home_dir().context("no home directory")?;
        let env: HashMap<String, String> = std::env::vars().collect();
        let data = data_dir(&env)?;
        Ok(Engine {
            home,
            env,
            store: Store::open(data.clone())?,
            agents: vec![
                Box::new(crate::claude::ClaudeAgent),
                Box::new(crate::codex::CodexAgent),
                Box::new(crate::hermes::HermesAgent { data }),
            ],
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
        self.scan_with_probe(None, false).0
    }

    /// The scan, plus the repo budget of the repository containing `here`,
    /// with every installation's sources sized once for both (cached MCP
    /// probes only; never spawns stdio MCP servers).
    pub fn scan_here(&self, here: Option<&Path>) -> (Report, Option<RepoBudget>) {
        self.scan_with_probe(here, false)
    }

    /// Like [`Self::scan_here`], optionally starting stdio MCP servers when
    /// `probe` is true (`agc scan --probe`).
    pub fn scan_with_probe(
        &self,
        here: Option<&Path>,
        probe: bool,
    ) -> (Report, Option<RepoBudget>) {
        let now = Utc::now();
        let mut installs: Vec<InstallReport> = self
            .installs()
            .into_iter()
            .map(|(i, inst)| {
                let agent = &self.agents[i];
                crate::progress::step(format!("reading {} sessions", inst.label));
                let ms = agent.measured(&inst);
                let trend = measure::weekly_trend(&ms, now, TREND_WEEKS);
                InstallReport {
                    headline: measure::headline(&ms, now),
                    week_ago: trend.get(TREND_WEEKS - 2).copied().flatten(),
                    trend,
                    sources: {
                        crate::progress::step(format!(
                            "sizing {} plugins, skills, MCP servers",
                            inst.label
                        ));
                        if probe {
                            agent.sources(&inst, &self.store)
                        } else {
                            agent.sources_cached(&inst, &self.store)
                        }
                    },
                    install: inst,
                }
            })
            .collect();
        installs.sort_by(|a, b| {
            b.headline
                .cmp(&a.headline)
                .then(a.install.label.cmp(&b.install.label))
        });
        let known: HashMap<String, Vec<Source>> = installs
            .iter()
            .map(|r| (r.install.id.clone(), r.sources.clone()))
            .collect();
        let here = here.and_then(|p| {
            self.repo_budget_in(
                p,
                self.claude_installs(),
                if probe {
                    Pass::Full(Some(&known))
                } else {
                    Pass::Cached(Some(&known))
                },
            )
        });
        let report = Report {
            installs,
            garbage: {
                crate::progress::step("looking for leftovers");
                self.garbage()
            },
            cleaned_today: self.cleaned_today(),
            auto_clean_confirmed: self.store.settings().auto_clean_confirmed,
            auto_switch_off_confirmed: self.store.settings().auto_switch_off_confirmed,
            clean_errors: self.store.last_clean_errors(),
            restorable: self.graveyard().list(),
            repo_budgets: {
                crate::progress::step("checking repository budgets");
                self.over_budget_repos(&known)
            },
        };
        (report, here)
    }

    /// Repositories seen in recent transcripts that have a budget file and are
    /// over it. The budget file is read first: most repos have none, and only
    /// those that do get their transcripts measured. `known`: the machine
    /// sources already sized, by installation id.
    fn over_budget_repos(&self, known: &HashMap<String, Vec<Source>>) -> Vec<RepoBudgetLine> {
        let now = std::time::SystemTime::now();
        let mut roots: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
        let mut repos: Vec<PathBuf> = Vec::new();
        let claude = self.claude_installs();
        for (_, inst) in &claude {
            for cwd in measure::recent_cwds(&inst.config_dir, now, 30) {
                let root = roots
                    .entry(cwd.clone())
                    .or_insert_with(|| budget::repo_root(&cwd));
                if let Some(r) = root {
                    if !repos.contains(r) {
                        repos.push(r.clone());
                    }
                }
            }
        }
        repos.sort();
        let mut out = Vec::new();
        for repo in repos {
            let budget::BudgetFile::Budget(limit) = budget::read_budget(&repo) else {
                continue;
            };
            let Some(rb) = self.repo_budget_in(&repo, claude.clone(), Pass::Full(Some(known)))
            else {
                continue;
            };
            for i in rb.installs.iter().filter(|i| i.over) {
                if let Some(line) = budget::budget_line(i, limit) {
                    out.push(RepoBudgetLine {
                        repo: repo.clone(),
                        install: i.label.clone(),
                        line,
                    });
                }
            }
        }
        out
    }

    /// Start-cost report for the repository containing `path`, for every
    /// Claude installation; `None` when `path` is not inside one. Machine
    /// sources are sized fully: MCP servers not probed yet are started.
    pub fn repo_budget(&self, path: &Path) -> Option<RepoBudget> {
        self.repo_budget_in(path, self.claude_installs(), Pass::Full(None))
    }

    /// The same for the one installation at `config_dir`, cheaply enough for
    /// every session start: no MCP server is started (cached probe results
    /// only), and only the repository's own transcripts of that installation
    /// are read (project folders not named like the repository only when
    /// already known to hold its sessions).
    pub fn repo_budget_at_start(&self, path: &Path, config_dir: &Path) -> Option<RepoBudget> {
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let want = canon(config_dir);
        let installs = self
            .claude_installs()
            .into_iter()
            .filter(|(_, i)| canon(&i.config_dir) == want)
            .collect();
        self.repo_budget_in(path, installs, Pass::Cheap)
    }

    fn claude_installs(&self) -> Vec<(usize, Installation)> {
        self.installs()
            .into_iter()
            .filter(|(_, inst)| inst.agent == AgentKind::Claude)
            .collect()
    }

    /// Which project folders' sessions ran where, as learnt before. With
    /// `peek`, folders not known yet are looked into (and the answer kept).
    fn folder_cwds(&self, config_dir: &Path, peek: bool) -> measure::FolderCwds {
        let known = self
            .store
            .cache_get(&folder_cwds_key(config_dir))
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        measure::FolderCwds {
            known,
            peek,
            changed: false,
        }
    }

    fn repo_budget_in(
        &self,
        path: &Path,
        installs: Vec<(usize, Installation)>,
        pass: Pass,
    ) -> Option<RepoBudget> {
        let repo = budget::repo_root(path)?;
        if matches!(pass, Pass::Full(_) | Pass::Cached(_)) {
            crate::progress::step(format!("sizing repository {}", repo.display()));
        }
        let file = budget::read_budget(&repo);
        let limit = match file {
            budget::BudgetFile::Budget(n) => Some(n),
            _ => None,
        };
        let full = matches!(pass, Pass::Full(_) | Pass::Cached(_));
        let start_probes = matches!(pass, Pass::Full(_));
        // Each installation approves the repository's .mcp.json servers on
        // its own; a server listed loads in at least one of them.
        let approvals: Vec<McpApproval> = if installs.is_empty() {
            vec![McpApproval::read(&repo, None)]
        } else {
            installs
                .iter()
                .map(|(_, inst)| McpApproval::read(&repo, Some(&inst.config_dir)))
                .collect()
        };
        let probing = if start_probes {
            Probing::Start(&self.store)
        } else {
            Probing::cached(&self.store)
        };
        let repo_sources = repo_sources::repo_sources(&repo, &probing, &|name| {
            approvals.iter().any(|a| a.loads(name))
        });
        let now = Utc::now();
        let installs = installs
            .into_iter()
            .zip(approvals)
            .map(|((i, inst), approval)| {
                let repo_part: u32 = repo_sources
                    .iter()
                    .filter(|s| s.kind != SourceKind::McpServer || approval.loads(&s.name))
                    .map(|s| s.tokens)
                    .sum();
                let mut cwds = self.folder_cwds(&inst.config_dir, full);
                let files = measure::repo_transcripts(&inst.config_dir, &repo, &mut cwds);
                if cwds.changed {
                    let _ = self.store.cache_put(
                        &folder_cwds_key(&inst.config_dir),
                        serde_json::to_value(&cwds.known).unwrap_or_default(),
                        FOLDER_CWDS_TTL,
                    );
                }
                let ms = measure::measurements_of(&files);
                let measured = measure::repo_headline(&ms, now);
                let all = match pass {
                    Pass::Full(Some(known)) | Pass::Cached(Some(known))
                        if known.contains_key(&inst.id) =>
                    {
                        known[&inst.id].clone()
                    }
                    Pass::Full(_) => self.agents[i].sources(&inst, &self.store),
                    Pass::Cached(_) => self.agents[i].sources_cached(&inst, &self.store),
                    Pass::Cheap => {
                        sources::sources_with(
                            &inst,
                            &self.store,
                            sources::Depth::Cheap { recent: &files },
                        )
                        .0
                    }
                };
                let mut machine: Vec<Source> = all
                    .into_iter()
                    .filter(|s| {
                        s.scope == Scope::Machine
                            && s.enabled
                            && s.id != "other"
                            && s.tokens > 0
                            && loads_in(&s.id, &repo)
                    })
                    .collect();
                machine.sort_by(|a, b| b.tokens.cmp(&a.tokens).then(a.name.cmp(&b.name)));
                let heaviest_machine = machine
                    .into_iter()
                    .take(3)
                    .map(|s| {
                        (
                            budget::machine_source_label(&s.name, &inst.config_dir, &self.home),
                            s.tokens,
                        )
                    })
                    .collect();
                RepoInstallBudget {
                    install_id: inst.id,
                    label: inst.label,
                    config_dir: inst.config_dir,
                    measured,
                    repo_part,
                    machine_part: measured.map(|m| m.saturating_sub(repo_part)),
                    heaviest_machine,
                    over: matches!((measured, limit), (Some(m), Some(l)) if m > l),
                    newest_session: ms.iter().map(|m| m.at).filter(|at| *at <= now).max(),
                    recent_window: measure::recent_window(&ms, now),
                }
            })
            .collect();
        Some(RepoBudget {
            repo,
            budget: file,
            installs,
            repo_sources,
        })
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
        let mcp = self.mcp_commands();
        let mut registry = self.store.registry();
        procs::update_registry(&table, &mut registry, &mcp);
        let _ = self.store.save_registry(&registry);
        let mut s = Snapshot::empty(SystemTime::now());
        s.mcp_commands = mcp;
        s.repos = worktrees::repos_from_installs_cached(&installs);
        s.referenced = crate::gc::snapshot::referenced(&installs);
        s.installs = installs;
        s.registry = registry;
        s.tmp_root = self.tmp_root();
        s.disk_low = self.disk_low();
        s.held = self.graveyard().held();
        s.held.extend(crate::watch::state::held_processes(
            &crate::watch::state::watches_dir(self.store.root()),
        ));
        s.set_procs(table);
        s
    }

    /// Command lines of every configured MCP server, across all agents.
    fn mcp_commands(&self) -> Vec<String> {
        self.installs()
            .into_iter()
            .flat_map(|(i, inst)| self.agents[i].mcp_commands(&inst))
            .collect()
    }

    /// Catch Hermes sessions at their first request (only visible until their
    /// second): one indexed read of each Hermes `state.db`.
    pub fn sample_starts(&self) -> usize {
        self.installs()
            .into_iter()
            .filter(|(_, i)| i.agent == AgentKind::Hermes)
            .map(|(_, i)| crate::hermes::starts::record(self.store.root(), &i.id, &i.config_dir))
            .sum()
    }

    /// A cheap look at the processes: remember the helpers of running agents
    /// (so they are known once their agent dies) and return the agents' pids.
    pub fn observe(&self) -> Vec<u32> {
        // Every 10 s: the tree and command lines are enough, no cwds.
        let table = self.procs.list_light();
        let mut registry = self.store.registry();
        let before = registry.clone();
        procs::update_registry(&table, &mut registry, &self.mcp_commands());
        if registry != before {
            let _ = self.store.save_registry(&registry);
        }
        table
            .iter()
            .filter(|p| procs::is_agent(p))
            .map(|p| p.pid)
            .collect()
    }

    /// Every heap on this machine.
    pub fn heaps(&self) -> Vec<Box<dyn Heap + '_>> {
        let mut heaps: Vec<Box<dyn Heap + '_>> = vec![
            Box::new(TmpHeap {
                root: self.tmp_root(),
            }),
            Box::new(OrphanHeap),
            Box::new(IdleSessionHeap::default()),
        ];
        let installs = self.installs();
        let all: Vec<Installation> = installs.iter().map(|(_, i)| i.clone()).collect();
        for repo in worktrees::repos_from_installs_cached(&all) {
            heaps.push(Box::new(WorktreeRecordsHeap { repo: repo.clone() }));
            heaps.push(Box::new(WorktreeHeap { repo }));
        }
        let settings = self.store.settings();
        let claude_dirs: Vec<PathBuf> = all
            .iter()
            .filter(|i| i.agent == AgentKind::Claude)
            .map(|i| i.config_dir.clone())
            .collect();
        // Only caches in linked worktrees and sessions' temp directories may
        // go by themselves; the rest is listed: people build there by hand.
        for (listed_only, auto) in [(false, settings.build_cache_announced), (true, false)] {
            heaps.push(Box::new(BuildCacheHeap {
                config_dirs: claude_dirs.clone(),
                tmp_root: self.tmp_root(),
                home: self.home.clone(),
                listed_only,
                auto,
                born: crate::artifacts::birth_time,
                index_path: Some(self.store.root().join("session_dirs.json")),
                memo: Default::default(),
            }));
        }
        let may_switch_off = settings.auto_switch_off_confirmed;
        for (i, inst) in installs {
            heaps.extend(self.agents[i].heaps(&inst));
            if may_switch_off && inst.agent == AgentKind::Claude {
                heaps.push(Box::new(ContextSourceHeap {
                    inst,
                    store_root: self.store.root().to_path_buf(),
                }));
            }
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
        self.collector().garbage(&self.snapshot())
    }

    /// Everything that may go without the user: old, then young garbage.
    pub fn clean_auto(&self) -> Result<CleanedSummary> {
        let old = self.collect(Generation::Old)?;
        let young = self.collect(Generation::Young)?;
        let summary = CleanedSummary {
            bytes: old.bytes + young.bytes,
            processes: old.processes + young.processes,
            worktrees: old.worktrees + young.worktrees,
            quarantined: old.quarantined + young.quarantined,
            held: old.held + young.held,
            more: old.more || young.more,
            sources: old.sources + young.sources,
            tokens: old.tokens + young.tokens,
            errors: [old.errors, young.errors].concat(),
        };
        let _ = self.store.set_last_clean_errors(&summary.errors);
        Ok(summary)
    }

    /// Best effort: drop scheduler journals of sessions that are gone and old.
    fn prune_sched_journals(&self) {
        let mut live = std::collections::HashSet::new();
        for (_, inst) in self.installs() {
            if inst.agent != AgentKind::Claude {
                continue;
            }
            let Ok(rd) = std::fs::read_dir(inst.config_dir.join("sessions")) else {
                continue;
            };
            for e in rd.flatten() {
                let v = read_json(&e.path());
                if let Some(id) = v.get("sessionId").and_then(|x| x.as_str()) {
                    live.insert(id.to_string());
                }
            }
        }
        let dir = crate::sched::sched_dir(self.store.root());
        crate::sched::journal::prune_stale(&dir, &live, Utc::now());
    }

    /// Collect one generation, and finish graveyard entries whose time is up.
    pub fn collect(&self, generation: Generation) -> Result<CleanedSummary> {
        if !self.store.settings().auto_clean_confirmed {
            return Ok(CleanedSummary::default());
        }
        let _one_at_a_time = self.store.collect_lock()?;
        let graveyard = self.graveyard();
        let mut summary = self.collector().collect(
            Some(generation),
            self.snapshot(),
            self.trasher.as_ref(),
            self.procs.as_ref(),
            &graveyard,
        );
        // Every collection: a suspended helper is ended on time, the cap holds.
        summary.errors.extend(self.expire_graveyard());
        self.prune_sched_journals();
        let mut pacer: PacerState = self.store.read(PACER);
        match generation {
            Generation::Young => pacer.last_young = Some(Utc::now()),
            Generation::Old => pacer.last_old = Some(Utc::now()),
        }
        self.store.write(PACER, &pacer)?;
        let _ = self.store.set_last_clean_errors(&summary.errors);
        Ok(summary)
    }

    /// The next moment something may need collecting: an object outgrowing
    /// its idle time or tenure (its heap's generation), a graveyard entry
    /// expiring (any collection finishes those), the daily old collection.
    /// Agent exits and disk pressure come as events instead. `None` until
    /// automatic cleaning is confirmed.
    pub fn next_due(&self) -> Option<Due> {
        if !self.store.settings().auto_clean_confirmed {
            return None;
        }
        let now = SystemTime::now();
        let pacer: PacerState = self.store.read(PACER);
        let old = Due {
            at: pacer
                .last_old
                .map_or(now, |t| SystemTime::from(t) + pacer::OLD_EVERY),
            generation: Generation::Old,
        };
        // Young heaps only: old objects are collected by the daily old
        // pass (`old` above), and finding when one comes due means git and
        // full size walks of every worktree, transcript and edit history.
        // Doing that on every file change cost far more than an old object
        // waiting a few hours longer.
        let objects = self
            .collector()
            .next_due_in(&self.snapshot(), Some(Generation::Young))
            .map(|(at, generation)| Due { at, generation });
        let graveyard = self.graveyard().next_expiry().map(|t| Due {
            at: SystemTime::from(t),
            generation: Generation::Young,
        });
        [Some(old), objects, graveyard]
            .into_iter()
            .flatten()
            .min_by_key(|d| d.at)
    }

    /// The generation that is due now; nothing before automatic cleaning
    /// is confirmed.
    pub fn pending(&self) -> Option<Generation> {
        if !self.store.settings().auto_clean_confirmed {
            return None;
        }
        pacer::due(&self.store.read(PACER), Utc::now(), self.disk_low())
    }

    /// Finish the watches nobody finished: the backstop for a worker that
    /// died. Errors are journaled, never fatal. Returns how many.
    pub fn finish_stale_watches(&self) -> usize {
        let alive = |pid: u32, start: u64| self.procs.alive(pid, start);
        crate::watch::worker::with_host(&self.store, &self.home, &self.env, &alive, |h| {
            crate::watch::worker::finish_stale(h)
        })
    }

    pub fn graveyard(&self) -> Graveyard {
        Graveyard::new(self.store.root().join("graveyard"))
    }

    /// Put quarantined build caches back for whoever returned: a session
    /// that made the cache runs again, or a live session is in the
    /// directory it came from. A cache that was rebuilt in the meantime is
    /// left in the graveyard. Cheap when no cache is held.
    pub fn restore_returned(&self) -> Vec<Entry> {
        let graveyard = self.graveyard();
        let held: Vec<Entry> = graveyard
            .list()
            .into_iter()
            .filter(|e| {
                e.kind == crate::model::GarbageKind::BuildCache
                    && e.pid.is_none()
                    && e.source.is_none()
            })
            .collect();
        if held.is_empty() {
            return vec![];
        }
        let config_dirs: Vec<PathBuf> = self
            .installs()
            .into_iter()
            .filter(|(_, i)| i.agent == AgentKind::Claude)
            .map(|(_, i)| i.config_dir)
            .collect();
        let live =
            crate::gc::heaps::build_cache::live_sessions(&config_dirs, &self.procs.list_light());
        let mut back = Vec::new();
        for e in held {
            let original = Path::new(&e.original);
            let wanted =
                crate::gc::heaps::build_cache::wanted(original, &e.sessions, &live.ids, &live.cwds);
            // Not into a directory that is gone (its worktree may be in the
            // graveyard too), and not over a cache that was rebuilt.
            if !wanted
                || !original.parent().is_some_and(|p| p.is_dir())
                || std::fs::symlink_metadata(original).is_ok()
            {
                continue;
            }
            let Ok(e) = graveyard.restore(&e.id, self.procs.as_ref()) else {
                continue;
            };
            let _ = self.store.journal(
                &JournalEntry::new("restore-cache", e.original.as_str())
                    .bytes(e.bytes)
                    .label(e.label.as_str())
                    .detail("its session is back"),
            );
            back.push(e);
        }
        back
    }

    /// Less than 10 % or 5 GB free on the home volume.
    pub fn disk_low(&self) -> bool {
        disk_space(&self.home).is_some_and(|(free, total)| {
            free < 5_000_000_000 || (free as f64) < total as f64 * 0.10
        })
    }

    /// Finish graveyard entries whose time is up; returns what failed.
    fn expire_graveyard(&self) -> Vec<String> {
        let free = disk_space(self.store.root()).map(|(f, _)| f);
        let mut errors = Vec::new();
        for (e, result) in
            self.graveyard()
                .expire(Utc::now(), self.disk_low(), free, self.procs.as_ref())
        {
            match result {
                Ok(note) => {
                    let action = if e.pid.is_some() { "end" } else { "reclaim" };
                    let _ = self.store.journal(
                        &JournalEntry::new(action, e.original.as_str())
                            .bytes(e.bytes)
                            .label(e.label.as_str())
                            .detail(note),
                    );
                }
                Err(err) => errors.push(format!("{}: {err:#}", e.label)),
            }
        }
        errors
    }

    /// Put a graveyard entry back where it was.
    pub fn restore(&self, id: &str) -> Result<Entry> {
        let graveyard = self.graveyard();
        // A switched-off source goes back on first. When that fails the
        // entry stays: the cause may be passing (settings being written, an
        // installation not visible to this process), and an entry that can
        // never be restored is removed by expiry.
        if let Some(src) = graveyard.get(id)?.source {
            self.set_enabled(&src.install, &src.id, true)?;
        }
        let e = graveyard.restore(id, self.procs.as_ref())?;
        self.store
            .journal(&JournalEntry::new("restore", e.original.as_str()).bytes(e.bytes))?;
        Ok(e)
    }

    pub fn confirm_auto_clean(&self) -> Result<CleanedSummary> {
        self.store.update_settings(|s| {
            s.auto_clean_confirmed = true;
            s.auto_switch_off_confirmed = true;
            Ok(())
        })?;
        self.clean_auto()
    }

    /// Consent to switching off unused context sources automatically, for
    /// people who confirmed automatic mode before that existed.
    pub fn confirm_auto_switch_off(&self) -> Result<()> {
        self.store.update_settings(|s| {
            s.auto_switch_off_confirmed = true;
            Ok(())
        })
    }

    pub fn set_enabled(&self, install_id: &str, source_id: &str, on: bool) -> Result<()> {
        let (i, inst) = self
            .installs()
            .into_iter()
            .find(|(_, inst)| inst.id == install_id)
            .with_context(|| format!("no installation {install_id}"))?;
        self.agents[i].set_enabled(&inst, &self.store, source_id, on)
    }

    /// Cap what an installation may load at the start of a session: sources
    /// over it are switched off, heaviest unused first. `None` removes the cap.
    pub fn set_budget(&self, install_id: &str, tokens: Option<u32>) -> Result<()> {
        anyhow::ensure!(
            self.installs()
                .iter()
                .any(|(_, inst)| inst.id == install_id),
            "no installation {install_id}"
        );
        self.store.update_settings(|s| {
            match tokens {
                Some(t) => s.max_start_tokens.insert(install_id.to_string(), t),
                None => s.max_start_tokens.remove(install_id),
            };
            Ok(())
        })
    }

    /// Switch off several sources of one installation, each on its own (every
    /// config edit is backed up first). Returns the ids switched off and one
    /// message per source that could not be.
    pub fn switch_off(&self, install_id: &str, source_ids: &[String]) -> SwitchedOff {
        let mut out = SwitchedOff::default();
        for id in source_ids {
            match self.set_enabled(install_id, id, false) {
                Ok(()) => out.done.push(id.clone()),
                Err(e) => out.errors.push(format!("{id}: {e:#}")),
            }
        }
        out
    }

    pub fn terminate_session(&self, pid: u32, start_time: u64) -> Result<()> {
        self.kill(&format!("{pid}:{start_time}"), "end session")
    }

    /// A Hermes process that holds exactly one live session lease (a `hermes`
    /// chat, not the gateway, whose sessions share its process), as Hermes'
    /// own `runtime/active_sessions.json` says, pid and start time checked.
    fn is_own_hermes_session(&self, p: &procs::Proc) -> bool {
        self.installs()
            .into_iter()
            .filter(|(_, i)| i.agent == AgentKind::Hermes)
            .any(|(_, i)| {
                crate::hermes::live::read(&i.config_dir, std::slice::from_ref(p))
                    .is_some_and(|v| v.iter().any(|s| s.pid == p.pid && !s.shared_pid))
            })
    }

    /// End an agent session by hand. Only an agent process: whatever asks
    /// (the app's webview, a script) cannot end any other process with it.
    fn kill(&self, id: &str, action: &str) -> Result<()> {
        let (pid, start) = id.split_once(':').context("bad process id")?;
        let (pid, start): (u32, u64) = (pid.parse()?, start.parse()?);
        let p = self
            .procs
            .list_light()
            .into_iter()
            .find(|p| p.pid == pid && p.start_time == start)
            .with_context(|| format!("process {pid} is no longer running"))?;
        anyhow::ensure!(
            procs::is_agent(&p) || self.is_own_hermes_session(&p),
            "process {pid} is not an agent session"
        );
        let how = procs::terminate(self.procs.as_ref(), pid, start)?;
        self.store.journal(
            &JournalEntry::new(action, id)
                .label(format!("agent session · {}", p.name))
                .detail(format!("{how} · {}", p.cmdline)),
        )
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
                "quarantine" => {
                    s.held += e.bytes;
                    s.quarantined += 1;
                }
                "quarantine-worktree" => {
                    s.held += e.bytes;
                    s.worktrees += 1;
                    s.quarantined += 1;
                }
                "switch-off" => {
                    s.sources += 1;
                    s.tokens += e.tokens;
                }
                "stop" => {
                    s.processes += 1;
                    s.quarantined += 1;
                }
                _ => {}
            }
        }
        s
    }
}

/// Exact command lines of every configured MCP server, for orphan matching.
pub(crate) fn mcp_commands(installs: &[Installation]) -> Vec<String> {
    installs
        .iter()
        .flat_map(|inst| mcp_scopes(&read_json(&claude_json(&inst.config_dir))))
        .flat_map(|(_, servers)| servers)
        .filter_map(|(_, cfg)| mcp_command_line(&cfg))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::sources::fixture::build;
    use crate::claude::ClaudeAgent;
    use crate::cleanup::tests::set_mtime;
    use crate::model::GarbageKind;
    use std::fs;
    use std::path::Path;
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
    fn not_in_a_repo_is_none() {
        let d = tempfile::tempdir().unwrap();
        let e = engine(d.path());
        assert!(e.repo_budget(&d.path().join("nowhere")).is_none());
        assert!(e.repo_budget(d.path()).is_none());
    }

    #[test]
    fn report_lists_over_budget_repos_only() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let cfg = home.join(".claude");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("CLAUDE.md"), "m".repeat(4000)).unwrap();
        let mk = |name: &str, budget: Option<u32>| {
            let repo = d.path().join(name);
            fs::create_dir_all(repo.join(".git")).unwrap();
            if let Some(b) = budget {
                fs::write(
                    repo.join(".agent-gc.toml"),
                    format!("[budget]\nmax_start_tokens = {b}\n"),
                )
                .unwrap();
            }
            let proj = cfg
                .join("projects")
                .join(crate::claude::measure::encode_project_dir(&repo));
            fs::create_dir_all(&proj).unwrap();
            let user = serde_json::json!({"type":"user","cwd":repo});
            let asst = serde_json::json!({"type":"assistant","isSidechain":false,
                "sessionId":"s1","timestamp":Utc::now().to_rfc3339(),
                "message":{"usage":{"input_tokens":9000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}});
            fs::write(proj.join("s1.jsonl"), format!("{user}\n{asst}\n")).unwrap();
            repo
        };
        let over = mk("over", Some(5000));
        mk("under", Some(20000));
        mk("nofile", None);
        let r = engine(&home).scan();
        assert_eq!(r.repo_budgets.len(), 1, "{:?}", r.repo_budgets);
        assert_eq!(r.repo_budgets[0].repo, over);
        assert!(r.repo_budgets[0].line.starts_with("repo budget: 9k of 5k"));
        assert!(!r.repo_budgets[0].install.is_empty());
    }

    #[test]
    fn two_installations_share_repo_part_differ_in_machine_part() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let repo = d.path().join("app");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("CLAUDE.md"), "r".repeat(4000)).unwrap();
        fs::write(
            repo.join(".agent-gc.toml"),
            "[budget]\nmax_start_tokens = 5000\n",
        )
        .unwrap();
        for (name, claude_md, start) in [("a", 4000, 4000u32), ("b", 12000, 9000)] {
            let cfg = home.join(format!(".claude-{name}"));
            let proj = cfg
                .join("projects")
                .join(crate::claude::measure::encode_project_dir(&repo));
            fs::create_dir_all(&proj).unwrap();
            fs::write(cfg.join("CLAUDE.md"), "m".repeat(claude_md)).unwrap();
            let user = serde_json::json!({"type":"user","cwd":repo});
            let asst = serde_json::json!({"type":"assistant","isSidechain":false,
                "sessionId":"s1","timestamp":Utc::now().to_rfc3339(),
                "message":{"usage":{"input_tokens":start,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}});
            fs::write(proj.join("s1.jsonl"), format!("{user}\n{asst}\n")).unwrap();
        }
        let e = engine(&home);
        let r = e.repo_budget(&repo.join("src")).unwrap();
        assert_eq!(r.repo, repo);
        assert_eq!(r.budget, crate::budget::BudgetFile::Budget(5000));
        assert!(!r.repo_sources.is_empty());
        assert_eq!(r.installs.len(), 2);
        let repo_sum: u32 = r.repo_sources.iter().map(|s| s.tokens).sum();
        let a = r.installs.iter().find(|i| i.label.ends_with("-a")).unwrap();
        let b = r.installs.iter().find(|i| i.label.ends_with("-b")).unwrap();
        assert_eq!(a.repo_part, repo_sum);
        assert_eq!(b.repo_part, repo_sum);
        assert_eq!(a.measured, Some(4000));
        assert_eq!(b.measured, Some(9000));
        assert_eq!(a.machine_part, Some(4000 - repo_sum));
        assert_eq!(b.machine_part, Some(9000 - repo_sum));
        assert!(!a.over && b.over);
        assert!(a.config_dir.ends_with(".claude-a"));
        assert!(b.heaviest_machine.len() <= 3);
        assert!(b
            .heaviest_machine
            .iter()
            .all(|(n, _)| n != "system & other"));
        assert!(b
            .heaviest_machine
            .iter()
            .any(|(n, _)| n == "~/.claude-b/CLAUDE.md"));
        assert!(b.heaviest_machine.iter().all(|(n, _)| n != "CLAUDE.md"));
    }

    /// A repo with one 9k session in `home/.claude-a`, plus things the
    /// session-start path must leave alone: a slow MCP server that leaves a
    /// marker when started, a transcript of another project and one of
    /// another installation, both named pipes (reading one blocks).
    #[cfg(unix)]
    fn hook_fixture(d: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        use crate::claude::measure::tests::fifo;
        let home = d.join("home");
        let repo = d.join("app");
        let marker = d.join("started");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join("CLAUDE.md"), "r".repeat(4000)).unwrap();
        let slow = serde_json::json!({"command": "bash",
            "args": ["-c", format!("touch '{}'; sleep 5", marker.display())]});
        fs::write(
            repo.join(".mcp.json"),
            serde_json::json!({"mcpServers": {"repo-slow": slow}}).to_string(),
        )
        .unwrap();
        fs::create_dir_all(repo.join(".claude")).unwrap();
        fs::write(
            repo.join(".claude/settings.local.json"),
            r#"{"enableAllProjectMcpServers": true}"#,
        )
        .unwrap();
        let cfg = home.join(".claude-a");
        let proj = cfg
            .join("projects")
            .join(crate::claude::measure::encode_project_dir(&repo));
        fs::create_dir_all(&proj).unwrap();
        fs::write(cfg.join("CLAUDE.md"), "m".repeat(12000)).unwrap();
        fs::write(
            cfg.join(".claude.json"),
            serde_json::json!({"mcpServers": {"slow": slow}}).to_string(),
        )
        .unwrap();
        let user = serde_json::json!({"type":"user","cwd":repo});
        let asst = serde_json::json!({"type":"assistant","isSidechain":false,
            "sessionId":"s1","timestamp":Utc::now().to_rfc3339(),
            "message":{"usage":{"input_tokens":9000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}});
        fs::write(proj.join("s1.jsonl"), format!("{user}\n{asst}\n")).unwrap();
        fifo(&cfg.join("projects/-elsewhere/x.jsonl"));
        let other = home.join(".claude-b");
        fs::create_dir_all(other.join("projects/p")).unwrap();
        fs::write(
            other.join("projects/p/ok.jsonl"),
            format!("{user}\n{asst}\n"),
        )
        .unwrap();
        fifo(
            &other
                .join("projects")
                .join(crate::claude::measure::encode_project_dir(&repo))
                .join("y.jsonl"),
        );
        (home, repo, cfg, marker)
    }

    #[test]
    fn repo_part_counts_mcp_servers_the_installation_approved() {
        use crate::claude::sources::fixture::fixture_path;
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let repo = d.path().join("app");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join("CLAUDE.md"), "r".repeat(4000)).unwrap();
        fs::write(
            repo.join(".mcp.json"),
            serde_json::json!({"mcpServers": {"db":
                {"command": fixture_path("fake_mcp.sh"), "args": []}}})
            .to_string(),
        )
        .unwrap();
        for name in ["a", "b"] {
            let cfg = home.join(format!(".claude-{name}"));
            fs::create_dir_all(cfg.join("projects/p")).unwrap();
            fs::write(cfg.join("projects/p/s.jsonl"), "{}\n").unwrap();
        }
        fs::write(
            home.join(".claude-a/.claude.json"),
            serde_json::json!({"projects": {repo.display().to_string():
                {"enabledMcpjsonServers": ["db"], "hasTrustDialogAccepted": true}}})
            .to_string(),
        )
        .unwrap();
        let r = engine(&home).repo_budget(&repo).unwrap();
        let db = r
            .repo_sources
            .iter()
            .find(|s| s.id == "repo:mcp:db")
            .unwrap();
        assert!(db.tokens > 0);
        let a = r.installs.iter().find(|i| i.label.ends_with("-a")).unwrap();
        let b = r.installs.iter().find(|i| i.label.ends_with("-b")).unwrap();
        assert_eq!(a.repo_part, b.repo_part + db.tokens);
    }

    #[test]
    fn relative_repo_server_counts_in_repo_part_and_at_start() {
        use crate::claude::sources::fixture::write_server;
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let repo = d.path().join("app");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join(".claude")).unwrap();
        let tools = r#"[{"name":"q","description":"query","inputSchema":{"type":"object"}}]"#;
        write_server(&repo, tools, &d.path().join("started"));
        fs::write(
            repo.join(".mcp.json"),
            r#"{"mcpServers":{"local":{"command":"./srv.sh"}}}"#,
        )
        .unwrap();
        fs::write(
            repo.join(".claude/settings.local.json"),
            r#"{"enableAllProjectMcpServers": true}"#,
        )
        .unwrap();
        let cfg = home.join(".claude-a");
        fs::create_dir_all(cfg.join("projects/p")).unwrap();
        fs::write(cfg.join("projects/p/s.jsonl"), "{}\n").unwrap();
        fs::write(
            cfg.join(".claude.json"),
            serde_json::json!({"projects": {repo.display().to_string():
                {"hasTrustDialogAccepted": true}}})
            .to_string(),
        )
        .unwrap();
        let schema = crate::claude::sources::estimate_tokens_n(
            serde_json::from_str::<serde_json::Value>(tools)
                .unwrap()
                .to_string()
                .chars()
                .count(),
        );
        let e = engine(&home);
        let r = e.repo_budget(&repo).unwrap();
        let s = r
            .repo_sources
            .iter()
            .find(|s| s.id == "repo:mcp:local")
            .unwrap();
        assert!(s.flags.is_empty(), "{s:?}");
        assert_eq!(s.tokens, schema);
        assert_eq!(r.installs[0].repo_part, schema);
        // The session-start hook (cache only) finds the same result.
        let r = e.repo_budget_at_start(&repo, &cfg).unwrap();
        let s = r
            .repo_sources
            .iter()
            .find(|s| s.id == "repo:mcp:local")
            .unwrap();
        assert_eq!(s.tokens, schema);
    }

    /// Delegates to Claude Code, counting how often the sources are sized.
    struct Counting(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl Agent for Counting {
        fn discover(&self, home: &Path, env: &HashMap<String, String>) -> Vec<Installation> {
            ClaudeAgent.discover(home, env)
        }
        fn measured(&self, inst: &Installation) -> Vec<crate::model::Measurement> {
            ClaudeAgent.measured(inst)
        }
        fn sources(&self, inst: &Installation, store: &Store) -> Vec<Source> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ClaudeAgent.sources(inst, store)
        }
        fn set_enabled(&self, i: &Installation, s: &Store, id: &str, on: bool) -> Result<()> {
            ClaudeAgent.set_enabled(i, s, id, on)
        }
    }

    #[test]
    fn scan_sizes_each_installation_once() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let cfg = home.join(".claude");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("CLAUDE.md"), "m".repeat(4000)).unwrap();
        let mut repos = Vec::new();
        for (name, b) in [("over", 5000), ("under", 20000), ("third", 1000)] {
            let repo = d.path().join(name);
            fs::create_dir_all(repo.join(".git")).unwrap();
            fs::write(
                repo.join(".agent-gc.toml"),
                format!("[budget]\nmax_start_tokens = {b}\n"),
            )
            .unwrap();
            let proj = cfg
                .join("projects")
                .join(crate::claude::measure::encode_project_dir(&repo));
            fs::create_dir_all(&proj).unwrap();
            let user = serde_json::json!({"type":"user","cwd":repo});
            let asst = serde_json::json!({"type":"assistant","isSidechain":false,
                "sessionId":"s1","timestamp":Utc::now().to_rfc3339(),
                "message":{"usage":{"input_tokens":9000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}});
            fs::write(proj.join("s1.jsonl"), format!("{user}\n{asst}\n")).unwrap();
            repos.push(repo);
        }
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut e = engine(&home);
        e.agents = vec![Box::new(Counting(count.clone()))];
        let (r, here) = e.scan_here(Some(&repos[1]));
        assert_eq!(r.repo_budgets.len(), 2, "{:?}", r.repo_budgets);
        let here = here.unwrap();
        assert_eq!(here.repo, repos[1]);
        assert_eq!(here.installs[0].measured, Some(9000));
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn project_servers_load_only_in_their_folder() {
        let repo = Path::new("/w/app");
        assert!(loads_in("mcp:global:x", repo));
        assert!(loads_in("plugin:a@b", repo));
        assert!(loads_in("instructions:CLAUDE.md", repo));
        assert!(loads_in("mcp:/w/app:x", repo));
        assert!(loads_in("mcp:/w/app/sub:x", repo));
        assert!(!loads_in("mcp:/w/app-old:x", repo));
        assert!(!loads_in("mcp:/w:x", repo));
        assert!(!loads_in("mcp:/elsewhere:x", repo));
    }

    #[test]
    fn heaviest_machine_skips_other_projects_servers_and_zeroes() {
        use crate::claude::sources::fixture::fixture_path;
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let repo = d.path().join("app");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let cfg = home.join(".claude-a");
        let proj = cfg
            .join("projects")
            .join(crate::claude::measure::encode_project_dir(&repo));
        fs::create_dir_all(&proj).unwrap();
        fs::write(cfg.join("CLAUDE.md"), "m".repeat(12000)).unwrap();
        let fake =
            |arg: &str| serde_json::json!({"command": fixture_path("fake_mcp.sh"), "args": [arg]});
        fs::write(
            cfg.join(".claude.json"),
            serde_json::json!({
                "mcpServers": {"remote": {"type": "http", "url": "https://x"}},
                "projects": {
                    "/elsewhere/other": {"mcpServers": {"theirs": fake("1")}},
                    repo.join("sub").display().to_string(): {"mcpServers": {"ours": fake("2")}}
                }
            })
            .to_string(),
        )
        .unwrap();
        let user = serde_json::json!({"type":"user","cwd":repo});
        let asst = serde_json::json!({"type":"assistant","isSidechain":false,
            "sessionId":"s1","timestamp":Utc::now().to_rfc3339(),
            "message":{"usage":{"input_tokens":9000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}});
        fs::write(proj.join("s1.jsonl"), format!("{user}\n{asst}\n")).unwrap();
        let r = engine(&home).repo_budget(&repo).unwrap();
        let names: Vec<&str> = r.installs[0]
            .heaviest_machine
            .iter()
            .map(|(n, _)| n.as_str())
            .collect();
        assert!(names.iter().any(|n| n.starts_with("ours")), "{names:?}");
        assert!(!names.iter().any(|n| n.starts_with("theirs")), "{names:?}");
        assert!(!names.iter().any(|n| n.starts_with("remote")), "{names:?}");
        assert!(r.installs[0].heaviest_machine.iter().all(|(_, t)| *t > 0));
    }

    #[cfg(unix)]
    #[test]
    fn session_start_budget_is_cheap() {
        use crate::claude::measure::tests::within;
        let d = tempfile::tempdir().unwrap();
        let (home, repo, cfg, marker) = hook_fixture(d.path());
        let start = std::time::Instant::now();
        let r = within(8, move || engine(&home).repo_budget_at_start(&repo, &cfg)).unwrap();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!marker.exists(), "an MCP server was started");
        assert_eq!(r.installs.len(), 1);
        assert_eq!(r.installs[0].measured, Some(9000));
        assert!(r.installs[0]
            .heaviest_machine
            .iter()
            .any(|(n, _)| n.ends_with(".claude-a/CLAUDE.md")));
    }

    #[test]
    fn switch_off_takes_every_unused_source_and_each_can_come_back() {
        let f = build();
        let e = engine(f._home.path());
        let report = e.scan();
        let inst = &report.installs[0];
        let idle: Vec<String> = inst
            .sources
            .iter()
            .filter(|s| s.idle())
            .map(|s| s.id.clone())
            .collect();
        assert!(
            idle.len() >= 2,
            "fixture should have unused sources: {idle:?}"
        );
        let mut ids = idle.clone();
        ids.push("nonsense".into());
        let r = e.switch_off(&inst.install.id, &ids);
        assert_eq!(r.done, idle);
        assert_eq!(r.errors.len(), 1, "{:?}", r.errors);
        let after = e.scan();
        let after = &after.installs[0];
        assert!(!after.sources.iter().any(|s| s.idle()));
        for id in &idle {
            let s = after.sources.iter().find(|s| &s.id == id).unwrap();
            assert!(!s.enabled, "{id} still on");
        }
        e.set_enabled(&inst.install.id, &idle[0], true).unwrap();
        assert!(e.scan().installs[0]
            .sources
            .iter()
            .any(|s| s.id == idle[0] && s.enabled));
    }

    /// Every source of the fixture installation first seen 60 days ago.
    fn age_sources(e: &Engine) -> String {
        let report = e.scan();
        let inst = report.installs[0].install.id.clone();
        for s in &report.installs[0].sources {
            e.store
                .set_first_seen(
                    &format!("enabled:{inst}#{}", s.id),
                    Utc::now() - chrono::Duration::days(60),
                )
                .unwrap();
        }
        inst
    }

    fn enabled_ids(e: &Engine) -> Vec<String> {
        e.scan().installs[0]
            .sources
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.id.clone())
            .collect()
    }

    #[test]
    fn restore_switches_source_back_on_and_spares_it() {
        let f = build();
        let e = engine(f._home.path());
        let inst = age_sources(&e);
        let before = enabled_ids(&e);
        e.confirm_auto_clean().unwrap();
        let off: Vec<_> = before
            .iter()
            .filter(|id| !enabled_ids(&e).contains(id))
            .cloned()
            .collect();
        assert!(!off.is_empty(), "something was switched off");
        let entry = e
            .graveyard()
            .list()
            .into_iter()
            .find(|g| g.source.is_some())
            .unwrap();
        let src = entry.source.clone().unwrap();
        assert_eq!(src.install, inst);
        assert!(!enabled_ids(&e).contains(&src.id));
        e.restore(&entry.id).unwrap();
        assert!(enabled_ids(&e).contains(&src.id));
        assert!(e.graveyard().get(&entry.id).unwrap().spared);
        e.collect(Generation::Old).unwrap();
        e.collect(Generation::Young).unwrap();
        assert!(enabled_ids(&e).contains(&src.id), "spared: not taken again");
        let j = e
            .store
            .journal_since(Utc::now() - chrono::Duration::minutes(1));
        assert!(j.iter().any(|x| x.action == "restore"));
    }

    #[test]
    fn old_confirmation_does_not_switch_off_sources() {
        let f = build();
        let e = engine(f._home.path());
        let before = {
            age_sources(&e);
            enabled_ids(&e)
        };
        e.store
            .save_settings(&crate::store::Settings {
                auto_clean_confirmed: true,
                ..crate::store::Settings::default()
            })
            .unwrap();
        e.collect(Generation::Old).unwrap();
        assert_eq!(enabled_ids(&e), before, "no consent: nothing switched off");
        assert!(e.next_due().is_some());
        e.confirm_auto_switch_off().unwrap();
        e.collect(Generation::Old).unwrap();
        assert!(enabled_ids(&e).len() < before.len(), "consent given");
    }

    #[test]
    fn confirm_auto_clean_grants_both() {
        let f = build();
        let e = engine(f._home.path());
        let s = e.store.settings();
        assert!(!s.auto_clean_confirmed && !s.auto_switch_off_confirmed);
        e.confirm_auto_clean().unwrap();
        let s = e.store.settings();
        assert!(s.auto_clean_confirmed && s.auto_switch_off_confirmed);
        assert!(e.scan().auto_switch_off_confirmed);
    }

    #[test]
    fn failed_restore_of_source_keeps_entry() {
        let f = build();
        let e = engine(f._home.path());
        let inst = age_sources(&e);
        let entry = e
            .graveyard()
            .put_source(
                crate::gc::graveyard::SourceRef {
                    install: inst,
                    id: "nonsense:gone".into(),
                    tokens: 5,
                },
                "gone",
                std::time::Duration::from_secs(3600),
            )
            .unwrap();
        assert!(e.restore(&entry.id).is_err());
        // Kept: the failure may be transient; expiry removes dead entries.
        assert!(e.graveyard().get(&entry.id).is_ok(), "entry dropped");
    }

    #[test]
    fn summary_counts_switched_off_sources_and_tokens() {
        let f = build();
        let e = engine(f._home.path());
        age_sources(&e);
        let s = e.confirm_auto_clean().unwrap();
        let entries: Vec<_> = e
            .graveyard()
            .list()
            .into_iter()
            .filter_map(|g| g.source)
            .collect();
        assert!(!entries.is_empty());
        assert_eq!(s.sources as usize, entries.len(), "{s:?}");
        assert_eq!(s.tokens, entries.iter().map(|r| r.tokens).sum::<u32>());
        assert!(s.tokens > 0);
        assert_eq!(s.bytes, 0, "tokens are not bytes");
        assert!(s.touched());
        assert_eq!(s.quarantined, 0, "sources are not quarantined files");
        let today = e.scan().cleaned_today;
        assert_eq!(today.sources, s.sources);
        assert_eq!(today.tokens, s.tokens);
        assert_eq!(today.quarantined, 0);
    }

    #[test]
    fn manual_toggle_is_not_an_automatic_switch_off() {
        let f = build();
        let e = engine(f._home.path());
        let report = e.scan();
        let inst = &report.installs[0];
        e.set_enabled(&inst.install.id, "plugin:tiny@m", false)
            .unwrap();
        let today = e.scan().cleaned_today;
        assert_eq!((today.sources, today.tokens), (0, 0));
    }

    #[test]
    fn set_budget_stores_and_clears_by_installation() {
        let f = build();
        let e = engine(f._home.path());
        let inst = e.scan().installs[0].install.id.clone();
        e.set_budget(&inst, Some(40_000)).unwrap();
        assert_eq!(
            e.store.settings().max_start_tokens.get(&inst),
            Some(&40_000)
        );
        e.set_budget(&inst, None).unwrap();
        assert!(e.store.settings().max_start_tokens.is_empty());
        assert!(e.set_budget("claude:nope", Some(1)).is_err());
    }

    #[test]
    fn build_caches_are_automatic_only_after_the_announcement() {
        let f = build();
        let home = f._home.path();
        let e = engine(home);
        let config = e.scan().installs[0].install.config_dir.clone();
        let wt = home.join("wt");
        fs::create_dir_all(wt.join("target")).unwrap();
        fs::write(wt.join(".git"), "gitdir: /r/.git/worktrees/wt\n").unwrap();
        fs::write(
            wt.join("target/CACHEDIR.TAG"),
            format!("{}\n", crate::artifacts::CACHE_SIGNATURE),
        )
        .unwrap();
        let started: chrono::DateTime<chrono::Utc> =
            (SystemTime::now() - std::time::Duration::from_secs(3600)).into();
        fs::create_dir_all(config.join("projects/p")).unwrap();
        fs::write(
            config.join("projects/p/s1.jsonl"),
            // It started an hour ago and was at work until just now.
            format!(
                "{{\"cwd\":\"{0}\",\"timestamp\":\"{1}\"}}\n{{\"cwd\":\"{0}\",\"timestamp\":\"{2}\"}}\n",
                wt.display(),
                started.to_rfc3339(),
                chrono::Utc::now().to_rfc3339()
            ),
        )
        .unwrap();
        let caches = |e: &Engine| -> Vec<GarbageItem> {
            e.garbage()
                .into_iter()
                .filter(|g| g.kind == GarbageKind::BuildCache)
                .collect()
        };
        let before = caches(&e);
        assert_eq!(before.len(), 1, "{before:?}");
        assert!(!before[0].auto);
        e.store
            .update_settings(|s| {
                s.build_cache_announced = true;
                Ok(())
            })
            .unwrap();
        assert!(caches(&e)[0].auto);
    }

    struct OneAgent(u32);
    impl ProcessTable for OneAgent {
        fn list(&self) -> Vec<procs::Proc> {
            vec![procs::Proc {
                pid: self.0,
                ppid: 1,
                name: "claude".into(),
                cmdline: "claude".into(),
                start_time: 1,
                cwd: None,
                rss: 0,
                stopped: false,
            }]
        }
    }

    /// An engine with a quarantined build cache of session `s1` that came
    /// from `<home>/wt/target`, and one running agent (pid 77).
    fn with_quarantined_cache(home: &Path) -> (Engine, PathBuf, PathBuf) {
        let mut e = engine(home);
        e.procs = Box::new(OneAgent(77));
        let config = e.scan().installs[0].install.config_dir.clone();
        let cache = fs::canonicalize(home).unwrap().join("wt/target");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("blob"), "x".repeat(100)).unwrap();
        let g = e.graveyard();
        let entry = g
            .put_path(
                GarbageKind::BuildCache,
                &cache,
                "build cache",
                crate::gc::graveyard::TTL_CACHE,
                &[],
            )
            .unwrap();
        g.tag_sessions(&entry.id, &["s1".to_string()]).unwrap();
        assert!(!cache.exists());
        (e, config, cache)
    }

    fn session_file(config: &Path, pid: u32, id: &str, cwd: &Path) {
        fs::create_dir_all(config.join("sessions")).unwrap();
        fs::write(
            config.join(format!("sessions/{pid}.json")),
            format!(
                "{{\"pid\":{pid},\"sessionId\":\"{id}\",\"cwd\":\"{}\"}}",
                cwd.display()
            ),
        )
        .unwrap();
    }

    #[test]
    fn returning_session_gets_its_cache_back() {
        let f = build();
        let (e, config, cache) = with_quarantined_cache(f._home.path());
        session_file(&config, 77, "s1", Path::new("/elsewhere"));
        let back = e.restore_returned();
        assert_eq!(back.len(), 1);
        assert!(cache.join("blob").exists());
        assert!(e.graveyard().list().is_empty());
        let journal = e.store.journal_since(chrono::DateTime::UNIX_EPOCH);
        assert!(journal
            .iter()
            .any(|j| j.action == "restore-cache" && j.target == cache.display().to_string()));
    }

    #[test]
    fn an_agent_in_the_directory_gets_the_cache_back() {
        let f = build();
        let (e, config, cache) = with_quarantined_cache(f._home.path());
        session_file(&config, 77, "another", &cache.parent().unwrap().join("src"));
        assert_eq!(e.restore_returned().len(), 1);
        assert!(cache.exists());
    }

    #[test]
    fn nobody_returned_nothing_is_restored() {
        let f = build();
        let (e, config, cache) = with_quarantined_cache(f._home.path());
        session_file(&config, 77, "another", Path::new("/elsewhere"));
        assert!(e.restore_returned().is_empty());
        assert!(!cache.exists());
        assert_eq!(e.graveyard().list().len(), 1);
    }

    #[test]
    fn a_rebuilt_cache_is_left_alone() {
        let f = build();
        let (e, config, cache) = with_quarantined_cache(f._home.path());
        session_file(&config, 77, "s1", Path::new("/elsewhere"));
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("new"), "n").unwrap();
        assert!(e.restore_returned().is_empty());
        assert!(cache.join("new").exists());
        assert!(!cache.join("blob").exists());
        assert_eq!(e.graveyard().list().len(), 1);
    }

    #[test]
    fn a_cache_whose_directory_is_gone_is_not_restored() {
        let f = build();
        let (e, config, cache) = with_quarantined_cache(f._home.path());
        session_file(&config, 77, "s1", Path::new("/elsewhere"));
        fs::remove_dir_all(cache.parent().unwrap()).unwrap();
        assert!(e.restore_returned().is_empty());
        assert!(!cache.parent().unwrap().exists());
        assert_eq!(e.graveyard().list().len(), 1);
    }

    #[test]
    fn other_kinds_are_never_auto_restored() {
        let f = build();
        let home = f._home.path();
        let mut e = engine(home);
        e.procs = Box::new(OneAgent(77));
        let config = e.scan().installs[0].install.config_dir.clone();
        let dir = fs::canonicalize(home).unwrap().join("wt/thing");
        fs::create_dir_all(&dir).unwrap();
        let g = e.graveyard();
        let entry = g
            .put_path(
                GarbageKind::TmpDir,
                &dir,
                "t",
                crate::gc::graveyard::TTL_TEMP,
                &[],
            )
            .unwrap();
        g.tag_sessions(&entry.id, &["s1".to_string()]).unwrap();
        session_file(&config, 77, "s1", dir.parent().unwrap());
        assert!(e.restore_returned().is_empty());
        assert!(!dir.exists());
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
        assert!(summary.held >= 2000, "{summary:?}");
        assert!(!s.exists());
        assert!(e.store.settings().auto_clean_confirmed);
        assert!(e.scan().cleaned_today.held >= 2000);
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
        let f = build();
        let home = f._home.path();
        let leftover = f.inst.config_dir.join("plugins/cache/temp_git_1");
        fs::create_dir_all(&leftover).unwrap();
        set_mtime(
            &leftover,
            SystemTime::now() - std::time::Duration::from_secs(3 * 86400),
        );
        let e = engine(home);
        // The graveyard cannot be created: a file is in its way.
        fs::write(e.store.root().join("graveyard"), "in the way").unwrap();
        e.confirm_auto_clean().unwrap();
        let r = e.scan();
        assert!(
            r.clean_errors
                .iter()
                .any(|m| m.contains("interrupted plugin install")),
            "{:?}",
            r.clean_errors
        );
        assert!(leftover.exists(), "kept when it cannot be quarantined");
    }

    #[test]
    fn pending_follows_the_pacer() {
        let f = build();
        let e = engine(f._home.path());
        assert_eq!(e.pending(), None, "nothing before confirmation");
        e.confirm_auto_clean().unwrap();
        assert_eq!(e.pending(), None, "both generations just ran");
        let mut st: PacerState = e.store.read(PACER);
        st.last_young = Some(Utc::now() - chrono::Duration::minutes(20));
        e.store.write(PACER, &st).unwrap();
        assert_eq!(e.pending(), Some(Generation::Young));
        e.collect(Generation::Young).unwrap();
        assert_eq!(e.pending(), None);
    }

    #[test]
    fn young_collection_finishes_expired_entries() {
        let f = build();
        let e = engine(f._home.path());
        e.confirm_auto_clean().unwrap();
        let file = f._home.path().join("old.txt");
        fs::write(&file, "x").unwrap();
        e.graveyard()
            .put_path(
                GarbageKind::Transcript,
                &file,
                "old",
                std::time::Duration::ZERO,
                &[],
            )
            .unwrap();
        e.collect(Generation::Young).unwrap();
        assert!(e.graveyard().list().is_empty());
    }

    #[test]
    fn freed_and_held_bytes_are_counted_apart() {
        let f = build();
        let home = f._home.path();
        old_session(home, "s1");
        let e = engine(home);
        let s = e.confirm_auto_clean().unwrap();
        assert_eq!(s.bytes, 0, "{s:?}");
        assert!(s.held >= 2000, "{s:?}");
        let today = e.scan().cleaned_today;
        assert_eq!(today.bytes, 0);
        assert!(today.held >= 2000);
    }

    #[test]
    fn next_due_includes_graveyard_and_daily_old() {
        let f = build();
        let e = engine(f._home.path());
        assert_eq!(e.next_due(), None, "nothing is due before confirmation");
        e.confirm_auto_clean().unwrap();
        let day = std::time::Duration::from_secs(86400);
        let due = e.next_due().unwrap();
        assert_eq!(due.generation, Generation::Old);
        assert!(due.at > SystemTime::now() + day - std::time::Duration::from_secs(60));
        let file = f._home.path().join("x.txt");
        fs::write(&file, "x").unwrap();
        e.graveyard()
            .put_path(
                GarbageKind::Transcript,
                &file,
                "x",
                std::time::Duration::from_secs(7200),
                &[],
            )
            .unwrap();
        let due = e.next_due().unwrap();
        assert_eq!(due.generation, Generation::Young);
        let due = due.at;
        let in2h = SystemTime::now() + std::time::Duration::from_secs(7200);
        assert!(due <= in2h && due > in2h - std::time::Duration::from_secs(60));
    }

    #[test]
    fn collect_waits_for_lock() {
        let f = build();
        let e = engine(f._home.path());
        e.confirm_auto_clean().unwrap();
        let other = Store::open(e.store.root().to_path_buf()).unwrap();
        let held = other.collect_lock().unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(held);
        });
        let started = std::time::Instant::now();
        e.collect(Generation::Young).unwrap();
        assert!(started.elapsed() >= std::time::Duration::from_millis(250));
        t.join().unwrap();
    }

    #[test]
    fn restore_brings_tmp_back() {
        let f = build();
        let home = f._home.path();
        let s = old_session(home, "s1");
        let e = engine(home);
        let summary = e.confirm_auto_clean().unwrap();
        assert!(!s.exists());
        let r = e.scan();
        assert_eq!(r.restorable.len(), 1, "{summary:?}");
        assert_eq!(r.cleaned_today.quarantined, 1);
        e.restore(&r.restorable[0].id).unwrap();
        assert_eq!(fs::read_to_string(s.join("out.txt")).unwrap().len(), 2000);
        assert!(e.scan().restorable.is_empty());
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

    #[test]
    fn the_service_finishes_a_stale_watch() {
        use crate::run::files::Before;
        use crate::watch::state::{self, Watch};
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let mut e = engine(&home);
        e.env.insert(
            "AGENT_GC_RUN_DIR".into(),
            d.path().join("runs").display().to_string(),
        );
        let dir = state::watches_dir(e.store.root());
        state::open_or_create(
            &dir,
            Watch {
                id: "4000000-1".into(),
                claude_pid: 4_000_000,
                claude_start: 1,
                cwd: home.clone(),
                before: Before {
                    project: None,
                    worktrees: None,
                    caches: Default::default(),
                },
                caches_scanned: true,
                sessions: vec![],
                created: chrono::Utc::now(),
            },
        )
        .unwrap();
        assert_eq!(e.finish_stale_watches(), 1);
        assert!(state::get(&dir, "4000000-1").is_none());
        assert_eq!(e.finish_stale_watches(), 0);
    }

    #[test]
    fn orphan_heap_skips_watch_held_process() {
        use crate::gc::heaps::OrphanHeap;
        use crate::gc::testkit::garbage_of;
        use crate::run::files::Before;
        use crate::watch::state::{self, Recorded, Watch};
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let e = engine(&home);
        let cmd = "npx -y @bitbonsai/mcpvault /vault";
        let orphan = procs::Proc {
            pid: 200,
            ppid: 1,
            name: "npx".into(),
            cmdline: cmd.into(),
            start_time: 9,
            cwd: None,
            rss: 1000,
            stopped: false,
        };
        let with = |s: &mut crate::gc::snapshot::Snapshot| {
            s.set_procs(vec![orphan.clone()]);
            s.mcp_commands = vec![cmd.to_string()];
        };
        let mut s = e.snapshot();
        with(&mut s);
        assert_eq!(garbage_of(OrphanHeap, s).len(), 1, "control: an orphan");
        let dir = state::watches_dir(e.store.root());
        state::open_or_create(
            &dir,
            Watch {
                id: "1-1".into(),
                claude_pid: 1,
                claude_start: 1,
                cwd: home.clone(),
                before: Before {
                    project: None,
                    worktrees: None,
                    caches: Default::default(),
                },
                caches_scanned: true,
                sessions: vec![],
                created: chrono::Utc::now(),
            },
        )
        .unwrap();
        state::record(
            &dir,
            "1-1",
            &[Recorded {
                pid: 200,
                start: 9,
                cwd: None,
            }],
        )
        .unwrap();
        let mut s = e.snapshot();
        assert!(s.held.contains("200:9"));
        with(&mut s);
        assert!(garbage_of(OrphanHeap, s).is_empty());
    }
}
