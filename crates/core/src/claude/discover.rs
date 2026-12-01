use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::model::{AgentKind, Installation};

const RC_FILES: [&str; 5] = [
    ".zshrc",
    ".bashrc",
    ".bash_profile",
    ".zprofile",
    ".profile",
];

pub fn discover(home: &Path, env: &HashMap<String, String>) -> Vec<Installation> {
    let mut candidates = vec![home.join(".claude")];
    if let Some(dir) = env.get("CLAUDE_CONFIG_DIR") {
        candidates.push(expand(dir, home));
    }
    for rc in RC_FILES {
        if let Ok(text) = fs::read_to_string(home.join(rc)) {
            candidates.extend(config_dirs_in(&text).map(|d| expand(&d, home)));
        }
    }
    let explicit_count = candidates.len();
    if let Ok(entries) = fs::read_dir(home) {
        let mut extra: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".claude-"))
            .map(|e| e.path())
            .collect();
        extra.sort();
        candidates.extend(extra);
    }

    let mut seen = Vec::new();
    let mut found = Vec::new();
    for (i, dir) in candidates.into_iter().enumerate() {
        // Named explicitly (default, env, rc): a settings file is enough.
        // Found by the `~/.claude-*` prefix: must hold transcripts, since
        // plugins keep their own data in such dirs too (`~/.claude-mem`).
        let explicit = i < explicit_count;
        let marked =
            dir.join("projects").is_dir() || (explicit && dir.join("settings.json").is_file());
        if !marked {
            continue;
        }
        let Ok(canonical) = fs::canonicalize(&dir) else {
            continue;
        };
        if seen.contains(&canonical) {
            continue;
        }
        seen.push(canonical);
        let label = tilde(&dir, home);
        found.push(Installation {
            agent: AgentKind::Claude,
            id: format!("claude:{label}"),
            config_dir: dir,
            label,
        });
    }
    found
}

/// Values assigned to CLAUDE_CONFIG_DIR anywhere in a shell rc file.
fn config_dirs_in(text: &str) -> impl Iterator<Item = String> + '_ {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .flat_map(|l| l.split("CLAUDE_CONFIG_DIR=").skip(1))
        .filter_map(|rest| {
            let value: String = rest
                .trim_start_matches(['"', '\''])
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'' && *c != ';')
                .collect();
            (!value.is_empty()).then_some(value)
        })
}

/// The id `discover` gives the installation at `dir`.
pub fn install_id_for(dir: &Path, home: &Path) -> String {
    format!("claude:{}", tilde(dir, home))
}

/// The installation a Claude Code process with this environment uses:
/// `CLAUDE_CONFIG_DIR`, else `~/.claude`. None without `HOME`.
pub fn install_id_from_env(env: &HashMap<String, String>) -> Option<String> {
    let home = PathBuf::from(env.get("HOME").filter(|h| !h.is_empty())?);
    let dir = match env.get("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(d) => expand(d, &home),
        None => home.join(".claude"),
    };
    Some(install_id_for(&dir, &home))
}

fn expand(value: &str, home: &Path) -> PathBuf {
    let h = home.display().to_string();
    let v = value.replace("${HOME}", &h).replace("$HOME", &h);
    match v.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if v == "~" => home.to_path_buf(),
        None => PathBuf::from(v),
    }
}

/// `~/x` for paths under home, the full path otherwise.
pub fn tilde(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> tempfile::TempDir {
        let h = tempfile::tempdir().unwrap();
        fs::create_dir_all(h.path().join(".claude/projects")).unwrap();
        fs::create_dir_all(h.path().join(".claude-personal/projects")).unwrap();
        fs::write(h.path().join(".claude-personal/settings.json"), "{}").unwrap();
        // Plugin data dirs share the prefix but are not Claude configs.
        fs::create_dir_all(h.path().join(".claude-mem")).unwrap();
        fs::write(h.path().join(".claude-mem/settings.json"), "{}").unwrap();
        fs::create_dir_all(h.path().join(".claude-empty")).unwrap();
        h
    }

    fn labels(h: &Path, env: &HashMap<String, String>) -> Vec<String> {
        discover(h, env).into_iter().map(|i| i.label).collect()
    }

    #[test]
    fn finds_default_dir() {
        let h = home();
        let found = discover(h.path(), &HashMap::new());
        let default = found.iter().find(|i| i.label == "~/.claude").unwrap();
        assert_eq!(default.id, "claude:~/.claude");
        assert_eq!(default.agent, AgentKind::Claude);
    }

    #[test]
    fn finds_dir_from_zshrc_alias() {
        let h = home();
        fs::create_dir_all(h.path().join("work/claude-cfg")).unwrap();
        fs::write(h.path().join("work/claude-cfg/settings.json"), "{}").unwrap();
        fs::write(
            h.path().join(".zshrc"),
            "alias claude-me='CLAUDE_CONFIG_DIR=$HOME/.claude-personal claude'\nexport CLAUDE_CONFIG_DIR=~/work/claude-cfg\n",
        )
        .unwrap();
        let found = labels(h.path(), &HashMap::new());
        assert!(
            found.contains(&"~/.claude-personal".to_string()),
            "{found:?}"
        );
        assert!(
            found.contains(&"~/work/claude-cfg".to_string()),
            "{found:?}"
        );
    }

    #[test]
    fn finds_dir_from_env() {
        let h = tempfile::tempdir().unwrap();
        let cfg = h.path().join("cfg");
        fs::create_dir_all(cfg.join("projects")).unwrap();
        let env = HashMap::from([("CLAUDE_CONFIG_DIR".to_string(), cfg.display().to_string())]);
        assert_eq!(labels(h.path(), &env), ["~/cfg"]);
    }

    #[test]
    fn ignores_dir_without_markers() {
        let h = home();
        let found = labels(h.path(), &HashMap::new());
        assert!(!found.contains(&"~/.claude-empty".to_string()), "{found:?}");
        assert!(!found.contains(&"~/.claude-mem".to_string()), "{found:?}");
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn dedups_symlinked_dirs() {
        let h = home();
        std::os::unix::fs::symlink(
            h.path().join(".claude-personal"),
            h.path().join(".claude-link"),
        )
        .unwrap();
        let env = HashMap::from([(
            "CLAUDE_CONFIG_DIR".to_string(),
            h.path().join(".claude-link").display().to_string(),
        )]);
        assert_eq!(labels(h.path(), &env).len(), 2);
    }
}
