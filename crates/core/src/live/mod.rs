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

use crate::engine::{CleanedSummary, Engine};
use crate::gc::Generation;
use crate::procs;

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
        }
    }
}

/// What the loop needs from the engine.
pub trait Host {
    fn next_due(&self) -> SystemTime;
    fn agent_pids(&self) -> Vec<u32>;
    fn watch_paths(&self) -> Vec<PathBuf>;
    fn collect(&self, generation: Generation) -> Result<CleanedSummary>;
    /// The generation the pacer says is due (disk pressure included).
    fn pending(&self) -> Option<Generation>;
}

impl Host for Engine {
    fn next_due(&self) -> SystemTime {
        Engine::next_due(self)
    }
    fn agent_pids(&self) -> Vec<u32> {
        self.procs
            .list()
            .iter()
            .filter(|p| procs::is_agent(p))
            .map(|p| p.pid)
            .collect()
    }
    fn watch_paths(&self) -> Vec<PathBuf> {
        let mut out = vec![self.tmp_root()];
        out.extend(self.installs().into_iter().map(|(_, i)| i.config_dir));
        out
    }
    fn collect(&self, generation: Generation) -> Result<CleanedSummary> {
        Engine::collect(self, generation)
    }
    fn pending(&self) -> Option<Generation> {
        Engine::pending(self)
    }
}

/// An engine shared with others (the tray app): locked per call.
impl<H: Host> Host for std::sync::Mutex<H> {
    fn next_due(&self) -> SystemTime {
        lock(self).next_due()
    }
    fn agent_pids(&self) -> Vec<u32> {
        lock(self).agent_pids()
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

/// Run until `stop` is set. `on_collect` hears about every collection.
pub fn run(
    host: &dyn Host,
    cfg: &Config,
    stop: &AtomicBool,
    on_collect: &dyn Fn(Generation, &CleanedSummary),
) -> Result<()> {
    let mut exits = exits::ExitWatcher::new()?;
    let fs = watch::FsWatcher::new(&host.watch_paths())?;
    let collect = |g: Generation| match host.collect(g) {
        Ok(s) => on_collect(g, &s),
        Err(e) => eprintln!("agent-gc: {g:?} collection failed: {e:#}"),
    };
    // Catch up first: whatever is due now.
    collect(Generation::Old);
    collect(Generation::Young);
    let mut due = host.next_due();
    exits.set(&host.agent_pids());
    let mut last_recompute = Instant::now();
    let mut agent_exit: Option<Instant> = None;
    let mut fs_dirty: Option<Instant> = None;
    let mut next_disk = Instant::now() + cfg.disk_every;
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
            ],
        );
        if !exits.wait(wait).is_empty() {
            agent_exit.get_or_insert_with(Instant::now);
        }
        if fs.changed() {
            fs_dirty = Some(Instant::now());
        }
        let now = Instant::now();
        let mut recompute = false;
        if ready(agent_exit, cfg.grace, now) {
            agent_exit = None;
            collect(Generation::Young);
            recompute = true;
        }
        if SystemTime::now() >= due {
            collect(Generation::Old);
            collect(Generation::Young);
            recompute = true;
        }
        if now >= next_disk {
            next_disk = now + cfg.disk_every;
            if let Some(g) = host.pending() {
                collect(g);
                recompute = true;
            }
        }
        if ready(fs_dirty, cfg.debounce, now)
            && now.duration_since(last_recompute) >= cfg.min_recompute
        {
            fs_dirty = None;
            recompute = true;
        }
        if recompute {
            due = host.next_due();
            exits.set(&host.agent_pids());
            last_recompute = Instant::now();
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
            slice: Duration::from_millis(50),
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
        due: Mutex<SystemTime>,
    }
    impl Host for Fake {
        fn next_due(&self) -> SystemTime {
            *self.due.lock().unwrap()
        }
        fn agent_pids(&self) -> Vec<u32> {
            self.agents.lock().unwrap().clone()
        }
        fn watch_paths(&self) -> Vec<PathBuf> {
            vec![]
        }
        fn collect(&self, g: Generation) -> Result<CleanedSummary> {
            self.log.lock().unwrap().push(format!("{g:?}"));
            Ok(CleanedSummary::default())
        }
        fn pending(&self) -> Option<Generation> {
            None
        }
    }

    fn spawn_loop(host: Arc<Fake>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            run(host.as_ref(), &fast(), &stop, &|_, _| {}).unwrap();
        })
    }

    #[test]
    fn agent_exit_triggers_young_after_grace() {
        let mut agent = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let host = Arc::new(Fake {
            log: Mutex::new(vec![]),
            agents: Mutex::new(vec![agent.id()]),
            due: Mutex::new(SystemTime::now() + Duration::from_secs(86400)),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let t = spawn_loop(host.clone(), stop.clone());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(*host.log.lock().unwrap(), ["Old", "Young"], "catch-up only");
        host.agents.lock().unwrap().clear();
        agent.kill().unwrap();
        agent.wait().unwrap();
        std::thread::sleep(Duration::from_millis(600));
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        assert_eq!(*host.log.lock().unwrap(), ["Old", "Young", "Young"]);
    }

    #[test]
    fn deadline_triggers_collection() {
        let host = Arc::new(Fake {
            log: Mutex::new(vec![]),
            agents: Mutex::new(vec![]),
            due: Mutex::new(SystemTime::now() + Duration::from_millis(300)),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let t = spawn_loop(host.clone(), stop.clone());
        std::thread::sleep(Duration::from_millis(150));
        // The deadline is recomputed after the collection; push it away.
        *host.due.lock().unwrap() = SystemTime::now() + Duration::from_secs(86400);
        std::thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        // Catch-up, then once at the deadline: not a spin.
        assert_eq!(*host.log.lock().unwrap(), ["Old", "Young", "Old", "Young"]);
    }
}
