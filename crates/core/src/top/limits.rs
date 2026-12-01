//! Plan limit snapshots written by the Claude Code status line, per install,
//! and grouping of installs that share one account.

use crate::model::Installation;
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Window {
    pub used_percentage: f64,
    pub resets_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub at: DateTime<Utc>,
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
}

/// None when `rate_limits` is absent or null (or not available). Numbers may
/// be integers or floats.
pub fn parse_status_input(json: &serde_json::Value) -> Option<(Option<Window>, Option<Window>)> {
    if json.get("rate_limits_available") == Some(&serde_json::Value::Bool(false)) {
        return None;
    }
    let rl = json.get("rate_limits")?;
    if !rl.is_object() {
        return None;
    }
    let win = |k: &str| -> Option<Window> {
        let w = rl.get(k)?;
        Some(Window {
            used_percentage: w.get("used_percentage")?.as_f64()?,
            resets_at: {
                let r = w.get("resets_at")?;
                r.as_i64()
                    .or_else(|| r.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))?
            },
        })
    };
    let (five, seven) = (win("five_hour"), win("seven_day"));
    if five.is_none() && seven.is_none() {
        return None;
    }
    Some((five, seven))
}

/// A file-name-safe form of an id: anything but ASCII letters, digits, `.`,
/// `_` and `-` becomes `_`.
pub fn slug(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn snapshot_path(data_dir: &Path, install_id: &str) -> PathBuf {
    data_dir
        .join("limits")
        .join(format!("{}.json", slug(install_id)))
}

/// Merges one session's numbers into what is already known for the install.
pub fn merge(
    existing: Option<&Snapshot>,
    incoming_five: Option<Window>,
    incoming_seven: Option<Window>,
    now: DateTime<Utc>,
) -> Snapshot {
    let merge_one = |old: Option<&Window>, new: Option<Window>| -> Option<Window> {
        let old = old.filter(|w| now.timestamp() < w.resets_at);
        let new = new.filter(|w| now.timestamp() < w.resets_at);
        match (old, new) {
            (old, None) => old.cloned(),
            (None, new) => new,
            (Some(o), Some(n)) => {
                // Reset times within a minute of each other are one block.
                if (n.resets_at - o.resets_at).abs() <= 60 {
                    Some(Window {
                        used_percentage: o.used_percentage.max(n.used_percentage),
                        resets_at: o.resets_at.max(n.resets_at),
                    })
                } else if n.resets_at > o.resets_at {
                    Some(n)
                } else {
                    Some(o.clone())
                }
            }
        }
    };
    Snapshot {
        at: now,
        five_hour: merge_one(existing.and_then(|e| e.five_hour.as_ref()), incoming_five),
        seven_day: merge_one(existing.and_then(|e| e.seven_day.as_ref()), incoming_seven),
    }
}

/// Merges `s`'s windows into the file (see `merge`). Ok(false) = debounced
/// (nothing changed and the file was written less than 10 s ago).
pub fn write_snapshot(path: &Path, s: &Snapshot, now: DateTime<Utc>) -> Result<bool> {
    let old = read_snapshot(path);
    let merged = merge(old.as_ref(), s.five_hour.clone(), s.seven_day.clone(), now);
    if let Some(old) = &old {
        if old.five_hour == merged.five_hour
            && old.seven_day == merged.seven_day
            && now - old.at < Duration::seconds(10)
        {
            return Ok(false);
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::config_edit::write_atomic(path, &serde_json::to_vec(&merged)?)?;
    Ok(true)
}

pub fn read_snapshot(path: &Path) -> Option<Snapshot> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Fresh: written within 15 minutes and no window the snapshot carries has
/// reset. A missing window (e.g. no five-hour block started yet) is fine.
pub fn is_fresh(s: &Snapshot, now: DateTime<Utc>) -> bool {
    let open = |w: &Option<Window>| w.as_ref().is_none_or(|w| now.timestamp() < w.resets_at);
    now - s.at <= Duration::minutes(15) && open(&s.five_hour) && open(&s.seven_day)
}

/// A session's (or the closed sessions') part of the five-hour window, in
/// percent points.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub enum Share {
    /// Estimated share of the plan's five-hour window.
    Estimated(f64),
    /// Fresh numbers are missing: share of the locally recorded usage.
    Relative(f64),
}

/// Limits of one account (all installs that share it).
#[derive(Serialize, Clone, Debug)]
pub struct AccountLimits {
    pub installs: Vec<String>,
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
    pub fresh: bool,
    /// When the numbers were recorded; `None` when there are none.
    pub snapshot_at: Option<DateTime<Utc>>,
    /// Closed sessions (no live row) summed.
    pub other: Option<Share>,
}

/// Splits the five-hour window over sessions by weight. `used_pct` is the
/// plan's used percentage when a fresh snapshot exists (shares are then
/// `Estimated`), `None` for the relative fallback. No weight at all: no shares.
pub fn split(
    used_pct: Option<f64>,
    weights: &[(String, f64)],
    other_weight: f64,
) -> (Vec<(String, Share)>, Option<Share>) {
    let total: f64 = weights.iter().map(|(_, w)| w).sum::<f64>() + other_weight;
    if total <= 0.0 {
        return (Vec::new(), None);
    }
    // `+ 0.0` turns the -0.0 of an empty weight sum into 0.0.
    let share = |w: f64| match used_pct {
        Some(used) => Share::Estimated(used * w / total + 0.0),
        None => Share::Relative(100.0 * w / total + 0.0),
    };
    let rows = weights
        .iter()
        .map(|(k, w)| (k.clone(), share(*w)))
        .collect();
    let other = (other_weight > 0.0).then(|| share(other_weight));
    (rows, other)
}

/// Start of the weighting window: the plan block start when fresh, else the
/// last five hours.
pub fn window_start(snap: Option<&Snapshot>, now: DateTime<Utc>) -> DateTime<Utc> {
    let block = snap
        .filter(|s| is_fresh(s, now))
        .and_then(|s| s.five_hour.as_ref())
        .and_then(|w| DateTime::from_timestamp(w.resets_at, 0));
    block.map_or(now - Duration::hours(5), |r| r - Duration::hours(5))
}

/// The snapshot of an account: the newest fresh one, else the newest at all.
pub fn best_snapshot(snaps: Vec<Snapshot>, now: DateTime<Utc>) -> Option<Snapshot> {
    snaps.into_iter().max_by_key(|s| (is_fresh(s, now), s.at))
}

#[derive(Deserialize)]
struct GlobalConfig {
    #[serde(rename = "oauthAccount")]
    oauth_account: Option<OauthAccount>,
}

#[derive(Deserialize)]
struct OauthAccount {
    #[serde(rename = "accountUuid")]
    account_uuid: Option<String>,
}

/// Opaque account key for grouping only. Never print, log or persist it.
pub fn account_key(inst: &Installation, home: &Path) -> Option<String> {
    let path = if inst.config_dir == home.join(".claude") {
        home.join(".claude.json")
    } else {
        inst.config_dir.join(".claude.json")
    };
    let cfg: GlobalConfig = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    cfg.oauth_account?.account_uuid.filter(|u| !u.is_empty())
}

/// Install ids per account, in first-seen order. Unknown account: own group.
pub fn group_by_account(installs: &[Installation], home: &Path) -> Vec<Vec<String>> {
    let mut keys: Vec<Option<String>> = Vec::new();
    let mut groups: Vec<Vec<String>> = Vec::new();
    for i in installs {
        let k = account_key(i, home);
        match k
            .as_ref()
            .and_then(|k| keys.iter().position(|e| e.as_ref() == Some(k)))
        {
            Some(idx) => groups[idx].push(i.id.clone()),
            None => {
                keys.push(k);
                groups.push(vec![i.id.clone()]);
            }
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AgentKind;
    use serde_json::json;
    use std::fs;

    fn win(p: f64, r: i64) -> Window {
        Window {
            used_percentage: p,
            resets_at: r,
        }
    }

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn pair(k: &str, w: f64) -> (String, f64) {
        (k.to_string(), w)
    }

    #[test]
    fn split_estimated_proportional() {
        let (rows, other) = split(Some(40.0), &[pair("a", 300.0), pair("b", 100.0)], 0.0);
        assert_eq!(rows[0], ("a".into(), Share::Estimated(30.0)));
        assert_eq!(rows[1], ("b".into(), Share::Estimated(10.0)));
        assert_eq!(other, None);
    }

    #[test]
    fn split_with_other() {
        let (rows, other) = split(Some(40.0), &[pair("a", 300.0), pair("b", 100.0)], 100.0);
        assert_eq!(rows[0].1, Share::Estimated(24.0));
        assert_eq!(rows[1].1, Share::Estimated(8.0));
        assert_eq!(other, Some(Share::Estimated(8.0)));
    }

    #[test]
    fn split_relative_and_empty() {
        let (rows, _) = split(None, &[pair("a", 300.0), pair("b", 100.0)], 0.0);
        assert_eq!(rows[0].1, Share::Relative(75.0));
        let (rows, other) = split(Some(40.0), &[pair("a", 0.0)], 0.0);
        assert!(rows.is_empty() && other.is_none());
    }

    #[test]
    fn split_never_returns_negative_zero() {
        // An idle session's empty weight sum is -0.0.
        let empty: f64 = std::iter::empty::<f64>().sum();
        for used in [Some(40.0), None] {
            let (rows, other) = split(used, &[pair("idle", empty), pair("b", 100.0)], empty);
            let x = match &rows[0].1 {
                Share::Estimated(x) | Share::Relative(x) => *x,
            };
            assert!(x == 0.0 && x.is_sign_positive(), "{x:?}");
            assert!(other.is_none());
        }
    }

    #[test]
    fn parses_rate_limits() {
        let v = json!({"rate_limits":{"five_hour":{"used_percentage":42.5,"resets_at":1796160000},"seven_day":{"used_percentage":18,"resets_at":1796500000}}});
        let (f, s) = parse_status_input(&v).unwrap();
        assert_eq!(f, Some(win(42.5, 1796160000)));
        assert_eq!(s, Some(win(18.0, 1796500000)));
    }

    #[test]
    fn parses_float_reset_and_int_percentage() {
        let v = json!({"rate_limits":{"five_hour":{"used_percentage":42,"resets_at":1796160000.0},"seven_day":{"used_percentage":18.5,"resets_at":1796500000.7}}});
        let (f, s) = parse_status_input(&v).unwrap();
        assert_eq!(f, Some(win(42.0, 1796160000)));
        assert_eq!(s, Some(win(18.5, 1796500000)));
    }

    #[test]
    fn no_rate_limits_is_none() {
        assert!(parse_status_input(&json!({})).is_none());
        assert!(parse_status_input(&json!({"rate_limits":null})).is_none());
        assert!(parse_status_input(&json!({"rate_limits_available":false,"rate_limits":{"five_hour":{"used_percentage":1,"resets_at":2}}})).is_none());
    }

    #[test]
    fn empty_rate_limits_is_none() {
        assert!(parse_status_input(&json!({"rate_limits":{}})).is_none());
        assert!(
            parse_status_input(&json!({"rate_limits":{"five_hour":{"used_percentage":"x"}}}))
                .is_none()
        );
    }

    #[test]
    fn write_is_atomic_and_debounced() {
        let d = tempfile::tempdir().unwrap();
        let p = snapshot_path(d.path(), "claude:~/.claude");
        let t0 = at("2026-12-01T10:00:00Z");
        const R: i64 = 4_000_000_000;
        let s = Snapshot {
            at: t0,
            five_hour: Some(win(10.0, R)),
            seven_day: Some(win(5.0, R + 100)),
        };
        assert!(write_snapshot(&p, &s, t0).unwrap());
        assert_eq!(read_snapshot(&p), Some(s.clone()));
        let before = fs::read(&p).unwrap();
        let t1 = t0 + Duration::seconds(5);
        let s2 = Snapshot {
            at: t1,
            ..s.clone()
        };
        assert!(!write_snapshot(&p, &s2, t1).unwrap());
        assert_eq!(fs::read(&p).unwrap(), before);
        let s3 = Snapshot {
            at: t1,
            five_hour: Some(win(11.0, R)),
            seven_day: s.seven_day.clone(),
        };
        assert!(write_snapshot(&p, &s3, t1).unwrap());
        assert_eq!(read_snapshot(&p), Some(s3.clone()));
        let t2 = t1 + Duration::seconds(10);
        let s4 = Snapshot { at: t2, ..s3 };
        assert!(write_snapshot(&p, &s4, t2).unwrap());
    }

    #[test]
    fn null_does_not_erase_known_window() {
        let t = at("2026-12-01T10:00:00Z");
        let r = t.timestamp() + 3600;
        let old = Snapshot {
            at: t,
            five_hour: Some(win(26.0, r)),
            seven_day: Some(win(5.0, r)),
        };
        let m = merge(
            Some(&old),
            None,
            Some(win(6.0, r)),
            t + Duration::seconds(3),
        );
        assert_eq!(m.five_hour, Some(win(26.0, r)));
        assert_eq!(m.seven_day, Some(win(6.0, r)));
        assert_eq!(m.at, t + Duration::seconds(3));
        let fresh = merge(None, Some(win(1.0, r)), None, t);
        assert_eq!(fresh.five_hour, Some(win(1.0, r)));
        assert_eq!(fresh.seven_day, None);
    }

    #[test]
    fn same_block_takes_max() {
        let t = at("2026-12-01T10:00:00Z");
        let r = t.timestamp() + 3600;
        let old = Snapshot {
            at: t,
            five_hour: Some(win(26.0, r)),
            seven_day: Some(win(35.0, r)),
        };
        let m = merge(Some(&old), Some(win(20.0, r)), Some(win(40.0, r)), t);
        assert_eq!(m.five_hour, Some(win(26.0, r)));
        assert_eq!(m.seven_day, Some(win(40.0, r)));
    }

    #[test]
    fn newer_block_replaces_older() {
        let t = at("2026-12-01T10:00:00Z");
        let r = t.timestamp() + 3600;
        let old = Snapshot {
            at: t,
            five_hour: Some(win(90.0, r)),
            seven_day: None,
        };
        let m = merge(Some(&old), Some(win(3.0, r + 18000)), None, t);
        assert_eq!(m.five_hour, Some(win(3.0, r + 18000)));
    }

    #[test]
    fn older_block_never_replaces_newer() {
        let t = at("2026-12-01T10:00:00Z");
        let r = t.timestamp() + 3600;
        let old = Snapshot {
            at: t,
            five_hour: Some(win(3.0, r + 18000)),
            seven_day: None,
        };
        let m = merge(Some(&old), Some(win(90.0, r)), None, t);
        assert_eq!(m.five_hour, Some(win(3.0, r + 18000)));
    }

    #[test]
    fn expired_window_is_dropped() {
        let t = at("2026-12-01T10:00:00Z");
        let past = t.timestamp() - 10;
        let old = Snapshot {
            at: t - Duration::hours(1),
            five_hour: Some(win(50.0, past)),
            seven_day: Some(win(50.0, past)),
        };
        let m = merge(Some(&old), None, Some(win(1.0, t.timestamp() + 100)), t);
        assert_eq!(m.five_hour, None);
        assert_eq!(m.seven_day, Some(win(1.0, t.timestamp() + 100)));
    }

    #[test]
    fn write_snapshot_merges_with_file() {
        let d = tempfile::tempdir().unwrap();
        let p = snapshot_path(d.path(), "x");
        let t = at("2026-12-01T10:00:00Z");
        let r = t.timestamp() + 3600;
        let a = Snapshot {
            at: t,
            five_hour: Some(win(26.0, r)),
            seven_day: None,
        };
        write_snapshot(&p, &a, t).unwrap();
        let b = Snapshot {
            at: t,
            five_hour: None,
            seven_day: Some(win(7.0, r)),
        };
        assert!(write_snapshot(&p, &b, t + Duration::seconds(20)).unwrap());
        let s = read_snapshot(&p).unwrap();
        assert_eq!(s.five_hour, Some(win(26.0, r)));
        assert_eq!(s.seven_day, Some(win(7.0, r)));
    }

    #[test]
    fn expired_incoming_window_is_ignored() {
        let t = at("2026-12-01T10:00:00Z");
        let past = t.timestamp() - 10;
        let m = merge(None, Some(win(50.0, past)), Some(win(50.0, past)), t);
        assert_eq!(m.five_hour, None);
        assert_eq!(m.seven_day, None);
        let old = Snapshot {
            at: t,
            five_hour: Some(win(5.0, t.timestamp() + 100)),
            seven_day: None,
        };
        let m = merge(Some(&old), Some(win(50.0, past)), None, t);
        assert_eq!(m.five_hour, Some(win(5.0, t.timestamp() + 100)));
    }

    #[test]
    fn near_equal_resets_are_same_block() {
        let t = at("2026-12-01T10:00:00Z");
        let r = t.timestamp() + 3600;
        let old = Snapshot {
            at: t,
            five_hour: Some(win(30.0, r)),
            seven_day: None,
        };
        let m = merge(Some(&old), Some(win(20.0, r + 30)), None, t);
        assert_eq!(m.five_hour, Some(win(30.0, r + 30)));
        let m = merge(Some(&old), Some(win(40.0, r - 30)), None, t);
        assert_eq!(m.five_hour, Some(win(40.0, r)));
        let m = merge(Some(&old), Some(win(20.0, r + 61)), None, t);
        assert_eq!(m.five_hour, Some(win(20.0, r + 61)));
    }

    #[test]
    fn slug_replaces_odd_chars() {
        let p = snapshot_path(Path::new("/d"), "claude:~/.claude-x");
        assert_eq!(p, Path::new("/d/limits/claude___.claude-x.json"));
    }

    fn snap(at_s: &str, reset: i64) -> Snapshot {
        Snapshot {
            at: at(at_s),
            five_hour: Some(win(1.0, reset)),
            seven_day: None,
        }
    }

    #[test]
    fn stale_after_15_minutes() {
        let s = snap(
            "2026-12-01T10:00:00Z",
            at("2026-12-01T20:00:00Z").timestamp(),
        );
        assert!(is_fresh(&s, at("2026-12-01T10:14:00Z")));
        assert!(!is_fresh(&s, at("2026-12-01T10:16:00Z")));
    }

    #[test]
    fn stale_after_reset() {
        let reset = at("2026-12-01T10:05:00Z").timestamp();
        let s = snap("2026-12-01T10:00:00Z", reset);
        assert!(is_fresh(&s, at("2026-12-01T10:04:00Z")));
        assert!(!is_fresh(&s, at("2026-12-01T10:06:00Z")));
    }

    #[test]
    fn fresh_without_five_hour_window() {
        let now = at("2026-12-01T10:05:00Z");
        let s = Snapshot {
            at: at("2026-12-01T10:00:00Z"),
            five_hour: None,
            seven_day: Some(win(22.0, at("2026-12-04T10:00:00Z").timestamp())),
        };
        assert!(is_fresh(&s, now));
        assert!(!is_fresh(&s, at("2026-12-01T10:16:00Z")));
        assert_eq!(window_start(Some(&s), now), now - Duration::hours(5));
    }

    #[test]
    fn seven_day_past_reset_is_stale() {
        let s = Snapshot {
            at: at("2026-12-01T10:00:00Z"),
            five_hour: Some(win(1.0, at("2026-12-01T20:00:00Z").timestamp())),
            seven_day: Some(win(22.0, at("2026-12-01T10:05:00Z").timestamp())),
        };
        assert!(is_fresh(&s, at("2026-12-01T10:04:00Z")));
        assert!(!is_fresh(&s, at("2026-12-01T10:06:00Z")));
    }

    const UUID_A: &str = "aaaaaaaa-1111-2222-3333-444444444444";
    const UUID_B: &str = "bbbbbbbb-1111-2222-3333-444444444444";

    fn inst(id: &str, dir: PathBuf) -> Installation {
        Installation {
            agent: AgentKind::Claude,
            id: id.into(),
            config_dir: dir,
            label: id.into(),
        }
    }

    fn put_cfg(path: &Path, uuid: &str) {
        fs::write(
            path,
            format!(r#"{{"other":[1,2,3],"oauthAccount":{{"accountUuid":"{uuid}","x":1}}}}"#),
        )
        .unwrap();
    }

    #[test]
    fn installs_with_same_account_grouped() {
        let h = tempfile::tempdir().unwrap();
        let home = h.path();
        let d1 = home.join(".claude");
        let d2 = home.join(".claude-personal");
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();
        put_cfg(&home.join(".claude.json"), UUID_A);
        put_cfg(&d2.join(".claude.json"), UUID_A);
        let g = group_by_account(&[inst("a", d1), inst("b", d2)], home);
        assert_eq!(g, vec![vec!["a".to_string(), "b".to_string()]]);
    }

    #[test]
    fn different_accounts_separate() {
        let h = tempfile::tempdir().unwrap();
        let home = h.path();
        let d1 = home.join(".claude");
        let d2 = home.join(".claude-personal");
        fs::create_dir_all(&d2).unwrap();
        put_cfg(&home.join(".claude.json"), UUID_A);
        put_cfg(&d2.join(".claude.json"), UUID_B);
        let g = group_by_account(&[inst("a", d1), inst("b", d2)], home);
        assert_eq!(g, vec![vec!["a".to_string()], vec!["b".to_string()]]);
    }

    #[test]
    fn unreadable_global_config_is_own_group() {
        let h = tempfile::tempdir().unwrap();
        let home = h.path();
        let d1 = home.join(".claude");
        let d2 = home.join(".claude-personal");
        fs::create_dir_all(&d2).unwrap();
        fs::write(home.join(".claude.json"), "not json").unwrap();
        let g = group_by_account(&[inst("a", d1.clone()), inst("b", d2)], home);
        assert_eq!(g, vec![vec!["a".to_string()], vec!["b".to_string()]]);
        assert!(account_key(&inst("a", d1), home).is_none());
    }

    #[test]
    fn account_key_never_written_anywhere() {
        let h = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let home = h.path();
        let d1 = home.join(".claude");
        fs::create_dir_all(&d1).unwrap();
        put_cfg(&home.join(".claude.json"), UUID_A);
        let i = inst("a", d1);
        let g = group_by_account(std::slice::from_ref(&i), home);
        assert!(!format!("{g:?}").contains(UUID_A));
        let s = snap("2026-12-01T10:00:00Z", 100);
        write_snapshot(&snapshot_path(data.path(), &i.id), &s, s.at).unwrap();
        fn walk(p: &Path, out: &mut Vec<PathBuf>) {
            for e in fs::read_dir(p).unwrap().flatten() {
                let q = e.path();
                if q.is_dir() {
                    walk(&q, out)
                } else {
                    out.push(q)
                }
            }
        }
        let mut files = vec![];
        walk(data.path(), &mut files);
        for f in files {
            assert!(!fs::read_to_string(f).unwrap().contains(UUID_A));
        }
    }
}
