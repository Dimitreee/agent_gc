//! Which dead objects one tick acts on, and in what order.

use crate::gc::Object;
use crate::model::GarbageKind;
use std::time::Duration;

pub const MAX_OBJECTS_PER_TICK: usize = 200;
/// A young tick stops after this long; the rest waits for the next tick.
pub const MAX_YOUNG_TICK: Duration = Duration::from_secs(5);

/// Most benefit first: processes (they hold memory and ports), then the
/// biggest objects. At most `max` objects.
pub fn plan<T>(mut cands: Vec<(T, Object)>, max: usize) -> Vec<(T, Object)> {
    cands.sort_by_key(|(_, o)| {
        (
            o.kind != GarbageKind::OrphanProcess,
            std::cmp::Reverse(o.bytes),
        )
    });
    cands.truncate(max);
    cands
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::Intrinsic;

    fn o(kind: GarbageKind, bytes: u64) -> Object {
        Object {
            kind,
            id: format!("{kind:?}{bytes}"),
            label: String::new(),
            bytes,
            last_touch: None,
            anchors: vec![],
            intrinsic: Intrinsic::Garbage,
        }
    }

    #[test]
    fn processes_first_then_biggest_within_budget() {
        let p = plan(
            vec![
                (0, o(GarbageKind::TmpDir, 10)),
                (1, o(GarbageKind::Transcript, 500)),
                (2, o(GarbageKind::OrphanProcess, 1)),
                (3, o(GarbageKind::TmpDir, 100)),
            ],
            3,
        );
        let order: Vec<_> = p.iter().map(|(i, _)| *i).collect();
        assert_eq!(order, [2, 1, 3]);
    }
}
