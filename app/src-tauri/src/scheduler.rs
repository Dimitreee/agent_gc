//! Background cycle: scan, clean what is safe, publish the report.

use std::time::Duration;

use agent_gc_core::engine::{CleanedSummary, Engine, Report};

pub const INTERVAL: Duration = Duration::from_secs(60 * 60);

/// What the scheduler needs from the engine; a trait so tests can fake it.
pub trait Cycle {
    fn scan(&self) -> Report;
    fn clean_auto(&self) -> anyhow::Result<CleanedSummary>;
}

impl Cycle for Engine {
    fn scan(&self) -> Report {
        Engine::scan(self)
    }
    fn clean_auto(&self) -> anyhow::Result<CleanedSummary> {
        Engine::clean_auto(self)
    }
}

/// One cycle: clean what is safe first, then scan so the report shows the result.
pub fn tick(engine: &dyn Cycle) -> Report {
    if let Err(e) = engine.clean_auto() {
        eprintln!("agent-gc: cleaning failed: {e:#}");
    }
    engine.scan()
}

/// Lock even if an earlier holder panicked: the data is still usable.
pub fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One cycle that never takes the background loop down with it.
pub fn safe_tick<E: Cycle>(engine: &std::sync::Mutex<E>) -> Option<Report> {
    let guard = lock(engine);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tick(&*guard))) {
        Ok(report) => Some(report),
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

    struct Fake(RefCell<Vec<&'static str>>);
    impl Cycle for Fake {
        fn scan(&self) -> Report {
            self.0.borrow_mut().push("scan");
            Report {
                installs: vec![],
                garbage: vec![],
                cleaned_today: CleanedSummary::default(),
                auto_clean_confirmed: true,
                clean_errors: vec![],
                restorable: vec![],
            }
        }
        fn clean_auto(&self) -> anyhow::Result<CleanedSummary> {
            self.0.borrow_mut().push("clean");
            Ok(CleanedSummary::default())
        }
    }

    #[test]
    fn scheduler_cleans_then_scans() {
        let f = Fake(RefCell::new(vec![]));
        let report = tick(&f);
        assert!(report.auto_clean_confirmed);
        assert_eq!(*f.0.borrow(), ["clean", "scan"]);
    }

    struct Panicky(std::cell::Cell<u32>);
    impl Cycle for Panicky {
        fn scan(&self) -> Report {
            self.0.set(self.0.get() + 1);
            if self.0.get() == 1 {
                panic!("first scan explodes");
            }
            Report {
                installs: vec![],
                garbage: vec![],
                cleaned_today: CleanedSummary::default(),
                auto_clean_confirmed: true,
                clean_errors: vec![],
                restorable: vec![],
            }
        }
        fn clean_auto(&self) -> anyhow::Result<CleanedSummary> {
            Ok(CleanedSummary::default())
        }
    }

    #[test]
    fn a_panicking_cycle_does_not_stop_the_next_one() {
        let m = std::sync::Mutex::new(Panicky(std::cell::Cell::new(0)));
        assert!(safe_tick(&m).is_none());
        assert!(safe_tick(&m).is_some(), "second cycle must still run");
        assert_eq!(lock(&m).0.get(), 2);
    }

    #[test]
    fn a_failed_clean_still_scans() {
        struct Failing;
        impl Cycle for Failing {
            fn scan(&self) -> Report {
                Report {
                    installs: vec![],
                    garbage: vec![],
                    cleaned_today: CleanedSummary::default(),
                    auto_clean_confirmed: false,
                    clean_errors: vec![],
                    restorable: vec![],
                }
            }
            fn clean_auto(&self) -> anyhow::Result<CleanedSummary> {
                anyhow::bail!("disk on fire")
            }
        }
        assert!(!tick(&Failing).auto_clean_confirmed);
    }
}
