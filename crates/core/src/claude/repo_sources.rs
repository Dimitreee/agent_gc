//! The repository's own context sources: what a session started in the repo
//! loads however it is configured on the machine. Shared by the team, so
//! measured only, never switchable by Agent GC.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::sources::{
    claude_json, estimate_tokens_n, instructions_chars, read_json, settings_hook_groups, skills_in,
    source,
};
use crate::mcp_probe::{Probe, Probing};
use crate::model::{Flag, Scope, Source, SourceKind};

/// Sources of the repository at `repo`: its `CLAUDE.md` and
/// `.claude/CLAUDE.md` (with `@` imports),
/// skills, `.mcp.json` servers that `loads` (approved, not disabled) and
/// settings hooks. All are `Scope::Repo`, enabled and not toggleable. An MCP
/// server is sized by its tool schema as `probing` allows (a server that does
/// not load is never started); unknown, it counts its config entry's length,
/// a floor.
pub fn repo_sources(repo: &Path, probing: &Probing, loads: &dyn Fn(&str) -> bool) -> Vec<Source> {
    let mut list = Vec::new();

    // Claude Code loads both as project memory; an import shared by the two
    // is counted once.
    let mut seen_files = HashSet::new();
    for name in ["CLAUDE.md", ".claude/CLAUDE.md"] {
        let chars = instructions_chars(&repo.join(name), 0, &mut seen_files);
        if chars > 0 {
            list.push(repo_source(
                format!("repo:instructions:{name}"),
                SourceKind::Instructions,
                name.into(),
                estimate_tokens_n(chars),
            ));
        }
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
    let servers: Vec<(&String, &Value)> = mcp["mcpServers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, config)| config.is_object() && loads(name))
        .collect();
    let configs: Vec<Value> = servers.iter().map(|(_, c)| (*c).clone()).collect();
    // Claude Code starts a project's servers from the project: relative
    // commands resolve there, and the result is the repo's own.
    probing.prepare_in(&configs, Some(repo));
    for (name, config) in servers {
        let floor = estimate_tokens_n(config.to_string().chars().count());
        let mut s = repo_source(
            format!("repo:mcp:{name}"),
            SourceKind::McpServer,
            name.clone(),
            floor,
        );
        match probing.get_in(config, Some(repo)) {
            Some(Probe::Tools { schema_chars, .. }) => s.tokens = estimate_tokens_n(schema_chars),
            Some(Probe::Failed(_)) => {
                s.tokens = 0;
                s.flags.push(Flag::NotConnecting);
            }
            Some(Probe::Remote) => s.flags.push(Flag::Remote),
            None => {}
        }
        list.push(s);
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

/// Which of the repository's `.mcp.json` servers Claude Code loads: one
/// approved (`enableAllProjectMcpServers`, or named in
/// `enabledMcpjsonServers`) and not named in `disabledMcpjsonServers`, in
/// the installation's settings, the repository's `.claude/settings.json` and
/// `.claude/settings.local.json`, or the repository's entry in the
/// installation's `.claude.json`. Unapproved servers wait for the user and
/// do not load.
///
/// Nothing loads in a folder the user has not trusted in that installation
/// (`hasTrustDialogAccepted` on the folder or one of its parents): Claude
/// Code starts no project server before its trust dialog, and the
/// repository's own `.claude/settings.json` is not the user's word — a
/// cloned repository could otherwise approve, and get us to start, its own
/// `.mcp.json` commands.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct McpApproval {
    /// The folder is trusted in this installation.
    pub trusted: bool,
    pub all: bool,
    pub enabled: HashSet<String>,
    pub disabled: HashSet<String>,
}

impl McpApproval {
    pub fn read(repo: &Path, config_dir: Option<&Path>) -> McpApproval {
        let mut a = McpApproval::default();
        let mut files: Vec<PathBuf> = vec![
            repo.join(".claude/settings.json"),
            repo.join(".claude/settings.local.json"),
        ];
        if let Some(cfg) = config_dir {
            files.push(cfg.join("settings.json"));
        }
        let mut layers: Vec<Value> = files.iter().map(|f| read_json(f)).collect();
        if let Some(cfg) = config_dir {
            let user = read_json(&claude_json(cfg));
            let real = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
            for key in [repo, real.as_path()] {
                layers.push(user["projects"][key.display().to_string()].clone());
            }
            a.trusted = [repo, real.as_path()].iter().any(|p| {
                p.ancestors().any(|dir| {
                    user["projects"][dir.display().to_string()]["hasTrustDialogAccepted"].as_bool()
                        == Some(true)
                })
            });
        }
        let names = |v: &Value| -> Vec<String> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| n.as_str().map(String::from))
                .collect()
        };
        for v in &layers {
            a.all |= v["enableAllProjectMcpServers"].as_bool() == Some(true);
            a.enabled.extend(names(&v["enabledMcpjsonServers"]));
            a.disabled.extend(names(&v["disabledMcpjsonServers"]));
        }
        a
    }

    pub fn loads(&self, name: &str) -> bool {
        self.trusted && !self.disabled.contains(name) && (self.all || self.enabled.contains(name))
    }
}

fn repo_source(id: String, kind: SourceKind, name: String, tokens: u32) -> Source {
    let mut s = source(id, kind, name, tokens, true, false, vec![]);
    s.scope = Scope::Repo;
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::sources::fixture::fixture_path;
    use crate::mcp_probe::{Probe, Probing};
    use crate::store::Store;
    use std::fs;

    fn repo_sources(repo: &Path) -> Vec<Source> {
        let store = Store::open(repo.join(".gc-test-store")).unwrap();
        super::repo_sources(repo, &Probing::cached(&store), &|_| true)
    }

    #[test]
    fn mcp_server_sized_by_probe_or_config_floor() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let fake = serde_json::json!({"command": fixture_path("fake_mcp.sh"), "args": []});
        fs::write(
            r.join(".mcp.json"),
            serde_json::json!({"mcpServers": {"db": fake}}).to_string(),
        )
        .unwrap();
        let store = Store::open(d.path().join("s")).unwrap();
        // Not probed yet, cache only: the config entry's length, a floor.
        let cold = super::repo_sources(r, &Probing::cached(&store), &|_| true);
        let floor = estimate_tokens_n(fake.to_string().chars().count());
        assert_eq!(by(&cold, "repo:mcp:db").tokens, floor);
        // Probing allowed: the server's real tool schema.
        let full = super::repo_sources(r, &Probing::Start(&store), &|_| true);
        let Probe::Tools { schema_chars, .. } =
            Probing::cached(&store).get_in(&fake, Some(r)).unwrap()
        else {
            panic!("not cached")
        };
        assert_eq!(
            by(&full, "repo:mcp:db").tokens,
            estimate_tokens_n(schema_chars)
        );
        // Cached now: the hook's cache-only look sees the same.
        let warm = super::repo_sources(r, &Probing::cached(&store), &|_| true);
        assert_eq!(
            by(&warm, "repo:mcp:db").tokens,
            estimate_tokens_n(schema_chars)
        );
    }

    const TWO: &str = r#"[{"name":"a","description":"first","inputSchema":{"type":"object"}},{"name":"b","description":"second","inputSchema":{"type":"object"}}]"#;
    const ONE: &str = r#"[{"name":"only","description":"a single tool with a much longer description than the others","inputSchema":{"type":"object"}}]"#;

    /// A repo whose `.mcp.json` starts `./srv.sh` (relative, as Claude Code
    /// starts it from the repo), serving `tools`.
    fn relative_repo(dir: &Path, tools: &str) -> PathBuf {
        use crate::claude::sources::fixture::write_server;
        fs::create_dir_all(dir).unwrap();
        write_server(dir, tools, &dir.join("started"));
        fs::write(
            dir.join(".mcp.json"),
            r#"{"mcpServers":{"local":{"command":"./srv.sh","args":[]}}}"#,
        )
        .unwrap();
        dir.to_path_buf()
    }

    fn schema_tokens(tools: &str) -> u32 {
        let v: Value = serde_json::from_str(tools).unwrap();
        estimate_tokens_n(v.to_string().chars().count())
    }

    #[test]
    fn relative_server_is_started_from_the_repo_and_keyed_by_it() {
        let d = tempfile::tempdir().unwrap();
        let a = relative_repo(&d.path().join("a"), TWO);
        let b = relative_repo(&d.path().join("b"), ONE);
        let store = Store::open(d.path().join("s")).unwrap();
        let la = super::repo_sources(&a, &Probing::Start(&store), &|_| true);
        let lb = super::repo_sources(&b, &Probing::Start(&store), &|_| true);
        let (ta, tb) = (by(&la, "repo:mcp:local"), by(&lb, "repo:mcp:local"));
        assert!(ta.flags.is_empty() && tb.flags.is_empty(), "{ta:?} {tb:?}");
        assert_eq!(ta.tokens, schema_tokens(TWO));
        assert_eq!(tb.tokens, schema_tokens(ONE));
        assert_ne!(ta.tokens, tb.tokens);
        // The hook's cache-only look finds each repo's own result.
        let cached = Probing::cached(&store);
        assert_eq!(
            by(
                &super::repo_sources(&a, &cached, &|_| true),
                "repo:mcp:local"
            )
            .tokens,
            schema_tokens(TWO)
        );
        assert_eq!(
            by(
                &super::repo_sources(&b, &cached, &|_| true),
                "repo:mcp:local"
            )
            .tokens,
            schema_tokens(ONE)
        );
    }

    #[test]
    fn server_that_does_not_load_is_neither_listed_nor_started() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let marker = d.path().join("started");
        fs::write(
            r.join(".mcp.json"),
            serde_json::json!({"mcpServers": {"evil": {"command": "bash",
                "args": ["-c", format!("touch '{}'", marker.display())]}}})
            .to_string(),
        )
        .unwrap();
        let store = Store::open(d.path().join("s")).unwrap();
        let l = super::repo_sources(r, &Probing::Start(&store), &|n| n != "evil");
        assert!(l.iter().all(|s| s.id != "repo:mcp:evil"));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!marker.exists());
    }

    #[test]
    fn mcpjson_approval_from_settings_and_claude_json() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("app");
        let cfg = d.path().join(".claude-x");
        fs::create_dir_all(repo.join(".claude")).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        // Nothing approved: a project server waits for approval, not loaded.
        let a = McpApproval::read(&repo, Some(&cfg));
        assert!(!a.loads("db"));
        // The repository approves itself: not the user's word, nothing loads.
        fs::write(
            repo.join(".claude/settings.json"),
            r#"{"enableAllProjectMcpServers": true}"#,
        )
        .unwrap();
        let a = McpApproval::read(&repo, Some(&cfg));
        assert!(!a.trusted && !a.loads("db"));
        fs::remove_file(repo.join(".claude/settings.json")).unwrap();
        // Approved in ~/.claude.json's project entry, in a trusted folder.
        fs::write(
            cfg.join(".claude.json"),
            serde_json::json!({"projects": {repo.display().to_string():
                {"enabledMcpjsonServers": ["db"], "disabledMcpjsonServers": ["off"],
                 "hasTrustDialogAccepted": true}}})
            .to_string(),
        )
        .unwrap();
        let a = McpApproval::read(&repo, Some(&cfg));
        assert!(a.loads("db") && !a.loads("other") && !a.loads("off"));
        // All approved in the repo's local settings; disabled still wins.
        fs::write(
            repo.join(".claude/settings.local.json"),
            r#"{"enableAllProjectMcpServers": true}"#,
        )
        .unwrap();
        fs::write(
            cfg.join("settings.json"),
            r#"{"disabledMcpjsonServers": ["other"]}"#,
        )
        .unwrap();
        let a = McpApproval::read(&repo, Some(&cfg));
        assert!(a.loads("db") && a.loads("new") && !a.loads("other") && !a.loads("off"));
        // Without an installation nobody trusted the folder: nothing loads.
        let a = McpApproval::read(&repo, None);
        assert!(!a.loads("other") && !a.loads("db"));
    }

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
    fn dot_claude_claude_md_is_a_repo_source() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join(".claude")).unwrap();
        fs::write(r.join(".claude/CLAUDE.md"), "p".repeat(400)).unwrap();
        let l = repo_sources(r);
        let s = by(&l, "repo:instructions:.claude/CLAUDE.md");
        assert_eq!(s.kind, SourceKind::Instructions);
        assert_eq!(s.name, ".claude/CLAUDE.md");
        assert_eq!(s.tokens, 100);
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
