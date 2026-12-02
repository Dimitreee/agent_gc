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
/// A symlinked file is edited at its target; the link stays.
pub fn edit_json(path: &Path, backups: &Path, f: impl Fn(&mut Value) -> Result<()>) -> Result<()> {
    edit(path, backups, f, &|| {})
}

#[cfg(test)]
fn edit_json_hooked(
    path: &Path,
    backups: &Path,
    f: impl Fn(&mut Value) -> Result<()>,
    before_rename: &dyn Fn(),
) -> Result<()> {
    edit(path, backups, f, before_rename)
}

pub const MAX_BACKUPS: usize = 20;

fn edit(
    path: &Path,
    backups: &Path,
    f: impl Fn(&mut Value) -> Result<()>,
    before_rename: &dyn Fn(),
) -> Result<()> {
    edit_bytes(
        path,
        backups,
        |before| {
            let mut value: Value = match before {
                Some(text) => serde_json::from_str(text)
                    .map_err(|_| EditError::Malformed(path.to_path_buf()))?,
                None => Value::Object(Default::default()),
            };
            f(&mut value)?;
            render(&value, before)
        },
        before_rename,
    )
}

/// Apply `f` to the text of `path` (`None` when the file does not exist) and
/// write what it returns, with the same guarantees as [`edit_json`]: a backup
/// first, an atomic rename, a retry if the file changed meanwhile, and a
/// symlink kept as a link.
pub fn edit_text(
    path: &Path,
    backups: &Path,
    f: impl Fn(Option<&str>) -> Result<String>,
) -> Result<()> {
    edit_bytes(path, backups, f, &|| {})
}

fn edit_bytes(
    path: &Path,
    backups: &Path,
    f: impl Fn(Option<&str>) -> Result<String>,
    before_rename: &dyn Fn(),
) -> Result<()> {
    let path = &resolve_link(path);
    for _ in 0..MAX_ATTEMPTS {
        let before = match fs::read(path) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let text = before
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned());
        let out = f(text.as_deref())?;
        if before.as_deref() == Some(out.as_bytes()) {
            return Ok(());
        }

        // Everything slow happens first, so the window between the last
        // check and the rename is as short as it can be.
        let tmp = prepare(path, out.as_bytes())?;
        if let Some(b) = &before {
            backup(path, backups, b)?;
        }
        before_rename();
        if fs::read(path).ok() != before {
            continue;
        }
        tmp.persist(path).map_err(|e| e.error)?;
        return Ok(());
    }
    Err(EditError::ConfigBusy(path.to_path_buf()).into())
}

/// The file a symlink points to, so a rename replaces the target, not the link.
fn resolve_link(path: &Path) -> PathBuf {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    }
}

/// A synced temp file beside `path` with `bytes` and `path`'s permissions.
fn prepare(path: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile> {
    let dir = path.parent().context("config path has no parent")?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    if let Ok(meta) = fs::metadata(path) {
        fs::set_permissions(tmp.path(), meta.permissions())?;
    }
    Ok(tmp)
}

/// Write `bytes` to `path` through a temp file in the same directory and a rename.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let path = &resolve_link(path);
    prepare(path, bytes)?.persist(path).map_err(|e| e.error)?;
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
    // `settings.json` of every installation and repository lands here:
    // the name carries a digest of the full path, so each file keeps its
    // own last MAX_BACKUPS and a backup says which file it was.
    let name = format!(
        "{}.{:08x}",
        path.file_name()
            .context("config path has no file name")?
            .to_string_lossy(),
        path_digest(path)
    );
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S");
    let mut target = backups.join(format!("{name}.{stamp}.bak"));
    let mut n = 1;
    while target.exists() {
        target = backups.join(format!("{name}.{stamp}-{n}.bak"));
        n += 1;
    }
    // Configs hold tokens: backups are readable by the owner only.
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&target)?;
        f.write_all(bytes)?;
    }
    prune_backups(backups, &name)?;
    Ok(target)
}

/// A short digest of a path (FNV-1a, 32 bits), stable across builds.
fn path_digest(path: &Path) -> u32 {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str()
        .as_bytes()
        .iter()
        .fold(0x811c9dc5u32, |h, b| {
            (h ^ u32::from(*b)).wrapping_mul(0x01000193)
        })
}

/// Keep the newest MAX_BACKUPS backups of one file.
fn prune_backups(backups: &Path, name: &str) -> Result<()> {
    let prefix = format!("{name}.");
    let mut mine: Vec<(std::time::SystemTime, String, PathBuf)> = fs::read_dir(backups)?
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name().to_string_lossy().starts_with(&prefix)
                && e.file_name().to_string_lossy().ends_with(".bak")
        })
        .filter_map(|e| {
            Some((
                e.metadata().ok()?.modified().ok()?,
                e.file_name().to_string_lossy().to_string(),
                e.path(),
            ))
        })
        .collect();
    if mine.len() <= MAX_BACKUPS {
        return Ok(());
    }
    mine.sort();
    for (_, _, path) in &mine[..mine.len() - MAX_BACKUPS] {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn change_just_before_rename_is_not_lost() {
        let (_d, file, backups) = setup(r#"{"a":1}"#);
        let calls = Cell::new(0);
        edit_json_hooked(
            &file,
            &backups,
            |v| {
                v["ours"] = true.into();
                Ok(())
            },
            &|| {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    fs::write(&file, r#"{"a":1,"agent":"late write"}"#).unwrap();
                }
            },
        )
        .unwrap();
        let out: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(out["agent"], "late write");
        assert_eq!(out["ours"], true);
    }

    #[test]
    fn symlinked_config_stays_a_symlink() {
        let (d, target, backups) = setup(r#"{"a":1}"#);
        let link = d.path().join("link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        edit_json(&link, &backups, |v| {
            v["a"] = 2.into();
            Ok(())
        })
        .unwrap();
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let out: Value = serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(out["a"], 2);
    }

    #[test]
    fn backups_are_private_and_pruned() {
        let (_d, file, backups) = setup(r#"{"n":0}"#);
        for n in 1..=(MAX_BACKUPS + 5) {
            edit_json(&file, &backups, |v| {
                v["n"] = n.into();
                Ok(())
            })
            .unwrap();
        }
        let entries: Vec<_> = fs::read_dir(&backups)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), MAX_BACKUPS);
        for e in &entries {
            assert_eq!(
                fs::metadata(e).unwrap().permissions().mode() & 0o777,
                0o600,
                "{e:?}"
            );
        }
        // The newest backups survive: the last one holds n = MAX_BACKUPS + 4.
        let newest = entries
            .iter()
            .map(|e| fs::read_to_string(e).unwrap())
            .any(|t| t.contains(&format!("{}", MAX_BACKUPS + 4)));
        assert!(newest);
    }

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
