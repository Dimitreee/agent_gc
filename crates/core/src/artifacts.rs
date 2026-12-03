//! What a session left on disk: the build caches it made.
//!
//! A session's start and the directories it worked in come from its
//! transcript; a tagged cache directory under them that was born after the
//! session started is the session's. What was there before is not.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::gc::canonical_lenient;

pub const CACHE_TAG: &str = "CACHEDIR.TAG";
/// The line a cache directory tag starts with (bford.info/cachedir).
pub const CACHE_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";
/// How far below a session's directory caches are looked for.
pub const MAX_DEPTH: usize = 4;
/// A session that has ended still owns what was born this long after its
/// last line: a build its last command started.
pub const CLAIM_SLACK: Duration = Duration::from_secs(5 * 60);

/// A session and the directories it worked in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionDirs {
    /// The transcript's file stem.
    pub session_id: String,
    /// The first timestamp in the transcript.
    pub started: SystemTime,
    /// The latest timestamp in the transcript.
    pub last: SystemTime,
    /// Every distinct `cwd` of the transcript, canonical, sorted.
    pub dirs: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct Line {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Seen {
    len: u64,
    mtime: Option<SystemTime>,
    /// End of the last whole line read.
    offset: u64,
    started: Option<SystemTime>,
    #[serde(default)]
    last: Option<SystemTime>,
    dirs: BTreeSet<PathBuf>,
}

/// Sessions' directories, read from transcripts a tail at a time: a
/// transcript that grew is read from where the last read stopped.
#[derive(Default, Serialize, Deserialize)]
pub struct DirsIndex {
    seen: HashMap<PathBuf, Seen>,
    #[serde(skip)]
    dirty: bool,
}

impl DirsIndex {
    /// `None` for a transcript without a timestamp or without a `cwd`.
    pub fn get(&mut self, transcript: &Path) -> Option<SessionDirs> {
        let Ok(meta) = fs::metadata(transcript) else {
            self.seen.remove(transcript);
            return None;
        };
        let (len, mtime) = (meta.len(), meta.modified().ok());
        let seen = self
            .seen
            .entry(transcript.to_path_buf())
            .or_insert_with(|| Seen {
                len: 0,
                mtime: None,
                offset: 0,
                started: None,
                last: None,
                dirs: BTreeSet::new(),
            });
        if len < seen.offset || seen.last.is_none() {
            // Rewritten, or never read in full: start over.
            seen.offset = 0;
            seen.started = None;
            seen.last = None;
            seen.dirs.clear();
        }
        if seen.len != len || seen.mtime != mtime || seen.offset == 0 {
            read_tail(transcript, seen);
            self.dirty = true;
            seen.len = len;
            seen.mtime = mtime;
        }
        let started = seen.started?;
        if seen.dirs.is_empty() {
            return None;
        }
        Some(SessionDirs {
            session_id: transcript.file_stem()?.to_string_lossy().into_owned(),
            started,
            last: seen.last.unwrap_or(started),
            dirs: seen.dirs.iter().cloned().collect(),
        })
    }

    /// The index saved at `path`; empty when there is none or it is unreadable.
    pub fn load(path: &Path) -> DirsIndex {
        fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Save to `path` when something was read since `load`. Best effort.
    pub fn save(&mut self, path: &Path) {
        if !std::mem::take(&mut self.dirty) {
            return;
        }
        if let Ok(bytes) = serde_json::to_vec(self) {
            let _ = crate::config_edit::write_atomic(path, &bytes);
        }
    }

    /// Forget transcripts that are not in `keep`.
    pub fn retain(&mut self, keep: &std::collections::HashSet<PathBuf>) {
        let before = self.seen.len();
        self.seen.retain(|p, _| keep.contains(p));
        self.dirty |= self.seen.len() != before;
    }

    /// How far the transcript has been read.
    pub fn offset(&self, transcript: &Path) -> u64 {
        self.seen.get(transcript).map_or(0, |s| s.offset)
    }
}

fn read_tail(transcript: &Path, seen: &mut Seen) {
    let Ok(mut f) = fs::File::open(transcript) else {
        return;
    };
    if f.seek(SeekFrom::Start(seen.offset)).is_err() {
        return;
    }
    let mut r = BufReader::new(f);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.last() != Some(&b'\n') {
                    break; // still being written
                }
                seen.offset += n as u64;
            }
        }
        let Ok(line) = serde_json::from_slice::<Line>(&buf) else {
            continue;
        };
        let at = line
            .timestamp
            .as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(SystemTime::from);
        if let Some(at) = at {
            seen.started.get_or_insert(at);
            seen.last = Some(seen.last.map_or(at, |l| l.max(at)));
        }
        if let Some(cwd) = line.cwd.filter(|c| c.starts_with('/')) {
            let p = PathBuf::from(cwd);
            if !seen.dirs.contains(&p) {
                seen.dirs.insert(canonical_lenient(&p));
            }
        }
    }
}

/// The session's own temp directory, `<tmp_root>/<project>/<session id>`,
/// is one of its directories too.
pub fn with_scratchpad(mut s: SessionDirs, tmp_root: &Path) -> SessionDirs {
    let Ok(projects) = fs::read_dir(tmp_root) else {
        return s;
    };
    for project in projects.flatten() {
        let own = project.path().join(&s.session_id);
        if fs::symlink_metadata(&own).is_ok_and(|m| m.is_dir()) && !s.dirs.contains(&own) {
            s.dirs.push(own);
        }
    }
    s
}

fn tagged(dir: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; CACHE_SIGNATURE.len()];
    fs::File::open(dir.join(CACHE_TAG))
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && head == *CACHE_SIGNATURE.as_bytes()
        // uv and virtualenv tag an environment too; it holds what was
        // installed by hand and is not rebuilt from anything.
        && fs::symlink_metadata(dir.join("pyvenv.cfg")).is_err()
}

/// Tagged cache directories at most `MAX_DEPTH` levels below `dir`. Never
/// looks inside a cache, `.git` or `node_modules`, never follows a symlink,
/// and never searches the root, `home` or a directory above `home`.
pub fn find_caches(dir: &Path, home: &Path) -> Vec<PathBuf> {
    let dir = canonical_lenient(dir);
    if dir.parent().is_none() || canonical_lenient(home).starts_with(&dir) {
        return vec![];
    }
    let mut out = Vec::new();
    walk(&dir, 1, &mut out);
    out.sort();
    out
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue; // files and symlinks
        }
        let name = e.file_name();
        if name == ".git" || name == "node_modules" {
            continue;
        }
        let path = e.path();
        if tagged(&path) {
            out.push(path);
        } else if depth < MAX_DEPTH {
            walk(&path, depth + 1, out);
        }
    }
}

/// A build cache and the sessions it was born in.
#[derive(Clone, Debug, PartialEq)]
pub struct Artifact {
    pub path: PathBuf,
    pub born: SystemTime,
    /// Ids of the sessions that claim it, sorted.
    pub sessions: Vec<String>,
    /// In a linked git worktree (what agents work in), not a main
    /// checkout, a submodule or a directory outside any repository.
    pub linked_worktree: bool,
}

/// The nearest directory above `path` that has `.git`.
fn checkout_of(path: &Path) -> Option<&Path> {
    path.ancestors()
        .skip(1)
        .find(|a| fs::symlink_metadata(a.join(".git")).is_ok())
}

/// Whether `path` lies in a linked git worktree: the nearest `.git` above
/// it is a file that points into a repository's `worktrees/` directory. A
/// main checkout has a directory there, a submodule points into `modules/`.
pub fn in_linked_worktree(path: &Path) -> bool {
    let Some(top) = checkout_of(path) else {
        return false;
    };
    let git = top.join(".git");
    fs::symlink_metadata(&git).is_ok_and(|m| m.is_file())
        && fs::read_to_string(&git).is_ok_and(|text| {
            text.lines()
                .next()
                .and_then(|l| l.strip_prefix("gitdir:"))
                .is_some_and(|dir| {
                    Path::new(dir.trim())
                        .parent()
                        .is_some_and(|p| p.file_name().is_some_and(|n| n == "worktrees"))
                })
        })
}

/// Where someone working means the cache at `path` is in use: its checkout
/// (worktree or repository root), or the directory it sits in when it is
/// in no repository.
pub fn root_of(path: &Path) -> PathBuf {
    checkout_of(path)
        .or_else(|| path.parent())
        .unwrap_or(path)
        .to_path_buf()
}

/// Caches under the sessions' directories with the sessions they were born
/// in: born at or after the session's start and, for a session that is not
/// `open` (still running), no later than `CLAIM_SLACK` after its last line.
/// A cache no session claims, or whose birth time is unknown, is left out.
pub fn attribute(
    sessions: &[SessionDirs],
    home: &Path,
    born: &dyn Fn(&Path) -> Option<SystemTime>,
    open: &HashSet<String>,
) -> Vec<Artifact> {
    let mut found: HashMap<&Path, Vec<PathBuf>> = HashMap::new();
    let mut births: HashMap<PathBuf, Option<SystemTime>> = HashMap::new();
    let mut claims: BTreeMap<PathBuf, (SystemTime, BTreeSet<String>)> = BTreeMap::new();
    for s in sessions {
        for dir in &s.dirs {
            let caches = found
                .entry(dir.as_path())
                .or_insert_with(|| find_caches(dir, home));
            for c in caches.iter() {
                let b = *births.entry(c.clone()).or_insert_with(|| born(c));
                let within = |b: &SystemTime| {
                    *b >= s.started && (open.contains(&s.session_id) || *b <= s.last + CLAIM_SLACK)
                };
                let Some(b) = b.filter(within) else {
                    continue;
                };
                claims
                    .entry(c.clone())
                    .or_insert_with(|| (b, BTreeSet::new()))
                    .1
                    .insert(s.session_id.clone());
            }
        }
    }
    claims
        .into_iter()
        .map(|(path, (born, sessions))| Artifact {
            linked_worktree: in_linked_worktree(&path),
            path,
            born,
            sessions: sessions.into_iter().collect(),
        })
        .collect()
}

/// Bytes `path` takes on disk: allocated blocks, with a file that has
/// several hard links counted once (cargo links its outputs that way, so
/// the sum of file lengths would nearly double a `target/`).
pub fn disk_usage(path: &Path) -> u64 {
    fn walk(p: &Path, seen: &mut std::collections::HashSet<(u64, u64)>) -> u64 {
        use std::os::unix::fs::MetadataExt;
        let Ok(m) = fs::symlink_metadata(p) else {
            return 0;
        };
        if m.is_dir() {
            let inside: u64 = fs::read_dir(p)
                .map(|it| it.flatten().map(|e| walk(&e.path(), seen)).sum())
                .unwrap_or(0);
            return m.blocks() * 512 + inside;
        }
        if m.nlink() > 1 && !seen.insert((m.dev(), m.ino())) {
            return 0;
        }
        m.blocks() * 512
    }
    walk(path, &mut Default::default())
}

/// When the file or directory was created; `None` where the filesystem
/// does not record it.
pub fn birth_time(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).ok()?.created().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::time::Duration;

    fn canon(p: &Path) -> PathBuf {
        fs::canonicalize(p).unwrap()
    }

    fn cache(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join(CACHE_TAG),
            format!("{CACHE_SIGNATURE}\n# a cache\n"),
        )
        .unwrap();
        dir.to_path_buf()
    }

    fn line(cwd: &Path, ts: &str) -> String {
        format!(
            "{{\"type\":\"user\",\"cwd\":\"{}\",\"timestamp\":\"{ts}\"}}\n",
            cwd.display()
        )
    }

    fn at(ts: &str) -> SystemTime {
        chrono::DateTime::parse_from_rfc3339(ts).unwrap().into()
    }

    const T0: &str = "2026-12-01T10:00:00.000Z";

    fn session(id: &str, dirs: &[&Path]) -> SessionDirs {
        SessionDirs {
            session_id: id.into(),
            started: at(T0),
            last: at(T0) + Duration::from_secs(3600),
            dirs: dirs.iter().map(|d| d.to_path_buf()).collect(),
        }
    }

    fn born_map(m: Vec<(PathBuf, SystemTime)>) -> impl Fn(&Path) -> Option<SystemTime> {
        let m: HashMap<PathBuf, SystemTime> = m.into_iter().collect();
        move |p: &Path| m.get(p).copied()
    }

    #[test]
    fn dirs_come_from_every_cwd_in_the_transcript() {
        let d = tempfile::tempdir().unwrap();
        let root = canon(d.path());
        let (a, b) = (root.join("a"), root.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let t = root.join("abc-123.jsonl");
        fs::write(
            &t,
            line(&a, T0)
                + &line(&b, "2026-12-01T10:05:00.000Z")
                + &line(&a, "2026-12-01T10:06:00.000Z"),
        )
        .unwrap();
        let s = DirsIndex::default().get(&t).unwrap();
        assert_eq!(s.session_id, "abc-123");
        assert_eq!(s.started, at(T0));
        assert_eq!(s.last, at("2026-12-01T10:06:00.000Z"));
        assert_eq!(s.dirs, vec![a, b]);
    }

    #[test]
    fn index_reads_only_the_new_tail() {
        let d = tempfile::tempdir().unwrap();
        let root = canon(d.path());
        let (a, b) = (root.join("a"), root.join("b"));
        let t = root.join("s.jsonl");
        fs::write(&t, line(&a, T0)).unwrap();
        let mut ix = DirsIndex::default();
        assert_eq!(ix.get(&t).unwrap().dirs, vec![a.clone()]);
        let first_offset = ix.offset(&t);
        let mut text = fs::read_to_string(&t).unwrap();
        text.push_str(&line(&b, "2026-12-01T11:00:00.000Z"));
        fs::write(&t, text).unwrap();
        let s = ix.get(&t).unwrap();
        assert_eq!(s.dirs, vec![a, b]);
        assert_eq!(s.started, at(T0));
        assert!(ix.offset(&t) > first_offset);
    }

    #[test]
    fn index_survives_a_save_and_forgets_missing_transcripts() {
        let d = tempfile::tempdir().unwrap();
        let root = canon(d.path());
        let a = root.join("a");
        let t = root.join("s.jsonl");
        fs::write(&t, line(&a, T0)).unwrap();
        let file = root.join("index.json");
        let mut ix = DirsIndex::default();
        ix.get(&t).unwrap();
        ix.save(&file);
        let mut again = DirsIndex::load(&file);
        assert_eq!(again.offset(&t), ix.offset(&t));
        assert_eq!(again.get(&t).unwrap().dirs, vec![a]);
        again.retain(&Default::default());
        assert_eq!(again.offset(&t), 0);
        assert_eq!(DirsIndex::load(&root.join("none.json")).offset(&t), 0);
    }

    #[test]
    fn garbled_or_empty_transcript_is_no_session() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("s.jsonl");
        fs::write(&t, "not json\n{\"cwd\": 5}\n\n{{{\n").unwrap();
        assert_eq!(DirsIndex::default().get(&t), None);
        fs::write(&t, "{\"timestamp\":\"2026-12-01T10:00:00.000Z\"}\n").unwrap();
        assert_eq!(DirsIndex::default().get(&t), None);
        fs::write(&t, "{\"cwd\":\"/x\"}\n").unwrap();
        assert_eq!(DirsIndex::default().get(&t), None);
        assert_eq!(
            DirsIndex::default().get(&d.path().join("missing.jsonl")),
            None
        );
    }

    #[test]
    fn finds_tagged_caches_not_named_target() {
        let d = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let repo = canon(d.path());
        let c = cache(&repo.join("target-limits"));
        fs::create_dir_all(repo.join("build")).unwrap();
        fs::create_dir_all(repo.join("fake")).unwrap();
        fs::write(repo.join("fake").join(CACHE_TAG), "Signature: nope\n").unwrap();
        assert_eq!(find_caches(&repo, home.path()), vec![c]);
    }

    #[test]
    fn does_not_descend() {
        let d = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let repo = canon(d.path());
        let top = cache(&repo.join("target"));
        cache(&top.join("inner"));
        cache(&repo.join(".git/x"));
        cache(&repo.join("node_modules/pkg/.cache"));
        let deep4 = cache(&repo.join("a/b/c/d"));
        cache(&repo.join("a/b/c/e/f"));
        let outside = tempfile::tempdir().unwrap();
        cache(&outside.path().join("linked"));
        std::os::unix::fs::symlink(outside.path().join("linked"), repo.join("link")).unwrap();
        let mut got = find_caches(&repo, home.path());
        got.sort();
        assert_eq!(got, vec![deep4, top]);
    }

    #[test]
    fn home_and_its_ancestors_are_not_searched() {
        let d = tempfile::tempdir().unwrap();
        let root = canon(d.path());
        let home = root.join("users/me");
        cache(&home.join("target"));
        cache(&root.join("users/target"));
        assert!(find_caches(&home, &home).is_empty());
        assert!(find_caches(&root.join("users"), &home).is_empty());
        assert!(find_caches(Path::new("/"), &home).is_empty());
        assert_eq!(find_caches(&home.join("target").join(".."), &home).len(), 0);
    }

    #[test]
    fn born_before_the_session_is_not_its() {
        let d = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let repo = canon(d.path());
        let old = cache(&repo.join("old"));
        let new = cache(&repo.join("new"));
        let born = born_map(vec![
            (old, at(T0) - Duration::from_secs(1)),
            (new.clone(), at(T0) + Duration::from_secs(1)),
        ]);
        let got = attribute(
            &[session("s1", &[&repo])],
            home.path(),
            &born,
            &Default::default(),
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, new);
        assert_eq!(got[0].sessions, vec!["s1".to_string()]);
        assert_eq!(got[0].born, at(T0) + Duration::from_secs(1));
    }

    #[test]
    fn shared_cache_lists_every_claiming_session() {
        let d = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let repo = canon(d.path());
        let c = cache(&repo.join("target"));
        let born = born_map(vec![(c, at(T0) + Duration::from_secs(5))]);
        let got = attribute(
            &[session("zz", &[&repo]), session("aa", &[&repo])],
            home.path(),
            &born,
            &Default::default(),
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].sessions, vec!["aa".to_string(), "zz".to_string()]);
    }

    #[test]
    fn no_birth_time_is_unclaimed() {
        let d = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let repo = canon(d.path());
        cache(&repo.join("target"));
        let born = born_map(vec![]);
        assert!(attribute(
            &[session("s", &[&repo])],
            home.path(),
            &born,
            &Default::default()
        )
        .is_empty());
    }

    #[test]
    fn a_linked_worktree_is_told_by_its_gitdir() {
        let d = tempfile::tempdir().unwrap();
        let root = canon(d.path());
        fs::create_dir_all(root.join("main/.git")).unwrap();
        for (dir, gitdir) in [
            ("linked", "gitdir: /repo/.git/worktrees/linked\n"),
            ("main/wt", "gitdir: /repo/.git/worktrees/wt\n"),
            ("main/vendor/sub", "gitdir: ../../.git/modules/sub\n"),
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join(".git"), gitdir).unwrap();
        }
        fs::create_dir_all(root.join("plain")).unwrap();
        assert!(in_linked_worktree(&root.join("linked/target")));
        assert!(in_linked_worktree(&root.join("linked/sub/target")));
        assert!(in_linked_worktree(&root.join("main/wt/target")));
        // A main checkout, a submodule and a directory outside any
        // repository are not an agent's worktree.
        assert!(!in_linked_worktree(&root.join("main/target")));
        assert!(!in_linked_worktree(&root.join("main/vendor/sub/target")));
        assert!(!in_linked_worktree(&root.join("plain/target")));
    }

    #[test]
    fn root_of_a_cache_is_its_checkout_or_its_directory() {
        let d = tempfile::tempdir().unwrap();
        let root = canon(d.path());
        fs::create_dir_all(root.join("wt/app/src-tauri")).unwrap();
        fs::write(root.join("wt/.git"), "gitdir: /r/.git/worktrees/wt\n").unwrap();
        assert_eq!(
            root_of(&root.join("wt/app/src-tauri/target")),
            root.join("wt")
        );
        fs::create_dir_all(root.join("plain/x")).unwrap();
        assert_eq!(root_of(&root.join("plain/x/target")), root.join("plain/x"));
    }

    #[test]
    fn born_after_the_session_went_quiet_is_not_its() {
        let d = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let repo = canon(d.path());
        let soon = cache(&repo.join("soon"));
        let late = cache(&repo.join("late"));
        // The session's last line is an hour after its start.
        let born = born_map(vec![
            (soon.clone(), at(T0) + Duration::from_secs(3600 + 60)),
            (late.clone(), at(T0) + Duration::from_secs(2 * 3600)),
        ]);
        let s = [session("s1", &[&repo])];
        let got = attribute(&s, home.path(), &born, &Default::default());
        assert_eq!(got.iter().map(|a| &a.path).collect::<Vec<_>>(), vec![&soon]);
        // While the session runs, what is made now is still its.
        let open = std::collections::HashSet::from(["s1".to_string()]);
        let got = attribute(&s, home.path(), &born, &open);
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn a_virtual_environment_is_not_a_cache() {
        let d = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let repo = canon(d.path());
        let venv = cache(&repo.join(".venv"));
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        let real = cache(&repo.join(".pytest_cache"));
        assert_eq!(find_caches(&repo, home.path()), vec![real]);
    }

    #[test]
    fn scratchpad_is_added() {
        let d = tempfile::tempdir().unwrap();
        let tmp = canon(d.path());
        fs::create_dir_all(tmp.join("proj/s1/scratchpad")).unwrap();
        fs::create_dir_all(tmp.join("proj/other")).unwrap();
        let s = with_scratchpad(session("s1", &[Path::new("/work")]), &tmp);
        assert_eq!(s.dirs, vec![PathBuf::from("/work"), tmp.join("proj/s1")]);
        let none = with_scratchpad(session("zz", &[]), &tmp);
        assert!(none.dirs.is_empty());
    }

    #[test]
    fn disk_usage_counts_a_hard_linked_file_once() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("target");
        fs::create_dir_all(dir.join("deps")).unwrap();
        fs::write(dir.join("deps/lib"), vec![7u8; 400_000]).unwrap();
        fs::hard_link(dir.join("deps/lib"), dir.join("lib")).unwrap();
        fs::write(dir.join("other"), vec![7u8; 100_000]).unwrap();
        let used = disk_usage(&dir);
        assert!((500_000..700_000).contains(&used), "{used}");
        assert_eq!(disk_usage(&dir.join("missing")), 0);
    }

    #[test]
    fn birth_time_of_a_new_directory_is_now() {
        let d = tempfile::tempdir().unwrap();
        let b = birth_time(d.path()).unwrap();
        assert!(SystemTime::now().duration_since(b).unwrap() < Duration::from_secs(60));
        assert_eq!(birth_time(&d.path().join("missing")), None);
    }
}
