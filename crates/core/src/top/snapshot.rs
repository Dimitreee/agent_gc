//! Snapshot of live Claude Code sessions and their subagents for `top`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration as StdDuration, Instant, SystemTime};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use super::limits::{
    best_snapshot, group_by_account, is_fresh, read_snapshot, snapshot_path, split, window_start,
    AccountLimits, Share, Snapshot,
};
use super::sessions::{read_sessions, LiveSession};
use super::stall::{diagnose_with, Configured, IdleTracker, Stall};
use super::subagents::{parent_of, read_subagents};
use super::transcript::{count_compactions_until, PendingTool, TranscriptReader, TranscriptStats};
use crate::model::{AgentKind, Installation};
use crate::procs::{descendants, is_agent, Proc, ProcInfo};

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Load {
    Normal,
    Warn,
    Alert,
}

#[derive(Clone, Copy)]
pub struct Thresholds {
    pub warn: u32,
    pub alert: u32,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct TranscriptStatsView {
    pub ctx_tokens: Option<u32>,
    pub model: Option<String>,
    pub last_activity: Option<DateTime<Utc>>,
    pub compactions: Option<u32>,
    pub dangling_tool_use: bool,
    pub pending_tool: Option<PendingTool>,
}

#[derive(Serialize, Clone, Debug)]
pub struct AgentRow {
    pub id: String,
    pub agent_type: String,
    pub description: String,
    pub background: bool,
    pub finished: bool,
    pub stats: TranscriptStatsView,
    pub load: Load,
    pub transcript: PathBuf,
    pub children: Vec<AgentRow>,
}

#[derive(Serialize, Clone, Debug)]
pub struct SessionRow {
    pub install_id: String,
    /// The agent this session belongs to.
    pub agent: AgentKind,
    pub pid: Option<u32>,
    /// Other sessions run in the same process (the Hermes gateway): ending
    /// the process would end them all.
    pub shared_pid: bool,
    pub tty: Option<String>,
    pub session_id: Option<String>,
    pub name: String,
    pub cwd: PathBuf,
    pub status: Option<String>,
    pub service: bool,
    pub approximate: bool,
    /// The session's transcript was found; without it a pending tool call
    /// cannot be ruled out.
    pub transcript_known: bool,
    /// Bytes of the build caches this session made and still holds; null
    /// until measured, and for sessions without a transcript.
    pub disk: Option<u64>,
    pub stats: TranscriptStatsView,
    pub load: Load,
    pub growth_10m: Option<i64>,
    pub agents: Vec<AgentRow>,
    /// Estimated share of the account's five-hour window; null when unknown.
    pub share_5h: Option<Share>,
    /// Path of the session's transcript, when found.
    #[serde(skip)]
    pub transcript: Option<PathBuf>,
    /// What a stalled session is waiting on; null when not stalled. In JSON
    /// the tagged diagnosis plus `"text"`, the line `top` shows.
    #[serde(serialize_with = "stall_with_text")]
    pub stall: Option<Stall>,
}

fn stall_with_text<S: serde::Serializer>(stall: &Option<Stall>, s: S) -> Result<S::Ok, S::Error> {
    use serde::ser::Error as _;
    let Some(st) = stall else {
        return s.serialize_none();
    };
    let mut v = serde_json::to_value(st).map_err(S::Error::custom)?;
    if let Some(obj) = v.as_object_mut() {
        obj.insert("text".into(), serde_json::Value::String(st.to_string()));
    }
    serde::Serialize::serialize(&v, s)
}

pub fn load_of(ctx: Option<u32>, compactions: Option<u32>, th: Thresholds) -> Load {
    if ctx.is_some_and(|c| c >= th.alert) || compactions.is_some_and(|n| n >= 1) {
        Load::Alert
    } else if ctx.is_some_and(|c| c >= th.warn) {
        Load::Warn
    } else {
        Load::Normal
    }
}

impl TranscriptStatsView {
    fn of(s: &TranscriptStats) -> TranscriptStatsView {
        TranscriptStatsView {
            ctx_tokens: s.ctx_tokens,
            model: s.model.clone(),
            last_activity: s.last_activity,
            compactions: s.compactions,
            dangling_tool_use: s.dangling_tool_use,
            pending_tool: s.pending_tool.clone(),
        }
    }
}

/// Context growth over the last 10 minutes: now minus the last reply at or
/// before the 10 minute mark.
fn growth_10m(s: &TranscriptStats, now: DateTime<Utc>) -> Option<i64> {
    let cutoff = now - Duration::minutes(10);
    let base = s.history.iter().rfind(|(t, _)| *t <= cutoff)?.1;
    Some(i64::from(s.ctx_tokens?) - i64::from(base))
}

/// `<config_dir>/projects/*/<session_id>.jsonl`.
fn find_transcript(config_dir: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty() || session_id.contains(['/', '\\']) {
        return None;
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(config_dir.join("projects"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs.into_iter()
        .map(|d| d.join(format!("{session_id}.jsonl")))
        .find(|p| p.is_file())
}

/// Newest transcript in the project folder of `cwd` (folder name is the cwd
/// with every non-alphanumeric character turned into `-`).
fn newest_transcript_for(config_dir: &Path, cwd: &Path) -> Option<PathBuf> {
    let slug: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    std::fs::read_dir(config_dir.join("projects").join(slug))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .max()
        .map(|(_, p)| p)
}

/// How long a one-shot run waits for the background compaction counts.
const COUNT_DEADLINE: StdDuration = StdDuration::from_secs(5);

type CountKey = (PathBuf, u64);

/// Everything `snapshot_with_limits` reads.
pub struct TopInputs<'a> {
    pub installs: &'a [Installation],
    pub procs: &'a [ProcInfo],
    pub ttys: &'a HashMap<u32, String>,
    pub th: Thresholds,
    pub data_dir: &'a Path,
    pub home: &'a Path,
    /// Where sessions keep their temp directories (`Engine::tmp_root`).
    pub tmp_root: &'a Path,
    /// Stall threshold (used by the stall diagnosis).
    pub stall_after: StdDuration,
    pub hook_cmds: &'a [String],
    pub mcp_cmds: &'a [(String, String)],
}

pub struct Top {
    readers: HashMap<PathBuf, TranscriptReader>,
    /// Counts in flight, by (path, reader generation).
    counting: HashSet<CountKey>,
    tx: Sender<(CountKey, u32)>,
    rx: Receiver<(CountKey, u32)>,
    /// Closed-transcript readers for `snapshot_with_limits`.
    closed_scan: ClosedScan,
    /// Quiet-child timers for the stall diagnosis.
    idle: IdleTracker,
    /// What sessions hold in build caches, measured in the background.
    disk: super::disk::DiskMeter,
    disk_total: Option<u64>,
}

impl Top {
    pub fn new() -> Top {
        let (tx, rx) = channel();
        Top {
            readers: HashMap::new(),
            counting: HashSet::new(),
            tx,
            rx,
            closed_scan: ClosedScan::default(),
            idle: IdleTracker::default(),
            disk: super::disk::DiskMeter::new(crate::artifacts::birth_time),
            disk_total: None,
        }
    }

    /// All sessions' build caches together, each once; `None` until measured.
    pub fn disk_total(&self) -> Option<u64> {
        self.disk_total
    }

    /// Waits (at most 5 s) for the background compaction counts and disk
    /// sizes, for one-shot output. What is still missing stays `None`.
    pub fn finish_counts(&mut self) {
        self.finish_counts_within(COUNT_DEADLINE);
    }

    fn finish_counts_within(&mut self, limit: StdDuration) {
        let deadline = Instant::now() + limit;
        self.disk.finish_within(limit);
        while !self.counting.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(done) => self.apply_count(done),
                Err(_) => break,
            }
        }
    }

    fn apply_count(&mut self, ((path, generation), n): (CountKey, u32)) {
        self.counting.remove(&(path.clone(), generation));
        if let Some(r) = self.readers.get_mut(&path) {
            r.set_head_compactions(generation, n);
        }
    }

    fn drain_counts(&mut self) {
        while let Ok(done) = self.rx.try_recv() {
            self.apply_count(done);
        }
    }

    /// Refreshes the reader of `path`; if its compactions are unknown and no
    /// count runs for this generation of the reader, starts one for the bytes
    /// before the reader's own start.
    fn stats(&mut self, path: &Path) -> TranscriptStats {
        let r = self
            .readers
            .entry(path.to_path_buf())
            .or_insert_with(|| TranscriptReader::open(path.to_path_buf()));
        let stats = r.refresh().clone();
        let key = (path.to_path_buf(), r.generation());
        if stats.compactions.is_none() && self.counting.insert(key.clone()) {
            let (tx, end) = (self.tx.clone(), r.head_end());
            std::thread::spawn(move || {
                let n = count_compactions_until(&key.0, end);
                let _ = tx.send((key, n));
            });
        }
        stats
    }

    fn agent_rows(
        &mut self,
        transcript: &Path,
        session_spawned: &HashSet<String>,
        th: Thresholds,
    ) -> Vec<AgentRow> {
        let metas = read_subagents(transcript);
        let stats: Vec<TranscriptStats> = metas.iter().map(|m| self.stats(&m.transcript)).collect();
        let spawned: Vec<(String, &HashSet<String>)> = metas
            .iter()
            .zip(&stats)
            .map(|(m, s)| (m.id.clone(), &s.spawned))
            .collect();
        let parents: Vec<Option<String>> = metas
            .iter()
            .map(|m| parent_of(m, session_spawned, &spawned))
            .collect();
        let rows: Vec<AgentRow> = metas
            .iter()
            .zip(&stats)
            .map(|(m, s)| AgentRow {
                id: m.id.clone(),
                agent_type: m.agent_type.clone(),
                description: m.description.clone(),
                background: m.background,
                finished: m.finished,
                stats: TranscriptStatsView::of(s),
                load: load_of(s.ctx_tokens, s.compactions, th),
                transcript: m.transcript.clone(),
                children: Vec::new(),
            })
            .collect();
        nest(rows, &parents)
    }

    fn session_row(
        &mut self,
        install_id: &str,
        transcript: Option<&Path>,
        th: Thresholds,
        now: DateTime<Utc>,
        mut row: SessionRow,
    ) -> SessionRow {
        row.install_id = install_id.to_string();
        if let Some(path) = transcript {
            row.transcript_known = true;
            row.transcript = Some(path.to_path_buf());
            let stats = self.stats(path);
            row.stats = TranscriptStatsView::of(&stats);
            row.load = load_of(stats.ctx_tokens, stats.compactions, th);
            row.growth_10m = growth_10m(&stats, now);
            row.agents = self.agent_rows(path, &stats.spawned, th);
        }
        row
    }

    /// `snapshot` plus each row's share of its account's five-hour window and
    /// one `AccountLimits` per account, all in one go (for one-shot output).
    /// The live screen runs the parts separately: `snapshot_rows` every
    /// frame, `ClosedScan::scan` on a worker, `apply_limits` to combine.
    pub fn snapshot_with_limits(
        &mut self,
        i: &TopInputs,
        now: DateTime<Utc>,
    ) -> (Vec<SessionRow>, Vec<AccountLimits>) {
        let mut rows = self.snapshot_rows(i, now);
        let claude: Vec<Installation> = i
            .installs
            .iter()
            .filter(|x| x.agent == AgentKind::Claude)
            .cloned()
            .collect();
        let groups = group_by_account(&claude, i.home);
        let scan = self
            .closed_scan
            .scan(&claude, &groups, i.data_dir, &live_paths(&rows), now);
        let accounts = self.apply_limits(&mut rows, &scan, now);
        (rows, accounts)
    }

    /// The fast part of a frame: rows with their stall diagnosis, no shares.
    pub fn snapshot_rows(&mut self, i: &TopInputs, now: DateTime<Utc>) -> Vec<SessionRow> {
        let procs: Vec<Proc> = i.procs.iter().map(|p| p.proc.clone()).collect();
        let mut rows = self.snapshot(i.installs, &procs, i.ttys, i.th, now);
        let kids: Vec<Vec<&ProcInfo>> = rows
            .iter()
            .map(|r| match r.pid {
                // Hermes rows have no transcript to diagnose a stall from.
                Some(p) if r.status.as_deref() == Some("busy") && r.agent == AgentKind::Claude => {
                    descendants(i.procs, p)
                }
                _ => Vec::new(),
            })
            .collect();
        let all: Vec<&ProcInfo> = kids.iter().flatten().copied().collect();
        self.idle.observe(&all, now);
        let cfg = Configured {
            hook_cmds: i.hook_cmds,
            mcp_cmds: i.mcp_cmds,
            home: i.home,
        };
        let stalls: Vec<Option<Stall>> = rows
            .iter()
            .zip(&kids)
            .map(|(r, k)| diagnose_with(r, k, &cfg, i.stall_after, now, &self.idle))
            .collect();
        for (r, s) in rows.iter_mut().zip(stalls) {
            r.stall = s.filter(|_| r.agent == AgentKind::Claude);
        }
        let transcripts: Vec<Option<&Path>> =
            rows.iter().map(|r| r.transcript.as_deref()).collect();
        let (disk, total) = self.disk.measure(&transcripts, i.tmp_root, i.home);
        self.disk_total = total;
        for (r, d) in rows.iter_mut().zip(disk) {
            r.disk = d;
        }
        rows
    }

    /// Fills each row's `share_5h` from the live readers' weights plus the
    /// scanned closed transcripts (those that are live now are skipped), and
    /// returns one `AccountLimits` per scanned account.
    pub fn apply_limits(
        &self,
        rows: &mut [SessionRow],
        scan: &ClosedWeights,
        now: DateTime<Utc>,
    ) -> Vec<AccountLimits> {
        let live = live_paths(rows);
        let mut accounts = Vec::new();
        for acc in &scan.accounts {
            let snap = acc.snapshot.as_ref();
            let fresh = snap.is_some_and(|s| is_fresh(s, now));
            let start = window_start(snap, now);
            let used = snap
                .filter(|_| fresh)
                .and_then(|s| s.five_hour.as_ref())
                .map(|w| w.used_percentage);
            let idx: Vec<usize> = (0..rows.len())
                .filter(|&n| acc.installs.contains(&rows[n].install_id))
                .collect();
            let weights: Vec<(String, f64)> = idx
                .iter()
                .map(|&n| (n.to_string(), self.row_weight(&rows[n], start)))
                .collect();
            let other: f64 = acc
                .closed
                .iter()
                .filter(|(p, _)| !live.contains(p))
                .map(|(_, w)| w)
                .sum();
            let (shares, other_share) = split(used, &weights, other);
            for (key, share) in shares {
                if let Ok(n) = key.parse::<usize>() {
                    rows[n].share_5h = Some(share);
                }
            }
            accounts.push(AccountLimits {
                installs: acc.installs.clone(),
                five_hour: snap.and_then(|s| s.five_hour.clone()),
                seven_day: snap.and_then(|s| s.seven_day.clone()),
                fresh,
                snapshot_at: snap.map(|s| s.at),
                other: other_share,
            });
        }
        accounts
    }

    fn path_weight(&self, path: &Path, start: DateTime<Utc>) -> f64 {
        self.readers
            .get(path)
            .map_or(0.0, |r| r.weight_since(start))
    }

    /// Weight of a session's transcript plus all its subagents.
    fn row_weight(&self, row: &SessionRow, start: DateTime<Utc>) -> f64 {
        let own = row
            .transcript
            .as_ref()
            .map_or(0.0, |p| self.path_weight(p, start));
        own + row
            .agents
            .iter()
            .flat_map(agent_paths)
            .map(|p| self.path_weight(&p, start))
            .sum::<f64>()
    }

    pub fn snapshot(
        &mut self,
        installs: &[Installation],
        procs: &[Proc],
        ttys: &HashMap<u32, String>,
        th: Thresholds,
        now: DateTime<Utc>,
    ) -> Vec<SessionRow> {
        self.drain_counts();
        let blank = |pid: u32, name: String, cwd: PathBuf| SessionRow {
            install_id: String::new(),
            agent: AgentKind::Claude,
            pid: Some(pid),
            shared_pid: false,
            tty: ttys.get(&pid).cloned(),
            session_id: None,
            name,
            cwd,
            status: None,
            service: false,
            approximate: false,
            transcript_known: false,
            disk: None,
            stats: TranscriptStatsView::default(),
            load: Load::Normal,
            growth_10m: None,
            agents: Vec::new(),
            share_5h: None,
            transcript: None,
            stall: None,
        };
        let claude: Vec<&Installation> = installs
            .iter()
            .filter(|i| i.agent == AgentKind::Claude)
            .collect();
        let live: Vec<Option<Vec<LiveSession>>> = claude
            .iter()
            .map(|i| read_sessions(&i.config_dir, procs))
            .collect();
        // Pids already shown from some install's sessions/ never get a
        // second, approximate row from another install's fallback.
        let mut used_pids: HashSet<u32> = live.iter().flatten().flatten().map(|s| s.pid).collect();
        let mut rows = Vec::new();
        let mut used_paths: HashSet<PathBuf> = HashSet::new();
        for (inst, sessions) in claude.into_iter().zip(live) {
            let dir = &inst.config_dir;
            if let Some(sessions) = sessions {
                for s in sessions {
                    let transcript = find_transcript(dir, &s.session_id);
                    let mut row = blank(s.pid, s.name.clone(), s.cwd.clone());
                    row.session_id = Some(s.session_id.clone()).filter(|id| !id.is_empty());
                    row.status = Some(s.status.clone());
                    row.service = s.service;
                    rows.push(self.session_row(&inst.id, transcript.as_deref(), th, now, row));
                    if let Some(t) = transcript {
                        used_paths.insert(t);
                    }
                }
                continue;
            }
            // No sessions/ folder: guess from claude processes and their cwd.
            for p in procs.iter().filter(|p| is_agent(p) && !is_codex(p)) {
                let Some(cwd) = p.cwd.as_ref() else { continue };
                if used_pids.contains(&p.pid) {
                    continue;
                }
                let Some(transcript) = newest_transcript_for(dir, cwd) else {
                    continue;
                };
                used_pids.insert(p.pid);
                let name = cwd
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let mut row = blank(p.pid, name, cwd.clone());
                row.approximate = true;
                row.session_id = transcript
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string());
                rows.push(self.session_row(&inst.id, Some(&transcript), th, now, row));
                used_paths.insert(transcript);
            }
        }
        rows.extend(hermes_rows(installs, procs, ttys, now));
        rows.sort_by_key(|r| std::cmp::Reverse(r.stats.ctx_tokens));
        // Forget readers of transcripts that dropped out of the view.
        let mut keep: HashSet<PathBuf> = used_paths;
        for r in &rows {
            keep.extend(r.agents.iter().flat_map(agent_paths));
        }
        self.readers.retain(|p, _| keep.contains(p));
        rows
    }
}

/// Live Hermes sessions: one row per lease in `runtime/active_sessions.json`,
/// named and placed from `state.db`. Hermes keeps no per-request context
/// size, so `ctx` stays unknown; `busy` is an unexpired turn lease.
fn hermes_rows(
    installs: &[Installation],
    procs: &[Proc],
    ttys: &HashMap<u32, String>,
    now: DateTime<Utc>,
) -> Vec<SessionRow> {
    use crate::hermes::{db, live};
    let mut rows = Vec::new();
    for inst in installs.iter().filter(|i| i.agent == AgentKind::Hermes) {
        let Some(sessions) = live::read(&inst.config_dir, procs) else {
            continue;
        };
        let keys: Vec<String> = sessions.iter().map(|s| s.session_id.clone()).collect();
        let ts = now.timestamp_millis() as f64 / 1000.0;
        let infos = db::sessions(&inst.config_dir, &keys, ts);
        for s in sessions {
            let info = infos
                .iter()
                .find(|i| i.id == s.session_id || i.session_key.as_deref() == Some(&s.session_id));
            let proc_cwd = procs
                .iter()
                .find(|p| p.pid == s.pid)
                .and_then(|p| p.cwd.clone());
            let cwd = info
                .and_then(|i| i.cwd.clone())
                .map(PathBuf::from)
                .or(proc_cwd)
                .unwrap_or_default();
            let name = info
                .and_then(|i| i.title.clone())
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| format!("hermes {}", s.surface));
            rows.push(SessionRow {
                install_id: inst.id.clone(),
                agent: AgentKind::Hermes,
                pid: Some(s.pid),
                shared_pid: s.shared_pid,
                tty: ttys.get(&s.pid).cloned(),
                session_id: Some(info.map_or(s.session_id.clone(), |i| i.id.clone())),
                name,
                cwd,
                status: Some(
                    if info.is_some_and(|i| i.busy) {
                        "busy"
                    } else {
                        "idle"
                    }
                    .into(),
                ),
                service: false,
                approximate: false,
                transcript_known: false,
                disk: None,
                stats: TranscriptStatsView {
                    model: info.and_then(|i| i.model.clone()),
                    last_activity: info
                        .and_then(|i| i.last_activity)
                        .and_then(|t| DateTime::<Utc>::from_timestamp(t as i64, 0)),
                    ..Default::default()
                },
                load: Load::Normal,
                growth_10m: None,
                agents: Vec::new(),
                share_5h: None,
                transcript: None,
                stall: None,
            });
        }
    }
    rows
}

/// Transcripts (sessions and subagents) of all live rows.
pub fn live_paths(rows: &[SessionRow]) -> HashSet<PathBuf> {
    let mut live = HashSet::new();
    for r in rows {
        live.extend(r.transcript.clone());
        live.extend(r.agents.iter().flat_map(agent_paths));
    }
    live
}

/// One account's slow inputs for the five-hour split: its limits snapshot
/// and the weight of each transcript that was closed when scanned.
#[derive(Clone, Debug, Default)]
pub struct AccountScan {
    pub installs: Vec<String>,
    pub snapshot: Option<Snapshot>,
    pub closed: Vec<(PathBuf, f64)>,
}

/// Result of one `ClosedScan::scan`, one entry per account.
#[derive(Clone, Debug, Default)]
pub struct ClosedWeights {
    pub accounts: Vec<AccountScan>,
}

/// Reads the limits snapshots and the closed transcripts touched in the
/// window. It walks `projects/` and may open many files, so the live screen
/// runs it on a worker thread. Readers are cached by path and mtime.
#[derive(Default)]
pub struct ClosedScan {
    closed: HashMap<PathBuf, (SystemTime, TranscriptReader)>,
    /// Readers opened (a changed file is refreshed, not reopened).
    opens: usize,
}

impl ClosedScan {
    /// `groups` are install ids per account (`group_by_account`); `live`
    /// transcripts are not read.
    pub fn scan(
        &mut self,
        installs: &[Installation],
        groups: &[Vec<String>],
        data_dir: &Path,
        live: &HashSet<PathBuf>,
        now: DateTime<Utc>,
    ) -> ClosedWeights {
        let mut seen = HashSet::new();
        let mut accounts = Vec::new();
        for group in groups {
            let snaps: Vec<Snapshot> = group
                .iter()
                .filter_map(|id| read_snapshot(&snapshot_path(data_dir, id)))
                .collect();
            let snapshot = best_snapshot(snaps, now);
            let start = window_start(snapshot.as_ref(), now);
            let mut closed = Vec::new();
            for inst in installs.iter().filter(|x| group.contains(&x.id)) {
                self.closed_weights(&inst.config_dir, start, live, &mut seen, &mut closed);
            }
            accounts.push(AccountScan {
                installs: group.clone(),
                snapshot,
                closed,
            });
        }
        self.closed.retain(|p, _| seen.contains(p));
        ClosedWeights { accounts }
    }

    /// Weight since `start` of each transcript under `config_dir/projects`
    /// that is not live and was modified in the window.
    fn closed_weights(
        &mut self,
        config_dir: &Path,
        start: DateTime<Utc>,
        live: &HashSet<PathBuf>,
        seen: &mut HashSet<PathBuf>,
        out: &mut Vec<(PathBuf, f64)>,
    ) {
        let since = SystemTime::from(start);
        for (path, mtime) in recent_transcripts(config_dir, since) {
            if live.contains(&path) || !seen.insert(path.clone()) {
                continue;
            }
            match self.closed.get_mut(&path) {
                Some((m, r)) => {
                    if *m != mtime {
                        r.refresh();
                        *m = mtime;
                    }
                }
                None => {
                    self.opens += 1;
                    let reader = TranscriptReader::open(path.clone());
                    self.closed.insert(path.clone(), (mtime, reader));
                }
            }
            if let Some((_, r)) = self.closed.get(&path) {
                out.push((path, r.weight_since(start)));
            }
        }
    }
}

/// Session and subagent transcripts under `<config_dir>/projects` modified at
/// or after `since`; older files are never opened.
fn recent_transcripts(config_dir: &Path, since: SystemTime) -> Vec<(PathBuf, SystemTime)> {
    let recent = |p: PathBuf| -> Option<(PathBuf, SystemTime)> {
        let m = std::fs::metadata(&p).ok()?.modified().ok()?;
        (m >= since).then_some((p, m))
    };
    let is_jsonl = |p: &Path| p.extension().is_some_and(|x| x == "jsonl");
    let mut out = Vec::new();
    let Ok(projects) = std::fs::read_dir(config_dir.join("projects")) else {
        return out;
    };
    for proj in projects.flatten().map(|e| e.path()) {
        let Ok(entries) = std::fs::read_dir(&proj) else {
            continue;
        };
        for p in entries.flatten().map(|e| e.path()) {
            if p.is_dir() {
                let subs = std::fs::read_dir(p.join("subagents"));
                for s in subs.into_iter().flatten().flatten().map(|e| e.path()) {
                    if is_jsonl(&s) {
                        out.extend(recent(s));
                    }
                }
            } else if is_jsonl(&p) {
                out.extend(recent(p));
            }
        }
    }
    out
}

fn agent_paths(a: &AgentRow) -> Vec<PathBuf> {
    let mut v = vec![a.transcript.clone()];
    v.extend(a.children.iter().flat_map(agent_paths));
    v
}

fn is_codex(p: &Proc) -> bool {
    p.name == "codex" || p.cmdline.contains("@openai/codex") || {
        let argv0 = p.cmdline.split_whitespace().next().unwrap_or("");
        Path::new(argv0).file_name().is_some_and(|n| n == "codex")
    }
}

/// Moves each row under its parent (by id); rows without a known parent stay
/// at the top level.
fn nest(rows: Vec<AgentRow>, parents: &[Option<String>]) -> Vec<AgentRow> {
    let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let mut slots: Vec<Option<AgentRow>> = rows.into_iter().map(Some).collect();
    let parent_idx: Vec<Option<usize>> = parents
        .iter()
        .map(|p| p.as_ref().and_then(|p| ids.iter().position(|i| i == p)))
        .collect();
    fn build(
        i: usize,
        slots: &mut [Option<AgentRow>],
        parent_idx: &[Option<usize>],
    ) -> Option<AgentRow> {
        let mut row = slots[i].take()?;
        for j in 0..parent_idx.len() {
            if parent_idx[j] == Some(i) {
                if let Some(c) = build(j, slots, parent_idx) {
                    row.children.push(c);
                }
            }
        }
        Some(row)
    }
    let mut out = Vec::new();
    for i in 0..parent_idx.len() {
        if parent_idx[i].is_none() {
            out.extend(build(i, &mut slots, &parent_idx));
        }
    }
    // Rows in a parent cycle are unreachable from a root: show them flat.
    out.extend(slots.iter_mut().filter_map(Option::take));
    out
}

impl Default for Top {
    fn default() -> Self {
        Top::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AgentKind;
    use chrono::{Duration, TimeZone};
    use std::fs;
    use std::path::Path;

    const TH: Thresholds = Thresholds {
        warn: 150_000,
        alert: 300_000,
    };

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
    }

    fn install(dir: &Path) -> Installation {
        Installation {
            agent: AgentKind::Claude,
            id: "claude:~/.claude".into(),
            config_dir: dir.to_path_buf(),
            label: "~/.claude".into(),
        }
    }

    #[test]
    fn hermes_sessions_become_rows_from_leases_and_state_db() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join(".hermes");
        fs::create_dir_all(home.join("runtime")).unwrap();
        fs::write(
            home.join("runtime/active_sessions.json"),
            r#"{"entries": [
              {"pid": 7, "process_start_time": 1795000000.0, "session_id": "agent:main:1", "surface": "gateway:local"},
              {"pid": 8, "process_start_time": 1795000000.0, "session_id": "cli-2", "surface": "cli"}
            ]}"#,
        )
        .unwrap();
        crate::hermes::db::tests::make_db(
            &home,
            "INSERT INTO sessions(id, session_key, title, cwd, model, last_activity_at)
               VALUES ('local-1','agent:main:1','ping','/w','m',1796000000.0);
             INSERT INTO session_turn_leases VALUES ('agent:main:1','h',0,99999999999.0);",
        );
        let inst = Installation {
            agent: AgentKind::Hermes,
            id: "hermes:~/.hermes".into(),
            config_dir: home,
            label: "~/.hermes".into(),
        };
        let mut gw = proc(7, Some("/srv"));
        gw.name = "python3".into();
        let mut cli = proc(8, Some("/cli"));
        cli.name = "python3".into();
        let rows = Top::new().snapshot(&[inst], &[gw, cli], &HashMap::new(), TH, now());
        let view: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.name.as_str(),
                    r.session_id.as_deref(),
                    r.cwd.to_string_lossy().to_string(),
                    r.status.as_deref(),
                    r.shared_pid,
                    r.agent,
                )
            })
            .collect();
        assert_eq!(
            view,
            [
                (
                    "ping",
                    Some("local-1"),
                    "/w".into(),
                    Some("busy"),
                    true,
                    AgentKind::Hermes
                ),
                (
                    "hermes cli",
                    Some("cli-2"),
                    "/cli".into(),
                    Some("idle"),
                    false,
                    AgentKind::Hermes
                ),
            ]
        );
        assert_eq!(rows[0].stats.model.as_deref(), Some("m"));
        assert!(rows[0].stats.ctx_tokens.is_none());
    }

    fn proc(pid: u32, cwd: Option<&str>) -> Proc {
        Proc {
            pid,
            ppid: 1,
            name: "claude".into(),
            cmdline: "claude".into(),
            start_time: 1_795_000_000,
            cwd: cwd.map(PathBuf::from),
            rss: 0,
            stopped: false,
        }
    }

    fn reply(ts: DateTime<Utc>, ctx: u32) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"id":"m{ctx}","model":"claude-opus-5-5","content":[],"usage":{{"input_tokens":{ctx},"output_tokens":1}}}}}}"#,
            ts.to_rfc3339()
        )
    }

    fn write_transcript(cfg: &Path, sid: &str, lines: &[String]) -> PathBuf {
        let dir = cfg.join("projects/-work-proj");
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("{sid}.jsonl"));
        fs::write(&p, lines.join("\n") + "\n").unwrap();
        p
    }

    fn write_session(cfg: &Path, pid: u32, sid: &str, name: &str) {
        let d = cfg.join("sessions");
        fs::create_dir_all(&d).unwrap();
        let json = serde_json::json!({
            "pid": pid, "sessionId": sid, "cwd": "/work/proj", "name": name,
            "status": "idle",
        });
        fs::write(d.join(format!("{pid}.json")), json.to_string()).unwrap();
    }

    fn snap(cfg: &Path, procs: &[Proc]) -> Vec<SessionRow> {
        let mut top = Top::new();
        let ins = [install(cfg)];
        let tt = HashMap::new();
        top.snapshot(&ins, procs, &tt, TH, now());
        top.finish_counts();
        top.snapshot(&ins, procs, &tt, TH, now())
    }

    #[test]
    fn load_thresholds() {
        assert_eq!(load_of(Some(149_999), None, TH), Load::Normal);
        assert_eq!(load_of(Some(150_000), None, TH), Load::Warn);
        assert_eq!(load_of(Some(300_000), None, TH), Load::Alert);
        assert_eq!(load_of(Some(10_000), Some(1), TH), Load::Alert);
        assert_eq!(load_of(None, None, TH), Load::Normal);
    }

    #[test]
    fn session_without_transcript_has_no_ctx() {
        let d = tempfile::tempdir().unwrap();
        write_session(d.path(), 10, "sid-x", "lonely");
        let rows = snap(d.path(), &[proc(10, None)]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "lonely");
        assert_eq!(rows[0].stats.ctx_tokens, None);
        assert!(!rows[0].approximate);
        assert!(!rows[0].transcript_known);
    }

    #[test]
    fn session_with_transcript_is_known() {
        let d = tempfile::tempdir().unwrap();
        write_session(d.path(), 10, "sid-y", "found");
        write_transcript(d.path(), "sid-y", &[reply(now(), 5_000)]);
        let rows = snap(d.path(), &[proc(10, None)]);
        assert!(rows[0].transcript_known);
    }

    #[test]
    fn fallback_install_skips_pids_listed_by_another_install() {
        let new = tempfile::tempdir().unwrap();
        let old = tempfile::tempdir().unwrap();
        write_session(new.path(), 10, "sid-n", "live");
        write_transcript(new.path(), "sid-n", &[reply(now(), 5_000)]);
        // the old install has no sessions/ but a transcript for the same cwd
        write_transcript(old.path(), "old", &[reply(now(), 7_000)]);
        let mut second = install(old.path());
        second.id = "claude:~/old".into();
        // the install without sessions/ comes first
        let ins = [second, install(new.path())];
        let procs = [proc(10, Some("/work/proj"))];
        let mut top = Top::new();
        let rows = top.snapshot(&ins, &procs, &HashMap::new(), TH, now());
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].name, "live");
        assert!(!rows[0].approximate);
    }

    #[test]
    fn fallback_marks_rows_approximate() {
        let d = tempfile::tempdir().unwrap();
        write_transcript(d.path(), "abc", &[reply(now(), 5_000)]);
        let rows = snap(d.path(), &[proc(10, Some("/work/proj"))]);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].approximate);
        assert_eq!(rows[0].status, None);
        assert_eq!(rows[0].pid, Some(10));
        assert_eq!(rows[0].stats.ctx_tokens, Some(5_000));
    }

    #[test]
    fn rows_sorted_by_ctx_desc() {
        let d = tempfile::tempdir().unwrap();
        write_session(d.path(), 1, "a", "none");
        write_session(d.path(), 2, "b", "small");
        write_session(d.path(), 3, "c", "big");
        write_transcript(d.path(), "b", &[reply(now(), 1_000)]);
        write_transcript(d.path(), "c", &[reply(now(), 9_000)]);
        let procs = [proc(1, None), proc(2, None), proc(3, None)];
        let names: Vec<_> = snap(d.path(), &procs).into_iter().map(|r| r.name).collect();
        assert_eq!(names, ["big", "small", "none"]);
    }

    #[test]
    fn growth_10m_from_history() {
        let d = tempfile::tempdir().unwrap();
        write_session(d.path(), 1, "a", "g");
        write_transcript(
            d.path(),
            "a",
            &[
                reply(now() - Duration::minutes(15), 100_000),
                reply(now() - Duration::minutes(1), 140_000),
            ],
        );
        let rows = snap(d.path(), &[proc(1, None)]);
        assert_eq!(rows[0].growth_10m, Some(40_000));
    }

    #[test]
    fn compactions_counted_in_background_and_after_shrink() {
        let d = tempfile::tempdir().unwrap();
        write_session(d.path(), 1, "a", "c");
        let compact =
            r#"{"type":"system","subtype":"compact_boundary","timestamp":"2026-12-01T11:00:00Z"}"#;
        let p = write_transcript(d.path(), "a", &[reply(now(), 10), compact.into()]);
        let mut top = Top::new();
        let ins = [install(d.path())];
        let tt = HashMap::new();
        let procs = [proc(1, None)];
        top.snapshot(&ins, &procs, &tt, TH, now());
        top.finish_counts();
        let rows = top.snapshot(&ins, &procs, &tt, TH, now());
        assert_eq!(rows[0].stats.compactions, Some(1));
        assert_eq!(rows[0].load, Load::Alert);
        // the file shrinks: reader resets, a new count is scheduled
        fs::write(&p, reply(now(), 20) + "\n").unwrap();
        top.snapshot(&ins, &procs, &tt, TH, now());
        top.finish_counts();
        let rows = top.snapshot(&ins, &procs, &tt, TH, now());
        assert_eq!(rows[0].stats.compactions, Some(0));
    }

    #[test]
    fn rows_carry_the_disk_their_session_holds() {
        let d = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(d.path()).unwrap();
        let cfg = root.join("cfg");
        write_session(&cfg, 1, "a", "n");
        let wt = root.join("wt");
        fs::create_dir_all(wt.join("target")).unwrap();
        fs::write(
            wt.join("target/CACHEDIR.TAG"),
            format!("{}\n", crate::artifacts::CACHE_SIGNATURE),
        )
        .unwrap();
        fs::write(wt.join("target/blob"), vec![0u8; 5000]).unwrap();
        write_transcript(
            &cfg,
            "a",
            &[format!(
                r#"{{"type":"user","cwd":"{}","timestamp":"2026-12-01T10:00:00Z"}}"#,
                wt.display()
            )],
        );
        let inst = install(&cfg);
        let procs = [ProcInfo {
            proc: proc(1, None),
            cpu: None,
        }];
        let tt = HashMap::new();
        let (h, m): (Vec<String>, Vec<(String, String)>) = (vec![], vec![]);
        let (tmp, home) = (root.join("tmp"), root.join("home"));
        let inputs = TopInputs {
            installs: std::slice::from_ref(&inst),
            procs: &procs,
            ttys: &tt,
            th: TH,
            data_dir: &root,
            home: &home,
            tmp_root: &tmp,
            stall_after: StdDuration::from_secs(120),
            hook_cmds: &h,
            mcp_cmds: &m,
        };
        let mut top = Top::new();
        let first = top.snapshot_rows(&inputs, now());
        assert_eq!(first[0].disk, None);
        assert_eq!(top.disk_total(), None);
        top.finish_counts();
        let rows = top.snapshot_rows(&inputs, now());
        assert!(rows[0].disk.unwrap() >= 5000, "{:?}", rows[0].disk);
        assert_eq!(top.disk_total(), rows[0].disk);
        let json = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(json["disk"], serde_json::json!(rows[0].disk.unwrap()));
    }

    #[test]
    fn a_count_that_never_arrives_does_not_block_past_the_deadline() {
        let mut top = Top::new();
        top.counting.insert((PathBuf::from("/nowhere.jsonl"), 1));
        let t = Instant::now();
        top.finish_counts_within(StdDuration::from_millis(50));
        assert!(t.elapsed() < StdDuration::from_secs(2));
    }

    #[test]
    fn subagents_are_nested_by_spawner() {
        let d = tempfile::tempdir().unwrap();
        write_session(d.path(), 1, "a", "tree");
        let spawn = |id: &str| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-12-01T11:00:00Z","message":{{"id":"x{id}","model":"m","content":[{{"type":"tool_use","id":"{id}","name":"Agent","input":{{}}}}],"usage":{{"input_tokens":1}}}}}}"#
            )
        };
        let p = write_transcript(d.path(), "a", &[spawn("toolu_1")]);
        let sub = p.with_extension("").join("subagents");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("agent-p.jsonl"), spawn("toolu_2") + "\n").unwrap();
        fs::write(
            sub.join("agent-p.meta.json"),
            r#"{"toolUseId":"toolu_1","description":"parent","finished":true}"#,
        )
        .unwrap();
        fs::write(sub.join("agent-c.jsonl"), reply(now(), 7) + "\n").unwrap();
        fs::write(sub.join("agent-c.meta.json"), r#"{"toolUseId":"toolu_2"}"#).unwrap();
        let rows = snap(d.path(), &[proc(1, None)]);
        assert_eq!(rows[0].agents.len(), 1);
        let parent = &rows[0].agents[0];
        assert_eq!(parent.id, "p");
        assert!(parent.finished);
        assert_eq!(parent.children.len(), 1);
        assert_eq!(parent.children[0].id, "c");
        assert_eq!(parent.children[0].stats.ctx_tokens, Some(7));
    }

    // ---- share of the five-hour window ----

    fn use_msg(ts: DateTime<Utc>, id: &str, input: u32) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"id":"{id}","model":"m","content":[],"usage":{{"input_tokens":{input},"output_tokens":0}}}}}}"#,
            ts.to_rfc3339()
        )
    }

    fn resets() -> DateTime<Utc> {
        now() + Duration::hours(2)
    }

    fn write_limits(data: &Path, inst_id: &str, used: f64, at: DateTime<Utc>, resets_at: i64) {
        use super::super::limits::Window;
        let s = Snapshot {
            at,
            five_hour: Some(Window {
                used_percentage: used,
                resets_at,
            }),
            seven_day: None,
        };
        // Raw: tests need old `at` and already-reset windows on disk.
        let p = snapshot_path(data, inst_id);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, serde_json::to_vec(&s).unwrap()).unwrap();
    }

    fn pinfo(pid: u32) -> ProcInfo {
        ProcInfo {
            proc: proc(pid, None),
            cpu: None,
        }
    }

    fn with_limits(
        installs: &[Installation],
        procs: &[ProcInfo],
        data: &Path,
        home: &Path,
    ) -> (Vec<SessionRow>, Vec<AccountLimits>) {
        let mut top = Top::new();
        let tt = HashMap::new();
        let hooks: Vec<String> = vec![];
        let mcps: Vec<(String, String)> = vec![];
        let inputs = TopInputs {
            installs,
            procs,
            ttys: &tt,
            th: TH,
            data_dir: data,
            home,
            tmp_root: Path::new("/nonexistent-tmp"),
            stall_after: StdDuration::from_secs(120),
            hook_cmds: &hooks,
            mcp_cmds: &mcps,
        };
        top.snapshot_with_limits(&inputs, now())
    }

    fn share_of(rows: &[SessionRow], sid: &str) -> Option<Share> {
        rows.iter()
            .find(|r| r.session_id.as_deref() == Some(sid))
            .and_then(|r| r.share_5h.clone())
    }

    #[test]
    fn window_starts_at_block_start() {
        let d = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        write_session(d.path(), 1, "a", "a");
        write_session(d.path(), 2, "b", "b");
        let t = resets() - Duration::hours(6);
        write_transcript(
            d.path(),
            "a",
            &[
                use_msg(t, "old", 1000),
                use_msg(now() - Duration::hours(2), "new", 100),
            ],
        );
        write_transcript(
            d.path(),
            "b",
            &[use_msg(now() - Duration::hours(1), "b1", 100)],
        );
        let inst = install(d.path());
        write_limits(
            data.path(),
            &inst.id,
            20.0,
            now() - Duration::minutes(1),
            resets().timestamp(),
        );
        let (rows, acc) = with_limits(&[inst], &[pinfo(1), pinfo(2)], data.path(), d.path());
        assert_eq!(share_of(&rows, "a"), Some(Share::Estimated(10.0)));
        assert_eq!(share_of(&rows, "b"), Some(Share::Estimated(10.0)));
        assert!(acc[0].fresh);
        assert_eq!(acc[0].other, None);
    }

    #[test]
    fn stale_snapshot_falls_back_to_relative() {
        let d = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        write_session(d.path(), 1, "a", "a");
        write_session(d.path(), 2, "b", "b");
        let t = now() - Duration::hours(1);
        write_transcript(d.path(), "a", &[use_msg(t, "a1", 300)]);
        write_transcript(d.path(), "b", &[use_msg(t, "b1", 100)]);
        let inst = install(d.path());
        // block already reset
        write_limits(
            data.path(),
            &inst.id,
            50.0,
            now() - Duration::minutes(1),
            (now() - Duration::minutes(5)).timestamp(),
        );
        let (rows, acc) = with_limits(&[inst], &[pinfo(1), pinfo(2)], data.path(), d.path());
        assert_eq!(share_of(&rows, "a"), Some(Share::Relative(75.0)));
        assert_eq!(share_of(&rows, "b"), Some(Share::Relative(25.0)));
        assert!(!acc[0].fresh);
    }

    #[test]
    fn missing_snapshot_is_relative_and_no_weight_is_none() {
        let d = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        write_session(d.path(), 1, "a", "a");
        write_transcript(
            d.path(),
            "a",
            &[use_msg(now() - Duration::hours(9), "x", 5)],
        );
        let (rows, acc) = with_limits(&[install(d.path())], &[pinfo(1)], data.path(), d.path());
        assert_eq!(rows[0].share_5h, None);
        assert_eq!(acc.len(), 1);
        assert!(!acc[0].fresh && acc[0].five_hour.is_none());
    }

    #[test]
    fn subagent_weight_added_to_parent() {
        let d = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        write_session(d.path(), 1, "a", "a");
        write_session(d.path(), 2, "b", "b");
        let t = now() - Duration::hours(1);
        let p = write_transcript(d.path(), "a", &[use_msg(t, "a1", 100)]);
        write_transcript(d.path(), "b", &[use_msg(t, "b1", 200)]);
        let sub = p.with_extension("").join("subagents");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("agent-x.jsonl"), use_msg(t, "x1", 100) + "\n").unwrap();
        let inst = install(d.path());
        write_limits(data.path(), &inst.id, 40.0, now(), resets().timestamp());
        let (rows, acc) = with_limits(&[inst], &[pinfo(1), pinfo(2)], data.path(), d.path());
        assert_eq!(share_of(&rows, "a"), Some(Share::Estimated(20.0)));
        assert_eq!(share_of(&rows, "b"), Some(Share::Estimated(20.0)));
        // the subagent is not counted again as a closed session
        assert_eq!(acc[0].other, None);
    }

    #[test]
    fn closed_sessions_sum_into_other_and_old_files_are_skipped() {
        let d = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        write_session(d.path(), 1, "a", "a");
        let t = now() - Duration::hours(1);
        write_transcript(d.path(), "a", &[use_msg(t, "a1", 100)]);
        write_transcript(d.path(), "closed", &[use_msg(t, "c1", 100)]);
        let old = write_transcript(d.path(), "ancient", &[use_msg(t, "o1", 900)]);
        // Relative to the fixed test clock, not the wall clock: a wall-clock
        // offset drifts into the window as real days pass.
        let long_ago = SystemTime::from(now() - Duration::hours(40));
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        let inst = install(d.path());
        write_limits(data.path(), &inst.id, 40.0, now(), resets().timestamp());
        let (rows, acc) = with_limits(&[inst], &[pinfo(1)], data.path(), d.path());
        assert_eq!(share_of(&rows, "a"), Some(Share::Estimated(20.0)));
        assert_eq!(acc[0].other, Some(Share::Estimated(20.0)));
    }

    #[test]
    fn accounts_split_separately() {
        let (d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (data, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mk = |d: &tempfile::TempDir, id: &str, uuid: &str| {
            fs::write(
                d.path().join(".claude.json"),
                format!(r#"{{"oauthAccount":{{"accountUuid":"{uuid}"}}}}"#),
            )
            .unwrap();
            Installation {
                id: id.into(),
                ..install(d.path())
            }
        };
        let (i1, i2) = (mk(&d1, "claude:one", "u1"), mk(&d2, "claude:two", "u2"));
        write_session(d1.path(), 1, "a", "a");
        write_session(d2.path(), 2, "b", "b");
        let t = now() - Duration::hours(1);
        write_transcript(d1.path(), "a", &[use_msg(t, "a1", 10)]);
        write_transcript(d2.path(), "b", &[use_msg(t, "b1", 1000)]);
        write_limits(data.path(), "claude:one", 40.0, now(), resets().timestamp());
        write_limits(data.path(), "claude:two", 10.0, now(), resets().timestamp());
        let (rows, acc) = with_limits(&[i1, i2], &[pinfo(1), pinfo(2)], data.path(), home.path());
        assert_eq!(acc.len(), 2);
        assert_eq!(share_of(&rows, "a"), Some(Share::Estimated(40.0)));
        assert_eq!(share_of(&rows, "b"), Some(Share::Estimated(10.0)));
    }

    #[test]
    fn changed_closed_transcript_is_refreshed_not_reopened() {
        let d = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let t = now() - Duration::hours(1);
        let p = write_transcript(d.path(), "closed", &[use_msg(t, "c1", 100)]);
        let inst = install(d.path());
        let mut top = Top::new();
        let tt = HashMap::new();
        let (h, m): (Vec<String>, Vec<(String, String)>) = (vec![], vec![]);
        let run = |top: &mut Top| {
            let inputs = TopInputs {
                installs: std::slice::from_ref(&inst),
                procs: &[],
                ttys: &tt,
                th: TH,
                data_dir: data.path(),
                home: d.path(),
                tmp_root: Path::new("/nonexistent-tmp"),
                stall_after: StdDuration::from_secs(120),
                hook_cmds: &h,
                mcp_cmds: &m,
            };
            top.snapshot_with_limits(&inputs, now()).1
        };
        let first = run(&mut top);
        assert_eq!(first[0].other, Some(Share::Relative(100.0)));
        assert_eq!(top.closed_scan.opens, 1);
        let mut f = fs::OpenOptions::new().append(true).open(&p).unwrap();
        std::io::Write::write_all(&mut f, (use_msg(t, "c2", 300) + "\n").as_bytes()).unwrap();
        f.set_modified(SystemTime::now() + StdDuration::from_secs(5))
            .unwrap();
        drop(f);
        run(&mut top);
        let (_, r) = &top.closed_scan.closed[&p];
        assert_eq!(r.weight_since(t), 400.0);
        assert_eq!(top.closed_scan.opens, 1);
    }

    #[test]
    fn snapshot_fills_stall_from_pending_tool_and_children() {
        let d = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let sdir = d.path().join("sessions");
        fs::create_dir_all(&sdir).unwrap();
        fs::write(
            sdir.join("10.json"),
            serde_json::json!({"pid": 10, "sessionId": "sid-s", "cwd": "/work/proj",
                "name": "stuck", "status": "busy"})
            .to_string(),
        )
        .unwrap();
        let at = now() - Duration::minutes(8);
        let line = format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"id":"m1","model":"m","content":[{{"type":"tool_use","id":"tu1","name":"Bash","input":{{"command":"cargo test"}}}}],"usage":{{"input_tokens":1,"output_tokens":1}}}}}}"#,
            at.to_rfc3339()
        );
        write_transcript(d.path(), "sid-s", &[line]);
        let mut kid = pinfo(11);
        kid.proc.ppid = 10;
        kid.proc.name = "cargo".into();
        kid.proc.start_time = at.timestamp() as u64 + 5;
        kid.cpu = Some(0.0);
        let procs = [pinfo(10), kid];
        let (rows, _) = with_limits(&[install(d.path())], &procs, data.path(), d.path());
        let text = rows[0].stall.as_ref().unwrap().to_string();
        assert_eq!(text, "Bash: cargo test (8m) \u{b7} child cargo <1% CPU");
        let json = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(json["stall"]["text"], text);
        assert_eq!(json["stall"]["Tool"]["name"], "Bash");
        let mut idle = rows[0].clone();
        idle.stall = None;
        assert!(serde_json::to_value(&idle).unwrap()["stall"].is_null());
    }
}
