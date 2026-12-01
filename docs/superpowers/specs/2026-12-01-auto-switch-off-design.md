# Automatic switch-off of unused context sources — design

Issues: builds on #9 (manual "switch off unused"), supersedes the warning-only budget idea in #7. Date: 2026-12-01.

## Intent

The point of Agent GC is that it cleans up on its own. Today it collects leftovers on the machine automatically, but context sources (plugins, skills, MCP servers, hooks) are only measured and switched off by hand. People install things, forget them, and pay for them in every request. Agent GC should switch off what has gone unused, by itself, the same way it collects a stale temp directory: conservatively, between sessions, and reversibly.

## Decision that changes an existing rule

`docs/how-it-works.md` (§1, §8, §10) and the README say context sources are never switched off automatically. That rule is replaced by: **context sources are switched off automatically only after the user has turned automatic mode on, only when unused, only between sessions, and always reversibly.** The docs and README change with this feature.

## Goals

- Unused sources are switched off without the user, once automatic mode is on.
- Every automatic switch-off is visible and undoable in one step.
- A source the user brings back is never taken again automatically.
- Optional per-installation start-up budget: when set, only the heaviest unused sources are switched off, until the start cost fits.

## Non-goals

- Switching off sources that are in use, however heavy.
- Anything in the repository (`CLAUDE.md`, repo skills, `.mcp.json`): those belong to the team. Only the user's own installation config is touched.
- Codex (same model later).
- Per-repo budgets and a CI check (#7, later).

## Anti-goals

- Changing an installation's config while an agent of it is running.
- A source disappearing silently.
- Flagging something "unused" only because it was installed recently.

## Approaches considered

| Approach | Trade-off | Decision |
|---|---|---|
| Separate timer that calls `switch_off` on idle sources | Quick, but duplicates the safety logic the collector already has (barrier, epoch, journal, restore) | Rejected |
| **A context-source heap in the existing collector** | Same pipeline as every other kind of garbage: one mark function, barrier, graveyard, pacer, live mode | **Chosen** |
| Warning only (budget in repo) | Never surprises anyone, but does not clean up, which is the point | Rejected for this round |

## Design

### The heap

New `GarbageKind::ContextSource`, one object per source of an installation that is enabled and toggleable (`Source::idle` from #9 is the starting point).

- **Generation:** old. Live mode already sleeps until the exact moment an object stops being alive only because of time (`next_due`), so a source is checked when its 30 days run out, and in the daily old collection.
- **`last_touch`:** the later of
  - the last time the source was used (newest transcript in which its skill, `mcp__<server>`, or slash command appears), and
  - the first time Agent GC saw it enabled (recorded in the store on first scan; seeded from `installedAt` for plugins when available).
  
  So a plugin installed yesterday is not "unused for 30 days".
- **`min_idle`:** 30 days (same as the `Unused` flag).
- **Intrinsic:** `Live("agent running")` while any agent of that installation runs; `Unknown` if transcripts or settings cannot be read; `Live("spared")` if the user restored it after an automatic switch-off; otherwise `Garbage`.
- **Policy:** `auto: true` (still gated by the existing one-time confirmation of automatic mode).

The usage index already reads transcripts with a per-file cache; it is extended to keep, per name, the newest transcript time instead of a 30-day set.

### Barrier

Right before switching off, refresh re-reads settings and the process table: the source must still be enabled, still idle, and no agent of that installation may be running. Otherwise it is skipped.

### Reclaim and the graveyard

Reclaim calls the existing `set_enabled(false)` (atomic config edit with a backup). A graveyard entry of kind `ContextSource` records installation id, source id, label and the tokens it cost.

- **Restore** turns it back on and marks it *spared* (stored by installation + source id); spared sources are never taken automatically again. The user can still switch them off by hand.
- **Expiry** only drops the entry from the restorable list after 30 days; the source stays off, and can still be switched on from the source list like any other.

### Optional budget

`max_start_tokens` per installation in Agent GC's own settings, set with `agent-gc budget <install> <tokens>|off` (TUI/app controls later). With a budget, plan orders dead context sources by tokens, heaviest first, and stops once the measured start cost minus what it has switched off fits the budget. Without one, every dead source is taken.

### Telling the user

- **Tray app and TUI:** a "Switched off automatically" section: name, tokens, when, *Bring back*.
- **`agent-gc status` / `scan`:** a line per installation, e.g. `switched off automatically: meshy (16k), serena (4k) · agent-gc restore <id>`.
- **Next session start (optional, `agent-gc notify on`):** a SessionStart hook prints JSON `{"systemMessage": ...}` once after an automatic switch-off: *"Agent GC switched off meshy (unused 30 days, 16k tokens). `agent-gc restore` to bring it back."* Shown to the user, not added to the model's context.

## Constraints

- No network, no telemetry.
- Hook must exit 0 and print nothing on any error, and finish quickly.
- `scan --json` stays backward compatible.

## Calls made without the user (check these)

- 30 days, the same threshold as the existing `Unused` flag.
- "First seen enabled" is recorded by Agent GC; for sources that existed before this version, the first scan after upgrading counts as first seen, so nothing is switched off for 30 days after upgrade except plugins with an `installedAt` older than that.
- The session-start notice is opt-in, like the cleaning service.
- Facts to confirm against the Claude Code docs before coding, each pinned by a test: a SessionStart hook's JSON `systemMessage` is shown to the user and not added to context; editing `settings.json` / `.claude.json` takes effect on the next session.

## Left to the builder

- Where the "first seen" and "spared" records live in the store.
- Tray and TUI layout, following the existing lists.

## Docs

- `docs/how-it-works.md`: new heap row in the table (§4), the replaced rule (§1, §8), limitations (§10).
- README: the bullet that says sources are switched "off and back on" by the user gains the automatic mode.

## Tests

- Unit: `last_touch` is the later of last use and first seen; a recently installed, never used plugin is alive.
- Unit: mark keeps a source alive while an agent of that installation runs; barrier skips it if an agent starts between mark and reclaim.
- Unit: restore turns it on and marks it spared; a spared source is never dead again.
- Unit: with a budget, only the heaviest dead sources are taken, in order, until it fits.
- Unit: notice hook prints one `systemMessage` after a switch-off, nothing otherwise, nothing on error.
- e2e: generated home with one used and two unused sources, automatic mode confirmed, agent killed: live mode switches off the two unused ones; one is restored and is not taken on the next collection; the used one is untouched throughout.
