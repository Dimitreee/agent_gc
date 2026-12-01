//! Files agents leave behind: temp session dirs, interrupted plugin
//! installs, unused plugin versions and expired transcripts.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Result};
use chrono::Utc;

use crate::claude::sources::read_json;
use crate::model::{GarbageCtx, GarbageItem, GarbageKind, Installation};
use crate::store::{JournalEntry, Store};

pub const TMP_IDLE: Duration = Duration::from_secs(3 * 86400);
pub const PLUGIN_TEMP_AGE: Duration = Duration::from_secs(86400);
pub const DEFAULT_CLEANUP_PERIOD_DAYS: u64 = 30;
/// Old plugin versions may still be loaded by long-running sessions.
pub const PLUGIN_VERSION_AGE: Duration = Duration::from_secs(7 * 86400);

pub trait Trasher {
    fn trash(&self, path: &Path) -> Result<()>;
}

/// Moves files to the system trash (Finder Trash, freedesktop trash).
pub struct SystemTrash;

impl Trasher for SystemTrash {
    fn trash(&self, path: &Path) -> Result<()> {
        trash::delete(path)?;
        Ok(())
    }
}

/// Session dirs under the agent temp root that nobody touched for 3 days
/// and no live process works in.
pub fn tmp_garbage(ctx: &GarbageCtx) -> Vec<GarbageItem> {
    let live: Vec<PathBuf> = ctx.live_cwds.iter().map(|p| canonical(p)).collect();
    let mut out = Vec::new();
    // Claude names per-project dirs after the absolute path ("-Users-me-x");
    // anything else (bundled-skills, ...) belongs to Claude Code itself.
    let projects = children(&ctx.tmp_root).into_iter().filter(|p| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('-'))
    });
    for project in projects {
        for session in children(&project) {
            if !older_than(&session, TMP_IDLE, ctx.now) {
                continue;
            }
            let touched = newest_mtime(&session);
            if ctx
                .live_agent_starts
                .iter()
                .any(|start| touched.is_some_and(|t| *start <= t))
            {
                continue;
            }
            let c = canonical(&session);
            if live.iter().any(|l| l.starts_with(&c)) {
                continue;
            }
            out.push(item(
                GarbageKind::TmpDir,
                &session,
                format!(
                    "temp files · {}",
                    session.file_name().unwrap_or_default().to_string_lossy()
                ),
                true,
            ));
        }
    }
    out
}

/// Interrupted installs and plugin versions no installation points at.
pub fn plugin_garbage(inst: &Installation, ctx: &GarbageCtx) -> Vec<GarbageItem> {
    let cache = inst.config_dir.join("plugins/cache");
    let keep: HashSet<PathBuf> = ctx
        .installs
        .iter()
        .flat_map(|i| {
            let installed = read_json(&i.config_dir.join("plugins/installed_plugins.json"));
            installed["plugins"]
                .as_object()
                .into_iter()
                .flatten()
                .flat_map(|(_, v)| v.as_array().cloned().unwrap_or_default())
                .filter_map(|e| e["installPath"].as_str().map(|p| canonical(Path::new(p))))
                .collect::<Vec<_>>()
        })
        .collect();
    let mut out = Vec::new();
    for entry in children(&cache) {
        let name = entry
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if name.starts_with("temp_") {
            if older_than(&entry, PLUGIN_TEMP_AGE, ctx.now) {
                out.push(item(
                    GarbageKind::PluginTemp,
                    &entry,
                    format!("interrupted plugin install · {name}"),
                    true,
                ));
            }
            continue;
        }
        for plugin in children(&entry) {
            for version in children(&plugin) {
                if keep.contains(&canonical(&version))
                    || !older_than(&version, PLUGIN_VERSION_AGE, ctx.now)
                {
                    continue;
                }
                let label = format!(
                    "unused plugin version · {} {}",
                    plugin.file_name().unwrap_or_default().to_string_lossy(),
                    version.file_name().unwrap_or_default().to_string_lossy()
                );
                out.push(item(GarbageKind::PluginVersion, &version, label, true));
            }
        }
    }
    out
}

/// Transcripts older than the installation's own `cleanupPeriodDays`.
pub fn transcript_garbage(inst: &Installation, ctx: &GarbageCtx) -> Vec<GarbageItem> {
    let settings = read_json(&inst.config_dir.join("settings.json"));
    let days = settings["cleanupPeriodDays"]
        .as_u64()
        .unwrap_or(DEFAULT_CLEANUP_PERIOD_DAYS);
    let max_age = Duration::from_secs(days * 86400);
    crate::claude::measure::transcripts(&inst.config_dir)
        .into_iter()
        .filter(|p| older_than(p, max_age, ctx.now))
        .map(|p| {
            let label = format!(
                "old transcript · {}",
                p.file_name().unwrap_or_default().to_string_lossy()
            );
            item(GarbageKind::Transcript, &p, label, true)
        })
        .collect()
}

/// Remove one file item; returns bytes freed. Temp dirs are deleted, anything
/// else goes to the trash.
pub fn apply(item: &GarbageItem, store: &Store, trasher: &dyn Trasher) -> Result<u64> {
    let path = Path::new(&item.id);
    if !path.exists() {
        return Ok(0);
    }
    let bytes = size_of(path);
    let action = match item.kind {
        GarbageKind::TmpDir => {
            fs::remove_dir_all(path)?;
            "delete"
        }
        GarbageKind::PluginTemp | GarbageKind::PluginVersion | GarbageKind::Transcript => {
            trasher.trash(path)?;
            "trash"
        }
        other => bail!("{other:?} is not a file item"),
    };
    store.journal(&JournalEntry {
        at: Utc::now(),
        action: action.into(),
        target: item.id.clone(),
        bytes,
    })?;
    Ok(bytes)
}

fn item(kind: GarbageKind, path: &Path, label: String, auto: bool) -> GarbageItem {
    GarbageItem {
        kind,
        id: path.display().to_string(),
        label,
        bytes: size_of(path),
        auto,
    }
}

fn children(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .map(|it| {
            it.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_dir() && !p.is_symlink())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn canonical(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn older_than(path: &Path, age: Duration, now: SystemTime) -> bool {
    newest_mtime(path).is_some_and(|t| now.duration_since(t).is_ok_and(|d| d >= age))
}

pub fn size_of(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .map(|it| it.filter_map(|e| e.ok()).map(|e| size_of(&e.path())).sum())
        .unwrap_or(0)
}

/// Newest modification time of anything inside `path`, itself included.
pub fn newest_mtime(path: &Path) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(path).ok()?;
    let own = meta.modified().ok();
    if !meta.is_dir() {
        return own;
    }
    fs::read_dir(path)
        .ok()?
        .filter_map(|e| e.ok())
        .filter_map(|e| newest_mtime(&e.path()))
        .chain(own)
        .max()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::AgentKind;
    use std::cell::RefCell;

    struct FakeTrash(RefCell<Vec<PathBuf>>);
    impl Trasher for FakeTrash {
        fn trash(&self, path: &Path) -> Result<()> {
            self.0.borrow_mut().push(path.to_path_buf());
            Ok(())
        }
    }

    fn age(path: &Path, days: u64) {
        let t = SystemTime::now() - Duration::from_secs(days * 86400);
        for entry in walk(path) {
            set_mtime(&entry, t);
        }
    }

    pub(crate) fn set_mtime(path: &Path, t: SystemTime) {
        fs::set_times(path, fs::FileTimes::new().set_modified(t)).unwrap();
    }

    fn walk(p: &Path) -> Vec<PathBuf> {
        let mut out = vec![p.to_path_buf()];
        if p.is_dir() {
            for e in fs::read_dir(p).unwrap() {
                out.extend(walk(&e.unwrap().path()));
            }
        }
        out
    }

    fn inst(dir: &Path) -> Installation {
        Installation {
            agent: AgentKind::Claude,
            id: format!("claude:{}", dir.display()),
            config_dir: dir.to_path_buf(),
            label: dir.display().to_string(),
        }
    }

    fn ctx(root: &Path, installs: Vec<Installation>, live: Vec<PathBuf>) -> GarbageCtx {
        GarbageCtx {
            now: SystemTime::now(),
            installs,
            live_cwds: live,
            live_agent_starts: vec![],
            tmp_root: root.join("tmp"),
        }
    }

    fn session(root: &Path, name: &str, days: u64) -> PathBuf {
        let d = root.join("tmp/-Users-me-proj").join(name);
        fs::create_dir_all(d.join("scratchpad")).unwrap();
        fs::write(d.join("scratchpad/out.txt"), "x".repeat(1000)).unwrap();
        age(&d, days);
        d
    }

    #[test]
    fn old_tmp_session_is_auto() {
        let root = tempfile::tempdir().unwrap();
        let old = session(root.path(), "old", 4);
        let items = tmp_garbage(&ctx(root.path(), vec![], vec![]));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, GarbageKind::TmpDir);
        assert_eq!(items[0].id, old.display().to_string());
        assert!(items[0].auto);
        assert!(items[0].bytes >= 1000);
    }

    #[test]
    fn recent_tmp_session_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let d = session(root.path(), "recent", 4);
        fs::write(d.join("scratchpad/new.txt"), "fresh").unwrap();
        session(root.path(), "young", 1);
        assert!(tmp_garbage(&ctx(root.path(), vec![], vec![])).is_empty());
    }

    #[test]
    fn tmp_session_with_live_cwd_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let d = session(root.path(), "live", 10);
        let items = tmp_garbage(&ctx(root.path(), vec![], vec![d.join("scratchpad")]));
        assert!(items.is_empty());
    }

    #[test]
    fn non_project_tmp_dirs_are_kept() {
        let root = tempfile::tempdir().unwrap();
        let skills = root.path().join("tmp/bundled-skills/2.1.326");
        fs::create_dir_all(&skills).unwrap();
        fs::write(skills.join("SKILL.md"), "x").unwrap();
        age(&root.path().join("tmp/bundled-skills"), 10);
        assert!(tmp_garbage(&ctx(root.path(), vec![], vec![])).is_empty());
    }

    #[test]
    fn tmp_session_touched_after_live_agent_started_is_kept() {
        let root = tempfile::tempdir().unwrap();
        session(root.path(), "four-days", 4);
        session(root.path(), "ten-days", 10);
        let mut c = ctx(root.path(), vec![], vec![]);
        // An agent running for five days may still own the four-day-old dir.
        c.live_agent_starts = vec![SystemTime::now() - Duration::from_secs(5 * 86400)];
        let items = tmp_garbage(&c);
        assert_eq!(items.len(), 1);
        assert!(items[0].id.ends_with("ten-days"));
    }

    fn plugin_install(
        root: &Path,
        name: &str,
        versions: &[&str],
        installed: &str,
        enabled: bool,
    ) -> Installation {
        let cfg = root.join(name);
        for v in versions {
            fs::create_dir_all(cfg.join(format!("plugins/cache/mk/sp/{v}/skills"))).unwrap();
        }
        fs::write(
            cfg.join("plugins/installed_plugins.json"),
            serde_json::json!({"plugins": {"sp@mk": [{"installPath": cfg.join(format!("plugins/cache/mk/sp/{installed}"))}]}}).to_string(),
        )
        .unwrap();
        fs::write(
            cfg.join("settings.json"),
            serde_json::json!({"enabledPlugins": {"sp@mk": enabled}}).to_string(),
        )
        .unwrap();
        inst(&cfg)
    }

    #[test]
    fn plugin_temp_older_than_a_day_is_garbage() {
        let root = tempfile::tempdir().unwrap();
        let i = plugin_install(root.path(), "cfg", &["1.0"], "1.0", true);
        let old = i.config_dir.join("plugins/cache/temp_git_123");
        let new = i.config_dir.join("plugins/cache/temp_subdir_456.clone");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        age(&old, 2);
        let items = plugin_garbage(&i, &ctx(root.path(), vec![i.clone()], vec![]));
        let ids: Vec<_> = items
            .iter()
            .filter(|g| g.kind == GarbageKind::PluginTemp)
            .map(|g| g.id.clone())
            .collect();
        assert_eq!(ids, [old.display().to_string()]);
    }

    #[test]
    fn old_plugin_version_is_garbage_but_installed_one_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let i = plugin_install(root.path(), "cfg", &["1.0", "2.0"], "2.0", true);
        age(&i.config_dir.join("plugins/cache/mk/sp/1.0"), 8);
        age(&i.config_dir.join("plugins/cache/mk/sp/2.0"), 8);
        let items = plugin_garbage(&i, &ctx(root.path(), vec![i.clone()], vec![]));
        let ids: Vec<_> = items
            .iter()
            .filter(|g| g.kind == GarbageKind::PluginVersion)
            .map(|g| g.id.clone())
            .collect();
        assert_eq!(
            ids,
            [i.config_dir
                .join("plugins/cache/mk/sp/1.0")
                .display()
                .to_string()]
        );
    }

    #[test]
    fn disabled_installed_plugin_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let i = plugin_install(root.path(), "cfg", &["1.0"], "1.0", false);
        age(&i.config_dir.join("plugins/cache/mk/sp"), 8);
        let items = plugin_garbage(&i, &ctx(root.path(), vec![i.clone()], vec![]));
        assert!(items.iter().all(|g| g.kind != GarbageKind::PluginVersion));
    }

    #[test]
    fn plugin_version_enabled_in_other_install_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let a = plugin_install(root.path(), "a", &["1.0", "2.0"], "2.0", true);
        age(&a.config_dir.join("plugins/cache/mk/sp"), 8);
        // Install b uses a's cache dir for version 1.0.
        let b_cfg = root.path().join("b");
        fs::create_dir_all(&b_cfg).unwrap();
        fs::write(
            b_cfg.join("plugins/installed_plugins.json").parent().map(|p| { fs::create_dir_all(p).unwrap(); b_cfg.join("plugins/installed_plugins.json") }).unwrap(),
            serde_json::json!({"plugins": {"sp@mk": [{"installPath": a.config_dir.join("plugins/cache/mk/sp/1.0")}]}}).to_string(),
        )
        .unwrap();
        let b = inst(&b_cfg);
        let items = plugin_garbage(&a, &ctx(root.path(), vec![a.clone(), b], vec![]));
        assert!(
            items.iter().all(|g| g.kind != GarbageKind::PluginVersion),
            "{items:?}"
        );
    }

    #[test]
    fn transcript_respects_cleanup_period_days() {
        let root = tempfile::tempdir().unwrap();
        let cfg = root.path().join("cfg");
        fs::create_dir_all(cfg.join("projects/p")).unwrap();
        fs::write(cfg.join("settings.json"), r#"{"cleanupPeriodDays": 10}"#).unwrap();
        for (name, days) in [("old.jsonl", 11), ("new.jsonl", 9)] {
            fs::write(cfg.join("projects/p").join(name), "{}").unwrap();
            age(&cfg.join("projects/p").join(name), days);
        }
        let i = inst(&cfg);
        let items = transcript_garbage(&i, &ctx(root.path(), vec![i.clone()], vec![]));
        assert_eq!(items.len(), 1);
        assert!(items[0].id.ends_with("old.jsonl"));
        assert!(items[0].auto);
    }

    #[test]
    fn apply_moves_to_trash_outside_tmp() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().join("gc")).unwrap();
        let trash = FakeTrash(RefCell::new(vec![]));
        let file = root.path().join("old.jsonl");
        fs::write(&file, "12345").unwrap();
        let item = GarbageItem {
            kind: GarbageKind::Transcript,
            id: file.display().to_string(),
            label: "old".into(),
            bytes: 5,
            auto: true,
        };
        assert_eq!(apply(&item, &store, &trash).unwrap(), 5);
        assert_eq!(*trash.0.borrow(), vec![file.clone()]);

        let tmp = session(root.path(), "gone", 5);
        let item = GarbageItem {
            kind: GarbageKind::TmpDir,
            id: tmp.display().to_string(),
            label: "gone".into(),
            bytes: 1000,
            auto: true,
        };
        apply(&item, &store, &trash).unwrap();
        assert!(!tmp.exists());
        assert_eq!(trash.0.borrow().len(), 1);
        assert_eq!(
            store
                .journal_since(Utc::now() - chrono::Duration::minutes(1))
                .len(),
            2
        );
    }
}
