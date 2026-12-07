//! Agent GC's own data: settings, stashed (disabled) config entries, the
//! action journal, the process registry and a small TTL cache.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

use crate::config_edit::write_atomic;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Settings {
    #[serde(default)]
    pub auto_clean_confirmed: bool,
    /// Separate consent for switching off unused context sources; people who
    /// confirmed automatic mode before it existed are asked again.
    #[serde(default)]
    pub auto_switch_off_confirmed: bool,
    /// The user has been told that build caches of ended sessions are
    /// collected; nothing is collected automatically before that.
    #[serde(default)]
    pub build_cache_announced: bool,
    #[serde(default)]
    pub language: Option<String>,
    /// Launch at login was switched on once on first run; after that it is
    /// the user's choice.
    #[serde(default)]
    pub autostart_set: bool,
    /// Context size where `top` turns a row yellow (default 150_000).
    #[serde(default)]
    pub top_warn_tokens: Option<u32>,
    /// Context size where `top` turns a row red (default 300_000).
    #[serde(default)]
    pub top_alert_tokens: Option<u32>,
    /// Seconds of transcript silence before a busy session counts as stalled (default 120).
    #[serde(default)]
    pub top_stall_secs: Option<u64>,
    /// Start-cost budget per installation id: unused context sources are
    /// switched off, heaviest first, only until the start cost fits.
    #[serde(default)]
    pub max_start_tokens: BTreeMap<String, u32>,
    /// The status line command that was in place per installation id before
    /// Agent GC wrapped it (`{"command": "..."}`).
    #[serde(default)]
    pub wrapped_status_line: BTreeMap<String, serde_json::Value>,
    /// Features that use Agent GC's status line (`limits`, `sched`). The
    /// wrapped line is put back only when the last one lets go.
    #[serde(default)]
    pub status_line_users: BTreeSet<String>,
    /// When the user was last told about automatic switch-offs (the
    /// session-start notice).
    #[serde(default)]
    pub notice_seen: Option<DateTime<Utc>>,
    #[serde(default)]
    pub sched: crate::sched::SchedSettings,
    /// `agent-gc hooks on`: SessionStart/SessionEnd hooks are installed.
    #[serde(default)]
    pub session_hooks: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct JournalEntry {
    pub at: DateTime<Utc>,
    pub action: String,
    pub target: String,
    pub bytes: u64,
    /// Start-up tokens an automatic switch-off saves.
    #[serde(default)]
    pub tokens: u32,
    /// What it was, for people: `orphaned helper · npm exec @x/mcp`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// More about it: a process's full command line, how it was ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl JournalEntry {
    /// An entry for now; bytes, tokens, label and detail are set with the
    /// methods below.
    pub fn new(action: impl Into<String>, target: impl Into<String>) -> JournalEntry {
        JournalEntry {
            at: Utc::now(),
            action: action.into(),
            target: target.into(),
            bytes: 0,
            tokens: 0,
            label: String::new(),
            detail: None,
        }
    }
    pub fn bytes(mut self, bytes: u64) -> JournalEntry {
        self.bytes = bytes;
        self
    }
    pub fn tokens(mut self, tokens: u32) -> JournalEntry {
        self.tokens = tokens;
        self
    }
    pub fn label(mut self, label: impl Into<String>) -> JournalEntry {
        self.label = label.into();
        self
    }
    pub fn detail(mut self, detail: impl Into<String>) -> JournalEntry {
        let d = detail.into();
        self.detail = (!d.is_empty()).then_some(d);
        self
    }
}

/// The journal is rotated past this size; one older file is kept.
pub const JOURNAL_MAX_BYTES: u64 = 4 * 1024 * 1024;
const JOURNAL: &str = "journal.jsonl";
const JOURNAL_OLD: &str = "journal.1.jsonl";

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ProcessRegistry {
    pub children: HashMap<u32, ProcessRecord>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProcessRecord {
    pub cmdline: String,
    pub start_time: u64,
    pub parent_agent_pid: u32,
}

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    expires: DateTime<Utc>,
    value: Value,
}

pub struct Store {
    root: PathBuf,
}

/// Holds a lock file until dropped.
pub struct LockGuard(#[allow(dead_code)] fs::File);

impl Store {
    pub fn open(root: PathBuf) -> Result<Store> {
        fs::create_dir_all(&root)?;
        // Owner only: the graveyard holds what was moved out of private
        // places (a 0700 temp dir, transcripts), the stash holds MCP server
        // configs with their tokens. On Linux the home's data dir is often
        // world-readable.
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(m) = fs::metadata(&root) {
                if m.permissions().mode() & 0o077 != 0 {
                    let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o700));
                }
            }
        }
        let store = Store { root };
        // Move aside a corrupt stash so its entries can be recovered by hand.
        let stash = store.root.join("stash.json");
        if let Ok(bytes) = fs::read(&stash) {
            if serde_json::from_slice::<BTreeMap<String, Value>>(&bytes).is_err() {
                fs::rename(&stash, store.root.join("stash.json.corrupt"))?;
            }
        }
        Ok(store)
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    fn flock(&self, name: &str, wait: bool) -> Option<LockGuard> {
        use std::os::unix::io::AsRawFd;
        let f = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join(name))
            .ok()?;
        let op = if wait {
            libc::LOCK_EX
        } else {
            libc::LOCK_EX | libc::LOCK_NB
        };
        (unsafe { libc::flock(f.as_raw_fd(), op) } == 0).then_some(LockGuard(f))
    }
    /// The right to collect automatically: one process at a time (the
    /// background service or the tray app). `None` if someone else has it.
    pub fn try_own(&self) -> Option<LockGuard> {
        self.flock("owner.lock", false)
    }
    /// Serializes single collections across processes (manual ones included).
    pub fn collect_lock(&self) -> Result<LockGuard> {
        self.flock("collect.lock", true)
            .context("cannot lock Agent GC's collector")
    }
    pub fn backups_dir(&self) -> PathBuf {
        self.root.join("backups")
    }
    pub(crate) fn read<T: DeserializeOwned + Default>(&self, name: &str) -> T {
        fs::read(self.root.join(name))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    pub(crate) fn write<T: Serialize>(&self, name: &str, value: &T) -> Result<()> {
        write_atomic(&self.root.join(name), &serde_json::to_vec_pretty(value)?)
    }
    pub fn settings(&self) -> Settings {
        self.read("settings.json")
    }
    /// The settings for a read-modify-write: a missing file is the defaults,
    /// an unreadable one is an error, never defaults that would overwrite it.
    pub fn settings_strict(&self) -> Result<Settings> {
        match fs::read(self.root.join("settings.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("settings.json is not readable"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => Err(e.into()),
        }
    }
    pub fn save_settings(&self, s: &Settings) -> Result<()> {
        self.write("settings.json", s)
    }
    /// Read, change and write the settings under a lock, so two processes
    /// (a session-start hook, `limits on`, the app) never write over each
    /// other's change. `f` must not touch the settings itself. An
    /// unreadable file is an error, never replaced by defaults.
    pub fn update_settings<T>(&self, f: impl FnOnce(&mut Settings) -> Result<T>) -> Result<T> {
        let _lock = self
            .flock("settings.lock", true)
            .context("cannot lock Agent GC's settings")?;
        let mut s = self.settings_strict()?;
        let before = s.clone();
        let out = f(&mut s)?;
        if s != before {
            self.save_settings(&s)?;
        }
        Ok(out)
    }
    fn stash(&self) -> BTreeMap<String, Value> {
        self.read("stash.json")
    }
    /// The stash for a read-modify-write: an unreadable stash is an error,
    /// never an empty map that would overwrite every switched-off entry.
    fn stash_strict(&self) -> Result<BTreeMap<String, Value>> {
        match fs::read(self.root.join("stash.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).context(
                "Agent GC's stash.json is unreadable; switched-off entries are kept as they are",
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e.into()),
        }
    }
    /// Serialize stash updates across processes (tray app and CLI).
    fn locked<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        use std::os::unix::io::AsRawFd;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("stash.lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            anyhow::bail!("cannot lock Agent GC's stash");
        }
        let result = f();
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
        result
    }
    pub fn stash_put(&self, key: &str, value: Value) -> Result<()> {
        self.locked(|| {
            let mut all = self.stash_strict()?;
            all.insert(key.to_string(), value);
            self.write("stash.json", &all)
        })
    }
    pub fn stash_take(&self, key: &str) -> Result<Option<Value>> {
        self.locked(|| {
            let mut all = self.stash_strict()?;
            let taken = all.remove(key);
            if taken.is_some() {
                self.write("stash.json", &all)?;
            }
            Ok(taken)
        })
    }
    pub fn stash_peek(&self, key: &str) -> Option<Value> {
        self.stash().get(key).cloned()
    }
    pub fn stash_keys(&self, prefix: &str) -> Vec<String> {
        self.stash()
            .into_keys()
            .filter(|k| k.starts_with(prefix))
            .collect()
    }
    /// Append one entry. Past [`JOURNAL_MAX_BYTES`] the file becomes
    /// `journal.1.jsonl` (replacing the one before) and a new one starts;
    /// a lock keeps two processes from rotating at once.
    pub fn journal(&self, e: &JournalEntry) -> Result<()> {
        let _lock = self.flock("journal.lock", true);
        let path = self.root.join(JOURNAL);
        if fs::metadata(&path).is_ok_and(|m| m.len() > JOURNAL_MAX_BYTES) {
            fs::rename(&path, self.root.join(JOURNAL_OLD))?;
        }
        let mut line = serde_json::to_vec(e)?;
        line.push(b'\n');
        let mut f = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&path)?
        };
        f.write_all(&line)?;
        Ok(())
    }
    /// Entries at or after `t`, oldest first, the rotated file included.
    pub fn journal_since(&self, t: DateTime<Utc>) -> Vec<JournalEntry> {
        [JOURNAL_OLD, JOURNAL]
            .iter()
            .filter_map(|name| fs::File::open(self.root.join(name)).ok())
            .flat_map(|f| {
                BufReader::new(f)
                    .lines()
                    .map_while(|l| l.ok())
                    .filter_map(|l| serde_json::from_str::<JournalEntry>(&l).ok())
                    .filter(|e| e.at >= t)
                    .collect::<Vec<_>>()
            })
            .collect()
    }
    /// The journal files, oldest first (for following them).
    pub fn journal_path(&self) -> PathBuf {
        self.root.join(JOURNAL)
    }
    pub fn registry(&self) -> ProcessRegistry {
        self.read("registry.json")
    }
    pub fn save_registry(&self, r: &ProcessRegistry) -> Result<()> {
        self.write("registry.json", r)
    }
    /// The first-seen records for a read-modify-write: a missing file is
    /// empty, an unreadable one is an error, never an empty map that would
    /// overwrite (and so re-start) every record.
    fn first_seen_strict(&self) -> Result<BTreeMap<String, DateTime<Utc>>> {
        match fs::read(self.root.join("first_seen.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .context("Agent GC's first_seen.json is unreadable; it is kept as it is"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e.into()),
        }
    }
    /// Whether the first-seen records can be read (or do not exist yet).
    pub fn first_seen_readable(&self) -> bool {
        self.first_seen_strict().is_ok()
    }
    /// When `key` was first seen; records now on the first call.
    pub fn first_seen(&self, key: &str) -> DateTime<Utc> {
        let now = Utc::now();
        let Ok(mut all) = self.first_seen_strict() else {
            return now;
        };
        if let Some(t) = all.get(key) {
            return *t;
        }
        all.insert(key.to_string(), now);
        let _ = self.write("first_seen.json", &all);
        now
    }
    /// When `key` was first seen, without recording anything.
    pub fn first_seen_at(&self, key: &str) -> Option<DateTime<Utc>> {
        let all: BTreeMap<String, DateTime<Utc>> = self.read("first_seen.json");
        all.get(key).copied()
    }
    pub fn set_first_seen(&self, key: &str, at: DateTime<Utc>) -> Result<()> {
        let mut all = self.first_seen_strict()?;
        all.insert(key.to_string(), at);
        self.write("first_seen.json", &all)
    }
    /// Forget keys not in `keep` (things that are no longer unreferenced).
    pub fn retain_first_seen(&self, prefix: &str, keep: &[String]) -> Result<()> {
        let mut all = self.first_seen_strict()?;
        let before = all.len();
        all.retain(|k, _| !k.starts_with(prefix) || keep.contains(k));
        if all.len() != before {
            self.write("first_seen.json", &all)?;
        }
        Ok(())
    }
    pub fn last_clean_errors(&self) -> Vec<String> {
        self.read("last_clean_errors.json")
    }
    pub fn set_last_clean_errors(&self, errors: &[String]) -> Result<()> {
        self.write("last_clean_errors.json", &errors)
    }
    pub fn cache_get(&self, key: &str) -> Option<Value> {
        let all: BTreeMap<String, CacheEntry> = self.read("cache.json");
        all.get(key)
            .filter(|e| e.expires > Utc::now())
            .map(|e| e.value.clone())
    }
    /// Every live entry whose key starts with `prefix`, from one read.
    pub fn cache_prefixed(&self, prefix: &str) -> Vec<(String, Value)> {
        let all: BTreeMap<String, CacheEntry> = self.read("cache.json");
        let now = Utc::now();
        all.into_iter()
            .filter(|(k, e)| k.starts_with(prefix) && e.expires > now)
            .map(|(k, e)| (k, e.value))
            .collect()
    }
    pub fn cache_put(&self, key: &str, value: Value, ttl: Duration) -> Result<()> {
        let mut all: BTreeMap<String, CacheEntry> = self.read("cache.json");
        let now = Utc::now();
        all.retain(|_, e| e.expires > now);
        let expires = now + chrono::Duration::from_std(ttl)?;
        all.insert(key.to_string(), CacheEntry { expires, value });
        self.write("cache.json", &all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn journal_rotates_and_reads_both_files() {
        let (_d, s) = store();
        let big = "x".repeat(1000);
        let mut n = 0;
        while fs::metadata(s.root().join(JOURNAL)).map_or(0, |m| m.len()) <= JOURNAL_MAX_BYTES {
            s.journal(&JournalEntry::new("trash", big.as_str()))
                .unwrap();
            n += 1;
        }
        s.journal(&JournalEntry::new("stop", "1:2").label("l").detail("d"))
            .unwrap();
        assert!(s.root().join(JOURNAL_OLD).exists());
        let all = s.journal_since(DateTime::UNIX_EPOCH);
        assert_eq!(all.len(), n + 1);
        let last = all.last().unwrap();
        assert_eq!(
            (last.label.as_str(), last.detail.as_deref()),
            ("l", Some("d"))
        );
    }

    #[test]
    fn update_settings_keeps_a_change_made_by_someone_else() {
        let (_d, s) = store();
        s.update_settings(|x| {
            x.top_stall_secs = Some(5);
            Ok(())
        })
        .unwrap();
        s.update_settings(|x| {
            x.auto_clean_confirmed = true;
            Ok(())
        })
        .unwrap();
        let x = s.settings();
        assert!(x.auto_clean_confirmed && x.top_stall_secs == Some(5));
    }

    #[test]
    fn data_dir_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("agent-gc");
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        Store::open(root.clone()).unwrap();
        let mode = fs::metadata(&root).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(d.path().join("agent-gc")).unwrap();
        (d, s)
    }

    #[test]
    fn second_owner_is_refused() {
        let (d, s) = store();
        let other = Store::open(d.path().join("agent-gc")).unwrap();
        let first = s.try_own().expect("first owner");
        assert!(other.try_own().is_none());
        drop(first);
        // A child another test forks at this moment holds a copy of the
        // descriptor until it execs; the lock is free right after.
        let mut taken = None;
        for _ in 0..40 {
            taken = other.try_own();
            if taken.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(taken.is_some());
    }

    #[test]
    fn stash_round_trip() {
        let (_d, s) = store();
        s.stash_put(
            "claude:~/.claude|mcp|global|meshy",
            json!({"command": "npx", "args": ["meshy"]}),
        )
        .unwrap();
        assert_eq!(
            s.stash_keys("claude:~/.claude|mcp"),
            ["claude:~/.claude|mcp|global|meshy"]
        );
        assert_eq!(
            s.stash_take("claude:~/.claude|mcp|global|meshy").unwrap(),
            Some(json!({"command": "npx", "args": ["meshy"]}))
        );
        assert_eq!(
            s.stash_take("claude:~/.claude|mcp|global|meshy").unwrap(),
            None
        );
    }

    #[test]
    fn journal_since_filters_by_time() {
        let (_d, s) = store();
        let mut old = JournalEntry::new("trash", "a").bytes(1);
        old.at = Utc::now() - chrono::Duration::days(2);
        let new = JournalEntry::new("trash", "b").bytes(2);
        s.journal(&old).unwrap();
        s.journal(&new).unwrap();
        assert_eq!(
            s.journal_since(Utc::now() - chrono::Duration::days(1)),
            vec![new]
        );
    }

    #[test]
    fn settings_default_auto_clean_is_false() {
        let (_d, s) = store();
        assert!(!s.settings().auto_clean_confirmed);
        s.save_settings(&Settings {
            auto_clean_confirmed: true,
            ..Settings::default()
        })
        .unwrap();
        assert!(s.settings().auto_clean_confirmed);
    }

    #[test]
    fn old_settings_file_loads_without_switch_off_consent() {
        let (_d, s) = store();
        std::fs::write(
            s.root().join("settings.json"),
            r#"{"auto_clean_confirmed": true}"#,
        )
        .unwrap();
        assert!(s.settings().auto_clean_confirmed);
        assert!(!s.settings().auto_switch_off_confirmed);
    }

    #[test]
    fn survives_corrupt_stash_file() {
        let (_d, s) = store();
        fs::write(s.root().join("stash.json"), "{oops").unwrap();
        let s = Store::open(s.root().to_path_buf()).unwrap();
        assert!(s.stash_keys("").is_empty());
        assert!(s.root().join("stash.json.corrupt").exists());
        s.stash_put("k", json!(1)).unwrap();
        assert_eq!(s.stash_take("k").unwrap(), Some(json!(1)));
    }

    #[test]
    fn stash_put_refuses_unreadable_stash() {
        let (_d, s) = store();
        s.stash_put("a", json!(1)).unwrap();
        fs::write(s.root().join("stash.json"), "{half").unwrap();
        assert!(s.stash_put("b", json!(2)).is_err());
        assert!(s.stash_take("a").is_err());
        assert_eq!(
            fs::read_to_string(s.root().join("stash.json")).unwrap(),
            "{half"
        );
    }

    #[test]
    fn cache_expires() {
        let (_d, s) = store();
        s.cache_put("a", json!(1), Duration::from_secs(60)).unwrap();
        s.cache_put("b", json!(2), Duration::from_secs(0)).unwrap();
        assert_eq!(s.cache_get("a"), Some(json!(1)));
        assert_eq!(s.cache_get("b"), None);
    }
}

#[cfg(test)]
mod sched_settings_tests {
    use super::*;

    #[test]
    fn settings_without_sched_get_defaults() {
        let s: Settings = serde_json::from_str(r#"{"auto_clean_confirmed":true}"#).unwrap();
        assert_eq!(s.sched.window_warn_pct, 80);
        assert_eq!(s.sched.same_err, (3, 4));
        let p: Settings = serde_json::from_str(r#"{"sched":{"enabled":true}}"#).unwrap();
        assert!(p.sched.enabled);
        assert_eq!(p.sched.subagent_soft_tokens, 110_000);
        assert_eq!(p.sched.subagent_hard_tokens, 230_000);
    }
}
