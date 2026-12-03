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
    // Each call's own entries: as recorded, or (for calls built without that
    // record) the run of assistant entries from where the reply started.
    let own: Vec<Vec<usize>> = calls
        .iter()
        .enumerate()
        .map(|(i, c)| {
            if !c.own.is_empty() {
                return c.own.iter().copied().filter(|k| *k < n).collect();
            }
            let limit = calls.get(i + 1).map_or(n, |d| d.after.min(n));
            (c.after.min(n)..limit)
                .take_while(|k| matches!(conversation[*k].kind, Kind::Assistant | Kind::ToolCall))
                .collect()
        })
        .collect();
    let owned: std::collections::HashSet<usize> = own.iter().flatten().copied().collect();
    let mut turns = Vec::with_capacity(calls.len());
    for (i, c) in calls.iter().enumerate() {
        let index = i as u32 + 1;
        let (start, added) = if i == 0 {
            (0, None)
        } else {
            let prev = &calls[i - 1];
            let added = c.ctx as i64 - prev.ctx as i64 - prev.output as i64;
            (prev.after.min(n), Some(added))
        };
        // What arrived before this reply: entries since the previous reply
        // started that no reply produced.
        let inbound: Vec<usize> = (start..c.after.min(n).max(start))
            .filter(|k| !owned.contains(k))
            .collect();
        for k in &inbound {
            conversation[*k].turn = Some(index);
        }
        if let Some(a) = added.filter(|a| *a >= 0) {
            share(conversation, &inbound, a as u32);
        }
        for k in &own[i] {
            conversation[*k].turn = Some(index);
        }
        share(conversation, &own[i], c.output);
        let mut entries = inbound;
        entries.extend(&own[i]);
        entries.sort_unstable();
        turns.push(Turn {
            index,
            at: c.at,
            ctx_exact: c.ctx,
            added,
            entries,
        });
    }
    turns
}

/// Split `total` over the entries at `idx` in proportion to their
/// estimates; exact when there is a single entry.
fn share(es: &mut [Entry], idx: &[usize], total: u32) {
    match idx {
        [] => {}
        [one] => {
            es[*one].size = total;
            es[*one].size_exact = true;
        }
        _ => {
            let weight: u64 = idx.iter().map(|k| es[*k].size.max(1) as u64).sum();
            let mut left = total;
            for (j, k) in idx.iter().enumerate() {
                let e = &mut es[*k];
                let part = if j + 1 == idx.len() {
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
            own: vec![],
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
    fn interleaved_reply_is_not_exact() {
        // TC1, TR1, TC2 (same reply as TC1), TR2, then reply 2.
        let mut c = vec![
            e(Kind::ToolCall, 10),
            e(Kind::ToolResult, 100),
            e(Kind::ToolCall, 10),
            e(Kind::ToolResult, 300),
            e(Kind::Assistant, 3),
        ];
        let mut c1 = call(0, 1000, 90);
        c1.own = vec![0, 2];
        let mut c2 = call(4, 2000, 5);
        c2.own = vec![4];
        let turns = assign(&mut c, &[c1, c2]);
        assert_eq!(c[0].size + c[2].size, 90);
        assert!(!c[0].size_exact && !c[2].size_exact);
        assert_eq!((c[0].turn, c[2].turn), (Some(1), Some(1)));
        assert_eq!((c[1].turn, c[3].turn), (Some(2), Some(2)));
        assert_eq!(c[1].size + c[3].size, 910);
        assert!(!c[1].size_exact);
        assert_eq!(turns[1].added, Some(910));
    }

    #[test]
    fn entries_after_the_last_call_have_no_turn() {
        let mut c = vec![e(Kind::Assistant, 5), e(Kind::User, 40)];
        assign(&mut c, &[call(0, 1000, 5)]);
        assert_eq!(c[1].turn, None);
        assert_eq!(c[1].size, 40);
    }
}
