//! What the configuration adds to a session's base, and what it holds back.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use super::{Entry, Kind};
use crate::claude::repo_sources::McpApproval;
use crate::claude::sources::{claude_json, mcp_scopes, read_json, sources_with, Depth};
use crate::mcp_probe::{Probe, Probing};
use crate::model::{Installation, SourceKind};
use crate::store::Store;
use crate::tokens::estimate_tokens;

/// A source that is configured but not in the context, and why.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct NotLoaded {
    pub kind: SourceKind,
    pub name: String,
    pub reason: String,
    pub origin: String,
}

/// Base entries from configuration, and the not-loaded list.
#[derive(Serialize, Clone, Debug, PartialEq, Default)]
pub struct Config {
    pub entries: Vec<Entry>,
    pub not_loaded: Vec<NotLoaded>,
}

/// What a session in `folder` loads from `inst`'s configuration: MCP
/// servers (from the probe cache only, nothing is started), instruction
/// files, and what is configured but held back.
pub fn config(inst: &Installation, folder: &Path, store: &Store) -> Config {
    let mut c = Config::default();
    let cfg = &inst.config_dir;
    let probing = Probing::cached(store);
    let (sources, _) = sources_with(inst, store, Depth::Cheap { recent: &[] });
    let settings = cfg.join("settings.json").display().to_string();

    // MCP servers of the install: global ones, and the folder's own project entry.
    let user_json_path = claude_json(cfg);
    let folder_key = folder.display().to_string();
    let real = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    let real_key = real.display().to_string();
    for (scope, servers) in mcp_scopes(&read_json(&user_json_path)) {
        let here = scope == "global" || scope == folder_key || scope == real_key;
        for (name, config) in servers {
            let id = format!("mcp:{scope}:{name}");
            let Some(src) = sources.iter().find(|s| s.id == id) else {
                continue;
            };
            if !here || !src.enabled {
                continue;
            }
            let label = if scope == "global" {
                name.clone()
            } else {
                format!("{name} · {scope}")
            };
            let origin = if scope == "global" {
                user_json_path.display().to_string()
            } else {
                format!("{} (projects.{scope})", user_json_path.display())
            };
            let raw = mcp_raw(&config, probing.get(&config));
            c.entries
                .push(entry(Kind::McpServer, label, raw, src.tokens, origin));
        }
    }

    // Switched off: plugins, skills, MCP servers (moved to the stash).
    for s in sources.iter().filter(|s| !s.enabled) {
        c.not_loaded.push(NotLoaded {
            kind: s.kind,
            name: s.name.clone(),
            reason: "switched off in settings.json".into(),
            origin: settings.clone(),
        });
    }

    // The folder's `.mcp.json`.
    let mcp_json = folder.join(".mcp.json");
    let approval = McpApproval::read(folder, Some(cfg));
    for (name, config) in read_json(&mcp_json)["mcpServers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, v)| v.is_object())
    {
        let origin = mcp_json.display().to_string();
        if approval.loads(name) {
            let probe = probing.get_in(config, Some(folder));
            let tokens = match &probe {
                Some(Probe::Tools { schema_chars, .. }) => (*schema_chars as u32).div_ceil(4),
                _ => estimate_tokens(&config.to_string()),
            };
            let raw = mcp_raw(config, probe);
            c.entries
                .push(entry(Kind::McpServer, name.clone(), raw, tokens, origin));
        } else {
            let reason = if !approval.trusted {
                "folder not trusted in this install"
            } else {
                "not approved in settings (enabledMcpjsonServers)"
            };
            c.not_loaded.push(NotLoaded {
                kind: SourceKind::McpServer,
                name: name.clone(),
                reason: reason.into(),
                origin,
            });
        }
    }

    // Instruction files (used when there is no session to read them from).
    let mut seen = HashSet::new();
    let files: Vec<PathBuf> = [
        cfg.join("CLAUDE.md"),
        folder.join("CLAUDE.md"),
        folder.join(".claude/CLAUDE.md"),
    ]
    .into_iter()
    .collect();
    for f in files {
        let key = std::fs::canonicalize(&f).unwrap_or_else(|_| f.clone());
        if !seen.insert(key) {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&f) {
            let origin = f.display().to_string();
            let size = estimate_tokens(&raw);
            c.entries.push(entry(
                Kind::Instructions,
                super::parse::clip(&origin),
                raw,
                size,
                origin,
            ));
        }
    }
    c
}

/// The server's config pretty-printed, and what the probe cache knows.
fn mcp_raw(config: &Value, probe: Option<Probe>) -> String {
    let tools = match probe {
        Some(Probe::Tools { count, .. }) => format!("tools: {count} (probe cache)"),
        Some(Probe::Remote) => "tools: remote server, not probed".into(),
        Some(Probe::Failed(e)) => format!("tools: probe failed ({e})"),
        None => "tools: unknown (never probed)".into(),
    };
    format!(
        "{}\n{tools}",
        serde_json::to_string_pretty(config).unwrap_or_default()
    )
}

fn entry(kind: Kind, label: String, raw: String, size: u32, origin: String) -> Entry {
    Entry {
        id: 0,
        kind,
        label,
        turn: None,
        at: None,
        raw,
        size,
        size_exact: false,
        origin: Some(origin),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::sources::fixture;
    use crate::heap::Kind;

    #[test]
    fn mcp_entry_says_tools_unknown_when_never_probed() {
        let f = fixture::build();
        let c = config(&f.inst, Path::new("/elsewhere"), &f.store);
        let fake = c
            .entries
            .iter()
            .find(|e| e.kind == Kind::McpServer && e.label == "fake")
            .expect("fake server entry");
        assert!(fake.raw.contains("\"command\""));
        assert!(fake.raw.contains("tools: unknown (never probed)"));
        assert!(!fake.size_exact);
        assert!(fake.origin.as_deref().unwrap().ends_with(".claude.json"));
        // A project's server loads only in that project.
        assert!(!c.entries.iter().any(|e| e.label.starts_with("gopls")));
        let app = config(&f.inst, Path::new("/work/app"), &f.store);
        assert!(app.entries.iter().any(|e| e.label.starts_with("gopls")));
    }

    #[test]
    fn disabled_plugin_is_not_loaded_with_reason() {
        let f = fixture::build();
        let c = config(&f.inst, Path::new("/elsewhere"), &f.store);
        let ccg = c
            .not_loaded
            .iter()
            .find(|n| n.name.contains("ccg"))
            .expect("ccg not loaded");
        assert_eq!(ccg.kind, SourceKind::Plugin);
        assert_eq!(ccg.reason, "switched off in settings.json");
    }

    #[test]
    fn untrusted_repo_mcp_is_not_loaded_with_reason() {
        let f = fixture::build();
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(
            repo.path().join(".mcp.json"),
            r#"{"mcpServers":{"local":{"command":"/bin/true"}}}"#,
        )
        .unwrap();
        let c = config(&f.inst, repo.path(), &f.store);
        let local = c
            .not_loaded
            .iter()
            .find(|n| n.name == "local")
            .expect("local not loaded");
        assert_eq!(local.reason, "folder not trusted in this install");
        assert!(local.origin.ends_with(".mcp.json"));
        assert!(!c.entries.iter().any(|e| e.label == "local"));
    }

    #[test]
    fn instruction_files_of_install_and_folder() {
        let f = fixture::build();
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("CLAUDE.md"), "repo rules").unwrap();
        let c = config(&f.inst, repo.path(), &f.store);
        let ins: Vec<&Entry> = c
            .entries
            .iter()
            .filter(|e| e.kind == Kind::Instructions)
            .collect();
        assert!(ins.iter().any(|e| e.raw == "repo rules"));
        assert!(ins.iter().any(|e| e
            .origin
            .as_deref()
            .unwrap()
            .ends_with(".claude-x/CLAUDE.md")));
    }
}
