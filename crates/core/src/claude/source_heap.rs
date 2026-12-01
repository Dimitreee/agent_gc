//! Context sources of one Claude Code installation (plugins, skills, MCP
//! servers, hooks) as a heap: a source unused for 30 days is switched off,
//! reversibly, with a graveyard entry to bring it back.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use chrono::{DateTime, Utc};

use super::measure;
use super::sources::{self, read_json, UNUSED_DAYS};
use super::toggle;
use crate::gc::graveyard::{Graveyard, SourceRef, TTL_SOURCE};
use crate::gc::mark::mark_untenured;
use crate::gc::{Freed, Generation, Heap, Intrinsic, Object, Policy, ReclaimEnv, Snapshot};
use crate::model::{GarbageKind, Installation, Scope, Source, SourceKind};
use crate::procs::SystemProcesses;
use crate::store::{JournalEntry, Store};

pub struct ContextSourceHeap {
    pub inst: Installation,
    /// Agent GC's data directory (first-seen records, settings, graveyard).
    pub store_root: PathBuf,
}

/// Agent GC may switch the source off: machine-scoped and toggleable. The
/// repository's own sources belong to the team and are never objects.
fn manageable(s: &Source) -> bool {
    s.toggleable && s.scope == Scope::Machine
}

/// Why the installation's sources must all stay, if they must.
enum Hold {
    None,
    Live(String),
    Unknown(String),
}

impl ContextSourceHeap {
    fn store(&self) -> Option<Store> {
        Store::open(self.store_root.clone()).ok()
    }

    fn graveyard(&self) -> Graveyard {
        Graveyard::new(self.store_root.join("graveyard"))
    }

    fn object_id(&self, source_id: &str) -> String {
        format!("source:{}#{source_id}", self.inst.id)
    }

    fn enabled_key(&self, source_id: &str) -> String {
        format!("enabled:{}#{source_id}", self.inst.id)
    }

    /// Facts that keep every source of the installation alive.
    fn hold(&self, snap: &Snapshot) -> Hold {
        if !snap.agent_starts.is_empty() {
            return Hold::Live("an agent is running".into());
        }
        let settings = self.inst.config_dir.join("settings.json");
        let mut cleanup_days = None;
        match fs::read(&settings) {
            Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                Ok(v) => cleanup_days = v["cleanupPeriodDays"].as_u64(),
                Err(_) => return Hold::Unknown("settings.json cannot be read".into()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Hold::Unknown("settings.json cannot be read".into()),
        }
        let projects = self.inst.config_dir.join("projects");
        if projects.exists() && fs::read_dir(&projects).is_err() {
            return Hold::Unknown("transcripts cannot be read".into());
        }
        // Claude Code deletes older transcripts: 30 days of non-use cannot
        // be proven from fewer days of them.
        if let Some(days) = cleanup_days.filter(|d| *d < UNUSED_DAYS as u64) {
            return Hold::Unknown(format!(
                "Claude Code keeps transcripts only {days} days (cleanupPeriodDays)"
            ));
        }
        Hold::None
    }

    /// `installedAt` of each plugin in `installed_plugins.json`, by plugin key.
    fn installed_at(&self) -> HashMap<String, DateTime<Utc>> {
        let v = read_json(&self.inst.config_dir.join("plugins/installed_plugins.json"));
        v["plugins"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, entries)| {
                let at = entries[0]["installedAt"].as_str()?;
                Some((key.clone(), at.parse::<DateTime<Utc>>().ok()?))
            })
            .collect()
    }

    /// Records that Agent GC has seen the source (on or off), for good;
    /// true the very first time. Only then may a plugin's install time stand
    /// in for "first seen enabled": one switched on later starts now.
    fn note_known(&self, store: &Store, s: &Source) -> bool {
        let known = format!("known:{}#{}", self.inst.id, s.id);
        let never_seen = store.first_seen_at(&known).is_none();
        if never_seen {
            let _ = store.set_first_seen(&known, Utc::now());
        }
        never_seen
    }

    /// When Agent GC first saw the source enabled. A plugin Agent GC has
    /// never seen is seeded with its install time; anything else (and a
    /// source switched back on) starts now.
    fn first_seen_enabled(
        &self,
        store: &Store,
        s: &Source,
        installed: &HashMap<String, DateTime<Utc>>,
        never_seen: bool,
    ) -> DateTime<Utc> {
        let key = self.enabled_key(&s.id);
        if let Some(t) = store.first_seen_at(&key) {
            return t;
        }
        let at =
            s.id.strip_prefix("plugin:")
                .and_then(|k| installed.get(k))
                .filter(|_| never_seen)
                .copied()
                .unwrap_or_else(Utc::now);
        let _ = store.set_first_seen(&key, at);
        at
    }

    fn object(&self, s: &Source, first_seen: DateTime<Utc>, intrinsic: Intrinsic) -> Object {
        let last_touch = s.last_used.map_or(first_seen, |u| u.max(first_seen));
        Object {
            kind: GarbageKind::ContextSource,
            id: self.object_id(&s.id),
            label: format!("{} · {}k tokens", s.name, s.tokens / 1000),
            bytes: 0,
            last_touch: Some(SystemTime::from(last_touch)),
            anchors: vec![],
            intrinsic,
        }
    }

    /// `held`: originals of graveyard entries, spared ones included.
    fn intrinsic(&self, hold: &Hold, held: &HashSet<String>, s: &Source) -> Intrinsic {
        match hold {
            Hold::Live(why) => Intrinsic::Live(why.clone()),
            Hold::Unknown(why) => Intrinsic::Unknown(why.clone()),
            Hold::None if held.contains(&self.object_id(&s.id)) => Intrinsic::Live("spared".into()),
            Hold::None => Intrinsic::Garbage,
        }
    }

    /// A source Agent GC switched off that is on again (switched on outside
    /// `agent-gc restore`) is spared like a restored one, so it is not taken
    /// again once its entry expires. Entries younger than a minute are left
    /// alone: reclaim records the entry just before switching off.
    fn spare_switched_on_by_hand(&self, all: &[Source]) {
        let g = self.graveyard();
        let entries: Vec<_> = g
            .list()
            .into_iter()
            .filter(|e| e.at < Utc::now() - chrono::Duration::minutes(1))
            .filter_map(|e| {
                let r = e.source.clone()?;
                (r.install == self.inst.id).then_some((e.id, r.id))
            })
            .collect();
        if entries.is_empty() {
            return;
        }
        let on: HashSet<&str> = all
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.id.as_str())
            .collect();
        for (entry, id) in entries {
            if on.contains(id.as_str()) {
                let _ = g.restore(&entry, &SystemProcesses);
            }
        }
    }

    /// Objects for the enabled, switchable sources, with or without the
    /// start-cost budget applied.
    fn objects(&self, snap: &Snapshot, budget: bool) -> Vec<(Source, Object)> {
        let Some(store) = self.store() else {
            return vec![];
        };
        let mut hold = self.hold(snap);
        let installed = self.installed_at();
        let (all, usage_complete) = sources::sources_checked(&self.inst, &store);
        if matches!(hold, Hold::None) && !usage_complete {
            hold = Hold::Unknown("transcripts cannot be read".into());
        }
        // Without the records every plugin would look first seen at install.
        if matches!(hold, Hold::None) && !store.first_seen_readable() {
            hold = Hold::Unknown("Agent GC's first_seen.json cannot be read".into());
        }
        // Only on a reliable read: with settings unreadable, sources Agent
        // GC switched off may look enabled.
        if !matches!(hold, Hold::Unknown(_)) {
            self.spare_switched_on_by_hand(&all);
        }
        let mut held = self.graveyard().held();
        held.extend(snap.held.iter().cloned());
        let mut out = Vec::new();
        for s in all {
            if !manageable(&s) {
                continue;
            }
            let never_seen = self.note_known(&store, &s);
            // Hooks are positional (`hook:<event>:<i>`): switching one off
            // shifts the others, so they cannot be restored reliably.
            if !s.enabled || s.kind == SourceKind::Hook || s.tokens == 0 {
                continue;
            }
            let first = self.first_seen_enabled(&store, &s, &installed, never_seen);
            let intrinsic = self.intrinsic(&hold, &held, &s);
            let obj = self.object(&s, first, intrinsic);
            out.push((s, obj));
        }
        if !matches!(hold, Hold::Unknown(_)) {
            let keep: Vec<String> = out.iter().map(|(s, _)| self.enabled_key(&s.id)).collect();
            let _ = store.retain_first_seen(&format!("enabled:{}#", self.inst.id), &keep);
        }
        if budget {
            self.apply_budget(&store, snap, &mut out);
        }
        out
    }

    /// With a start-cost budget, only the heaviest dead sources go, until
    /// the start cost fits; the rest stay.
    fn apply_budget(&self, store: &Store, snap: &Snapshot, out: &mut [(Source, Object)]) {
        let Some(&budget) = store.settings().max_start_tokens.get(&self.inst.id) else {
            return;
        };
        let headline = measure::headline(&measure::measure_dir(&self.inst.config_dir), Utc::now());
        // Sources switched off within the headline's window may still be in
        // it: count them as already removed (errs toward taking less).
        let window = Utc::now() - chrono::Duration::days(7);
        let mut removed: u64 = self
            .graveyard()
            .list()
            .into_iter()
            .filter(|e| e.at > window)
            .filter_map(|e| e.source)
            .filter(|r| r.install == self.inst.id)
            .map(|r| r.tokens as u64)
            .sum();
        let policy = self.policy();
        let mut dead: Vec<&mut (Source, Object)> = out
            .iter_mut()
            .filter(|(_, o)| mark_untenured(o, &policy, snap).is_none())
            .collect();
        let Some(headline) = headline else {
            // Nothing to measure the budget against: take nothing.
            for (_, o) in dead {
                o.intrinsic = Intrinsic::Live("within budget (no measured start cost)".into());
            }
            return;
        };
        dead.sort_by(|a, b| b.0.tokens.cmp(&a.0.tokens).then(a.1.id.cmp(&b.1.id)));
        for (s, o) in dead {
            if (headline as u64).saturating_sub(removed) <= budget as u64 {
                o.intrinsic = Intrinsic::Live("within budget".into());
            } else {
                removed += s.tokens as u64;
            }
        }
    }
}

impl Heap for ContextSourceHeap {
    fn kind(&self) -> GarbageKind {
        GarbageKind::ContextSource
    }
    fn generation(&self) -> Generation {
        Generation::Old
    }
    fn policy(&self) -> Policy {
        Policy {
            agent_epoch: false,
            auto: true,
            ..Policy::new(Duration::from_secs(UNUSED_DAYS as u64 * 86400))
        }
    }
    fn enumerate(&self, snap: &Snapshot) -> Vec<Object> {
        self.objects(snap, true)
            .into_iter()
            .map(|(_, o)| o)
            .collect()
    }
    /// Re-reads settings and usage: `None` once the source is gone or off.
    /// The budget was decided when the object was enumerated.
    fn refresh(&self, obj: &Object, snap: &Snapshot) -> Option<Object> {
        self.objects(snap, false)
            .into_iter()
            .map(|(_, o)| o)
            .find(|o| o.id == obj.id)
    }
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<Freed> {
        let prefix = format!("source:{}#", self.inst.id);
        let Some(source_id) = obj.id.strip_prefix(&prefix) else {
            anyhow::bail!("{} is not a source of {}", obj.id, self.inst.id);
        };
        let tokens = sources::sources(&self.inst, env.store)
            .into_iter()
            .find(|s| s.id == source_id)
            .map_or(0, |s| s.tokens);
        // The way back first: never switched off without one.
        let entry = env.graveyard.put_source(
            SourceRef {
                install: self.inst.id.clone(),
                id: source_id.to_string(),
                tokens,
            },
            &obj.label,
            TTL_SOURCE,
        )?;
        if let Err(e) = toggle::set_enabled(&self.inst, env.store, source_id, false) {
            if let Err(drop) = env.graveyard.drop_entry(&entry.id) {
                return Err(e.context(format!(
                    "and its graveyard entry {} could not be removed: {drop:#}",
                    entry.id
                )));
            }
            return Err(e);
        }
        // Distinct from a manual toggle's "disable": counted in today's summary.
        env.store.journal(&JournalEntry {
            at: Utc::now(),
            action: "switch-off".into(),
            target: obj.id.clone(),
            bytes: 0,
            tokens,
        })?;
        Ok(Freed::switched_off(tokens))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::sources::fixture::{build, fixture_path, Fixture};
    use crate::claude::sources::sources;
    use crate::claude::toggle::set_enabled;
    use crate::gc::testkit::*;
    use crate::gc::Intrinsic;
    use crate::store::Store;
    use chrono::Utc;
    use std::fs;
    use std::path::Path;
    use std::time::SystemTime;

    fn heap(inst: &Installation, store: &Store) -> ContextSourceHeap {
        ContextSourceHeap {
            inst: inst.clone(),
            store_root: store.root().to_path_buf(),
        }
    }

    fn oid(inst: &Installation, id: &str) -> String {
        format!("source:{}#{id}", inst.id)
    }

    fn seen_days_ago(inst: &Installation, store: &Store, id: &str, days: i64) {
        store
            .set_first_seen(
                &format!("enabled:{}#{id}", inst.id),
                Utc::now() - chrono::Duration::days(days),
            )
            .unwrap();
    }

    /// The fixture, with an MCP server in `tiny@m` and `sp@m` so the
    /// plugins themselves cost tokens.
    fn fixture() -> Fixture {
        let f = build();
        for p in ["m/tiny/0.1", "m/sp/1.0"] {
            let root = f.inst.config_dir.join("plugins/cache").join(p);
            fs::write(
                root.join(".mcp.json"),
                serde_json::json!({"mcpServers": {"t": {"command": fixture_path("fake_mcp.sh"), "args": []}}})
                    .to_string(),
            )
            .unwrap();
        }
        f
    }

    /// The graveyard the heap uses.
    fn yard(f: &Fixture) -> Graveyard {
        Graveyard::new(f.store.root().join("graveyard"))
    }

    fn settings_set(f: &Fixture, key: &str, value: serde_json::Value) {
        let path = f.inst.config_dir.join("settings.json");
        let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        v[key] = value;
        fs::write(&path, v.to_string()).unwrap();
    }

    fn dead(f: &Fixture, s: Snapshot) -> Vec<String> {
        candidates_of(heap(&f.inst, &f.store), s)
    }

    /// Give a plugin in `installed_plugins.json` an `installedAt`.
    fn installed_days_ago(f: &Fixture, key: &str, days: i64) {
        let path = f.inst.config_dir.join("plugins/installed_plugins.json");
        let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        v["plugins"][key][0]["installedAt"] =
            serde_json::json!((Utc::now() - chrono::Duration::days(days)).to_rfc3339());
        fs::write(&path, v.to_string()).unwrap();
    }

    #[test]
    fn unused_source_seen_long_ago_is_dead() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        seen_days_ago(&f.inst, &f.store, "skill:mine", 60);
        let d = dead(&f, snap(vec![]));
        assert!(d.contains(&oid(&f.inst, "plugin:tiny@m")), "{d:?}");
        assert!(!d.contains(&oid(&f.inst, "skill:mine")), "used: {d:?}");
        assert!(
            !d.contains(&oid(&f.inst, "plugin:sp@m")),
            "first seen now: {d:?}"
        );
    }

    #[test]
    fn plugin_used_only_inside_a_subagent_is_not_dead() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let id = oid(&f.inst, "plugin:tiny@m");
        assert!(dead(&f, snap(vec![])).contains(&id));
        let dir = f
            .inst
            .config_dir
            .join("projects/-work-app/2d6eec29-5401-41dd-9768-b2cb6b20deb3/subagents");
        fs::create_dir_all(&dir).unwrap();
        let call = serde_json::json!({"isSidechain": true, "agentId": "a1", "message": {"role": "assistant", "content": [{"type": "tool_use", "name": "mcp__plugin_tiny_t__go", "input": {}}]}});
        fs::write(dir.join("agent-a1.jsonl"), format!("{call}\n")).unwrap();
        assert!(!dead(&f, snap(vec![])).contains(&id));
    }

    /// A process table with one Claude Code agent started just now.
    struct AgentStarted;
    impl crate::procs::ProcessTable for AgentStarted {
        fn list(&self) -> Vec<crate::procs::Proc> {
            vec![crate::procs::Proc {
                pid: 4242,
                ppid: 1,
                name: "claude".into(),
                cmdline: "claude".into(),
                start_time: SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                cwd: None,
                rss: 0,
                stopped: false,
            }]
        }
    }

    /// Marked dead with no agent running; an agent starts before the
    /// collector acts. The barrier (fresh process look + heap refresh)
    /// must leave the source on and record nothing.
    #[test]
    fn barrier_skips_source_when_an_agent_starts_after_mark() {
        let run = |procs: &dyn crate::procs::ProcessTable| {
            let f = fixture();
            seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
            let c = crate::gc::Collector {
                heaps: vec![Box::new(heap(&f.inst, &f.store))],
                store: &f.store,
            };
            let trash = FakeTrash(std::cell::RefCell::new(vec![]));
            let summary = c.collect(None, snap(vec![]), &trash, procs, &yard(&f));
            let on = sources(&f.inst, &f.store)
                .into_iter()
                .find(|s| s.id == "plugin:tiny@m")
                .unwrap()
                .enabled;
            (summary.sources, on, yard(&f).list().len())
        };
        let (taken, on, entries) = run(&NoProcs);
        assert!(taken > 0 && !on && entries > 0, "control: nothing taken");
        assert_eq!(run(&AgentStarted), (0, true, 0));
    }

    #[test]
    fn recently_installed_unused_plugin_is_alive() {
        let f = fixture();
        installed_days_ago(&f, "tiny@m", 60);
        installed_days_ago(&f, "sp@m", 1);
        let d = dead(&f, snap(vec![]));
        assert!(d.contains(&oid(&f.inst, "plugin:tiny@m")), "{d:?}");
        assert!(!d.contains(&oid(&f.inst, "plugin:sp@m")), "{d:?}");
    }

    #[test]
    fn source_switched_back_on_gets_fresh_idle_period() {
        let f = fixture();
        installed_days_ago(&f, "tiny@m", 60);
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let id = oid(&f.inst, "plugin:tiny@m");
        assert!(dead(&f, snap(vec![])).contains(&id));
        set_enabled(&f.inst, &f.store, "plugin:tiny@m", false).unwrap();
        heap(&f.inst, &f.store).enumerate(&snap(vec![]));
        set_enabled(&f.inst, &f.store, "plugin:tiny@m", true).unwrap();
        assert!(!dead(&f, snap(vec![])).contains(&id));
    }

    #[test]
    fn nothing_dies_while_an_agent_runs() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        assert!(!dead(&f, snap(vec![])).is_empty());
        let mut s = snap(vec![]);
        s.agent_starts = vec![SystemTime::now()];
        assert!(dead(&f, s).is_empty());
    }

    #[test]
    fn malformed_settings_keep_everything_alive() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "mcp:global:fake", 60);
        let id = oid(&f.inst, "mcp:global:fake");
        assert!(dead(&f, snap(vec![])).contains(&id));
        fs::write(f.inst.config_dir.join("settings.json"), "{oops").unwrap();
        assert!(dead(&f, snap(vec![])).is_empty());
        let objs = heap(&f.inst, &f.store).enumerate(&snap(vec![]));
        assert!(!objs.is_empty());
        assert!(objs
            .iter()
            .all(|o| matches!(o.intrinsic, Intrinsic::Unknown(_))));
    }

    fn skill(cfg: &Path, name: &str, tokens: usize) {
        let dir = cfg.join("skills").join(name);
        fs::create_dir_all(&dir).unwrap();
        let description = "d".repeat(tokens * 4 - name.len());
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n"),
        )
        .unwrap();
    }

    #[test]
    fn budget_takes_heaviest_first_until_it_fits() {
        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".claude-b");
        skill(&cfg, "big", 19_000);
        skill(&cfg, "mid", 5_000);
        skill(&cfg, "small", 3_000);
        fs::write(cfg.join("settings.json"), "{}").unwrap();
        let start = serde_json::json!({"type": "assistant", "isSidechain": false, "sessionId": "s1",
            "timestamp": Utc::now().to_rfc3339(),
            "message": {"usage": {"input_tokens": 70000}, "content": []}});
        fs::create_dir_all(cfg.join("projects/-w")).unwrap();
        fs::write(cfg.join("projects/-w/s1.jsonl"), format!("{start}\n")).unwrap();
        let inst = Installation {
            agent: crate::model::AgentKind::Claude,
            id: "claude:~/.claude-b".into(),
            config_dir: cfg,
            label: "~/.claude-b".into(),
        };
        let store = Store::open(home.path().join("gc")).unwrap();
        for s in ["big", "mid", "small"] {
            seen_days_ago(&inst, &store, &format!("skill:{s}"), 60);
        }
        let ids = |names: &[&str]| -> Vec<String> {
            let mut v: Vec<String> = names
                .iter()
                .map(|n| oid(&inst, &format!("skill:{n}")))
                .collect();
            v.sort();
            v
        };
        let mut d = candidates_of(heap(&inst, &store), snap(vec![]));
        d.sort();
        assert_eq!(d, ids(&["big", "mid", "small"]), "no budget: all");

        let mut settings = store.settings();
        settings.max_start_tokens.insert(inst.id.clone(), 50_000);
        store.save_settings(&settings).unwrap();
        let mut d = candidates_of(heap(&inst, &store), snap(vec![]));
        d.sort();
        assert_eq!(d, ids(&["big", "mid"]));
        let objs = heap(&inst, &store).enumerate(&snap(vec![]));
        let big = objs
            .iter()
            .find(|o| o.id == oid(&inst, "skill:big"))
            .unwrap();
        assert_eq!(big.label, "big · 19k tokens");
        let small = objs
            .iter()
            .find(|o| o.id == oid(&inst, "skill:small"))
            .unwrap();
        assert_eq!(small.intrinsic, Intrinsic::Live("within budget".into()));

        // Without a measured start cost nothing is taken.
        fs::remove_dir_all(inst.config_dir.join("projects/-w")).unwrap();
        assert!(candidates_of(heap(&inst, &store), snap(vec![])).is_empty());
    }

    #[test]
    fn reclaim_switches_off_in_one_installation_only() {
        let f = fixture();
        // A second installation in the same home with the same plugin key.
        let cfg2 = f._home.path().join(".claude-y");
        assert!(std::process::Command::new("cp")
            .arg("-R")
            .arg(&f.inst.config_dir)
            .arg(&cfg2)
            .status()
            .unwrap()
            .success());
        let inst2 = Installation {
            id: "claude:~/.claude-y".into(),
            config_dir: cfg2.clone(),
            label: "~/.claude-y".into(),
            ..f.inst.clone()
        };
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        seen_days_ago(&inst2, &f.store, "plugin:tiny@m", 60);
        let before = fs::read(cfg2.join("settings.json")).unwrap();
        let s = snap(vec![]);
        let h = heap(&f.inst, &f.store);
        let id = oid(&f.inst, "plugin:tiny@m");
        let obj = h.enumerate(&s).into_iter().find(|o| o.id == id).unwrap();
        let (_, trash) = store_and_trash(f._home.path());
        let g = yard(&f);
        let freed = h.reclaim(&obj, &env(&f.store, &trash, &s, &g)).unwrap();
        assert!(freed.held);
        let enabled = |inst: &Installation| {
            sources(inst, &f.store)
                .into_iter()
                .find(|x| x.id == "plugin:tiny@m")
                .unwrap()
                .enabled
        };
        assert!(!enabled(&f.inst));
        assert!(enabled(&inst2));
        assert_eq!(fs::read(cfg2.join("settings.json")).unwrap(), before);
        let entries = g.list();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, GarbageKind::ContextSource);
        assert_eq!(entries[0].original, id);
    }

    #[test]
    fn failed_graveyard_write_leaves_source_on() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let s = snap(vec![]);
        let h = heap(&f.inst, &f.store);
        let id = oid(&f.inst, "plugin:tiny@m");
        let obj = h.enumerate(&s).into_iter().find(|o| o.id == id).unwrap();
        let (_, trash) = store_and_trash(f._home.path());
        let not_a_dir = f._home.path().join("yard-file");
        fs::write(&not_a_dir, "x").unwrap();
        let g = Graveyard::new(not_a_dir);
        assert!(h.reclaim(&obj, &env(&f.store, &trash, &s, &g)).is_err());
        let on = sources(&f.inst, &f.store)
            .into_iter()
            .find(|x| x.id == "plugin:tiny@m")
            .unwrap()
            .enabled;
        assert!(on, "switched off without a way back");
    }

    #[test]
    fn failed_switch_off_leaves_no_entry() {
        let f = fixture();
        let s = snap(vec![]);
        let h = heap(&f.inst, &f.store);
        let mut obj = h.enumerate(&s).remove(0);
        obj.id = oid(&f.inst, "bogus:x");
        let (_, trash) = store_and_trash(f._home.path());
        let g = yard(&f);
        assert!(h.reclaim(&obj, &env(&f.store, &trash, &s, &g)).is_err());
        assert!(g.held().is_empty());
    }

    #[test]
    fn repo_scoped_sources_are_never_objects() {
        use crate::model::{Scope, SourceKind};
        let mut s = crate::claude::sources::source(
            "repo:skill:x".into(),
            SourceKind::Skill,
            "x".into(),
            500,
            true,
            true,
            vec![],
        );
        s.scope = Scope::Repo;
        assert!(!manageable(&s));
        s.scope = Scope::Machine;
        assert!(manageable(&s));
    }

    #[test]
    fn hooks_and_free_sources_are_never_objects() {
        let f = build();
        seen_days_ago(&f.inst, &f.store, "hook:SessionStart:0", 60);
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let objs = heap(&f.inst, &f.store).enumerate(&snap(vec![]));
        assert!(!objs.is_empty());
        assert!(!objs.iter().any(|o| o.id.contains("#hook:")), "{objs:?}");
        // Without its MCP server the plugin itself costs nothing.
        assert!(!objs.iter().any(|o| o.id == oid(&f.inst, "plugin:tiny@m")));
    }

    #[test]
    fn unreadable_transcripts_keep_everything_unknown() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let id = oid(&f.inst, "plugin:tiny@m");
        assert!(dead(&f, snap(vec![])).contains(&id));
        let projects = f.inst.config_dir.join("projects");
        fs::set_permissions(&projects, fs::Permissions::from_mode(0o000)).unwrap();
        let objs = heap(&f.inst, &f.store).enumerate(&snap(vec![]));
        fs::set_permissions(&projects, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!objs.is_empty());
        assert!(objs
            .iter()
            .all(|o| matches!(o.intrinsic, Intrinsic::Unknown(_))));
    }

    fn all_unknown(f: &Fixture) -> bool {
        let objs = heap(&f.inst, &f.store).enumerate(&snap(vec![]));
        !objs.is_empty()
            && objs
                .iter()
                .all(|o| matches!(o.intrinsic, Intrinsic::Unknown(_)))
    }

    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn unreadable_transcript_is_unknown_and_not_cached() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let id = oid(&f.inst, "plugin:tiny@m");
        let file = f.inst.config_dir.join("projects/-work-app/t.jsonl");
        let call = serde_json::json!({"message": {"content": [{"type": "tool_use", "name": "mcp__plugin_tiny_t__go", "input": {}}]}});
        fs::write(&file, format!("{call}\n")).unwrap();
        chmod(&file, 0o000);
        let unknown = all_unknown(&f);
        chmod(&file, 0o644);
        assert!(unknown, "a transcript failed to read");
        assert!(
            !dead(&f, snap(vec![])).contains(&id),
            "failed read was cached as no usage"
        );
    }

    #[test]
    fn unreadable_project_or_subagents_dir_is_unknown() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let project = f.inst.config_dir.join("projects/-work-app");
        let subagents = project.join("sess/subagents");
        fs::create_dir_all(&subagents).unwrap();
        for dir in [&subagents, &project] {
            chmod(dir, 0o000);
            let unknown = all_unknown(&f);
            chmod(dir, 0o755);
            assert!(unknown, "{} unreadable", dir.display());
        }
    }

    #[test]
    fn unreadable_settings_file_is_unknown() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let settings = f.inst.config_dir.join("settings.json");
        chmod(&settings, 0o000);
        let unknown = all_unknown(&f);
        chmod(&settings, 0o644);
        assert!(unknown);
    }

    #[test]
    fn corrupt_first_seen_record_is_unknown_and_kept() {
        let f = fixture();
        installed_days_ago(&f, "tiny@m", 60);
        let path = f.store.root().join("first_seen.json");
        fs::write(&path, "{oops").unwrap();
        assert!(all_unknown(&f), "re-seeded from installedAt");
        assert_eq!(fs::read_to_string(&path).unwrap(), "{oops", "overwritten");
    }

    #[test]
    fn short_transcript_retention_keeps_everything_unknown() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let id = oid(&f.inst, "plugin:tiny@m");
        assert!(dead(&f, snap(vec![])).contains(&id));
        settings_set(&f, "cleanupPeriodDays", serde_json::json!(7));
        let objs = heap(&f.inst, &f.store).enumerate(&snap(vec![]));
        assert!(!objs.is_empty());
        assert!(objs
            .iter()
            .all(|o| matches!(&o.intrinsic, Intrinsic::Unknown(why) if why.contains("7 days"))));
    }

    #[test]
    fn plugin_first_seen_disabled_starts_fresh_when_enabled() {
        let f = fixture();
        installed_days_ago(&f, "tiny@m", 90);
        set_enabled(&f.inst, &f.store, "plugin:tiny@m", false).unwrap();
        heap(&f.inst, &f.store).enumerate(&snap(vec![]));
        set_enabled(&f.inst, &f.store, "plugin:tiny@m", true).unwrap();
        assert!(!dead(&f, snap(vec![])).contains(&oid(&f.inst, "plugin:tiny@m")));
    }

    #[test]
    fn source_switched_on_by_hand_is_spared() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let id = oid(&f.inst, "plugin:tiny@m");
        let g = yard(&f);
        let r = SourceRef {
            install: f.inst.id.clone(),
            id: "plugin:tiny@m".into(),
            tokens: 10,
        };
        // Switched off by Agent GC, then back on outside `agent-gc restore`
        // (it is enabled in the fixture).
        let e = g.put_source(r, "tiny", TTL_SOURCE).unwrap();
        // An entry from a while ago (younger ones may be mid-reclaim).
        let manifest = f
            .store
            .root()
            .join("graveyard")
            .join(&e.id)
            .join("manifest.json");
        let mut m: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        m["at"] = serde_json::json!((Utc::now() - chrono::Duration::days(2)).to_rfc3339());
        fs::write(&manifest, m.to_string()).unwrap();
        heap(&f.inst, &f.store).enumerate(&snap(vec![]));
        assert!(g.get(&e.id).unwrap().spared);
        assert!(g.list().is_empty());
        // Even once the snapshot no longer holds it.
        assert!(!dead(&f, snap(vec![])).contains(&id));
    }

    #[test]
    fn nothing_is_spared_while_settings_are_unreadable() {
        let f = fixture();
        let g = yard(&f);
        let r = SourceRef {
            install: f.inst.id.clone(),
            id: "skill:mine".into(),
            tokens: 10,
        };
        let e = g.put_source(r, "mine", TTL_SOURCE).unwrap();
        let manifest = f
            .store
            .root()
            .join("graveyard")
            .join(&e.id)
            .join("manifest.json");
        let mut m: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        m["at"] = serde_json::json!((Utc::now() - chrono::Duration::days(2)).to_rfc3339());
        fs::write(&manifest, m.to_string()).unwrap();
        // Half-written: switched-off skills would all look enabled.
        fs::write(f.inst.config_dir.join("settings.json"), "{oops").unwrap();
        heap(&f.inst, &f.store).enumerate(&snap(vec![]));
        assert!(!g.get(&e.id).unwrap().spared);
        assert_eq!(g.list().len(), 1);
    }

    #[test]
    fn switched_back_on_while_an_agent_runs_gets_fresh_idle_period() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let id = oid(&f.inst, "plugin:tiny@m");
        assert!(dead(&f, snap(vec![])).contains(&id));
        set_enabled(&f.inst, &f.store, "plugin:tiny@m", false).unwrap();
        let mut running = snap(vec![]);
        running.agent_starts = vec![SystemTime::now()];
        heap(&f.inst, &f.store).enumerate(&running);
        set_enabled(&f.inst, &f.store, "plugin:tiny@m", true).unwrap();
        assert!(!dead(&f, snap(vec![])).contains(&id));
    }

    #[test]
    fn spared_source_is_never_dead() {
        let f = fixture();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let id = oid(&f.inst, "plugin:tiny@m");
        assert!(dead(&f, snap(vec![])).contains(&id));
        let g = graveyard(f._home.path());
        let r = SourceRef {
            install: f.inst.id.clone(),
            id: "plugin:tiny@m".into(),
            tokens: 10,
        };
        let e = g.put_source(r, "tiny", TTL_SOURCE).unwrap();
        g.restore(&e.id, &SystemProcesses).unwrap();
        let mut s = snap(vec![]);
        s.held = g.held();
        assert!(!dead(&f, s).contains(&id));
    }
}
