//! The subscription window: Claude Code hands its rate-limit usage only to
//! the status line command, so the status line wrapper captures it here.

use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config_edit::write_atomic;

const FILE: &str = "rate_limits.json";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Window {
    pub five_hour_pct: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub seven_day_pct: Option<f64>,
    pub captured_at: DateTime<Utc>,
}

/// Remember `rate_limits` from the status line input; no-op without a
/// five-hour percentage (not a claude.ai subscription).
pub fn capture(dir: &Path, statusline_input: &Value, now: DateTime<Utc>) -> Result<()> {
    let limits = &statusline_input["rate_limits"];
    let Some(five_hour_pct) = limits["five_hour"]["used_percentage"].as_f64() else {
        return Ok(());
    };
    let window = Window {
        five_hour_pct,
        resets_at: limits["five_hour"]["resets_at"]
            .as_i64()
            .and_then(|s| DateTime::from_timestamp(s, 0)),
        seven_day_pct: limits["seven_day"]["used_percentage"].as_f64(),
        captured_at: now,
    };
    std::fs::create_dir_all(dir)?;
    write_atomic(&dir.join(FILE), &serde_json::to_vec(&window)?)
}

/// The last captured window, unless missing, older than 10 minutes or past
/// its reset (its percentage then belongs to a window that is over).
pub fn current(dir: &Path, now: DateTime<Utc>) -> Option<Window> {
    let window: Window = serde_json::from_slice(&std::fs::read(dir.join(FILE)).ok()?).ok()?;
    let fresh = now - window.captured_at <= Duration::minutes(10);
    let reset = window.resets_at.is_some_and(|r| r <= now);
    (fresh && !reset).then_some(window)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input() -> Value {
        json!({"rate_limits":{
            "five_hour":{"used_percentage":64,"resets_at":4102444800i64},
            "seven_day":{"used_percentage":12.5,"resets_at":4102444800i64}}})
    }

    #[test]
    fn capture_then_current() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("sched");
        let now = Utc::now();
        capture(&dir, &input(), now).unwrap();
        let w = current(&dir, now).unwrap();
        assert_eq!(w.five_hour_pct, 64.0);
        assert_eq!(w.seven_day_pct, Some(12.5));
        assert_eq!(w.resets_at, DateTime::from_timestamp(4102444800, 0));
    }

    #[test]
    fn stale_window_is_none() {
        let d = tempfile::tempdir().unwrap();
        let now = Utc::now();
        capture(d.path(), &input(), now - Duration::minutes(11)).unwrap();
        assert!(current(d.path(), now).is_none());
    }

    #[test]
    fn window_past_its_reset_is_none() {
        let d = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let at = |t: DateTime<Utc>| json!({"rate_limits":{"five_hour":{"used_percentage":95,"resets_at":t.timestamp()}}});
        capture(d.path(), &at(now - Duration::seconds(1)), now).unwrap();
        assert!(current(d.path(), now).is_none());
        capture(d.path(), &at(now), now).unwrap();
        assert!(current(d.path(), now).is_none());
        capture(d.path(), &at(now + Duration::minutes(5)), now).unwrap();
        assert!(current(d.path(), now).is_some());
    }

    #[test]
    fn no_rate_limits_writes_nothing() {
        let d = tempfile::tempdir().unwrap();
        capture(d.path(), &json!({"x":1}), Utc::now()).unwrap();
        assert!(!d.path().join(FILE).exists());
        assert!(current(d.path(), Utc::now()).is_none());
    }
}
