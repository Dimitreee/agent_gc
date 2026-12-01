//! Background work of the menu bar app: the live collector while this app
//! owns collection (the `agent-gc` service may own it instead), and an hourly
//! refresh of the report either way.

use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::Duration;

use agent_gc_core::engine::Engine;
use agent_gc_core::live;

/// The report is refreshed at least this often.
pub const SCAN_EVERY: Duration = Duration::from_secs(60 * 60);
/// While someone else collects, try to take over this often.
pub const RETRY_OWNER: Duration = Duration::from_secs(60);

/// Lock even if an earlier holder panicked: the data is still usable.
pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Run `f`, turning a panic into `None` so a background loop survives it.
pub fn safe<R>(what: &str, f: impl FnOnce() -> R) -> Option<R> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => Some(r),
        Err(_) => {
            eprintln!("agent-gc: {what} failed unexpectedly; it runs again later");
            None
        }
    }
}

/// Collect live for as long as this process owns collection; otherwise
/// wait and try again. Never returns.
pub fn collect_forever(engine: &Mutex<Engine>, on_collect: &dyn Fn()) {
    let stop = AtomicBool::new(false);
    let cfg = live::Config::default();
    loop {
        let owner = lock(engine).store.try_own();
        if let Some(_owner) = owner {
            let result = safe("the live collector", || {
                live::run(engine, &cfg, &stop, &|_, _| on_collect())
            });
            if let Some(Err(e)) = result {
                eprintln!("agent-gc: live collector stopped: {e:#}");
            }
        }
        std::thread::sleep(RETRY_OWNER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_does_not_escape() {
        assert_eq!(safe("test", || panic!("boom")), None::<()>);
        assert_eq!(safe("test", || 7), Some(7));
    }

    #[test]
    fn poisoned_lock_is_still_usable() {
        let m = std::sync::Arc::new(Mutex::new(1));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert_eq!(*lock(&m), 1);
    }
}
