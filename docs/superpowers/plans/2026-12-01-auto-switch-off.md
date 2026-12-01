# Automatic Switch-Off of Unused Context Sources Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Once automatic mode is on, Agent GC switches off Claude Code context sources unused for 30 days, between sessions, reversibly, as one more heap of the existing collector.

**Architecture:** A `ContextSourceHeap` per Claude installation feeds the existing pipeline (mark → plan → barrier → reclaim). Reclaim uses the existing backed-up toggle and records a graveyard entry of a new "source" shape; restore turns the source back on and marks it spared. An optional per-installation budget limits what is taken; an optional SessionStart hook tells the user.

**Tech Stack:** Rust workspace (`crates/core`, `crates/cli`), Tauri + Svelte app (`app/`), vitest, `tests/e2e.sh`.

**Spec:** `docs/superpowers/specs/2026-12-01-auto-switch-off-design.md`

## Global Constraints

- Idle threshold: 30 days (`sources::UNUSED_DAYS`).
- Nothing is switched off before the one-time confirmation of automatic mode (`Settings::auto_clean_confirmed`), the same gate as cleaning.
- Never touch repository files (`<repo>/CLAUDE.md`, `<repo>/.mcp.json`, `<repo>/.claude/**`); only the installation's own config.
- No network, no telemetry.
- The hook command exits 0 and prints nothing on any error.
- `scan --json` stays backward compatible: every new field has `#[serde(default)]`.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. A plugin used only through its hooks or slash commands must not look unused → test in Task 1.
2. A source switched back on by hand after a long time off must get a fresh 30 days, not be taken at once → test in Task 3.
3. Unreadable or malformed `settings.json` / `installed_plugins.json` keeps every source alive → test in Task 3.
4. The same plugin in two installations: switching it off in one leaves the other untouched → test in Task 3.
5. Restoring a source whose plugin has since been uninstalled fails with a message and drops the entry, without panicking → test in Task 4.

---

### Task 0: Base on PR #9

- [ ] **Step 1:** After PR #9 is merged: `git fetch && git rebase origin/main` on `feat/auto-switch-off`.
- [ ] **Step 2:** `cargo test --workspace` → all pass; `grep -n "fn idle" crates/core/src/model.rs` and `grep -n "fn switch_off" crates/core/src/engine.rs` both match.

### Task 1: When each source was last used

**Files:**
- Modify: `crates/core/src/model.rs` (`Source`)
- Modify: `crates/core/src/claude/sources.rs` (`used_names` → `last_used`, the places that build `Unused` flags, lines ~49, 153–191)

**Interfaces:**
- Produces: `Source.last_used: Option<DateTime<Utc>>` (`#[serde(default)]`), newest transcript mtime within the last 30 days in which the source was used; `None` if not used in that window.
- Produces: `fn last_used(cfg: &Path, store: &Store) -> HashMap<String, SystemTime>` replacing `used_names`; same cache key and per-file cache, value per name = newest file mtime.

- [ ] **Step 1: Failing tests** in `sources.rs` tests:
  - `last_used_is_newest_transcript_using_it`: two transcripts using `mcp__gopls`, aged 3 and 10 days → the gopls source's `last_used` is ~3 days ago (±1 min); a source never used has `None` and the `Unused` flag.
  - `plugin_used_through_hook_is_not_unused`: a plugin whose hook command appears in a recent transcript (`hook_commands`) → no `Unused` flag, `last_used` is that transcript's time.
- [ ] **Step 2:** `cargo test -p agent-gc-core sources::tests::last_used` and `...plugin_used_through_hook` → FAIL.
- [ ] **Step 3:** Implement. `Unused` flag stays exactly as today (= no entry in the map); plugins take the newest of their skills, commands, MCP servers and hook commands.
- [ ] **Step 4:** `cargo test --workspace` → PASS.
- [ ] **Step 5:** Commit `feat: record when each context source was last used`.

### Task 2: Graveyard entries for switched-off sources

**Files:**
- Modify: `crates/core/src/model.rs` (`GarbageKind::ContextSource`)
- Modify: `crates/core/src/gc/graveyard.rs`

**Interfaces:**
- Produces: `GarbageKind::ContextSource`.
- Produces: `pub struct SourceRef { pub install: String, pub id: String, pub tokens: u32 }` and `Entry.source: Option<SourceRef>` (`#[serde(default)]`). `Entry.original` for these is `format!("source:{install}#{id}")`.
- Produces: `pub const TTL_SOURCE: Duration` = 30 days.
- Produces: `Graveyard::put_source(&self, r: SourceRef, label: &str, ttl: Duration) -> Result<Entry>`; `Graveyard::get(&self, id: &str) -> Result<Entry>`.
- Behaviour: `restore` on a source entry only marks it `spared` (no file operation); `expire` drops non-spared source entries when due (no payload to remove) and **never** drops spared source entries; `held()` keeps including them, so a spared source is never collected again.

- [ ] **Step 1: Failing tests** in `graveyard.rs`:
  - `source_entry_restores_as_spared_and_stays_held`: `put_source` → `restore` → `list()` excludes it, `held()` contains `"source:claude:~/.claude#plugin:x"`.
  - `spared_source_entry_survives_expiry`: spared entry, `expire(now + 400 days, …)` → still in `held()`.
  - `unspared_source_entry_expires_without_touching_disk`: due entry is dropped; `finish` does not try to remove a payload.
- [ ] **Step 2:** run them → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test --workspace` → PASS.
- [ ] **Step 5:** Commit `feat: graveyard entries for switched-off context sources`.

### Task 3: The context-source heap

**Files:**
- Create: `crates/core/src/claude/source_heap.rs` (register in `claude/mod.rs`)
- Modify: `crates/core/src/engine.rs` (`Engine::heaps`, line ~217)
- Modify: `crates/core/src/store.rs` (`Settings.max_start_tokens`)

**Interfaces:**
- Consumes: `Source.last_used` (Task 1); `SourceRef`, `put_source`, `TTL_SOURCE` (Task 2); `toggle::set_enabled`; `sources::sources`; `Store::first_seen`, `Store::set_first_seen`, `Store::retain_first_seen`.
- Produces: `pub struct ContextSourceHeap { pub inst: Installation, pub store_root: PathBuf }` implementing `Heap`; added for every Claude installation in `Engine::heaps`.
- Produces: `Settings.max_start_tokens: BTreeMap<String, u32>` keyed by installation id (`#[serde(default)]`).

Heap rules (from the spec):
- Objects: sources with `enabled && toggleable`. `id = format!("source:{}#{}", inst.id, source.id)`, `bytes = 0`, `label = format!("{} · {}k tokens", name, tokens/1000)`.
- `last_touch` = max(`last_used`, first-seen-enabled). First-seen key: `format!("enabled:{}#{}", inst.id, source.id)`; seeded with the plugin's install time from `installed_plugins.json` when present, else now on first sight. After enumerating, `retain_first_seen("enabled:{inst.id}#", <currently enabled keys>)` so a source switched off and later back on starts fresh.
- Intrinsic: `Live("an agent is running")` if `snap.agent_starts` is non-empty; `Unknown` if the installation's `settings.json` exists but does not parse; `Garbage` otherwise. With a budget for this installation: among sources that would be dead, keep the heaviest-first prefix whose removal brings `headline - removed <= budget`, and mark the rest `Live("within budget")`.
- Policy: `Generation::Old`, `min_idle` 30 days, `auto: true`, `agent_epoch: false`.
- `refresh`: re-read sources and the snapshot; `None` if the source is gone or already off.
- `reclaim`: `toggle::set_enabled(.., false)` first; on success `put_source(SourceRef { .. }, label, TTL_SOURCE)`; return `Freed::held(0)`.

- [ ] **Step 1: Failing tests** in `source_heap.rs` (use `gc::testkit` and the `sources.rs` fixture builder):
  - `unused_source_seen_long_ago_is_dead`; `recently_installed_unused_plugin_is_alive`.
  - `source_switched_back_on_gets_fresh_idle_period`: first-seen 60 days ago, source turned off then on again → alive.
  - `nothing_dies_while_an_agent_runs`.
  - `malformed_settings_keep_everything_alive`.
  - `budget_takes_heaviest_first_until_it_fits`: headline 70k, budget 50k, dead sources 19k, 5k, 3k → only 19k and 5k dead.
  - `reclaim_switches_off_in_one_installation_only`: same plugin enabled in two installations → only the reclaimed one is off; a `ContextSource` graveyard entry exists.
  - `spared_source_is_never_dead`.
- [ ] **Step 2:** run → FAIL.
- [ ] **Step 3:** Implement the heap, register it, add the setting.
- [ ] **Step 4:** `cargo test --workspace` → PASS; `cargo clippy --workspace --all-targets -- -D warnings` clean.
- [ ] **Step 5:** Commit `feat: switch off unused context sources automatically`.

### Task 4: Restore, summary and budget command

**Files:**
- Modify: `crates/core/src/engine.rs` (`restore`, `CleanedSummary`)
- Modify: `crates/core/src/gc/collector.rs` (summary counters, line ~152)
- Modify: `crates/cli/src/main.rs` (new `budget` command)

**Interfaces:**
- Produces: `CleanedSummary.sources: u32`, `CleanedSummary.tokens: u32` (`#[serde(default)]`), counted for `ContextSource` reclaims.
- Produces: `Engine::restore` for a source entry: `set_enabled(install, id, true)?` then `graveyard().restore(id)` (marks spared); journal action `"restore"` as today. If `set_enabled` fails, the entry is dropped and the error returned.
- Produces: `Engine::set_budget(&self, install_id: &str, tokens: Option<u32>) -> Result<()>`; CLI `agent-gc budget <install-id> <tokens>|off`.

- [ ] **Step 1: Failing tests** (engine tests):
  - `restore_switches_source_back_on_and_spares_it`: confirmed auto mode, collect old → source off; `restore` → on; collect again → still on.
  - `restore_of_uninstalled_source_fails_and_drops_entry`.
  - `summary_counts_switched_off_sources_and_tokens`.
- [ ] **Step 2:** run → FAIL. **Step 3:** implement. **Step 4:** workspace tests PASS.
- [ ] **Step 5:** Commit `feat: restore and budget for automatic switch-off`.

### Task 5: Session-start notice hook

**Files:**
- Create: `crates/cli/src/notice.rs`
- Modify: `crates/cli/src/main.rs` (`notify on|off`, `notice --hook`)
- Uses: `crates/core/src/config_edit.rs` for the settings edit

**Interfaces:**
- Produces: `fn notice_text(entries: &[Entry], since: DateTime<Utc>) -> Option<String>`; `agent-gc notice --hook` prints `{"systemMessage": <text>}` for `ContextSource` entries newer than the stored `notice_seen` time, then stores now. Prints nothing otherwise and on any error; exit code always 0.
- Text (exact): `Agent GC switched off {names} (unused 30 days, ≈{k}k tokens). Run \`agent-gc restore\` to bring it back.` with names joined by `, `.
- Produces: `agent-gc notify on|off`: adds/removes, in every Claude installation's `settings.json`, a `SessionStart` hook whose command is the absolute path of the running binary followed by ` notice --hook`.

- [ ] **Step 0:** Confirm in the Claude Code hooks docs that a SessionStart hook's JSON `systemMessage` is shown to the user and not added to context. If it is not, stop and report; the notice falls back to tray/`status` only.
- [ ] **Step 1: Failing tests:** `notice_text` for none / one / two entries (exact strings); `notice_prints_nothing_when_store_unreadable`; `notify_on_then_off_leaves_settings_identical` (byte-identical apart from the backup file).
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat: optional session-start notice after automatic switch-off`.

### Task 6: Surfaces, docs and e2e

**Files:**
- Modify: `crates/cli/src/main.rs` (`status`/`scan`: line per installation listing automatically switched-off sources and their restore ids), `crates/cli/src/tui.rs` (restorable list label for `ContextSource`)
- Modify: `app/src/lib/i18n.ts`, `app/src/lib/format.ts`, `app/src/App.svelte` (restorable rows for sources: name, tokens, *Bring back*; summary line "switched off N · ≈Xk")
- Modify: `docs/how-it-works.md` (§1, §4 heap table row, §8, §10), `README.md`
- Modify: `tests/e2e.sh`

- [ ] **Step 1: Failing tests:** TUI test that a `ContextSource` restorable row renders `switched off · meshy · 16k`; vitest for the summary string; e2e scenario: generated home with one used and two unused sources (first-seen seeded 60 days back), auto mode confirmed, agent killed, wait for live collection → two off, used one on; `agent-gc restore <id>` → back on; next old collection leaves it on.
- [ ] **Step 2:** FAIL. **Step 3:** implement UI and docs. **Step 4:** `cargo test --workspace`, `npm test` in `app/`, `tests/e2e.sh` → all pass.
- [ ] **Step 5:** Commit `feat: show automatic switch-off in the app, TUI and docs`.
