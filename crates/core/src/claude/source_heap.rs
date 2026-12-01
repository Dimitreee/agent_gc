//! Context sources of one Claude Code installation (plugins, skills, MCP
//! servers, hooks) as a heap: a source unused for 30 days is switched off,
//! reversibly, with a graveyard entry to bring it back.

use std::collections::HashMap;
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
use crate::model::{GarbageKind, Installation, Source};
use crate::store::Store;

pub struct ContextSourceHeap {
    pub inst: Installation,
    /// Agent GC's data directory (first-seen records, settings, graveyard).
    pub store_root: PathBuf,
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
        if let Ok(bytes) = fs::read(&settings) {
            if serde_json::from_slice::<serde_json::Value>(&bytes).is_err() {
                return Hold::Unknown("settings.json cannot be read".into());
            }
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

    /// When Agent GC first saw the source enabled. A plugin Agent GC has
    /// never seen is seeded with its install time; anything else (and a
    /// source switched back on) starts now.
    fn first_seen_enabled(
        &self,
        store: &Store,
        s: &Source,
        installed: &HashMap<String, DateTime<Utc>>,
    ) -> DateTime<Utc> {
        // Remembered for good: a plugin switched back on starts now, not at
        // its (old) install time.
        let known = format!("known:{}#{}", self.inst.id, s.id);
        let never_seen = store.first_seen_at(&known).is_none();
        if never_seen {
            let _ = store.set_first_seen(&known, Utc::now());
        }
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

    fn intrinsic(&self, hold: &Hold, snap: &Snapshot, s: &Source) -> Intrinsic {
        match hold {
            Hold::Live(why) => Intrinsic::Live(why.clone()),
            Hold::Unknown(why) => Intrinsic::Unknown(why.clone()),
            Hold::None if snap.held.contains(&self.object_id(&s.id)) => {
                Intrinsic::Live("spared".into())
            }
            Hold::None => Intrinsic::Garbage,
        }
    }

    /// Objects for the enabled, switchable sources, with or without the
    /// start-cost budget applied.
    fn objects(&self, snap: &Snapshot, budget: bool) -> Vec<(Source, Object)> {
        let Some(store) = self.store() else {
            return vec![];
        };
        let hold = self.hold(snap);
        let installed = self.installed_at();
        let on: Vec<Source> = sources::sources(&self.inst, &store)
            .into_iter()
            .filter(|s| s.enabled && s.toggleable)
            .collect();
        let mut out: Vec<(Source, Object)> = on
            .into_iter()
            .map(|s| {
                let first = self.first_seen_enabled(&store, &s, &installed);
                let obj = self.object(&s, first, self.intrinsic(&hold, snap, &s));
                (s, obj)
            })
            .collect();
        if matches!(hold, Hold::None) {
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
        let Some(headline) =
            measure::headline(&measure::measure_dir(&self.inst.config_dir), Utc::now())
        else {
            return;
        };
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
        toggle::set_enabled(&self.inst, env.store, source_id, false)?;
        env.graveyard.put_source(
            SourceRef {
                install: self.inst.id.clone(),
                id: source_id.to_string(),
                tokens,
            },
            &obj.label,
            TTL_SOURCE,
        )?;
        Ok(Freed::held(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::sources::fixture::{build, Fixture};
    use crate::claude::sources::sources;
    use crate::claude::toggle::set_enabled;
    use crate::gc::graveyard::{SourceRef, TTL_SOURCE};
    use crate::gc::testkit::*;
    use crate::gc::Intrinsic;
    use crate::procs::SystemProcesses;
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
        let f = build();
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
    fn recently_installed_unused_plugin_is_alive() {
        let f = build();
        installed_days_ago(&f, "tiny@m", 60);
        installed_days_ago(&f, "sp@m", 1);
        let d = dead(&f, snap(vec![]));
        assert!(d.contains(&oid(&f.inst, "plugin:tiny@m")), "{d:?}");
        assert!(!d.contains(&oid(&f.inst, "plugin:sp@m")), "{d:?}");
    }

    #[test]
    fn source_switched_back_on_gets_fresh_idle_period() {
        let f = build();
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
        let f = build();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        assert!(!dead(&f, snap(vec![])).is_empty());
        let mut s = snap(vec![]);
        s.agent_starts = vec![SystemTime::now()];
        assert!(dead(&f, s).is_empty());
    }

    #[test]
    fn malformed_settings_keep_everything_alive() {
        let f = build();
        seen_days_ago(&f.inst, &f.store, "mcp:global:dead", 60);
        let id = oid(&f.inst, "mcp:global:dead");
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
    }

    #[test]
    fn reclaim_switches_off_in_one_installation_only() {
        let f = build();
        let mut f2 = build();
        f2.inst.id = "claude:~/.claude-y".into();
        seen_days_ago(&f.inst, &f.store, "plugin:tiny@m", 60);
        let s = snap(vec![]);
        let h = heap(&f.inst, &f.store);
        let id = oid(&f.inst, "plugin:tiny@m");
        let obj = h.enumerate(&s).into_iter().find(|o| o.id == id).unwrap();
        let (_, trash) = store_and_trash(f._home.path());
        let g = graveyard(f._home.path());
        let freed = h.reclaim(&obj, &env(&f.store, &trash, &s, &g)).unwrap();
        assert!(freed.held);
        let enabled = |inst: &Installation, store: &Store| {
            sources(inst, store)
                .into_iter()
                .find(|x| x.id == "plugin:tiny@m")
                .unwrap()
                .enabled
        };
        assert!(!enabled(&f.inst, &f.store));
        assert!(enabled(&f2.inst, &f2.store));
        let entries = g.list();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, GarbageKind::ContextSource);
        assert_eq!(entries[0].original, id);
    }

    #[test]
    fn spared_source_is_never_dead() {
        let f = build();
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
