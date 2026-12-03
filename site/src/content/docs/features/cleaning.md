---
title: "Automatic cleaning"
description: "What Agent GC removes and switches off on its own, and what it never touches."
---


On first launch it only shows what it *could* clean. Nothing is removed or switched off until you confirm automatic cleaning once: **Clean automatically** in the app or the TUI, `agent-gc clean --yes` or `agent-gc auto on`. That one-time confirmation is what these docs call **automatic mode**; it covers both lists below. After that it collects as things happen — an agent exiting, files settling, an object reaching its age — and at least daily; it removes only:

| What | When |
|---|---|
| Agent temp session dirs | untouched for 3 days, no live agent could own them, no unmerged worktree inside |
| Interrupted plugin installs (`temp_git_*`) | older than a day |
| Plugin versions no install points at | untouched for 7 days |
| Transcripts | older than your agent's own `cleanupPeriodDays` |
| Orphaned helper processes | parent agent gone, and it was the agent's child, part of a configured MCP server's process tree (`npx`/`uvx` launchers included), or runs a configured MCP command |
| Worktrees | clean, fully merged into the default branch, and untouched for 3 days with no live session inside (ignored files such as `.env` go to the graveyard with it) |
| Build caches of agent sessions | every session that made the cache has ended, and no live process works in the directory it sits in (see below) |

From then on it also switches off context sources. Context sources (plugins, skills, MCP servers) are switched off automatically only after the user has turned automatic mode on, only when unused, only between sessions, and always reversibly. Concretely: unused for 30 days (and first seen at least 30 days ago), nothing running, and hooks are excluded. The app and the TUI list what was switched off with **Bring back**, `agent-gc scan` prints it with restore ids, and a source you bring back is never taken again. An optional start-up budget (`agent-gc budget`) takes only the heaviest unused ones. A one-line notice at the next session start is opt-in (`agent-gc notify on`). Switching off sources needs its own confirmation for users who confirmed automatic mode before this version: the app, the TUI and `agent-gc scan` ask once (`agent-gc auto switch-off on`).

## Build caches

An agent that builds a Rust project leaves a `target/` of several gigabytes in every worktree it touched. Agent GC does not guess from a directory's age whether it is still needed; it works from who made it:

- **What counts.** A directory that holds a `CACHEDIR.TAG` file, the standard mark tools (cargo, pytest, ruff and others) put on a cache that can be rebuilt. The name does not matter: a `target-limits/` or a shared `CARGO_TARGET_DIR` in a session's temp directory is found the same way. `node_modules`, `.next` and virtual environments carry no such mark and are not touched.
- **Before and after.** A session's start and every directory it worked in come from its transcript. A cache in those directories that was created after the session started is the session's; one that was there before is not, and is never taken. A cache several sessions built in lives until the last of them ends.
- **When.** Once every session that made the cache has ended, and no live process (yours included) works in the directory it sits in, it goes to the graveyard for 24 hours and is then deleted. If the graveyard grows over its share of the free space, build caches leave it first, before anything that cannot be rebuilt.
- **Coming back.** When a session that made the cache runs again (`--resume`), or any session starts in that directory, Agent GC puts the cache back within seconds. If a build got there first and a new cache already stands in its place, the old one is left to expire. `agent-gc restore` brings one back by hand.
- **Main checkouts are only listed.** A cache in a repository's main checkout (not a linked worktree) is shown by `agent-gc scan` and can be cleaned by hand, but is never collected automatically: that is where you build yourself.
- **Told first.** Nothing is collected until `agent-gc scan`, `agent-gc clean` or `agent-gc auto on` has printed a one-time line saying how many caches and how much space this is about.

Not covered yet: Codex and Hermes sessions, caches made only inside a subagent's own directory, and caches whose session transcript is already gone. Those are left alone.

It never kills an agent session (idle ones get an **End** button), never touches agent memory, and never deletes a config.

