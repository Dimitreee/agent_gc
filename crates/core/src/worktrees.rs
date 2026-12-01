//! Git worktrees agents created and abandoned. A worktree is removed only
//! when it is clean and everything it holds is already in the default branch.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use anyhow::{bail, Result};

use crate::claude::sources::{claude_json, read_json};
use crate::gc::canonical_lenient;
use crate::model::Installation;

pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Worktree {
    pub path: PathBuf,
    pub main: bool,
    pub prunable: bool,
    pub locked: bool,
}

/// Main worktrees of the git repos agents worked in.
pub fn repos_from_installs(installs: &[Installation]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for inst in installs {
        let user_json = read_json(&claude_json(&inst.config_dir));
        for project in user_json["projects"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, _)| PathBuf::from(k))
        {
            if !project.is_dir() {
                continue;
            }
            let Ok(common) = git(
                &project,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            ) else {
                continue;
            };
            let common = PathBuf::from(common);
            if common.file_name().is_none_or(|n| n != ".git") {
                continue;
            }
            let Some(main) = common.parent().and_then(|m| std::fs::canonicalize(m).ok()) else {
                continue;
            };
            if seen.insert(main.clone()) {
                out.push(main);
            }
        }
    }
    out.sort();
    out
}

pub fn list(repo: &Path) -> Vec<Worktree> {
    let Ok(text) = git(repo, &["worktree", "list", "--porcelain"]) else {
        return vec![];
    };
    text.split("\n\n")
        .filter_map(|block| {
            let path = block.lines().find_map(|l| l.strip_prefix("worktree "))?;
            Some(Worktree {
                path: PathBuf::from(path),
                main: false,
                prunable: block.lines().any(|l| l.starts_with("prunable")),
                locked: block.lines().any(|l| l.starts_with("locked")),
            })
        })
        .enumerate()
        .map(|(i, mut w)| {
            w.main = i == 0;
            w
        })
        .collect()
}

/// Does `dir` hold git work that exists nowhere else: a dirty or unmerged
/// worktree, or a repository with commits no remote has? Unknown means yes.
pub fn holds_work(dir: &Path) -> bool {
    holds_work_at(dir, 0)
}

const WORK_SEARCH_DEPTH: usize = 6;

fn holds_work_at(dir: &Path, depth: usize) -> bool {
    let dot_git = dir.join(".git");
    if let Ok(meta) = std::fs::symlink_metadata(&dot_git) {
        return repo_holds_work(dir, meta.is_file());
    }
    if depth >= WORK_SEARCH_DEPTH {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.filter_map(|e| e.ok()).any(|e| {
        let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
        is_dir && e.file_name() != "node_modules" && holds_work_at(&e.path(), depth + 1)
    })
}

/// A checkout at `dir`: a linked worktree (`.git` file) or its own repository.
fn repo_holds_work(dir: &Path, linked: bool) -> bool {
    let Ok(status) = git(dir, &["status", "--porcelain", "--untracked-files=all"]) else {
        return true;
    };
    if !status.is_empty() {
        return true;
    }
    let has_head = git(dir, &["rev-parse", "-q", "--verify", "HEAD"]).is_ok();
    if !has_head {
        return false;
    }
    if linked {
        let Ok(common) = git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ) else {
            return true;
        };
        let Some(main) = Path::new(&common).parent() else {
            return true;
        };
        let Some(default) = default_ref(main) else {
            return true;
        };
        !is_ancestor(dir, &default)
    } else {
        // Commits that no remote-tracking branch has.
        git(dir, &["rev-list", "-n", "1", "HEAD", "--not", "--remotes"])
            .is_ok_and(|out| !out.is_empty())
            || git(dir, &["rev-list", "-n", "1", "HEAD", "--not", "--remotes"]).is_err()
    }
}

fn is_ancestor(dir: &Path, default: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["merge-base", "--is-ancestor", "HEAD", default])
        .status()
        .is_ok_and(|s| s.success())
}

/// Worktrees untouched for this long (and with no live session inside) may go.
pub const WORKTREE_IDLE: std::time::Duration = std::time::Duration::from_secs(3 * 86400);

/// Latest sign of use: the checkout dir, its HEAD and its reflog. Not the
/// index: our own `git status` may rewrite it.
pub(crate) fn last_activity(worktree: &Path) -> Option<SystemTime> {
    let gitdir = PathBuf::from(git(worktree, &["rev-parse", "--absolute-git-dir"]).ok()?);
    [
        worktree.to_path_buf(),
        gitdir.join("HEAD"),
        gitdir.join("logs/HEAD"),
    ]
    .iter()
    .filter_map(|p| std::fs::metadata(p).ok()?.modified().ok())
    .max()
}

/// `origin/HEAD`'s target, else `main`, else `master`.
pub(crate) fn default_ref(repo: &Path) -> Option<String> {
    if let Ok(r) = git(repo, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]) {
        return Some(r);
    }
    ["refs/heads/main", "refs/heads/master"]
        .into_iter()
        .find(|r| git(repo, &["rev-parse", "--verify", "-q", r]).is_ok())
        .map(String::from)
}

/// Clean (no changes, no untracked files) and fully contained in `default`.
pub(crate) fn is_disposable(worktree: &Path, default: &str) -> bool {
    let clean = git(
        worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    )
    .is_ok_and(|s| s.is_empty());
    clean
        && Command::new("git")
            .arg("-C")
            .arg(worktree)
            .args(["merge-base", "--is-ancestor", "HEAD", default])
            .status()
            .is_ok_and(|s| s.success())
}

/// Worktrees that hold work not yet in the default branch; nothing that
/// contains one may be deleted.
pub fn protected_paths(repos: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for repo in repos {
        let default = default_ref(repo);
        for w in list(repo).into_iter().filter(|w| !w.main && !w.prunable) {
            if w.locked
                || default
                    .as_deref()
                    .is_none_or(|d| !is_disposable(&w.path, d))
            {
                out.push(w.path);
            }
        }
    }
    out
}

/// After deleting `path`, drop the git records of worktrees that lived inside it.
pub fn prune_worktrees_under(path: &Path, repos: &[PathBuf]) -> Result<()> {
    let base = canonical_lenient(path);
    for repo in repos {
        if list(repo)
            .iter()
            .any(|w| !w.main && w.path.starts_with(&base))
        {
            git(repo, &["worktree", "prune"])?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, SystemTime};

    /// Moves into `<dir>/.trash/<n>` like a real trash would.
    pub(crate) struct MoveTrash(pub PathBuf);
    impl crate::cleanup::Trasher for MoveTrash {
        fn trash(&self, path: &Path) -> Result<()> {
            fs::create_dir_all(&self.0)?;
            fs::rename(
                path,
                self.0.join(format!("{}", fs::read_dir(&self.0)?.count())),
            )?;
            Ok(())
        }
    }

    pub(crate) fn run(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            ok.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
    }

    /// A repo on main with one commit and a worktree on branch `wt` at `<tmp>/wt`.
    pub(crate) fn repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q"]);
        fs::write(repo.join("a.txt"), "a").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "a"]);
        let wt = d.path().join("wt");
        run(
            &repo,
            &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()],
        );
        (d, repo, wt)
    }

    const DAY: Duration = Duration::from_secs(86400);

    /// Make a worktree look untouched for `days`.
    pub(crate) fn age_worktree(wt: &Path, days: u64) {
        let t = SystemTime::now() - DAY * days as u32;
        let gitdir = PathBuf::from(git(wt, &["rev-parse", "--absolute-git-dir"]).unwrap());
        for p in [
            wt.to_path_buf(),
            gitdir.join("HEAD"),
            gitdir.join("index"),
            gitdir.join("logs/HEAD"),
        ] {
            if p.exists() {
                crate::cleanup::tests::set_mtime(&p, t);
            }
        }
    }

    #[test]
    fn holds_work_looks_inside_the_dir_itself() {
        let (d, _repo, wt) = repo();
        let plain = d.path().join("plain");
        fs::create_dir_all(plain.join("a/b")).unwrap();
        assert!(!holds_work(&plain));
        assert!(!holds_work(
            d.path()
                .join("wt")
                .parent()
                .unwrap()
                .join("plain")
                .as_path()
        ));
        // A clean, merged worktree is not work.
        assert!(!holds_work(&wt));
        fs::write(wt.join("draft.txt"), "unsaved").unwrap();
        assert!(
            holds_work(d.path()),
            "dirty worktree below the dir must count"
        );
        fs::remove_file(wt.join("draft.txt")).unwrap();
        // A repo cloned or created inside the dir with commits nowhere else.
        let local = plain.join("a/local");
        fs::create_dir_all(&local).unwrap();
        run(&local, &["init", "-q"]);
        run(&local, &["commit", "-q", "--allow-empty", "-m", "x"]);
        assert!(holds_work(&plain));
        // Broken git metadata: keep, don't guess.
        let broken = d.path().join("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join(".git"), "gitdir: /nonexistent/x").unwrap();
        assert!(holds_work(&broken));
    }

    pub(crate) fn canon(p: &Path) -> String {
        fs::canonicalize(p).unwrap().display().to_string()
    }

    #[test]
    fn prune_after_deleting_parent_dir() {
        let (_d, repo, wt) = repo();
        fs::remove_dir_all(&wt).unwrap();
        prune_worktrees_under(&wt, std::slice::from_ref(&repo)).unwrap();
        assert_eq!(list(&repo).len(), 1);
    }

    #[test]
    fn repos_come_from_claude_projects() {
        let (d, repo, wt) = repo();
        let cfg = d.path().join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(
            cfg.join(".claude.json"),
            serde_json::json!({"projects": {repo.display().to_string(): {}, wt.display().to_string(): {}, "/nonexistent/x": {}}}).to_string(),
        )
        .unwrap();
        let inst = Installation {
            agent: crate::model::AgentKind::Claude,
            id: "claude:cfg".into(),
            config_dir: cfg,
            label: "cfg".into(),
        };
        let repos: Vec<String> = repos_from_installs(&[inst])
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        assert_eq!(repos, [canon(&repo)]);
    }
}
