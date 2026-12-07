//! What happens after the agent is gone: find what it left, act on it,
//! and say what was looked at. Shared by `run` and a watch.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::{boundary, exec, files, Item, Kind, Outcome};

/// What `after` needs to find and act on what an agent left behind.
pub struct Leftovers<'a> {
    pub table: &'a dyn boundary::RunTable,
    pub graveyard: &'a crate::gc::graveyard::Graveyard,
    pub home: &'a Path,
    pub base: &'a Path,
    pub before: &'a files::Before,
    pub processes_before: &'a HashSet<(u32, u64)>,
    pub rule: &'a boundary::Rule<'a>,
    pub act: bool,
    pub reap: bool,
    /// run: its one run directory; a watch: one per session (Task 6).
    pub temps: &'a [files::RunDir],
    pub wrapper: u32,
    /// None for run: every new worktree is a candidate.
    pub claimed: Option<&'a dyn Fn(&Path) -> bool>,
    /// Another run or live watch that may own a new worktree.
    pub busy: &'a dyn Fn(&Path) -> bool,
}

/// What `after` found and did.
pub struct After {
    pub items: Vec<Item>,
    pub unattributed: usize,
    pub unknown: Vec<String>,
    pub checked: Vec<String>,
    pub not_checked: Vec<String>,
    /// The first run directory that had to be kept, if any.
    pub kept_run_dir: Option<PathBuf>,
}

/// Processes, temp files, new worktrees and new caches, in this order.
pub fn after(l: &Leftovers) -> After {
    let (mut items, unattributed, last) =
        exec::end_processes(l.table, l.processes_before, l.rule, l.act, l.reap);
    // After the processes, so that nothing writes into it any more; kept,
    // even empty, while a process of the run is still there: it is that
    // process's `TMPDIR`.
    // A process kept on purpose may use it as well. With several temp
    // dirs (a watch: one per session, `RunDir.id` = the session's marker),
    // a process whose marker names one session keeps only that session's;
    // one that names none keeps them all.
    let markers: Vec<Option<&str>> = items
        .iter()
        .filter(|i| i.kind == Kind::Process && i.outcome != Outcome::Removed)
        .map(|i| {
            last.iter()
                .find(|s| Some(s.proc.pid) == i.pid)
                .and_then(|s| match &s.marker {
                    boundary::EnvRead::Value(v) => Some(v.as_str()),
                    _ => None,
                })
                .filter(|v| l.temps.iter().any(|d| boundary::owns(v, &d.id)))
        })
        .collect();
    let mut kept_run_dir = None;
    for dir in l.temps {
        let process_left = if l.temps.len() == 1 {
            !markers.is_empty()
        } else {
            markers
                .iter()
                .any(|m| m.is_none_or(|v| boundary::owns(v, &dir.id)))
        };
        let temp = files::temp_item(dir, l.act, process_left);
        let kept = match &temp {
            Some(item) => item.outcome == Outcome::Left,
            None => process_left,
        };
        if kept && kept_run_dir.is_none() {
            kept_run_dir = Some(dir.root.clone());
        }
        items.extend(temp);
    }
    // A process kept on purpose protects a new worktree it works in.
    let kept: Vec<u32> = items
        .iter()
        .filter(|i| i.kind == Kind::Process && i.outcome == Outcome::Kept)
        .filter_map(|i| i.pid)
        .collect();
    items.extend(files::new_worktrees(
        l.before,
        &files::WorktreeContext {
            graveyard: l.graveyard,
            ttl: crate::gc::graveyard::TTL_FILES,
            act: l.act,
            processes: &last,
            run_id: l.rule.run_id,
            wrapper: l.wrapper,
            kept: &kept,
            claimed: l.claimed,
            busy: l.busy,
        },
    ));
    items.extend(files::new_caches(l.before, l.home));

    // New processes that could not be attributed are counted, not a reason
    // for unknown: on macOS strangers start during nearly every run.
    let mut unknown = vec![];
    let (mut checked, mut not_checked) = files::checked(l.before);
    // Unreadable before the command or after it: either way the new
    // worktrees cannot be told from the old ones.
    if l.before
        .project
        .as_deref()
        .is_some_and(|project| l.before.worktrees.is_none() || !files::worktrees_readable(project))
    {
        unknown.push("the worktree list of the project could not be read".to_string());
        checked.retain(|c| c != "worktrees");
        not_checked.insert(0, "worktrees".to_string());
    }
    After {
        items,
        unattributed,
        unknown,
        checked,
        not_checked,
        kept_run_dir,
    }
}
