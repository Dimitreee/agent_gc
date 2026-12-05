//! The `[run]` table of a repository's `.agent-gc.toml`.

use std::path::Path;

use serde::Deserialize;

use super::{Mode, OnUnknown};

/// What the `[run]` table sets; `None` where the file is silent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunConfig {
    pub mode: Option<Mode>,
    pub unknown: Option<OnUnknown>,
}

#[derive(Deserialize)]
struct RawFile {
    run: Option<RawRun>,
}

#[derive(Deserialize)]
struct RawRun {
    mode: Option<String>,
    unknown: Option<String>,
}

/// Read the `[run]` table of `<repo>/.agent-gc.toml`. A missing file or
/// table sets nothing; an unparseable file or an unknown value is an error.
pub fn read(repo: &Path) -> Result<RunConfig, String> {
    let path = repo.join(".agent-gc.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(RunConfig::default()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let raw: RawFile =
        toml::from_str(&text).map_err(|e| format!("{}: {}", path.display(), e.message()))?;
    let Some(run) = raw.run else {
        return Ok(RunConfig::default());
    };
    let mode = match run.mode.as_deref() {
        None => None,
        Some("clean") => Some(Mode::Clean),
        Some("strict") => Some(Mode::Strict),
        Some("report") => Some(Mode::Report),
        Some(other) => {
            return Err(format!(
                "unknown run mode \"{other}\" in {}",
                path.display()
            ))
        }
    };
    let unknown = match run.unknown.as_deref() {
        None => None,
        Some("fail") => Some(OnUnknown::Fail),
        Some("warn") => Some(OnUnknown::Warn),
        Some(other) => {
            return Err(format!(
                "unknown run unknown-policy \"{other}\" in {}",
                path.display()
            ))
        }
    };
    Ok(RunConfig { mode, unknown })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_with(text: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(text) = text {
            std::fs::write(dir.path().join(".agent-gc.toml"), text).unwrap();
        }
        dir
    }

    #[test]
    fn config_reads_run_table() {
        let dir = repo_with(Some("[run]\nmode = \"strict\"\nunknown = \"warn\"\n"));
        let config = read(dir.path()).unwrap();
        assert_eq!(config.mode, Some(Mode::Strict));
        assert_eq!(config.unknown, Some(OnUnknown::Warn));
    }

    #[test]
    fn config_missing_file_or_table_is_empty() {
        let none = repo_with(None);
        assert_eq!(read(none.path()).unwrap(), RunConfig::default());
        let other = repo_with(Some("[budget]\nmax_start_tokens = 5\n"));
        assert_eq!(read(other.path()).unwrap(), RunConfig::default());
    }

    #[test]
    fn config_unknown_mode_is_an_error() {
        let dir = repo_with(Some("[run]\nmode = \"fast\"\n"));
        assert!(read(dir.path()).unwrap_err().contains("fast"));
        let dir = repo_with(Some("[run]\nunknown = \"shrug\"\n"));
        assert!(read(dir.path()).unwrap_err().contains("shrug"));
    }

    #[test]
    fn config_unparseable_file_is_an_error() {
        let dir = repo_with(Some("[run\n"));
        assert!(read(dir.path()).is_err());
    }
}
