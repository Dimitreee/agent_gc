//! Safe edits of agent config files: backup first, atomic write, retry when
//! the agent rewrote the file while we were editing it.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

const MAX_ATTEMPTS: usize = 5;

#[derive(Debug, thiserror::Error)]
pub enum EditError {
    #[error("{0} kept changing while we edited it; try again")]
    ConfigBusy(PathBuf),
    #[error("{0} is not valid JSON; left untouched")]
    Malformed(PathBuf),
}

/// Apply `f` to the JSON in `path`. A missing file is treated as `{}`.
pub fn edit_json(path: &Path, backups: &Path, f: impl Fn(&mut Value) -> Result<()>) -> Result<()> {
    for _ in 0..MAX_ATTEMPTS {
        let before = match fs::read(path) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut value: Value = match &before {
            Some(b) => {
                serde_json::from_slice(b).map_err(|_| EditError::Malformed(path.to_path_buf()))?
            }
            None => Value::Object(Default::default()),
        };
        f(&mut value)?;
        let text = before
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned());
        let out = render(&value, text.as_deref())?;

        let now = fs::read(path).ok();
        if now != before {
            continue;
        }
        if let Some(b) = &before {
            if b == out.as_bytes() {
                return Ok(());
            }
            backup(path, backups, b)?;
        }
        write_atomic(path, out.as_bytes())?;
        return Ok(());
    }
    Err(EditError::ConfigBusy(path.to_path_buf()).into())
}

/// Write `bytes` to `path` through a temp file in the same directory and a rename.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("config path has no parent")?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    if let Ok(meta) = fs::metadata(path) {
        fs::set_permissions(tmp.path(), meta.permissions())?;
    }
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Render JSON in the style of the original text: pretty if it was multi-line,
/// keeping a trailing newline if it had one.
fn render(value: &Value, original: Option<&str>) -> Result<String> {
    let pretty = original.is_none_or(|t| t.trim_end().contains('\n'));
    let mut out = if pretty {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    };
    if original.map_or(pretty, |t| t.ends_with('\n')) {
        out.push('\n');
    }
    Ok(out)
}

fn backup(path: &Path, backups: &Path, bytes: &[u8]) -> Result<PathBuf> {
    fs::create_dir_all(backups)?;
    let name = path
        .file_name()
        .context("config path has no file name")?
        .to_string_lossy();
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S");
    let mut target = backups.join(format!("{name}.{stamp}.bak"));
    let mut n = 1;
    while target.exists() {
        target = backups.join(format!("{name}.{stamp}-{n}.bak"));
        n += 1;
    }
    fs::write(&target, bytes)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn setup(content: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        fs::write(&file, content).unwrap();
        let backups = dir.path().join("backups");
        (dir, file, backups)
    }

    #[test]
    fn preserves_unknown_fields_and_order() {
        let (_d, file, backups) =
            setup(r#"{"zeta":1,"alpha":{"x":[1,2]},"enabledPlugins":{"a":true}}"#);
        edit_json(&file, &backups, |v| {
            v["enabledPlugins"]["a"] = Value::Bool(false);
            Ok(())
        })
        .unwrap();
        let out: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        let keys: Vec<_> = out.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["zeta", "alpha", "enabledPlugins"]);
        assert_eq!(out["alpha"]["x"], serde_json::json!([1, 2]));
        assert_eq!(out["enabledPlugins"]["a"], Value::Bool(false));
    }

    #[test]
    fn writes_backup_before_change() {
        let original = r#"{"a":1}"#;
        let (_d, file, backups) = setup(original);
        edit_json(&file, &backups, |v| {
            v["a"] = 2.into();
            Ok(())
        })
        .unwrap();
        let entries: Vec<_> = fs::read_dir(&backups)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        let name = entries[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(
            name.starts_with("settings.json.") && name.ends_with(".bak"),
            "{name}"
        );
        assert_eq!(fs::read_to_string(&entries[0]).unwrap(), original);
    }

    #[test]
    fn retries_when_file_changes_between_read_and_write() {
        let (_d, file, backups) = setup(r#"{"a":1}"#);
        let calls = Cell::new(0);
        edit_json(&file, &backups, |v| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                // The agent writes the file while we are editing.
                fs::write(&file, r#"{"a":1,"agent":"wrote"}"#).unwrap();
            }
            v["ours"] = true.into();
            Ok(())
        })
        .unwrap();
        let out: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(out["agent"], "wrote");
        assert_eq!(out["ours"], true);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn bad_json_is_never_overwritten() {
        let broken = r#"{"a":1,"#;
        let (_d, file, backups) = setup(broken);
        let err = edit_json(&file, &backups, |v| {
            v["a"] = 2.into();
            Ok(())
        });
        assert!(err.is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), broken);
        assert!(!backups.exists() || fs::read_dir(&backups).unwrap().count() == 0);
    }

    #[test]
    fn gives_up_after_five_conflicts() {
        let (_d, file, backups) = setup(r#"{"n":0}"#);
        let calls = Cell::new(0);
        let err = edit_json(&file, &backups, |v| {
            calls.set(calls.get() + 1);
            fs::write(&file, format!(r#"{{"n":{}}}"#, calls.get())).unwrap();
            v["ours"] = true.into();
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<EditError>(),
            Some(EditError::ConfigBusy(_))
        ));
        assert_eq!(calls.get(), 5);
        let out: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert!(out.get("ours").is_none());
    }
}
