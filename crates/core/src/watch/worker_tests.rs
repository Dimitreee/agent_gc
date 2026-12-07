//! Tests of the worker, with real processes where it matters: each one
//! carries a marker of the test, and every test ends what it started.

use super::*;
use crate::gc::graveyard::Graveyard;
use crate::procs::Proc;
use crate::run::boundary::{EnvRead, SystemRunTable, MARKER_VARIABLE};
use crate::run::testing::{alive, launch_leftover, unique_marker, Sweep, DISPOSITIONS, HELPER};
use crate::store::Store;
use std::collections::BTreeSet;
use std::process::{Child, Command, Stdio};
use std::time::Instant;

/// A pid no system hands out (Linux's highest `pid_max` is 2^22).
const DEAD: u32 = 4_194_305;

/// A start time no other test uses: watch ids, and so markers, differ
/// between tests running at the same time.
fn uniq() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    u64::from(std::process::id()) * 1000 + NEXT.fetch_add(1, Ordering::Relaxed)
}

struct Fx {
    _d: tempfile::TempDir,
    data: PathBuf,
    runs: PathBuf,
    home: PathBuf,
    work: PathBuf,
}

fn fx() -> Fx {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().canonicalize().unwrap();
    for s in ["data", "runs", "home", "work"] {
        std::fs::create_dir_all(p.join(s)).unwrap();
    }
    Fx {
        data: p.join("data"),
        runs: p.join("runs"),
        home: p.join("home"),
        work: p.join("work"),
        _d: d,
    }
}

/// Everything a `WorkerHost` borrows, for one test.
struct Parts {
    store: Store,
    graveyard: Graveyard,
}

fn parts(f: &Fx) -> Parts {
    Parts {
        store: Store::open(f.data.clone()).unwrap(),
        graveyard: Graveyard::new(f.data.join("graveyard")),
    }
}

fn host<'a>(
    f: &'a Fx,
    p: &'a Parts,
    table: &'a dyn RunTable,
    alive: &'a dyn Fn(u32, u64) -> bool,
) -> WorkerHost<'a> {
    WorkerHost {
        table,
        graveyard: &p.graveyard,
        store: &p.store,
        home: &f.home,
        run_base: &f.runs,
        alive,
    }
}

fn system_alive(pid: u32, start: u64) -> bool {
    use crate::procs::ProcessTable;
    crate::procs::SystemProcesses.alive(pid, start)
}

fn dir(f: &Fx) -> PathBuf {
    state::watches_dir(&f.data)
}

/// A watch of `claude` with sessions 1..=sessions, each with its temp dir.
fn watch(f: &Fx, claude: (u32, u64), project: Option<&Path>, sessions: u32) -> Watch {
    let id = format!("{}-{}", claude.0, claude.1);
    let before = match project {
        Some(p) => files::before_worktrees(p),
        None => files::Before {
            project: None,
            worktrees: None,
            caches: BTreeSet::new(),
        },
    };
    state::open_or_create(
        &dir(f),
        Watch {
            id: id.clone(),
            claude_pid: claude.0,
            claude_start: claude.1,
            cwd: f.work.clone(),
            before,
            caches_scanned: true,
            sessions: vec![],
            created: chrono::Utc::now(),
        },
    )
    .unwrap();
    for n in 1..=sessions {
        state::add_session(&dir(f), &id, &format!("s{n}"), None).unwrap();
        std::fs::create_dir_all(state::temp_dir(&f.runs, &id, n)).unwrap();
    }
    state::get(&dir(f), &id).unwrap()
}

struct Kid(Child);
impl Drop for Kid {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn row(pid: u32) -> Option<Seen> {
    SystemRunTable
        .snapshot()
        .into_iter()
        .find(|s| s.proc.pid == pid)
}

fn wait_for(path: &Path) {
    let until = Instant::now() + Duration::from_secs(10);
    while !path.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(path.exists(), "{} never appeared", path.display());
}

/// A fake Claude Code: a shell that waits for `go` (a marker), runs `body`
/// with `$M` set to it, then sleeps.
fn fake_claude(f: &Fx, name: &str, body: &str) -> (Kid, (u32, u64), PathBuf) {
    let go = f.work.join(format!("go-{name}"));
    let script = format!(
        "while [ ! -e '{g}' ]; do sleep 0.02; done; M=$(cat '{g}'); {body} exec sleep 60",
        g = go.display()
    );
    let kid = Kid(Command::new("sh")
        .args(["-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap());
    let pid = kid.0.id();
    let start = row(pid).unwrap().proc.start_time;
    (kid, (pid, start), go)
}

/// A leftover with `marker` whose parent is gone; its pid.
fn orphan(f: &Fx, marker: &str) -> u32 {
    let ready = f.work.join(format!("ready-{marker}").replace('/', "_"));
    let known = helpers_with(marker);
    let status = Command::new("sh")
        .args(["-c", &launch_leftover("sleep", &ready)])
        .env(MARKER_VARIABLE, marker)
        .status()
        .unwrap();
    assert!(status.success());
    let new = helpers_with(marker);
    let mut new = new
        .iter()
        .filter(|s| !known.iter().any(|k| key(k) == key(s)));
    new.next().expect("the orphan runs").proc.pid
}

fn helpers_with(marker: &str) -> Vec<Seen> {
    SystemRunTable
        .snapshot()
        .into_iter()
        .filter(|s| {
            s.marker == EnvRead::Value(marker.to_string()) && s.proc.cmdline.contains(HELPER)
        })
        .collect()
}

/// The leftover carrying exactly `marker` below `parent`.
fn helper_with(marker: &str, parent: Option<u32>) -> u32 {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let found = helpers_with(marker)
            .into_iter()
            .find(|s| parent.is_none_or(|p| s.proc.ppid == p));
        if let Some(s) = found {
            return s.proc.pid;
        }
        assert!(Instant::now() < until, "no leftover with {marker}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn process_items(items: &[Item]) -> Vec<(u32, Outcome)> {
    items
        .iter()
        .filter(|i| i.kind == Kind::Process)
        .map(|i| (i.pid.unwrap(), i.outcome))
        .collect()
}

fn seen(pid: u32, ppid: u32, start: u64) -> Seen {
    Seen {
        proc: Proc {
            pid,
            ppid,
            name: "x".into(),
            cmdline: "x".into(),
            start_time: start,
            cwd: Some(PathBuf::from(format!("/w/{pid}"))),
            rss: 0,
            stopped: false,
        },
        uid: Some(501),
        marker: EnvRead::Absent,
        keep: false,
    }
}

#[test]
fn sample_takes_the_descendants_of_the_exact_process() {
    let rows = vec![
        seen(1, 0, 1),
        seen(10, 1, 100),
        seen(11, 10, 101),
        seen(12, 11, 102),
        seen(20, 1, 100),
        seen(21, 20, 101),
    ];
    let got: Vec<(u32, u64)> = sample(&rows, (10, 100))
        .iter()
        .map(|r| (r.pid, r.start))
        .collect();
    assert_eq!(
        got.iter().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from([(11, 101), (12, 102)])
    );
    assert_eq!(
        sample(&rows, (10, 100))[0]
            .cwd
            .as_deref()
            .map(|p| p.starts_with("/w")),
        Some(true)
    );
    // Another process under the same pid: nothing is its.
    assert!(sample(&rows, (10, 99)).is_empty());
}

/// Review Focus 3.
#[test]
fn partial_ends_only_detached_processes_of_that_session() {
    let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let ready = f.work.join("ready-child");
    let body = format!("AGENT_GC_RUN=\"$M\" {}", launch_leftover("sleep", &ready));
    let (_claude, claude, go) = fake_claude(&f, "c", &body);
    let w = watch(&f, claude, None, 2);
    let _sweep = Sweep(state::marker(&w.id));
    let (m1, m2) = (
        state::session_marker(&w.id, 1),
        state::session_marker(&w.id, 2),
    );
    std::fs::write(&go, &m1).unwrap();
    wait_for(&ready);
    let child = helper_with(&m1, Some(claude.0));
    let gone = orphan(&f, &m1);
    let other = orphan(&f, &m2);
    std::fs::write(state::temp_dir(&f.runs, &w.id, 1).join("f"), "x").unwrap();

    let p = parts(&f);
    let items = partial(&w, 1, &host(&f, &p, &SystemRunTable, &system_alive));
    assert_eq!(process_items(&items), vec![(gone, Outcome::Removed)]);
    assert!(!alive(gone));
    assert!(
        alive(child),
        "a process under Claude Code is still the session's"
    );
    assert!(alive(other), "another session's process");
    assert!(alive(claude.0));
    // The child under Claude Code still uses the session's temp dir.
    assert!(state::temp_dir(&f.runs, &w.id, 1).join("f").exists());
    assert!(state::temp_dir(&f.runs, &w.id, 2).is_dir());
}

#[test]
fn partial_deletes_the_temp_dir_when_nothing_of_the_session_is_left() {
    let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let w = watch(&f, (DEAD, uniq()), None, 2);
    let _sweep = Sweep(state::marker(&w.id));
    let gone = orphan(&f, &state::session_marker(&w.id, 1));
    std::fs::write(state::temp_dir(&f.runs, &w.id, 1).join("f"), "x").unwrap();
    let p = parts(&f);
    let items = partial(&w, 1, &host(&f, &p, &SystemRunTable, &system_alive));
    assert_eq!(process_items(&items), vec![(gone, Outcome::Removed)]);
    let temp: Vec<&Item> = items.iter().filter(|i| i.kind == Kind::Temp).collect();
    assert_eq!(temp.len(), 1, "{items:?}");
    assert_eq!(temp[0].outcome, Outcome::Removed);
    assert!(!f.runs.join(format!("w-{}-1", w.id)).exists());
    assert!(state::temp_dir(&f.runs, &w.id, 2).is_dir());
}

/// What the user started with `!` (in a session's transcript) is kept by
/// `partial` and by `finish`, reported with why. The transcript is read
/// when deciding: it is set after the session started.
#[test]
fn a_command_typed_with_bang_is_kept() {
    let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let w = watch(&f, (DEAD, uniq()), None, 2);
    let _sweep = Sweep(state::marker(&w.id));
    let m1 = state::session_marker(&w.id, 1);
    let typed = orphan(&f, &m1);
    let other = orphan(&f, &state::session_marker(&w.id, 2));
    let cmdline = row(typed).unwrap().proc.cmdline;
    // Only session 2's transcript has it: all sessions of the watch count.
    let t = f.work.join("s2.jsonl");
    let line = serde_json::json!({
        "type": "user",
        "message": {"role": "user", "content": format!("<bash-input> nohup {cmdline} &</bash-input>")},
    });
    std::fs::write(&t, format!("{line}\n")).unwrap();
    state::add_session(&dir(&f), &w.id, "s2", Some(&t)).unwrap();

    let p = parts(&f);
    let h = host(&f, &p, &SystemRunTable, &system_alive);
    let items = partial(&w, 1, &h);
    assert_eq!(
        process_items(&items),
        vec![(typed, Outcome::Kept)],
        "{items:?}"
    );
    let kept = items.iter().find(|i| i.pid == Some(typed)).unwrap();
    assert_eq!(kept.reason.as_deref(), Some("a command you typed"));
    assert!(alive(typed));

    let r = finish(&w, &h);
    let mut got = process_items(&r.items);
    got.sort_by_key(|x| x.0);
    // The other orphan has the same command line: it is kept too.
    let mut want = vec![(typed, Outcome::Kept), (other, Outcome::Kept)];
    want.sort_by_key(|x| x.0);
    assert_eq!(got, want, "{r:?}");
    assert!(alive(typed) && alive(other));
}

#[test]
fn finish_writes_one_entry_per_action_and_a_summary() {
    let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let ready = f.work.join("ready-j");
    let (mut kid, claude, go) = fake_claude(&f, "c", &launch_leftover("sleep", &ready));
    let w = watch(&f, claude, None, 1);
    let _sweep = Sweep(state::marker(&w.id));
    std::fs::write(&go, "").unwrap();
    wait_for(&ready);
    let marked = orphan(&f, &state::session_marker(&w.id, 1));
    std::fs::write(state::temp_dir(&f.runs, &w.id, 1).join("f"), "x").unwrap();
    kid.0.kill().unwrap();
    kid.0.wait().unwrap();

    let p = parts(&f);
    let r = finish_journaled(&w, &host(&f, &p, &SystemRunTable, &system_alive));
    let all = p.store.journal_since(chrono::DateTime::UNIX_EPOCH);
    let ends: Vec<_> = all.iter().filter(|e| e.action == "end").collect();
    assert!(
        ends.iter().any(|e| e.target == marked.to_string()),
        "{all:?}"
    );
    let e = ends
        .iter()
        .find(|e| e.target == marked.to_string())
        .unwrap();
    assert!(e.label.starts_with("session leftover · "), "{e:?}");
    let d = e.detail.clone().unwrap();
    assert!(d.starts_with(&format!("watch {} · sessions ", w.id)), "{d}");
    assert!(all.iter().any(|e| e.action == "delete"), "{all:?}");
    let sums: Vec<_> = all.iter().filter(|e| e.action == "session").collect();
    assert_eq!(sums.len(), 1, "{all:?}");
    assert_eq!(sums[0].target, w.id);
    assert_eq!(
        sums[0].label,
        serde_json::to_value(r.verdict).unwrap().as_str().unwrap()
    );
    assert!(sums[0].detail.clone().unwrap().contains("checked: "));
}

#[test]
fn finish_ends_recorded_leftovers() {
    let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let foreign = unique_marker();
    let _foreign = Sweep(foreign.clone());
    let ready = f.work.join("ready-rec");
    let body = format!(
        "AGENT_GC_RUN='{foreign}' {}",
        launch_leftover("sleep", &ready)
    );
    let (mut kid, claude, go) = fake_claude(&f, "c", &body);
    let w = watch(&f, claude, None, 1);
    let _sweep = Sweep(state::marker(&w.id));
    std::fs::write(&go, "").unwrap();
    wait_for(&ready);
    let recorded = helper_with(&foreign, Some(claude.0));
    let marked = orphan(&f, &state::session_marker(&w.id, 1));
    state::record(&dir(&f), &w.id, &sample(&SystemRunTable.snapshot(), claude)).unwrap();
    assert!(state::recorded(&dir(&f), &w.id)
        .iter()
        .any(|r| r.pid == recorded));
    std::fs::write(state::temp_dir(&f.runs, &w.id, 1).join("f"), "x").unwrap();
    // Claude Code exits; its recorded child is left behind.
    kid.0.kill().unwrap();
    kid.0.wait().unwrap();

    let p = parts(&f);
    let r = finish(&w, &host(&f, &p, &SystemRunTable, &system_alive));
    let mut got = process_items(&r.items);
    got.sort_by_key(|x| x.0);
    let mut want = vec![(recorded, Outcome::Removed), (marked, Outcome::Removed)];
    want.sort_by_key(|x| x.0);
    assert_eq!(got, want, "{r:?}");
    assert!(r
        .items
        .iter()
        .filter(|i| i.kind == Kind::Process)
        .all(|i| i.attributed_by.as_deref() == Some("recorded")));
    assert!(!alive(recorded) && !alive(marked));
    assert!(r
        .items
        .iter()
        .any(|i| i.kind == Kind::Temp && i.outcome == Outcome::Removed));
    assert!(!f.runs.join(format!("w-{}-1", w.id)).exists());
    assert_eq!(r.run, w.id);
    assert_eq!(r.command, vec!["claude".to_string()]);
    assert_eq!(r.boundary, Boundary::Recorded);
    assert_eq!(r.mode, Mode::Clean);
    assert_eq!(r.verdict, crate::run::Verdict::Cleaned);
}

/// Review Focus 4.
#[test]
fn finish_never_signals_reused_pid() {
    let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let foreign = unique_marker();
    let _foreign = Sweep(foreign.clone());
    let stranger = orphan(&f, &foreign);
    let start = row(stranger).unwrap().proc.start_time;
    let w = watch(&f, (DEAD, uniq()), None, 1);
    // Recorded under the same pid, but another start: another process.
    state::record(
        &dir(&f),
        &w.id,
        &[Recorded {
            pid: stranger,
            start: start - 1,
            cwd: None,
        }],
    )
    .unwrap();
    let p = parts(&f);
    let r = finish(&w, &host(&f, &p, &SystemRunTable, &system_alive));
    assert!(process_items(&r.items).is_empty(), "{r:?}");
    assert!(alive(stranger));
}

/// The loop with a live Claude Code ends nothing; once it exits, the
/// worker finishes the watch.
#[test]
fn nothing_is_ended_while_claude_lives() {
    let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let (mut kid, claude, _go) = fake_claude(&f, "c", "");
    let w = watch(&f, claude, None, 1);
    let _sweep = Sweep(state::marker(&w.id));
    let leftover = orphan(&f, &state::session_marker(&w.id, 1));
    let tick = Duration::from_millis(100);
    let stop = AtomicBool::new(false);
    let loop_for = |stop: &AtomicBool| {
        let p = parts(&f);
        let h = host(&f, &p, &SystemRunTable, &system_alive);
        work_with(&w.id, &h, stop, tick, tick)
    };
    std::thread::scope(|s| {
        let worker = s.spawn(|| loop_for(&stop));
        std::thread::sleep(tick * 4);
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap().unwrap();
    });
    assert!(alive(leftover), "ended while Claude Code lives");
    assert!(state::get(&dir(&f), &w.id).is_some(), "finished too early");
    assert_eq!(
        state::read_owner(&dir(&f), &w.id),
        Some((std::process::id(), crate::run::own_start_time().unwrap()))
    );

    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let worker = s.spawn(|| loop_for(&stop));
        std::thread::sleep(tick * 2);
        kid.0.kill().unwrap();
        kid.0.wait().unwrap();
        worker.join().unwrap().unwrap();
    });
    assert!(!alive(leftover), "not ended after Claude Code exited");
    assert!(state::get(&dir(&f), &w.id).is_none());
    assert!(dir(&f).join("done").join(&w.id).is_dir());
}

#[test]
fn a_second_worker_leaves_a_watch_with_a_live_owner() {
    let f = fx();
    let w = watch(&f, (DEAD, uniq()), None, 1);
    // Owned by this test process, which is alive; the claim is not ours.
    let me = std::process::id();
    let start = crate::run::own_start_time().unwrap();
    state::write_owner(&dir(&f), &w.id, me, start + 1).unwrap();
    let p = parts(&f);
    let h = host(&f, &p, &SystemRunTable, &|_, _| true);
    work_with(
        &w.id,
        &h,
        &AtomicBool::new(false),
        Duration::ZERO,
        Duration::ZERO,
    )
    .unwrap();
    assert!(state::get(&dir(&f), &w.id).is_some());
    assert_eq!(state::read_owner(&dir(&f), &w.id), Some((me, start + 1)));
}

fn project(f: &Fx) -> PathBuf {
    use crate::worktrees::git;
    let p = f.work.join("repo");
    std::fs::create_dir(&p).unwrap();
    git(&p, &["init", "-q", "-b", "main"]).unwrap();
    git(&p, &["config", "user.name", "Test"]).unwrap();
    git(&p, &["config", "user.email", "test@example.com"]).unwrap();
    std::fs::write(p.join("a.txt"), "a").unwrap();
    git(&p, &["add", "."]).unwrap();
    git(&p, &["commit", "-q", "-m", "first"]).unwrap();
    p
}

fn add_worktree(project: &Path, name: &str) -> PathBuf {
    let path = project.parent().unwrap().join(name);
    crate::worktrees::git(
        project,
        &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
    )
    .unwrap();
    path.canonicalize().unwrap()
}

fn worked_in(f: &Fx, w: &Watch, pid: u32, place: &Path) {
    state::record(
        &dir(f),
        &w.id,
        &[Recorded {
            pid,
            start: 1,
            cwd: Some(place.join("sub")),
        }],
    )
    .unwrap();
}

fn worktree_items(r: &Report) -> Vec<(PathBuf, Outcome, Option<String>)> {
    r.items
        .iter()
        .filter(|i| i.kind == Kind::Worktree)
        .map(|i| (i.path.clone().unwrap(), i.outcome, i.reason.clone()))
        .collect()
}

#[test]
fn worktree_without_evidence_is_left_alone() {
    let f = fx();
    let repo = project(&f);
    let w = watch(&f, (DEAD, uniq()), Some(&repo), 1);
    let theirs = add_worktree(&repo, "theirs");
    let ours = add_worktree(&repo, "ours");
    worked_in(&f, &w, DEAD + 2, &ours);
    let p = parts(&f);
    let r = finish(&w, &host(&f, &p, &SystemRunTable, &|_, _| false));
    // Final review I3: the one without evidence is not silent.
    assert_eq!(
        worktree_items(&r),
        vec![
            (ours.clone(), Outcome::Removed, None),
            (
                theirs.clone(),
                Outcome::Left,
                Some("nothing shows this session made it".to_string())
            ),
        ],
        "{r:?}"
    );
    assert!(theirs.is_dir());
    assert!(!ours.exists());
}

/// Final review I1: a process the user keeps, working inside a new
/// worktree, protects it: the worktree is left, never moved.
#[test]
fn a_kept_process_working_in_a_worktree_protects_it() {
    let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let repo = project(&f);
    let w = watch(&f, (DEAD, uniq()), Some(&repo), 1);
    let _sweep = Sweep(state::marker(&w.id));
    let wt = add_worktree(&repo, "kept");
    let marker = state::session_marker(&w.id, 1);
    let ready = f.work.join("ready-kept");
    let status = Command::new("sh")
        .args(["-c", &launch_leftover("sleep", &ready)])
        .current_dir(&wt)
        .env(MARKER_VARIABLE, &marker)
        .env(crate::run::boundary::KEEP_VARIABLE, "1")
        .status()
        .unwrap();
    assert!(status.success());
    let server = helper_with(&marker, None);
    let p = parts(&f);
    let r = finish(&w, &host(&f, &p, &SystemRunTable, &|_, _| false));
    assert_eq!(
        worktree_items(&r),
        vec![(
            wt.clone(),
            Outcome::Left,
            Some("a kept process is working in it".to_string())
        )],
        "{r:?}"
    );
    assert!(process_items(&r.items).contains(&(server, Outcome::Kept)));
    assert!(alive(server));
    assert!(wt.is_dir());
}

/// Final review M-a: when the worktree list cannot be read, the deferred
/// worktrees stay deferred.
#[test]
fn deferred_worktrees_stay_when_the_list_cannot_be_read() {
    let f = fx();
    let not_a_repo = f.work.join("not-a-repo");
    std::fs::create_dir(&not_a_repo).unwrap();
    let x = f.work.join("x");
    std::fs::create_dir(&x).unwrap();
    state::defer_worktree(&dir(&f), &not_a_repo, &x).unwrap();
    let p = parts(&f);
    let h = host(&f, &p, &SystemRunTable, &|_, _| false);
    let items = decide_deferred(&h, &dir(&f), "m", "me", &not_a_repo);
    assert!(items.is_empty(), "{items:?}");
    assert_eq!(state::deferred(&dir(&f), &not_a_repo), vec![x]);
}

/// Final review M-b: one read that misses Claude Code is not an exit; the
/// stale pass looks again before finishing.
#[test]
fn stale_pass_looks_twice_before_finishing() {
    let f = fx();
    let w = watch(&f, (DEAD, uniq()), None, 1);
    let p = parts(&f);
    let reads = std::sync::atomic::AtomicUsize::new(0);
    // Claude Code is missed by the first read only.
    let flaky = |pid: u32, _: u64| pid == DEAD && reads.fetch_add(1, Ordering::SeqCst) > 0;
    assert_eq!(finish_stale(&host(&f, &p, &SystemRunTable, &flaky)), 0);
    assert!(state::get(&dir(&f), &w.id).is_some());
    assert!(state::temp_dir(&f.runs, &w.id, 1).is_dir());
}

/// A server started with `&` inside a new worktree comes loose before any
/// sample: never recorded, but its marker and working directory at finish
/// are the evidence.
#[test]
fn a_marked_process_working_in_a_worktree_claims_it() {
    let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let repo = project(&f);
    let w = watch(&f, (DEAD, uniq()), Some(&repo), 1);
    let _sweep = Sweep(state::marker(&w.id));
    let wt = add_worktree(&repo, "served");
    let marker = state::session_marker(&w.id, 1);
    let ready = f.work.join("ready-served");
    let status = Command::new("sh")
        .args(["-c", &launch_leftover("sleep", &ready)])
        .current_dir(&wt)
        .env(MARKER_VARIABLE, &marker)
        .status()
        .unwrap();
    assert!(status.success());
    let server = helper_with(&marker, None);
    assert!(state::recorded(&dir(&f), &w.id).is_empty());
    let p = parts(&f);
    let r = finish(&w, &host(&f, &p, &SystemRunTable, &|_, _| false));
    assert_eq!(
        worktree_items(&r),
        vec![(wt.clone(), Outcome::Removed, None)],
        "{r:?}"
    );
    assert!(!alive(server));
    assert!(!wt.exists());
}

/// A transcript that cannot be read is reported, not silently skipped.
#[test]
fn an_unreadable_transcript_is_reported() {
    let f = fx();
    let w = watch(&f, (DEAD, uniq()), None, 1);
    let missing = f.work.join("gone.jsonl");
    state::add_session(&dir(&f), &w.id, "s1", Some(&missing)).unwrap();
    let note = "commands you typed (the transcript could not be read)";
    let p = parts(&f);
    let h = host(&f, &p, &SystemRunTable, &|_, _| false);
    partial_journaled(&w, 1, &h);
    let r = finish(&w, &h);
    assert!(r.not_checked.iter().any(|n| n == note), "{r:?}");
    let all = p.store.journal_since(chrono::DateTime::UNIX_EPOCH);
    let sum = all.iter().find(|e| e.action == "session").unwrap();
    assert!(sum.detail.clone().unwrap().contains(note), "{sum:?}");
}

#[test]
fn busy_worktree_is_deferred_then_decided_by_last_watch() {
    let f = fx();
    let repo = project(&f);
    let a = watch(&f, (DEAD, uniq()), Some(&repo), 1);
    let b = watch(&f, (DEAD + 1, uniq()), Some(&repo), 1);
    let wt = add_worktree(&repo, "made-by-a");
    worked_in(&f, &a, DEAD + 2, &wt);
    let p = parts(&f);
    // While B's Claude Code lives, A leaves the worktree to the last one.
    let b_lives = |pid: u32, _: u64| pid == DEAD + 1;
    let r = finish(&a, &host(&f, &p, &SystemRunTable, &b_lives));
    assert_eq!(
        worktree_items(&r),
        vec![(wt.clone(), Outcome::Left, Some(files::BUSY.to_string()))]
    );
    assert!(wt.is_dir());
    state::mark_done(&dir(&f), &a.id).unwrap();
    // B has no evidence of its own, but it is the last: it decides.
    let r = finish(&b, &host(&f, &p, &SystemRunTable, &|_, _| false));
    assert_eq!(
        worktree_items(&r),
        vec![(wt.clone(), Outcome::Removed, None)],
        "{r:?}"
    );
    assert!(!wt.exists());
    assert!(state::deferred(&dir(&f), &repo).is_empty());
}

/// The system's processes plus one that cannot be ended, marked with
/// `marker`: it is left.
struct Unendable(String);
impl RunTable for Unendable {
    fn snapshot(&self) -> Vec<Seen> {
        let mut rows = SystemRunTable.snapshot();
        let mut s = seen(DEAD + 3, 1, u64::MAX / 2);
        s.marker = EnvRead::Value(self.0.clone());
        rows.push(s);
        rows
    }
}

#[test]
fn a_session_temp_dir_stays_only_while_its_process_is_left() {
    let f = fx();
    let w = watch(&f, (DEAD, uniq()), None, 2);
    for n in [1, 2] {
        std::fs::write(state::temp_dir(&f.runs, &w.id, n).join("f"), "x").unwrap();
    }
    let p = parts(&f);
    let table = Unendable(state::session_marker(&w.id, 1));
    let r = finish(&w, &host(&f, &p, &table, &|_, _| false));
    assert_eq!(process_items(&r.items), vec![(DEAD + 3, Outcome::Left)]);
    assert!(state::temp_dir(&f.runs, &w.id, 1).join("f").exists());
    assert!(!f.runs.join(format!("w-{}-2", w.id)).exists());
    let temps: Vec<Outcome> = r
        .items
        .iter()
        .filter(|i| i.kind == Kind::Temp)
        .map(|i| i.outcome)
        .collect();
    assert_eq!(temps, vec![Outcome::Left, Outcome::Removed]);
}

/// Review Focus 5.
#[test]
fn stale_watch_is_finished_once() {
    let f = fx();
    let w = watch(&f, (DEAD, uniq()), None, 1);
    state::write_owner(&dir(&f), &w.id, DEAD + 4, 1).unwrap();
    let live = watch(&f, (DEAD + 1, uniq()), None, 1);
    let p = parts(&f);
    let only_live = |pid: u32, _: u64| pid == DEAD + 1;
    let h = host(&f, &p, &SystemRunTable, &only_live);
    assert_eq!(finish_stale(&h), 1);
    assert!(state::get(&dir(&f), &w.id).is_none());
    assert!(dir(&f).join("done").join(&w.id).is_dir());
    assert!(!f.runs.join(format!("w-{}-1", w.id)).exists());
    assert!(state::get(&dir(&f), &live.id).is_some());
    assert_eq!(finish_stale(&h), 0);
}

fn cache(at: &Path) {
    std::fs::create_dir_all(at).unwrap();
    std::fs::write(
        at.join("CACHEDIR.TAG"),
        crate::artifacts::CACHE_SIGNATURE.as_bytes(),
    )
    .unwrap();
}

#[test]
fn caches_born_after_the_watch_started_are_not_before() {
    let f = fx();
    let proj = f.work.join("proj");
    let old = proj.join("old/target");
    cache(&old);
    std::thread::sleep(Duration::from_millis(50));
    let mut w = watch(&f, (DEAD, uniq()), None, 0);
    std::thread::sleep(Duration::from_millis(50));
    let new = proj.join("new/target");
    cache(&new);
    // The hook leaves the scan to the worker.
    w.before.project = Some(proj.clone());
    w.caches_scanned = false;
    std::fs::write(
        dir(&f).join(&w.id).join("watch.json"),
        serde_json::to_vec(&w).unwrap(),
    )
    .unwrap();
    let p = parts(&f);
    let h = host(&f, &p, &SystemRunTable, &|_, _| false);
    let scanned = scan_caches(&w, &h);
    assert!(scanned.caches_scanned);
    assert_eq!(scanned.before.caches, BTreeSet::from([old.clone()]));
    assert_eq!(state::get(&dir(&f), &w.id).unwrap(), scanned);
    // finish compares with the scan: only the new cache is reported.
    let r = finish(&w, &h);
    let caches: Vec<PathBuf> = r
        .items
        .iter()
        .filter(|i| i.kind == Kind::Cache)
        .map(|i| i.path.clone().unwrap())
        .collect();
    assert_eq!(caches, vec![new]);
}

/// Important 1: a worktree left because a run is in progress (no other
/// watch) is deferred, and a later finish in the project decides it once
/// the run is gone.
#[test]
fn worktree_left_for_a_live_run_is_deferred_then_decided() {
    let f = fx();
    let repo = project(&f);
    let a = watch(&f, (DEAD, uniq()), Some(&repo), 1);
    let b = watch(&f, (DEAD + 1, uniq()), Some(&repo), 1);
    let wt = add_worktree(&repo, "made-by-a");
    worked_in(&f, &a, DEAD + 2, &wt);
    files::make(&f.runs, "abcdef01", DEAD + 5, 7).unwrap();
    let p = parts(&f);
    let run_lives = |pid: u32, _: u64| pid == DEAD + 5;
    let r = finish(&a, &host(&f, &p, &SystemRunTable, &run_lives));
    assert_eq!(
        worktree_items(&r),
        vec![(wt.clone(), Outcome::Left, Some(files::BUSY.to_string()))]
    );
    assert!(wt.is_dir());
    assert_eq!(state::deferred(&dir(&f), &repo), vec![wt.clone()]);
    state::mark_done(&dir(&f), &a.id).unwrap();
    // While the run lives, B leaves it deferred.
    let r = finish(&b, &host(&f, &p, &SystemRunTable, &run_lives));
    assert!(worktree_items(&r).is_empty(), "{r:?}");
    assert_eq!(state::deferred(&dir(&f), &repo), vec![wt.clone()]);
    // The run is gone: the next finish decides it.
    let r = finish(&b, &host(&f, &p, &SystemRunTable, &|_, _| false));
    assert_eq!(
        worktree_items(&r),
        vec![(wt.clone(), Outcome::Removed, None)],
        "{r:?}"
    );
    assert!(!wt.exists());
    assert!(state::deferred(&dir(&f), &repo).is_empty());
}

/// Minor 5a: the deferred list is read without emptying it; only what was
/// decided is forgotten.
#[test]
fn deferred_worktrees_stay_until_forgotten() {
    let f = fx();
    let repo = project(&f);
    let (x, y) = (f.work.join("x"), f.work.join("y"));
    state::defer_worktree(&dir(&f), &repo, &x).unwrap();
    state::defer_worktree(&dir(&f), &repo, &y).unwrap();
    assert_eq!(state::deferred(&dir(&f), &repo), vec![x.clone(), y.clone()]);
    assert_eq!(state::deferred(&dir(&f), &repo), vec![x.clone(), y.clone()]);
    state::forget_deferred(&dir(&f), &repo, std::slice::from_ref(&x)).unwrap();
    assert_eq!(state::deferred(&dir(&f), &repo), vec![y]);
}

/// The system's processes, except that the first read is empty and the
/// next two lack the Claude Code process.
struct Flaky {
    calls: std::sync::atomic::AtomicUsize,
    claude: (u32, u64),
}
impl RunTable for Flaky {
    fn snapshot(&self) -> Vec<Seen> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let rows = SystemRunTable.snapshot();
        match n {
            0 => vec![],
            1 | 2 => rows.into_iter().filter(|s| key(s) != self.claude).collect(),
            _ => rows,
        }
    }
}

/// Important 2: a read that is empty or lacks a live Claude Code does not
/// finish the watch.
#[test]
fn a_partial_read_does_not_finish_a_live_watch() {
    let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let (_kid, claude, _go) = fake_claude(&f, "c", "");
    let w = watch(&f, claude, None, 1);
    let _sweep = Sweep(state::marker(&w.id));
    let leftover = orphan(&f, &state::session_marker(&w.id, 1));
    let table = Flaky {
        calls: Default::default(),
        claude,
    };
    let tick = Duration::from_millis(50);
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let worker = s.spawn(|| {
            let p = parts(&f);
            let h = host(&f, &p, &table, &system_alive);
            work_with(&w.id, &h, &stop, tick, tick)
        });
        std::thread::sleep(tick * 12);
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap().unwrap();
    });
    assert!(alive(leftover), "ended while Claude Code lives");
    assert!(state::get(&dir(&f), &w.id).is_some(), "finished too early");
    assert!(!dir(&f).join("done").join(&w.id).exists());
    assert!(table.calls.load(Ordering::SeqCst) >= 4, "the loop stopped");
}

/// Minor 3: the worker is the hook's child for a moment, so a descendant
/// of Claude Code; it never records or ends itself.
#[test]
fn the_worker_never_records_or_ends_itself() {
    let f = fx();
    let me = std::process::id();
    let mine = crate::run::own_start_time().unwrap();
    let rows = vec![seen(DEAD, 1, 5), seen(me, DEAD, mine)];
    assert!(sample(&rows, (DEAD, 5)).is_empty());
    let w = watch(&f, (DEAD, 5), None, 0);
    let marker = state::marker(&w.id);
    let set: HashSet<(u32, u64)> = [(me, mine)].into();
    let mut row = seen(me, 1, mine);
    row.marker = EnvRead::Value(marker.clone());
    let found =
        crate::run::boundary::classify(&HashSet::new(), &[row], &rule(&w, &marker, &set, &[], &[]));
    assert!(found.ours.is_empty() && found.kept.is_empty());
}

/// Minor 4: the tick's light read has what `sample` needs.
#[test]
fn light_rows_carry_what_sample_needs() {
    let me = std::process::id();
    let light = SystemRunTable.light();
    let full = row(me).unwrap();
    let mine = light.iter().find(|s| s.proc.pid == me).expect("listed");
    assert_eq!(mine.proc.ppid, full.proc.ppid);
    assert_eq!(mine.proc.start_time, full.proc.start_time);
    assert_eq!(mine.proc.cwd, full.proc.cwd);
}

/// Minor 5b: a folder marked done but not moved is moved by the next
/// stale pass.
#[test]
fn a_folder_marked_done_but_not_moved_is_moved() {
    let f = fx();
    let w = watch(&f, (DEAD, uniq()), None, 0);
    std::fs::write(dir(&f).join(&w.id).join("done"), "").unwrap();
    let p = parts(&f);
    finish_stale(&host(&f, &p, &SystemRunTable, &|_, _| false));
    assert!(!dir(&f).join(&w.id).exists());
    assert!(dir(&f).join("done").join(&w.id).is_dir());
}

/// Minor 6: a failed record is journaled and the loop goes on (it returns
/// `Ok` on `stop` instead of the error).
#[test]
fn a_failed_record_is_journaled_and_the_loop_goes_on() {
    let f = fx();
    let (_kid, claude, _go) = fake_claude(&f, "c", "");
    let w = watch(&f, claude, None, 0);
    // `recorded.json` cannot be replaced: it is a directory.
    std::fs::create_dir_all(dir(&f).join(&w.id).join("recorded.json/x")).unwrap();
    let since = chrono::Utc::now() - chrono::Duration::seconds(1);
    let tick = Duration::from_millis(50);
    let stop = AtomicBool::new(false);
    let p = parts(&f);
    std::thread::scope(|s| {
        let worker = s.spawn(|| {
            let h = host(&f, &p, &SystemRunTable, &system_alive);
            work_with(&w.id, &h, &stop, tick, tick)
        });
        std::thread::sleep(tick * 4);
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap().unwrap();
    });
    let errors = p
        .store
        .journal_since(since)
        .into_iter()
        .filter(|e| e.action == "error")
        .count();
    // Once, not on every tick.
    assert_eq!(errors, 1);
}

/// Minor 9: a watch whose Claude Code is gone but whose worker lives is
/// the worker's.
#[test]
fn stale_pass_skips_a_watch_whose_worker_lives() {
    let f = fx();
    let w = watch(&f, (DEAD, uniq()), None, 1);
    state::write_owner(&dir(&f), &w.id, DEAD + 4, 1).unwrap();
    let p = parts(&f);
    let worker_lives = |pid: u32, _: u64| pid == DEAD + 4;
    assert_eq!(
        finish_stale(&host(&f, &p, &SystemRunTable, &worker_lives)),
        0
    );
    assert!(state::get(&dir(&f), &w.id).is_some());
    assert!(state::temp_dir(&f.runs, &w.id, 1).is_dir());
}

/// Minor 9: a worker that died in the middle of `finish` (before marking
/// done) is completed by the stale pass, without doing anything twice.
#[test]
fn stale_pass_completes_a_finish_cut_short() {
    let f = fx();
    let repo = project(&f);
    let w = watch(&f, (DEAD, uniq()), Some(&repo), 1);
    let wt = add_worktree(&repo, "ours");
    worked_in(&f, &w, DEAD + 2, &wt);
    state::write_owner(&dir(&f), &w.id, DEAD + 4, 1).unwrap();
    let p = parts(&f);
    let h = host(&f, &p, &SystemRunTable, &|_, _| false);
    // The worker's finish, then it dies before `mark_done`.
    let r = finish(&w, &h);
    assert_eq!(
        worktree_items(&r),
        vec![(wt.clone(), Outcome::Removed, None)]
    );
    let buried = p.graveyard.list().len();
    assert_eq!(finish_stale(&h), 1);
    assert!(dir(&f).join("done").join(&w.id).is_dir());
    assert_eq!(p.graveyard.list().len(), buried, "moved twice");
    assert_eq!(finish_stale(&h), 0);
}

/// The system's processes, with one shown as a Claude Code carrying
/// `marker` (a fake one: a shell).
struct AsClaude<'a> {
    pid: u32,
    marker: &'a str,
}
impl RunTable for AsClaude<'_> {
    fn snapshot(&self) -> Vec<Seen> {
        let mut rows = SystemRunTable.snapshot();
        for s in rows.iter_mut().filter(|s| s.proc.pid == self.pid) {
            s.proc.name = "claude".into();
            s.proc.cmdline = "claude".into();
            s.marker = EnvRead::Value(self.marker.to_string());
        }
        rows
    }
}

/// Review round 2, I1: a Claude Code started from inside watch A's session
/// (in a kept tmux) carries A's marker, and so do what it starts outside
/// Bash. While it lives, A's partial and finish leave what is below it and
/// what its own watch recorded; a loose process of A is still ended.
#[test]
fn the_outer_watch_leaves_what_a_nested_claude_code_owns() {
    let _shared = DISPOSITIONS.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let a = watch(&f, (DEAD, uniq()), None, 1);
    let _sweep = Sweep(state::marker(&a.id));
    let m1 = state::session_marker(&a.id, 1);
    let ready = f.work.join("ready-inner");
    let body = format!("AGENT_GC_RUN=\"$M\" {}", launch_leftover("sleep", &ready));
    let (_inner, inner, go) = fake_claude(&f, "inner", &body);
    std::fs::write(&go, &m1).unwrap();
    wait_for(&ready);
    let below = helper_with(&m1, Some(inner.0));
    // Came loose from the inner Claude Code, recorded by its own watch.
    let theirs = orphan(&f, &m1);
    let b = watch(&f, inner, None, 1);
    state::record(
        &dir(&f),
        &b.id,
        &[Recorded {
            pid: theirs,
            start: row(theirs).unwrap().proc.start_time,
            cwd: None,
        }],
    )
    .unwrap();
    // Recorded by A too, before it detached: still the inner one's.
    state::record(&dir(&f), &a.id, &sample(&SystemRunTable.snapshot(), inner)).unwrap();
    // `orphan` waits for its ready file, named after the marker.
    std::fs::remove_file(f.work.join(format!("ready-{m1}").replace('/', "_"))).unwrap();
    let loose = orphan(&f, &m1);
    let tmp = state::temp_dir(&f.runs, &a.id, 1);
    std::fs::write(tmp.join("f"), "x").unwrap();

    let p = parts(&f);
    let table = AsClaude {
        pid: inner.0,
        marker: &m1,
    };
    let h = host(&f, &p, &table, &system_alive);
    let items = partial(&a, 1, &h);
    assert_eq!(process_items(&items), vec![(loose, Outcome::Removed)]);
    let r = finish(&a, &h);
    assert!(
        process_items(&r.items)
            .iter()
            .all(|(_, o)| *o != Outcome::Removed),
        "{r:?}"
    );
    assert!(alive(inner.0), "the inner Claude Code itself");
    assert!(alive(below), "below the inner Claude Code");
    assert!(alive(theirs), "recorded by the inner watch");
    assert!(!alive(loose));
    assert!(tmp.join("f").exists(), "the inner one's TMPDIR");
}

/// Review round 2, I2: a run in another repository does not hold the
/// watch's new worktrees back; one in the same repository does.
#[test]
fn only_a_run_in_the_same_project_makes_it_busy() {
    let f = fx();
    let repo = project(&f);
    let a = watch(&f, (DEAD, uniq()), Some(&repo), 1);
    let wt = add_worktree(&repo, "made-by-a");
    worked_in(&f, &a, DEAD + 2, &wt);
    let elsewhere = files::make(&f.runs, "abcdef02", DEAD + 5, 7).unwrap();
    files::record_project(&elsewhere.root, Some(&f.home)).unwrap();
    let run_lives = |pid: u32, _: u64| pid == DEAD + 5;
    let p = parts(&f);
    let h = host(&f, &p, &SystemRunTable, &run_lives);
    assert!(!busy(&h, &dir(&f), &a.id, &repo));
    files::record_project(&elsewhere.root, Some(&repo)).unwrap();
    assert!(busy(&h, &dir(&f), &a.id, &repo));
    files::record_project(&elsewhere.root, Some(&f.home)).unwrap();
    let r = finish(&a, &h);
    assert_eq!(
        worktree_items(&r),
        vec![(wt.clone(), Outcome::Removed, None)],
        "{r:?}"
    );
}

/// Counts the light reads of the system's table.
struct Counted(std::sync::atomic::AtomicUsize);
impl RunTable for Counted {
    fn snapshot(&self) -> Vec<Seen> {
        SystemRunTable.snapshot()
    }
    fn light(&self) -> Vec<Seen> {
        self.0.fetch_add(1, Ordering::SeqCst);
        SystemRunTable.light()
    }
}

/// Review round 2, M1: the worker takes its first sample before it
/// finishes stale watches.
#[test]
fn the_first_sample_comes_before_stale_watches() {
    let f = fx();
    let (_kid, claude, _go) = fake_claude(&f, "c", "");
    let w = watch(&f, claude, None, 1);
    let stale = watch(&f, (DEAD, uniq()), None, 1);
    let table = Counted(std::sync::atomic::AtomicUsize::new(0));
    let looked_first = AtomicBool::new(true);
    let alive = |pid: u32, start: u64| {
        if pid == DEAD && table.0.load(Ordering::SeqCst) == 0 {
            looked_first.store(false, Ordering::SeqCst);
        }
        system_alive(pid, start)
    };
    let stop = AtomicBool::new(false);
    let tick = Duration::from_millis(100);
    std::thread::scope(|s| {
        let worker = s.spawn(|| {
            let p = parts(&f);
            work_with(&w.id, &host(&f, &p, &table, &alive), &stop, tick, tick)
        });
        std::thread::sleep(tick * 6);
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap().unwrap();
    });
    assert!(dir(&f).join("done").join(&stale.id).is_dir());
    assert!(looked_first.load(Ordering::SeqCst));
}
