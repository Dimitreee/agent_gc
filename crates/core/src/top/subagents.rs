//! Subagents of a session, read from
//! `<projects>/<slug>/<sessionId>/subagents/agent-<id>.{jsonl,meta.json}`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub struct SubagentMeta {
    pub id: String,
    pub agent_type: String,
    pub description: String,
    pub spawn_depth: u32,
    pub background: bool,
    pub finished: bool,
    pub tool_use_id: Option<String>,
    pub transcript: PathBuf,
}

pub fn read_subagents(session_transcript: &Path) -> Vec<SubagentMeta> {
    let dir = session_transcript.with_extension("").join("subagents");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<SubagentMeta> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let name = path.file_name()?.to_str()?;
            let id = name.strip_prefix("agent-")?.strip_suffix(".jsonl")?;
            if id.is_empty() {
                return None;
            }
            let raw: Value = std::fs::read_to_string(dir.join(format!("agent-{id}.meta.json")))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(Value::Null);
            let text = |k: &str| raw.get(k).and_then(Value::as_str);
            Some(SubagentMeta {
                id: id.to_string(),
                agent_type: text("agentType").unwrap_or("agent").to_string(),
                description: text("description").unwrap_or("").to_string(),
                spawn_depth: raw
                    .get("spawnDepth")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(0),
                background: text("requestShape") == Some("background"),
                finished: raw
                    .get("finished")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                tool_use_id: text("toolUseId").map(String::from),
                transcript: path.clone(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// `None` = the session itself is the parent (or the spawner is unknown);
/// `Some(agent_id)` = another subagent whose `spawned` holds our tool_use id.
pub fn parent_of(
    meta: &SubagentMeta,
    session_spawned: &HashSet<String>,
    others: &[(String, &HashSet<String>)],
) -> Option<String> {
    let id = meta.tool_use_id.as_deref()?;
    if session_spawned.contains(id) {
        return None;
    }
    others
        .iter()
        .find(|(aid, spawned)| *aid != meta.id && spawned.contains(id))
        .map(|(aid, _)| aid.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn setup(meta: Option<&str>) -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let session = t.path().join("s1.jsonl");
        fs::write(&session, "").unwrap();
        let dir = t.path().join("s1/subagents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("agent-abc.jsonl"), "").unwrap();
        fs::write(dir.join("notes.jsonl"), "").unwrap();
        if let Some(m) = meta {
            fs::write(dir.join("agent-abc.meta.json"), m).unwrap();
        }
        (t, session)
    }

    #[test]
    fn reads_meta_fields() {
        let (_t, s) = setup(Some(
            r#"{"agentType":"general-purpose","isBuiltIn":true,"description":"Geo gap","toolUseId":"toolu_01","spawnDepth":1,"requestShape":"background","finished":true,"extra":1}"#,
        ));
        let v = read_subagents(&s);
        assert_eq!(v.len(), 1);
        let m = &v[0];
        assert_eq!(m.id, "abc");
        assert_eq!(m.agent_type, "general-purpose");
        assert_eq!(m.description, "Geo gap");
        assert_eq!(m.spawn_depth, 1);
        assert!(m.background && m.finished);
        assert_eq!(m.tool_use_id.as_deref(), Some("toolu_01"));
        assert!(m.transcript.ends_with("s1/subagents/agent-abc.jsonl"));
    }

    #[test]
    fn missing_meta_uses_defaults() {
        let (_t, s) = setup(None);
        let v = read_subagents(&s);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].agent_type, "agent");
        assert_eq!(v[0].description, "");
        assert!(!v[0].background && !v[0].finished);
        assert_eq!(v[0].tool_use_id, None);
    }

    #[test]
    fn missing_dir_is_empty() {
        let t = tempfile::tempdir().unwrap();
        assert!(read_subagents(&t.path().join("x.jsonl")).is_empty());
    }

    fn meta(tool: Option<&str>) -> SubagentMeta {
        SubagentMeta {
            id: "c".into(),
            agent_type: "agent".into(),
            description: String::new(),
            spawn_depth: 2,
            background: false,
            finished: false,
            tool_use_id: tool.map(String::from),
            transcript: PathBuf::new(),
        }
    }

    #[test]
    fn nested_parent_found_by_tool_use_id() {
        let session: HashSet<String> = ["toolu_a".to_string()].into();
        let other: HashSet<String> = ["toolu_b".to_string()].into();
        let others = vec![("p".to_string(), &other)];
        assert_eq!(
            parent_of(&meta(Some("toolu_b")), &session, &others),
            Some("p".to_string())
        );
        assert_eq!(parent_of(&meta(Some("toolu_a")), &session, &others), None);
    }

    #[test]
    fn unknown_tool_use_id_falls_back_to_session() {
        let session = HashSet::new();
        let other: HashSet<String> = ["toolu_b".to_string()].into();
        let others = vec![("p".to_string(), &other)];
        assert_eq!(parent_of(&meta(Some("nope")), &session, &others), None);
        assert_eq!(parent_of(&meta(None), &session, &others), None);
    }
}
