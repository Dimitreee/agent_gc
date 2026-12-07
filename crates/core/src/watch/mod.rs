//! A watched Claude Code process: its state on disk, used by the
//! SessionStart/SessionEnd hooks and the background worker.

pub mod hook;
pub mod state;
pub mod worker;
