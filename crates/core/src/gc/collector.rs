//! Runs the pipeline over a set of heaps.

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime};

use crate::cleanup::Trasher;
use crate::engine::CleanedSummary;
use crate::gc::graveyard::Graveyard;
use crate::gc::mark::{mark, mark_untenured, Verdict};
use crate::gc::plan::{plan, MAX_OBJECTS_PER_TICK, MAX_YOUNG_TICK};
use crate::gc::{Generation, Heap, Object, ReclaimEnv, Snapshot};
use crate::model::{GarbageItem, GarbageKind};
use crate::procs::ProcessTable;
use crate::store::Store;

type Marked = (usize, Object, Verdict, Option<SystemTime>);

pub struct Collector<'a> {
    pub heaps: Vec<Box<dyn Heap + 'a>>,
    pub store: &'a Store,
}

impl<'a> Collector<'a> {
    fn selected(&self, gen: Option<Generation>) -> impl Iterator<Item = (usize, &dyn Heap)> {
        self.heaps
            .iter()
            .enumerate()
            .filter(move |(_, h)| gen.is_none_or(|g| h.generation() == g))
            .map(|(i, h)| (i, h.as_ref()))
    }

    /// Every object with its verdict. Keeps tenure bookkeeping current:
    /// an object that stops looking dead starts its wait again.
    fn marked(&self, snap: &Snapshot, gen: Option<Generation>) -> Vec<Marked> {
        let mut out = Vec::new();
        let mut tenured: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
        for (i, heap) in self.selected(gen) {
            let policy = heap.policy();
            for obj in heap.enumerate(snap) {
                let mut dead_since = None;
                if !policy.tenure.is_zero() && mark_untenured(&obj, &policy, snap).is_none() {
                    let key = format!("{}{}", policy.tenure_prefix, obj.id);
                    dead_since = Some(SystemTime::from(self.store.first_seen(&key)));
                    tenured.entry(policy.tenure_prefix).or_default().push(key);
                }
                if !policy.tenure.is_zero() {
                    tenured.entry(policy.tenure_prefix).or_default();
                }
                let v = mark(&obj, &policy, snap, dead_since);
                out.push((i, obj, v, dead_since));
            }
        }
        for (prefix, keys) in tenured {
            let _ = self.store.retain_first_seen(prefix, &keys);
        }
        out
    }

    /// What the user sees: every dead object.
    pub fn garbage(&self, snap: &Snapshot) -> Vec<GarbageItem> {
        self.marked(snap, None)
            .into_iter()
            .filter(|(_, _, v, _)| *v == Verdict::Dead)
            .map(|(i, o, _, _)| o.item(self.heaps[i].policy().auto))
            .collect()
    }

    /// The next moment an object of an automatic heap stops being kept
    /// alive by time alone (`min_idle` or `tenure`).
    pub fn next_due(&self, snap: &Snapshot) -> Option<(SystemTime, Generation)> {
        self.next_due_in(snap, None)
    }

    /// [`Collector::next_due`] over one generation's heaps only.
    pub fn next_due_in(
        &self,
        snap: &Snapshot,
        gen: Option<Generation>,
    ) -> Option<(SystemTime, Generation)> {
        self.marked(snap, gen)
            .into_iter()
            .filter(|(i, _, _, _)| self.heaps[*i].policy().auto)
            .filter_map(|(i, o, v, dead_since)| {
                let p = self.heaps[i].policy();
                let at = match v {
                    Verdict::Live("recently used") => o.last_touch.map(|t| t + p.min_idle),
                    Verdict::Live("not dead long enough") => dead_since.map(|d| d + p.tenure),
                    _ => None,
                };
                at.map(|t| (t, self.heaps[i].generation()))
            })
            .min_by_key(|(t, _)| *t)
    }

    /// Act on dead objects that may go without the user. `gen: None` runs
    /// every heap. Each object passes the barrier first: its facts are
    /// re-read and judged against a fresh look at the processes.
    pub fn collect(
        &self,
        gen: Option<Generation>,
        mut snap: Snapshot,
        trasher: &dyn Trasher,
        procs: &dyn ProcessTable,
        graveyard: &Graveyard,
    ) -> CleanedSummary {
        let mut summary = CleanedSummary::default();
        let mut dead_since: BTreeMap<String, SystemTime> = BTreeMap::new();
        let cands: Vec<(usize, Object)> = self
            .marked(&snap, gen)
            .into_iter()
            .filter(|(i, _, v, _)| *v == Verdict::Dead && self.heaps[*i].policy().auto)
            .map(|(i, o, _, d)| {
                if let Some(d) = d {
                    dead_since.insert(o.id.clone(), d);
                }
                (i, o)
            })
            .collect();
        let started = Instant::now();
        let mut refreshed: Option<Instant> = None;
        summary.more = cands.len() > MAX_OBJECTS_PER_TICK;
        for (i, obj) in plan(cands, MAX_OBJECTS_PER_TICK) {
            if gen == Some(Generation::Young) && started.elapsed() >= MAX_YOUNG_TICK {
                summary.more = true;
                break;
            }
            if refreshed.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                snap.refresh_procs(procs);
                snap.taken_at = SystemTime::now();
                refreshed = Some(Instant::now());
            }
            let heap = self.heaps[i].as_ref();
            let Some(now) = heap.refresh(&obj, &snap) else {
                continue;
            };
            if mark(
                &now,
                &heap.policy(),
                &snap,
                dead_since.get(&obj.id).copied(),
            ) != Verdict::Dead
            {
                continue;
            }
            let env = ReclaimEnv {
                store: self.store,
                trasher,
                procs,
                snap: &snap,
                graveyard,
            };
            match heap.reclaim(&now, &env) {
                Ok(freed) => {
                    if freed.held {
                        summary.held += freed.bytes;
                        // A switched-off source is counted as a source.
                        if now.kind != GarbageKind::ContextSource {
                            summary.quarantined += 1;
                        }
                    } else {
                        summary.bytes += freed.bytes;
                    }
                    match now.kind {
                        GarbageKind::OrphanProcess => summary.processes += 1,
                        GarbageKind::Worktree | GarbageKind::WorktreePrune => {
                            summary.worktrees += 1
                        }
                        GarbageKind::ContextSource => {
                            summary.sources += 1;
                            summary.tokens += freed.tokens;
                        }
                        _ => {}
                    }
                }
                Err(e) => summary.errors.push(format!("{}: {e:#}", now.label)),
            }
        }
        summary
    }
}
