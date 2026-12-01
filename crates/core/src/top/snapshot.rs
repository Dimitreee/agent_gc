//! Snapshot of live Claude Code sessions and their subagents for `top`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use super::sessions::{read_sessions, LiveSession};
use super::subagents::{parent_of, read_subagents};
use super::transcript::{count_compactions_until, TranscriptReader, TranscriptStats};
use crate::model::{AgentKind, Installation};
use crate::procs::{is_agent, Proc};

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
    pub pid: Option<u32>,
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
    pub stats: TranscriptStatsView,
    pub load: Load,
    pub growth_10m: Option<i64>,
    pub agents: Vec<AgentRow>,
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

pub struct Top {
    readers: HashMap<PathBuf, TranscriptReader>,
    /// Counts in flight, by (path, reader generation).
    counting: HashSet<CountKey>,
    tx: Sender<(CountKey, u32)>,
    rx: Receiver<(CountKey, u32)>,
}

impl Top {
    pub fn new() -> Top {
        let (tx, rx) = channel();
        Top {
            readers: HashMap::new(),
            counting: HashSet::new(),
            tx,
            rx,
        }
    }

    /// Waits (at most 5 s) for the background compaction counts, for
    /// one-shot output. Counts still missing stay `None`.
    pub fn finish_counts(&mut self) {
        self.finish_counts_within(COUNT_DEADLINE);
    }

    fn finish_counts_within(&mut self, limit: StdDuration) {
        let deadline = Instant::now() + limit;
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
            let stats = self.stats(path);
            row.stats = TranscriptStatsView::of(&stats);
            row.load = load_of(stats.ctx_tokens, stats.compactions, th);
            row.growth_10m = growth_10m(&stats, now);
            row.agents = self.agent_rows(path, &stats.spawned, th);
        }
        row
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
            pid: Some(pid),
            tty: ttys.get(&pid).cloned(),
            session_id: None,
            name,
            cwd,
            status: None,
            service: false,
            approximate: false,
            transcript_known: false,
            stats: TranscriptStatsView::default(),
            load: Load::Normal,
            growth_10m: None,
            agents: Vec::new(),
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
}
