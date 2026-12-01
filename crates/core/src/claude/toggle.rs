//! Reversible on/off for Claude Code context sources.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde_json::{json, Value};

use super::sources::{claude_json, settings_hook_groups};
use crate::config_edit::edit_json;
use crate::model::Installation;
use crate::store::{JournalEntry, Store};

pub fn set_enabled(inst: &Installation, store: &Store, source_id: &str, on: bool) -> Result<()> {
    let cfg = &inst.config_dir;
    let settings = cfg.join("settings.json");
    let backups = store.backups_dir();
    if let Some(key) = source_id.strip_prefix("plugin:") {
        edit_json(&settings, &backups, |v| {
            ensure_object(v, "enabledPlugins")[key] = Value::Bool(on);
            Ok(())
        })?;
    } else if let Some(key) = source_id.strip_prefix("skill:") {
        edit_json(&settings, &backups, |v| {
            if on {
                if let Some(map) = v.get_mut("skillOverrides").and_then(|o| o.as_object_mut()) {
                    map.remove(key);
                    if map.is_empty() {
                        v.as_object_mut()
                            .context("settings.json is not an object")?
                            .remove("skillOverrides");
                    }
                }
            } else {
                ensure_object(v, "skillOverrides")[key] = json!("off");
            }
            Ok(())
        })?;
    } else if let Some(rest) = source_id.strip_prefix("mcp:") {
        let (scope, name) = rest.rsplit_once(':').context("bad MCP source id")?;
        toggle_mcp(inst, store, scope, name, on)?;
    } else if let Some(rest) = source_id.strip_prefix("hook:") {
        if on {
            bail!("{source_id} is already on");
        }
        let (event, index) = rest.rsplit_once(':').context("bad hook source id")?;
        let index: usize = index.parse()?;
        disable_hook(inst, store, event, index)?;
    } else if let Some(rest) = source_id.strip_prefix("hook-off:") {
        if !on {
            bail!("{source_id} is already off");
        }
        enable_hook(inst, store, rest)?;
    } else {
        bail!("{source_id} cannot be switched off");
    }
    store.journal(&JournalEntry {
        at: Utc::now(),
        action: if on { "enable" } else { "disable" }.into(),
        target: format!("{} {source_id}", inst.id),
        bytes: 0,
    })
}

fn ensure_object<'a>(v: &'a mut Value, key: &str) -> &'a mut Value {
    if !v[key].is_object() {
        v[key] = json!({});
    }
    &mut v[key]
}

/// The server map for a scope: global `mcpServers` or `projects[scope].mcpServers`.
fn servers_mut<'a>(
    v: &'a mut Value,
    scope: &str,
) -> Option<&'a mut serde_json::Map<String, Value>> {
    let servers = if scope == "global" {
        v.get_mut("mcpServers")
    } else {
        v.get_mut("projects")?.get_mut(scope)?.get_mut("mcpServers")
    };
    servers?.as_object_mut()
}

fn toggle_mcp(inst: &Installation, store: &Store, scope: &str, name: &str, on: bool) -> Result<()> {
    let path = claude_json(&inst.config_dir);
    let key = format!("{}|mcp|{scope}|{name}", inst.id);
    if on {
        let stashed = store
            .stash_peek(&key)
            .with_context(|| format!("{name} is not switched off by Agent GC"))?;
        let index = stashed["index"].as_u64().unwrap_or(u64::MAX) as usize;
        edit_json(&path, &store.backups_dir(), |v| {
            let map =
                servers_mut(v, scope).with_context(|| format!("no MCP server list for {scope}"))?;
            map.shift_insert(
                index.min(map.len()),
                name.to_string(),
                stashed["value"].clone(),
            );
            Ok(())
        })?;
        store.stash_take(&key)?;
    } else {
        let removed = RefCell::new(None);
        edit_json(&path, &store.backups_dir(), |v| {
            let map =
                servers_mut(v, scope).with_context(|| format!("no MCP server list for {scope}"))?;
            let index = map
                .keys()
                .position(|k| k == name)
                .with_context(|| format!("no MCP server {name}"))?;
            let value = map.shift_remove(name).unwrap_or_default();
            *removed.borrow_mut() = Some(json!({"value": value, "index": index}));
            Ok(())
        })?;
        store.stash_put(&key, removed.into_inner().context("nothing removed")?)?;
    }
    Ok(())
}

fn hash_of(v: &Value) -> String {
    let mut h = DefaultHasher::new();
    v.to_string().hash(&mut h);
    format!("{:016x}", h.finish())
}

fn disable_hook(inst: &Installation, store: &Store, event: &str, index: usize) -> Result<()> {
    let path = inst.config_dir.join("settings.json");
    let label = settings_hook_groups(&super::sources::read_json(&path))
        .into_iter()
        .find(|(id, _)| *id == format!("hook:{event}:{index}"))
        .map(|(_, g)| g.label)
        .with_context(|| format!("no hook {event}:{index}"))?;
    let removed = RefCell::new(None);
    edit_json(&path, &store.backups_dir(), |v| {
        let groups = v["hooks"][event]
            .as_array_mut()
            .with_context(|| format!("no {event} hooks"))?;
        if index >= groups.len() {
            bail!("no hook {event}:{index}");
        }
        *removed.borrow_mut() = Some(groups.remove(index));
        Ok(())
    })?;
    let value = removed.into_inner().context("nothing removed")?;
    let key = format!("{}|hook|{event}|{}", inst.id, hash_of(&value));
    store.stash_put(
        &key,
        json!({"value": value, "index": index, "label": label}),
    )
}

fn enable_hook(inst: &Installation, store: &Store, rest: &str) -> Result<()> {
    let (event, _) = rest.split_once('|').context("bad hook id")?;
    let key = format!("{}|hook|{rest}", inst.id);
    let stashed = store
        .stash_peek(&key)
        .context("hook is not switched off by Agent GC")?;
    let index = stashed["index"].as_u64().unwrap_or(u64::MAX) as usize;
    edit_json(
        &inst.config_dir.join("settings.json"),
        &store.backups_dir(),
        |v| {
            let hooks = ensure_object(v, "hooks");
            if !hooks[event].is_array() {
                hooks[event] = json!([]);
            }
            let groups = hooks[event]
                .as_array_mut()
                .context("hooks event is not a list")?;
            groups.insert(index.min(groups.len()), stashed["value"].clone());
            Ok(())
        },
    )?;
    store.stash_take(&key)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::sources::{fixture::build, sources};
    use std::fs;

    fn find(f: &crate::claude::sources::fixture::Fixture, id: &str) -> crate::model::Source {
        sources(&f.inst, &f.store)
            .into_iter()
            .find(|s| s.id == id)
            .unwrap_or_else(|| panic!("no {id}"))
    }

    #[test]
    fn plugin_toggle_sets_enabled_plugins() {
        let f = build();
        let path = f.inst.config_dir.join("settings.json");
        let original = fs::read_to_string(&path).unwrap();
        set_enabled(&f.inst, &f.store, "plugin:sp@m", false).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["enabledPlugins"]["sp@m"], false);
        set_enabled(&f.inst, &f.store, "plugin:sp@m", true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn mcp_toggle_round_trip_restores_identical_json() {
        let f = build();
        let path = f.inst.config_dir.join(".claude.json");
        let original = fs::read_to_string(&path).unwrap();
        set_enabled(&f.inst, &f.store, "mcp:global:dead", false).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(v["mcpServers"].get("dead").is_none());
        let off = find(&f, "mcp:global:dead");
        assert!(!off.enabled && off.toggleable);
        set_enabled(&f.inst, &f.store, "mcp:global:dead", true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(find(&f, "mcp:global:dead").enabled);
    }

    #[test]
    fn skill_toggle_uses_skill_overrides() {
        let f = build();
        let path = f.inst.config_dir.join("settings.json");
        let original = fs::read_to_string(&path).unwrap();
        set_enabled(&f.inst, &f.store, "skill:tiny:tiny-skill", false).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["skillOverrides"]["tiny:tiny-skill"], "off");
        assert!(!find(&f, "skill:tiny:tiny-skill").enabled);
        set_enabled(&f.inst, &f.store, "skill:tiny:tiny-skill", true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn hook_toggle_round_trip() {
        let f = build();
        let path = f.inst.config_dir.join("settings.json");
        let original = fs::read_to_string(&path).unwrap();
        set_enabled(&f.inst, &f.store, "hook:SessionStart:0", false).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["hooks"]["SessionStart"], json!([]));
        let off = sources(&f.inst, &f.store)
            .into_iter()
            .find(|s| s.id.starts_with("hook-off:SessionStart|"))
            .unwrap();
        assert_eq!(off.name, "SessionStart · status");
        set_enabled(&f.inst, &f.store, &off.id, true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn toggle_writes_backup_and_journal() {
        let f = build();
        set_enabled(&f.inst, &f.store, "plugin:tiny@m", false).unwrap();
        assert_eq!(fs::read_dir(f.store.backups_dir()).unwrap().count(), 1);
        let j = f
            .store
            .journal_since(Utc::now() - chrono::Duration::minutes(1));
        assert_eq!(j.len(), 1);
        assert_eq!(j[0].action, "disable");
        assert_eq!(j[0].target, "claude:~/.claude-x plugin:tiny@m");
    }

    #[test]
    fn refuses_untoggleable_sources() {
        let f = build();
        assert!(set_enabled(&f.inst, &f.store, "instructions:CLAUDE.md", false).is_err());
        assert!(set_enabled(&f.inst, &f.store, "other", false).is_err());
        assert!(set_enabled(&f.inst, &f.store, "mcp:global:missing", false).is_err());
    }
}
