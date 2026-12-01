//! The one place that decides whether an object is garbage.

use std::time::SystemTime;

use crate::gc::{canonical_lenient, Anchor, Intrinsic, Object, Policy, Snapshot};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Live(&'static str),
    Dead,
}

/// An object is dead only when no rule keeps it alive. `dead_since` is when
/// it first looked dead apart from tenure (only for heaps with a tenure).
pub fn mark(
    obj: &Object,
    policy: &Policy,
    snap: &Snapshot,
    dead_since: Option<SystemTime>,
) -> Verdict {
    if let Some(v) = mark_untenured(obj, policy, snap) {
        return v;
    }
    let quiescent = match (obj.last_touch, dead_since) {
        (Some(t), Some(d)) => Some(t.max(d)),
        (t, None) => t,
        (None, d) => d,
    };
    if policy.agent_epoch {
        let Some(q) = quiescent else {
            return Verdict::Live("never used, may belong to a running agent");
        };
        if snap.agent_starts.iter().any(|start| *start <= q) {
            return Verdict::Live("a running agent may use it");
        }
    }
    if !policy.tenure.is_zero() {
        let waited = dead_since.and_then(|d| snap.taken_at.duration_since(d).ok());
        if waited.is_none_or(|w| w < policy.tenure) {
            return Verdict::Live("not dead long enough");
        }
    }
    Verdict::Dead
}

/// Rules that do not depend on tenure: intrinsic, anchors, idle time.
/// `None` means the object looks dead so far.
pub fn mark_untenured(obj: &Object, policy: &Policy, snap: &Snapshot) -> Option<Verdict> {
    match obj.intrinsic {
        Intrinsic::Garbage => {}
        Intrinsic::Live(_) => return Some(Verdict::Live("holds work")),
        Intrinsic::Unknown(_) => return Some(Verdict::Live("unknown")),
    }
    for anchor in &obj.anchors {
        match anchor {
            Anchor::Path(p) => {
                let p = canonical_lenient(p);
                if snap.live_cwds.iter().any(|c| c.starts_with(&p)) {
                    return Some(Verdict::Live("in use"));
                }
            }
            Anchor::Key(k) => {
                if snap.referenced.as_ref().is_none_or(|r| r.contains(k)) {
                    return Some(Verdict::Live("referenced"));
                }
            }
            Anchor::Process { pid, start_time } => {
                if !snap
                    .procs
                    .iter()
                    .any(|p| p.pid == *pid && p.start_time == *start_time)
                {
                    return Some(Verdict::Live("gone"));
                }
            }
        }
    }
    if !policy.min_idle.is_zero() {
        let idle = obj
            .last_touch
            .and_then(|t| snap.taken_at.duration_since(t).ok());
        if idle.is_none_or(|i| i < policy.min_idle) {
            return Some(Verdict::Live("recently used"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::GarbageKind;
    use crate::procs::Proc;
    use std::time::Duration;

    const DAY: Duration = Duration::from_secs(86400);

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
    }

    fn obj(last_touch_days_ago: Option<u64>) -> Object {
        Object {
            kind: GarbageKind::TmpDir,
            id: "/x".into(),
            label: "x".into(),
            bytes: 1,
            last_touch: last_touch_days_ago.map(|d| now() - DAY * d as u32),
            anchors: vec![],
            intrinsic: Intrinsic::Garbage,
        }
    }

    fn policy() -> Policy {
        Policy::new(DAY * 3)
    }

    fn proc(pid: u32, start: u64, cmd: &str, cwd: Option<&str>) -> Proc {
        Proc {
            pid,
            ppid: 1,
            name: cmd.into(),
            cmdline: cmd.into(),
            start_time: start,
            cwd: cwd.map(Into::into),
            rss: 0,
            stopped: false,
        }
    }

    #[test]
    fn garbage_when_every_rule_passes() {
        let snap = Snapshot::empty(now());
        assert_eq!(mark(&obj(Some(5)), &policy(), &snap, None), Verdict::Dead);
    }

    #[test]
    fn live_unknown_is_never_dead() {
        let snap = Snapshot::empty(now());
        let mut o = obj(Some(50));
        o.intrinsic = Intrinsic::Unknown("git failed".into());
        assert_ne!(mark(&o, &policy(), &snap, None), Verdict::Dead);
        o.intrinsic = Intrinsic::Live("dirty".into());
        assert_ne!(mark(&o, &policy(), &snap, None), Verdict::Dead);
    }

    #[test]
    fn live_cwd_inside_path_anchor() {
        let d = tempfile::tempdir().unwrap();
        let inner = d.path().join("a/b");
        std::fs::create_dir_all(&inner).unwrap();
        let mut snap = Snapshot::empty(now());
        snap.set_procs(vec![proc(10, 1, "zsh", Some(inner.to_str().unwrap()))]);
        let mut o = obj(Some(5));
        o.anchors = vec![Anchor::Path(d.path().join("a"))];
        assert_eq!(mark(&o, &policy(), &snap, None), Verdict::Live("in use"));
        o.anchors = vec![Anchor::Path(d.path().join("other"))];
        assert_eq!(mark(&o, &policy(), &snap, None), Verdict::Dead);
    }

    #[test]
    fn missing_referenced_keeps_every_key() {
        let mut snap = Snapshot::empty(now());
        let mut o = obj(Some(5));
        o.anchors = vec![Anchor::Key("/cache/v1".into())];
        assert_eq!(mark(&o, &policy(), &snap, None), Verdict::Dead);
        snap.referenced.as_mut().unwrap().insert("/cache/v1".into());
        assert_eq!(
            mark(&o, &policy(), &snap, None),
            Verdict::Live("referenced")
        );
        snap.referenced = None;
        o.anchors = vec![Anchor::Key("/cache/v2".into())];
        assert_eq!(
            mark(&o, &policy(), &snap, None),
            Verdict::Live("referenced")
        );
    }

    #[test]
    fn gone_process_is_not_collected() {
        let mut snap = Snapshot::empty(now());
        snap.set_procs(vec![proc(7, 100, "node", None)]);
        let mut o = obj(None);
        o.anchors = vec![Anchor::Process {
            pid: 7,
            start_time: 100,
        }];
        let p = Policy::new(Duration::ZERO);
        assert_eq!(mark(&o, &p, &snap, None), Verdict::Dead);
        o.anchors = vec![Anchor::Process {
            pid: 7,
            start_time: 101,
        }];
        assert_eq!(mark(&o, &p, &snap, None), Verdict::Live("gone"));
    }

    #[test]
    fn younger_than_min_idle() {
        let snap = Snapshot::empty(now());
        assert_eq!(
            mark(&obj(Some(1)), &policy(), &snap, None),
            Verdict::Live("recently used")
        );
    }

    #[test]
    fn no_last_touch_with_min_idle_is_live() {
        let snap = Snapshot::empty(now());
        assert_eq!(
            mark(&obj(None), &policy(), &snap, None),
            Verdict::Live("recently used")
        );
    }

    #[test]
    fn touched_after_agent_start_is_live() {
        let mut snap = Snapshot::empty(now());
        let mut p = policy();
        p.agent_epoch = true;
        let o = obj(Some(5));
        // Agent started exactly when the object was last touched: may own it.
        snap.agent_starts = vec![o.last_touch.unwrap()];
        assert_eq!(
            mark(&o, &p, &snap, None),
            Verdict::Live("a running agent may use it")
        );
        snap.agent_starts = vec![o.last_touch.unwrap() + Duration::from_secs(1)];
        assert_eq!(mark(&o, &p, &snap, None), Verdict::Dead);
        // The moment it went dead counts too.
        let dead_since = now() - DAY;
        assert_eq!(
            mark(&o, &p, &snap, Some(dead_since)),
            Verdict::Live("a running agent may use it")
        );
    }

    #[test]
    fn tenure_not_reached() {
        let snap = Snapshot::empty(now());
        let mut p = policy();
        p.tenure = DAY * 7;
        let o = obj(Some(30));
        assert_eq!(
            mark(&o, &p, &snap, None),
            Verdict::Live("not dead long enough")
        );
        assert_eq!(
            mark(&o, &p, &snap, Some(now() - DAY * 6)),
            Verdict::Live("not dead long enough")
        );
        assert_eq!(mark(&o, &p, &snap, Some(now() - DAY * 7)), Verdict::Dead);
    }
}
