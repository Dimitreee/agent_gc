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

/// None when `rate_limits` is absent or null (or not available).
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
            resets_at: w.get("resets_at")?.as_i64()?,
        })
    };
    let (five, seven) = (win("five_hour"), win("seven_day"));
    if five.is_none() && seven.is_none() {
        return None;
    }
    Some((five, seven))
}

pub fn snapshot_path(data_dir: &Path, install_id: &str) -> PathBuf {
    let slug: String = install_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    data_dir.join("limits").join(format!("{slug}.json"))
}

/// Ok(false) = debounced (same windows written less than 10 s ago).
pub fn write_snapshot(path: &Path, s: &Snapshot, now: DateTime<Utc>) -> Result<bool> {
    if let Some(old) = read_snapshot(path) {
        if old.five_hour == s.five_hour
            && old.seven_day == s.seven_day
            && now - old.at < Duration::seconds(10)
        {
            return Ok(false);
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::config_edit::write_atomic(path, &serde_json::to_vec(s)?)?;
    Ok(true)
}

pub fn read_snapshot(path: &Path) -> Option<Snapshot> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Fresh: written within 15 minutes and the five-hour window has not reset.
pub fn is_fresh(s: &Snapshot, now: DateTime<Utc>) -> bool {
    let Some(w) = &s.five_hour else {
        return false;
    };
    now - s.at <= Duration::minutes(15) && now.timestamp() < w.resets_at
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

    #[test]
    fn parses_rate_limits() {
        let v = json!({"rate_limits":{"five_hour":{"used_percentage":42.5,"resets_at":1796160000},"seven_day":{"used_percentage":18,"resets_at":1796500000}}});
        let (f, s) = parse_status_input(&v).unwrap();
        assert_eq!(f, Some(win(42.5, 1796160000)));
        assert_eq!(s, Some(win(18.0, 1796500000)));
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
        let s = Snapshot {
            at: t0,
            five_hour: Some(win(10.0, 100)),
            seven_day: Some(win(5.0, 200)),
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
            five_hour: Some(win(11.0, 100)),
            seven_day: s.seven_day.clone(),
        };
        assert!(write_snapshot(&p, &s3, t1).unwrap());
        assert_eq!(read_snapshot(&p), Some(s3.clone()));
        let t2 = t1 + Duration::seconds(10);
        let s4 = Snapshot { at: t2, ..s3 };
        assert!(write_snapshot(&p, &s4, t2).unwrap());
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
