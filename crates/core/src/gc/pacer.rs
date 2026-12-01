//! When to collect: young garbage often, old garbage daily, and old garbage
//! sooner when the disk runs low.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::gc::Generation;

pub const YOUNG_EVERY: Duration = Duration::from_secs(15 * 60);
pub const OLD_EVERY: Duration = Duration::from_secs(24 * 3600);
/// With the disk low, an old collection at most this often.
pub const DISK_LOW_OLD_EVERY: Duration = Duration::from_secs(3600);

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PacerState {
    pub last_young: Option<DateTime<Utc>>,
    pub last_old: Option<DateTime<Utc>>,
}

fn older_than(last: Option<DateTime<Utc>>, now: DateTime<Utc>, every: Duration) -> bool {
    last.is_none_or(|t| (now - t).to_std().is_ok_and(|d| d >= every))
}

/// The generation to collect now, if any. Old wins: an old collection
/// is followed by a young one on the next tick.
pub fn due(state: &PacerState, now: DateTime<Utc>, disk_low: bool) -> Option<Generation> {
    let old_every = if disk_low {
        DISK_LOW_OLD_EVERY
    } else {
        OLD_EVERY
    };
    if older_than(state.last_old, now, old_every) {
        Some(Generation::Old)
    } else if older_than(state.last_young, now, YOUNG_EVERY) {
        Some(Generation::Young)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_table() {
        let now = Utc::now();
        let ago = |m: i64| Some(now - chrono::Duration::minutes(m));
        let st = |young: Option<DateTime<Utc>>, old: Option<DateTime<Utc>>| PacerState {
            last_young: young,
            last_old: old,
        };
        let cases = [
            (st(None, None), false, Some(Generation::Old)),
            (st(ago(10), ago(60)), false, None),
            (st(ago(16), ago(60)), false, Some(Generation::Young)),
            (st(ago(1), ago(25 * 60)), false, Some(Generation::Old)),
            (st(ago(1), ago(120)), true, Some(Generation::Old)),
            (st(ago(1), ago(30)), true, None),
            (st(ago(20), ago(30)), true, Some(Generation::Young)),
        ];
        for (i, (state, low, want)) in cases.into_iter().enumerate() {
            assert_eq!(due(&state, now, low), want, "case {i}");
        }
    }
}
