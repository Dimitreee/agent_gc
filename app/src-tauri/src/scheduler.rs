//! Background cycle: the pacer decides which generation to collect; the
//! report is refreshed after a collection, and at least hourly.

use std::time::{Duration, Instant};

use agent_gc_core::engine::{CleanedSummary, Engine, Report};
use agent_gc_core::gc::Generation;

/// How often the loop asks the pacer whether something is due.
pub const TICK: Duration = Duration::from_secs(60);
/// The report is refreshed at least this often.
pub const SCAN_EVERY: Duration = Duration::from_secs(60 * 60);

/// What the scheduler needs from the engine; a trait so tests can fake it.
pub trait Cycle {
    fn scan(&self) -> Report;
    fn pending(&self) -> Option<Generation>;
    fn collect(&self, generation: Generation) -> anyhow::Result<CleanedSummary>;
}

impl Cycle for Engine {
    fn scan(&self) -> Report {
        Engine::scan(self)
    }
    fn pending(&self) -> Option<Generation> {
        Engine::pending(self)
    }
    fn collect(&self, generation: Generation) -> anyhow::Result<CleanedSummary> {
        Engine::collect(self, generation)
    }
}

/// One tick: collect the generation that is due, then scan if anything was
/// collected or the last report is older than `SCAN_EVERY`.
pub fn tick(engine: &dyn Cycle, last_scan: Option<Instant>) -> Option<Report> {
    let collected = match engine.pending() {
        Some(g) => {
            if let Err(e) = engine.collect(g) {
                eprintln!("agent-gc: cleaning failed: {e:#}");
            }
            true
        }
        None => false,
    };
    let stale = last_scan.is_none_or(|t| t.elapsed() >= SCAN_EVERY);
    (collected || stale).then(|| engine.scan())
}

/// Lock even if an earlier holder panicked: the data is still usable.
pub fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One tick that never takes the background loop down with it.
pub fn safe_tick<E: Cycle>(
    engine: &std::sync::Mutex<E>,
    last_scan: Option<Instant>,
) -> Option<Report> {
    let guard = lock(engine);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tick(&*guard, last_scan))) {
        Ok(report) => report,
        Err(_) => {
            eprintln!("agent-gc: a cleaning cycle failed unexpectedly; the next one runs as usual");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn empty(confirmed: bool) -> Report {
        Report {
            installs: vec![],
            garbage: vec![],
            cleaned_today: CleanedSummary::default(),
            auto_clean_confirmed: confirmed,
            clean_errors: vec![],
            restorable: vec![],
        }
    }

    struct Fake {
        due: Option<Generation>,
        log: RefCell<Vec<String>>,
        fail: bool,
    }
    impl Fake {
        fn new(due: Option<Generation>) -> Fake {
            Fake {
                due,
                log: RefCell::new(vec![]),
                fail: false,
            }
        }
    }
    impl Cycle for Fake {
        fn scan(&self) -> Report {
            self.log.borrow_mut().push("scan".into());
            empty(true)
        }
        fn pending(&self) -> Option<Generation> {
            self.due
        }
        fn collect(&self, g: Generation) -> anyhow::Result<CleanedSummary> {
            self.log.borrow_mut().push(format!("collect {g:?}"));
            if self.fail {
                anyhow::bail!("disk on fire")
            }
            Ok(CleanedSummary::default())
        }
    }

    #[test]
    fn due_generation_is_collected_then_scanned() {
        let f = Fake::new(Some(Generation::Young));
        assert!(tick(&f, Some(Instant::now())).is_some());
        assert_eq!(*f.log.borrow(), ["collect Young", "scan"]);
    }

    #[test]
    fn nothing_due_and_fresh_report_does_nothing() {
        let f = Fake::new(None);
        assert!(tick(&f, Some(Instant::now())).is_none());
        assert!(f.log.borrow().is_empty());
    }

    #[test]
    fn first_or_stale_report_is_scanned() {
        let f = Fake::new(None);
        assert!(tick(&f, None).is_some());
        assert_eq!(*f.log.borrow(), ["scan"]);
    }

    #[test]
    fn a_failed_clean_still_scans() {
        let mut f = Fake::new(Some(Generation::Old));
        f.fail = true;
        assert!(tick(&f, Some(Instant::now())).is_some());
        assert_eq!(*f.log.borrow(), ["collect Old", "scan"]);
    }

    struct Panicky(std::cell::Cell<u32>);
    impl Cycle for Panicky {
        fn scan(&self) -> Report {
            self.0.set(self.0.get() + 1);
            if self.0.get() == 1 {
                panic!("first scan explodes");
            }
            empty(true)
        }
        fn pending(&self) -> Option<Generation> {
            None
        }
        fn collect(&self, _: Generation) -> anyhow::Result<CleanedSummary> {
            Ok(CleanedSummary::default())
        }
    }

    #[test]
    fn a_panicking_cycle_does_not_stop_the_next_one() {
        let m = std::sync::Mutex::new(Panicky(std::cell::Cell::new(0)));
        assert!(safe_tick(&m, None).is_none());
        assert!(safe_tick(&m, None).is_some(), "second cycle must still run");
        assert_eq!(lock(&m).0.get(), 2);
    }
}
