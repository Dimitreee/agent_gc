//! Exact per-entry sizes from the `usage` of consecutive replies.

use super::{Call, Entry, Kind, Turn};

/// Give each conversation entry its turn and, where the usage deltas allow,
/// its exact size. Returns one [`Turn`] per call.
///
/// - A reply's own entries (assistant text, tool calls) share its output.
/// - Entries between reply `n` and reply `n+1` share
///   `ctx[n+1] - ctx[n] - output[n]`: exact when there is one of them.
/// - Entries before the first reply keep estimates (part of the first total),
///   entries after the last reply have no turn yet.
pub fn assign(conversation: &mut [Entry], calls: &[Call]) -> Vec<Turn> {
    let n = conversation.len();
    // End (exclusive) of each reply's own entries.
    let ends: Vec<usize> = calls
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let limit = calls.get(i + 1).map_or(n, |d| d.after.min(n));
            let mut end = c.after.min(n);
            while end < limit && matches!(conversation[end].kind, Kind::Assistant | Kind::ToolCall)
            {
                end += 1;
            }
            end
        })
        .collect();
    let mut turns = Vec::with_capacity(calls.len());
    for (i, c) in calls.iter().enumerate() {
        let index = i as u32 + 1;
        let (start, added) = if i == 0 {
            (0, None)
        } else {
            let prev = &calls[i - 1];
            let added = c.ctx as i64 - prev.ctx as i64 - prev.output as i64;
            (ends[i - 1], Some(added))
        };
        let inbound = start..c.after.min(n).max(start);
        for e in &mut conversation[inbound.clone()] {
            e.turn = Some(index);
        }
        if let Some(a) = added.filter(|a| *a >= 0) {
            share(&mut conversation[inbound.clone()], a as u32);
        }
        let own = c.after.min(n)..ends[i];
        for e in &mut conversation[own.clone()] {
            e.turn = Some(index);
        }
        share(&mut conversation[own.clone()], c.output);
        turns.push(Turn {
            index,
            at: c.at,
            ctx_exact: c.ctx,
            added,
            entries: inbound.chain(own).collect(),
        });
    }
    turns
}

/// Split `total` over `es` in proportion to their estimates; exact when
/// there is a single entry.
fn share(es: &mut [Entry], total: u32) {
    match es.len() {
        0 => {}
        1 => {
            es[0].size = total;
            es[0].size_exact = true;
        }
        len => {
            let weight: u64 = es.iter().map(|e| e.size.max(1) as u64).sum();
            let mut left = total;
            for (k, e) in es.iter_mut().enumerate() {
                let part = if k + 1 == len {
                    left
                } else {
                    ((total as u64 * e.size.max(1) as u64) / weight) as u32
                };
                e.size = part.min(left);
                e.size_exact = false;
                left -= e.size;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::Kind;
    use chrono::{TimeZone, Utc};

    fn e(kind: Kind, size: u32) -> Entry {
        Entry {
            id: 0,
            kind,
            label: String::new(),
            turn: None,
            at: None,
            raw: String::new(),
            size,
            size_exact: false,
            origin: None,
        }
    }

    fn call(after: usize, ctx: u32, output: u32) -> Call {
        Call {
            after,
            at: Utc.timestamp_opt(1_800_000_000 + after as i64, 0).unwrap(),
            ctx,
            output,
        }
    }

    #[test]
    fn single_result_gets_exact_size() {
        // reply 1: one tool call; then its result; reply 2.
        let mut c = vec![
            e(Kind::User, 10),
            e(Kind::ToolCall, 5),
            e(Kind::ToolResult, 40),
            e(Kind::Assistant, 3),
        ];
        let turns = assign(&mut c, &[call(1, 1000, 50), call(3, 1650, 7)]);
        assert_eq!((c[2].size, c[2].size_exact), (600, true));
        assert_eq!(c[2].turn, Some(2));
        assert_eq!(c[0].turn, Some(1));
        assert!(!c[0].size_exact);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].added, Some(600));
        assert_eq!(turns[0].added, None);
        assert_eq!(turns[1].entries, vec![2, 3]);
        assert_eq!(turns[1].ctx_exact, 1650);
    }

    #[test]
    fn several_entries_share_by_estimate() {
        let mut c = vec![
            e(Kind::ToolCall, 5),
            e(Kind::ToolResult, 100),
            e(Kind::Injected, 300),
            e(Kind::Assistant, 3),
        ];
        assign(&mut c, &[call(0, 1000, 200), call(3, 2000, 7)]);
        assert_eq!((c[1].size, c[1].size_exact), (200, false));
        assert_eq!((c[2].size, c[2].size_exact), (600, false));
    }

    #[test]
    fn shrink_gives_estimates_not_negative_sizes() {
        let mut c = vec![
            e(Kind::Assistant, 5),
            e(Kind::User, 40),
            e(Kind::Assistant, 3),
        ];
        let turns = assign(&mut c, &[call(0, 5000, 20), call(2, 2000, 7)]);
        assert_eq!((c[1].size, c[1].size_exact), (40, false));
        assert_eq!(turns[1].added, Some(-3000 - 20));
    }

    #[test]
    fn assistant_entries_take_the_reply_output() {
        let mut c = vec![
            e(Kind::User, 10),
            e(Kind::Assistant, 30),
            e(Kind::ToolCall, 60),
        ];
        assign(&mut c, &[call(1, 1000, 90)]);
        assert_eq!(c[1].size + c[2].size, 90);
        assert_eq!(c[1].turn, Some(1));
        assert!(!c[1].size_exact);
        let mut one = vec![e(Kind::User, 10), e(Kind::Assistant, 30)];
        assign(&mut one, &[call(1, 1000, 90)]);
        assert_eq!((one[1].size, one[1].size_exact), (90, true));
    }

    #[test]
    fn entries_after_the_last_call_have_no_turn() {
        let mut c = vec![e(Kind::Assistant, 5), e(Kind::User, 40)];
        assign(&mut c, &[call(0, 1000, 5)]);
        assert_eq!(c[1].turn, None);
        assert_eq!(c[1].size, 40);
    }
}
