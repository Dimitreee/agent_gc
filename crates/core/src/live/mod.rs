//! Auto mode: the collector follows what happens instead of a timer.
//!
//! - An agent exits → its helpers are orphaned now → young collection after
//!   a short grace.
//! - Files change where agents write → deadlines are recomputed after the
//!   changes settle.
//! - The next deadline (an object outgrowing its idle time or tenure, a
//!   graveyard entry expiring, the daily old collection) → collection then.
//! - Low disk → old collection, as the pacer says.

pub mod exits;
pub mod watch;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;

use crate::engine::{CleanedSummary, Due, Engine};
use crate::gc::Generation;

pub struct Config {
    /// After an agent exits, wait this long for its helpers to be re-parented.
    pub grace: Duration,
    /// File changes are acted on once they settle for this long.
    pub debounce: Duration,
    /// Recompute deadlines at most this often because of file changes.
    pub min_recompute: Duration,
    pub disk_every: Duration,
    /// Never sleep longer than this (clock changes, missed events).
    pub max_sleep: Duration,
    /// How often `stop` and file changes are looked at.
    pub slice: Duration,
    /// After a deadline pass, the next one waits at least this long, so a
    /// deadline that cannot be met (an entry that will not delete) never spins.
    pub min_pass: Duration,
    /// A collection that stopped at its budget goes on after this long.
    pub more_wait: Duration,
    /// While automatic cleaning is not confirmed, look again this often.
    pub recheck: Duration,
    /// How often new agents (and their helpers) are looked for.
    pub agent_poll: Duration,
    /// Start costs are sampled on file changes, at most this often (a
    /// Hermes session's first request is only visible until its second).
    pub sample_every: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            grace: Duration::from_secs(2),
            debounce: Duration::from_secs(30),
            min_recompute: Duration::from_secs(5 * 60),
            disk_every: Duration::from_secs(5 * 60),
            max_sleep: Duration::from_secs(3600),
            slice: Duration::from_secs(2),
            min_pass: Duration::from_secs(5 * 60),
            more_wait: Duration::from_secs(5),
            recheck: Duration::from_secs(60),
            agent_poll: Duration::from_secs(10),
            sample_every: Duration::from_secs(1),
        }
    }
}

/// What the loop needs from the engine.
pub trait Host {
    /// `None` until automatic cleaning is confirmed.
    fn next_due(&self) -> Option<Due>;
    /// Running agents' pids; also remembers their helper processes.
    fn observe(&self) -> Vec<u32>;
    fn watch_paths(&self) -> Vec<PathBuf>;
    fn collect(&self, generation: Generation) -> Result<CleanedSummary>;
    /// The generation the pacer says is due (disk pressure included).
    fn pending(&self) -> Option<Generation>;
    /// Record what can only be seen now (Hermes sessions at their first
    /// request). Cheap; called after file changes.
    fn sample(&self) {}
    /// Give back what was quarantined to whoever came back for it. Cheap;
    /// called at start and whenever new agents are looked for.
    fn returned(&self) {}
    /// Finish the watches nobody finished. Errors are journaled by the
    /// implementation, never fatal. Called at start and after each agent
    /// exit (after the grace).
    fn finish_stale(&self) {}
}

impl Host for Engine {
    fn next_due(&self) -> Option<Due> {
        Engine::next_due(self)
    }
    fn observe(&self) -> Vec<u32> {
        Engine::observe(self)
    }
    fn watch_paths(&self) -> Vec<PathBuf> {
        let mut out = vec![self.tmp_root()];
        out.extend(self.installs().into_iter().map(|(_, i)| i.config_dir));
        out
    }
    fn collect(&self, generation: Generation) -> Result<CleanedSummary> {
        Engine::collect(self, generation)
    }
    fn returned(&self) {
        Engine::restore_returned(self);
    }
    fn pending(&self) -> Option<Generation> {
        Engine::pending(self)
    }
    fn sample(&self) {
        Engine::sample_starts(self);
    }
    fn finish_stale(&self) {
        Engine::finish_stale_watches(self);
    }
}

/// An engine shared with others (the tray app): locked per call.
impl<H: Host> Host for std::sync::Mutex<H> {
    fn next_due(&self) -> Option<Due> {
        lock(self).next_due()
    }
    fn observe(&self) -> Vec<u32> {
        lock(self).observe()
    }
    fn watch_paths(&self) -> Vec<PathBuf> {
        lock(self).watch_paths()
    }
    fn collect(&self, generation: Generation) -> Result<CleanedSummary> {
        lock(self).collect(generation)
    }
    fn pending(&self) -> Option<Generation> {
        lock(self).pending()
    }
    fn sample(&self) {
        lock(self).sample()
    }
    fn finish_stale(&self) {
        lock(self).finish_stale()
    }
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How long to sleep before something may be due, clamped to `[0, slice]`.
pub fn sleep_for(
    cfg: &Config,
    now: Instant,
    now_sys: SystemTime,
    due: SystemTime,
    wakes: &[Option<Instant>],
) -> Duration {
    let until_due = due.duration_since(now_sys).unwrap_or(Duration::ZERO);
    wakes
        .iter()
        .flatten()
        .map(|t| t.saturating_duration_since(now))
        .chain([until_due, cfg.max_sleep])
        .min()
        .unwrap_or(Duration::ZERO)
        .min(cfg.slice)
}

/// Whether a moment recorded at `since` plus `wait` has come.
fn ready(since: Option<Instant>, wait: Duration, now: Instant) -> bool {
    since.is_some_and(|t| now.duration_since(t) >= wait)
}

/// Run until `stop` is set. `on_collect` hears about every collection that
/// did something. Nothing is collected before automatic cleaning is
/// confirmed: the engine refuses, and no deadline is set.
pub fn run(
    host: &dyn Host,
    cfg: &Config,
    stop: &AtomicBool,
    on_collect: &dyn Fn(Generation, &CleanedSummary),
) -> Result<()> {
    let mut exits = exits::ExitWatcher::new()?;
    let fs = watch::FsWatcher::new(&host.watch_paths())?;
    // Returns whether the collection stopped at its budget.
    let collect = |g: Generation| -> bool {
        match host.collect(g) {
            Ok(s) => {
                if s.touched() {
                    on_collect(g, &s);
                }
                s.more
            }
            Err(e) => {
                eprintln!("agent-gc: {g:?} collection failed: {e:#}");
                false
            }
        }
    };
    // Where the next deadline is, and its generation (`None`: just look again).
    let schedule = |not_before: SystemTime| -> (SystemTime, Option<Generation>) {
        match host.next_due() {
            Some(d) => (d.at.max(not_before), Some(d.generation)),
            None => (SystemTime::now() + cfg.recheck, None),
        }
    };
    // The generation that stopped at its budget, if any.
    let mut left: Option<Generation> = None;
    let run_one = |g: Generation, left: &mut Option<Generation>| {
        if collect(g) {
            *left = Some(g);
        }
    };
    host.returned();
    host.finish_stale();
    // Catch up: what the pacer says is due, and young garbage (cheap).
    if let Some(g) = host.pending() {
        run_one(g, &mut left);
    }
    run_one(Generation::Young, &mut left);
    let (mut due, mut due_gen) = schedule(SystemTime::now());
    if let Some(g) = left.take() {
        (due, due_gen) = (SystemTime::now() + cfg.more_wait, Some(g));
    }
    exits.set(&host.observe());
    let mut last_recompute = Instant::now();
    let mut agent_exit: Option<Instant> = None;
    let mut fs_dirty: Option<Instant> = None;
    let mut next_disk = Instant::now() + cfg.disk_every;
    let mut next_poll = Instant::now() + cfg.agent_poll;
    let mut sample_due = true;
    let mut last_sample: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let wait = sleep_for(
            cfg,
            Instant::now(),
            SystemTime::now(),
            due,
            &[
                agent_exit.map(|t| t + cfg.grace),
                fs_dirty.map(|t| (t + cfg.debounce).max(last_recompute + cfg.min_recompute)),
                Some(next_disk),
                Some(next_poll),
            ],
        );
        if !exits.wait(wait).is_empty() {
            agent_exit.get_or_insert_with(Instant::now);
        }
        if fs.changed() {
            fs_dirty = Some(Instant::now());
            sample_due = true;
        }
        let now = Instant::now();
        if sample_due && last_sample.is_none_or(|t| now.duration_since(t) >= cfg.sample_every) {
            sample_due = false;
            last_sample = Some(now);
            host.sample();
        }
        let mut recompute = false;
        let mut not_before = SystemTime::now();
        if ready(agent_exit, cfg.grace, now) {
            agent_exit = None;
            host.finish_stale();
            run_one(Generation::Young, &mut left);
            recompute = true;
        }
        if SystemTime::now() >= due {
            if let Some(g) = due_gen {
                run_one(g, &mut left);
                not_before = SystemTime::now() + cfg.min_pass;
            }
            recompute = true;
        }
        if now >= next_disk {
            next_disk = now + cfg.disk_every;
            if let Some(g) = host.pending() {
                run_one(g, &mut left);
                recompute = true;
            }
        }
        if ready(fs_dirty, cfg.debounce, now)
            && now.duration_since(last_recompute) >= cfg.min_recompute
        {
            fs_dirty = None;
            recompute = true;
        }
        if now >= next_poll {
            next_poll = now + cfg.agent_poll;
            host.returned();
            sample_due = true;
            if !recompute {
                exits.set(&host.observe());
            }
        }
        if recompute {
            (due, due_gen) = schedule(not_before);
            exits.set(&host.observe());
            last_recompute = Instant::now();
        }
        if let Some(g) = left.take() {
            // Dead objects are left over: pick them up soon.
            (due, due_gen) = (SystemTime::now() + cfg.more_wait, Some(g));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn fast() -> Config {
        Config {
            grace: Duration::from_millis(100),
            debounce: Duration::from_millis(100),
            min_recompute: Duration::ZERO,
            disk_every: Duration::from_secs(3600),
            max_sleep: Duration::from_secs(3600),
            slice: Duration::from_millis(20),
            min_pass: Duration::from_millis(400),
            more_wait: Duration::from_millis(50),
            recheck: Duration::from_millis(100),
            agent_poll: Duration::from_millis(100),
            sample_every: Duration::from_millis(50),
        }
    }

    #[test]
    fn sleep_is_clamped() {
        let cfg = Config::default();
        let now = Instant::now();
        let sys = SystemTime::now();
        // A deadline in the past: wake now.
        assert_eq!(
            sleep_for(&cfg, now, sys, sys - Duration::from_secs(10), &[]),
            Duration::ZERO
        );
        // Far away: never more than a slice.
        assert_eq!(
            sleep_for(&cfg, now, sys, sys + Duration::from_secs(86400), &[]),
            cfg.slice
        );
        let soon = now + Duration::from_millis(500);
        assert_eq!(
            sleep_for(
                &cfg,
                now,
                sys,
                sys + Duration::from_secs(86400),
                &[Some(soon), None]
            ),
            Duration::from_millis(500)
        );
    }

    #[test]
    fn debounce_waits() {
        let now = Instant::now();
        let d = Duration::from_secs(30);
        assert!(!ready(Some(now), d, now + Duration::from_secs(10)));
        assert!(ready(Some(now), d, now + Duration::from_secs(31)));
        assert!(!ready(None, d, now));
    }

    struct Fake {
        log: Mutex<Vec<String>>,
        agents: Mutex<Vec<u32>>,
        due: Mutex<Option<Due>>,
        /// Collections that report `more` before the heap runs dry.
        more: Mutex<u32>,
        /// What the engine would do: nothing before confirmation.
        confirmed: bool,
        /// Like the engine: collecting a generation whose deadline has
        /// passed moves that deadline far ahead.
        advance_due: bool,
        watch: Vec<PathBuf>,
        samples: Mutex<u32>,
        returned: Mutex<u32>,
        stale: Mutex<u32>,
    }
    impl Fake {
        fn new(due: Option<Due>) -> Arc<Fake> {
            Arc::new(Fake {
                log: Mutex::new(vec![]),
                agents: Mutex::new(vec![]),
                due: Mutex::new(due),
                more: Mutex::new(0),
                confirmed: true,
                advance_due: false,
                watch: vec![],
                samples: Mutex::new(0),
                returned: Mutex::new(0),
                stale: Mutex::new(0),
            })
        }
        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }
    impl Host for Fake {
        fn next_due(&self) -> Option<Due> {
            *self.due.lock().unwrap()
        }
        fn observe(&self) -> Vec<u32> {
            self.agents.lock().unwrap().clone()
        }
        fn watch_paths(&self) -> Vec<PathBuf> {
            self.watch.clone()
        }
        fn sample(&self) {
            *self.samples.lock().unwrap() += 1;
        }
        fn returned(&self) {
            *self.returned.lock().unwrap() += 1;
        }
        fn finish_stale(&self) {
            *self.stale.lock().unwrap() += 1;
        }
        fn collect(&self, g: Generation) -> Result<CleanedSummary> {
            if !self.confirmed {
                return Ok(CleanedSummary::default());
            }
            self.log.lock().unwrap().push(format!("{g:?}"));
            if self.advance_due {
                let mut due = self.due.lock().unwrap();
                if matches!(*due, Some(d) if d.generation == g && d.at <= SystemTime::now()) {
                    *due = far();
                }
            }
            let mut more = self.more.lock().unwrap();
            let s = CleanedSummary {
                more: *more > 0,
                ..Default::default()
            };
            *more = more.saturating_sub(1);
            Ok(s)
        }
        fn pending(&self) -> Option<Generation> {
            None
        }
    }

    fn far() -> Option<Due> {
        Some(Due {
            at: SystemTime::now() + Duration::from_secs(86400),
            generation: Generation::Old,
        })
    }

    fn run_for(host: Arc<Fake>, how_long: Duration) {
        let stop = Arc::new(AtomicBool::new(false));
        let (h, s) = (host.clone(), stop.clone());
        let t = std::thread::spawn(move || run(h.as_ref(), &fast(), &s, &|_, _| {}).unwrap());
        std::thread::sleep(how_long);
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
    }

    #[test]
    fn samples_at_start_and_after_file_changes() {
        let d = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(d.path()).unwrap();
        let host = Arc::new(Fake {
            watch: vec![dir.clone()],
            // no polling: only file changes bring a sample
            ..Arc::try_unwrap(Fake::new(far())).ok().unwrap()
        });
        let mut cfg = fast();
        cfg.agent_poll = Duration::from_secs(3600);
        let stop = Arc::new(AtomicBool::new(false));
        let (h, s) = (host.clone(), stop.clone());
        let t = std::thread::spawn(move || run(h.as_ref(), &cfg, &s, &|_, _| {}).unwrap());
        std::thread::sleep(Duration::from_millis(400));
        // At least the catch-up sample (FSEvents may also report the temp
        // dir's own creation late, which is one more).
        let before = *host.samples.lock().unwrap();
        assert!(before >= 1, "a catch-up sample");
        std::fs::write(dir.join("state.db-wal"), "x").unwrap();
        let mut seen = false;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            if *host.samples.lock().unwrap() > before {
                seen = true;
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        assert!(seen, "a file change brings a sample");
    }

    #[test]
    fn returned_is_called_at_start_and_on_every_poll() {
        let host = Fake::new(far());
        run_for(host.clone(), Duration::from_millis(450));
        let n = *host.returned.lock().unwrap();
        assert!(n >= 3, "{n}");
    }

    #[test]
    fn agent_exit_triggers_young_after_grace() {
        let mut agent = crate::testchild::sleep();
        let host = Fake::new(far());
        *host.agents.lock().unwrap() = vec![agent.id()];
        let stop = Arc::new(AtomicBool::new(false));
        let (h, s) = (host.clone(), stop.clone());
        let t = std::thread::spawn(move || run(h.as_ref(), &fast(), &s, &|_, _| {}).unwrap());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(host.log(), ["Young"], "catch-up only");
        host.agents.lock().unwrap().clear();
        agent.kill().unwrap();
        agent.wait().unwrap();
        std::thread::sleep(Duration::from_millis(600));
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        assert_eq!(host.log(), ["Young", "Young"]);
    }

    #[test]
    fn stale_watches_are_finished_at_start_and_after_each_agent_exit() {
        let mut agent = crate::testchild::sleep();
        let host = Fake::new(far());
        *host.agents.lock().unwrap() = vec![agent.id()];
        let stop = Arc::new(AtomicBool::new(false));
        let (h, s) = (host.clone(), stop.clone());
        let t = std::thread::spawn(move || run(h.as_ref(), &fast(), &s, &|_, _| {}).unwrap());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(*host.stale.lock().unwrap(), 1, "at start");
        host.agents.lock().unwrap().clear();
        agent.kill().unwrap();
        agent.wait().unwrap();
        std::thread::sleep(Duration::from_millis(600));
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        assert_eq!(*host.stale.lock().unwrap(), 2, "and after the exit");
    }

    #[test]
    fn an_agent_started_later_is_watched_too() {
        let host = Fake::new(far());
        let stop = Arc::new(AtomicBool::new(false));
        let (h, s) = (host.clone(), stop.clone());
        let t = std::thread::spawn(move || run(h.as_ref(), &fast(), &s, &|_, _| {}).unwrap());
        std::thread::sleep(Duration::from_millis(200));
        // A new agent appears after the loop started, then exits.
        let mut agent = crate::testchild::sleep();
        *host.agents.lock().unwrap() = vec![agent.id()];
        std::thread::sleep(Duration::from_millis(300));
        agent.kill().unwrap();
        agent.wait().unwrap();
        std::thread::sleep(Duration::from_millis(400));
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        assert_eq!(host.log(), ["Young", "Young"]);
    }

    #[test]
    fn deadline_runs_its_generation_once() {
        // No timer thread: on a slow runner it fired late, the deadline
        // was still in the past and ran a third time.
        let host = Arc::new(Fake {
            advance_due: true,
            ..Arc::try_unwrap(Fake::new(Some(Due {
                at: SystemTime::now() + Duration::from_millis(200),
                generation: Generation::Young,
            })))
            .ok()
            .unwrap()
        });
        run_for(host.clone(), Duration::from_millis(600));
        // Catch-up, then the deadline once.
        assert_eq!(host.log(), ["Young", "Young"]);
    }

    #[test]
    fn a_deadline_stuck_in_the_past_does_not_spin() {
        let host = Fake::new(Some(Due {
            at: SystemTime::now() - Duration::from_secs(60),
            generation: Generation::Young,
        }));
        run_for(host.clone(), Duration::from_millis(1000));
        // Catch-up, the stuck deadline, then at most one pass per min_pass.
        let n = host.log().len();
        assert!((2..=5).contains(&n), "{n} collections in 1 s");
    }

    #[test]
    fn unconfirmed_never_collects_or_spins() {
        let host = Arc::new(Fake {
            confirmed: false,
            ..Arc::try_unwrap(Fake::new(None)).ok().unwrap()
        });
        let calls = std::sync::atomic::AtomicU32::new(0);
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                run(host.as_ref(), &fast(), &stop, &|_, _| {
                    calls.fetch_add(1, Ordering::Relaxed);
                })
                .unwrap()
            });
            std::thread::sleep(Duration::from_millis(500));
            stop.store(true, Ordering::Relaxed);
        });
        assert_eq!(calls.load(Ordering::Relaxed), 0, "nothing to report");
        assert!(host.log().is_empty());
    }

    #[test]
    fn leftover_work_is_picked_up_soon() {
        let host = Fake::new(far());
        *host.more.lock().unwrap() = 2;
        run_for(host.clone(), Duration::from_millis(500));
        // Catch-up stopped at its budget twice; two more passes finish it.
        assert_eq!(host.log(), ["Young", "Young", "Young"]);
    }
}
