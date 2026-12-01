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
                }
            }
            fn clean_auto(&self) -> anyhow::Result<CleanedSummary> {
                anyhow::bail!("disk on fire")
            }
        }
        assert!(!tick(&Failing).auto_clean_confirmed);
    }
}
