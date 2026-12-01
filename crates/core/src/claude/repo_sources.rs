//! The repository's own context sources: what a session started in the repo
//! loads however it is configured on the machine. Shared by the team, so
//! measured only, never switchable by Agent GC.

use std::collections::HashSet;
use std::path::Path;

use super::sources::{
    estimate_tokens_n, instructions_chars, read_json, settings_hook_groups, skills_in, source,
};
use crate::model::{Scope, Source, SourceKind};

/// Sources of the repository at `repo`: its `CLAUDE.md` (with `@` imports),
/// skills, `.mcp.json` servers and settings hooks. All are `Scope::Repo`,
/// enabled and not toggleable. MCP servers are estimated from their config
/// entry; nothing is started.
pub fn repo_sources(repo: &Path) -> Vec<Source> {
    let mut list = Vec::new();

    let chars = instructions_chars(&repo.join("CLAUDE.md"), 0, &mut HashSet::new());
    if chars > 0 {
        list.push(repo_source(
            "repo:instructions:CLAUDE.md".into(),
            SourceKind::Instructions,
            "CLAUDE.md".into(),
            estimate_tokens_n(chars),
        ));
    }

    for s in skills_in(&repo.join(".claude/skills"), 3) {
        list.push(repo_source(
            format!("repo:skill:{}", s.name),
            SourceKind::Skill,
            s.name.clone(),
            estimate_tokens_n(s.chars),
        ));
    }

    let mcp = read_json(&repo.join(".mcp.json"));
    for (name, config) in mcp["mcpServers"].as_object().into_iter().flatten() {
        list.push(repo_source(
            format!("repo:mcp:{name}"),
            SourceKind::McpServer,
            name.clone(),
            estimate_tokens_n(config.to_string().chars().count()),
        ));
    }

    let settings = read_json(&repo.join(".claude/settings.json"));
    for (id, group) in settings_hook_groups(&settings) {
        list.push(repo_source(
            format!("repo:{id}"),
            SourceKind::Hook,
            group.label,
            0,
        ));
    }

    // One row per id (a skill found twice is listed once).
    let mut seen = HashSet::new();
    list.retain(|s| seen.insert(s.id.clone()));
    list
}

fn repo_source(id: String, kind: SourceKind, name: String, tokens: u32) -> Source {
    let mut s = source(id, kind, name, tokens, true, false, vec![]);
    s.scope = Scope::Repo;
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn by<'a>(l: &'a [Source], id: &str) -> &'a Source {
        l.iter()
            .find(|s| s.id == id)
            .unwrap_or_else(|| panic!("no {id}"))
    }

    #[test]
    fn measures_claude_md_with_imports_once() {
        let d = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::write(out.path().join("outside.md"), "o".repeat(40)).unwrap();
        fs::write(r.join("inner.md"), "i".repeat(80)).unwrap();
        let main = format!(
            "{}\n@inner.md @inner.md @{} @cycle.md\n",
            "m".repeat(100),
            out.path().join("outside.md").display()
        );
        fs::write(r.join("CLAUDE.md"), &main).unwrap();
        fs::write(r.join("cycle.md"), "@CLAUDE.md @cycle.md").unwrap();
        let l = repo_sources(r);
        let all: Vec<_> = l
            .iter()
            .filter(|s| s.kind == SourceKind::Instructions)
            .collect();
        assert_eq!(all.len(), 1);
        let chars = main.chars().count() + 80 + 40 + "@CLAUDE.md @cycle.md".len();
        assert_eq!(all[0].id, "repo:instructions:CLAUDE.md");
        assert_eq!(all[0].tokens, chars.div_ceil(4) as u32);
    }

    #[test]
    fn lists_repo_skills_mcp_and_hooks_as_repo_scope() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join(".claude/skills/deploy")).unwrap();
        fs::write(
            r.join(".claude/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: Ship it\n---\nbody",
        )
        .unwrap();
        fs::write(
            r.join(".mcp.json"),
            r#"{"mcpServers":{"db":{"command":"npx","args":["x"]}}}"#,
        )
        .unwrap();
        fs::write(
            r.join(".claude/settings.json"),
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"/a/b.sh"}]}]}}"#,
        )
        .unwrap();
        let l = repo_sources(r);
        assert_eq!(by(&l, "repo:skill:deploy").kind, SourceKind::Skill);
        assert!(by(&l, "repo:skill:deploy").tokens > 0);
        assert_eq!(by(&l, "repo:mcp:db").kind, SourceKind::McpServer);
        let hook = by(&l, "repo:hook:PreToolUse:0");
        assert_eq!(hook.kind, SourceKind::Hook);
        assert_eq!(hook.tokens, 0);
        assert!(l
            .iter()
            .all(|s| s.scope == Scope::Repo && s.id.starts_with("repo:")));
    }

    #[test]
    fn repo_sources_are_not_toggleable() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("CLAUDE.md"), "hello").unwrap();
        fs::write(
            d.path().join(".mcp.json"),
            r#"{"mcpServers":{"a":{"command":"x"}}}"#,
        )
        .unwrap();
        let l = repo_sources(d.path());
        assert!(l.len() >= 2);
        assert!(l.iter().all(|s| !s.toggleable && s.enabled));
    }
}
