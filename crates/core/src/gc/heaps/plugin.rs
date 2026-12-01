//! Plugin cache: interrupted installs (`temp_*`) and versions no
//! installation points at any more.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use crate::cleanup::{children, newest_mtime, size_of, PLUGIN_TEMP_AGE, PLUGIN_VERSION_AGE};
use crate::gc::graveyard::{TTL_FILES, TTL_TEMP};
use crate::gc::heaps::quarantine_or_trash;
use crate::gc::{
    canonical_lenient, Anchor, Freed, Generation, Heap, Intrinsic, Object, Policy, ReclaimEnv,
    Snapshot,
};
use crate::model::GarbageKind;

/// Store prefix of the "unreferenced since" record (kept from v1).
pub const UNREFERENCED: &str = "unreferenced:";

fn object(kind: GarbageKind, path: &Path, label: String, anchors: Vec<Anchor>) -> Object {
    Object {
        kind,
        id: path.display().to_string(),
        label,
        bytes: size_of(path),
        last_touch: newest_mtime(path),
        anchors,
        intrinsic: Intrinsic::Garbage,
    }
}

fn cache(config_dir: &Path) -> PathBuf {
    config_dir.join("plugins/cache")
}

fn is_temp(p: &Path) -> bool {
    p.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("temp_"))
}

pub struct PluginTempHeap {
    pub config_dir: PathBuf,
}

impl PluginTempHeap {
    fn object(path: &Path) -> Object {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        object(
            GarbageKind::PluginTemp,
            path,
            format!("interrupted plugin install · {name}"),
            vec![],
        )
    }
}

impl Heap for PluginTempHeap {
    fn kind(&self) -> GarbageKind {
        GarbageKind::PluginTemp
    }
    fn generation(&self) -> Generation {
        Generation::Old
    }
    fn policy(&self) -> Policy {
        Policy::new(PLUGIN_TEMP_AGE)
    }
    fn enumerate(&self, _: &Snapshot) -> Vec<Object> {
        children(&cache(&self.config_dir))
            .iter()
            .filter(|p| is_temp(p))
            .map(|p| Self::object(p))
            .collect()
    }
    fn refresh(&self, obj: &Object, _: &Snapshot) -> Option<Object> {
        let p = Path::new(&obj.id);
        p.is_dir().then(|| Self::object(p))
    }
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<Freed> {
        quarantine_or_trash(obj, env, TTL_TEMP)
    }
}

/// `<cache>/<marketplace>/<plugin>/<version>`. A version is garbage once no
/// installation's `installed_plugins.json` points at it, it is untouched for
/// 7 days, it has been unreferenced for 7 days, and no running agent is older
/// than that moment (it may have loaded the version before the update).
pub struct PluginVersionHeap {
    pub config_dir: PathBuf,
}

impl PluginVersionHeap {
    fn object(version: &Path) -> Object {
        let plugin = version
            .parent()
            .and_then(Path::file_name)
            .unwrap_or_default();
        let label = format!(
            "unused plugin version · {} {}",
            plugin.to_string_lossy(),
            version.file_name().unwrap_or_default().to_string_lossy()
        );
        object(
            GarbageKind::PluginVersion,
            version,
            label,
            vec![Anchor::Key(key(version))],
        )
    }
}

/// How `Snapshot::referenced` names a plugin version.
pub fn key(path: &Path) -> String {
    canonical_lenient(path).display().to_string()
}

impl Heap for PluginVersionHeap {
    fn kind(&self) -> GarbageKind {
        GarbageKind::PluginVersion
    }
    fn generation(&self) -> Generation {
        Generation::Old
    }
    fn policy(&self) -> Policy {
        Policy {
            tenure: Duration::from_secs(7 * 86400),
            tenure_prefix: UNREFERENCED,
            agent_epoch: true,
            ..Policy::new(PLUGIN_VERSION_AGE)
        }
    }
    fn enumerate(&self, _: &Snapshot) -> Vec<Object> {
        children(&cache(&self.config_dir))
            .into_iter()
            .filter(|p| !is_temp(p))
            .flat_map(|market| children(&market))
            .flat_map(|plugin| children(&plugin))
            .map(|v| Self::object(&v))
            .collect()
    }
    fn refresh(&self, obj: &Object, _: &Snapshot) -> Option<Object> {
        let p = Path::new(&obj.id);
        p.is_dir().then(|| Self::object(p))
    }
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<Freed> {
        quarantine_or_trash(obj, env, TTL_FILES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::snapshot::referenced;
    use crate::gc::testkit::*;
    use crate::model::{AgentKind, Installation};
    use std::fs;

    fn inst(dir: &Path) -> Installation {
        Installation {
            agent: AgentKind::Claude,
            id: format!("claude:{}", dir.display()),
            config_dir: dir.to_path_buf(),
            label: dir.display().to_string(),
        }
    }

    fn snap_for(installs: Vec<Installation>) -> Snapshot {
        let mut s = snap(vec![]);
        s.referenced = referenced(&installs);
        s.installs = installs;
        s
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

    /// Versions that would go once their tenure is over.
    fn versions(i: &Installation, s: Snapshot) -> Vec<String> {
        candidates_of(
            PluginVersionHeap {
                config_dir: i.config_dir.clone(),
            },
            s,
        )
    }

    fn v(i: &Installation, version: &str) -> String {
        i.config_dir
            .join("plugins/cache/mk/sp")
            .join(version)
            .display()
            .to_string()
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
        let items = garbage_of(
            PluginTempHeap {
                config_dir: i.config_dir.clone(),
            },
            snap_for(vec![i.clone()]),
        );
        let ids: Vec<_> = items.iter().map(|g| g.id.clone()).collect();
        assert_eq!(ids, [old.display().to_string()]);
    }

    #[test]
    fn old_plugin_version_is_garbage_but_installed_one_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let i = plugin_install(root.path(), "cfg", &["1.0", "2.0"], "2.0", true);
        age(&i.config_dir.join("plugins/cache/mk/sp/1.0"), 8);
        age(&i.config_dir.join("plugins/cache/mk/sp/2.0"), 8);
        assert_eq!(versions(&i, snap_for(vec![i.clone()])), [v(&i, "1.0")]);
    }

    #[test]
    fn disabled_installed_plugin_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let i = plugin_install(root.path(), "cfg", &["1.0"], "1.0", false);
        age(&i.config_dir.join("plugins/cache/mk/sp"), 8);
        assert!(versions(&i, snap_for(vec![i.clone()])).is_empty());
    }

    #[test]
    fn plugin_version_enabled_in_other_install_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let a = plugin_install(root.path(), "a", &["1.0", "2.0"], "2.0", true);
        age(&a.config_dir.join("plugins/cache/mk/sp"), 8);
        // Install b uses a's cache dir for version 1.0.
        let b_cfg = root.path().join("b");
        fs::create_dir_all(b_cfg.join("plugins")).unwrap();
        fs::write(
            b_cfg.join("plugins/installed_plugins.json"),
            serde_json::json!({"plugins": {"sp@mk": [{"installPath": a.config_dir.join("plugins/cache/mk/sp/1.0")}]}}).to_string(),
        )
        .unwrap();
        let b = inst(&b_cfg);
        assert!(versions(&a, snap_for(vec![a.clone(), b])).is_empty());
    }

    #[test]
    fn unreadable_installed_plugins_keeps_every_version() {
        let root = tempfile::tempdir().unwrap();
        let i = plugin_install(root.path(), "cfg", &["1.0", "2.0"], "2.0", true);
        age(&i.config_dir.join("plugins/cache/mk/sp"), 8);
        let file = i.config_dir.join("plugins/installed_plugins.json");
        for bad in [
            "{\"plugins\": {\"sp@mk\": [{\"installPa",
            "{\"plugins\": {\"sp@mk\": [{\"path\": \"x\"}]}}",
        ] {
            fs::write(&file, bad).unwrap();
            let got = versions(&i, snap_for(vec![i.clone()]));
            assert!(got.is_empty(), "{bad}: {got:?}");
        }
        fs::remove_file(&file).unwrap();
        let got = versions(&i, snap_for(vec![i.clone()]));
        assert!(got.is_empty(), "missing file: {got:?}");
    }

    #[test]
    fn object_format_installed_plugins_is_understood() {
        let root = tempfile::tempdir().unwrap();
        let i = plugin_install(root.path(), "cfg", &["1.0", "2.0"], "2.0", true);
        age(&i.config_dir.join("plugins/cache/mk/sp"), 8);
        fs::write(
            i.config_dir.join("plugins/installed_plugins.json"),
            serde_json::json!({"plugins": {"sp@mk": {"installPath": i.config_dir.join("plugins/cache/mk/sp/2.0")}}}).to_string(),
        )
        .unwrap();
        assert_eq!(versions(&i, snap_for(vec![i.clone()])), [v(&i, "1.0")]);
    }
}
