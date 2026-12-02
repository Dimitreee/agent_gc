//! What a long operation is doing right now, for a progress line. The engine
//! names each step as it starts; a front end (the CLI's spinner) reads it.
//! Nothing is printed here, and setting a step costs a lock and a string.

use std::sync::Mutex;

static STEP: Mutex<Option<String>> = Mutex::new(None);

/// The step that starts now (`measuring ~/.claude`).
pub fn step(msg: impl Into<String>) {
    *STEP.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.into());
}

/// The current step, if any.
pub fn current() -> Option<String> {
    STEP.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Forget the step (the operation is over).
pub fn clear() {
    *STEP.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

#[cfg(test)]
mod tests {
    #[test]
    fn step_is_read_back_and_cleared() {
        super::step("measuring ~/.claude");
        assert_eq!(super::current().as_deref(), Some("measuring ~/.claude"));
        super::clear();
        assert_eq!(super::current(), None);
    }
}
