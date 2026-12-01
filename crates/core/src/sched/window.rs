//! The subscription window: Claude Code hands its rate-limit usage only to
//! the status line command, which records it per installation
//! (`top::limits` snapshots). The scheduler reads it from there.

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::top::limits::{is_fresh, read_snapshot, snapshot_path};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Window {
    pub five_hour_pct: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub seven_day_pct: Option<f64>,
    pub captured_at: DateTime<Utc>,
}

/// The five-hour window of `install_id` from its snapshot under `data_dir`,
/// unless missing, stale or past its reset (`top::limits::is_fresh`), or
/// without a five-hour window.
pub fn current(data_dir: &Path, install_id: &str, now: DateTime<Utc>) -> Option<Window> {
    let s = read_snapshot(&snapshot_path(data_dir, install_id))?;
    if !is_fresh(&s, now) {
        return None;
    }
    let five = s.five_hour.as_ref()?;
    Some(Window {
        five_hour_pct: five.used_percentage,
        resets_at: DateTime::from_timestamp(five.resets_at, 0),
        seven_day_pct: s.seven_day.as_ref().map(|w| w.used_percentage),
        captured_at: s.at,
    })
}

/// [`current`] for the installation a process with this environment uses
/// (`CLAUDE_CONFIG_DIR`, else `~/.claude`).
pub fn current_for_env(
    data_dir: &Path,
    env: &HashMap<String, String>,
    now: DateTime<Utc>,
) -> Option<Window> {
    let id = crate::claude::discover::install_id_from_env(env)?;
    current(data_dir, &id, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::limits::{Snapshot, Window as LimitWindow};
    use chrono::Duration;

    const ID: &str = "claude:~/.claude";

    fn write(data: &Path, id: &str, at: DateTime<Utc>, five: Option<(f64, i64)>) {
        let s = Snapshot {
            at,
            five_hour: five.map(|(p, r)| LimitWindow {
                used_percentage: p,
                resets_at: r,
            }),
            seven_day: Some(LimitWindow {
                used_percentage: 12.5,
                resets_at: 4102444800,
            }),
        };
        let p = snapshot_path(data, id);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, serde_json::to_vec(&s).unwrap()).unwrap();
    }

    #[test]
    fn fresh_snapshot_gives_the_window() {
        let d = tempfile::tempdir().unwrap();
        let now = Utc::now();
        write(
            d.path(),
            ID,
            now - Duration::minutes(1),
            Some((64.0, 4102444800)),
        );
        let w = current(d.path(), ID, now).unwrap();
        assert_eq!(w.five_hour_pct, 64.0);
        assert_eq!(w.seven_day_pct, Some(12.5));
        assert_eq!(w.resets_at, DateTime::from_timestamp(4102444800, 0));
        assert_eq!(w.captured_at, now - Duration::minutes(1));
        assert!(current(d.path(), "claude:~/.other", now).is_none());
    }

    #[test]
    fn stale_or_missing_window_is_none() {
        let d = tempfile::tempdir().unwrap();
        let now = Utc::now();
        assert!(current(d.path(), ID, now).is_none());
        write(
            d.path(),
            ID,
            now - Duration::minutes(16),
            Some((64.0, 4102444800)),
        );
        assert!(current(d.path(), ID, now).is_none());
        write(d.path(), ID, now, None);
        assert!(current(d.path(), ID, now).is_none());
    }

    #[test]
    fn window_past_its_reset_is_none() {
        let d = tempfile::tempdir().unwrap();
        let now = Utc::now();
        write(d.path(), ID, now, Some((95.0, now.timestamp())));
        assert!(current(d.path(), ID, now).is_none());
        write(
            d.path(),
            ID,
            now,
            Some((95.0, (now + Duration::minutes(5)).timestamp())),
        );
        assert!(current(d.path(), ID, now).is_some());
    }

    #[test]
    fn env_selects_the_install() {
        let d = tempfile::tempdir().unwrap();
        let now = Utc::now();
        write(d.path(), ID, now, Some((10.0, 4102444800)));
        write(
            d.path(),
            "claude:~/.claude-work",
            now,
            Some((70.0, 4102444800)),
        );
        let env = |cfg: Option<&str>| {
            let mut e = HashMap::from([("HOME".to_string(), "/h".to_string())]);
            if let Some(c) = cfg {
                e.insert("CLAUDE_CONFIG_DIR".to_string(), c.to_string());
            }
            e
        };
        let pct = |e: &HashMap<String, String>| {
            current_for_env(d.path(), e, now).map(|w| w.five_hour_pct)
        };
        assert_eq!(pct(&env(None)), Some(10.0));
        assert_eq!(pct(&env(Some(""))), Some(10.0));
        assert_eq!(pct(&env(Some("/h/.claude-work"))), Some(70.0));
        assert_eq!(pct(&env(Some("~/.claude-work"))), Some(70.0));
        assert_eq!(pct(&env(Some("/elsewhere"))), None);
        assert_eq!(pct(&HashMap::new()), None);
    }
}
