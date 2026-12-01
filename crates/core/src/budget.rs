//! Per-repository start-up budget: the `.agent-gc.toml` file and its report.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::model::Source;

/// What the repository's `.agent-gc.toml` says.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum BudgetFile {
    Missing,
    Bad(String),
    Budget(u32),
}

/// One installation's view of a repository's start cost.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RepoInstallBudget {
    pub install_id: String,
    pub label: String,
    #[serde(default)]
    pub config_dir: PathBuf,
    pub measured: Option<u32>,
    pub repo_part: u32,
    pub machine_part: Option<u32>,
    pub heaviest_machine: Vec<(String, u32)>,
    pub over: bool,
    /// When the newest session in the repository started.
    #[serde(default)]
    pub newest_session: Option<DateTime<Utc>>,
    /// `measured` is the 7-day median; else the median of the last 10.
    #[serde(default)]
    pub recent_window: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RepoBudget {
    pub repo: PathBuf,
    pub budget: BudgetFile,
    pub installs: Vec<RepoInstallBudget>,
    pub repo_sources: Vec<Source>,
}

/// Nearest ancestor of `path` (or `path` itself) containing `.git`, as a
/// directory (a normal clone) or a file (a worktree or submodule).
pub fn repo_root(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

#[derive(Deserialize)]
struct RawFile {
    budget: Option<RawBudget>,
}

#[derive(Deserialize)]
struct RawBudget {
    max_start_tokens: Option<u32>,
}

/// Read `<repo>/.agent-gc.toml`. Unknown keys are ignored; a file that does
/// not parse (or has a non-integer or negative limit) is `Bad`, never fatal.
pub fn read_budget(repo: &Path) -> BudgetFile {
    let text = match std::fs::read_to_string(repo.join(".agent-gc.toml")) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BudgetFile::Missing,
        Err(e) => return BudgetFile::Bad(e.to_string()),
    };
    match toml::from_str::<RawFile>(&text) {
        Ok(RawFile {
            budget: Some(RawBudget {
                max_start_tokens: Some(n),
            }),
        }) => BudgetFile::Budget(n),
        Ok(_) => BudgetFile::Missing,
        Err(e) => BudgetFile::Bad(e.message().to_string()),
    }
}

/// A machine source named so it cannot be mistaken for a repository one: the
/// installation's own `CLAUDE.md` carries its config directory (`~` for home).
pub fn machine_source_label(name: &str, config_dir: &Path, home: &Path) -> String {
    if name != "CLAUDE.md" {
        return name.to_string();
    }
    match config_dir.strip_prefix(home) {
        Ok(rest) => format!("~/{}/CLAUDE.md", rest.display()),
        Err(_) => format!("{}/CLAUDE.md", config_dir.display()),
    }
}

fn k(tokens: u32) -> u32 {
    ((tokens as u64 + 500) / 1000) as u32
}

/// Tokens in thousands, rounded: `16k`; a small non-zero amount reads `<1k`,
/// never `0k`.
pub fn k_label(t: u32) -> String {
    if t > 0 && t < 500 {
        "<1k".to_string()
    } else {
        format!("{}k", k(t))
    }
}

/// `repo budget: 52k of 40k (repo 11k, yours 41k: meshy 16k, claude-mem 7k)`;
/// `None` for an installation with no measurement (nothing true to say).
pub fn budget_line(b: &RepoInstallBudget, budget: u32) -> Option<String> {
    let measured = b.measured?;
    let mut s = format!(
        "repo budget: {} of {} (repo {}",
        k_label(measured),
        k_label(budget),
        k_label(b.repo_part)
    );
    if let Some(y) = b.machine_part {
        s.push_str(&format!(", yours {}", k_label(y)));
        if !b.heaviest_machine.is_empty() {
            let list: Vec<String> = b
                .heaviest_machine
                .iter()
                .map(|(n, t)| format!("{n} {}", k_label(*t)))
                .collect();
            s.push_str(&format!(": {}", list.join(", ")));
        }
    }
    s.push(')');
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn read_budget_missing_bad_unknown_keys() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        assert_eq!(read_budget(p), BudgetFile::Missing);
        let f = p.join(".agent-gc.toml");
        fs::write(&f, "[budget]\nmax_start_tokens = 40000\n").unwrap();
        assert_eq!(read_budget(p), BudgetFile::Budget(40000));
        fs::write(
            &f,
            "[budget]\nmax_start_tokens = 1500\nmax_repo_tokens = 9\n[other]\nx = 1\n",
        )
        .unwrap();
        assert_eq!(read_budget(p), BudgetFile::Budget(1500));
        fs::write(&f, "[budget\nmax_start_tokens = ").unwrap();
        assert!(matches!(read_budget(p), BudgetFile::Bad(m) if !m.is_empty()));
        fs::write(&f, "[budget]\nmax_start_tokens = \"lots\"\n").unwrap();
        assert!(matches!(read_budget(p), BudgetFile::Bad(_)));
        fs::write(&f, "[budget]\nmax_start_tokens = -5\n").unwrap();
        assert!(matches!(read_budget(p), BudgetFile::Bad(_)));
        fs::write(&f, "[other]\nx = 1\n").unwrap();
        assert_eq!(read_budget(p), BudgetFile::Missing);
    }

    #[test]
    fn repo_root_finds_git_dir_or_file() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("app");
        fs::create_dir_all(root.join("a/b")).unwrap();
        assert_eq!(repo_root(&root.join("a/b")), None);
        fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(repo_root(&root.join("a/b")), Some(root.clone()));
        let wt = d.path().join("wt");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(".git"), "gitdir: x").unwrap();
        assert_eq!(repo_root(&wt), Some(wt.clone()));
    }

    fn ib(measured: Option<u32>, heavy: Vec<(String, u32)>) -> RepoInstallBudget {
        RepoInstallBudget {
            install_id: "i".into(),
            label: "l".into(),
            config_dir: PathBuf::new(),
            measured,
            repo_part: 11_400,
            machine_part: measured.map(|m| m.saturating_sub(11_400)),
            heaviest_machine: heavy,
            over: true,
            newest_session: None,
            recent_window: true,
        }
    }

    #[test]
    fn machine_labels_name_the_installations_claude_md() {
        let home = Path::new("/home/u");
        let dir = Path::new("/home/u/.claude-work");
        assert_eq!(
            machine_source_label("CLAUDE.md", dir, home),
            "~/.claude-work/CLAUDE.md"
        );
        assert_eq!(machine_source_label("meshy", dir, home), "meshy");
        assert_eq!(
            machine_source_label("CLAUDE.md", Path::new("/x/cfg"), home),
            "/x/cfg/CLAUDE.md"
        );
    }

    #[test]
    fn budget_line_exact_text() {
        let b = ib(
            Some(52_300),
            vec![("meshy".into(), 15_600), ("claude-mem".into(), 6_500)],
        );
        assert_eq!(
            budget_line(&b, 40_000).as_deref(),
            Some("repo budget: 52k of 40k (repo 11k, yours 41k: meshy 16k, claude-mem 7k)")
        );
        let b = ib(Some(52_300), vec![]);
        assert_eq!(
            budget_line(&b, 40_000).as_deref(),
            Some("repo budget: 52k of 40k (repo 11k, yours 41k)")
        );
        assert_eq!(budget_line(&ib(None, vec![]), 40_000), None);
    }

    #[test]
    fn small_non_zero_values_read_under_1k() {
        assert_eq!(k_label(0), "0k");
        assert_eq!(k_label(1), "<1k");
        assert_eq!(k_label(499), "<1k");
        assert_eq!(k_label(500), "1k");
        assert_eq!(k_label(15_600), "16k");
        let mut b = ib(Some(52_300), vec![("tiny".into(), 300)]);
        b.repo_part = 200;
        assert_eq!(
            budget_line(&b, 40_000).as_deref(),
            Some("repo budget: 52k of 40k (repo <1k, yours 41k: tiny <1k)")
        );
    }
}
