//! Claude Code settings needed before typing into a session.

use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StashKey {
    CtrlS,
    Other(String),
    Unbound,
}

#[derive(serde::Deserialize)]
struct Global {
    #[serde(rename = "editorMode")]
    editor_mode: Option<String>,
}

/// True when Claude Code's global config has `editorMode == "vim"`.
/// Default install (`config_dir == home/.claude`) uses `home/.claude.json`,
/// any other install uses `config_dir/.claude.json`.
pub fn vim_mode(config_dir: &Path, home: &Path) -> bool {
    let file = if config_dir == home.join(".claude") {
        home.join(".claude.json")
    } else {
        config_dir.join(".claude.json")
    };
    std::fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice::<Global>(&b).ok())
        .and_then(|g| g.editor_mode)
        .is_some_and(|m| m == "vim")
}

/// Key strings as Claude Code compares them: case and spaces do not matter
/// (`"Ctrl + S"` is `ctrl+s`).
fn norm_key(k: &str) -> String {
    k.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_lowercase()
}

/// Which key stashes the prompt in the Chat context.
pub fn stash_key(config_dir: &Path) -> StashKey {
    let Some(v) = std::fs::read(config_dir.join("keybindings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
    else {
        return StashKey::CtrlS;
    };
    let mut unbound = false;
    let mut other: Option<String> = None;
    let entries = v.get("bindings").and_then(|b| b.as_array());
    for e in entries.into_iter().flatten() {
        if e.get("context").and_then(|c| c.as_str()) != Some("Chat") {
            continue;
        }
        let Some(map) = e.get("bindings").and_then(|b| b.as_object()) else {
            continue;
        };
        for (key, action) in map {
            let is_stash = action.as_str() == Some("chat:stash");
            if norm_key(key) == "ctrl+s" {
                if !is_stash {
                    unbound = true;
                }
            } else if is_stash && other.is_none() {
                other = Some(key.clone());
            }
        }
    }
    if unbound {
        StashKey::Unbound
    } else if let Some(k) = other {
        StashKey::Other(k)
    } else {
        StashKey::CtrlS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn default_is_ctrl_s_and_no_vim() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(stash_key(t.path()), StashKey::CtrlS);
        assert!(!vim_mode(&t.path().join(".claude"), t.path()));
    }

    #[test]
    fn unparsable_files_use_defaults() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("keybindings.json"), "{nope").unwrap();
        fs::write(t.path().join(".claude.json"), "{nope").unwrap();
        assert_eq!(stash_key(t.path()), StashKey::CtrlS);
        assert!(!vim_mode(t.path(), t.path()));
    }

    #[test]
    fn vim_mode_detected_default_install() {
        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".claude");
        fs::write(
            home.path().join(".claude.json"),
            r#"{"editorMode":"vim","x":1}"#,
        )
        .unwrap();
        assert!(vim_mode(&cfg, home.path()));
        fs::write(
            home.path().join(".claude.json"),
            r#"{"editorMode":"normal"}"#,
        )
        .unwrap();
        assert!(!vim_mode(&cfg, home.path()));
    }

    #[test]
    fn vim_mode_detected_custom_install() {
        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join("custom");
        fs::create_dir_all(&cfg).unwrap();
        // home file says vim but must be ignored for a non-default install
        fs::write(home.path().join(".claude.json"), r#"{"editorMode":"vim"}"#).unwrap();
        assert!(!vim_mode(&cfg, home.path()));
        fs::write(cfg.join(".claude.json"), r#"{"editorMode":"vim"}"#).unwrap();
        assert!(vim_mode(&cfg, home.path()));
    }

    fn kb(dir: &Path, body: &str) {
        fs::write(dir.join("keybindings.json"), body).unwrap();
    }

    #[test]
    fn rebound_stash_is_other() {
        let t = tempfile::tempdir().unwrap();
        kb(
            t.path(),
            r#"{"$schema":"x","bindings":[{"context":"Chat","bindings":{"ctrl+x":"chat:stash"}}]}"#,
        );
        assert_eq!(stash_key(t.path()), StashKey::Other("ctrl+x".into()));
    }

    #[test]
    fn unbound_stash_is_unbound() {
        let t = tempfile::tempdir().unwrap();
        kb(
            t.path(),
            r#"{"bindings":[{"context":"Chat","bindings":{"ctrl+s":null}}]}"#,
        );
        assert_eq!(stash_key(t.path()), StashKey::Unbound);
    }

    #[test]
    fn ctrl_s_rebound_to_other_action_is_unbound() {
        let t = tempfile::tempdir().unwrap();
        kb(
            t.path(),
            r#"{"bindings":[{"context":"Chat","bindings":{"ctrl+s":"chat:externalEditor"}}]}"#,
        );
        assert_eq!(stash_key(t.path()), StashKey::Unbound);
    }

    #[test]
    fn key_names_are_normalized() {
        let t = tempfile::tempdir().unwrap();
        kb(
            t.path(),
            r#"{"bindings":[{"context":"Chat","bindings":{"Ctrl+S":null}}]}"#,
        );
        assert_eq!(stash_key(t.path()), StashKey::Unbound);
        kb(
            t.path(),
            r#"{"bindings":[{"context":"Chat","bindings":{"Ctrl + S":"chat:externalEditor"}}]}"#,
        );
        assert_eq!(stash_key(t.path()), StashKey::Unbound);
        kb(
            t.path(),
            r#"{"bindings":[{"context":"Chat","bindings":{"CTRL+S":"chat:stash"}}]}"#,
        );
        assert_eq!(stash_key(t.path()), StashKey::CtrlS);
    }

    #[test]
    fn non_chat_context_ignored_and_explicit_ctrl_s_ok() {
        let t = tempfile::tempdir().unwrap();
        kb(
            t.path(),
            r#"{"bindings":[{"context":"Global","bindings":{"ctrl+s":null}},{"context":"Chat","bindings":{"ctrl+s":"chat:stash","ctrl+e":"chat:externalEditor"}}]}"#,
        );
        assert_eq!(stash_key(t.path()), StashKey::CtrlS);
    }
}
